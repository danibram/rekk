# Contributing to Rekk

Thanks for taking the time. Rekk is a small macOS audio recorder + local Whisper transcriber built with Tauri + Rust + React. Contributions of any size are welcome.

## Reporting bugs

Open an issue on GitHub with:

- macOS version (`sw_vers -productVersion`).
- Hardware (Apple Silicon / Intel).
- The Rekk version (visible inside the app or in `Cargo.toml`).
- Exact steps to reproduce.
- The error toast text or the binary's stderr from `Rekk.app/Contents/MacOS/tauri-apprek` if it crashes at launch.

## Suggesting features

Open an issue before writing code. Rekk has an intentionally small surface (record → mix → transcribe locally), so a tight discussion up front avoids wasted work.

## Development setup

Prerequisites — install all of these via Homebrew on macOS:

```sh
brew install cmake meson ninja
```

Then:

```sh
git clone https://github.com/danibram/rekk
cd rekk
npm install
npm run tauri dev
```

The first build compiles `whisper.cpp` and `webrtc-audio-processing` from source — expect 2–4 minutes once. Subsequent builds are incremental.

### Required Xcode toolchain

- Use Xcode 26 with the macOS 26 SDK to match the release workflow.

The `MACOSX_DEPLOYMENT_TARGET` is pinned to 11.0 in `src-tauri/.cargo/config.toml` because `whisper.cpp` uses `std::filesystem` which requires 10.15+. Don't lower this without checking that whisper.cpp still builds.

## Running tests

Run `npm test` with Node 24 or newer and `cargo test --locked` from `src-tauri`. Then check the native app on a Mac.

1. Open **Setup → Permission guide**. On macOS 14.2 or newer, verify microphone and system audio with screen recording disabled. On older versions, grant screen recording access for system audio.
2. Record a clip with speech and system sound. Pause, resume and stop.
3. Play the saved recording and check that both sources are audible.
4. After stop, the transcript drawer auto-opens and Whisper segments stream in.
5. Mute toggles `M` / `S` in the LCD remove that source from the mix.
6. `AEC` toggle pill removes the speaker→mic echo when recording with speakers.

## Style

- Rust: `cargo fmt` before committing.
- TypeScript: oxlint / no autoformatter is enforced, but try to follow the existing style.
- No comments unless the *why* is non-obvious — names should explain *what*.
- Keep CSS in `src/App.css`. Tailwind / styled-components are explicitly avoided.

## Commit messages

Short imperative subject. Optionally a body explaining *why*, not *what*.

```
add ducking fallback when AEC fails to init

WebRTC APM bombs on devices reporting a 44.1kHz mic config because
SCK won't downsample below 48k. Fall back to gating mic when system
is loud so the user isn't left with raw echo.
```

## License

By contributing you agree your changes are released under the [MIT License](./LICENSE) that governs the rest of the project.
