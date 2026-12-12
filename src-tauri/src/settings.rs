// Config persistence — ~/.config/turbotalk/config.toml
use parking_lot::RwLock;
use serde::{Deserialize, Deserializer, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// Process-wide cache for the parsed `Config`. Populated lazily on first
/// `load()` and on every `save_config` IPC call. Cache misses fall through to
/// disk so the cache is strictly an optimization — never a hard dependency.
static CACHE: OnceLock<RwLock<Option<Arc<Config>>>> = OnceLock::new();

fn cache() -> &'static RwLock<Option<Arc<Config>>> {
    CACHE.get_or_init(|| RwLock::new(None))
}

/// Maximum number of history entries persisted to disk. Enforced inside
/// `save_history` so the frontend can't accidentally grow the file unboundedly.
pub const HISTORY_LIMIT: usize = 50;

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct Config {
    #[serde(default)]
    pub whisper: WhisperConfig,
    #[serde(default)]
    pub cleanup: CleanupConfig,
    #[serde(default)]
    pub audio: AudioConfig,
    #[serde(default)]
    pub hotkey: HotkeyConfig,
    #[serde(default = "default_theme")]
    pub theme: String,
    /// How long to keep history entries. "restart" clears on launch; "1d"/"5d"/"10d"/"30d"
    /// removes entries older than N days. Default is "10d".
    #[serde(default = "default_history_auto_delete")]
    pub history_auto_delete: String,
    /// Whether to persist history entries to disk. Default: true (preserve existing behavior).
    /// When false, no new history entries are written — existing history on disk is untouched.
    #[serde(default = "default_true")]
    pub save_history: bool,
    /// Whether to show the floating recording overlay pill during recording.
    /// When false, the overlay window is hidden — the tray icon still reflects state.
    #[serde(default = "default_true")]
    pub show_overlay: bool,
    /// Visual density for the floating overlay: "small", "medium" (default),
    /// or "large". Existing configs with `show_overlay = true` behave as medium.
    #[serde(default = "default_overlay_size")]
    pub overlay_size: String,
    /// Where on the screen the overlay pill anchors: "bottom" (default) or "top".
    /// Anything else is treated as "bottom" by the positioning code.
    #[serde(default = "default_overlay_position")]
    pub overlay_position: String,
    /// Play a sound cue when recording starts.
    #[serde(default)]
    pub sound_on_start: bool,
    /// Play a sound cue when transcription finishes and text is pasted.
    #[serde(default)]
    pub sound_on_finish: bool,
    /// Play a soft chime when a recording is cancelled (Escape, tap-mash, or
    /// tray click). Defaults off to match the rest of the audio cues.
    #[serde(default)]
    pub sound_on_cancel: bool,
    /// Play an error beep when dictation is filtered or pasted with issues.
    #[serde(default = "default_sound_on_error")]
    pub sound_on_error: bool,
    /// Volume for sound cues, 0.0–1.0.
    #[serde(default = "default_sound_volume")]
    pub sound_volume: f32,
    /// Which transcription backend family to use. Default: Parakeet.
    #[serde(default)]
    pub backend: BackendFamily,
    /// Active variant within the chosen backend family — e.g. "tdt-0.6b-v2"
    /// for Parakeet. Empty means use the family default in
    /// `resolve_backend_variant`.
    #[serde(default)]
    pub backend_variant: String,
    /// Show the version splash window at app startup. Defaults on.
    #[serde(default = "default_true")]
    pub show_splash: bool,
    /// Pause media playback (music, podcasts) when dictation starts, then
    /// resume when the transcript is pasted. Defaults on.
    #[serde(default = "default_true")]
    pub pause_media_on_dictate: bool,
    /// Restore the clipboard contents that existed before auto-paste. Defaults on.
    #[serde(default = "default_true")]
    pub restore_clipboard: bool,
    /// Experimental: send Cmd+V via CGEventPost instead of osascript (falls
    /// back to osascript on error). macOS only. Defaults off.
    #[serde(default)]
    pub native_paste_keystroke: bool,
    /// Experimental: paste each complete sentence while still speaking instead
    /// of one block at the end. Disables Parakeet's end-of-dictation
    /// re-transcription. Defaults off.
    #[serde(default)]
    pub live_paste: bool,
    /// Write every dictation transcript, in plaintext, to the local
    /// `transcripts.*.log` debug files. Opt-in; defaults off.
    #[serde(default)]
    pub log_transcripts: bool,
}

fn default_sound_volume() -> f32 {
    0.5
}

fn default_sound_on_error() -> bool {
    true
}

fn default_theme() -> String {
    "auto".into()
}
fn default_history_auto_delete() -> String {
    "10d".into()
}
fn default_overlay_position() -> String {
    "bottom".into()
}
fn default_overlay_size() -> String {
    "medium".into()
}
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct WhisperConfig {
    pub bin: String,
    pub model: String,
    #[serde(default)]
    pub models: Vec<String>,
    /// Enable Silero VAD pre-filter in whisper-server. When true, the server
    /// skips silent regions before the decoder runs, preventing hallucination
    /// on silence and speeding up transcription of recordings with long pauses.
    /// Toggle off if a quiet speaking voice triggers false negatives.
    #[serde(default = "default_true")]
    pub vad_enabled: bool,
}

/// Which transcription backend family to use.
///
/// Persisted as lowercase ("whisper" / "parakeet").
/// Legacy "moonshine" configs are accepted on load and normalized to Parakeet.
#[derive(Debug, Clone, Default, PartialEq, Serialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum BackendFamily {
    Whisper,
    #[default]
    Parakeet,
}

impl<'de> Deserialize<'de> for BackendFamily {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct BackendFamilyVisitor;

        impl<'de> serde::de::Visitor<'de> for BackendFamilyVisitor {
            type Value = BackendFamily;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str(r#"one of "whisper" or "parakeet""#)
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match value {
                    "whisper" => Ok(BackendFamily::Whisper),
                    // "moonshine" accepted for backward compat — maps to Parakeet.
                    "parakeet" | "moonshine" => Ok(BackendFamily::Parakeet),
                    other => Err(E::unknown_variant(other, &["whisper", "parakeet"])),
                }
            }
        }

        deserializer.deserialize_str(BackendFamilyVisitor)
    }
}

/// Resolve the active ONNX/Whisper variant string for the current config.
pub fn resolve_backend_variant(cfg: &Config) -> String {
    if !cfg.backend_variant.trim().is_empty() {
        return cfg.backend_variant.clone();
    }
    match cfg.backend {
        BackendFamily::Parakeet => "tdt-0.6b-v2".into(),
        BackendFamily::Whisper => String::new(),
    }
}

/// Cleanup mode. Persisted as lowercase ("off" / "text_formatter").
///
/// Typed so a typo in config.toml fails to deserialize rather than silently
/// degrading to a default behavior.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum CleanupMode {
    #[default]
    Off,
    #[serde(rename = "text_formatter")]
    TextFormatter,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct CleanupConfig {
    pub mode: CleanupMode,
    /// Legacy (Ollama support was removed); kept so existing config files and the frontend round-trip.
    pub ollama_url: String,
    pub classifier_model: String,
    /// Domain vocabulary for ASR prompt bias — words/phrases whisper tends to
    /// mishear, passed as `--prompt` during transcription.
    #[serde(default)]
    pub vocabulary: Vec<String>,
    /// Anti-vocabulary: word-to-word replacement or word removal applied after
    /// all other cleanup. Each entry is either a bare word (removed entirely)
    /// or a "from=to" pair (replaced). Intended for persistent spelling errors
    /// from the transcriber (e.g. "groq=grok").
    #[serde(default)]
    pub antivocabulary: Vec<String>,
    /// TextFormatter: convert spoken punctuation ("type comma" → ",")
    #[serde(default = "default_true")]
    pub format_punctuation: bool,
    /// TextFormatter: convert slash commands and @mentions
    #[serde(default = "default_true")]
    pub format_literal: bool,
    /// TextFormatter: strip filler words (um, uh, er, hmm, hm)
    #[serde(default = "default_true")]
    pub format_strip_fillers: bool,
    /// TextFormatter: strip trailing whisper artifacts ( "...", " .")
    #[serde(default = "default_true")]
    pub format_strip_artifacts: bool,
    /// TextFormatter: capitalize the first letter
    #[serde(default = "default_true")]
    pub format_capitalize: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct AudioConfig {
    pub device: String,
    /// Mic warmth: how long the cpal input stream stays open after a recording
    /// ends, in seconds. Trade-off: warm = no CoreAudio cold-start on the next
    /// press (≈200 ms saved); cold = macOS restores
    /// normal system audio routing immediately (YouTube/music stops sounding
    /// like a phone call). 0 = OFF (close immediately on stop).
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u32,
}

fn default_idle_timeout_secs() -> u32 {
    // Default OFF: close the cpal input stream as soon as a recording ends so
    // macOS restores normal system audio routing (Bluetooth A2DP, no orange
    // mic dot). The field stays in `Config` for power users who want to
    // re-enable warmth by editing config.toml directly. See
    // `audio.rs::idle_timeout_from_settings` for the read site.
    0
}

impl Default for WhisperConfig {
    fn default() -> Self {
        Self {
            bin: "auto".into(),
            models: vec![],
            model: String::new(),
            vad_enabled: true,
        }
    }
}

impl Default for CleanupConfig {
    fn default() -> Self {
        Self {
            mode: CleanupMode::default(),
            ollama_url: "http://localhost:11434".into(),
            classifier_model: "llama3.2:3b".into(),
            vocabulary: vec![],
            antivocabulary: vec![],
            format_punctuation: true,
            format_literal: true,
            format_strip_fillers: true,
            format_strip_artifacts: true,
            format_capitalize: true,
        }
    }
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            device: "default".into(),
            idle_timeout_secs: default_idle_timeout_secs(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct HotkeyConfig {
    pub key: String, // "right_option" | "right_control" | "f13"–"f19" (mac) / "f13"–"f24" (win) | etc.
    pub mode: String, // "hold" | "toggle" | "auto"
    /// Cancel an in-flight recording when the user presses Escape. Read on
    /// every keystroke from the global hotkey listener — only acts while the
    /// recorder is busy, so Escape passes through to the focused app
    /// otherwise.
    #[serde(default = "default_true")]
    pub cancel_on_esc: bool,
    /// Cancel an in-flight recording when the user holds the trigger key for
    /// `HOLD_CANCEL_DURATION` (1000 ms) while the recorder is Recording or
    /// Transcribing. Lets the user abort without reaching for Escape.
    #[serde(default = "default_true")]
    pub cancel_on_hold: bool,
    /// Auto mode only: tap threshold in ms. A press-release shorter than
    /// this is treated as a toggle tap (start → hands-free); longer is
    /// treated as push-to-talk (start on press, stop on release).
    #[serde(default = "default_auto_threshold")]
    pub auto_tap_threshold_ms: u64,
}

fn default_auto_threshold() -> u64 {
    400
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        #[cfg(target_os = "macos")]
        let key = "right_option";
        #[cfg(not(target_os = "macos"))]
        let key = "right_control";

        #[cfg(target_os = "windows")]
        let mode = "toggle";
        #[cfg(not(target_os = "windows"))]
        let mode = "hold";

        Self {
            key: key.into(),
            mode: mode.into(),
            cancel_on_esc: true,
            cancel_on_hold: true,
            auto_tap_threshold_ms: 400,
        }
    }
}

/// One-time platform fixes for hotkey config saved on another OS or from an
/// older default. Returns `true` when `cfg` was modified (caller may persist).
#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
pub fn migrate_platform_defaults(cfg: &mut Config) -> bool {
    #[cfg(target_os = "windows")]
    {
        let mut changed = false;
        // Numpad keys were removed from the UI (v0.9.6); migrate to platform default.
        if cfg.hotkey.key.starts_with("numpad_") {
            tracing::info!(
                "[settings] Windows: migrating numpad hotkey {} → right_control",
                cfg.hotkey.key
            );
            cfg.hotkey.key = "right_control".into();
            changed = true;
        }
        if cfg.hotkey.key == "right_option" {
            tracing::info!("[settings] Windows: allowing right_option (right Alt) hotkey");
        }
        changed
    }
    #[cfg(not(target_os = "windows"))]
    {
        let mut changed = false;
        // Numpad keys were removed from the UI (v0.9.6); migrate to platform default.
        if cfg.hotkey.key.starts_with("numpad_") {
            tracing::info!(
                "[settings] macOS: migrating numpad hotkey {} → right_option",
                cfg.hotkey.key
            );
            cfg.hotkey.key = "right_option".into();
            changed = true;
        }
        changed
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            whisper: WhisperConfig::default(),
            cleanup: CleanupConfig::default(),
            audio: AudioConfig::default(),
            hotkey: HotkeyConfig::default(),
            theme: default_theme(),
            history_auto_delete: default_history_auto_delete(),
            save_history: true,
            show_overlay: true,
            overlay_size: default_overlay_size(),
            overlay_position: default_overlay_position(),
            sound_on_start: true,
            sound_on_finish: false,
            sound_on_cancel: true,
            sound_on_error: true,
            sound_volume: 0.5,
            backend: BackendFamily::default(),
            backend_variant: String::new(),
            show_splash: true,
            pause_media_on_dictate: true,
            restore_clipboard: true,
            native_paste_keystroke: false,
            live_paste: false,
            log_transcripts: false,
        }
    }
}

/// Filter history entries according to the configured auto-delete policy.
/// - `"restart"` → clear all entries on app launch
/// - `"1d"` / `"5d"` / `"10d"` / `"30d"` → remove entries older than N days
/// - unknown values → keep all (no-op)
pub fn filter_history_by_policy(entries: Vec<HistoryEntry>, policy: &str) -> Vec<HistoryEntry> {
    if policy == "restart" {
        return vec![];
    }
    let days: u64 = match policy {
        "1d" => 1,
        "5d" => 5,
        "10d" => 10,
        "30d" => 30,
        _ => return entries,
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let cutoff = now_ms.saturating_sub(days * 24 * 60 * 60 * 1000);
    entries.into_iter().filter(|e| e.ts >= cutoff).collect()
}

pub(crate) fn config_path() -> PathBuf {
    data_dir().join("config.toml")
}

/// Platform-aware data directory:
/// `dirs::config_dir()/turbotalk`:
/// - macOS: `~/Library/Application Support/turbotalk/`
/// - Linux: `~/.config/turbotalk/`
/// - Windows: `%APPDATA%/turbotalk/`
///
/// Debug builds (`tauri dev`, which also uses the `.dev` bundle identifier from
/// `tauri.dev.conf.json`) use `turbotalk-dev` instead, so a dev run never reads
/// or writes the installed app's config, history, models or onboarding flags.
/// This is chosen at compile time because `data_dir()` is needed before the
/// Tauri app (and its identifier) exists.
pub fn data_dir() -> PathBuf {
    let name = if cfg!(debug_assertions) {
        "turbotalk-dev"
    } else {
        "turbotalk"
    };
    dirs::config_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default())
        .join(name)
}

pub(crate) fn history_path() -> PathBuf {
    data_dir().join("history.json")
}

/// Legacy data directory used in v0.9 and earlier (hardcoded `~/.config/` under the
/// old `librewin/turbotalk` path). On macOS/Linux this was identical to the old
/// `data_dir()`. This exists only to migrate config from old installs.
fn legacy_data_dir() -> PathBuf {
    let mut p = dirs::home_dir().unwrap_or_default();
    p.push(".config/librewin/turbotalk");
    p
}

/// Create a directory and all parents, then set Unix permissions to owner-only
/// (0o700) on macOS/Linux. On Windows this is a no-op beyond `create_dir_all`
/// since `%APPDATA%` is already user-profile-scoped.
pub fn create_private_dir_all(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Atomically write `contents` to `path`: write a sibling temp file (owner-only
/// 0o600 on Unix, fsynced), then rename over the target. A crash mid-write
/// leaves the old file intact instead of a truncated one.
pub fn write_private_file(path: &std::path::Path, contents: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    let result = (|| {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct HistoryEntry {
    pub text: String,
    pub ts: u64,
    /// True when the transcript triggered a garbage/hallucination detector
    /// but was still pasted. Rendered with a yellow outline in the list.
    #[serde(default)]
    pub flaky: Option<bool>,
}

/// Result of loading history. `dropped` counts entries that failed per-entry
/// validation (malformed text/ts) so the caller can surface a single
/// aggregated `ui-error` instead of spamming one per drop.
pub struct LoadHistoryResult {
    pub entries: Vec<HistoryEntry>,
    pub dropped: usize,
}

pub fn load_history() -> Vec<HistoryEntry> {
    load_history_detailed().entries
}

pub fn load_history_detailed() -> LoadHistoryResult {
    load_history_detailed_at(&history_path())
}

/// Path-parameterized variant of `load_history_detailed` so tests can drive
/// the loader against a temp file without touching `~/.config/...`.
pub(crate) fn load_history_detailed_at(path: &std::path::Path) -> LoadHistoryResult {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return LoadHistoryResult {
            entries: vec![],
            dropped: 0,
        };
    };

    // Parse to a generic Value first so a single bogus entry doesn't poison the
    // whole file. Each element is then validated individually.
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&contents) else {
        tracing::warn!("[settings] history.json is not valid JSON; treating as empty");
        return LoadHistoryResult {
            entries: vec![],
            dropped: 0,
        };
    };

    let Some(arr) = value.as_array() else {
        tracing::warn!("[settings] history.json root is not an array; treating as empty");
        return LoadHistoryResult {
            entries: vec![],
            dropped: 0,
        };
    };

    let mut entries = Vec::with_capacity(arr.len());
    let mut dropped = 0usize;
    for v in arr {
        match serde_json::from_value::<HistoryEntry>(v.clone()) {
            Ok(entry) if !entry.text.is_empty() && entry.ts != 0 => entries.push(entry),
            Ok(_) => {
                tracing::warn!(
                    "[settings] dropping history entry with empty text or zero ts: {}",
                    v
                );
                dropped += 1;
            }
            Err(e) => {
                tracing::warn!("[settings] dropping malformed history entry ({}): {}", e, v);
                dropped += 1;
            }
        }
    }
    LoadHistoryResult { entries, dropped }
}

pub fn save_history(entries: &[HistoryEntry]) -> anyhow::Result<()> {
    save_history_at(&history_path(), entries)
}

/// Path-parameterized variant of `save_history` so tests can write to a temp
/// file. Enforces the same `HISTORY_LIMIT` truncation as the public API.
pub(crate) fn save_history_at(
    path: &std::path::Path,
    entries: &[HistoryEntry],
) -> anyhow::Result<()> {
    // Backend is the single source of truth for the on-disk size cap. The
    // frontend may pass a longer in-memory list; we trim here. History is
    // most-recent-first (see App.svelte transcript listener), so `truncate`
    // keeps the newest HISTORY_LIMIT entries.
    let trimmed: &[HistoryEntry] = if entries.len() > HISTORY_LIMIT {
        &entries[..HISTORY_LIMIT]
    } else {
        entries
    };
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    write_private_file(path, serde_json::to_string(trimmed)?.as_bytes())?;
    Ok(())
}

pub fn load() -> Arc<Config> {
    // Fast path: return a clone of the cached config if it's been populated.
    if let Some(cfg) = cache().read().as_ref() {
        return Arc::clone(cfg);
    }
    // Slow path: read from disk, then populate the cache.
    let cfg = load_detailed().config;
    let arc = Arc::new(cfg);
    *cache().write() = Some(Arc::clone(&arc));
    arc
}

/// Eagerly populate the cache from disk. Idempotent — subsequent calls are
/// cheap RAM reads. Call once during app setup so the first PTT-down doesn't
/// pay the disk read.
pub fn prime_cache() {
    let _ = load();
}

/// Replace the cached config with `cfg`. Call after `save(&cfg)` succeeds so
/// subsequent readers see the new values without going to disk.
pub fn update_cache(cfg: &Config) {
    *cache().write() = Some(Arc::new(cfg.clone()));
}

/// Drop the cached config so the next `load()` re-reads from disk. Useful for
/// tests and for any future code path that knows the on-disk file changed
/// behind our back.
pub fn invalidate_cache() {
    *cache().write() = None;
}

/// Read `overlay_position` from the cached config without cloning the full
/// `Config`. Called on PTT-down to position the overlay window.
pub fn overlay_position() -> String {
    cache()
        .read()
        .as_ref()
        .map(|c| c.overlay_position.clone())
        .unwrap_or_else(default_overlay_position)
}

/// Read `overlay_size` from the cached config without cloning the full
/// `Config`. Called on PTT-down to position the overlay window.
pub fn overlay_size() -> String {
    cache()
        .read()
        .as_ref()
        .map(|c| c.overlay_size.clone())
        .unwrap_or_else(default_overlay_size)
}

/// Read `pause_media_on_dictate` without cloning the full `Config`.
/// Called on every PTT-down/up to pause/resume media playback.
pub fn pause_media_on_dictate() -> bool {
    cache()
        .read()
        .as_ref()
        .map(|c| c.pause_media_on_dictate)
        .unwrap_or(true)
}

/// Read `audio.idle_timeout_secs` without cloning the full `Config`.
/// Called on every audio stop/cancel to determine idle watchdog timeout.
pub fn idle_timeout_secs() -> u32 {
    cache()
        .read()
        .as_ref()
        .map(|c| c.audio.idle_timeout_secs)
        .unwrap_or_else(default_idle_timeout_secs)
}

/// Read `audio.device` without cloning the full `Config`.
/// Called on every PTT-down to decide which audio device to open.
pub fn audio_device() -> String {
    cache()
        .read()
        .as_ref()
        .map(|c| c.audio.device.clone())
        .unwrap_or_else(|| "default".into())
}

/// Result of loading config. `parse_error` is `Some(message)` if the on-disk
/// TOML failed to parse (either strictly or after recovery) so the setup hook
/// in `lib.rs` can surface a single `ui-error` toast and the user knows their
/// edits weren't picked up.
pub struct LoadConfigResult {
    pub config: Config,
    pub parse_error: Option<String>,
}

/// One-time migration from legacy `~/.config/librewin/turbotalk/` to the new `turbotalk/` config dir.
/// On macOS/Linux both paths are identical (both resolve to `~/.config/`), so this
/// is a no-op. On Windows the legacy path doesn't exist, so this is also a no-op
/// for fresh installs.
///
/// Important: the new directory may already exist (created by first-run model
/// downloads or history writes) while config.toml is still at the legacy path.
/// We check individual files rather than bailing if the directory exists.
fn migrate_data_dir() {
    let new = data_dir();
    let old = legacy_data_dir();
    if old == new || !old.exists() || cfg!(debug_assertions) {
        return;
    }
    // Ensure the new directory exists (it usually does by now, but guard).
    if let Err(e) = create_private_dir_all(&new) {
        tracing::warn!("[settings] cannot create data dir {:?}: {e}", new);
        return;
    }
    // Migrate individual files that may only exist at the legacy path.
    migrate_file_if_newer(&old, &new, "config.toml");
    migrate_file_if_newer(&old, &new, "history.json");
    migrate_file_if_newer(&old, &new, "settings-ui.json");
    // Migrate the models directory — a one-time heavyweight copy, skip if target exists.
    let old_models = old.join("models");
    let new_models = new.join("models");
    if old_models.exists() && !new_models.exists() {
        tracing::info!("[settings] migrating models dir");
        match copy_dir_recursively(&old_models, &new_models) {
            Ok(()) => tracing::info!("[settings] models migration complete"),
            Err(e) => tracing::warn!("[settings] models migration failed: {e}"),
        }
    }
}

fn migrate_file_if_newer(old_dir: &std::path::Path, new_dir: &std::path::Path, name: &str) {
    let old_file = old_dir.join(name);
    let new_file = new_dir.join(name);
    if !old_file.exists() || new_file.exists() {
        return;
    }
    tracing::info!("[settings] migrating {} → {}", name, new_dir.display());
    if let Err(e) = std::fs::copy(&old_file, &new_file) {
        tracing::warn!("[settings] failed to migrate {}: {e}", name);
    }
}

fn copy_dir_recursively(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    if !dst.exists() {
        std::fs::create_dir_all(dst)?;
    }
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let src_path = entry.path();
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_recursively(&src_path, &dst_path)?;
        } else {
            std::fs::copy(&src_path, &dst_path)?;
        }
    }
    Ok(())
}

/// Copy an unparseable config to `<name>.bad-<epoch_secs>` next to it so a
/// later save (which replaces `config.toml`) cannot destroy the user's data.
/// Returns the backup path on success.
fn backup_bad_config_at(path: &std::path::Path) -> Option<PathBuf> {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let name = path.file_name()?.to_string_lossy().into_owned();
    let backup = path.with_file_name(format!("{name}.bad-{secs}"));
    let bytes = std::fs::read(path).ok()?;
    write_private_file(&backup, &bytes).ok()?;
    Some(backup)
}

/// True when it is safe to rewrite `config.toml` right after loading (startup
/// "write defaults on first run"). A config that failed to parse must NOT be
/// overwritten with defaults.
pub fn should_persist_after_load(result: &LoadConfigResult) -> bool {
    result.parse_error.is_none()
}

pub fn load_detailed() -> LoadConfigResult {
    migrate_data_dir();
    let path = config_path();
    let contents = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return LoadConfigResult {
                config: Config::default(),
                parse_error: None,
            };
        }
        Err(e) => {
            return LoadConfigResult {
                config: Config::default(),
                parse_error: Some(format!("config.toml could not be read; defaults used: {e}")),
            };
        }
    };
    // First attempt: strict parse.
    let strict_err = match toml::from_str::<Config>(&contents) {
        Ok(mut cfg) => {
            if migrate_platform_defaults(&mut cfg) {
                if let Err(e) = save(&cfg) {
                    tracing::warn!("[settings] failed to persist platform migration: {e}");
                }
            }
            return LoadConfigResult {
                config: cfg,
                parse_error: None,
            };
        }
        Err(e) => {
            tracing::warn!(
                "[settings] strict parse failed ({}); attempting recovery with default cleanup section",
                e
            );
            e.to_string()
        }
    };

    // Keep a copy of the file we could not parse before anything can replace it.
    if let Some(backup) = backup_bad_config_at(&path) {
        tracing::warn!(
            "[settings] unparseable config backed up to {}",
            backup.display()
        );
    }

    // Recovery attempt: parse as a generic table, replace the cleanup section
    // with default, and try again. This catches the common case where an old
    // `mode = "<typo>"` makes the new `CleanupMode` enum reject the file.
    if let Ok(mut value) = toml::from_str::<toml::Value>(&contents) {
        if let Some(table) = value.as_table_mut() {
            if table.contains_key("cleanup") {
                tracing::warn!(
                    "[settings] cleanup section invalid (likely unknown mode value); resetting to defaults"
                );
                table.remove("cleanup");
            }
        }
        if let Ok(mut cfg) = value.try_into::<Config>() {
            if migrate_platform_defaults(&mut cfg) {
                if let Err(e) = save(&cfg) {
                    tracing::warn!("[settings] failed to persist platform migration: {e}");
                }
            }
            // Recovery succeeded — surface the original strict-parse error so
            // the user knows the cleanup section was reset.
            return LoadConfigResult {
                config: cfg,
                parse_error: Some(format!("config.toml partially recovered: {}", strict_err)),
            };
        }
    }

    tracing::warn!("[settings] recovery failed, using full defaults");
    LoadConfigResult {
        config: Config::default(),
        parse_error: Some(format!(
            "config.toml could not be parsed; defaults used: {}",
            strict_err
        )),
    }
}

/// Canonical models directory under `data_dir()` (e.g. `~/.config/turbotalk/models/`
/// on macOS/Linux, `%APPDATA%/turbotalk/models/` on Windows).
/// Returns `None` if the directory does not exist or cannot be canonicalized.
pub(crate) fn canonical_models_dir() -> Option<PathBuf> {
    let dir = data_dir().join("models");
    dir.canonicalize().ok()
}

pub fn scan_models_dir() -> Vec<String> {
    let Some(canon_dir) = canonical_models_dir() else {
        return vec![];
    };
    scan_models_dir_in(&canon_dir)
}

/// Inner helper: scans a pre-canonicalized models directory for `.bin` files,
/// rejecting any entry whose canonical target escapes the directory.
///
/// Extracted from `scan_models_dir` so unit tests can drive the symlink-escape
/// logic against a temp dir without having to clobber `$HOME`.
pub(crate) fn scan_models_dir_in(canon_dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(canon_dir) else {
        return vec![];
    };
    let mut paths: Vec<String> = entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            if !p.extension().is_some_and(|x| x == "bin") {
                return None;
            }
            // Resolve symlinks; reject anything that escapes the models dir.
            let canon = p.canonicalize().ok()?;
            if !canon.starts_with(canon_dir) {
                tracing::warn!(
                    "[settings] skipping model outside models dir: {:?} -> {:?}",
                    p,
                    canon
                );
                return None;
            }
            Some(canon.to_string_lossy().into_owned())
        })
        .collect();
    paths.sort();
    paths
}

pub fn save(cfg: &Config) -> anyhow::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        create_private_dir_all(parent)?;
    }
    let contents = toml::to_string_pretty(cfg)?;
    write_private_file(&path, contents.as_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_paste_defaults_off() {
        assert!(!Config::default().live_paste);
        let cfg: Config = toml::from_str("").unwrap();
        assert!(!cfg.live_paste);
    }

    #[test]
    fn native_paste_keystroke_defaults_off() {
        assert!(!Config::default().native_paste_keystroke);
        let cfg: Config = toml::from_str("").unwrap();
        assert!(!cfg.native_paste_keystroke);
    }

    #[test]
    fn cleanup_mode_accepts_known_lowercase_tokens() {
        assert_eq!(
            serde_json::from_str::<CleanupMode>("\"off\"").unwrap(),
            CleanupMode::Off
        );
        assert_eq!(
            serde_json::from_str::<CleanupMode>("\"text_formatter\"").unwrap(),
            CleanupMode::TextFormatter
        );
    }

    #[test]
    fn cleanup_mode_rejects_typo() {
        // The typo case is the load-bearing one: it's why we made this enum
        // strict instead of falling back to a default. A misspelled mode
        // value in config.toml must fail to deserialize so the recovery path
        // in `load_detailed` can surface a `ui-error` to the user.
        assert!(serde_json::from_str::<CleanupMode>("\"chaperon\"").is_err());
    }

    #[test]
    fn cleanup_mode_is_case_sensitive_lowercase() {
        // serde rename_all = "lowercase" only matches the lowercase form.
        assert!(serde_json::from_str::<CleanupMode>("\"OFF\"").is_err());
        assert!(serde_json::from_str::<CleanupMode>("\"Off\"").is_err());
        assert!(serde_json::from_str::<CleanupMode>("\"TextFormatter\"").is_err());
    }

    #[test]
    fn backend_family_accepts_legacy_moonshine_alias() {
        assert_eq!(
            serde_json::from_str::<BackendFamily>("\"moonshine\"").unwrap(),
            BackendFamily::Parakeet
        );
    }

    #[test]
    fn default_config_does_not_select_missing_model() {
        let cfg = Config::default();
        assert_eq!(cfg.whisper.model, "");
        assert!(
            cfg.whisper.models.is_empty(),
            "fresh installs must not show a placeholder path as an installed model"
        );
    }

    // ----------------------------------------------------------------------
    // scan_models_dir path-traversal hardening.
    //
    // `scan_models_dir_in` is the testable inner helper extracted from
    // `scan_models_dir`. We drive it against a tempdir so the test does not
    // depend on `~/.config/turbotalk/models` existing or being safe
    // to mutate, and so the symlink-escape case is fully self-contained.

    #[test]
    fn scan_models_dir_in_returns_real_bin_files() {
        use std::fs;
        use tempfile::tempdir;

        let tmp = tempdir().expect("tempdir");
        let canon_dir = tmp.path().canonicalize().expect("canon dir");
        let real = canon_dir.join("ggml-base.en.bin");
        fs::write(&real, b"fake ggml").expect("write real");

        let found = scan_models_dir_in(&canon_dir);
        assert_eq!(found.len(), 1, "expected 1 model, got: {:?}", found);
        assert_eq!(found[0], real.canonicalize().unwrap().to_string_lossy());
    }

    #[test]
    fn scan_models_dir_in_ignores_non_bin_files() {
        use std::fs;
        use tempfile::tempdir;

        let tmp = tempdir().expect("tempdir");
        let canon_dir = tmp.path().canonicalize().expect("canon dir");
        fs::write(canon_dir.join("README.md"), b"docs").expect("write readme");
        fs::write(canon_dir.join("notes.txt"), b"notes").expect("write notes");

        let found = scan_models_dir_in(&canon_dir);
        assert!(
            found.is_empty(),
            "non-.bin files should be ignored, got: {:?}",
            found
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_models_dir_in_filters_symlink_escapes() {
        // Drop a real .bin inside the models dir, AND a symlink whose target
        // lives outside the models dir. Only the real .bin must be returned —
        // canonicalize() resolves the symlink before the starts_with check.
        use std::fs;
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        let tmp = tempdir().expect("tempdir");
        let canon_dir = tmp.path().canonicalize().expect("canon dir");

        // Real model — should be accepted.
        let real = canon_dir.join("ggml-base.en.bin");
        fs::write(&real, b"real bytes").expect("write real");

        // External target outside canon_dir.
        let outside = tempdir().expect("outside tempdir");
        let outside_canon = outside.path().canonicalize().expect("canon outside");
        let outside_target = outside_canon.join("evil.bin");
        fs::write(&outside_target, b"evil bytes").expect("write outside");

        // Symlink inside the models dir pointing at the outside target.
        let link = canon_dir.join("ggml-evil.bin");
        symlink(&outside_target, &link).expect("symlink");

        let found = scan_models_dir_in(&canon_dir);
        assert_eq!(
            found.len(),
            1,
            "only the real model should be returned, got: {:?}",
            found
        );
        assert_eq!(found[0], real.canonicalize().unwrap().to_string_lossy());
    }

    #[test]
    fn scan_models_dir_in_returns_empty_for_nonexistent_dir() {
        // If the directory doesn't exist, read_dir fails and we return [].
        let bogus = std::path::Path::new("/no/such/models/dir/anywhere");
        let found = scan_models_dir_in(bogus);
        assert!(found.is_empty());
    }

    // ----------------------------------------------------------------------
    // History pipeline hardening.
    //
    // These exercise `save_history_at` / `load_history_detailed_at` (the
    // path-parameterized variants of `save_history` / `load_history_detailed`)
    // so the on-disk path under `~/.config/turbotalk/` is never
    // touched. The public wrappers delegate through these helpers, so the
    // observable behavior is identical.

    /// 60 entries in → exactly HISTORY_LIMIT (50) entries persisted on disk.
    #[test]
    fn save_history_truncates_to_limit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");

        let entries: Vec<HistoryEntry> = (1..=60u64)
            .map(|ts| HistoryEntry {
                text: format!("entry {}", ts),
                ts,
                flaky: None,
            })
            .collect();

        save_history_at(&path, &entries).expect("save_history_at");

        let raw = std::fs::read_to_string(&path).expect("read history.json");
        let arr: Vec<serde_json::Value> = serde_json::from_str(&raw).expect("parse JSON");
        assert_eq!(
            arr.len(),
            HISTORY_LIMIT,
            "persisted file must be capped at HISTORY_LIMIT"
        );
    }

    /// Convention is most-recent-first (see App.svelte transcript listener).
    /// `truncate` keeps `entries[..50]` — the FIRST 50 of the input, which
    /// by convention are the newest. Input timestamps 1..=60 — verify the
    /// persisted slice is timestamps 1..=50 ("newest 50") and ts=51..=60
    /// (the oldest 10) are dropped.
    #[test]
    fn save_history_keeps_newest_drops_oldest() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");

        // Most-recent-first: index 0 (ts=1) is "newest", index 59 (ts=60) is
        // "oldest". Truncation keeps the first HISTORY_LIMIT, dropping the tail.
        let entries: Vec<HistoryEntry> = (1..=60u64)
            .map(|ts| HistoryEntry {
                text: format!("entry {}", ts),
                ts,
                flaky: None,
            })
            .collect();

        save_history_at(&path, &entries).expect("save_history_at");
        let loaded = load_history_detailed_at(&path);
        assert_eq!(loaded.entries.len(), HISTORY_LIMIT);
        assert_eq!(loaded.dropped, 0);

        let kept_ts: Vec<u64> = loaded.entries.iter().map(|e| e.ts).collect();
        let expected_ts: Vec<u64> = (1..=50u64).collect();
        assert_eq!(
            kept_ts, expected_ts,
            "truncation must drop the tail (oldest), not the head (newest)"
        );
    }

    /// Per-entry validation: 3 valid, 1 with `text=null`, 1 with `ts` as a
    /// string. Loader returns the 3 valid entries and counts 2 drops — it
    /// must NOT fail the whole file because of malformed siblings.
    #[test]
    fn load_history_drops_only_malformed_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");

        let raw = r#"[
            {"text": "alpha", "ts": 100},
            {"text": null, "ts": 200},
            {"text": "beta", "ts": 300},
            {"text": "gamma", "ts": "not-a-number"},
            {"text": "delta", "ts": 400}
        ]"#;
        std::fs::write(&path, raw).expect("write history.json");

        let result = load_history_detailed_at(&path);
        assert_eq!(
            result.entries.len(),
            3,
            "exactly the 3 well-formed entries should survive"
        );
        assert_eq!(
            result.dropped, 2,
            "the 2 malformed entries should be counted as dropped"
        );

        let texts: Vec<&str> = result.entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, vec!["alpha", "beta", "delta"]);
    }

    /// File parses as a JSON array but every element is malformed → empty
    /// Vec, no panic. `dropped` reflects the count of rejections.
    #[test]
    fn load_history_all_malformed_returns_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");

        let raw = r#"[
            {"text": null, "ts": 1},
            {"text": "ok", "ts": "stringy"},
            {"foo": "bar"}
        ]"#;
        std::fs::write(&path, raw).expect("write history.json");

        let result = load_history_detailed_at(&path);
        assert!(result.entries.is_empty(), "no valid entries should survive");
        assert_eq!(result.dropped, 3);
    }

    /// File contents are not JSON at all → empty Vec, no panic, dropped=0
    /// (the file as a whole is treated as empty rather than per-entry-dropped).
    #[test]
    fn load_history_non_json_garbage_returns_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");
        std::fs::write(&path, "not json").expect("write history.json");

        let result = load_history_detailed_at(&path);
        assert!(result.entries.is_empty());
        assert_eq!(result.dropped, 0);
    }

    /// Empty `text` is filtered at load even though serde would accept it.
    #[test]
    fn load_history_rejects_empty_text() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");

        let raw = r#"[{"text": "", "ts": 12345}]"#;
        std::fs::write(&path, raw).expect("write history.json");

        let result = load_history_detailed_at(&path);
        assert!(result.entries.is_empty(), "empty text must be filtered");
        assert_eq!(result.dropped, 1);
    }

    // ----------------------------------------------------------------------
    // Process-wide settings cache.
    //
    // The cache is a static `OnceLock<RwLock<Option<Config>>>`, so any test
    // that mutates it must run serially with the others — `serial_test` does
    // that without us having to stand up a separate harness.

    #[test]
    #[serial_test::serial]
    fn prime_cache_then_load_returns_same_struct() {
        invalidate_cache();
        prime_cache();
        let a = load();
        let b = load();
        // Same theme + audio device is a fine equality proxy — the on-disk
        // file (or default) drives both reads, so consecutive calls must
        // agree field-for-field.
        assert_eq!(a.theme, b.theme);
        assert_eq!(a.audio.device, b.audio.device);
        assert_eq!(a.hotkey.key, b.hotkey.key);
    }

    #[test]
    #[serial_test::serial]
    fn update_cache_takes_effect_on_next_load() {
        invalidate_cache();
        let mut modified = Config::default();
        modified.audio.device = "TASK-38-test-device".into();
        modified.theme = "task-38-test-theme".into();
        update_cache(&modified);

        let got = load();
        assert_eq!(got.audio.device, "TASK-38-test-device");
        assert_eq!(got.theme, "task-38-test-theme");
    }

    #[test]
    #[serial_test::serial]
    fn invalidate_cache_forces_reread() {
        // Plant a sentinel value via the cache, then invalidate. The next
        // load() must NOT return the sentinel — it has to fall through to
        // disk (or defaults if the disk file is absent).
        let mut sentinel = Config::default();
        sentinel.audio.device = "TASK-38-sentinel-should-be-cleared".into();
        update_cache(&sentinel);
        assert_eq!(load().audio.device, "TASK-38-sentinel-should-be-cleared");

        invalidate_cache();
        let after = load();
        assert_ne!(
            after.audio.device, "TASK-38-sentinel-should-be-cleared",
            "invalidate_cache must drop the sentinel; next load should re-read"
        );
    }

    /// `ts == 0` is treated as a sentinel "no timestamp" and filtered.
    #[test]
    fn load_history_rejects_zero_ts() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("history.json");

        let raw = r#"[{"text": "hello", "ts": 0}]"#;
        std::fs::write(&path, raw).expect("write history.json");

        let result = load_history_detailed_at(&path);
        assert!(result.entries.is_empty(), "ts=0 must be filtered");
        assert_eq!(result.dropped, 1);
    }

    // ----------------------------------------------------------------------
    // Private directory and file permission helpers.

    #[test]
    fn create_private_dir_all_creates_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sub = dir.path().join("a").join("b").join("c");

        create_private_dir_all(&sub).expect("create_private_dir_all");
        assert!(sub.exists(), "directory should exist");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&sub).expect("metadata");
            let mode = meta.permissions().mode();
            // On Unix, 0o700 permissions: owner rwx, no group/other access.
            // The exact bits depend on umask interaction with create_dir_all,
            // but set_permissions after creation enforces 0o700.
            assert_eq!(
                mode & 0o777,
                0o700,
                "directory permissions must be owner-only (0o700), got {:#o}",
                mode
            );
        }
    }

    #[test]
    fn write_private_file_creates_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.json");

        write_private_file(&path, b"hello world").expect("write_private_file");
        assert!(path.exists(), "file should exist");

        let contents = std::fs::read_to_string(&path).expect("read");
        assert_eq!(contents, "hello world");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&path).expect("metadata");
            let mode = meta.permissions().mode();
            // The mode(0o600) in OpenOptions sets the file creation mask;
            // umask may still clear bits, so check that group/other have no
            // read access rather than asserting an exact match.
            let group_other_read = mode & 0o044;
            assert_eq!(
                group_other_read, 0,
                "file must not be readable by group/other (got {:#o})",
                mode
            );
        }
    }

    #[test]
    fn write_private_file_overwrites_existing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("test.json");

        write_private_file(&path, b"first").expect("first write");
        write_private_file(&path, b"second").expect("second write");

        let contents = std::fs::read_to_string(&path).expect("read");
        assert_eq!(contents, "second", "file must be overwritten");
    }

    #[test]
    fn bad_config_is_backed_up_and_not_persisted() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "hotkey = [[[ not toml").unwrap();
        let backup = backup_bad_config_at(&path).expect("backup");
        assert_eq!(
            std::fs::read_to_string(backup).unwrap(),
            "hotkey = [[[ not toml"
        );
        let bad = LoadConfigResult {
            config: Config::default(),
            parse_error: Some("x".into()),
        };
        assert!(!should_persist_after_load(&bad));
        let ok = LoadConfigResult {
            config: Config::default(),
            parse_error: None,
        };
        assert!(should_persist_after_load(&ok));
    }

    #[test]
    fn write_private_file_is_atomic_and_leaves_no_temp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cfg.toml");
        write_private_file(&path, b"one").expect("write");
        write_private_file(&path, b"two").expect("rewrite");
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            vec!["cfg.toml".to_string()],
            "no temp files left behind"
        );
    }

    #[test]
    fn save_history_at_uses_private_permissions() {
        // Verify that save_history_at produces files with the same privacy
        // guarantees enforced by the helper — this is the real integration
        // test for the history write path.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sub").join("history.json");

        let entries = vec![HistoryEntry {
            text: "test".into(),
            ts: 1,
            flaky: None,
        }];
        save_history_at(&path, &entries).expect("save_history_at");
        assert!(path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&path).expect("metadata");
            let mode = meta.permissions().mode();
            let group_other_read = mode & 0o044;
            assert_eq!(
                group_other_read, 0,
                "history.json must not be group/other readable (got {:#o})",
                mode
            );
        }
    }

    #[test]
    fn save_uses_private_permissions() {
        // Verify that config saves produce files with owner-only permissions.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");

        // Write directly through the private helper to simulate what save()
        // does — we can't call save() itself because it always writes to the
        // real config_path().
        write_private_file(
            &path,
            toml::to_string_pretty(&Config::default())
                .unwrap()
                .as_bytes(),
        )
        .expect("write config");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(&path).expect("metadata");
            let mode = meta.permissions().mode();
            let group_other_read = mode & 0o044;
            assert_eq!(
                group_other_read, 0,
                "config file must not be group/other readable (got {:#o})",
                mode
            );
        }
    }
}
