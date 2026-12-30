//! In-memory sound check for the permission guide. A silent stream or an unavailable device does
//! not change what macOS reports about the application's permissions.
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use tauri::AppHandle;

use crate::{
    permissions, SharedAecProcessor, SharedSystemAudio, SystemAudioCapture, SystemAudioState,
    TARGET_SAMPLE_RATE,
};

// Only describes the last explicit test in this process. Core Audio has no
// equivalent of the screen preflight. Never turn silence into a denial.
static VERIFIED: AtomicBool = AtomicBool::new(false);

pub fn verified() -> bool {
    VERIFIED.load(Ordering::Relaxed)
}

const TEST_DURATION: Duration = Duration::from_millis(1500);

#[tauri::command]
pub(super) async fn verify_system_audio(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        let _idle = permissions::idle_recorder()?;
        VERIFIED.store(false, Ordering::Relaxed);
        if !crate::audio_tap::supported() {
            return Err("Audio-only capture requires macOS 14.2 or later.".into());
        }
        use webrtc_audio_processing::Processor;
        let aec: SharedAecProcessor = Arc::new(
            Processor::new(TARGET_SAMPLE_RATE)
                .map_err(|err| format!("Could not initialize AEC processor: {err}"))?,
        );
        let sink: SharedSystemAudio = Arc::new(Mutex::new(SystemAudioState::default()));
        let capture =
            SystemAudioCapture::start(TARGET_SAMPLE_RATE, sink.clone(), app, Instant::now(), aec)
                .map_err(|err| format!("System audio capture failed: {err}"))?;

        // Start playback asynchronously. Waiting for the whole sound before
        // measuring can push its initial transient out of the three-second FIFO.
        std::thread::sleep(Duration::from_millis(350));
        let player = std::process::Command::new("/usr/bin/afplay")
            .args(["-v", "0.35", "/System/Library/Sounds/Pop.aiff"])
            .spawn();
        std::thread::sleep(TEST_DURATION);
        let stopped = capture.stop();
        let status = player
            .and_then(|mut child| child.wait())
            .map_err(|e| format!("Could not play test sound: {e}"))?;
        if !status.success() {
            return Err("Could not play test sound. Check your output device.".into());
        }
        stopped?;
        let audio = sink.lock().map_err(|_| "System audio test interrupted")?;
        let signal = audio.samples.iter().any(|v| v.abs() > 0.00001);
        VERIFIED.store(signal, Ordering::Relaxed);
        Ok(())
    })
    .await
    .map_err(|err| format!("Probe task panicked: {err}"))?
}
