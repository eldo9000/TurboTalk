//! Controller layer: mode-specific (hold / toggle / auto) press and release rules.

use super::dictation::{ptt_down, ptt_up};
use super::lifecycle::{
    arm_hold_cancel, arm_ptt_up_suppression, disarm_hold_cancel, now_ms, should_arm_hold_cancel,
    trigger_cancel, CANCEL_ARMING, LAST_RECORDING_START_MS,
};

// ── Controller layer ───────────────────────────────────────────────────
//
// HoldController and ToggleController each own their mode-specific
// lifecycle rules. Both call into the shared engine (`dictation` / `lifecycle`) for
// the actual record / transcribe / cleanup / paste work.

/// Unified dispatch enum — constructed once per event by platform code.
// AutoController embeds a Hold and a Toggle controller; one Controller is
// built per key event and dropped immediately, so the size gap is harmless.
#[allow(clippy::large_enum_variant)]
pub(super) enum Controller {
    Hold(HoldController),
    Toggle(ToggleController),
    Auto(AutoController),
}

impl Controller {
    pub fn from_mode(
        mode: &str,
        recorder: &std::sync::Arc<crate::recorder::Recorder>,
        tray_icon: &tauri::tray::TrayIcon,
        app: &tauri::AppHandle,
    ) -> Self {
        match mode {
            "toggle" => Self::Toggle(ToggleController::new(recorder, tray_icon, app)),
            "auto" => Self::Auto(AutoController::new(recorder, tray_icon, app)),
            _ => Self::Hold(HoldController::new(recorder, tray_icon, app)),
        }
    }

    pub fn press(&self) {
        match self {
            Self::Hold(c) => c.press(),
            Self::Toggle(c) => c.press(),
            Self::Auto(c) => c.press(),
        }
    }

    pub fn release(&self) {
        match self {
            Self::Hold(c) => c.release(),
            Self::Toggle(c) => c.release(),
            Self::Auto(c) => c.release(),
        }
    }

    /// Arm hold-to-cancel if the recorder is busy. Does nothing otherwise.
    /// Only HoldController also arms ptt_up suppression; Toggle and Auto do not.
    pub fn arm_hold_cancel_if_busy(&self) {
        match self {
            Self::Hold(c) => c.arm_hold_cancel_if_busy(),
            Self::Toggle(c) => c.arm_hold_cancel_if_busy(),
            Self::Auto(c) => c.arm_hold_cancel_if_busy(),
        }
    }

    /// Cancel any in-flight recording (Escape, tray click, IPC).
    pub fn cancel_if_busy(&self) {
        match self {
            Self::Hold(c) => c.cancel_if_busy(),
            Self::Toggle(c) => c.cancel_if_busy(),
            Self::Auto(c) => c.cancel_if_busy(),
        }
    }
}

/// Hold-mode controller — press starts recording, release stops.
/// Simple press / release semantics with hold-to-cancel support.
pub(super) struct HoldController {
    recorder: std::sync::Arc<crate::recorder::Recorder>,
    tray_icon: tauri::tray::TrayIcon,
    app: tauri::AppHandle,
}

impl HoldController {
    fn new(
        recorder: &std::sync::Arc<crate::recorder::Recorder>,
        tray_icon: &tauri::tray::TrayIcon,
        app: &tauri::AppHandle,
    ) -> Self {
        Self {
            recorder: recorder.clone(),
            tray_icon: tray_icon.clone(),
            app: app.clone(),
        }
    }

    /// Press the PTT key — always starts recording (or queues a start).
    pub fn press(&self) {
        ptt_down(&self.recorder, &self.tray_icon, &self.app);
    }

    /// Release the PTT key — always stops and processes transcription.
    pub fn release(&self) {
        disarm_hold_cancel();
        ptt_up(&self.recorder, &self.tray_icon, &self.app);
    }

    /// Arm hold-to-cancel if recorder is busy. Arms ptt_up suppression
    /// because key-release is always on its way in hold mode.
    pub fn arm_hold_cancel_if_busy(&self) {
        if should_arm_hold_cancel(&self.recorder) {
            arm_ptt_up_suppression();
            arm_hold_cancel(&self.recorder, &self.tray_icon, &self.app);
        }
    }

    /// Cancel any in-flight recording. Arms ptt_up suppression.
    pub fn cancel_if_busy(&self) {
        if self.recorder.state().is_busy() {
            arm_ptt_up_suppression();
            trigger_cancel(&self.recorder, &self.tray_icon, &self.app);
        }
    }
}

/// Toggle-mode controller — press toggles recording on / off.
/// Has its own arming-cancel and debounce logic; release is a no-op.
pub(super) struct ToggleController {
    recorder: std::sync::Arc<crate::recorder::Recorder>,
    tray_icon: tauri::tray::TrayIcon,
    app: tauri::AppHandle,
}

impl ToggleController {
    fn new(
        recorder: &std::sync::Arc<crate::recorder::Recorder>,
        tray_icon: &tauri::tray::TrayIcon,
        app: &tauri::AppHandle,
    ) -> Self {
        Self {
            recorder: recorder.clone(),
            tray_icon: tray_icon.clone(),
            app: app.clone(),
        }
    }

    /// Press the PTT key — toggles recording on / off.
    /// Includes 300 ms debounce and arming-cancel for warmup.
    pub fn press(&self) {
        if self.recorder.is_recording() {
            // Debounce: ignore stop within 300 ms of start. CGEventTap + IOHID
            // can both fire for the same physical press — without this guard the
            // second event would immediately stop the recording.
            let elapsed_ms = now_ms()
                .saturating_sub(LAST_RECORDING_START_MS.load(std::sync::atomic::Ordering::Acquire));
            if elapsed_ms < 300 {
                crate::diagnostic_log::emergency_trace(format!(
                    "[ptt_up] ignored toggle debounce elapsed_ms={elapsed_ms}"
                ));
                tracing::warn!(
                    "[hotkey] ignored toggle stop {} ms after start (duplicate event debounce)",
                    elapsed_ms
                );
                return;
            }
            ptt_up(&self.recorder, &self.tray_icon, &self.app);
        } else {
            // Cancel arming: if whisper-server is still loading from a prior
            // press, treat this as cancel. There is no key-up in toggle mode so
            // CANCEL_PENDING is never set — CANCEL_ARMING signals the poll loop.
            if crate::transcribe::prewarm_in_flight() {
                crate::diagnostic_log::emergency_trace(
                    "[ptt_down] cancel arming prewarm_in_flight",
                );
                tracing::info!(
                    "[hotkey] arm cancelled — user pressed again during warmup (toggle mode)"
                );
                CANCEL_ARMING.store(true, std::sync::atomic::Ordering::Release);
                return;
            }
            ptt_down(&self.recorder, &self.tray_icon, &self.app);
        }
    }

    /// Release is a no-op in toggle mode.
    pub fn release(&self) {
        disarm_hold_cancel();
    }

    /// Arm hold-to-cancel if recorder is busy. Does NOT arm ptt_up
    /// suppression because key-release is a no-op in toggle mode.
    pub fn arm_hold_cancel_if_busy(&self) {
        if should_arm_hold_cancel(&self.recorder) {
            arm_hold_cancel(&self.recorder, &self.tray_icon, &self.app);
        }
    }

    /// Cancel any in-flight recording. Does NOT arm ptt_up suppression.
    pub fn cancel_if_busy(&self) {
        if self.recorder.state().is_busy() {
            trigger_cancel(&self.recorder, &self.tray_icon, &self.app);
        }
    }
}

/// Auto-mode controller — hybrid: quick tap toggles, long hold acts as PTT.
///
/// Delegates to the existing Hold and Toggle controllers based on press
/// duration:
///
/// | Action | State | Delegate | Effect |
/// |---|---|---|---|
/// | Press | Idle | `Hold::press` | Start recording |
/// | Release < threshold | Idle→Recording | `Toggle::release` | No-op — continue hands-free |
/// | Release ≥ threshold | Idle→Recording | `Hold::release` | Stop (PTT) |
/// | Press | Recording | `Toggle::press` | Stop (toggle) |
/// | Release | Any | `Hold::release` if held; else no-op | Stop or continue |
///
/// The threshold defaults to 400 ms and is configurable via
/// `HotkeyConfig::auto_tap_threshold_ms`.
pub(super) struct AutoController {
    hold: HoldController,
    toggle: ToggleController,
}

/// The controller is rebuilt for each platform input event, so the press time
/// must live outside the short-lived controller to survive key-down → key-up.
static AUTO_PRESS_TIME_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static AUTO_PRESS_WAS_BUSY: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

impl AutoController {
    fn new(
        recorder: &std::sync::Arc<crate::recorder::Recorder>,
        tray_icon: &tauri::tray::TrayIcon,
        app: &tauri::AppHandle,
    ) -> Self {
        Self {
            hold: HoldController::new(recorder, tray_icon, app),
            toggle: ToggleController::new(recorder, tray_icon, app),
        }
    }

    pub fn press(&self) {
        let was_busy = self.hold.recorder.state().is_busy();
        AUTO_PRESS_WAS_BUSY.store(was_busy, std::sync::atomic::Ordering::Release);
        let now = now_ms();
        AUTO_PRESS_TIME_MS.store(now, std::sync::atomic::Ordering::Release);

        if was_busy {
            // A second press needs to remain held long enough to distinguish a
            // toggle-stop tap from the configured hold-to-cancel gesture.
            tracing::info!(
                "[auto] press while busy -> waiting for tap/cancel decision timestamp_ms={now}"
            );
        } else {
            // Idle — start recording.
            tracing::info!("[auto] press idle timestamp_ms={now}");
            self.hold.press();
        }
    }

    pub fn release(&self) {
        // Reload threshold from settings (may have been changed at runtime).
        let cfg = crate::settings::load();
        let threshold = cfg.hotkey.auto_tap_threshold_ms;
        let elapsed =
            now_ms().saturating_sub(AUTO_PRESS_TIME_MS.load(std::sync::atomic::Ordering::Acquire));
        let was_busy = AUTO_PRESS_WAS_BUSY.swap(false, std::sync::atomic::Ordering::AcqRel);

        if was_busy {
            if elapsed < threshold {
                tracing::info!(
                    "[auto] busy release elapsed_ms={elapsed} threshold_ms={threshold} -> toggle stop"
                );
                disarm_hold_cancel();
                self.toggle.press();
            } else if self.hold.recorder.state().is_busy() {
                tracing::info!(
                    "[auto] busy release elapsed_ms={elapsed} threshold_ms={threshold} -> stop/cancel"
                );
                self.hold.release();
            } else {
                // Hold-cancel already moved the recorder out of its busy state.
                disarm_hold_cancel();
                tracing::info!("[auto] busy release after hold-cancel -> ignored");
            }
            return;
        }

        if elapsed < threshold {
            // Quick tap — recording continues hands-free (toggle-style).
            tracing::info!(
                "[auto] release elapsed_ms={elapsed} threshold_ms={threshold} -> keep recording"
            );
            self.toggle.release();
        } else {
            // Long hold — stop on release (hold-style).
            tracing::info!(
                "[auto] release elapsed_ms={elapsed} threshold_ms={threshold} -> stop recording"
            );
            self.hold.release();
        }
    }

    /// Arm hold-to-cancel if busy. Unlike Hold mode this does NOT arm ptt_up
    /// suppression (only the cancel timer is armed).
    pub fn arm_hold_cancel_if_busy(&self) {
        if should_arm_hold_cancel(&self.hold.recorder) {
            arm_hold_cancel(&self.hold.recorder, &self.hold.tray_icon, &self.hold.app);
        }
    }

    /// Cancel any in-flight recording. Arms ptt_up suppression like Hold.
    pub fn cancel_if_busy(&self) {
        if self.hold.recorder.state().is_busy() {
            arm_ptt_up_suppression();
            trigger_cancel(&self.hold.recorder, &self.hold.tray_icon, &self.hold.app);
        }
    }
}

#[cfg(test)]
mod tests {
    // Controller architecture is validated by compilation and integration
    // testing (the full dictation loop). Isolated unit testing of the
    // HoldController / ToggleController dispatch requires constructed
    // Arc<Recorder> / TrayIcon / AppHandle arguments, which are not
    // available in a unit-test context without heavy mocking infrastructure.
    //
    // Key contracts verified at runtime:
    //   - HoldController::press → ptt_down   (always start)
    //   - HoldController::release → ptt_up   (always stop)
    //   - ToggleController::press → toggles start/stop
    //   - ToggleController::release → noop
    //   - arm_hold_cancel_if_busy arms suppression only for HoldController
    //   - cancel_if_busy arms suppression only for HoldController
}
