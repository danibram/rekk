//! FLAC storage (plan 09).
//!
//! Recording still writes a WAV — the audio callback is the one place where a
//! stall becomes a hole in the recording, so nothing is encoded there. Once the
//! WAV is finalized, a dedicated thread encodes it, verifies the result against
//! the source, and only then deletes the WAV. If the app dies mid-conversion the
//! `.wav` is still there and no `.flac` exists; every read path dispatches on the
//! extension, so that recording is merely uncompressed, not lost.

use std::{
    fs::{self, File},
    io::{BufWriter, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use flacenc::{
    bitsink::ByteSink,
    component::{BitRepr, StreamInfo},
    encode_fixed_size_frame,
    error::{SourceError, Verify},
    source::{Context, Fill, FrameBuf, Source},
};
use serde::Serialize;
use tauri::{AppHandle, Emitter};

use crate::paths::RecordingPaths;

/// Byte offset of the STREAMINFO body: 4 bytes of "fLaC" magic plus a 4-byte
/// metadata-block header. The body itself is a fixed 272 bits, which is what
/// makes it safe to write a placeholder first and seek back once the totals and
/// the MD5 of the whole stream are known.
const STREAMINFO_OFFSET: u64 = 8;
const STREAMINFO_LEN: usize = 34;

pub const FLAC_EXT: &str = "flac";
pub const WAV_EXT: &str = "wav";
/// Extension of the in-progress encode. Deliberately not `.flac`, so a crash
/// mid-write can never leave a truncated file that `list_recordings` would pick
/// up as a real recording.
pub const PART_EXT: &str = "flac.part";

pub fn is_audio_extension(ext: &str) -> bool {
    ext.eq_ignore_ascii_case(WAV_EXT) || ext.eq_ignore_ascii_case(FLAC_EXT)
}

pub fn is_flac(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case(FLAC_EXT))
}

// --- events -----------------------------------------------------------------

#[derive(Serialize, Clone)]
pub struct EncodeStarted {
    pub source_path: String,
}

#[derive(Serialize, Clone)]
pub struct EncodeEvent {
    /// Final `.flac` path.
    pub path: String,
    /// The `.wav` it came from, already deleted by the time this is emitted.
    pub source_path: String,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

#[derive(Serialize, Clone)]
pub struct EncodeFailed {
    pub source_path: String,
    pub message: String,
}

// --- streaming WAV source ---------------------------------------------------

/// Feeds `flacenc` one block at a time straight off disk.
///
/// `flacenc::source::MemSource` would need the whole recording as `Vec<i32>`
/// first — 691 MB for an hour of 24 kHz stereo, for a file this plan exists to
/// make *smaller*.
struct WavSource {
    samples: hound::WavIntoSamples<std::io::BufReader<File>, i16>,
    channels: usize,
    sample_rate: usize,
    buf: Vec<i32>,
}

impl Source for WavSource {
    fn channels(&self) -> usize {
        self.channels
    }

    fn bits_per_sample(&self) -> usize {
        16
    }

    fn sample_rate(&self) -> usize {
        self.sample_rate
    }

    fn read_samples<F: Fill>(
        &mut self,
        block_size: usize,
        dest: &mut F,
    ) -> Result<usize, SourceError> {
        let want = block_size * self.channels;
        self.buf.clear();
        while self.buf.len() < want {
            match self.samples.next() {
                Some(Ok(v)) => self.buf.push(i32::from(v)),
                Some(Err(err)) => return Err(SourceError::from_io_error(err)),
                None => break,
            }
        }
        // A truncated final frame (interrupted write) is dropped rather than
        // zero-padded: the verification step compares whole frames.
        let usable = self.buf.len() - (self.buf.len() % self.channels.max(1));
        self.buf.truncate(usable);
        dest.fill_interleaved(&self.buf)?;
        Ok(usable / self.channels.max(1))
    }
}

// --- encoding ---------------------------------------------------------------

/// Encodes a 16-bit PCM WAV to FLAC at `out`, streaming both ways.
pub fn encode_wav_to_flac(wav: &Path, out: &Path) -> Result<(), String> {
    let reader = hound::WavReader::open(wav)
        .map_err(|err| format!("Could not open WAV for encoding: {err}"))?;
    let spec = reader.spec();
    if spec.sample_format != hound::SampleFormat::Int || spec.bits_per_sample != 16 {
        return Err(format!(
            "Only 16-bit PCM WAV can be encoded, got {:?}/{} bit",
            spec.sample_format, spec.bits_per_sample
        ));
    }
    let channels = spec.channels.max(1) as usize;
    if reader.len() < spec.channels.max(1) as u32 {
        return Err("Recording has no audio to encode".to_string());
    }

    let config = flacenc::config::Encoder::default()
        .into_verified()
        .map_err(|err| format!("Invalid FLAC encoder config: {err:?}"))?;
    let block_size = config.block_size;

    let mut source = WavSource {
        samples: reader.into_samples::<i16>(),
        channels,
        sample_rate: spec.sample_rate as usize,
        buf: Vec::with_capacity(block_size * channels),
    };

    let mut stream_info = StreamInfo::new(spec.sample_rate as usize, channels, 16)
        .map_err(|err| format!("Invalid FLAC stream info: {err:?}"))?;
    stream_info
        .set_block_sizes(block_size, block_size)
        .map_err(|err| format!("Invalid FLAC block size: {err:?}"))?;

    let file = File::create(out).map_err(|err| format!("Could not create FLAC file: {err}"))?;
    let mut writer = BufWriter::new(file);
    // "fLaC", then a last-metadata-block header for STREAMINFO (type 0) of 34 bytes.
    writer
        .write_all(&[0x66, 0x4c, 0x61, 0x43, 0x80, 0x00, 0x00, 0x22])
        .map_err(|err| format!("Could not write FLAC header: {err}"))?;
    writer
        .write_all(&[0u8; STREAMINFO_LEN])
        .map_err(|err| format!("Could not write FLAC header: {err}"))?;

    let mut framebuf = FrameBuf::with_size(channels, block_size)
        .map_err(|err| format!("Could not allocate FLAC frame buffer: {err:?}"))?;
    let mut context = Context::new(16, channels);
    let mut sink = ByteSink::new();
    let mut frames = 0usize;

    loop {
        let read = {
            let mut dest = (&mut framebuf, &mut context);
            source
                .read_samples(block_size, &mut dest)
                .map_err(|err| format!("Could not read WAV samples: {err:?}"))?
        };
        if read == 0 {
            break;
        }
        let frame_number = context.current_frame_number().unwrap_or(frames);
        let frame = encode_fixed_size_frame(&config, &framebuf, frame_number, &stream_info)
            .map_err(|err| format!("FLAC encoding failed: {err:?}"))?;
        stream_info.update_frame_info(&frame);
        sink.clear();
        frame
            .write(&mut sink)
            .map_err(|err| format!("FLAC frame serialization failed: {err:?}"))?;
        writer
            .write_all(sink.as_slice())
            .map_err(|err| format!("Could not write FLAC frame: {err}"))?;
        frames += 1;
    }

    if frames == 0 {
        return Err("Recording has no audio to encode".to_string());
    }

    // Restore min == max after `update_frame_info` lowered the minimum to the
    // length of the short final frame. In FLAC, unequal block sizes in
    // STREAMINFO declare a *variable* block-size stream, whose frame headers
    // carry a sample number — but these frames carry a frame number, because
    // they are fixed-blocksize frames. Strict decoders (CoreAudio among them)
    // reject the contradiction outright; lenient ones like claxon do not, which
    // is why encoding verified clean while QuickTime refused to open the file.
    // The reference encoder keeps min == max here for the same reason.
    stream_info
        .set_block_sizes(block_size, block_size)
        .map_err(|err| format!("Invalid FLAC block size: {err:?}"))?;
    stream_info.set_total_samples(context.total_samples());
    stream_info.set_md5_digest(&context.md5_digest());

    let mut file = writer
        .into_inner()
        .map_err(|err| format!("Could not flush FLAC file: {err}"))?;
    let mut header = ByteSink::new();
    stream_info
        .write(&mut header)
        .map_err(|err| format!("FLAC header serialization failed: {err:?}"))?;
    if header.as_slice().len() != STREAMINFO_LEN {
        return Err(format!(
            "Unexpected STREAMINFO size: {}",
            header.as_slice().len()
        ));
    }
    file.seek(SeekFrom::Start(STREAMINFO_OFFSET))
        .map_err(|err| format!("Could not rewind FLAC header: {err}"))?;
    file.write_all(header.as_slice())
        .map_err(|err| format!("Could not write FLAC header: {err}"))?;
    file.sync_all()
        .map_err(|err| format!("Could not flush FLAC file: {err}"))?;
    Ok(())
}

// --- verification -----------------------------------------------------------

pub fn flac_stream_info(path: &Path) -> Result<claxon::metadata::StreamInfo, String> {
    let reader = claxon::FlacReader::open_ext(
        path,
        claxon::FlacReaderOptions {
            metadata_only: true,
            read_vorbis_comment: false,
        },
    )
    .map_err(|err| format!("Could not open FLAC: {err}"))?;
    Ok(reader.streaminfo())
}

/// The gate in front of `fs::remove_file` on the source WAV.
///
/// STREAMINFO agreement (plan §3.3) is checked first because it is cheap, then
/// every sample is compared. A header can agree while the payload is garbage,
/// and this is the only moment where being wrong destroys a recording.
pub fn verify_flac_matches_wav(wav: &Path, flac: &Path) -> Result<(), String> {
    let wav_reader =
        hound::WavReader::open(wav).map_err(|err| format!("Could not reopen WAV: {err}"))?;
    let spec = wav_reader.spec();
    let wav_frames = u64::from(wav_reader.len()) / u64::from(spec.channels.max(1));

    let info = flac_stream_info(flac)?;
    if info.channels != u32::from(spec.channels) {
        return Err(format!(
            "FLAC channel count {} does not match WAV's {}",
            info.channels, spec.channels
        ));
    }
    if info.sample_rate != spec.sample_rate {
        return Err(format!(
            "FLAC sample rate {} does not match WAV's {}",
            info.sample_rate, spec.sample_rate
        ));
    }
    if info.bits_per_sample != u32::from(spec.bits_per_sample) {
        return Err(format!(
            "FLAC bit depth {} does not match WAV's {}",
            info.bits_per_sample, spec.bits_per_sample
        ));
    }
    if info.samples != Some(wav_frames) {
        return Err(format!(
            "FLAC declares {:?} frames, WAV has {wav_frames}",
            info.samples
        ));
    }

    let mut flac_reader =
        claxon::FlacReader::open(flac).map_err(|err| format!("Could not decode FLAC: {err}"))?;
    let mut decoded = flac_reader.samples();
    let mut original = wav_reader.into_samples::<i16>();
    let mut index = 0u64;
    loop {
        let a = original.next();
        let b = decoded.next();
        match (a, b) {
            (None, None) => break,
            (Some(Ok(x)), Some(Ok(y))) => {
                if i32::from(x) != y {
                    return Err(format!(
                        "FLAC sample {index} differs: expected {x}, decoded {y}"
                    ));
                }
                index += 1;
            }
            (Some(Err(err)), _) => return Err(format!("WAV read error during verify: {err}")),
            (_, Some(Err(err))) => return Err(format!("FLAC read error during verify: {err}")),
            _ => return Err(format!("FLAC and WAV lengths diverge at sample {index}")),
        }
    }
    Ok(())
}

// --- conversion -------------------------------------------------------------

pub struct Converted {
    pub flac: PathBuf,
    pub bytes_before: u64,
    pub bytes_after: u64,
}

/// Encode → verify → replace. The WAV is only unlinked once a verified `.flac`
/// sits in its final place.
pub fn convert_wav_to_flac(wav: &Path) -> Result<Converted, String> {
    let paths = RecordingPaths::for_audio(wav);
    let flac = paths.audio_flac();
    let part = paths.sidecar(PART_EXT);
    let _ = fs::remove_file(&part);

    if let Err(err) = encode_wav_to_flac(wav, &part) {
        let _ = fs::remove_file(&part);
        return Err(err);
    }
    if let Err(err) = verify_flac_matches_wav(wav, &part) {
        let _ = fs::remove_file(&part);
        return Err(err);
    }

    let bytes_before = fs::metadata(wav).map(|m| m.len()).unwrap_or(0);
    let bytes_after = fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    fs::rename(&part, &flac).map_err(|err| {
        let _ = fs::remove_file(&part);
        format!("Could not finalize FLAC: {err}")
    })?;
    // A failure here leaves both files, which lists the recording twice but
    // loses nothing — strictly better than removing the WAV any earlier.
    if let Err(err) = fs::remove_file(wav) {
        eprintln!("rekk: encoded {} but could not remove the WAV: {err}", flac.display());
    }

    Ok(Converted {
        flac,
        bytes_before,
        bytes_after,
    })
}

/// Rewrites the sidecar's `audio` field to name the `.flac`. Done at the raw
/// JSON level for the same reason `set_mark_label` is: the schema belongs to
/// other modules, and this one only owns a single field.
fn retag_sidecar_audio(flac: &Path) {
    let paths = RecordingPaths::for_audio(flac);
    let doc_path = paths.sidecar("json");
    let Ok(raw) = fs::read_to_string(&doc_path) else {
        return;
    };
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return;
    };
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    let name = flac
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    obj.insert("audio".to_string(), serde_json::Value::String(name));

    let tmp_path = paths.sidecar("json.tmp");
    let Ok(json) = serde_json::to_string_pretty(&value) else {
        return;
    };
    if fs::write(&tmp_path, json).is_ok() && fs::rename(&tmp_path, &doc_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
}

/// Runs the conversion off the Tauri IPC thread and reports it to the UI.
pub fn spawn_conversion(app: AppHandle, wav: PathBuf) {
    let source_path = wav.to_string_lossy().to_string();
    let _ = app.emit(
        "encode-started",
        EncodeStarted {
            source_path: source_path.clone(),
        },
    );
    std::thread::spawn(move || match convert_wav_to_flac(&wav) {
        Ok(done) => {
            retag_sidecar_audio(&done.flac);
            let _ = app.emit(
                "encode-done",
                EncodeEvent {
                    path: done.flac.to_string_lossy().to_string(),
                    source_path,
                    bytes_before: done.bytes_before,
                    bytes_after: done.bytes_after,
                },
            );
        }
        Err(message) => {
            eprintln!("rekk: FLAC encoding failed for {source_path}: {message}");
            let _ = app.emit(
                "encode-failed",
                EncodeFailed {
                    source_path,
                    message,
                },
            );
        }
    });
}

// --- shared metadata reads --------------------------------------------------

/// Duration of a recording in either container, from the header alone.
pub fn duration_ms(path: &Path) -> u64 {
    if is_flac(path) {
        let Ok(info) = flac_stream_info(path) else {
            return 0;
        };
        let Some(frames) = info.samples else {
            return 0;
        };
        if info.sample_rate == 0 {
            return 0;
        }
        return frames * 1000 / u64::from(info.sample_rate);
    }
    match hound::WavReader::open(path) {
        Ok(reader) => {
            let spec = reader.spec();
            let frames = u64::from(reader.len()) / u64::from(spec.channels.max(1));
            if spec.sample_rate == 0 {
                0
            } else {
                frames * 1000 / u64::from(spec.sample_rate)
            }
        }
        Err(_) => 0,
    }
}

/// Channel count, used to decide whether speaker attribution is possible.
pub fn channel_count(path: &Path) -> Result<u16, String> {
    if is_flac(path) {
        let info = flac_stream_info(path)?;
        return Ok(info.channels as u16);
    }
    let reader =
        hound::WavReader::open(path).map_err(|err| format!("Could not open WAV: {err}"))?;
    Ok(reader.spec().channels)
}

/// Interleaved samples in `[-1, 1]`, plus the container's channel count and
/// sample rate. The one place either container is turned into raw audio.
pub fn read_interleaved_f32(path: &Path) -> Result<(Vec<f32>, usize, u32), String> {
    if is_flac(path) {
        let mut reader =
            claxon::FlacReader::open(path).map_err(|err| format!("Could not open FLAC: {err}"))?;
        let info = reader.streaminfo();
        // Divided by `MAX` — and *divided*, not multiplied by a reciprocal — so
        // this yields floats bit-identical to the `hound` branch below for the
        // same samples. Otherwise a recording would resample slightly
        // differently after conversion than before it.
        let full_scale = ((1i64 << (info.bits_per_sample - 1)) - 1) as f32;
        let mut out: Vec<f32> = Vec::with_capacity(
            info.samples
                .unwrap_or(0)
                .saturating_mul(u64::from(info.channels)) as usize,
        );
        for sample in reader.samples() {
            let v = sample.map_err(|err| format!("FLAC read error: {err}"))?;
            out.push(v as f32 / full_scale);
        }
        return Ok((out, info.channels.max(1) as usize, info.sample_rate));
    }

    let mut reader =
        hound::WavReader::open(path).map_err(|err| format!("Could not open WAV: {err}"))?;
    let spec = reader.spec();
    let raw: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Int => match spec.bits_per_sample {
            16 => reader
                .samples::<i16>()
                .map(|s| s.map(|v| f32::from(v) / f32::from(i16::MAX)))
                .collect::<Result<_, _>>()
                .map_err(|err| format!("WAV read error: {err}"))?,
            24 | 32 => reader
                .samples::<i32>()
                .map(|s| s.map(|v| (f64::from(v) / f64::from(i32::MAX)) as f32))
                .collect::<Result<_, _>>()
                .map_err(|err| format!("WAV read error: {err}"))?,
            other => return Err(format!("Unsupported PCM bit depth: {other}")),
        },
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .collect::<Result<_, _>>()
            .map_err(|err| format!("WAV read error: {err}"))?,
    };
    Ok((raw, spec.channels.max(1) as usize, spec.sample_rate))
}

#[cfg(test)]
mod tests {
    /// STREAMINFO must declare equal min and max block sizes even when the final
    /// frame is short. Unequal sizes mean "variable block size" in FLAC, whose
    /// frames carry a sample number, while these carry a frame number — a
    /// contradiction strict decoders reject. This shipped broken: the files
    /// verified clean against claxon but CoreAudio refused to open them, so
    /// recordings could not be played in QuickTime or the Finder.
    #[test]
    fn a_short_final_frame_still_declares_a_fixed_block_size() {
        let dir = temp_dir("partial-frame");
        let wav = dir.join("in.wav");
        let flac = dir.join("out.flac");

        // Deliberately not a multiple of the encoder block size.
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 24_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav, spec).expect("wav");
        for n in 0..(4096 * 3 + 137) {
            let v = ((n as f32 * 0.05).sin() * 8000.0) as i16;
            writer.write_sample(v).expect("l");
            writer.write_sample(v / 2).expect("r");
        }
        writer.finalize().expect("finalize");

        encode_wav_to_flac(&wav, &flac).expect("encode");

        let info = flac_stream_info(&flac).expect("streaminfo");
        assert_eq!(
            info.min_block_size, info.max_block_size,
            "unequal block sizes declare a variable-blocksize stream"
        );
        // And the audio must still round-trip exactly.
        verify_flac_matches_wav(&wav, &flac).expect("verify");
    }

    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rekk-encode-test-{name}"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// Distinguishable per-channel content, so a channel swap shows up as a
    /// failure rather than as a subtle artefact.
    fn write_stereo_wav(path: &Path, frames: usize, rate: u32) -> Vec<i16> {
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: rate,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(path, spec).expect("create wav");
        let mut expected = Vec::with_capacity(frames * 2);
        for n in 0..frames {
            let left = ((n % 4001) as i32 - 2000) as i16;
            let right = -(((n % 997) as i32) as i16);
            writer.write_sample(left).expect("write");
            writer.write_sample(right).expect("write");
            expected.push(left);
            expected.push(right);
        }
        writer.finalize().expect("finalize");
        expected
    }

    /// §7.2 — round trip must be bit-exact, with channels not crossed.
    #[test]
    fn flac_round_trip_is_bit_exact() {
        let dir = temp_dir("roundtrip");
        let wav = dir.join("rek-test.wav");
        let expected = write_stereo_wav(&wav, 12_345, 24_000);
        let flac = dir.join("rek-test.flac");

        encode_wav_to_flac(&wav, &flac).expect("encode");
        verify_flac_matches_wav(&wav, &flac).expect("verify");

        let mut reader = claxon::FlacReader::open(&flac).expect("open flac");
        let decoded: Vec<i32> = reader.samples().map(|s| s.expect("sample")).collect();
        assert_eq!(decoded.len(), expected.len());
        for (i, (a, b)) in expected.iter().zip(decoded.iter()).enumerate() {
            assert_eq!(i32::from(*a), *b, "sample {i} differs");
        }
        // Channels must not have crossed: even indices are the left ramp.
        assert_eq!(decoded[0], i32::from(expected[0]));
        assert_eq!(decoded[1], i32::from(expected[1]));
    }

    /// §7.3 — the duration the drawer shows must not change with the container.
    #[test]
    fn duration_from_streaminfo_matches_the_wav_header() {
        let dir = temp_dir("duration");
        let wav = dir.join("rek-dur.wav");
        write_stereo_wav(&wav, 24_000, 24_000);
        let flac = dir.join("rek-dur.flac");
        encode_wav_to_flac(&wav, &flac).expect("encode");

        assert_eq!(duration_ms(&wav), 1_000);
        assert_eq!(duration_ms(&flac), duration_ms(&wav));
        assert_eq!(channel_count(&flac).expect("channels"), 2);
    }

    /// §7.6 — a failed encode must leave the source untouched.
    #[test]
    fn a_failed_encode_leaves_the_wav_intact() {
        let dir = temp_dir("failure");
        let wav = dir.join("rek-broken.wav");
        // 32-bit float WAV: valid audio, but outside what the encoder accepts.
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 24_000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create(&wav, spec).expect("create");
        for n in 0..1000 {
            writer.write_sample(n as f32 / 1000.0).expect("write");
            writer.write_sample(0.5_f32).expect("write");
        }
        writer.finalize().expect("finalize");
        let before = fs::read(&wav).expect("read");

        assert!(convert_wav_to_flac(&wav).is_err());
        assert!(wav.exists(), "the WAV was destroyed by a failed encode");
        assert_eq!(fs::read(&wav).expect("read back"), before);
        assert!(!dir.join("rek-broken.flac").exists());
        assert!(!dir.join("rek-broken.flac.part").exists());
    }

    #[test]
    fn conversion_replaces_the_wav_only_on_success() {
        let dir = temp_dir("convert");
        let wav = dir.join("rek-ok.wav");
        write_stereo_wav(&wav, 48_000, 24_000);
        let out = convert_wav_to_flac(&wav).expect("convert");
        assert!(!wav.exists());
        assert!(out.flac.exists());
        assert!(out.bytes_after < out.bytes_before);
    }

    /// An empty recording must not be silently turned into an empty FLAC.
    #[test]
    fn an_empty_wav_is_refused_rather_than_encoded() {
        let dir = temp_dir("empty");
        let wav = dir.join("rek-empty.wav");
        write_stereo_wav(&wav, 0, 24_000);
        assert!(convert_wav_to_flac(&wav).is_err());
        assert!(wav.exists());
    }
}
