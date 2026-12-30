use std::{
    ffi::c_void,
    sync::mpsc,
    thread::{self, JoinHandle},
    time::Duration,
};

extern "C" {
    fn rekk_has_audio_taps() -> bool;
    fn rekk_tap_start(tap: *mut *mut c_void, rate: *mut f64) -> i32;
    fn rekk_tap_read(tap: *mut c_void, out: *mut f32, capacity: u32) -> u32;
    fn rekk_tap_stop(tap: *mut c_void) -> i32;
}

pub fn supported() -> bool {
    unsafe { rekk_has_audio_taps() }
}

pub struct TapCapture {
    stop: mpsc::Sender<()>,
    worker: JoinHandle<Result<(), String>>,
}

impl TapCapture {
    pub fn start(
        target: u32,
        mut receive: impl FnMut(&[f32]) + Send + 'static,
    ) -> Result<Self, String> {
        let (stop, quit) = mpsc::channel();
        let (ready, result) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("rekk-audio-tap".into())
            .spawn(move || {
                let mut handle = std::ptr::null_mut();
                let mut rate = 0.0;
                let status = unsafe { rekk_tap_start(&mut handle, &mut rate) };
                if status != 0 {
                    let _ = ready.send(Err(format!(
                        "Core Audio could not start system audio (OSStatus {status})."
                    )));
                    return Ok(());
                }
                let mut tap = Tap(handle);
                let _ = ready.send(Ok(()));
                let mut input = [0.0f32; 2048];
                let mut converter = RateConverter::new(rate.round() as u32, target);
                let mut output = Vec::with_capacity(input.len());
                while let Err(mpsc::RecvTimeoutError::Timeout) =
                    quit.recv_timeout(Duration::from_millis(5))
                {
                    let n = unsafe { rekk_tap_read(tap.0, input.as_mut_ptr(), input.len() as u32) };
                    if n != 0 {
                        converter.process(&input[..n as usize], &mut output);
                        receive(&output);
                    }
                }
                tap.close()
            })
            .map_err(|e| e.to_string())?;
        result
            .recv()
            .map_err(|_| "Core Audio worker exited during setup")??;
        Ok(Self { stop, worker })
    }

    pub fn stop(self) -> Result<(), String> {
        let _ = self.stop.send(());
        self.worker
            .join()
            .map_err(|_| "Core Audio worker stopped unexpectedly")?
    }
}

// Owned exclusively by the processing thread. Dropping the recorder also
// disconnects the channel, so unwinding cannot leave a tap running.
struct Tap(*mut c_void);

impl Tap {
    fn close(&mut self) -> Result<(), String> {
        let handle = std::mem::replace(&mut self.0, std::ptr::null_mut());
        let status = unsafe { rekk_tap_stop(handle) };
        if status != 0 {
            return Err(format!("Core Audio teardown failed (OSStatus {status})."));
        }
        Ok(())
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = self.close();
        }
    }
}

// Aggregate devices may run at 44.1 kHz. Keep a rational phase across HAL
// callbacks so the 48 kHz echo reference never drifts by a frame per block.
struct RateConverter {
    source: u32,
    target: u32,
    phase: u32,
    previous: Option<f32>,
}

impl RateConverter {
    fn new(source: u32, target: u32) -> Self {
        Self {
            source,
            target,
            phase: 0,
            previous: None,
        }
    }

    fn process(&mut self, input: &[f32], output: &mut Vec<f32>) {
        output.clear();
        if self.source == self.target {
            output.extend_from_slice(input);
            return;
        }
        for &sample in input {
            let previous = self.previous.replace(sample).unwrap_or(sample);
            self.phase += self.target;
            while self.phase >= self.source {
                self.phase -= self.source;
                output.push(sample + (previous - sample) * self.phase as f32 / self.target as f32);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tap_frames_are_continuous_across_uneven_callbacks() {
        for rate in [44100, 48000, 96000] {
            let input: Vec<f32> = (0..rate).map(|i| (i as f32 / 10.0).sin()).collect();
            let mut whole = vec![];
            RateConverter::new(rate, 48000).process(&input, &mut whole);
            let mut converter = RateConverter::new(rate, 48000);
            let mut part = vec![];
            let mut joined = vec![];
            for chunk in input.chunks(127) {
                converter.process(chunk, &mut part);
                joined.extend_from_slice(&part);
            }
            assert_eq!(whole.len(), 48000);
            assert_eq!(joined, whole);
            if rate == 48000 {
                assert_eq!(joined, input);
            }
        }
    }
}
