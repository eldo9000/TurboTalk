// Text injection for the frontmost application.
//
// Platform strategy:
//   macOS: Three-tier — direct AX injection (native text fields),
//          clipboard + Cmd+V (webviews/Electron), clipboard-only fallback.
//   Windows: Clipboard snapshot + window activation + Ctrl+V via enigo.
//   Linux: Legacy arboard + enigo (unchanged).
//
// `legacy.rs` holds the Linux paste and `frontmost_app()` (used by hotkey.rs).

mod legacy;

// macOS modules
#[cfg(target_os = "macos")]
pub mod ax_inject;
#[cfg(target_os = "macos")]
pub mod clipboard;
#[cfg(target_os = "macos")]
pub mod synthetic_keys;

// Windows modules
#[cfg(target_os = "windows")]
pub mod win_clipboard;
#[cfg(target_os = "windows")]
pub mod win_focus;
#[cfg(target_os = "windows")]
pub mod win_paste;

// Re-export helpers still used by hotkey.rs and other callers.
pub use legacy::frontmost_app;

// ── Paste entry point ───────────────────────────────────────────────────────

/// Dispatch a closure to the main thread and return its result.
/// Uses an mpsc channel to sync the result back to the calling thread.
/// Only valid on macOS where AppKit requires main-thread dispatch.
#[cfg(target_os = "macos")]
fn dispatch_native<F, T>(app: &tauri::AppHandle, f: F) -> anyhow::Result<T>
where
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    use std::sync::mpsc;
    let (tx, rx) = mpsc::channel();
    app.run_on_main_thread(move || {
        let _ = tx.send(f());
    })
    .map_err(|e| anyhow::anyhow!("run_on_main_thread failed: {e:?}"))?;
    rx.recv_timeout(std::time::Duration::from_secs(3))
        .map_err(|e| anyhow::anyhow!("main thread result recv failed: {e}"))?
}

#[cfg(target_os = "macos")]
pub fn paste(text: &str, app: &tauri::AppHandle) -> anyhow::Result<bool> {
    let ax_trusted = accessibility_trusted();

    // ── Tier 1: Direct AX text injection ──────────────────────────────────
    //
    // For native text fields (NSTextView, NSTextField, etc.): set the focused
    // element's AXSelectedText or AXValue attribute directly. No clipboard
    // involvement, no keystrokes. Requires AXIsProcessTrusted().
    //
    // Falls through silently if the element doesn't support AX text
    // manipulation (most web views, Electron apps, code editors).

    if ax_trusted {
        match ax_inject::try_inject(text) {
            Ok(Some(())) => {
                tracing::info!(
                    "[paste] Tier 1 (AX injection) succeeded — {} chars",
                    text.len()
                );
                return Ok(true);
            }
            Ok(None) => {
                tracing::debug!(
                    "[paste] Tier 1 (AX injection) not supported by element, falling through"
                );
            }
            Err(e) => {
                tracing::warn!("[paste] Tier 1 (AX injection) error: {e}, falling through");
            }
        }
    } else {
        tracing::debug!("[paste] AX not trusted, skipping Tier 1");
    }

    // ── Tier 2: Clipboard + Cmd+V ────────────────────────────────────────
    //
    // Standard pasteboard path: snapshot the clipboard, write the transcript
    // (marked transient/concealed), send Cmd+V to whatever app is frontmost,
    // then restore the clipboard with a changeCount guard.
    //
    // NSPasteboard work runs on the main thread via dispatch_native(); if the
    // native snapshot/write fails we fall back to pbcopy and skip restore.

    let mut native_snapshot: Option<clipboard::native::PasteboardSnapshot> =
        match dispatch_native(app, clipboard::native::snapshot) {
            Ok(s) => {
                let text_owned = text.to_string();
                if let Err(e) =
                    dispatch_native(app, move || clipboard::native::write_text(&text_owned))
                {
                    tracing::warn!("[paste] native write failed (falling back to pbcopy): {e}");
                    let _ = clipboard::write_text(text);
                }
                Some(s)
            }
            Err(e) => {
                tracing::warn!("[paste] native snapshot failed (falling back to pbcopy): {e}");
                if let Err(e) = clipboard::write_text(text) {
                    tracing::warn!("[paste] pbcopy write failed: {e}");
                }
                None
            }
        };

    // Refresh the snapshot's changeCount to the post-write value so the
    // restore guard detects only *external* clipboard changes, not our own.
    if let Some(ref mut snapshot) = native_snapshot {
        if let Ok(cc) = dispatch_native(app, clipboard::native::current_change_count) {
            snapshot.change_count = cc;
        }
    }

    send_cmd_v(app);

    if ax_trusted && crate::settings::load().restore_clipboard {
        // Cmd+V is delivered asynchronously and slow apps (Electron, Xcode) can
        // read the pasteboard well after the key event; restoring too early
        // pastes the *old* clipboard. 800 ms covers those at negligible cost.
        std::thread::sleep(std::time::Duration::from_millis(800));
        if let Some(snapshot) = native_snapshot {
            match dispatch_native(app, move || {
                clipboard::native::restore_if_untouched(&snapshot)
            }) {
                Ok(true) => {
                    tracing::info!("[paste] Tier 2 — clipboard restored (changeCount guard)")
                }
                Ok(false) => {
                    tracing::warn!("[paste] Tier 2 — clipboard changed, restore skipped")
                }
                Err(e) => {
                    tracing::warn!("[paste] Tier 2 — native restore error: {e}")
                }
            }
        } else {
            tracing::warn!("[paste] Tier 2 — no native snapshot, clipboard left as-is");
        }
        Ok(true)
    } else if ax_trusted {
        tracing::info!("[paste] Tier 2 — clipboard restore disabled; transcript left on clipboard");
        Ok(true)
    } else {
        tracing::info!(
            "[paste] Tier 2 — no AX trust, text left on clipboard ({} bytes)",
            text.len()
        );
        Ok(false)
    }
}

// ── Live paste (mid-recording) ──────────────────────────────────────────────
//
// Live paste runs while the user may still be physically holding the hotkey
// modifier, so it only uses methods that are immune to held modifiers: AX
// attribute injection, or a native CGEventPost Cmd+V with the Command flag
// set explicitly (regardless of `native_paste_keystroke`). It NEVER falls
// back to osascript; on failure the caller stops live pasting and the
// end-of-dictation path pastes the rest.

/// Clipboard state shared by all live chunks of one job: the user's clipboard
/// is snapshotted once before the first clipboard-tier chunk and restored once
/// at the end of the job.
#[cfg(target_os = "macos")]
#[derive(Default)]
pub struct LiveClipboard {
    snapshot: Option<clipboard::native::PasteboardSnapshot>,
    /// True once any chunk went through the clipboard tier.
    used: bool,
}

/// Paste one live chunk. `Err` means "no safe method worked for this chunk";
/// nothing has been typed in that case.
#[cfg(target_os = "macos")]
pub fn paste_live(
    text: &str,
    app: &tauri::AppHandle,
    clip: &mut LiveClipboard,
) -> anyhow::Result<()> {
    if !accessibility_trusted() {
        anyhow::bail!("Accessibility not trusted; no safe live paste method");
    }
    if let Ok(Some(())) = ax_inject::try_inject(text) {
        return Ok(());
    }
    // Tier 2: clipboard + native Cmd+V (explicit Command flag).
    let v_keycode = dispatch_native(app, synthetic_keys::resolve_v_keycode)?;
    if !clip.used && crate::settings::load().restore_clipboard {
        clip.snapshot = dispatch_native(app, clipboard::native::snapshot).ok();
    }
    clip.used = true;
    let owned = text.to_string();
    dispatch_native(app, move || clipboard::native::write_text(&owned))?;
    if let Some(snapshot) = clip.snapshot.as_mut() {
        // Guard against our own write, not just external changes.
        if let Ok(cc) = dispatch_native(app, clipboard::native::current_change_count) {
            snapshot.change_count = cc;
        }
    }
    synthetic_keys::post_cmd_v_native(v_keycode)?;
    // Give the target app time to read the pasteboard before the next write.
    std::thread::sleep(std::time::Duration::from_millis(150));
    Ok(())
}

/// Restore the user's clipboard once, at the end of a live-paste job.
#[cfg(target_os = "macos")]
pub fn live_restore(app: &tauri::AppHandle, clip: &mut LiveClipboard) {
    if !clip.used {
        return;
    }
    // Same grace period as the normal Tier 2 path: slow apps read late.
    std::thread::sleep(std::time::Duration::from_millis(800));
    if let Some(snapshot) = clip.snapshot.take() {
        match dispatch_native(app, move || {
            clipboard::native::restore_if_untouched(&snapshot)
        }) {
            Ok(true) => tracing::info!("[live-paste] clipboard restored"),
            Ok(false) => tracing::warn!("[live-paste] clipboard changed, restore skipped"),
            Err(e) => tracing::warn!("[live-paste] clipboard restore error: {e}"),
        }
    }
}

/// Frontmost app, queried on the main thread (NSWorkspace requirement).
#[cfg(target_os = "macos")]
pub fn frontmost_app_on_main(app: &tauri::AppHandle) -> Option<String> {
    dispatch_native(app, || Ok(frontmost_app())).ok().flatten()
}

#[cfg(not(target_os = "macos"))]
#[derive(Default)]
pub struct LiveClipboard;

#[cfg(not(target_os = "macos"))]
pub fn paste_live(
    _text: &str,
    _app: &tauri::AppHandle,
    _clip: &mut LiveClipboard,
) -> anyhow::Result<()> {
    anyhow::bail!("live paste is only supported on macOS")
}

#[cfg(not(target_os = "macos"))]
pub fn live_restore(_app: &tauri::AppHandle, _clip: &mut LiveClipboard) {}

#[cfg(not(target_os = "macos"))]
pub fn frontmost_app_on_main(_app: &tauri::AppHandle) -> Option<String> {
    None
}

/// Send Cmd+V: native CGEventPost when `native_paste_keystroke` is on (falling
/// back to osascript on any error), osascript otherwise.
#[cfg(target_os = "macos")]
fn send_cmd_v(app: &tauri::AppHandle) {
    if synthetic_keys::should_try_native(crate::settings::load().native_paste_keystroke) {
        // TIS keyboard-layout APIs must run on the main thread.
        let result = dispatch_native(app, synthetic_keys::resolve_v_keycode)
            .and_then(synthetic_keys::post_cmd_v_native);
        match result {
            Ok(()) => return,
            Err(e) => {
                tracing::warn!("[paste] native Cmd+V failed, falling back to osascript: {e}")
            }
        }
    }
    synthetic_keys::post_cmd_v();
}

#[cfg(target_os = "macos")]
fn accessibility_trusted() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    unsafe { AXIsProcessTrusted() }
}

#[cfg(target_os = "windows")]
pub fn paste(text: &str, _app: &tauri::AppHandle) -> anyhow::Result<bool> {
    win_paste::paste(text)
}

#[cfg(target_os = "linux")]
pub fn paste(text: &str, _app: &tauri::AppHandle) -> anyhow::Result<bool> {
    legacy::paste(text)
}
