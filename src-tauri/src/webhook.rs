//! Outbound webhook on recording/transcription events (plan 05).
//!
//! This is the one place in the whole app where recording content can leave the
//! machine, so every default here is chosen to fail closed: `config::WebhookConfig`
//! defaults to `enabled: false`, and every send path re-checks that flag right
//! before doing any network I/O — nothing here runs itself into existence.
//!
//! Deliberately not gated behind `#[cfg(target_os = "macos")]`: `stop_recording`
//! (in `lib.rs`, unconditional) needs to enqueue a `recording_stopped` job on every
//! platform, even though `whisper::transcribe` (the other caller) only compiles on
//! macOS. Reading a sidecar back for `resend_webhook` uses raw `serde_json::Value`
//! rather than `whisper::TranscriptDoc` for the same reason — this module has no
//! macOS-only dependency.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc::{self, Sender},
    time::{Duration, Instant},
};

use once_cell::sync::OnceCell;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tauri::{AppHandle, Emitter};

use crate::config::{self, PayloadScope, WebhookConfig, WebhookTrigger};

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");

/// §3.4: fixed, not user-configurable — a 472px-wide Setup screen has no room
/// for two more timeout inputs, and these are generous enough for any real
/// receiver (n8n, Zapier, a generic webhook consumer).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(20);

/// §3.4: caps the POST body so a pathological transcript (many hours, a model
/// stuck repeating itself) can't produce a multi-hundred-MB request. A real
/// transcript of a couple of hours is ~100-150 KB, so this is headroom, not a
/// practical limit.
pub const MAX_PAYLOAD_BYTES: usize = 2_000_000;

/// Immediate, then 5s, then 30s (§3.5) — three attempts total, no more.
const RETRY_DELAYS: [Option<Duration>; 3] = [None, Some(Duration::from_secs(5)), Some(Duration::from_secs(30))];

/// Which recording lifecycle moment triggered a job. Kept distinct from
/// `config::WebhookTrigger` (the user's "when to fire" preference) — this is
/// "what just happened", checked against that preference by `trigger_matches`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebhookEvent {
    RecordingStopped,
    TranscriptDone,
}

impl WebhookEvent {
    fn as_str(self) -> &'static str {
        match self {
            WebhookEvent::RecordingStopped => "recording_stopped",
            WebhookEvent::TranscriptDone => "transcript_done",
        }
    }
}

/// Channel flags for the payload's `recording.channels`. A plain struct (not
/// `whisper::ChannelsFlags`) so this module stays independent of the macOS-only
/// `whisper` module — see the module doc.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ChannelsMeta {
    pub mic: bool,
    pub system: bool,
}

/// One transcript segment for the `metadata_and_segments` payload scope.
/// Mirrors `whisper::TranscriptSegment`'s shape (not the type) for the same
/// reason as `ChannelsMeta`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SegmentMeta {
    pub index: usize,
    pub start: f64,
    pub end: f64,
    pub speaker: Option<String>,
    pub text: String,
}

/// Everything `build_payload` needs about one recording. Callers (`lib.rs`'s
/// `stop_recording`, `whisper::transcribe`, and this module's own
/// `resend_webhook`) each build one from whatever they already have on hand.
#[derive(Debug, Clone)]
pub struct RecordingMeta {
    pub audio: String,
    pub created_at: String,
    pub duration_ms: u64,
    pub model: Option<String>,
    pub language: Option<String>,
    pub channels: ChannelsMeta,
    pub text: Option<String>,
    pub segments: Vec<SegmentMeta>,
    pub marks: Vec<serde_json::Value>,
}

/// True when the user's `trigger` preference wants a notification for `event`
/// (§3.2). Pure and total — no config lookups — so it is trivial to unit test.
fn trigger_matches(trigger: WebhookTrigger, event: WebhookEvent) -> bool {
    match trigger {
        WebhookTrigger::Both => true,
        WebhookTrigger::RecordingStopped => event == WebhookEvent::RecordingStopped,
        WebhookTrigger::TranscriptDone => event == WebhookEvent::TranscriptDone,
    }
}

/// Finds the last valid UTF-8 boundary at or before `max_bytes`, so truncating
/// a string for the payload byte-budget never panics on a split multi-byte
/// character.
fn truncate_str_to_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

fn json_byte_len(value: &serde_json::Value) -> usize {
    serde_json::to_vec(value).map(|v| v.len()).unwrap_or(usize::MAX)
}

/// Shrinks `value` under `max_bytes` by first dropping segments from the end
/// (an integration reading `segments[]` gets fewer, not truncated, entries),
/// then — if that alone is not enough, or there were none — shortening `text`.
/// Returns whether anything was actually cut. Bounded iteration count so a
/// pathological input (e.g. metadata alone already over budget) cannot loop
/// forever; in that case the result stays oversized rather than empty.
fn shrink_to_fit(value: &mut serde_json::Value, max_bytes: usize) -> bool {
    let mut truncated = false;
    for _ in 0..64 {
        if json_byte_len(value) <= max_bytes {
            break;
        }
        if let Some(segments) = value.get_mut("segments").and_then(|s| s.as_array_mut()) {
            if !segments.is_empty() {
                segments.pop();
                truncated = true;
                continue;
            }
        }
        let current_text = value.get("text").and_then(|t| t.as_str()).map(|s| s.to_string());
        if let Some(text) = current_text {
            if text.is_empty() {
                break;
            }
            let over = json_byte_len(value).saturating_sub(max_bytes);
            let target = text.len().saturating_sub(over.max(1));
            if target >= text.len() {
                break; // no progress possible; avoid spinning
            }
            *value.get_mut("text").expect("checked above") = json!(truncate_str_to_bytes(&text, target));
            truncated = true;
            continue;
        }
        break; // nothing left to shrink
    }
    truncated
}

/// Builds the POST body per the §5.2 contract. `max_bytes` is a parameter
/// (rather than always `MAX_PAYLOAD_BYTES`) purely so tests can exercise
/// truncation without generating a 2 MB fixture.
pub fn build_payload_with_limit(
    event: &str,
    meta: &RecordingMeta,
    scope: PayloadScope,
    max_bytes: usize,
) -> serde_json::Value {
    let mut value = json!({
        "event": event,
        "app": "rekk",
        "app_version": APP_VERSION,
        "recording": {
            "audio": meta.audio,
            "created_at": meta.created_at,
            "duration_ms": meta.duration_ms,
            "model": meta.model,
            "language": meta.language,
            "channels": { "mic": meta.channels.mic, "system": meta.channels.system },
        },
        "truncated": false,
    });

    // §3.3: the two content scopes are alternatives, not additive — segments
    // already carry their own per-segment text, so a flat top-level `text`
    // would just duplicate it under a scope whose whole point is timestamps.
    match scope {
        PayloadScope::MetadataOnly => {}
        // §5.2: when the scope asks for text/segments the key is always present,
        // even with nothing to put in it yet (`recording_stopped`, before any
        // transcript exists) — `null`/`[]` there, not an omitted key. Omitting
        // the key entirely is reserved for `metadata_only`, where the scope
        // itself says "don't send this".
        PayloadScope::MetadataAndText => {
            value["text"] = json!(meta.text);
        }
        PayloadScope::MetadataAndSegments => {
            value["segments"] = json!(meta.segments);
        }
    }

    if !meta.marks.is_empty() {
        value["marks"] = json!(meta.marks);
    }

    if shrink_to_fit(&mut value, max_bytes) {
        value["truncated"] = json!(true);
    }

    value
}

pub fn build_payload(event: &str, meta: &RecordingMeta, scope: PayloadScope) -> serde_json::Value {
    build_payload_with_limit(event, meta, scope, MAX_PAYLOAD_BYTES)
}

/// A single attempt's result, already classified into the three buckets the
/// retry loop and the `webhook-status` event both care about.
#[derive(Debug, Clone, PartialEq)]
enum AttemptOutcome {
    Success(u16),
    HttpError(u16),
    Error(String),
}

fn is_success(status: u16) -> bool {
    (200..300).contains(&status)
}

/// The retry loop, decoupled from real HTTP and real sleeping so it is testable
/// without a network or a slow test suite. `send` returns `Ok(status)` for any
/// response actually received (including non-2xx) and `Err` only for a
/// transport-level failure (timeout, DNS, TLS, connection refused).
fn run_attempts<F, A, S>(mut send: F, mut on_attempt: A, sleeper: S) -> AttemptOutcome
where
    F: FnMut() -> Result<u16, String>,
    A: FnMut(u8, &AttemptOutcome),
    S: Fn(Duration),
{
    let mut last = AttemptOutcome::Error("no attempts were made".to_string());
    for (i, delay) in RETRY_DELAYS.iter().enumerate() {
        if let Some(d) = delay {
            sleeper(*d);
        }
        let attempt = (i + 1) as u8;
        let outcome = match send() {
            Ok(status) if is_success(status) => AttemptOutcome::Success(status),
            Ok(status) => AttemptOutcome::HttpError(status),
            Err(err) => AttemptOutcome::Error(err),
        };
        on_attempt(attempt, &outcome);
        if let AttemptOutcome::Success(_) = outcome {
            return outcome;
        }
        last = outcome;
    }
    last
}

/// One real HTTP POST. `Ok` for any response the server actually sent back —
/// even a 4xx/5xx — so the retry loop (and `test_webhook`) can see the real
/// status code instead of it being swallowed into a generic error.
fn send_once(url: &str, auth_header: Option<&str>, payload: &serde_json::Value) -> Result<u16, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout(TOTAL_TIMEOUT)
        .build();
    let body = serde_json::to_string(payload).map_err(|err| format!("Could not serialize payload: {err}"))?;

    let mut request = agent.post(url).set("Content-Type", "application/json");
    if let Some(header) = auth_header.map(str::trim).filter(|h| !h.is_empty()) {
        request = request.set("Authorization", header);
    }

    match request.send_string(&body) {
        Ok(response) => Ok(response.status()),
        Err(ureq::Error::Status(code, _)) => Ok(code),
        Err(ureq::Error::Transport(transport)) => Err(transport.to_string()),
    }
}

// --- Queue: one dedicated thread, serialized sends -------------------------
//
// A `Sender` set once at startup (`spawn_webhook_worker`, called from `run()`)
// and a single consumer thread draining it in a loop. `stop_recording` and
// `whisper::transcribe` only ever call `enqueue_if_enabled`, which is a
// non-blocking `send` — the thread that produced the job is never held up by
// a slow or retrying POST, and two jobs can never race each other's retries.

struct WebhookJob {
    event: WebhookEvent,
    path: String,
    url: String,
    auth_header: Option<String>,
    payload_scope: PayloadScope,
    meta: RecordingMeta,
}

static WEBHOOK_TX: OnceCell<Sender<WebhookJob>> = OnceCell::new();

/// Starts the consumer thread and stashes the sender half. Called exactly once
/// from `run()`'s `setup()`, mirroring how the tray and hotkeys are wired up.
pub fn spawn_webhook_worker(app: AppHandle) {
    let (tx, rx) = mpsc::channel::<WebhookJob>();
    if WEBHOOK_TX.set(tx).is_err() {
        eprintln!("rekk: webhook worker already started");
        return;
    }
    std::thread::spawn(move || {
        for job in rx {
            run_job(&app, job);
        }
    });
}

fn enqueue(job: WebhookJob) {
    if let Some(tx) = WEBHOOK_TX.get() {
        let _ = tx.send(job);
    }
}

/// The one gate every automatic trigger point goes through. Re-reads the live
/// config (not a snapshot taken earlier) so a webhook the user just disabled
/// cannot fire from a job that was already in flight when the app started, and
/// checks `enabled` *and* a non-empty URL before ever touching the channel —
/// this is what makes "off by default" actually true rather than aspirational.
pub fn enqueue_if_enabled(event: WebhookEvent, path: &Path, meta: RecordingMeta) {
    let cfg = config::get().webhook;
    if !cfg.enabled || cfg.url.trim().is_empty() {
        return;
    }
    if !trigger_matches(cfg.trigger, event) {
        return;
    }
    enqueue(WebhookJob {
        event,
        path: path.to_string_lossy().to_string(),
        url: cfg.url,
        auth_header: cfg.auth_header,
        payload_scope: cfg.payload_scope,
        meta,
    });
}

fn run_job(app: &AppHandle, job: WebhookJob) {
    let payload = build_payload(job.event.as_str(), &job.meta, job.payload_scope);
    let url = job.url.clone();
    let auth = job.auth_header.clone();
    let path = job.path.clone();
    let event = job.event.as_str();

    run_attempts(
        || send_once(&url, auth.as_deref(), &payload),
        |attempt, outcome| emit_status(app, &path, event, attempt, outcome),
        std::thread::sleep,
    );
}

#[derive(Serialize, Clone)]
struct WebhookStatus {
    path: String,
    event: &'static str,
    attempt: u8,
    outcome: &'static str,
    status_code: Option<u16>,
    error: Option<String>,
}

fn emit_status(app: &AppHandle, path: &str, event: &'static str, attempt: u8, outcome: &AttemptOutcome) {
    let is_final_attempt = attempt >= RETRY_DELAYS.len() as u8;
    let (label, status_code, error) = match outcome {
        AttemptOutcome::Success(code) => ("sent", Some(*code), None),
        AttemptOutcome::HttpError(code) => (
            if is_final_attempt { "failed" } else { "retrying" },
            Some(*code),
            None,
        ),
        AttemptOutcome::Error(err) => (
            if is_final_attempt { "failed" } else { "retrying" },
            None,
            Some(err.clone()),
        ),
    };
    let _ = app.emit(
        "webhook-status",
        WebhookStatus {
            path: path.to_string(),
            event,
            attempt,
            outcome: label,
            status_code,
            error,
        },
    );
}

// --- Rebuilding a payload from disk (resend_webhook) ------------------------

/// Reads back whatever a recording left on disk: the `.json` sidecar (plan 02)
/// when there is one, the `.txt` transcript, and the WAV header as a last
/// resort for duration. Works for both a fully-transcribed recording and a
/// legacy one with neither — never fails just because a sidecar is missing.
fn recording_meta_from_disk(wav_path: &Path) -> RecordingMeta {
    let audio = wav_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();

    let siblings = crate::paths::RecordingPaths::for_audio(wav_path);
    let sidecar: Option<serde_json::Value> = fs::read_to_string(siblings.sidecar("json"))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok());

    let text = fs::read_to_string(siblings.sidecar("txt"))
        .ok()
        .filter(|t| !t.trim().is_empty());

    let duration_ms = sidecar
        .as_ref()
        .and_then(|d| d.get("duration_ms"))
        .and_then(|v| v.as_u64())
        .or_else(|| Some(crate::encode::duration_ms(wav_path)))
        .unwrap_or(0);

    let created_at = sidecar
        .as_ref()
        .and_then(|d| d.get("created_at"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| chrono::Local::now().to_rfc3339());

    let model = sidecar
        .as_ref()
        .and_then(|d| d.get("model"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());
    let language = sidecar
        .as_ref()
        .and_then(|d| d.get("language"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string());

    // §6: a legacy recording (no sidecar) has no way to know its real mix, so
    // it is reported as if both sources were on rather than invented with more
    // precision than actually exists.
    let channels = sidecar
        .as_ref()
        .and_then(|d| d.get("channels"))
        .map(|c| ChannelsMeta {
            mic: c.get("mic").and_then(|v| v.as_bool()).unwrap_or(true),
            system: c.get("system").and_then(|v| v.as_bool()).unwrap_or(true),
        })
        .unwrap_or(ChannelsMeta { mic: true, system: true });

    let segments: Vec<SegmentMeta> = sidecar
        .as_ref()
        .and_then(|d| d.get("segments"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    Some(SegmentMeta {
                        index: s.get("index")?.as_u64()? as usize,
                        start: s.get("start")?.as_f64()?,
                        end: s.get("end")?.as_f64()?,
                        speaker: s.get("speaker").and_then(|sp| sp.as_str()).map(|s| s.to_string()),
                        text: s.get("text")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let marks: Vec<serde_json::Value> = sidecar
        .as_ref()
        .and_then(|d| d.get("marks"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    RecordingMeta {
        audio,
        created_at,
        duration_ms,
        model,
        language,
        channels,
        text,
        segments,
        marks,
    }
}

/// A resend has no explicit trigger to consult — it picks the event that
/// matches what is actually on disk, so the payload shape matches what the
/// receiver would have gotten automatically.
fn resend_event(meta: &RecordingMeta) -> WebhookEvent {
    if meta.text.is_some() || !meta.segments.is_empty() {
        WebhookEvent::TranscriptDone
    } else {
        WebhookEvent::RecordingStopped
    }
}

fn synthetic_meta() -> RecordingMeta {
    RecordingMeta {
        audio: "rek-20260101-120000.wav".to_string(),
        created_at: chrono::Local::now().to_rfc3339(),
        duration_ms: 42_000,
        model: Some("small".to_string()),
        language: Some("es".to_string()),
        channels: ChannelsMeta { mic: true, system: true },
        text: Some("this is a synthetic test payload from Rekk — no real recording data is included.".to_string()),
        segments: vec![SegmentMeta {
            index: 0,
            start: 0.0,
            end: 2.5,
            speaker: Some("me".to_string()),
            text: "synthetic test segment".to_string(),
        }],
        marks: Vec::new(),
    }
}

// --- Tauri commands -----------------------------------------------------------

#[tauri::command]
pub fn get_webhook_config() -> WebhookConfig {
    config::get().webhook
}

#[tauri::command]
pub fn save_webhook_config(config: WebhookConfig) -> Result<(), String> {
    config::validate_webhook_config(&config)?;
    config::update_webhook(config)
}

#[derive(Serialize)]
pub struct TestWebhookResult {
    pub status_code: u16,
    pub latency_ms: u64,
}

/// Uses the config exactly as the form has it, without requiring a save first,
/// and always a synthetic payload — §3.1 rule 5: this is the safe way to
/// debug a destination without risking real data. Single attempt, no retries:
/// it is an interactive diagnostic, not an automatic notification.
#[tauri::command]
pub async fn test_webhook(config: WebhookConfig) -> Result<TestWebhookResult, String> {
    // Sync commands run on Tauri's main thread; a POST to an unreachable host
    // would freeze the window for the whole connect timeout.
    tauri::async_runtime::spawn_blocking(move || test_webhook_blocking(config))
        .await
        .map_err(|err| format!("Webhook test task panicked: {err}"))?
}

fn test_webhook_blocking(config: WebhookConfig) -> Result<TestWebhookResult, String> {
    config::validate_webhook_config(&config)?;
    let url = config.url.trim();
    if url.is_empty() {
        return Err("A URL is required to send a test".to_string());
    }
    let payload = build_payload("test", &synthetic_meta(), config.payload_scope);
    let started = Instant::now();
    let status_code = send_once(url, config.auth_header.as_deref(), &payload)?;
    Ok(TestWebhookResult {
        status_code,
        latency_ms: started.elapsed().as_millis() as u64,
    })
}

/// Manual recovery path for a job lost to a app-quit-mid-retry (§3.5): rebuilds
/// the payload from whatever is on disk for `path` and re-enqueues it. Works
/// even if the webhook is currently disabled — this is an explicit, one-off
/// user action, not a second automatic trigger — but still refuses an unsafe
/// or missing URL, since it still makes a real network call.
#[tauri::command]
pub fn resend_webhook(path: String) -> Result<(), String> {
    let wav_path = PathBuf::from(&path);
    if !wav_path.exists() {
        return Err("Recording file does not exist".to_string());
    }
    let cfg = config::get().webhook;
    let url = cfg.url.trim().to_string();
    if url.is_empty() {
        return Err("No webhook URL is configured".to_string());
    }
    config::validate_webhook_url(&url)?;

    let meta = recording_meta_from_disk(&wav_path);
    let event = resend_event(&meta);
    enqueue(WebhookJob {
        event,
        path,
        url,
        auth_header: cfg.auth_header,
        payload_scope: cfg.payload_scope,
        meta,
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, sync::Mutex};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-webhook-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn meta(text: Option<&str>, segments: Vec<SegmentMeta>) -> RecordingMeta {
        RecordingMeta {
            audio: "rek-20260811-103000.wav".to_string(),
            created_at: "2026-08-11T10:30:00+02:00".to_string(),
            duration_ms: 1_834_000,
            model: Some("small".to_string()),
            language: Some("es".to_string()),
            channels: ChannelsMeta { mic: true, system: true },
            text: text.map(|t| t.to_string()),
            segments,
            marks: Vec::new(),
        }
    }

    fn seg(index: usize, start: f64, text: &str) -> SegmentMeta {
        SegmentMeta {
            index,
            start,
            end: start + 1.0,
            speaker: None,
            text: text.to_string(),
        }
    }

    // --- trigger_matches ---------------------------------------------------

    #[test]
    fn recording_stopped_only_fires_for_that_trigger() {
        assert!(trigger_matches(WebhookTrigger::RecordingStopped, WebhookEvent::RecordingStopped));
        assert!(!trigger_matches(WebhookTrigger::RecordingStopped, WebhookEvent::TranscriptDone));
    }

    #[test]
    fn transcript_done_only_fires_for_that_trigger() {
        assert!(trigger_matches(WebhookTrigger::TranscriptDone, WebhookEvent::TranscriptDone));
        assert!(!trigger_matches(WebhookTrigger::TranscriptDone, WebhookEvent::RecordingStopped));
    }

    #[test]
    fn both_fires_for_either_event() {
        assert!(trigger_matches(WebhookTrigger::Both, WebhookEvent::RecordingStopped));
        assert!(trigger_matches(WebhookTrigger::Both, WebhookEvent::TranscriptDone));
    }

    // --- build_payload: the three payload_scope modes -----------------------

    #[test]
    fn metadata_only_omits_text_and_segments() {
        let m = meta(Some("hola mundo"), vec![seg(0, 0.0, "hola mundo")]);
        let payload = build_payload("transcript_done", &m, PayloadScope::MetadataOnly);
        assert!(payload.get("text").is_none());
        assert!(payload.get("segments").is_none());
        assert_eq!(payload["recording"]["model"], "small");
        assert_eq!(payload["recording"]["language"], "es");
        assert_eq!(payload["recording"]["duration_ms"], 1_834_000);
        assert_eq!(payload["truncated"], false);
    }

    #[test]
    fn metadata_and_text_includes_text_but_not_segments() {
        let m = meta(Some("hola mundo"), vec![seg(0, 0.0, "hola mundo")]);
        let payload = build_payload("transcript_done", &m, PayloadScope::MetadataAndText);
        assert_eq!(payload["text"], "hola mundo");
        assert!(payload.get("segments").is_none());
    }

    #[test]
    fn metadata_and_segments_includes_segments_but_not_flat_text() {
        let m = meta(Some("hola mundo"), vec![seg(0, 0.0, "hola"), seg(1, 1.0, "mundo")]);
        let payload = build_payload("transcript_done", &m, PayloadScope::MetadataAndSegments);
        assert!(payload.get("text").is_none());
        let segments = payload["segments"].as_array().expect("segments array");
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[1]["text"], "mundo");
    }

    /// §5.2: a scope that asks for text always gets the key — `null` when there
    /// is genuinely no transcript yet (recording_stopped), never an omitted key.
    /// Only `metadata_only` omits the key outright.
    #[test]
    fn metadata_and_text_sends_null_text_when_there_is_no_transcript_yet() {
        let mut m = meta(None, vec![]);
        m.text = None;
        let payload = build_payload("recording_stopped", &m, PayloadScope::MetadataAndText);
        assert!(payload.get("text").is_some(), "the key must be present");
        assert_eq!(payload["text"], serde_json::Value::Null);
    }

    #[test]
    fn recording_stopped_reports_null_model_and_language() {
        let mut m = meta(None, vec![]);
        m.model = None;
        m.language = None;
        let payload = build_payload("recording_stopped", &m, PayloadScope::MetadataOnly);
        assert_eq!(payload["recording"]["model"], serde_json::Value::Null);
        assert_eq!(payload["recording"]["language"], serde_json::Value::Null);
    }

    #[test]
    fn marks_are_included_only_when_present() {
        let mut m = meta(None, vec![]);
        let payload = build_payload("recording_stopped", &m, PayloadScope::MetadataOnly);
        assert!(payload.get("marks").is_none());

        m.marks = vec![json!({ "at_ms": 4200, "label": null })];
        let payload = build_payload("recording_stopped", &m, PayloadScope::MetadataOnly);
        assert_eq!(payload["marks"][0]["at_ms"], 4200);
    }

    // --- build_payload: truncation under a byte budget -----------------------

    #[test]
    fn a_small_payload_is_never_marked_truncated() {
        let m = meta(Some("short"), vec![]);
        let payload = build_payload_with_limit("transcript_done", &m, PayloadScope::MetadataAndText, 10_000);
        assert_eq!(payload["truncated"], false);
        assert_eq!(payload["text"], "short");
    }

    #[test]
    fn oversized_text_is_truncated_and_flagged() {
        let long_text = "palabra ".repeat(500); // ~4000 bytes
        let m = meta(Some(&long_text), vec![]);
        let payload = build_payload_with_limit("transcript_done", &m, PayloadScope::MetadataAndText, 500);
        assert_eq!(payload["truncated"], true);
        let text = payload["text"].as_str().expect("text field");
        assert!(text.len() < long_text.len());
        assert!(json_byte_len(&payload) <= 500 + 64, "should be close to budget, was {}", json_byte_len(&payload));
    }

    #[test]
    fn oversized_segments_are_dropped_from_the_end_and_flagged() {
        let segments: Vec<SegmentMeta> = (0..50).map(|i| seg(i, i as f64, "some segment text here")).collect();
        let m = meta(None, segments);
        let payload = build_payload_with_limit("transcript_done", &m, PayloadScope::MetadataAndSegments, 800);
        assert_eq!(payload["truncated"], true);
        let remaining = payload["segments"].as_array().expect("segments array").len();
        assert!(remaining < 50, "expected some segments dropped, kept {remaining}");
    }

    #[test]
    fn truncating_never_splits_a_multibyte_character() {
        // "é" is 2 bytes in UTF-8; a naive byte-index slice could land mid-character.
        let long_text = "café ".repeat(300);
        let m = meta(Some(&long_text), vec![]);
        let payload = build_payload_with_limit("transcript_done", &m, PayloadScope::MetadataAndText, 400);
        // as_str() would panic/return None on invalid UTF-8 inside the JSON string;
        // reaching this assertion at all is the proof the slice was valid.
        assert!(payload["text"].as_str().is_some());
    }

    // --- retry policy: immediate, then 5s, then 30s, then give up -------------

    struct RecordingSleeper {
        delays: Mutex<Vec<Duration>>,
    }

    impl RecordingSleeper {
        fn new() -> Self {
            Self { delays: Mutex::new(Vec::new()) }
        }
        fn call(&self, d: Duration) {
            self.delays.lock().unwrap().push(d);
        }
        fn recorded(&self) -> Vec<Duration> {
            self.delays.lock().unwrap().clone()
        }
    }

    #[test]
    fn success_on_first_attempt_sleeps_never_and_stops_immediately() {
        let sleeper = RecordingSleeper::new();
        let attempts = RefCell::new(0u8);
        let outcome = run_attempts(
            || {
                *attempts.borrow_mut() += 1;
                Ok(200)
            },
            |_, _| {},
            |d| sleeper.call(d),
        );
        assert_eq!(*attempts.borrow(), 1);
        assert!(sleeper.recorded().is_empty(), "must not sleep before the first attempt");
        assert_eq!(outcome, AttemptOutcome::Success(200));
    }

    #[test]
    fn a_retry_waits_five_seconds_before_the_second_attempt() {
        let sleeper = RecordingSleeper::new();
        let attempts = RefCell::new(0u8);
        let outcome = run_attempts(
            || {
                let mut n = attempts.borrow_mut();
                *n += 1;
                if *n == 1 { Err("connection refused".to_string()) } else { Ok(200) }
            },
            |_, _| {},
            |d| sleeper.call(d),
        );
        assert_eq!(*attempts.borrow(), 2);
        assert_eq!(sleeper.recorded(), vec![Duration::from_secs(5)]);
        assert_eq!(outcome, AttemptOutcome::Success(200));
    }

    #[test]
    fn three_failures_give_up_with_the_five_then_thirty_second_backoff() {
        let sleeper = RecordingSleeper::new();
        let attempts = RefCell::new(0u8);
        let outcome = run_attempts(
            || {
                *attempts.borrow_mut() += 1;
                Err("timed out".to_string())
            },
            |_, _| {},
            |d| sleeper.call(d),
        );
        assert_eq!(*attempts.borrow(), 3, "must not exceed 3 attempts total");
        assert_eq!(
            sleeper.recorded(),
            vec![Duration::from_secs(5), Duration::from_secs(30)]
        );
        assert_eq!(outcome, AttemptOutcome::Error("timed out".to_string()));
    }

    #[test]
    fn a_non_2xx_status_is_retried_like_a_transport_error() {
        let attempts = RefCell::new(0u8);
        let outcome = run_attempts(
            || {
                *attempts.borrow_mut() += 1;
                Ok(500)
            },
            |_, _| {},
            |_| {},
        );
        assert_eq!(*attempts.borrow(), 3);
        assert_eq!(outcome, AttemptOutcome::HttpError(500));
    }

    #[test]
    fn on_attempt_is_called_once_per_attempt_with_the_right_number() {
        let seen: RefCell<Vec<u8>> = RefCell::new(Vec::new());
        run_attempts(
            || Err("boom".to_string()),
            |attempt, _| seen.borrow_mut().push(attempt),
            |_| {},
        );
        assert_eq!(*seen.borrow(), vec![1, 2, 3]);
    }

    #[test]
    fn is_success_covers_only_the_2xx_range() {
        assert!(is_success(200));
        assert!(is_success(204));
        assert!(is_success(299));
        assert!(!is_success(199));
        assert!(!is_success(300));
        assert!(!is_success(404));
        assert!(!is_success(500));
    }

    // --- resend_event: picking the right event for a manual resend -----------

    #[test]
    fn a_recording_with_text_resends_as_transcript_done() {
        let m = meta(Some("hola"), vec![]);
        assert_eq!(resend_event(&m), WebhookEvent::TranscriptDone);
    }

    #[test]
    fn a_recording_with_only_marks_and_no_transcript_resends_as_recording_stopped() {
        let m = meta(None, vec![]);
        assert_eq!(resend_event(&m), WebhookEvent::RecordingStopped);
    }

    // --- recording_meta_from_disk: sidecar / legacy degradation (§6) ---------

    #[test]
    fn a_recording_with_a_full_sidecar_reads_back_its_fields() {
        let dir = temp_dir("full-sidecar");
        let wav_path = dir.join("rec.wav");
        fs::write(
            dir.join("rec.json"),
            r#"{
                "version": 1, "audio": "rec.wav", "created_at": "2026-08-11T10:00:00+02:00",
                "duration_ms": 5000, "model": "small", "language": "es",
                "channels": { "mic": true, "system": false },
                "segments": [ { "index": 0, "start": 0.0, "end": 1.0, "speaker": "me", "text": "hola" } ],
                "marks": [ { "at_ms": 1000, "label": null } ]
            }"#,
        )
        .expect("seed sidecar");
        fs::write(dir.join("rec.txt"), "hola").expect("seed txt");

        let meta = recording_meta_from_disk(&wav_path);
        assert_eq!(meta.duration_ms, 5000);
        assert_eq!(meta.model.as_deref(), Some("small"));
        assert!(meta.channels.mic);
        assert!(!meta.channels.system);
        assert_eq!(meta.segments.len(), 1);
        assert_eq!(meta.segments[0].speaker.as_deref(), Some("me"));
        assert_eq!(meta.marks.len(), 1);
        assert_eq!(meta.text.as_deref(), Some("hola"));
    }

    #[test]
    fn a_legacy_recording_with_no_sidecar_degrades_to_both_channels_on() {
        let dir = temp_dir("legacy");
        let wav_path = dir.join("legacy.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav_path, spec).expect("create wav");
        for _ in 0..48_000 {
            writer.write_sample(0i16).expect("write");
        }
        writer.finalize().expect("finalize");

        let meta = recording_meta_from_disk(&wav_path);
        assert!(meta.channels.mic && meta.channels.system, "legacy default is both-on, not a guess");
        assert!(meta.segments.is_empty());
        assert!(meta.text.is_none());
        assert_eq!(meta.duration_ms, 1000, "duration falls back to the WAV header");
    }

    #[test]
    fn a_marks_only_sidecar_has_no_text_or_segments_but_keeps_the_marks() {
        let dir = temp_dir("marks-only");
        let wav_path = dir.join("rec.wav");
        fs::write(
            dir.join("rec.json"),
            r#"{
                "version": 1, "audio": "rec.wav", "created_at": "2026-08-11T10:30:00+02:00",
                "duration_ms": 42000, "model": "", "language": "",
                "channels": { "mic": true, "system": true }, "segments": [],
                "marks": [ { "at_ms": 4200, "label": null } ], "summary": null
            }"#,
        )
        .expect("seed");

        let meta = recording_meta_from_disk(&wav_path);
        assert!(meta.model.is_none(), "empty-string model/language become None, not Some(\"\")");
        assert!(meta.language.is_none());
        assert!(meta.segments.is_empty());
        assert_eq!(meta.marks.len(), 1);
        assert_eq!(resend_event(&meta), WebhookEvent::RecordingStopped);
    }
}
