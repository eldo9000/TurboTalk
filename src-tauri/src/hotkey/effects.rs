//! Side effects of the dictation lifecycle: audio chimes, UI event emission and
//! thread-priority tweaks. No state machine logic lives here.

use tauri::{AppHandle, Emitter};

/// Payload for the additive `dictation-stage` event.
/// Frontend listeners may ignore this entirely; existing events
/// (`ptt-down`, `ptt-up`, `transcript`, `recording-discarded`, …) are
/// preserved unchanged for backward compatibility.
#[derive(Clone, serde::Serialize)]
pub(super) struct DictationStage {
    job_id: u64,
    stage: &'static str,
}

pub(super) fn emit_stage(app: &AppHandle, job_id: u64, stage: &'static str) {
    tracing::debug!("[dictation job_id={}] stage={}", job_id, stage);
    emit_critical(app, "dictation-stage", DictationStage { job_id, stage });
}

#[derive(Clone, serde::Serialize)]
pub(super) struct UiError {
    pub kind: &'static str,
    pub message: String,
    pub recoverable: bool,
}

/// Emit a UI-critical event. Logs at warn-level if the emit fails (e.g. no
/// frontend listener is registered yet). Non-critical signals like
/// `audio-level` can keep using fire-and-forget `let _ = app.emit(...)`.
pub(super) fn emit_critical<P: serde::Serialize + Clone>(app: &AppHandle, event: &str, payload: P) {
    crate::diagnostic_log::emergency_trace(format!("[emit] {event}"));
    if let Err(e) = app.emit(event, payload) {
        crate::diagnostic_log::emergency_trace(format!("[emit-failed] {event} {e:?}"));
        tracing::warn!("[hotkey] failed to emit {}: {:?}", event, e);
    }
}

/// Audio cue events. Each maps to one of the four `sound_on_*` config
/// toggles and a distinct macOS system sound, so the user can keep them
/// individually on/off and tell them apart by ear.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ChimeEvent {
    Start,
    Finish,
    Cancel,
    Error,
}

/// Soft event chime. Played from the backend rather than the frontend
/// because the overlay window has `focus: false` and ignores cursor
/// events — WKWebView blocks `AudioContext` audio without a user
/// gesture, so a frontend Web Audio chime would be silently dropped.
/// Plays a system sound via `NSSound` on macOS (dispatched to the main
/// thread — AppKit classes are unreliable from background threads),
/// `MessageBeep` on Windows, no-op on Linux.
pub(crate) fn play_chime(app: &AppHandle, event: ChimeEvent) {
    #[cfg(target_os = "macos")]
    {
        let cfg = crate::settings::load();
        let enabled = match event {
            ChimeEvent::Start => cfg.sound_on_start,
            ChimeEvent::Finish => cfg.sound_on_finish,
            ChimeEvent::Cancel => cfg.sound_on_cancel,
            ChimeEvent::Error => cfg.sound_on_error,
        };
        if !enabled {
            return;
        }

        let sound_name: &'static str = match event {
            ChimeEvent::Start => "Pop",
            ChimeEvent::Finish => "Bottle",
            ChimeEvent::Cancel => "Tink",
            ChimeEvent::Error => "Basso",
        };

        let app = app.clone();
        let _ = app.run_on_main_thread(move || {
            use objc2_app_kit::NSSound;
            use objc2_foundation::NSString;

            let ns_name = NSString::from_str(sound_name);
            if let Some(ns_sound) = NSSound::soundNamed(&ns_name) {
                // The system cache holds its own permanent retain on
                // system sounds — we don't need to keep the Retained
                // alive; playback completes regardless of when our
                // reference drops.
                if ns_sound.play() {
                    tracing::info!("[chime] NSSound {}", sound_name);
                } else {
                    tracing::warn!("[chime] NSSound play returned NO for '{}'", sound_name);
                }
            } else {
                tracing::warn!(
                    "[chime] NSSound soundNamed returned null for '{}'",
                    sound_name
                );
            }
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        let cfg = crate::settings::load();
        let (enabled, _sound) = match event {
            // Sound choices are deliberate: short and "soft" by design, and
            // distinct enough that the five events are recognizable by ear.
            //   Pop    — quick percussive "go" for recording start
            //   Morse  — two-blip "thinking" pattern while transcribing
            //   Bottle — gentle glass clink at paste time
            //   Tink   — softest of the system sounds, paired with cancel
            //   Basso  — low, obvious beep for errors / filtered dictation
            ChimeEvent::Start => (cfg.sound_on_start, "/System/Library/Sounds/Pop.aiff"),
            ChimeEvent::Finish => (cfg.sound_on_finish, "/System/Library/Sounds/Bottle.aiff"),
            ChimeEvent::Cancel => (cfg.sound_on_cancel, "/System/Library/Sounds/Tink.aiff"),
            ChimeEvent::Error => (cfg.sound_on_error, "/System/Library/Sounds/Basso.aiff"),
        };
        if !enabled {
            return;
        }
        #[cfg(target_os = "windows")]
        {
            use std::f32::consts::PI;
            use std::sync::OnceLock;

            const SAMPLE_RATE: u32 = 44100;

            #[link(name = "winmm")]
            extern "system" {
                fn PlaySoundW(
                    pszSound: *const std::ffi::c_void,
                    hmod: *mut std::ffi::c_void,
                    fdwSound: u32,
                );
            }
            const SND_ASYNC: u32 = 0x0001;
            const SND_MEMORY: u32 = 0x0004;
            const SND_NODEFAULT: u32 = 0x0002;

            /// A single oscillator: fixed or sweeping frequency.
            struct Partial {
                freq_start: f32,
                freq_end: f32,
                amp: f32,
            }

            fn make_wav(duration_secs: f32, attack_secs: f32, partials: &[Partial]) -> Vec<u8> {
                let num_samples = (SAMPLE_RATE as f32 * duration_secs) as usize;
                let data_size = num_samples as u32 * 2;
                let file_size = 36 + data_size;

                let mut wav = Vec::with_capacity(44 + data_size as usize);
                wav.extend(b"RIFF");
                wav.extend(&file_size.to_le_bytes());
                wav.extend(b"WAVE");
                wav.extend(b"fmt ");
                wav.extend(&16u32.to_le_bytes());
                wav.extend(&1u16.to_le_bytes());
                wav.extend(&1u16.to_le_bytes());
                wav.extend(&SAMPLE_RATE.to_le_bytes());
                wav.extend(&(SAMPLE_RATE * 2).to_le_bytes());
                wav.extend(&2u16.to_le_bytes());
                wav.extend(&16u16.to_le_bytes());
                wav.extend(b"data");
                wav.extend(&data_size.to_le_bytes());

                let decay_start = attack_secs / duration_secs;
                for i in 0..num_samples {
                    let t = i as f32 / SAMPLE_RATE as f32;
                    let pos = t / duration_secs;
                    let envelope = if pos < decay_start {
                        pos / decay_start
                    } else {
                        (-4.0 * (pos - decay_start) / (1.0 - decay_start)).exp()
                    };
                    let mut sample = 0.0;
                    for p in partials {
                        let freq = p.freq_start + (p.freq_end - p.freq_start) * pos;
                        sample += (2.0 * PI * freq * t).sin() * p.amp;
                    }
                    sample = (sample * envelope).clamp(-1.0, 1.0);
                    wav.extend(&((sample * i16::MAX as f32) as i16).to_le_bytes());
                }
                wav
            }

            fn get_wav(event: ChimeEvent) -> &'static [u8] {
                static POP: OnceLock<Vec<u8>> = OnceLock::new();
                static BOTTLE: OnceLock<Vec<u8>> = OnceLock::new();
                static TINK: OnceLock<Vec<u8>> = OnceLock::new();
                static BASSO: OnceLock<Vec<u8>> = OnceLock::new();
                match event {
                    // Pop — quick percussive click, mostly broad-spectrum transient.
                    // Short sine burst at ~700Hz with fast attack and sharp decay mimics
                    // the macOS "Pop" system sound (like a cork or finger snap).
                    ChimeEvent::Start => POP.get_or_init(|| {
                        make_wav(
                            0.04,
                            0.001,
                            &[
                                Partial {
                                    freq_start: 700.0,
                                    freq_end: 700.0,
                                    amp: 1.0,
                                },
                                Partial {
                                    freq_start: 1400.0,
                                    freq_end: 1400.0,
                                    amp: 0.25,
                                },
                            ],
                        )
                    }),
                    // Bottle — gentle glass clink. Uses inharmonic partials with
                    // faster high-frequency decay (higher partials have lower amp)
                    // to mimic the macOS "Bottle" system sound.
                    ChimeEvent::Finish => BOTTLE.get_or_init(|| {
                        make_wav(
                            0.18,
                            0.002,
                            &[
                                Partial {
                                    freq_start: 1100.0,
                                    freq_end: 1100.0,
                                    amp: 1.0,
                                },
                                Partial {
                                    freq_start: 1870.0,
                                    freq_end: 1870.0,
                                    amp: 0.3,
                                },
                                Partial {
                                    freq_start: 3080.0,
                                    freq_end: 3080.0,
                                    amp: 0.08,
                                },
                            ],
                        )
                    }),
                    // Tink — very soft, delicate high chime. The macOS "Tink" is
                    // the quietest and most delicate of the four.
                    ChimeEvent::Cancel => TINK.get_or_init(|| {
                        make_wav(
                            0.07,
                            0.002,
                            &[
                                Partial {
                                    freq_start: 2200.0,
                                    freq_end: 2200.0,
                                    amp: 1.0,
                                },
                                Partial {
                                    freq_start: 4400.0,
                                    freq_end: 4400.0,
                                    amp: 0.15,
                                },
                            ],
                        )
                    }),
                    // Basso — low descending bass note. Sweeps from ~200Hz down to
                    // ~110Hz with a harmonic at 2x, mimicking the macOS "Basso"
                    // cartoon-like descending tone.
                    ChimeEvent::Error => BASSO.get_or_init(|| {
                        make_wav(
                            0.35,
                            0.005,
                            &[
                                Partial {
                                    freq_start: 200.0,
                                    freq_end: 110.0,
                                    amp: 1.0,
                                },
                                Partial {
                                    freq_start: 400.0,
                                    freq_end: 220.0,
                                    amp: 0.25,
                                },
                            ],
                        )
                    }),
                }
            }

            let wav_data = get_wav(event);
            unsafe {
                PlaySoundW(
                    wav_data.as_ptr() as *const std::ffi::c_void,
                    std::ptr::null_mut(),
                    SND_ASYNC | SND_MEMORY | SND_NODEFAULT,
                );
            }
            tracing::info!("[chime] PlaySoundW ({:?})", event);
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = (cfg, sound);
        }
    }
}

// Boost thread priority on macOS via QoS
pub(super) fn boost_thread() {
    #[cfg(target_os = "macos")]
    unsafe {
        // QOS_CLASS_USER_INITIATED = 0x19
        extern "C" {
            fn pthread_set_qos_class_self_np(class: i32, relative_priority: i32) -> i32;
        }
        let _ = pthread_set_qos_class_self_np(0x19, 0);
    }
}

/// Resume media playback that `ptt_down` paused, when the user has
/// "pause media on dictate" enabled. `media_control::resume` is itself a no-op
/// unless something was actually paused, so this is safe to call from any
/// teardown path (and more than once).
pub(super) fn resume_media_if_enabled() {
    if crate::settings::pause_media_on_dictate() {
        crate::media_control::resume();
    }
}
