//! Live audio for the large preview (cpal).
//!
//! Input is interleaved f32 stereo at 48 kHz from an [`crate::AudioTap`].
//! A tokio task copies chunks into a small jitter buffer; the cpal callback
//! drains it, resampling linearly to the device rate and mapping channels.
//! The output stream is built on its own thread, so opening the device
//! never stalls the UI.

use crate::{AudioChunk, AudioTap};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;

pub const SRC_RATE: u32 = 48_000;
/// Keep at most this much audio queued (interleaved samples): 1.5 s.
const MAX_QUEUED: usize = SRC_RATE as usize * 2 * 3 / 2;
/// Start playing once this much is buffered: 120 ms.
const PREROLL: usize = SRC_RATE as usize * 2 * 120 / 1000;

struct Shared {
    queue: Mutex<VecDeque<f32>>,
    /// f32 bits, 0.0..=1.0
    volume: AtomicU32,
    stop: AtomicBool,
    /// Peak level of the last callback, for the meter (f32 bits).
    peak: AtomicU32,
    error: Mutex<Option<String>>,
    started: AtomicBool,
}

pub struct AudioPlayer {
    pub bot_id: String,
    shared: Arc<Shared>,
}

impl AudioPlayer {
    /// Returns `None` when the tap has no audio for this bot.
    pub fn start(rt: &tokio::runtime::Handle, tap: &Arc<dyn AudioTap>, bot_id: &str, volume: f32) -> Option<Self> {
        let mut rx = tap.subscribe_audio(bot_id)?;
        let shared = Arc::new(Shared {
            queue: Mutex::new(VecDeque::with_capacity(MAX_QUEUED)),
            volume: AtomicU32::new(volume.to_bits()),
            stop: AtomicBool::new(false),
            peak: AtomicU32::new(0),
            error: Mutex::new(None),
            started: AtomicBool::new(false),
        });

        // Feeder.
        let s = Arc::clone(&shared);
        rt.spawn(async move {
            use tokio::sync::broadcast::error::RecvError;
            while !s.stop.load(Ordering::Relaxed) {
                let chunk: AudioChunk = match tokio::time::timeout(std::time::Duration::from_millis(500), rx.recv()).await {
                    Ok(Ok(c)) => c,
                    Ok(Err(RecvError::Lagged(_))) => continue,
                    Ok(Err(RecvError::Closed)) => break,
                    Err(_) => continue,
                };
                let mut q = s.queue.lock();
                q.extend(chunk.iter().copied());
                // Too far behind live: drop the oldest audio (whole frames).
                if q.len() > MAX_QUEUED {
                    let drop = (q.len() - MAX_QUEUED / 2) & !1;
                    q.drain(..drop);
                }
            }
        });

        // Output stream lives on its own thread (cpal streams are not Send).
        let s = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("sm-audio".into())
            .spawn(move || {
                let stream = match build_stream(&s) {
                    Ok(st) => st,
                    Err(e) => {
                        *s.error.lock() = Some(e);
                        return;
                    }
                };
                if let Err(e) = stream.play() {
                    *s.error.lock() = Some(e.to_string());
                    return;
                }
                while !s.stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                drop(stream);
            })
            .ok()?;

        Some(Self { bot_id: bot_id.to_owned(), shared })
    }

    pub fn set_volume(&self, v: f32) {
        self.shared.volume.store(v.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }
    pub fn peak(&self) -> f32 {
        f32::from_bits(self.shared.peak.load(Ordering::Relaxed))
    }
    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().clone()
    }
    /// True once the device has pulled real samples.
    pub fn playing(&self) -> bool {
        self.shared.started.load(Ordering::Relaxed)
    }
}

impl Drop for AudioPlayer {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

fn build_stream(shared: &Arc<Shared>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or("no audio output device")?;
    let supported = device.default_output_config().map_err(|e| e.to_string())?;
    let format = supported.sample_format();
    let config: cpal::StreamConfig = supported.into();
    let out_ch = config.channels as usize;
    let step = SRC_RATE as f64 / config.sample_rate as f64;
    let err_fn = |_e: cpal::Error| {};

    macro_rules! build {
        ($t:ty, $conv:expr) => {{
            let s = Arc::clone(shared);
            let mut r = Resampler::new(step);
            device.build_output_stream(
                config,
                move |out: &mut [$t], _: &cpal::OutputCallbackInfo| {
                    let vol = f32::from_bits(s.volume.load(Ordering::Relaxed));
                    let mut q = s.queue.lock();
                    let mut peak = 0f32;
                    for frame in out.chunks_mut(out_ch) {
                        let (l, r_) = r.next(&mut q);
                        let (l, r_) = (l * vol, r_ * vol);
                        peak = peak.max(l.abs()).max(r_.abs());
                        match frame.len() {
                            1 => frame[0] = $conv((l + r_) * 0.5),
                            _ => {
                                frame[0] = $conv(l);
                                frame[1] = $conv(r_);
                                for x in &mut frame[2..] {
                                    *x = $conv(0.0);
                                }
                            }
                        }
                    }
                    if r.playing {
                        s.started.store(true, Ordering::Relaxed);
                    }
                    s.peak.store(peak.to_bits(), Ordering::Relaxed);
                },
                err_fn,
                None,
            )
        }};
    }

    let stream = match format {
        cpal::SampleFormat::F32 => build!(f32, |v: f32| v.clamp(-1.0, 1.0)),
        cpal::SampleFormat::I16 => build!(i16, |v: f32| (v.clamp(-1.0, 1.0) * 32767.0) as i16),
        cpal::SampleFormat::U16 => build!(u16, |v: f32| ((v.clamp(-1.0, 1.0) * 0.5 + 0.5) * 65535.0) as u16),
        cpal::SampleFormat::I32 => build!(i32, |v: f32| (v.clamp(-1.0, 1.0) as f64 * 2147483647.0) as i32),
        other => return Err(format!("unsupported sample format {other}")),
    };
    stream.map_err(|e| e.to_string())
}

/// Linear-interpolating stereo resampler over the shared queue, with
/// pre-roll so playback does not stutter on an almost-empty buffer.
pub struct Resampler {
    step: f64,
    pos: f64,
    prev: (f32, f32),
    cur: (f32, f32),
    pub playing: bool,
}

impl Resampler {
    pub fn new(step: f64) -> Self {
        Self { step, pos: 1.0, prev: (0.0, 0.0), cur: (0.0, 0.0), playing: false }
    }

    pub fn next(&mut self, q: &mut VecDeque<f32>) -> (f32, f32) {
        if !self.playing {
            if q.len() < PREROLL {
                return (0.0, 0.0);
            }
            self.playing = true;
        }
        while self.pos >= 1.0 {
            if q.len() < 2 {
                // Underrun: go silent and wait for the pre-roll again.
                self.playing = false;
                self.prev = (0.0, 0.0);
                self.cur = (0.0, 0.0);
                self.pos = 1.0;
                return (0.0, 0.0);
            }
            self.prev = self.cur;
            let l = q.pop_front().unwrap_or(0.0);
            let r = q.pop_front().unwrap_or(0.0);
            self.cur = (l, r);
            self.pos -= 1.0;
        }
        let t = self.pos as f32;
        let out = (
            self.prev.0 + (self.cur.0 - self.prev.0) * t,
            self.prev.1 + (self.cur.1 - self.prev.1) * t,
        );
        self.pos += self.step;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampler_passes_through_at_unity_rate() {
        let mut q: VecDeque<f32> = (0..PREROLL + 200).map(|i| (i / 2) as f32).collect();
        let mut r = Resampler::new(1.0);
        // One frame of latency (the interpolator holds the previous frame),
        // then the input comes out sample for sample on both channels.
        let out: Vec<(f32, f32)> = (0..6).map(|_| r.next(&mut q)).collect();
        assert!(r.playing);
        assert_eq!(out, [(0.0, 0.0), (0.0, 0.0), (1.0, 1.0), (2.0, 2.0), (3.0, 3.0), (4.0, 4.0)]);
    }

    #[test]
    fn resampler_waits_for_preroll_and_survives_underrun() {
        let mut q: VecDeque<f32> = VecDeque::from(vec![0.5; 64]);
        let mut r = Resampler::new(48_000.0 / 44_100.0);
        assert_eq!(r.next(&mut q), (0.0, 0.0));
        assert!(!r.playing);
        q.extend(std::iter::repeat_n(0.5, PREROLL));
        let mut frames = 0;
        for _ in 0..PREROLL * 4 {
            r.next(&mut q);
            if !r.playing {
                break;
            }
            frames += 1;
        }
        assert!(!r.playing, "underrun must stop playback");
        // 44.1 kHz output consumes 48 kHz input slightly faster than 1:1.
        assert!(frames > PREROLL / 4 && frames < PREROLL, "{frames}");
        assert!(q.len() < 2);
    }
}
