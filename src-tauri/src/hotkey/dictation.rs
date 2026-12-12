//! The dictation engine: `ptt_down` (arm + start recording) and `ptt_up`
//! (stop, transcribe, clean up, paste), plus their helpers.

use super::effects::*;
use super::lifecycle::*;
use crate::audio::{DiscardReason, StopOutcome};
use crate::recorder::{Recorder, RecorderError};
use crate::session_metrics;
use crate::tray::{self, TrayState};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tauri::{tray::TrayIcon, AppHandle, Manager};

/// Payload for the additive `focus-changed-before-paste` event.
/// Emitted only when the frontmost-app identifier captured at
/// recording start differs from the one captured immediately before paste.
/// Both fields may be `None` if the macOS query failed at either capture
/// site — see `paste::frontmost_app`. Default policy is "paste anyway,
/// observe the change"; the frontend uses this to surface a gentle banner.
#[derive(Clone, serde::Serialize)]
struct FocusChangedBeforePaste {
    job_id: u64,
    focus_at_start: Option<String>,
    focus_at_paste: Option<String>,
}

// All work that touches the audio pipeline must run off the listener thread.
// On macOS the CGEventTap callback is timeout-bounded; on Windows/Linux the
// `rdev::listen` callback runs on the listener thread and any blocking work
// there would stall the global keyboard hook. Both ptt_down and ptt_up

pub(super) fn ptt_down(recorder: &Arc<Recorder>, tray_icon: &TrayIcon, app: &AppHandle) {
    crate::diagnostic_log::emergency_trace(format!(
        "[ptt_down] enter onboarding={} recorder={} ready={} prewarm_in_flight={} prewarm_failed={}",
        crate::permissions::onboarding_active(),
        recorder.state(),
        crate::transcribe::is_ready(),
        crate::transcribe::prewarm_in_flight(),
        crate::transcribe::prewarm_failed(),
    ));
    // Suppress all hotkey activity while the welcome/onboarding screen is
    // visible — no model, no permissions, no reason to arm.
    if crate::permissions::onboarding_active() {
        crate::diagnostic_log::emergency_trace("[ptt_down] ignored onboarding_active");
        return;
    }

    // Clear any stale CANCEL_PENDING / CANCEL_ARMING flags set by a
    // previous orphaned key-up or cancelled arming. Without
    // this the next legitimate press can instantly cancel itself.
    CANCEL_PENDING.store(false, Ordering::Relaxed);
    CANCEL_ARMING.store(false, Ordering::Relaxed);

    if START_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        crate::diagnostic_log::emergency_trace("[ptt_down] ignored start_in_flight");
        tracing::debug!("[hotkey] start ignored — start already in flight");
        return;
    }
    let rec = recorder.clone();
    let tray = tray_icon.clone();
    let app = app.clone();
    std::thread::spawn(move || {
        boost_thread();
        let _start_guard = StartInFlightGuard;
        // One-in-flight policy: only `Ready` is allowed to start a new job.
        // If the recorder is busy (anything from FinalizingAudio through
        // Pasting still running from a prior press), report it as
        // `dictation-busy` so the UI/user can observe the dropped press
        // without us silently swallowing it.
        let snapshot = rec.state();
        if snapshot.is_busy() {
            crate::diagnostic_log::emergency_trace(format!(
                "[ptt_down] ignored recorder_busy state={snapshot}"
            ));
            tracing::warn!("[hotkey] start ignored — recorder busy in {}", snapshot);
            emit_critical(&app, "dictation-busy", snapshot.to_string());
            return;
        }

        // Permanent prewarm failure — short-circuit instead of polling
        // for 30 s. Surface the pre-existing failure so the overlay
        // doesn't sit on the yellow tile waiting for a model that will
        // never load this session.
        if crate::transcribe::prewarm_failed() {
            crate::diagnostic_log::emergency_trace("[ptt_down] ptt-arm-failed prewarm_failed");
            tracing::warn!("[hotkey] start ignored — whisper prewarm failed earlier");
            emit_critical(
                &app,
                "ptt-arm-failed",
                "Dictation model failed to load. Check Settings.".to_string(),
            );
            return;
        }

        // Tracks whether the yellow "arming" tile has already been shown
        // this press (by the whisper-readiness branch below). The audio-
        // live gate after `rec.start()` reuses the same tile, so it only
        // emits `ptt-armed` if this is still false.
        let mut overlay_armed = false;

        // Two-stage arm: when whisper-server is still loading, show the
        // yellow "armed" tile (border only, no internals) until the model
        // is ready. The audio stream is opened only after readiness so a
        // user looking at the empty tile knows not to speak yet — the
        // tile only fills (red border, canvas, word pills) once we're
        // actually capturing.
        if !crate::transcribe::is_ready() {
            // If prewarm is already in flight from a prior press, this
            // press is interpreted as a cancel — dismiss the arming
            // overlay instead of queuing a second polling loop.
            if crate::transcribe::prewarm_in_flight() {
                tracing::info!("[hotkey] arm cancelled — user pressed again during warmup");
                emit_critical(&app, "recording-cancelled", ());
                return;
            }

            crate::transcribe::prewarm((*crate::settings::load()).clone(), app.clone());
            crate::diagnostic_log::emergency_trace("[ptt_down] prewarm started; emit ptt-armed");

            // Position the overlay before the frontend event so it doesn't
            // flash at a stale startup location.
            crate::windowing::reposition_overlay_to_cursor_monitor(&app);
            emit_critical(&app, "ptt-armed", ());
            overlay_armed = true;
            tracing::info!("[hotkey] arming — waiting for whisper-server readiness");

            // Poll up to 30 s (matches whisper-server readiness budget
            // in TranscriptionWorker::from_config). 50 ms tick gives
            // sub-frame latency once READY flips. Bail early on:
            //   - CANCEL_PENDING (user released key during the wait)
            //   - PREWARM_FAILED (background thread reported failure)
            //   - device_lost (mic disappeared mid-wait)
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            let mut ready = false;
            let mut cancelled = false;
            loop {
                if crate::transcribe::is_ready() {
                    ready = true;
                    break;
                }
                if crate::transcribe::prewarm_failed() {
                    break;
                }
                if CANCEL_PENDING.swap(false, Ordering::AcqRel) {
                    cancelled = true;
                    break;
                }
                if CANCEL_ARMING.swap(false, Ordering::AcqRel) {
                    cancelled = true;
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }

            if cancelled {
                crate::diagnostic_log::emergency_trace("[ptt_down] arming cancelled");
                tracing::info!("[hotkey] arm cancelled — user released key during wait");
                emit_critical(&app, "recording-cancelled", ());
                return;
            }
            if !ready {
                crate::diagnostic_log::emergency_trace(format!(
                    "[ptt_down] ptt-arm-failed wait_ready ready={} prewarm_failed={}",
                    ready,
                    crate::transcribe::prewarm_failed()
                ));
                tracing::warn!("[hotkey] arm timed out waiting for whisper-server");
                emit_critical(
                    &app,
                    "ptt-arm-failed",
                    "Dictation model didn't load in time.".to_string(),
                );
                return;
            }
        }

        session_metrics::record_hotkey_down();

        // Pause media playback before capture starts.
        if crate::settings::pause_media_on_dictate() {
            crate::media_control::pause();
        }

        // Play the start chime BEFORE rec.start() so CoreAudio input setup
        // (which shares the audio session) doesn't silence the output sound.
        play_chime(&app, ChimeEvent::Start);

        if let Err(e) = rec.start() {
            crate::diagnostic_log::emergency_trace(format!(
                "[ptt_down] rec.start failed state={} err={e}",
                rec.state()
            ));
            // Race: state moved out of Ready between our snapshot and the
            // start() call (e.g. another press won the lock first), or audio
            // backend failed. Do NOT emit ptt-down, do NOT change tray icon.
            resume_media_if_enabled();
            tracing::warn!("[hotkey] start ignored: {}", e);
            emit_critical(&app, "dictation-busy", rec.state().to_string());
            session_metrics::record_audio_error();
            return;
        }
        LAST_RECORDING_START_MS.store(now_ms(), Ordering::Release);
        // Recording was accepted. Check if key-up already arrived while
        // this thread was waiting to be scheduled (quick-tap race in hold
        // mode). If so, cancel immediately — don't show the overlay.
        if CANCEL_PENDING.swap(false, Ordering::AcqRel) {
            crate::diagnostic_log::emergency_trace("[ptt_down] cancel_pending after rec.start");
            resume_media_if_enabled();
            rec.cancel();
            tray::set_tray_icon(&tray, TrayState::Idle);
            emit_critical(&app, "recording-cancelled", ());
            session_metrics::record_dictation_discarded();
            return;
        }

        session_metrics::record_dictation_started();

        // Start the segment transcriber now so concurrent mid-recording
        // segment transcriptions can run while the user is still speaking.
        // The receiver was installed in AudioCapture during start(); taking
        // it here transfers ownership to SegmentTranscriber.
        if let Some(seg_rx) = rec.take_segment_receiver() {
            // Opt-in live paste: a dedicated thread receives in-order segment
            // results and pastes finished sentences while recording.
            let live_tx = if crate::settings::load().live_paste {
                let (paster, tx) = super::live_paste::LivePaster::start(app.clone());
                *CURRENT_LIVE_PASTER.lock() = Some(paster);
                Some(tx)
            } else {
                None
            };
            *CURRENT_SEG_TRANSCRIBER.lock() = Some(crate::transcribe::SegmentTranscriber::start(
                seg_rx,
                Some(app.clone()),
                live_tx,
            ));
        }

        // Allocate this job's id.
        let job_id = next_job_id();
        *CURRENT_JOB_ID.lock() = Some(job_id);

        // --- Audio-live gate --------------------------------------------
        // `rec.start()` has returned, but that only means `stream.play()`
        // succeeded — on a cold start CoreAudio doesn't deliver the first
        // input callback for ~200 ms (more with a Bluetooth / route
        // switch). Emitting `ptt-down` now would flash the red "recording"
        // indicator while the mic is still silent: the user starts talking
        // and the leading words are dropped (nothing captures audio before the
        // first callback, so they can't be backfilled). Instead, hold the
        // overlay on the yellow "connecting" tile until the first real
        // audio buffer lands, then flash red. On a warm stream callbacks
        // are already flowing, so `audio_live()` is true within one tick
        // and no yellow flash shows.
        if !rec.audio_live() {
            if !overlay_armed {
                crate::windowing::reposition_overlay_to_cursor_monitor(&app);
                emit_critical(&app, "ptt-armed", ());
            }
            crate::diagnostic_log::emergency_trace("[ptt_down] waiting audio_live");
            // Poll up to 2 s for the first callback. 5 ms tick keeps the
            // red flash within a frame of true-live. Bail on:
            //   - CANCEL_PENDING (key released during the wait → cancel),
            //   - the recorder leaving Recording (the level-broadcast
            //     thread cancelled it on a device-lost edge; it already
            //     emitted `device-lost`, so we just exit quietly).
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2000);
            loop {
                if rec.audio_live() {
                    break;
                }
                if CANCEL_PENDING.swap(false, Ordering::AcqRel) {
                    crate::diagnostic_log::emergency_trace(
                        "[ptt_down] cancel_pending during audio_live",
                    );
                    resume_media_if_enabled();
                    rec.cancel();
                    tray::set_tray_icon(&tray, TrayState::Idle);
                    emit_critical(&app, "recording-cancelled", ());
                    return;
                }
                if !rec.is_recording() {
                    crate::diagnostic_log::emergency_trace(format!(
                        "[ptt_down] recorder left recording during audio_live state={}",
                        rec.state()
                    ));
                    tracing::warn!(
                        "[hotkey job_id={}] recorder left Recording during audio-live \
                         wait — aborting ptt-down (device-lost handled elsewhere)",
                        job_id
                    );
                    resume_media_if_enabled();
                    return;
                }
                if std::time::Instant::now() >= deadline {
                    crate::diagnostic_log::emergency_trace(
                        "[ptt_down] audio_live timeout; proceeding",
                    );
                    tracing::warn!(
                        "[hotkey job_id={}] audio-live gate timed out after 2000 ms — \
                         flashing red anyway",
                        job_id
                    );
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }

        // Emit the ptt-down events and tray icon *before* the frontmost-app
        // query so the recording indicator lands immediately.
        // The frontmost-app query below is best-effort (NSWorkspace, main
        // thread only); audio capture is already running, so doing it
        // after the indicator is a pure latency win with no data loss.
        tray::set_tray_icon(&tray, TrayState::Recording);
        // Position before ptt-down so the red recording overlay renders on
        // the monitor currently under the mouse pointer.
        crate::windowing::reposition_overlay_to_cursor_monitor(&app);
        emit_critical(&app, "ptt-down", ());
        emit_stage(&app, job_id, "recording");
        crate::diagnostic_log::emergency_trace(format!("[ptt_down] recording job_id={job_id}"));

        // Capture the frontmost app at recording start (best-effort; may be
        // `None` if the query fails). Stored under its own mutex so the
        // upstroke worker can recover it without entangling JOB_ID's lock.
        // Logged with the job_id so a single grep gives the full lifecycle.
        let focus_start = crate::paste::frontmost_app();
        *FOCUS_AT_START.lock() = Some(focus_start.clone());
        tracing::info!(
            "[hotkey job_id={}] recording started focus_at_start={:?}",
            job_id,
            focus_start
        );
    });
}

/// Finish the current job lifecycle and reset tray + stage to Ready.
/// Used by all completion paths to avoid duplicating the
/// `finish_guarded` + tray-set_icon + `emit_stage("ready")` sequence.
/// `call_finish_guarded` is false for the segment-recovery path, which
/// never entered the Cleaning/Pasting state machine.
fn bail_out(
    rec: &Recorder,
    tray: &TrayIcon,
    app: &AppHandle,
    job_id_opt: Option<u64>,
    call_finish_guarded: bool,
) {
    // Restore playback while the recorder is still busy. Otherwise a new
    // press can start between the Ready transition and the resume toggle.
    resume_media_if_enabled();
    if call_finish_guarded {
        rec.finish_guarded();
    }
    tray::set_tray_icon(tray, TrayState::Idle);
    if let Some(job_id) = job_id_opt {
        emit_stage(app, job_id, "ready");
    }
}

/// Paste the final transcript text into the focused app and tear down
/// the lifecycle. Shared by the normal and salvaged completion paths.
/// Callers must gate on empty-text and post-cleanup cancel windows
/// before calling.
#[allow(clippy::too_many_arguments)] // one cohesive end-of-job hand-off
fn paste_and_teardown(
    rec: &Recorder,
    tray: &TrayIcon,
    app: &AppHandle,
    final_text: &str,
    live_prefix: &str,
    cancel_epoch_at_stop: u64,
    job_id_opt: Option<u64>,
    focus_at_start: &Option<String>,
) {
    // `final_text` is only the part not live-pasted; the transcript event
    // (history, overlay) carries the full dictation.
    emit_critical(
        app,
        "transcript",
        super::live_paste::compose_full(live_prefix, final_text),
    );

    // Cleaning → Pasting
    if rec.begin_pasting().is_err() {
        bail_out(rec, tray, app, job_id_opt, true);
        return;
    }
    if let Some(job_id) = job_id_opt {
        emit_stage(app, job_id, "pasting");
    }
    if job_cancelled_since(cancel_epoch_at_stop) {
        tracing::info!(
            "[hotkey job_id={:?}] cancel observed before paste — suppressing paste",
            job_id_opt
        );
        bail_out(rec, tray, app, job_id_opt, true);
        return;
    }

    // Focus policy: paste into whatever app is frontmost *now*.
    let focus_at_paste = crate::paste::frontmost_app();
    tracing::info!(
        "[paste job_id={:?}] focus_at_start={:?} focus_at_paste={:?}",
        job_id_opt,
        focus_at_start,
        focus_at_paste
    );
    if let (Some(job_id), Some(start), Some(now)) =
        (job_id_opt, focus_at_start.as_ref(), focus_at_paste.as_ref())
    {
        if start != now {
            tracing::warn!(
                "[paste job_id={}] focus changed before paste: {:?} → {:?}",
                job_id,
                start,
                now
            );
            emit_critical(
                app,
                "focus-changed-before-paste",
                FocusChangedBeforePaste {
                    job_id,
                    focus_at_start: Some(start.clone()),
                    focus_at_paste: Some(now.clone()),
                },
            );
        }
    }
    // Defense-in-depth: verify the recorder is still in Pasting state.
    if !matches!(rec.state(), crate::recorder::State::Pasting) {
        tracing::info!(
            "[hotkey job_id={:?}] paste suppressed — recorder is {:?}, \
             expected Pasting",
            job_id_opt,
            rec.state()
        );
        bail_out(rec, tray, app, job_id_opt, true);
        return;
    }
    if final_text.contains(crate::transcribe::SEGMENT_GAP_MARKER) {
        crate::emit_ui_error(
            app,
            "transcription-gap",
            "Part of this dictation could not be transcribed; look for [transcription gap] in the pasted text.",
            true,
        );
    }
    let paste_text = super::live_paste::compose_paste(live_prefix, final_text);
    crate::diagnostic_log::emergency_trace(format!(
        "[paste] start job_id={job_id_opt:?} chars={}",
        final_text.chars().count()
    ));
    match crate::paste::paste(&paste_text, app) {
        Ok(true) => {
            crate::diagnostic_log::emergency_trace(format!("[paste] ok job_id={job_id_opt:?}"));
            session_metrics::record_paste_success();
            session_metrics::record_dictation_completed();
            play_chime(app, ChimeEvent::Finish);
        }
        Ok(false) => {
            crate::diagnostic_log::emergency_trace(format!(
                "[paste] copied-fallback job_id={job_id_opt:?}"
            ));
            session_metrics::record_paste_failure();
            emit_critical(
                app,
                "paste-copied",
                "Auto-paste blocked. Copied to clipboard; press Command-V.".to_string(),
            );
        }
        Err(e) => {
            crate::diagnostic_log::emergency_trace(format!(
                "[paste] error job_id={job_id_opt:?} err={e}"
            ));
            tracing::error!("[paste job_id={:?}] {:?}", job_id_opt, e);
            session_metrics::record_paste_failure();
            emit_critical(
                app,
                "paste-error",
                "Couldn't paste — check Accessibility permission".to_string(),
            );
        }
    }

    // End of lifecycle.
    bail_out(rec, tray, app, job_id_opt, true);
}

pub(super) fn ptt_up(recorder: &Arc<Recorder>, tray_icon: &TrayIcon, app: &AppHandle) {
    ptt_up_impl(recorder, tray_icon, app, false);
}

/// Stop path shared by key release and the max-duration auto-stop.
/// `bypass_suppression` skips the cancel-cascade suppression check so an
/// internally triggered stop never consumes a slot meant for a real key-up.
pub(super) fn ptt_up_impl(
    recorder: &Arc<Recorder>,
    tray_icon: &TrayIcon,
    app: &AppHandle,
    bypass_suppression: bool,
) {
    let rec = recorder.clone();
    let tray = tray_icon.clone();
    let app = app.clone();
    std::thread::spawn(move || {
        boost_thread();
        crate::diagnostic_log::emergency_trace(format!(
            "[ptt_up] enter recorder={} suppress_pending={}",
            rec.state(),
            SUPPRESS_PTT_UP_COUNT.load(Ordering::Acquire),
        ));
        // Cancel-cascade suppression: any cancel path or tap-mash listener
        // that suppressed a record-key down dispatch armed one slot in
        // `SUPPRESS_PTT_UP_COUNT`. Each such pairing's key-up arrives here
        // with the recorder already returned to Ready (or never started).
        // Drop on the floor so we don't fall into IllegalTransition and
        // arm CANCEL_PENDING for the next press.
        if !bypass_suppression && try_consume_ptt_up_suppression() {
            crate::diagnostic_log::emergency_trace("[ptt_up] suppressed");
            return;
        }

        let mode = app.state::<crate::HotkeyState>().read().mode.clone();
        if mode == "toggle" && matches!(rec.state(), crate::recorder::State::Recording) {
            let elapsed_ms =
                now_ms().saturating_sub(LAST_RECORDING_START_MS.load(Ordering::Acquire));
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
        }

        // Tray-state policy: Recording icon only during literal capture; the
        // moment we enter FinalizingAudio (inside `rec.stop()`) the tray flips
        // to Transcribing and stays that way through Cleaning + Pasting.
        // Idle is restored exactly once at the end of the lifecycle.
        //
        // Capture the cancel epoch BEFORE rec.stop(). The stop/take calls
        // below may overlap with Escape cancel, which increments
        // CANCEL_EPOCH. Capturing early ensures the pre-stop epoch is the
        // one checked throughout the rest of this handler.
        let cancel_epoch_at_stop = cancel_epoch();
        match rec.stop() {
            Ok(StopOutcome::Wav {
                path,
                speech_detected,
                full_capture,
            }) => {
                // Capture has fully stopped. Restore media now rather
                // than holding it paused through transcription and paste.
                resume_media_if_enabled();
                // Only now, after rec.stop() succeeded, take the statics
                // that ptt_down wrote. The Err arm's loser takes nothing.
                // Recover the job id allocated when this recording started. If the
                // upstroke arrives without a matching downstroke (no in-flight job),
                // we still call `rec.stop()` defensively but skip stage emissions.
                let job_id_opt = CURRENT_JOB_ID.lock().take();
                crate::diagnostic_log::emergency_trace(format!(
                    "[ptt_up] stop=Wav job_id={job_id_opt:?} speech_detected={speech_detected} full_capture={full_capture}"
                ));
                // Recover the focus identity captured at recording start. Outer
                // `Option` = "was a recording in flight"; inner `Option<String>` =
                // "did the macOS query succeed". We only compare-and-emit later if
                // we actually have a job and reach the paste stage.
                let focus_at_start: Option<String> = FOCUS_AT_START.lock().take().flatten();
                // Recover the segment transcriber started at key-down. Used in the
                // Wav arm to assemble concurrent segment results with the tail.
                // Dropped automatically (joining its worker) in Discard / Err arms.
                let seg_transcriber_opt = CURRENT_SEG_TRANSCRIBER.lock().take();
                let live_paster_opt = CURRENT_LIVE_PASTER.lock().take();

                // We are now in `FinalizingAudio` per recorder contract.
                tray::set_tray_icon(&tray, TrayState::Transcribing);
                emit_critical(&app, "ptt-up", ());
                if let Some(job_id) = job_id_opt {
                    emit_stage(&app, job_id, "finalizing_audio");
                }

                // `path` is a tempfile::TempPath — its Drop deletes the WAV
                // automatically whether we exit via the success arm, the
                // error arm, or a panic. No explicit cleanup needed.

                // FinalizingAudio → Transcribing
                if let Err(e) = rec.begin_transcribing() {
                    crate::diagnostic_log::emergency_trace(format!(
                        "[ptt_up] begin_transcribing failed job_id={job_id_opt:?} err={e}"
                    ));
                    tracing::error!(
                        "[hotkey job_id={:?}] begin_transcribing failed: {}",
                        job_id_opt,
                        e
                    );
                    resume_media_if_enabled();
                    rec.finish_guarded();
                    tray::set_tray_icon(&tray, TrayState::Idle);
                    session_metrics::record_dictation_discarded();
                    // Must emit recording-discarded so the frontend clears
                    // transcribing=true (set by ptt-up above). Without this
                    // the overlay hangs until the next ptt-down resets it.
                    emit_critical(&app, "recording-discarded", ());
                    if let Some(job_id) = job_id_opt {
                        emit_stage(&app, job_id, "ready");
                    }
                    return;
                }
                if let Some(job_id) = job_id_opt {
                    emit_stage(&app, job_id, "transcribing");
                }

                // Stage 1: transcribe the WAV. In full-capture mode
                // (Parakeet) this is the ENTIRE recording in one pass —
                // whole-utterance context yields coherent punctuation and
                // capitalization. Otherwise it's the tail (audio after the
                // last segment cut, or the whole recording if no segments
                // were emitted — identical to the batch path behavior).
                // Always transcribe when we have a WAV. The streaming
                // finalizer already trimmed silence and enforced MIN_RECORDING_MS;
                // gating on `speech_detected` caused VAD false-negatives to drop
                // real speech (5+ s of audio written with speech_detected=false).
                // Hallucinations on true silence are caught by detect_garbage().
                if !speech_detected {
                    tracing::info!(
                        "[hotkey job_id={:?}] tail speech_detected=false — transcribing anyway",
                        job_id_opt
                    );
                }
                let tail_result = crate::transcribe::run_raw(&path);

                // Stage 2: wait for any in-flight concurrent segment
                // transcriptions (started at key-down) to finish, then
                // assemble them in emission order. Segments precede the
                // tail chronologically. In full-capture mode the WAV
                // already contains the segments' audio, so their text is
                // preview-only — join the worker to reap it, discard the
                // text.
                //
                // Live paste: wait for the paster to drain (the worker exiting
                // closes its channel), then take only the segments it did not
                // consume. `live_pending` is consumed-but-unpasted text. With
                // live paste off all of this is empty / index 0 (unchanged).
                let live_outcome = live_paster_opt.map(|l| l.finish());
                let first_idx = live_outcome.as_ref().map_or(0, |o| o.next_index);
                let live_prefix = live_outcome
                    .as_ref()
                    .map(|o| o.pasted_clean.clone())
                    .unwrap_or_default();
                let live_pending = live_outcome
                    .as_ref()
                    .map(|o| o.pending.clone())
                    .unwrap_or_default();
                let live_pasted_raw = live_outcome
                    .as_ref()
                    .map(|o| o.pasted_raw.clone())
                    .unwrap_or_default();
                let seg_text_all = super::live_paste::join_nonempty(
                    &live_pending,
                    &seg_transcriber_opt
                        .map(|st| st.join_segments_from(first_idx))
                        .unwrap_or_default(),
                );
                let seg_text = if full_capture {
                    if !seg_text_all.is_empty() {
                        tracing::info!(
                            "[hotkey job_id={:?}] full-capture: dropping {} chars of \
                             preview-only segment text",
                            job_id_opt,
                            seg_text_all.chars().count()
                        );
                    }
                    String::new()
                } else {
                    seg_text_all.clone()
                };

                // Run garbage detection on the fully assembled
                // transcript (segments + tail), not just the tail outcome.
                // Also carry individual part texts so per-part
                // garbage checks can salvage clean portions instead of
                // blocking the entire paste when one part is clean.
                type TranscribeResult = (
                    String,
                    Option<crate::transcribe::RejectReason>,
                    String,
                    String,
                );
                //                                   ^assembled   ^rejection                 ^seg_part   ^tail_part
                let transcribe_result: anyhow::Result<TranscribeResult> = match tail_result {
                    Ok(outcome) => {
                        let mut tail_text = outcome.text;
                        // Batch-fallback recording: the tail is the WHOLE
                        // recording, part of which was already live-pasted.
                        if full_capture && !live_pasted_raw.is_empty() {
                            match super::live_paste::strip_pasted_prefix(
                                &tail_text,
                                &live_pasted_raw,
                            ) {
                                Some(rest) => tail_text = rest,
                                None => tracing::warn!(
                                    "[live-paste job_id={:?}] whole-recording text does not \
                                     start with the live-pasted text; pasting it all",
                                    job_id_opt
                                ),
                            }
                        }
                        let parts: Vec<&str> = [seg_text.as_str(), tail_text.as_str()]
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect();
                        let assembled = crate::transcribe::strip_trailing_filler(&parts.join(" "));
                        let rejection = if assembled.is_empty() {
                            None
                        } else {
                            crate::transcribe::detect_garbage(&assembled)
                        };
                        Ok((assembled, rejection, seg_text, tail_text))
                    }
                    Err(e) => {
                        // Salvage: even in full-capture mode, if the
                        // one-pass transcription fails outright, the
                        // preview segment text is better than losing the
                        // dictation entirely.
                        if !seg_text_all.is_empty() {
                            tracing::warn!(
                                "[transcribe job_id={:?}] tail failed, \
                                 using {} chars from segments: {}",
                                job_id_opt,
                                seg_text_all.chars().count(),
                                e
                            );
                            Ok((seg_text_all, None, String::new(), String::new()))
                        } else {
                            session_metrics::record_transcribe_error();
                            Err(e)
                        }
                    }
                };

                // Transcribing → Cleaning (always — even on whisper error,
                // so the lifecycle reaches `finish` through legal transitions).
                if rec.begin_cleaning().is_err() {
                    // Recorder forced out from under us (e.g. cancel).
                    // A new job may have already started (Recording state).
                    resume_media_if_enabled();
                    rec.finish_guarded();
                    tray::set_tray_icon(&tray, TrayState::Idle);
                    session_metrics::record_dictation_discarded();
                    emit_critical(&app, "recording-discarded", ());
                    if let Some(job_id) = job_id_opt {
                        emit_stage(&app, job_id, "ready");
                    }
                    return;
                }
                if let Some(job_id) = job_id_opt {
                    emit_stage(&app, job_id, "cleaning");
                }

                match transcribe_result {
                    Ok((raw_text, rejection, seg_part, tail_part)) => {
                        tracing::info!(
                            "[transcribe job_id={:?}] raw transcript received ({} chars)",
                            job_id_opt,
                            raw_text.chars().count()
                        );

                        // Garbage detection is advisory — paste the full text
                        // regardless, with an appropriate UI flag. Never
                        // truncate: partially clean text is still more useful
                        // than nor pasting anything.
                        if let Some(ref reason) = rejection {
                            // Check if either individual part is clean on its
                            // own — if so this is a partial rejection (mild
                            // flag) rather than a full flaky rejection.
                            let seg_garbage = if seg_part.is_empty() {
                                false
                            } else {
                                crate::transcribe::detect_garbage(&seg_part).is_some()
                            };
                            let tail_garbage = if tail_part.is_empty() {
                                false
                            } else {
                                crate::transcribe::detect_garbage(&tail_part).is_some()
                            };
                            let is_partial = !seg_garbage || !tail_garbage;

                            let reason_str = if is_partial {
                                format!("partial_rejection — {:?}", reason)
                            } else {
                                reason.description().to_string()
                            };

                            tracing::warn!(
                                "[cleanup job_id={:?}] transcript rejected ({:?}) — \
                                 pasting full text with {} flag",
                                job_id_opt,
                                reason,
                                if is_partial { "partial" } else { "flaky" },
                            );
                            emit_critical(
                                &app,
                                "transcription-rejected",
                                serde_json::json!({
                                    "text": raw_text,
                                    "reason": reason_str,
                                    "label": reason.label(),
                                    "pasted": true,
                                    "flaky": !is_partial,
                                }),
                            );
                            play_chime(&app, ChimeEvent::Error);
                            // Overlay shows the yellow toast — no need to
                            // open the main window and steal focus.
                        }

                        // Stage 2: cleanup as its own explicit call site.
                        let final_text = crate::cleanup::process(&raw_text);
                        tracing::info!(
                            "[cleanup   job_id={:?}] final transcript ready ({} chars)",
                            job_id_opt,
                            final_text.chars().count()
                        );
                        if final_text.is_empty() && live_prefix.is_empty() {
                            tracing::info!(
                                "[cleanup   job_id={:?}] empty final transcript — skipping paste",
                                job_id_opt
                            );
                            session_metrics::record_dictation_discarded();
                            emit_critical(&app, "recording-discarded", "empty-final-text");
                            bail_out(&rec, &tray, &app, job_id_opt, true);
                            play_chime(&app, ChimeEvent::Finish);
                            return;
                        }
                        if wait_for_hold_cancel_window(cancel_epoch_at_stop, job_id_opt) {
                            tracing::info!(
                                "[hotkey job_id={:?}] cancel observed after cleanup/hold window — suppressing transcript/paste",
                                job_id_opt
                            );
                            bail_out(&rec, &tray, &app, job_id_opt, true);
                            return;
                        }
                        paste_and_teardown(
                            &rec,
                            &tray,
                            &app,
                            &final_text,
                            &live_prefix,
                            cancel_epoch_at_stop,
                            job_id_opt,
                            &focus_at_start,
                        );
                    }
                    Err(e) => {
                        crate::diagnostic_log::emergency_trace(format!(
                            "[ptt_up] transcript-error job_id={job_id_opt:?} err={e}"
                        ));
                        tracing::error!("[transcribe job_id={:?}] {:?}", job_id_opt, e);
                        let msg = format!("{}", e);
                        emit_critical(&app, "transcript-error", msg);
                    }
                }

                // End of lifecycle — back to Ready regardless of which arm we
                // took (success, transcribe error, or paste error).
                resume_media_if_enabled();
                rec.finish_guarded();
                tray::set_tray_icon(&tray, TrayState::Idle);
                if let Some(job_id) = job_id_opt {
                    emit_stage(&app, job_id, "ready");
                }
                // `path` drops here → WAV file deleted from /tmp.
            }
            Ok(StopOutcome::Discard(reason)) => {
                resume_media_if_enabled();
                // Take statics only after rec.stop() succeeded, matching
                // the Wav arm's post-stop read pattern.
                let job_id_opt = CURRENT_JOB_ID.lock().take();
                crate::diagnostic_log::emergency_trace(format!(
                    "[ptt_up] stop=Discard job_id={job_id_opt:?} reason={reason:?}"
                ));
                let focus_at_start: Option<String> = FOCUS_AT_START.lock().take().flatten();
                let seg_transcriber_opt = CURRENT_SEG_TRANSCRIBER.lock().take();
                let live_paster_opt = CURRENT_LIVE_PASTER.lock().take();

                // Tail-empty recovery: when a silence-boundary segment cut
                // takes all the audio just before stop(), the tail has 0
                // samples and stop() returns TooShort. The segment
                // transcription is still in flight — join it and, if it
                // produced text, treat it as the final result rather than
                // silently discarding a full recording.
                if matches!(reason, DiscardReason::TooShort { .. }) {
                    if let Some(st) = seg_transcriber_opt {
                        // Emit ptt-up NOW, before blocking on join_segments(),
                        // so the overlay transitions to "Transcribing…"
                        // immediately. Without this the overlay stays stuck in
                        // "Recording" for the entire Whisper inference window
                        // (1–3 s), making the user think recording is still live.
                        tray::set_tray_icon(&tray, TrayState::Transcribing);
                        emit_critical(&app, "ptt-up", ());
                        if let Some(job_id) = job_id_opt {
                            emit_stage(&app, job_id, "transcribing");
                        }

                        // Blocks; channel already closed by stop(). With live
                        // paste, only segments it did not consume are left.
                        let live_outcome = live_paster_opt.map(|l| l.finish());
                        let first_idx = live_outcome.as_ref().map_or(0, |o| o.next_index);
                        let live_prefix = live_outcome
                            .as_ref()
                            .map(|o| o.pasted_clean.clone())
                            .unwrap_or_default();
                        let live_pending = live_outcome
                            .as_ref()
                            .map(|o| o.pending.clone())
                            .unwrap_or_default();
                        let seg_text = super::live_paste::join_nonempty(
                            &live_pending,
                            &st.join_segments_from(first_idx),
                        );

                        // If the user pressed record again while we were
                        // blocked, ptt-down already set the overlay back to
                        // "Recording". Emitting transcript now would clear
                        // recording=true and corrupt the new job's UI state.
                        // Abandon the recovery silently — the new job takes
                        // priority and the user explicitly started it.
                        if CURRENT_JOB_ID.lock().is_some() {
                            tracing::warn!(
                                "[hotkey job_id={:?}] seg-recovery: new job started during \
                                 join_segments() — abandoning recovery to protect new job's UI",
                                job_id_opt
                            );
                            return;
                        }

                        if !seg_text.is_empty() || !live_prefix.is_empty() {
                            let final_text = crate::cleanup::process(&seg_text);

                            // Re-check: a new job may have started during process.
                            // window, the old recovery must not emit,
                            // paste, or touch the tray — the new job owns
                            // the UI state now.
                            if CURRENT_JOB_ID.lock().is_some() {
                                tracing::warn!(
                                    "[hotkey job_id={:?}] seg-recovery: new job started during \
                                     cleanup::process — abandoning recovery to protect new job's UI",
                                    job_id_opt
                                );
                                return;
                            }

                            if final_text.is_empty() && live_prefix.is_empty() {
                                emit_critical(&app, "recording-discarded", "empty-final-text");
                                play_chime(&app, ChimeEvent::Finish);
                            } else {
                                if wait_for_hold_cancel_window(cancel_epoch_at_stop, job_id_opt) {
                                    tracing::info!(
                                        "[hotkey job_id={:?}] seg-recovery: cancel observed after cleanup/hold window — suppressing paste",
                                        job_id_opt
                                    );
                                    bail_out(&rec, &tray, &app, job_id_opt, false);
                                    return;
                                }
                                // Segment recovery fires only when the tail
                                // after the last silence-boundary cut is under
                                // MIN_RECORDING_MS — i.e. trailing sub-threshold
                                // silence. All real speech is already in the
                                // joined segments, so `final_text` is the complete
                                // dictation, not a partial chunk. Carry it in the
                                // payload so the frontend can record a history
                                // entry (same as `transcript`). A distinct event
                                // name is kept so the overlay can still differentiate
                                // recovery from a normal finish.
                                emit_critical(
                                    &app,
                                    "recording-recovered",
                                    super::live_paste::compose_full(&live_prefix, &final_text),
                                );
                                if let Some(job_id) = job_id_opt {
                                    emit_stage(&app, job_id, "pasting");
                                }
                                if job_cancelled_since(cancel_epoch_at_stop) {
                                    tracing::info!(
                                        "[hotkey job_id={:?}] seg-recovery: cancel observed before paste — suppressing paste",
                                        job_id_opt
                                    );
                                    bail_out(&rec, &tray, &app, job_id_opt, false);
                                    return;
                                }
                                let focus_at_paste = crate::paste::frontmost_app();
                                tracing::info!(
                                    "[paste job_id={:?}] (seg-recovery) focus_at_start={:?} focus_at_paste={:?}",
                                    job_id_opt, focus_at_start, focus_at_paste
                                );
                                if let (Some(job_id), Some(start), Some(now)) =
                                    (job_id_opt, focus_at_start.as_ref(), focus_at_paste.as_ref())
                                {
                                    if start != now {
                                        emit_critical(
                                            &app,
                                            "focus-changed-before-paste",
                                            FocusChangedBeforePaste {
                                                job_id,
                                                focus_at_start: Some(start.clone()),
                                                focus_at_paste: Some(now.clone()),
                                            },
                                        );
                                    }
                                }
                                if final_text.contains(crate::transcribe::SEGMENT_GAP_MARKER) {
                                    crate::emit_ui_error(
                                        &app,
                                        "transcription-gap",
                                        "Part of this dictation could not be transcribed; look for [transcription gap] in the pasted text.",
                                        true,
                                    );
                                }
                                let paste_text =
                                    super::live_paste::compose_paste(&live_prefix, &final_text);
                                crate::diagnostic_log::emergency_trace(format!(
                                    "[paste] seg-recovery start job_id={job_id_opt:?} chars={}",
                                    final_text.chars().count()
                                ));
                                match crate::paste::paste(&paste_text, &app) {
                                    Ok(true) => {
                                        crate::diagnostic_log::emergency_trace(format!(
                                            "[paste] seg-recovery ok job_id={job_id_opt:?}"
                                        ));
                                        session_metrics::record_paste_success();
                                        session_metrics::record_dictation_completed();
                                        play_chime(&app, ChimeEvent::Finish);
                                    }
                                    Ok(false) => {
                                        crate::diagnostic_log::emergency_trace(format!(
                                            "[paste] seg-recovery copied-fallback job_id={job_id_opt:?}"
                                        ));
                                        session_metrics::record_paste_failure();
                                        emit_critical(
                                            &app,
                                            "paste-copied",
                                            "Auto-paste blocked. Copied to clipboard; press Command-V."
                                                .to_string(),
                                        );
                                    }
                                    Err(e) => {
                                        crate::diagnostic_log::emergency_trace(format!(
                                            "[paste] seg-recovery error job_id={job_id_opt:?} err={e}"
                                        ));
                                        tracing::error!(
                                            "[paste job_id={:?}] (seg-recovery) {:?}",
                                            job_id_opt,
                                            e
                                        );
                                        session_metrics::record_paste_failure();
                                        emit_critical(
                                            &app,
                                            "paste-error",
                                            "Couldn't paste — check Accessibility permission"
                                                .to_string(),
                                        );
                                    }
                                }
                            }
                        } else {
                            // Segments produced no text — normal discard.
                            session_metrics::record_dictation_discarded();
                            emit_critical(&app, "recording-discarded", ());
                        }
                        bail_out(&rec, &tray, &app, job_id_opt, false);
                        return;
                    }
                }
                // Normal discard path — `recording-discarded` is the catch-all
                // the overlay listens to; `recording-too-short` is the more
                // specific subtype the main window uses to show a toast.
                resume_media_if_enabled();
                tray::set_tray_icon(&tray, TrayState::Idle);
                session_metrics::record_dictation_discarded();
                if let DiscardReason::TooShort { duration_ms } = reason {
                    crate::diagnostic_log::emergency_trace(format!(
                        "[ptt_up] recording-too-short job_id={job_id_opt:?} duration_ms={duration_ms}"
                    ));
                    emit_critical(&app, "recording-too-short", duration_ms);
                }
                emit_critical(&app, "recording-discarded", ());
                if let Some(job_id) = job_id_opt {
                    emit_stage(&app, job_id, "ready");
                }
            }
            Err(e) => {
                resume_media_if_enabled();
                crate::diagnostic_log::emergency_trace(format!(
                    "[ptt_up] stop error state={} err={e}",
                    rec.state()
                ));
                // If stop() failed because the recorder wasn't in Recording
                // state yet, this is the quick-tap race: our thread ran before
                // ptt_down's thread called start(). Set CANCEL_PENDING so that
                // ptt_down cancels as soon as it starts rather than leaving the
                // overlay stuck with no future ptt_up to clean it up.
                if matches!(
                    e,
                    RecorderError::IllegalTransition {
                        from: crate::recorder::State::Ready,
                        ..
                    }
                ) {
                    if START_IN_FLIGHT.load(Ordering::Acquire)
                        || crate::transcribe::prewarm_in_flight()
                    {
                        CANCEL_PENDING.store(true, Ordering::Release);
                        crate::diagnostic_log::emergency_trace(
                            "[ptt_up] set cancel_pending for quick-tap race",
                        );
                    } else {
                        crate::diagnostic_log::emergency_trace(
                            "[ptt_up] ignored idle key-up without pending start",
                        );
                        tracing::debug!("idle key-up ignored without pending start");
                    }
                }
                resume_media_if_enabled();
                tracing::warn!("stop ignored: {}", e);
                tray::set_tray_icon(&tray, TrayState::Idle);
            }
        }
    });
}
