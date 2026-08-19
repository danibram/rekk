use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter};
use whisper_rs::{FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters};

use crate::config;
use crate::paths::RecordingPaths;

#[derive(Serialize, Clone, Copy)]
pub struct ModelPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub file: &'static str,
    pub bytes: u64,
    pub multilingual: bool,
}

pub const MODELS: &[ModelPreset] = &[
    ModelPreset {
        id: "tiny",
        label: "Tiny",
        file: "ggml-tiny.bin",
        bytes: 77_700_000,
        multilingual: true,
    },
    ModelPreset {
        id: "base",
        label: "Base",
        file: "ggml-base.bin",
        bytes: 147_900_000,
        multilingual: true,
    },
    ModelPreset {
        id: "small",
        label: "Small",
        file: "ggml-small.bin",
        bytes: 487_600_000,
        multilingual: true,
    },
    // The turbo pair sits in size order rather than next to `large-v3`: the list
    // is read as "how much disk does this cost", and the sizes are the exact
    // `Content-Length` Hugging Face reports for each file, so the
    // `downloaded`-detection margin in `statuses_in` compares against the truth.
    ModelPreset {
        id: "large-v3-turbo-q5_0",
        label: "Large v3 Turbo q5",
        file: "ggml-large-v3-turbo-q5_0.bin",
        bytes: 574_041_195,
        multilingual: true,
    },
    ModelPreset {
        id: "medium",
        label: "Medium",
        file: "ggml-medium.bin",
        bytes: 1_530_000_000,
        multilingual: true,
    },
    ModelPreset {
        id: "large-v3-turbo",
        label: "Large v3 Turbo",
        file: "ggml-large-v3-turbo.bin",
        bytes: 1_624_555_275,
        multilingual: true,
    },
    ModelPreset {
        id: "large-v3",
        label: "Large v3",
        file: "ggml-large-v3.bin",
        bytes: 3_100_000_000,
        multilingual: true,
    },
];

#[derive(Serialize, Clone)]
pub struct ModelStatus {
    pub id: String,
    pub label: String,
    pub file: String,
    /// Expected size. Always 0 for an imported model: nothing published that
    /// file, so there is no size to expect or to draw a download bar against.
    pub bytes: u64,
    pub downloaded: bool,
    pub local_bytes: u64,
    /// A `.bin` the user brought in themselves rather than one of `MODELS`.
    pub imported: bool,
}

#[derive(Serialize, Clone)]
pub struct DownloadProgress {
    pub model: String,
    pub downloaded: u64,
    pub total: u64,
}

/// Which source a segment came from. `None` means the audio could not tell us:
/// a legacy mono recording, or a mixed-channel pass.
///
/// Owned rather than `&'static str` so the sidecar can deserialize back into it.
pub type Speaker = Option<String>;

pub const SPEAKER_ME: &str = "me";
pub const SPEAKER_THEM: &str = "them";

/// Which channel of the recording a pass read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChannelSel {
    /// Every channel averaged together — the only option for legacy mono files.
    Mixed,
    /// The microphone.
    Left,
    /// The system audio.
    Right,
}

impl ChannelSel {
    /// Label carried by `transcript-started` / `transcript-done` so the UI can say
    /// which pass is running.
    fn pass(self) -> &'static str {
        match self {
            ChannelSel::Mixed => "mixed",
            ChannelSel::Left => "left",
            ChannelSel::Right => "right",
        }
    }

    fn speaker(self) -> Speaker {
        match self {
            ChannelSel::Mixed => None,
            ChannelSel::Left => Some(SPEAKER_ME.to_string()),
            ChannelSel::Right => Some(SPEAKER_THEM.to_string()),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct TranscriptSegment {
    pub path: String,
    /// Position in the final merged list. Only meaningful once both passes are done;
    /// while streaming it is the position within the pass that emitted it.
    pub index: usize,
    pub start: f64,
    pub end: f64,
    pub text: String,
    #[serde(default)]
    pub speaker: Speaker,
}

#[derive(Serialize, Clone)]
pub struct TranscriptDone {
    pub path: String,
    pub language: String,
    pub segment_count: usize,
    pub pass: &'static str,
    /// True only on the event emitted after every pass has been merged, so the UI
    /// knows when to stop showing progress.
    pub is_final: bool,
}

#[derive(Serialize, Clone)]
pub struct TranscriptResult {
    pub text_path: String,
    pub text: String,
    pub language: String,
    pub segment_count: usize,
    pub segments: Vec<TranscriptSegment>,
    /// Path of the JSON sidecar, when one was written.
    pub doc_path: Option<String>,
}

#[derive(Serialize, Clone)]
pub struct TranscriptProgress {
    pub path: String,
    pub percent: i32,
}

#[derive(Serialize, Clone)]
pub struct TranscriptStarted {
    pub path: String,
    pub model: String,
    pub language: String,
    pub audio_seconds: f64,
    pub pass: &'static str,
    /// How many passes this transcription will run, so the UI can show "1/2".
    pub pass_total: usize,
    pub pass_index: usize,
}

/// Which sources actually carried signal, so consumers can tell "they said nothing"
/// from "system audio was never captured".
#[derive(Serialize, Deserialize, Clone, Copy)]
pub struct ChannelsFlags {
    pub mic: bool,
    pub system: bool,
}

/// Metadata about the original file, present only when `source == Some("imported")`
/// (plan 08 §3.4). Owned by this module (the sidecar's schema owner) even
/// though `import.rs` is the one that discovers these values, mirroring how
/// `lib.rs::MinimalSidecar` writes into this same schema without this module
/// knowing about bookmarks.
#[derive(Serialize, Deserialize, Clone)]
pub struct ImportInfo {
    pub original_name: String,
    /// Informative only — the path can move or the source file can be
    /// deleted after import without affecting anything Rekk does with its
    /// own copy.
    pub original_path: String,
    pub original_format: String,
    pub imported_at: String,
}

/// How the transcription was decoded (plan 15 §3.7).
///
/// Exists for one question: looking at an old, noisy transcript and knowing
/// whether it is worth a REDO or whether it already ran with VAD and the problem
/// is elsewhere.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct DecodeInfo {
    pub vad: bool,
    pub prompt: bool,
}

/// The `.json` sidecar written next to the `.wav`. Owned by this module; other
/// features attach to `marks` and `summary`, which are round-tripped untouched.
#[derive(Serialize, Deserialize, Clone)]
pub struct TranscriptDoc {
    pub version: u32,
    pub audio: String,
    pub created_at: String,
    pub duration_ms: u64,
    pub model: String,
    pub language: String,
    pub channels: ChannelsFlags,
    pub segments: Vec<TranscriptSegment>,
    /// Owned by the bookmarks feature; preserved across re-transcription.
    #[serde(default)]
    pub marks: Vec<serde_json::Value>,
    /// Owned by the summarization feature; preserved across re-transcription.
    #[serde(default)]
    pub summary: Option<serde_json::Value>,
    /// `Some("imported")` for a file brought in via `import_recording`;
    /// `None` covers both "recorded by this app" and every sidecar written
    /// before plan 08 — both read the same as "not an import" (plan 08 §3.4).
    #[serde(default)]
    pub source: Option<String>,
    /// `None` unless `source == Some("imported")`.
    #[serde(default)]
    pub import: Option<ImportInfo>,
    /// `None` for every sidecar written before plan 15, and for one written by a
    /// build with neither VAD nor prompt in play. Skipped when absent so those
    /// sidecars keep round-tripping byte-identical.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode: Option<DecodeInfo>,
}

pub const DOC_VERSION: u32 = 1;

/// Error text used when the user stopped the run, so the frontend can tell a
/// deliberate stop from a real failure and not shout about it.
pub const CANCELLED: &str = "Transcription cancelled";
pub const SOURCE_IMPORTED: &str = "imported";

/// Writes the very first sidecar for a freshly imported file — there is
/// never a preceding sidecar to merge with, since `import_recording` always
/// decodes into a brand-new filename in `recording_dir()` (unlike
/// `transcribe()`'s read-merge-write, which has to preserve marks/summary
/// from either a prior transcription or `lib.rs::write_minimal_sidecar`).
pub fn write_import_sidecar(
    wav_path: &PathBuf,
    duration_ms: u64,
    info: ImportInfo,
) -> Result<(), String> {
    let doc = TranscriptDoc {
        version: DOC_VERSION,
        audio: wav_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        created_at: chrono::Local::now().to_rfc3339(),
        duration_ms,
        model: String::new(),
        language: String::new(),
        // Never true for an import: this is the explicit signal plan 01's
        // speaker-attribution logic would need to check if it ever stopped
        // relying solely on the WAV's own channel count
        // (`audio_channels`/`transcribe`'s `stereo` check above) — belt and
        // suspenders, since the real guarantee is that `import::decode_to_wav`
        // never writes more than one channel in the first place.
        channels: ChannelsFlags { mic: false, system: false },
        segments: Vec::new(),
        marks: Vec::new(),
        summary: None,
        source: Some(SOURCE_IMPORTED.to_string()),
        import: Some(info),
        // Nothing has been decoded yet: this sidecar exists so the import shows up
        // in the list before anyone transcribes it.
        decode: None,
    };
    write_doc(&RecordingPaths::for_audio(wav_path), &doc)
}

/// Generic over the context only so `evict_matching` can be exercised against a
/// stand-in: building a real `WhisperContext` means loading hundreds of MB from
/// disk, which no test can do, and the eviction decision is exactly the part
/// that must not be wrong (plan 10 §3.1).
struct CachedModel<C = WhisperContext> {
    id: String,
    ctx: C,
}

static CACHED_MODEL: Lazy<Mutex<Option<CachedModel>>> = Lazy::new(|| Mutex::new(None));
/// Set by `cancel_transcribe`, read by whisper's abort callback on every
/// inference step. Cleared when a transcription starts, so a cancel that lands
/// after one has already finished cannot kill the next one.
static TRANSCRIBE_CANCEL: AtomicBool = AtomicBool::new(false);
pub static TRANSCRIBE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

static DOWNLOAD_CANCEL: AtomicBool = AtomicBool::new(false);
static DOWNLOAD_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
/// Which model the in-flight download is for. `DOWNLOAD_IN_FLIGHT` alone only
/// answers "is something downloading"; deleting has to know *what*, so it can
/// refuse the one case that would orphan a `.part` (plan 10 §3.1).
static DOWNLOADING_MODEL: Lazy<Mutex<Option<String>>> = Lazy::new(|| Mutex::new(None));
static LAST_PROGRESS_EMIT: AtomicU64 = AtomicU64::new(0);

pub fn models_dir() -> Result<PathBuf, String> {
    let base = dirs::data_dir()
        .ok_or_else(|| "Could not resolve data directory".to_string())?;
    let dir = base.join("io.dbr.rekk").join("models");
    fs::create_dir_all(&dir).map_err(|err| format!("Could not create models dir: {err}"))?;
    Ok(dir)
}

// --- Silero VAD (plan 15) ----------------------------------------------------

/// Deliberately **not** a `ModelPreset`: the model list is read as "how much disk
/// does this cost me and how good is it", and is rendered as selectable rows. A
/// file that cannot be chosen as a transcription model does not belong there —
/// and `fallback_model` would happily point the app at it when the active model
/// is deleted (plan 15 §3.1).
const VAD_MODEL_FILE: &str = "ggml-silero-v5.1.2.bin";

/// A different Hugging Face repo from the Whisper weights: `ggerganov/whisper.cpp`
/// returns 404 for this file. Which is why `download_file` below takes a full URL
/// rather than a file name appended to one base.
const VAD_MODEL_URL: &str =
    "https://huggingface.co/ggml-org/whisper-vad/resolve/main/ggml-silero-v5.1.2.bin";

/// Real `Content-Length`, same criterion as the presets above.
const VAD_MODEL_BYTES: u64 = 885_098;

/// Progress id carried by `model-download-progress` while fetching the VAD model,
/// so the existing progress bar can label it without a second event type.
pub const VAD_PROGRESS_ID: &str = "vad";

/// Shares `models_dir()` with the Whisper weights: it is a model file, and that is
/// where a user opening the folder expects to find it. A separate tree for 865 KB
/// would be one more path to document in `00-CONTEXT.md`.
pub fn vad_model_path() -> Result<PathBuf, String> {
    Ok(models_dir()?.join(VAD_MODEL_FILE))
}

/// The VAD model's path, fetching it once if it is not on disk yet.
///
/// Returns `None` — never an error — when it cannot be had: the user asked to
/// transcribe, and VAD is an improvement to *how*. Failing the whole
/// transcription over an 865 KB file would trade a degradation for a regression
/// (plan 15 §3.2). The caller reports the reason once and carries on.
fn ensure_vad_model(app: &AppHandle) -> Option<PathBuf> {
    let path = vad_model_path().ok()?;
    if path.exists() {
        return Some(path);
    }
    // A model download already holds the progress channel and the in-flight flag.
    // Rather than queue behind it, this run simply goes without VAD.
    if DOWNLOAD_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        eprintln!("rekk: skipping VAD model download, another download is in progress");
        return None;
    }
    DOWNLOAD_CANCEL.store(false, Ordering::Relaxed);
    set_downloading(Some(VAD_PROGRESS_ID.to_string()));

    let result = download_file(app, VAD_MODEL_URL, &path, VAD_MODEL_BYTES, VAD_PROGRESS_ID);

    set_downloading(None);
    DOWNLOAD_IN_FLIGHT.store(false, Ordering::Relaxed);

    match result {
        Ok(()) => Some(path),
        Err(err) => {
            eprintln!("rekk: VAD model unavailable, transcribing without it: {err}");
            None
        }
    }
}

/// Namespace for the ids of models the user brought in themselves. Preset ids
/// are plain words with no `:`, so the two can never collide however the
/// imported file happens to be named (plan 10 §3.3).
pub const IMPORTED_ID_PREFIX: &str = "custom:";

const BIN_SUFFIX: &str = ".bin";

/// A `.bin` sitting in the models dir that no preset claims.
struct ImportedModel {
    id: String,
    file: String,
    path: PathBuf,
    bytes: u64,
}

fn imported_id(file_name: &str) -> String {
    format!(
        "{IMPORTED_ID_PREFIX}{}",
        file_name.strip_suffix(BIN_SUFFIX).unwrap_or(file_name)
    )
}

/// Every `.bin` in `dir` that is not one of the presets' own files.
///
/// Sorted by file name because `read_dir` promises no order at all, and a model
/// list that reshuffles itself between two refreshes would be unusable. A
/// download in progress writes `<file>.bin.part`, which fails the `.bin` suffix
/// test and so never shows up as a model.
fn scan_imported(dir: &Path) -> Vec<ImportedModel> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<ImportedModel> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let file = path.file_name()?.to_str()?.to_string();
            // The VAD model lives in this same directory and is a `.bin` no preset
            // claims, so without this it would be listed as a model the user
            // imported — and could be selected for transcription (plan 15 §3.1).
            if !file.ends_with(BIN_SUFFIX)
                || file == VAD_MODEL_FILE
                || MODELS.iter().any(|m| m.file == file)
            {
                return None;
            }
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            Some(ImportedModel {
                id: imported_id(&file),
                file,
                path,
                bytes: meta.len(),
            })
        })
        .collect();
    found.sort_by(|a, b| a.file.cmp(&b.file));
    found
}

pub fn model_path(model_id: &str) -> Result<PathBuf, String> {
    if let Some(preset) = MODELS.iter().find(|m| m.id == model_id) {
        return Ok(models_dir()?.join(preset.file));
    }
    if model_id.starts_with(IMPORTED_ID_PREFIX) {
        // Resolved by scanning the directory instead of joining the id onto it:
        // a model id arrives from the frontend, and `custom:../../something`
        // must not be able to name — or, via `delete_model`, remove — a file
        // outside the models dir.
        let dir = models_dir()?;
        return scan_imported(&dir)
            .into_iter()
            .find(|m| m.id == model_id)
            .map(|m| m.path)
            .ok_or_else(|| format!("Unknown model: {model_id}"));
    }
    Err(format!("Unknown model: {model_id}"))
}

/// Split from `model_statuses` so the preset/imported merge can be tested
/// against a temp directory instead of the user's real models dir.
fn statuses_in(dir: &Path) -> Vec<ModelStatus> {
    let presets = MODELS.iter().map(|preset| {
        let path = dir.join(preset.file);
        let (downloaded, local_bytes) = match fs::metadata(&path) {
            Ok(meta) => (meta.len() >= preset.bytes - preset.bytes / 5, meta.len()),
            Err(_) => (false, 0),
        };
        ModelStatus {
            id: preset.id.to_string(),
            label: preset.label.to_string(),
            file: preset.file.to_string(),
            bytes: preset.bytes,
            downloaded,
            local_bytes,
            imported: false,
        }
    });

    let imported = scan_imported(dir).into_iter().map(|m| {
        let label = m
            .file
            .strip_suffix(BIN_SUFFIX)
            .unwrap_or(&m.file)
            .to_string();
        ModelStatus {
            id: m.id,
            label,
            file: m.file,
            bytes: 0,
            // It is on disk by definition — there is nothing to download it from.
            downloaded: true,
            local_bytes: m.bytes,
            imported: true,
        }
    });

    presets.chain(imported).collect()
}

pub fn model_statuses() -> Result<Vec<ModelStatus>, String> {
    Ok(statuses_in(&models_dir()?))
}

/// Which model the app should point at once `statuses` no longer contains the
/// one it was using. First still-downloaded entry in list order, i.e. the
/// smallest preset available: a fallback should be the one most certain to run,
/// not a guess at the user's taste. Empty when nothing is left — the UI then
/// asks for a model instead of failing at the next transcription.
pub fn fallback_model(statuses: &[ModelStatus]) -> String {
    statuses
        .iter()
        .find(|s| s.downloaded)
        .map(|s| s.id.clone())
        .unwrap_or_default()
}

/// Asks the running transcription to stop. Takes effect at whisper's next
/// abort check, typically within a fraction of a second.
pub fn cancel_transcribe() {
    if TRANSCRIBE_IN_FLIGHT.load(Ordering::Relaxed) {
        TRANSCRIBE_CANCEL.store(true, Ordering::Relaxed);
    }
}

fn transcribe_cancelled() -> bool {
    TRANSCRIBE_CANCEL.load(Ordering::Relaxed)
}

pub fn cancel_download() {
    DOWNLOAD_CANCEL.store(true, Ordering::Relaxed);
}

fn set_downloading(model_id: Option<String>) {
    if let Ok(mut guard) = DOWNLOADING_MODEL.lock() {
        *guard = model_id;
    }
}

fn downloading_model() -> Option<String> {
    DOWNLOADING_MODEL.lock().ok().and_then(|g| g.clone())
}

pub fn download_model(app: &AppHandle, model_id: &str) -> Result<(), String> {
    if DOWNLOAD_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        return Err("A download is already in progress".to_string());
    }
    DOWNLOAD_CANCEL.store(false, Ordering::Relaxed);
    set_downloading(Some(model_id.to_string()));

    let result = download_model_inner(app, model_id);

    set_downloading(None);
    DOWNLOAD_IN_FLIGHT.store(false, Ordering::Relaxed);
    result
}

/// Clears `slot` when it holds `model_id`, reporting whether it did.
fn evict_matching<C>(slot: &mut Option<CachedModel<C>>, model_id: &str) -> bool {
    if slot.as_ref().is_some_and(|cached| cached.id == model_id) {
        *slot = None;
        return true;
    }
    false
}

/// Drops the in-memory `WhisperContext` when it was built from `model_id`.
fn evict_cached_model(model_id: &str) -> Result<bool, String> {
    let mut guard = CACHED_MODEL
        .lock()
        .map_err(|_| "Model cache is locked".to_string())?;
    Ok(evict_matching(&mut guard, model_id))
}

/// Removes a downloaded (or imported) model from disk.
///
/// The order matters: the cached context is dropped *before* the file, because
/// deleting the file alone leaves a live `WhisperContext` the app would happily
/// keep transcribing with while the UI shows the model as gone (plan 10 §3.1).
/// Evicting first also means a failed `remove_file` only costs a reload, never
/// a stale context.
pub fn delete_model(model_id: &str) -> Result<(), String> {
    if downloading_model().as_deref() == Some(model_id) {
        return Err(format!(
            "{model_id} is downloading right now — cancel the download before deleting it"
        ));
    }
    let path = model_path(model_id)?;
    if !path.exists() {
        return Err(format!("Model {model_id} is not on disk"));
    }
    evict_cached_model(model_id)?;
    fs::remove_file(&path).map_err(|err| format!("Could not delete model: {err}"))?;
    Ok(())
}

/// GGML files start with `0x67676d6c`, stored little-endian — the bytes `lmgg`
/// on disk (checked against a real `ggml-small.bin`, not assumed). Quantized and
/// fine-tuned models share the same magic, which is what makes it usable as the
/// single gate here. Without it any `.bin` would be listed as a model and only
/// blow up later, at load time, far from the action that caused it.
const GGML_MAGIC: [u8; 4] = *b"lmgg";

fn validate_ggml(path: &Path) -> Result<(), String> {
    let is_bin = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("bin"));
    if !is_bin {
        return Err("A whisper model must be a .bin file".to_string());
    }
    let mut file = File::open(path).map_err(|err| format!("Could not read file: {err}"))?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|_| "This file is too small to be a whisper model".to_string())?;
    if magic != GGML_MAGIC {
        return Err("This is not a GGML whisper model".to_string());
    }
    Ok(())
}

/// Copies a user-supplied `.bin` into the models dir, after checking it is
/// actually a GGML model. Copied through a `.part` and renamed, so an
/// interrupted copy is never picked up by `scan_imported` as a usable model —
/// same reasoning as the download path above.
pub fn import_model(source: &Path) -> Result<ModelStatus, String> {
    validate_ggml(source)?;

    let file = source
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Could not read the file name".to_string())?
        .to_string();

    if MODELS.iter().any(|m| m.file == file) {
        return Err(format!(
            "{file} is the file name of a built-in preset — rename it before importing, or download the preset instead"
        ));
    }

    let dir = models_dir()?;
    let dest = dir.join(&file);
    if dest.exists() {
        return Err(format!("{file} is already in the models folder"));
    }

    let tmp = dir.join(format!("{file}.part"));
    fs::copy(source, &tmp).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        format!("Could not copy the model: {err}")
    })?;
    fs::rename(&tmp, &dest).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        format!("Could not finalize the model: {err}")
    })?;

    let bytes = fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
    let label = file.strip_suffix(BIN_SUFFIX).unwrap_or(&file).to_string();
    Ok(ModelStatus {
        id: imported_id(&file),
        label,
        file,
        bytes: 0,
        downloaded: true,
        local_bytes: bytes,
        imported: true,
    })
}

fn download_model_inner(app: &AppHandle, model_id: &str) -> Result<(), String> {
    let preset = MODELS
        .iter()
        .find(|m| m.id == model_id)
        .copied()
        .ok_or_else(|| format!("Unknown model: {model_id}"))?;
    let final_path = models_dir()?.join(preset.file);
    let url = format!(
        "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/{}",
        preset.file
    );
    download_file(app, &url, &final_path, preset.bytes, model_id)
}

/// Fetches `url` into `dest`, reporting progress under `progress_id`.
///
/// Split out of `download_model_inner` (plan 15 §3.2) because the VAD model lives
/// in a different Hugging Face repo, so there is no single base URL to append a
/// file name to. Writes to `<dest>.part` and renames only on success, which is
/// what keeps a half-download from ever being mistaken for a model — the `.part`
/// suffix fails `scan_imported`'s `.bin` test.
fn download_file(
    app: &AppHandle,
    url: &str,
    dest: &Path,
    expected_bytes: u64,
    progress_id: &str,
) -> Result<(), String> {
    let final_path = dest.to_path_buf();
    let tmp_path = {
        let name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "Download destination has no file name".to_string())?;
        dest.with_file_name(format!("{name}.part"))
    };

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(20))
        .timeout_read(Duration::from_secs(120))
        .build();
    let response = agent
        .get(url)
        .call()
        .map_err(|err| format!("Download request failed: {err}"))?;
    let total: u64 = response
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(expected_bytes);

    let mut reader = response.into_reader();
    let mut file = File::create(&tmp_path)
        .map_err(|err| format!("Could not create temp file: {err}"))?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut downloaded: u64 = 0;

    loop {
        if DOWNLOAD_CANCEL.load(Ordering::Relaxed) {
            drop(file);
            let _ = fs::remove_file(&tmp_path);
            return Err("Download cancelled".to_string());
        }
        let n = reader
            .read(&mut buf)
            .map_err(|err| format!("Download read error: {err}"))?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])
            .map_err(|err| format!("Download write error: {err}"))?;
        downloaded += n as u64;

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let last = LAST_PROGRESS_EMIT.load(Ordering::Relaxed);
        if now_ms.saturating_sub(last) >= 120 || downloaded == total {
            LAST_PROGRESS_EMIT.store(now_ms, Ordering::Relaxed);
            let _ = app.emit(
                "model-download-progress",
                DownloadProgress {
                    model: progress_id.to_string(),
                    downloaded,
                    total,
                },
            );
        }
    }

    file.flush().ok();
    drop(file);
    fs::rename(&tmp_path, &final_path)
        .map_err(|err| format!("Could not finalize model: {err}"))?;

    Ok(())
}

pub fn load_model(model_id: &str) -> Result<(), String> {
    let path = model_path(model_id)?;
    if !path.exists() {
        return Err(format!("Model {model_id} is not downloaded yet"));
    }
    let mut guard = CACHED_MODEL
        .lock()
        .map_err(|_| "Model cache is locked".to_string())?;
    if let Some(cached) = guard.as_ref() {
        if cached.id == model_id {
            return Ok(());
        }
    }
    let ctx = WhisperContext::new_with_params(
        path.to_string_lossy().as_ref(),
        WhisperContextParameters::default(),
    )
    .map_err(|err| format!("Could not load model {model_id}: {err}"))?;
    *guard = Some(CachedModel {
        id: model_id.to_string(),
        ctx,
    });
    Ok(())
}

// --- Decode settings (plan 15) -----------------------------------------------

/// Everything the decoder needs beyond model and language, resolved **once** per
/// transcription rather than per pass: `ensure_vad_model` can hit the network, and
/// a two-pass stereo transcription must not try twice.
struct DecodeSettings {
    /// `Some` only when the model is actually on disk. `enable_vad` panics if the
    /// path was not set first (`whisper_params.rs:823`), so "wanted" is not enough.
    vad_model: Option<PathBuf>,
    prompt: Option<String>,
}

impl DecodeSettings {
    fn info(&self) -> DecodeInfo {
        DecodeInfo {
            vad: self.vad_model.is_some(),
            prompt: self.prompt.is_some(),
        }
    }
}

/// VAD tuning. Deviates from whisper.cpp's defaults because those target clips,
/// not two-hour meetings — see plan 15 §3.4 for the reasoning behind each number.
/// Constants rather than config: four numbers that mean nothing without that table,
/// and a 472 px Setup screen with nowhere to put them.
fn vad_params() -> whisper_rs::WhisperVadParams {
    let mut params = whisper_rs::WhisperVadParams::default();
    // 300 ms, not 100: at 100 a sentence is cut at every breath and the decoder
    // loses the context that produces punctuation.
    params.set_min_silence_duration(300);
    // 200 ms, not 30: 30 ms clips the leading consonant.
    params.set_speech_pad(200);
    // Whisper only attends to a 30 s window, so an unbounded span is a span it
    // cannot use.
    params.set_max_speech_duration(20.0);
    params
}

/// Registro ortográfico by language (plan 15 §3.5).
///
/// A prompt in the wrong language drags the decoder towards that language, so
/// there is deliberately no entry for `auto`: with detection on, the price is
/// going without this.
fn register_prompt(language: &str) -> Option<&'static str> {
    match language {
        "es" => Some("Transcripción de una reunión de trabajo. Puntuación y mayúsculas correctas."),
        "en" => Some("Transcript of a work meeting. Correct punctuation and capitalisation."),
        _ => None,
    }
}

/// Assembles the initial prompt: the register sentence plus the user's glossary.
///
/// The glossary is the half that actually moves the needle — proper nouns and
/// acronyms — and it is kept even when the language is unknown, because a list of
/// names biases spelling without asserting a language.
fn build_prompt(language: &str, terms: &str) -> Option<String> {
    let terms = terms.trim();
    let register = register_prompt(language);
    match (register, terms.is_empty()) {
        (None, true) => None,
        (None, false) => Some(terms.to_string()),
        (Some(register), true) => Some(register.to_string()),
        (Some(register), false) => Some(format!("{register} {terms}")),
    }
}

/// Whether a segment is the model echoing the prompt back as if it were speech.
///
/// A documented failure mode of `initial_prompt`. Applied to the **first segment
/// of a pass only**: run against every segment it would be a filter capable of
/// swallowing real speech that happens to share vocabulary with the glossary.
fn is_prompt_echo(text: &str, prompt: &str) -> bool {
    let words = |s: &str| -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(|w| w.to_lowercase())
            .collect()
    };
    let prompt_words = words(prompt);
    let text_words = words(text);
    if text_words.is_empty() || prompt_words.is_empty() {
        return false;
    }
    let shared = text_words
        .iter()
        .filter(|w| prompt_words.contains(w))
        .count();
    // Share of the *segment* that came from the prompt, not the other way round:
    // a glossary of 30 terms would never be mostly covered by one short line.
    shared as f64 / text_words.len() as f64 >= 0.8
}

struct PassOutput {
    segments: Vec<TranscriptSegment>,
    detected_lang: String,
    audio_seconds: f64,
    /// Whether the channel carried any signal at all, used to fill `ChannelsFlags`.
    had_signal: bool,
}

/// One decode of one channel. Emits the streaming events for that pass.
fn transcribe_pass(
    app: &AppHandle,
    path: &PathBuf,
    model_id: &str,
    language: &str,
    sel: ChannelSel,
    pass_index: usize,
    pass_total: usize,
    decode: &DecodeSettings,
) -> Result<PassOutput, String> {
    load_model(model_id)?;
    let samples = read_audio_as_channel_16k_f32(path, sel)?;
    let audio_seconds = samples.len() as f64 / 16_000.0;
    // A channel that never rose above the noise floor was not captured at all
    // (no screen-recording permission, or the source was muted the whole time).
    let had_signal = samples.iter().any(|s| s.abs() > 0.0005);

    let path_str = path.to_string_lossy().to_string();

    // emit "started" so the UI can show a visible spinner immediately,
    // before we wait on the (potentially slow) model load + inference.
    let _ = app.emit(
        "transcript-started",
        &TranscriptStarted {
            path: path_str.clone(),
            model: model_id.to_string(),
            language: language.to_string(),
            audio_seconds,
            pass: sel.pass(),
            pass_total,
            pass_index,
        },
    );

    let guard = CACHED_MODEL
        .lock()
        .map_err(|_| "Model cache is locked".to_string())?;
    let cached = guard
        .as_ref()
        .ok_or_else(|| "Model not loaded".to_string())?;

    let mut state = cached
        .ctx
        .create_state()
        .map_err(|err| format!("Could not create whisper state: {err}"))?;

    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    let lang_arg: Option<&str> = if language == "auto" || language.is_empty() {
        None
    } else {
        Some(language)
    };
    params.set_language(lang_arg);
    params.set_translate(false);
    params.set_print_special(false);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_timestamps(false);

    // Plan 15 §3.3 — this order is mandatory, not stylistic. `enable_vad` panics
    // when the model path has not been set yet, and a panic in here unwinds with
    // `CACHED_MODEL` held, leaving the app unable to transcribe until restart.
    // `set_vad_model_path(None)` also clears the flag, so "no VAD" is "call nothing".
    let vad_path_str = decode
        .vad_model
        .as_ref()
        .map(|p| p.to_string_lossy().to_string());
    if let Some(vad_path) = vad_path_str.as_deref() {
        params.set_vad_model_path(Some(vad_path));
        params.set_vad_params(vad_params());
        params.enable_vad(true);
    }

    if let Some(prompt) = decode.prompt.as_deref() {
        params.set_initial_prompt(prompt);
    }

    // Shared state captured by the callbacks (must be 'static + Send + Sync).
    // Timestamps are kept, not just the text: they are what the sidecar, the
    // subtitle exports and the speaker merge are all built from.
    let segments_buf: Arc<Mutex<Vec<TranscriptSegment>>> = Arc::new(Mutex::new(Vec::new()));
    let segment_index = Arc::new(AtomicUsize::new(0));

    {
        let app_for_seg = app.clone();
        let path_for_seg = path_str.clone();
        let segments_for_cb = segments_buf.clone();
        let index_for_cb = segment_index.clone();
        let speaker_for_cb = sel.speaker();
        let prompt_for_cb = decode.prompt.clone();
        params.set_segment_callback_safe(move |seg: whisper_rs::SegmentCallbackData| {
            let text = seg.text.trim().to_string();
            if text.is_empty() {
                return;
            }
            // Prompt echo (plan 15 §3.5), dropped before it is ever emitted so the
            // UI never flashes it. Gated on "nothing accepted yet" rather than on a
            // segment number, which is also what keeps the index contiguous when it
            // does fire.
            if let Some(prompt) = prompt_for_cb.as_deref() {
                if index_for_cb.load(Ordering::Relaxed) == 0 && is_prompt_echo(&text, prompt) {
                    return;
                }
            }
            let idx = index_for_cb.fetch_add(1, Ordering::Relaxed);
            let event = TranscriptSegment {
                path: path_for_seg.clone(),
                index: idx,
                start: seg.start_timestamp as f64 / 100.0,
                end: seg.end_timestamp as f64 / 100.0,
                text,
                speaker: speaker_for_cb.clone(),
            };
            let _ = app_for_seg.emit("transcript-segment", &event);
            if let Ok(mut b) = segments_for_cb.lock() {
                b.push(event);
            }
        });

        // Checked by whisper between inference steps; returning true unwinds
        // `full()` early instead of leaving the user to wait out a long file.
        params.set_abort_callback_safe(|| transcribe_cancelled());

        let app_for_prog = app.clone();
        let path_for_prog = path_str.clone();
        let last_emit = Arc::new(AtomicU64::new(0));
        let last_pct = Arc::new(AtomicU64::new(u64::MAX));
        params.set_progress_callback_safe(move |pct: i32| {
            // throttle: emit at most every 80 ms and only when % actually changes
            let pct_u = pct.max(0).min(100) as u64;
            if last_pct.load(Ordering::Relaxed) == pct_u {
                return;
            }
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            if now.saturating_sub(last_emit.load(Ordering::Relaxed)) < 80 && pct_u != 100 {
                return;
            }
            last_emit.store(now, Ordering::Relaxed);
            last_pct.store(pct_u, Ordering::Relaxed);
            let _ = app_for_prog.emit(
                "transcript-progress",
                TranscriptProgress {
                    path: path_for_prog.clone(),
                    percent: pct,
                },
            );
        });
    }

    state
        .full(params, &samples)
        .map_err(|err| format!("Whisper inference failed: {err}"))?;

    let detected_lang = whisper_rs::get_lang_str(state.full_lang_id_from_state())
        .unwrap_or("")
        .to_string();

    let segments = segments_buf.lock().map(|b| b.clone()).unwrap_or_default();

    // Per-pass "done" so the UI can advance its pass counter. Only the orchestrator
    // emits the final one.
    let _ = app.emit(
        "transcript-done",
        &TranscriptDone {
            path: path_str.clone(),
            language: detected_lang.clone(),
            segment_count: segments.len(),
            pass: sel.pass(),
            is_final: false,
        },
    );

    Ok(PassOutput {
        segments,
        detected_lang,
        audio_seconds,
        had_signal,
    })
}

/// Orders segments from every pass into one timeline.
///
/// Overlaps are left as they are: when both sides talk at once the result is two
/// consecutive segments with different speakers, which is what actually happened.
/// Trimming one to fit would throw away transcribed speech.
fn merge_passes(passes: Vec<Vec<TranscriptSegment>>) -> Vec<TranscriptSegment> {
    let mut merged: Vec<TranscriptSegment> = passes.into_iter().flatten().collect();
    // Stable sort, so an exact tie keeps the pass order (mic first).
    merged.sort_by(|a, b| {
        a.start
            .partial_cmp(&b.start)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    for (i, segment) in merged.iter_mut().enumerate() {
        segment.index = i;
    }
    merged
}

/// Carries a `summary` across a re-transcription without letting it silently
/// go stale (plan 06 §3.10, flagged there as an open dependency on this
/// module): re-transcribing rewrites `segments`, so a summary built from the
/// old ones no longer matches. Dropping it would waste the LLM wait the user
/// already spent; keeping it unmarked would show outdated content with no
/// warning. `stale: true` here is the only mutation — plan 06's own generator
/// always writes `stale: false` on a fresh summary, so it never depends on
/// this flag being cleared by other code.
fn carry_over_summary(existing: Option<&serde_json::Value>) -> Option<serde_json::Value> {
    let mut summary = existing?.clone();
    if summary.is_null() {
        return None;
    }
    if let Some(obj) = summary.as_object_mut() {
        obj.insert("stale".to_string(), serde_json::json!(true));
    }
    Some(summary)
}

/// Reads an existing sidecar, ignoring anything unreadable. Used to carry other
/// features' fields across a re-transcription.
fn read_doc(paths: &RecordingPaths) -> Option<TranscriptDoc> {
    let doc_path = paths.sidecar("json");
    let raw = fs::read_to_string(&doc_path).ok()?;
    match serde_json::from_str::<TranscriptDoc>(&raw) {
        Ok(doc) => Some(doc),
        Err(err) => {
            eprintln!("rekk: ignoring unreadable sidecar {}: {err}", doc_path.display());
            None
        }
    }
}

/// Writes the sidecar via temp + rename, so an interrupted write can never leave a
/// truncated `.json` that consumers would have to treat as a third state.
fn write_doc(paths: &RecordingPaths, doc: &TranscriptDoc) -> Result<(), String> {
    let doc_path = paths.sidecar("json");
    let tmp_path = paths.sidecar("json.tmp");
    let json = serde_json::to_string_pretty(doc)
        .map_err(|err| format!("Could not serialize transcript doc: {err}"))?;
    fs::write(&tmp_path, json).map_err(|err| format!("Could not write transcript doc: {err}"))?;
    fs::rename(&tmp_path, &doc_path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!("Could not finalize transcript doc: {err}")
    })
}

/// Number of channels in a recording, used to decide whether speaker
/// attribution is even possible for this file. Container-agnostic (plan 09 §3.5).
fn audio_channels(path: &PathBuf) -> Result<u16, String> {
    crate::encode::channel_count(path)
}

/// Flips the tray to "transcribing" for the lifetime of this guard and back to
/// "idle" on drop — including on an early `?` return — so a failed transcode
/// can't leave the tray stuck showing "transcribing" forever (plan 07 §3.7).
struct TrayTranscribingGuard<'a>(&'a AppHandle);

impl<'a> TrayTranscribingGuard<'a> {
    fn new(app: &'a AppHandle) -> Self {
        crate::update_tray_state(app, crate::TrayState::Transcribing);
        Self(app)
    }
}

impl Drop for TrayTranscribingGuard<'_> {
    fn drop(&mut self) {
        crate::update_tray_state(self.0, crate::TrayState::Idle);
    }
}

pub fn transcribe(
    app: &AppHandle,
    path: &PathBuf,
    model_id: &str,
    language: &str,
    attribute_speakers: bool,
) -> Result<TranscriptResult, String> {
    let _tray_guard = TrayTranscribingGuard::new(app);

    // A cancel arriving before this point belongs to a previous run.
    TRANSCRIBE_CANCEL.store(false, Ordering::Relaxed);
    TRANSCRIBE_IN_FLIGHT.store(true, Ordering::Relaxed);
    // Releases the in-flight flag on every exit path, including the `?`s below.
    struct InFlightGuard;
    impl Drop for InFlightGuard {
        fn drop(&mut self) {
            TRANSCRIBE_IN_FLIGHT.store(false, Ordering::Relaxed);
            TRANSCRIBE_CANCEL.store(false, Ordering::Relaxed);
        }
    }
    let _in_flight = InFlightGuard;

    // Attribution needs two channels to attribute from. Mono recordings predate the
    // stereo format and fall back to a single mixed pass.
    let stereo = audio_channels(path)? >= 2;
    let passes: Vec<ChannelSel> = if stereo && attribute_speakers {
        vec![ChannelSel::Left, ChannelSel::Right]
    } else {
        vec![ChannelSel::Mixed]
    };
    let pass_total = passes.len();

    // Resolved once, before any pass: `ensure_vad_model` can hit the network, and
    // a stereo transcription runs two passes (plan 15 §3.2).
    let settings = config::get().whisper;
    let decode = DecodeSettings {
        vad_model: if settings.vad {
            ensure_vad_model(app)
        } else {
            None
        },
        prompt: build_prompt(language, &settings.prompt_terms),
    };
    let decode_info = decode.info();

    let mut per_pass: Vec<Vec<TranscriptSegment>> = Vec::with_capacity(pass_total);
    let mut detected_lang = String::new();
    let mut audio_seconds = 0.0_f64;
    let mut mic_signal = false;
    let mut system_signal = false;

    // Sequential, not concurrent: whisper.cpp's Metal backend is not documented as
    // safe for concurrent inference on one context, and a corrupted decode is a far
    // worse outcome than a slower one.
    for (i, sel) in passes.iter().copied().enumerate() {
        if transcribe_cancelled() {
            return Err(CANCELLED.to_string());
        }
        let out = transcribe_pass(app, path, model_id, language, sel, i + 1, pass_total, &decode)?;
        // The mic pass usually carries the clearer language signal; keep the first
        // non-empty detection rather than letting a silent channel blank it.
        if detected_lang.is_empty() {
            detected_lang = out.detected_lang.clone();
        }
        audio_seconds = audio_seconds.max(out.audio_seconds);
        match sel {
            ChannelSel::Left => mic_signal = out.had_signal,
            ChannelSel::Right => system_signal = out.had_signal,
            ChannelSel::Mixed => {
                mic_signal = out.had_signal;
                system_signal = out.had_signal;
            }
        }
        per_pass.push(out.segments);
    }

    // Nothing is written on cancel: a half-decoded transcript silently replacing
    // a complete one is worse than having none. "Stop" means never mind.
    if transcribe_cancelled() {
        return Err(CANCELLED.to_string());
    }

    let path_str = path.to_string_lossy().to_string();
    let segments = merge_passes(per_pass);

    // The plain .txt stays the durable, tool-agnostic form: opening the recordings
    // folder in any editor keeps working without the sidecar.
    let text = segments
        .iter()
        .map(|s| s.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let siblings = RecordingPaths::for_audio(path);
    let text_path = siblings.sidecar("txt");
    fs::write(&text_path, &text).map_err(|err| format!("Could not write transcript: {err}"))?;

    let doc_path = siblings.sidecar("json");
    let existing = read_doc(&siblings);
    let doc = TranscriptDoc {
        version: DOC_VERSION,
        audio: path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| path_str.clone()),
        created_at: chrono::Local::now().to_rfc3339(),
        duration_ms: (audio_seconds * 1000.0).round() as u64,
        model: model_id.to_string(),
        language: detected_lang.clone(),
        channels: ChannelsFlags {
            mic: mic_signal,
            system: system_signal,
        },
        segments: segments.clone(),
        // Read-merge-write: bookmarks and summaries are not derived from the
        // transcript, so re-transcribing must not destroy them.
        marks: existing
            .as_ref()
            .map(|d| d.marks.clone())
            .unwrap_or_default(),
        summary: carry_over_summary(existing.as_ref().and_then(|d| d.summary.as_ref())),
        // Same reasoning as marks/summary above: re-transcribing an imported
        // file must not make it look like a native recording (plan 08 §6 —
        // this is exactly the coordination risk that plan flagged against a
        // sidecar-writer that might overwrite instead of merge).
        source: existing.as_ref().and_then(|d| d.source.clone()),
        import: existing.as_ref().and_then(|d| d.import.clone()),
        // Describes *this* pass, so unlike marks/summary it is overwritten rather
        // than carried over: that is the whole point of recording it.
        decode: Some(decode_info),
    };

    // A failed sidecar write must not lose the transcript the user just waited for:
    // the .txt is already on disk, so warn and carry on.
    let doc_path_out = match write_doc(&siblings, &doc) {
        Ok(()) => Some(doc_path.to_string_lossy().to_string()),
        Err(err) => {
            eprintln!("rekk: {err}");
            None
        }
    };

    let _ = app.emit(
        "transcript-done",
        &TranscriptDone {
            path: path_str,
            language: detected_lang.clone(),
            segment_count: segments.len(),
            pass: "merged",
            is_final: true,
        },
    );

    // §4 of the plan: fires after the sidecar/.txt are on disk, so a webhook
    // consumer reading back later never races the files it is being told about.
    crate::webhook::enqueue_if_enabled(
        crate::webhook::WebhookEvent::TranscriptDone,
        path,
        crate::webhook::RecordingMeta {
            audio: doc.audio.clone(),
            created_at: doc.created_at.clone(),
            duration_ms: doc.duration_ms,
            model: Some(doc.model.clone()).filter(|m| !m.is_empty()),
            language: Some(doc.language.clone()).filter(|l| !l.is_empty()),
            channels: crate::webhook::ChannelsMeta {
                mic: doc.channels.mic,
                system: doc.channels.system,
            },
            text: Some(text.clone()),
            segments: doc
                .segments
                .iter()
                .map(|s| crate::webhook::SegmentMeta {
                    index: s.index,
                    start: s.start,
                    end: s.end,
                    speaker: s.speaker.clone(),
                    text: s.text.clone(),
                })
                .collect(),
            marks: doc.marks.clone(),
        },
    );

    Ok(TranscriptResult {
        text_path: text_path.to_string_lossy().to_string(),
        text,
        language: detected_lang,
        segment_count: segments.len(),
        segments,
        doc_path: doc_path_out,
    })
}

/// Reads the sidecar for a recording, if there is a usable one.
///
/// A missing sidecar and an unreadable one collapse to the same answer on purpose:
/// neither should stop the UI from opening the recording and falling back to `.txt`.

/// Removes a transcription while keeping the recording and anything the user
/// authored themselves.
///
/// The `.txt` goes, and so do the derived `segments`, `model`, `language` and
/// `summary`. **`marks` stay**: those are moments the user pressed a button on
/// during the recording, not something derived from the text, and re-transcribing
/// already goes out of its way to preserve them.
///
/// Everything derived from the transcription goes with it, including exported
/// `.md`/`.srt`/`.vtt`: leaving subtitles behind for a transcript that no longer
/// exists is worse than removing them.
///
/// If nothing but marks would be left, the sidecar is rewritten in exactly the
/// shape `stop_recording` produces for a recording that was never transcribed.
pub fn delete_transcript(audio_path: &PathBuf) -> Result<(), String> {
    let siblings = RecordingPaths::for_audio(audio_path);
    for extension in ["txt", "md", "srt", "vtt"] {
        let derived = siblings.sidecar(extension);
        if derived.exists() {
            fs::remove_file(&derived)
                .map_err(|err| format!("Could not delete {extension}: {err}"))?;
        }
    }

    let doc_path = siblings.sidecar("json");
    let Some(existing) = read_doc(&siblings) else {
        // No sidecar, or an unreadable one: the .txt removal above was the whole
        // job. An unreadable sidecar is already treated as absent everywhere else.
        return Ok(());
    };

    if existing.marks.is_empty() {
        if doc_path.exists() {
            fs::remove_file(&doc_path)
                .map_err(|err| format!("Could not delete transcript sidecar: {err}"))?;
        }
        return Ok(());
    }

    let stripped = TranscriptDoc {
        segments: Vec::new(),
        summary: None,
        model: String::new(),
        language: String::new(),
        // Describes a transcription that no longer exists.
        decode: None,
        ..existing
    };
    write_doc(&siblings, &stripped)
}

pub fn transcript_doc(path: &PathBuf) -> Option<TranscriptDoc> {
    let doc = read_doc(&RecordingPaths::for_audio(path))?;
    if doc.version > DOC_VERSION {
        eprintln!(
            "rekk: sidecar version {} is newer than supported {DOC_VERSION}",
            doc.version
        );
        return None;
    }
    Some(doc)
}

/// Header-only view used by `list_recordings`, so listing does not allocate a
/// `Vec<TranscriptSegment>` per recording. Note this still tokenizes the whole file:
/// serde_json cannot skip the segments array, only avoid materializing it.
#[derive(Deserialize)]
pub struct TranscriptSummary {
    pub model: String,
    pub language: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub import: Option<ImportInfo>,
}

pub fn transcript_summary(path: &PathBuf) -> Option<TranscriptSummary> {
    let raw = fs::read_to_string(RecordingPaths::for_audio(path).sidecar("json")).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Reads one channel (or the downmix) of a recording as f32 samples at 16 kHz.
///
/// Dispatches on the container (`.wav` or `.flac`, plan 09 §3.5) and then hands
/// the selected channel to `dsp::resample_to_16k`, which anti-aliases before
/// decimating whatever the stored rate happens to be — 48 kHz for recordings
/// that predate plan 09, 24 kHz for everything since.
fn read_audio_as_channel_16k_f32(path: &PathBuf, sel: ChannelSel) -> Result<Vec<f32>, String> {
    let (raw, channels, sample_rate) = crate::encode::read_interleaved_f32(path)?;

    let mono: Vec<f32> = if channels <= 1 {
        // Legacy mono: every selection resolves to the one channel there is.
        raw
    } else {
        match sel {
            ChannelSel::Mixed => raw
                .chunks(channels)
                .map(|frame| frame.iter().copied().sum::<f32>() / frame.len() as f32)
                .collect(),
            ChannelSel::Left => raw.chunks(channels).map(|frame| frame[0]).collect(),
            ChannelSel::Right => raw
                .chunks(channels)
                .map(|frame| *frame.get(1).unwrap_or(&frame[0]))
                .collect(),
        }
    };

    Ok(crate::dsp::resample_to_16k(&mono, sample_rate))
}

#[cfg(test)]
mod tests {
    /// Deleting a transcription must not take the user's marks with it: those are
    /// moments they pressed a button on while recording, not something derived
    /// from the text. Re-transcription already goes out of its way to keep them.
    #[test]
    fn deleting_a_transcript_keeps_the_marks() {
        let dir = temp_dir("del-keeps-marks");
        let wav = dir.join("rec.wav");
        fs::write(&wav, b"").expect("wav");
        fs::write(dir.join("rec.txt"), "hola").expect("txt");
        fs::write(dir.join("rec.srt"), "1\n").expect("srt");

        let doc = TranscriptDoc {
            version: DOC_VERSION,
            audio: "rec.wav".to_string(),
            created_at: String::new(),
            duration_ms: 60_000,
            model: "small".to_string(),
            language: "es".to_string(),
            channels: ChannelsFlags { mic: true, system: true },
            segments: vec![seg(0.0, "hola", None)],
            marks: vec![serde_json::json!({ "at_ms": 4200 })],
            summary: Some(serde_json::json!({ "narrative": "x" })),
            source: None,
            import: None,
            decode: None,
        };
        write_doc(&RecordingPaths::for_audio(&wav), &doc).expect("seed");

        delete_transcript(&wav).expect("delete");

        assert!(!dir.join("rec.txt").exists(), "txt survived");
        assert!(!dir.join("rec.srt").exists(), "export survived");
        assert!(wav.exists(), "the recording itself was deleted");

        let left = read_doc(&RecordingPaths::for_audio(&wav)).expect("sidecar should remain for the marks");
        assert_eq!(left.marks.len(), 1, "marks were destroyed");
        assert!(left.segments.is_empty(), "segments survived");
        assert!(left.summary.is_none(), "summary survived");
    }

    /// With no marks to protect there is nothing worth keeping, so the sidecar
    /// goes too rather than leaving an empty husk that `has_sidecar` would report.
    #[test]
    fn deleting_a_transcript_without_marks_removes_the_sidecar() {
        let dir = temp_dir("del-no-marks");
        let wav = dir.join("rec.wav");
        fs::write(&wav, b"").expect("wav");
        fs::write(dir.join("rec.txt"), "hola").expect("txt");

        let doc = TranscriptDoc {
            version: DOC_VERSION,
            audio: "rec.wav".to_string(),
            created_at: String::new(),
            duration_ms: 1000,
            model: "small".to_string(),
            language: "es".to_string(),
            channels: ChannelsFlags { mic: true, system: true },
            segments: vec![seg(0.0, "hola", None)],
            marks: Vec::new(),
            summary: None,
            source: None,
            import: None,
            decode: None,
        };
        write_doc(&RecordingPaths::for_audio(&wav), &doc).expect("seed");

        delete_transcript(&wav).expect("delete");

        assert!(!dir.join("rec.json").exists(), "empty sidecar left behind");
        assert!(wav.exists(), "the recording itself was deleted");
    }

    use super::*;

    fn seg(start: f64, text: &str, speaker: Speaker) -> TranscriptSegment {
        TranscriptSegment {
            path: "/tmp/x.wav".to_string(),
            index: 0,
            start,
            end: start + 1.0,
            text: text.to_string(),
            speaker,
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-whisper-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// Writes a stereo WAV whose two channels hold distinguishable constants, so a
    /// channel mix-up is visible rather than subtle.
    fn write_stereo_wav(path: &PathBuf, left: f32, right: f32, frames: usize) {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create wav");
        for _ in 0..frames {
            writer
                .write_sample((left * i16::MAX as f32) as i16)
                .expect("write l");
            writer
                .write_sample((right * i16::MAX as f32) as i16)
                .expect("write r");
        }
        writer.finalize().expect("finalize");
    }

    #[test]
    fn merge_orders_both_passes_into_one_timeline() {
        let mic = vec![
            seg(0.0, "hola", Some(SPEAKER_ME.into())),
            seg(10.0, "vale", Some(SPEAKER_ME.into())),
        ];
        let system = vec![seg(5.0, "hello", Some(SPEAKER_THEM.into()))];

        let merged = merge_passes(vec![mic, system]);

        let order: Vec<&str> = merged.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(order, vec!["hola", "hello", "vale"]);
        // Index is reassigned to the position in the merged timeline.
        assert_eq!(
            merged.iter().map(|s| s.index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
    }

    /// Both talking at once must stay two segments: trimming one would delete
    /// speech that was actually transcribed.
    #[test]
    fn overlapping_speech_is_kept_as_two_segments() {
        let mic = vec![seg(4.0, "pero yo creo", Some(SPEAKER_ME.into()))];
        let system = vec![seg(4.2, "sorry go ahead", Some(SPEAKER_THEM.into()))];

        let merged = merge_passes(vec![mic, system]);

        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].speaker.as_deref(), Some(SPEAKER_ME));
        assert_eq!(merged[1].speaker.as_deref(), Some(SPEAKER_THEM));
    }

    #[test]
    fn each_channel_reads_back_its_own_source() {
        let path = temp_dir("channels").join("rec.wav");
        write_stereo_wav(&path, 0.5, -0.25, 4800);

        let left = read_audio_as_channel_16k_f32(&path, ChannelSel::Left).expect("left");
        let right = read_audio_as_channel_16k_f32(&path, ChannelSel::Right).expect("right");
        let mixed = read_audio_as_channel_16k_f32(&path, ChannelSel::Mixed).expect("mixed");

        assert!((left[10] - 0.5).abs() < 0.01, "left was {}", left[10]);
        assert!((right[10] + 0.25).abs() < 0.01, "right was {}", right[10]);
        // Mixed averages the two, which is what a legacy mono transcription expects.
        assert!((mixed[10] - 0.125).abs() < 0.01, "mixed was {}", mixed[10]);
    }

    /// A mono file predates the stereo format; asking for the system channel must
    /// degrade to the single channel instead of panicking on a missing index.
    #[test]
    fn legacy_mono_survives_a_channel_request() {
        let path = temp_dir("mono").join("legacy.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&path, spec).expect("create");
        for _ in 0..4800 {
            writer.write_sample((0.4 * i16::MAX as f32) as i16).expect("w");
        }
        writer.finalize().expect("finalize");

        let right = read_audio_as_channel_16k_f32(&path, ChannelSel::Right).expect("right");
        assert!((right[10] - 0.4).abs() < 0.01);
        assert_eq!(audio_channels(&path).expect("channels"), 1);
    }

    /// §7.5 — a 48 kHz stereo recording made before plan 09 keeps reading and
    /// counting channels exactly as it did, so speaker attribution survives.
    #[test]
    fn a_legacy_48k_stereo_recording_still_reads_and_counts_channels() {
        let path = temp_dir("legacy48").join("old.wav");
        write_stereo_wav(&path, 0.5, -0.25, 48_000);

        assert_eq!(audio_channels(&path).expect("channels"), 2);
        let left = read_audio_as_channel_16k_f32(&path, ChannelSel::Left).expect("left");
        // 48 kHz -> 16 kHz is still a 3:1 decimation, so the length is unchanged
        // by the switch from the boxcar to a real anti-aliasing filter.
        assert_eq!(left.len(), 16_000);
        assert!((left[8_000] - 0.5).abs() < 0.01, "left was {}", left[8_000]);
    }

    /// §7.4 — the same recording must resample identically whether it is read
    /// from the `.wav` or from the `.flac` it was converted into. Anything else
    /// would mean a transcription changes just because a file got compressed.
    #[test]
    fn wav_and_its_flac_resample_to_the_same_samples() {
        let dir = temp_dir("wav-vs-flac");
        let wav = dir.join("rec.wav");
        // Real varying content: two constants would match even with the
        // channels crossed or the filter broken.
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 24_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav, spec).expect("create");
        for n in 0..24_000usize {
            let t = n as f32 / 24_000.0;
            let l = (2.0 * std::f32::consts::PI * 440.0 * t).sin() * 0.6;
            let r = (2.0 * std::f32::consts::PI * 1_200.0 * t).sin() * 0.3;
            writer.write_sample((l * i16::MAX as f32) as i16).expect("w");
            writer.write_sample((r * i16::MAX as f32) as i16).expect("w");
        }
        writer.finalize().expect("finalize");

        let flac = dir.join("rec.flac");
        crate::encode::encode_wav_to_flac(&wav, &flac).expect("encode");

        assert_eq!(audio_channels(&flac).expect("channels"), 2);
        for sel in [ChannelSel::Left, ChannelSel::Right, ChannelSel::Mixed] {
            let from_wav = read_audio_as_channel_16k_f32(&wav, sel).expect("wav");
            let from_flac = read_audio_as_channel_16k_f32(&flac, sel).expect("flac");
            assert_eq!(from_wav.len(), from_flac.len(), "{sel:?} length");
            assert_eq!(from_wav, from_flac, "{sel:?} samples differ");
        }
    }

    // --- carry_over_summary: closes plan 06 §3.10's flagged dependency -------

    #[test]
    fn carry_over_summary_marks_an_existing_summary_stale() {
        let existing = serde_json::json!({ "narrative": "old summary", "stale": false });
        let carried = carry_over_summary(Some(&existing)).expect("summary kept");
        assert_eq!(carried["narrative"], "old summary");
        assert_eq!(carried["stale"], true);
    }

    #[test]
    fn carry_over_summary_is_none_when_there_was_no_summary() {
        assert!(carry_over_summary(None).is_none());
        assert!(carry_over_summary(Some(&serde_json::Value::Null)).is_none());
    }

    /// The invariant plans 06 and 07 depend on: re-transcribing rewrites the
    /// segments but must not throw away marks or a summary.
    #[test]
    fn re_transcribing_preserves_marks_and_summary() {
        let paths = RecordingPaths::for_audio(&temp_dir("merge").join("rec.wav"));
        let original = TranscriptDoc {
            version: DOC_VERSION,
            audio: "rec.wav".to_string(),
            created_at: "2026-08-11T10:00:00Z".to_string(),
            duration_ms: 1000,
            model: "small".to_string(),
            language: "es".to_string(),
            channels: ChannelsFlags { mic: true, system: true },
            segments: vec![seg(0.0, "viejo", None)],
            marks: vec![serde_json::json!({ "at_ms": 4200 })],
            summary: Some(serde_json::json!({ "narrative": "resumen" })),
            source: None,
            import: None,
            decode: None,
        };
        write_doc(&paths, &original).expect("write");

        let existing = read_doc(&paths).expect("read back");
        assert_eq!(existing.marks.len(), 1);
        assert!(existing.summary.is_some());
        assert_eq!(existing.segments[0].text, "viejo");
    }

    // --- import sidecar (plan 08) --------------------------------------------

    #[test]
    fn write_import_sidecar_marks_source_imported_with_mono_channels() {
        let dir = temp_dir("import-sidecar");
        let wav_path = dir.join("rekk-import-20260811-190000.wav");
        let info = ImportInfo {
            original_name: "Nota de voz.m4a".to_string(),
            original_path: "/Users/dbr/Downloads/Nota de voz.m4a".to_string(),
            original_format: "m4a".to_string(),
            imported_at: "2026-08-11T19:00:00+02:00".to_string(),
        };

        write_import_sidecar(&wav_path, 42_000, info).expect("write sidecar");

        let doc = transcript_doc(&wav_path).expect("sidecar should be readable");
        assert_eq!(doc.source.as_deref(), Some(SOURCE_IMPORTED));
        assert!(!doc.channels.mic && !doc.channels.system);
        assert!(doc.segments.is_empty());
        let import = doc.import.expect("import info present");
        assert_eq!(import.original_name, "Nota de voz.m4a");
        assert_eq!(import.original_format, "m4a");
    }

    /// The exact coordination risk the plan flags in §6/§8: re-transcribing
    /// an imported file must not silently turn it back into a "recorded"
    /// (i.e. potentially two-speaker) file in the sidecar.
    #[test]
    fn re_transcribing_an_import_preserves_its_source_and_import_info() {
        let dir = temp_dir("import-retranscribe");
        let paths = RecordingPaths::for_audio(&dir.join("rekk-import-x.wav"));
        let info = ImportInfo {
            original_name: "call.mp3".to_string(),
            original_path: "/tmp/call.mp3".to_string(),
            original_format: "mp3".to_string(),
            imported_at: "2026-08-11T19:00:00+02:00".to_string(),
        };
        let imported = TranscriptDoc {
            version: DOC_VERSION,
            audio: "rekk-import-x.wav".to_string(),
            created_at: "2026-08-11T19:00:00+02:00".to_string(),
            duration_ms: 5_000,
            model: String::new(),
            language: String::new(),
            channels: ChannelsFlags { mic: false, system: false },
            segments: Vec::new(),
            marks: Vec::new(),
            summary: None,
            source: Some(SOURCE_IMPORTED.to_string()),
            import: Some(info),
            decode: None,
        };
        write_doc(&paths, &imported).expect("seed sidecar");

        let existing = read_doc(&paths);
        // Mirrors what `transcribe()` does when it re-transcribes: it reads
        // the existing doc and must carry these two fields over untouched.
        let carried_source = existing.as_ref().and_then(|d| d.source.clone());
        let carried_import = existing.as_ref().and_then(|d| d.import.clone());

        assert_eq!(carried_source.as_deref(), Some(SOURCE_IMPORTED));
        assert_eq!(carried_import.expect("import info carried").original_name, "call.mp3");
    }

    #[test]
    fn a_sidecar_written_before_plan_08_has_no_source_and_reads_as_not_imported() {
        let dir = temp_dir("pre-plan-08");
        let wav_path = dir.join("rec.wav");
        fs::write(
            dir.join("rec.json"),
            r#"{
                "version": 1,
                "audio": "rec.wav",
                "created_at": "2026-08-11T10:30:00+02:00",
                "duration_ms": 42000,
                "model": "small",
                "language": "es",
                "channels": { "mic": true, "system": true },
                "segments": []
            }"#,
        )
        .expect("seed");

        let doc = transcript_doc(&wav_path).expect("sidecar should be readable");
        assert!(doc.source.is_none());
        assert!(doc.import.is_none());
    }

    /// Cross-module contract with `lib.rs::write_minimal_sidecar` (plan 07 §3.1):
    /// `stop_recording` can write a sidecar with marks and no transcript at all,
    /// before this module has ever seen the file. It must read back cleanly —
    /// this is the exact JSON shape that function produces, not a paraphrase of
    /// it, including `model`/`language` as empty strings rather than `null`
    /// (see the comment on `lib.rs::MinimalSidecar` for why).
    #[test]
    fn a_marks_only_sidecar_with_no_segments_is_read_correctly() {
        let dir = temp_dir("marks-only");
        let wav_path = dir.join("rec.wav");
        fs::write(
            dir.join("rec.json"),
            r#"{
                "version": 1,
                "audio": "rec.wav",
                "created_at": "2026-08-11T10:30:00+02:00",
                "duration_ms": 42000,
                "model": "",
                "language": "",
                "channels": { "mic": true, "system": true },
                "segments": [],
                "marks": [ { "at_ms": 4200, "label": null }, { "at_ms": 9000, "label": "note" } ],
                "summary": null
            }"#,
        )
        .expect("seed");

        let doc = transcript_doc(&wav_path).expect("sidecar should be readable");
        assert!(doc.segments.is_empty());
        assert_eq!(doc.marks.len(), 2);
        assert_eq!(doc.marks[0]["at_ms"], 4200);
        assert_eq!(doc.marks[1]["label"], "note");
        assert!(doc.summary.is_none());
    }

    #[test]
    fn an_unreadable_sidecar_reads_as_absent_rather_than_failing() {
        let dir = temp_dir("corrupt");
        fs::write(dir.join("rec.json"), "{ truncated").expect("seed");

        assert!(read_doc(&RecordingPaths::for_audio(&dir.join("rec.wav"))).is_none());
    }

    // --- model management (plan 10) -------------------------------------------

    /// Writes a file whose first bytes are a valid GGML magic, so the import
    /// validation has something real to accept.
    fn write_fake_ggml(path: &PathBuf, extra: usize) {
        let mut bytes = GGML_MAGIC.to_vec();
        bytes.extend(std::iter::repeat(0u8).take(extra));
        fs::write(path, bytes).expect("write fake model");
    }

    /// §7.1 — deleting the model that is loaded must drop the in-memory context.
    /// Without this the app keeps transcribing with a model the UI shows as gone.
    #[test]
    fn deleting_the_loaded_model_evicts_the_cache() {
        // `&str` stands in for the `WhisperContext`: what is under test is the
        // id match and the clearing, not whisper itself.
        let mut slot = Some(CachedModel { id: "small".to_string(), ctx: "ctx" });

        assert!(evict_matching(&mut slot, "small"), "should report the eviction");
        assert!(slot.is_none(), "the loaded context must be dropped");
    }

    #[test]
    fn deleting_a_different_model_leaves_the_cache_alone() {
        let mut slot = Some(CachedModel { id: "small".to_string(), ctx: "ctx" });

        assert!(!evict_matching(&mut slot, "medium"));
        assert_eq!(slot.expect("still cached").id, "small");
        // An empty cache is not an error either — nothing to evict.
        let mut empty: Option<CachedModel<&str>> = None;
        assert!(!evict_matching(&mut empty, "small"));
    }

    /// §7.2 — after deleting the active model the config must land on another
    /// model that is actually on disk, not on nothing and not on a preset that
    /// was never downloaded.
    #[test]
    fn the_fallback_model_is_the_first_one_still_downloaded() {
        fn status(id: &str, downloaded: bool) -> ModelStatus {
            ModelStatus {
                id: id.to_string(),
                label: id.to_string(),
                file: format!("ggml-{id}.bin"),
                bytes: 1,
                downloaded,
                local_bytes: if downloaded { 1 } else { 0 },
                imported: false,
            }
        }

        let statuses = vec![
            status("tiny", false),
            status("base", true),
            status("small", true),
        ];
        assert_eq!(fallback_model(&statuses), "base");
    }

    #[test]
    fn the_fallback_model_is_empty_when_nothing_is_left() {
        assert_eq!(fallback_model(&[]), "");
    }

    /// §7.3 — deleting the model that is being downloaded would leave its
    /// `.part` orphaned and the download writing to a directory entry nobody
    /// owns. Rejected before any filesystem work happens.
    #[test]
    fn deleting_a_model_that_is_downloading_is_rejected() {
        set_downloading(Some("medium".to_string()));
        let err = delete_model("medium").expect_err("must refuse");
        set_downloading(None);

        assert!(
            err.contains("downloading"),
            "the message should say why: {err}"
        );
    }

    /// §7.4 — a `.bin` that is not a GGML model must be refused at import, not
    /// copied in and left to fail at load time.
    #[test]
    fn a_file_that_is_not_ggml_is_rejected_on_import() {
        let dir = temp_dir("import-model");

        let not_ggml = dir.join("random.bin");
        fs::write(&not_ggml, b"this is definitely not a model").expect("seed");
        assert!(validate_ggml(&not_ggml).is_err());

        let wrong_ext = dir.join("model.txt");
        write_fake_ggml(&wrong_ext, 64);
        assert!(
            validate_ggml(&wrong_ext).is_err(),
            "a GGML payload under the wrong extension is still refused"
        );

        let too_small = dir.join("stub.bin");
        fs::write(&too_small, b"gg").expect("seed");
        assert!(validate_ggml(&too_small).is_err());

        let good = dir.join("ggml-my-finetune.bin");
        write_fake_ggml(&good, 1_024);
        assert!(validate_ggml(&good).is_ok());
    }

    /// §7.5 — presets and imported models share one list, and the two id
    /// namespaces must not collide even when an imported file is named exactly
    /// like a preset id.
    #[test]
    fn statuses_list_presets_and_imports_without_colliding_ids() {
        let dir = temp_dir("statuses");
        // A preset's own file: must be recognized as that preset, never as an
        // import. Undersized on purpose, so `downloaded` stays false and the
        // size check is exercised too.
        write_fake_ggml(&dir.join("ggml-small.bin"), 512);
        write_fake_ggml(&dir.join("my-finetune.bin"), 512);
        // Named after a preset *id* — the collision the `custom:` prefix exists
        // to prevent.
        write_fake_ggml(&dir.join("small.bin"), 512);
        // A download in progress is not a model.
        write_fake_ggml(&dir.join("ggml-medium.bin.part"), 512);
        fs::write(dir.join("notes.txt"), b"not a model").expect("seed");

        let statuses = statuses_in(&dir);

        let ids: Vec<&str> = statuses.iter().map(|s| s.id.as_str()).collect();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ids.len(), "ids must be unique: {ids:?}");

        assert_eq!(statuses.len(), MODELS.len() + 2, "presets + two imports");
        assert!(ids.contains(&"custom:my-finetune"));
        assert!(ids.contains(&"custom:small"));
        assert!(!ids.iter().any(|id| id.contains(".part")));
        assert!(!ids.iter().any(|id| id.contains("notes")));

        let preset_small = statuses.iter().find(|s| s.id == "small").expect("preset");
        assert!(!preset_small.imported);
        assert!(!preset_small.downloaded, "512 bytes is not a small model");

        let imported = statuses
            .iter()
            .find(|s| s.id == "custom:my-finetune")
            .expect("import");
        assert!(imported.imported);
        assert!(imported.downloaded, "an imported file is on disk by definition");
        assert_eq!(imported.bytes, 0, "no expected size is known for an import");
        assert_eq!(imported.local_bytes, 516);
        assert_eq!(imported.label, "my-finetune");
    }

    /// The path-traversal guard on `model_path`: ids come from the frontend and
    /// `delete_model` turns one into an `fs::remove_file`.
    #[test]
    fn an_unknown_or_traversing_model_id_resolves_to_nothing() {
        assert!(model_path("not-a-model").is_err());
        assert!(model_path("custom:../../etc/passwd").is_err());
    }

    /// Every preset file name must be distinct, or two rows would fight over
    /// the same file on disk.
    #[test]
    fn preset_ids_and_files_are_unique() {
        let mut ids: Vec<&str> = MODELS.iter().map(|m| m.id).collect();
        let count = ids.len();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), count);

        let mut files: Vec<&str> = MODELS.iter().map(|m| m.file).collect();
        files.sort_unstable();
        files.dedup();
        assert_eq!(files.len(), count);

        // Preset ids must stay outside the imported namespace (see `imported_id`).
        assert!(MODELS.iter().all(|m| !m.id.contains(':')));
    }

    #[test]
    fn a_newer_sidecar_version_is_refused() {
        let dir = temp_dir("version");
        let wav_path = dir.join("rec.wav");
        fs::write(
            dir.join("rec.json"),
            r#"{"version":99,"audio":"rec.wav","created_at":"","duration_ms":0,
                "model":"","language":"","channels":{"mic":true,"system":true},
                "segments":[]}"#,
        )
        .expect("seed");

        assert!(transcript_doc(&wav_path).is_none());
    }

    // --- Plan 15: VAD and initial prompt ---

    /// The VAD model is a `.bin` in the models dir that no preset claims, which is
    /// exactly `scan_imported`'s definition of a model the user imported. Without
    /// the exclusion it would show up as selectable and could be set as the active
    /// transcription model.
    #[test]
    fn the_vad_model_is_not_listed_as_an_imported_model() {
        let dir = temp_dir("vad-not-a-model");
        fs::write(dir.join(VAD_MODEL_FILE), b"silero").expect("vad");
        fs::write(dir.join("ggml-mine.bin"), b"real import").expect("import");

        let found = scan_imported(&dir);

        assert_eq!(found.len(), 1, "the VAD model leaked into the model list");
        assert_eq!(found[0].file, "ggml-mine.bin");

        let statuses = statuses_in(&dir);
        assert!(
            statuses.iter().all(|s| s.file != VAD_MODEL_FILE),
            "the VAD model is selectable in Setup"
        );
    }

    /// `auto` gets no register sentence: a prompt in the wrong language biases the
    /// very detection the user asked for (plan 15 §3.5). The glossary still applies,
    /// because a list of names asserts spelling, not a language.
    #[test]
    fn the_prompt_follows_the_language() {
        assert!(build_prompt("es", "").expect("es prompt").contains("Puntuación"));
        assert!(build_prompt("en", "").expect("en prompt").contains("punctuation"));
        assert_eq!(build_prompt("auto", ""), None);
        assert_eq!(build_prompt("", ""), None);

        let with_terms = build_prompt("es", "Seedtag, Turnilo").expect("prompt");
        assert!(with_terms.contains("Puntuación"));
        assert!(with_terms.ends_with("Seedtag, Turnilo"));

        // Unknown language, glossary only.
        assert_eq!(
            build_prompt("auto", "  Seedtag  "),
            Some("Seedtag".to_string())
        );
    }

    #[test]
    fn prompt_echo_is_detected_only_when_the_segment_is_mostly_the_prompt() {
        let prompt = "Transcripción de una reunión de trabajo. Puntuación y mayúsculas correctas.";

        assert!(is_prompt_echo(prompt, prompt), "verbatim echo not caught");
        assert!(
            is_prompt_echo("transcripción de una reunión de trabajo", prompt),
            "a partial verbatim echo not caught"
        );
        assert!(
            !is_prompt_echo(
                "Buenos días, vamos a empezar la reunión de trabajo de hoy con los números",
                prompt
            ),
            "real speech sharing words with the prompt was swallowed"
        );
        assert!(!is_prompt_echo("", prompt));
        assert!(!is_prompt_echo("hola", ""));
    }

    /// A sidecar written before plan 15 has no `decode` key, and must keep loading.
    /// The other direction matters too: `decode: None` must not add a null field, so
    /// those sidecars round-trip unchanged.
    #[test]
    fn the_decode_field_is_optional_in_both_directions() {
        let dir = temp_dir("decode-optional");
        let wav = dir.join("rec.wav");
        fs::write(
            dir.join("rec.json"),
            r#"{"version":1,"audio":"rec.wav","created_at":"","duration_ms":0,
                "model":"small","language":"es","channels":{"mic":true,"system":true},
                "segments":[]}"#,
        )
        .expect("seed");

        let doc = transcript_doc(&wav).expect("a pre-plan-15 sidecar must still load");
        assert_eq!(doc.decode, None);

        let raw = serde_json::to_string(&doc).expect("serialize");
        assert!(
            !raw.contains("decode"),
            "an absent decode block was serialized anyway: {raw}"
        );

        let with_decode = TranscriptDoc {
            decode: Some(DecodeInfo { vad: true, prompt: false }),
            ..doc
        };
        let raw = serde_json::to_string(&with_decode).expect("serialize");
        let back: TranscriptDoc = serde_json::from_str(&raw).expect("deserialize");
        assert_eq!(
            back.decode,
            Some(DecodeInfo { vad: true, prompt: false })
        );
    }

    /// Deviating from whisper.cpp's defaults is the point (plan 15 §3.4); this pins
    /// the three that were changed so a crate bump moving the defaults is visible.
    #[test]
    fn vad_params_are_tuned_for_meetings() {
        let params = vad_params();
        let raw = format!("{params:?}");
        assert!(raw.contains("min_silence_duration_ms: 300"), "{raw}");
        assert!(raw.contains("speech_pad_ms: 200"), "{raw}");
        assert!(raw.contains("max_speech_duration_s: 20.0"), "{raw}");
        // Left alone on purpose: raising it eats quiet speech.
        assert!(raw.contains("threshold: 0.5"), "{raw}");
    }
}
