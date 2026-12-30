# Rekk

A tiny macOS audio recorder that captures your microphone **and** the system audio at the same time, cancels the speaker → mic echo with WebRTC AEC, and transcribes the result locally with [whisper.cpp](https://github.com/ggerganov/whisper.cpp). No cloud, no Python, no subscription.

![Rekk](./.github/assets/rekk.png)

<img src="./.github/assets/rekk-setup.png" alt="Rekk setup with microphone access and system audio verified" width="472" />

## What it does

- **Mic + system audio in one WAV**. Core Audio captures the system output without a virtual audio driver.
- **Acoustic Echo Cancellation** (WebRTC AudioProcessing). Record meetings on speakers without the doubled-voice effect.
- **Local transcription** via `whisper.cpp` with Metal acceleration. Models stay on disk under `~/Library/Application Support/io.dbr.rekk/models/`. Nothing leaves the machine.
- **Streaming segments**: transcript lines appear as Whisper decodes them, not at the end.
- **Silence is skipped** with whisper.cpp's Silero VAD, so the decoder stops inventing text over the quiet stretches of a meeting. A glossary of proper nouns is fed to it as an initial prompt so names come out spelled right.
- **Search the library** by what was said: transcripts, mark labels, summaries and file names. Clicking a result jumps to that moment in the transcript.
- **Compact LCD-handheld UI** that pins to a corner of your screen while you work.
- **Pause / resume**, per-source mute (mic / system), language selector (ES / EN / Auto), re-transcribe in another language at any time, files browser with `reveal in Finder`.

## Requirements

- macOS 11+ (Apple Silicon recommended; Metal backend kicks in there).
- About 600 MB free for the default `small` Whisper model (other sizes available from inside the app).
- Allow microphone and system audio access. On macOS versions before 14.2, system audio also requires screen recording access.

## Install

Download the DMG for your Mac from [Releases](https://github.com/danibram/rekk/releases). Choose `aarch64` for Apple Silicon or `x64` for Intel. Open it and drag `Rekk.app` to `/Applications`.

The binary is **not** notarized — first launch will need a right-click → Open → Open to dismiss Gatekeeper, or `xattr -dr com.apple.quarantine /Applications/Rekk.app`.

## Build from source

```sh
# one-time toolchain (Homebrew)
brew install cmake meson ninja

# clone + run
git clone https://github.com/danibram/rekk
cd rekk
npm install
npm run tauri build     # → src-tauri/target/release/bundle/macos/Rekk.app
                        # → src-tauri/target/release/bundle/dmg/Rekk_*.dmg
```

The first build compiles `whisper.cpp` (with Metal) and `webrtc-audio-processing` from source — expect 2–4 minutes once, cached afterward.

For development hot-reload:

```sh
npm run tauri dev
```

## Architecture

```
┌────────────────────────────────────────────────────────────┐
│                          React UI                          │
│  topbar · LCD strip · controls · drawer (files/tx/setup)   │
└────────────────────────┬───────────────────────────────────┘
                         │  Tauri IPC (invoke + event)
                         ▼
┌────────────────────────────────────────────────────────────┐
│                       Rust backend                         │
│                                                            │
│  CPAL ─┐   Core Audio tap ───┐                             │
│        │                     │                             │
│        ▼                     ▼                             │
│   mic stream ───► WebRTC AEC ◄── system audio              │
│                       │                                    │
│                       ▼                                    │
│                  mixed WAV file ───► whisper.cpp (Metal)   │
│                                              │             │
│                                              ▼             │
│                                       .txt transcript      │
└────────────────────────────────────────────────────────────┘
```

Key crates: [`cpal`](https://github.com/RustAudio/cpal), [`screencapturekit-rs`](https://github.com/doom-fish/screencapturekit-rs), [`webrtc-audio-processing`](https://github.com/tonarino/webrtc-audio-processing), [`whisper-rs`](https://github.com/tazz4843/whisper-rs), [`hound`](https://github.com/ruuda/hound) for WAV I/O, [`tauri`](https://tauri.app) v2 for the shell.

## macOS permissions

When access is missing, Rekk opens a floating guide once. Reopen it from **Setup → Permission guide** at any time.

1. Allow **Microphone** to record your voice. If you already declined, the guide opens the Microphone panel in System Settings.
2. On **macOS 14.2 or later**, choose **Allow system audio**. Rekk uses a [Core Audio process tap](https://developer.apple.com/documentation/CoreAudio/capturing-system-audio-with-core-audio-taps) to record sound from other apps. Allow **System Audio Recording Only**. The guide plays a short sound and checks for a signal. If the prompt outlasts the sound, select **Try again**.
3. On older systems, Rekk uses ScreenCaptureKit and needs **Screen & System Audio Recording**. If Rekk is missing, drag the icon from the guide into the appropriate list or use **+** to select the installed app. Quit and reopen Rekk if macOS asks.

On Macs with audio taps, only taking a screenshot requests screen access. Rekk never switches to screen capture when an audio tap fails.

### Checking access

Opening the guide does not start a stream. macOS reports microphone authorization directly. **Audio only** identifies the capture mode. **Signal verified** means the guide received system audio in this session. The guide keeps its sound check in memory and offers a shortcut to System Settings if access needs attention.

An ad-hoc rebuild can leave an enabled switch associated with an older signature. If reopening the app does not resolve it, **Setup → Recovery → Reset & restart** clears both grants for this copy of Rekk after confirmation. The guide will ask again.

## Credits

- [Georgi Gerganov](https://github.com/ggerganov) for [whisper.cpp](https://github.com/ggerganov/whisper.cpp) and the GGML model format hosted on [huggingface.co/ggerganov/whisper.cpp](https://huggingface.co/ggerganov/whisper.cpp).
- The WebRTC team for the [AudioProcessing](https://webrtc.googlesource.com/src/+/refs/heads/main/modules/audio_processing/) module, repackaged by PulseAudio and then by [tonarino](https://github.com/tonarino) for Rust.
- [doom-fish/screencapturekit-rs](https://github.com/doom-fish/screencapturekit-rs) for the safe Rust bindings to ScreenCaptureKit.
- [tazz4843/whisper-rs](https://github.com/tazz4843/whisper-rs) for the whisper.cpp bindings.
- The [Tauri](https://tauri.app) project for the shell.

## License

[MIT](./LICENSE) · © 2026 [danibram](https://github.com/danibram)
