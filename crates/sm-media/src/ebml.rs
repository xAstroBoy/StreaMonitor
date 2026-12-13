//! EBML primitives and the Matroska element ids used here.

pub const EBML: u32 = 0x1A45_DFA3;
pub const EBML_VERSION: u32 = 0x4286;
pub const EBML_READ_VERSION: u32 = 0x42F7;
pub const EBML_MAX_ID_LENGTH: u32 = 0x42F2;
pub const EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
pub const DOC_TYPE: u32 = 0x4282;
pub const DOC_TYPE_VERSION: u32 = 0x4287;
pub const DOC_TYPE_READ_VERSION: u32 = 0x4285;

pub const SEGMENT: u32 = 0x1853_8067;
pub const SEEK_HEAD: u32 = 0x114D_9B74;
pub const SEEK: u32 = 0x4DBB;
pub const SEEK_ID: u32 = 0x53AB;
pub const SEEK_POSITION: u32 = 0x53AC;
pub const VOID: u32 = 0xEC;
pub const CRC32: u32 = 0xBF;

pub const INFO: u32 = 0x1549_A966;
pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
pub const DURATION: u32 = 0x4489;
pub const MUXING_APP: u32 = 0x4D80;
pub const WRITING_APP: u32 = 0x5741;
pub const SEGMENT_UID: u32 = 0x73A4;
pub const DATE_UTC: u32 = 0x4461;
pub const TITLE: u32 = 0x7BA9;
pub const NAME: u32 = 0x536E;
pub const PROJECTION: u32 = 0x7670;
pub const PROJECTION_TYPE: u32 = 0x7671;
pub const PROJECTION_PRIVATE: u32 = 0x7672;

pub const TRACKS: u32 = 0x1654_AE6B;
pub const TRACK_ENTRY: u32 = 0xAE;
pub const TRACK_NUMBER: u32 = 0xD7;
pub const TRACK_UID: u32 = 0x73C5;
pub const TRACK_TYPE: u32 = 0x83;
pub const FLAG_LACING: u32 = 0x9C;
pub const CODEC_ID: u32 = 0x86;
pub const CODEC_PRIVATE: u32 = 0x63A2;
pub const CODEC_DELAY: u32 = 0x56AA;
pub const SEEK_PRE_ROLL: u32 = 0x56BB;
pub const DEFAULT_DURATION: u32 = 0x23_E383;
pub const LANGUAGE: u32 = 0x22_B59C;
pub const VIDEO: u32 = 0xE0;
pub const PIXEL_WIDTH: u32 = 0xB0;
pub const PIXEL_HEIGHT: u32 = 0xBA;
pub const STEREO_MODE: u32 = 0x53B8;
pub const AUDIO: u32 = 0xE1;
pub const SAMPLING_FREQUENCY: u32 = 0xB5;
pub const CHANNELS: u32 = 0x9F;

pub const CLUSTER: u32 = 0x1F43_B675;
pub const TIMESTAMP: u32 = 0xE7;
pub const SIMPLE_BLOCK: u32 = 0xA3;
pub const BLOCK_GROUP: u32 = 0xA0;
pub const BLOCK: u32 = 0xA1;
pub const BLOCK_DURATION: u32 = 0x9B;
pub const REFERENCE_BLOCK: u32 = 0xFB;

pub const CUES: u32 = 0x1C53_BB6B;
pub const CUE_POINT: u32 = 0xBB;
pub const CUE_TIME: u32 = 0xB3;
pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
pub const CUE_TRACK: u32 = 0xF7;
pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
pub const CUE_RELATIVE_POSITION: u32 = 0xF0;

pub const TAGS: u32 = 0x1254_C367;
pub const TAG: u32 = 0x7373;
pub const TARGETS: u32 = 0x63C0;
pub const SIMPLE_TAG: u32 = 0x67C8;
pub const TAG_NAME: u32 = 0x45A3;
pub const TAG_STRING: u32 = 0x4487;

pub const CHAPTERS: u32 = 0x1043_A770;
pub const ATTACHMENTS: u32 = 0x1941_A469;

/// Size value meaning "unknown" in an 8-byte size field.
pub const UNKNOWN_SIZE_8: [u8; 8] = [0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff];

/// Is `id` a top-level (segment child) element?
pub fn is_level1(id: u32) -> bool {
    matches!(id, SEEK_HEAD | INFO | TRACKS | CLUSTER | CUES | TAGS | CHAPTERS | ATTACHMENTS | VOID)
}

// ── Writing ──────────────────────────────────────────────────────────

pub fn put_id(buf: &mut Vec<u8>, id: u32) {
    let bytes = id.to_be_bytes();
    let skip = bytes.iter().take_while(|b| **b == 0).count().min(3);
    buf.extend_from_slice(&bytes[skip..]);
}

/// Minimal-length size.
pub fn put_size(buf: &mut Vec<u8>, size: u64) {
    let mut len = 1usize;
    while len < 8 && size >= (1u64 << (7 * len)) - 1 {
        len += 1;
    }
    put_size_n(buf, size, len);
}

/// Size in exactly `len` bytes (1..=8).
pub fn put_size_n(buf: &mut Vec<u8>, size: u64, len: usize) {
    let len = len.clamp(1, 8);
    let v = size | (1u64 << (7 * len));
    buf.extend_from_slice(&v.to_be_bytes()[8 - len..]);
}

pub fn put_uint(buf: &mut Vec<u8>, id: u32, v: u64) {
    put_id(buf, id);
    let bytes = v.to_be_bytes();
    let skip = bytes.iter().take_while(|b| **b == 0).count().min(7);
    put_size(buf, (8 - skip) as u64);
    buf.extend_from_slice(&bytes[skip..]);
}

pub fn put_float(buf: &mut Vec<u8>, id: u32, v: f64) {
    put_id(buf, id);
    put_size(buf, 8);
    buf.extend_from_slice(&v.to_be_bytes());
}

pub fn put_bytes(buf: &mut Vec<u8>, id: u32, v: &[u8]) {
    put_id(buf, id);
    put_size(buf, v.len() as u64);
    buf.extend_from_slice(v);
}

pub fn put_master(buf: &mut Vec<u8>, id: u32, body: &[u8]) {
    put_bytes(buf, id, body);
}

/// A Void element of exactly `total` bytes (>= 2).
pub fn void(total: usize) -> Vec<u8> {
    let mut v = vec![0xEC];
    if total < 2 {
        return Vec::new();
    }
    // size field: 1 byte up to 126 body bytes, else 8 bytes
    if total - 2 <= 126 {
        put_size_n(&mut v, (total - 2) as u64, 1);
    } else {
        put_size_n(&mut v, (total - 9) as u64, 8);
    }
    v.resize(total, 0);
    v
}

// ── Reading ──────────────────────────────────────────────────────────

/// Element id at the start of `d`: (id, length).
pub fn read_id(d: &[u8]) -> Option<(u32, usize)> {
    let first = *d.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 {
        return None;
    }
    let mut id = 0u32;
    for b in d.get(..len)? {
        id = (id << 8) | *b as u32;
    }
    Some((id, len))
}

/// Size vint at the start of `d`: (value, length); `None` value = unknown.
pub fn read_size(d: &[u8]) -> Option<(Option<u64>, usize)> {
    let first = *d.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut v = (first as u64) & ((1u64 << (8 - len)) - 1);
    for b in d.get(1..len)? {
        v = (v << 8) | *b as u64;
    }
    let all_ones = (1u64 << (7 * len)) - 1;
    Some((if v == all_ones { None } else { Some(v) }, len))
}

/// Element header at the start of `d`: (id, size, header length).
pub fn read_header(d: &[u8]) -> Option<(u32, Option<u64>, usize)> {
    let (id, il) = read_id(d)?;
    let (size, sl) = read_size(d.get(il..)?)?;
    Some((id, size, il + sl))
}

pub fn read_uint(d: &[u8]) -> u64 {
    d.iter().take(8).fold(0u64, |a, b| (a << 8) | *b as u64)
}

pub fn read_int(d: &[u8]) -> i64 {
    if d.is_empty() {
        return 0;
    }
    let n = d.len().min(8);
    let v = read_uint(&d[..n]);
    let shift = 64 - 8 * n as u32;
    ((v << shift) as i64) >> shift
}

pub fn read_float(d: &[u8]) -> Option<f64> {
    match d.len() {
        4 => Some(f32::from_be_bytes(d.try_into().ok()?) as f64),
        8 => Some(f64::from_be_bytes(d.try_into().ok()?)),
        _ => None,
    }
}

/// Children of a master element body as (id, body, offset of the child
/// in `d`). Stops at the first damaged or truncated child.
pub fn children(d: &[u8]) -> impl Iterator<Item = (u32, &[u8], usize)> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let (id, size, hl) = read_header(d.get(pos..)?)?;
        let size = size? as usize;
        let start = pos;
        let body = d.get(pos + hl..(pos + hl).checked_add(size)?)?;
        pos += hl + size;
        Some((id, body, start))
    })
}

/// Like [`children`], but the last child may be cut short: its body is
/// whatever part of it is in `d`.
pub fn children_partial(d: &[u8]) -> impl Iterator<Item = (u32, &[u8], usize)> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let (id, size, hl) = read_header(d.get(pos..)?)?;
        let start = pos;
        let body_start = pos + hl;
        let body_end = match size {
            Some(s) => body_start.saturating_add(s as usize).min(d.len()),
            None => d.len(),
        };
        let body = d.get(body_start..body_end)?;
        pos = body_end;
        Some((id, body, start))
    })
}

/// Read a lacing size vint (EBML lacing uses the same coding as sizes).
pub fn read_vint(d: &[u8]) -> Option<(u64, usize)> {
    let first = *d.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut v = (first as u64) & ((1u64 << (8 - len)) - 1);
    for b in d.get(1..len)? {
        v = (v << 8) | *b as u64;
    }
    Some((v, len))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips() {
        for v in [0u64, 1, 126, 127, 128, 16382, 16383, 1 << 30, (1 << 56) - 2] {
            let mut b = Vec::new();
            put_size(&mut b, v);
            assert_eq!(read_size(&b), Some((Some(v), b.len())), "{v}");
        }
        assert_eq!(read_size(&UNKNOWN_SIZE_8), Some((None, 8)));
        let mut b = Vec::new();
        put_id(&mut b, CLUSTER);
        assert_eq!(read_id(&b), Some((CLUSTER, 4)));
        let mut b = Vec::new();
        put_uint(&mut b, TIMESTAMP, 300);
        assert_eq!(read_header(&b), Some((TIMESTAMP, Some(2), 2)));
        assert_eq!(read_uint(&b[2..]), 300);
        assert_eq!(read_int(&[0xff, 0xfe]), -2);
        for n in [2usize, 3, 100, 128, 129, 130, 1000] {
            let v = void(n);
            assert_eq!(v.len(), n);
            let (id, size, hl) = read_header(&v).unwrap();
            assert_eq!((id, hl as u64 + size.unwrap()), (VOID, n as u64));
        }
    }
}
