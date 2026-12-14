//! Live-recording header surgery (port of `MkvLiveHeader` in Program.cs).
//!
//! While a recording is being written, Segment/Info may have no Duration but
//! reserve Void padding (recordings made by older versions; the current muxer
//! writes the Duration and a SeekHead + Void, which gets a Cues entry added). We rewrite Info in place (same total byte size, so no
//! later offset moves): Duration(float32, TimecodeScale units) + the original
//! non-void children + leftover Void. We also turn the reserved Void after the
//! Segment header into a SeekHead pointing at a *virtual* Cues element, generated
//! on demand from the clusters recorded so far.

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{Arc, LazyLock, Mutex};

/// Advertised size of a live stream (1 TB).
pub const LIVE_TOTAL: u64 = 1 << 40;
/// Virtual offset of the live stream's Cues (last GB).
pub const CUES_AT: u64 = LIVE_TOTAL - (1 << 30);

const ID_EBML: u32 = 0x1A45DFA3;
const ID_SEGMENT: u32 = 0x18538067;
const ID_SEEKHEAD: u32 = 0x114D9B74;
const ID_CLUSTER: u32 = 0x1F43B675;
const ID_INFO: u32 = 0x1549A966;
const ID_TRACKS: u32 = 0x1654AE6B;
const ID_VOID: u32 = 0xEC;

fn id(b: &[u8], n: usize, i: &mut usize) -> Option<u32> {
    if *i >= n {
        return None;
    }
    let f = b[*i];
    let len = if f >= 0x80 {
        1
    } else if f >= 0x40 {
        2
    } else if f >= 0x20 {
        3
    } else if f >= 0x10 {
        4
    } else {
        0
    };
    if len == 0 || *i + len > n {
        return None;
    }
    let mut v = 0u32;
    for k in 0..len {
        v = (v << 8) | b[*i + k] as u32;
    }
    *i += len;
    Some(v)
}

/// Data size; `-1` = unknown (live Segment).
fn size(b: &[u8], n: usize, i: &mut usize) -> Option<i64> {
    if *i >= n {
        return None;
    }
    let mut len = 1usize;
    let mut mask: u32 = 0x80;
    while len <= 8 && (b[*i] as u32 & mask) == 0 {
        mask >>= 1;
        len += 1;
    }
    if len > 8 || *i + len > n {
        return None;
    }
    let low = mask - 1;
    let mut v = (b[*i] as u32 & low) as i64;
    let mut ones = v == low as i64;
    for k in 1..len {
        v = (v << 8) | b[*i + k] as i64;
        if b[*i + k] != 0xFF {
            ones = false;
        }
    }
    *i += len;
    Some(if ones { -1 } else { v })
}

/// Skip EBML header + Segment header; returns the offset of the Segment data.
fn segment_start(b: &[u8], n: usize) -> Option<usize> {
    let mut i = 0usize;
    if id(b, n, &mut i)? != ID_EBML {
        return None;
    }
    let sz = size(b, n, &mut i)?;
    if sz < 0 {
        return None;
    }
    i = i.checked_add(sz as usize)?;
    if id(b, n, &mut i)? != ID_SEGMENT {
        return None;
    }
    size(b, n, &mut i)?;
    Some(i)
}

/// A live recording has no Cues, so the player seeks by reading linearly (stalls).
/// Turn the reserved Void after the Segment header into a SeekHead pointing at a
/// virtual Cues element at [`CUES_AT`]; the player fetches it on the first seek and
/// [`build_cues`] answers with an index of every cluster recorded so far.
pub fn patch_seek_head(b: &mut [u8], n: usize) {
    let n = n.min(b.len());
    let _ = patch_seek_head_inner(b, n);
}

fn patch_seek_head_inner(b: &mut [u8], n: usize) -> Option<()> {
    let seg_start = segment_start(b, n)?;
    let mut i = seg_start;
    while i + 8 < n {
        let es = i;
        let eid = id(b, n, &mut i)?;
        let sz = size(b, n, &mut i)?;
        if sz < 0 {
            return None;
        }
        if eid == ID_CLUSTER {
            return None;
        }
        if eid == ID_SEEKHEAD {
            // StreaMonitor's own muxer writes a SeekHead (Info, Tracks) plus
            // reserved Void while recording: add the Cues entry to it
            return extend_seek_head(b, n, seg_start, es, i, i.checked_add(sz as usize)?);
        }
        i = i.checked_add(sz as usize)?;
        if eid != ID_VOID || i > n {
            continue;
        }
        let len = (i - es) as i64; // whole Void element
        const BODY: i64 = 21; // one Seek entry
        let size_len: i64 = if len - 5 - BODY == 1 { 2 } else { 1 }; // never leave a 1-byte gap
        let fill = len - 4 - size_len - BODY;
        if fill < 0 || fill == 1 {
            continue;
        }
        let mut o: Vec<u8> = Vec::with_capacity(len as usize);
        o.extend_from_slice(&[0x11, 0x4D, 0x9B, 0x74]);
        if size_len == 1 {
            o.push(0x80 | BODY as u8);
        } else {
            o.push(0x40);
            o.push(BODY as u8);
        }
        o.extend_from_slice(&[0x4D, 0xBB, 0x80 | 18, 0x53, 0xAB, 0x84, 0x1C, 0x53, 0xBB, 0x6B, 0x53, 0xAC, 0x88]);
        let rel = CUES_AT as i64 - seg_start as i64;
        o.extend_from_slice(&rel.to_be_bytes());
        if fill >= 2 && fill - 2 <= 126 {
            o.push(0xEC);
            o.push(0x80 | (fill - 2) as u8);
            o.resize(o.len() + (fill - 2) as usize, 0);
        } else if fill > 128 {
            o.push(0xEC);
            o.push((0x40 | ((fill - 3) >> 8)) as u8);
            o.push((fill - 3) as u8);
            o.resize(o.len() + (fill - 3) as usize, 0);
        }
        if o.len() as i64 == len {
            b[es..es + o.len()].copy_from_slice(&o);
        }
        return Some(());
    }
    None
}

/// EBML size `v` in exactly `len` bytes.
fn put_size(o: &mut Vec<u8>, v: u64, len: usize) {
    let marked = v | (1u64 << (7 * len));
    o.extend_from_slice(&marked.to_be_bytes()[8 - len..]);
}

/// An existing SeekHead (`es..de`, children from `ds`) without a Cues entry,
/// followed by a Void: rewrite both in the same bytes with a Cues Seek added.
/// Leaves everything alone if a Cues entry exists or the Void is too small.
fn extend_seek_head(b: &mut [u8], n: usize, seg_start: usize, es: usize, ds: usize, de: usize) -> Option<()> {
    if de > n || b[ds..de].windows(4).any(|w| w == [0x1C, 0x53, 0xBB, 0x6B]) {
        return None;
    }
    let mut i = de;
    if id(b, n, &mut i)? != ID_VOID {
        return None;
    }
    let vsz = size(b, n, &mut i)?;
    if vsz < 0 {
        return None;
    }
    let end = i.checked_add(vsz as usize)?;
    if end > n {
        return None;
    }
    let mut body = b[ds..de].to_vec();
    body.extend_from_slice(&[0x4D, 0xBB, 0x80 | 18, 0x53, 0xAB, 0x84, 0x1C, 0x53, 0xBB, 0x6B, 0x53, 0xAC, 0x88]);
    body.extend_from_slice(&(CUES_AT - seg_start as u64).to_be_bytes());
    let total = end - es;
    let min_len = (1..=8).find(|l| (body.len() as u64) < (1u64 << (7 * l)) - 1)?;
    for size_len in min_len..=8 {
        let used = 4 + size_len + body.len();
        let fill = total.checked_sub(used)?;
        if fill == 1 {
            continue; // no 1-byte Void: use a longer size field instead
        }
        let mut o = Vec::with_capacity(total);
        o.extend_from_slice(&[0x11, 0x4D, 0x9B, 0x74]);
        put_size(&mut o, body.len() as u64, size_len);
        o.extend_from_slice(&body);
        if fill >= 2 {
            let vlen = if fill - 2 <= 126 { 1 } else { 2 };
            if fill - 1 - vlen >= 16383 {
                return None;
            }
            o.push(0xEC);
            put_size(&mut o, (fill - 1 - vlen) as u64, vlen);
            o.resize(total, 0);
        }
        if o.len() != total {
            return None;
        }
        b[es..end].copy_from_slice(&o);
        return Some(());
    }
    None
}

/// Give the player a duration ("elapsed so far") so it shows a timeline.
pub fn patch_duration(b: &mut [u8], n: usize, seconds: f64) {
    let n = n.min(b.len());
    let _ = patch_duration_inner(b, n, seconds);
}

fn patch_duration_inner(b: &mut [u8], n: usize, seconds: f64) -> Option<()> {
    let mut i = segment_start(b, n)?;
    while i + 8 < n {
        let eid = id(b, n, &mut i)?;
        let sz = size(b, n, &mut i)?;
        if sz < 0 {
            return None;
        }
        if eid == ID_CLUSTER {
            return None; // clusters: no Info found
        }
        if eid != ID_INFO {
            i = i.checked_add(sz as usize)?;
            continue;
        }
        let ds = i;
        let de = i.checked_add(sz as usize)?;
        if de > n {
            return None;
        }
        let mut keep: Vec<(usize, usize)> = Vec::new();
        let mut voids = 0i64;
        let mut has_dur = false;
        let mut scale: u64 = 1_000_000;
        let mut k = ds;
        while k < de {
            let cs = k;
            let cid = id(b, n, &mut k)?;
            let csz = size(b, n, &mut k)?;
            if csz < 0 {
                return None;
            }
            let vs = k;
            k = k.checked_add(csz as usize)?;
            if k > de {
                return None;
            }
            if cid == ID_VOID {
                voids += (k - cs) as i64;
                continue;
            }
            if cid == 0x4489 {
                has_dur = true;
            }
            if cid == 0x2AD7B1 {
                scale = 0;
                for x in vs..k {
                    scale = (scale << 8) | b[x] as u64;
                }
            }
            keep.push((cs, k));
        }
        let fill = voids - 7;
        if has_dur || fill < 0 || fill == 1 || fill > 128 || scale == 0 {
            return None;
        }
        let mut o: Vec<u8> = Vec::with_capacity(de - ds);
        o.extend_from_slice(&[0x44, 0x89, 0x84]);
        o.extend_from_slice(&((seconds * 1e9 / scale as f64) as f32).to_be_bytes());
        for (s, e) in keep {
            o.extend_from_slice(&b[s..e]);
        }
        if fill >= 2 {
            o.push(0xEC);
            o.push(0x80 | (fill - 2) as u8);
            o.resize(o.len() + (fill - 2) as usize, 0);
        }
        if o.len() == de - ds {
            b[ds..de].copy_from_slice(&o);
        }
        return Some(());
    }
    None
}

/// Track number of the first video track (TrackType 1) in the header.
fn video_track(b: &[u8], n: usize, i: usize) -> i32 {
    video_track_inner(b, n, i).unwrap_or(1)
}

fn video_track_inner(b: &[u8], n: usize, mut i: usize) -> Option<i32> {
    while i + 8 < n {
        let eid = id(b, n, &mut i)?;
        let sz = size(b, n, &mut i)?;
        if sz < 0 || eid == ID_CLUSTER {
            return None;
        }
        if eid != ID_TRACKS {
            i = i.checked_add(sz as usize)?;
            continue;
        }
        let te = i.checked_add(sz as usize)?;
        while i < te {
            let entry_id = id(b, n, &mut i)?;
            let esz = size(b, n, &mut i)?;
            if esz < 0 {
                return None;
            }
            let ee = i.checked_add(esz as usize)?;
            let (mut num, mut ttype) = (0u64, 0u64);
            while i < ee {
                let cid = id(b, n, &mut i)?;
                let csz = size(b, n, &mut i)?;
                if csz < 0 {
                    return None;
                }
                let mut v = 0u64;
                if csz <= 8 {
                    for x in 0..csz as usize {
                        v = (v << 8) | *b.get(i + x)? as u64;
                    }
                }
                if cid == 0xD7 {
                    num = v;
                } else if cid == 0x83 {
                    ttype = v;
                }
                i = i.checked_add(csz as usize)?;
            }
            i = ee;
            if entry_id == 0xAE && ttype == 1 && num > 0 && num < 128 {
                return Some(num as i32);
            }
        }
        return None;
    }
    None
}

/// Incremental cluster index of one live file.
#[derive(Debug)]
pub struct ClusterIndex {
    /// Next file offset to scan; `None` until the header has been parsed.
    pub next: Option<u64>,
    pub seg_start: u64,
    pub track: i32,
    /// (cluster timecode, position relative to the Segment data)
    pub points: Vec<(u64, u64)>,
}

impl Default for ClusterIndex {
    fn default() -> Self {
        ClusterIndex { next: None, seg_start: 0, track: 1, points: Vec::new() }
    }
}

static INDEXES: LazyLock<Mutex<HashMap<String, Arc<Mutex<ClusterIndex>>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// Scan every complete cluster written since the last call. `Ok(false)` when the
/// file is not a Matroska file (no index possible).
pub fn scan_clusters<R: Read + Seek>(ix: &mut ClusterIndex, r: &mut R, len: u64) -> io::Result<bool> {
    const H: usize = 32;
    let mut hdr = [0u8; H];
    if ix.next.is_none() {
        let mut hb = vec![0u8; len.min(65536) as usize];
        r.seek(SeekFrom::Start(0))?;
        let hn = read_full(r, &mut hb)?;
        let Some(seg) = segment_start(&hb, hn) else { return Ok(false) };
        ix.seg_start = seg as u64;
        ix.next = Some(seg as u64);
        ix.track = video_track(&hb, hn, seg);
    }
    let mut next = ix.next.unwrap_or(0);
    while next + H as u64 <= len {
        r.seek(SeekFrom::Start(next))?;
        if read_full(r, &mut hdr)? < H {
            break;
        }
        let mut i = 0usize;
        let (Some(eid), Some(sz)) = (id(&hdr, H, &mut i), size(&hdr, H, &mut i)) else { break };
        if sz < 0 {
            break; // in-progress cluster
        }
        if next + i as u64 + sz as u64 > len {
            break;
        }
        if eid == ID_CLUSTER {
            let mut k = i;
            // Timecode is usually first, but the recorder puts a CRC-32 (BF) / Void before it
            let cid = loop {
                let Some(c) = id(&hdr, H, &mut k) else { break 0 };
                if c != 0xBF && c != 0xEC {
                    break c;
                }
                match size(&hdr, H, &mut k) {
                    Some(t) if t >= 0 => k = k.saturating_add(t as usize),
                    _ => break c,
                }
            };
            if cid == 0xE7 {
                if let Some(tsz) = size(&hdr, H, &mut k) {
                    if tsz > 0 && tsz <= 8 && k + tsz as usize <= H {
                        let mut tc = 0u64;
                        for x in 0..tsz as usize {
                            tc = (tc << 8) | hdr[k + x] as u64;
                        }
                        ix.points.push((tc, next - ix.seg_start));
                    }
                }
            }
        }
        next += i as u64 + sz as u64;
        ix.next = Some(next);
    }
    Ok(true)
}

fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let got = r.read(&mut buf[n..])?;
        if got == 0 {
            break;
        }
        n += got;
    }
    Ok(n)
}

/// Cues { CuePoint { CueTime, CueTrackPositions { CueTrack, CueClusterPosition } } }
pub fn encode_cues(points: &[(u64, u64)], track: i32) -> Vec<u8> {
    let mut body: Vec<u8> = Vec::with_capacity(points.len() * 27 + 12);
    for &(tc, rel) in points {
        body.extend_from_slice(&[0xBB, 0x80 | 25, 0xB3, 0x88]);
        body.extend_from_slice(&tc.to_be_bytes());
        body.extend_from_slice(&[0xB7, 0x80 | 13, 0xF7, 0x81, track as u8, 0xF1, 0x88]);
        body.extend_from_slice(&rel.to_be_bytes());
    }
    let mut o: Vec<u8> = Vec::with_capacity(body.len() + 12);
    o.extend_from_slice(&[0x1C, 0x53, 0xBB, 0x6B, 0x01]);
    o.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    o.extend_from_slice(&body);
    o
}

/// Cues element for every complete cluster written so far (scanned incrementally,
/// the per-file index is kept for the life of the process).
pub fn build_cues(path: &str, file: &mut std::fs::File) -> Vec<u8> {
    let ix = {
        let mut map = INDEXES.lock().unwrap_or_else(|e| e.into_inner());
        map.entry(path.to_lowercase()).or_default().clone()
    };
    let mut ix = ix.lock().unwrap_or_else(|e| e.into_inner());
    // A read error mid-scan keeps the clusters indexed so far.
    if let Ok(false) = file.metadata().map(|m| m.len()).and_then(|len| scan_clusters(&mut ix, file, len)) {
        return Vec::new();
    }
    encode_cues(behind_edge(&ix.points), ix.track)
}

/// How far behind the newest cluster the last seek point stays (cluster
/// timecodes, milliseconds at the default TimecodeScale).
pub const EDGE_BACKOFF_MS: u64 = 20_000;

/// The seek points a player may jump to. A player that resumes "at the end"
/// of a live recording lands on the last cue; at the very edge data arrives
/// exactly as fast as it plays, so the player can never fill the buffer it
/// waits for before starting and sits buffering. Leaving out the last
/// [`EDGE_BACKOFF_MS`] makes that jump land behind the edge, with a backlog
/// that is sent at once. The first point always stays.
pub fn behind_edge(points: &[(u64, u64)]) -> &[(u64, u64)] {
    let Some(&(last, _)) = points.last() else { return points };
    let cut = last.saturating_sub(EDGE_BACKOFF_MS);
    let keep = points.iter().rposition(|&(tc, _)| tc <= cut).map_or(1, |i| i + 1);
    &points[..keep.max(1).min(points.len())]
}

/// What is served at [`CUES_AT`]: the Cues followed by a Void element header
/// covering the rest of the advertised size (valid EBML if the player reads past the Cues).
pub fn virtual_cues_tail(cues: &[u8], total: u64) -> Vec<u8> {
    let void_at = CUES_AT + cues.len() as u64 + 9;
    let mut virt = Vec::with_capacity(cues.len() + 9);
    virt.extend_from_slice(cues);
    virt.push(0xEC);
    virt.push(0x01);
    virt.extend_from_slice(&(total - void_at).to_be_bytes()[1..]);
    virt
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mkv_meta::testutil::*;
    use std::io::Cursor;

    fn void(total_len: usize) -> Vec<u8> {
        // whole element is total_len bytes
        if total_len - 2 < 127 {
            el(0xEC, &vec![0u8; total_len - 2])
        } else {
            el(0xEC, &vec![0u8; total_len - 3])
        }
    }

    fn tracks(num: u8) -> Vec<u8> {
        let mut audio = uint_el(0xD7, 9);
        audio.extend(uint_el(0x83, 2));
        let mut video = uint_el(0xD7, num as u64);
        video.extend(uint_el(0x83, 1));
        let mut t = el(0xAE, &audio);
        t.extend(el(0xAE, &video));
        el(ID_TRACKS, &t)
    }

    fn cluster(tc: u16, payload: usize, crc_first: bool) -> Vec<u8> {
        let mut c = Vec::new();
        if crc_first {
            c.extend(el(0xBF, &[1, 2, 3, 4]));
        }
        c.extend(el(0xE7, &tc.to_be_bytes()));
        c.extend(vec![0xAAu8; payload]);
        el(ID_CLUSTER, &c)
    }

    /// Walk the children of the Segment and make sure they tile `[seg, end)` exactly.
    fn walk(b: &[u8], from: usize, end: usize) -> Vec<(u32, usize)> {
        let mut out = Vec::new();
        let mut i = from;
        while i < end {
            let s = i;
            let e = id(b, end, &mut i).expect("id");
            let sz = size(b, end, &mut i).expect("size");
            i += sz as usize;
            out.push((e, i - s));
        }
        assert_eq!(i, end);
        out
    }

    #[test]
    fn seek_head_replaces_void_same_size() {
        for void_len in [27usize, 28, 40, 174, 300] {
            let mut f = file_start();
            let seg = f.len();
            f.extend(void(void_len));
            let mut info = uint_el(0x2AD7B1, 1_000_000);
            info.extend(void(30));
            f.extend(el(ID_INFO, &info));
            let hdr_end = f.len();
            f.extend(cluster(0, 100, false));
            let before = f.clone();
            let n = f.len();
            patch_seek_head(&mut f, n);
            assert_eq!(f.len(), before.len());
            assert_eq!(&f[..seg], &before[..seg]);
            assert_eq!(&f[seg + void_len..], &before[seg + void_len..], "void_len {void_len}");
            assert_eq!(&f[seg..seg + 4], &[0x11, 0x4D, 0x9B, 0x74], "void_len {void_len}");
            let kids = walk(&f, seg, hdr_end);
            assert_eq!(kids[0].0, ID_SEEKHEAD);
            assert_eq!(kids.iter().take_while(|k| k.0 != ID_INFO).map(|k| k.1).sum::<usize>(), void_len);
            // SeekPosition is the 8 bytes right before the trailing fill
            let pos = f[seg..seg + void_len].windows(2).position(|w| w == [0x53, 0xAC]).unwrap() + seg + 3;
            let rel = u64::from_be_bytes(f[pos..pos + 8].try_into().unwrap());
            assert_eq!(rel, CUES_AT - seg as u64);
            // idempotent: a second pass sees the SeekHead and leaves everything alone
            let again = f.clone();
            patch_seek_head(&mut f, n);
            assert_eq!(f, again);
        }
    }

    #[test]
    fn seek_head_skips_unusable_void() {
        // 26-byte void would leave a 1-byte gap -> untouched
        let mut f = file_start();
        f.extend(void(10));
        f.extend(cluster(0, 50, false));
        let before = f.clone();
        let n = f.len();
        patch_seek_head(&mut f, n);
        assert_eq!(f, before);
    }

    #[test]
    fn existing_seek_head_gets_a_cues_entry() {
        // StreaMonitor's muxer: SeekHead (one entry) + Void, then Info
        let seek = |id: [u8; 4], pos: u8| {
            let mut s = el(0x53AB, &id);
            s.extend(el(0x53AC, &[pos]));
            el(0x4DBB, &s)
        };
        for void_len in [21usize, 22, 23, 24, 40, 150, 300] {
            let mut f = file_start();
            let seg = f.len();
            let sh = el(ID_SEEKHEAD, &seek([0x15, 0x49, 0xA9, 0x66], 200));
            let region = sh.len() + void_len;
            f.extend(&sh);
            f.extend(void(void_len));
            f.extend(el(ID_INFO, &uint_el(0x2AD7B1, 1_000_000)));
            f.extend(cluster(0, 100, false));
            let before = f.clone();
            let n = f.len();
            patch_seek_head(&mut f, n);
            assert_eq!(f.len(), before.len());
            assert_eq!(&f[seg + region..], &before[seg + region..], "void_len {void_len}");
            let kids = walk(&f, seg, seg + region);
            assert_eq!(kids[0].0, ID_SEEKHEAD, "void_len {void_len}");
            assert_eq!(kids.iter().map(|k| k.1).sum::<usize>(), region, "void_len {void_len}");
            // 21 bytes fit exactly; 22 would leave a 1-byte gap, so the size field grows
            let pos = f[seg..seg + region].windows(4).position(|w| w == [0x1C, 0x53, 0xBB, 0x6B]);
            let p = pos.expect("cues entry") + seg + 4 + 3;
            assert_eq!(u64::from_be_bytes(f[p..p + 8].try_into().unwrap()), CUES_AT - seg as u64, "void_len {void_len}");
            assert!(f[seg..seg + region].windows(4).any(|w| w == [0x15, 0x49, 0xA9, 0x66]), "info entry kept");
            let again = f.clone();
            patch_seek_head(&mut f, n);
            assert_eq!(f, again, "idempotent, void_len {void_len}");
        }
    }

    #[test]
    fn duration_inserted_into_info() {
        let mut f = file_start();
        let seg = f.len();
        f.extend(void(40));
        let mut info = uint_el(0x2AD7B1, 1_000_000);
        info.extend(el(0x4D80, b"Lavf60"));
        info.extend(void(20));
        let info_el = el(ID_INFO, &info);
        let info_at = f.len();
        f.extend(&info_el);
        let info_end = f.len();
        f.extend(cluster(0, 100, false));
        let before = f.clone();
        let n = f.len();
        patch_duration(&mut f, n, 12.5);
        assert_eq!(f.len(), before.len());
        assert_eq!(&f[..info_at + 2], &before[..info_at + 2 + 0]); // id+size of Info unchanged (4-byte id, 1-byte size => compare prefix)
        assert_eq!(&f[info_end..], &before[info_end..]);
        // children: Duration, TimecodeScale, MuxingApp, Void
        let kids = walk(&f, info_at + 5, info_end);
        assert_eq!(kids.iter().map(|k| k.0).collect::<Vec<_>>(), vec![0x4489, 0x2AD7B1, 0x4D80, 0xEC]);
        let d = f32::from_be_bytes(f[info_at + 8..info_at + 12].try_into().unwrap());
        assert_eq!(d, 12500.0);
        // the real parser agrees
        let data = f.clone();
        let mut rd = move |off: u64, c: usize| -> io::Result<Vec<u8>> {
            let s = (off as usize).min(data.len());
            Ok(data[s..(s + c).min(data.len())].to_vec())
        };
        let parsed = crate::mkv_meta::read(&mut rd).unwrap().unwrap();
        assert!((parsed.duration_sec - 12.5).abs() < 1e-6);
        let _ = seg;
        // a second patch is a no-op (already has a duration)
        let again = f.clone();
        patch_duration(&mut f, n, 99.0);
        assert_eq!(f, again);
    }

    #[test]
    fn duration_needs_enough_void() {
        let mut f = file_start();
        let mut info = uint_el(0x2AD7B1, 1_000_000);
        info.extend(void(5)); // < 7 bytes
        f.extend(el(ID_INFO, &info));
        f.extend(cluster(0, 100, false));
        let before = f.clone();
        let n = f.len();
        patch_duration(&mut f, n, 10.0);
        assert_eq!(f, before);
    }

    #[test]
    fn cluster_scan_is_incremental_and_builds_cues() {
        let mut f = file_start();
        let seg = f.len() as u64;
        f.extend(void(40));
        f.extend(tracks(3));
        let c1 = f.len() as u64;
        f.extend(cluster(0, 200, false));
        let c2 = f.len() as u64;
        f.extend(cluster(1000, 200, true));
        let complete = f.len() as u64;
        // an in-progress cluster (declared larger than what is on disk)
        let mut partial = cluster(2000, 500, false);
        partial.truncate(100);
        f.extend(&partial);

        let mut ix = ClusterIndex::default();
        let len = f.len() as u64;
        assert!(scan_clusters(&mut ix, &mut Cursor::new(&f), len).unwrap());
        assert_eq!(ix.track, 3);
        assert_eq!(ix.seg_start, seg);
        assert_eq!(ix.points, vec![(0, c1 - seg), (1000, c2 - seg)]);
        assert_eq!(ix.next, Some(complete));

        // recorder finishes that cluster: only the new one is added
        f.truncate(complete as usize);
        f.extend(cluster(2000, 500, false));
        let len = f.len() as u64;
        assert!(scan_clusters(&mut ix, &mut Cursor::new(&f), len).unwrap());
        assert_eq!(ix.points.len(), 3);
        assert_eq!(ix.points[2], (2000, complete - seg));

        let cues = encode_cues(&ix.points, ix.track);
        assert_eq!(&cues[..5], &[0x1C, 0x53, 0xBB, 0x6B, 0x01]);
        assert_eq!(cues.len(), 12 + 3 * 27);
        assert_eq!(u64::from_be_bytes([0, cues[5], cues[6], cues[7], cues[8], cues[9], cues[10], cues[11]]), 81);
        let p0 = &cues[12..39];
        assert_eq!(&p0[..4], &[0xBB, 0x99, 0xB3, 0x88]);
        assert_eq!(&p0[12..19], &[0xB7, 0x8D, 0xF7, 0x81, 3, 0xF1, 0x88]);
        assert_eq!(u64::from_be_bytes(p0[19..27].try_into().unwrap()), c1 - seg);
    }

    #[test]
    fn not_matroska_has_no_index() {
        let data = vec![0u8; 200];
        let mut ix = ClusterIndex::default();
        assert!(!scan_clusters(&mut ix, &mut Cursor::new(&data), 200).unwrap());
    }

    #[test]
    fn virtual_tail_void_covers_rest() {
        let cues = encode_cues(&[(5, 100)], 1);
        let virt = virtual_cues_tail(&cues, LIVE_TOTAL);
        assert_eq!(virt.len(), cues.len() + 9);
        assert_eq!(virt[cues.len()], 0xEC);
        assert_eq!(virt[cues.len() + 1], 0x01);
        let mut sz = [0u8; 8];
        sz[1..].copy_from_slice(&virt[cues.len() + 2..]);
        assert_eq!(CUES_AT + virt.len() as u64 + u64::from_be_bytes(sz), LIVE_TOTAL);
    }

    #[test]
    fn seek_points_stay_behind_the_live_edge() {
        // a cluster every 2 s for a minute
        let pts: Vec<(u64, u64)> = (0..30).map(|k| (k * 2000, k * 800_000)).collect();
        let kept = behind_edge(&pts);
        assert_eq!(kept.last().unwrap().0, 38_000); // newest is 58 s: last seek point 20 s back
        assert!(kept.len() < pts.len());
        // a recording younger than the margin still offers its first cluster
        assert_eq!(behind_edge(&pts[..5]), &pts[..1]);
        assert!(behind_edge(&[]).is_empty());
    }
}
