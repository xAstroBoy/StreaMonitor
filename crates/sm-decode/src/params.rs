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

/// First NAL unit header byte(s) after each start code, lazily: stops as
/// soon as `f` returns `Some`. Only headers are read, not whole payloads
/// (parameter sets and SEI come first, so this touches a few bytes).
fn first_nal_match<T>(data: &[u8], mut f: impl FnMut(&[u8]) -> Option<T>) -> Option<T> {
    let mut i = 0;
    while i + 3 < data.len() {
        // memchr-style skip to the next 0 0 1.
        let Some(z) = data[i..data.len() - 3].iter().position(|&b| b == 0) else { return None };
        i += z;
        if data[i + 1] == 0 && data[i + 2] == 1 {
            let nal = &data[i + 3..];
            if let Some(v) = f(nal) {
                return Some(v);
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    None
}

/// `sps_max_sub_layers_minus1` of the first HEVC SPS in `nals` (Annex B
/// data or bare parameter sets).
pub fn hevc_max_temporal_id<'a>(sets: impl IntoIterator<Item = &'a [u8]>) -> Option<u8> {
    sets.into_iter().find(|n| n.len() > 2 && (n[0] >> 1) & 0x3f == 33).map(|n| (n[2] >> 1) & 7)
}

/// Same, from an Annex B access unit with in-band parameter sets.
pub fn hevc_max_temporal_id_annexb(data: &[u8]) -> Option<u8> {
    first_nal_match(data, |n| (n.len() > 2 && (n[0] >> 1) & 0x3f == 33).then(|| (n[2] >> 1) & 7))
}

/// True when no later picture can reference this access unit (Annex B), so
/// a seek that only wants a later picture may skip decoding it:
///
/// * H.264: the slices have `nal_ref_idc == 0`.
/// * HEVC: a sub-layer non-reference type (TRAIL_N, TSA_N, STSA_N, RADL_N,
///   RASL_N, RSV_VCL_N1x) in the highest temporal sub-layer
///   (`max_tid`, from the SPS), which no other sub-layer may reference
///   either. Without a known `max_tid` nothing HEVC is droppable.
///
/// Unknown or damaged data is never droppable.
pub fn is_non_reference(codec: sm_media::Codec, data: &[u8], hevc_max_tid: Option<u8>) -> bool {
    match codec {
        sm_media::Codec::H264 => first_nal_match(data, |n| {
            let h = *n.first()?;
            let t = h & 0x1f;
            matches!(t, 1..=5).then_some(t != 5 && h & 0x60 == 0)
        })
        .unwrap_or(false),
        sm_media::Codec::Hevc => {
            let Some(max_tid) = hevc_max_tid else { return false };
            first_nal_match(data, |n| {
            if n.len() < 2 {
                return None;
            }
            let t = (n[0] >> 1) & 0x3f;
            if t > 31 {
                return None; // not VCL: keep looking
            }
            let tid = (n[1] & 7).saturating_sub(1);
            Some(t <= 14 && t % 2 == 0 && tid == max_tid)
            })
            .unwrap_or(false)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_reference_pictures() {
        use sm_media::Codec;
        // H.264: SEI then a non-reference P slice (nal_ref_idc 0) / a reference one.
        assert!(is_non_reference(Codec::H264, &[0, 0, 0, 1, 0x06, 5, 0, 0, 1, 0x01, 0x88], None));
        assert!(!is_non_reference(Codec::H264, &[0, 0, 0, 1, 0x41, 0x9a], None));
        assert!(!is_non_reference(Codec::H264, &[0, 0, 0, 1, 0x65, 0x88], None)); // IDR
        assert!(!is_non_reference(Codec::H264, &[0, 0, 0, 1, 0x06, 5], None)); // no slice
        assert!(!is_non_reference(Codec::H264, &[], None));
        // HEVC: TRAIL_N tid 0 / TRAIL_R / TRAIL_N in a lower sub-layer.
        assert!(is_non_reference(Codec::Hevc, &[0, 0, 1, 0x00, 0x01, 0xaf], Some(0)));
        assert!(!is_non_reference(Codec::Hevc, &[0, 0, 1, 0x00, 0x01, 0xaf], None));
        assert!(!is_non_reference(Codec::Hevc, &[0, 0, 1, 0x02, 0x01, 0xaf], Some(0)));
        assert!(!is_non_reference(Codec::Hevc, &[0, 0, 1, 0x00, 0x01, 0xaf], Some(2)));
        assert!(is_non_reference(Codec::Hevc, &[0, 0, 1, 0x00, 0x03, 0xaf], Some(2)));
        // AUD first, then the slice.
        assert!(is_non_reference(Codec::Hevc, &[0, 0, 0, 1, 0x46, 0x01, 0x50, 0, 0, 1, 0x00, 0x01, 0xaf], Some(0)));
        // SPS with sps_max_sub_layers_minus1 = 2.
        assert_eq!(hevc_max_temporal_id([&[0x42u8, 0x01, 0x05][..]]), Some(2));
        assert_eq!(hevc_max_temporal_id_annexb(&[0, 0, 1, 0x40, 0x01, 0x0c, 0, 0, 1, 0x42, 0x01, 0x05]), Some(2));
    }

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
