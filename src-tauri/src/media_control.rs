// Pause/resume media playback when dictation starts/stops.
// Posts NXSYSDEFINED media key event from inline C (same process,
// same Accessibility permissions as main app).
// Detects real playback via a CoreAudio process tap and sample-energy
// threshold. State APIs like MediaRemote/Now Playing and CoreAudio
// "is running" flags are too narrow or too stale for Chrome/YouTube.

#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "macos")]
use std::{ffi::CStr, os::raw::c_char};

#[cfg(target_os = "macos")]
static DID_PAUSE: AtomicBool = AtomicBool::new(false);
// A probe, media-key toggle, and route transition form one operation. Keep
// overlapping dictation workers from probing the post-pause silence and
// overwriting the pause state while an older worker is restoring playback.
#[cfg(target_os = "macos")]
static MEDIA_TRANSITION: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(target_os = "macos")]
const POST_PAUSE_SETTLE_MS: u64 = 250;
// Route settling is only a guard against toggling during the mic teardown.
// Waiting seconds here leaves playback paused long enough to look broken and
// can cause the media app to lose its active playback session.
#[cfg(target_os = "macos")]
const ROUTE_RESTORE_TIMEOUT_MS: i32 = 500;

#[cfg(target_os = "macos")]
extern "C" {
    fn media_toggle_play_pause();
    fn audio_is_playing() -> i32;
    fn audio_probe_last_samples() -> u64;
    fn audio_probe_last_rms() -> f64;
    fn audio_probe_last_peak() -> f64;
    fn audio_probe_last_status() -> i32;
    fn audio_probe_last_diag() -> *const c_char;
    fn audio_route_capture_output_baseline() -> i32;
    fn audio_route_wait_for_output_baseline(max_wait_ms: i32) -> i32;
    fn audio_route_last_diag() -> *const c_char;
    fn audio_probe_process_tap_available() -> i32;
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlaybackProbe {
    Playing,
    Silent,
    Unavailable,
}

#[cfg(target_os = "macos")]
fn route_diag() -> String {
    unsafe {
        let ptr = audio_route_last_diag();
        if ptr.is_null() {
            "(null)".to_string()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    }
}

#[cfg(target_os = "macos")]
fn playback_probe() -> PlaybackProbe {
    let result = unsafe { audio_is_playing() };
    let samples = unsafe { audio_probe_last_samples() };
    let rms = unsafe { audio_probe_last_rms() };
    let peak = unsafe { audio_probe_last_peak() };
    let status = unsafe { audio_probe_last_status() };
    let diag = unsafe {
        let ptr = audio_probe_last_diag();
        if ptr.is_null() {
            "(null)".to_string()
        } else {
            CStr::from_ptr(ptr).to_string_lossy().into_owned()
        }
    };
    tracing::info!(
        "[media_control] process tap result={} status={} samples={} rms={:.8} peak={:.8} diag={}",
        result,
        status,
        samples,
        rms,
        peak,
        diag
    );

    match result {
        1 => PlaybackProbe::Playing,
        0 => PlaybackProbe::Silent,
        _ => PlaybackProbe::Unavailable,
    }
}

/// Pause media playback. Call before dictation starts.
pub fn pause() {
    #[cfg(windows)]
    sessions::transition(true);
    #[cfg(target_os = "macos")]
    {
        let _transition = MEDIA_TRANSITION.lock().unwrap_or_else(|e| e.into_inner());
        match playback_probe() {
            PlaybackProbe::Playing => {
                tracing::info!("[media_control] pause — playback detected, toggling");
                unsafe { media_toggle_play_pause() }
                std::thread::sleep(std::time::Duration::from_millis(POST_PAUSE_SETTLE_MS));
                let baseline_ok = unsafe { audio_route_capture_output_baseline() };
                tracing::info!(
                    "[media_control] route baseline captured={} diag={}",
                    baseline_ok,
                    route_diag()
                );
                DID_PAUSE.store(true, Ordering::Release);
            }
            PlaybackProbe::Silent => {
                tracing::info!("[media_control] pause — no playback detected, leaving media alone");
                DID_PAUSE.store(false, Ordering::Release);
            }
            PlaybackProbe::Unavailable => {
                tracing::warn!(
                    "[media_control] pause — playback detection unavailable, leaving media alone"
                );
                DID_PAUSE.store(false, Ordering::Release);
            }
        }
    }
}

/// Minimal probe: tries to create a process tap to check whether system-audio-
/// capture permission is available. Returns 1 = granted, 0 = denied/unavailable,
/// -1 = unsupported (macOS < 14.2). On first call triggers the macOS TCC dialog
/// if permission has not yet been determined.
#[cfg(target_os = "macos")]
pub fn probe_system_audio_permission() -> i32 {
    unsafe { audio_probe_process_tap_available() }
}

/// Resume media playback. Call after dictation finishes.
pub fn resume() {
    #[cfg(windows)]
    sessions::transition(false);
    #[cfg(target_os = "macos")]
    {
        let _transition = MEDIA_TRANSITION.lock().unwrap_or_else(|e| e.into_inner());
        if !DID_PAUSE.load(Ordering::Acquire) {
            tracing::debug!("[media_control] resume — skipped (nothing was paused)");
            return;
        }
        let route_ready = unsafe { audio_route_wait_for_output_baseline(ROUTE_RESTORE_TIMEOUT_MS) };
        tracing::info!(
            "[media_control] resume — route_ready={} diag={}",
            route_ready,
            route_diag()
        );
        unsafe { media_toggle_play_pause() }

        // The media daemon does not acknowledge synthetic Play/Pause events.
        // Confirm that output energy returned through the same CoreAudio tap;
        // if the first event was dropped, retry once instead of leaving the
        // next dictation to observe a permanently silent route.
        if matches!(playback_probe(), PlaybackProbe::Silent) {
            tracing::warn!("[media_control] resume — no output after toggle, retrying once");
            unsafe { media_toggle_play_pause() }
        }
        DID_PAUSE.store(false, Ordering::Release);
    }
}

#[cfg(windows)]
mod sessions {
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status,
    };
    use windows::Win32::System::WinRT::{RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED};

    static PAUSED: parking_lot::Mutex<Option<Session>> = parking_lot::Mutex::new(None);

    pub fn transition(pause: bool) {
        if let Err(err) = change(pause) {
            tracing::debug!("[media] session unavailable: {err}");
        }
    }

    fn change(pause: bool) -> windows::core::Result<()> {
        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                unsafe { RoUninitialize() }
            }
        }
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        let _apartment = Apartment;
        let mut saved = PAUSED.lock();
        if pause && saved.is_none() {
            let session = Manager::RequestAsync()?.join()?.GetCurrentSession()?;
            if session.GetPlaybackInfo()?.PlaybackStatus()? == Status::Playing
                && session.TryPauseAsync()?.join()?
            {
                *saved = Some(session);
            }
        } else if !pause {
            if let Some(session) = saved.take() {
                if session.GetPlaybackInfo()?.PlaybackStatus()? == Status::Paused {
                    session.TryPlayAsync()?.join()?;
                }
            }
        }
        Ok(())
    }
}
