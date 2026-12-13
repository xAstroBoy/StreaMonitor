//! Matroska finalise rewrite: cover attachment, VR 180 SBS metadata and a
//! global tag, applied to a finished file without touching its frames.
//!
//! The C++ tool edited the header in place (`mkv::setVR180SBS` and friends);
//! this version rewrites the file once: EBML header, a fresh SeekHead, the
//! (edited) Info / Tracks / Chapters / Attachments / Tags, then every Cluster
//! copied byte for byte, then the Cues with their cluster positions moved to
//! the new offsets. Nothing is decoded or re-muxed, so a multi-GB file costs
//! one sequential copy.
//!
//! VR metadata is the original's: `StereoMode = 1` (side by side, left eye
//! first) and `Projection { ProjectionType = 1 (equirectangular), PoseYaw =
//! PosePitch = PoseRoll = 0.0 }` on the first video track.

use std::fs::File;
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// Track title the previous finaliser wrote as padding; files processed by
/// it still carry it, and the rewrite drops it.
const LEGACY_PAD_TITLE: &str = "VR 180 SBS left-right equirectangular (padding) ";

const ID_EBML: u32 = 0x1A45_DFA3;
const ID_SEGMENT: u32 = 0x1853_8067;
const ID_SEEKHEAD: u32 = 0x114D_9B74;
const ID_SEEK: u32 = 0x4DBB;
const ID_SEEK_ID: u32 = 0x53AB;
const ID_SEEK_POS: u32 = 0x53AC;
const ID_INFO: u32 = 0x1549_A966;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_CUES: u32 = 0x1C53_BB6B;
const ID_ATTACHMENTS: u32 = 0x1941_A469;
const ID_CHAPTERS: u32 = 0x1043_A770;
const ID_TAGS: u32 = 0x1254_C367;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_NAME: u32 = 0x536E;
const ID_VIDEO: u32 = 0xE0;
const ID_STEREO_MODE: u32 = 0x53B8;
const ID_PROJECTION: u32 = 0x7670;
const ID_CRC32: u32 = 0xBF;
const ID_VOID: u32 = 0xEC;
const ID_ATTACHED_FILE: u32 = 0x61A7;
const ID_FILE_DESC: u32 = 0x467E;
const ID_FILE_NAME: u32 = 0x466E;
const ID_FILE_MIME: u32 = 0x4660;
const ID_FILE_DATA: u32 = 0x465C;
const ID_FILE_UID: u32 = 0x46AE;
const ID_TAG: u32 = 0x7373;
const ID_TARGETS: u32 = 0x63C0;
const ID_SIMPLE_TAG: u32 = 0x67C8;
const ID_TAG_NAME: u32 = 0x45A3;
const ID_TAG_STRING: u32 = 0x4487;
const ID_CUE_POINT: u32 = 0xBB;
const ID_CUE_TRACK_POS: u32 = 0xB7;
const ID_CUE_CLUSTER_POS: u32 = 0xF1;
/// Top-level IDs that end an unknown-size cluster. Clusters are copied
/// verbatim, so an optional cluster `Position` keeps its old value (players
/// do not use it; seeking goes through the rewritten Cues).
const LEVEL1: [u32; 8] = [ID_CLUSTER, ID_CUES, ID_TAGS, ID_ATTACHMENTS, ID_CHAPTERS, ID_SEEKHEAD, ID_INFO, ID_TRACKS];

/// Largest non-cluster element loaded into memory.
const MAX_META_BYTES: u64 = 256 * 1024 * 1024;

/// What [`rewrite`] applies.
#[derive(Debug, Clone, Copy, Default)]
pub struct Finalize<'a> {
    /// JPEG attached as `cover.jpg`, replacing any earlier attachments.
    pub cover: Option<&'a [u8]>,
    /// StereoMode = side by side + equirectangular Projection.
    pub vr: bool,
    /// Global tag (name, value); an existing global tag of that name is replaced.
    pub tag: Option<(&'a str, &'a str)>,
}

fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

// ---- EBML primitives -------------------------------------------------------

fn read_id(b: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *b.get(pos)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || pos + len > b.len() {
        return None;
    }
    let id = b[pos..pos + len].iter().fold(0u32, |v, x| (v << 8) | *x as u32);
    Some((id, len))
}

/// Element size vint. `u64::MAX` means "unknown size".
fn read_size(b: &[u8], pos: usize) -> Option<(u64, usize)> {
    let first = *b.get(pos)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || pos + len > b.len() {
        return None;
    }
    let mut v = (first as u64) & (0xFFu64 >> len);
    let mut all_ones = v == (0xFFu64 >> len);
    for x in &b[pos + 1..pos + len] {
        v = (v << 8) | *x as u64;
        all_ones &= *x == 0xFF;
    }
    Some((if all_ones { u64::MAX } else { v }, len))
}

/// Smallest vint width that can hold `n` (all-ones is reserved).
fn min_size_width(n: u64) -> usize {
    (1..=8).find(|w| n < (1u64 << (7 * w)) - 1).unwrap_or(8)
}

fn encode_size(n: u64, width: usize) -> Vec<u8> {
    let mut out = vec![0u8; width];
    for (i, o) in out.iter_mut().enumerate() {
        *o = (n >> (8 * (width - 1 - i))) as u8;
    }
    out[0] |= 0x80 >> (width - 1);
    out
}

fn id_bytes(id: u32) -> Vec<u8> {
    let len = (4 - id.leading_zeros() as usize / 8).max(1);
    id.to_be_bytes()[4 - len..].to_vec()
}

/// A complete element: ID, minimal size, payload.
fn el(id: u32, payload: &[u8]) -> Vec<u8> {
    let mut v = id_bytes(id);
    v.extend(encode_size(payload.len() as u64, min_size_width(payload.len() as u64)));
    v.extend_from_slice(payload);
    v
}

fn uint_el(id: u32, v: u64) -> Vec<u8> {
    let n = (8 - v.leading_zeros() as usize / 8).max(1);
    el(id, &v.to_be_bytes()[8 - n..])
}

/// Unsigned element with a fixed 8-byte payload (size known in advance).
fn uint8_el(id: u32, v: u64) -> Vec<u8> {
    el(id, &v.to_be_bytes())
}

fn read_uint(b: &[u8]) -> u64 {
    b.iter().take(8).fold(0u64, |v, x| (v << 8) | *x as u64)
}

#[derive(Debug, Clone, Copy)]
struct El {
    id: u32,
    start: usize,
    data_start: usize,
    data_end: usize,
}

impl El {
    fn raw<'a>(&self, b: &'a [u8]) -> &'a [u8] {
        &b[self.start..self.data_end]
    }
    fn data<'a>(&self, b: &'a [u8]) -> &'a [u8] {
        &b[self.data_start..self.data_end]
    }
}

/// Children of a master whose data is `b[start..end]` (known sizes only).
fn children(b: &[u8], start: usize, end: usize) -> Option<Vec<El>> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos < end {
        let (id, il) = read_id(b, pos)?;
        let (size, sl) = read_size(b, pos + il)?;
        let data_start = pos + il + sl;
        let data_end = data_start.checked_add(usize::try_from(size).ok()?)?;
        if data_end > end {
            return None;
        }
        out.push(El { id, start: pos, data_start, data_end });
        pos = data_end;
    }
    Some(out)
}

/// `Projection { ProjectionType = 1 (equirectangular), PoseYaw = PosePitch =
/// PoseRoll = 0.0 }`: the element the original wrote.
pub fn projection_element() -> Vec<u8> {
    let mut payload = vec![0x76, 0x71, 0x81, 0x01];
    for id in [0x73u8, 0x74, 0x75] {
        payload.extend_from_slice(&[0x76, id, 0x88]);
        payload.extend_from_slice(&0f64.to_be_bytes());
    }
    el(ID_PROJECTION, &payload)
}

// ---- element edits ---------------------------------------------------------

/// Tracks payload with the first video track marked VR 180 SBS. CRC-32
/// elements are dropped (the content changed); the legacy padding title too.
pub fn vr_tracks(tracks: &[u8]) -> io::Result<Vec<u8>> {
    let kids = children(tracks, 0, tracks.len()).ok_or_else(|| bad("Tracks is malformed"))?;
    let mut out = Vec::with_capacity(tracks.len() + 64);
    let mut done = false;
    for k in &kids {
        if k.id == ID_CRC32 {
            continue;
        }
        if k.id != ID_TRACK_ENTRY || done {
            out.extend_from_slice(k.raw(tracks));
            continue;
        }
        let tk = children(tracks, k.data_start, k.data_end).ok_or_else(|| bad("TrackEntry is malformed"))?;
        let is_video = tk.iter().any(|c| c.id == ID_TRACK_TYPE && read_uint(c.data(tracks)) == 1);
        if !is_video {
            out.extend_from_slice(k.raw(tracks));
            continue;
        }
        done = true;
        let mut entry = Vec::new();
        let mut video: Option<Vec<u8>> = None;
        for c in &tk {
            match c.id {
                ID_CRC32 | ID_VOID => {}
                ID_NAME if c.data(tracks) == LEGACY_PAD_TITLE.as_bytes() => {}
                ID_VIDEO if video.is_none() => {
                    let vk = children(tracks, c.data_start, c.data_end).ok_or_else(|| bad("Video is malformed"))?;
                    let mut v = Vec::new();
                    for x in vk.iter().filter(|x| !matches!(x.id, ID_STEREO_MODE | ID_PROJECTION | ID_CRC32 | ID_VOID)) {
                        v.extend_from_slice(x.raw(tracks));
                    }
                    video = Some(v);
                }
                _ => entry.extend_from_slice(c.raw(tracks)),
            }
        }
        let mut v = video.unwrap_or_default();
        v.extend(uint_el(ID_STEREO_MODE, 1));
        v.extend(projection_element());
        entry.extend(el(ID_VIDEO, &v));
        out.extend(el(ID_TRACK_ENTRY, &entry));
    }
    if !done {
        return Err(bad("no video track"));
    }
    Ok(out)
}

fn targets_are_global(targets: &[u8]) -> bool {
    // Only TargetTypeValue / TargetType (0x68CA / 0x63CA) may be present.
    children(targets, 0, targets.len())
        .map(|k| k.iter().all(|c| matches!(c.id, 0x68CA | 0x63CA)))
        .unwrap_or(false)
}

/// Merge the payloads of every `Tags` element and set the global `name`.
pub fn merged_tags(tags: &[Vec<u8>], set: Option<(&str, &str)>) -> Vec<u8> {
    let mut out = Vec::new();
    for t in tags {
        let Some(kids) = children(t, 0, t.len()) else { continue };
        for k in kids.iter().filter(|k| k.id == ID_TAG) {
            let Some(tk) = children(t, k.data_start, k.data_end) else { continue };
            let global = tk.iter().find(|c| c.id == ID_TARGETS).is_none_or(|c| targets_are_global(c.data(t)));
            let Some((name, _)) = set.filter(|_| global) else {
                out.extend_from_slice(k.raw(t));
                continue;
            };
            let mut body = Vec::new();
            let mut simple = 0;
            for c in &tk {
                if c.id == ID_SIMPLE_TAG {
                    let named = children(t, c.data_start, c.data_end)
                        .is_some_and(|s| s.iter().any(|x| x.id == ID_TAG_NAME && x.data(t) == name.as_bytes()));
                    if named {
                        continue;
                    }
                    simple += 1;
                }
                if c.id != ID_CRC32 {
                    body.extend_from_slice(c.raw(t));
                }
            }
            if simple > 0 {
                out.extend(el(ID_TAG, &body));
            }
        }
    }
    if let Some((name, value)) = set {
        let simple = [el(ID_TAG_NAME, name.as_bytes()), el(ID_TAG_STRING, value.as_bytes())].concat();
        out.extend(el(ID_TAG, &[el(ID_TARGETS, &[]), el(ID_SIMPLE_TAG, &simple)].concat()));
    }
    out
}

fn cover_attachments(jpeg: &[u8]) -> Vec<u8> {
    let uid = (u64::from(crc32(jpeg)) << 32) | (jpeg.len() as u64 & 0xFFFF_FFFF) | 1;
    let file = [
        el(ID_FILE_DESC, b"cover"),
        el(ID_FILE_NAME, b"cover.jpg"),
        el(ID_FILE_MIME, b"image/jpeg"),
        el(ID_FILE_DATA, jpeg),
        uint_el(ID_FILE_UID, uid),
    ]
    .concat();
    el(ID_ATTACHED_FILE, &file)
}

/// Cues payload with every CueClusterPosition passed through `map`; cue
/// positions that point at a dropped cluster are removed.
fn remap_cues(cues: &[u8], map: &dyn Fn(u64) -> Option<u64>) -> Vec<u8> {
    let mut out = Vec::new();
    let Some(points) = children(cues, 0, cues.len()) else { return out };
    for p in points.iter().filter(|p| p.id == ID_CUE_POINT) {
        let Some(pk) = children(cues, p.data_start, p.data_end) else { continue };
        let mut body = Vec::new();
        let mut kept = 0;
        for c in &pk {
            if c.id != ID_CUE_TRACK_POS {
                body.extend_from_slice(c.raw(cues));
                continue;
            }
            let Some(tk) = children(cues, c.data_start, c.data_end) else { continue };
            let Some(pos) = tk.iter().find(|x| x.id == ID_CUE_CLUSTER_POS).and_then(|x| map(read_uint(x.data(cues)))) else {
                continue;
            };
            let mut tp = Vec::new();
            for x in &tk {
                if x.id == ID_CUE_CLUSTER_POS {
                    tp.extend(uint8_el(ID_CUE_CLUSTER_POS, pos));
                } else {
                    tp.extend_from_slice(x.raw(cues));
                }
            }
            body.extend(el(ID_CUE_TRACK_POS, &tp));
            kept += 1;
        }
        if kept > 0 {
            out.extend(el(ID_CUE_POINT, &body));
        }
    }
    out
}

/// IEEE CRC-32 (as used by the EBML CRC-32 element).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

// ---- file scan -------------------------------------------------------------

struct Src {
    f: File,
    len: u64,
}

impl Src {
    /// (id, data offset, size; `None` = unknown) of the element at `pos`.
    fn header(&mut self, pos: u64) -> io::Result<Option<(u32, u64, Option<u64>)>> {
        if pos >= self.len {
            return Ok(None);
        }
        let mut b = [0u8; 12];
        let n = (self.len - pos).min(12) as usize;
        self.f.seek(SeekFrom::Start(pos))?;
        self.f.read_exact(&mut b[..n])?;
        let Some((id, il)) = read_id(&b[..n], 0) else { return Ok(None) };
        let Some((size, sl)) = read_size(&b[..n], il) else { return Ok(None) };
        Ok(Some((id, pos + (il + sl) as u64, (size != u64::MAX).then_some(size))))
    }

    fn bytes(&mut self, pos: u64, len: u64) -> io::Result<Vec<u8>> {
        if len > MAX_META_BYTES {
            return Err(bad("header element too large"));
        }
        let mut v = vec![0u8; len as usize];
        self.f.seek(SeekFrom::Start(pos))?;
        self.f.read_exact(&mut v)?;
        Ok(v)
    }

    /// End of an unknown-size cluster: the first level-1 element (or the
    /// end of the segment) after its last child.
    fn cluster_end(&mut self, data: u64, seg_end: u64) -> io::Result<Option<u64>> {
        let mut pos = data;
        while pos < seg_end {
            let Some((id, d, size)) = self.header(pos)? else { return Ok(Some(pos)) };
            if LEVEL1.contains(&id) || id == ID_EBML || id == ID_SEGMENT {
                return Ok(Some(pos));
            }
            let Some(size) = size else { return Ok(None) };
            if d + size > seg_end {
                return Ok(Some(pos)); // truncated block: cut before it
            }
            pos = d + size;
        }
        Ok(Some(seg_end))
    }
}

#[derive(Default)]
struct Layout {
    ebml: Vec<u8>,
    info: Option<Vec<u8>>,
    tracks: Option<Vec<u8>>,
    chapters: Option<Vec<u8>>,
    attachments: Vec<Vec<u8>>,
    tags: Vec<Vec<u8>>,
    cues: Option<Vec<u8>>,
    /// Old (start, end) of each cluster, relative to the segment data.
    clusters: Vec<(u64, u64)>,
    /// File offset of the source Segment's data.
    seg_data: u64,
}

fn scan(src: &mut Src, stop: &AtomicBool) -> io::Result<Layout> {
    let Some((id, data, Some(size))) = src.header(0)? else { return Err(bad("not an EBML file")) };
    if id != ID_EBML {
        return Err(bad("not an EBML file"));
    }
    let ebml_end = data + size;
    let mut lay = Layout { ebml: src.bytes(0, ebml_end)?, ..Default::default() };
    let Some((id, seg_data, seg_size)) = src.header(ebml_end)? else { return Err(bad("no Segment")) };
    if id != ID_SEGMENT {
        return Err(bad("no Segment"));
    }
    lay.seg_data = seg_data;
    let seg_end = seg_size.map_or(src.len, |s| (seg_data + s).min(src.len));

    let mut pos = seg_data;
    while pos < seg_end {
        if lay.clusters.len() % 256 == 255 && stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        let Some((id, data, size)) = src.header(pos)? else {
            if lay.clusters.is_empty() {
                return Err(bad(format!("unreadable element at {pos}")));
            }
            break; // trailing junk after the media: drop it
        };
        if id == ID_CLUSTER {
            let end = match size {
                Some(s) if data + s <= seg_end => Some(data + s),
                Some(_) => None, // truncated final cluster: dropped
                None => src.cluster_end(data, seg_end)?,
            };
            let Some(end) = end else { break };
            lay.clusters.push((pos - seg_data, end - seg_data));
            pos = end;
            continue;
        }
        let Some(size) = size else { return Err(bad("unknown-size header element")) };
        if data + size > seg_end {
            if lay.clusters.is_empty() {
                return Err(bad("truncated header element"));
            }
            break;
        }
        let keep = |slot: &Option<Vec<u8>>| slot.is_none();
        match id {
            ID_INFO if keep(&lay.info) => lay.info = Some(src.bytes(pos, data + size - pos)?),
            ID_TRACKS if keep(&lay.tracks) => lay.tracks = Some(src.bytes(data, size)?),
            ID_CHAPTERS if keep(&lay.chapters) => lay.chapters = Some(src.bytes(pos, data + size - pos)?),
            ID_CUES if keep(&lay.cues) => lay.cues = Some(src.bytes(data, size)?),
            ID_ATTACHMENTS => lay.attachments.push(src.bytes(pos, data + size - pos)?),
            ID_TAGS => lay.tags.push(src.bytes(data, size)?),
            _ => {} // SeekHead, Void, CRC-32, duplicates: rebuilt or dropped
        }
        pos = data + size;
    }
    if lay.info.is_none() || lay.tracks.is_none() {
        return Err(bad("missing Info or Tracks"));
    }
    if lay.clusters.is_empty() {
        return Err(bad("no clusters"));
    }
    Ok(lay)
}

/// Rewrite `src` into `dst` with `edit` applied. `dst` is left partial on
/// error (the caller removes it). An `Interrupted` error means `stop` fired.
pub fn rewrite(src: &Path, dst: &Path, edit: &Finalize, stop: &AtomicBool) -> io::Result<()> {
    let f = File::open(src)?;
    let len = f.metadata()?.len();
    let mut s = Src { f, len };
    let lay = scan(&mut s, stop)?;

    let tracks_payload = lay.tracks.clone().unwrap_or_default();
    let tracks = el(ID_TRACKS, &if edit.vr { vr_tracks(&tracks_payload)? } else { tracks_payload });
    let attachments: Vec<u8> = match edit.cover {
        Some(jpeg) => el(ID_ATTACHMENTS, &cover_attachments(jpeg)),
        None => lay.attachments.concat(),
    };
    let tags_payload = merged_tags(&lay.tags, edit.tag);
    let tags = if tags_payload.is_empty() { Vec::new() } else { el(ID_TAGS, &tags_payload) };
    let info = lay.info.clone().unwrap_or_default();
    let chapters = lay.chapters.clone().unwrap_or_default();

    // Header block order after the SeekHead.
    let meta: Vec<(u32, &[u8])> = [(ID_INFO, &info[..]), (ID_TRACKS, &tracks[..]), (ID_CHAPTERS, &chapters[..]), (ID_ATTACHMENTS, &attachments[..]), (ID_TAGS, &tags[..])]
        .into_iter()
        .filter(|(_, b)| !b.is_empty())
        .collect();
    let has_cues = lay.cues.is_some();
    let seeks = meta.len() + has_cues as usize;
    // Seek = 4DBB + size(1) + SeekID(2+1+4) + SeekPosition(2+1+8) = 21 bytes.
    let seekhead_len = 4 + 1 + 21 * seeks as u64;

    let mut offsets = Vec::new();
    let mut off = seekhead_len;
    for (id, b) in &meta {
        offsets.push((*id, off));
        off += b.len() as u64;
    }
    let clusters_at = off;
    let mut new_starts = Vec::with_capacity(lay.clusters.len());
    for (a, b) in &lay.clusters {
        new_starts.push(off);
        off += b - a;
    }
    let map = |old: u64| -> Option<u64> {
        let i = lay.clusters.partition_point(|(a, _)| *a <= old).checked_sub(1)?;
        let (a, b) = lay.clusters[i];
        (old < b).then(|| new_starts[i] + (old - a))
    };
    let cues = lay.cues.as_ref().map(|c| el(ID_CUES, &remap_cues(c, &map))).unwrap_or_default();
    if has_cues {
        offsets.push((ID_CUES, off));
    }
    let seg_payload = off + cues.len() as u64;

    let mut seekhead = Vec::with_capacity(seekhead_len as usize);
    let mut body = Vec::new();
    for (id, at) in &offsets {
        let seek = [el(ID_SEEK_ID, &id_bytes(*id)), uint8_el(ID_SEEK_POS, *at)].concat();
        body.extend(el(ID_SEEK, &seek));
    }
    seekhead.extend(id_bytes(ID_SEEKHEAD));
    seekhead.extend(encode_size(body.len() as u64, 1));
    seekhead.extend(body);
    debug_assert_eq!(seekhead.len() as u64, seekhead_len);
    debug_assert_eq!(clusters_at, seekhead_len + meta.iter().map(|(_, b)| b.len() as u64).sum::<u64>());

    let mut w = BufWriter::with_capacity(1 << 20, File::create(dst)?);
    w.write_all(&lay.ebml)?;
    w.write_all(&id_bytes(ID_SEGMENT))?;
    w.write_all(&encode_size(seg_payload, 8))?;
    w.write_all(&seekhead)?;
    for (_, b) in &meta {
        w.write_all(b)?;
    }
    let mut f = s.f;
    for (i, (a, b)) in lay.clusters.iter().enumerate() {
        if i % 64 == 63 && stop.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "stopped"));
        }
        f.seek(SeekFrom::Start(lay.seg_data + a))?;
        let n = io::copy(&mut (&mut f).take(b - a), &mut w)?;
        if n != b - a {
            return Err(bad("source shrank while copying"));
        }
    }
    w.write_all(&cues)?;
    let file = w.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn video_entry(title: Option<&str>, with_projection: bool) -> Vec<u8> {
        let mut video = [el(0xB0, &[0x02, 0x80]), el(0xBA, &[0x01, 0x68]), el(ID_STEREO_MODE, &[3])].concat();
        if with_projection {
            video.extend(projection_element());
        }
        let mut body = [el(0xD7, &[1]), el(ID_TRACK_TYPE, &[1])].concat();
        if let Some(t) = title {
            body.extend(el(ID_NAME, t.as_bytes()));
        }
        body.extend(el(ID_VIDEO, &video));
        body.extend(el(0x63A2, &[1, 2, 3, 4]));
        el(ID_TRACK_ENTRY, &body)
    }

    fn audio_entry() -> Vec<u8> {
        el(ID_TRACK_ENTRY, &[el(0xD7, &[2]), el(ID_TRACK_TYPE, &[2])].concat())
    }

    fn ids(b: &[u8]) -> Vec<u32> {
        children(b, 0, b.len()).unwrap().iter().map(|k| k.id).collect()
    }

    #[test]
    fn vint_and_element_encoding() {
        assert_eq!(read_size(&[0x81], 0), Some((1, 1)));
        assert_eq!(read_size(&[0x40, 0x7F], 0), Some((127, 2)));
        assert_eq!(read_size(&[0xFF], 0), Some((u64::MAX, 1)));
        assert_eq!(min_size_width(126), 1);
        assert_eq!(min_size_width(127), 2);
        assert_eq!(encode_size(127, 2), vec![0x40, 0x7F]);
        assert_eq!(id_bytes(ID_SEGMENT), vec![0x18, 0x53, 0x80, 0x67]);
        assert_eq!(id_bytes(0xAE), vec![0xAE]);
        assert_eq!(uint_el(0xD7, 0), vec![0xD7, 0x81, 0]);
        assert_eq!(uint_el(0xD7, 0x1234), vec![0xD7, 0x82, 0x12, 0x34]);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(projection_element().len(), 40);
    }

    #[test]
    fn vr_marks_first_video_track_only() {
        let tracks = [el(ID_CRC32, &[0; 4]), audio_entry(), video_entry(Some(LEGACY_PAD_TITLE), true), video_entry(None, false)].concat();
        let out = vr_tracks(&tracks).unwrap();
        assert_eq!(ids(&out), vec![ID_TRACK_ENTRY; 3], "CRC dropped");
        let kids = children(&out, 0, out.len()).unwrap();
        let first = kids[1];
        let tk = children(&out, first.data_start, first.data_end).unwrap();
        assert!(!tk.iter().any(|c| c.id == ID_NAME), "legacy padding title dropped");
        let v = tk.iter().find(|c| c.id == ID_VIDEO).unwrap();
        let vk = children(&out, v.data_start, v.data_end).unwrap();
        assert_eq!(vk.iter().map(|k| k.id).collect::<Vec<_>>(), vec![0xB0, 0xBA, ID_STEREO_MODE, ID_PROJECTION]);
        assert_eq!(vk[2].data(&out), &[1]);
        // the second video track is untouched
        assert_eq!(kids[2].raw(&out), &video_entry(None, false)[..]);
        // idempotent
        assert_eq!(vr_tracks(&out).unwrap(), out);
        assert!(vr_tracks(&audio_entry()).is_err());
        assert!(vr_tracks(&[0xAE, 0x90, 1]).is_err());
    }

    #[test]
    fn tags_are_merged_and_replaced() {
        let simple = |n: &str, v: &str| el(ID_SIMPLE_TAG, &[el(ID_TAG_NAME, n.as_bytes()), el(ID_TAG_STRING, v.as_bytes())].concat());
        let global = el(ID_TAG, &[el(ID_TARGETS, &[]), simple("THUMBNAILED", "old"), simple("ENCODER", "x")].concat());
        let only_old = el(ID_TAG, &[el(ID_TARGETS, &[]), simple("THUMBNAILED", "old")].concat());
        let track = el(ID_TAG, &[el(ID_TARGETS, &uint_el(0x63C5, 7)), simple("THUMBNAILED", "keep")].concat());
        let out = merged_tags(&[[global, only_old].concat(), track.clone()], Some(("THUMBNAILED", "done")));
        let s = String::from_utf8_lossy(&out);
        assert_eq!(s.matches("THUMBNAILED").count(), 2, "one global + the track-scoped one");
        assert!(s.contains("ENCODER") && s.contains("keep") && s.contains("done") && !s.contains("old"));
        assert_eq!(ids(&out), vec![ID_TAG; 3]);
        assert!(merged_tags(&[], None).is_empty());
        assert_eq!(merged_tags(&[track.clone()], None), track);
    }

    #[test]
    fn cue_positions_follow_their_clusters() {
        let point = |t: u64, pos: u64| el(ID_CUE_POINT, &[uint_el(0xB3, t), el(ID_CUE_TRACK_POS, &[uint_el(0xF7, 1), uint_el(ID_CUE_CLUSTER_POS, pos)].concat())].concat());
        let cues = [point(0, 100), point(1000, 250), point(2000, 999)].concat();
        let out = remap_cues(&cues, &|old| (old < 500).then_some(old + 7));
        let pts = children(&out, 0, out.len()).unwrap();
        assert_eq!(pts.len(), 2, "the cue into a dropped cluster is removed");
        let tp = children(&out, pts[1].data_start, pts[1].data_end).unwrap();
        let tk = children(&out, tp[1].data_start, tp[1].data_end).unwrap();
        assert_eq!(read_uint(tk[1].data(&out)), 257);
    }

    #[test]
    fn rewrite_round_trip_and_damage() {
        let d = crate::testmedia::dir("mkvpatch");
        let src = d.join("a.mkv");
        crate::testmedia::write_mkv(&src, 3.0, 25, true);
        let out = d.join("b.mkv");
        let stop = AtomicBool::new(false);
        let jpeg = [0xFF, 0xD8, 0xFF, 0xD9];
        rewrite(&src, &out, &Finalize { cover: Some(&jpeg), vr: true, tag: Some(("THUMBNAILED", "done")) }, &stop).unwrap();
        let p = sm_decode::probe(&out).unwrap();
        assert!(p.tags.iter().any(|(k, v)| k == "THUMBNAILED" && v == "done"));
        assert!(p.streams.iter().any(|s| s.attached_pic));
        // A second pass over the output keeps one cover and one tag.
        let again = d.join("c.mkv");
        rewrite(&out, &again, &Finalize { cover: Some(&jpeg), vr: true, tag: Some(("THUMBNAILED", "done")) }, &stop).unwrap();
        let bytes = std::fs::read(&again).unwrap();
        let count = |needle: &[u8]| bytes.windows(needle.len()).filter(|w| *w == needle).count();
        assert_eq!((count(b"cover.jpg"), count(b"THUMBNAILED")), (1, 1));
        assert_eq!(count(&projection_element()), 1);
        // Seeking through the rewritten cues still lands on keyframes.
        let mut r = crate::media::open_reader(&again).unwrap();
        r.seek(1_500_000_000).unwrap();
        assert!(crate::media::next_packet(r.as_mut()).is_some());

        // Truncation drops the cut cluster but keeps the rest.
        let full = std::fs::read(&src).unwrap();
        let cut = d.join("cut.mkv");
        std::fs::write(&cut, &full[..full.len() * 2 / 3]).unwrap();
        let cut_out = d.join("cut_out.mkv");
        rewrite(&cut, &cut_out, &Finalize { tag: Some(("A", "b")), ..Default::default() }, &stop).unwrap();
        assert!(crate::media::probe_file(&cut_out).is_some());
        for junk in [&b"not matroska"[..], &full[..40]] {
            let j = d.join("junk.mkv");
            std::fs::write(&j, junk).unwrap();
            assert!(rewrite(&j, &d.join("junk_out.mkv"), &Finalize::default(), &stop).is_err());
        }
        let stopped = AtomicBool::new(true);
        let _ = rewrite(&src, &d.join("stopped.mkv"), &Finalize::default(), &stopped);
        let _ = std::fs::remove_dir_all(&d);
    }
}
