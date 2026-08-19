import { Fragment, useEffect, useMemo, useRef, useState, type RefObject } from "react";
import { convertFileSrc, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow, LogicalSize } from "@tauri-apps/api/window";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open as openDialog } from "@tauri-apps/plugin-dialog";
import { formatTime } from "./format";
import {
  resizeSteps,
  WINDOW_CLOSED,
  WINDOW_MINI,
  WINDOW_OPEN,
  type WindowSize,
} from "./window";
import "./App.css";

type RecordingStarted = {
  path: string;
  sample_rate: number;
  channels: number;
  input_device: string;
  system_audio: string;
};

type RecordingStopped = {
  path: string;
  duration_ms: number;
};

/// Plan 09: the `.wav` a recording is captured into is replaced by a verified
/// `.flac` on a background thread, so `path` here is not the final one.
type EncodeStarted = { source_path: string };
type EncodeEvent = {
  path: string;
  source_path: string;
  bytes_before: number;
  bytes_after: number;
};
type EncodeFailed = { source_path: string; message: string };

type MeterEvent = {
  mic_peak: number;
  mic_rms: number;
  system_peak: number;
  system_rms: number;
  elapsed_ms: number;
};

type Speaker = "me" | "them" | null;

type TranscriptResult = {
  text_path: string;
  text: string;
  language: string;
  segment_count: number;
  segments: TranscriptSegment[];
  doc_path: string | null;
};

type TranscriptSegment = {
  path: string;
  index: number;
  start: number;
  end: number;
  text: string;
  speaker: Speaker;
};

type TranscriptDone = {
  path: string;
  language: string;
  segment_count: number;
  pass: string;
  is_final: boolean;
};

type TranscriptStarted = {
  path: string;
  model: string;
  language: string;
  audio_seconds: number;
  pass: string;
  pass_total: number;
  pass_index: number;
};

type AnchoredMark = {
  at_ms: number;
  label: string | null;
  segment_index: number | null;
  /// Screenshot pinned to this moment (plan 13): the file name as stored in the
  /// sidecar, plus the absolute path the backend resolved it to — deriving that
  /// path is Rust's job, not the frontend's.
  image: string | null;
  image_path: string | null;
};

type TranscriptDoc = {
  version: number;
  audio: string;
  created_at: string;
  duration_ms: number;
  model: string;
  language: string;
  channels: { mic: boolean; system: boolean };
  segments: TranscriptSegment[];
  anchored_marks: AnchoredMark[];
  summary: SummaryDoc | null;
};

type Mark = {
  at_ms: number;
  label: string | null;
  image?: string | null;
};

/// Interactive crosshair, or the whole screen with no interaction at all — the
/// one to use while sharing the screen, since the crosshair is visible to
/// everyone else in the call (plan 13 §3.2).
type CaptureMode = "selection" | "full_screen";

type AudioGain = {
  auto: boolean;
  mic_gain_db: number;
  system_gain_db: number;
};

const GAIN_OPTIONS = [-6, 0, 3, 6, 9, 12, 15, 18, 24];

type HotkeyAction = "start_stop" | "pause_resume" | "mark" | "screenshot";
type HotkeysConfig = Record<HotkeyAction, string>;

type ShortcutRegisterFailed = {
  action: string;
  shortcut: string;
};

// Cmd/Ctrl/Alt/Shift/Super + a final key, 1-3 modifiers. Matches what
// global_hotkey's parser (tauri-plugin-global-shortcut) accepts — a rebind
// that fails this never reaches the backend to fail there too.
const HOTKEY_PATTERN = /^([A-Za-z]+\+){1,3}[A-Za-z0-9]+$/;

const HOTKEY_ROWS: Array<[HotkeyAction, string]> = [
  ["start_stop", "start / stop"],
  ["pause_resume", "pause / resume"],
  ["mark", "mark moment"],
  ["screenshot", "capture screen"],
];

type ExportFormat = "markdown" | "srt" | "vtt";

type ExportResult = {
  file_path: string;
  content: string;
  degraded: boolean;
};

type Lang = "auto" | "es" | "en";
const LANG_LABEL: Record<Lang, string> = { auto: "AUTO", es: "ES", en: "EN" };

type RecordingEntry = {
  path: string;
  name: string;
  duration_ms: number;
  size_bytes: number;
  modified_secs: number;
  has_transcript: boolean;
  has_sidecar: boolean;
  model: string | null;
  language: string | null;
  is_imported: boolean;
  original_name: string | null;
};

// Matches import::SUPPORTED_EXTENSIONS (src-tauri/src/import.rs) and the
// dialog's own file filter below — kept as one list so drag&drop and the
// picker never disagree about what "supported" means.
const IMPORT_EXTENSIONS = ["m4a", "mp3", "wav", "aac", "mp4", "mov"];

type ImportProgress = { source_path: string; percent: number };

type Drawer = "closed" | "files" | "transcript" | "setup";

type ModelStatus = {
  id: string;
  label: string;
  file: string;
  // Always 0 for an imported model — nothing published it, so there is no
  // expected size to show or to draw a progress bar against.
  bytes: number;
  downloaded: boolean;
  local_bytes: number;
  imported: boolean;
};

type SetupStatus = {
  mic_permission: string;
  screen_permission: string;
  models_dir: string;
  models: ModelStatus[];
  capture_sample_rate: number;
  storage_sample_rate: number;
  storage_channels: number;
  storage_bits_per_sample: number;
};

type DownloadProgress = {
  model: string;
  downloaded: number;
  total: number;
};

// Webhook (plan 05) — the one place recording content can leave the machine.
// Mirrors src-tauri/src/config.rs::WebhookConfig field-for-field.
type WebhookTrigger = "recording_stopped" | "transcript_done" | "both";
type PayloadScope = "metadata_only" | "metadata_and_text" | "metadata_and_segments";

type WebhookConfig = {
  enabled: boolean;
  url: string;
  trigger: WebhookTrigger;
  payload_scope: PayloadScope;
  auth_header: string | null;
};

const WEBHOOK_CONFIG_DEFAULT: WebhookConfig = {
  enabled: false,
  url: "",
  trigger: "transcript_done",
  payload_scope: "metadata_only",
  auth_header: null,
};

// Idle reminder (plan 11) — on by default: it only ever asks a question, it
// never stops a recording on its own.
type IdleReminderConfig = { enabled: boolean; minutes: number };
type IdleWarning = { silent_ms: number; elapsed_ms: number };

const IDLE_CONFIG_DEFAULT: IdleReminderConfig = { enabled: true, minutes: 10 };
const IDLE_MINUTE_OPTIONS = [5, 10, 15, 30, 60];

// Storage layout (plan 12). Only ever consulted when a new recording starts:
// nothing already on disk is moved or reinterpreted when this changes.
type StorageLayout = "folder" | "flat";
type StorageConfig = { layout: StorageLayout };

const STORAGE_CONFIG_DEFAULT: StorageConfig = { layout: "folder" };

type WebhookStatus = {
  path: string;
  event: "recording_stopped" | "transcript_done";
  attempt: number;
  outcome: "sent" | "retrying" | "failed";
  status_code: number | null;
  error: string | null;
};

type TestWebhookResult = { status_code: number; latency_ms: number };

// Summarization (plan 06) — Ollama on localhost by default; a compatible-OpenAI
// endpoint is opt-in. Mirrors src-tauri/src/config.rs::SummaryProviderConfig and
// src-tauri/src/summarize.rs field-for-field.
type SummaryProviderKind = "ollama" | "openai_compatible";

type SummaryProviderConfig = {
  kind: SummaryProviderKind;
  base_url: string;
  api_key: string | null;
  model: string;
};

const SUMMARY_CONFIG_DEFAULT: SummaryProviderConfig = {
  kind: "ollama",
  base_url: "http://localhost:11434",
  api_key: null,
  model: "",
};

type ProviderTestResult = { ok: boolean; message: string; models?: string[] | null };

type ActionItem = { text: string; owner: "me" | "them" | null; due: string | null };

type SummaryDoc = {
  version: number;
  generated_at: string;
  provider: SummaryProviderKind;
  model: string;
  language: string;
  narrative: string;
  key_points: string[];
  action_items: ActionItem[];
  parse_fallback: boolean;
  stale: boolean;
};

type SummaryMode = "single" | "map_reduce";
type SummaryStage = "map" | "reduce";

type SummaryStartedEvent = {
  path: string;
  provider: SummaryProviderKind;
  model: string;
  mode: SummaryMode;
  chunk_count: number;
};
type SummaryChunkProgressEvent = { path: string; chunk_index: number; chunk_count: number };
type SummaryDeltaEvent = { path: string; stage: SummaryStage; text: string };
type SummaryDoneEvent = { path: string; summary: SummaryDoc };
type SummaryErrorEvent = { path: string; message: string };

type TranscriptTab = "text" | "summary";

/** Where in a recording a search term was found (plan 17 §3.5). */
type Snippet = { at_ms: number | null; text: string };
type SearchHit = {
  path: string;
  name: string;
  modified_secs: number;
  duration_ms: number;
  snippets: Snippet[];
  matched_in: string[];
};

/** Mirrors `config::MAX_PROMPT_TERMS`; the backend validates, this only warns early. */
const MAX_PROMPT_TERMS = 200;
/** Long enough that typing does not fire a pass per keystroke (plan 17 §3.3). */
const SEARCH_DEBOUNCE_MS = 200;

type AppConfig = {
  version: number;
  whisper: { model: string; language: string; vad: boolean; prompt_terms: string };
  hotkeys: HotkeysConfig;
  webhook: WebhookConfig;
  summary: SummaryProviderConfig;
  idle_reminder: IdleReminderConfig;
  storage: StorageConfig;
};
type RecState = "idle" | "rec" | "paused";
// "warn" is distinct from "error": nothing failed, but the action just taken
// deserves the same visual weight — right now that's only the webhook's
// enabled toggle, since it is the moment recording content starts leaving
// the machine.
type ToastKind = "error" | "info" | "ok" | "warn";
type Toast = { id: number; message: string; kind: ToastKind; revealPath?: string };

const WAVE_ROWS = 3;
/** The pinned strip is one row tall, so its wave is a single line of ramp. */
const MINI_WAVE_ROWS = 1;
const RAMP = ["·", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
/** Matches the backend's meter cadence (lib.rs emits every 33 ms). */
const WAVE_TICK_MS = 33;
/** Columns of level history kept; comfortably more than either wave shows. */
const WAVE_HISTORY = 256;

/**
 * Moves the window to `target`, one call at a time and in the order
 * `resizeSteps` gives them — awaited in sequence on purpose, since firing both
 * at once puts the silent clamp back in play (plan 14 §3.1).
 */
async function applyWindowSize(target: WindowSize) {
  const win = getCurrentWindow();
  for (const step of resizeSteps(target)) {
    const size = new LogicalSize(step.size.width, step.size.height);
    try {
      if (step.call === "setMinSize") await win.setMinSize(size);
      else await win.setSize(size);
    } catch {
      // Not worth a toast: the window either moved or it did not, and either
      // way what is on screen is a window the user can still use.
      return;
    }
  }
}

/**
 * How many monospace columns fit inside `ref`'s box, measured against that
 * element's own computed font. `enabled` gates the observer as well as the
 * measurement: only one of the two waves is mounted at a time, and observing
 * the unmounted one would freeze its count at a stale width.
 */
function useWaveCols(
  ref: RefObject<HTMLPreElement | null>,
  fallback: number,
  min: number,
  enabled: boolean,
) {
  const [cols, setCols] = useState(fallback);
  useEffect(() => {
    const el = ref.current;
    if (!enabled || !el) return;
    const measure = () => {
      const probe = document.createElement("span");
      probe.style.font = getComputedStyle(el).font;
      probe.style.visibility = "hidden";
      probe.style.position = "absolute";
      probe.textContent = "M".repeat(40);
      document.body.appendChild(probe);
      const charW = probe.getBoundingClientRect().width / 40;
      document.body.removeChild(probe);
      setCols(Math.max(min, Math.floor(el.clientWidth / charW) - 1));
    };
    measure();
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    window.addEventListener("resize", measure);
    return () => {
      ro.disconnect();
      window.removeEventListener("resize", measure);
    };
  }, [enabled]);
  return cols;
}

function App() {
  const [recState, setRecState] = useState<RecState>("idle");
  const [recording, setRecording] = useState<RecordingStarted | null>(null);
  const [lastFile, setLastFile] = useState<string>("");
  const [activeFile, setActiveFile] = useState<RecordingEntry | null>(null);
  const [files, setFiles] = useState<RecordingEntry[]>([]);
  const [drawer, setDrawer] = useState<Drawer>("closed");
  const [transcript, setTranscript] = useState("");
  const [segments, setSegments] = useState<TranscriptSegment[]>([]);
  const [isTranscribing, setIsTranscribing] = useState(false);
  const [lang, setLang] = useState<Lang>("es");
  const [detectedLang, setDetectedLang] = useState("");
  const [attributeSpeakers, setAttributeSpeakers] = useState(true);
  const [pass, setPass] = useState<{ index: number; total: number } | null>(null);
  const transcribingForRef = useRef<string>("");
  const summaryForRef = useRef<string>("");
  const [toasts, setToasts] = useState<Toast[]>([]);
  // Paths currently mid-import (plan 08) — drives the "IMPORTING…" head-btn
  // state so a second drop/pick while one is running does not look ignored.
  const [importingPaths, setImportingPaths] = useState<string[]>([]);
  const [importProgress, setImportProgress] = useState(0);
  // The `.wav` currently being converted to FLAC (plan 09), if any. Nothing may
  // read that path until the conversion resolves — it is about to be deleted.
  const [encodingPath, setEncodingPath] = useState("");
  // Set by stopRec so the encode listeners know to start the transcription
  // themselves, on whatever path the recording ended up at.
  const transcribeAfterEncodeRef = useRef<string>("");
  const [pendingTranscribe, setPendingTranscribe] = useState("");
  const transcribeStartedForRef = useRef<string>("");
  const toastIdRef = useRef(0);
  const pushToast = (message: string, kind: ToastKind = "error", revealPath?: string) => {
    const id = ++toastIdRef.current;
    setToasts((prev) => [...prev, { id, message, kind, revealPath }]);
    window.setTimeout(() => {
      setToasts((prev) => prev.filter((t) => t.id !== id));
    }, 4500);
  };
  const setError = (message: string) => {
    if (message) pushToast(message, "error");
  };
  const [elapsedMs, setElapsedMs] = useState(0);
  const [micOn, setMicOn] = useState(true);
  const [sysOn, setSysOn] = useState(true);
  const [aecOn, setAecOn] = useState(true);
  const [isPinned, setIsPinned] = useState(false);
  const [setup, setSetup] = useState<SetupStatus | null>(null);
  const [activeModel, setActiveModel] = useState<string>("small");
  const [downloading, setDownloading] = useState<string>("");
  const [downloadProgress, setDownloadProgress] = useState<DownloadProgress | null>(null);
  // Deleting a model throws away up to 3 GB that only a re-download brings back,
  // so the button asks once. Holds the model id awaiting confirmation (plan 10 §3.1).
  const [confirmDeleteModel, setConfirmDeleteModel] = useState<string>("");
  // Model chosen for the *next* pass in the transcript drawer. Deliberately
  // separate from `activeModel`: picking a model for one re-transcription is not
  // the same as changing the app's default (plan 10 §3.4).
  const [redoModel, setRedoModel] = useState<string>("");
  const [transcribeProgress, setTranscribeProgress] = useState<number>(-1);
  const [meter, setMeter] = useState<MeterEvent>({
    mic_peak: 0,
    mic_rms: 0,
    system_peak: 0,
    system_rms: 0,
    elapsed_ms: 0,
  });

  // The waveform is the real signal: one column per meter tick (~30 Hz),
  // scrolling left. `waveGen` bumps whenever a column lands so the render
  // memos below re-run exactly when there is something new to draw.
  const waveHistRef = useRef<number[]>([]);
  const lastMeterAtRef = useRef(0);
  const [waveGen, setWaveGen] = useState(0);
  const waveRef = useRef<HTMLPreElement | null>(null);
  const miniWaveRef = useRef<HTMLPreElement | null>(null);
  // Only one of the two waves is mounted at a time — the LCD's, or the pinned
  // strip's (plan 14 §3.1).
  const waveCols = useWaveCols(waveRef, 48, 20, !isPinned);
  const miniWaveCols = useWaveCols(miniWaveRef, 14, 8, isPinned);
  // The meter listener below lives in a mount-once effect, so it reads the
  // mute toggles through refs rather than through its (stale) closure.
  const micOnRef = useRef(true);
  const sysOnRef = useRef(true);
  const transcriptBodyRef = useRef<HTMLDivElement | null>(null);

  // Bookmarks / hotkeys / tray (plan 07)
  const [marks, setMarks] = useState<AnchoredMark[]>([]);
  const [markFlash, setMarkFlash] = useState(false);
  const [shotFlash, setShotFlash] = useState(false);
  const [hotkeys, setHotkeys] = useState<HotkeysConfig>({
    start_stop: "Cmd+Alt+R",
    pause_resume: "Cmd+Alt+P",
    mark: "Cmd+Alt+M",
    screenshot: "Cmd+Alt+S",
  });
  // Actions whose registration failed, keyed by action, valued by the
  // shortcut string that failed — surfaced red in Setup instead of silently
  // dropped (00-CONTEXT.md's explicit ask).
  const [failedShortcuts, setFailedShortcuts] = useState<Record<string, string>>({});
  const [rebindAction, setRebindAction] = useState<HotkeyAction | null>(null);
  const [audioGain, setAudioGain] = useState<AudioGain>({
    auto: true,
    mic_gain_db: 9,
    system_gain_db: 0,
  });
  const [autoGainDb, setAutoGainDb] = useState(0);
  const [gainSaving, setGainSaving] = useState(false);
  const [rebindValue, setRebindValue] = useState("");

  // Idle reminder (plan 11). `idleWarning` is non-null only between the event
  // and the user answering it — the recording keeps running either way.
  const [idleConfig, setIdleConfig] = useState<IdleReminderConfig>(IDLE_CONFIG_DEFAULT);
  const [idleSaving, setIdleSaving] = useState(false);
  const [idleWarning, setIdleWarning] = useState<IdleWarning | null>(null);

  // Storage layout (plan 12).
  const [storageConfig, setStorageConfig] = useState<StorageConfig>(STORAGE_CONFIG_DEFAULT);
  const [storageSaving, setStorageSaving] = useState(false);

  // Webhook (plan 05). `webhookConfig` is the last-saved state (drives the
  // topbar badge); the two drafts let the URL/auth text fields be edited
  // without firing a save — and a validation error — on every keystroke.
  const [webhookConfig, setWebhookConfig] = useState<WebhookConfig>(WEBHOOK_CONFIG_DEFAULT);
  const [webhookUrlDraft, setWebhookUrlDraft] = useState("");
  const [webhookAuthDraft, setWebhookAuthDraft] = useState("");
  const [webhookSaving, setWebhookSaving] = useState(false);
  const [webhookTesting, setWebhookTesting] = useState(false);
  const [webhookLog, setWebhookLog] = useState<WebhookStatus[]>([]);

  // Summarization (plan 06). Drafts let the URL/key/model fields be edited
  // without saving on every keystroke, same split as the webhook fields above.
  const [summaryConfig, setSummaryConfig] = useState<SummaryProviderConfig>(SUMMARY_CONFIG_DEFAULT);
  const [summaryBaseUrlDraft, setSummaryBaseUrlDraft] = useState(SUMMARY_CONFIG_DEFAULT.base_url);
  const [summaryApiKeyDraft, setSummaryApiKeyDraft] = useState("");
  const [summaryModelDraft, setSummaryModelDraft] = useState("");
  const [summarySaving, setSummarySaving] = useState(false);
  const [summaryTesting, setSummaryTesting] = useState(false);
  const [summaryTestResult, setSummaryTestResult] = useState<ProviderTestResult | null>(null);
  const [ollamaModels, setOllamaModels] = useState<string[]>([]);
  // Whether the *draft* provider config is loopback — checked in Rust (§3.3)
  // so this never re-implements host parsing in JS. Defaults to true (silent,
  // no false-positive warning) until the check resolves.
  const [summaryIsLocal, setSummaryIsLocal] = useState(true);
  const [transcriptTab, setTranscriptTab] = useState<TranscriptTab>("text");
  const [summary, setSummary] = useState<SummaryDoc | null>(null);
  const [summaryGenerating, setSummaryGenerating] = useState(false);
  const [summaryMode, setSummaryMode] = useState<SummaryMode | null>(null);
  const [summaryChunkProgress, setSummaryChunkProgress] = useState<{ index: number; total: number } | null>(null);
  // Accumulated text of the *current* stage's streaming delta — shown while
  // generating so the 472px window is never silent for the 30-90s a real
  // model can take (§3.4's whole reason for choosing streaming over a
  // single blocking call).
  const [summaryStreamText, setSummaryStreamText] = useState("");

  // Decode settings (plan 15). `vadEnabled` mirrors the saved value; the glossary
  // gets a draft so the field can be typed in before it is committed, same as the
  // webhook/summary text fields.
  const [vadEnabled, setVadEnabled] = useState(true);
  const [promptTerms, setPromptTerms] = useState("");
  const [promptTermsDraft, setPromptTermsDraft] = useState("");
  const [decodeSaving, setDecodeSaving] = useState(false);

  // Library search (plan 17). `query` is what is typed; the backend is only asked
  // once the debounce below fires.
  const [query, setQuery] = useState("");
  const [searchHits, setSearchHits] = useState<SearchHit[]>([]);
  const [searching, setSearching] = useState(false);
  const searchInputRef = useRef<HTMLInputElement | null>(null);
  /** Segment to scroll to once the transcript view has rendered, from a snippet click. */
  const pendingSeekRef = useRef<number | null>(null);

  const tf = useMemo(() => formatTime(elapsedMs), [elapsedMs]);
  const stateClass =
    recState === "rec"
      ? "state-rec"
      : recState === "paused"
        ? "state-paused"
        : isTranscribing
          ? "state-transcribing"
          : "state-idle";
  const stateText = isTranscribing
    ? transcribeProgress > 0
      ? `TRANSCRIBING ${transcribeProgress}%`
      : "TRANSCRIBING"
    : recState === "rec"
      ? "RECORDING"
      : recState === "paused"
        ? "PAUSED"
        : lastFile
          ? "READY"
          : "IDLE";
  const liveSession =
    activeFile === null && (recState === "rec" || recState === "paused");

  // listen to streaming transcript segments
  useEffect(() => {
    const dispose = listen<TranscriptSegment>("transcript-segment", (event) => {
      const seg = event.payload;
      if (transcribingForRef.current && seg.path !== transcribingForRef.current) return;
      setSegments((prev) => [...prev, seg]);
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // Nothing has been heard on either channel for the configured window. Rust
  // has already brought the window to the front; all that is left is to ask.
  useEffect(() => {
    const dispose = listen<IdleWarning>("recording-idle", (event) => {
      setIdleWarning(event.payload);
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // The input stream can die mid-recording — headphones unplugged, a Bluetooth
  // device dropping. Without this the UI kept showing RECORDING over a file that
  // had stopped growing.
  useEffect(() => {
    const dispose = listen<{ reason: string }>("recording-failed", (event) => {
      pushToast(`recording stopped · ${event.payload.reason}`, "error");
      // Finalize what was captured rather than leaving the writer open.
      void stopRec();
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, [recState]);

  useEffect(() => {
    const dispose = listen<TranscriptDone>("transcript-done", (event) => {
      const payload = event.payload;
      if (transcribingForRef.current && payload.path !== transcribingForRef.current) return;
      setDetectedLang(payload.language || "");
      // Passes arrive one whole channel at a time, so segments stream in speaker
      // order rather than time order. Re-sort once everything is in.
      if (payload.is_final) {
        setSegments((prev) =>
          [...prev]
            .sort((a, b) => a.start - b.start)
            .map((seg, i) => ({ ...seg, index: i })),
        );
        setTranscribeProgress(100);
      }
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const dispose = listen<{ path: string; percent: number }>(
      "transcript-progress",
      (event) => {
        const { path, percent } = event.payload;
        if (transcribingForRef.current && path !== transcribingForRef.current) return;
        setTranscribeProgress(percent);
      },
    );
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const dispose = listen<TranscriptStarted>("transcript-started", (event) => {
      const { path, model, language, pass_index, pass_total } = event.payload;
      if (transcribingForRef.current && path !== transcribingForRef.current) return;
      setTranscribeProgress(0);
      setPass({ index: pass_index, total: pass_total });
      const of = pass_total > 1 ? ` · ${pass_index}/${pass_total}` : "";
      pushToast(`whisper · ${model} · ${language.toUpperCase()} running${of}`, "info");
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // listen to audio meter events
  useEffect(() => {
    const unlisten = listen<MeterEvent>("audio-meter", (event) => {
      const payload = event.payload;
      setMeter((previous) => ({
        mic_peak: Math.max(payload.mic_peak, previous.mic_peak * 0.82),
        mic_rms: Math.max(payload.mic_rms, previous.mic_rms * 0.76),
        system_peak: Math.max(payload.system_peak, previous.system_peak * 0.82),
        system_rms: Math.max(payload.system_rms, previous.system_rms * 0.76),
        elapsed_ms: payload.elapsed_ms,
      }));
      setElapsedMs(payload.elapsed_ms);
      // One waveform column per tick, straight off this block's peaks — no
      // decay, no synthesis. A muted source contributes nothing, same as the
      // meters. The 0.7 exponent lifts quiet speech into the visible range.
      const peak = Math.max(
        micOnRef.current ? payload.mic_peak : 0,
        sysOnRef.current ? payload.system_peak : 0,
      );
      lastMeterAtRef.current = performance.now();
      pushWaveSample(Math.min(1, Math.pow(peak, 0.7) * 1.4));
    });
    return () => {
      unlisten.then((dispose) => dispose());
    };
  }, []);

  // load files + setup + persisted config on mount
  useEffect(() => {
    void refreshFiles();
    void refreshSetup();
    void loadConfig();
    void invoke<AudioGain>("get_audio_gain").then(setAudioGain).catch(() => {});
  }, []);

  // Debounced: re-checks with Rust (never re-implemented in JS, §3.3) whenever
  // the *draft* provider config changes, so the "leaving this machine" banner
  // reacts as the user types a new base URL, not only after saving.
  useEffect(() => {
    const draft = { kind: summaryConfig.kind, base_url: summaryBaseUrlDraft.trim(), api_key: null, model: "" };
    const timer = window.setTimeout(() => {
      invoke<boolean>("is_summary_provider_local", { config: draft })
        .then(setSummaryIsLocal)
        .catch(() => undefined);
    }, 250);
    return () => window.clearTimeout(timer);
  }, [summaryConfig.kind, summaryBaseUrlDraft]);

  // webhook delivery outcomes — logged always, toasted only on a terminal
  // state (sent/failed) so a mid-flight retry does not spam the toast stack.
  useEffect(() => {
    const dispose = listen<WebhookStatus>("webhook-status", (event) => {
      const status = event.payload;
      setWebhookLog((prev) => [status, ...prev].slice(0, 8));
      if (status.outcome === "sent") {
        pushToast(`webhook sent · ${status.event} · ${status.status_code}`, "ok");
      } else if (status.outcome === "failed") {
        pushToast(`webhook failed · ${status.event} · ${status.error ?? status.status_code}`, "error");
      }
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // Summarization streaming (plan 06) — same "events from a blocking thread"
  // pattern the transcript-* listeners above already use.
  useEffect(() => {
    const dispose = listen<SummaryStartedEvent>("summary-started", (event) => {
      const { path, mode, chunk_count } = event.payload;
      if (summaryForRef.current && path !== summaryForRef.current) return;
      setSummaryMode(mode);
      setSummaryChunkProgress(mode === "map_reduce" ? { index: 0, total: chunk_count } : null);
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const dispose = listen<SummaryChunkProgressEvent>("summary-chunk-progress", (event) => {
      const { path, chunk_index, chunk_count } = event.payload;
      if (summaryForRef.current && path !== summaryForRef.current) return;
      setSummaryChunkProgress({ index: chunk_index, total: chunk_count });
      setSummaryStreamText(""); // next chunk's map stage starts a fresh preview
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const dispose = listen<SummaryDeltaEvent>("summary-delta", (event) => {
      const { path, text } = event.payload;
      if (summaryForRef.current && path !== summaryForRef.current) return;
      setSummaryStreamText((prev) => prev + text);
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const dispose = listen<SummaryDoneEvent>("summary-done", (event) => {
      const { path, summary: doc } = event.payload;
      if (summaryForRef.current && path !== summaryForRef.current) return;
      setSummary(doc);
      pushToast(
        doc.parse_fallback ? "summary generated · unstructured output" : "summary generated",
        doc.parse_fallback ? "warn" : "ok",
      );
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  useEffect(() => {
    const dispose = listen<SummaryErrorEvent>("summary-error", (event) => {
      const { path, message } = event.payload;
      if (summaryForRef.current && path !== summaryForRef.current) return;
      setError(message);
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // download progress events
  useEffect(() => {
    const dispose = listen<DownloadProgress>("model-download-progress", (event) => {
      setDownloadProgress(event.payload);
      // The VAD model (plan 15) is fetched by the transcription itself, so nothing
      // wraps it the way `startModelDownload` wraps a model download and clears the
      // progress afterwards. Clear it here once it is done, or its 100% bar would
      // sit in Setup until the next download.
      const { model, downloaded, total } = event.payload;
      if (model === "vad" && total > 0 && downloaded >= total) {
        window.setTimeout(() => setDownloadProgress(null), 600);
      }
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // mark captured — fires for the mark button, the global shortcut and the
  // tray menu item alike, since all three call the same Rust command.
  useEffect(() => {
    const dispose = listen<Mark>("mark-added", (event) => {
      const shot = !!event.payload.image;
      pushToast(`${shot ? "shot" : "mark"} · ${fmtSecs(event.payload.at_ms / 1000)}`, "ok");
      // The flash lands on the button that did the work. In the pinned strip it
      // is the only confirmation there is room for, and the only one the user
      // can look at without leaving the call they are sharing (plan 14 §3.1).
      const setFlash = shot ? setShotFlash : setMarkFlash;
      setFlash(true);
      // Outlasts the 0.6s strip animation; cutting the class sooner would clip
      // the glow halfway through its decay.
      window.setTimeout(() => setFlash(false), 650);
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // a hotkey collided with another app's — surfaced as a toast plus a red row
  // in Setup, never dropped silently.
  useEffect(() => {
    const dispose = listen<ShortcutRegisterFailed>("shortcut-register-failed", (event) => {
      const { action, shortcut } = event.payload;
      setFailedShortcuts((prev) => ({ ...prev, [action]: shortcut }));
      pushToast(`hotkey ${shortcut} could not be registered — already in use`, "error");
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // Keeps recState honest when the transition came from the tray menu or a
  // global shortcut instead of this window's own buttons — those bypass IPC
  // entirely, so `invoke()` resolving is not how this window would otherwise
  // find out. Idempotent when it *was* this window's own action.
  useEffect(() => {
    const dispose = listen<string>("recording-state-changed", (event) => {
      const state = event.payload;
      if (state === "recording") setRecState("rec");
      else if (state === "paused") setRecState("paused");
      else if (state === "idle") {
        setRecState("idle");
        void refreshFiles();
      }
      // "transcribing" is tracked separately via transcript-started/-done.
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // Drag&drop import (plan 08). This is a native webview event, not a Tauri
  // IPC command — no capability entry needed (00-CONTEXT.md §3.6). Only
  // "drop" carries paths; "enter"/"over"/"leave" are ignored since the drawer
  // has no hover affordance to show and this window is too small to spare
  // one.
  useEffect(() => {
    const dispose = getCurrentWebview().onDragDropEvent((event) => {
      if (event.payload.type !== "drop") return;
      void importPaths(event.payload.paths);
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // Live percentage while a decode is running (throttled on the Rust side to
  // once every ~80ms) — success/failure toasts still come from importOne's
  // own await, this only feeds the "IMPORTING NN%" head-btn label.
  useEffect(() => {
    const dispose = listen<ImportProgress>("import-progress", (event) => {
      setImportProgress(event.payload.percent);
    });
    return () => {
      dispose.then((fn) => fn());
    };
  }, []);

  // FLAC conversion (plan 09). The recorder writes a `.wav`, a background
  // thread replaces it with a verified `.flac`, and these three events are the
  // only way the frontend learns the recording's final path.
  useEffect(() => {
    const disposers = [
      listen<EncodeStarted>("encode-started", (event) => {
        setEncodingPath(event.payload.source_path);
      }),
      listen<EncodeEvent>("encode-done", (event) => {
        const { path, source_path, bytes_before, bytes_after } = event.payload;
        setEncodingPath("");
        // Functional updates: this listener is registered once and would
        // otherwise compare against the state of the very first render.
        setLastFile((prev) => (prev === source_path ? path : prev));
        setActiveFile((prev) => (prev && prev.path === source_path ? { ...prev, path } : prev));
        void refreshFiles();
        if (bytes_before > 0) {
          const saved = Math.round((1 - bytes_after / bytes_before) * 100);
          pushToast(`flac · ${fmtMB(bytes_after)} · −${saved}%`, "ok");
        }
        if (transcribeAfterEncodeRef.current === source_path) {
          transcribeAfterEncodeRef.current = "";
          setPendingTranscribe(path);
        }
      }),
      listen<EncodeFailed>("encode-failed", (event) => {
        const { source_path, message } = event.payload;
        setEncodingPath("");
        // The `.wav` survived, so this is a missed saving, not a lost
        // recording — said plainly rather than as a hard error.
        pushToast(`kept as wav · ${message}`, "warn");
        if (transcribeAfterEncodeRef.current === source_path) {
          transcribeAfterEncodeRef.current = "";
          setPendingTranscribe(source_path);
        }
      }),
    ];
    return () => {
      disposers.forEach((d) => d.then((fn) => fn()));
    };
  }, []);

  // Runs the post-stop transcription outside the listener above, so it sees the
  // current model/language rather than whatever they were on first render.
  useEffect(() => {
    if (!pendingTranscribe) return;
    if (transcribeStartedForRef.current === pendingTranscribe) return;
    transcribeStartedForRef.current = pendingTranscribe;
    void runTranscribe({ path: pendingTranscribe } as RecordingEntry);
  }, [pendingTranscribe]);

  // resize window when the drawer toggles, or when pinning swaps the whole
  // window for the mini strip (plan 14 §3.1)
  useEffect(() => {
    const target = isPinned ? WINDOW_MINI : drawer === "closed" ? WINDOW_CLOSED : WINDOW_OPEN;
    void applyWindowSize(target);
  }, [drawer, isPinned]);

  const pushWaveSample = (value: number) => {
    const hist = waveHistRef.current;
    hist.push(value);
    if (hist.length > WAVE_HISTORY) hist.splice(0, hist.length - WAVE_HISTORY);
    setWaveGen((g) => g + 1);
  };

  useEffect(() => {
    micOnRef.current = micOn;
    sysOnRef.current = sysOn;
  }, [micOn, sysOn]);

  // When the stream stops the meter events stop with it, so nothing would move
  // the history along — this keeps it scrolling until the last real column has
  // drifted off the display, then goes quiet (no re-renders while idle).
  useEffect(() => {
    const id = window.setInterval(() => {
      if (performance.now() - lastMeterAtRef.current < 150) return;
      if (!waveHistRef.current.some((v) => v > 0)) return;
      pushWaveSample(0);
    }, WAVE_TICK_MS);
    return () => window.clearInterval(id);
  }, []);

  const waveStr = useMemo(() => {
    return renderWave(latestCols(waveHistRef.current, waveCols), WAVE_ROWS);
  }, [waveGen, waveCols]);

  // Same history, same live levels, fewer columns and one row: the strip's
  // wave is the real signal, not decoration (plan 14 §3.1).
  const miniWaveStr = useMemo(() => {
    return renderWave(latestCols(waveHistRef.current, miniWaveCols), MINI_WAVE_ROWS);
  }, [waveGen, miniWaveCols]);

  // auto-scroll transcript when new segments arrive
  useEffect(() => {
    setPendingTxDelete("");
  }, [drawer]);

  useEffect(() => {
    // A pending seek from a search hit owns the scroll position for this render
    // (plan 17 §3.7); jumping to the bottom first would make it flicker.
    if (pendingSeekRef.current !== null) return;
    const el = transcriptBodyRef.current;
    if (el) el.scrollTop = el.scrollHeight;
  }, [segments.length, drawer]);

  /**
   * Scrolls to the moment a search snippet pointed at, once the segment rows for
   * the recording just opened actually exist.
   */
  useEffect(() => {
    const target = pendingSeekRef.current;
    if (target === null || segments.length === 0) return;
    pendingSeekRef.current = null;
    const body = transcriptBodyRef.current;
    if (!body) return;
    const rows = Array.from(body.querySelectorAll<HTMLElement>("[data-at-ms]"));
    // Nearest row at or before the moment: the snippet's timestamp is a segment
    // start, but nothing guarantees the sidecar has not been rewritten since the
    // search ran.
    let best: HTMLElement | null = null;
    for (const row of rows) {
      if (Number(row.dataset.atMs) <= target) best = row;
      else break;
    }
    (best ?? rows[0])?.scrollIntoView({ block: "center" });
  }, [segments]);

  async function refreshFiles() {
    try {
      const list = await invoke<RecordingEntry[]>("list_recordings");
      setFiles(list);
    } catch (err) {
      setError(String(err));
    }
  }

  /**
   * Library search (plan 17). Debounced because there is no index: each pass reads
   * the transcript of every recording, so one pass per keystroke is exactly what
   * §3.3 set out to avoid.
   */
  useEffect(() => {
    const trimmed = query.trim();
    if (!trimmed) {
      setSearchHits([]);
      setSearching(false);
      return;
    }
    setSearching(true);
    let cancelled = false;
    const timer = window.setTimeout(() => {
      invoke<SearchHit[]>("search_recordings", { query: trimmed })
        .then((hits) => {
          // A slower earlier pass must not overwrite a newer one's results.
          if (!cancelled) setSearchHits(hits);
        })
        .catch((err) => {
          if (!cancelled) pushToast(`search failed: ${err}`, "error");
        })
        .finally(() => {
          if (!cancelled) setSearching(false);
        });
    }, SEARCH_DEBOUNCE_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [query]);

  // Leaving the files drawer clears the query: coming back to a filtered list you
  // did not type into reads as recordings having gone missing.
  useEffect(() => {
    if (drawer !== "files") setQuery("");
  }, [drawer]);

  /**
   * `Cmd+F` focuses the search field. A **window** shortcut, not a global one: the
   * global-shortcut plugin (plan 07) would take `Cmd+F` away from every other app
   * on the machine, which is wildly out of proportion for this.
   */
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!(event.metaKey && event.key.toLowerCase() === "f")) return;
      if (drawer !== "files") return;
      event.preventDefault();
      searchInputRef.current?.focus();
      searchInputRef.current?.select();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [drawer]);

  // Import (plan 08). One path imports at a time — sequential rather than
  // Promise.all, so two large drops don't fight over CPU/GPU for the whisper
  // model this shares a machine with, and so toasts appear in drop order.
  async function importOne(path: string) {
    const name = path.split("/").pop() ?? path;
    const ext = name.split(".").pop()?.toLowerCase() ?? "";
    if (!IMPORT_EXTENSIONS.includes(ext)) {
      pushToast(`Formato no soportado: .${ext || "?"}`, "error");
      return;
    }
    setImportingPaths((prev) => [...prev, path]);
    setImportProgress(0);
    try {
      const entry = await invoke<RecordingEntry>("import_recording", { sourcePath: path });
      pushToast(`Importado: ${entry.original_name ?? entry.name}`, "ok");
      await refreshFiles();
    } catch (err) {
      pushToast(String(err), "error");
    } finally {
      setImportingPaths((prev) => prev.filter((p) => p !== path));
      setImportProgress(0);
    }
  }

  async function importPaths(paths: string[]) {
    for (const path of paths) {
      await importOne(path);
    }
  }

  async function pickImportFiles() {
    try {
      const selection = await openDialog({
        title: "Importar archivo…",
        multiple: true,
        filters: [{ name: "Audio/Video", extensions: IMPORT_EXTENSIONS }],
      });
      if (!selection) return;
      const paths = Array.isArray(selection) ? selection : [selection];
      void importPaths(paths);
    } catch (err) {
      setError(String(err));
    }
  }

  async function refreshSetup() {
    try {
      const status = await invoke<SetupStatus>("setup_status");
      setSetup(status);
    } catch (err) {
      setError(String(err));
    }
  }

  useEffect(() => {
    if (recState === "idle" || !audioGain.auto || drawer !== "setup") return;
    const id = window.setInterval(() => {
      void invoke<number>("current_auto_gain_db").then(setAutoGainDb).catch(() => {});
    }, 500);
    return () => window.clearInterval(id);
  }, [recState, audioGain.auto, drawer]);

  async function saveAudioGain(next: AudioGain) {
    setAudioGain(next);
    setGainSaving(true);
    try {
      await invoke("set_audio_gain", { audio: next });
    } catch (err) {
      setError(String(err));
    } finally {
      setGainSaving(false);
    }
  }

  async function loadConfig() {
    try {
      const cfg = await invoke<AppConfig>("get_config");
      if (cfg.whisper?.model) setActiveModel(cfg.whisper.model);
      const saved = cfg.whisper?.language;
      // A language written by another build could be anything; ignore what this
      // UI cannot represent rather than putting the selector in a dead state.
      if (saved === "auto" || saved === "es" || saved === "en") setLang(saved);
      // `?? true` rather than `?? false`: a config written by a build without the
      // field means "never chosen", and the default is on.
      setVadEnabled(cfg.whisper?.vad ?? true);
      setPromptTerms(cfg.whisper?.prompt_terms ?? "");
      setPromptTermsDraft(cfg.whisper?.prompt_terms ?? "");
      if (cfg.hotkeys) setHotkeys(cfg.hotkeys);
      if (cfg.webhook) {
        setWebhookConfig(cfg.webhook);
        setWebhookUrlDraft(cfg.webhook.url);
        setWebhookAuthDraft(cfg.webhook.auth_header ?? "");
      }
      if (cfg.idle_reminder) setIdleConfig(cfg.idle_reminder);
      if (cfg.storage) setStorageConfig(cfg.storage);
      if (cfg.summary) {
        setSummaryConfig(cfg.summary);
        setSummaryBaseUrlDraft(cfg.summary.base_url);
        setSummaryApiKeyDraft(cfg.summary.api_key ?? "");
        setSummaryModelDraft(cfg.summary.model);
        if (cfg.summary.kind === "ollama") void refreshOllamaModels(cfg.summary.base_url);
      }
    } catch (err) {
      setError(String(err));
    }
  }

  // Persists summarization settings. Validation (a reachable-looking base
  // URL, HTTPS-except-local) happens in Rust, same split as webhook config.
  async function saveSummaryConfig(next: SummaryProviderConfig) {
    setSummarySaving(true);
    try {
      await invoke("save_summary_config", { config: next });
      setSummaryConfig(next);
      pushToast("summarization settings saved", "ok");
    } catch (err) {
      setError(String(err));
    } finally {
      setSummarySaving(false);
    }
  }

  function currentSummaryDraft(): SummaryProviderConfig {
    return {
      ...summaryConfig,
      base_url: summaryBaseUrlDraft.trim(),
      api_key: summaryApiKeyDraft.trim() || null,
      model: summaryModelDraft.trim(),
    };
  }

  function saveSummaryKind(kind: SummaryProviderKind) {
    const next = { ...currentSummaryDraft(), kind };
    void saveSummaryConfig(next);
  }

  function saveSummaryFields() {
    void saveSummaryConfig(currentSummaryDraft());
  }

  function pickSummaryModel(model: string) {
    const next = { ...currentSummaryDraft(), model };
    setSummaryModelDraft(model);
    void saveSummaryConfig(next);
  }

  // Always run against the config the form currently shows, not just the
  // last-saved one — same "test what you're about to save" rule as
  // testWebhook — and never a real transcript (only `/api/tags` or `/models`
  // list calls; §3.2/3.1).
  async function testSummaryProvider() {
    setSummaryTesting(true);
    setSummaryTestResult(null);
    try {
      const draft = currentSummaryDraft();
      const result = await invoke<ProviderTestResult>("test_summary_provider", { config: draft });
      setSummaryTestResult(result);
      if (result.ok && result.models) setOllamaModels(result.models);
    } catch (err) {
      setSummaryTestResult({ ok: false, message: String(err) });
    } finally {
      setSummaryTesting(false);
    }
  }

  async function refreshOllamaModels(baseUrl?: string) {
    try {
      const models = await invoke<string[]>("list_ollama_models", {
        baseUrl: baseUrl ?? summaryBaseUrlDraft.trim(),
      });
      setOllamaModels(models);
    } catch {
      // Ollama not running is the expected first-run state (§3.2) — never a toast.
      setOllamaModels([]);
    }
  }

  async function generateSummary(forFile?: RecordingEntry | null) {
    const targetPath = forFile?.path ?? activeFile?.path ?? lastFile;
    if (!targetPath || summaryGenerating) return;
    setError("");
    setSummaryGenerating(true);
    setSummaryMode(null);
    setSummaryChunkProgress(null);
    setSummaryStreamText("");
    summaryForRef.current = targetPath;
    try {
      await invoke("generate_summary", { path: targetPath });
    } catch (err) {
      setError(String(err));
    } finally {
      setSummaryGenerating(false);
      summaryForRef.current = "";
      setSummaryChunkProgress(null);
      setSummaryStreamText("");
    }
  }

  async function cancelSummary() {
    try {
      await invoke("cancel_summary");
    } catch (err) {
      setError(String(err));
    }
  }

  // Persists webhook settings. Validation (HTTPS-except-local, URL required
  // when enabling) happens in Rust — a rejection here must leave the last-saved
  // config in place rather than optimistically applying the draft.
  async function saveWebhookConfig(next: WebhookConfig) {
    setWebhookSaving(true);
    try {
      await invoke("save_webhook_config", { config: next });
      setWebhookConfig(next);
      if (next.enabled) {
        pushToast("webhook enabled — recording content will leave this machine", "warn");
      } else {
        pushToast("webhook settings saved", "ok");
      }
    } catch (err) {
      setError(String(err));
    } finally {
      setWebhookSaving(false);
    }
  }

  // Persists the idle-reminder settings. The range check lives in Rust, same
  // split as the webhook and summarization sections.
  async function saveIdleConfig(next: IdleReminderConfig) {
    setIdleSaving(true);
    try {
      await invoke("save_idle_reminder_config", { config: next });
      setIdleConfig(next);
      if (!next.enabled) setIdleWarning(null);
    } catch (err) {
      setError(String(err));
    } finally {
      setIdleSaving(false);
    }
  }

  // Persists the storage layout. Existing recordings are never touched by
  // this — it only decides where the next one is written.
  async function saveStorageConfig(next: StorageConfig) {
    setStorageSaving(true);
    try {
      await invoke("set_storage_layout", { config: next });
      setStorageConfig(next);
    } catch (err) {
      setError(String(err));
    } finally {
      setStorageSaving(false);
    }
  }

  // "keep recording": drops the banner and restarts the silence counter. It
  // will not ask again until something is actually heard (plan 11 §3.4).
  async function keepRecording() {
    setIdleWarning(null);
    try {
      await invoke("dismiss_idle_warning");
    } catch (err) {
      setError(String(err));
    }
  }

  function stopFromIdleWarning() {
    setIdleWarning(null);
    void stopRec();
  }

  function toggleWebhookEnabled() {
    void saveWebhookConfig({
      ...webhookConfig,
      url: webhookUrlDraft.trim(),
      auth_header: webhookAuthDraft.trim() || null,
      enabled: !webhookConfig.enabled,
    });
  }

  function saveWebhookUrlAndAuth() {
    void saveWebhookConfig({
      ...webhookConfig,
      url: webhookUrlDraft.trim(),
      auth_header: webhookAuthDraft.trim() || null,
    });
  }

  function saveWebhookTrigger(trigger: WebhookTrigger) {
    void saveWebhookConfig({ ...webhookConfig, trigger });
  }

  function saveWebhookScope(payload_scope: PayloadScope) {
    void saveWebhookConfig({ ...webhookConfig, payload_scope });
  }

  // Always a synthetic payload (never a real recording) — the safe way to
  // debug a destination, per 05-webhook-on-finish.md §3.1 rule 5.
  async function testWebhook() {
    setWebhookTesting(true);
    try {
      const draft: WebhookConfig = {
        ...webhookConfig,
        url: webhookUrlDraft.trim(),
        auth_header: webhookAuthDraft.trim() || null,
      };
      const result = await invoke<TestWebhookResult>("test_webhook", { config: draft });
      const ok = result.status_code >= 200 && result.status_code < 300;
      pushToast(`test webhook · ${result.status_code} · ${result.latency_ms}ms`, ok ? "ok" : "error");
    } catch (err) {
      setError(String(err));
    } finally {
      setWebhookTesting(false);
    }
  }

  async function resendWebhook(path: string, e?: { stopPropagation: () => void }) {
    if (e) e.stopPropagation();
    try {
      await invoke("resend_webhook", { path });
      pushToast("webhook queued for resend", "ok");
    } catch (err) {
      setError(String(err));
    }
  }

  async function markMoment() {
    try {
      await invoke<Mark>("mark_moment");
    } catch (err) {
      setError(String(err));
    }
  }

  /// `null` back means the user pressed Esc during the selection: not an error,
  /// and deliberately silent — a cancelled capture leaves no trace anywhere else
  /// either (plan 13 §3.3).
  async function captureScreen(mode: CaptureMode) {
    try {
      await invoke<Mark | null>("capture_screenshot", { mode });
    } catch (err) {
      setError(String(err));
    }
  }

  async function saveHotkey(action: HotkeyAction, value: string) {
    const next = { ...hotkeys, [action]: value };
    try {
      const failed = await invoke<string[]>("save_hotkeys_config", { hotkeys: next });
      setHotkeys(next);
      setFailedShortcuts((prev) => {
        const copy = { ...prev };
        delete copy[action];
        for (const failedAction of failed) copy[failedAction] = next[failedAction as HotkeyAction];
        return copy;
      });
      if (failed.includes(action)) {
        pushToast(`"${value}" is already taken by another app — try a different combo`, "error");
      } else {
        pushToast(`hotkey saved · ${value}`, "ok");
      }
    } catch (err) {
      setError(String(err));
    } finally {
      setRebindAction(null);
      setRebindValue("");
    }
  }

  async function saveMarkLabel(index: number, label: string) {
    const path = activeFile?.path || lastFile;
    if (!path) return;
    try {
      await invoke("set_mark_label", { path, index, label });
      const trimmed = label.trim();
      setMarks((prev) =>
        prev.map((m, i) => (i === index ? { ...m, label: trimmed ? trimmed : null } : m)),
      );
    } catch (err) {
      setError(String(err));
    }
  }

  // Config is a preference, not an operation: a failed write should not interrupt
  // what the user is doing, so it warns and leaves the UI on the new value.
  function persistWhisperSettings(model: string, language: Lang) {
    // Deleting the last model leaves no id to persist as the default, and the
    // backend rightly refuses an empty one. Skip rather than raise a failure the
    // user cannot act on; picking a model later saves both fields together.
    if (!model) return;
    void invoke("set_whisper_settings", { model, language }).catch((err) => {
      pushToast(`could not save preferences: ${err}`, "error");
    });
  }

  /**
   * Persists the decode settings (plan 15). Separate command from
   * `set_whisper_settings` on purpose: that one takes model and language
   * positionally and is already wired to the model rows above.
   */
  async function saveDecodeSettings(nextVad: boolean, nextTerms: string) {
    setDecodeSaving(true);
    try {
      await invoke("set_whisper_decode_settings", {
        vad: nextVad,
        promptTerms: nextTerms,
      });
      setVadEnabled(nextVad);
      setPromptTerms(nextTerms);
      setPromptTermsDraft(nextTerms);
    } catch (err) {
      // Put the fields back to what is actually on disk, so what is on screen is
      // never a setting the backend rejected.
      setPromptTermsDraft(promptTerms);
      pushToast(`could not save decode settings: ${err}`, "error");
    } finally {
      setDecodeSaving(false);
    }
  }

  async function startModelDownload(modelId: string) {
    setDownloading(modelId);
    setDownloadProgress({ model: modelId, downloaded: 0, total: 0 });
    try {
      await invoke("download_model", { modelId });
      pushToast(`model "${modelId}" downloaded`, "ok");
      await refreshSetup();
    } catch (err) {
      setError(String(err));
    } finally {
      setDownloading("");
      setDownloadProgress(null);
    }
  }

  async function cancelModelDownload() {
    try {
      await invoke("cancel_model_download");
    } catch (err) {
      setError(String(err));
    }
  }

  async function deleteModel(modelId: string) {
    setConfirmDeleteModel("");
    try {
      await invoke("delete_model", { modelId });
      pushToast(`model "${modelId}" deleted`, "ok");
      await refreshSetup();
      // The backend repoints the active model when it was the one deleted, so
      // the id shown here has to come back from the config rather than be
      // guessed — and it can legitimately come back empty.
      const cfg = await invoke<AppConfig>("get_config");
      setActiveModel(cfg.whisper?.model ?? "");
    } catch (err) {
      setError(String(err));
    }
  }

  async function importModel() {
    try {
      const selection = await openDialog({
        multiple: false,
        directory: false,
        title: "Import a whisper model",
        filters: [{ name: "GGML model", extensions: ["bin"] }],
      });
      if (!selection) return;
      const path = Array.isArray(selection) ? selection[0] : selection;
      const status = await invoke<ModelStatus>("import_model", { sourcePath: path });
      pushToast(`model "${status.label}" imported`, "ok");
      await refreshSetup();
    } catch (err) {
      setError(String(err));
    }
  }

  async function openRecordingsDir() {
    try {
      await invoke("open_recordings_dir");
    } catch (err) {
      setError(String(err));
    }
  }

  async function openPrivacy(panel: "screen" | "microphone") {
    try {
      await invoke("open_privacy_settings", { panel });
    } catch (err) {
      setError(String(err));
    }
  }

  async function resetPermissions() {
    try {
      await invoke("reset_permissions");
      pushToast("permissions reset · restarting…", "ok");
      window.setTimeout(() => {
        void invoke("restart_app");
      }, 900);
    } catch (err) {
      setError(String(err));
    }
  }

  async function testPermission(kind: "mic" | "screen") {
    try {
      const cmd = kind === "mic" ? "request_mic_permission" : "request_screen_permission";
      const result = await invoke<string>(cmd);
      const label = kind === "mic" ? "microphone" : "system audio";
      // The probe may append a note ("· no audio playing"), so match the leading
      // state rather than the whole string. "audio only" is a pass: it means
      // capture worked without the full screen grant.
      const ok = /^(authorized|audio only)/.test(result);
      pushToast(`${label} · ${result}`, ok ? "ok" : "error");
      void refreshSetup();
    } catch (err) {
      setError(String(err));
    }
  }

  // Two-step, matching the model delete: one destructive click is too easy to
  // land on a row you only meant to open.
  const [pendingTxDelete, setPendingTxDelete] = useState<string>("");

  async function deleteTranscript(path: string, e: React.MouseEvent) {
    e.stopPropagation();
    if (pendingTxDelete !== path) {
      setPendingTxDelete(path);
      return;
    }
    setPendingTxDelete("");
    try {
      await invoke("delete_transcript", { path });
      pushToast("transcript deleted · audio and marks kept", "ok");
      if (activeFile?.path === path) {
        setSegments([]);
        setTranscript("");
        setMarks([]);
        setSummary(null);
      }
      await refreshFiles();
    } catch (err) {
      setError(String(err));
    }
  }

  async function revealRecording(path: string, e?: { stopPropagation: () => void }) {
    if (e) e.stopPropagation();
    try {
      await invoke("reveal_recording", { path });
    } catch (err) {
      setError(String(err));
    }
  }

  async function startRec() {
    if (recState !== "idle") return;
    setError("");
    setTranscript("");
    setSegments([]);
    setDetectedLang("");
    setActiveFile(null);
    setMarks([]);
    setSummary(null);
    setTranscriptTab("text");
    setIdleWarning(null);
    try {
      const started = await invoke<RecordingStarted>("start_recording");
      setRecording(started);
      setLastFile(started.path);
      setElapsedMs(0);
      setRecState("rec");
    } catch (err) {
      setError(String(err));
    }
  }

  async function stopRec() {
    if (recState === "idle") return;
    setIdleWarning(null);
    try {
      const stopped = await invoke<RecordingStopped>("stop_recording");
      setRecState("idle");
      setLastFile(stopped.path);
      setElapsedMs(stopped.duration_ms);
      void refreshFiles();
      setDrawer("transcript");
      // Transcription is kicked off by the encode-done/encode-failed listener
      // instead of here: reading the `.wav` while the encoder is about to
      // replace it with a `.flac` would race with its own deletion.
      transcribeAfterEncodeRef.current = stopped.path;
    } catch (err) {
      setError(String(err));
    }
  }

  async function togglePause() {
    if (recState === "rec") {
      try {
        await invoke("pause_recording");
        setRecState("paused");
      } catch (err) {
        setError(String(err));
      }
    } else if (recState === "paused") {
      try {
        await invoke("resume_recording");
        setRecState("rec");
      } catch (err) {
        setError(String(err));
      }
    }
  }

  // `overrideModel` is for one pass only and is never persisted: choosing a
  // model to re-run with is not the same as changing the default (plan 10 §3.4).
  // Stop is deliberate, not a failure: the backend answers with a known string
  // so the toast stays neutral and nothing gets written to disk.
  async function cancelTranscribe() {
    try {
      await invoke("cancel_transcribe");
    } catch (err) {
      setError(String(err));
    }
  }

  async function runTranscribe(
    forFile?: RecordingEntry | null,
    overrideLang?: Lang,
    overrideModel?: string,
  ) {
    const targetPath = forFile?.path ?? lastFile;
    if (!targetPath || isTranscribing) return;
    // The active model can legitimately be empty after deleting the last one
    // (plan 10 §3.1); fall back to anything still on disk, and say so plainly
    // rather than let whisper fail on an id that names no file.
    const useModel = overrideModel || activeModel || downloadedModels[0]?.id || "";
    if (!useModel) {
      setError("No whisper model on disk — download one in SETUP first.");
      return;
    }
    setError("");
    setIsTranscribing(true);
    setSegments([]);
    setTranscript("");
    setDetectedLang("");
    setTranscribeProgress(0);
    setMarks([]);
    transcribingForRef.current = targetPath;
    // Re-transcribing invalidates the previous summary (it becomes `stale`,
    // §3.10) — cleared here and re-fetched below rather than left showing
    // content that no longer matches the segments about to be rewritten.
    setSummary(null);
    const useLang = overrideLang ?? lang;
    setRedoModel(useModel);
    try {
      const result = await invoke<TranscriptResult>("transcribe_recording", {
        path: targetPath,
        model: useModel,
        language: useLang,
        attributeSpeakers,
      });
      setTranscript(result.text);
      setDetectedLang(result.language || "");
      // Authoritative merged list, in case any streamed segment was missed.
      setSegments(result.segments ?? []);
      // TranscriptResult carries no marks (it predates this plan); the
      // anchored view only exists on the sidecar doc, so fetch it once more
      // now that transcription just (re)wrote it.
      if (result.doc_path) {
        try {
          const doc = await invoke<TranscriptDoc | null>("read_transcript_doc", {
            path: targetPath,
          });
          setMarks(doc?.anchored_marks ?? []);
          setSummary(doc?.summary ?? null);
        } catch {
          setMarks([]);
        }
      }
      void refreshFiles();
    } catch (err) {
      // Stopping on purpose is not a failure — the backend says so explicitly so
      // this does not have to guess from the shape of the message.
      const message = String(err);
      if (message.includes("Transcription cancelled")) {
        pushToast("transcription stopped", "info");
      } else {
        setError(message);
      }
    } finally {
      setIsTranscribing(false);
      transcribingForRef.current = "";
      setTranscribeProgress(-1);
      setPass(null);
    }
  }

  async function openFile(entry: RecordingEntry) {
    setActiveFile(entry);
    setDrawer("transcript");
    setTranscriptTab("text");
    setSegments([]);
    setDetectedLang("");
    setMarks([]);
    setSummary(null);
    setRedoModel("");
    try {
      // Prefer the sidecar: it carries timestamps and speakers. Recordings made
      // before it existed have none, and fall back to the plain text.
      const doc = await invoke<TranscriptDoc | null>("read_transcript_doc", {
        path: entry.path,
      });
      if (doc) {
        // Default the redo selector to whatever the last pass actually used.
        setRedoModel(doc.model ?? "");
        setSegments(doc.segments);
        setDetectedLang(doc.language || "");
        setTranscript(doc.segments.map((s) => s.text).join("\n"));
        setMarks(doc.anchored_marks ?? []);
        setSummary(doc.summary ?? null);
        return;
      }
      const text = await invoke<string>("read_transcript", { path: entry.path });
      setTranscript(text);
    } catch (err) {
      setError(String(err));
    }
  }

  /**
   * Opens the recording a search hit points at and scrolls to the moment the term
   * was said (plan 17 §3.7). The seek is deferred to an effect rather than done
   * here: the segment rows do not exist until `openFile`'s state lands.
   */
  async function openHit(hit: SearchHit, snippet?: Snippet) {
    const entry = files.find((f) => f.path === hit.path);
    pendingSeekRef.current = snippet?.at_ms ?? null;
    if (entry) {
      await openFile(entry);
      return;
    }
    // The listing is refreshed on mount and after every recording, but a hit can
    // still name a file the current `files` array predates. One fetch feeds both
    // the state and the lookup.
    try {
      const fresh = await invoke<RecordingEntry[]>("list_recordings");
      setFiles(fresh);
      const found = fresh.find((f) => f.path === hit.path);
      if (found) await openFile(found);
    } catch (err) {
      setError(String(err));
    }
  }

  function pickLang(next: Lang, autoRerun = false) {
    setLang(next);
    persistWhisperSettings(activeModel, next);
    if (autoRerun && (lastFile || activeFile) && !isTranscribing) {
      void runTranscribe(activeFile, next);
    }
  }

  function openLiveTranscript() {
    setActiveFile(null);
    setDrawer("transcript");
  }

  function toggleDrawer(target: Drawer) {
    setDrawer((current) => (current === target ? "closed" : target));
  }

  /**
   * Pinning now means "on top *and* out of the way" (plan 14 §3.1): the window
   * becomes the mini strip. The drawer closes in both directions — a 40 px strip
   * with a panel hanging off it makes no sense, and unpinning goes back to the
   * closed window rather than to whichever drawer happened to be open.
   */
  async function togglePinned() {
    const next = !isPinned;
    setDrawer("closed");
    setIsPinned(next);
    try {
      await getCurrentWindow().setAlwaysOnTop(next);
    } catch (err) {
      setError(String(err));
    }
  }

  async function pushGates(mic: boolean, system: boolean) {
    try {
      await invoke("set_mix_gates", { mic, system });
    } catch (err) {
      setError(String(err));
    }
  }

  async function toggleAec() {
    const next = !aecOn;
    setAecOn(next);
    try {
      await invoke("set_aec_enabled", { enabled: next });
    } catch (err) {
      setError(String(err));
    }
  }

  function toggleMic() {
    const next = !micOn;
    setMicOn(next);
    void pushGates(next, sysOn);
  }

  function toggleSys() {
    const next = !sysOn;
    setSysOn(next);
    void pushGates(micOn, next);
  }

  async function copyTranscript() {
    const text = transcript || segments.map((s) => s.text).join("\n");
    if (!text) return;
    try {
      await navigator.clipboard.writeText(text);
      pushToast("transcript copied", "ok");
    } catch (err) {
      setError(String(err));
    }
  }

  async function exportTranscript(format: ExportFormat) {
    const path = activeFile?.path || lastFile;
    if (!path) return;
    try {
      const result = await invoke<ExportResult>("export_transcript", { path, format });
      // Best-effort: the file on disk is what matters, a failed clipboard write
      // should not be reported as an export failure.
      navigator.clipboard.writeText(result.content).catch(() => undefined);
      const name = lastBaseName(result.file_path) ?? result.file_path;
      const note = result.degraded ? " · no timestamps (legacy, re-transcribe for SRT/VTT)" : "";
      pushToast(`${format.toUpperCase()} exported → ${name}${note}`, "ok", result.file_path);
    } catch (err) {
      setError(String(err));
    }
  }

  // keyboard shortcuts
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      const target = e.target as HTMLElement | null;
      if (target && (target.tagName === "INPUT" || target.tagName === "TEXTAREA")) return;
      if (e.key === " ") {
        e.preventDefault();
        if (recState === "idle") void startRec();
        else void togglePause();
      } else if (e.key === "r" || e.key === "R") {
        e.preventDefault();
        if (recState === "idle") void startRec();
        else void stopRec();
      } else if (e.key === "p" || e.key === "P") {
        if (recState !== "idle") {
          e.preventDefault();
          void togglePause();
        }
      } else if (e.key === "Escape" || e.key === "s" || e.key === "S") {
        if (recState !== "idle") {
          e.preventDefault();
          void stopRec();
        }
      } else if (e.key === "f" || e.key === "F") {
        e.preventDefault();
        toggleDrawer("files");
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [recState]);

  // An armed delete must not survive leaving the drawer: coming back to a row
  // already showing "sure?" would make one click destroy gigabytes.
  useEffect(() => {
    if (drawer !== "setup") setConfirmDeleteModel("");
  }, [drawer]);

  const showLastInList = lastFile && !files.some((f) => f.path === lastFile);

  const transcriptName = activeFile?.name ?? lastBaseName(lastFile) ?? "no-session.wav";
  const transcriptDur = activeFile
    ? formatDurMs(activeFile.duration_ms)
    : tf.ms;
  const hasExportablePath = Boolean(activeFile?.path || lastFile);
  const canExportMd = hasExportablePath && (Boolean(transcript) || segments.length > 0);
  // Timed formats need timed segments, which is a stronger condition than "a sidecar
  // exists": stop_recording writes one for every recording to hold marks, long before
  // there is any transcript.
  const canExportTimed = hasExportablePath && segments.length > 0;

  // Only models actually on disk: offering one that is not downloaded leads
  // straight to an avoidable error (plan 10 §3.4). Falls back through the last
  // pass's model, then the app default, then whatever is left — so the selector
  // is never in a state showing nothing while options exist.
  const downloadedModels = useMemo(
    () => (setup?.models ?? []).filter((m) => m.downloaded),
    [setup],
  );
  const redoModelId =
    [redoModel, activeModel].find((id) => downloadedModels.some((m) => m.id === id)) ??
    downloadedModels[0]?.id ??
    "";

  // What the recorder actually writes, never a literal: capture runs at 48 kHz
  // but storage is 24 kHz 16-bit stereo with the mic on L and system audio on R,
  // and both of these labels used to claim otherwise. The live payload wins once
  // a session has started; setup_status covers the app before the first one.
  const storage = useMemo(() => {
    const rate = recording?.sample_rate ?? setup?.storage_sample_rate ?? null;
    const channels = recording?.channels ?? setup?.storage_channels ?? null;
    const bits = setup?.storage_bits_per_sample ?? null;
    const capture = setup?.capture_sample_rate ?? null;
    return {
      khz: rate ? `${Math.round(rate / 1000)}k` : "—",
      // Two channels is not a stereo image, it is one speaker per side.
      layout: channels === null ? "—" : channels >= 2 ? "MIC|SYS" : "MONO",
      depth: bits ? `${bits}bit` : "—",
      captureKhz: capture ? `${Math.round(capture / 1000)}k` : null,
    };
  }, [recording, setup]);

  // The SUMMARY tab is only offered when it could actually produce something:
  // summarize_recording refuses without a model and a base URL (summarize.rs),
  // so without them the tab is a button that can only ever fail. An already
  // generated summary keeps it reachable even if the provider was cleared
  // afterwards.
  const summaryConfigured =
    summaryConfig.model.trim() !== "" && summaryConfig.base_url.trim() !== "";
  const showSummaryTab = summaryConfigured || Boolean(summary);
  const activeTranscriptTab: TranscriptTab = showSummaryTab ? transcriptTab : "text";

  // `idx` is the position in the sidecar's `marks[]` array — the same index
  // `set_mark_label` expects — kept alongside each mark since filtering by
  // `segment_index` below would otherwise lose it.
  const indexedMarks = useMemo(() => marks.map((m, idx) => ({ ...m, idx })), [marks]);
  const unanchoredMarks = useMemo(
    () => indexedMarks.filter((m) => m.segment_index === null),
    [indexedMarks],
  );

  // The pinned strip (plan 14 §3.1), rendered *instead of* the device rather
  // than beside it: at this size there is room for one row and nothing else.
  // Mark and capture earn their place here because a pinned strip is what you
  // are looking at while sharing your screen, and opening the drawer to reach
  // them would put the drawer on everyone else's screen too.
  if (isPinned) {
    return (
      <div className="stage mini">
        <div
          className={`mini-strip ${stateClass}${markFlash ? " flash-mark" : ""}${
            shotFlash ? " flash-shot" : ""
          }`}
          data-tauri-drag-region
        >
          <span className="mini-brand" data-tauri-drag-region>
            REKK
          </span>
          <div className="mini-wave" data-tauri-drag-region>
            <pre ref={miniWaveRef}>{miniWaveStr}</pre>
          </div>
          <span className="mini-time" data-tauri-drag-region>
            {tf.ms}
          </span>
          <div className="mini-controls">
            <button
              type="button"
              className={`mini-btn rec${recState === "rec" ? " armed" : ""}${
                recState === "paused" ? " armed-pause" : ""
              }`}
              onClick={() => (recState === "idle" ? startRec() : stopRec())}
              title={`${recState === "idle" ? "record" : "stop"} · ${hotkeys.start_stop}`}
            >
              {recState === "idle" ? "●" : "■"}
            </button>
            <button
              type="button"
              className={`mini-btn mark${markFlash ? " flash" : ""}`}
              onClick={markMoment}
              disabled={recState === "idle"}
              title={`mark moment · ${hotkeys.mark}`}
            >
              ⚑
            </button>
            <button
              type="button"
              className={`mini-btn shot${shotFlash ? " flash" : ""}`}
              onClick={() => captureScreen("full_screen")}
              disabled={recState === "idle"}
              // Full screen, not the selection crosshair: a selection capture
              // draws its overlay on the screen you are sharing, for everyone
              // to see. Selection stays in the tray and in the full window.
              title={`capture the full screen · ${hotkeys.screenshot}`}
            >
              ◱
            </button>
            <button
              type="button"
              className="mini-btn unpin"
              onClick={togglePinned}
              title="Unpin · back to the full window"
            >
              ⇲
            </button>
          </div>
        </div>
      </div>
    );
  }

  return (
    <div className="stage">
      <div className={`device ${stateClass}`}>
        <div className="topbar" data-tauri-drag-region>
          <div className="brand-group" data-tauri-drag-region>
            <div className="brand" data-tauri-drag-region>
              REKK
              {/* Cassette decks printed their features on the case. This one is
                  not decoration for its own sake: the app really does ride the
                  input level automatically (see INPUT GAIN in setup). */}
              <small title="Automatic input level control — see INPUT GAIN in setup">
                Auto Level Control
              </small>
            </div>
            <span className="state-pill" data-tauri-drag-region>
              <span className="dot" />
              {stateText}
            </span>
          </div>
          <div className="top-controls">
            {webhookConfig.enabled && (
              <button
                type="button"
                className="pin-btn webhook-on"
                onClick={() => {
                  void refreshSetup();
                  setDrawer("setup");
                }}
                title="webhook active · the transcript leaves this machine"
              >
                ⌁ webhook
              </button>
            )}
            <button
              type="button"
              className={`pin-btn${drawer === "setup" ? " on" : ""}`}
              onClick={() => {
                if (drawer === "setup") setDrawer("closed");
                else {
                  void refreshSetup();
                  setDrawer("setup");
                }
              }}
              title="Setup"
            >
              setup
            </button>
            <button
              type="button"
              className={`pin-btn${aecOn ? " on" : ""}`}
              onClick={toggleAec}
              title={
                aecOn
                  ? "AEC on — echo cancelled. Click to disable (use if you wear headphones)."
                  : "AEC off — mic and speakers will echo. Click to re-enable."
              }
            >
              {aecOn ? "aec" : "aec✗"}
            </button>
            <button
              type="button"
              className={`pin-btn${isPinned ? " on" : ""}`}
              onClick={togglePinned}
              title={isPinned ? "Unpin window" : "Pin on top"}
            >
              {isPinned ? "pinned" : "pin"}
            </button>
            <button
              type="button"
              className="close-btn"
              onClick={() => getCurrentWindow().close()}
              title="Close window"
            >
              ×
            </button>
          </div>
        </div>

        <div className="lcd">
          {isTranscribing && (
            <div className="lcd-tx-bar">
              <div
                className="lcd-tx-bar-fill"
                style={{
                  width:
                    transcribeProgress >= 0 ? `${transcribeProgress}%` : "100%",
                  animation:
                    transcribeProgress < 0
                      ? "lcd-tx-pulse 1.4s ease-in-out infinite"
                      : undefined,
                }}
              />
            </div>
          )}
          <div className="lcd-time">
            {tf.ms}
            <span className="ms">.{tf.tenth}</span>
          </div>
          <div
            className="lcd-rate"
            title={`${
              storage.captureKhz ? `captured at ${storage.captureKhz}, stored` : "stored"
            } as ${storage.khz} ${storage.depth}${
              storage.layout === "MIC|SYS" ? " — mic on the left channel, system audio on the right" : ""
            }`}
          >
            {storage.khz} · {storage.layout}
          </div>
          <div className="lcd-file" title={lastFile || "no recording yet"}>
            {lastBaseName(lastFile) ?? "—"}
          </div>

          <div className="lcd-wave">
            <pre ref={waveRef}>{waveStr}</pre>
          </div>

          <Meter
            kind="mic"
            value={meter.mic_rms}
            enabled={micOn}
            onToggle={toggleMic}
            row="mic"
          />
          <Meter
            kind="sys"
            value={meter.system_rms}
            enabled={sysOn}
            onToggle={toggleSys}
            row="sys"
          />

          {idleWarning && (
            <div className="lcd-idle">
              <span className="lcd-idle-title">
                ⚠ NOTHING HEARD FOR {Math.max(1, Math.round(idleWarning.silent_ms / 60000))} MIN
              </span>
              <span className="lcd-idle-sub">
                still recording · {formatTime(idleWarning.elapsed_ms).ms} elapsed
              </span>
              <span className="lcd-idle-actions">
                <button type="button" className="lcd-idle-btn" onClick={keepRecording}>
                  keep recording
                </button>
                <button
                  type="button"
                  className="lcd-idle-btn stop"
                  onClick={stopFromIdleWarning}
                >
                  ■ stop
                </button>
              </span>
            </div>
          )}
        </div>

        <div className="controls">
          <button
            className={`ctl${recState === "paused" ? " armed-pause" : ""}`}
            onClick={togglePause}
            title="pause / resume · P"
            disabled={recState === "idle"}
          >
            {recState === "paused" ? "▶" : "❚❚"}
          </button>
          <button
            className="ctl"
            onClick={stopRec}
            title="stop · S"
            disabled={recState === "idle"}
          >
            ■
          </button>
          <button
            className={`ctl rec${recState === "rec" ? " armed" : ""}${recState === "paused" ? " armed-pause" : ""}`}
            onClick={() => (recState === "idle" ? startRec() : stopRec())}
            title="record · R"
          >
            ●
          </button>
          <button
            className={`ctl mark${markFlash ? " flash" : ""}`}
            onClick={markMoment}
            title={`mark moment · ${hotkeys.mark}`}
            disabled={recState === "idle"}
          >
            ⚑
          </button>
          <button
            className={`ctl shot${shotFlash ? " flash" : ""}`}
            onClick={(e) => captureScreen(e.altKey ? "full_screen" : "selection")}
            title={`capture screen · ${hotkeys.screenshot} · hold ⌥ for the full screen, with no crosshair the others can see`}
            disabled={recState === "idle"}
          >
            ◱
          </button>
          <span className="ctl-sep" />
          <button
            className={`ctl files${drawer !== "closed" ? " on" : ""}`}
            onClick={() => toggleDrawer("files")}
            title="files · F"
          >
            ☰
          </button>
        </div>

        <div className={`drawer${drawer !== "closed" ? " open" : ""}`}>
          <div className="drawer-inner">
            <div className="drawer-head">
              <div className="crumbs">
                {drawer === "files" && (
                  <span>
                    RECORDINGS · {files.length + (showLastInList ? 1 : 0)}
                  </span>
                )}
                {drawer === "transcript" && (
                  <span>{activeFile ? "TRANSCRIPT" : "LIVE"}</span>
                )}
                {drawer === "setup" && <span>SETUP · DIAGNOSTICS</span>}
              </div>
              <div className="head-actions">
                {drawer === "files" && (
                  <button
                    type="button"
                    className="head-btn"
                    onClick={pickImportFiles}
                    disabled={importingPaths.length > 0}
                    title="import an external audio or video file into the library"
                  >
                    {importingPaths.length > 0 ? `IMPORTING ${importProgress}%` : "IMPORT…"}
                  </button>
                )}
                {drawer === "files" && (
                  <button
                    type="button"
                    className="head-btn"
                    onClick={openRecordingsDir}
                    title="open the recordings folder in Finder"
                  >
                    FINDER ↗
                  </button>
                )}
                {drawer === "transcript" && showSummaryTab && (
                  <span className="transcript-tabs">
                    <button
                      type="button"
                      className={`head-btn${activeTranscriptTab === "text" ? " on" : ""}`}
                      onClick={() => setTranscriptTab("text")}
                      title="show the transcribed text"
                    >
                      TEXT
                    </button>
                    <button
                      type="button"
                      className={`head-btn${activeTranscriptTab === "summary" ? " on" : ""}`}
                      onClick={() => setTranscriptTab("summary")}
                      title={
                        summary?.stale
                          ? "show the summary — outdated, the transcript changed since"
                          : "show the summary of this recording"
                      }
                    >
                      SUMMARY{summary?.stale ? " !" : ""}
                    </button>
                  </span>
                )}
                {drawer === "transcript" && activeFile && (
                  <button
                    type="button"
                    className="head-btn"
                    onClick={() => revealRecording(activeFile.path)}
                    title="reveal this recording in Finder"
                  >
                    REVEAL ↗
                  </button>
                )}
                <button
                  className="close"
                  onClick={() => setDrawer("closed")}
                  title="close the drawer"
                >
                  ×
                </button>
              </div>
            </div>

            {drawer === "files" && (
              <>
                {/* The search field replaces the column header rather than sitting
                    above it: 472 px does not fit both, and column names say nothing
                    while you are reading snippets (plan 17 §3.6). */}
                <div className="files-search">
                  <span className="files-search-icon" aria-hidden="true">
                    ⌕
                  </span>
                  <input
                    ref={searchInputRef}
                    className="files-search-input"
                    type="text"
                    value={query}
                    placeholder="search transcripts, marks, names…"
                    onChange={(e) => setQuery(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === "Escape") setQuery("");
                    }}
                    title="every word must appear · accents are ignored · ⌘F to focus"
                  />
                  {query && (
                    <button
                      type="button"
                      className="files-search-clear"
                      onClick={() => setQuery("")}
                      title="clear the search"
                    >
                      ×
                    </button>
                  )}
                </div>
                {!query.trim() && (
                  <div className="files-head">
                    <span>date</span>
                    <span>file</span>
                    <span style={{ textAlign: "right" }}>dur</span>
                    <span />
                  </div>
                )}
                {query.trim() ? (
                  <div className="files-list">
                    {searching && searchHits.length === 0 && (
                      <div className="files-empty">searching…</div>
                    )}
                    {!searching && searchHits.length === 0 && (
                      <div className="files-empty">nothing matched “{query.trim()}”</div>
                    )}
                    {searchHits.map((hit) => (
                      <div key={hit.path} className="hit">
                        <div className="file-row" onClick={() => void openHit(hit)}>
                          <span className="date">{formatDate(hit.modified_secs)}</span>
                          <span className="name">{hit.name}</span>
                          <span className="dur">{formatDurMs(hit.duration_ms)}</span>
                          <span className="go">↗</span>
                        </div>
                        {hit.snippets.map((snippet, i) => (
                          <div
                            key={`${hit.path}-${i}`}
                            className={`hit-snippet${snippet.at_ms === null ? "" : " seekable"}`}
                            onClick={() => void openHit(hit, snippet)}
                            title={
                              snippet.at_ms === null
                                ? "open this recording"
                                : "jump to this moment"
                            }
                          >
                            {snippet.at_ms !== null && (
                              <span className="ts">{fmtSecs(snippet.at_ms / 1000)}</span>
                            )}
                            <span className="text">{snippet.text}</span>
                          </div>
                        ))}
                        {/* A recording can match on a field that has no snippet —
                            the file name, a mark label, the summary. Saying where
                            beats showing a row with no visible reason to be there. */}
                        {hit.snippets.length === 0 && (
                          <div className="hit-snippet">
                            <span className="text dim">
                              matched in {hit.matched_in.join(", ")}
                            </span>
                          </div>
                        )}
                      </div>
                    ))}
                  </div>
                ) : (
                <div className="files-list">
                  {recState === "rec" && (
                    <div
                      className="file-row"
                      onClick={openLiveTranscript}
                      style={{ background: "rgba(125,255,154,.04)" }}
                    >
                      <span className="date" style={{ color: "var(--lcd-fg)" }}>
                        LIVE
                      </span>
                      <span className="name">current-session.wav</span>
                      <span className="dur">{tf.ms}</span>
                      <span className="go">↗</span>
                    </div>
                  )}
                  {files.length === 0 && recState !== "rec" && (
                    <div className="files-empty">no recordings yet — hit ● to start</div>
                  )}
                  {files.map((f) => (
                    <div
                      key={f.path}
                      className={`file-row${activeFile?.path === f.path ? " active" : ""}${f.is_imported ? " imported" : ""}`}
                      onClick={() => openFile(f)}
                    >
                      <span className="date">{formatDate(f.modified_secs)}</span>
                      <span className="name" title={f.is_imported ? f.name : undefined}>
                        {f.is_imported ? f.original_name ?? f.name : f.name}
                      </span>
                      <span className="dur">{formatDurMs(f.duration_ms)}</span>
                      <span className="file-row-actions">
                        {webhookConfig.url && (
                          <button
                            type="button"
                            className="go resend"
                            onClick={(e) => resendWebhook(f.path, e)}
                            title="resend webhook for this recording"
                          >
                            ↻
                          </button>
                        )}
                        {f.has_transcript && (
                          <button
                            type="button"
                            className={`go danger${pendingTxDelete === f.path ? " armed" : ""}`}
                            onClick={(e) => deleteTranscript(f.path, e)}
                            title={
                              pendingTxDelete === f.path
                                ? "confirm — deletes the transcript, summary and exports; keeps the audio and your marks"
                                : "delete transcript (keeps the audio)"
                            }
                          >
                            {pendingTxDelete === f.path ? "sure?" : "⌫"}
                          </button>
                        )}
                        <button
                          type="button"
                          className="go"
                          onClick={(e) => revealRecording(f.path, e)}
                          title="reveal in Finder"
                        >
                          ↗
                        </button>
                      </span>
                    </div>
                  ))}
                </div>
                )}
              </>
            )}

            {drawer === "setup" && (
              <div className="setup-view">
                <div className="setup-section">
                  <span className="setup-section-title">PERMISSIONS</span>
                  <div className="setup-row">
                    <span className="setup-key">microphone</span>
                    <span className={`setup-val ${permClass(setup?.mic_permission)}`}>
                      {setup?.mic_permission ?? "—"}
                    </span>
                    <span className="setup-row-actions-inline">
                      <button
                        type="button"
                        className="setup-btn"
                        onClick={() => testPermission("mic")}
                        title="trigger the macOS microphone prompt"
                      >
                        ▶ test
                      </button>
                      <button
                        type="button"
                        className="setup-btn"
                        onClick={() => openPrivacy("microphone")}
                        title="open Microphone settings"
                      >
                        open ↗
                      </button>
                    </span>
                  </div>
                  <div className="setup-row">
                    <span className="setup-key">screen + system audio</span>
                    <span className={`setup-val ${permClass(setup?.screen_permission)}`}>
                      {setup?.screen_permission ?? "—"}
                    </span>
                    <span className="setup-row-actions-inline">
                      <button
                        type="button"
                        className="setup-btn"
                        onClick={() => testPermission("screen")}
                        title="trigger the macOS screen recording prompt"
                      >
                        ▶ test
                      </button>
                      <button
                        type="button"
                        className="setup-btn"
                        onClick={() => openPrivacy("screen")}
                        title="open Screen Recording settings"
                      >
                        open ↗
                      </button>
                    </span>
                  </div>
                  <div className="setup-row setup-row-actions">
                    <button
                      type="button"
                      className="setup-btn danger"
                      onClick={resetPermissions}
                      title="run tccutil reset for com.dbr.rek and restart"
                    >
                      ↻ reset & restart
                    </button>
                    <span className="setup-hint">
                      app must restart so macOS state isn't cached as stale
                    </span>
                  </div>
                </div>

                <div className="setup-section">
                  <span className="setup-section-title">WHISPER MODELS</span>
                  <div className="setup-models">
                    {(setup?.models ?? []).map((m) => {
                      const isActive = activeModel === m.id;
                      const isDownloading = downloading === m.id;
                      const pct =
                        downloadProgress?.model === m.id && downloadProgress.total > 0
                          ? Math.floor(
                              (downloadProgress.downloaded / downloadProgress.total) * 100,
                            )
                          : 0;
                      return (
                        <div
                          key={m.id}
                          className={`model-row${isActive ? " active" : ""}`}
                        >
                          <button
                            type="button"
                            className="model-select"
                            disabled={!m.downloaded}
                            onClick={() => {
                              setActiveModel(m.id);
                              persistWhisperSettings(m.id, lang);
                            }}
                            title={
                              m.downloaded
                                ? "Use this model"
                                : "Download to use this model"
                            }
                          >
                            {isActive ? "●" : "○"}
                          </button>
                          <span className="model-name">
                            {m.label}
                            {m.imported ? <span className="model-tag">custom</span> : null}
                          </span>
                          <span className="model-size">
                            {/* An import has no published size, only the one it takes up. */}
                            {fmtMB(m.imported ? m.local_bytes : m.bytes)}
                          </span>
                          {isDownloading ? (
                            <>
                              <div className="model-progress">
                                <div
                                  className="model-progress-bar"
                                  style={{ width: `${pct}%` }}
                                />
                                <span className="model-progress-text">{pct}%</span>
                              </div>
                              <button
                                type="button"
                                className="model-btn"
                                onClick={cancelModelDownload}
                                title="stop this download"
                              >
                                cancel
                              </button>
                            </>
                          ) : (
                            <>
                              {m.downloaded ? (
                                <span className="model-status ok">ready</span>
                              ) : (
                                <button
                                  type="button"
                                  className="model-btn"
                                  onClick={() => startModelDownload(m.id)}
                                  disabled={Boolean(downloading)}
                                  title={`download ${m.file} (${fmtMB(m.bytes)})`}
                                >
                                  download
                                </button>
                              )}
                              {m.downloaded ? (
                                confirmDeleteModel === m.id ? (
                                  <button
                                    type="button"
                                    className="model-btn danger"
                                    onClick={() => deleteModel(m.id)}
                                    title={`delete ${m.file} — only a new download brings it back`}
                                  >
                                    sure?
                                  </button>
                                ) : (
                                  <button
                                    type="button"
                                    className="model-btn"
                                    onClick={() => setConfirmDeleteModel(m.id)}
                                    disabled={Boolean(downloading)}
                                    title={`delete ${m.file} from disk`}
                                  >
                                    del
                                  </button>
                                )
                              ) : (
                                <span />
                              )}
                            </>
                          )}
                        </div>
                      );
                    })}
                  </div>
                  <div className="setup-row setup-row-actions">
                    <button
                      type="button"
                      className="setup-btn"
                      onClick={importModel}
                      title="pick a GGML whisper model file from disk"
                    >
                      import .bin…
                    </button>
                    <span className="setup-hint">
                      a GGML whisper model from disk — quantized, fine-tuned or *.en
                    </span>
                  </div>
                  {/* The VAD model downloads itself on first use, so it gets no row
                      of its own in the list above — only this progress line while it
                      happens (plan 15 §3.1/§3.2). */}
                  {downloadProgress?.model === "vad" && downloadProgress.total > 0 && (
                    <div className="setup-row">
                      <span className="setup-key">VAD model</span>
                      <div className="model-progress">
                        <div
                          className="model-progress-bar"
                          style={{
                            width: `${Math.floor((downloadProgress.downloaded / downloadProgress.total) * 100)}%`,
                          }}
                        />
                        <span className="model-progress-text">
                          {Math.floor(
                            (downloadProgress.downloaded / downloadProgress.total) * 100,
                          )}
                          %
                        </span>
                      </div>
                    </div>
                  )}
                </div>

                <div className="setup-section">
                  <span className="setup-section-title">DECODING</span>
                  <div className="setup-row">
                    <span className="setup-key">skip silence (VAD)</span>
                    <button
                      type="button"
                      className={`setup-toggle safe${vadEnabled ? " on" : ""}`}
                      onClick={() => void saveDecodeSettings(!vadEnabled, promptTerms)}
                      disabled={decodeSaving}
                      title={
                        vadEnabled
                          ? "disable — every second of silence goes through the decoder again"
                          : "enable — skip silent stretches instead of decoding them"
                      }
                    >
                      {vadEnabled ? "● on" : "○ off"}
                    </button>
                  </div>
                  <p className="setup-hint block">
                    Silence is what Whisper invents text over, and a meeting is mostly
                    silence. Downloads an 865 KB model the first time it runs; if that
                    fails, transcription simply carries on without it. Turn it off if
                    quiet speech is getting clipped.
                  </p>
                  <div className="setup-row">
                    <span className="setup-key">glossary</span>
                    <input
                      className="setup-input"
                      type="text"
                      value={promptTermsDraft}
                      maxLength={MAX_PROMPT_TERMS}
                      placeholder="names, acronyms, jargon…"
                      onChange={(e) => setPromptTermsDraft(e.target.value)}
                      onBlur={() => {
                        if (promptTermsDraft.trim() === promptTerms) return;
                        void saveDecodeSettings(vadEnabled, promptTermsDraft);
                      }}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") e.currentTarget.blur();
                        if (e.key === "Escape") setPromptTermsDraft(promptTerms);
                      }}
                      disabled={decodeSaving}
                      title="fed to the decoder so it spells these right"
                    />
                    <span className="setup-hint">
                      {promptTermsDraft.length}/{MAX_PROMPT_TERMS}
                    </span>
                  </div>
                  <p className="setup-hint block">
                    Proper nouns the model keeps getting wrong. Applies to the next
                    transcription, so use REDO on an existing one. With language set to{" "}
                    <b>auto</b> only the glossary is used — a prompt written in the wrong
                    language would bias the detection itself.
                  </p>
                </div>

                <div className="setup-section">
                  <span className="setup-section-title">WEBHOOK</span>
                  <p className="setup-hint bad block">
                    When active, the content of your recordings leaves this machine and is
                    sent to the URL you configure below. This is the only thing Rekk does
                    that sends data anywhere.
                  </p>
                  <div className="setup-row">
                    <span className="setup-key">enabled</span>
                    <button
                      type="button"
                      className={`setup-toggle${webhookConfig.enabled ? " on" : ""}`}
                      onClick={toggleWebhookEnabled}
                      disabled={webhookSaving}
                      title={
                        webhookConfig.enabled
                          ? "disable — stop sending anything"
                          : "enable — recording content will start leaving this machine"
                      }
                    >
                      {webhookConfig.enabled ? "● on" : "○ off"}
                    </button>
                  </div>
                  <div className="setup-row">
                    <span className="setup-key">url</span>
                    <input
                      type="text"
                      className="setup-input"
                      value={webhookUrlDraft}
                      onChange={(e) => setWebhookUrlDraft(e.target.value)}
                      placeholder="https://… or http://localhost:port/…"
                      spellCheck={false}
                    />
                  </div>
                  <div className="setup-row">
                    <span className="setup-key">auth header</span>
                    <input
                      type="text"
                      className="setup-input"
                      value={webhookAuthDraft}
                      onChange={(e) => setWebhookAuthDraft(e.target.value)}
                      placeholder="Bearer … (optional)"
                      spellCheck={false}
                    />
                  </div>
                  <div className="setup-row setup-row-actions">
                    <button
                      type="button"
                      className="setup-btn"
                      onClick={saveWebhookUrlAndAuth}
                      disabled={webhookSaving}
                      title="save the URL and auth header above"
                    >
                      ✓ save url
                    </button>
                    <button
                      type="button"
                      className="setup-btn"
                      onClick={testWebhook}
                      disabled={webhookTesting || !webhookUrlDraft.trim()}
                      title="sends a synthetic payload — never a real recording"
                    >
                      {webhookTesting ? "sending…" : "▶ send test"}
                    </button>
                  </div>
                  <div className="setup-row">
                    <span className="setup-key">send on</span>
                    <select
                      className="setup-select"
                      value={webhookConfig.trigger}
                      onChange={(e) => saveWebhookTrigger(e.target.value as WebhookTrigger)}
                      disabled={webhookSaving}
                      title="which moment fires the webhook"
                    >
                      <option value="transcript_done">transcript done</option>
                      <option value="recording_stopped">recording stopped</option>
                      <option value="both">both</option>
                    </select>
                  </div>
                  <div className="setup-row">
                    <span className="setup-key">payload</span>
                    <select
                      className="setup-select"
                      value={webhookConfig.payload_scope}
                      onChange={(e) => saveWebhookScope(e.target.value as PayloadScope)}
                      disabled={webhookSaving}
                      title="how much of the recording leaves this machine"
                    >
                      <option value="metadata_only">metadata only</option>
                      <option value="metadata_and_text">metadata + text</option>
                      <option value="metadata_and_segments">metadata + segments</option>
                    </select>
                  </div>
                  {webhookLog.length > 0 && (
                    <div className="webhook-log">
                      {webhookLog.map((entry, i) => (
                        <div key={i} className={`webhook-log-row webhook-log-${entry.outcome}`}>
                          <span>{entry.event}</span>
                          <span>attempt {entry.attempt}</span>
                          <span>
                            {entry.outcome}
                            {entry.status_code ? ` · ${entry.status_code}` : ""}
                            {entry.error ? ` · ${entry.error}` : ""}
                          </span>
                        </div>
                      ))}
                    </div>
                  )}
                </div>

                <div className="setup-section">
                  <span className="setup-section-title">SUMMARIZATION</span>
                  <div className="setup-row">
                    <span className="setup-key">provider</span>
                    <select
                      className="setup-select"
                      value={summaryConfig.kind}
                      onChange={(e) => saveSummaryKind(e.target.value as SummaryProviderKind)}
                      disabled={summarySaving}
                      title="who writes the summaries — local Ollama or a remote endpoint"
                    >
                      <option value="ollama">ollama (local)</option>
                      <option value="openai_compatible">compatible-OpenAI</option>
                    </select>
                  </div>
                  {!summaryIsLocal && (
                    <p className="provider-warning">
                      ⚠ sending the transcript to {summaryBaseUrlDraft.trim() || "this endpoint"} — it leaves
                      this machine.
                    </p>
                  )}
                  <div className="setup-row">
                    <span className="setup-key">base url</span>
                    <input
                      type="text"
                      className="setup-input"
                      value={summaryBaseUrlDraft}
                      onChange={(e) => setSummaryBaseUrlDraft(e.target.value)}
                      placeholder="http://localhost:11434"
                      spellCheck={false}
                    />
                  </div>
                  {summaryConfig.kind === "openai_compatible" && (
                    <div className="setup-row">
                      <span className="setup-key">api key</span>
                      <input
                        type="password"
                        className="setup-input"
                        value={summaryApiKeyDraft}
                        onChange={(e) => setSummaryApiKeyDraft(e.target.value)}
                        placeholder="optional, sent as Bearer …"
                        spellCheck={false}
                      />
                    </div>
                  )}
                  <div className="setup-row">
                    <span className="setup-key">model</span>
                    {summaryConfig.kind === "ollama" ? (
                      <select
                        className="setup-select"
                        value={summaryModelDraft}
                        onChange={(e) => pickSummaryModel(e.target.value)}
                        disabled={summarySaving}
                        title="which installed Ollama model writes the summaries"
                      >
                        <option value="">— select —</option>
                        {ollamaModels.map((m) => (
                          <option key={m} value={m}>
                            {m}
                          </option>
                        ))}
                      </select>
                    ) : (
                      <input
                        type="text"
                        className="setup-input"
                        value={summaryModelDraft}
                        onChange={(e) => setSummaryModelDraft(e.target.value)}
                        placeholder="e.g. llama-3.1-70b-versatile"
                        spellCheck={false}
                      />
                    )}
                  </div>
                  <div className="setup-row setup-row-actions">
                    <button
                      type="button"
                      className="setup-btn"
                      onClick={saveSummaryFields}
                      disabled={summarySaving}
                      title="save the provider, base url, key and model above"
                    >
                      ✓ save
                    </button>
                    <button
                      type="button"
                      className="setup-btn"
                      onClick={testSummaryProvider}
                      disabled={summaryTesting}
                      title="checks the connection — never sends a real transcript"
                    >
                      {summaryTesting ? "testing…" : "▶ test connection"}
                    </button>
                    {summaryConfig.kind === "ollama" && (
                      <button
                        type="button"
                        className="setup-btn"
                        onClick={() => refreshOllamaModels()}
                        title="refresh the list of installed Ollama models"
                      >
                        ↻ refresh models
                      </button>
                    )}
                  </div>
                  {summaryTestResult && (
                    // Ollama not running (or running with no models) is the expected
                    // first-run state (§3.2) — neutral tone, same as the `models_dir`
                    // row below, never the red `.bad` toast-error styling. Only a
                    // compatible-OpenAI failure (a real config mistake) gets that.
                    <p
                      className={`setup-hint block${
                        !summaryTestResult.ok && summaryConfig.kind !== "ollama" ? " bad" : ""
                      }`}
                    >
                      {!summaryTestResult.ok && summaryConfig.kind !== "ollama" ? "✗ " : ""}
                      {summaryTestResult.message}
                      {summaryConfig.kind === "ollama" && !summaryTestResult.ok && (
                        <>
                          {" "}
                          <a href="https://ollama.com" target="_blank" rel="noreferrer">
                            install Ollama ↗
                          </a>
                        </>
                      )}
                    </p>
                  )}
                </div>

                <div className="setup-section">
                  <span className="setup-section-title">SHORTCUTS</span>
                  {HOTKEY_ROWS.map(([action, label]) => {
                    const failed = failedShortcuts[action];
                    const isRebinding = rebindAction === action;
                    return (
                      <div key={action} className="setup-item">
                        <div className={`setup-row${failed ? " error" : ""}`}>
                        <span className="setup-key">{label}</span>
                        {isRebinding ? (
                          <>
                            <input
                              type="text"
                              className="setup-input"
                              value={rebindValue}
                              onChange={(e) => setRebindValue(e.target.value)}
                              placeholder="Cmd+Alt+X"
                              autoFocus
                            />
                            <span className="setup-row-actions-inline">
                              <button
                                type="button"
                                className="setup-btn"
                                disabled={!HOTKEY_PATTERN.test(rebindValue.trim())}
                                onClick={() => saveHotkey(action, rebindValue.trim())}
                                title="save this combination"
                              >
                                ✓ save
                              </button>
                              <button
                                type="button"
                                className="setup-btn"
                                onClick={() => {
                                  setRebindAction(null);
                                  setRebindValue("");
                                }}
                                title="keep the current combination"
                              >
                                cancel
                              </button>
                            </span>
                          </>
                        ) : (
                          <>
                            <span className={`setup-val${failed ? " bad" : ""}`}>
                              {hotkeys[action]}
                            </span>
                            <span className="setup-row-actions-inline">
                              <button
                                type="button"
                                className="setup-btn"
                                onClick={() => {
                                  setRebindAction(action);
                                  setRebindValue(hotkeys[action]);
                                }}
                                title="capture a new combination"
                              >
                                rebind
                              </button>
                            </span>
                          </>
                        )}
                        </div>
                        {failed && (
                          <span className="setup-hint bad block">
                            "{failed}" already in use by another app
                          </span>
                        )}
                      </div>
                    );
                  })}
                </div>

                <div className="setup-section">
                  <span className="setup-section-title">INPUT GAIN</span>
                  <div className="setup-row">
                    <span className="setup-key">mode</span>
                    <button
                      type="button"
                      className={`setup-toggle safe${audioGain.auto ? " on" : ""}`}
                      onClick={() => void saveAudioGain({ ...audioGain, auto: !audioGain.auto })}
                      disabled={gainSaving}
                      title={
                        audioGain.auto
                          ? "automatic — follows the level and lifts quiet speech"
                          : "manual — fixed gain, set below"
                      }
                    >
                      {audioGain.auto ? "● auto" : "○ manual"}
                    </button>
                  </div>
                  {audioGain.auto && recState !== "idle" && (
                    <div className="setup-row">
                      <span className="setup-key">applying</span>
                      <span className="setup-val">
                        {autoGainDb > 0 ? `+${autoGainDb.toFixed(1)}` : autoGainDb.toFixed(1)} dB
                      </span>
                    </div>
                  )}
                  <div className="setup-row">
                    <span className="setup-key">mic</span>
                    <select
                      className="setup-select"
                      disabled={gainSaving || audioGain.auto}
                      title="fixed gain applied to the microphone (manual mode only)"
                      value={audioGain.mic_gain_db}
                      onChange={(e) =>
                        void saveAudioGain({
                          ...audioGain,
                          mic_gain_db: Number(e.target.value),
                        })
                      }
                    >
                      {GAIN_OPTIONS.map((g) => (
                        <option key={g} value={g}>
                          {g > 0 ? `+${g}` : g} dB
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="setup-row">
                    <span className="setup-key">system</span>
                    <select
                      className="setup-select"
                      value={audioGain.system_gain_db}
                      onChange={(e) =>
                        void saveAudioGain({
                          ...audioGain,
                          system_gain_db: Number(e.target.value),
                        })
                      }
                      disabled={gainSaving}
                      title="fixed gain applied to the captured system audio"
                    >
                      {GAIN_OPTIONS.map((g) => (
                        <option key={g} value={g}>
                          {g > 0 ? `+${g}` : g} dB
                        </option>
                      ))}
                    </select>
                  </div>
                  <p className="setup-hint block">
                    Auto follows your level and lifts quiet speech toward -9 dBFS, holding
                    steady through silence so room noise never gets amplified. A soft limiter
                    rounds the peaks either way.
                  </p>
                </div>

                <div className="setup-section">
                  <span className="setup-section-title">IDLE REMINDER</span>
                  <div className="setup-row">
                    <span className="setup-key">enabled</span>
                    <button
                      type="button"
                      className={`setup-toggle safe${idleConfig.enabled ? " on" : ""}`}
                      onClick={() =>
                        void saveIdleConfig({ ...idleConfig, enabled: !idleConfig.enabled })
                      }
                      disabled={idleSaving}
                      title={
                        idleConfig.enabled
                          ? "disable — no more silence warnings"
                          : "enable — ask once when a recording goes quiet"
                      }
                    >
                      {idleConfig.enabled ? "● on" : "○ off"}
                    </button>
                  </div>
                  <div className="setup-row">
                    <span className="setup-key">ask after</span>
                    <select
                      className="setup-select"
                      value={idleConfig.minutes}
                      onChange={(e) =>
                        void saveIdleConfig({ ...idleConfig, minutes: Number(e.target.value) })
                      }
                      disabled={idleSaving || !idleConfig.enabled}
                      title="how long the recording must stay silent before asking"
                    >
                      {IDLE_MINUTE_OPTIONS.map((m) => (
                        <option key={m} value={m}>
                          {m} min of silence
                        </option>
                      ))}
                    </select>
                  </div>
                  <p className="setup-hint block">
                    Brings the window to the front and asks once per silent stretch. It never
                    stops a recording on its own.
                  </p>
                </div>

                <div className="setup-section">
                  <span className="setup-section-title">PATHS</span>
                  <div className="setup-row">
                    <span className="setup-key">new recordings</span>
                    <select
                      className="setup-select"
                      value={storageConfig.layout}
                      onChange={(e) =>
                        void saveStorageConfig({ layout: e.target.value as StorageLayout })
                      }
                      disabled={storageSaving}
                      title="where the next recording and its transcript are written"
                    >
                      <option value="folder">one folder each</option>
                      <option value="flat">all in one folder</option>
                    </select>
                  </div>
                  <p className="setup-hint block">
                    A folder each groups the audio, the transcript and the exports under a
                    date-and-time name like <b>2026-08-13_09-45-12</b>. Recordings already on
                    disk stay exactly where they are either way.
                  </p>
                  <div className="setup-row">
                    <span className="setup-key">models dir</span>
                    <span className="setup-val small">{setup?.models_dir ?? "—"}</span>
                  </div>
                </div>
              </div>
            )}

            {drawer === "transcript" && activeTranscriptTab === "text" && (
              <div className="transcript-view">
                <div className="transcript-meta">
                  <span>
                    ► <b>{transcriptName}</b>
                  </span>
                  <span>
                    {transcriptDur} · whisper · {activeModel}
                    <span className="lang-group">
                      {(["es", "en", "auto"] as Lang[]).map((l) => (
                        <button
                          key={l}
                          type="button"
                          className={`lang-pill${lang === l ? " on" : ""}`}
                          onClick={() => pickLang(l, true)}
                          disabled={isTranscribing}
                          title={`set language to ${LANG_LABEL[l]} and re-run`}
                        >
                          {LANG_LABEL[l]}
                        </button>
                      ))}
                    </span>
                    <button
                      type="button"
                      className={`lang-pill${attributeSpeakers ? " on" : ""}`}
                      onClick={() => setAttributeSpeakers((v) => !v)}
                      disabled={isTranscribing}
                      title={
                        attributeSpeakers
                          ? "attributing speakers — two passes, slower"
                          : "single pass over the mix — faster, no speakers"
                      }
                    >
                      M/T
                    </button>
                    {detectedLang && lang === "auto" && (
                      <span className="lang-detected" title="detected language">
                        · {detectedLang}
                      </span>
                    )}
                  </span>
                </div>

                {unanchoredMarks.length > 0 && (
                  <div className="marks-unanchored">
                    {unanchoredMarks.map((m) => (
                      <MarkPill key={m.idx} mark={m} onSave={saveMarkLabel} onReveal={revealRecording} />
                    ))}
                  </div>
                )}

                {segments.length > 0 ? (
                  <div className="transcript-body" ref={transcriptBodyRef}>
                    {segments.map((seg) => {
                      const segMarks = indexedMarks.filter(
                        (m) => m.segment_index === seg.index,
                      );
                      return (
                        <Fragment key={`${seg.speaker ?? "x"}-${seg.start}-${seg.index}`}>
                          <div
                            className={`t-line${seg.speaker ? ` speaker-${seg.speaker}` : ""}`}
                            data-at-ms={Math.round(seg.start * 1000)}
                          >
                            <span className="ts">{fmtSecs(seg.start)}</span>
                            {seg.speaker && (
                              <span className="spk" title={seg.speaker}>
                                {seg.speaker === "me" ? "M" : "T"}
                              </span>
                            )}
                            <span className="text">{seg.text}</span>
                          </div>
                          {segMarks.length > 0 && (
                            <div className="t-line t-marks">
                              {/* A hidden copy of the timestamp, so the marks line up
                                  under the text column exactly, whatever the font
                                  metrics turn out to be — no magic indent to keep in
                                  sync with `.ts`. */}
                              <span className="ts" aria-hidden="true">
                                {fmtSecs(seg.start)}
                              </span>
                              <span className="t-marks-row">
                                {segMarks.map((m) => (
                                  <MarkPill
                                    key={m.idx}
                                    mark={m}
                                    onSave={saveMarkLabel}
                                    onReveal={revealRecording}
                                  />
                                ))}
                              </span>
                            </div>
                          )}
                        </Fragment>
                      );
                    })}
                    {isTranscribing && (
                      <div className="t-line">
                        <span className="ts">…</span>
                        <span className="text partial">
                          {pass && pass.total > 1
                            ? `pass ${pass.index}/${pass.total}`
                            : "·"}
                        </span>
                      </div>
                    )}
                  </div>
                ) : transcript ? (
                  <div className="transcript-body">
                    {transcript.split("\n").map((line, i) =>
                      line.trim() ? (
                        <div key={i} className="t-line">
                          <span className="ts">{String(i + 1).padStart(2, "0")}</span>
                          <span className="text">{line}</span>
                        </div>
                      ) : null,
                    )}
                  </div>
                ) : (
                  <div className="transcript-empty">
                    {liveSession ? (
                      <>recording in progress — transcript will run on stop.</>
                    ) : isTranscribing ? (
                      <>loading whisper {LANG_LABEL[lang]}…</>
                    ) : (
                      <>
                        no transcript yet for this session.
                        <br />
                        <button
                          onClick={() => runTranscribe(activeFile)}
                          disabled={(!lastFile && !activeFile) || isTranscribing || !!encodingPath}
                          title={`transcribe this recording with ${activeModel || "the selected model"} in ${LANG_LABEL[lang]}`}
                        >
                          ▶ RUN WHISPER {LANG_LABEL[lang]}
                        </button>
                      </>
                    )}
                  </div>
                )}

                <div className="transcript-foot">
                  <span className="t-status">
                    {encodingPath ? (
                      <>
                        <span className="dot" />
                        ENCODING FLAC
                      </>
                    ) : isTranscribing ? (
                      <>
                        <span className="dot" />
                        TRANSCRIBING · {segments.length} seg
                      </>
                    ) : transcript || segments.length > 0 ? (
                      <>● {segments.length || lineCount(transcript)} seg</>
                    ) : liveSession ? (
                      <>
                        <span className="dot" />
                        STREAMING
                      </>
                    ) : (
                      <>○ EMPTY</>
                    )}
                  </span>
                  {/* Button convention across both drawers: a leading glyph names the
                      verb (▶ run, ↻ re-run, ■ stop, ✓ save), a trailing ↗ means it
                      hands off to Finder or a browser, and a bare label is what comes
                      out (COPY / MD / SRT / VTT) rather than an action on the app. */}
                  <span className="t-actions">
                    <select
                      className="t-model"
                      value={redoModelId}
                      onChange={(e) => setRedoModel(e.target.value)}
                      disabled={isTranscribing || downloadedModels.length === 0}
                      title="model for the next pass — does not change the default model"
                    >
                      {downloadedModels.map((m) => (
                        <option key={m.id} value={m.id}>
                          {m.label}
                        </option>
                      ))}
                    </select>
                    {isTranscribing ? (
                      <button
                        className="danger"
                        onClick={cancelTranscribe}
                        title="stop whisper — nothing is written, any existing transcript is kept"
                      >
                        ■ STOP
                      </button>
                    ) : (
                      <button
                        onClick={() => runTranscribe(activeFile, undefined, redoModelId)}
                        disabled={
                          !!encodingPath || (!lastFile && !activeFile) || !redoModelId
                        }
                        title={`re-transcribe with ${LANG_LABEL[lang]} / ${redoModelId || "no model"}`}
                      >
                        ↻ REDO
                      </button>
                    )}
                    <span className="t-actions-sep" />
                    <button
                      onClick={copyTranscript}
                      disabled={!transcript && segments.length === 0}
                      title="copy the whole transcript to the clipboard"
                    >
                      COPY
                    </button>
                    <button
                      onClick={() => exportTranscript("markdown")}
                      disabled={!canExportMd || isTranscribing}
                      title="export to Markdown (.md), next to the recording"
                    >
                      MD
                    </button>
                    <button
                      onClick={() => exportTranscript("srt")}
                      disabled={!canExportTimed || isTranscribing}
                      title={
                        canExportTimed
                          ? "export to SRT (.srt), next to the recording"
                          : "requires timestamps — re-transcribe this recording first"
                      }
                    >
                      SRT
                    </button>
                    <button
                      onClick={() => exportTranscript("vtt")}
                      disabled={!canExportTimed || isTranscribing}
                      title={
                        canExportTimed
                          ? "export to WebVTT (.vtt), next to the recording"
                          : "requires timestamps — re-transcribe this recording first"
                      }
                    >
                      VTT
                    </button>
                  </span>
                </div>
              </div>
            )}

            {drawer === "transcript" && activeTranscriptTab === "summary" && (
              <div className="summary-view">
                {!summaryIsLocal && (
                  <p className="provider-warning">
                    ⚠ sending the transcript to {summaryConfig.base_url || "a remote endpoint"} — it leaves this
                    machine.
                  </p>
                )}
                {summary?.stale && (
                  <p className="setup-hint bad block">
                    ⚠ outdated — this recording was re-transcribed since this summary was generated.
                  </p>
                )}

                {summaryGenerating ? (
                  <div className="transcript-empty">
                    {summaryMode === "map_reduce" && summaryChunkProgress
                      ? `chunk ${Math.max(1, summaryChunkProgress.index)}/${summaryChunkProgress.total}…`
                      : "generating…"}
                    {summaryStreamText && <pre className="summary-stream">{summaryStreamText}</pre>}
                  </div>
                ) : summary ? (
                  <div className="summary-body">
                    {summary.parse_fallback && (
                      <p className="setup-hint bad block">
                        unstructured summary — the model did not return the expected format.
                      </p>
                    )}
                    <div className="summary-narrative">
                      {summary.narrative
                        .split("\n")
                        .filter((p) => p.trim())
                        .map((p, i) => (
                          <p key={i}>{p}</p>
                        ))}
                    </div>
                    {summary.key_points.length > 0 && (
                      <ul className="summary-points">
                        {summary.key_points.map((point, i) => (
                          <li key={i}>· {point}</li>
                        ))}
                      </ul>
                    )}
                    {summary.action_items.length > 0 && (
                      <div className="summary-actions">
                        {summary.action_items.map((item, i) => (
                          <div key={i} className="summary-action-row">
                            <span className="summary-action-owner">
                              {item.owner === "me" ? "ME" : item.owner === "them" ? "THEM" : "—"}
                            </span>
                            <span className="summary-action-text">{item.text}</span>
                          </div>
                        ))}
                      </div>
                    )}
                  </div>
                ) : (
                  <div className="transcript-empty">
                    {!canExportMd ? (
                      <>no transcript yet — transcribe this recording first.</>
                    ) : (
                      <>no summary yet for this recording.</>
                    )}
                  </div>
                )}

                <div className="transcript-foot">
                  <span className="t-status">
                    {summaryGenerating ? (
                      <>
                        <span className="dot" />
                        SUMMARIZING
                      </>
                    ) : summary ? (
                      <>
                        ● {summary.key_points.length} pts · {summary.action_items.length} actions
                      </>
                    ) : (
                      <>○ EMPTY</>
                    )}
                  </span>
                  <span className="t-actions">
                    {summaryGenerating ? (
                      <button onClick={cancelSummary} title="stop generating this summary">
                        ■ CANCEL
                      </button>
                    ) : (
                      <button
                        onClick={() => generateSummary(activeFile)}
                        disabled={!canExportMd}
                        title={
                          !canExportMd
                            ? "transcribe this recording first"
                            : summary
                              ? "discard this summary and generate it again"
                              : `summarize this transcript with ${summaryConfig.model || "the configured model"}`
                        }
                      >
                        {summary ? "↻ REGENERATE" : "▶ GENERATE"}
                      </button>
                    )}
                  </span>
                </div>
              </div>
            )}
          </div>
        </div>

        <div className="device-foot">
          <span>
            <b>SPACE</b> rec/pause · <b>S</b> stop · <b>F</b> files
          </span>
          <span title="format written to disk">
            {storage.khz} · {storage.depth} · {storage.layout}
          </span>
        </div>

        <div className="toast-stack">
          {toasts.map((t) => (
            <div key={t.id} className={`toast toast-${t.kind}`}>
              <span className="toast-kind">
                {t.kind === "error" ? "ERR" : t.kind === "ok" ? "OK" : t.kind === "warn" ? "!" : "i"}
              </span>
              <span className="toast-msg">{t.message}</span>
              {t.revealPath && (
                <button
                  type="button"
                  className="toast-reveal"
                  onClick={() => revealRecording(t.revealPath as string)}
                  title="reveal in Finder"
                >
                  ↗
                </button>
              )}
              <button
                type="button"
                className="toast-x"
                onClick={() =>
                  setToasts((prev) => prev.filter((x) => x.id !== t.id))
                }
                title="dismiss"
              >
                ×
              </button>
            </div>
          ))}
        </div>
      </div>
    </div>
  );
}

function Meter({
  kind,
  value,
  enabled,
  onToggle,
  row,
}: {
  kind: string;
  value: number;
  enabled: boolean;
  onToggle: () => void;
  row: string;
}) {
  const total = 20;
  const effective = enabled ? value : 0;
  const lit = Math.round(Math.min(effective * 1.9, 1) * total);

  return (
    <div className={`lcd-meter ${row}${enabled ? "" : " muted"}`}>
      <button type="button" className="ch" onClick={onToggle} title={`${enabled ? "Mute" : "Unmute"} ${kind}`}>
        {kind === "mic" ? "M" : "S"}
      </button>
      <span className="bars">
        {Array.from({ length: total }, (_, index) => {
          let cls = "";
          let ch = "░";
          if (index < lit) {
            ch = "█";
            cls = index > total * 0.85 ? "hot" : index > total * 0.6 ? "mid" : "on";
          }
          return (
            <span className={cls} key={index}>
              {ch}
            </span>
          );
        })}
      </span>
      <span className="db">{enabled ? toDb(value) : "MUTE"}</span>
    </div>
  );
}

/// A bookmarked moment, rendered inline next to the segment it anchored to
/// (or in its own row when it didn't anchor to anything). Click to attach a
/// label — marks are captured as bare timestamps (plan 07 §3.4: no typing
/// while a global shortcut fired this from another app), so the label is
/// always added after the fact, from here.
function MarkPill({
  mark,
  onSave,
  onReveal,
}: {
  mark: {
    idx: number;
    at_ms: number;
    label: string | null;
    segment_index: number | null;
    image: string | null;
    image_path: string | null;
  };
  onSave: (index: number, label: string) => void;
  onReveal: (path: string) => void;
}) {
  const [editing, setEditing] = useState(false);
  const [value, setValue] = useState(mark.label ?? "");

  useEffect(() => {
    setValue(mark.label ?? "");
  }, [mark.label]);

  // A screenshot is a mark with an image attached (plan 13), so it keeps the
  // pill — label included — and gains a thumbnail. Modest, because the window
  // is 472 px wide; the full image is one click away in the Finder.
  const shot = mark.image_path ? (
    <button
      type="button"
      className="mark-shot"
      onClick={() => onReveal(mark.image_path!)}
      title={`${mark.image} · click to reveal in Finder`}
    >
      <img src={convertFileSrc(mark.image_path)} alt="" />
    </button>
  ) : null;

  if (editing) {
    return (
      <>
        <input
          type="text"
          className="mark-pill-input"
          autoFocus
          value={value}
          placeholder="label…"
          onChange={(e) => setValue(e.target.value)}
          onBlur={() => {
            setEditing(false);
            onSave(mark.idx, value);
          }}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              setEditing(false);
              onSave(mark.idx, value);
            } else if (e.key === "Escape") {
              setEditing(false);
              setValue(mark.label ?? "");
            }
          }}
        />
        {shot}
      </>
    );
  }

  return (
    <>
      <button
        type="button"
        className="mark-pill"
        onClick={() => setEditing(true)}
        title="click to label this mark"
      >
        {mark.image ? "◱" : "⚑"} {fmtSecs(mark.at_ms / 1000)}
        {mark.label ? ` · ${mark.label}` : ""}
      </button>
      {shot}
    </>
  );
}

function permClass(perm: string | undefined) {
  if (perm === "authorized") return "ok";
  if (perm === "denied" || perm === "restricted") return "bad";
  return "neutral";
}

function fmtMB(bytes: number) {
  if (bytes >= 1_000_000_000) return `${(bytes / 1_000_000_000).toFixed(1)} GB`;
  // A short recording is a few hundred KB, so "0 MB" would be the common case
  // for the encode toast; models are all far above this branch.
  if (bytes < 1_000_000) return `${Math.max(1, Math.round(bytes / 1_000))} KB`;
  return `${Math.round(bytes / 1_000_000)} MB`;
}

function fmtSecs(secs: number) {
  if (!Number.isFinite(secs) || secs < 0) return "00:00";
  const total = Math.floor(secs);
  const m = Math.floor(total / 60).toString().padStart(2, "0");
  const s = (total % 60).toString().padStart(2, "0");
  return `${m}:${s}`;
}

function lineCount(text: string) {
  if (!text) return 0;
  return text.split("\n").filter((line) => line.trim().length > 0).length;
}

function formatDurMs(ms: number) {
  if (!ms || ms < 1000) return "—";
  const total = Math.floor(ms / 1000);
  const minutes = Math.floor(total / 60)
    .toString()
    .padStart(2, "0");
  const seconds = (total % 60).toString().padStart(2, "0");
  return `${minutes}:${seconds}`;
}

function formatDate(secs: number) {
  if (!secs) return "--";
  const d = new Date(secs * 1000);
  return `${String(d.getMonth() + 1).padStart(2, "0")}-${String(d.getDate()).padStart(2, "0")}`;
}

function toDb(value: number) {
  if (value < 0.001) return "-∞";
  return `${Math.round(20 * Math.log10(value))}dB`;
}

function lastBaseName(path: string): string | null {
  if (!path) return null;
  return path.split("/").pop() ?? null;
}

/** The newest `n` history values, right-aligned and zero-padded on the left. */
function latestCols(hist: number[], n: number): number[] {
  const cols = new Array<number>(n).fill(0);
  const take = Math.min(n, hist.length);
  for (let i = 0; i < take; i += 1) {
    cols[n - 1 - i] = hist[hist.length - 1 - i];
  }
  return cols;
}

/**
 * Draws each column as a vertical bar of `v * rows` cells centred on the
 * middle row: the centre cell fills first, then the bar grows outward one
 * cell up and one down, with RAMP glyphs covering the fractional remainder.
 */
function renderWave(cols: number[], rows: number) {
  const top = RAMP.length - 1;
  const half = Math.floor(rows / 2);
  const out: string[] = [];
  for (let r = 0; r < rows; r += 1) {
    let line = "";
    const dist = Math.abs(r - half);
    for (let c = 0; c < cols.length; c += 1) {
      const v = cols[c];
      if (v < 0.02) {
        line += dist === 0 ? RAMP[0] : " ";
        continue;
      }
      const totalCells = v * rows;
      const cover =
        dist === 0
          ? Math.min(1, totalCells)
          : Math.min(1, Math.max(0, (totalCells - 1) / 2 - (dist - 1)));
      line += cover <= 0 ? " " : RAMP[Math.max(1, Math.min(top, Math.ceil(cover * top)))];
    }
    out.push(line);
  }
  return out.join("\n");
}

export default App;
