//! Windows + Linux/X11 push-to-talk via `rdev`.
//!
//! `rdev::listen` installs a global keyboard hook (Win32 `SetWindowsHookEx`
//! on Windows, X11 `XRecord` on Linux) and invokes the supplied callback
//! for every key event system-wide. We translate `KeyPress` / `KeyRelease`
//! against the configured hotkey into `ptt_down` / `ptt_up`.
//!
//! Wayland: `rdev` only supports X11. If `XDG_SESSION_TYPE=wayland` is set
//! we do NOT call `rdev::listen` (it would either crash or silently fail
//! to receive events). Instead we emit a `ui-error` so the frontend can
//! surface a clear "Wayland not supported" message.

use super::dictation::{ptt_down, ptt_up};
use super::effects::{emit_critical, UiError};
use super::Controller;
use crate::recorder::Recorder;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{tray::TrayIcon, AppHandle};

/// True once the rdev listener thread has started; cleared if it exits.
static LISTENER_ALIVE: AtomicBool = AtomicBool::new(false);

pub fn accessibility_trusted() -> bool {
    // Windows: no equivalent permission gate — global hooks just work.
    // Linux/X11: same. Linux/Wayland: we explicitly mark unsupported in
    // `spawn`, but there is no per-process trust bit to consult; return
    // `false` only when we know we cannot bind at all.
    #[cfg(target_os = "linux")]
    {
        if is_wayland() {
            return false;
        }
    }
    true
}

#[cfg(target_os = "linux")]
fn is_wayland() -> bool {
    std::env::var("XDG_SESSION_TYPE")
        .map(|v| v.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false)
}

/// Map config key names (shared with the Settings UI) to `rdev::Key` variants.
///
/// macOS uses Right Option (⌥) as the canonical PTT key; on Windows that maps
/// to VK_RMENU (`Key::AltGr`), which many US-layout keyboards lack as a
/// distinct physical key. Windows defaults to Right Control instead — see
/// `HotkeyConfig::default` and `migrate_platform_defaults`.
fn key_for_name(name: &str) -> Option<rdev::Key> {
    use rdev::Key;
    match name {
        "left_control" => Some(Key::ControlLeft),
        "right_control" => Some(Key::ControlRight),
        "left_command" => Some(Key::MetaLeft),
        "right_command" => Some(Key::MetaRight),
        "left_shift" => Some(Key::ShiftLeft),
        "right_shift" => Some(Key::ShiftRight),
        // Option (macOS) ≡ Alt (Win/X11). Left vs right are distinct VK codes.
        "left_option" => Some(Key::Alt),
        "right_option" => Some(Key::AltGr),
        "numpad_enter" => Some(Key::KpReturn),
        "numpad_0" => Some(Key::Kp0),
        "numpad_decimal" => Some(Key::KpDelete),
        "numpad_add" => Some(Key::KpPlus),
        "numpad_subtract" => Some(Key::KpMinus),
        "numpad_multiply" => Some(Key::KpMultiply),
        unknown => {
            tracing::warn!(
                "[hotkey] unknown hotkey key {:?} — no rdev mapping",
                unknown
            );
            None
        }
    }
}

pub fn spawn(
    recorder: Arc<Recorder>,
    tray_icon: TrayIcon,
    app: AppHandle,
    hotkey_state: Arc<parking_lot::RwLock<crate::settings::HotkeyConfig>>,
) {
    // Wayland fast-fail: emit a clear ui-error and return without binding.
    #[cfg(target_os = "linux")]
    {
        if is_wayland() {
            let app_for_emit = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(1200));
                emit_critical(
                    &app_for_emit,
                    "ui-error",
                    UiError {
                        kind: "hotkey-unsupported",
                        message: "Push-to-talk on Linux requires X11. \
                            Wayland sessions are not supported. Log out and pick \
                            an X11 / Xorg session from your display manager."
                            .to_string(),
                        recoverable: false,
                    },
                );
            });
            tracing::error!(
                "[hotkey] Wayland session detected — global push-to-talk hook \
                is not available on Wayland."
            );
            return;
        }
    }

    // Clone an app handle for the failure path before moving `app` into
    // the listener closure.
    let app_for_error = app.clone();

    std::thread::spawn(move || {
        {
            let hk = hotkey_state.read();
            tracing::info!(
                "[hotkey] rdev listener starting — key={} mode={}",
                hk.key,
                hk.mode
            );
            LISTENER_ALIVE.store(true, Ordering::Release);
        }

        // Track the current logical hotkey state so we don't double-fire on
        // OS auto-repeat (Windows in particular re-emits KeyPress while the
        // key is held). `rdev` does not deduplicate.
        let down = Arc::new(AtomicBool::new(false));

        // The `rdev::listen` callback is `Fn + 'static + Send`, owns
        // everything it captures, and runs on the listener thread. All
        // heavy work is delegated to `ptt_down` / `ptt_up`, which
        // already spawn worker threads internally.
        let recorder = recorder;
        let tray_icon = tray_icon;
        let app = app;
        let hotkey_state = hotkey_state;
        let down_for_cb = down.clone();
        let app_for_error = app_for_error;

        let result = rdev::listen(move |event: rdev::Event| {
            // Read current config under RwLock — nanoseconds, uncontended.
            let (target_key, controller, cancel_on_esc, cancel_on_hold) = {
                let hk = hotkey_state.read();
                (
                    key_for_name(&hk.key),
                    Controller::from_mode(&hk.mode, &recorder, &tray_icon, &app),
                    hk.cancel_on_esc,
                    hk.cancel_on_hold,
                )
            };
            let Some(target_key) = target_key else {
                return;
            };

            // Escape → cancel any in-flight recording.
            if let rdev::EventType::KeyPress(rdev::Key::Escape) = event.event_type {
                if cancel_on_esc {
                    controller.cancel_if_busy();
                    return;
                }
            }

            match event.event_type {
                rdev::EventType::KeyPress(key) if key == target_key => {
                    let was_down = down_for_cb.swap(true, Ordering::AcqRel);
                    if was_down {
                        return;
                    }
                    if cancel_on_hold {
                        controller.arm_hold_cancel_if_busy();
                    }
                    controller.press();
                }
                rdev::EventType::KeyRelease(key) if key == target_key => {
                    let was_down = down_for_cb.swap(false, Ordering::AcqRel);
                    if !was_down {
                        return;
                    }
                    controller.release();
                }
                _ => {}
            }
        });

        if let Err(e) = result {
            LISTENER_ALIVE.store(false, Ordering::Release);
            tracing::error!("[hotkey] rdev::listen failed: {:?}", e);
            let _ = down; // closure consumed `down_for_cb`; avoid unused warning
                          // Surface to UI via the cloned-outside-thread `app_for_error`.
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(1200));
                emit_critical(
                    &app_for_error,
                    "ui-error",
                    UiError {
                        kind: "hotkey-bind-failed",
                        message: "Push-to-talk hotkey could not be bound. Restart Turbo Talk and \
                            try again."
                            .to_string(),
                        recoverable: true,
                    },
                );
            });
        }
    });
}

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub struct HotkeyProbe {
    pub method: String,
    pub listener_alive: bool,
    #[cfg(target_os = "linux")]
    pub wayland_detected: bool,
    pub accessibility_trusted: bool,
}

pub fn diagnostic_probe() -> HotkeyProbe {
    let method = "rdev XRecord".to_string();
    #[cfg(target_os = "linux")]
    let wayland_detected = std::env::var("XDG_SESSION_TYPE")
        .map(|v| v.eq_ignore_ascii_case("wayland"))
        .unwrap_or(false);

    HotkeyProbe {
        method,
        listener_alive: LISTENER_ALIVE.load(Ordering::Acquire),
        #[cfg(target_os = "linux")]
        wayland_detected,
        accessibility_trusted: accessibility_trusted(),
    }
}

pub fn update_hotkey_vk(_key_name: &str, _cancel_on_esc: bool, _cancel_on_hold: bool) {
    // Linux/X11 updates hotkey atomics inside its own rdev listener.
    // This is a no-op stub for cross-platform API compatibility.
}
