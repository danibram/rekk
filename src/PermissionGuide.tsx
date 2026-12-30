import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { GUIDE_PENDING, permissionStep, SCREEN_REQUESTED, type PermissionStatus } from "./permissions";
import "./PermissionGuide.css";

// Let AppKit handle the original mouse event, even when Settings has focus.
function DragIcon() {
  const icon = useRef<HTMLSpanElement>(null);
  const [unavailable, setUnavailable] = useState(false);

  useEffect(() => {
    const element = icon.current!;
    const display = element.closest(".guide-display")!;
    function syncBounds() {
      const { x, y, width, height } = element.getBoundingClientRect();
      void invoke("set_drag_icon", { bounds: [x, y, width, height] })
        .catch(() => setUnavailable(true));
    }
    const observer = new ResizeObserver(syncBounds);
    observer.observe(element.closest(".guide-drag")!);
    observer.observe(element.closest("section")!);
    display.addEventListener("scroll", syncBounds);
    return () => {
      observer.disconnect();
      display.removeEventListener("scroll", syncBounds);
      void invoke("set_drag_icon", { bounds: null }).catch(() => {});
    };
  }, []);

  return (
    <div className="guide-drag">
      <span className="guide-icon" ref={icon}>
        <img src="/rekk-icon.svg" alt="Rekk" draggable={false} />
      </span>
      <span className="guide-arrow" aria-hidden="true">⟶</span>
      <span>{unavailable ? "Use + to add the installed Rekk.app." : "Missing from the list? Drag this icon into it."}</span>
    </div>
  );
}

export default function PermissionGuide() {
  const [status, setStatus] = useState<PermissionStatus | null>(null);
  const [screenRequested, setScreenRequested] = useState(() => localStorage.getItem(SCREEN_REQUESTED) === "1");
  const [resuming] = useState(() => localStorage.getItem(GUIDE_PENDING) === "1");
  const [audioAttempted, setAudioAttempted] = useState(false);
  const [testing, setTesting] = useState(false);
  const [checkFailed, setCheckFailed] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  useEffect(() => {
    let active = true;
    let checking = false;
    async function check() {
      if (checking) return;
      checking = true;
      try {
        const next = await invoke<PermissionStatus>("permission_status");
        if (active) {
          setStatus(next);
          setCheckFailed(false);
        }
      } catch {
        if (active) setCheckFailed(true);
      } finally {
        checking = false;
      }
    }
    void check();
    const timer = window.setInterval(check, 1000);
    window.addEventListener("focus", check);
    return () => {
      active = false;
      window.clearInterval(timer);
      window.removeEventListener("focus", check);
    };
  }, []);

  const step = status && permissionStep(status, screenRequested, audioAttempted);
  const screen = step === "request-screen" || step === "screen-settings";
  const audio = step === "request-audio" || step === "audio-settings";
  const outputReady = status?.audio_only ? status.audio_verified : status?.screen_permission === "authorized";
  const done = step === "done";

  useEffect(() => {
    setError("");
    if (done) localStorage.removeItem(GUIDE_PENDING);
  }, [step, done]);

  async function run(action: () => Promise<unknown>) {
    setBusy(true);
    setError("");
    try {
      await action();
    } catch (err) {
      setError(String(err));
    } finally {
      setBusy(false);
    }
  }

  function openSettings() {
    void run(async () => {
      localStorage.setItem(GUIDE_PENDING, "1");
      await invoke("open_privacy_settings", { panel: screen || audio ? "screen" : "microphone" });
      if (screen) setScreenRequested(true);
    });
  }

  function checkAudio() {
    localStorage.setItem(GUIDE_PENDING, "1");
    setAudioAttempted(true);
    setTesting(true);
    void run(async () => {
      await invoke("verify_system_audio");
      setStatus(await invoke<PermissionStatus>("permission_status"));
    }).finally(() => setTesting(false));
  }

  function close() {
    localStorage.removeItem(GUIDE_PENDING);
    getCurrentWindow().close().catch((err) => setError(String(err)));
  }

  return (
    <main className="device permission-guide">
      <header className="topbar" data-tauri-drag-region>
        <span className="brand" data-tauri-drag-region>REKK</span>
        <span data-tauri-drag-region>Permissions</span>
        <button className="close-btn" onClick={close} aria-label="Close guide">×</button>
      </header>
      <div className="guide-display">
        <div className="guide-progress">
          <span className={status?.mic_permission === "authorized" ? "granted" : ""}
            aria-current={step && !screen && !audio && !done ? "step" : undefined}>
            {status?.mic_permission === "authorized" ? "✓" : "01"} Microphone
          </span>
          <span className={outputReady ? "granted" : ""}
            aria-current={screen || audio ? "step" : undefined}>
            {outputReady ? "✓" : "02"} {status?.audio_only ? "System audio" : "Screen + audio"}
          </span>
        </div>
        <section aria-live="polite">
          {!step && <p>Checking macOS permissions…</p>}
          {step === "request-mic" && (
            <>
              <h1>Record your voice</h1>
              <p>Rekk uses your microphone to record your side of a conversation.</p>
              <p>Choose <strong>Allow</strong> when macOS asks.</p>
            </>
          )}
          {step === "mic-settings" && (
            <>
              <h1>Enable the microphone</h1>
              <p>In System Settings, go to <strong>Privacy &amp; Security › Microphone</strong> and turn on Rekk.</p>
              <p>This guide updates automatically.</p>
            </>
          )}
          {step === "restricted-mic" && (
            <>
              <h1>Microphone restricted</h1>
              <p>Check Screen Time restrictions or ask your administrator to allow microphone access on this Mac.</p>
            </>
          )}
          {step === "request-audio" && (
            <>
              <h1>{resuming ? "Verify system audio" : "Record system audio"}</h1>
              <p>{resuming ? "Welcome back. Check that Rekk can hear other apps." : "Rekk can record sound from other apps without seeing your screen."}</p>
              <p>Choose <strong>Allow</strong> if macOS asks. Rekk plays a short sound to confirm access. No audio is saved.</p>
            </>
          )}
          {step === "audio-settings" && (
            <>
              <h1>{testing ? "Checking system audio…" : "Check system audio"}</h1>
              {testing ? <p>Allow system audio if macOS asks. Listening for a short test sound…</p> : (
                <>
                  {!error && <p>No signal yet. If you just allowed access, choose Try again.</p>}
                  <p>In <button disabled={busy} onClick={openSettings}>System Settings ↗</button>, enable Rekk under <strong>System Audio Recording Only</strong>.</p>
                  <DragIcon />
                  <button disabled={busy} onClick={() => run(() => invoke("reveal_app"))}>Show in Finder</button>
                </>
              )}
            </>
          )}
          {step === "request-screen" && (
            <>
              <h1>Record system audio</h1>
              <p>To record other apps, Rekk needs full <strong>Screen &amp; System Audio Recording</strong> access. Audio Only won’t work.</p>
              <p>Rekk saves screenshots only when you ask for one.</p>
            </>
          )}
          {step === "screen-settings" && (
            <>
              <h1>Turn on Rekk</h1>
              <p>Enable Rekk under <strong>Screen &amp; System Audio Recording</strong>, above Audio Only.</p>
              <DragIcon />
              <p>Or use + to add Rekk. <button disabled={busy} onClick={() => run(() => invoke("reveal_app"))}>Show in Finder</button></p>
              <p>If macOS asks, quit and reopen Rekk.</p>
            </>
          )}
          {done && (
            <>
              <h1>Permissions granted</h1>
              <p>{status?.audio_only ? "Microphone access is on and Rekk received system audio." : "You can now record your voice and system audio."}</p>
            </>
          )}
        </section>
        {checkFailed && <p role="status">Couldn’t check permissions. Retrying…</p>}
        {error && <p role="alert">{error}</p>}
      </div>
      <footer>
        {!done && <button onClick={close}>Skip for now</button>}
        {step === "request-mic" && (
          <button className="guide-primary" disabled={busy} onClick={() => run(() => invoke("request_mic_permission"))}>
            Allow microphone
          </button>
        )}
        {audio && (
          <button className="guide-primary" disabled={busy} onClick={checkAudio}>
            {testing ? "Checking…" : audioAttempted ? "Try again" : resuming ? "Verify access" : "Allow system audio"}
          </button>
        )}
        {step === "request-screen" && (
          <button className="guide-primary" disabled={busy} onClick={() => run(async () => {
            localStorage.setItem(GUIDE_PENDING, "1");
            const granted = await invoke<boolean>("prompt_screen_permission");
            localStorage.setItem(SCREEN_REQUESTED, "1");
            if (!granted) setScreenRequested(true);
          })}>
            Request access
          </button>
        )}
        {(step === "mic-settings" || step === "restricted-mic" || step === "screen-settings") && (
          <button className="guide-primary" disabled={busy} onClick={openSettings}>Open Settings ↗</button>
        )}
        {done && <button className="guide-primary" onClick={close}>Back to Rekk</button>}
      </footer>
    </main>
  );
}
