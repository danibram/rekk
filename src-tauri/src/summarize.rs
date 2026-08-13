//! Local-first meeting summarization (plan 06).
//!
//! Manual only: `generate_summary` is never called from anywhere but the user's
//! own click — no listener on `transcript-done`, no "auto-summarize" setting.
//! Ollama on localhost is the default provider; a compatible-OpenAI endpoint is
//! opt-in and, when its host is not loopback, the frontend keeps a persistent
//! warning visible (`is_local` below is what drives that banner).
//!
//! Deliberately not gated behind `#[cfg(target_os = "macos")]`, unlike `whisper`:
//! this module treats the `.json` sidecar as raw `serde_json::Value` (never
//! `whisper::TranscriptDoc`) for the same reason `webhook.rs` does — see that
//! module's doc comment. It only ever reads a sidecar/`.txt` pair that some
//! other (mac-only) part of the app already produced.

use std::{
    fs,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};

use crate::config::{self, SummaryProviderConfig, SummaryProviderKind};
use crate::paths::RecordingPaths;

// --- Local vs. remote (§3.3) -------------------------------------------------

/// Strictly loopback — `localhost`/`127.0.0.1`/`::1` — deliberately narrower
/// than `config::is_local_host` (which also allows RFC1918 private ranges for
/// the webhook feature). A LAN Ollama on another machine on the same network
/// still genuinely leaves *this* machine, so it must not read as "local" here.
/// Documented risk of this choice: plan 06 §8.
fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

/// Whether a provider config sends data to this machine and nowhere else.
/// Independent of `kind`: a compatible-OpenAI endpoint on `localhost` (LM
/// Studio, `llama.cpp --server`) is exactly as local as Ollama would be at the
/// same host, and an Ollama pointed at a remote IP is exactly as remote as any
/// other provider would be. An unparseable URL is never treated as safely
/// local — better to warn on a config error than to hide it.
pub fn is_local(cfg: &SummaryProviderConfig) -> bool {
    match config::split_scheme_and_host(&cfg.base_url) {
        Ok((_, host)) => is_loopback_host(&host),
        Err(_) => false,
    }
}

fn provider_str(kind: SummaryProviderKind) -> &'static str {
    match kind {
        SummaryProviderKind::Ollama => "ollama",
        SummaryProviderKind::OpenAiCompatible => "openai_compatible",
    }
}

// --- Chunking: map-reduce with a word threshold (§3.5) ----------------------

/// A meeting under ~20-25 minutes at normal pace: one prompt, no map step.
/// Chosen high enough that most one-on-ones and short syncs stay single-shot,
/// low enough to keep `num_ctx: 6144` (below) comfortably ahead of the prompt.
const SINGLE_PASS_WORD_LIMIT: usize = 3000;

/// ~6-9 minutes of speech per chunk — short enough that canceling mid-generation
/// loses at most one chunk, long enough that a chunk digest is worth the round trip.
const CHUNK_TARGET_WORDS: usize = 1400;

/// Fixed context window sent to Ollama (`options.num_ctx`) for every call. Not
/// discovered per-model (§8 risk: Ollama's `/api/tags` does not reliably expose
/// it) — a conservative constant that fits comfortably in a 3-8B model's default
/// footprint rather than a value tuned per installed model.
const NUM_CTX: u64 = 6144;

fn word_count(text: &str) -> usize {
    text.split_whitespace().count()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SummaryMode {
    Single,
    MapReduce,
}

impl SummaryMode {
    fn as_str(self) -> &'static str {
        match self {
            SummaryMode::Single => "single",
            SummaryMode::MapReduce => "map_reduce",
        }
    }
}

fn choose_mode(total_words: usize) -> SummaryMode {
    if total_words > SINGLE_PASS_WORD_LIMIT {
        SummaryMode::MapReduce
    } else {
        SummaryMode::Single
    }
}

/// One transcript line, independent of `whisper::TranscriptSegment` (see the
/// module doc for why this module stays off the mac-only `whisper` module).
#[derive(Debug, Clone)]
struct SummarySegment {
    start: f64,
    end: f64,
    speaker: Option<String>,
    text: String,
}

/// Splits segment indices into contiguous groups of roughly `target_words`
/// words each, always closing a chunk at a segment boundary — never mid-segment,
/// since a segment is already whisper's own sentence-ish unit and splitting it
/// would produce a fragment with no clean start or end for the map prompt.
///
/// Deliberately by word count rather than by a fixed segment count (rejected
/// in §3.5: whisper segments vary wildly in length) and not by speaker turn
/// (also rejected: fast back-and-forth dialogue would produce too many tiny
/// chunks).
fn chunk_segments(segments: &[SummarySegment], target_words: usize) -> Vec<Vec<usize>> {
    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut words_in_current = 0usize;

    for (i, seg) in segments.iter().enumerate() {
        current.push(i);
        words_in_current += word_count(&seg.text);
        if words_in_current >= target_words {
            chunks.push(std::mem::take(&mut current));
            words_in_current = 0;
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

// --- Prompt formatting (§3.6-3.7) -------------------------------------------

fn format_ts(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    format!("{:02}:{:02}", total / 60, total % 60)
}

/// `"yo"/"me"` for the mic channel, `"interlocutor"/"them"` for the system
/// channel, no label at all for `None` — never invent an attribution the
/// audio pipeline could not make (§3.6).
fn speaker_label(speaker: Option<&str>, lang: &str) -> Option<&'static str> {
    match speaker {
        Some("me") => Some(if lang == "es" { "yo" } else { "me" }),
        Some("them") => Some(if lang == "es" { "interlocutor" } else { "them" }),
        _ => None,
    }
}

fn format_segment_line(seg: &SummarySegment, lang: &str) -> String {
    let ts = format_ts(seg.start);
    match speaker_label(seg.speaker.as_deref(), lang) {
        Some(label) => format!("[{ts}] {label}: {}", seg.text),
        None => format!("[{ts}] {}", seg.text),
    }
}

fn marks_summary_line(marks: &[Value], lang: &str) -> String {
    let none_label = if lang == "es" { "ninguno" } else { "none" };
    if marks.is_empty() {
        return none_label.to_string();
    }
    marks
        .iter()
        .filter_map(|m| m.get("at_ms").and_then(|v| v.as_f64()))
        .map(|ms| format_ts(ms / 1000.0))
        .collect::<Vec<_>>()
        .join(", ")
}

const JSON_SCHEMA_ES: &str = r#"Devuelve ÚNICAMENTE un objeto JSON válido, sin texto antes ni después, sin backticks ni bloques de código, con exactamente esta forma:
{
  "narrative": "2 a 4 párrafos en prosa que resuman la reunión de principio a fin",
  "key_points": ["punto clave 1", "punto clave 2"],
  "action_items": [
    {"text": "qué hay que hacer", "owner": "me" | "them" | null, "due": null}
  ]
}
Si no hay action items, devuelve "action_items": []. No inventes información que no esté en el texto."#;

const JSON_SCHEMA_EN: &str = r#"Return ONLY a valid JSON object, no text before or after, no backticks or code blocks, with exactly this shape:
{
  "narrative": "2 to 4 paragraphs summarizing the meeting from start to end",
  "key_points": ["key point 1", "key point 2"],
  "action_items": [
    {"text": "what needs doing", "owner": "me" | "them" | null, "due": null}
  ]
}
If there are no action items, return "action_items": []. Do not invent information not present in the text."#;

fn build_single_prompt(segments: &[SummarySegment], marks: &[Value], lang: &str) -> String {
    let lines: String = segments.iter().map(|s| format_segment_line(s, lang)).collect::<Vec<_>>().join("\n");
    let marks_line = marks_summary_line(marks, lang);
    if lang == "es" {
        format!(
            "Eres un asistente que redacta el resumen final de una reunión grabada, a partir del transcript completo. Responde siempre en español.\n\n{lines}\n\nMomentos que el usuario marcó manualmente como importantes durante la grabación: {marks_line}.\n\n{JSON_SCHEMA_ES}"
        )
    } else {
        format!(
            "You write the final summary of a recorded meeting, from the full transcript. Always respond in English.\n\n{lines}\n\nMoments the user manually marked as important during the recording: {marks_line}.\n\n{JSON_SCHEMA_EN}"
        )
    }
}

fn build_map_prompt(segments: &[&SummarySegment], lang: &str) -> String {
    let lines: String = segments.iter().map(|s| format_segment_line(s, lang)).collect::<Vec<_>>().join("\n");
    let start = format_ts(segments.first().map(|s| s.start).unwrap_or(0.0));
    let end = format_ts(segments.last().map(|s| s.end).unwrap_or(0.0));
    if lang == "es" {
        format!(
            "Eres un asistente que resume fragmentos de transcripciones de reuniones grabadas. \"me\" es la persona que grabó la reunión; \"them\" son los demás participantes.\n\nFragmento de la reunión ({start} a {end}):\n{lines}\n\nDevuelve como máximo 6 viñetas con lo más relevante de este fragmento: decisiones tomadas, datos concretos mencionados, y cualquier tarea o compromiso que alguien asuma. Sintetiza, no copies el texto literal. Si el fragmento no tiene contenido relevante, responde solo con: \"- (sin contenido relevante)\"."
        )
    } else {
        format!(
            "You summarize fragments of recorded meeting transcripts. \"me\" is the person who recorded the meeting; \"them\" are the other participants.\n\nMeeting fragment ({start} to {end}):\n{lines}\n\nReturn at most 6 bullet points with what matters in this fragment: decisions made, concrete facts mentioned, and any task or commitment someone takes on. Synthesize, do not copy text verbatim. If the fragment has nothing relevant, reply only with: \"- (nothing relevant)\"."
        )
    }
}

fn build_reduce_prompt(digests: &[(String, String)], marks: &[Value], lang: &str) -> String {
    let body: String = digests
        .iter()
        .map(|(range, text)| format!("[{range}]\n{text}"))
        .collect::<Vec<_>>()
        .join("\n\n");
    let marks_line = marks_summary_line(marks, lang);
    if lang == "es" {
        format!(
            "Eres un asistente que redacta el resumen final de una reunión grabada, a partir de resúmenes de fragmentos. Responde siempre en español.\n\n{body}\n\nMomentos que el usuario marcó manualmente como importantes durante la grabación: {marks_line}.\n\n{JSON_SCHEMA_ES}"
        )
    } else {
        format!(
            "You write the final summary of a recorded meeting, from fragment summaries. Always respond in English.\n\n{body}\n\nMoments the user manually marked as important during the recording: {marks_line}.\n\n{JSON_SCHEMA_EN}"
        )
    }
}

// --- Output schema + parse cascade (§3.8) -----------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ActionItem {
    pub text: String,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub due: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Default)]
struct SummaryJson {
    narrative: String,
    key_points: Vec<String>,
    action_items: Vec<ActionItem>,
}

struct ParsedSummary {
    json: SummaryJson,
    parse_fallback: bool,
}

/// Parses one LLM response with the cascade from §3.8. Never fails — a
/// response this module cannot make sense of still becomes a `SummaryJson`
/// (raw text as `narrative`, `parse_fallback: true`), because losing the
/// user's wait time to an error is worse than showing an unstructured summary.
fn parse_model_output(raw: &str) -> ParsedSummary {
    let trimmed = raw.trim();

    if let Some(json) = try_parse_strict_json(trimmed) {
        return ParsedSummary { json, parse_fallback: false };
    }
    if let Some(unfenced) = strip_code_fence(trimmed) {
        if let Some(json) = try_parse_strict_json(&unfenced) {
            return ParsedSummary { json, parse_fallback: false };
        }
    }
    if let Some(json) = parse_markdown_heuristic(trimmed) {
        return ParsedSummary { json, parse_fallback: false };
    }

    ParsedSummary {
        json: SummaryJson {
            narrative: trimmed.to_string(),
            key_points: Vec::new(),
            action_items: Vec::new(),
        },
        parse_fallback: true,
    }
}

/// Step 1/2 of the cascade: parses `text` as JSON and requires a non-empty
/// `narrative` string to count as success. An object with none of the
/// expected keys (e.g. `{}`, or JSON of a completely different shape) is
/// deliberately *not* treated as a successful parse — routing it to the
/// markdown/raw fallback is more honest than silently reporting an empty
/// summary as if the model had answered correctly.
fn try_parse_strict_json(text: &str) -> Option<SummaryJson> {
    let value: Value = serde_json::from_str(text).ok()?;
    let obj = value.as_object()?;
    let narrative = obj.get("narrative")?.as_str()?.trim();
    if narrative.is_empty() {
        return None;
    }
    let key_points = obj
        .get("key_points")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let action_items = obj
        .get("action_items")
        .and_then(|v| v.as_array())
        .map(|arr| arr.iter().filter_map(parse_action_item).collect())
        .unwrap_or_default();
    Some(SummaryJson {
        narrative: narrative.to_string(),
        key_points,
        action_items,
    })
}

fn parse_action_item(v: &Value) -> Option<ActionItem> {
    let text = v.get("text")?.as_str()?.trim();
    if text.is_empty() {
        return None;
    }
    let owner = v.get("owner").and_then(|o| o.as_str()).map(str::to_string);
    let due = v.get("due").and_then(|o| o.as_str()).map(str::to_string);
    Some(ActionItem { text: text.to_string(), owner, due })
}

/// Step 2 of the cascade: some small models wrap valid JSON in a ```` ```json ```` /
/// ```` ``` ```` fence despite being told not to. Strips the fence so the JSON
/// underneath gets a second chance at step 1's parser.
fn strip_code_fence(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if !trimmed.starts_with("```") {
        return None;
    }
    let after_open = trimmed.splitn(2, '\n').nth(1)?;
    let end = after_open.rfind("```")?;
    Some(after_open[..end].trim().to_string())
}

#[derive(PartialEq, Clone, Copy)]
enum MdSection {
    None,
    Narrative,
    KeyPoints,
    Actions,
}

fn is_header_line(line: &str) -> bool {
    line.starts_with('#')
}

fn starts_with_any(haystack: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| haystack.starts_with(n))
}

/// Extracts the text of a `-`/`*`/`•`/`1.`/`1)`-prefixed line, or `None` if the
/// line carries no such marker (§3.8.3: plain prose under a bullet heading is
/// left out rather than mistaken for a bullet).
fn bullet_text(line: &str) -> Option<String> {
    let trimmed = line.trim();
    for prefix in ['-', '*', '•'] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            let text = rest.trim();
            return (!text.is_empty()).then(|| text.to_string());
        }
    }
    let digits_end = trimmed.find(|c: char| !c.is_ascii_digit()).unwrap_or(0);
    if digits_end > 0 {
        if let Some(marker) = trimmed[digits_end..].chars().next() {
            if marker == '.' || marker == ')' {
                let text = trimmed[digits_end + 1..].trim();
                return (!text.is_empty()).then(|| text.to_string());
            }
        }
    }
    None
}

/// Step 3 of the cascade: some models ignore the JSON instruction entirely and
/// answer in Markdown with headers close to what was asked for. Recognizes
/// es/en header variants for narrative/key-points/action-items and buckets the
/// following lines accordingly. Returns `None` (never a partial success) when
/// no recognizable header appears at all, so the raw-text fallback (step 4)
/// is what actually runs for genuinely unstructured output.
fn parse_markdown_heuristic(text: &str) -> Option<SummaryJson> {
    let mut narrative_lines: Vec<String> = Vec::new();
    let mut key_points: Vec<String> = Vec::new();
    let mut action_items: Vec<ActionItem> = Vec::new();
    let mut section = MdSection::None;
    let mut matched_any_header = false;

    for line in text.lines() {
        let trimmed = line.trim();
        if is_header_line(trimmed) {
            let heading = trimmed.trim_start_matches('#').trim().to_lowercase();
            if starts_with_any(&heading, &["resumen", "summary", "narrative"]) {
                section = MdSection::Narrative;
                matched_any_header = true;
                continue;
            } else if starts_with_any(&heading, &["puntos clave", "punto clave", "key point"]) {
                section = MdSection::KeyPoints;
                matched_any_header = true;
                continue;
            } else if starts_with_any(&heading, &["acciones", "accion", "action item", "tareas", "tarea"]) {
                section = MdSection::Actions;
                matched_any_header = true;
                continue;
            }
        }
        if trimmed.is_empty() {
            continue;
        }
        match section {
            MdSection::Narrative => narrative_lines.push(trimmed.to_string()),
            MdSection::KeyPoints => {
                if let Some(item) = bullet_text(trimmed) {
                    key_points.push(item);
                }
            }
            MdSection::Actions => {
                if let Some(item) = bullet_text(trimmed) {
                    action_items.push(ActionItem { text: item, owner: None, due: None });
                }
            }
            MdSection::None => {}
        }
    }

    if !matched_any_header {
        return None;
    }
    Some(SummaryJson {
        narrative: narrative_lines.join(" "),
        key_points,
        action_items,
    })
}

/// The `summary` object persisted to the sidecar (§5.3 schema).
///
/// Every field defaults on deserialize — this module always writes all of
/// them, but `export.rs` reads this back from opaque sidecar JSON that could
/// in principle be a hand-edited or older/partial object; defaulting missing
/// fields degrades gracefully instead of losing the whole section over one
/// missing key, same spirit as `config.rs`'s sections.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SummaryDoc {
    #[serde(default = "default_summary_doc_version")]
    pub version: u32,
    #[serde(default)]
    pub generated_at: String,
    #[serde(default)]
    pub provider: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub language: String,
    #[serde(default)]
    pub narrative: String,
    #[serde(default)]
    pub key_points: Vec<String>,
    #[serde(default)]
    pub action_items: Vec<ActionItem>,
    #[serde(default)]
    pub parse_fallback: bool,
    #[serde(default)]
    pub stale: bool,
}

fn default_summary_doc_version() -> u32 {
    1
}

// --- Sidecar I/O (raw JSON, cross-platform) ---------------------------------

fn read_sidecar(doc_path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(doc_path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Temp-file-then-rename, same pattern as every other sidecar writer in this
/// codebase (`config.rs`, `whisper.rs`, `lib.rs::write_minimal_sidecar`).
fn write_sidecar(paths: &RecordingPaths, doc: &Value) -> Result<(), String> {
    let doc_path = paths.sidecar("json");
    let tmp_path = paths.sidecar("json.tmp");
    let json = serde_json::to_string_pretty(doc).map_err(|err| format!("Could not serialize sidecar: {err}"))?;
    fs::write(&tmp_path, json).map_err(|err| format!("Could not write sidecar: {err}"))?;
    fs::rename(&tmp_path, &doc_path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!("Could not finalize sidecar: {err}")
    })
}

/// Loads a sidecar usable for summarization, building an emergency one from a
/// legacy `.txt` when needed (§6 migration).
///
/// A sidecar can exist with `segments: []` (written by `stop_recording` to
/// hold marks before any transcription happens) — that is *not* a transcript,
/// same rule `export.rs` applies, so this treats it exactly like "no sidecar"
/// and falls through to the `.txt`. This is a local, emergency construction:
/// if plan 02 already migrated the file to a real sidecar before the user
/// clicks "generate summary", this branch never runs.
fn load_summarizable_doc(wav_path: &Path) -> Result<Value, String> {
    let siblings = RecordingPaths::for_audio(wav_path);
    let existing = read_sidecar(&siblings.sidecar("json"));

    let has_segments = existing
        .as_ref()
        .and_then(|d| d.get("segments"))
        .and_then(|s| s.as_array())
        .map(|arr| !arr.is_empty())
        .unwrap_or(false);

    if has_segments {
        return Ok(existing.expect("checked has_segments above"));
    }

    let txt_path = siblings.sidecar("txt");
    let text = fs::read_to_string(&txt_path)
        .ok()
        .filter(|t| !t.trim().is_empty())
        .ok_or_else(|| "No transcript available to summarize".to_string())?;

    let duration_ms = existing
        .as_ref()
        .and_then(|d| d.get("duration_ms"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let mut doc = existing.unwrap_or_else(|| {
        json!({
            "version": 1,
            "audio": wav_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default(),
            "created_at": chrono::Local::now().to_rfc3339(),
            "duration_ms": duration_ms,
            "model": "",
            "language": "",
            "channels": { "mic": true, "system": true },
            "marks": [],
            "summary": null,
        })
    });
    doc["segments"] = json!([{
        "index": 0,
        "start": 0.0,
        "end": duration_ms as f64 / 1000.0,
        "speaker": null,
        "text": text.trim(),
    }]);
    Ok(doc)
}

fn segments_from_doc(doc: &Value) -> Vec<SummarySegment> {
    doc.get("segments")
        .and_then(|s| s.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|s| {
                    Some(SummarySegment {
                        start: s.get("start")?.as_f64()?,
                        end: s.get("end").and_then(|v| v.as_f64()).unwrap_or(0.0),
                        speaker: s.get("speaker").and_then(|sp| sp.as_str()).map(str::to_string),
                        text: s.get("text")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn marks_from_doc(doc: &Value) -> Vec<Value> {
    doc.get("marks").and_then(|m| m.as_array()).cloned().unwrap_or_default()
}

// --- HTTP transport: NDJSON (Ollama) / SSE (compatible-OpenAI) streaming ---
//
// Same shape as `whisper.rs::download_model_inner`: a blocking `ureq` read
// loop with a cancel flag checked every line, adapted here to parse one JSON
// object (Ollama) or one `data: {...}` frame (OpenAI-style SSE) per line
// instead of discarding raw bytes.

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// "No new bytes for N seconds", not a total-duration timeout — a live local
/// model's deltas arrive far faster than this in practice.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Guardrail so a genuinely stuck server cannot leave `SUMMARY_IN_FLIGHT`
/// latched forever if the user never comes back to look (§3.4).
const MAX_CHAT_DURATION: Duration = Duration::from_secs(300);

static SUMMARY_CANCEL: AtomicBool = AtomicBool::new(false);
static SUMMARY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct ChatMessage {
    role: &'static str,
    content: String,
}

/// Extracts the text delta from one Ollama `/api/chat` NDJSON line
/// (`{"message":{"content":"tok"},"done":false}`). `None` for a line that
/// parses but carries no content (e.g. the final `{"done":true,...}` line).
fn parse_ollama_ndjson_line(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    value
        .get("message")
        .and_then(|m| m.get("content"))
        .and_then(|c| c.as_str())
        .map(str::to_string)
}

fn ollama_line_is_done(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|v| v.get("done").and_then(|d| d.as_bool()))
        .unwrap_or(false)
}

/// Extracts the text delta from one OpenAI-style SSE `data: {...}` frame
/// (`choices[0].delta.content`). Caller strips the `data: ` prefix first.
fn parse_sse_delta(data: &str) -> Option<String> {
    let value: Value = serde_json::from_str(data).ok()?;
    value
        .get("choices")?
        .get(0)?
        .get("delta")?
        .get("content")?
        .as_str()
        .map(str::to_string)
}

/// Streams one chat completion, delivering each text delta to `on_delta` as it
/// arrives and returning the full accumulated text. Checks `SUMMARY_CANCEL` on
/// every line (mirroring `whisper.rs`'s `DOWNLOAD_CANCEL` check) so a cancel
/// closes the socket within one read, not at the end of the response.
fn stream_chat(
    cfg: &SummaryProviderConfig,
    messages: &[ChatMessage],
    force_json: bool,
    mut on_delta: impl FnMut(&str),
) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(CONNECT_TIMEOUT)
        .timeout_read(READ_TIMEOUT)
        .build();
    let started = Instant::now();
    let mut full = String::new();
    let base = cfg.base_url.trim_end_matches('/');

    match cfg.kind {
        SummaryProviderKind::Ollama => {
            let url = format!("{base}/api/chat");
            let body = json!({
                "model": cfg.model,
                "messages": messages.iter().map(|m| json!({"role": m.role, "content": m.content})).collect::<Vec<_>>(),
                "stream": true,
                "format": if force_json { Value::String("json".to_string()) } else { Value::Null },
                "options": { "num_ctx": NUM_CTX },
            });
            let payload = serde_json::to_string(&body).map_err(|err| format!("Could not serialize request: {err}"))?;
            let response = agent
                .post(&url)
                .set("Content-Type", "application/json")
                .send_string(&payload)
                .map_err(|err| format!("Ollama request failed: {err}"))?;
            for line in BufReader::new(response.into_reader()).lines() {
                if SUMMARY_CANCEL.load(Ordering::Relaxed) {
                    return Err("Summary cancelled".to_string());
                }
                if started.elapsed() > MAX_CHAT_DURATION {
                    return Err("Summary generation timed out".to_string());
                }
                let line = line.map_err(|err| format!("Stream read error: {err}"))?;
                if line.trim().is_empty() {
                    continue;
                }
                if let Some(delta) = parse_ollama_ndjson_line(&line) {
                    if !delta.is_empty() {
                        on_delta(&delta);
                        full.push_str(&delta);
                    }
                }
                if ollama_line_is_done(&line) {
                    break;
                }
            }
        }
        SummaryProviderKind::OpenAiCompatible => {
            let url = format!("{base}/chat/completions");
            let mut req = agent.post(&url).set("Content-Type", "application/json");
            if let Some(key) = cfg.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
                req = req.set("Authorization", &format!("Bearer {key}"));
            }
            let body = json!({
                "model": cfg.model,
                "messages": messages.iter().map(|m| json!({"role": m.role, "content": m.content})).collect::<Vec<_>>(),
                "stream": true,
                "response_format": if force_json { json!({"type": "json_object"}) } else { Value::Null },
            });
            let payload = serde_json::to_string(&body).map_err(|err| format!("Could not serialize request: {err}"))?;
            let response = req
                .send_string(&payload)
                .map_err(|err| format!("Request failed: {err}"))?;
            for line in BufReader::new(response.into_reader()).lines() {
                if SUMMARY_CANCEL.load(Ordering::Relaxed) {
                    return Err("Summary cancelled".to_string());
                }
                if started.elapsed() > MAX_CHAT_DURATION {
                    return Err("Summary generation timed out".to_string());
                }
                let line = line.map_err(|err| format!("Stream read error: {err}"))?;
                let Some(data) = line.strip_prefix("data: ") else { continue };
                if data.trim() == "[DONE]" {
                    break;
                }
                if let Some(delta) = parse_sse_delta(data) {
                    if !delta.is_empty() {
                        on_delta(&delta);
                        full.push_str(&delta);
                    }
                }
            }
        }
    }

    Ok(full)
}

// --- Provider probing (§3.2) -------------------------------------------------

#[derive(Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaModelEntry>,
}
#[derive(Deserialize)]
struct OllamaModelEntry {
    name: String,
}

/// `GET {base_url}/api/tags`. A connection failure here is the *expected*
/// state when the user has no Ollama running — the UI (§3.2) shows it as a
/// neutral "not running" hint, never a red error toast.
fn fetch_ollama_models(base_url: &str) -> Result<Vec<String>, String> {
    let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_millis(1500)).build();
    let url = format!("{}/api/tags", base_url.trim_end_matches('/'));
    let response = agent
        .get(&url)
        .call()
        .map_err(|err| format!("Could not reach Ollama at {base_url}: {err}"))?;
    let body = response.into_string().map_err(|err| format!("Could not read response: {err}"))?;
    let parsed: OllamaTagsResponse =
        serde_json::from_str(&body).map_err(|err| format!("Unexpected response from Ollama: {err}"))?;
    Ok(parsed.models.into_iter().map(|m| m.name).collect())
}

#[derive(Deserialize)]
struct OpenAiModelsResponse {
    #[serde(default)]
    data: Vec<OpenAiModelEntry>,
}
#[derive(Deserialize)]
struct OpenAiModelEntry {
    id: String,
}

/// `GET {base_url}/models`, the de-facto convention every compatible-OpenAI
/// backend (OpenAI, Groq, OpenRouter, LM Studio) implements alongside
/// `/chat/completions`. Used only as a lightweight "is this reachable and
/// does it look like an OpenAI-shaped API" probe for `test_summary_provider`.
fn fetch_openai_compatible_models(cfg: &SummaryProviderConfig) -> Result<Vec<String>, String> {
    let agent = ureq::AgentBuilder::new().timeout_connect(Duration::from_secs(5)).build();
    let url = format!("{}/models", cfg.base_url.trim_end_matches('/'));
    let mut req = agent.get(&url);
    if let Some(key) = cfg.api_key.as_deref().map(str::trim).filter(|k| !k.is_empty()) {
        req = req.set("Authorization", &format!("Bearer {key}"));
    }
    let response = req.call().map_err(|err| format!("Could not reach {}: {err}", cfg.base_url))?;
    let body = response.into_string().map_err(|err| format!("Could not read response: {err}"))?;
    let parsed: OpenAiModelsResponse =
        serde_json::from_str(&body).map_err(|err| format!("Unexpected response: {err}"))?;
    Ok(parsed.data.into_iter().map(|m| m.id).collect())
}

#[derive(Serialize)]
pub struct ProviderTestResult {
    pub ok: bool,
    pub message: String,
    pub models: Option<Vec<String>>,
}

// --- Orchestration -----------------------------------------------------------

#[derive(Serialize, Clone)]
struct SummaryStarted {
    path: String,
    provider: &'static str,
    model: String,
    mode: &'static str,
    chunk_count: usize,
}

#[derive(Serialize, Clone)]
struct SummaryChunkProgress {
    path: String,
    chunk_index: usize,
    chunk_count: usize,
}

#[derive(Serialize, Clone)]
struct SummaryDelta {
    path: String,
    stage: &'static str,
    text: String,
}

#[derive(Serialize, Clone)]
struct SummaryDoneEvent {
    path: String,
    summary: SummaryDoc,
}

#[derive(Serialize, Clone)]
struct SummaryErrorEvent {
    path: String,
    message: String,
}

fn run_chat(app: &AppHandle, path: &str, cfg: &SummaryProviderConfig, prompt: String, stage: &'static str, force_json: bool) -> Result<String, String> {
    let messages = [ChatMessage { role: "user", content: prompt }];
    let app_for_delta = app.clone();
    let path_for_delta = path.to_string();
    stream_chat(cfg, &messages, force_json, |delta: &str| {
        let _ = app_for_delta.emit(
            "summary-delta",
            SummaryDelta { path: path_for_delta.clone(), stage, text: delta.to_string() },
        );
    })
}

fn run_summary_inner(app: &AppHandle, wav_path: &Path) -> Result<(), String> {
    let path_str = wav_path.to_string_lossy().to_string();
    let mut doc = load_summarizable_doc(wav_path)?;
    let segments = segments_from_doc(&doc);
    if segments.is_empty() {
        return Err("No transcript available to summarize".to_string());
    }
    let marks = marks_from_doc(&doc);
    let raw_language = doc.get("language").and_then(|v| v.as_str()).unwrap_or("").to_string();
    // §3.7: es/en have real templates; anything else (including unset/legacy)
    // falls back to the English template, but the persisted `language` field
    // stays whatever the transcript actually detected.
    let lang = if raw_language == "es" { "es" } else { "en" };

    let cfg = config::get().summary;
    if cfg.model.trim().is_empty() {
        return Err("No summarization model selected — pick one in Setup › Summarization".to_string());
    }
    config::validate_summary_config(&cfg)?;

    let total_words: usize = segments.iter().map(|s| word_count(&s.text)).sum();
    let mode = choose_mode(total_words);
    let chunks: Vec<Vec<usize>> = match mode {
        SummaryMode::Single => vec![(0..segments.len()).collect()],
        SummaryMode::MapReduce => chunk_segments(&segments, CHUNK_TARGET_WORDS),
    };
    let chunk_count = chunks.len();
    let provider = provider_str(cfg.kind);

    let _ = app.emit(
        "summary-started",
        SummaryStarted {
            path: path_str.clone(),
            provider,
            model: cfg.model.clone(),
            mode: mode.as_str(),
            chunk_count,
        },
    );

    let parsed = match mode {
        SummaryMode::Single => {
            let prompt = build_single_prompt(&segments, &marks, lang);
            let text = run_chat(app, &path_str, &cfg, prompt, "reduce", true)?;
            parse_model_output(&text)
        }
        SummaryMode::MapReduce => {
            let mut digests: Vec<(String, String)> = Vec::with_capacity(chunk_count);
            for (i, idxs) in chunks.iter().enumerate() {
                let chunk_segs: Vec<&SummarySegment> = idxs.iter().map(|&j| &segments[j]).collect();
                let prompt = build_map_prompt(&chunk_segs, lang);
                let text = run_chat(app, &path_str, &cfg, prompt, "map", false)?;
                let range = format!(
                    "{} - {}",
                    format_ts(chunk_segs.first().map(|s| s.start).unwrap_or(0.0)),
                    format_ts(chunk_segs.last().map(|s| s.end).unwrap_or(0.0)),
                );
                digests.push((range, text));
                let _ = app.emit(
                    "summary-chunk-progress",
                    SummaryChunkProgress { path: path_str.clone(), chunk_index: i + 1, chunk_count },
                );
            }
            let prompt = build_reduce_prompt(&digests, &marks, lang);
            let text = run_chat(app, &path_str, &cfg, prompt, "reduce", true)?;
            parse_model_output(&text)
        }
    };

    let summary_doc = SummaryDoc {
        version: 1,
        generated_at: chrono::Local::now().to_rfc3339(),
        provider: provider.to_string(),
        model: cfg.model.clone(),
        language: raw_language,
        narrative: parsed.json.narrative,
        key_points: parsed.json.key_points,
        action_items: parsed.json.action_items,
        parse_fallback: parsed.parse_fallback,
        stale: false,
    };

    doc["summary"] = serde_json::to_value(&summary_doc).map_err(|err| format!("Could not serialize summary: {err}"))?;
    write_sidecar(&RecordingPaths::for_audio(wav_path), &doc)?;

    let _ = app.emit("summary-done", SummaryDoneEvent { path: path_str, summary: summary_doc });
    Ok(())
}

fn run_summary(app: &AppHandle, wav_path: &Path) -> Result<(), String> {
    if SUMMARY_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return Err("A summary is already being generated".to_string());
    }
    SUMMARY_CANCEL.store(false, Ordering::Relaxed);

    let result = run_summary_inner(app, wav_path);

    SUMMARY_IN_FLIGHT.store(false, Ordering::Relaxed);
    if let Err(err) = &result {
        let _ = app.emit(
            "summary-error",
            SummaryErrorEvent { path: wav_path.to_string_lossy().to_string(), message: err.clone() },
        );
    }
    result
}

// --- Tauri commands -----------------------------------------------------------

#[tauri::command]
pub fn get_summary_config() -> SummaryProviderConfig {
    config::get().summary
}

#[tauri::command]
pub fn save_summary_config(config: SummaryProviderConfig) -> Result<(), String> {
    config::validate_summary_config(&config)?;
    config::update_summary_config(config)
}

/// Never returns an error toast worth showing for "Ollama isn't running" —
/// that is `ok: false` with a neutral message the UI renders like the
/// `models_dir` row (§3.2), not like a failed operation.
#[tauri::command]
pub async fn test_summary_provider(
    config: SummaryProviderConfig,
) -> Result<ProviderTestResult, String> {
    // Probing a provider that is not running blocks until the connect timeout,
    // which on the main thread means a frozen window.
    tauri::async_runtime::spawn_blocking(move || test_summary_provider_blocking(config))
        .await
        .map_err(|err| format!("Provider test task panicked: {err}"))?
}

fn test_summary_provider_blocking(
    config: SummaryProviderConfig,
) -> Result<ProviderTestResult, String> {
    match config.kind {
        SummaryProviderKind::Ollama => match fetch_ollama_models(&config.base_url) {
            Ok(models) if models.is_empty() => Ok(ProviderTestResult {
                ok: true,
                message: "Ollama is running but has no models installed — try `ollama pull llama3.2` in a terminal".to_string(),
                models: Some(models),
            }),
            Ok(models) => Ok(ProviderTestResult {
                ok: true,
                message: format!("Ollama is running · {} model(s) available", models.len()),
                models: Some(models),
            }),
            Err(err) => Ok(ProviderTestResult {
                ok: false,
                message: format!("Ollama is not running at {} — {err}", config.base_url),
                models: None,
            }),
        },
        SummaryProviderKind::OpenAiCompatible => match fetch_openai_compatible_models(&config) {
            Ok(models) => Ok(ProviderTestResult {
                ok: true,
                message: format!("Connected · {} model(s) available", models.len()),
                models: Some(models),
            }),
            Err(err) => Ok(ProviderTestResult { ok: false, message: err, models: None }),
        },
    }
}

#[tauri::command]
pub async fn list_ollama_models(base_url: String) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || fetch_ollama_models(&base_url))
        .await
        .map_err(|err| format!("Model list task panicked: {err}"))?
}

/// Not in the plan's own §5.1 command list, added so the frontend's "leaving
/// this machine" banner (§3.3) can ask Rust rather than re-implementing the
/// same loopback-host parsing in JS and risking the two definitions drifting
/// apart. Called with the *draft* config as the user edits Setup, not just
/// the persisted one — the banner has to react before the user saves.
#[tauri::command]
pub fn is_summary_provider_local(config: SummaryProviderConfig) -> bool {
    is_local(&config)
}

#[tauri::command]
pub async fn generate_summary(app: AppHandle, path: String) -> Result<(), String> {
    let wav_path = PathBuf::from(&path);
    if !wav_path.exists() {
        return Err("Audio file does not exist".to_string());
    }
    // Same rationale as `transcribe_recording` (lib.rs): a blocking HTTP call
    // of tens of seconds must not run on the Tauri async runtime.
    tauri::async_runtime::spawn_blocking(move || run_summary(&app, &wav_path))
        .await
        .map_err(|err| format!("Summary task panicked: {err}"))?
}

#[tauri::command]
pub fn cancel_summary() -> Result<(), String> {
    SUMMARY_CANCEL.store(true, Ordering::Relaxed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-summarize-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn seg(start: f64, text: &str) -> SummarySegment {
        SummarySegment { start, end: start + 1.0, speaker: None, text: text.to_string() }
    }

    fn cfg(kind: SummaryProviderKind, base_url: &str) -> SummaryProviderConfig {
        SummaryProviderConfig { kind, base_url: base_url.to_string(), api_key: None, model: "x".to_string() }
    }

    // --- is_local: host-only, independent of provider kind (§3.3) -----------

    #[test]
    fn localhost_and_loopback_variants_are_local_for_either_provider_kind() {
        assert!(is_local(&cfg(SummaryProviderKind::Ollama, "http://localhost:11434")));
        assert!(is_local(&cfg(SummaryProviderKind::Ollama, "http://127.0.0.1:11434")));
        assert!(is_local(&cfg(SummaryProviderKind::Ollama, "http://[::1]:8080")));
        // LM Studio / llama.cpp --server: compatible-OpenAI on localhost is just
        // as local as Ollama would be at the same host (§3.3's actual rule).
        assert!(is_local(&cfg(SummaryProviderKind::OpenAiCompatible, "http://localhost:8080/v1")));
    }

    #[test]
    fn a_remote_host_is_not_local_even_for_ollama() {
        // Ollama pointed at a remote IP leaves the machine just like anything else.
        assert!(!is_local(&cfg(SummaryProviderKind::Ollama, "http://192.168.1.50:11434")));
        assert!(!is_local(&cfg(SummaryProviderKind::OpenAiCompatible, "https://api.groq.com/openai/v1")));
    }

    #[test]
    fn a_private_lan_address_is_not_local_unlike_the_webhook_definition() {
        // Deliberately stricter than config::is_local_host (which allows RFC1918
        // for the webhook feature) — an Ollama on another LAN machine still
        // genuinely leaves this one (documented risk, plan 06 §8).
        assert!(!is_local(&cfg(SummaryProviderKind::Ollama, "http://10.0.0.5:11434")));
    }

    #[test]
    fn an_unparseable_url_is_never_treated_as_local() {
        assert!(!is_local(&cfg(SummaryProviderKind::Ollama, "not a url")));
    }

    // --- chunking / mode selection (§3.5) ------------------------------------

    #[test]
    fn choose_mode_picks_single_under_the_threshold() {
        assert_eq!(choose_mode(0), SummaryMode::Single);
        assert_eq!(choose_mode(SINGLE_PASS_WORD_LIMIT), SummaryMode::Single);
    }

    #[test]
    fn choose_mode_picks_map_reduce_over_the_threshold() {
        assert_eq!(choose_mode(SINGLE_PASS_WORD_LIMIT + 1), SummaryMode::MapReduce);
    }

    #[test]
    fn chunk_segments_keeps_everything_in_one_chunk_when_under_target() {
        let segments = vec![seg(0.0, "una frase corta"), seg(1.0, "otra frase corta")];
        let chunks = chunk_segments(&segments, 1000);
        assert_eq!(chunks, vec![vec![0, 1]]);
    }

    #[test]
    fn chunk_segments_splits_at_the_word_threshold_without_cutting_a_segment() {
        // Three segments of 5 words each, threshold 8: chunk 1 closes as soon
        // as it reaches >= 8 words (after segment 1, at 10 words) rather than
        // splitting segment 1 itself.
        let segments = vec![
            seg(0.0, "one two three four five"),
            seg(5.0, "six seven eight nine ten"),
            seg(10.0, "eleven twelve thirteen fourteen fifteen"),
        ];
        let chunks = chunk_segments(&segments, 8);
        assert_eq!(chunks, vec![vec![0, 1], vec![2]]);
    }

    #[test]
    fn chunk_segments_never_splits_a_single_segment_across_two_chunks() {
        let segments = vec![seg(0.0, "one two three four five six seven eight nine ten")];
        let chunks = chunk_segments(&segments, 3);
        // One oversized segment still ends up whole, in its own chunk.
        assert_eq!(chunks, vec![vec![0]]);
    }

    // --- parse_model_output: the cascade with malformed output (§3.8) -------

    #[test]
    fn parse_model_output_accepts_clean_json() {
        let raw = r#"{"narrative":"hubo una reunión","key_points":["a","b"],"action_items":[{"text":"hacer x","owner":"me","due":null}]}"#;
        let parsed = parse_model_output(raw);
        assert!(!parsed.parse_fallback);
        assert_eq!(parsed.json.narrative, "hubo una reunión");
        assert_eq!(parsed.json.key_points, vec!["a", "b"]);
        assert_eq!(parsed.json.action_items[0].text, "hacer x");
        assert_eq!(parsed.json.action_items[0].owner.as_deref(), Some("me"));
    }

    #[test]
    fn parse_model_output_strips_a_json_code_fence() {
        let raw = "```json\n{\"narrative\":\"resumen\",\"key_points\":[],\"action_items\":[]}\n```";
        let parsed = parse_model_output(raw);
        assert!(!parsed.parse_fallback);
        assert_eq!(parsed.json.narrative, "resumen");
    }

    #[test]
    fn parse_model_output_strips_a_bare_code_fence() {
        let raw = "```\n{\"narrative\":\"resumen\",\"key_points\":[],\"action_items\":[]}\n```";
        let parsed = parse_model_output(raw);
        assert!(!parsed.parse_fallback);
        assert_eq!(parsed.json.narrative, "resumen");
    }

    #[test]
    fn parse_model_output_falls_back_to_markdown_headers() {
        let raw = "# Summary\nThe team discussed the roadmap.\n\n# Key Points\n- decided on Q3 launch\n- budget approved\n\n# Action Items\n- ship the beta\n1. write docs";
        let parsed = parse_model_output(raw);
        assert!(!parsed.parse_fallback);
        assert!(parsed.json.narrative.contains("roadmap"));
        assert_eq!(parsed.json.key_points, vec!["decided on Q3 launch", "budget approved"]);
        assert_eq!(parsed.json.action_items.len(), 2);
        assert_eq!(parsed.json.action_items[0].text, "ship the beta");
        assert_eq!(parsed.json.action_items[1].text, "write docs");
    }

    #[test]
    fn parse_model_output_falls_back_to_markdown_headers_in_spanish() {
        let raw = "# Resumen\nSe habló del roadmap.\n\n# Puntos clave\n- lanzamiento en Q3\n\n# Tareas\n- escribir la documentación";
        let parsed = parse_model_output(raw);
        assert!(!parsed.parse_fallback);
        assert!(parsed.json.narrative.contains("roadmap"));
        assert_eq!(parsed.json.key_points, vec!["lanzamiento en Q3"]);
        assert_eq!(parsed.json.action_items[0].text, "escribir la documentación");
    }

    #[test]
    fn parse_model_output_falls_back_to_raw_text_and_flags_it() {
        let raw = "esto no tiene ninguna estructura reconocible, es solo texto libre.";
        let parsed = parse_model_output(raw);
        assert!(parsed.parse_fallback);
        assert_eq!(parsed.json.narrative, raw);
        assert!(parsed.json.key_points.is_empty());
        assert!(parsed.json.action_items.is_empty());
    }

    #[test]
    fn parse_model_output_treats_an_empty_json_object_as_needing_fallback() {
        // `{}` is syntactically valid JSON but carries none of the expected keys;
        // it must not be silently accepted as "a successful empty summary".
        let parsed = parse_model_output("{}");
        assert!(parsed.parse_fallback);
        assert_eq!(parsed.json.narrative, "{}");
    }

    #[test]
    fn parse_model_output_skips_action_items_missing_text() {
        let raw = r#"{"narrative":"n","key_points":[],"action_items":[{"owner":"me"},{"text":"real item"}]}"#;
        let parsed = parse_model_output(raw);
        assert!(!parsed.parse_fallback);
        assert_eq!(parsed.json.action_items.len(), 1);
        assert_eq!(parsed.json.action_items[0].text, "real item");
    }

    // --- speaker labeling / line formatting (§3.6) ---------------------------

    #[test]
    fn speaker_labels_are_localized_and_absent_for_null() {
        assert_eq!(speaker_label(Some("me"), "es"), Some("yo"));
        assert_eq!(speaker_label(Some("them"), "es"), Some("interlocutor"));
        assert_eq!(speaker_label(Some("me"), "en"), Some("me"));
        assert_eq!(speaker_label(Some("them"), "en"), Some("them"));
        assert_eq!(speaker_label(None, "es"), None);
    }

    #[test]
    fn format_segment_line_omits_a_label_for_an_unattributed_segment() {
        let line = format_segment_line(&seg(65.0, "hola"), "es");
        assert_eq!(line, "[01:05] hola");
    }

    // --- NDJSON / SSE line parsing (streaming transport) ---------------------

    #[test]
    fn parse_ollama_ndjson_line_extracts_the_content_delta() {
        let line = r#"{"message":{"role":"assistant","content":"hola"},"done":false}"#;
        assert_eq!(parse_ollama_ndjson_line(line), Some("hola".to_string()));
    }

    #[test]
    fn parse_ollama_ndjson_line_returns_none_for_a_line_without_content() {
        let line = r#"{"done":true,"total_duration":123}"#;
        assert_eq!(parse_ollama_ndjson_line(line), None);
        assert!(ollama_line_is_done(line));
    }

    #[test]
    fn parse_sse_delta_extracts_content_from_an_openai_style_chunk() {
        let data = r#"{"choices":[{"delta":{"content":"hola"}}]}"#;
        assert_eq!(parse_sse_delta(data), Some("hola".to_string()));
    }

    #[test]
    fn parse_sse_delta_returns_none_when_delta_has_no_content() {
        let data = r#"{"choices":[{"delta":{}}]}"#;
        assert_eq!(parse_sse_delta(data), None);
    }

    // --- load_summarizable_doc: sidecar / legacy migration (§6) -------------

    #[test]
    fn a_sidecar_with_segments_is_used_as_is() {
        let dir = temp_dir("with-segments");
        let wav_path = dir.join("rec.wav");
        fs::write(
            dir.join("rec.json"),
            r#"{"version":1,"audio":"rec.wav","created_at":"","duration_ms":5000,"model":"small",
                "language":"es","channels":{"mic":true,"system":true},
                "segments":[{"index":0,"start":0.0,"end":1.0,"speaker":"me","text":"hola"}],
                "marks":[],"summary":null}"#,
        )
        .expect("seed");

        let doc = load_summarizable_doc(&wav_path).expect("doc");
        let segments = segments_from_doc(&doc);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "hola");
        assert_eq!(doc["language"], "es");
    }

    #[test]
    fn a_marks_only_sidecar_falls_through_to_the_txt_file() {
        // stop_recording's sidecar: segments:[] but real marks. Must not be
        // mistaken for "already has a transcript".
        let dir = temp_dir("marks-only");
        let wav_path = dir.join("rec.wav");
        fs::write(
            dir.join("rec.json"),
            r#"{"version":1,"audio":"rec.wav","created_at":"","duration_ms":9000,"model":"",
                "language":"","channels":{"mic":true,"system":true},"segments":[],
                "marks":[{"at_ms":4200,"label":null}],"summary":null}"#,
        )
        .expect("seed sidecar");
        fs::write(dir.join("rec.txt"), "contenido transcrito").expect("seed txt");

        let doc = load_summarizable_doc(&wav_path).expect("doc");
        let segments = segments_from_doc(&doc);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "contenido transcrito");
        // The marks from the original sidecar are preserved, not dropped.
        assert_eq!(marks_from_doc(&doc).len(), 1);
    }

    #[test]
    fn a_legacy_recording_with_only_a_txt_file_builds_a_minimal_sidecar() {
        let dir = temp_dir("legacy-txt-only");
        let wav_path = dir.join("legacy.wav");
        fs::write(dir.join("legacy.txt"), "hola\nmundo").expect("seed txt");

        let doc = load_summarizable_doc(&wav_path).expect("doc");
        let segments = segments_from_doc(&doc);
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "hola\nmundo");
        assert_eq!(doc["version"], 1);
    }

    #[test]
    fn nothing_transcribed_at_all_is_a_clear_error() {
        let dir = temp_dir("nothing");
        let wav_path = dir.join("rec.wav");

        let err = load_summarizable_doc(&wav_path).expect_err("must fail");
        assert_eq!(err, "No transcript available to summarize");
    }
}
