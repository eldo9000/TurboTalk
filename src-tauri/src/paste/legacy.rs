// Linux/X11 paste (arboard + enigo) and `frontmost_app()`, which hotkey.rs uses.
// macOS paste lives in mod.rs (tiered); Windows in win_paste.rs.

// Platform notes
// ──────────────
// Linux/X11: `paste()` below (arboard + enigo Ctrl+V). Wayland returns an
// "unsupported platform" error that the UI banner greps for.
// macOS/Windows: handled by the tiered paths in mod.rs / win_paste.rs.
// `frontmost_app()` uses NSWorkspace via objc2 and is main-thread only: it
// returns None from background threads. Callers treat None as "unknown".
//
// Focused-app policy: paste targets whichever app is frontmost when Cmd+V is
// sent, not the one frontmost at recording start. `hotkey.rs` compares
// `frontmost_app()` at start and at paste (best effort, main thread only) and
// emits `focus-changed-before-paste` on a mismatch; paste is never blocked on
// it (see ARCHITECTURE.md "Paste Target Policy").

/// Best-effort frontmost application identifier on macOS. Returns `None` if
/// the native NSWorkspace query fails for any reason. Callers must treat
/// `None` as "unknown" and never block paste on it.
///
/// Uses `NSWorkspace.sharedWorkspace.frontmostApplication.localizedName`
/// via the `objc2` crate — a sub-millisecond native call.
/// The process name is sufficient for focus-change observability.
///
/// NSWorkspace requires the main thread. Returns None if called from a
/// background thread (which happens during dictation — ptt_up spawns
/// the paste worker on a background thread).
#[cfg(target_os = "macos")]
pub fn frontmost_app() -> Option<String> {
    use objc2::msg_send;
    use objc2::runtime::AnyObject;

    // NSWorkspace is an AppKit class — must be on the main thread.
    #[link(name = "System", kind = "dylib")]
    extern "C" {
        fn pthread_main_np() -> i32;
    }
    if unsafe { pthread_main_np() == 0 } {
        return None;
    }

    unsafe {
        let workspace: *mut AnyObject = msg_send![objc2::class!(NSWorkspace), sharedWorkspace];
        if workspace.is_null() {
            return None;
        }
        let frontmost: *mut AnyObject = msg_send![workspace, frontmostApplication];
        if frontmost.is_null() {
            return None;
        }
        let name: *mut AnyObject = msg_send![frontmost, localizedName];
        if name.is_null() {
            return None;
        }
        let utf8: *const std::os::raw::c_char = msg_send![name, UTF8String];
        if utf8.is_null() {
            return None;
        }
        let c_str = std::ffi::CStr::from_ptr(utf8);
        Some(c_str.to_string_lossy().into_owned())
    }
}

#[cfg(windows)]
pub fn frontmost_app() -> Option<String> {
    super::win_focus::foreground_pid().map(|pid| format!("pid:{pid}"))
}

/// Linux stub. Logs a one-line warning the first time it is called so
/// the operator sees an honest signal in the log, then always returns `None`.
/// Callers already treat `None` as "unknown" and never block paste on it.
#[cfg(target_os = "linux")]
pub fn frontmost_app() -> Option<String> {
    use std::sync::atomic::{AtomicBool, Ordering};
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!("[paste] frontmost_app() called on unsupported platform — returning None");
    }
    None
}

/// Linux/X11 paste implementation.
///
/// Writes `text` to the system clipboard via `arboard`, synthesizes a native
/// `Ctrl+V` via `enigo`, then restores the prior clipboard contents. The
/// 50 ms / 150 ms sleeps mirror the macOS branch. Always returns `Ok(true)`
/// — AX-based miss detection is not available on non-macOS platforms.
///
/// Wayland is not supported in the beta — under `XDG_SESSION_TYPE=wayland`
/// we return an error containing the literal substring `unsupported platform`
/// (the test in this file and the UI banner both grep for that token).
#[cfg(target_os = "linux")]
pub fn paste(text: &str) -> anyhow::Result<bool> {
    use arboard::Clipboard;
    use enigo::{Direction, Enigo, Key, Keyboard, Settings};

    // Wayland detection (Linux only). On Windows this env var is unset, so the
    // check is a no-op.
    #[cfg(target_os = "linux")]
    {
        if let Ok(session) = std::env::var("XDG_SESSION_TYPE") {
            if session.eq_ignore_ascii_case("wayland") {
                tracing::warn!(
                    "[paste] XDG_SESSION_TYPE=wayland — paste injection not supported in beta"
                );
                anyhow::bail!(
                    "unsupported platform: paste under Wayland is not supported in this beta"
                );
            }
        }
    }

    let mut cb = Clipboard::new()?;
    let prior = cb.get_text().ok();

    cb.set_text(text)?;

    // Small delay so the clipboard write is visible to the target app.
    std::thread::sleep(std::time::Duration::from_millis(50));

    let mut enigo =
        Enigo::new(&Settings::default()).map_err(|e| anyhow::anyhow!("enigo init failed: {e}"))?;

    enigo
        .key(Key::Control, Direction::Press)
        .map_err(|e| anyhow::anyhow!("enigo Ctrl press failed: {e}"))?;
    let click_res = enigo.key(Key::Unicode('v'), Direction::Click);
    // Always release Ctrl even if the 'v' click failed — don't leave modifier stuck.
    let release_res = enigo.key(Key::Control, Direction::Release);

    click_res.map_err(|e| anyhow::anyhow!("enigo 'v' click failed: {e}"))?;
    release_res.map_err(|e| anyhow::anyhow!("enigo Ctrl release failed: {e}"))?;

    // Restore prior clipboard after a short delay so Ctrl+V has time to land.
    std::thread::sleep(std::time::Duration::from_millis(150));
    if let Some(prev) = prior {
        let _ = cb.set_text(prev);
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `frontmost_app` must never panic and must always return a value of the
    /// declared type. On Linux the result is always `None`; on
    /// macOS in CI it may be `None` (no graphical session) or `Some(name)`.
    /// Either is acceptable — we just verify the call doesn't blow up.
    #[test]
    fn frontmost_app_does_not_panic() {
        let _ = frontmost_app();
    }

    /// Under Linux/Wayland, `paste()` must return an error whose message
    /// contains the literal string `unsupported platform` — the UI banner
    /// relies on that token. We force-set `XDG_SESSION_TYPE=wayland` for
    /// the duration of the test so the runtime detection branch fires.
    ///
    /// Note: env vars are process-wide. This test sets and restores
    /// `XDG_SESSION_TYPE` around the call. It runs only on Linux because
    /// the Wayland code path is gated to that target.
    #[cfg(target_os = "linux")]
    #[test]
    fn paste_returns_unsupported_platform_under_wayland() {
        let prior = std::env::var("XDG_SESSION_TYPE").ok();
        std::env::set_var("XDG_SESSION_TYPE", "wayland");

        let err = paste("hello").unwrap_err();
        let msg = err.to_string();

        // Restore env var before asserting so a panic doesn't pollute the
        // process for other tests.
        match prior {
            Some(v) => std::env::set_var("XDG_SESSION_TYPE", v),
            None => std::env::remove_var("XDG_SESSION_TYPE"),
        }

        assert!(
            msg.contains("unsupported platform"),
            "expected 'unsupported platform' in error, got: {msg}"
        );
    }
}
