// Push-to-talk hotkey binding.
//
// Architecture:
//   - `macos` / `linux` / `win32` — raw platform key-event sources (CGEventTap +
//     IOHIDManager, rdev, WH_KEYBOARD_LL). Each constructs a `Controller` once
//     per event and calls `.press()` / `.release()`.
//   - `controllers` — mode-specific lifecycle rules (hold / toggle / auto).
//   - `lifecycle` — dictation state: cancel epochs, in-flight guards,
//     ptt-up suppression, hold-to-cancel timers, `trigger_cancel`.
//   - `dictation` — the engine: `ptt_down`, `ptt_up`, paste and teardown.
//   - `effects` — chimes, UI event emission, thread priority.
//
// Public surface preserved by every branch:
//   - `pub fn spawn(recorder, tray_icon, app, hotkey_state)` — the only
//     entry point `lib.rs::run` calls into.
//   - `pub fn accessibility_trusted() -> bool` — used by the onboarding
//     readiness gate.

mod controllers;
mod dictation;
mod effects;
mod lifecycle;
pub(crate) mod live_paste;

use controllers::Controller;
pub(crate) use effects::{play_chime, ChimeEvent};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod win32;

#[cfg(target_os = "linux")]
pub use linux::{
    accessibility_trusted, diagnostic_probe, iohid_listener_running, spawn, update_hotkey_vk,
    HotkeyProbe,
};
#[cfg(target_os = "macos")]
pub use macos::{
    accessibility_trusted, diagnostic_probe, iohid_listener_running, spawn, update_hotkey_vk,
    HotkeyProbe,
};
#[cfg(target_os = "windows")]
pub use win32::{
    accessibility_trusted, diagnostic_probe, iohid_listener_running, spawn, update_hotkey_vk,
    HotkeyProbe,
};

/// Programmatically start a recording — same path as the physical PTT down stroke.
/// Safe to call from any thread; spawns its own worker internally.
pub fn trigger_start(
    recorder: &std::sync::Arc<crate::recorder::Recorder>,
    tray_icon: &tauri::tray::TrayIcon,
    app: &tauri::AppHandle,
) {
    dictation::ptt_down(recorder, tray_icon, app);
}

/// Programmatically stop a recording and kick off transcription — same path as
/// the physical PTT up stroke. Safe to call from any thread.
pub fn trigger_stop(
    recorder: &std::sync::Arc<crate::recorder::Recorder>,
    tray_icon: &tauri::tray::TrayIcon,
    app: &tauri::AppHandle,
) {
    dictation::ptt_up(recorder, tray_icon, app);
}

/// Auto-stop at the maximum recording duration: run the normal stop path so
/// the captured audio is transcribed and pasted. In hold/auto modes the user
/// is likely still holding the key, so arm one suppression slot so the
/// eventual key-up no-ops instead of hitting IllegalTransition.
pub fn trigger_stop_max_duration(
    recorder: &std::sync::Arc<crate::recorder::Recorder>,
    tray_icon: &tauri::tray::TrayIcon,
    app: &tauri::AppHandle,
) {
    use tauri::Manager;
    let mode = app.state::<crate::HotkeyState>().read().mode.clone();
    if mode == "hold" || mode == "auto" {
        lifecycle::arm_ptt_up_suppression();
    }
    dictation::ptt_up_impl(recorder, tray_icon, app, true);
}

/// Cancel an in-flight recording from anywhere (tray click, IPC command, the
/// internal Esc / tap-to-cancel hotkey paths). Idempotent — a Ready recorder
/// is left alone. Safe to call from any thread.
///
/// Pure cancel: callers who know a matching `ptt_up` is on its way (hold
/// mode + key still held) should call `arm_ptt_up_suppression` first so the
/// upcoming `ptt_up` no-ops instead of cascading into `CANCEL_PENDING`.
pub fn trigger_cancel(
    recorder: &std::sync::Arc<crate::recorder::Recorder>,
    tray_icon: &tauri::tray::TrayIcon,
    app: &tauri::AppHandle,
) {
    lifecycle::trigger_cancel(recorder, tray_icon, app);
}

/// Arm one `ptt_up` suppression slot. Use before `trigger_cancel` when the
/// caller knows the matching key release will dispatch `ptt_up` (hold mode +
/// recorder currently in `Recording`). In toggle mode releases are no-ops, so
/// arming would just swallow the user's next intentional press-to-stop.
pub fn arm_ptt_up_suppression() {
    lifecycle::arm_ptt_up_suppression();
}
