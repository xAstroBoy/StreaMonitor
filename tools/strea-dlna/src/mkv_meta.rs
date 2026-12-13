//! Minimal EBML/Matroska header reader (port of MkvMeta.cs).
//! Reads: EBML header -> Segment -> SeekHead -> Info/Tracks/Attachments.
//! Typical cost: 2-4 reads of 64 KB, independent of the file size.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};

/// What we learn from a Matroska file's header without reading the video.
#[derive(Debug, Clone, PartialEq)]
pub struct MkvInfo {
    pub width: i32,
    pub height: i32,
    /// Segment Info Duration x TimecodeScale
    pub duration_sec: f64,
    /// Matroska StereoMode: 0 mono, 1 SBS (left first), 2 TB (right first), 3 TB (left first), 11 SBS (right first)...
    pub stereo_mode: i32,
    /// 0 rect, 1 equirect, 2 cubemap, 3 mesh
    pub projection_type: i32,
    /// equirect ProjectionPrivate (0.32 fixed point)
    pub bound_left: u32,
    pub bound_right: u32,
    pub bound_top: u32,
    pub bound_bottom: u32,
    pub has_projection_bounds: bool,
    /// absolute file offset of the cover attachment payload
    pub cover_offset: i64,
    pub cover_size: i64,
    pub cover_mime: Option<String>,
}

impl Default for MkvInfo {
    fn default() -> Self {
        MkvInfo {
            width: 0,
            height: 0,
            duration_sec: 0.0,
            stereo_mode: -1,
            projection_type: -1,
            bound_left: 0,
            bound_right: 0,
            bound_top: 0,
            bound_bottom: 0,
            has_projection_bounds: false,
            cover_offset: -1,
            cover_size: 0,
            cover_mime: None,
        }
    }
}

impl std::fmt::Display for MkvInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{} stereo={} proj={}", self.width, self.height, self.stereo_mode, self.projection_type)?;
        if self.has_projection_bounds {
            write!(f, " bounds(L{:08X} R{:08X})", self.bound_left, self.bound_right)?;
        }
        if self.cover_offset >= 0 {
            write!(f, " cover={} {}B@{}", self.cover_mime.as_deref().unwrap_or(""), self.cover_size, self.cover_offset)
        } else {
            write!(f, " no-cover")
        }
    }
}

const ID_EBML: u32 = 0x1A45DFA3;
const ID_SEGMENT: u32 = 0x18538067;
const ID_SEEKHEAD: u32 = 0x114D9B74;
const ID_SEEK: u32 = 0x4DBB;
const ID_SEEKID: u32 = 0x53AB;
const ID_SEEKPOS: u32 = 0x53AC;
const ID_TRACKS: u32 = 0x1654AE6B;
const ID_TRACKENTRY: u32 = 0xAE;
const ID_TRACKTYPE: u32 = 0x83;
const ID_VIDEO: u32 = 0xE0;
const ID_PIXW: u32 = 0xB0;
const ID_PIXH: u32 = 0xBA;
const ID_STEREO: u32 = 0x53B8;
const ID_PROJECTION: u32 = 0x7670;
const ID_PROJTYPE: u32 = 0x7671;
const ID_PROJPRIVATE: u32 = 0x7672;
const ID_ATTACHMENTS: u32 = 0x1941A469;
const ID_ATTACHEDFILE: u32 = 0x61A7;
const ID_FILENAME: u32 = 0x466E;
const ID_FILEMIME: u32 = 0x4660;
const ID_FILEDATA: u32 = 0x465C;
const ID_CLUSTER: u32 = 0x1F43B675;
const ID_INFO: u32 = 0x1549A966;
const ID_TIMECODESCALE: u32 = 0x2AD7B1;
const ID_DURATION: u32 = 0x4489;

const UNKNOWN_SIZE: i64 = i64::MAX / 4;

/// Reads up to `count` bytes at `offset` (short reads at EOF are fine).
pub type RangeReader<'a> = dyn FnMut(u64, usize) -> io::Result<Vec<u8>> + 'a;

/// Range reader over a local file. Opened with shared read/write so a file that
/// is still being recorded can be inspected. An optional deadline bounds the
/// total time spent (a slow/network file must never hang a Browse).
pub fn file_ranges(path: &str, deadline: Option<std::time::Instant>) -> impl FnMut(u64, usize) -> io::Result<Vec<u8>> {
    let path = path.to_string();
    move |off, count| {
        if let Some(d) = deadline {
            if std::time::Instant::now() > d {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "mkv header read timed out"));
            }
        }
        let mut f = std::fs::File::open(&path)?;
        f.seek(SeekFrom::Start(off))?;
        let mut buf = vec![0u8; count];
        let mut n = 0;
        while n < count {
            let r = f.read(&mut buf[n..])?;
            if r == 0 {
                break;
            }
            n += r;
        }
        buf.truncate(n);
        Ok(buf)
    }
}

/// Parse the header. `Ok(None)` when the data is not a Matroska file.
pub fn read(reader: &mut RangeReader) -> io::Result<Option<MkvInfo>> {
    const CHUNK: usize = 64 * 1024;
    let head = reader(0, CHUNK)?;
    let mut p = 0usize;
    if read_id(&head, &mut p) != ID_EBML {
        return Ok(None);
    }
    let ebml_size = read_size(&head, &mut p);
    if ebml_size < 0 {
        return Ok(None);
    }
    p = p.saturating_add(ebml_size as usize); // skip EBML header body
    if read_id(&head, &mut p) != ID_SEGMENT {
        return Ok(None);
    }
    read_size(&head, &mut p);
    let seg_data = p as u64; // SeekPosition values are relative to this

    let mut info = MkvInfo::default();
    let mut seeks: HashMap<u32, u64> = HashMap::new();
    // Walk top-level elements in the first chunk until the first Cluster
    while p + 12 < head.len() {
        let elem_start = p;
        let id = read_id(&head, &mut p);
        let size = read_size(&head, &mut p);
        if id == 0 || size < 0 {
            break;
        }
        let end = (p as i64).saturating_add(size);
        let fits = end <= head.len() as i64;
        if id == ID_SEEKHEAD && fits {
            parse_seek_head(&head, p, end as usize, &mut seeks);
        } else if id == ID_INFO && fits {
            parse_info(&head, p, end as usize, &mut info);
        } else if id == ID_TRACKS && fits {
            parse_tracks(&head, p, end as usize, &mut info);
        } else if id == ID_ATTACHMENTS {
            parse_attachments(&head, elem_start, 0, &mut info);
        } else if id == ID_CLUSTER {
            break;
        }
        if !fits {
            break;
        }
        p = end as usize;
    }

    // Tracks / Attachments that live outside the first chunk (e.g. after Cues) via SeekHead
    if info.width == 0 {
        if let Some(&tpos) = seeks.get(&ID_TRACKS) {
            let buf = reader(seg_data + tpos, CHUNK)?;
            let mut q = 0usize;
            read_id(&buf, &mut q);
            let sz = read_size(&buf, &mut q);
            if sz >= 0 {
                let end = (q as i64).saturating_add(sz).min(buf.len() as i64) as usize;
                parse_tracks(&buf, q, end, &mut info);
            }
        }
    }
    if info.cover_offset < 0 {
        if let Some(&apos) = seeks.get(&ID_ATTACHMENTS) {
            let abs = seg_data + apos;
            let buf = reader(abs, 4096)?;
            parse_attachments(&buf, 0, abs, &mut info);
        }
    }
    Ok(Some(info))
}

/// Read the cover attachment located by [`read`].
pub fn read_cover(reader: &mut RangeReader, info: &MkvInfo) -> io::Result<Option<Vec<u8>>> {
    if info.cover_offset < 0 || info.cover_size <= 0 || info.cover_size > 16 * 1024 * 1024 {
        return Ok(None);
    }
    Ok(Some(reader(info.cover_offset as u64, info.cover_size as usize)?))
}

/// Walk an Attachments element that starts at `buf[p]`; `base_off` is the file
/// offset of `buf[0]`. Only the small header part of each AttachedFile needs to be in buf.
fn parse_attachments(buf: &[u8], mut p: usize, base_off: u64, info: &mut MkvInfo) {
    if read_id(buf, &mut p) != ID_ATTACHMENTS {
        return;
    }
    let size = read_size(buf, &mut p);
    if size < 0 {
        return;
    }
    let end = (p as i64).saturating_add(size).min(buf.len() as i64);
    while (p as i64) < end - 8 {
        let id = read_id(buf, &mut p);
        let sz = read_size(buf, &mut p);
        if id == 0 || sz < 0 {
            break;
        }
        if id != ID_ATTACHEDFILE {
            p = p.saturating_add(sz as usize);
            continue;
        }
        let file_end = (p as i64).saturating_add(sz);
        let (mut name, mut mime): (Option<String>, Option<String>) = (None, None);
        let (mut data_off, mut data_size) = (-1i64, 0i64);
        while (p as i64) < file_end && p + 8 < buf.len() {
            let cid = read_id(buf, &mut p);
            let csz = read_size(buf, &mut p);
            if cid == 0 || csz < 0 {
                break;
            }
            if cid == ID_FILENAME {
                name = Some(str_at(buf, p, csz));
            } else if cid == ID_FILEMIME {
                mime = Some(str_at(buf, p, csz));
            } else if cid == ID_FILEDATA {
                data_off = base_off as i64 + p as i64;
                data_size = csz;
            }
            p = p.saturating_add(csz as usize);
        }
        let n = name.as_deref().unwrap_or("");
        let nl = n.to_lowercase();
        let is_image = mime.as_deref().unwrap_or("").starts_with("image/") || nl.ends_with(".jpg") || nl.ends_with(".png");
        if data_off >= 0 && is_image && (info.cover_offset < 0 || nl.starts_with("cover")) {
            info.cover_offset = data_off;
            info.cover_size = data_size;
            info.cover_mime = Some(mime.unwrap_or_else(|| "image/jpeg".into()));
        }
        if file_end >= buf.len() as i64 {
            break;
        }
        p = file_end as usize;
    }
}

fn parse_info(b: &[u8], mut p: usize, end: usize, info: &mut MkvInfo) {
    let mut scale: u64 = 1_000_000;
    let mut dur = 0f64;
    while p < end {
        let id = read_id(b, &mut p);
        let sz = read_size(b, &mut p);
        if id == 0 || sz < 0 {
            break;
        }
        if id == ID_TIMECODESCALE {
            scale = uint(b, p, sz);
        } else if id == ID_DURATION {
            if sz == 4 {
                if let Some(v) = be32(b, p) {
                    dur = f32::from_bits(v) as f64;
                }
            } else if sz == 8 && p + 8 <= b.len() {
                dur = f64::from_bits(uint(b, p, 8));
            }
        }
        p = p.saturating_add(sz as usize);
    }
    info.duration_sec = dur * scale as f64 / 1e9;
}

fn parse_seek_head(b: &[u8], mut p: usize, end: usize, seeks: &mut HashMap<u32, u64>) {
    while p < end {
        let id = read_id(b, &mut p);
        let sz = read_size(b, &mut p);
        if id == 0 || sz < 0 {
            break;
        }
        let e = p.saturating_add(sz as usize);
        if id == ID_SEEK {
            let mut target = 0u32;
            let mut pos: Option<u64> = None;
            while p < e {
                let cid = read_id(b, &mut p);
                let csz = read_size(b, &mut p);
                if cid == 0 || csz < 0 {
                    break;
                }
                if cid == ID_SEEKID {
                    target = uint(b, p, csz) as u32;
                } else if cid == ID_SEEKPOS {
                    pos = Some(uint(b, p, csz));
                }
                p = p.saturating_add(csz as usize);
            }
            if let (true, Some(pos)) = (target != 0, pos) {
                seeks.insert(target, pos);
            }
        }
        p = e;
    }
}

fn parse_tracks(b: &[u8], mut p: usize, end: usize, info: &mut MkvInfo) {
    while p < end {
        let id = read_id(b, &mut p);
        let sz = read_size(b, &mut p);
        if id == 0 || sz < 0 {
            break;
        }
        let e = end.min(p.saturating_add(sz as usize));
        if id == ID_TRACKENTRY {
            let mut ttype: i64 = -1;
            let mut video: Option<(usize, usize)> = None;
            let mut q = p;
            while q < e {
                let cid = read_id(b, &mut q);
                let csz = read_size(b, &mut q);
                if cid == 0 || csz < 0 {
                    break;
                }
                if cid == ID_TRACKTYPE {
                    ttype = uint(b, q, csz) as i64;
                } else if cid == ID_VIDEO {
                    video = Some((q, q.saturating_add(csz as usize).min(b.len())));
                }
                q = q.saturating_add(csz as usize);
            }
            if let (1, Some((vs, ve)), 0) = (ttype, video, info.width) {
                parse_video(b, vs, ve, info);
            }
        }
        p = e;
    }
}

fn parse_video(b: &[u8], mut p: usize, end: usize, info: &mut MkvInfo) {
    while p < end {
        let id = read_id(b, &mut p);
        let sz = read_size(b, &mut p);
        if id == 0 || sz < 0 {
            break;
        }
        match id {
            ID_PIXW => info.width = uint(b, p, sz) as i32,
            ID_PIXH => info.height = uint(b, p, sz) as i32,
            ID_STEREO => info.stereo_mode = uint(b, p, sz) as i32,
            ID_PROJECTION => {
                let mut q = p;
                let e = p.saturating_add(sz as usize);
                while q < e {
                    let cid = read_id(b, &mut q);
                    let csz = read_size(b, &mut q);
                    if cid == 0 || csz < 0 {
                        break;
                    }
                    if cid == ID_PROJTYPE {
                        info.projection_type = uint(b, q, csz) as i32;
                    } else if cid == ID_PROJPRIVATE && csz >= 20 {
                        // equirect: version/flags(4) then top, bottom, left, right (uint32 BE, 0.32 fixed)
                        if let (Some(t), Some(bo), Some(l), Some(r)) = (be32(b, q + 4), be32(b, q + 8), be32(b, q + 12), be32(b, q + 16)) {
                            info.bound_top = t;
                            info.bound_bottom = bo;
                            info.bound_left = l;
                            info.bound_right = r;
                            info.has_projection_bounds = true;
                        }
                    }
                    q = q.saturating_add(csz as usize);
                }
            }
            _ => {}
        }
        p = p.saturating_add(sz as usize);
    }
}

// ── EBML primitives ────────────────────────────────────────────

/// Element id (marker bits kept); 0 when unreadable.
fn read_id(b: &[u8], p: &mut usize) -> u32 {
    if *p >= b.len() {
        return 0;
    }
    let first = b[*p];
    let len = if first >= 0x80 {
        1
    } else if first >= 0x40 {
        2
    } else if first >= 0x20 {
        3
    } else if first >= 0x10 {
        4
    } else {
        0
    };
    if len == 0 || *p + len > b.len() {
        return 0;
    }
    let mut v = 0u32;
    for i in 0..len {
        v = (v << 8) | b[*p + i] as u32;
    }
    *p += len;
    v
}

/// Element data size; -1 when unreadable, a huge value for "unknown size".
fn read_size(b: &[u8], p: &mut usize) -> i64 {
    if *p >= b.len() {
        return -1;
    }
    let first = b[*p];
    let mut len = 1usize;
    let mut mask: u8 = 0x80;
    while len <= 8 && (first & mask) == 0 {
        len += 1;
        mask >>= 1;
    }
    if len > 8 || *p + len > b.len() {
        return -1;
    }
    let low = mask.wrapping_sub(1);
    let mut v = (first & low) as i64;
    let mut all_ones = (first & low) == low;
    for i in 1..len {
        v = (v << 8) | b[*p + i] as i64;
        all_ones &= b[*p + i] == 0xFF;
    }
    *p += len;
    if all_ones {
        UNKNOWN_SIZE // "unknown size" (live/unfinished segment)
    } else {
        v
    }
}

fn uint(b: &[u8], p: usize, sz: i64) -> u64 {
    let mut v = 0u64;
    let mut i = 0usize;
    while (i as i64) < sz && p + i < b.len() {
        v = (v << 8) | b[p + i] as u64;
        i += 1;
    }
    v
}

fn be32(b: &[u8], p: usize) -> Option<u32> {
    let s = b.get(p..p + 4)?;
    Some(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

fn str_at(b: &[u8], p: usize, sz: i64) -> String {
    if p >= b.len() {
        return String::new();
    }
    let n = (sz.max(0) as usize).min(b.len() - p);
    String::from_utf8_lossy(&b[p..p + n]).trim_end_matches('\0').to_string()
}

/// Synthetic-EBML builders shared by the tests of this crate.
#[cfg(test)]
pub mod testutil {
    pub fn id_bytes(id: u32) -> Vec<u8> {
        let b = id.to_be_bytes();
        let skip = b.iter().take_while(|x| **x == 0).count();
        b[skip..].to_vec()
    }

    /// Element with a 1-, 2- or 4-byte size as needed.
    pub fn el(id: u32, data: &[u8]) -> Vec<u8> {
        let mut o = id_bytes(id);
        let n = data.len();
        if n < 127 {
            o.push(0x80 | n as u8);
        } else if n < 16383 {
            o.push(0x40 | (n >> 8) as u8);
            o.push(n as u8);
        } else {
            o.push(0x10 | (n >> 24) as u8);
            o.push((n >> 16) as u8);
            o.push((n >> 8) as u8);
            o.push(n as u8);
        }
        o.extend_from_slice(data);
        o
    }

    pub fn uint_el(id: u32, v: u64) -> Vec<u8> {
        let b = v.to_be_bytes();
        let skip = b.iter().take_while(|x| **x == 0).count().min(7);
        el(id, &b[skip..])
    }

    /// EBML header + Segment (unknown size) start.
    pub fn file_start() -> Vec<u8> {
        let mut o = el(0x1A45DFA3, &el(0x4282, b"matroska"));
        o.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        o
    }
}

#[cfg(test)]
mod tests {
    use super::testutil::*;
    use super::*;

    fn mem_reader(data: Vec<u8>) -> impl FnMut(u64, usize) -> io::Result<Vec<u8>> {
        move |off, count| {
            let s = (off as usize).min(data.len());
            let e = (s + count).min(data.len());
            Ok(data[s..e].to_vec())
        }
    }

    fn video_track(w: u64, h: u64, extra: &[u8]) -> Vec<u8> {
        let mut video = uint_el(ID_PIXW, w);
        video.extend(uint_el(ID_PIXH, h));
        video.extend_from_slice(extra);
        let mut entry = uint_el(0xD7, 1);
        entry.extend(uint_el(ID_TRACKTYPE, 1));
        entry.extend(el(ID_VIDEO, &video));
        el(ID_TRACKENTRY, &entry)
    }

    fn info_el(scale: u64, dur: f32) -> Vec<u8> {
        let mut i = uint_el(ID_TIMECODESCALE, scale);
        i.extend(el(ID_DURATION, &dur.to_be_bytes()));
        el(ID_INFO, &i)
    }

    #[test]
    fn primitives() {
        let mut p = 0;
        assert_eq!(read_id(&[0x1A, 0x45, 0xDF, 0xA3], &mut p), ID_EBML);
        assert_eq!(p, 4);
        p = 0;
        assert_eq!(read_id(&[0x05], &mut p), 0);
        p = 0;
        assert_eq!(read_size(&[0x85], &mut p), 5);
        p = 0;
        assert_eq!(read_size(&[0x41, 0x00], &mut p), 256);
        p = 0;
        assert_eq!(read_size(&[0xFF], &mut p), UNKNOWN_SIZE);
        p = 0;
        assert_eq!(read_size(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], &mut p), UNKNOWN_SIZE);
        p = 0;
        assert_eq!(read_size(&[0x00, 1, 2, 3, 4, 5, 6, 7, 8], &mut p), -1);
    }

    #[test]
    fn not_matroska() {
        let mut r = mem_reader(b"\x00\x00\x00\x18ftypmp42 garbage".to_vec());
        assert_eq!(read(&mut r).unwrap(), None);
    }

    #[test]
    fn plain_2d_with_duration() {
        let mut f = file_start();
        f.extend(info_el(1_000_000, 90_500.0));
        // an audio track first: must be ignored
        let mut audio = uint_el(0xD7, 2);
        audio.extend(uint_el(ID_TRACKTYPE, 2));
        let mut tracks = el(ID_TRACKENTRY, &audio);
        tracks.extend(video_track(1920, 1080, &[]));
        f.extend(el(ID_TRACKS, &tracks));
        f.extend(el(ID_CLUSTER, &[0u8; 64]));
        let info = read(&mut mem_reader(f)).unwrap().unwrap();
        assert_eq!((info.width, info.height), (1920, 1080));
        assert!((info.duration_sec - 90.5).abs() < 1e-6);
        assert_eq!(info.stereo_mode, -1);
        assert_eq!(info.projection_type, -1);
        assert_eq!(info.cover_offset, -1);
        assert_eq!(info.to_string(), "1920x1080 stereo=-1 proj=-1 no-cover");
    }

    #[test]
    fn vr_stereo_projection_bounds() {
        let mut private = vec![0u8; 4];
        for v in [0u32, 0, 0x4000_0000, 0x4000_0000] {
            private.extend_from_slice(&v.to_be_bytes()); // top, bottom, left, right
        }
        let mut proj = uint_el(ID_PROJTYPE, 1);
        proj.extend(el(ID_PROJPRIVATE, &private));
        let mut extra = uint_el(ID_STEREO, 1);
        extra.extend(el(ID_PROJECTION, &proj));
        let mut f = file_start();
        f.extend(el(ID_TRACKS, &video_track(5760, 2880, &extra)));
        f.extend(el(ID_CLUSTER, &[0u8; 64]));
        let info = read(&mut mem_reader(f)).unwrap().unwrap();
        assert_eq!(info.stereo_mode, 1);
        assert_eq!(info.projection_type, 1);
        assert!(info.has_projection_bounds);
        assert_eq!((info.bound_left, info.bound_right), (0x4000_0000, 0x4000_0000));
        assert_eq!((info.bound_top, info.bound_bottom), (0, 0));
    }

    fn attached(name: &str, mime: &str, data: &[u8]) -> Vec<u8> {
        let mut a = el(ID_FILENAME, name.as_bytes());
        a.extend(el(ID_FILEMIME, mime.as_bytes()));
        a.extend(el(ID_FILEDATA, data));
        el(ID_ATTACHEDFILE, &a)
    }

    #[test]
    fn cover_in_first_chunk_prefers_cover_name() {
        let jpg1 = [0xFF, 0xD8, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1];
        let jpg2 = [0xFF, 0xD8, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2];
        let mut atts = attached("font.ttf", "application/x-font", &[9u8; 20]);
        atts.extend(attached("thumb.jpg", "image/jpeg", &jpg1));
        atts.extend(attached("cover.jpg", "image/jpeg", &jpg2));
        let mut f = file_start();
        f.extend(el(ID_TRACKS, &video_track(640, 360, &[])));
        f.extend(el(ID_ATTACHMENTS, &atts));
        f.extend(el(ID_CLUSTER, &[0u8; 64]));
        let mut r = mem_reader(f.clone());
        let info = read(&mut r).unwrap().unwrap();
        assert_eq!(info.cover_size, jpg2.len() as i64);
        assert_eq!(info.cover_mime.as_deref(), Some("image/jpeg"));
        let off = info.cover_offset as usize;
        assert_eq!(&f[off..off + jpg2.len()], &jpg2);
        assert_eq!(read_cover(&mut r, &info).unwrap().unwrap(), jpg2);
    }

    #[test]
    fn tracks_and_attachments_via_seekhead() {
        // layout: [start][SeekHead][Cluster 70KB][Tracks][Attachments]
        let jpg = [0xFF, 0xD8, 7, 7, 7, 7, 7, 7, 7, 7, 7, 7];
        let tracks = el(ID_TRACKS, &video_track(3840, 2160, &[]));
        let atts = el(ID_ATTACHMENTS, &attached("cover.jpg", "image/jpeg", &jpg));
        let cluster = el(ID_CLUSTER, &vec![0u8; 70_000]);
        let seek = |id: u32, pos: u64| {
            let mut s = el(ID_SEEKID, &id.to_be_bytes());
            s.extend(el(ID_SEEKPOS, &pos.to_be_bytes()));
            el(ID_SEEK, &s)
        };
        // SeekHead length is position-independent (fixed 8-byte positions)
        let sh_len = el(ID_SEEKHEAD, &[seek(ID_TRACKS, 0), seek(ID_ATTACHMENTS, 0)].concat()).len() as u64;
        let tpos = sh_len + cluster.len() as u64;
        let apos = tpos + tracks.len() as u64;
        let mut f = file_start();
        f.extend(el(ID_SEEKHEAD, &[seek(ID_TRACKS, tpos), seek(ID_ATTACHMENTS, apos)].concat()));
        f.extend(cluster);
        f.extend(tracks);
        f.extend(atts);
        let info = read(&mut mem_reader(f.clone())).unwrap().unwrap();
        assert_eq!((info.width, info.height), (3840, 2160));
        let off = info.cover_offset as usize;
        assert_eq!(&f[off..off + jpg.len()], &jpg);
    }

    #[test]
    fn truncated_garbage_does_not_panic() {
        let mut f = file_start();
        f.extend(el(ID_TRACKS, &video_track(1280, 720, &[])));
        for cut in 0..f.len() {
            let _ = read(&mut mem_reader(f[..cut].to_vec()));
        }
        let mut junk = file_start();
        junk.extend((0..4096u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8));
        let _ = read(&mut mem_reader(junk));
    }
}
