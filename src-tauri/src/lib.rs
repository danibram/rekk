use std::{
    collections::VecDeque,
    fs::{self, File},
    io::BufWriter,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use chrono::Local;
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, Sample, SampleFormat, SizedSample, Stream,
};
#[cfg(target_os = "macos")]
use objc2::runtime::Bool;
#[cfg(target_os = "macos")]
use objc2_av_foundation::{AVAuthorizationStatus, AVCaptureDevice, AVMediaTypeAudio};
use once_cell::sync::{Lazy, OnceCell};
use serde::{Deserialize, Serialize};
use tauri::{
    menu::{Menu, MenuItem},
    tray::TrayIcon,
    AppHandle, Emitter, Manager,
};
use tauri_plugin_global_shortcut::GlobalShortcutExt;

mod config;
mod dsp;
mod encode;
mod paths;
mod search;
mod screenshot;
mod summarize;
mod webhook;

use paths::{Layout, RecordingPaths};

#[cfg(target_os = "macos")]
mod system_audio;
#[cfg(target_os = "macos")]
use system_audio::SystemAudioCapture;

#[cfg(target_os = "macos")]
mod whisper;

#[cfg(target_os = "macos")]
mod export;

#[cfg(target_os = "macos")]
mod import;

/// Capture and AEC rate. Hardware-native on every input device worth supporting
/// and one of WebRTC AudioProcessing's four native rates; do not change it to
/// save disk (see `09-flac-storage-24khz.md` §3.1 — 24 kHz is neither).
const TARGET_SAMPLE_RATE: u32 = 48_000;

/// Rate the recording is *stored* at. 24 kHz keeps 12 kHz of bandwidth, far more
/// than speech needs, and halves the file. Conversion happens only at the point
/// of writing, so CPAL, the AEC and ScreenCaptureKit never see this number.
pub(crate) const STORAGE_SAMPLE_RATE: u32 = 24_000;

/// Two channels, and never for stereo imaging: L is the mic, R is the system
/// audio (see `start_recording`). Named so the UI can report the stored format
/// instead of repeating it as a literal that drifts out of date.
pub(crate) const STORAGE_CHANNELS: u16 = 2;

/// 16-bit PCM in the WAV, and still 16-bit after the FLAC re-encode (plan 09).
pub(crate) const STORAGE_BITS_PER_SAMPLE: u16 = 16;

type SharedWriter = Arc<Mutex<Option<hound::WavWriter<BufWriter<File>>>>>;
type SharedSystemAudio = Arc<Mutex<SystemAudioState>>;

static RECORDER: Lazy<Mutex<Option<Recorder>>> = Lazy::new(|| Mutex::new(None));
static MIC_ENABLED: AtomicBool = AtomicBool::new(true);
static SYS_ENABLED: AtomicBool = AtomicBool::new(true);
static PAUSED: AtomicBool = AtomicBool::new(false);
/// Makeup gain per channel, in millibels (dB x 100) so it fits an atomic.
static MIC_GAIN_MB: AtomicI32 = AtomicI32::new(DEFAULT_MIC_GAIN_MB);
static SYS_GAIN_MB: AtomicI32 = AtomicI32::new(0);
/// When set, the mic's makeup gain is chosen by `dsp::AutoGain` and `MIC_GAIN_MB`
/// is ignored.
static AUTO_GAIN_ENABLED: AtomicBool = AtomicBool::new(true);
/// Last gain the automatic loop settled on, in millibels, so the UI can show it.
static AUTO_GAIN_DB: AtomicI32 = AtomicI32::new(0);
static PAUSED_OFFSET_MS: AtomicU64 = AtomicU64::new(0);
static PAUSED_BEGAN_AT_MS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "macos")]
pub(crate) static AEC_ENABLED: AtomicBool = AtomicBool::new(true);

// --- Bookmarks (plan 07) ---------------------------------------------------

/// Marks captured during the current recording. Drained (and reset) by
/// `start_recording`/`stop_recording`, same lifecycle as `PAUSED_OFFSET_MS`.
static MARKS: Lazy<Mutex<Vec<Mark>>> = Lazy::new(|| Mutex::new(Vec::new()));

/// A mark pushes the *reaction* moment, not the moment itself — people notice
/// something interesting and press the button seconds after it happened.
const RETRO_OFFSET_MS: u64 = 5_000;

/// `marks[]` entry from the sidecar contract in `00-CONTEXT.md`. Kept as a
/// concrete type here (rather than opaque JSON, unlike `whisper::TranscriptDoc`)
/// because this module is the one place that both produces and mutates marks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Mark {
    pub at_ms: u64,
    pub label: Option<String>,
    /// File name of the screenshot taken at this moment (plan 13 §3.5), never a
    /// path: the reference has to survive the recordings folder being moved or
    /// renamed, and the exported Markdown resolves it by sitting next to it.
    ///
    /// Skipped when absent so a plain mark serializes exactly as it did before
    /// plan 13, and `default` so every sidecar written before it still reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

// --- Idle reminder (plan 11) ------------------------------------------------

/// RMS below which a block counts as silence.
///
/// Measured on the **raw** signal — mic before the echo canceller and the
/// adaptive gain controller, system audio exactly as ScreenCaptureKit hands it
/// over. The AGC in `capture_config` lifts a weak input by up to 50 dB, so on
/// the processed signal a genuinely silent room sits near the top of the meter
/// and a detector watching it would never see silence at all (plan 11 §3.1).
///
/// ≈ -50 dBFS: comfortably above the self-noise and room tone of a laptop or
/// headset mic at unity gain, and far below any speech, even from across a
/// room. Erring low is the safe direction: room tone counted as activity only
/// means no warning, while a threshold above real speech would interrupt a
/// meeting to ask whether it is still happening.
const IDLE_RMS_THRESHOLD: f32 = 0.003;

/// Snapshot of `config.idle_reminder`, refreshed on save and on
/// `start_recording`. The audio callback cannot take the config mutex.
static IDLE_ENABLED: AtomicBool = AtomicBool::new(true);
static IDLE_LIMIT_MS: AtomicU64 = AtomicU64::new(10 * 60 * 1_000);

/// Live detector state. Owned by the mic callback (the only writer during a
/// recording), which is why plain relaxed atomics are enough here.
static IDLE_SILENT_MS: AtomicU64 = AtomicU64::new(0);
static IDLE_WARNED: AtomicBool = AtomicBool::new(false);

/// Payload of the `recording-idle` event.
#[derive(Serialize, Clone)]
struct IdleWarning {
    silent_ms: u64,
    /// Total length of the recording so far, to give the warning some context.
    elapsed_ms: u128,
}

/// The silence detector, as a pure state machine so it can be tested over a
/// synthetic sequence of levels without any audio (plan 11 §7).
///
/// Energy with hysteresis rather than a VAD: the question is not "is someone
/// speaking right now?" but "has anything happened in the last ten minutes?".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct IdleState {
    silent_ms: u64,
    /// Latched once a warning fires and only cleared by real activity, so a long
    /// deliberately-silent recording is asked about once and never again
    /// (plan 11 §3.4).
    warned: bool,
}

impl IdleState {
    /// Folds one block of raw levels in. Returns the next state and whether this
    /// block is the one that should raise the warning.
    fn observe(
        self,
        mic_rms: f32,
        system_rms: f32,
        paused: bool,
        dt_ms: u64,
        threshold: f32,
        limit_ms: u64,
    ) -> (Self, bool) {
        // Pausing freezes the counter instead of resetting it: the user already
        // knows nothing is being recorded, and a pause should not buy a fresh
        // silent window either.
        if paused {
            return (self, false);
        }

        if mic_rms.max(system_rms) > threshold {
            return (Self::default(), false);
        }

        let silent_ms = self.silent_ms.saturating_add(dt_ms);
        let fire = !self.warned && silent_ms >= limit_ms;
        (
            Self {
                silent_ms,
                warned: self.warned || fire,
            },
            fire,
        )
    }

    /// "Keep recording": forget the silence accumulated so far, but stay latched
    /// — this is still the same silent stretch, and re-asking in another ten
    /// minutes is exactly the nagging §3.4 rules out.
    fn dismissed(self) -> Self {
        Self {
            silent_ms: 0,
            warned: true,
        }
    }
}

fn load_idle_state() -> IdleState {
    IdleState {
        silent_ms: IDLE_SILENT_MS.load(Ordering::Relaxed),
        warned: IDLE_WARNED.load(Ordering::Relaxed),
    }
}

fn store_idle_state(state: IdleState) {
    IDLE_SILENT_MS.store(state.silent_ms, Ordering::Relaxed);
    IDLE_WARNED.store(state.warned, Ordering::Relaxed);
}

fn apply_idle_config(config: &config::IdleReminderConfig) {
    IDLE_ENABLED.store(config.enabled, Ordering::Relaxed);
    IDLE_LIMIT_MS.store(config.minutes as u64 * 60_000, Ordering::Relaxed);
}

fn reset_idle_state() {
    store_idle_state(IdleState::default());
}

/// Runs the detector over one callback's worth of audio and, if this is the
/// block that trips it, raises the warning.
///
/// Called from the mic callback, so it must never block: showing the window and
/// emitting go to a short-lived thread rather than happening here.
fn note_idle_block(app: &AppHandle, levels: &BlockLevels, paused: bool, dt_ms: u64, elapsed_ms: u128) {
    if !IDLE_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    let (next, fire) = load_idle_state().observe(
        levels.raw_mic_rms,
        levels.raw_system_rms,
        paused,
        dt_ms,
        IDLE_RMS_THRESHOLD,
        IDLE_LIMIT_MS.load(Ordering::Relaxed),
    );
    store_idle_state(next);

    if !fire {
        return;
    }

    let app = app.clone();
    let warning = IdleWarning {
        silent_ms: next.silent_ms,
        elapsed_ms,
    };
    std::thread::spawn(move || {
        // Emitted before the window moves so the banner is already in place when
        // it appears.
        let _ = app.emit("recording-idle", warning);
        if let Some(window) = app.get_webview_window("main") {
            // The window may be hidden in the tray (plan 07 §3.6) or minimized.
            // No temporary always-on-top: the user's own pin toggle owns that
            // flag, and there is no moment at which restoring it could not
            // clobber a pin set while the warning was up.
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    });
}

/// Clears the warning and the silence counted so far. Never stops the
/// recording — that is always the user's own explicit action (plan 11 §3.3).
#[tauri::command]
fn dismiss_idle_warning() {
    store_idle_state(load_idle_state().dismissed());
}

#[tauri::command]
fn get_idle_reminder_config() -> config::IdleReminderConfig {
    config::get().idle_reminder
}

#[tauri::command]
fn save_idle_reminder_config(config: config::IdleReminderConfig) -> Result<(), String> {
    config::validate_idle_reminder_config(&config)?;
    config::update_idle_reminder(config.clone())?;
    // Takes effect on the recording already running, not just the next one.
    apply_idle_config(&config);
    Ok(())
}

#[cfg(test)]
mod idle_tests {
    use super::*;

    const THRESHOLD: f32 = IDLE_RMS_THRESHOLD;
    const LIMIT_MS: u64 = 10 * 60 * 1_000;
    const BLOCK_MS: u64 = 10;

    /// Folds a sequence of `(mic_rms, system_rms, paused)` blocks and returns the
    /// final state plus how many times the warning fired.
    fn feed(blocks: &[(f32, f32, bool)]) -> (IdleState, usize) {
        let mut state = IdleState::default();
        let mut fired = 0;
        for &(mic, system, paused) in blocks {
            let (next, fire) =
                state.observe(mic, system, paused, BLOCK_MS, THRESHOLD, LIMIT_MS);
            state = next;
            if fire {
                fired += 1;
            }
        }
        (state, fired)
    }

    fn silence(count: usize) -> Vec<(f32, f32, bool)> {
        vec![(0.0005, 0.0, false); count]
    }

    const BLOCKS_PER_LIMIT: usize = (LIMIT_MS / BLOCK_MS) as usize;

    #[test]
    fn continuous_silence_warns_exactly_once() {
        // Twice the window: a second warning here would be the "reminder every N
        // minutes" that makes people turn the feature off (§3.4).
        let (state, fired) = feed(&silence(BLOCKS_PER_LIMIT * 2));
        assert_eq!(fired, 1);
        assert!(state.warned);
    }

    #[test]
    fn a_peak_above_the_threshold_resets_the_counter() {
        let mut blocks = silence(BLOCKS_PER_LIMIT - 1);
        blocks.push((0.2, 0.0, false));
        blocks.extend(silence(BLOCKS_PER_LIMIT - 1));
        let (state, fired) = feed(&blocks);
        assert_eq!(fired, 0, "the counter should have restarted at the peak");
        assert_eq!(state.silent_ms, (BLOCKS_PER_LIMIT as u64 - 1) * BLOCK_MS);

        // Either channel counts as activity, not just the mic.
        let mut system_only = silence(BLOCKS_PER_LIMIT - 1);
        system_only.push((0.0, 0.2, false));
        system_only.extend(silence(BLOCKS_PER_LIMIT - 1));
        assert_eq!(feed(&system_only).1, 0);
    }

    #[test]
    fn pausing_freezes_the_counter() {
        let mut blocks = silence(BLOCKS_PER_LIMIT / 2);
        blocks.extend(vec![(0.0005, 0.0, true); BLOCKS_PER_LIMIT * 2]);
        let (state, fired) = feed(&blocks);
        assert_eq!(fired, 0, "a paused recording must never warn");
        assert_eq!(state.silent_ms, (BLOCKS_PER_LIMIT as u64 / 2) * BLOCK_MS);

        // And resuming continues from where it stopped rather than restarting.
        let mut resumed = blocks.clone();
        resumed.extend(silence(BLOCKS_PER_LIMIT / 2));
        assert_eq!(feed(&resumed).1, 1);
    }

    #[test]
    fn after_warning_it_stays_quiet_until_there_is_activity_again() {
        let mut blocks = silence(BLOCKS_PER_LIMIT);
        blocks.extend(silence(BLOCKS_PER_LIMIT * 3));
        assert_eq!(feed(&blocks).1, 1);

        // Real activity re-arms it, and only then can a second stretch warn.
        let mut rearmed = silence(BLOCKS_PER_LIMIT);
        rearmed.push((0.2, 0.0, false));
        rearmed.extend(silence(BLOCKS_PER_LIMIT));
        assert_eq!(feed(&rearmed).1, 2);
    }

    #[test]
    fn dismissing_clears_the_counter_but_not_the_latch() {
        let (state, _) = feed(&silence(BLOCKS_PER_LIMIT));
        let state = state.dismissed();
        assert_eq!(state.silent_ms, 0);

        // "Keep recording" must not buy a second warning ten minutes later.
        let mut state = state;
        for _ in 0..BLOCKS_PER_LIMIT * 2 {
            let (next, fire) = state.observe(0.0005, 0.0, false, BLOCK_MS, THRESHOLD, LIMIT_MS);
            assert!(!fire);
            state = next;
        }
    }

    /// The threshold has to sit between room tone and speech, or §3.1 is moot:
    /// too high and a quiet talker is "silence", too low and mic self-noise is
    /// "activity" and the detector never fires.
    #[test]
    fn the_threshold_separates_room_tone_from_speech() {
        let room_tone = 0.001_f32; // ≈ -60 dBFS
        let quiet_speech = 0.01_f32; // ≈ -40 dBFS
        assert!(room_tone < IDLE_RMS_THRESHOLD);
        assert!(quiet_speech > IDLE_RMS_THRESHOLD);
    }
}

// --- Tray (plan 07) ---------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayState {
    Idle,
    Recording,
    Paused,
    Transcribing,
}

/// Handles grabbed once tray + menu are built in `run()`. `OnceCell` (write-once)
/// rather than `Lazy<Mutex<Option<_>>>` like `RECORDER`: nothing ever replaces
/// the tray after setup, only mutates it through its own `set_*` methods.
static TRAY: OnceCell<TrayIcon> = OnceCell::new();
static TRAY_RECORD_ITEM: OnceCell<MenuItem<tauri::Wry>> = OnceCell::new();
static TRAY_PAUSE_ITEM: OnceCell<MenuItem<tauri::Wry>> = OnceCell::new();
static TRAY_MARK_ITEM: OnceCell<MenuItem<tauri::Wry>> = OnceCell::new();
/// Both capture modes share the mark item's enablement rule: with no recording
/// there is no timeline to pin an image to (plan 13 §3.6).
static TRAY_SHOT_ITEMS: OnceCell<Vec<MenuItem<tauri::Wry>>> = OnceCell::new();

#[cfg(target_os = "macos")]
pub(crate) const AEC_FRAME_SIZE: usize = 480; // 10 ms @ 48 kHz
#[cfg(target_os = "macos")]
pub(crate) type SharedAecProcessor = Arc<webrtc_audio_processing::Processor>;
#[cfg(target_os = "macos")]
pub(crate) type SharedMicBuf = Arc<Mutex<VecDeque<f32>>>;


/// Default mic makeup gain. Measured on real recordings: speech peaked around
/// -23 dBFS where it wants to be nearer -9, so this closes most of that gap
/// while leaving headroom for a loud speaker.
pub(crate) const DEFAULT_MIC_GAIN_MB: i32 = 900;

fn gain_from_millibels(mb: i32) -> f32 {
    if mb == 0 {
        return 1.0;
    }
    10f32.powf(mb as f32 / 2000.0)
}

/// Soft knee above `KNEE`, so raising the gain rounds the peaks over instead of
/// slicing them flat the way a bare clamp would.
fn soft_clip(x: f32) -> f32 {
    const KNEE: f32 = 0.8;
    let a = x.abs();
    if a <= KNEE {
        return x;
    }
    let over = (a - KNEE) / (1.0 - KNEE);
    let shaped = KNEE + (1.0 - KNEE) * over.tanh();
    shaped.min(1.0) * x.signum()
}

pub(crate) fn effective_elapsed_ms(started_at: Instant) -> u128 {
    let raw = started_at.elapsed().as_millis();
    let off = PAUSED_OFFSET_MS.load(Ordering::Relaxed) as u128;
    let extra = if PAUSED.load(Ordering::Relaxed) {
        let now = started_at.elapsed().as_millis() as u64;
        let began = PAUSED_BEGAN_AT_MS.load(Ordering::Relaxed);
        (now.saturating_sub(began)) as u128
    } else {
        0
    };
    raw.saturating_sub(off).saturating_sub(extra)
}

/// Pulls a mark's raw elapsed time back towards the moment it was actually
/// reacting to (plan 07 §3.2). Saturates at 0 instead of underflowing for a
/// mark taken in the first `RETRO_OFFSET_MS` of a recording.
fn retro_offset(raw_ms: u64) -> u64 {
    raw_ms.saturating_sub(RETRO_OFFSET_MS)
}

/// Anchors each mark timestamp to the closest transcript segment, by gap
/// distance rather than always picking the segment before or after (plan 07
/// §3.3). Pure and stateless on purpose: re-run at display time instead of
/// persisting a segment index that a re-transcription could invalidate.
///
/// `None` for a given mark means either there are no segments at all (e.g. the
/// audio was silent) — every mark gets `None` in that case — never a panic on
/// an empty slice.
pub(crate) fn anchor_marks(mark_ms: &[u64], segments: &[(f64, f64)]) -> Vec<Option<usize>> {
    mark_ms
        .iter()
        .map(|&at_ms| anchor_one(at_ms as f64 / 1000.0, segments))
        .collect()
}

fn anchor_one(t: f64, segments: &[(f64, f64)]) -> Option<usize> {
    if segments.is_empty() {
        return None;
    }
    // Distance to every segment's interval, 0 when `t` falls inside one.
    // Scanning all of them (rather than only the immediate neighbors) gives
    // the same answer for sorted, non-overlapping segments but needs no
    // assumption about sort order or a binary search to get there.
    segments
        .iter()
        .enumerate()
        .map(|(idx, &(start, end))| {
            let dist = if t < start {
                start - t
            } else if t > end {
                t - end
            } else {
                0.0
            };
            (idx, dist)
        })
        .min_by(|(_, a), (_, b)| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal))
        .map(|(idx, _)| idx)
}

/// State snapshot written to `<name>.json` by `stop_recording` so marks survive
/// even if the recording is never transcribed (plan 07 §3.1). Field names match
/// the sidecar contract in `00-CONTEXT.md`; `whisper::TranscriptDoc` (schema
/// owner) reads this back and read-merge-writes over it once transcription
/// fills in `segments`/`model`/`language`.
#[derive(Serialize, Deserialize)]
struct SidecarChannels {
    mic: bool,
    system: bool,
}

#[derive(Serialize, Deserialize)]
struct MinimalSidecar {
    version: u32,
    audio: String,
    created_at: String,
    duration_ms: u64,
    // Deliberately `""`, not `null`, even though the plan's own §3.1 example
    // shows `null`: `whisper::TranscriptDoc.model`/`.language` are plain
    // `String`, not `Option<String>` (it is that module's schema to define,
    // not this one's). A literal JSON `null` here would fail to deserialize
    // into `TranscriptDoc` the moment `transcribe()` reads this file back,
    // which would silently discard the very marks this write exists to
    // protect. Empty string round-trips through that struct with no such risk.
    model: String,
    language: String,
    channels: SidecarChannels,
    segments: Vec<serde_json::Value>,
    marks: Vec<Mark>,
    summary: Option<serde_json::Value>,
}

/// Sidecar schema version. Kept as its own constant (matching
/// `whisper::DOC_VERSION` in value, not by referencing it) so this module does
/// not need to depend on the macOS-only `whisper` module just to write JSON
/// whose shape happens to match what that module later reads.
const SIDECAR_VERSION: u32 = 1;

/// Writes `<wav_path minus extension>.json`, temp-file-then-rename like every
/// other sidecar writer in this codebase (`config.rs`, `whisper.rs`).
fn write_minimal_sidecar(wav_path: &PathBuf, duration_ms: u64, marks: Vec<Mark>) -> Result<(), String> {
    let paths = RecordingPaths::for_audio(wav_path);
    let doc_path = paths.sidecar("json");
    let doc = MinimalSidecar {
        version: SIDECAR_VERSION,
        audio: wav_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        created_at: chrono::Local::now().to_rfc3339(),
        duration_ms,
        model: String::new(),
        language: String::new(),
        channels: SidecarChannels {
            mic: MIC_ENABLED.load(Ordering::Relaxed),
            system: SYS_ENABLED.load(Ordering::Relaxed),
        },
        segments: Vec::new(),
        marks,
        summary: None,
    };

    let tmp_path = paths.sidecar("json.tmp");
    let json = serde_json::to_string_pretty(&doc)
        .map_err(|err| format!("Could not serialize sidecar: {err}"))?;
    fs::write(&tmp_path, json).map_err(|err| format!("Could not write sidecar: {err}"))?;
    fs::rename(&tmp_path, &doc_path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!("Could not finalize sidecar: {err}")
    })
}

#[tauri::command]
fn mark_moment(app: AppHandle) -> Result<Mark, String> {
    let raw_ms = {
        let recorder_guard = RECORDER
            .lock()
            .map_err(|_| "Recorder state is locked".to_string())?;
        let recorder = recorder_guard
            .as_ref()
            .ok_or_else(|| "Not recording".to_string())?;
        effective_elapsed_ms(recorder.started_at) as u64
    };
    let mark = Mark {
        at_ms: retro_offset(raw_ms),
        label: None,
        image: None,
    };
    if let Ok(mut marks) = MARKS.lock() {
        marks.push(mark.clone());
    }
    let _ = app.emit("mark-added", &mark);
    Ok(mark)
}

/// Takes a screenshot and pins it to the recording's timeline as a mark.
///
/// `Ok(None)` means the user pressed Esc during an interactive selection: not an
/// error, and nothing is written (plan 13 §3.3).
///
/// `async` + `spawn_blocking` because `screencapture -i` blocks until the user
/// finishes dragging — on the main thread that is a frozen window for as long as
/// they take.
#[tauri::command]
async fn capture_screenshot(
    app: AppHandle,
    mode: screenshot::CaptureMode,
) -> Result<Option<Mark>, String> {
    let (audio_path, started_at) = {
        let recorder_guard = RECORDER
            .lock()
            .map_err(|_| "Recorder state is locked".to_string())?;
        let recorder = recorder_guard
            .as_ref()
            .ok_or_else(|| "Not recording".to_string())?;
        (recorder.path.clone(), recorder.started_at)
    };
    let paths = RecordingPaths::for_audio(&audio_path);

    // The clock is read inside `capture`, before it launches anything, and it is
    // the same one `mark_moment` uses — including the reaction-time pullback,
    // for the same reason: people capture the slide a few seconds after the
    // sentence that made them want it.
    let mark = tauri::async_runtime::spawn_blocking(move || {
        screenshot::capture(
            &paths,
            mode,
            &|| retro_offset(effective_elapsed_ms(started_at) as u64),
            &screenshot::ScreenCaptureCli,
        )
    })
    .await
    .map_err(|err| format!("Capture task panicked: {err}"))??;

    // A recording stopped mid-capture has already drained `MARKS`; anything
    // pushed afterwards is dropped by the next `start_recording`, so a late
    // mark can never end up in an unrelated recording's sidecar.
    if let Some(mark) = mark.as_ref() {
        if let Ok(mut marks) = MARKS.lock() {
            marks.push(mark.clone());
        }
        let _ = app.emit("mark-added", mark);
    }
    Ok(mark)
}

/// Rewrites `marks[index].label` in `<path>.json` at the raw JSON level rather
/// than through `whisper::TranscriptDoc`: that struct is owned by the mac-only
/// `whisper` module and this command has no reason to depend on it, or on
/// `TranscriptDoc` covering every field a future sidecar might carry.
#[tauri::command]
fn set_mark_label(path: String, index: usize, label: String) -> Result<(), String> {
    let paths = RecordingPaths::for_audio(&PathBuf::from(path));
    let doc_path = paths.sidecar("json");
    let raw = fs::read_to_string(&doc_path).map_err(|err| format!("Could not read sidecar: {err}"))?;
    let mut value: serde_json::Value =
        serde_json::from_str(&raw).map_err(|err| format!("Sidecar is not valid JSON: {err}"))?;
    apply_mark_label(&mut value, index, &label)?;

    let tmp_path = paths.sidecar("json.tmp");
    let json = serde_json::to_string_pretty(&value)
        .map_err(|err| format!("Could not serialize sidecar: {err}"))?;
    fs::write(&tmp_path, json).map_err(|err| format!("Could not write sidecar: {err}"))?;
    fs::rename(&tmp_path, &doc_path).map_err(|err| {
        let _ = fs::remove_file(&tmp_path);
        format!("Could not finalize sidecar: {err}")
    })
}

/// Pure half of `set_mark_label`, split out so it is testable without a
/// filesystem round trip.
fn apply_mark_label(doc: &mut serde_json::Value, index: usize, label: &str) -> Result<(), String> {
    let marks = doc
        .get_mut("marks")
        .and_then(|m| m.as_array_mut())
        .ok_or_else(|| "Sidecar has no marks array".to_string())?;
    let mark = marks
        .get_mut(index)
        .ok_or_else(|| format!("No mark at index {index}"))?
        .as_object_mut()
        .ok_or_else(|| format!("Mark at index {index} is not an object"))?;
    let trimmed = label.trim();
    let value = if trimmed.is_empty() {
        serde_json::Value::Null
    } else {
        serde_json::Value::String(trimmed.to_string())
    };
    mark.insert("label".to_string(), value);
    Ok(())
}

#[cfg(test)]
mod bookmark_tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-lib-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    // --- retro_offset: the 5s reaction-time pullback (§3.2) -----------------

    #[test]
    fn retro_offset_pulls_a_mark_back_five_seconds() {
        assert_eq!(retro_offset(10_000), 5_000);
    }

    #[test]
    fn retro_offset_clamps_to_zero_instead_of_underflowing() {
        // A mark pressed in the first 5s of a recording must not wrap around
        // to a huge u64 — it should clamp to the very start.
        assert_eq!(retro_offset(3_000), 0);
        assert_eq!(retro_offset(0), 0);
    }

    // --- anchor_marks: mark → segment anchoring (§3.3) ----------------------

    #[test]
    fn a_mark_inside_a_segment_anchors_to_it() {
        let segments = [(0.0, 2.0), (5.0, 8.0), (10.0, 12.0)];
        let marks = [6_000]; // 6s, inside the second segment
        assert_eq!(anchor_marks(&marks, &segments), vec![Some(1)]);
    }

    #[test]
    fn a_mark_in_a_gap_anchors_to_the_nearer_segment_on_either_side() {
        // Gap between segment 0 (ends at 2.0) and segment 1 (starts at 8.0).
        let segments = [(0.0, 2.0), (8.0, 10.0)];
        // 2.5s: 0.5s from the end of segment 0, 5.5s from the start of segment 1.
        assert_eq!(anchor_one(2.5, &segments), Some(0));
        // 7.5s: 5.5s from segment 0, 0.5s from segment 1 — nearer to the next one,
        // not "always pick the next segment" (the alternative the plan rejected).
        assert_eq!(anchor_one(7.5, &segments), Some(1));
    }

    #[test]
    fn a_mark_before_the_first_segment_anchors_to_it() {
        let segments = [(10.0, 12.0), (20.0, 22.0)];
        assert_eq!(anchor_one(1.0, &segments), Some(0));
    }

    #[test]
    fn a_mark_after_the_last_segment_anchors_to_it() {
        let segments = [(10.0, 12.0), (20.0, 22.0)];
        assert_eq!(anchor_one(100.0, &segments), Some(1));
    }

    #[test]
    fn with_no_segments_at_all_every_mark_is_unanchored() {
        // e.g. audio_seconds > 0 but whisper recognized nothing (silence).
        assert_eq!(anchor_marks(&[1_000, 5_000], &[]), vec![None, None]);
    }

    // --- write_minimal_sidecar: draining MARKS at stop_recording (§3.1) -----

    #[test]
    fn stop_recording_sidecar_drains_marks_with_empty_segments() {
        let dir = temp_dir("drain");
        let wav_path = dir.join("rek-20260811-100000.wav");
        let marks = vec![
            Mark { at_ms: 1_000, label: None, image: None },
            Mark { at_ms: 42_000, label: None, image: None },
        ];

        write_minimal_sidecar(&wav_path, 60_000, marks).expect("write sidecar");

        let raw = fs::read_to_string(dir.join("rek-20260811-100000.json")).expect("read back");
        let json: serde_json::Value = serde_json::from_str(&raw).expect("valid json");
        assert_eq!(json["segments"], serde_json::json!([]));
        assert_eq!(json["marks"].as_array().expect("marks array").len(), 2);
        assert_eq!(json["marks"][1]["at_ms"], 42_000);
        assert_eq!(json["duration_ms"], 60_000);
        // Deviation from the plan's literal `null` example: see the comment on
        // `MinimalSidecar` for why these are empty strings, not null.
        assert_eq!(json["model"], "");
        assert_eq!(json["language"], "");
    }

    #[test]
    fn a_sidecar_with_only_marks_and_no_segments_round_trips_through_serde() {
        // The exact shape stop_recording produces when the user never
        // transcribes: this must be readable, not just writable.
        let dir = temp_dir("marks-only-read");
        let wav_path = dir.join("rec.wav");
        write_minimal_sidecar(
            &wav_path,
            15_000,
            vec![Mark { at_ms: 3_000, label: Some("decision".to_string()), image: None }],
        )
        .expect("write");

        let raw = fs::read_to_string(dir.join("rec.json")).expect("read");
        let parsed: MinimalSidecar = serde_json::from_str(&raw).expect("round trip");
        assert!(parsed.segments.is_empty());
        assert_eq!(parsed.marks.len(), 1);
        assert_eq!(parsed.marks[0].label.as_deref(), Some("decision"));
    }

    // --- apply_mark_label: editing a label after the fact (§3.4) ------------

    #[test]
    fn apply_mark_label_sets_the_label_at_the_given_index() {
        let mut doc = serde_json::json!({
            "marks": [
                { "at_ms": 1000, "label": null },
                { "at_ms": 2000, "label": null }
            ]
        });
        apply_mark_label(&mut doc, 1, "key decision").expect("apply");
        assert_eq!(doc["marks"][0]["label"], serde_json::Value::Null);
        assert_eq!(doc["marks"][1]["label"], "key decision");
    }

    #[test]
    fn apply_mark_label_with_blank_text_clears_the_label() {
        let mut doc = serde_json::json!({ "marks": [ { "at_ms": 1000, "label": "old" } ] });
        apply_mark_label(&mut doc, 0, "   ").expect("apply");
        assert_eq!(doc["marks"][0]["label"], serde_json::Value::Null);
    }

    #[test]
    fn apply_mark_label_out_of_range_index_errors_instead_of_panicking() {
        let mut doc = serde_json::json!({ "marks": [] });
        assert!(apply_mark_label(&mut doc, 0, "x").is_err());
    }

    #[test]
    fn apply_mark_label_without_a_marks_array_errors() {
        let mut doc = serde_json::json!({});
        assert!(apply_mark_label(&mut doc, 0, "x").is_err());
    }
}

/// Text shown on the tray tooltip / menu items per state. Centralized so
/// `update_tray_state` and its tests describe the same table.
fn tray_labels(state: TrayState) -> (&'static str, &'static str, &'static str, bool, bool) {
    // (tooltip, record item text, pause item text, pause enabled, mark enabled)
    match state {
        TrayState::Idle => ("Rekk — idle", "● Start Recording", "Pause", false, false),
        TrayState::Recording => ("Rekk — recording", "■ Stop Recording", "Pause", true, true),
        TrayState::Paused => ("Rekk — paused", "■ Stop Recording", "Resume", true, true),
        TrayState::Transcribing => ("Rekk — transcribing…", "● Start Recording", "Pause", false, false),
    }
}

/// Reflects a recording-state transition onto the tray (§3.7) and lets any
/// listening window resync without having invoked the command itself — needed
/// because the tray menu and the global shortcuts call the same Rust functions
/// the UI does, bypassing IPC entirely, so the frontend cannot infer a state
/// change just from its own `invoke()` call resolving.
///
/// Known limitation (documented, not fixed): if a transcription finishes
/// *after* a new recording has already started, this can flip the tray back to
/// `Idle` while a recording is actually in progress — the two transitions are
/// tracked independently, not merged into one state machine. Cosmetic only
/// (tooltip/menu text), so accepted rather than engineered away.
pub(crate) fn update_tray_state(app: &AppHandle, state: TrayState) {
    let (tooltip, record_label, pause_label, pause_enabled, mark_enabled) = tray_labels(state);
    // Invalidated *before* the static icon below is applied, so a frame already
    // in flight cannot land on top of it (plan 14 §3.2).
    let generation = TRAY_ANIM_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if let Some(tray) = TRAY.get() {
        let _ = tray.set_tooltip(Some(tooltip));
    }
    if let Some(item) = TRAY_RECORD_ITEM.get() {
        let _ = item.set_text(record_label);
    }
    if let Some(item) = TRAY_PAUSE_ITEM.get() {
        let _ = item.set_text(pause_label);
        let _ = item.set_enabled(pause_enabled);
    }
    if let Some(item) = TRAY_MARK_ITEM.get() {
        let _ = item.set_enabled(mark_enabled);
    }
    if let Some(items) = TRAY_SHOT_ITEMS.get() {
        for item in items {
            let _ = item.set_enabled(mark_enabled);
        }
    }
    if let (Some(tray), Some(icon)) = (TRAY.get(), tray_icon(state)) {
        let _ = tray.set_icon(Some(icon));
    }
    let state_str = match state {
        TrayState::Idle => "idle",
        TrayState::Recording => "recording",
        TrayState::Paused => "paused",
        TrayState::Transcribing => "transcribing",
    };
    let _ = app.emit("recording-state-changed", state_str);
    start_tray_animation(app, state, generation);
}

// --- Tray waveform animation (plan 14 §3.2) ---------------------------------

/// Slow on purpose. A menu-bar icon that flickers is an irritant; this one only
/// has to be noticeable out of the corner of the eye.
const TRAY_ANIM_INTERVAL: Duration = Duration::from_millis(400);
const TRAY_ANIM_FRAMES: usize = 4;

/// Bumped by every `update_tray_state`. Each animation loop carries the value it
/// was started with and stops as soon as the two differ — which is what keeps
/// `update_tray_state` the only owner of the icon: a loop belonging to a state
/// that is over can never repaint over the icon the new state just set.
static TRAY_ANIM_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Which animation frame `state` shows on `tick`, if any. This is the whole
/// policy, kept pure: only a live recording animates, everything else is a
/// still image.
fn tray_anim_frame(state: TrayState, tick: u64) -> Option<usize> {
    match state {
        TrayState::Recording => Some((tick % TRAY_ANIM_FRAMES as u64) as usize),
        TrayState::Idle | TrayState::Paused | TrayState::Transcribing => None,
    }
}

// Frame 1 is byte-identical to `recording@2x.png` by construction, so the loop
// starts from exactly the icon `update_tray_state` just applied.
#[cfg(target_os = "macos")]
const TRAY_ANIM_ICONS: [&[u8]; TRAY_ANIM_FRAMES] = [
    include_bytes!("../icons/tray/recording-1@2x.png"),
    include_bytes!("../icons/tray/recording-2@2x.png"),
    include_bytes!("../icons/tray/recording-3@2x.png"),
    include_bytes!("../icons/tray/recording-4@2x.png"),
];

#[cfg(target_os = "macos")]
fn tray_anim_icon(frame: usize) -> Option<tauri::image::Image<'static>> {
    let bytes = *TRAY_ANIM_ICONS.get(frame)?;
    tauri::image::Image::from_bytes(bytes).ok()
}

#[cfg(not(target_os = "macos"))]
fn tray_anim_icon(_frame: usize) -> Option<tauri::image::Image<'static>> {
    None
}

/// Starts the waveform loop for `state`, if that state animates at all. The
/// thread lives and dies with the state: nothing keeps ticking while idle.
fn start_tray_animation(app: &AppHandle, state: TrayState, generation: u64) {
    if tray_anim_frame(state, 0).is_none() {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        // Frame 0 is the still icon already on screen, so the loop starts on the
        // next one.
        let mut tick: u64 = 1;
        while TRAY_ANIM_GENERATION.load(Ordering::SeqCst) == generation {
            std::thread::sleep(TRAY_ANIM_INTERVAL);
            let Some(frame) = tray_anim_frame(state, tick) else {
                return;
            };
            tick = tick.wrapping_add(1);
            // Touching AppKit from a worker thread is a source of crashes that
            // never reproduce on demand.
            let _ = app.run_on_main_thread(move || {
                // Re-checked here because the state can change while this closure
                // waits in the main-thread queue, and the icon that state set has
                // to be the one that stays.
                if TRAY_ANIM_GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                if let (Some(tray), Some(icon)) = (TRAY.get(), tray_anim_icon(frame)) {
                    let _ = tray.set_icon(Some(icon));
                }
            });
        }
    });
}

#[cfg(test)]
mod tray_animation_tests {
    use super::*;

    /// Plan 14 §7.3. The animation is a layer on top of the tray state, so the
    /// states that are supposed to sit still must produce no frame at all —
    /// not "the same frame twice".
    #[test]
    fn only_a_live_recording_produces_frames() {
        for tick in 0..8 {
            assert!(tray_anim_frame(TrayState::Recording, tick).is_some());
            assert_eq!(tray_anim_frame(TrayState::Paused, tick), None);
            assert_eq!(tray_anim_frame(TrayState::Idle, tick), None);
            assert_eq!(tray_anim_frame(TrayState::Transcribing, tick), None);
        }
    }

    #[test]
    fn recording_cycles_through_every_frame_in_order() {
        let frames: Vec<usize> = (0..6)
            .map(|tick| tray_anim_frame(TrayState::Recording, tick).unwrap())
            .collect();
        assert_eq!(frames, vec![0, 1, 2, 3, 0, 1]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn every_frame_has_an_icon_and_nothing_beyond_them_does() {
        for frame in 0..TRAY_ANIM_FRAMES {
            assert!(tray_anim_icon(frame).is_some(), "frame {frame} has no icon");
        }
        assert!(tray_anim_icon(TRAY_ANIM_FRAMES).is_none());
    }
}

// Menu-bar icons, one silhouette per state. Generated by
// `scripts/gen-tray-icons.mjs`; edit the spec there, not the PNGs.
//
// The @2x asset is used at every display scale: macOS renders the tray at 22pt
// and downsamples 44px cleanly, whereas the 22px asset would look soft on a
// Retina display.
#[cfg(target_os = "macos")]
const TRAY_ICON_IDLE: &[u8] = include_bytes!("../icons/tray/idle@2x.png");
#[cfg(target_os = "macos")]
const TRAY_ICON_RECORDING: &[u8] = include_bytes!("../icons/tray/recording@2x.png");
#[cfg(target_os = "macos")]
const TRAY_ICON_PAUSED: &[u8] = include_bytes!("../icons/tray/paused@2x.png");
#[cfg(target_os = "macos")]
const TRAY_ICON_TRANSCRIBING: &[u8] = include_bytes!("../icons/tray/transcribing@2x.png");

#[cfg(target_os = "macos")]
fn tray_icon(state: TrayState) -> Option<tauri::image::Image<'static>> {
    let bytes = match state {
        TrayState::Idle => TRAY_ICON_IDLE,
        TrayState::Recording => TRAY_ICON_RECORDING,
        TrayState::Paused => TRAY_ICON_PAUSED,
        TrayState::Transcribing => TRAY_ICON_TRANSCRIBING,
    };
    match tauri::image::Image::from_bytes(bytes) {
        Ok(image) => Some(image),
        Err(err) => {
            // Baked into the binary, so this only fires if a regenerated asset is
            // malformed. Keep the previous icon rather than blanking the tray.
            eprintln!("rekk: could not decode tray icon: {err}");
            None
        }
    }
}

#[cfg(not(target_os = "macos"))]
fn tray_icon(_state: TrayState) -> Option<tauri::image::Image<'static>> {
    None
}

#[derive(Default)]
struct SystemAudioState {
    samples: VecDeque<f32>,
    peak: f32,
    rms: f32,
}

#[derive(Serialize, Clone)]
struct MeterEvent {
    mic_peak: f32,
    mic_rms: f32,
    system_peak: f32,
    system_rms: f32,
    elapsed_ms: u128,
}

#[derive(Serialize)]
struct RecordingStarted {
    path: String,
    sample_rate: u32,
    channels: u16,
    input_device: String,
    system_audio: String,
}

/// Emitted when the input stream dies underneath a running recording, so the UI
/// never shows RECORDING over a file that stopped growing.
#[derive(Serialize, Clone)]
struct RecordingFailed {
    reason: String,
}

#[derive(Serialize)]
struct RecordingStopped {
    path: String,
    duration_ms: u128,
}

struct Recorder {
    path: PathBuf,
    started_at: Instant,
    streams: Vec<Stream>,
    writer: SharedWriter,
    #[cfg(target_os = "macos")]
    system_capture: Option<SystemAudioCapture>,
    #[cfg(target_os = "macos")]
    _aec: SharedAecProcessor,
}

// CPAL's CoreAudio stream contains non-Send callback plumbing, but this app only
// stores it to keep the stream alive and drops it while guarded by RECORDER.
unsafe impl Send for Recorder {}

/// What the capture processor is currently configured for, so the audio callback
/// only reconfigures when the user actually flips the AEC toggle.
#[cfg(target_os = "macos")]
static AEC_APPLIED: AtomicBool = AtomicBool::new(true);

/// Capture-side processing chain applied to the microphone.
///
/// The gain controller is the reason this runs even with echo cancellation off:
/// laptop and headset mics often land far below a usable level, and its adaptive
/// digital stage brings them up with a limiter behind it, rather than a fixed
/// multiplier that would clip the loud parts. `input_volume_controller_enabled`
/// stays off deliberately — it would reach out and change the system's own input
/// volume, which is not this app's to touch.
#[cfg(target_os = "macos")]
fn capture_config(echo_cancel: bool) -> webrtc_audio_processing::Config {
    use webrtc_audio_processing::config::{EchoCanceller, HighPassFilter};
    webrtc_audio_processing::Config {
        echo_canceller: echo_cancel.then(EchoCanceller::default),
        // The crate marks this as strongly recommended alongside echo
        // cancellation, and it removes DC and rumble regardless.
        high_pass_filter: Some(HighPassFilter::default()),
        // Deliberately none: `dsp::AutoGain` does this job downstream. Running
        // both means two adaptive loops in series, each reacting to the other's
        // output, which pumps.
        gain_controller: None,
        ..Default::default()
    }
}

/// Chooses a mic stream config the device will actually accept.
///
/// The sample rate is not negotiable — the AEC and ScreenCaptureKit both run at
/// `TARGET_SAMPLE_RATE`, and the echo canceller needs its capture and render
/// sides sample-aligned. The channel count is: plenty of devices refuse a mono
/// stream, and `write_stereo_samples` already averages however many channels it
/// is handed down to one. Asking for a fixed `channels: 1` is what produced
/// "The requested stream configuration is not supported by the device".
fn pick_mic_config(device: &cpal::Device) -> Result<cpal::StreamConfig, String> {
    let supported: Vec<_> = device
        .supported_input_configs()
        .map_err(|err| format!("Could not query input configs: {err}"))?
        .collect();

    let native = supported.iter().filter(|c| {
        c.min_sample_rate() <= TARGET_SAMPLE_RATE && TARGET_SAMPLE_RATE <= c.max_sample_rate()
    });

    // Fewest channels that works: less downmixing, less data through the callback.
    if let Some(config) = native.min_by_key(|c| c.channels()) {
        return Ok(cpal::StreamConfig {
            channels: config.channels(),
            sample_rate: TARGET_SAMPLE_RATE,
            buffer_size: cpal::BufferSize::Default,
        });
    }

    // No native rate. Bluetooth hands-free devices are pinned to 16 kHz mono and
    // are a perfectly ordinary thing to record with, so take the highest rate
    // that divides the capture rate evenly and upsample the mic in the callback.
    // Only the mic is converted; the system channel keeps its native quality.
    let divisor = supported
        .iter()
        .filter_map(|c| {
            let rate = c.max_sample_rate().min(TARGET_SAMPLE_RATE);
            let usable = rate >= c.min_sample_rate()
                && rate > 0
                && TARGET_SAMPLE_RATE % rate == 0;
            usable.then_some((rate, c.channels()))
        })
        .max_by_key(|(rate, channels)| (*rate, std::cmp::Reverse(*channels)));

    if let Some((rate, channels)) = divisor {
        return Ok(cpal::StreamConfig {
            channels,
            sample_rate: rate,
            buffer_size: cpal::BufferSize::Default,
        });
    }

    // Naming the device and what it does offer beats cpal's generic message.
    let offered: Vec<String> = supported
        .iter()
        .map(|c| {
            format!(
                "{}ch {}-{}Hz",
                c.channels(),
                c.min_sample_rate(),
                c.max_sample_rate()
            )
        })
        .collect();
    Err(format!(
        "Input device does not support {TARGET_SAMPLE_RATE} Hz, which the echo canceller requires. It offers: {}",
        if offered.is_empty() {
            "nothing".to_string()
        } else {
            offered.join(", ")
        }
    ))
}


/// Pushes the configured gains into the atomics the audio callback reads, so a
/// change applies to a recording already in progress.
pub(crate) fn apply_audio_gain(audio: &config::AudioGainConfig) {
    AUTO_GAIN_ENABLED.store(audio.auto, Ordering::Relaxed);
    MIC_GAIN_MB.store((audio.mic_gain_db * 100.0).round() as i32, Ordering::Relaxed);
    SYS_GAIN_MB.store(
        (audio.system_gain_db * 100.0).round() as i32,
        Ordering::Relaxed,
    );
}

/// The gain the automatic loop has settled on, in dB, for the UI to display.
#[tauri::command]
fn current_auto_gain_db() -> f32 {
    AUTO_GAIN_DB.load(Ordering::Relaxed) as f32 / 100.0
}

#[tauri::command]
fn get_audio_gain() -> config::AudioGainConfig {
    config::get().audio
}

#[tauri::command]
fn set_audio_gain(audio: config::AudioGainConfig) -> Result<(), String> {
    config::update_audio_gain(audio.clone())?;
    apply_audio_gain(&audio);
    Ok(())
}

#[tauri::command]
fn get_storage_layout() -> config::StorageConfig {
    config::get().storage
}

#[tauri::command]
fn set_storage_layout(config: config::StorageConfig) -> Result<(), String> {
    config::update_storage(config)
}

#[tauri::command]
fn start_recording(app: AppHandle) -> Result<RecordingStarted, String> {
    // The mic is the one hard requirement: without it there is no recording.
    // System audio degrades to silence on the right channel instead of aborting.
    ensure_microphone_permission()?;
    #[cfg(target_os = "macos")]
    prompt_screen_capture_permission();

    let mut recorder = RECORDER
        .lock()
        .map_err(|_| "Recorder state is locked".to_string())?;

    if recorder.is_some() {
        return Err("Recording is already running".to_string());
    }

    PAUSED.store(false, Ordering::Relaxed);
    PAUSED_OFFSET_MS.store(0, Ordering::Relaxed);
    PAUSED_BEGAN_AT_MS.store(0, Ordering::Relaxed);
    if let Ok(mut marks) = MARKS.lock() {
        marks.clear();
    }
    reset_idle_state();
    apply_idle_config(&config::get().idle_reminder);

    #[cfg(target_os = "macos")]
    let aec_processor: SharedAecProcessor = {
        use webrtc_audio_processing::Processor;
        let processor = Processor::new(TARGET_SAMPLE_RATE)
            .map_err(|err| format!("Could not initialize AEC processor: {err}"))?;
        processor.set_config(capture_config(AEC_ENABLED.load(Ordering::Relaxed)));
        AEC_APPLIED.store(AEC_ENABLED.load(Ordering::Relaxed), Ordering::Relaxed);
        Arc::new(processor)
    };
    #[cfg(target_os = "macos")]
    let mic_buf: SharedMicBuf = Arc::new(Mutex::new(VecDeque::with_capacity(
        AEC_FRAME_SIZE * 4,
    )));

    let host = cpal::default_host();
    let mic_device = host
        .default_input_device()
        .ok_or_else(|| "No default input device found".to_string())?;
    let input_device = mic_device
        .name()
        .unwrap_or_else(|_| "Unknown input device".to_string());
    let mic_default_config = mic_device
        .default_input_config()
        .map_err(|err| format!("Could not read default input config: {err}"))?;

    let mic_stream_config = pick_mic_config(&mic_device)?;

    let rec_paths = new_recording_paths()?;
    let path = rec_paths.audio_wav();
    // Stereo, but not for stereo imaging: L is the mic and R is the system audio,
    // kept apart so each can be transcribed on its own and attributed to a speaker.
    // Mixing them here would be irreversible.
    let spec = hound::WavSpec {
        channels: STORAGE_CHANNELS,
        sample_rate: STORAGE_SAMPLE_RATE,
        bits_per_sample: STORAGE_BITS_PER_SAMPLE,
        sample_format: hound::SampleFormat::Int,
    };
    let writer = hound::WavWriter::create(&path, spec).map_err(|err| {
        rec_paths.discard_if_unused();
        format!("Could not create WAV file: {err}")
    })?;
    let writer: SharedWriter = Arc::new(Mutex::new(Some(writer)));
    let system_audio: SharedSystemAudio = Arc::new(Mutex::new(SystemAudioState {
        samples: VecDeque::with_capacity(TARGET_SAMPLE_RATE as usize * 2),
        peak: 0.0,
        rms: 0.0,
    }));
    let started_at = Instant::now();

    let mic_stream = match mic_default_config.sample_format() {
        SampleFormat::F32 => build_mic_stream::<f32>(
            &mic_device,
            &mic_stream_config,
            writer.clone(),
            system_audio.clone(),
            app.clone(),
            started_at,
            #[cfg(target_os = "macos")]
            aec_processor.clone(),
            #[cfg(target_os = "macos")]
            mic_buf.clone(),
        ),
        SampleFormat::I16 => build_mic_stream::<i16>(
            &mic_device,
            &mic_stream_config,
            writer.clone(),
            system_audio.clone(),
            app.clone(),
            started_at,
            #[cfg(target_os = "macos")]
            aec_processor.clone(),
            #[cfg(target_os = "macos")]
            mic_buf.clone(),
        ),
        SampleFormat::U16 => build_mic_stream::<u16>(
            &mic_device,
            &mic_stream_config,
            writer.clone(),
            system_audio.clone(),
            app.clone(),
            started_at,
            #[cfg(target_os = "macos")]
            aec_processor.clone(),
            #[cfg(target_os = "macos")]
            mic_buf.clone(),
        ),
        sample_format => Err(format!("Unsupported sample format: {sample_format:?}")),
    }?;

    let system_audio_status;
    #[cfg(target_os = "macos")]
    let system_capture = match SystemAudioCapture::start(
        TARGET_SAMPLE_RATE,
        system_audio.clone(),
        app.clone(),
        started_at,
        aec_processor.clone(),
    ) {
        Ok(capture) => {
            note_system_audio_result(true);
            system_audio_status = "ScreenCaptureKit @ 48 kHz".to_string();
            Some(capture)
        }
        Err(err) => {
            note_system_audio_result(false);
            system_audio_status = format!("System audio unavailable: {err}");
            None
        }
    };
    #[cfg(not(target_os = "macos"))]
    {
        system_audio_status = "System audio capture only available on macOS".to_string();
    }

    mic_stream
        .play()
        .map_err(|err| format!("Could not start input stream: {err}"))?;
    let streams = vec![mic_stream];

    *recorder = Some(Recorder {
        path: path.clone(),
        started_at,
        streams,
        writer,
        #[cfg(target_os = "macos")]
        system_capture,
        #[cfg(target_os = "macos")]
        _aec: aec_processor,
    });
    drop(recorder);
    update_tray_state(&app, TrayState::Recording);

    Ok(RecordingStarted {
        path: path.to_string_lossy().to_string(),
        sample_rate: STORAGE_SAMPLE_RATE,
        channels: spec.channels,
        input_device,
        system_audio: system_audio_status,
    })
}

#[tauri::command]
fn stop_recording(app: AppHandle) -> Result<RecordingStopped, String> {
    let recorder = RECORDER
        .lock()
        .map_err(|_| "Recorder state is locked".to_string())?
        .take();
    let recorder = recorder.ok_or_else(|| "No recording is running".to_string())?;

    let duration_ms = effective_elapsed_ms(recorder.started_at);
    PAUSED.store(false, Ordering::Relaxed);
    PAUSED_OFFSET_MS.store(0, Ordering::Relaxed);
    PAUSED_BEGAN_AT_MS.store(0, Ordering::Relaxed);
    reset_idle_state();

    #[cfg(target_os = "macos")]
    if let Some(capture) = recorder.system_capture {
        let _ = capture.stop();
    }
    drop(recorder.streams);

    let mut writer = recorder
        .writer
        .lock()
        .map_err(|_| "Recorder writer is locked".to_string())?;
    if let Some(writer) = writer.take() {
        writer
            .finalize()
            .map_err(|err| format!("Could not finalize WAV file: {err}"))?;
    }
    drop(writer);

    // Drained unconditionally, even with zero marks: a fresh sidecar with an
    // empty `marks[]` is harmless, and doing it only when marks exist would
    // mean two different code paths to keep in sync instead of one.
    let marks = MARKS.lock().map(|mut m| std::mem::take(&mut *m)).unwrap_or_default();
    // Cloned before the move into `write_minimal_sidecar`: the webhook job (if
    // any fires) needs its own copy, not a reference into a value handed off below.
    let marks_for_webhook: Vec<serde_json::Value> = marks
        .iter()
        .map(|m| serde_json::to_value(m).unwrap_or(serde_json::Value::Null))
        .collect();
    if let Err(err) = write_minimal_sidecar(&recorder.path, duration_ms as u64, marks) {
        // The .wav already finalized above is the durable artifact; a sidecar
        // write failure must not fail the whole stop.
        eprintln!("rekk: {err}");
    }
    update_tray_state(&app, TrayState::Idle);

    // No transcript exists at this point (that only happens on-demand via
    // `transcribe_recording`), so this job only ever carries raw metadata —
    // see `05-webhook-on-finish.md` §3.2 for why `transcript_done` is the
    // default trigger instead.
    webhook::enqueue_if_enabled(
        webhook::WebhookEvent::RecordingStopped,
        &recorder.path,
        webhook::RecordingMeta {
            audio: recorder
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default(),
            created_at: chrono::Local::now().to_rfc3339(),
            duration_ms: duration_ms as u64,
            model: None,
            language: None,
            channels: webhook::ChannelsMeta {
                mic: MIC_ENABLED.load(Ordering::Relaxed),
                system: SYS_ENABLED.load(Ordering::Relaxed),
            },
            text: None,
            segments: Vec::new(),
            marks: marks_for_webhook,
        },
    );

    // Last, and on its own thread: encoding a long recording takes seconds, and
    // this command runs on the IPC dispatch thread. The frontend waits for
    // `encode-done` before it does anything with the file (see App.tsx), so it
    // never holds a path that is about to be replaced.
    encode::spawn_conversion(app.clone(), recorder.path.clone());

    Ok(RecordingStopped {
        path: recorder.path.to_string_lossy().to_string(),
        duration_ms,
    })
}

#[tauri::command]
fn pause_recording(app: AppHandle) -> Result<(), String> {
    let recorder_guard = RECORDER
        .lock()
        .map_err(|_| "Recorder state is locked".to_string())?;
    let recorder = recorder_guard
        .as_ref()
        .ok_or_else(|| "No recording is running".to_string())?;
    if PAUSED.load(Ordering::Relaxed) {
        return Ok(());
    }
    let now_ms = recorder.started_at.elapsed().as_millis() as u64;
    PAUSED_BEGAN_AT_MS.store(now_ms, Ordering::Relaxed);
    PAUSED.store(true, Ordering::Relaxed);
    drop(recorder_guard);
    update_tray_state(&app, TrayState::Paused);
    Ok(())
}

#[tauri::command]
fn resume_recording(app: AppHandle) -> Result<(), String> {
    let recorder_guard = RECORDER
        .lock()
        .map_err(|_| "Recorder state is locked".to_string())?;
    let recorder = recorder_guard
        .as_ref()
        .ok_or_else(|| "No recording is running".to_string())?;
    if !PAUSED.load(Ordering::Relaxed) {
        return Ok(());
    }
    let now_ms = recorder.started_at.elapsed().as_millis() as u64;
    let began = PAUSED_BEGAN_AT_MS.load(Ordering::Relaxed);
    let delta = now_ms.saturating_sub(began);
    PAUSED_OFFSET_MS.fetch_add(delta, Ordering::Relaxed);
    PAUSED.store(false, Ordering::Relaxed);
    drop(recorder_guard);
    update_tray_state(&app, TrayState::Recording);
    Ok(())
}

#[tauri::command]
fn set_mix_gates(mic: bool, system: bool) {
    MIC_ENABLED.store(mic, Ordering::Relaxed);
    SYS_ENABLED.store(system, Ordering::Relaxed);
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn set_aec_enabled(enabled: bool) {
    AEC_ENABLED.store(enabled, Ordering::Relaxed);
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn set_aec_enabled(_enabled: bool) {}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn transcribe_recording(
    app: AppHandle,
    path: String,
    model: Option<String>,
    language: Option<String>,
    attribute_speakers: Option<bool>,
) -> Result<whisper::TranscriptResult, String> {
    let audio_path = PathBuf::from(&path);
    if !audio_path.exists() {
        return Err("Audio file does not exist".to_string());
    }
    let model_id = model.unwrap_or_else(|| "small".to_string());
    let lang = language.unwrap_or_else(|| "auto".to_string());
    // Default on: attribution is the reason the recorder writes two channels.
    // It costs a second decode pass, so the UI can turn it off.
    let attribute = attribute_speakers.unwrap_or(true);

    // whisper.cpp inference is heavy CPU/GPU work; running it on the Tauri
    // async runtime would block IPC dispatch and trigger the macOS beachball.
    // Offload to a dedicated blocking thread so events keep flowing.
    tauri::async_runtime::spawn_blocking(move || {
        whisper::transcribe(&app, &audio_path, &model_id, &lang, attribute)
    })
    .await
    .map_err(|err| format!("Transcribe task panicked: {err}"))?
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn transcribe_recording(
    _app: AppHandle,
    _path: String,
    _model: Option<String>,
    _language: Option<String>,
    _attribute_speakers: Option<bool>,
) -> Result<(), String> {
    Err("Transcription is only available on macOS in this build".to_string())
}

/// Imports an external audio/video file: decodes it (via AVFoundation, see
/// `import.rs`) into a fresh mono/48kHz/16-bit WAV inside `recording_dir()`,
/// writes its sidecar, and returns the same `RecordingEntry` shape
/// `list_recordings` would produce for it on the next refresh (plan 08 §5.1).
/// The original file at `source_path` is never modified or moved.
#[cfg(target_os = "macos")]
#[tauri::command]
async fn import_recording(app: AppHandle, source_path: String) -> Result<RecordingEntry, String> {
    let source = PathBuf::from(&source_path);
    let dest_paths = import_dest_paths()?;
    let dest = dest_paths.audio_wav();

    // Same pattern as transcribe_recording: AVAssetReader's read loop is
    // synchronous and can run for as long as the source file's duration, so
    // it must not block the Tauri IPC dispatch thread.
    let app_for_decode = app.clone();
    let dest_for_decode = dest.clone();
    let source_for_decode = source.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        import::decode_to_wav(&app_for_decode, &source_for_decode, &dest_for_decode)
    })
    .await
    .map_err(|err| format!("Import task panicked: {err}"))?;

    let meta = match result {
        Ok(meta) => meta,
        Err(message) => {
            // Nothing was written, so take the folder back rather than leave an
            // empty one in the Finder for an import that never happened.
            dest_paths.discard_if_unused();
            let _ = app.emit(
                "import-failed",
                serde_json::json!({ "source_path": source_path, "message": message }),
            );
            return Err(message);
        }
    };

    // Converted inline, unlike a recording's: this command already runs off the
    // IPC thread, and finishing here means the `RecordingEntry` handed back to
    // the frontend already names the final file.
    let dest = match encode::convert_wav_to_flac(&dest) {
        Ok(done) => done.flac,
        Err(err) => {
            // The decoded WAV is intact and perfectly usable; leaving it
            // uncompressed beats failing an otherwise successful import.
            eprintln!("rekk: import stays WAV, FLAC encoding failed: {err}");
            dest
        }
    };

    let import_info = whisper::ImportInfo {
        original_name: meta.original_name.clone(),
        original_path: meta.original_path.clone(),
        original_format: meta.original_format.clone(),
        imported_at: chrono::Local::now().to_rfc3339(),
    };
    if let Err(err) = whisper::write_import_sidecar(&dest, meta.duration_ms, import_info) {
        // The WAV is already valid and on disk; a sidecar write failure
        // should not make the whole import disappear, same trade-off
        // `whisper::transcribe` makes for its own sidecar write.
        eprintln!("rekk: {err}");
    }

    let entry_meta = fs::metadata(&dest).map_err(|err| format!("Could not read imported file: {err}"))?;
    let entry = recording_entry_from_meta(dest.clone(), entry_meta);

    let _ = app.emit(
        "import-done",
        serde_json::json!({
            "source_path": source_path,
            "path": entry.path,
            "duration_ms": meta.duration_ms,
        }),
    );

    Ok(entry)
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn import_recording(_app: AppHandle, _source_path: String) -> Result<(), String> {
    Err("Importing external audio is only available on macOS in this build".to_string())
}


/// Asks a running transcription to stop. Nothing is written when it does.
#[cfg(target_os = "macos")]
#[tauri::command]
fn cancel_transcribe() {
    whisper::cancel_transcribe();
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn cancel_transcribe() {}

#[cfg(target_os = "macos")]
#[tauri::command]
fn available_models() -> Result<Vec<whisper::ModelStatus>, String> {
    whisper::model_statuses()
}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn download_model(app: AppHandle, model_id: String) -> Result<(), String> {
    // Tauri runs sync commands on the main thread, and this one blocks for the
    // length of a multi-hundred-megabyte download — the whole window would be
    // frozen until it finished. Same offload as `transcribe_recording`.
    tauri::async_runtime::spawn_blocking(move || whisper::download_model(&app, &model_id))
        .await
        .map_err(|err| format!("Download task panicked: {err}"))?
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn cancel_model_download() {
    whisper::cancel_download();
}

/// Deletes a model from disk and, when it was the active one, repoints the
/// config at something that still exists. Async for the same reason as
/// `download_model`: `remove_file` on a 3 GB file is a synchronous filesystem
/// round trip, and the config rewrite that follows is another.
#[cfg(target_os = "macos")]
#[tauri::command]
async fn delete_model(model_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        whisper::delete_model(&model_id)?;
        // Leaving `whisper.model` on a file that is gone would only surface at
        // the next transcription, as an error naming a model the user already
        // knows they deleted (plan 10 §3.1).
        if config::get().whisper.model == model_id {
            let remaining = whisper::model_statuses().unwrap_or_default();
            config::set_active_model(whisper::fallback_model(&remaining))?;
        }
        Ok(())
    })
    .await
    .map_err(|err| format!("Delete task panicked: {err}"))?
}

/// Copies a `.bin` the user picked into the models dir. Async because the copy
/// moves up to a few GB.
#[cfg(target_os = "macos")]
#[tauri::command]
async fn import_model(source_path: String) -> Result<whisper::ModelStatus, String> {
    tauri::async_runtime::spawn_blocking(move || whisper::import_model(&PathBuf::from(source_path)))
        .await
        .map_err(|err| format!("Import model task panicked: {err}"))?
}

#[cfg(target_os = "macos")]
fn run_tccutil_reset() {
    // Resets TCC entries for our bundle id so that stale "phantom" toggles
    // (from previous rebuilds with different code signatures) don't block us.
    // tccutil reset does NOT require privileges when resetting your own bundle id.
    let services = ["ScreenCapture", "Microphone"];
    for svc in services {
        let _ = Command::new("tccutil")
            .args(["reset", svc, APP_BUNDLE_ID])
            .output();
    }
}

const APP_BUNDLE_ID: &str = "io.dbr.rekk";

#[cfg(target_os = "macos")]
#[tauri::command]
fn reset_permissions() -> Result<(), String> {
    run_tccutil_reset();
    Ok(())
}

#[tauri::command]
fn restart_app(app: AppHandle) {
    // macOS caches TCC permission state for the lifetime of the process, so
    // after tccutil reset the running app still reports the old state.
    // Restart is the only way to read a fresh state from the kernel.
    app.restart();
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn request_mic_permission() -> Result<String, String> {
    // Triggers the AVCaptureDevice permission flow. If macOS has already
    // recorded a decision (Authorized / Denied) this just returns it; only on
    // NotDetermined does the OS show the system prompt.
    let outcome = match ensure_microphone_permission() {
        Ok(()) => "authorized".to_string(),
        Err(err) => format!("denied: {err}"),
    };
    Ok(outcome)
}

#[cfg(target_os = "macos")]
#[tauri::command]
async fn request_screen_permission(app: AppHandle) -> Result<String, String> {
    // CGRequestScreenCaptureAccess shows the system prompt only the first time.
    // If the user previously denied, returns false silently; in that case the
    // user must toggle the entry under System Settings (use open_privacy_settings).
    prompt_screen_capture_permission();

    // Opening a real stream is the only way to learn whether the audio-only
    // sub-permission is in effect — no API reports it. Runs off the command
    // thread because it blocks: ScreenCaptureKit's content query is synchronous
    // and the probe has to stay open long enough to be meaningful.
    tauri::async_runtime::spawn_blocking(move || {
        use webrtc_audio_processing::Processor;
        let aec: SharedAecProcessor = Arc::new(
            Processor::new(TARGET_SAMPLE_RATE)
                .map_err(|err| format!("Could not initialize AEC processor: {err}"))?,
        );
        let sink: SharedSystemAudio = Arc::new(Mutex::new(SystemAudioState::default()));
        let capture = match SystemAudioCapture::start(
            TARGET_SAMPLE_RATE,
            sink.clone(),
            app,
            Instant::now(),
            aec,
        ) {
            Ok(capture) => capture,
            Err(err) => {
                note_system_audio_result(false);
                return Err(format!("System audio capture failed: {err}"));
            }
        };

        // `start_capture` returns before the stream is actually running, and
        // stopping one that has not started yet raises an Objective-C exception
        // — which aborts the process rather than surfacing as an Err. Give it
        // the same lifecycle a real recording has.
        std::thread::sleep(Duration::from_millis(600));
        let got_samples = sink.lock().map(|s| !s.samples.is_empty()).unwrap_or(false);
        let _ = capture.stop();

        // Starting the stream is what proves access; silence just means nothing
        // was playing, so it must not read as a failure.
        note_system_audio_result(true);
        let status = screen_permission_string();
        Ok(if got_samples {
            status
        } else {
            format!("{status} · no audio playing")
        })
    })
    .await
    .map_err(|err| format!("Probe task panicked: {err}"))?
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn open_privacy_settings(panel: String) -> Result<(), String> {
    let url = match panel.as_str() {
        "screen" => "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture",
        "microphone" => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        }
        other => return Err(format!("Unknown privacy panel: {other}")),
    };
    Command::new("open")
        .arg(url)
        .spawn()
        .map_err(|err| format!("Could not open System Settings: {err}"))?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn setup_status() -> Result<SetupStatus, String> {
    Ok(SetupStatus {
        mic_permission: mic_permission_string(),
        screen_permission: screen_permission_string(),
        models_dir: whisper::models_dir()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
        models: whisper::model_statuses().unwrap_or_default(),
        capture_sample_rate: TARGET_SAMPLE_RATE,
        storage_sample_rate: STORAGE_SAMPLE_RATE,
        storage_channels: STORAGE_CHANNELS,
        storage_bits_per_sample: STORAGE_BITS_PER_SAMPLE,
    })
}

#[cfg(target_os = "macos")]
#[derive(Serialize)]
struct SetupStatus {
    mic_permission: String,
    screen_permission: String,
    models_dir: String,
    models: Vec<whisper::ModelStatus>,
    /// What is captured, and what a recording is actually written as. The UI
    /// shows these on the LCD and in the footer; sending them from here is what
    /// keeps those labels from going stale the next time the format changes.
    capture_sample_rate: u32,
    storage_sample_rate: u32,
    storage_channels: u16,
    storage_bits_per_sample: u16,
}

#[cfg(target_os = "macos")]
fn mic_permission_string() -> String {
    let media_type = match unsafe { AVMediaTypeAudio } {
        Some(t) => t,
        None => return "unknown".to_string(),
    };
    match unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) } {
        AVAuthorizationStatus::Authorized => "authorized".to_string(),
        AVAuthorizationStatus::Denied => "denied".to_string(),
        AVAuthorizationStatus::Restricted => "restricted".to_string(),
        AVAuthorizationStatus::NotDetermined => "not_determined".to_string(),
        _ => "unknown".to_string(),
    }
}

#[cfg(target_os = "macos")]
/// Ground truth about system-audio capture, learned by actually starting a
/// stream. 0 = never attempted, 1 = worked, 2 = failed.
#[cfg(target_os = "macos")]
static SYSTEM_AUDIO_OBSERVED: AtomicU8 = AtomicU8::new(0);

#[cfg(target_os = "macos")]
pub(crate) fn note_system_audio_result(ok: bool) {
    SYSTEM_AUDIO_OBSERVED.store(if ok { 1 } else { 2 }, Ordering::Relaxed);
}

/// Reports whether system audio can actually be captured.
///
/// Full Screen Recording is **mandatory**, not merely the easy path: the first
/// thing `SystemAudioCapture::start` does is call `SCShareableContent`, which
/// enumerates displays and windows and is exactly the call that triggers the
/// screen-recording prompt. macOS 14.4's "System Audio Recording Only"
/// sub-permission does not cover it — that grant is for the Core Audio process
/// tap API, which this app does not use yet.
///
/// A real capture attempt still overrides the preflight when it disagrees: the
/// preflight can report authorized while the stream fails for other reasons.
#[cfg(target_os = "macos")]
fn screen_permission_string() -> String {
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    match SYSTEM_AUDIO_OBSERVED.load(Ordering::Relaxed) {
        1 => "authorized".to_string(),
        2 => "denied".to_string(),
        _ => if unsafe { CGPreflightScreenCaptureAccess() } {
            "authorized"
        } else {
            "denied"
        }
        .to_string(),
    }
}

fn build_mic_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    writer: SharedWriter,
    system_audio: SharedSystemAudio,
    app: AppHandle,
    started_at: Instant,
    #[cfg(target_os = "macos")] aec_processor: SharedAecProcessor,
    #[cfg(target_os = "macos")] mic_buf: SharedMicBuf,
) -> Result<Stream, String>
where
    T: Sample + SizedSample,
    i16: FromSample<T>,
    f32: FromSample<T>,
{
    let channels = config.channels as usize;
    let mut last_emit = Instant::now();
    // Frames not yet worth a whole millisecond, carried into the next block so
    // the silence counter cannot drift on a device whose block size is not a
    // multiple of the sample rate / 1000.
    let mut idle_frame_carry: u64 = 0;
    // Owned by the callback closure rather than by `Recorder`: the filter state
    // has to be reachable from the audio thread without taking the RECORDER
    // lock, which `stop_recording` holds while it tears this stream down.
    let mut decimators = StorageDecimators::for_device_rate(config.sample_rate);
    let err_app = app.clone();

    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                let levels = write_stereo_samples(
                    data,
                    channels,
                    &writer,
                    &system_audio,
                    &mut decimators,
                    #[cfg(target_os = "macos")]
                    &aec_processor,
                    #[cfg(target_os = "macos")]
                    &mic_buf,
                );

                let elapsed_ms = effective_elapsed_ms(started_at);

                idle_frame_carry += levels.frames as u64;
                let dt_ms = idle_frame_carry * 1_000 / TARGET_SAMPLE_RATE as u64;
                idle_frame_carry -= dt_ms * TARGET_SAMPLE_RATE as u64 / 1_000;
                note_idle_block(
                    &app,
                    &levels,
                    PAUSED.load(Ordering::Relaxed),
                    dt_ms,
                    elapsed_ms,
                );

                if last_emit.elapsed() >= Duration::from_millis(33) {
                    let _ = app.emit(
                        "audio-meter",
                        MeterEvent {
                            mic_peak: levels.mic_peak,
                            mic_rms: levels.mic_rms,
                            system_peak: levels.system_peak,
                            system_rms: levels.system_rms,
                            elapsed_ms,
                        },
                    );
                    last_emit = Instant::now();
                }
            },
            move |err| {
                // CoreAudio kills the stream when the input device disappears —
                // unplugging headphones, a Bluetooth device dropping. Printing to
                // stderr left the UI showing RECORDING over a file that had
                // stopped growing, which is the worst possible outcome. Tell the
                // frontend so it can surface it and stop cleanly; stopping from
                // this callback would mean taking the recorder lock on the audio
                // thread.
                eprintln!("Audio input stream error: {err}");
                let _ = err_app.emit(
                    "recording-failed",
                    RecordingFailed {
                        reason: err.to_string(),
                    },
                );
            },
            None,
        )
        .map_err(|err| format!("Could not build input stream: {err}"))
}

/// Per-channel `TARGET_SAMPLE_RATE` → `STORAGE_SAMPLE_RATE` state.
///
/// One filter per channel, both persistent across callback blocks: restarting
/// the delay line every block would put a click at every boundary, and the two
/// channels must stay sample-aligned or speaker attribution drifts.
pub(crate) struct StorageDecimators {
    mic: dsp::FirDecimator,
    system: dsp::FirDecimator,
    mic_out: Vec<f32>,
    system_out: Vec<f32>,
    /// Present only when the device cannot run at `TARGET_SAMPLE_RATE` and the
    /// mic has to be brought up to it before the echo canceller sees it.
    mic_upsampler: Option<dsp::FirInterpolator>,
    mic_up_out: Vec<f32>,
    auto_gain: dsp::AutoGain,
}

impl StorageDecimators {
    pub(crate) fn for_device_rate(device_rate: u32) -> Self {
        let mic_upsampler = (device_rate != TARGET_SAMPLE_RATE && device_rate > 0)
            .then(|| {
                dsp::FirInterpolator::new(
                    (TARGET_SAMPLE_RATE / device_rate) as usize,
                    device_rate,
                )
            });
        Self {
            mic: dsp::FirDecimator::storage(TARGET_SAMPLE_RATE, STORAGE_SAMPLE_RATE),
            system: dsp::FirDecimator::storage(TARGET_SAMPLE_RATE, STORAGE_SAMPLE_RATE),
            mic_out: Vec::new(),
            system_out: Vec::new(),
            mic_upsampler,
            mic_up_out: Vec::new(),
            auto_gain: dsp::AutoGain::default(),
        }
    }

    pub(crate) fn last_blocks(&self) -> (&[f32], &[f32]) {
        (&self.mic_out, &self.system_out)
    }

    /// Makeup gain for the block just decimated: chosen automatically when the
    /// user has not overridden it, otherwise the manual value passed in.
    pub(crate) fn auto_mic_gain(&mut self, manual: f32) -> f32 {
        if !AUTO_GAIN_ENABLED.load(Ordering::Relaxed) {
            return manual;
        }
        let dt = self.mic_out.len() as f32 / STORAGE_SAMPLE_RATE as f32;
        let gain = self.auto_gain.process(&self.mic_out, dt);
        AUTO_GAIN_DB.store((self.auto_gain.gain_db() * 100.0) as i32, Ordering::Relaxed);
        gain
    }

    /// Brings a block of mic samples up to `TARGET_SAMPLE_RATE`, or passes it
    /// through untouched when the device already runs there.
    pub(crate) fn upsample_mic<'a>(&'a mut self, mic: &'a [f32]) -> &'a [f32] {
        match self.mic_upsampler.as_mut() {
            Some(up) => {
                self.mic_up_out.clear();
                up.process(mic, &mut self.mic_up_out);
                &self.mic_up_out
            }
            None => mic,
        }
    }

    /// Decimates both channels of one block. The buffers are members so the
    /// audio callback does not allocate once the first block has sized them.
    fn run(&mut self, mic: &[f32], system: &[f32]) -> (&[f32], &[f32]) {
        self.mic_out.clear();
        self.system_out.clear();
        self.mic.process(mic, &mut self.mic_out);
        self.system.process(system, &mut self.system_out);
        (&self.mic_out, &self.system_out)
    }
}

/// What one callback block was worth, for the two consumers of the audio path.
///
/// The four metered values keep coming off the *processed* mic, which is what
/// the UI should show. `raw_*` are a separate signal for a separate purpose: the
/// silence detector, which has to look at the input before the adaptive gain
/// controller inflates room tone (plan 11 §3.1).
#[derive(Debug, Clone, Copy, Default)]
struct BlockLevels {
    mic_peak: f32,
    mic_rms: f32,
    system_peak: f32,
    system_rms: f32,
    raw_mic_rms: f32,
    raw_system_rms: f32,
    /// Mic frames in this block at `TARGET_SAMPLE_RATE`. The detector counts
    /// captured audio rather than wall-clock time, so a stalled callback cannot
    /// age it forward.
    frames: usize,
}

fn write_stereo_samples<T>(
    data: &[T],
    channels: usize,
    writer: &SharedWriter,
    system_audio: &SharedSystemAudio,
    decimators: &mut StorageDecimators,
    #[cfg(target_os = "macos")] aec_processor: &SharedAecProcessor,
    #[cfg(target_os = "macos")] mic_buf: &SharedMicBuf,
) -> BlockLevels
where
    T: Sample,
    f32: FromSample<T>,
{
    let mut raw_mic: Vec<f32> = Vec::with_capacity(data.len() / channels.max(1));
    for frame in data.chunks(channels.max(1)) {
        let m = frame
            .iter()
            .map(|sample| sample.to_sample::<f32>())
            .sum::<f32>()
            / frame.len().max(1) as f32;
        raw_mic.push(m);
    }

    // Everything downstream — the echo canceller, the storage decimator, the
    // pairing with system audio — assumes TARGET_SAMPLE_RATE. A device locked to
    // a lower rate is converted here, once, before any of it.
    let raw_mic: Vec<f32> = decimators.upsample_mic(&raw_mic).to_vec();

    let latest_system_peak;
    let latest_system_rms;
    {
        let state = system_audio.lock().ok();
        latest_system_peak = state.as_ref().map(|s| s.peak).unwrap_or(0.0);
        latest_system_rms = state.as_ref().map(|s| s.rms).unwrap_or(0.0);
    }

    // Unity gain: the 0.72 this used to apply was headroom against clipping when the
    // two sources were summed into one channel. They now land on channels of their
    // own, where a source already in [-1, 1] cannot clip, so attenuating would only
    // cost ~3 dB of dynamic range on every recording.
    // Makeup gain on top of whatever the capture processor already did. Measured
    // on real recordings, speech was landing around -23 dBFS peak where it wants
    // to be nearer -9, and the adaptive controller alone did not close that gap.
    let mic_mute = if MIC_ENABLED.load(Ordering::Relaxed) {
        1.0
    } else {
        0.0
    };
    let mic_gain = gain_from_millibels(MIC_GAIN_MB.load(Ordering::Relaxed));
    let sys_gain = if SYS_ENABLED.load(Ordering::Relaxed) {
        gain_from_millibels(SYS_GAIN_MB.load(Ordering::Relaxed))
    } else {
        0.0
    };
    let paused = PAUSED.load(Ordering::Relaxed);

    #[cfg(target_os = "macos")]
    let aec_on = AEC_ENABLED.load(Ordering::Relaxed);

    // Accumulate mic samples and process in 10ms blocks for AEC.
    #[cfg(target_os = "macos")]
    {
        let mut buf = match mic_buf.lock() {
            Ok(b) => b,
            Err(_) => {
                return BlockLevels {
                    system_peak: latest_system_peak,
                    system_rms: latest_system_rms,
                    ..BlockLevels::default()
                }
            }
        };
        buf.extend(raw_mic.iter().copied());

        let mut processed_mic: Vec<f32> = Vec::new();
        let mut consumed_sys: Vec<f32> = Vec::new();

        while buf.len() >= AEC_FRAME_SIZE {
            let mut mic_block: Vec<f32> = buf.drain(..AEC_FRAME_SIZE).collect();

            // Pull a matching block of system samples from the ring buffer.
            let mut sys_block: Vec<f32> = Vec::with_capacity(AEC_FRAME_SIZE);
            if let Ok(mut state) = system_audio.lock() {
                for _ in 0..AEC_FRAME_SIZE {
                    sys_block.push(state.samples.pop_front().unwrap_or(0.0));
                }
            } else {
                sys_block.resize(AEC_FRAME_SIZE, 0.0);
            }

            // Runs whichever way the AEC toggle is set: the same pass carries the
            // gain controller and high-pass filter, which the user wants either
            // way. Only the echo canceller itself follows the toggle, and
            // reconfiguring happens once per change, not per frame.
            if !paused {
                if aec_on != AEC_APPLIED.load(Ordering::Relaxed) {
                    aec_processor.set_config(capture_config(aec_on));
                    AEC_APPLIED.store(aec_on, Ordering::Relaxed);
                }
                let mut frame: Vec<Vec<f32>> = vec![std::mem::take(&mut mic_block)];
                if aec_processor.process_capture_frame(&mut frame).is_ok() {
                    mic_block = frame.into_iter().next().unwrap_or_default();
                    if mic_block.len() != AEC_FRAME_SIZE {
                        mic_block.resize(AEC_FRAME_SIZE, 0.0);
                    }
                } else {
                    mic_block = frame.into_iter().next().unwrap_or_default();
                    if mic_block.len() != AEC_FRAME_SIZE {
                        mic_block.resize(AEC_FRAME_SIZE, 0.0);
                    }
                }
            }

            // Decimated even while paused so the filter delay lines stay
            // continuous; only the *writing* is gated, exactly as before.
            decimators.run(&mic_block, &sys_block);
            let mic_gain = decimators.auto_mic_gain(mic_gain) * mic_mute;
            let (mic_ds, sys_ds) = decimators.last_blocks();
            if !paused {
                if let Ok(mut writer_guard) = writer.lock() {
                    if let Some(writer) = writer_guard.as_mut() {
                        // Interleaved L, R. A muted source writes silence rather than
                        // skipping the sample: both channels must stay the same length
                        // for sample position to keep meaning the same instant in time.
                        for i in 0..mic_ds.len().min(sys_ds.len()) {
                            let left = soft_clip(mic_ds[i] * mic_gain);
                            let right = soft_clip(sys_ds[i] * sys_gain);
                            let _ = writer.write_sample((left * i16::MAX as f32) as i16);
                            let _ = writer.write_sample((right * i16::MAX as f32) as i16);
                        }
                    }
                }
            }

            processed_mic.extend_from_slice(&mic_block);
            consumed_sys.extend_from_slice(&sys_block);
        }

        let (mic_peak, mic_rms) = levels_f32(&processed_mic);
        let (sys_peak_block, sys_rms_block) = levels_f32(&consumed_sys);
        let sys_peak = latest_system_peak.max(sys_peak_block);
        let sys_rms = latest_system_rms.max(sys_rms_block);

        // Muted sources report as silent on purpose: a gated channel is written
        // as silence, so what the user would find in the file really is nothing.
        // `latest_system_rms` is deliberately not folded in here — it is the last
        // value ScreenCaptureKit left behind and would stay high forever if the
        // system stream ever stopped delivering, which for a *detector* means
        // never firing again.
        let (_, raw_mic_rms) = levels_f32(&raw_mic);
        return BlockLevels {
            mic_peak,
            mic_rms,
            system_peak: sys_peak,
            system_rms: sys_rms,
            raw_mic_rms: raw_mic_rms * mic_gain,
            raw_system_rms: sys_rms_block * sys_gain,
            frames: raw_mic.len(),
        };
    }

    #[cfg(not(target_os = "macos"))]
    {
        // Best-effort path (no AEC, no ScreenCaptureKit), but it must still
        // decimate: otherwise it would write at 48 kHz into a header that
        // declares 24 kHz and every recording would play back at double speed.
        let raw_system: Vec<f32> = {
            let mut system_state = system_audio.lock().ok();
            (0..raw_mic.len())
                .map(|_| {
                    system_state
                        .as_mut()
                        .and_then(|state| state.samples.pop_front())
                        .unwrap_or(0.0)
                })
                .collect()
        };

        decimators.run(&raw_mic, &raw_system);
        let mic_gain = decimators.auto_mic_gain(mic_gain) * mic_mute;
        let (mic_ds, sys_ds) = decimators.last_blocks();
        if !paused {
            if let Ok(mut writer_guard) = writer.lock() {
                if let Some(writer) = writer_guard.as_mut() {
                    for i in 0..mic_ds.len().min(sys_ds.len()) {
                        let left = soft_clip(mic_ds[i] * mic_gain);
                        let right = soft_clip(sys_ds[i] * sys_gain);
                        let _ = writer.write_sample((left * i16::MAX as f32) as i16);
                        let _ = writer.write_sample((right * i16::MAX as f32) as i16);
                    }
                }
            }
        }

        let (mic_peak, mic_rms) = levels_f32(&raw_mic);
        let (_, raw_system_rms) = levels_f32(&raw_system);
        BlockLevels {
            mic_peak,
            mic_rms,
            system_peak: latest_system_peak,
            system_rms: latest_system_rms,
            raw_mic_rms: mic_rms * mic_gain,
            raw_system_rms: raw_system_rms * sys_gain,
            frames: raw_mic.len(),
        }
    }
}

/// Deletes leftover in-progress FLAC encodes. Called once at startup only: an
/// encode running *now* owns its `.part` file, so sweeping at any other moment
/// would race with it.
fn sweep_orphaned_encodes() {
    let Ok(dir) = recording_dir() else {
        return;
    };
    sweep_parts_in(&dir);
    // One level down only: recording folders, never deeper.
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            sweep_parts_in(&entry.path());
        }
    }
}

fn sweep_parts_in(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("part") {
            let _ = fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod storage_rate_tests {
    #[test]
    fn gain_conversion_matches_decibels() {
        assert!((gain_from_millibels(0) - 1.0).abs() < 1e-6);
        // +6 dB is a doubling of amplitude.
        assert!((gain_from_millibels(600) - 2.0).abs() < 0.01);
        // -6 dB halves it.
        assert!((gain_from_millibels(-600) - 0.5).abs() < 0.01);
    }

    /// The point of the soft knee: quiet material must pass through untouched,
    /// and loud material must round over instead of being sliced flat.
    #[test]
    fn soft_clip_leaves_normal_levels_alone_and_bounds_the_rest() {
        for x in [0.0_f32, 0.1, -0.4, 0.79, -0.8] {
            assert!((soft_clip(x) - x).abs() < 1e-6, "{x} was altered");
        }
        for x in [1.5_f32, -1.5, 8.0, -8.0] {
            let y = soft_clip(x);
            assert!(y.abs() <= 1.0, "{x} escaped the limiter: {y}");
            assert_eq!(y.signum(), x.signum(), "{x} flipped sign");
        }
        // Monotonic across the knee, so louder input still means louder output.
        let mut prev = soft_clip(0.5);
        for step in 1..40 {
            let y = soft_clip(0.5 + step as f32 * 0.05);
            assert!(y >= prev - 1e-6, "not monotonic at step {step}");
            prev = y;
        }
    }

    /// Speech measured at -23 dBFS peak should land near a usable level once the
    /// default makeup gain is applied, without the limiter engaging.
    #[test]
    fn default_gain_lifts_measured_speech_without_limiting() {
        let quiet_peak = 10f32.powf(-23.0 / 20.0);
        let lifted = soft_clip(quiet_peak * gain_from_millibels(DEFAULT_MIC_GAIN_MB));
        let db = 20.0 * lifted.log10();
        assert!(db > -15.0 && db < -6.0, "landed at {db} dBFS");
    }

    /// Conversion unlinks the WAV only after the FLAC is renamed into place. A
    /// crash between those two steps leaves both files for one recording, which
    /// must still list as one row — they share a single set of sidecars, so two
    /// rows would mean deleting either one orphans the other.
    #[test]
    fn a_half_finished_conversion_lists_once_not_twice() {
        let mut paths = vec![
            PathBuf::from("/Music/Rek/rek-1.wav"),
            PathBuf::from("/Music/Rek/rek-1.flac"),
            PathBuf::from("/Music/Rek/rek-2.wav"),
            // A folder recording sharing a stem with a flat one must survive: the
            // dedupe key is container + stem, not the stem alone.
            PathBuf::from("/Music/Rek/rek-1/rek-1.wav"),
        ];
        dedupe_converted(&mut paths);

        let paths: Vec<String> = paths
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        assert_eq!(
            paths,
            vec![
                "/Music/Rek/rek-1.flac",
                "/Music/Rek/rek-2.wav",
                "/Music/Rek/rek-1/rek-1.wav",
            ]
        );
    }

    use super::*;

    /// The header written by `start_recording` declares `STORAGE_SAMPLE_RATE`, so
    /// the write path must produce exactly that many samples per second of
    /// capture — otherwise every recording plays back at the wrong speed.
    #[test]
    fn one_second_of_capture_yields_one_second_of_storage() {
        let mut decimators = StorageDecimators::for_device_rate(TARGET_SAMPLE_RATE);
        let mic = vec![0.25_f32; AEC_FRAME_SIZE];
        let sys = vec![-0.5_f32; AEC_FRAME_SIZE];
        let blocks = TARGET_SAMPLE_RATE as usize / AEC_FRAME_SIZE;
        let mut written = 0usize;
        for _ in 0..blocks {
            let (mic_ds, sys_ds) = decimators.run(&mic, &sys);
            // Channels must stay the same length: a sample index has to mean the
            // same instant on both, or speaker attribution drifts.
            assert_eq!(mic_ds.len(), sys_ds.len());
            written += mic_ds.len();
        }
        assert_eq!(written, STORAGE_SAMPLE_RATE as usize);
    }

    /// A DC-ish block must survive at its own amplitude on each channel, and the
    /// two must not bleed into each other.
    #[test]
    fn channels_keep_their_own_level() {
        let mut decimators = StorageDecimators::for_device_rate(TARGET_SAMPLE_RATE);
        let mic = vec![0.4_f32; AEC_FRAME_SIZE * 4];
        let sys = vec![-0.8_f32; AEC_FRAME_SIZE * 4];
        let mut last = (0.0_f32, 0.0_f32);
        for (m, s) in mic.chunks(AEC_FRAME_SIZE).zip(sys.chunks(AEC_FRAME_SIZE)) {
            let (mic_ds, sys_ds) = decimators.run(m, s);
            last = (mic_ds[mic_ds.len() - 1], sys_ds[sys_ds.len() - 1]);
        }
        assert!((last.0 - 0.4).abs() < 0.001, "mic was {}", last.0);
        assert!((last.1 + 0.8).abs() < 0.001, "system was {}", last.1);
    }
}

fn levels_f32(data: &[f32]) -> (f32, f32) {
    if data.is_empty() {
        return (0.0, 0.0);
    }

    let mut peak = 0.0_f32;
    let mut sum = 0.0_f32;

    for sample in data {
        let level = sample.abs().min(1.0);
        peak = peak.max(level);
        sum += level * level;
    }

    (peak, (sum / data.len() as f32).sqrt().min(1.0))
}

#[allow(dead_code)]
fn levels<T>(data: &[T], channels: usize) -> (f32, f32)
where
    T: Sample,
    f32: FromSample<T>,
{
    if data.is_empty() {
        return (0.0, 0.0);
    }

    let mut mixed = Vec::with_capacity(data.len() / channels.max(1));
    for frame in data.chunks(channels.max(1)) {
        mixed.push(
            frame
                .iter()
                .map(|sample| sample.to_sample::<f32>())
                .sum::<f32>()
                / frame.len().max(1) as f32,
        );
    }
    levels_f32(&mixed)
}

pub(crate) fn recording_dir() -> Result<PathBuf, String> {
    let base = dirs::audio_dir()
        .or_else(dirs::document_dir)
        .ok_or_else(|| "Could not find an audio/documents directory".to_string())?;
    let dir = base.join("Rek");
    fs::create_dir_all(&dir).map_err(|err| format!("Could not create recordings directory: {err}"))?;
    Ok(dir)
}

/// Shape new recordings and imports are written in. Read fresh on every use, so
/// changing it in setup applies from the next recording on — and never
/// reinterprets anything already on disk (plan 12 §3.4).
fn configured_layout() -> Layout {
    config::get().storage.layout
}

fn new_recording_paths() -> Result<RecordingPaths, String> {
    let dir = recording_dir()?;
    let layout = configured_layout();
    RecordingPaths::create_new(&dir, &paths::recording_stem(layout, Local::now()), layout)
}

/// Destination for a new import: `rekk-import-<timestamp>[-N]` in
/// `recording_dir()` (plan 08 §4) — a distinct prefix from the recorder's own
/// `rek-*` so the two are distinguishable even before reading the sidecar, and
/// never derived from the original filename, which can contain characters
/// unsafe for a path (`/`, emoji, …).
#[cfg(target_os = "macos")]
fn import_dest_paths() -> Result<RecordingPaths, String> {
    let dir = recording_dir()?;
    let layout = configured_layout();
    RecordingPaths::create_new(&dir, &paths::import_stem(layout, Local::now()), layout)
}

#[derive(Serialize)]
struct RecordingEntry {
    path: String,
    name: String,
    duration_ms: u64,
    size_bytes: u64,
    modified_secs: i64,
    has_transcript: bool,
    /// A sidecar can exist without a transcript, so this is not implied by
    /// `has_transcript` and vice versa.
    has_sidecar: bool,
    model: Option<String>,
    language: Option<String>,
    /// True only when the sidecar's `source` field is `"imported"` (plan 08).
    /// Absent-sidecar and pre-plan-08 sidecars both read as `false` — no
    /// regression for existing recordings (00-CONTEXT's back-compat rule).
    is_imported: bool,
    /// The original file's own name, shown in the drawer instead of the
    /// generated `rekk-import-*.wav` name. `None` for anything not imported.
    original_name: Option<String>,
}

/// Builds one `RecordingEntry` from a `.wav` already known to exist at `path`,
/// given its filesystem metadata. Shared by `list_recordings`'s directory scan
/// and `import_recording`'s one-off entry for the file it just created, so
/// both agree on exactly what a fresh import looks like to the frontend.
fn recording_entry_from_meta(path: PathBuf, meta: fs::Metadata) -> RecordingEntry {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();
    let modified_secs = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let duration_ms = encode::duration_ms(&path);
    let siblings = RecordingPaths::for_audio(&path);
    let txt_path = siblings.sidecar("txt");
    let has_sidecar = siblings.sidecar("json").exists();

    // duration_ms deliberately keeps coming from the WAV header above, not the
    // sidecar: one source of truth, and it works without a transcription.
    #[cfg(target_os = "macos")]
    let summary = if has_sidecar {
        whisper::transcript_summary(&path)
    } else {
        None
    };
    #[cfg(not(target_os = "macos"))]
    let summary: Option<()> = None;

    RecordingEntry {
        path: path.to_string_lossy().to_string(),
        name,
        duration_ms,
        size_bytes: meta.len(),
        modified_secs,
        has_transcript: txt_path.exists(),
        has_sidecar,
        // Empty means the sidecar is the marks-only one written at stop time,
        // which has no model or language to report yet.
        #[cfg(target_os = "macos")]
        model: summary
            .as_ref()
            .map(|s| s.model.clone())
            .filter(|m| !m.is_empty()),
        #[cfg(target_os = "macos")]
        language: summary
            .as_ref()
            .map(|s| s.language.clone())
            .filter(|l| !l.is_empty()),
        #[cfg(not(target_os = "macos"))]
        model: summary.map(|_| String::new()),
        #[cfg(not(target_os = "macos"))]
        language: None,
        #[cfg(target_os = "macos")]
        is_imported: summary
            .as_ref()
            .and_then(|s| s.source.as_deref())
            .is_some_and(|s| s == whisper::SOURCE_IMPORTED),
        #[cfg(not(target_os = "macos"))]
        is_imported: false,
        #[cfg(target_os = "macos")]
        original_name: summary
            .as_ref()
            .and_then(|s| s.import.as_ref())
            .map(|i| i.original_name.clone()),
        #[cfg(not(target_os = "macos"))]
        original_name: None,
    }
}

#[tauri::command]
fn list_recordings() -> Result<Vec<RecordingEntry>, String> {
    scan_recordings(&recording_dir()?)
}

/// Every audio file under `dir` that is a recording, deduplicated.
///
/// Path-level and shared with `search.rs` (plan 17 §4), which walks the same
/// library but has no use for a `RecordingEntry` — and building one parses that
/// recording's sidecar. Deduplicating here rather than after means the rows that
/// get dropped never cost a parse at all.
pub(crate) fn recording_audio_paths(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut out: Vec<PathBuf> = Vec::new();
    let entries = fs::read_dir(dir).map_err(|err| format!("Could not read recordings dir: {err}"))?;
    for entry in entries.flatten() {
        let path = entry.path();
        // Both containers: recordings made before plan 09 stay `.wav`, and so
        // does any recording whose FLAC conversion did not complete.
        let is_audio = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(encode::is_audio_extension);
        if is_audio {
            if entry.metadata().is_err() {
                continue;
            }
            out.push(path);
            continue;
        }
        // A subdirectory is a recording only if it holds audio named after
        // itself; anything else in here is the user's own and is ignored in
        // silence (plan 12 §3.6).
        if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            out.extend(paths::folder_audio(&path));
        }
    }
    dedupe_converted(&mut out);
    Ok(out)
}

/// Split from the command so it can be exercised against a temp directory.
fn scan_recordings(dir: &Path) -> Result<Vec<RecordingEntry>, String> {
    let mut out: Vec<RecordingEntry> = recording_audio_paths(dir)?
        .into_iter()
        .filter_map(|path| {
            let meta = fs::metadata(&path).ok()?;
            Some(recording_entry_from_meta(path, meta))
        })
        .collect();
    out.sort_by(|a, b| b.modified_secs.cmp(&a.modified_secs));
    Ok(out)
}

/// Drops the `.wav` when a `.flac` of the same recording is also present.
///
/// Conversion renames the FLAC into place and only then unlinks the WAV, so a
/// crash — or a failed unlink — between those two steps leaves both. They are one
/// recording sharing one set of sidecars, and listing it twice would show two
/// identical rows where deleting either orphans the other.
/// Keyed on `RecordingPaths::key` — container plus stem — rather than on the
/// stem alone, so a flat `x.flac` never swallows a folder recording that happens
/// to be called `x` too.
fn dedupe_converted(paths: &mut Vec<PathBuf>) {
    let has_ext = |path: &Path, want: &str| {
        path.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case(want))
    };

    let converted: std::collections::HashSet<PathBuf> = paths
        .iter()
        .filter(|path| has_ext(path, "flac"))
        .map(|path| RecordingPaths::for_audio(path).key())
        .collect();

    paths.retain(|path| {
        !has_ext(path, "wav") || !converted.contains(&RecordingPaths::for_audio(path).key())
    });
}

#[tauri::command]
fn read_transcript(path: String) -> Result<String, String> {
    let audio_path = PathBuf::from(path);
    let txt_path = RecordingPaths::for_audio(&audio_path).sidecar("txt");
    if !txt_path.exists() {
        return Ok(String::new());
    }
    fs::read_to_string(&txt_path).map_err(|err| format!("Could not read transcript: {err}"))
}

/// Guards a name read back from the sidecar before it is joined onto a
/// directory. The sidecar is a plain JSON file the user can edit, and `join`
/// happily walks out of the recordings folder given `../` — so only a bare file
/// name is accepted, which is all this app ever writes.
fn is_plain_file_name(name: &str) -> bool {
    !name.is_empty() && Path::new(name).file_name().is_some_and(|f| f == name)
}

/// A `marks[]` entry with its segment worked out for display, computed fresh
/// on every read rather than stored on disk (plan 07 §3.3) — `segment_index`
/// here can legitimately differ between two calls for the same file if the
/// recording was re-transcribed with a different model in between.
#[cfg(target_os = "macos")]
#[derive(Serialize)]
struct AnchoredMark {
    at_ms: u64,
    label: Option<String>,
    segment_index: Option<usize>,
    /// Screenshot file name as stored in the sidecar (plan 13), and the absolute
    /// path the webview needs to actually show it. Resolved here rather than in
    /// the frontend so no path derivation escapes `RecordingPaths`.
    image: Option<String>,
    image_path: Option<String>,
}

#[cfg(target_os = "macos")]
#[derive(Serialize)]
struct TranscriptDocView {
    #[serde(flatten)]
    doc: whisper::TranscriptDoc,
    anchored_marks: Vec<AnchoredMark>,
}

/// Structured transcript with timestamps and speakers, when one exists.
///
/// `Ok(None)` covers both "no sidecar" (legacy recording) and "sidecar unusable":
/// neither should stop the caller from falling back to the plain `.txt`.
#[cfg(target_os = "macos")]
#[tauri::command]
fn read_transcript_doc(path: String) -> Result<Option<TranscriptDocView>, String> {
    let audio_path = PathBuf::from(path);
    let Some(doc) = whisper::transcript_doc(&audio_path) else {
        return Ok(None);
    };
    let siblings = RecordingPaths::for_audio(&audio_path);

    // Marks missing `at_ms` (malformed, or written by a future schema this
    // build does not understand) are skipped from anchoring but still passed
    // through with `segment_index: None`, same "skip, don't fail" rule
    // `export.rs::mark_line` already applies to the same field.
    let mark_ms: Vec<Option<u64>> = doc
        .marks
        .iter()
        .map(|m| m.get("at_ms").and_then(|v| v.as_u64()))
        .collect();
    let valid_ms: Vec<u64> = mark_ms.iter().filter_map(|m| *m).collect();
    let bounds: Vec<(f64, f64)> = doc.segments.iter().map(|s| (s.start, s.end)).collect();
    let mut anchors = anchor_marks(&valid_ms, &bounds).into_iter();

    let anchored_marks = doc
        .marks
        .iter()
        .zip(mark_ms.iter())
        .map(|(raw, at_ms)| {
            let image = raw
                .get("image")
                .and_then(|v| v.as_str())
                .filter(|name| is_plain_file_name(name))
                .map(|s| s.to_string());
            AnchoredMark {
                at_ms: at_ms.unwrap_or(0),
                label: raw
                    .get("label")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string()),
                segment_index: if at_ms.is_some() {
                    anchors.next().flatten()
                } else {
                    None
                },
                image_path: image
                    .as_ref()
                    .map(|name| siblings.container().join(name).to_string_lossy().to_string()),
                image,
            }
        })
        .collect();

    Ok(Some(TranscriptDocView { doc, anchored_marks }))
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn read_transcript_doc(_path: String) -> Result<Option<()>, String> {
    Ok(None)
}

#[cfg(target_os = "macos")]
#[tauri::command]
fn export_transcript(path: String, format: export::ExportFormat) -> Result<export::ExportResult, String> {
    let audio_path = PathBuf::from(&path);
    if !audio_path.exists() {
        return Err("Audio file does not exist".to_string());
    }
    export::export_transcript(&audio_path, format)
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
fn export_transcript(_path: String, _format: String) -> Result<(), String> {
    Err("Export is only available on macOS in this build".to_string())
}

#[tauri::command]
fn open_recordings_dir() -> Result<String, String> {
    let dir = recording_dir()?;
    let dir_str = dir.to_string_lossy().to_string();
    Command::new("open")
        .arg(&dir)
        .spawn()
        .map_err(|err| format!("Could not open Finder: {err}"))?;
    Ok(dir_str)
}

#[tauri::command]
fn reveal_recording(path: String) -> Result<(), String> {
    let audio_path = PathBuf::from(&path);
    let dir = recording_dir()?;
    if !audio_path.starts_with(&dir) {
        return Err("Refusing to reveal file outside Rek directory".to_string());
    }
    if !audio_path.exists() {
        return Err("File does not exist".to_string());
    }
    // In folder layout the folder is what the user means by "the recording":
    // revealing the audio inside it would hide the transcript and the exports
    // that are the point of having a folder at all (plan 12 §3.8). Only the
    // audio redirects, though — this command is also how a just-written export
    // is revealed, and there the user asked for that one file.
    let siblings = RecordingPaths::for_audio(&audio_path);
    let is_own_audio = audio_path == siblings.audio_flac() || audio_path == siblings.audio_wav();
    let target = if siblings.is_folder() && is_own_audio && siblings.container() != dir {
        siblings.container().to_path_buf()
    } else {
        audio_path
    };
    Command::new("open")
        .arg("-R")
        .arg(&target)
        .spawn()
        .map_err(|err| format!("Could not reveal in Finder: {err}"))?;
    Ok(())
}


/// Deletes a recording's transcription, keeping the audio and the user's marks.
#[cfg(target_os = "macos")]
#[tauri::command]
async fn delete_transcript(path: String) -> Result<(), String> {
    let audio_path = PathBuf::from(path);
    let dir = recording_dir()?;
    if !audio_path.starts_with(&dir) {
        return Err("Refusing to touch a file outside the Rek directory".to_string());
    }
    tauri::async_runtime::spawn_blocking(move || whisper::delete_transcript(&audio_path))
        .await
        .map_err(|err| format!("Delete task panicked: {err}"))?
}

#[cfg(not(target_os = "macos"))]
#[tauri::command]
async fn delete_transcript(_path: String) -> Result<(), String> {
    Err("Transcription is only available on macOS in this build".to_string())
}

#[tauri::command]
fn delete_recording(path: String) -> Result<(), String> {
    delete_recording_in(&recording_dir()?, &PathBuf::from(&path))
}

/// Split from the command so it can be exercised against a temp directory.
fn delete_recording_in(dir: &Path, audio_path: &Path) -> Result<(), String> {
    if !audio_path.starts_with(dir) {
        return Err("Refusing to delete file outside Rek directory".to_string());
    }
    if audio_path.exists() {
        fs::remove_file(audio_path).map_err(|err| format!("Could not delete recording: {err}"))?;
    }
    // Every sibling the transcription/export/encoding pipeline may have left
    // behind, including temp files orphaned by an interrupted write. `wav` and
    // `flac` are both here because a failed conversion can leave the pair.
    let siblings = RecordingPaths::for_audio(audio_path);
    for extension in [
        "wav",
        "flac",
        "flac.part",
        "txt",
        "json",
        "json.tmp",
        "md",
        "srt",
        "vtt",
    ] {
        let sibling = siblings.sidecar(extension);
        if sibling.exists() {
            let _ = fs::remove_file(&sibling);
        }
    }
    // Screenshots go with the recording (plan 13 §3.9) — unlike
    // `delete_transcript`, which keeps them: they are not derived from the
    // transcription, but they are part of *this* recording and nothing else.
    for shot in siblings.shots() {
        let _ = fs::remove_file(&shot);
    }
    // Non-recursive, and the error is deliberately swallowed: if anything the
    // user put in the folder is still there, `remove_dir` fails and the folder
    // stays. An empty folder left behind is a far better outcome than deleting
    // a file that was never ours (plan 12 §3.7). The root guard is for the
    // pathological flat recording whose stem equals the root's own name, which
    // `for_audio` cannot tell apart from a folder recording.
    if siblings.is_folder() && siblings.container() != dir {
        let _ = fs::remove_dir(siblings.container());
    }
    Ok(())
}

/// Plan 12 §7.4–§7.7: the two on-disk shapes seen from the commands that scan,
/// delete and derive, rather than from `RecordingPaths` in isolation.
#[cfg(test)]
mod folder_layout_tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-layout-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// A real stereo WAV, so the FLAC conversion in §7.7 has something to encode
    /// and `duration_ms` something to read.
    fn write_wav(path: &Path, frames: usize) {
        let spec = hound::WavSpec {
            channels: STORAGE_CHANNELS,
            sample_rate: STORAGE_SAMPLE_RATE,
            bits_per_sample: STORAGE_BITS_PER_SAMPLE,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create wav");
        for n in 0..frames {
            let v = ((n as f32 * 0.03).sin() * 6000.0) as i16;
            writer.write_sample(v).expect("l");
            writer.write_sample(v / 3).expect("r");
        }
        writer.finalize().expect("finalize");
    }

    /// The sidecar a completed transcription leaves behind. Written as raw JSON
    /// because whisper inference needs a multi-GB model no test can load; every
    /// *path* involved is still the real one.
    fn seed_transcript(paths: &RecordingPaths, audio_name: &str) {
        fs::write(paths.sidecar("txt"), "hola qué tal").expect("txt");
        let doc = serde_json::json!({
            "version": 1,
            "audio": audio_name,
            "created_at": "2026-08-13T09:45:12+02:00",
            "duration_ms": 1_000,
            "model": "small",
            "language": "es",
            "channels": { "mic": true, "system": true },
            "segments": [{
                "path": "", "index": 0, "start": 0.0, "end": 1.0,
                "text": "hola qué tal", "speaker": "me"
            }],
            "marks": [],
            "summary": null,
        });
        fs::write(
            paths.sidecar("json"),
            serde_json::to_string_pretty(&doc).expect("json"),
        )
        .expect("sidecar");
    }

    fn names(entries: &[RecordingEntry]) -> Vec<String> {
        entries.iter().map(|e| e.name.clone()).collect()
    }

    /// §7.4 — both shapes in one directory: every recording once, newest first.
    #[test]
    fn listing_mixes_both_shapes_without_duplicating_anything() {
        let root = temp_dir("mixed-list");

        // Flat, pre-plan-12.
        let old = RecordingPaths::create_new(&root, "rek-20260101-120000", Layout::Flat)
            .expect("flat");
        write_wav(&old.audio_flac(), 24_000);
        seed_transcript(&old, "rek-20260101-120000.flac");

        // Folder.
        let new = RecordingPaths::create_new(&root, "2026-08-13_09-45-12", Layout::Folder)
            .expect("folder");
        write_wav(&new.audio_flac(), 24_000);
        seed_transcript(&new, "2026-08-13_09-45-12.flac");

        // Folder with an interrupted conversion: `.wav` and `.flac` both there.
        let half = RecordingPaths::create_new(&root, "2026-08-13_10-00-00", Layout::Folder)
            .expect("folder");
        write_wav(&half.audio_flac(), 24_000);
        write_wav(&half.audio_wav(), 24_000);

        // Same for a flat one, which is what `dedupe_converted` already covered.
        let half_flat = RecordingPaths::create_new(&root, "rek-20260102-120000", Layout::Flat)
            .expect("flat");
        write_wav(&half_flat.audio_flac(), 24_000);
        write_wav(&half_flat.audio_wav(), 24_000);

        let entries = scan_recordings(&root).expect("scan");
        let mut listed = names(&entries);
        listed.sort();
        assert_eq!(
            listed,
            vec![
                "2026-08-13_09-45-12.flac",
                "2026-08-13_10-00-00.flac",
                "rek-20260101-120000.flac",
                "rek-20260102-120000.flac",
            ],
            "an interrupted conversion must list once, not twice"
        );

        // Newest first, same ordering rule as before this plan.
        let modified: Vec<i64> = entries.iter().map(|e| e.modified_secs).collect();
        assert!(
            modified.windows(2).all(|w| w[0] >= w[1]),
            "entries are not sorted newest first: {modified:?}"
        );

        // Siblings resolve inside the folder, not next to it.
        let folder_entry = entries
            .iter()
            .find(|e| e.name == "2026-08-13_09-45-12.flac")
            .expect("folder recording listed");
        assert!(folder_entry.has_transcript && folder_entry.has_sidecar);
        assert!(PathBuf::from(&folder_entry.path).starts_with(root.join("2026-08-13_09-45-12")));
    }

    /// §7.5 — people keep their own things in `~/Music/Rek`. None of it is a
    /// recording, and none of it may be listed as one.
    #[test]
    fn a_foreign_subdirectory_is_not_a_recording() {
        let root = temp_dir("foreign");

        let mine = root.join("interviews");
        fs::create_dir_all(mine.join("nested")).expect("dirs");
        fs::write(mine.join("take1.flac"), b"not ours").expect("write");
        fs::write(mine.join("nested").join("take2.wav"), b"not ours").expect("write");
        fs::write(root.join("notes.txt"), b"loose file").expect("write");
        fs::create_dir_all(root.join("2026-08-13_09-45-12")).expect("empty recording folder");

        assert!(
            scan_recordings(&root).expect("scan").is_empty(),
            "something that is not a recording was listed"
        );
    }

    /// §7.6 — the delete must never take a file the user put in the folder with
    /// it. If anything is left, the folder is left too.
    #[test]
    fn deleting_a_folder_recording_leaves_a_stranger_untouched() {
        let root = temp_dir("delete-stranger");
        let paths = RecordingPaths::create_new(&root, "2026-08-13_09-45-12", Layout::Folder)
            .expect("folder");
        write_wav(&paths.audio_flac(), 2_400);
        seed_transcript(&paths, "2026-08-13_09-45-12.flac");
        let stranger = paths.container().join("my own notes.md");
        fs::write(&stranger, b"mine").expect("write");

        delete_recording_in(&root, &paths.audio_flac()).expect("delete must not fail");

        assert!(!paths.audio_flac().exists(), "audio survived");
        assert!(!paths.sidecar("txt").exists(), "transcript survived");
        assert!(!paths.sidecar("json").exists(), "sidecar survived");
        assert!(stranger.exists(), "a file the user put there was deleted");
        assert!(paths.container().is_dir(), "the folder was removed anyway");
        assert!(
            scan_recordings(&root).expect("scan").is_empty(),
            "the leftover folder still lists as a recording"
        );

        // And with nothing of the user's in it, the folder does go.
        let clean = RecordingPaths::create_new(&root, "2026-08-13_10-00-00", Layout::Folder)
            .expect("folder");
        write_wav(&clean.audio_flac(), 2_400);
        delete_recording_in(&root, &clean.audio_flac()).expect("delete");
        assert!(!clean.container().exists(), "empty folder left behind");
    }

    /// §7.7 — record → encode → transcribe → export, in both shapes. Whisper
    /// itself cannot run here (see `seed_transcript`), so this covers every path
    /// derivation in the chain rather than the inference in the middle of it.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_whole_chain_stays_inside_its_container_in_both_shapes() {
        let root = temp_dir("full-cycle");

        for (layout, stem) in [
            (Layout::Flat, "rek-20260813-094512"),
            (Layout::Folder, "2026-08-13_09-45-12"),
        ] {
            let paths = RecordingPaths::create_new(&root, stem, layout).expect("create");

            // Record.
            write_wav(&paths.audio_wav(), 24_000);
            write_minimal_sidecar(&paths.audio_wav(), 1_000, vec![Mark { at_ms: 500, label: None, image: None }])
                .expect("stop_recording sidecar");
            assert!(paths.sidecar("json").exists());

            // Encode: the FLAC replaces the WAV, in place.
            let converted = encode::convert_wav_to_flac(&paths.audio_wav()).expect("convert");
            assert_eq!(converted.flac, paths.audio_flac());
            assert!(!paths.audio_wav().exists());
            assert!(!paths.sidecar("flac.part").exists());

            // Transcribe.
            seed_transcript(&paths, &format!("{stem}.flac"));
            assert_eq!(
                read_transcript(paths.audio_flac().to_string_lossy().to_string()).expect("read"),
                "hola qué tal"
            );

            // Export, all three formats.
            for (format, ext) in [
                (export::ExportFormat::Markdown, "md"),
                (export::ExportFormat::Srt, "srt"),
                (export::ExportFormat::Vtt, "vtt"),
            ] {
                let out = export::export_transcript(&paths.audio_flac(), format).expect("export");
                assert_eq!(PathBuf::from(&out.file_path), paths.sidecar(ext));
                assert!(!out.degraded, ".{ext} fell back to the no-sidecar path");
            }

            // Nothing escaped into the recordings root, and nothing was left
            // behind once the recording goes.
            let listed = scan_recordings(&root).expect("scan");
            assert_eq!(names(&listed), vec![format!("{stem}.flac")]);
            delete_recording_in(&root, &paths.audio_flac()).expect("delete");
            assert!(scan_recordings(&root).expect("scan").is_empty());
            assert!(
                fs::read_dir(&root).expect("read root").next().is_none(),
                "the {layout:?} cycle left something behind in the root"
            );
        }
    }
}

/// Plan 13 §7.5–§7.6: screenshots seen from the two deletions that have to treat
/// them differently, and from the read path that must survive their absence.
#[cfg(test)]
mod screenshot_mark_tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-shot-mark-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn seed(paths: &RecordingPaths, marks: serde_json::Value) {
        fs::write(paths.audio_wav(), b"audio").expect("audio");
        fs::write(paths.sidecar("txt"), "hola").expect("txt");
        fs::write(paths.sidecar("md"), "# export").expect("md");
        let doc = serde_json::json!({
            "version": 1,
            "audio": paths.audio_wav().file_name().unwrap().to_string_lossy(),
            "created_at": "2026-08-13T09:45:12+02:00",
            "duration_ms": 60_000,
            "model": "small",
            "language": "es",
            "channels": { "mic": true, "system": true },
            "segments": [{
                "path": "", "index": 0, "start": 0.0, "end": 30.0,
                "text": "hola", "speaker": "me"
            }],
            "marks": marks,
            "summary": null,
        });
        fs::write(
            paths.sidecar("json"),
            serde_json::to_string_pretty(&doc).expect("json"),
        )
        .expect("write sidecar");
    }

    /// §7.5 — the screenshots are the user's, like the marks that point at them:
    /// dropping the transcription keeps them, dropping the recording does not.
    #[cfg(target_os = "macos")]
    #[test]
    fn delete_transcript_keeps_the_screenshots_and_delete_recording_takes_them() {
        let root = temp_dir("deletes");
        let paths =
            RecordingPaths::create_new(&root, "2026-08-13_09-45-12", Layout::Folder).expect("paths");
        seed(
            &paths,
            serde_json::json!([{
                "at_ms": 20_000, "label": null,
                "image": "2026-08-13_09-45-12.shot-01.png"
            }]),
        );
        fs::write(paths.shot(1), b"png").expect("shot");

        whisper::delete_transcript(&paths.audio_wav()).expect("delete transcript");
        assert!(paths.shot(1).is_file(), "the screenshot was not derived from the transcript");
        assert!(!paths.sidecar("txt").exists());
        assert!(!paths.sidecar("md").exists());
        let left: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(paths.sidecar("json")).expect("read"))
                .expect("json");
        assert_eq!(
            left["marks"][0]["image"], "2026-08-13_09-45-12.shot-01.png",
            "the mark lost its image"
        );

        delete_recording_in(&root, &paths.audio_wav()).expect("delete recording");
        assert!(!paths.shot(1).exists(), "the screenshot outlived its recording");
        assert!(!paths.container().exists(), "the folder was left behind");
    }

    /// The same, flat: the shot must not survive in the shared root.
    #[test]
    fn delete_recording_takes_the_screenshots_in_the_flat_layout_too() {
        let root = temp_dir("deletes-flat");
        let paths = RecordingPaths::create_new(&root, "rek-20260813-094512", Layout::Flat)
            .expect("paths");
        seed(&paths, serde_json::json!([]));
        fs::write(paths.shot(1), b"png").expect("shot");
        fs::write(paths.shot(2), b"png").expect("shot");
        // A neighbour recording's capture, which must be left strictly alone.
        let other = RecordingPaths::for_audio(&root.join("rek-20260813-101500.wav"));
        fs::write(other.shot(1), b"png").expect("other shot");

        delete_recording_in(&root, &paths.audio_wav()).expect("delete");

        assert!(paths.shots().is_empty());
        assert_eq!(other.shots(), vec![other.shot(1)]);
    }

    /// §7.6 — the field is additive: every sidecar written before plan 13 still
    /// reads, and its marks simply have no image.
    #[test]
    fn a_mark_without_an_image_field_still_reads() {
        let mark: Mark =
            serde_json::from_str(r#"{"at_ms":4200,"label":"decisión"}"#).expect("legacy mark");
        assert_eq!(mark.at_ms, 4_200);
        assert_eq!(mark.image, None);
        // And it serializes back exactly as it did before the field existed, so
        // an old build reading a sidecar this one wrote sees nothing new.
        assert_eq!(
            serde_json::to_string(&mark).expect("serialize"),
            r#"{"at_ms":4200,"label":"decisión"}"#
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn read_transcript_doc_resolves_images_and_tolerates_marks_without_one() {
        let root = temp_dir("read-doc");
        let paths =
            RecordingPaths::create_new(&root, "2026-08-13_09-45-12", Layout::Folder).expect("paths");
        seed(
            &paths,
            serde_json::json!([
                { "at_ms": 10_000, "label": "sin imagen" },
                { "at_ms": 20_000, "label": null, "image": "2026-08-13_09-45-12.shot-01.png" },
                // Hand-edited sidecar trying to walk out of the folder.
                { "at_ms": 30_000, "label": null, "image": "../../../etc/passwd" },
            ]),
        );

        let view = read_transcript_doc(paths.audio_wav().to_string_lossy().to_string())
            .expect("read")
            .expect("sidecar exists");
        let marks = view.anchored_marks;

        assert_eq!(marks[0].image, None);
        assert_eq!(marks[0].image_path, None);
        assert_eq!(marks[0].segment_index, Some(0), "anchoring still works");
        assert_eq!(
            marks[1].image_path.as_deref(),
            Some(paths.shot(1).to_string_lossy().to_string().as_str())
        );
        assert_eq!(marks[2].image, None, "a path traversal must not be resolved");
    }
}

#[cfg(target_os = "macos")]
fn ensure_microphone_permission() -> Result<(), String> {
    use std::sync::mpsc;

    let media_type = unsafe { AVMediaTypeAudio.ok_or("AVMediaTypeAudio is unavailable")? };
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media_type) };

    match status {
        AVAuthorizationStatus::Authorized => Ok(()),
        AVAuthorizationStatus::Denied => Err(
            "Microphone permission is denied for Rek. Enable it in macOS Settings > Privacy & Security > Microphone, then restart the app."
                .to_string(),
        ),
        AVAuthorizationStatus::Restricted => {
            Err("Microphone permission is restricted by macOS.".to_string())
        }
        AVAuthorizationStatus::NotDetermined => {
            let (tx, rx) = mpsc::channel();
            let block = block2::RcBlock::<dyn Fn(Bool)>::new(move |granted: Bool| {
                let _ = tx.send(granted.as_bool());
            });

            unsafe {
                AVCaptureDevice::requestAccessForMediaType_completionHandler(media_type, &block);
            }

            let granted = rx
                .recv_timeout(Duration::from_secs(60))
                .map_err(|_| "Timed out waiting for microphone permission.".to_string())?;

            if granted {
                Ok(())
            } else {
                Err("Microphone permission was not granted.".to_string())
            }
        }
        other => Err(format!("Unknown microphone permission state: {other:?}")),
    }
}

#[cfg(not(target_os = "macos"))]
fn ensure_microphone_permission() -> Result<(), String> {
    Ok(())
}

#[cfg(target_os = "macos")]
/// Nudges macOS to show the Screen Recording prompt, once, and reports nothing.
///
/// This deliberately cannot fail the caller. `CGPreflightScreenCaptureAccess`
/// only knows about the *full* Screen Recording grant; macOS 14.4 added a
/// separate "System Audio Recording Only" sub-permission that no public API
/// exposes, and which is the configuration this app's own README recommends.
/// Treating a false preflight as "denied" would block recording for exactly the
/// users who followed that advice. The authoritative test is whether the
/// `SCStream` starts, which `SystemAudioCapture::start` already reports.
fn prompt_screen_capture_permission() {
    extern "C" {
        fn CGPreflightScreenCaptureAccess() -> bool;
        fn CGRequestScreenCaptureAccess() -> bool;
    }

    if unsafe { CGPreflightScreenCaptureAccess() } {
        return;
    }
    // Shows the system prompt the first time only; a no-op afterwards.
    let _ = unsafe { CGRequestScreenCaptureAccess() };
}

// --- Tray / hotkey action dispatch ------------------------------------------
//
// One function per action, called from both the tray menu handler and the
// global-shortcut handler (`register_hotkeys` below) — the whole point of
// reusing `start_recording`/`stop_recording`/etc. directly (plan 07 §4) is
// that neither of these two entry points re-implements recording logic.

fn action_toggle_record(app: &AppHandle) {
    let is_recording = RECORDER.lock().map(|r| r.is_some()).unwrap_or(false);
    if is_recording {
        let _ = stop_recording(app.clone());
    } else {
        let _ = start_recording(app.clone());
    }
}

fn action_toggle_pause(app: &AppHandle) {
    let (is_recording, is_paused) = RECORDER
        .lock()
        .map(|r| (r.is_some(), PAUSED.load(Ordering::Relaxed)))
        .unwrap_or((false, false));
    if !is_recording {
        return;
    }
    if is_paused {
        let _ = resume_recording(app.clone());
    } else {
        let _ = pause_recording(app.clone());
    }
}

fn action_mark(app: &AppHandle) {
    let _ = mark_moment(app.clone());
}

/// Unlike the other three actions the command behind this one is `async` (the
/// capture blocks until the user finishes selecting), so it is spawned instead
/// of called: a tray menu handler that waits for it would keep the menu itself
/// on screen over the very screen being captured.
fn action_capture(app: &AppHandle, mode: screenshot::CaptureMode) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = capture_screenshot(app, mode).await;
    });
}

fn action_capture_selection(app: &AppHandle) {
    action_capture(app, screenshot::CaptureMode::Selection);
}

#[derive(Serialize, Clone)]
struct ShortcutRegisterFailed {
    action: String,
    shortcut: String,
}

#[tauri::command]
fn get_hotkeys_config() -> config::HotkeysConfig {
    config::get().hotkeys
}

#[tauri::command]
fn save_hotkeys_config(app: AppHandle, hotkeys: config::HotkeysConfig) -> Result<Vec<String>, String> {
    // Persist first: even a combination that fails to register (already taken
    // by another app) should stick in the UI so the user can see what they
    // asked for and hit "rebind" again, rather than silently reverting.
    config::update_hotkeys(hotkeys.clone())?;
    Ok(register_hotkeys(&app, &hotkeys))
}

/// (Re)registers every action shortcut, replacing whatever was registered
/// before. Returns the action names that failed to register — most likely
/// because another app already holds that combination — so the caller (either
/// `save_hotkeys_config` or startup in `run()`) can surface it instead of the
/// failure disappearing silently (00-CONTEXT.md's explicit requirement).
fn register_hotkeys(app: &AppHandle, hotkeys: &config::HotkeysConfig) -> Vec<String> {
    let _ = app.global_shortcut().unregister_all();

    let bindings: [(&str, &str, fn(&AppHandle)); 4] = [
        ("start_stop", hotkeys.start_stop.as_str(), action_toggle_record),
        ("pause_resume", hotkeys.pause_resume.as_str(), action_toggle_pause),
        ("mark", hotkeys.mark.as_str(), action_mark),
        // Interactive selection, the default mode. Full screen has no shortcut
        // of its own: it exists for when the crosshair would be visible to
        // everyone in the call, and that is exactly when the tray is at hand.
        ("screenshot", hotkeys.screenshot.as_str(), action_capture_selection),
    ];

    let mut failed = Vec::new();
    for (action, shortcut, handler) in bindings {
        let result = app
            .global_shortcut()
            .on_shortcut(shortcut, move |app, _shortcut, event| {
                if event.state == tauri_plugin_global_shortcut::ShortcutState::Pressed {
                    handler(app);
                }
            });
        if let Err(err) = result {
            eprintln!("rekk: could not register hotkey \"{action}\" ({shortcut}): {err}");
            failed.push(action.to_string());
            let _ = app.emit(
                "shortcut-register-failed",
                ShortcutRegisterFailed {
                    action: action.to_string(),
                    shortcut: shortcut.to_string(),
                },
            );
        }
    }
    failed
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Surfaces a corrupt config at startup rather than on the first save.
    config::init();
    apply_audio_gain(&config::get().audio);
    apply_idle_config(&config::get().idle_reminder);
    // Any `.flac.part` still around was orphaned by a crash mid-conversion —
    // safe to drop now, before this process can start one of its own.
    sweep_orphaned_encodes();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            start_recording,
            stop_recording,
            pause_recording,
            resume_recording,
            set_mix_gates,
            set_aec_enabled,
            mark_moment,
            set_mark_label,
            capture_screenshot,
            get_hotkeys_config,
            save_hotkeys_config,
            get_idle_reminder_config,
            save_idle_reminder_config,
            dismiss_idle_warning,
            transcribe_recording,
            import_recording,
            list_recordings,
            read_transcript,
            read_transcript_doc,
            export_transcript,
            delete_recording,
            delete_transcript,
            open_recordings_dir,
            reveal_recording,
            available_models,
            download_model,
            cancel_model_download,
            cancel_transcribe,
            delete_model,
            import_model,
            setup_status,
            reset_permissions,
            open_privacy_settings,
            request_mic_permission,
            request_screen_permission,
            restart_app,
            get_audio_gain,
            current_auto_gain_db,
            set_audio_gain,
            get_storage_layout,
            set_storage_layout,
            config::get_config,
            config::set_whisper_settings,
            config::set_whisper_decode_settings,
            search::search_recordings,
            webhook::get_webhook_config,
            webhook::save_webhook_config,
            webhook::test_webhook,
            webhook::resend_webhook,
            summarize::get_summary_config,
            summarize::save_summary_config,
            summarize::test_summary_provider,
            summarize::list_ollama_models,
            summarize::is_summary_provider_local,
            summarize::generate_summary,
            summarize::cancel_summary
        ])
        // The aspa hides rather than kills the process (plan 07 §3.6): a tray
        // with no way back from a closed window would defeat its own purpose
        // ("control the app without touching the window"). Real exit is only
        // the tray's "Quit Rekk" item, which calls `app.exit(0)` directly —
        // see that handler for why it does not rely on a predefined Quit item.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .setup(|app| {
            let handle = app.handle().clone();

            let record_item =
                MenuItem::with_id(app, "record_toggle", "● Start Recording", true, None::<&str>)?;
            let pause_item = MenuItem::with_id(app, "pause_toggle", "Pause", false, None::<&str>)?;
            let mark_item = MenuItem::with_id(app, "mark", "Mark Moment", false, None::<&str>)?;
            let shot_item =
                MenuItem::with_id(app, "capture_selection", "Capture Screen…", false, None::<&str>)?;
            let shot_full_item = MenuItem::with_id(
                app,
                "capture_full",
                "Capture Full Screen",
                false,
                None::<&str>,
            )?;
            let show_item = MenuItem::with_id(app, "show", "Show Rekk", true, None::<&str>)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit Rekk", true, None::<&str>)?;
            let separator = tauri::menu::PredefinedMenuItem::separator(app)?;

            let menu = Menu::with_items(
                app,
                &[
                    &record_item,
                    &pause_item,
                    &mark_item,
                    &shot_item,
                    &shot_full_item,
                    &separator,
                    &show_item,
                    &quit_item,
                ],
            )?;

            // One waveform silhouette per state, swapped by `update_tray_state`.
            // Falls back to the app icon only if an asset fails to decode.
            let icon = tray_icon(TrayState::Idle).or_else(|| app.default_window_icon().cloned());
            let mut tray_builder = tauri::tray::TrayIconBuilder::new()
                .menu(&menu)
                .tooltip("Rekk — idle")
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "record_toggle" => action_toggle_record(app),
                    "pause_toggle" => action_toggle_pause(app),
                    "mark" => action_mark(app),
                    "capture_selection" => action_capture(app, screenshot::CaptureMode::Selection),
                    "capture_full" => action_capture(app, screenshot::CaptureMode::FullScreen),
                    "show" => {
                        if let Some(window) = app.get_webview_window("main") {
                            let _ = window.show();
                            let _ = window.set_focus();
                        }
                    }
                    // Explicit `app.exit(0)` rather than a `PredefinedMenuItem::quit`
                    // (plan 07 §3.6 mitigation): this is the one path guaranteed to
                    // actually terminate the process regardless of how `Cmd+Q` and
                    // the on_window_event hide-not-close interact on this Tauri
                    // version — unverified without running the real binary (§8 risk).
                    "quit" => app.exit(0),
                    _ => {}
                });
            if let Some(icon) = icon {
                tray_builder = tray_builder.icon(icon);
            }
            let tray = tray_builder.build(app)?;
            // Template mode: macOS ignores the icon's colors and recolors the alpha
            // mask for the current menu bar (light/dark, and inverted while the menu
            // is open). Without this the icons render as flat black on a dark bar.
            #[cfg(target_os = "macos")]
            let _ = tray.set_icon_as_template(true);

            let _ = TRAY.set(tray);
            let _ = TRAY_RECORD_ITEM.set(record_item);
            let _ = TRAY_PAUSE_ITEM.set(pause_item);
            let _ = TRAY_MARK_ITEM.set(mark_item);
            let _ = TRAY_SHOT_ITEMS.set(vec![shot_item, shot_full_item]);

            let failed = register_hotkeys(&handle, &config::get().hotkeys);
            if !failed.is_empty() {
                eprintln!("rekk: hotkeys failed to register at startup: {failed:?}");
            }

            // Started unconditionally, same as the hotkey registration above:
            // `enqueue_if_enabled` is the actual on/off switch, checked per job
            // against the live config, so an idle consumer thread here costs
            // nothing when the webhook is (as it is by default) disabled.
            webhook::spawn_webhook_worker(handle.clone());

            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
