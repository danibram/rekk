//! Decodes an externally-produced audio/video file into the same mono,
//! `STORAGE_SAMPLE_RATE`, 16-bit PCM WAV the recorder itself writes (plan 08);
//! `lib.rs` then runs it through the same FLAC conversion (plan 09). Uses
//! AVFoundation's `AVAssetReader` so the app gets QuickTime's own decoder for
//! every format it needs, including video containers (`.mp4`/`.mov`) that a
//! pure-Rust decoder (symphonia) cannot open — see
//! `docs/plans/08-import-external-audio.md` §3.1 for the alternatives this
//! ruled out and why.
//!
//! The result is deliberately always mono: `whisper::transcribe`'s speaker
//! attribution decides whether to split into two passes purely from the WAV's
//! own channel count (`whisper.rs::audio_channels`), never from anything in the
//! sidecar. Writing one channel here — regardless of how many channels the
//! source had — means an imported file can never be misread as a two-speaker
//! recording of this app's own mic/system pairing.

use std::{
    fs,
    path::Path,
    ptr::NonNull,
    time::Instant,
};

use objc2::rc::Retained;
use objc2_av_foundation::{
    AVAssetReader, AVAssetReaderStatus, AVAssetReaderTrackOutput, AVMediaTypeAudio, AVURLAsset,
};
use objc2_core_audio_types::{kAudioFormatLinearPCM, AudioBuffer, AudioBufferList};
use objc2_core_foundation::CFRetained;
// `CMTimeGetSeconds` is marked deprecated in favor of `CMTime::seconds`, but
// that method does not actually exist in objc2-core-media 0.3.2 (checked its
// source) — the deprecation notice points at a future API. Kept with
// `#[allow(deprecated)]` at each call site rather than silently swapping in
// something that would not compile.
#[allow(deprecated)]
use objc2_core_media::{CMBlockBuffer, CMSampleBuffer, CMTimeGetSeconds};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use serde::Serialize;
use tauri::{AppHandle, Emitter};

// AVAudioSettings.h string constants (`AVFormatIDKey`, `AVSampleRateKey`, …).
//
// `objc2-av-foundation`'s header-translator does not emit these — verified:
// the crate's generated `AVAudioSettings.rs` is an empty stub, and every
// reference to these names elsewhere in that crate is inside a doc comment,
// never a real symbol. They are, however, genuine exported symbols of the
// AVFAudio framework, which AVFoundation.framework re-exports (see its
// `reexported-libraries` entry in `AVFoundation.tbd`), so they resolve at
// link time through the `-framework AVFoundation` that `objc2-av-foundation`
// already links — no need to link AVFAudio ourselves. Confirmed with a
// standalone link-and-run test before writing this module; not guesswork.
// (Rustdoc cannot attach a doc comment to an `extern` block, hence `//`.)
#[link(name = "AVFoundation", kind = "framework")]
extern "C" {
    static AVFormatIDKey: &'static NSString;
    static AVSampleRateKey: &'static NSString;
    static AVNumberOfChannelsKey: &'static NSString;
    static AVLinearPCMBitDepthKey: &'static NSString;
    static AVLinearPCMIsFloatKey: &'static NSString;
    static AVLinearPCMIsBigEndianKey: &'static NSString;
    static AVLinearPCMIsNonInterleaved: &'static NSString;
}

/// Matches the recorder's own `hound::WavSpec` (`lib.rs`'s
/// `STORAGE_SAMPLE_RATE` / `start_recording`) on purpose: an import ends up in
/// the same container at the same rate as a recording, so nothing downstream
/// has to care where a file came from. AVFoundation does the resampling here,
/// which is why this file needs no filter of its own.
pub const IMPORT_SAMPLE_RATE: u32 = crate::STORAGE_SAMPLE_RATE;
const IMPORT_BIT_DEPTH: u32 = 16;

/// Extensions this module will attempt to decode. Shared by the dialog's file
/// filter and the drag&drop handler on the frontend, so both agree on what
/// "supported" means before ever calling into Rust.
pub const SUPPORTED_EXTENSIONS: &[&str] = &["m4a", "mp3", "wav", "aac", "mp4", "mov"];

/// Case-insensitive; a bare filename with no extension is unsupported rather
/// than panicking on `unwrap`.
pub fn is_supported_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| SUPPORTED_EXTENSIONS.contains(&e.to_lowercase().as_str()))
        .unwrap_or(false)
}

/// What the sidecar (00-CONTEXT's shared `.json` contract, extended per §3.4
/// of the plan) needs to know about the original file. Transient — `lib.rs`
/// turns this into the sidecar's `import` field; this module has no knowledge
/// of that schema, matching the same separation `whisper.rs` keeps from
/// `lib.rs`'s `MinimalSidecar`.
pub struct ImportMeta {
    pub original_name: String,
    pub original_path: String,
    pub original_format: String,
    pub duration_ms: u64,
}

#[derive(Serialize, Clone)]
pub struct ImportStarted {
    pub source_path: String,
    pub original_name: String,
}

#[derive(Serialize, Clone)]
pub struct ImportProgress {
    pub source_path: String,
    pub percent: i32,
}

/// The two checks from the plan's validation table (§3.7) that need no
/// AVFoundation call at all — split out so they are testable without an
/// `AppHandle` and so `decode_to_wav` never reaches the `unsafe` FFI section
/// for a file that was never going to be readable in the first place.
fn validate_source(source: &Path) -> Result<(), String> {
    let meta = fs::metadata(source).map_err(|err| format!("Could not read file: {err}"))?;
    if meta.len() == 0 {
        return Err("El fichero está vacío.".to_string());
    }
    if !is_supported_extension(source) {
        let ext = source.extension().and_then(|e| e.to_str()).unwrap_or("");
        return Err(format!("Formato no soportado: .{ext}"));
    }
    Ok(())
}

/// Decodes `source` (any format AVFoundation can open) to `dest`: mono,
/// `IMPORT_SAMPLE_RATE`, 16-bit PCM WAV. `dest`'s parent directory must already exist.
pub fn decode_to_wav(app: &AppHandle, source: &Path, dest: &Path) -> Result<ImportMeta, String> {
    validate_source(source)?;

    let original_name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| source.to_string_lossy().to_string());
    let original_format = source
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();
    let original_path = source.to_string_lossy().to_string();

    let _ = app.emit(
        "import-started",
        ImportStarted {
            source_path: original_path.clone(),
            original_name: original_name.clone(),
        },
    );

    // SAFETY: see `decode_to_wav_unsafe`'s own doc comment for what is unsafe
    // here and why each piece is sound given the settings requested below.
    let duration_ms = unsafe { decode_to_wav_unsafe(app, source, dest, &original_path)? };

    Ok(ImportMeta {
        original_name,
        original_path,
        original_format,
        duration_ms,
    })
}

/// # Safety
///
/// Everything here is Objective-C/CoreMedia FFI: building `NSURL`/`AVAsset`
/// from a filesystem path, driving `AVAssetReader`'s synchronous read loop,
/// and — the one genuinely delicate part — reading raw PCM bytes back out of
/// each `CMSampleBuffer`'s `AudioBufferList` in `extract_mono_i16`. That
/// function's own doc comment explains why it is sound given that this
/// function always requests mono output.
unsafe fn decode_to_wav_unsafe(
    app: &AppHandle,
    source: &Path,
    dest: &Path,
    source_path_str: &str,
) -> Result<u64, String> {
    let ns_path = NSString::from_str(&source.to_string_lossy());
    let url = NSURL::fileURLWithPath(&ns_path);
    let asset = AVURLAsset::URLAssetWithURL_options(&url, None);

    // Constructing the reader is what actually validates the container. A
    // bare bool like `AVAsset.isReadable` cannot say *why* a file is
    // unreadable, but this path surfaces AVFoundation's own `NSError` —
    // confirmed against a truncated/garbage file during implementation: it
    // fails right here with a real `localizedDescription`, before any track
    // is even inspected.
    let reader = AVAssetReader::assetReaderWithAsset_error(&asset).map_err(|err| {
        format!(
            "No se pudo leer el fichero: formato no soportado o corrupto ({}).",
            err.localizedDescription()
        )
    })?;

    let media_type = AVMediaTypeAudio.ok_or("AVMediaTypeAudio is unavailable")?;
    // Deprecated since macOS 13 in favor of `loadTracksWithMediaType:completionHandler:`,
    // but still functions on every macOS version this app targets (11+, per
    // tauri.conf.json's minimumSystemVersion). The whole module is already
    // synchronous top-to-bottom (`decode_to_wav` runs inside
    // `spawn_blocking`), so adopting the async loader would mean bridging a
    // completion handler back into this blocking call, not a simpler rename —
    // left as a documented future migration if Apple ever removes the sync
    // API outright (plan 08 §8).
    #[allow(deprecated)]
    let tracks = asset.tracksWithMediaType(media_type);
    let track = tracks
        .firstObject()
        .ok_or_else(|| "Este fichero no contiene audio.".to_string())?;

    #[allow(deprecated)]
    let duration_secs = CMTimeGetSeconds(asset.duration()).max(0.0);

    let settings = build_output_settings();
    let output = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
        &track,
        Some(&settings),
    );

    if !reader.canAddOutput(&output) {
        return Err("No se pudo configurar la pista de audio para lectura.".to_string());
    }
    reader.addOutput(&output);

    if !reader.startReading() {
        let detail = reader
            .error()
            .map(|e| e.localizedDescription().to_string())
            .unwrap_or_default();
        return Err(format!("No se pudo iniciar la lectura del audio: {detail}"));
    }

    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: IMPORT_SAMPLE_RATE,
        bits_per_sample: IMPORT_BIT_DEPTH as u16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(dest, spec)
        .map_err(|err| format!("Could not create WAV file: {err}"))?;

    let mut last_emit = Instant::now();
    let mut frames_written: u64 = 0;

    loop {
        let Some(sbuf) = output.copyNextSampleBuffer() else {
            break;
        };
        if sbuf.num_samples() == 0 {
            // "Marker-only" buffers (Apple's own term in the
            // `copyNextSampleBuffer` docs) carry no PCM, only timing info.
            // Legal to see these; nothing to write.
            continue;
        }

        let samples = extract_mono_i16(&sbuf)?;
        for sample in &samples {
            writer
                .write_sample(*sample)
                .map_err(|err| format!("Could not write WAV samples: {err}"))?;
        }
        frames_written += samples.len() as u64;

        if last_emit.elapsed().as_millis() >= 80 {
            #[allow(deprecated)]
            let pts = CMTimeGetSeconds(sbuf.presentation_time_stamp()).max(0.0);
            let percent = if duration_secs > 0.0 {
                ((pts / duration_secs) * 100.0).clamp(0.0, 100.0) as i32
            } else {
                0
            };
            let _ = app.emit(
                "import-progress",
                ImportProgress {
                    source_path: source_path_str.to_string(),
                    percent,
                },
            );
            last_emit = Instant::now();
        }
    }

    writer
        .finalize()
        .map_err(|err| format!("Could not finalize WAV file: {err}"))?;

    if reader.status() == AVAssetReaderStatus::Failed {
        let detail = reader
            .error()
            .map(|e| e.localizedDescription().to_string())
            .unwrap_or_default();
        // The partial WAV written so far is not a usable recording; drop it
        // rather than leave a truncated file for `list_recordings` to surface.
        let _ = fs::remove_file(dest);
        return Err(format!("Error al decodificar el audio: {detail}"));
    }

    let duration_ms = (frames_written as f64 / IMPORT_SAMPLE_RATE as f64 * 1000.0).round() as u64;
    Ok(duration_ms)
}

/// Requests mono, 16-bit, signed-integer, little-endian, interleaved PCM at
/// `IMPORT_SAMPLE_RATE` — i.e. the exact `hound::WavSpec` the recorder itself
/// writes. Asking `AVAssetReaderTrackOutput` for this shape means Apple's own
/// `AudioConverter` does the channel downmix and the sample-rate conversion
/// (with real anti-aliasing) *during* decode; this module never implements
/// either itself.
fn build_output_settings() -> Retained<NSDictionary<NSString, objc2::runtime::AnyObject>> {
    unsafe {
        let keys: Vec<&NSString> = vec![
            AVFormatIDKey,
            AVSampleRateKey,
            AVNumberOfChannelsKey,
            AVLinearPCMBitDepthKey,
            AVLinearPCMIsFloatKey,
            AVLinearPCMIsBigEndianKey,
            AVLinearPCMIsNonInterleaved,
        ];
        let format_id = NSNumber::new_u32(kAudioFormatLinearPCM);
        let sample_rate = NSNumber::new_f64(IMPORT_SAMPLE_RATE as f64);
        let channels = NSNumber::new_u32(1);
        let bit_depth = NSNumber::new_u32(IMPORT_BIT_DEPTH);
        let is_float = NSNumber::new_bool(false);
        let is_big_endian = NSNumber::new_bool(false);
        let is_non_interleaved = NSNumber::new_bool(false);

        let values: Vec<&objc2::runtime::AnyObject> = vec![
            format_id.as_ref(),
            sample_rate.as_ref(),
            channels.as_ref(),
            bit_depth.as_ref(),
            is_float.as_ref(),
            is_big_endian.as_ref(),
            is_non_interleaved.as_ref(),
        ];
        NSDictionary::from_slices(&keys, &values)
    }
}

/// Pulls mono 16-bit PCM out of one `CMSampleBuffer`.
///
/// ## Why this is sound despite the raw-pointer work
///
/// `AudioBufferList` (from `objc2-core-audio-types`) mirrors the C header's
/// flexible-array idiom with a *fixed* one-element `mBuffers` array — reading
/// past index 0 is only meaningful when the list genuinely has more than one
/// buffer, which is exactly the case this function refuses to assume: it
/// requests `AVNumberOfChannelsKey: 1` in `build_output_settings`, and
/// AVFoundation's documented behavior for linear PCM is one buffer per
/// non-interleaved channel — one channel therefore always means exactly one
/// buffer, with nothing to interleave. `mNumberBuffers` is checked below and
/// this function errors out instead of indexing further if that ever stops
/// holding (e.g. a future change requests stereo output). This was verified,
/// not just reasoned about, against AIFF, AAC/M4A, MP3, and MP4-with-video
/// fixtures during implementation.
///
/// `mData` is only valid while the `CMBlockBuffer` that owns it is alive.
/// `CMSampleBufferGetAudioBufferListWithRetainedBlockBuffer` hands back that
/// block buffer at +1 retain count ("the client is responsible for calling
/// CFRelease… when finished with it" per Apple's docs); wrapping the raw
/// pointer in `CFRetained::from_raw` takes ownership of that +1 so it is
/// released deterministically when `_owned_block` drops at the end of this
/// function — after the samples have already been copied into an owned `Vec`,
/// so nothing borrows from it past that point.
unsafe fn extract_mono_i16(sbuf: &CMSampleBuffer) -> Result<Vec<i16>, String> {
    let mut buffer_list = AudioBufferList {
        mNumberBuffers: 0,
        mBuffers: [AudioBuffer {
            mNumberChannels: 0,
            mDataByteSize: 0,
            mData: std::ptr::null_mut(),
        }; 1],
    };
    let mut block_buffer_out: *mut CMBlockBuffer = std::ptr::null_mut();
    let status = sbuf.audio_buffer_list_with_retained_block_buffer(
        std::ptr::null_mut(),
        &mut buffer_list,
        std::mem::size_of::<AudioBufferList>(),
        None,
        None,
        0,
        &mut block_buffer_out,
    );
    if status != 0 {
        return Err(format!(
            "Error al decodificar el audio: no se pudieron extraer las muestras (status {status})."
        ));
    }
    let _owned_block: Option<CFRetained<CMBlockBuffer>> =
        NonNull::new(block_buffer_out).map(|p| CFRetained::from_raw(p));

    if buffer_list.mNumberBuffers != 1 {
        // Unreachable given the mono request above (see this function's doc
        // comment) — fail loudly rather than read past the fixed-size array
        // if some future change to `build_output_settings` ever breaks that.
        return Err(format!(
            "Diseño de audio inesperado ({} buffers, se esperaba 1).",
            buffer_list.mNumberBuffers
        ));
    }

    let ab = &buffer_list.mBuffers[0];
    if ab.mData.is_null() || ab.mDataByteSize == 0 {
        return Ok(Vec::new());
    }
    let sample_count = (ab.mDataByteSize / 2) as usize;
    let slice: &[i16] = std::slice::from_raw_parts(ab.mData as *const i16, sample_count);
    Ok(slice.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn supported_extensions_are_case_insensitive() {
        assert!(is_supported_extension(&PathBuf::from("voice.M4A")));
        assert!(is_supported_extension(&PathBuf::from("clip.Mp4")));
        assert!(is_supported_extension(&PathBuf::from("note.wav")));
    }

    #[test]
    fn unsupported_or_missing_extension_is_rejected() {
        assert!(!is_supported_extension(&PathBuf::from("readme.txt")));
        assert!(!is_supported_extension(&PathBuf::from("no_extension_at_all")));
        assert!(!is_supported_extension(&PathBuf::from("archive.zip")));
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-import-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn a_zero_byte_file_is_rejected_before_touching_avfoundation() {
        let dir = temp_dir("empty");
        let source = dir.join("empty.mp3");
        fs::write(&source, []).expect("write empty file");

        let err = validate_source(&source).expect_err("must reject empty file");
        assert_eq!(err, "El fichero está vacío.");
    }

    #[test]
    fn an_unsupported_extension_is_rejected_before_touching_avfoundation() {
        let dir = temp_dir("unsupported");
        let source = dir.join("notes.txt");
        fs::write(&source, b"not audio").expect("write file");

        let err = validate_source(&source).expect_err("must reject unsupported extension");
        assert!(err.contains("txt"), "error should mention the extension: {err}");
    }

    #[test]
    fn a_supported_but_nonexistent_file_fails_on_the_metadata_read() {
        let dir = temp_dir("missing");
        let source = dir.join("ghost.mp3");

        assert!(validate_source(&source).is_err());
    }

    #[test]
    fn a_valid_nonempty_supported_file_passes_validation() {
        let dir = temp_dir("ok");
        let source = dir.join("clip.wav");
        fs::write(&source, [0u8; 128]).expect("write file");

        assert!(validate_source(&source).is_ok());
    }
}
