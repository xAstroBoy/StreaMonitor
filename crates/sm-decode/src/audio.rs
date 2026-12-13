//! Live-view audio: AAC (symphonia, pure Rust) to 48 kHz stereo f32.

use crate::error::{guard, Error, Result};
use sm_media::{Codec, Packet, TrackInfo, TrackKind};
use symphonia_core::codecs::audio::{well_known::CODEC_ID_AAC, AudioCodecParameters, AudioDecoder, AudioDecoderOptions};

/// Output rate of [`AudioDecoder48k`].
pub const OUTPUT_RATE: u32 = 48_000;

/// AAC -> interleaved stereo f32 at 48 kHz.
pub struct AudioDecoder48k {
    params: AudioCodecParameters,
    dec: Option<symphonia_codec_aac::AacDecoder>,
    track: u32,
    /// Fractional read position of the linear resampler, carried between packets.
    phase: f64,
    last: [f32; 2],
    scratch: Vec<f32>,
    pub errors: u64,
}

/// AudioSpecificConfig for AAC-LC when the container gave none.
fn default_asc(rate: u32, channels: u8) -> Vec<u8> {
    const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];
    let idx = RATES.iter().position(|&r| r == rate).unwrap_or(3) as u16;
    let ch = channels.clamp(1, 7) as u16;
    let v: u16 = (2 << 11) | (idx << 7) | (ch << 3);
    v.to_be_bytes().to_vec()
}

impl AudioDecoder48k {
    /// `None` for tracks that are not AAC.
    pub fn for_track(track: &TrackInfo) -> Option<Self> {
        if track.kind != TrackKind::Audio || track.codec != Codec::Aac {
            return None;
        }
        let asc = track.codec_private.as_deref().filter(|c| c.len() >= 2).map(<[u8]>::to_vec).unwrap_or_else(|| default_asc(track.sample_rate.unwrap_or(48000), track.channels.unwrap_or(2)));
        let mut params = AudioCodecParameters::new();
        params.for_codec(CODEC_ID_AAC);
        params.extra_data = Some(asc.into_boxed_slice());
        let mut me = Self { params, dec: None, track: track.id, phase: 0.0, last: [0.0; 2], scratch: Vec::new(), errors: 0 };
        me.dec = me.make().ok();
        me.dec.is_some().then_some(me)
    }

    fn make(&self) -> Result<symphonia_codec_aac::AacDecoder> {
        symphonia_codec_aac::AacDecoder::try_new(&self.params, &AudioDecoderOptions::default()).map_err(|e| Error::invalid(format!("aac: {e}")))
    }

    pub fn track(&self) -> u32 {
        self.track
    }

    /// Decode one AAC frame. Returns interleaved stereo samples at 48 kHz
    /// (empty on a damaged frame; the decoder recovers by itself).
    pub fn decode(&mut self, pkt: &Packet) -> Vec<f32> {
        if pkt.track != self.track || pkt.data.is_empty() {
            return Vec::new();
        }
        let (dec, scratch) = (&mut self.dec, &mut self.scratch);
        let res = guard(|| {
            let Some(d) = dec.as_mut() else { return Err(Error::NoFrame) };
            let p = symphonia_core::packet::Packet::new(0, symphonia_core::units::Timestamp::new(0), symphonia_core::units::Duration::new(0), pkt.data.to_vec());
            let buf = d.decode(&p).map_err(|e| Error::invalid(format!("aac: {e}")))?;
            let rate = buf.spec().rate();
            let channels = buf.spec().channels().count().max(1);
            scratch.clear();
            buf.copy_to_vec_interleaved(scratch);
            Ok((rate, channels))
        });
        match res {
            Ok((rate, channels)) => self.resample(rate, channels),
            Err(e) => {
                self.errors += 1;
                if matches!(e, Error::Panic(_)) {
                    self.dec = self.make().ok();
                }
                Vec::new()
            }
        }
    }

    /// Mix to stereo and resample linearly to 48 kHz.
    fn resample(&mut self, rate: u32, channels: usize) -> Vec<f32> {
        let frames = self.scratch.len() / channels;
        let stereo = |i: usize| -> [f32; 2] {
            let s = &self.scratch[i * channels..i * channels + channels];
            if channels == 1 {
                [s[0], s[0]]
            } else {
                [s[0], s[1]]
            }
        };
        if rate == OUTPUT_RATE || rate == 0 {
            let mut out = Vec::with_capacity(frames * 2);
            for i in 0..frames {
                out.extend_from_slice(&stereo(i));
            }
            if frames > 0 {
                self.last = stereo(frames - 1);
            }
            return out;
        }
        let step = rate as f64 / OUTPUT_RATE as f64;
        let mut out = Vec::with_capacity((frames as f64 / step) as usize * 2 + 4);
        // Position -1 is the last frame of the previous packet.
        let mut pos = self.phase;
        while pos < frames as f64 - 1.0 + 1e-9 {
            let i = pos.floor();
            let frac = (pos - i) as f32;
            let a = if i < 0.0 { self.last } else { stereo(i as usize) };
            let b = stereo((i + 1.0) as usize);
            out.push(a[0] + (b[0] - a[0]) * frac);
            out.push(a[1] + (b[1] - a[1]) * frac);
            pos += step;
        }
        self.phase = pos - frames as f64;
        if frames > 0 {
            self.last = stereo(frames - 1);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asc_and_resampler() {
        assert_eq!(default_asc(44100, 2), vec![0x12, 0x10]);
        let t = TrackInfo { id: 2, kind: TrackKind::Audio, codec: Codec::Aac, timescale: 90000, width: None, height: None, sample_rate: Some(44100), channels: Some(2), codec_private: None };
        let mut d = AudioDecoder48k::for_track(&t).expect("aac decoder");
        // garbage never panics
        for n in 0..64u8 {
            let _ = d.decode(&Packet { track: 2, pts: 0, dts: 0, duration: None, keyframe: true, discontinuity: false, data: bytes::Bytes::from(vec![n; n as usize * 7]) });
        }
        d.scratch = vec![0.5; 1024 * 2];
        let out = d.resample(44100, 2);
        let frames = out.len() / 2;
        assert!((1110..=1116).contains(&frames), "{frames}");
        assert!(out.iter().all(|&s| (s - 0.5).abs() < 1e-6 || s.abs() < 0.51));
    }
}
