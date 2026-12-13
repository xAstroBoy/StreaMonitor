//! H.264 helpers: Annex B splitting, conversion to length-prefixed NAL
//! units, SPS parsing, keyframe detection, avcC building and reading.

use crate::bits::{unescape_rbsp, BitReader};

/// Position of the next `00 00 01` at or after `from`.
pub fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from;
    while i + 2 < data.len() {
        if data[i + 2] > 1 {
            i += 3;
        } else if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            return Some(i);
        } else {
            i += 1;
        }
    }
    None
}

/// NAL units of an Annex B byte stream, without start codes and without
/// trailing zero bytes. Data before the first start code is ignored.
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let Some(mut start) = find_start_code(data, 0) else {
        return out;
    };
    loop {
        let begin = start + 3;
        let next = find_start_code(data, begin);
        let mut end = next.unwrap_or(data.len());
        while end > begin && data[end - 1] == 0 {
            end -= 1;
        }
        if end > begin {
            out.push(&data[begin..end]);
        }
        match next {
            Some(n) => start = n,
            None => break,
        }
    }
    out
}

/// NAL units of a length-prefixed buffer. Stops at the first bad length.
pub fn split_length_prefixed(data: &[u8], len_size: usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    if !(1..=4).contains(&len_size) {
        return out;
    }
    let mut pos = 0usize;
    while pos + len_size <= data.len() {
        let mut n = 0usize;
        for &b in &data[pos..pos + len_size] {
            n = (n << 8) | b as usize;
        }
        pos += len_size;
        if n == 0 {
            continue;
        }
        if pos + n > data.len() {
            break;
        }
        out.push(&data[pos..pos + n]);
        pos += n;
    }
    out
}

/// One access unit, converted.
#[derive(Debug, Default, Clone)]
pub struct AccessUnit {
    /// NAL units with 4-byte lengths. Delimiters and filler are removed.
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub has_vcl: bool,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

fn push_nal(au: &mut AccessUnit, nal: &[u8]) {
    let Some(&h) = nal.first() else { return };
    if h & 0x80 != 0 {
        return; // forbidden_zero_bit: damaged
    }
    match h & 0x1f {
        9 | 12 => return, // access unit delimiter, filler data
        1 => au.has_vcl = true,
        2..=4 => au.has_vcl = true,
        5 => {
            au.has_vcl = true;
            au.keyframe = true;
        }
        6 => {
            if sei_has_recovery_point(nal) {
                au.keyframe = true;
            }
        }
        7 => au.sps.push(nal.to_vec()),
        8 => au.pps.push(nal.to_vec()),
        _ => {}
    }
    au.data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
    au.data.extend_from_slice(nal);
}

/// Convert an Annex B access unit. `data` is empty when no usable NAL unit
/// was found.
pub fn from_annexb(data: &[u8]) -> AccessUnit {
    let mut au = AccessUnit::default();
    for nal in split_annexb(data) {
        push_nal(&mut au, nal);
    }
    au
}

fn classify(au: &mut AccessUnit, nal: &[u8]) {
    let Some(&h) = nal.first() else { return };
    if h & 0x80 != 0 {
        return;
    }
    match h & 0x1f {
        1..=4 => au.has_vcl = true,
        5 => {
            au.has_vcl = true;
            au.keyframe = true;
        }
        6 => {
            if sei_has_recovery_point(nal) {
                au.keyframe = true;
            }
        }
        7 => au.sps.push(nal.to_vec()),
        8 => au.pps.push(nal.to_vec()),
        _ => {}
    }
}

/// Inspect a length-prefixed access unit (fMP4) without changing it.
pub fn scan_length_prefixed(data: &[u8], len_size: usize) -> AccessUnit {
    let mut au = AccessUnit::default();
    for nal in split_length_prefixed(data, len_size) {
        classify(&mut au, nal);
    }
    au
}

/// Inspect an Annex B access unit without copying it (`data` stays empty).
pub fn scan_annexb(data: &[u8]) -> AccessUnit {
    let mut au = AccessUnit::default();
    for nal in split_annexb(data) {
        classify(&mut au, nal);
    }
    au
}

/// Does this SEI NAL carry a recovery point message (payload type 6)?
pub fn sei_has_recovery_point(nal: &[u8]) -> bool {
    let mut i = 1usize;
    // Messages: payloadType (0xFF*n + b), payloadSize likewise, payload.
    for _ in 0..16 {
        let mut ty = 0usize;
        loop {
            let Some(&b) = nal.get(i) else { return false };
            i += 1;
            ty += b as usize;
            if b != 0xff {
                break;
            }
        }
        let mut size = 0usize;
        loop {
            let Some(&b) = nal.get(i) else { return false };
            i += 1;
            size += b as usize;
            if b != 0xff {
                break;
            }
        }
        if ty == 6 {
            return true;
        }
        i = match i.checked_add(size) {
            Some(v) if v < nal.len() => v,
            _ => return false,
        };
        // Stop at rbsp trailing bits.
        if nal.get(i) == Some(&0x80) {
            return false;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpsInfo {
    pub width: u32,
    pub height: u32,
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    /// Aspect ratio and colour description of the VUI, when present.
    pub vui: Option<Vui>,
}

/// The parts of the H.264 VUI a container carries.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Vui {
    /// Sample aspect ratio (width, height).
    pub sar: Option<(u32, u32)>,
    pub full_range: Option<bool>,
    /// colour_primaries, transfer_characteristics, matrix_coefficients
    /// (ISO/IEC 23091-2 code points).
    pub colour: Option<(u8, u8, u8)>,
}

/// Table E-1 sample aspect ratios.
const SAR_TABLE: [(u32, u32); 17] =
    [(0, 0), (1, 1), (12, 11), (10, 11), (16, 11), (40, 33), (24, 11), (20, 11), (32, 11), (80, 33), (18, 11), (15, 11), (64, 33), (160, 99), (4, 3), (3, 2), (2, 1)];

fn parse_vui(r: &mut BitReader) -> Option<Vui> {
    let mut v = Vui::default();
    if r.bit()? == 1 {
        let idc = r.bits(8)?;
        if idc == 255 {
            let (w, h) = (r.bits(16)?, r.bits(16)?);
            if w > 0 && h > 0 {
                v.sar = Some((w, h));
            }
        } else if let Some(&s) = SAR_TABLE.get(idc as usize).filter(|s| s.0 > 0) {
            v.sar = Some(s);
        }
    }
    if r.bit()? == 1 {
        r.bit()?; // overscan_appropriate
    }
    if r.bit()? == 1 {
        r.bits(3)?; // video_format
        v.full_range = Some(r.bit()? == 1);
        if r.bit()? == 1 {
            v.colour = Some((r.bits(8)? as u8, r.bits(8)? as u8, r.bits(8)? as u8));
        }
    }
    Some(v)
}

fn skip_scaling_list(r: &mut BitReader, size: usize) -> Option<()> {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            let delta = r.se()?;
            next = (last + delta + 256).rem_euclid(256);
        }
        if next != 0 {
            last = next;
        }
    }
    Some(())
}

/// Parse the SPS NAL unit (with its header byte) up to the cropping window.
pub fn parse_sps(nal: &[u8]) -> Option<SpsInfo> {
    if nal.len() < 5 || nal[0] & 0x1f != 7 {
        return None;
    }
    let rbsp = unescape_rbsp(&nal[1..]);
    let mut r = BitReader::new(&rbsp);
    let profile_idc = r.bits(8)? as u8;
    let constraint_flags = r.bits(8)? as u8;
    let level_idc = r.bits(8)? as u8;
    r.ue()?; // sps id
    let (mut cfi, mut bdl, mut bdc) = (1u32, 8u32, 8u32);
    if matches!(profile_idc, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135) {
        cfi = r.ue()?;
        if cfi > 3 {
            return None;
        }
        if cfi == 3 {
            r.bit()?;
        }
        bdl = r.ue()?.checked_add(8)?;
        bdc = r.ue()?.checked_add(8)?;
        if bdl > 14 || bdc > 14 {
            return None;
        }
        r.bit()?; // qpprime_y_zero_transform_bypass
        if r.bit()? == 1 {
            for i in 0..(if cfi != 3 { 8 } else { 12 }) {
                if r.bit()? == 1 {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }
    r.ue()?; // log2_max_frame_num_minus4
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
        2 => {}
        _ => return None,
    }
    r.ue()?; // max_num_ref_frames
    r.bit()?; // gaps_in_frame_num_value_allowed
    let w_mbs = r.ue()?.checked_add(1)?;
    let h_map = r.ue()?.checked_add(1)?;
    let frame_mbs_only = r.bit()?;
    if frame_mbs_only == 0 {
        r.bit()?; // mb_adaptive_frame_field
    }
    r.bit()?; // direct_8x8_inference
    let (mut cl, mut cr, mut ct, mut cb) = (0u32, 0u32, 0u32, 0u32);
    if r.bit()? == 1 {
        cl = r.ue()?;
        cr = r.ue()?;
        ct = r.ue()?;
        cb = r.ue()?;
    }
    let (sub_w, sub_h) = match cfi {
        0 => (1u32, 1u32),
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let crop_x = sub_w;
    let crop_y = sub_h * (2 - frame_mbs_only);
    let width = (w_mbs.checked_mul(16)?).checked_sub(cl.checked_add(cr)?.checked_mul(crop_x)?)?;
    let height = (h_map.checked_mul(16)?.checked_mul(2 - frame_mbs_only)?).checked_sub(ct.checked_add(cb)?.checked_mul(crop_y)?)?;
    if !(16..=16384).contains(&width) || !(16..=16384).contains(&height) {
        return None;
    }
    // a truncated VUI only loses the VUI
    let vui = if r.bit() == Some(1) { parse_vui(&mut r) } else { None };
    Some(SpsInfo { width, height, profile_idc, constraint_flags, level_idc, chroma_format_idc: cfi, bit_depth_luma: bdl, bit_depth_chroma: bdc, vui })
}

/// Build an avcC record (NAL length size 4) from in-band parameter sets.
pub fn build_avcc(sps: &[Vec<u8>], pps: &[Vec<u8>]) -> Option<Vec<u8>> {
    let first = sps.first()?;
    let info = parse_sps(first)?;
    if pps.is_empty() {
        return None;
    }
    let mut v = vec![1, info.profile_idc, info.constraint_flags, info.level_idc, 0xff, 0xe0 | (sps.len().min(31) as u8)];
    for s in sps.iter().take(31) {
        v.extend_from_slice(&(s.len() as u16).to_be_bytes());
        v.extend_from_slice(s);
    }
    v.push(pps.len().min(255) as u8);
    for p in pps.iter().take(255) {
        v.extend_from_slice(&(p.len() as u16).to_be_bytes());
        v.extend_from_slice(p);
    }
    if !matches!(info.profile_idc, 66 | 77 | 88) {
        v.push(0xfc | info.chroma_format_idc as u8);
        v.push(0xf8 | (info.bit_depth_luma - 8) as u8);
        v.push(0xf8 | (info.bit_depth_chroma - 8) as u8);
        v.push(0);
    }
    Some(v)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvccInfo {
    pub nal_length_size: u8,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

pub fn parse_avcc(avcc: &[u8]) -> Option<AvccInfo> {
    if avcc.len() < 7 || avcc[0] != 1 {
        return None;
    }
    let nal_length_size = (avcc[4] & 3) + 1;
    let mut pos = 5usize;
    let n_sps = (avcc[pos] & 0x1f) as usize;
    pos += 1;
    let mut sps = Vec::new();
    for _ in 0..n_sps {
        let len = u16::from_be_bytes([*avcc.get(pos)?, *avcc.get(pos + 1)?]) as usize;
        pos += 2;
        sps.push(avcc.get(pos..pos + len)?.to_vec());
        pos += len;
    }
    let n_pps = *avcc.get(pos)? as usize;
    pos += 1;
    let mut pps = Vec::new();
    for _ in 0..n_pps {
        let len = u16::from_be_bytes([*avcc.get(pos)?, *avcc.get(pos + 1)?]) as usize;
        pos += 2;
        pps.push(avcc.get(pos..pos + len)?.to_vec());
        pos += len;
    }
    Some(AvccInfo { nal_length_size, sps, pps })
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1280x720 High profile SPS from x264.
    const SPS: [u8; 28] = [
        0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19, 0x60, 0x00, 0x00,
    ];

    #[test]
    fn sps_dimensions() {
        let i = parse_sps(&SPS[..26]).unwrap();
        assert_eq!((i.width, i.height), (1280, 720));
        assert_eq!(i.profile_idc, 100);
    }

    #[test]
    fn matches_h264_reader() {
        use h264_reader::nal::sps::SeqParameterSet;
        use h264_reader::rbsp::{decode_nal, BitReader as Br};
        let rbsp = decode_nal(&SPS[..26]).unwrap();
        let theirs = SeqParameterSet::from_bits(Br::new(&rbsp[..])).unwrap();
        let (w, h) = theirs.pixel_dimensions().unwrap();
        let mine = parse_sps(&SPS[..26]).unwrap();
        assert_eq!((w, h), (mine.width, mine.height));
    }

    #[test]
    fn annexb_roundtrip() {
        let mut au = vec![0, 0, 0, 1, 9, 0xf0];
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(&SPS[..26]);
        au.extend_from_slice(&[0, 0, 1, 8, 0xee, 0x3c, 0x80]);
        au.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x84, 0, 0]);
        let a = from_annexb(&au);
        assert!(a.keyframe && a.has_vcl);
        assert_eq!(a.sps.len(), 1);
        assert_eq!(a.pps.len(), 1);
        let nals = split_length_prefixed(&a.data, 4);
        assert_eq!(nals.len(), 4 - 1); // sps, pps, idr (AUD dropped)
        assert_eq!(nals[2], &[0x65, 0x88, 0x84]);
        let avcc = build_avcc(&a.sps, &a.pps).unwrap();
        let back = parse_avcc(&avcc).unwrap();
        assert_eq!(back.sps[0], SPS[..26].to_vec());
        assert_eq!(back.nal_length_size, 4);
    }

    #[test]
    fn garbage_never_panics() {
        for n in 0..300usize {
            let data: Vec<u8> = (0..n).map(|i| (i * 37 + n * 11) as u8).collect();
            let _ = from_annexb(&data);
            let _ = parse_sps(&data);
            let _ = parse_avcc(&data);
            let _ = scan_length_prefixed(&data, 4);
        }
    }
}
