//! HEVC helpers: access unit conversion, SPS parsing, IRAP detection and
//! hvcC building/reading.

use crate::bits::{unescape_rbsp, BitReader};
use crate::h264::{split_annexb, split_length_prefixed};

#[derive(Debug, Default, Clone)]
pub struct AccessUnit {
    pub data: Vec<u8>,
    pub keyframe: bool,
    pub has_vcl: bool,
    pub vps: Vec<Vec<u8>>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

pub fn nal_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|b| (b >> 1) & 0x3f)
}

fn classify(au: &mut AccessUnit, nal: &[u8]) -> bool {
    if nal.len() < 2 || nal[0] & 0x80 != 0 {
        return false;
    }
    let ty = (nal[0] >> 1) & 0x3f;
    match ty {
        0..=31 => {
            au.has_vcl = true;
            // Only the first layer's IRAP pictures are random access points.
            if (16..=23).contains(&ty) && nal[0] & 1 == 0 && nal[1] >> 3 == 0 {
                au.keyframe = true;
            }
        }
        32 => au.vps.push(nal.to_vec()),
        33 => au.sps.push(nal.to_vec()),
        34 => au.pps.push(nal.to_vec()),
        35 | 38 => return false, // access unit delimiter, filler data
        _ => {}
    }
    true
}

pub fn from_annexb(data: &[u8]) -> AccessUnit {
    let mut au = AccessUnit::default();
    for nal in split_annexb(data) {
        if classify(&mut au, nal) {
            au.data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            au.data.extend_from_slice(nal);
        }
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

pub fn scan_length_prefixed(data: &[u8], len_size: usize) -> AccessUnit {
    let mut au = AccessUnit::default();
    for nal in split_length_prefixed(data, len_size) {
        classify(&mut au, nal);
    }
    au
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpsInfo {
    pub width: u32,
    pub height: u32,
    pub chroma_format_idc: u32,
    pub bit_depth_luma: u32,
    pub bit_depth_chroma: u32,
    pub max_sub_layers: u8,
    pub temporal_id_nesting: bool,
    /// profile_space(2) tier(1) profile_idc(5)
    pub profile_byte: u8,
    pub compat_flags: u32,
    pub constraint_flags: [u8; 6],
    pub level_idc: u8,
}

/// Parse an SPS NAL unit (with its 2-byte header).
pub fn parse_sps(nal: &[u8]) -> Option<SpsInfo> {
    if nal.len() < 6 || (nal[0] >> 1) & 0x3f != 33 {
        return None;
    }
    let rbsp = unescape_rbsp(&nal[2..]);
    let mut r = BitReader::new(&rbsp);
    r.bits(4)?; // vps id
    let max_sub_layers_minus1 = r.bits(3)?;
    let nesting = r.bit()? == 1;
    // profile_tier_level
    let profile_byte = r.bits(8)? as u8;
    let compat_flags = r.bits(32)?;
    let mut constraint_flags = [0u8; 6];
    for c in constraint_flags.iter_mut() {
        *c = r.bits(8)? as u8;
    }
    let level_idc = r.bits(8)? as u8;
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    for i in 0..max_sub_layers_minus1 as usize {
        sub_profile[i] = r.bit()? == 1;
        sub_level[i] = r.bit()? == 1;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in max_sub_layers_minus1..8 {
            r.skip(2)?;
        }
    }
    for i in 0..max_sub_layers_minus1 as usize {
        if sub_profile[i] {
            r.skip(88)?;
        }
        if sub_level[i] {
            r.skip(8)?;
        }
    }
    r.ue()?; // sps id
    let cfi = r.ue()?;
    if cfi > 3 {
        return None;
    }
    if cfi == 3 {
        r.bit()?;
    }
    let w = r.ue()?;
    let h = r.ue()?;
    let (mut cl, mut cr, mut ct, mut cb) = (0u32, 0u32, 0u32, 0u32);
    if r.bit()? == 1 {
        cl = r.ue()?;
        cr = r.ue()?;
        ct = r.ue()?;
        cb = r.ue()?;
    }
    let bdl = r.ue()?.checked_add(8)?;
    let bdc = r.ue()?.checked_add(8)?;
    if bdl > 16 || bdc > 16 {
        return None;
    }
    let (sw, sh) = match cfi {
        1 => (2u32, 2u32),
        2 => (2, 1),
        _ => (1, 1),
    };
    let width = w.checked_sub(cl.checked_add(cr)?.checked_mul(sw)?)?;
    let height = h.checked_sub(ct.checked_add(cb)?.checked_mul(sh)?)?;
    if !(16..=16384).contains(&width) || !(16..=16384).contains(&height) {
        return None;
    }
    Some(SpsInfo {
        width,
        height,
        chroma_format_idc: cfi,
        bit_depth_luma: bdl,
        bit_depth_chroma: bdc,
        max_sub_layers: max_sub_layers_minus1 as u8 + 1,
        temporal_id_nesting: nesting,
        profile_byte,
        compat_flags,
        constraint_flags,
        level_idc,
    })
}

/// Build an hvcC record (NAL length size 4).
pub fn build_hvcc(vps: &[Vec<u8>], sps: &[Vec<u8>], pps: &[Vec<u8>]) -> Option<Vec<u8>> {
    let info = parse_sps(sps.first()?)?;
    if vps.is_empty() || pps.is_empty() {
        return None;
    }
    let mut v = vec![1, info.profile_byte];
    v.extend_from_slice(&info.compat_flags.to_be_bytes());
    v.extend_from_slice(&info.constraint_flags);
    v.push(info.level_idc);
    v.extend_from_slice(&0xf000u16.to_be_bytes()); // min_spatial_segmentation
    v.push(0xfc); // parallelismType
    v.push(0xfc | info.chroma_format_idc as u8);
    v.push(0xf8 | (info.bit_depth_luma - 8).min(7) as u8);
    v.push(0xf8 | (info.bit_depth_chroma - 8).min(7) as u8);
    v.extend_from_slice(&0u16.to_be_bytes()); // avgFrameRate
    v.push(((info.max_sub_layers.min(7)) << 3) | ((info.temporal_id_nesting as u8) << 2) | 3);
    v.push(3);
    for (ty, list) in [(32u8, vps), (33, sps), (34, pps)] {
        v.push(0x80 | ty);
        v.extend_from_slice(&(list.len().min(255) as u16).to_be_bytes());
        for n in list.iter().take(255) {
            v.extend_from_slice(&(n.len() as u16).to_be_bytes());
            v.extend_from_slice(n);
        }
    }
    Some(v)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HvccInfo {
    pub nal_length_size: u8,
    pub vps: Vec<Vec<u8>>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

pub fn parse_hvcc(d: &[u8]) -> Option<HvccInfo> {
    if d.len() < 23 || d[0] != 1 {
        return None;
    }
    let nal_length_size = (d[21] & 3) + 1;
    let n_arrays = d[22] as usize;
    let mut pos = 23usize;
    let mut out = HvccInfo { nal_length_size, vps: vec![], sps: vec![], pps: vec![] };
    for _ in 0..n_arrays {
        let ty = d.get(pos)? & 0x3f;
        let count = u16::from_be_bytes([*d.get(pos + 1)?, *d.get(pos + 2)?]) as usize;
        pos += 3;
        for _ in 0..count {
            let len = u16::from_be_bytes([*d.get(pos)?, *d.get(pos + 1)?]) as usize;
            pos += 2;
            let nal = d.get(pos..pos + len)?.to_vec();
            pos += len;
            match ty {
                32 => out.vps.push(nal),
                33 => out.sps.push(nal),
                34 => out.pps.push(nal),
                _ => {}
            }
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn garbage_never_panics() {
        for n in 0..300usize {
            let data: Vec<u8> = (0..n).map(|i| (i * 53 + n * 7) as u8).collect();
            let _ = from_annexb(&data);
            let _ = parse_sps(&data);
            let _ = parse_hvcc(&data);
            let _ = scan_length_prefixed(&data, 4);
        }
    }

    #[test]
    fn irap_detection() {
        // IDR_W_RADL = 19 -> header byte 0x26 0x01
        let au = from_annexb(&[0, 0, 1, 0x26, 0x01, 0xaf, 0x08]);
        assert!(au.keyframe && au.has_vcl);
        let au = from_annexb(&[0, 0, 1, 0x02, 0x01, 0xaf, 0x08]); // TRAIL_R
        assert!(!au.keyframe && au.has_vcl);
    }
}
