//! Dictation lifecycle state: the global atomics (cancel epochs, in-flight
//! guards, ptt-up suppression), hold-to-cancel timers and `trigger_cancel`.

use super::effects::{emit_critical, play_chime, resume_media_if_enabled, ChimeEvent};
use crate::recorder::Recorder;
use crate::tray::{self, TrayState};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use tauri::{tray::TrayIcon, AppHandle};

/// Set by `ptt_up` when `rec.stop()` fails because the recorder wasn't
/// Recording yet (key-up thread won the scheduler over key-down thread in
/// hold mode). `ptt_down` checks this immediately after `rec.start()` and
/// cancels the recording instead of showing the overlay, preventing the
/// "quick tap → overlay stuck forever" bug.
pub(super) static CANCEL_PENDING: AtomicBool = AtomicBool::new(false);

/// Epoch millis when the current recording was accepted. Used as a short
/// toggle-mode debounce so duplicate HID/CG paths cannot immediately turn
/// one physical press into start→stop.
pub(super) static LAST_RECORDING_START_MS: AtomicU64 = AtomicU64::new(0);

/// True while a key-down worker is arming or starting a recording. A quick
/// hold-mode key-up may arrive while this is true and request cancellation;
/// a stray key-up while idle must not poison the next start.
pub(super) static START_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// Set by a second `ptt_down` press arriving during toggle-mode arming
/// (while `START_IN_FLIGHT` is true and prewarm is in flight). The poll
/// loop reads this to cancel the arming tile. Hold mode cancels via
/// key-up → `CANCEL_PENDING`; toggle has no key-up, so this flag gives
/// the user an explicit "press again during warmup = cancel" path.
/// Set by ToggleController when the user presses again during warmup.
/// Read by the shared engine's polling loop (`ptt_down`) to cancel arming.
/// Hold mode uses key-up → CANCEL_PENDING instead.
pub(super) static CANCEL_ARMING: AtomicBool = AtomicBool::new(false);

pub(super) struct StartInFlightGuard;

impl Drop for StartInFlightGuard {
    fn drop(&mut self) {
        START_IN_FLIGHT.store(false, Ordering::Release);
    }
}

/// Number of pending `ptt_up` invocations that should be silently
/// swallowed. The cancel paths (Esc, hold-to-cancel, IPC, tray) increment
/// this so the matching key-up no-ops instead of cascading into
/// IllegalTransition / CANCEL_PENDING. Counter, not flag, in case multiple
/// cancel signals stack before the user releases.
pub(super) static SUPPRESS_PTT_UP_COUNT: AtomicU32 = AtomicU32::new(0);

/// Add one to `SUPPRESS_PTT_UP_COUNT`. Call from the listener thread
/// after suppressing a record-key down dispatch so the matching key-up
/// is no-op'd by `ptt_up` instead of falling into the IllegalTransition
/// path and arming `CANCEL_PENDING` for the next press.
pub(super) fn arm_ptt_up_suppression() {
    SUPPRESS_PTT_UP_COUNT.fetch_add(1, Ordering::Release);
}

/// Atomically decrement-if-positive. Returns true if a suppression slot
/// was consumed (caller should treat the current `ptt_up` as a no-op).
pub(super) fn try_consume_ptt_up_suppression() -> bool {
    SUPPRESS_PTT_UP_COUNT
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |v| {
            if v > 0 {
                Some(v - 1)
            } else {
                None
            }
        })
        .is_ok()
}

/// Monotonically-increasing identifier attached to every accepted dictation
/// job. Incremented exactly once per successful `recorder.start()` so that
/// backend logs and frontend `dictation-stage` events for a single press all
/// carry the same `job_id`. Wraps after ~1.8e19 jobs — i.e. never.
pub(super) static JOB_ID: AtomicU64 = AtomicU64::new(0);

/// Allocate the next `job_id`. First call returns 1.
pub(super) fn next_job_id() -> u64 {
    JOB_ID.fetch_add(1, Ordering::Relaxed) + 1
}

/// Incremented on every accepted cancel action. The ptt-up worker captures
/// this before `rec.stop()` (see `cancel_epoch_at_stop`), then checks it
/// before emitting or pasting text.  SeqCst is used so the increment from
/// the CGEventTap callback is globally visible to the ptt_up worker thread
/// without relying on inter-thread cache-coherence timing.
pub(super) static CANCEL_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(super) fn cancel_epoch() -> u64 {
    CANCEL_EPOCH.load(Ordering::SeqCst)
}

pub(super) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(super) fn job_cancelled_since(epoch: u64) -> bool {
    CANCEL_EPOCH.load(Ordering::SeqCst) != epoch
}

pub(super) fn wait_for_hold_cancel_window(epoch: u64, job_id_opt: Option<u64>) -> bool {
    if job_cancelled_since(epoch) {
        return true;
    }
    if !HOLD_CANCEL_KEY_DOWN.load(Ordering::Acquire) {
        return false;
    }

    let deadline = std::time::Instant::now() + HOLD_CANCEL_DURATION;
    tracing::debug!(
        "[hotkey job_id={:?}] paste waiting for active hold-cancel window",
        job_id_opt
    );
    while HOLD_CANCEL_KEY_DOWN.load(Ordering::Acquire) {
        if job_cancelled_since(epoch) {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    job_cancelled_since(epoch)
}

/// Cell shared between `ptt_down` and `ptt_up` so the upstroke worker can
/// recover the frontmost-app identifier captured when this recording
/// started. Holds `None` when no recording is in flight; the inner
/// `Option<String>` may itself be `None` if the macOS query failed.
/// Guarded by `parking_lot::Mutex`; the critical section is one load/store.
pub(super) static FOCUS_AT_START: parking_lot::Mutex<Option<Option<String>>> =
    parking_lot::Mutex::new(None);

/// Cell shared between `ptt_down` and `ptt_up` so the upstroke worker can
/// recover the `job_id` allocated by the downstroke worker. Holds `None`
/// when no recording is in flight. Guarded by `parking_lot::Mutex`; the
/// critical section is a single load/store and never blocks audio work.
pub(super) static CURRENT_JOB_ID: parking_lot::Mutex<Option<u64>> = parking_lot::Mutex::new(None);

/// Segment transcriber started in `ptt_down` immediately after recording
/// begins. Processes mid-recording segment cuts concurrently while the user
/// is still speaking so that by key-release only the tail remains.
/// Taken and used in `ptt_up`; taken and dropped (joining the worker) in
/// cancel paths so the thread is never leaked.
pub(super) static CURRENT_SEG_TRANSCRIBER: parking_lot::Mutex<
    Option<crate::transcribe::SegmentTranscriber>,
> = parking_lot::Mutex::new(None);

/// Live-paste worker for the current job (only when `Config::live_paste` is
/// on). Taken by `ptt_up` to finish it, or by `trigger_cancel` to stop it.
pub(super) static CURRENT_LIVE_PASTER: parking_lot::Mutex<Option<super::live_paste::LivePaster>> =
    parking_lot::Mutex::new(None);

/// Hold-to-cancel: how long the trigger key must be held during a busy
/// recorder before the gesture fires. Longer than typical tap-to-toggle
/// latency so a normal toggle stop never trips the cancel.
pub(super) const HOLD_CANCEL_DURATION: std::time::Duration = std::time::Duration::from_millis(500);

/// Generation counter for hold-to-cancel candidate presses. Each qualifying
/// trigger-key down stroke increments this; the timer thread captures its
/// generation at arm time and aborts at the deadline if the value has
/// since moved (newer press, or release-then-press).
pub(super) static HOLD_CANCEL_GEN: AtomicU64 = AtomicU64::new(0);

/// True between trigger-key down and up for the most recent press, when
/// that press armed a hold-to-cancel timer. Cleared on release so the
/// timer's deadline check sees "no longer held" and bails.
pub(super) static HOLD_CANCEL_KEY_DOWN: AtomicBool = AtomicBool::new(false);

/// True when a newly pressed trigger key should arm hold-to-cancel.
/// The start press itself is intentionally excluded: a user who holds the
/// key while a toggle recording is warming up/starting should not
/// accidentally cancel the recording they just began.
pub(super) fn should_arm_hold_cancel(recorder: &Arc<Recorder>) -> bool {
    recorder.state().is_busy()
}

/// Arm a hold-to-cancel timer. When the deadline elapses, if the same
/// press is still held and the recorder is still busy, fire
/// `trigger_cancel`.
///
/// Arm a hold-to-cancel timer. When the deadline elapses, if the same
/// press is still held and the recorder is still busy, fire
/// `trigger_cancel`.
///
/// Suppression (`SUPPRESS_PTT_UP_COUNT`) is NOT armed here — the
/// controller (HoldController vs ToggleController) handles that before
/// calling this function.
pub(super) fn arm_hold_cancel(recorder: &Arc<Recorder>, tray_icon: &TrayIcon, app: &AppHandle) {
    let gen = HOLD_CANCEL_GEN.fetch_add(1, Ordering::AcqRel) + 1;
    HOLD_CANCEL_KEY_DOWN.store(true, Ordering::Release);
    let rec = recorder.clone();
    let tray = tray_icon.clone();
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(HOLD_CANCEL_DURATION);
        if HOLD_CANCEL_GEN.load(Ordering::Acquire) != gen {
            return;
        }
        if !HOLD_CANCEL_KEY_DOWN.load(Ordering::Acquire) {
            return;
        }
        if !rec.state().is_busy() {
            return;
        }
        // Suppression is handled by the controller before calling
        // arm_hold_cancel.
        trigger_cancel(&rec, &tray, &app);
    });
}

/// Disarm any in-flight hold-to-cancel timer. Call from the listener on
/// trigger-key up. Cheap — just clears the held flag; the timer thread
/// observes it at the deadline.
pub(super) fn disarm_hold_cancel() {
    HOLD_CANCEL_KEY_DOWN.store(false, Ordering::Release);
}

/// Cancel any in-flight recording from anywhere outside the normal PTT
/// flow (Escape key, rapid record-key tap, tray click, IPC command). Does
/// nothing if the recorder is already `Ready`.
///
/// **Pure cancel** — does NOT arm `SUPPRESS_PTT_UP_COUNT`. Whether to arm
/// suppression for the matching key-up depends on the hotkey mode (hold
/// produces a key-up, toggle does not), which only the listener / caller
/// knows. Callers must call `arm_ptt_up_suppression()` themselves before
/// calling this when a `ptt_up` should be swallowed.
pub(super) fn trigger_cancel(recorder: &Arc<Recorder>, tray_icon: &TrayIcon, app: &AppHandle) {
    if matches!(recorder.state(), crate::recorder::State::Ready) {
        return;
    }
    CANCEL_EPOCH.fetch_add(1, Ordering::SeqCst);
    // Stop live pasting synchronously, before anything else can type more.
    if let Some(live) = CURRENT_LIVE_PASTER.lock().as_ref() {
        live.cancel();
    }
    play_chime(app, ChimeEvent::Cancel);
    let rec = recorder.clone();
    let tray = tray_icon.clone();
    let app = app.clone();
    std::thread::spawn(move || {
        resume_media_if_enabled();
        rec.cancel();
        // Detach the segment transcriber (JoinHandle drop = detach, not
        // join). The worker will exit on its own once the segment channel
        // closes; we don't need its results.
        let _ = CURRENT_SEG_TRANSCRIBER.lock().take();
        let _ = CURRENT_LIVE_PASTER.lock().take();
        tray::set_tray_icon(&tray, TrayState::Idle);
        emit_critical(&app, "recording-cancelled", ());
        // If cancel killed the whisper-server (Transcribing → Ready path),
        // the worker is now invalidated and READY is false. Re-warm so the
        // next PTT press doesn't sit on the yellow tile waiting for a server
        // that nobody restarted.
        if !crate::transcribe::is_ready() {
            crate::transcribe::prewarm((*crate::settings::load()).clone(), app.clone());
        }
    });
}
