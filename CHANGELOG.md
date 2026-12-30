# Changelog

All notable changes to this project are documented here.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/)
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.0](https://github.com/danibram/rekk/compare/v0.3.0...v0.4.0) - 2026-12-30

### Features
- Record system audio without screen access on macOS 14.2 and later using Core Audio taps ([0a5464e](https://github.com/danibram/rekk/commit/0a5464e4721b28d59f95b080fc43b99e0e3fdf63)).
- Set up microphone and system audio in a floating permission guide that verifies sound in memory and resumes after a restart.
- Simplify Setup with one entry point for permissions and a separate recovery section.

## [0.3.0](https://github.com/danibram/rekk/compare/v0.2.0...v0.3.0) - 2026-08-19


### Documentation
- List VAD and library search in the README feature list ([91ec64b](https://github.com/danibram/rekk/commit/91ec64b3f3360e96e00ef6a4626b1ad38eb1265d))
- **plans**: Plans 15-17 and a backlog for the features left out ([18b3103](https://github.com/danibram/rekk/commit/18b3103f6610c551e6a6e682a2db92cde71abf12))


### Features
- **search**: Full-text search across the recordings library ([1dd7281](https://github.com/danibram/rekk/commit/1dd72813f90a80ade6fda9da177bfaf5c2b5cda8))
- **whisper**: Silero VAD and an initial prompt with a user glossary ([b6b98e4](https://github.com/danibram/rekk/commit/b6b98e41b001ad8e4ffd03f142cf106e67119fff))

## [0.2.0](https://github.com/danibram/rekk/compare/v0.1.0...v0.2.0) - 2026-08-13


### Bug fixes
- **ui**: Draw the waveform from real meter history instead of a synthetic animation ([cd6d31b](https://github.com/danibram/rekk/commit/cd6d31bf4f9d11a52bd78a4c4d604f78ab9c237d))


### Documentation
- Explain why the full Screen Recording permission is required ([1be457f](https://github.com/danibram/rekk/commit/1be457f1576ba7de0943f8cc0fb89abe6cc9e621))
- **plans**: Shared code context and implementation plans 01-14 ([da53448](https://github.com/danibram/rekk/commit/da534483f326aa7b94fe8dd29347dcbeaa00e440))
- Move README screenshots out of design-reference into .github/assets ([623da6f](https://github.com/danibram/rekk/commit/623da6fdbd9a7a1fadbdf4d86b7385820b482eb6))
- Add setup & diagnostics screenshot to README ([4baffa7](https://github.com/danibram/rekk/commit/4baffa7f7369847625083b021caeece7430f20d7))


### Features
- **ui**: LCD interface for the full suite — setup drawer, transcripts, marks, import and the pinned mini strip ([58bd8f5](https://github.com/danibram/rekk/commit/58bd8f514df3044ed8945215e05a4a475d8312d0))
- **ui**: Time formatting and window sizing helpers, unit tested ([2d66b38](https://github.com/danibram/rekk/commit/2d66b3888780e02891516a18fc8c32fa696a4448))
- **ui**: Animated tray waveform while recording ([940cfda](https://github.com/danibram/rekk/commit/940cfdadd10892f5b84102f96b460bc98b002a36))
- **models**: Whisper model deletion and import, with active-model fallback ([179510c](https://github.com/danibram/rekk/commit/179510cf24190a55f36e5f4dfbb9c1461b0dcdb3))
- **marks**: Bookmarks and screenshots from global hotkeys and the menu bar tray ([0dca258](https://github.com/danibram/rekk/commit/0dca2580c6be45942a2f5cdccb3b1968ff34cc2c))
- **recorder**: Idle reminder when minutes pass with nothing heard ([65df2ef](https://github.com/danibram/rekk/commit/65df2efda77fc7e9b5432596cde806fc798b0077))
- **whisper**: Stereo speaker attribution, transcript JSON sidecar and the rewired capture core ([3f2e137](https://github.com/danibram/rekk/commit/3f2e137f4faa2ecc401aada006942f200abd4ace))
- **import**: External audio import via AVAssetReader ([358c631](https://github.com/danibram/rekk/commit/358c63181e22838893d642d577574686fde5f776))
- **marks**: Screenshot capture for bookmarked moments ([478eb42](https://github.com/danibram/rekk/commit/478eb42db06e834b6a00f350bf155fb9fc4a5d1c))
- **summary**: Local transcript summarization with per-chunk progress ([66b6759](https://github.com/danibram/rekk/commit/66b67594ca59ec8d8e075ac4cc8105efb5213be4))
- **webhook**: Queued POST on finished recordings with retries and backoff ([0f66158](https://github.com/danibram/rekk/commit/0f66158cb3fdaac5b5afcb38f0166f1038e92d9d))
- **export**: Transcript export to Markdown, SRT and WebVTT ([8da74d0](https://github.com/danibram/rekk/commit/8da74d066e557af3000d108509c246e7920ccf6b))
- **storage**: 24 kHz FLAC encoding for recordings ([b0a9958](https://github.com/danibram/rekk/commit/b0a9958b961cc42b04e502c8df00f81c29f1e0ae))
- **recorder**: Decimation pipeline and automatic mic makeup gain toward -9 dBFS ([7af2bb9](https://github.com/danibram/rekk/commit/7af2bb926d82dfeedb911b70085f5d152bf54415))
- **storage**: Per-recording folder layout and shared path helpers ([66ab17d](https://github.com/danibram/rekk/commit/66ab17dc9765244e214c6579f007f07c7d21e8ef))
- **config**: Persistent app configuration on disk ([ae34a49](https://github.com/danibram/rekk/commit/ae34a491f0969107a2234114bd14108ac6768558))

## [0.1.0](https://github.com/danibram/rekk/releases/tag/v0.1.0) - 2026-05-21


### CI
- **release**: Fetch full git history so git-cliff sees all commits ([91eba14](https://github.com/danibram/rekk/commit/91eba143614fb22d83abb0233e1cd152e72a249e))
- **release**: Call git-cliff directly via brew, drop the broken action ([25a581d](https://github.com/danibram/rekk/commit/25a581d25e30f88640bf1ba7b2dc8f2fb9662083))
- Use git-cliff to populate the release body from conventional commits ([30ba959](https://github.com/danibram/rekk/commit/30ba9599127c2d35eb9fbb9f7870688c55f1186b))
- MacOS build and release pipeline on tag push ([9205937](https://github.com/danibram/rekk/commit/92059376a23b025fe0bd7dd2a15803434b4ee0bb))


### Chores
- **changelog**: Add git-cliff config and v0.1.0 CHANGELOG ([98cd5cb](https://github.com/danibram/rekk/commit/98cd5cb6d15d0d6dcb5c75f1e92f50b1072e35f0))
- Scaffold Tauri 2 + React project ([6613037](https://github.com/danibram/rekk/commit/6613037a6c594100dd6f677b64c887281e02409e))


### Documentation
- README, CONTRIBUTING, GitHub issue and PR templates ([e986356](https://github.com/danibram/rekk/commit/e9863568713bc1ef8afd2947d6a852f78a4bca69))


### Features
- **ui**: LCD-handheld React interface ([d7a529e](https://github.com/danibram/rekk/commit/d7a529ebd44ec269d2fedc94fd4eef216025ebbc))
- **whisper**: Local transcription with model downloader ([c2d8f20](https://github.com/danibram/rekk/commit/c2d8f20613faf8de722cb148a487a970c53dd1d6))
- **recorder**: Mic + system audio capture with WebRTC AEC ([a56d574](https://github.com/danibram/rekk/commit/a56d57477042f4a927a48e26907a01a3171b1a1e))


