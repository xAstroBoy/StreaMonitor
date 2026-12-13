//! Audio for the re-encode paths: AAC decode (symphonia), channel remix,
//! resampling (rubato), timestamp alignment and AAC-LC encode (Media
//! Foundation on Windows, the pure-Rust `oxideav-aac` encoder everywhere).
//!
//! Output is always 48 kHz stereo AAC-LC, like the original
//! `-c:a aac -ar 48000 -ac 2`.
//!
//! The timestamp alignment of [`AudioChain`] follows FFmpeg's
//! `libswresample/swresample.c` (`swr_next_pts`, hard compensation) as used by
//! `aresample=async=1:min_comp=0.001:first_pts=0` (LGPL-2.1-or-later).

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Indexing, Resampler};
use symphonia_core::codecs::audio::{well_known::CODEC_ID_AAC, AudioCodecParameters, AudioDecoder, AudioDecoderOptions};

pub const OUT_RATE: u32 = 48_000;
pub const OUT_CH: usize = 2;
pub const FRAME: usize = 1024;
/// `-c:a aac` default bit rate for stereo.
pub const DEFAULT_BITRATE: u32 = 128_000;

const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// AudioSpecificConfig for AAC-LC.
pub fn default_asc(rate: u32, channels: u32) -> Vec<u8> {
    let idx = RATES.iter().position(|&r| r == rate).unwrap_or(3) as u16;
    let ch = channels.clamp(1, 7) as u16;
    ((2u16 << 11) | (idx << 7) | (ch << 3)).to_be_bytes().to_vec()
}

/// (sample rate, channels) from an AudioSpecificConfig.
pub fn parse_asc(asc: &[u8]) -> Option<(u32, u32)> {
    if asc.len() < 2 {
        return None;
    }
    let v = u16::from_be_bytes([asc[0], asc[1]]);
    let idx = ((v >> 7) & 0xF) as usize;
    let ch = ((v >> 3) & 0xF) as u32;
    Some((*RATES.get(idx)?, ch))
}

// ── Encoders ────────────────────────────────────────────────────────────────

/// An AAC-LC encoder producing raw access units of 1024 samples each.
/// Access unit `k` holds input samples `k*1024 .. (k+1)*1024` (encoder
/// priming is already removed).
pub trait AacEncode: Send {
    fn asc(&self) -> Vec<u8>;
    /// Interleaved 16-bit PCM at the encoder's rate / channel count.
    fn push(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, String>;
    fn flush(&mut self) -> Result<Vec<Vec<u8>>, String>;
    fn name(&self) -> &'static str;
}

/// Pure-Rust AAC-LC encoder (oxideav-aac, MIT).
pub struct OxAac {
    enc: oxideav_aac::encoder::StreamEncoder,
    ch: usize,
    pending: Vec<i16>,
    primed: bool,
}

impl OxAac {
    pub fn new(rate: u32, channels: u32, bitrate: u32) -> Result<Self, String> {
        let cfg = oxideav_aac::encoder::EncoderConfig::new(rate, channels as u8, bitrate);
        let enc = oxideav_aac::encoder::StreamEncoder::new(cfg).map_err(|e| format!("AAC encoder: {e:?}"))?;
        Ok(OxAac { enc, ch: channels as usize, pending: Vec::new(), primed: false })
    }

    fn keep(&mut self, au: Vec<u8>, out: &mut Vec<Vec<u8>>) {
        // The first access unit is the encoder's priming (one frame of
        // analysis overlap): decoding unit k yields input frame k-1.
        if self.primed {
            out.push(au);
        } else {
            self.primed = true;
        }
    }
}

impl AacEncode for OxAac {
    fn asc(&self) -> Vec<u8> {
        self.enc.audio_specific_config().unwrap_or_else(|_| default_asc(OUT_RATE, self.ch as u32))
    }
    fn push(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, String> {
        self.pending.extend_from_slice(pcm);
        let n = FRAME * self.ch;
        let mut out = Vec::new();
        let mut off = 0;
        while self.pending.len() - off >= n {
            let au = self.enc.encode_access_unit(&self.pending[off..off + n]).map_err(|e| format!("AAC encode: {e:?}"))?;
            off += n;
            self.keep(au, &mut out);
        }
        self.pending.drain(..off);
        Ok(out)
    }
    fn flush(&mut self) -> Result<Vec<Vec<u8>>, String> {
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            let rest = std::mem::take(&mut self.pending);
            let au = self.enc.encode_access_unit(&rest).map_err(|e| format!("AAC encode: {e:?}"))?;
            self.keep(au, &mut out);
        }
        let au = self.enc.finish_access_unit().map_err(|e| format!("AAC encode: {e:?}"))?;
        self.keep(au, &mut out);
        Ok(out)
    }
    fn name(&self) -> &'static str {
        "oxideav AAC-LC"
    }
}

/// The AAC encoder for this platform: Media Foundation's on Windows
/// (`aac_mf` in the original tool), the pure-Rust encoder otherwise or
/// when MF refuses. `STRIPHELPER_AAC=native` forces the pure-Rust one.
pub fn aac_encoder(rate: u32, channels: u32, bitrate: u32) -> Result<Box<dyn AacEncode>, String> {
    #[cfg(windows)]
    {
        if std::env::var("STRIPHELPER_AAC").map(|v| v != "native").unwrap_or(true) {
            if let Ok(e) = crate::enc::mf::MfAacEncoder::new(rate, channels, bitrate) {
                return Ok(Box::new(e));
            }
        }
    }
    Ok(Box::new(OxAac::new(rate, channels, bitrate)?))
}

// ── Decoder ─────────────────────────────────────────────────────────────────

pub struct AacDecoder {
    params: AudioCodecParameters,
    dec: Option<symphonia_codec_aac::AacDecoder>,
    scratch: Vec<f32>,
    pub errors: u64,
}

impl AacDecoder {
    pub fn new(asc: Option<&[u8]>, rate: Option<u32>, channels: Option<u8>) -> Result<Self, String> {
        let asc = asc.filter(|a| a.len() >= 2).map(<[u8]>::to_vec).unwrap_or_else(|| default_asc(rate.unwrap_or(OUT_RATE), channels.unwrap_or(2) as u32));
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_AAC);
        params.extra_data = Some(asc.into_boxed_slice());
        let mut me = AacDecoder { params, dec: None, scratch: Vec::new(), errors: 0 };
        me.dec = Some(me.make()?);
        Ok(me)
    }

    fn make(&self) -> Result<symphonia_codec_aac::AacDecoder, String> {
        symphonia_codec_aac::AacDecoder::try_new(&self.params, &AudioDecoderOptions::default()).map_err(|e| format!("AAC decoder: {e}"))
    }

    /// Decode one raw AAC frame: interleaved f32, rate, channels.
    /// `None` on a damaged frame (counted in `errors`).
    pub fn decode(&mut self, data: &[u8]) -> Option<(Vec<f32>, u32, usize)> {
        if data.is_empty() {
            return None;
        }
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let d = self.dec.as_mut()?;
            let p = symphonia_core::packet::Packet::new(0, symphonia_core::units::Timestamp::new(0), symphonia_core::units::Duration::new(0), data.to_vec());
            let buf = d.decode(&p).ok()?;
            let rate = buf.spec().rate();
            let ch = buf.spec().channels().count().max(1);
            self.scratch.clear();
            buf.copy_to_vec_interleaved(&mut self.scratch);
            Some((self.scratch.clone(), rate, ch))
        }));
        match res {
            Ok(Some(v)) => Some(v),
            Ok(None) => {
                self.errors += 1;
                None
            }
            Err(_) => {
                self.errors += 1;
                self.dec = self.make().ok();
                None
            }
        }
    }
}

// ── Remix and resample ──────────────────────────────────────────────────────

/// Any channel count to stereo (FFmpeg's default matrix for 5.1: centre
/// and surrounds at -3 dB), or stereo to mono.
pub fn remix(pcm: &[f32], in_ch: usize, out_ch: usize) -> Vec<f32> {
    if in_ch == out_ch || in_ch == 0 {
        return pcm.to_vec();
    }
    let frames = pcm.len() / in_ch;
    let mut out = Vec::with_capacity(frames * out_ch);
    const C: f32 = std::f32::consts::FRAC_1_SQRT_2;
    for f in pcm.chunks_exact(in_ch) {
        let (l, r) = match in_ch {
            1 => (f[0], f[0]),
            2 => (f[0], f[1]),
            3 => (f[0] + C * f[2], f[1] + C * f[2]),
            4 => (f[0] + C * f[2], f[1] + C * f[3]),
            5 => (f[0] + C * f[2] + C * f[3], f[1] + C * f[2] + C * f[4]),
            _ => (f[0] + C * f[2] + C * f[4], f[1] + C * f[2] + C * f[5]),
        };
        if out_ch == 1 {
            out.push((l + r) * 0.5);
        } else {
            let norm = if in_ch > 2 { 1.0 / (1.0 + 2.0 * C) } else { 1.0 };
            out.push(l * norm);
            out.push(r * norm);
            for _ in 2..out_ch {
                out.push(0.0);
            }
        }
    }
    out
}

/// Streaming resampler with its delay removed: `n` input frames give
/// `round(n * out / in)` output frames in total.
pub struct Resample {
    rs: Option<Fft<f32>>,
    ch: usize,
    rate_in: u32,
    rate_out: u32,
    pending: Vec<f32>,
    in_total: u64,
    out_total: u64,
    skip: usize,
}

const CHUNK: usize = 1024;

impl Resample {
    pub fn new(rate_in: u32, rate_out: u32, ch: usize) -> Result<Self, String> {
        let rs = if rate_in == rate_out {
            None
        } else {
            Some(Fft::<f32>::new(rate_in as usize, rate_out as usize, CHUNK, ch, FixedSync::Input).map_err(|e| format!("resampler: {e}"))?)
        };
        let skip = rs.as_ref().map(|r| r.output_delay()).unwrap_or(0);
        Ok(Resample { rs, ch, rate_in, rate_out, pending: Vec::new(), in_total: 0, out_total: 0, skip })
    }

    pub fn rate_in(&self) -> u32 {
        self.rate_in
    }

    fn run(&mut self, chunk: &[f32], partial: Option<usize>, out: &mut Vec<f32>) -> Result<(), String> {
        let Some(rs) = self.rs.as_mut() else { return Ok(()) };
        let frames = chunk.len() / self.ch;
        let input = InterleavedSlice::new(chunk, self.ch, frames).map_err(|e| format!("resampler input: {e}"))?;
        let idx = Indexing { input_offset: 0, output_offset: 0, partial_len: partial, active_channels_mask: None };
        let res = rs.process(&input, Some(&idx)).map_err(|e| format!("resample: {e}"))?;
        let mut data = res.take_data();
        let skip = (self.skip * self.ch).min(data.len());
        self.skip -= skip / self.ch;
        data.drain(..skip);
        self.out_total += (data.len() / self.ch) as u64;
        out.extend_from_slice(&data);
        Ok(())
    }

    pub fn push(&mut self, pcm: &[f32]) -> Result<Vec<f32>, String> {
        self.in_total += (pcm.len() / self.ch) as u64;
        if self.rs.is_none() {
            self.out_total += (pcm.len() / self.ch) as u64;
            return Ok(pcm.to_vec());
        }
        self.pending.extend_from_slice(pcm);
        let n = CHUNK * self.ch;
        let mut out = Vec::new();
        let mut off = 0;
        while self.pending.len() - off >= n {
            let chunk = self.pending[off..off + n].to_vec();
            self.run(&chunk, None, &mut out)?;
            off += n;
        }
        self.pending.drain(..off);
        Ok(out)
    }

    pub fn flush(&mut self) -> Result<Vec<f32>, String> {
        let mut out = Vec::new();
        if self.rs.is_none() {
            return Ok(out);
        }
        let want = (self.in_total as u128 * self.rate_out as u128 / self.rate_in as u128) as u64;
        let n = CHUNK * self.ch;
        let mut rest = std::mem::take(&mut self.pending);
        let partial = rest.len() / self.ch;
        rest.resize(n, 0.0);
        self.run(&rest, Some(partial), &mut out)?;
        let zeros = vec![0.0f32; n];
        let mut guard = 0;
        while self.out_total < want && guard < 64 {
            self.run(&zeros, Some(0), &mut out)?;
            guard += 1;
        }
        let excess = self.out_total.saturating_sub(want) as usize;
        out.truncate(out.len().saturating_sub(excess * self.ch));
        self.out_total = want;
        Ok(out)
    }
}

// ── The chain ───────────────────────────────────────────────────────────────

/// How decoded audio is placed on the output timeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTiming {
    /// `asetpts=PTS-STARTPTS,aresample=async=1:min_comp=0.001:first_pts=0`:
    /// follow the timestamps from the first one, filling gaps with
    /// silence and dropping overlaps.
    Follow,
    /// `asetpts=N/SR/TB`: samples back to back, timestamps ignored.
    Contiguous,
}

/// Gaps / overlaps larger than this are compensated. FFmpeg's hard
/// compensation threshold is 0.1 s; 20 ms keeps lip sync tighter.
const MAX_DRIFT_S: f64 = 0.020;

/// Decoded PCM in, 48 kHz stereo AAC access units out.
pub struct AudioChain {
    timing: AudioTiming,
    enc: Box<dyn AacEncode>,
    rs: Option<Resample>,
    /// Output frames (48 kHz) produced so far, after alignment.
    out_frames: u64,
    /// Output frames emitted before the current resampler started.
    base_frames: u64,
    origin: Option<f64>,
    aus: Vec<Vec<u8>>,
    pub gaps_filled: u64,
    pub overlaps_dropped: u64,
}

fn to_i16(pcm: &[f32]) -> Vec<i16> {
    pcm.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16).collect()
}

impl AudioChain {
    pub fn new(timing: AudioTiming, bitrate: u32) -> Result<Self, String> {
        Ok(AudioChain {
            timing,
            enc: aac_encoder(OUT_RATE, OUT_CH as u32, bitrate)?,
            rs: None,
            out_frames: 0,
            base_frames: 0,
            origin: None,
            aus: Vec::new(),
            gaps_filled: 0,
            overlaps_dropped: 0,
        })
    }

    pub fn asc(&self) -> Vec<u8> {
        self.enc.asc()
    }
    /// Fix time zero of [`AudioTiming::Follow`] (default: the first pts).
    pub fn set_origin(&mut self, t: f64) {
        self.origin = Some(t);
    }
    pub fn encoder_name(&self) -> &'static str {
        self.enc.name()
    }

    /// Seconds of audio placed so far.
    pub fn position(&self) -> f64 {
        self.out_frames as f64 / OUT_RATE as f64
    }

    fn emit(&mut self, pcm48: &[f32]) -> Result<(), String> {
        if pcm48.is_empty() {
            return Ok(());
        }
        self.out_frames += (pcm48.len() / OUT_CH) as u64;
        let aus = self.enc.push(&to_i16(pcm48))?;
        self.aus.extend(aus);
        Ok(())
    }

    fn silence(&mut self, frames: u64) -> Result<(), String> {
        let mut left = frames;
        while left > 0 {
            let n = left.min(48_000) as usize;
            self.emit(&vec![0.0; n * OUT_CH])?;
            left -= n as u64;
        }
        Ok(())
    }

    /// Add decoded audio. `pts`: seconds on the source timeline (used by
    /// [`AudioTiming::Follow`]).
    pub fn push(&mut self, pcm: &[f32], rate: u32, ch: usize, pts: Option<f64>) -> Result<(), String> {
        if pcm.is_empty() || rate == 0 || ch == 0 {
            return Ok(());
        }
        let mut st = remix(pcm, ch, OUT_CH);
        if self.rs.as_ref().map(|r| r.rate_in()) != Some(rate) {
            if let Some(mut old) = self.rs.take() {
                let tail = old.flush()?;
                self.emit(&tail)?;
            }
            self.base_frames = self.out_frames;
            self.rs = Some(Resample::new(rate, OUT_RATE, OUT_CH)?);
        }
        if self.timing == AudioTiming::Follow {
            if let Some(pts) = pts.filter(|p| p.is_finite()) {
                let origin = *self.origin.get_or_insert(pts);
                let rs = self.rs.as_ref().expect("resampler");
                // Where this chunk should start, and where the stream is now
                // (including what is still buffered in the resampler).
                let queued = rs.in_total as f64 / rate as f64;
                let now = self.base_frames as f64 / OUT_RATE as f64 + queued;
                let want = pts - origin;
                let drift = want - now;
                if drift > MAX_DRIFT_S {
                    let frames = (drift * rate as f64).round() as usize;
                    self.gaps_filled += 1;
                    let zeros = vec![0.0f32; frames * OUT_CH];
                    let out = self.rs.as_mut().expect("resampler").push(&zeros)?;
                    self.emit(&out)?;
                } else if drift < -MAX_DRIFT_S {
                    let drop = ((-drift) * rate as f64).round() as usize;
                    let frames = st.len() / OUT_CH;
                    self.overlaps_dropped += 1;
                    if drop >= frames {
                        return Ok(());
                    }
                    st.drain(..drop * OUT_CH);
                }
            }
        }
        let out = self.rs.as_mut().expect("resampler").push(&st)?;
        self.emit(&out)
    }

    /// Pad with silence until the audio is `seconds` long.
    pub fn pad_to(&mut self, seconds: f64) -> Result<(), String> {
        if let Some(mut rs) = self.rs.take() {
            let tail = rs.flush()?;
            self.emit(&tail)?;
            self.base_frames = self.out_frames;
        }
        let want = (seconds.max(0.0) * OUT_RATE as f64).round() as u64;
        if want > self.out_frames {
            self.silence(want - self.out_frames)?;
        }
        Ok(())
    }

    /// Encoded access units ready so far (each [`FRAME`] samples).
    pub fn take(&mut self) -> Vec<Vec<u8>> {
        std::mem::take(&mut self.aus)
    }

    pub fn finish(&mut self) -> Result<Vec<Vec<u8>>, String> {
        if let Some(mut rs) = self.rs.take() {
            let tail = rs.flush()?;
            self.emit(&tail)?;
        }
        let rest = self.enc.flush()?;
        self.aus.extend(rest);
        // The encoder rounds up to whole frames; never emit more than the
        // placed samples cover (plus the final partial frame).
        let max = (self.out_frames as usize).div_ceil(FRAME);
        let mut all = self.take();
        all.truncate(max);
        Ok(all)
    }
}

/// Duration of one output access unit in nanoseconds.
pub fn au_ns(index: u64) -> i64 {
    (index as i128 * FRAME as i128 * 1_000_000_000 / OUT_RATE as i128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, secs: f64, ch: usize) -> Vec<f32> {
        let n = (rate as f64 * secs) as usize;
        (0..n).flat_map(|i| std::iter::repeat_n((i as f32 * 440.0 * std::f32::consts::TAU / rate as f32).sin() * 0.5, ch)).collect()
    }

    #[test]
    fn asc_roundtrip() {
        assert_eq!(default_asc(48_000, 2), vec![0x11, 0x90]);
        assert_eq!(parse_asc(&default_asc(44_100, 1)), Some((44_100, 1)));
        assert_eq!(parse_asc(&[0x11]), None);
    }

    #[test]
    fn remix_to_stereo_and_mono() {
        assert_eq!(remix(&[0.5, 0.25], 1, 2), vec![0.5, 0.5, 0.25, 0.25]);
        assert_eq!(remix(&[1.0, 0.0], 2, 1), vec![0.5]);
        let six = remix(&[0.0; 12], 6, 2);
        assert_eq!(six.len(), 4);
    }

    #[test]
    fn resampler_keeps_length() {
        let mut r = Resample::new(44_100, 48_000, 2).unwrap();
        let input = tone(44_100, 1.0, 2);
        let mut out = Vec::new();
        for c in input.chunks(2 * 1000) {
            out.extend(r.push(c).unwrap());
        }
        out.extend(r.flush().unwrap());
        assert_eq!(out.len() / 2, 48_000);
    }

    #[test]
    fn oxideav_encoder_frame_count_and_decode() {
        let mut e = OxAac::new(48_000, 2, 128_000).unwrap();
        let pcm = to_i16(&tone(48_000, 0.5, 2));
        let mut aus = e.push(&pcm).unwrap();
        aus.extend(e.flush().unwrap());
        assert_eq!(aus.len(), 24_000usize.div_ceil(FRAME));
        let mut d = AacDecoder::new(Some(&e.asc()), None, None).unwrap();
        let (pcm, rate, ch) = d.decode(&aus[3]).unwrap();
        assert_eq!((rate, ch), (48_000, 2));
        assert_eq!(pcm.len(), FRAME * 2);
        assert!(pcm.iter().any(|s| s.abs() > 0.1));
    }

    #[test]
    fn chain_follow_fills_gaps_and_contiguous_ignores_them() {
        let chunk = tone(48_000, 0.1, 2);
        let mut f = AudioChain::new(AudioTiming::Follow, DEFAULT_BITRATE).unwrap();
        f.push(&chunk, 48_000, 2, Some(10.0)).unwrap();
        f.push(&chunk, 48_000, 2, Some(10.6)).unwrap();
        let aus = f.finish().unwrap();
        assert_eq!(f.gaps_filled, 1);
        assert!((f.position() - 0.7).abs() < 0.01, "{}", f.position());
        assert_eq!(aus.len(), (0.7f64 * 48_000.0 / 1024.0).ceil() as usize);

        let mut c = AudioChain::new(AudioTiming::Contiguous, DEFAULT_BITRATE).unwrap();
        c.push(&chunk, 48_000, 2, Some(10.0)).unwrap();
        c.push(&chunk, 48_000, 2, Some(10.6)).unwrap();
        c.finish().unwrap();
        assert!((c.position() - 0.2).abs() < 0.01);
    }

    #[test]
    fn chain_drops_overlap_and_pads() {
        let chunk = tone(44_100, 0.2, 1);
        let mut f = AudioChain::new(AudioTiming::Follow, DEFAULT_BITRATE).unwrap();
        f.push(&chunk, 44_100, 1, Some(0.0)).unwrap();
        f.push(&chunk, 44_100, 1, Some(0.1)).unwrap();
        assert_eq!(f.overlaps_dropped, 1);
        f.pad_to(1.0).unwrap();
        f.finish().unwrap();
        assert!((f.position() - 1.0).abs() < 0.002, "{}", f.position());
    }

    #[test]
    fn damaged_frames_do_not_panic() {
        let mut d = AacDecoder::new(None, Some(48_000), Some(2)).unwrap();
        assert!(d.decode(&[0xFF; 50]).is_none() || d.errors == 0);
        assert!(d.decode(&[]).is_none());
    }
}
