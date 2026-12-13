//! AAC helpers: ADTS framing, AudioSpecificConfig, LATM/LOAS.

use crate::bits::BitReader;

pub const SAMPLE_RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdtsHeader {
    /// MPEG-4 audio object type (ADTS profile + 1).
    pub object_type: u8,
    pub sf_index: u8,
    pub sample_rate: u32,
    pub channel_config: u8,
    pub header_len: usize,
    /// Whole frame including the header.
    pub frame_len: usize,
    /// Raw data blocks in the frame (1..=4), 1024 samples each.
    pub blocks: u8,
}

/// Parse an ADTS header at the start of `d`. Strict about reserved fields so
/// random data rarely passes.
pub fn parse_adts(d: &[u8]) -> Option<AdtsHeader> {
    if d.len() < 7 || d[0] != 0xff || d[1] & 0xf6 != 0xf0 {
        return None; // syncword 0xFFF, layer 00
    }
    let protection_absent = d[1] & 1 == 1;
    let profile = d[2] >> 6;
    let sf_index = (d[2] >> 2) & 0xf;
    if sf_index as usize >= SAMPLE_RATES.len() || profile == 3 {
        return None;
    }
    let channel_config = ((d[2] & 1) << 2) | (d[3] >> 6);
    let frame_len = (((d[3] & 3) as usize) << 11) | ((d[4] as usize) << 3) | ((d[5] >> 5) as usize);
    let header_len = if protection_absent { 7 } else { 9 };
    if frame_len <= header_len {
        return None;
    }
    let blocks = (d[6] & 3) + 1;
    Some(AdtsHeader { object_type: profile + 1, sf_index, sample_rate: SAMPLE_RATES[sf_index as usize], channel_config, header_len, frame_len, blocks })
}

/// Two-byte AudioSpecificConfig for an ADTS stream.
pub fn asc_from_adts(h: &AdtsHeader) -> Vec<u8> {
    let v: u16 = ((h.object_type as u16 & 0x1f) << 11) | ((h.sf_index as u16 & 0xf) << 7) | ((h.channel_config as u16 & 0xf) << 3);
    v.to_be_bytes().to_vec()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AscInfo {
    pub object_type: u8,
    /// Core sampling rate (the rate AAC frames are timed in).
    pub sample_rate: u32,
    pub channels: u8,
    /// Samples per frame: 1024 or 960.
    pub frame_samples: u32,
}

fn object_type(r: &mut BitReader) -> Option<u8> {
    let t = r.bits(5)? as u8;
    if t == 31 {
        Some(32 + r.bits(6)? as u8)
    } else {
        Some(t)
    }
}

fn sampling_rate(r: &mut BitReader) -> Option<u32> {
    let i = r.bits(4)?;
    if i == 15 {
        let v = r.bits(24)?;
        (v > 0).then_some(v)
    } else {
        SAMPLE_RATES.get(i as usize).copied()
    }
}

pub fn channels_from_config(cfg: u8) -> Option<u8> {
    match cfg {
        1..=6 => Some(cfg),
        7 => Some(8),
        _ => None,
    }
}

/// Parse an AudioSpecificConfig from the reader's position. Channel
/// configuration 0 (program config element) is not supported.
pub fn read_asc(r: &mut BitReader) -> Option<AscInfo> {
    let mut aot = object_type(r)?;
    let sample_rate = sampling_rate(r)?;
    let ch = r.bits(4)? as u8;
    if aot == 5 || aot == 29 {
        // explicit SBR / PS: extension rate, then the core object type
        sampling_rate(r)?;
        aot = object_type(r)?;
        if aot == 22 {
            r.bits(4)?;
        }
    }
    let mut frame_samples = 1024;
    if matches!(aot, 1 | 2 | 3 | 4 | 6 | 7 | 17 | 19 | 20 | 21 | 22 | 23) {
        if r.bit()? == 1 {
            frame_samples = 960;
        }
        if r.bit()? == 1 {
            r.bits(14)?; // coreCoderDelay
        }
        let ext = r.bit()?;
        if aot == 6 || aot == 20 {
            r.bits(3)?;
        }
        if ext == 1 {
            if aot == 22 {
                r.bits(16)?;
            }
            if matches!(aot, 17 | 19 | 20 | 23) {
                r.bits(3)?;
            }
            r.bit()?;
        }
    } else {
        return None;
    }
    let channels = channels_from_config(ch)?;
    Some(AscInfo { object_type: aot, sample_rate, channels, frame_samples })
}

/// Read the basic fields of an AudioSpecificConfig.
pub fn parse_asc(d: &[u8]) -> Option<AscInfo> {
    read_asc(&mut BitReader::new(d))
}

/// Copy `nbits` bits starting at bit `start` of `d` into whole bytes.
fn copy_bits(d: &[u8], start: usize, nbits: usize) -> Option<Vec<u8>> {
    let mut r = BitReader::new(d);
    r.skip(start)?;
    let mut out = Vec::with_capacity(nbits.div_ceil(8));
    let mut left = nbits;
    while left > 0 {
        let n = left.min(8) as u32;
        out.push((r.bits(n)? << (8 - n)) as u8);
        left -= n as usize;
    }
    Some(out)
}

fn latm_value(r: &mut BitReader) -> Option<u32> {
    let n = r.bits(2)?;
    r.bits(8 * (n + 1))
}

/// LATM stream state: the StreamMuxConfig persists between frames.
#[derive(Debug, Default, Clone)]
pub struct Latm {
    pub asc: Option<Vec<u8>>,
    pub info: Option<AscInfo>,
    sub_frames: u32,
    configured: bool,
}

/// One LOAS frame found in a byte stream.
pub struct LoasFrame<'a> {
    pub data: &'a [u8],
}

/// Length of the LOAS frame at the start of `d` (sync 0x2B7 + 13-bit length).
pub fn loas_frame_len(d: &[u8]) -> Option<usize> {
    if d.len() < 3 || d[0] != 0x56 || d[1] & 0xe0 != 0xe0 {
        return None;
    }
    let len = (((d[1] & 0x1f) as usize) << 8) | d[2] as usize;
    Some(3 + len)
}

impl Latm {
    fn stream_mux_config(&mut self, r: &mut BitReader, whole: &[u8]) -> Option<()> {
        let version = r.bit()?;
        if version == 1 && r.bit()? == 1 {
            return None; // audioMuxVersionA
        }
        if version == 1 {
            latm_value(r)?;
        }
        let same_framing = r.bit()?;
        let sub_frames = r.bits(6)? + 1;
        let programs = r.bits(4)? + 1;
        let layers = r.bits(3)? + 1;
        if programs != 1 || layers != 1 || same_framing != 1 {
            return None;
        }
        // first layer of the first program: always a fresh config
        let (start, asc_bits) = if version == 0 {
            let start = r.position();
            let info = read_asc(r)?;
            self.info = Some(info);
            (start, r.position() - start)
        } else {
            let len = latm_value(r)? as usize;
            let start = r.position();
            let info = read_asc(r)?;
            self.info = Some(info);
            let used = r.position() - start;
            r.skip(len.checked_sub(used)?)?;
            (start, used)
        };
        self.asc = Some(copy_bits(whole, start, asc_bits)?);
        let frame_length_type = r.bits(3)?;
        if frame_length_type != 0 {
            return None;
        }
        r.bits(8)?; // latmBufferFullness
        if r.bit()? == 1 {
            // otherData
            if version == 1 {
                latm_value(r)?;
            } else {
                loop {
                    let esc = r.bit()?;
                    r.bits(8)?;
                    if esc == 0 {
                        break;
                    }
                }
            }
        }
        if r.bit()? == 1 {
            r.bits(8)?; // CRC
        }
        self.sub_frames = sub_frames;
        self.configured = true;
        Some(())
    }

    /// Raw AAC frames of one LOAS frame (`d` includes the 3-byte sync header).
    pub fn parse_frame(&mut self, d: &[u8]) -> Option<Vec<Vec<u8>>> {
        let body = d.get(3..)?;
        let mut r = BitReader::new(body);
        if r.bit()? == 0 {
            self.stream_mux_config(&mut r, body)?;
        } else if !self.configured {
            return None;
        }
        let mut out = Vec::new();
        for _ in 0..self.sub_frames {
            let mut len = 0usize;
            loop {
                let b = r.bits(8)? as usize;
                len += b;
                if b != 255 {
                    break;
                }
            }
            if len == 0 || len > 8192 {
                return None;
            }
            let start = r.position();
            let frame = copy_bits(body, start, len * 8)?;
            r.skip(len * 8)?;
            out.push(frame);
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adts_roundtrip() {
        // AAC-LC 48 kHz stereo, frame length 100, protection absent
        let hdr = [0xff, 0xf1, 0x4c, 0x80, 0x0c, 0x9f, 0xfc];
        let h = parse_adts(&hdr).unwrap();
        assert_eq!((h.object_type, h.sample_rate, h.channel_config, h.frame_len, h.header_len), (2, 48000, 2, 100, 7));
        let asc = asc_from_adts(&h);
        assert_eq!(asc, vec![0x11, 0x90]);
        let a = parse_asc(&asc).unwrap();
        assert_eq!((a.object_type, a.sample_rate, a.channels, a.frame_samples), (2, 48000, 2, 1024));
    }

    #[test]
    fn asc_with_explicit_sbr() {
        // AOT 5 (SBR), 24 kHz core idx 6, stereo, ext rate idx 3 (48k), AOT 2
        // 00101 0110 0010 0011 00010 0 0 0 -> bits
        let bits = "00101011000100011000100000000000";
        let bytes: Vec<u8> = bits.as_bytes().chunks(8).map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 2).unwrap()).collect();
        let a = parse_asc(&bytes).unwrap();
        assert_eq!((a.object_type, a.sample_rate, a.channels), (2, 24000, 2));
    }

    #[test]
    fn rejects_noise() {
        for n in 0..300usize {
            let data: Vec<u8> = (0..n).map(|i| (i * 29 + n) as u8).collect();
            let _ = parse_adts(&data);
            let _ = parse_asc(&data);
            let _ = Latm::default().parse_frame(&data);
        }
        assert!(parse_adts(&[0xff, 0xf1, 0x4c, 0x80, 0, 0, 0xfc]).is_none());
    }

    #[test]
    fn latm_frame() {
        // Build a LOAS frame: useSameStreamMux=0, StreamMuxConfig v0 with
        // ASC 0x1190 (LC 48k stereo), frameLengthType 0, one 3-byte payload.
        let mut bits = String::new();
        bits += "0"; // useSameStreamMux
        bits += "0"; // audioMuxVersion
        bits += "1"; // allStreamsSameTimeFraming
        bits += "000000"; // numSubFrames
        bits += "0000"; // numProgram
        bits += "000"; // numLayer
        bits += "0001000110010000"; // ASC: 00010 0011 0010 0 0 0
        bits += "000"; // frameLengthType
        bits += "11111111"; // latmBufferFullness
        bits += "0"; // otherDataPresent
        bits += "0"; // crcCheckPresent
        bits += "00000011"; // payload length 3
        bits += "101010101100110011110000";
        while bits.len() % 8 != 0 {
            bits.push('0');
        }
        let body: Vec<u8> = bits.as_bytes().chunks(8).map(|c| u8::from_str_radix(std::str::from_utf8(c).unwrap(), 2).unwrap()).collect();
        let mut frame = vec![0x56, 0xe0 | (body.len() >> 8) as u8, body.len() as u8];
        frame.extend_from_slice(&body);
        assert_eq!(loas_frame_len(&frame), Some(frame.len()));
        let mut l = Latm::default();
        let out = l.parse_frame(&frame).unwrap();
        assert_eq!(out, vec![vec![0xaa, 0xcc, 0xf0]]);
        assert_eq!(l.asc.as_deref(), Some(&[0x11, 0x90][..]));
        assert_eq!(l.info.unwrap().sample_rate, 48000);
    }
}
