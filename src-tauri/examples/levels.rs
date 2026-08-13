//! Prints per-channel level statistics for a recording, so mic vs system balance
//! can be measured on real files instead of estimated.
//!
//!     cargo run --example levels -- ~/Music/Rek/rek-*.flac

fn main() {
    for path in std::env::args().skip(1) {
        match stats(&path) {
            Ok(()) => {}
            Err(err) => eprintln!("{path}: {err}"),
        }
    }
}

fn db(v: f64) -> f64 {
    20.0 * v.max(1e-9).log10()
}

fn stats(path: &str) -> Result<(), String> {
    let mut reader = claxon::FlacReader::open(path).map_err(|e| format!("open: {e}"))?;
    let info = reader.streaminfo();
    let channels = info.channels as usize;
    let scale = (1i64 << (info.bits_per_sample - 1)) as f64;

    let mut sum = vec![0.0_f64; channels];
    let mut peak = vec![0.0_f64; channels];
    let mut active = vec![0usize; channels];
    let mut frames = 0usize;

    // Activity is measured in 20 ms windows so short gaps between words do not
    // count as silence.
    let win = (info.sample_rate as usize / 50).max(1);
    let mut win_sum = vec![0.0_f64; channels];
    let mut win_n = 0usize;
    let mut win_count = 0usize;

    let mut ch = 0usize;
    for sample in reader.samples() {
        let v = sample.map_err(|e| format!("decode: {e}"))? as f64 / scale;
        sum[ch] += v * v;
        win_sum[ch] += v * v;
        if v.abs() > peak[ch] {
            peak[ch] = v.abs();
        }
        ch += 1;
        if ch == channels {
            ch = 0;
            frames += 1;
            win_n += 1;
            if win_n == win {
                for c in 0..channels {
                    if (win_sum[c] / win as f64).sqrt() > 0.01 {
                        active[c] += 1;
                    }
                    win_sum[c] = 0.0;
                }
                win_count += 1;
                win_n = 0;
            }
        }
    }

    println!(
        "{path}\n  {channels}ch {} Hz  {:.1}s",
        info.sample_rate,
        frames as f64 / info.sample_rate as f64
    );
    let names = ["MIC(L)", "SYS(R)"];
    let mut rms_db = Vec::new();
    for c in 0..channels {
        let rms = (sum[c] / frames.max(1) as f64).sqrt();
        rms_db.push(db(rms));
        println!(
            "  {:7} peak {:.3} ({:6.1} dBFS)   rms {:.4} ({:6.1} dBFS)   active {:3.0}%",
            names.get(c).copied().unwrap_or("ch"),
            peak[c],
            db(peak[c]),
            rms,
            db(rms),
            100.0 * active[c] as f64 / win_count.max(1) as f64
        );
    }
    if rms_db.len() >= 2 {
        println!("  -> mic is {:+.1} dB relative to system", rms_db[0] - rms_db[1]);
    }
    Ok(())
}
