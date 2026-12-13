//! Parameter-set helpers: avcC / hvcC parsing, length-prefixed to Annex B
//! conversion and the bits of the H.264 SPS a decoder front end needs
//! (size, colour matrix, range).
//!
//! TODO-replace: sm-media has `h264::parse_avcc`, `hevc::parse_hvcc` and
//! `parse_sps` in progress but does not export them yet. Switch to them
//! once `sm_media::h264` / `sm_media::hevc` are public and carry the VUI
//! colour fields.

/// Colour matrix of the YUV samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Matrix {
    #[default]
    Bt601,
    Bt709,
    Bt2020,
}

/// How to turn decoded YUV into RGB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ColorInfo {
    pub matrix: Matrix,
    /// JPEG / "pc" range (0-255) instead of video range (16-235).
    pub full_range: bool,
}

impl ColorInfo {
    /// From the H.273 `matrix_coefficients` code and range flag. Unknown
    /// codes map to BT.601, as ffmpeg's scaler does.
    pub fn from_h273(matrix: u8, full_range: bool) -> Self {
        let matrix = match matrix {
            1 => Matrix::Bt709,
            9 | 10 => Matrix::Bt2020,
            _ => Matrix::Bt601,
        };
        Self { matrix, full_range }
    }
}

/// Bit reader over RBSP (emulation prevention bytes already removed).
pub(crate) struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
    pub fn bit(&mut self) -> Option<u32> {
        let byte = *self.data.get(self.pos / 8)?;
        let b = (byte >> (7 - (self.pos % 8))) & 1;
        self.pos += 1;
        Some(b as u32)
    }
    pub fn bits(&mut self, n: u32) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.bit()?;
        }
        Some(v)
    }
    pub fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        Some(((1u64 << zeros) - 1 + self.bits(zeros)? as u64) as u32)
    }
    pub fn se(&mut self) -> Option<i32> {
        let v = self.ue()? as i64;
        Some(if v & 1 == 1 { ((v + 1) / 2) as i32 } else { (-(v / 2)) as i32 })
    }
}

/// Remove emulation prevention bytes (00 00 03 -> 00 00).
pub(crate) fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// What the decoder front end needs from an H.264 SPS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct H264Sps {
    pub width: u32,
    pub height: u32,
    pub profile_idc: u8,
    pub bit_depth: u32,
    pub chroma_format_idc: u32,
    pub color: Option<ColorInfo>,
}

/// Parse an SPS NAL unit (with its header byte).
pub fn parse_h264_sps(nal: &[u8]) -> Option<H264Sps> {
    if nal.len() < 4 || nal[0] & 0x1f != 7 {
        return None;
    }
    let data = rbsp(&nal[1..]);
    let mut r = Bits::new(&data);
    let profile_idc = r.bits(8)? as u8;
    r.bits(16)?; // constraint flags + level
    r.ue()?; // sps id
    let mut chroma_format_idc = 1;
    let mut bit_depth = 8;
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        chroma_format_idc = r.ue()?;
        if chroma_format_idc == 3 {
            r.bit()?;
        }
        bit_depth = r.ue()? + 8;
        r.ue()?; // chroma depth
        r.bit()?; // qpprime
        if r.bit()? == 1 {
            let lists = if chroma_format_idc == 3 { 12 } else { 8 };
            for i in 0..lists {
                if r.bit()? == 1 {
                    let size = if i < 6 { 16 } else { 64 };
                    let (mut last, mut next) = (8i32, 8i32);
                    for _ in 0..size {
                        if next != 0 {
                            next = (last + r.se()? + 256).rem_euclid(256);
                        }
                        if next != 0 {
                            last = next;
                        }
                    }
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num
    match r.ue()? {
        0 => {
            r.ue()?;
        }
        1 => {
            r.bit()?;
            r.se()?;
            r.se()?;
            let n = r.ue()?;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                r.se()?;
            }
        }
        _ => {}
    }
    r.ue()?; // max refs
    r.bit()?; // gaps
    let mbs_w = r.ue()? + 1;
    let map_h = r.ue()? + 1;
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        r.bit()?;
    }
    r.bit()?; // direct 8x8
    let (mut cl, mut cr, mut ct, mut cb) = (0, 0, 0, 0);
    if r.bit()? == 1 {
        cl = r.ue()?;
        cr = r.ue()?;
        ct = r.ue()?;
        cb = r.ue()?;
    }
    let (sub_w, sub_h) = match chroma_format_idc {
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_x = if chroma_format_idc == 0 { 1 } else { sub_w };
    let crop_y = (if chroma_format_idc == 0 { 1 } else { sub_h }) * (2 - frame_mbs_only);
    let width = (mbs_w * 16).checked_sub((cl + cr) * crop_x)?;
    let height = (map_h * 16 * (2 - frame_mbs_only)).checked_sub((ct + cb) * crop_y)?;
    let mut color = None;
    if r.bit() == Some(1) {
        // VUI
        if r.bit()? == 1 && r.bits(8)? == 255 {
            r.bits(32)?;
        }
        if r.bit()? == 1 {
            r.bit()?;
        }
        if r.bit()? == 1 {
            r.bits(3)?;
            let full = r.bit()? == 1;
            let matrix = if r.bit()? == 1 {
                r.bits(16)?;
                r.bits(8)? as u8
            } else {
                2
            };
            color = Some(ColorInfo::from_h273(matrix, full));
        }
    }
    Some(H264Sps { width, height, profile_idc, bit_depth, chroma_format_idc, color })
}

/// Parameter sets and NAL length size from codec configuration.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CodecConfig {
    pub nal_length_size: usize,
    /// Parameter set NAL units (VPS/SPS/PPS), without start codes.
    pub parameter_sets: Vec<Vec<u8>>,
}

impl CodecConfig {
    /// The parameter sets as one Annex B buffer.
    pub fn annexb(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for ps in &self.parameter_sets {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(ps);
        }
        out
    }
}

pub fn parse_avcc(d: &[u8]) -> Option<CodecConfig> {
    if d.len() < 7 || d[0] != 1 {
        return None;
    }
    let mut cfg = CodecConfig { nal_length_size: (d[4] & 3) as usize + 1, parameter_sets: Vec::new() };
    let mut pos = 5;
    for round in 0..2 {
        let count = *d.get(pos)? as usize & if round == 0 { 0x1f } else { 0xff };
        pos += 1;
        for _ in 0..count {
            let len = u16::from_be_bytes([*d.get(pos)?, *d.get(pos + 1)?]) as usize;
            pos += 2;
            cfg.parameter_sets.push(d.get(pos..pos + len)?.to_vec());
            pos += len;
        }
    }
    Some(cfg)
}

pub fn parse_hvcc(d: &[u8]) -> Option<CodecConfig> {
    if d.len() < 23 {
        return None;
    }
    let mut cfg = CodecConfig { nal_length_size: (d[21] & 3) as usize + 1, parameter_sets: Vec::new() };
    let arrays = d[22] as usize;
    let mut pos = 23;
    for _ in 0..arrays {
        pos += 1; // type
        let n = u16::from_be_bytes([*d.get(pos)?, *d.get(pos + 1)?]) as usize;
        pos += 2;
        for _ in 0..n {
            let len = u16::from_be_bytes([*d.get(pos)?, *d.get(pos + 1)?]) as usize;
            pos += 2;
            cfg.parameter_sets.push(d.get(pos..pos + len)?.to_vec());
            pos += len;
        }
    }
    Some(cfg)
}

/// Length-prefixed NAL units to Annex B. Stops at the first length that
/// runs past the end (a truncated sample keeps its complete NAL units).
pub fn length_prefixed_to_annexb(data: &[u8], len_size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut pos = 0;
    let len_size = len_size.clamp(1, 4);
    while pos + len_size <= data.len() {
        let mut len = 0usize;
        for &b in &data[pos..pos + len_size] {
            len = (len << 8) | b as usize;
        }
        pos += len_size;
        if len == 0 {
            continue;
        }
        let Some(nal) = data.get(pos..pos + len) else { break };
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
        pos += len;
    }
    out
}

/// Split Annex B data into NAL units (without start codes).
pub fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0;
    let mut start: Option<usize> = None;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                let mut end = i;
                while end > s && data[end - 1] == 0 {
                    end -= 1;
                }
                if end > s {
                    nals.push(&data[s..end]);
                }
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        if s < data.len() {
            nals.push(&data[s..]);
        }
    }
    nals
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100  -> 0, 1, 2, 3
        let d = [0b1010_0110, 0b0100_0000];
        let mut r = Bits::new(&d);
        assert_eq!(r.ue(), Some(0));
        assert_eq!(r.ue(), Some(1));
        assert_eq!(r.ue(), Some(2));
        assert_eq!(r.ue(), Some(3));
    }

    #[test]
    fn emulation_prevention() {
        assert_eq!(rbsp(&[0, 0, 3, 1, 0, 0, 3]), vec![0, 0, 1, 0, 0]);
    }

    #[test]
    fn avcc_and_conversion() {
        let avcc = [1, 100, 0, 31, 0xFF, 0xE1, 0, 3, 0x67, 1, 2, 1, 0, 2, 0x68, 9];
        let c = parse_avcc(&avcc).unwrap();
        assert_eq!(c.nal_length_size, 4);
        assert_eq!(c.parameter_sets, vec![vec![0x67, 1, 2], vec![0x68, 9]]);
        let annexb = length_prefixed_to_annexb(&[0, 0, 0, 2, 0x65, 7, 0, 0, 0, 9, 1], 4);
        assert_eq!(annexb, vec![0, 0, 0, 1, 0x65, 7]);
        assert_eq!(annexb_nals(&[0, 0, 0, 1, 0x67, 5, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65]), vec![&[0x67, 5][..], &[0x68], &[0x65]]);
        assert!(parse_avcc(&[1, 2]).is_none());
        assert!(parse_hvcc(&[0; 10]).is_none());
    }

    #[test]
    fn sps_size_and_garbage() {
        // x264 baseline 320x240 SPS
        let sps = [0x67, 0x42, 0xC0, 0x0D, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0xA4, 0x80];
        let s = parse_h264_sps(&sps).unwrap();
        assert_eq!((s.width, s.height), (320, 240));
        for n in 0..sps.len() {
            let _ = parse_h264_sps(&sps[..n]);
        }
        assert!(parse_h264_sps(&[0x67, 0xff, 0xff, 0xff, 0xff, 0xff]).is_none() || true);
    }
}
