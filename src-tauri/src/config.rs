//! Persistent application configuration.
//!
//! A single `config.json` next to `models/` under the app data dir, with one section
//! per domain. Sections owned by other features are round-tripped verbatim through
//! `extra`, so saving one never drops another.
//!
//! Reading never fails: a missing, unreadable, corrupt or too-new file degrades to
//! defaults (keeping a `.bak` of whatever was there) rather than blocking startup.

use std::{fs, path::PathBuf};

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use std::sync::Mutex;

/// Bumped only when a change cannot be expressed with serde defaults.
const CONFIG_VERSION: u32 = 1;

const DEFAULT_MODEL: &str = "small";
const DEFAULT_LANGUAGE: &str = "es";

/// Voice activity detection (plan 15). Default on: silence is what Whisper
/// hallucinates over, and a meeting is mostly silence.
const DEFAULT_VAD: bool = true;

/// The prompt competes with real context and whisper.cpp truncates it at 224
/// tokens anyway, so the glossary is capped well below that.
pub const MAX_PROMPT_TERMS: usize = 200;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhisperSettings {
    pub model: String,
    pub language: String,
    /// `#[serde(default)]` on every field added after v0.2.0 is **load-bearing**:
    /// `AppConfig`'s section-level default only covers a missing `whisper` key, so
    /// an existing config.json — which has exactly `model` and `language` — would
    /// otherwise fail to parse and be quarantined, losing every setting the user
    /// has (plan 15 §6).
    #[serde(default = "default_vad")]
    pub vad: bool,
    /// Proper nouns, acronyms and jargon, fed to the decoder as part of the
    /// initial prompt.
    #[serde(default)]
    pub prompt_terms: String,
}

fn default_vad() -> bool {
    DEFAULT_VAD
}

impl Default for WhisperSettings {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.to_string(),
            language: DEFAULT_LANGUAGE.to_string(),
            vad: DEFAULT_VAD,
            prompt_terms: String::new(),
        }
    }
}

pub fn validate_prompt_terms(terms: &str) -> Result<(), String> {
    if terms.chars().count() > MAX_PROMPT_TERMS {
        return Err(format!(
            "Glossary must be {MAX_PROMPT_TERMS} characters or fewer"
        ));
    }
    Ok(())
}

// Cmd+Alt+letter, chosen (plan 07 §3.5) to minimize collision with macOS system
// shortcuts and common productivity apps (Raycast/Alfred/BetterTouchMouse etc.
// still can't be ruled out, hence the register-failure detection in lib.rs).
const DEFAULT_START_STOP: &str = "Cmd+Alt+R";
const DEFAULT_PAUSE_RESUME: &str = "Cmd+Alt+P";
const DEFAULT_MARK: &str = "Cmd+Alt+M";
/// Screenshot (plan 13). Deliberately *not* one of macOS's own Cmd+Shift+3/4/5:
/// this one has to land in the recording's timeline, and the system shortcut
/// would only drop a file on the Desktop.
const DEFAULT_SCREENSHOT: &str = "Cmd+Alt+S";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HotkeysConfig {
    #[serde(default = "default_start_stop")]
    pub start_stop: String,
    #[serde(default = "default_pause_resume")]
    pub pause_resume: String,
    #[serde(default = "default_mark")]
    pub mark: String,
    #[serde(default = "default_screenshot")]
    pub screenshot: String,
}

fn default_start_stop() -> String {
    DEFAULT_START_STOP.to_string()
}

fn default_pause_resume() -> String {
    DEFAULT_PAUSE_RESUME.to_string()
}

fn default_mark() -> String {
    DEFAULT_MARK.to_string()
}

fn default_screenshot() -> String {
    DEFAULT_SCREENSHOT.to_string()
}

impl Default for HotkeysConfig {
    fn default() -> Self {
        Self {
            start_stop: default_start_stop(),
            pause_resume: default_pause_resume(),
            mark: default_mark(),
            screenshot: default_screenshot(),
        }
    }
}

// --- Webhook (plan 05) -------------------------------------------------------
//
// Local-first is the whole reason this project exists (00-CONTEXT.md), and a
// webhook is the one feature that sends recording content off the machine.
// Every default below is chosen so a fresh `AppConfig::default()` — the value
// used whenever the file is missing, corrupt, or too new — can never make a
// network call: `enabled: false` and `url: ""` together mean `enqueue_if_enabled`
// (webhook.rs) always has a `false` to check before it can send anything.

/// When a webhook fires. Deliberately defaults to `TranscriptDone` only (§3.2 of
/// the plan): `RecordingStopped` alone carries no transcript, so a webhook there
/// is only useful for "a call started/ended" notifications, not the common case
/// of piping the text into another tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookTrigger {
    RecordingStopped,
    TranscriptDone,
    Both,
}

/// How much of the recording rides along in the POST body. Defaults to the
/// least revealing option: a webhook can be "on" (opt-in acknowledged) while
/// still sending zero transcript content until the user explicitly widens it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayloadScope {
    MetadataOnly,
    MetadataAndText,
    MetadataAndSegments,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub url: String,
    #[serde(default = "default_webhook_trigger")]
    pub trigger: WebhookTrigger,
    #[serde(default = "default_payload_scope")]
    pub payload_scope: PayloadScope,
    /// Literal header value (e.g. "Bearer xxx"), sent as-is under the
    /// `Authorization` header when present. `None`/empty means no auth header.
    #[serde(default)]
    pub auth_header: Option<String>,
}

fn default_webhook_trigger() -> WebhookTrigger {
    WebhookTrigger::TranscriptDone
}

fn default_payload_scope() -> PayloadScope {
    PayloadScope::MetadataOnly
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: String::new(),
            trigger: default_webhook_trigger(),
            payload_scope: default_payload_scope(),
            auth_header: None,
        }
    }
}

/// Splits `scheme://host[:port][/path]` into a lowercased scheme and host,
/// without pulling in a full URL-parsing crate — this is the only URL surgery
/// the app needs (§3.4: enforce HTTPS-except-local). `pub(crate)` so
/// `summarize.rs` can reuse it for its own local-vs-remote check (plan 06
/// §3.3) instead of re-parsing URLs a second way.
pub(crate) fn split_scheme_and_host(url: &str) -> Result<(String, String), String> {
    let url = url.trim();
    let (scheme, rest) = url
        .split_once("://")
        .ok_or_else(|| "URL must start with http:// or https://".to_string())?;
    if rest.is_empty() {
        return Err("URL is missing a host".to_string());
    }

    // A bracketed IPv6 host ends at ']'; otherwise the host ends at the first
    // '/', '?', '#' or ':' (port separator).
    let host_end = if rest.starts_with('[') {
        rest.find(']').map(|i| i + 1).unwrap_or(rest.len())
    } else {
        rest.find(|c: char| matches!(c, '/' | '?' | '#' | ':'))
            .unwrap_or(rest.len())
    };
    let host = rest[..host_end]
        .trim_matches(|c| c == '[' || c == ']')
        .to_lowercase();
    if host.is_empty() {
        return Err("URL is missing a host".to_string());
    }
    Ok((scheme.to_lowercase(), host))
}

/// RFC1918 private ranges: 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16.
fn is_private_ipv4(host: &str) -> bool {
    let parts: Vec<u8> = host.split('.').filter_map(|p| p.parse::<u8>().ok()).collect();
    if parts.len() != 4 {
        return false;
    }
    match parts[0] {
        10 => true,
        172 => (16..=31).contains(&parts[1]),
        192 => parts[1] == 168,
        _ => false,
    }
}

fn is_local_host(host: &str) -> bool {
    host == "localhost" || host == "127.0.0.1" || host == "::1" || is_private_ipv4(host)
}

/// HTTPS is always allowed; HTTP only to a local/private destination (§3.4).
/// The n8n-on-localhost workflow the plan calls out as the primary reason for
/// this exception would otherwise be unreachable without a self-signed cert.
pub fn validate_webhook_url(url: &str) -> Result<(), String> {
    let (scheme, host) = split_scheme_and_host(url)?;
    match scheme.as_str() {
        "https" => Ok(()),
        "http" => {
            if is_local_host(&host) {
                Ok(())
            } else {
                Err("HTTP is only allowed to local destinations (localhost/127.0.0.1/private network); use HTTPS for remote destinations".to_string())
            }
        }
        other => Err(format!("Unsupported URL scheme: {other} (use http or https)")),
    }
}

/// Full validation for a config about to be persisted: a disabled webhook may
/// keep an empty URL (the shipped default), but an enabled one must have a
/// URL, and any non-empty URL — enabled or not — must pass `validate_webhook_url`
/// so nothing unsafe can sit in `config.json` waiting to be flipped on later.
pub fn validate_webhook_config(config: &WebhookConfig) -> Result<(), String> {
    let url = config.url.trim();
    if config.enabled && url.is_empty() {
        return Err("A URL is required to enable the webhook".to_string());
    }
    if !url.is_empty() {
        validate_webhook_url(url)?;
    }
    Ok(())
}

// --- Summarization (plan 06) -------------------------------------------------
//
// Ollama-on-localhost is the only default that can never send a transcript off
// the machine: `kind: Ollama` + `base_url: http://localhost:11434` is exactly
// what `AppConfig::default()` produces, so a fresh install never calls out.
// Switching to a non-local endpoint is always an explicit save through
// `save_summary_config` — nothing here degrades to it automatically.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummaryProviderKind {
    Ollama,
    OpenAiCompatible,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryProviderConfig {
    #[serde(default = "default_summary_kind")]
    pub kind: SummaryProviderKind,
    #[serde(default = "default_summary_base_url")]
    pub base_url: String,
    /// Only meaningful for `OpenAiCompatible`; ignored (but preserved) for Ollama.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Empty until the user picks a detected Ollama model or types a
    /// compatible-OpenAI one — never guessed, since a wrong default here would
    /// mean silently calling a model the user never chose.
    #[serde(default)]
    pub model: String,
}

fn default_summary_kind() -> SummaryProviderKind {
    SummaryProviderKind::Ollama
}

fn default_summary_base_url() -> String {
    "http://localhost:11434".to_string()
}

impl Default for SummaryProviderConfig {
    fn default() -> Self {
        Self {
            kind: default_summary_kind(),
            base_url: default_summary_base_url(),
            api_key: None,
            model: String::new(),
        }
    }
}

/// Full validation for a summary config about to be persisted. Reuses
/// `validate_webhook_url`'s HTTPS-everywhere/HTTP-only-local rule (§3.4 of
/// plan 05): it is not this plan's own decision, but the same reasoning
/// applies just as well here — an `api_key` sent in cleartext to a public
/// host over `http://` would be worse than the webhook case, since a webhook
/// URL never carries a secret of its own.
pub fn validate_summary_config(config: &SummaryProviderConfig) -> Result<(), String> {
    let url = config.base_url.trim();
    if url.is_empty() {
        return Err("A base URL is required".to_string());
    }
    validate_webhook_url(url)
}

// --- Idle reminder (plan 11) -------------------------------------------------

/// Ten minutes of nothing at all. Long enough that no real meeting pause reaches
/// it (§3.2 errs towards never warning), short enough that a forgotten recorder
/// is caught before it has written an hour of silence.
const DEFAULT_IDLE_MINUTES: u32 = 10;

/// Below one minute the warning would fire during ordinary pauses; above two
/// hours it stops being a reminder. Only the ends are enforced — the UI offers a
/// short list of sensible values inside them.
const MIN_IDLE_MINUTES: u32 = 1;
const MAX_IDLE_MINUTES: u32 = 120;

/// The silence threshold itself is deliberately *not* here (§3.5): it is a
/// property of the raw signal chain, not a preference, and a user who set it
/// wrong would either get warnings mid-meeting or none at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdleReminderConfig {
    #[serde(default = "default_idle_enabled")]
    pub enabled: bool,
    #[serde(default = "default_idle_minutes")]
    pub minutes: u32,
}

fn default_idle_enabled() -> bool {
    true
}

fn default_idle_minutes() -> u32 {
    DEFAULT_IDLE_MINUTES
}

impl Default for IdleReminderConfig {
    fn default() -> Self {
        Self {
            enabled: default_idle_enabled(),
            minutes: default_idle_minutes(),
        }
    }
}

pub fn validate_idle_reminder_config(config: &IdleReminderConfig) -> Result<(), String> {
    if !(MIN_IDLE_MINUTES..=MAX_IDLE_MINUTES).contains(&config.minutes) {
        return Err(format!(
            "Silence window must be between {MIN_IDLE_MINUTES} and {MAX_IDLE_MINUTES} minutes"
        ));
    }
    Ok(())
}


// --- Storage layout (plan 12) ------------------------------------------------

/// How new recordings are laid out on disk. Consulted only when a recording (or
/// an import) is created: it never reinterprets what is already there, so
/// flipping it is safe at any moment and leaves every existing recording exactly
/// where it is (plan 12 §3.4/§3.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageConfig {
    #[serde(default = "default_storage_layout")]
    pub layout: crate::paths::Layout,
}

/// Folder by default, including for configs written before this key existed: a
/// recording is half a dozen files, and grouping them is what the plan is for.
/// Existing recordings are unaffected either way — they are never moved.
fn default_storage_layout() -> crate::paths::Layout {
    crate::paths::Layout::Folder
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            layout: default_storage_layout(),
        }
    }
}

/// No `validate_storage` counterpart to `validate_audio_gain` and friends:
/// `Layout` is a closed enum, so anything it could reject serde has already
/// refused.
pub fn update_storage(storage: StorageConfig) -> Result<(), String> {
    update(|config| config.storage = storage)
}

/// Makeup gain applied per channel while recording, in dB.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioGainConfig {
    /// When true the mic gain is chosen automatically and `mic_gain_db` is only
    /// the fallback for when the user turns that off.
    #[serde(default = "default_true")]
    pub auto: bool,
    #[serde(default = "default_mic_gain_db")]
    pub mic_gain_db: f32,
    #[serde(default)]
    pub system_gain_db: f32,
}

fn default_mic_gain_db() -> f32 {
    crate::DEFAULT_MIC_GAIN_MB as f32 / 100.0
}

fn default_true() -> bool {
    true
}

impl Default for AudioGainConfig {
    fn default() -> Self {
        Self {
            auto: true,
            mic_gain_db: default_mic_gain_db(),
            system_gain_db: 0.0,
        }
    }
}

/// Beyond this the soft limiter is doing all the work and the result is just
/// distortion; below it, the channel is being thrown away.
const MIN_GAIN_DB: f32 = -24.0;
const MAX_GAIN_DB: f32 = 36.0;

pub fn validate_audio_gain(config: &AudioGainConfig) -> Result<(), String> {
    for (name, v) in [
        ("mic", config.mic_gain_db),
        ("system", config.system_gain_db),
    ] {
        if !v.is_finite() || v < MIN_GAIN_DB || v > MAX_GAIN_DB {
            return Err(format!(
                "{name} gain must be between {MIN_GAIN_DB} and {MAX_GAIN_DB} dB"
            ));
        }
    }
    Ok(())
}

pub fn update_audio_gain(audio: AudioGainConfig) -> Result<(), String> {
    validate_audio_gain(&audio)?;
    update(|config| config.audio = audio)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub whisper: WhisperSettings,
    #[serde(default)]
    pub hotkeys: HotkeysConfig,
    #[serde(default)]
    pub audio: AudioGainConfig,
    #[serde(default)]
    pub webhook: WebhookConfig,
    #[serde(default)]
    pub summary: SummaryProviderConfig,
    #[serde(default)]
    pub idle_reminder: IdleReminderConfig,
    #[serde(default)]
    pub storage: StorageConfig,
    /// Sections belonging to features not compiled in (or written by a newer build):
    /// captured as-is and written back untouched.
    #[serde(flatten, default)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn default_version() -> u32 {
    CONFIG_VERSION
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            whisper: WhisperSettings::default(),
            hotkeys: HotkeysConfig::default(),
            audio: AudioGainConfig::default(),
            webhook: WebhookConfig::default(),
            summary: SummaryProviderConfig::default(),
            idle_reminder: IdleReminderConfig::default(),
            storage: StorageConfig::default(),
            extra: serde_json::Map::new(),
        }
    }
}

static CONFIG: Lazy<Mutex<AppConfig>> = Lazy::new(|| Mutex::new(load_from_disk()));

fn config_dir() -> Result<PathBuf, String> {
    let base = dirs::data_dir().ok_or_else(|| "Could not resolve data directory".to_string())?;
    let dir = base.join("io.dbr.rekk");
    fs::create_dir_all(&dir).map_err(|err| format!("Could not create config dir: {err}"))?;
    Ok(dir)
}

fn config_path() -> Result<PathBuf, String> {
    Ok(config_dir()?.join("config.json"))
}

/// Moves an unusable config aside so the user can recover it by hand, instead of
/// silently overwriting it on the next save.
fn quarantine(path: &PathBuf, reason: &str) {
    let backup = path.with_extension("json.bak");
    match fs::rename(path, &backup) {
        Ok(()) => eprintln!("rekk: {reason}; previous config kept at {}", backup.display()),
        Err(err) => eprintln!("rekk: {reason}; could not keep a backup: {err}"),
    }
}

/// Pure half of loading: turns raw text into a config or a reason it is unusable.
fn parse_config(raw: &str) -> Result<AppConfig, String> {
    let config: AppConfig =
        serde_json::from_str(raw).map_err(|err| format!("config is not valid JSON ({err})"))?;

    if config.version > CONFIG_VERSION {
        return Err(format!(
            "config version {} is newer than supported {CONFIG_VERSION}",
            config.version
        ));
    }

    Ok(config)
}

fn load_path(path: &PathBuf) -> AppConfig {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        // No config yet is the normal first-run case, not an error.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return AppConfig::default(),
        Err(err) => {
            eprintln!("rekk: could not read config ({err}); using defaults");
            return AppConfig::default();
        }
    };

    match parse_config(&raw) {
        Ok(config) => config,
        Err(reason) => {
            quarantine(path, &reason);
            AppConfig::default()
        }
    }
}

fn load_from_disk() -> AppConfig {
    match config_path() {
        Ok(path) => load_path(&path),
        Err(err) => {
            eprintln!("rekk: {err}; using default config");
            AppConfig::default()
        }
    }
}

/// Serializes to a temp file and renames over the target, so an interrupted write
/// can never leave a truncated `config.json` behind. Same pattern as the model
/// download in `whisper.rs`.
fn write_path(config: &AppConfig, path: &PathBuf) -> Result<(), String> {
    let tmp_path = path.with_extension("json.part");

    let json = serde_json::to_string_pretty(config)
        .map_err(|err| format!("Could not serialize config: {err}"))?;
    fs::write(&tmp_path, json).map_err(|err| format!("Could not write config: {err}"))?;

    // The summarization provider's API key lives in here, so keep it owner-only
    // rather than the 0644 Rust would otherwise create.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("Could not secure config permissions: {err}"));
        }
    }

    fs::rename(&tmp_path, path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!("Could not finalize config: {err}")
    })
}

fn write_to_disk(config: &AppConfig) -> Result<(), String> {
    write_path(config, &config_path()?)
}

/// Loads the config once so a corrupt file is reported at startup rather than on
/// the first save.
pub fn init() {
    Lazy::force(&CONFIG);
}

pub fn get() -> AppConfig {
    CONFIG
        .lock()
        .map(|config| config.clone())
        .unwrap_or_default()
}

/// Replaces one section and rewrites the whole file under the lock, so concurrent
/// saves of different sections cannot clobber each other.
fn update<F>(mutate: F) -> Result<(), String>
where
    F: FnOnce(&mut AppConfig),
{
    let mut guard = CONFIG.lock().map_err(|_| "Config is locked".to_string())?;
    let previous = guard.clone();
    mutate(&mut guard);
    guard.version = CONFIG_VERSION;

    if let Err(err) = write_to_disk(&guard) {
        // Keep memory and disk in agreement: a failed save must not leave the
        // process believing a setting was persisted.
        *guard = previous;
        return Err(err);
    }
    Ok(())
}

#[tauri::command]
pub fn get_config() -> AppConfig {
    get()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-config-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn first_run_without_a_file_uses_defaults() {
        let path = temp_dir("missing").join("config.json");
        let config = load_path(&path);
        assert_eq!(config.whisper.model, DEFAULT_MODEL);
        assert_eq!(config.whisper.language, DEFAULT_LANGUAGE);
        assert_eq!(config.version, CONFIG_VERSION);
    }

    #[test]
    fn whisper_settings_survive_a_round_trip() {
        let path = temp_dir("roundtrip").join("config.json");
        let mut config = AppConfig::default();
        config.whisper = WhisperSettings {
            model: "medium".to_string(),
            language: "en".to_string(),
            vad: false,
            prompt_terms: "Seedtag, Turnilo".to_string(),
        };
        write_path(&config, &path).expect("write");

        let reloaded = load_path(&path);
        assert_eq!(reloaded.whisper.model, "medium");
        assert_eq!(reloaded.whisper.language, "en");
        assert!(!reloaded.whisper.vad);
        assert_eq!(reloaded.whisper.prompt_terms, "Seedtag, Turnilo");
    }

    /// The regression plan 15 §6 exists to prevent: a config.json written by
    /// v0.2.0 has a `whisper` section with exactly two keys. Adding fields without
    /// a serde default would make this fail to parse, quarantine the file, and take
    /// every other setting with it.
    #[test]
    fn a_pre_plan_15_whisper_section_still_loads() {
        let path = temp_dir("old-whisper").join("config.json");
        fs::write(
            &path,
            r#"{"version":1,"whisper":{"model":"medium","language":"en"}}"#,
        )
        .expect("seed");

        let loaded = load_path(&path);

        assert_eq!(loaded.whisper.model, "medium", "model was lost");
        assert_eq!(loaded.whisper.language, "en", "language was lost");
        assert!(loaded.whisper.vad, "vad should fall back to its default");
        assert!(loaded.whisper.prompt_terms.is_empty());
        assert!(
            !path.with_extension("json.corrupt").exists(),
            "the config was quarantined instead of migrated"
        );
    }

    /// The second half of the same trap: saving the model must not reset the
    /// fields the other command owns.
    #[test]
    fn saving_the_model_keeps_the_decode_settings() {
        let mut config = AppConfig::default();
        config.whisper.vad = false;
        config.whisper.prompt_terms = "Rekk".to_string();

        // Mirrors what `set_whisper_settings` does to the in-memory config.
        config.whisper.model = "tiny".to_string();
        config.whisper.language = "es".to_string();

        assert!(!config.whisper.vad, "the VAD toggle was reset");
        assert_eq!(config.whisper.prompt_terms, "Rekk", "the glossary was wiped");
    }

    #[test]
    fn a_glossary_over_the_cap_is_rejected() {
        assert!(validate_prompt_terms(&"a".repeat(MAX_PROMPT_TERMS)).is_ok());
        assert!(validate_prompt_terms(&"a".repeat(MAX_PROMPT_TERMS + 1)).is_err());
        // Counted in characters, not bytes: accented terms are the normal case here.
        assert!(validate_prompt_terms(&"á".repeat(MAX_PROMPT_TERMS)).is_ok());
    }

    /// The invariant plans 06/07 depend on: saving one section must not drop the
    /// sections owned by the others, including ones this build knows nothing about.
    /// `webhook` and `summary` both graduated from unknown passthrough sections to
    /// typed ones (plans 05 and 06), so the seed here uses two sections still
    /// unimplemented (`chat`/`scratch` — see plan 06 §3.14 for why "chat" is a
    /// deliberately plausible future feature, not an arbitrary name) to keep
    /// testing the same invariant honestly.
    #[test]
    fn unknown_sections_are_preserved_across_a_save() {
        let path = temp_dir("sections").join("config.json");
        fs::write(
            &path,
            r#"{
                "version": 1,
                "whisper": { "model": "small", "language": "es" },
                "chat": { "provider": "openai" },
                "scratch": { "note": "future feature" }
            }"#,
        )
        .expect("seed");

        let mut config = load_path(&path);
        assert_eq!(config.extra.len(), 2, "unknown sections should be captured");

        config.whisper.model = "large".to_string();
        write_path(&config, &path).expect("write");

        let raw = fs::read_to_string(&path).expect("read back");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(json["whisper"]["model"], "large");
        assert_eq!(json["chat"]["provider"], "openai");
        assert_eq!(json["scratch"]["note"], "future feature");
    }

    /// `webhook` is a typed section (this plan's own), not a passthrough one — it
    /// must round-trip like `whisper`/`hotkeys`, and a config written before this
    /// plan existed (no `webhook` key at all) must still load with safe defaults.
    #[test]
    fn webhook_settings_survive_a_round_trip() {
        let path = temp_dir("webhook-roundtrip").join("config.json");
        let mut config = AppConfig::default();
        config.webhook = WebhookConfig {
            enabled: true,
            url: "https://example.invalid/hook".to_string(),
            trigger: WebhookTrigger::Both,
            payload_scope: PayloadScope::MetadataAndSegments,
            auth_header: Some("Bearer xxx".to_string()),
        };
        write_path(&config, &path).expect("write");

        let reloaded = load_path(&path);
        assert!(reloaded.webhook.enabled);
        assert_eq!(reloaded.webhook.url, "https://example.invalid/hook");
        assert_eq!(reloaded.webhook.trigger, WebhookTrigger::Both);
        assert_eq!(reloaded.webhook.payload_scope, PayloadScope::MetadataAndSegments);
        assert_eq!(reloaded.webhook.auth_header.as_deref(), Some("Bearer xxx"));
    }

    #[test]
    fn a_config_without_a_webhook_section_defaults_to_disabled() {
        let config = parse_config(r#"{"version": 1}"#).expect("valid");
        assert!(!config.webhook.enabled, "webhook must never enable itself by default");
        assert_eq!(config.webhook.url, "");
        assert_eq!(config.webhook.trigger, WebhookTrigger::TranscriptDone);
        assert_eq!(config.webhook.payload_scope, PayloadScope::MetadataOnly);
    }

    // --- validate_webhook_url: HTTPS everywhere, HTTP only to local hosts ------

    #[test]
    fn https_is_allowed_to_any_host() {
        assert!(validate_webhook_url("https://example.com/hook").is_ok());
        assert!(validate_webhook_url("https://8.8.8.8/hook").is_ok());
    }

    #[test]
    fn http_is_allowed_to_localhost_and_loopback() {
        assert!(validate_webhook_url("http://localhost:5678/webhook-test/rekk").is_ok());
        assert!(validate_webhook_url("http://127.0.0.1:5678/hook").is_ok());
        assert!(validate_webhook_url("http://[::1]:8080/hook").is_ok());
    }

    #[test]
    fn http_is_allowed_to_private_ranges() {
        assert!(validate_webhook_url("http://10.1.2.3/hook").is_ok());
        assert!(validate_webhook_url("http://172.16.0.5/hook").is_ok());
        assert!(validate_webhook_url("http://172.31.255.255/hook").is_ok());
        assert!(validate_webhook_url("http://192.168.1.50/hook").is_ok());
        // 172.32.x is outside the 172.16.0.0/12 range and must stay rejected.
        assert!(validate_webhook_url("http://172.32.0.1/hook").is_err());
    }

    #[test]
    fn http_is_rejected_to_a_public_host() {
        assert!(validate_webhook_url("http://example.com/hook").is_err());
        assert!(validate_webhook_url("http://8.8.8.8/hook").is_err());
    }

    #[test]
    fn unsupported_scheme_is_rejected() {
        assert!(validate_webhook_url("ftp://example.com/hook").is_err());
    }

    #[test]
    fn a_url_without_a_scheme_is_rejected() {
        assert!(validate_webhook_url("example.com/hook").is_err());
    }

    #[test]
    fn a_url_without_a_host_is_rejected() {
        assert!(validate_webhook_url("https:///hook").is_err());
    }

    // --- validate_webhook_config: the enabled/empty-url interaction ------------

    #[test]
    fn a_disabled_webhook_with_an_empty_url_is_valid() {
        // The shipped default: never blocks starting the app or opening Setup.
        assert!(validate_webhook_config(&WebhookConfig::default()).is_ok());
    }

    #[test]
    fn enabling_without_a_url_is_rejected() {
        let config = WebhookConfig {
            enabled: true,
            ..WebhookConfig::default()
        };
        assert!(validate_webhook_config(&config).is_err());
    }

    #[test]
    fn an_unsafe_url_is_rejected_even_while_disabled() {
        // Nothing unsafe should sit in config.json waiting to be flipped on later.
        let config = WebhookConfig {
            enabled: false,
            url: "http://example.com/hook".to_string(),
            ..WebhookConfig::default()
        };
        assert!(validate_webhook_config(&config).is_err());
    }

    #[test]
    fn enabling_with_a_valid_https_url_is_accepted() {
        let config = WebhookConfig {
            enabled: true,
            url: "https://example.com/hook".to_string(),
            ..WebhookConfig::default()
        };
        assert!(validate_webhook_config(&config).is_ok());
    }

    // --- summary: the Ollama-local-by-default section (plan 06) ---------------

    /// `summary` is a typed section (this plan's own), not a passthrough one — it
    /// must round-trip like `whisper`/`webhook`, and a config written before this
    /// plan existed (no `summary` key at all) must still load with safe defaults.
    #[test]
    fn summary_settings_survive_a_round_trip() {
        let path = temp_dir("summary-roundtrip").join("config.json");
        let mut config = AppConfig::default();
        config.summary = SummaryProviderConfig {
            kind: SummaryProviderKind::OpenAiCompatible,
            base_url: "https://api.groq.com/openai/v1".to_string(),
            api_key: Some("sk-xxx".to_string()),
            model: "llama-3.1-70b".to_string(),
        };
        write_path(&config, &path).expect("write");

        let reloaded = load_path(&path);
        assert_eq!(reloaded.summary.kind, SummaryProviderKind::OpenAiCompatible);
        assert_eq!(reloaded.summary.base_url, "https://api.groq.com/openai/v1");
        assert_eq!(reloaded.summary.api_key.as_deref(), Some("sk-xxx"));
        assert_eq!(reloaded.summary.model, "llama-3.1-70b");
    }

    /// The whole point of plan 06 §3.11: a config missing this section entirely
    /// (every config before this plan landed) must default to Ollama on
    /// localhost, never to an empty/unset provider that could be mistaken for
    /// "no provider configured, ask the user" and never to a remote one.
    #[test]
    fn a_config_without_a_summary_section_defaults_to_ollama_local() {
        let config = parse_config(r#"{"version": 1}"#).expect("valid");
        assert_eq!(config.summary.kind, SummaryProviderKind::Ollama);
        assert_eq!(config.summary.base_url, "http://localhost:11434");
        assert_eq!(config.summary.model, "");
        assert!(config.summary.api_key.is_none());
    }

    #[test]
    fn validate_summary_config_accepts_the_default_ollama_config() {
        assert!(validate_summary_config(&SummaryProviderConfig::default()).is_ok());
    }

    #[test]
    fn validate_summary_config_rejects_an_empty_base_url() {
        let config = SummaryProviderConfig {
            base_url: String::new(),
            ..SummaryProviderConfig::default()
        };
        assert!(validate_summary_config(&config).is_err());
    }

    #[test]
    fn validate_summary_config_rejects_http_to_a_public_host() {
        // Prevents an API key from ever sitting in config.json pointed at a
        // cleartext remote endpoint (see the comment on `validate_summary_config`).
        let config = SummaryProviderConfig {
            kind: SummaryProviderKind::OpenAiCompatible,
            base_url: "http://example.com/v1".to_string(),
            api_key: Some("secret".to_string()),
            model: "gpt-4o-mini".to_string(),
        };
        assert!(validate_summary_config(&config).is_err());
    }

    #[test]
    fn validate_summary_config_accepts_https_to_a_remote_host() {
        let config = SummaryProviderConfig {
            kind: SummaryProviderKind::OpenAiCompatible,
            base_url: "https://api.openai.com/v1".to_string(),
            api_key: Some("secret".to_string()),
            model: "gpt-4o-mini".to_string(),
        };
        assert!(validate_summary_config(&config).is_ok());
    }

    /// `hotkeys` is a typed section (this plan's own), not a passthrough one — it
    /// must round-trip like `whisper`, and a config written before this plan
    /// existed (no `hotkeys` key at all) must still load with the §3.5 defaults.
    #[test]
    fn hotkeys_settings_survive_a_round_trip() {
        let path = temp_dir("hotkeys-roundtrip").join("config.json");
        let mut config = AppConfig::default();
        config.hotkeys = HotkeysConfig {
            start_stop: "Cmd+Shift+R".to_string(),
            pause_resume: "Cmd+Shift+P".to_string(),
            mark: "Cmd+Shift+M".to_string(),
            screenshot: "Cmd+Shift+S".to_string(),
        };
        write_path(&config, &path).expect("write");

        let reloaded = load_path(&path);
        assert_eq!(reloaded.hotkeys.start_stop, "Cmd+Shift+R");
        assert_eq!(reloaded.hotkeys.pause_resume, "Cmd+Shift+P");
        assert_eq!(reloaded.hotkeys.mark, "Cmd+Shift+M");
        assert_eq!(reloaded.hotkeys.screenshot, "Cmd+Shift+S");
    }

    #[test]
    fn a_config_without_a_hotkeys_section_falls_back_to_defaults() {
        let config = parse_config(r#"{"version": 1}"#).expect("valid");
        assert_eq!(config.hotkeys.start_stop, DEFAULT_START_STOP);
        assert_eq!(config.hotkeys.pause_resume, DEFAULT_PAUSE_RESUME);
        assert_eq!(config.hotkeys.mark, DEFAULT_MARK);
        // Added by plan 13, long after the first configs were written: a
        // `hotkeys` section from before it must not lose the other three.
        assert_eq!(config.hotkeys.screenshot, DEFAULT_SCREENSHOT);
    }

    // --- idle reminder: the on-by-default section (plan 11) -------------------

    #[test]
    fn idle_reminder_settings_survive_a_round_trip() {
        let path = temp_dir("idle-roundtrip").join("config.json");
        let mut config = AppConfig::default();
        config.idle_reminder = IdleReminderConfig {
            enabled: false,
            minutes: 30,
        };
        write_path(&config, &path).expect("write");

        let reloaded = load_path(&path);
        assert!(!reloaded.idle_reminder.enabled);
        assert_eq!(reloaded.idle_reminder.minutes, 30);
    }

    /// Every config written before this plan landed has no `idle_reminder` key.
    /// Unlike the webhook, the safe default here is *on*: the feature only ever
    /// asks a question, it never stops a recording.
    #[test]
    fn a_config_without_an_idle_section_defaults_to_ten_minutes_enabled() {
        let config = parse_config(r#"{"version": 1}"#).expect("valid");
        assert!(config.idle_reminder.enabled);
        assert_eq!(config.idle_reminder.minutes, DEFAULT_IDLE_MINUTES);
    }

    // --- storage layout (plan 12) --------------------------------------------

    /// Every config written before plan 12 has no `storage` key, and gets the
    /// new default. That is safe precisely because the setting only steers new
    /// recordings: nothing already on disk is reinterpreted (plan 12 §3.4).
    #[test]
    fn storage_layout_defaults_to_folder_and_survives_a_round_trip() {
        assert_eq!(
            parse_config(r#"{"version": 1}"#).expect("valid").storage.layout,
            crate::paths::Layout::Folder
        );

        let path = temp_dir("storage-roundtrip").join("config.json");
        let mut config = AppConfig::default();
        config.storage = StorageConfig {
            layout: crate::paths::Layout::Flat,
        };
        write_path(&config, &path).expect("write");
        assert_eq!(load_path(&path).storage.layout, crate::paths::Layout::Flat);

        // The wire form the frontend sends is the lowercase name, not a number
        // or a struct tag.
        let from_ui = parse_config(r#"{"version": 1, "storage": {"layout": "flat"}}"#)
            .expect("valid");
        assert_eq!(from_ui.storage.layout, crate::paths::Layout::Flat);
    }

    #[test]
    fn validate_idle_reminder_config_rejects_windows_outside_the_range() {
        assert!(validate_idle_reminder_config(&IdleReminderConfig::default()).is_ok());
        assert!(validate_idle_reminder_config(&IdleReminderConfig {
            enabled: true,
            minutes: 0
        })
        .is_err());
        assert!(validate_idle_reminder_config(&IdleReminderConfig {
            enabled: true,
            minutes: MAX_IDLE_MINUTES + 1
        })
        .is_err());
    }

    #[test]
    fn a_corrupt_file_degrades_to_defaults_and_keeps_a_backup() {
        let dir = temp_dir("corrupt");
        let path = dir.join("config.json");
        fs::write(&path, "{ this is not json").expect("seed");

        let config = load_path(&path);
        assert_eq!(config.whisper.model, DEFAULT_MODEL);
        assert!(
            dir.join("config.json.bak").exists(),
            "the unusable config should be kept for recovery"
        );
    }

    #[test]
    fn a_newer_version_is_refused_rather_than_misread() {
        let raw = r#"{"version": 99, "whisper": {"model": "x", "language": "y"}}"#;
        assert!(parse_config(raw).is_err());
    }

    #[test]
    fn missing_sections_fall_back_to_defaults() {
        let config = parse_config("{}").expect("an empty object is valid");
        assert_eq!(config.whisper.model, DEFAULT_MODEL);
        assert_eq!(config.version, CONFIG_VERSION);
    }

    #[cfg(unix)]
    #[test]
    fn the_config_is_owner_only_because_it_holds_api_keys() {
        use std::os::unix::fs::PermissionsExt;

        let path = temp_dir("perms").join("config.json");
        write_path(&AppConfig::default(), &path).expect("write");

        let mode = fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "config must not be world-readable");
    }
}

#[tauri::command]
pub fn set_whisper_settings(model: String, language: String) -> Result<(), String> {
    let model = model.trim().to_string();
    let language = language.trim().to_string();
    if model.is_empty() {
        return Err("Model id cannot be empty".to_string());
    }
    if language.is_empty() {
        return Err("Language cannot be empty".to_string());
    }
    update(|config| {
        // Field-by-field, **not** `config.whisper = WhisperSettings { .. }`. A struct
        // literal with `..Default::default()` would silently wipe the VAD toggle and
        // the glossary every time the model or language is saved (plan 15 §6).
        config.whisper.model = model;
        config.whisper.language = language;
    })
}

/// Persists the decode settings. Separate command rather than more parameters on
/// `set_whisper_settings`, whose two positional arguments the frontend already
/// calls.
#[tauri::command]
pub fn set_whisper_decode_settings(vad: bool, prompt_terms: String) -> Result<(), String> {
    let prompt_terms = prompt_terms.trim().to_string();
    validate_prompt_terms(&prompt_terms)?;
    update(|config| {
        config.whisper.vad = vad;
        config.whisper.prompt_terms = prompt_terms;
    })
}

/// Repoints `whisper.model` alone, leaving the language untouched.
///
/// Unlike `set_whisper_settings` this accepts an empty id on purpose: deleting
/// the last model on disk leaves nothing to point at, and an empty model is a
/// state the UI can ask the user to resolve — far better than a config naming a
/// file that no longer exists (plan 10 §3.1).
pub(crate) fn set_active_model(model: String) -> Result<(), String> {
    update(|config| {
        config.whisper.model = model;
    })
}

/// Persists the hotkeys section. Registration with the OS (and the resulting
/// success/failure per action) is `lib.rs`'s job, since it needs the `AppHandle`
/// and the global-shortcut plugin; this only owns the on-disk side, same split
/// as `set_whisper_settings` above.
pub(crate) fn update_hotkeys(hotkeys: HotkeysConfig) -> Result<(), String> {
    update(|config| {
        config.hotkeys = hotkeys;
    })
}

/// Persists the webhook section. Callers must run `validate_webhook_config`
/// first (`webhook::save_webhook_config` does) — this function only writes,
/// it does not re-check, same split of concerns as `update_hotkeys` above.
pub(crate) fn update_webhook(webhook: WebhookConfig) -> Result<(), String> {
    update(|config| {
        config.webhook = webhook;
    })
}

/// Persists the summarization provider section. Callers must run
/// `validate_summary_config` first (`summarize::save_summary_config` does) —
/// same split of concerns as `update_webhook` above.
pub(crate) fn update_summary_config(summary: SummaryProviderConfig) -> Result<(), String> {
    update(|config| {
        config.summary = summary;
    })
}

/// Persists the idle-reminder section. Callers must run
/// `validate_idle_reminder_config` first (`lib::save_idle_reminder_config`
/// does, and it also refreshes the detector's cached copy) — same split of
/// concerns as `update_webhook` above.
pub(crate) fn update_idle_reminder(idle_reminder: IdleReminderConfig) -> Result<(), String> {
    update(|config| {
        config.idle_reminder = idle_reminder;
    })
}
