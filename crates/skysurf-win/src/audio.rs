//! Microphone capture.
//!
//! Pure-Rust linear resampler + RMS level meter (tested on Linux) and, on Windows, a WASAPI
//! input stream via `cpal` that runs on its own thread only while a `MicCaptureGuard` is alive.

/// Streaming linear-interpolation resampler (mono `f32` in, `i16` out). Keeps its fractional
/// read position and last sample between chunks so 100 ms blocks join without clicks.
#[derive(Debug, Clone)]
pub(crate) struct LinearResampler {
    step: f64,
    pos: f64,
    prev: f32,
    primed: bool,
}

impl LinearResampler {
    pub(crate) fn new(src_rate: u32, dst_rate: u32) -> Self {
        Self {
            step: src_rate.max(1) as f64 / dst_rate.max(1) as f64,
            pos: 0.0,
            prev: 0.0,
            primed: false,
        }
    }

    /// Resamples `input`, appending little-endian PCM16 to `out`.
    pub(crate) fn process(&mut self, input: &[f32], out: &mut Vec<u8>) {
        if input.is_empty() {
            return;
        }
        if !self.primed {
            self.prev = input[0];
            self.primed = true;
        }
        // Virtual signal: index -1 is `prev`, indices 0..len are `input`.
        let len = input.len() as f64;
        let sample = |i: isize| -> f32 {
            if i < 0 {
                self.prev
            } else {
                input[i as usize]
            }
        };
        out.reserve(((len / self.step) as usize + 2) * 2);
        // Positions are relative to the virtual index -1 (pos 0 == prev).
        while self.pos < len {
            let i = self.pos.floor();
            let frac = (self.pos - i) as f32;
            let a = sample(i as isize - 1);
            let b = sample(i as isize);
            let v = a + (b - a) * frac;
            let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out.extend_from_slice(&s.to_le_bytes());
            self.pos += self.step;
        }
        self.pos -= len;
        self.prev = input[input.len() - 1];
    }
}

/// Maps RMS amplitude to a perceptual `0.0..=1.0` level (-60 dBFS → 0.0, 0 dBFS → 1.0).
pub(crate) fn rms_level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let rms = (sum / samples.len() as f64).sqrt();
    if rms <= 1e-6 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    (((db + 60.0) / 60.0) as f32).clamp(0.0, 1.0)
}

/// Resamples mono `f32` audio to `dst_rate` and returns little-endian PCM16 bytes (`pcm_s16le`)
/// plus a normalized `0.0..=1.0` RMS energy level for the HUD waveform.
pub fn resample_mono_f32_to_pcm16(input: &[f32], src_rate: u32, dst_rate: u32) -> (Vec<u8>, f32) {
    let mut out = Vec::new();
    if src_rate == dst_rate {
        out.reserve(input.len() * 2);
        for &v in input {
            let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
            out.extend_from_slice(&s.to_le_bytes());
        }
    } else {
        LinearResampler::new(src_rate, dst_rate).process(input, &mut out);
    }
    (out, rms_level(input))
}

// =============================================================================================
// Windows WASAPI capture
// =============================================================================================

#[cfg(windows)]
pub(crate) use native::start_capture;
#[cfg(windows)]
pub use native::MicCaptureGuard;

#[cfg(windows)]
mod native {
    use super::{rms_level, LinearResampler};
    use anyhow::{anyhow, Context, Result};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{SampleFormat, SizedSample};
    use std::sync::mpsc;
    use tokio::sync::mpsc::{Sender, UnboundedSender};

    /// Keeps the microphone stream alive. Dropping it stops the WASAPI stream and joins the
    /// capture thread, so the mic is fully released (no idle usage).
    pub struct MicCaptureGuard {
        stop_tx: Option<mpsc::Sender<()>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl std::fmt::Debug for MicCaptureGuard {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("MicCaptureGuard").finish_non_exhaustive()
        }
    }

    impl Drop for MicCaptureGuard {
        fn drop(&mut self) {
            self.stop_tx.take();
            if let Some(t) = self.thread.take() {
                let _ = t.join();
            }
        }
    }

    struct Chunker {
        channels: usize,
        chunk: usize,
        mono: Vec<f32>,
        resampler: LinearResampler,
        pcm_tx: Sender<Vec<u8>>,
        level_tx: UnboundedSender<f32>,
    }

    impl Chunker {
        fn push<T: SizedSample>(&mut self, data: &[T], to_f32: impl Fn(T) -> f32) {
            let ch = self.channels.max(1);
            for frame in data.chunks_exact(ch) {
                let sum: f32 = frame.iter().map(|&s| to_f32(s)).sum();
                self.mono.push(sum / ch as f32);
                if self.mono.len() >= self.chunk {
                    self.flush();
                }
            }
        }

        fn flush(&mut self) {
            let mut pcm = Vec::with_capacity(self.chunk);
            self.resampler.process(&self.mono, &mut pcm);
            let level = rms_level(&self.mono);
            self.mono.clear();
            // Never block the real-time audio thread: drop the chunk if the consumer lags.
            if self.pcm_tx.try_send(pcm).is_err() {
                tracing::trace!("mic PCM channel full; dropped 100 ms chunk");
            }
            let _ = self.level_tx.send(level);
        }
    }

    fn build_stream(
        device: &cpal::Device,
        sample_rate: u32,
        pcm_tx: Sender<Vec<u8>>,
        level_tx: UnboundedSender<f32>,
        ready_tx: mpsc::Sender<Result<()>>,
    ) -> Result<cpal::Stream> {
        let supported = device
            .default_input_config()
            .context("no default input format for microphone")?;
        let format = supported.sample_format();
        let config: cpal::StreamConfig = supported.into();
        let src_rate = config.sample_rate.0;
        let mut chunker = Chunker {
            channels: config.channels as usize,
            chunk: (src_rate as usize / 10).max(160), // ~100 ms
            mono: Vec::with_capacity(src_rate as usize / 10 + 64),
            resampler: LinearResampler::new(src_rate, sample_rate),
            pcm_tx,
            level_tx,
        };
        let ready_signaled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ready_on_data = ready_signaled.clone();
        let ready_tx_data = ready_tx.clone();
        let signal_ready = move || {
            if !ready_on_data.swap(true, std::sync::atomic::Ordering::AcqRel) {
                let _ = ready_tx_data.send(Ok(()));
            }
        };
        let ready_on_err = ready_signaled;
        let err_fn = move |e: cpal::StreamError| {
            tracing::warn!("microphone stream error: {e}");
            if !ready_on_err.swap(true, std::sync::atomic::Ordering::AcqRel) {
                let _ = ready_tx.send(Err(anyhow!("microphone stream error: {e}")));
            }
        };
        let stream = match format {
            SampleFormat::F32 => device.build_input_stream(
                &config,
                move |d: &[f32], _: &_| {
                    signal_ready();
                    chunker.push(d, |s| s);
                },
                err_fn,
                None,
            ),
            SampleFormat::I16 => device.build_input_stream(
                &config,
                move |d: &[i16], _: &_| {
                    signal_ready();
                    chunker.push(d, |s| s as f32 / 32768.0);
                },
                err_fn,
                None,
            ),
            SampleFormat::U16 => device.build_input_stream(
                &config,
                move |d: &[u16], _: &_| {
                    signal_ready();
                    chunker.push(d, |s| (s as f32 - 32768.0) / 32768.0);
                },
                err_fn,
                None,
            ),
            SampleFormat::I32 => device.build_input_stream(
                &config,
                move |d: &[i32], _: &_| {
                    signal_ready();
                    chunker.push(d, |s| s as f32 / 2_147_483_648.0);
                },
                err_fn,
                None,
            ),
            other => return Err(anyhow!("unsupported microphone sample format {other:?}")),
        }
        .context("failed to open microphone stream")?;
        tracing::info!(
            "microphone: {} @ {src_rate} Hz x{} ({format:?}) -> {sample_rate} Hz PCM16",
            device.name().unwrap_or_else(|_| "default".into()),
            config.channels
        );
        Ok(stream)
    }

    /// Starts WASAPI capture of the default input device on a dedicated thread
    /// (`cpal::Stream` is not `Send`). Waits for the first input callback (or error) within the
    /// startup deadline, and honors cancellation so a slow-opening device never starts playback
    /// after timeout.
    pub fn start_capture(
        sample_rate: u32,
        pcm_tx: Sender<Vec<u8>>,
        level_tx: UnboundedSender<f32>,
    ) -> Result<MicCaptureGuard> {
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let (ready_tx, ready_rx) = mpsc::channel::<Result<()>>();
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_worker = cancelled.clone();
        let thread = std::thread::Builder::new()
            .name("skysurf-mic".into())
            .spawn(move || {
                let host = cpal::default_host();
                let started = host
                    .default_input_device()
                    .ok_or_else(|| anyhow!("no microphone (default input device) found"))
                    .and_then(|dev| {
                        build_stream(&dev, sample_rate, pcm_tx, level_tx, ready_tx.clone())
                    })
                    .and_then(|s| {
                        if cancel_worker.load(std::sync::atomic::Ordering::Acquire) {
                            return Err(anyhow!("microphone startup cancelled"));
                        }
                        s.play().context("failed to start microphone stream")?;
                        Ok(s)
                    });
                match started {
                    Ok(stream) => {
                        // Park until the guard is dropped (sender dropped -> Err).
                        let _ = stop_rx.recv();
                        drop(stream);
                        tracing::debug!("microphone stream stopped");
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                }
            })
            .context("failed to spawn microphone thread")?;
        let mut guard = MicCaptureGuard {
            stop_tx: Some(stop_tx),
            thread: Some(thread),
        };
        // Wait for first audio callback or immediate error within 5 seconds.
        match ready_rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(Ok(())) => Ok(guard),
            Ok(Err(e)) => {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                guard.stop_tx.take();
                Err(e)
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // Signal cancellation before detaching so a late open never calls play().
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                guard.stop_tx.take();
                guard.thread.take();
                Err(anyhow!("timed out starting microphone capture"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                cancelled.store(true, std::sync::atomic::Ordering::Release);
                Err(anyhow!("microphone thread exited unexpectedly"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(bytes: &[u8]) -> Vec<i16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect()
    }

    #[test]
    fn downsamples_48k_to_16k() {
        let input: Vec<f32> = (0..4800)
            .map(|i| (i as f32 * 2.0 * std::f32::consts::PI * 440.0 / 48_000.0).sin() * 0.5)
            .collect();
        let (pcm, level) = resample_mono_f32_to_pcm16(&input, 48_000, 16_000);
        let s = samples(&pcm);
        assert!((s.len() as i32 - 1600).abs() <= 1, "len {}", s.len());
        let peak = s.iter().map(|v| v.unsigned_abs()).max().unwrap();
        assert!((15_000..=16_500).contains(&peak), "peak {peak}");
        // 0.5-amplitude sine → RMS ≈ 0.354 ≈ -9 dBFS → level ≈ 0.85
        assert!((0.8..0.9).contains(&level), "level {level}");
    }

    #[test]
    fn passthrough_and_silence() {
        let (pcm, level) = resample_mono_f32_to_pcm16(&[0.0, 1.0, -1.0, 2.0], 16_000, 16_000);
        assert_eq!(samples(&pcm), vec![0, 32767, -32767, 32767]);
        assert!(level > 0.9);
        let (pcm, level) = resample_mono_f32_to_pcm16(&[0.0; 320], 44_100, 16_000);
        assert!(samples(&pcm).iter().all(|&v| v == 0));
        assert_eq!(level, 0.0);
        let (pcm, level) = resample_mono_f32_to_pcm16(&[], 48_000, 16_000);
        assert!(pcm.is_empty());
        assert_eq!(level, 0.0);
    }

    #[test]
    fn streaming_chunks_match_one_shot_length() {
        let input: Vec<f32> = (0..44_100)
            .map(|i| ((i % 100) as f32 / 100.0) - 0.5)
            .collect();
        let mut r = LinearResampler::new(44_100, 16_000);
        let mut out = Vec::new();
        for chunk in input.chunks(4410) {
            r.process(chunk, &mut out);
        }
        let n = out.len() / 2;
        assert!((n as i32 - 16_000).abs() <= 2, "got {n}");
    }

    #[test]
    fn upsamples_8k_to_16k() {
        let (pcm, _) = resample_mono_f32_to_pcm16(&[0.0, 0.5, 0.0, -0.5], 8_000, 16_000);
        let s = samples(&pcm);
        assert_eq!(s.len(), 8);
        assert_eq!(s[0], 0);
    }
}
