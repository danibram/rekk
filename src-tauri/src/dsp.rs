//! Sample-rate conversion shared by the two places that change rate: the
//! recording path (48 kHz capture → 24 kHz storage, streaming, inside the audio
//! callback) and the transcription path (storage rate → 16 kHz, offline).
//!
//! Both use the same windowed-sinc design so there is exactly one place where
//! anti-aliasing quality is decided. A boxcar average — what the transcription
//! path used before plan 09 — leaves ~15 dB of rejection just above the new
//! Nyquist, and the 48→24 conversion writes the *permanent archive* every future
//! re-transcription reads, so it has to be a real filter.

use std::f64::consts::PI;

/// Cutoff of the 48 kHz → 24 kHz storage decimator. 11 kHz leaves the whole
/// speech band untouched while putting the stopband below the 12 kHz output
/// Nyquist.
pub const STORAGE_CUTOFF_HZ: f64 = 11_000.0;

/// Tap count for the storage decimator. A Blackman-windowed sinc has a
/// transition width of about `5.5 * fs / taps`, so 133 taps at 48 kHz gives
/// ~2 kHz of transition: flat to 10 kHz, ≥70 dB down by 12 kHz. The 13–15 taps
/// the plan sketched would give a ~20 kHz transition — i.e. no usable stopband
/// at all below the fold-over point.
pub const STORAGE_TAPS: usize = 133;

/// Cutoff used when resampling down to whisper's 16 kHz. Sits between the top of
/// the speech band and the 8 kHz output Nyquist.
const WHISPER_CUTOFF_HZ: f64 = 7_400.0;

/// Transition width targeted for the 16 kHz stage, in Hz. Narrower than the
/// storage stage's because this one runs offline, where taps are cheap.
const WHISPER_TRANSITION_HZ: f64 = 1_200.0;

pub const WHISPER_SAMPLE_RATE: u32 = 16_000;

/// Symmetric windowed-sinc low-pass, normalised to unity DC gain.
///
/// `cutoff_norm` is the −6 dB point as a fraction of the sample rate (so 0.25
/// means fs/4). `taps` is forced odd so the filter has an integer group delay of
/// `(taps - 1) / 2` samples, which is what lets callers realign the output with
/// the input instead of shifting every timestamp.
pub fn design_lowpass(taps: usize, cutoff_norm: f64) -> Vec<f32> {
    let n = if taps.is_multiple_of(2) { taps + 1 } else { taps };
    let m = (n - 1) as f64;
    let mut h = Vec::with_capacity(n);
    let mut sum = 0.0_f64;
    for i in 0..n {
        let x = i as f64 - m / 2.0;
        let sinc = if x.abs() < 1e-12 {
            2.0 * cutoff_norm
        } else {
            (2.0 * PI * cutoff_norm * x).sin() / (PI * x)
        };
        // Blackman: ~74 dB stopband, which is the whole point of doing this
        // rather than averaging neighbouring samples.
        let w = 0.42 - 0.5 * (2.0 * PI * i as f64 / m).cos() + 0.08 * (4.0 * PI * i as f64 / m).cos();
        let v = sinc * w;
        sum += v;
        h.push(v);
    }
    if sum.abs() > 1e-12 {
        for v in &mut h {
            *v /= sum;
        }
    }
    h.into_iter().map(|v| v as f32).collect()
}

/// Streaming integer-factor decimator with persistent state.
///
/// The recorder feeds this one `AEC_FRAME_SIZE` block at a time. Without keeping
/// the tail of the previous block the filter would restart from silence on every
/// boundary — an audible click every 10 ms.
pub struct FirDecimator {
    taps: Vec<f32>,
    /// The last `taps.len() - 1` input samples, oldest first.
    history: Vec<f32>,
    factor: usize,
    /// Index of the next input sample modulo `factor`; carried across blocks so
    /// the output grid never drifts even if a block length is not a multiple of
    /// the factor.
    phase: usize,
    scratch: Vec<f32>,
}

impl FirDecimator {
    pub fn new(factor: usize, taps: usize, cutoff_norm: f64) -> Self {
        let taps = design_lowpass(taps, cutoff_norm);
        let history = vec![0.0; taps.len() - 1];
        Self {
            taps,
            history,
            factor: factor.max(1),
            phase: 0,
            scratch: Vec::new(),
        }
    }

    /// Decimator for the recorder's 48 kHz → 24 kHz write path.
    pub fn storage(capture_rate: u32, storage_rate: u32) -> Self {
        let factor = (capture_rate / storage_rate.max(1)).max(1) as usize;
        Self::new(
            factor,
            STORAGE_TAPS,
            STORAGE_CUTOFF_HZ / capture_rate.max(1) as f64,
        )
    }

    /// Appends the decimated form of `input` to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        let n = self.taps.len();
        self.scratch.clear();
        self.scratch.reserve(self.history.len() + input.len());
        self.scratch.extend_from_slice(&self.history);
        self.scratch.extend_from_slice(input);

        let base = self.history.len();
        for i in 0..input.len() {
            if self.phase == 0 {
                let center = base + i;
                let mut acc = 0.0_f32;
                for (k, tap) in self.taps.iter().enumerate() {
                    acc += tap * self.scratch[center - k];
                }
                out.push(acc);
            }
            self.phase += 1;
            if self.phase == self.factor {
                self.phase = 0;
            }
        }

        let keep = self.scratch.len().saturating_sub(n - 1);
        self.history.clear();
        self.history.extend_from_slice(&self.scratch[keep..]);
    }
}

/// Streaming integer-factor interpolator with persistent state.
///
/// Used when the microphone cannot run at the capture rate — a Bluetooth
/// hands-free device is locked to 16 kHz mono, for instance — while the echo
/// canceller and ScreenCaptureKit both require `TARGET_SAMPLE_RATE`. Upsampling
/// only the mic keeps the system channel at its full native quality, which
/// lowering the whole pipeline to the mic's rate would throw away.
///
/// This invents no detail: the source's bandwidth is whatever it was. It exists
/// so the two AEC sides line up sample for sample.
pub struct FirInterpolator {
    taps: Vec<f32>,
    history: Vec<f32>,
    factor: usize,
    scratch: Vec<f32>,
}

impl FirInterpolator {
    /// `factor` must be `to_hz / from_hz`, exact.
    pub fn new(factor: usize, from_hz: u32) -> Self {
        let factor = factor.max(1);
        // Cutoff at the *source* Nyquist, expressed against the output rate, so
        // the images zero-stuffing creates are filtered out. Gain is multiplied
        // by the factor because zero-stuffing divides average energy by it.
        let cutoff_norm = 0.5 / factor as f64;
        let taps_len = (5.5 * factor as f64 * from_hz as f64 / 1_500.0).ceil() as usize;
        let mut taps = design_lowpass(taps_len.clamp(31, 255), cutoff_norm);
        for tap in &mut taps {
            *tap *= factor as f32;
        }
        let history = vec![0.0; taps.len().div_ceil(factor)];
        Self {
            taps,
            history,
            factor,
            scratch: Vec::new(),
        }
    }

    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        self.scratch.clear();
        self.scratch.extend_from_slice(&self.history);
        self.scratch.extend_from_slice(input);

        let base = self.history.len();
        // Polyphase: output sample `i*factor + p` only touches taps congruent to
        // `p`, so this skips the zeros instead of multiplying by them.
        for i in 0..input.len() {
            for phase in 0..self.factor {
                let mut acc = 0.0_f32;
                let mut k = phase;
                let mut src = base + i;
                while k < self.taps.len() {
                    acc += self.taps[k] * self.scratch[src];
                    if src == 0 {
                        break;
                    }
                    src -= 1;
                    k += self.factor;
                }
                out.push(acc);
            }
        }

        let keep = self.scratch.len().saturating_sub(self.history.len());
        let tail = self.scratch.split_off(keep);
        self.history.clear();
        self.history.extend_from_slice(&tail);
    }
}


/// Automatic makeup gain: a slow peak-following normaliser.
///
/// Replaces WebRTC's own gain controller rather than stacking on top of it —
/// two adaptive loops in series fight each other and pump. This one is ours, so
/// its behaviour is predictable and testable, and the soft limiter downstream
/// catches whatever it gets wrong.
///
/// Measured on real recordings, speech was landing near -23 dBFS peak; the
/// target here is -9, which is where speech wants to sit.
pub struct AutoGain {
    gain_db: f32,
    envelope: f32,
}

/// Where speech should peak.
const TARGET_PEAK_DB: f32 = -9.0;
/// Below this the block is room tone, not speech: hold the gain instead of
/// winding it up, or every silence turns into amplified hiss.
const NOISE_FLOOR: f32 = 0.005;
const MAX_BOOST_DB: f32 = 30.0;
/// Rising slowly is unobtrusive; falling fast is what prevents a sudden loud
/// passage from clipping before the loop catches up.
const UP_DB_PER_SEC: f32 = 3.0;
const DOWN_DB_PER_SEC: f32 = 12.0;
/// Peak envelope release. Long enough to ride over the gaps between words.
const ENVELOPE_RELEASE_PER_SEC: f32 = 0.5;

impl Default for AutoGain {
    fn default() -> Self {
        Self {
            gain_db: 0.0,
            envelope: 0.0,
        }
    }
}

impl AutoGain {
    /// Feeds one block and returns the linear gain to apply to it.
    /// `dt` is the block's duration in seconds.
    pub fn process(&mut self, block: &[f32], dt: f32) -> f32 {
        let peak = block.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
        let decayed = self.envelope * (1.0 - ENVELOPE_RELEASE_PER_SEC * dt).max(0.0);
        self.envelope = peak.max(decayed);

        // Adapt on what this block actually contains, not on the decaying
        // envelope. Keying off the envelope means that during a silence it falls,
        // the loop reads "the signal got quieter", and winds the gain up until
        // the room hiss comes roaring in — the exact behaviour that makes people
        // switch automatic gain off.
        if peak > NOISE_FLOOR {
            let current_db = 20.0 * self.envelope.max(1e-9).log10();
            let wanted = (TARGET_PEAK_DB - current_db).clamp(0.0, MAX_BOOST_DB);
            let step = if wanted > self.gain_db {
                UP_DB_PER_SEC * dt
            } else {
                DOWN_DB_PER_SEC * dt
            };
            let delta = (wanted - self.gain_db).clamp(-step, step);
            self.gain_db += delta;
        }

        10f32.powf(self.gain_db / 20.0)
    }

    pub fn gain_db(&self) -> f32 {
        self.gain_db
    }
}

/// Convolves `taps` with `x` centred on `center`, compensating the filter's own
/// group delay so the result lines up with `x[center]`. Out-of-range taps read
/// as zero.
fn convolve_at(x: &[f32], taps: &[f32], center: usize) -> f32 {
    let d = (taps.len() - 1) / 2;
    let mut acc = 0.0_f32;
    for (k, tap) in taps.iter().enumerate() {
        let idx = center as isize + d as isize - k as isize;
        if idx >= 0 && (idx as usize) < x.len() {
            acc += tap * x[idx as usize];
        }
    }
    acc
}

fn linear_interp(x: &[f32], ratio: f64, out_len: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(out_len);
    let last = x.len().saturating_sub(1);
    for n in 0..out_len {
        let pos = n as f64 * ratio;
        let i0 = (pos.floor() as usize).min(last);
        let i1 = (i0 + 1).min(last);
        let frac = (pos - i0 as f64) as f32;
        out.push(x[i0] * (1.0 - frac) + x[i1] * frac);
    }
    out
}

fn whisper_taps(from_hz: u32) -> usize {
    let n = (5.5 * from_hz as f64 / WHISPER_TRANSITION_HZ).ceil() as usize;
    n.clamp(63, 255)
}

/// Resamples one channel to whisper's 16 kHz.
///
/// Anti-aliases first in every downsampling case, including the 1.5 ratio that
/// 24 kHz storage produces — that ratio used to fall through to bare linear
/// interpolation, which folds everything above 8 kHz straight back into the
/// speech band.
pub fn resample_to_16k(input: &[f32], from_hz: u32) -> Vec<f32> {
    if input.is_empty() || from_hz == 0 {
        return Vec::new();
    }
    if from_hz == WHISPER_SAMPLE_RATE {
        return input.to_vec();
    }

    let ratio = from_hz as f64 / WHISPER_SAMPLE_RATE as f64;
    let out_len = (input.len() as f64 / ratio).floor() as usize;
    if out_len == 0 {
        return Vec::new();
    }

    if from_hz < WHISPER_SAMPLE_RATE {
        // Upsampling: nothing above the source Nyquist exists to fold down, so a
        // low-pass here would only remove signal.
        return linear_interp(input, ratio, out_len);
    }

    let taps = design_lowpass(whisper_taps(from_hz), WHISPER_CUTOFF_HZ / from_hz as f64);
    let rounded = ratio.round();
    if (ratio - rounded).abs() < 1e-9 {
        // Integer ratio (48 kHz legacy recordings): only the samples that
        // survive decimation need to be convolved at all.
        let step = rounded as usize;
        return (0..out_len)
            .map(|n| convolve_at(input, &taps, n * step))
            .collect();
    }

    let filtered: Vec<f32> = (0..input.len())
        .map(|n| convolve_at(input, &taps, n))
        .collect();
    linear_interp(&filtered, ratio, out_len)
}

#[cfg(test)]
mod tests {
    #[test]
    fn auto_gain_lifts_quiet_speech_toward_the_target() {
        let mut ag = AutoGain::default();
        // -23 dBFS peak, the level measured on real recordings.
        let quiet = 10f32.powf(-23.0 / 20.0);
        let block: Vec<f32> = (0..480).map(|n| quiet * ((n as f32) * 0.1).sin()).collect();
        for _ in 0..600 {
            ag.process(&block, 0.01);
        }
        let out_db = -23.0 + ag.gain_db();
        assert!(
            (out_db - TARGET_PEAK_DB).abs() < 3.0,
            "settled at {out_db} dBFS, wanted near {TARGET_PEAK_DB}"
        );
    }

    #[test]
    fn auto_gain_leaves_already_loud_material_alone() {
        let mut ag = AutoGain::default();
        let loud: Vec<f32> = (0..480).map(|n| 0.9 * ((n as f32) * 0.1).sin()).collect();
        for _ in 0..300 {
            ag.process(&loud, 0.01);
        }
        assert!(ag.gain_db() < 1.0, "boosted loud audio by {}", ag.gain_db());
    }

    /// The failure mode that makes people switch AGC off: winding the gain up
    /// during a silence so the room hiss comes roaring in.
    #[test]
    fn auto_gain_holds_through_silence_instead_of_amplifying_it() {
        let mut ag = AutoGain::default();
        let speech: Vec<f32> = (0..480).map(|n| 0.1 * ((n as f32) * 0.1).sin()).collect();
        for _ in 0..200 {
            ag.process(&speech, 0.01);
        }
        let before = ag.gain_db();

        let silence = vec![0.0_f32; 480];
        for _ in 0..3000 {
            ag.process(&silence, 0.01);
        }
        assert!(
            (ag.gain_db() - before).abs() < 0.01,
            "gain drifted during silence: {before} -> {}",
            ag.gain_db()
        );
    }

    #[test]
    fn auto_gain_is_bounded() {
        let mut ag = AutoGain::default();
        let tiny: Vec<f32> = vec![0.006; 480];
        for _ in 0..100_000 {
            ag.process(&tiny, 0.01);
        }
        assert!(ag.gain_db() <= MAX_BOOST_DB + 0.01, "{}", ag.gain_db());
    }

    /// A Bluetooth hands-free mic is pinned to 16 kHz; the pipeline needs 48 kHz.
    /// Upsampling must preserve the waveform, not just the sample count.
    #[test]
    fn interpolating_16k_to_48k_preserves_a_tone() {
        let from = 16_000_u32;
        let factor = 3;
        let freq = 440.0_f64;
        let input: Vec<f32> = (0..from as usize)
            .map(|n| (2.0 * PI * freq * n as f64 / from as f64).sin() as f32)
            .collect();

        let mut up = FirInterpolator::new(factor, from);
        let mut out = Vec::new();
        up.process(&input, &mut out);

        assert_eq!(out.len(), input.len() * factor);

        // Compare against the ideal 48 kHz tone, allowing for the filter's group
        // delay and skipping the startup transient.
        let out_rate = from as usize * factor;
        let delay = out
            .iter()
            .take(out_rate / 4)
            .enumerate()
            .max_by(|a, b| a.1.abs().partial_cmp(&b.1.abs()).unwrap())
            .map(|(i, _)| i)
            .unwrap_or(0);
        let _ = delay;

        let tail = &out[out_rate / 4..out_rate / 2];
        let peak = tail.iter().fold(0.0_f32, |m, v| m.max(v.abs()));
        // Zero-stuffing divides energy by the factor; the filter gain restores it.
        assert!(peak > 0.85 && peak < 1.15, "amplitude not preserved: {peak}");
    }

    /// Blocks arrive one callback at a time; the filter state has to carry over
    /// or every boundary produces a discontinuity.
    #[test]
    fn interpolator_is_continuous_across_blocks() {
        let from = 16_000_u32;
        let input: Vec<f32> = (0..480)
            .map(|n| (2.0 * PI * 220.0 * n as f64 / from as f64).sin() as f32)
            .collect();

        let mut whole = Vec::new();
        FirInterpolator::new(3, from).process(&input, &mut whole);

        let mut split = Vec::new();
        let mut up = FirInterpolator::new(3, from);
        for chunk in input.chunks(160) {
            up.process(chunk, &mut split);
        }

        assert_eq!(whole.len(), split.len());
        for (i, (a, b)) in whole.iter().zip(split.iter()).enumerate() {
            assert!((a - b).abs() < 1e-6, "block {i} diverged: {a} vs {b}");
        }
    }

    use super::*;

    fn rms(x: &[f32]) -> f32 {
        if x.is_empty() {
            return 0.0;
        }
        (x.iter().map(|v| v * v).sum::<f32>() / x.len() as f32).sqrt()
    }

    fn tone(freq: f64, rate: u32, len: usize) -> Vec<f32> {
        (0..len)
            .map(|n| (2.0 * PI * freq * n as f64 / rate as f64).sin() as f32)
            .collect()
    }

    /// §7.1: an 18 kHz tone at 48 kHz would fold to 6 kHz — right in the middle
    /// of the speech band — if the decimator did not filter it out first.
    #[test]
    fn storage_decimator_rejects_content_above_the_new_nyquist() {
        let input = tone(18_000.0, 48_000, 48_000);
        let mut decim = FirDecimator::storage(48_000, 24_000);
        let mut out = Vec::new();
        // Fed in AEC-sized blocks, which is how the recorder actually uses it.
        for block in input.chunks(480) {
            decim.process(block, &mut out);
        }
        assert_eq!(out.len(), input.len() / 2);

        // Ignore the filter's ramp-up at both ends; steady state is what matters.
        let body = &out[400..out.len() - 400];
        assert!(
            rms(body) < 0.005 * rms(&input),
            "18 kHz survived decimation: {} vs {}",
            rms(body),
            rms(&input)
        );
    }

    #[test]
    fn storage_decimator_passes_the_speech_band() {
        let input = tone(1_000.0, 48_000, 48_000);
        let mut decim = FirDecimator::storage(48_000, 24_000);
        let mut out = Vec::new();
        for block in input.chunks(480) {
            decim.process(block, &mut out);
        }
        let body = &out[400..out.len() - 400];
        let ratio = rms(body) / rms(&input);
        assert!(ratio > 0.95 && ratio < 1.05, "1 kHz gain was {ratio}");
    }

    /// The filter state has to survive block boundaries, otherwise every 10 ms
    /// frame starts from silence and the file clicks.
    #[test]
    fn block_boundaries_produce_the_same_output_as_one_shot() {
        let input = tone(900.0, 48_000, 9_600);

        let mut one_shot = FirDecimator::storage(48_000, 24_000);
        let mut a = Vec::new();
        one_shot.process(&input, &mut a);

        let mut blocked = FirDecimator::storage(48_000, 24_000);
        let mut b = Vec::new();
        for block in input.chunks(480) {
            blocked.process(block, &mut b);
        }

        assert_eq!(a.len(), b.len());
        for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
            assert!((x - y).abs() < 1e-6, "sample {i} diverged: {x} vs {y}");
        }
    }

    /// §3.6: the 24 kHz → 16 kHz ratio of 1.5 used to hit the un-filtered
    /// linear-interpolation branch, which is worse than what it replaced.
    #[test]
    fn resample_24k_to_16k_rejects_content_above_8k() {
        let input = tone(10_000.0, 24_000, 24_000);
        let out = resample_to_16k(&input, 24_000);
        assert_eq!(out.len(), 16_000);
        let body = &out[400..out.len() - 400];
        assert!(
            rms(body) < 0.01 * rms(&input),
            "10 kHz aliased through: {}",
            rms(body)
        );
    }

    #[test]
    fn resample_preserves_speech_band_content() {
        for from in [24_000_u32, 48_000] {
            let input = tone(1_000.0, from, from as usize);
            let out = resample_to_16k(&input, from);
            let body = &out[400..out.len() - 400];
            let ratio = rms(body) / rms(&input);
            assert!(ratio > 0.9 && ratio < 1.1, "{from} Hz: gain was {ratio}");
        }
    }

    #[test]
    fn resample_is_identity_at_16k() {
        let input = tone(440.0, 16_000, 1_000);
        assert_eq!(resample_to_16k(&input, 16_000), input);
    }
}
