//! Minimal in-place Matroska patch: add the equirectangular `Projection`
//! element to the first video track.
//!
//! The C++ tool set VR 180 SBS metadata with its in-place EBML editor
//! (`mkv::setVR180SBS`: StereoMode=1 plus Projection{Type=1, Yaw/Pitch/Roll
//! = 0}). FFmpeg writes StereoMode from the `stereo_mode` tag but cannot add
//! a Projection in a stream copy, so the finalising remux reserves room in
//! the video TrackEntry — a throw-away track `Name` of [`PAD_TITLE`] — and
//! this module swaps that padding for the Projection element. The TrackEntry
//! keeps its exact size, so nothing else in the file moves; the Tracks CRC-32
//! (FFmpeg writes one) is recomputed.

use std::fs::OpenOptions;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Track title FFmpeg is asked to write so the TrackEntry has spare bytes.
/// Must be longer than [`projection_element`] (40 bytes).
pub const PAD_TITLE: &str = "VR 180 SBS left-right equirectangular (padding) ";

const ID_SEGMENT: u32 = 0x1853_8067;
const ID_TRACKS: u32 = 0x1654_AE6B;
const ID_CLUSTER: u32 = 0x1F43_B675;
const ID_TRACK_ENTRY: u32 = 0xAE;
const ID_TRACK_TYPE: u32 = 0x83;
const ID_NAME: u32 = 0x536E;
const ID_VIDEO: u32 = 0xE0;
const ID_PROJECTION: u32 = 0x7670;
const ID_CRC32: u32 = 0xBF;
const ID_VOID: u32 = 0xEC;

/// Largest Tracks element we are willing to load.
const MAX_TRACKS_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PatchOutcome {
    /// Projection written (and the padding title removed).
    Patched,
    /// The video track already carried a Projection; nothing to add.
    AlreadyPresent,
    /// No spare bytes in the TrackEntry (padding title missing).
    NoRoom,
    NoVideoTrack,
    /// Not Matroska, or the header could not be parsed.
    Malformed,
}

/// `Projection { ProjectionType = 1 (equirectangular), PoseYaw = PosePitch =
/// PoseRoll = 0.0 }` — the same element the original wrote.
pub fn projection_element() -> Vec<u8> {
    let mut payload = vec![0x76, 0x71, 0x81, 0x01];
    for id in [0x73u8, 0x74, 0x75] {
        payload.extend_from_slice(&[0x76, id, 0x88]);
        payload.extend_from_slice(&0f64.to_be_bytes());
    }
    let mut el = vec![0x76, 0x70, 0x80 | payload.len() as u8];
    el.extend_from_slice(&payload);
    el
}

#[derive(Debug, Clone, Copy)]
struct El {
    id: u32,
    start: usize,
    data_start: usize,
    data_end: usize,
}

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

fn read_uint(b: &[u8]) -> u64 {
    b.iter().take(8).fold(0u64, |v, x| (v << 8) | *x as u64)
}

/// An EBML Void element occupying exactly `total` bytes (`total >= 2`).
fn void_element(total: usize) -> Vec<u8> {
    let mut out = vec![ID_VOID as u8];
    if total - 2 <= 126 {
        out.extend(encode_size((total - 2) as u64, 1));
    } else {
        out.extend(encode_size((total - 3) as u64, 2));
    }
    out.resize(total, 0);
    out
}

/// IEEE CRC-32 (as used by the EBML CRC-32 element, stored little-endian).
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

/// Rewrite one video TrackEntry payload in place (same length): drop the
/// padding title and any Void, append the Projection to the Video master.
fn patch_track_entry(entry: &mut [u8]) -> PatchOutcome {
    let Some(kids) = children(entry, 0, entry.len()) else {
        return PatchOutcome::Malformed;
    };
    let mut body: Vec<u8> = Vec::with_capacity(entry.len());
    let mut video: Option<(usize, Vec<u8>)> = None; // (offset in body, new Video payload)
    let mut had_projection = false;
    let mut had_padding = false;
    for k in &kids {
        let data = &entry[k.data_start..k.data_end];
        if k.id == ID_VOID {
            continue;
        }
        if k.id == ID_NAME && data == PAD_TITLE.as_bytes() {
            had_padding = true;
            continue;
        }
        if k.id == ID_VIDEO && video.is_none() {
            let Some(vkids) = children(entry, k.data_start, k.data_end) else {
                return PatchOutcome::Malformed;
            };
            had_projection = vkids.iter().any(|c| c.id == ID_PROJECTION);
            let mut payload = data.to_vec();
            if !had_projection {
                payload.extend(projection_element());
            }
            video = Some((body.len(), payload));
            continue;
        }
        body.extend_from_slice(&entry[k.start..k.data_end]);
    }
    let Some((video_at, payload)) = video else {
        return PatchOutcome::NoVideoTrack;
    };
    if had_projection && !had_padding {
        return PatchOutcome::AlreadyPresent;
    }

    let mut width = min_size_width(payload.len() as u64);
    let needed = body.len() + 1 + width + payload.len();
    if needed > entry.len() {
        return PatchOutcome::NoRoom;
    }
    let mut slack = entry.len() - needed;
    if slack == 1 {
        // A Void needs two bytes: widen the Video size field instead.
        width += 1;
        slack = 0;
    }
    let mut out = Vec::with_capacity(entry.len());
    out.extend_from_slice(&body[..video_at]);
    out.push(ID_VIDEO as u8);
    out.extend(encode_size(payload.len() as u64, width));
    out.extend_from_slice(&payload);
    out.extend_from_slice(&body[video_at..]);
    if slack >= 2 {
        out.extend(void_element(slack));
    }
    debug_assert_eq!(out.len(), entry.len());
    entry.copy_from_slice(&out);
    if had_projection {
        PatchOutcome::AlreadyPresent
    } else {
        PatchOutcome::Patched
    }
}

/// Patch the payload of a `Tracks` element in place (length unchanged).
/// Returns the outcome and whether `tracks` was modified.
pub fn patch_tracks(tracks: &mut [u8]) -> (PatchOutcome, bool) {
    let Some(kids) = children(tracks, 0, tracks.len()) else {
        return (PatchOutcome::Malformed, false);
    };
    let crc = kids.first().filter(|k| k.id == ID_CRC32 && k.data_end - k.data_start == 4).copied();
    for k in kids.iter().filter(|k| k.id == ID_TRACK_ENTRY) {
        let Some(tk) = children(tracks, k.data_start, k.data_end) else {
            return (PatchOutcome::Malformed, false);
        };
        let is_video = tk
            .iter()
            .any(|c| c.id == ID_TRACK_TYPE && read_uint(&tracks[c.data_start..c.data_end]) == 1);
        if !is_video {
            continue;
        }
        let before = tracks[k.data_start..k.data_end].to_vec();
        let outcome = patch_track_entry(&mut tracks[k.data_start..k.data_end]);
        let modified = tracks[k.data_start..k.data_end] != before[..];
        if modified {
            if let Some(c) = crc {
                let sum = crc32(&tracks[c.data_end..]);
                tracks[c.data_start..c.data_end].copy_from_slice(&sum.to_le_bytes());
            }
        }
        return (outcome, modified); // first video track only
    }
    (PatchOutcome::NoVideoTrack, false)
}

/// Locate the Tracks element of `path` and add the Projection in place.
pub fn set_equirect_projection(path: &Path) -> io::Result<PatchOutcome> {
    let mut f = OpenOptions::new().read(true).write(true).open(path)?;
    let file_len = f.metadata()?.len();
    let mut head = [0u8; 16];

    // Read one element header at `pos`: (id, data offset, data size).
    let mut header_at = |f: &mut std::fs::File, pos: u64| -> io::Result<Option<(u32, u64, u64)>> {
        if pos >= file_len {
            return Ok(None);
        }
        f.seek(SeekFrom::Start(pos))?;
        let n = {
            let mut got = 0;
            while got < head.len() {
                match f.read(&mut head[got..])? {
                    0 => break,
                    r => got += r,
                }
            }
            got
        };
        let b = &head[..n];
        let Some((id, il)) = read_id(b, 0) else { return Ok(None) };
        let Some((size, sl)) = read_size(b, il) else { return Ok(None) };
        Ok(Some((id, pos + (il + sl) as u64, size)))
    };

    let Some((ebml_id, ebml_data, ebml_size)) = header_at(&mut f, 0)? else {
        return Ok(PatchOutcome::Malformed);
    };
    if ebml_id != 0x1A45_DFA3 || ebml_size == u64::MAX {
        return Ok(PatchOutcome::Malformed);
    }
    let Some((seg_id, seg_data, _)) = header_at(&mut f, ebml_data + ebml_size)? else {
        return Ok(PatchOutcome::Malformed);
    };
    if seg_id != ID_SEGMENT {
        return Ok(PatchOutcome::Malformed);
    }

    let mut pos = seg_data;
    while let Some((id, data, size)) = header_at(&mut f, pos)? {
        if id == ID_CLUSTER || size == u64::MAX {
            break;
        }
        if id == ID_TRACKS {
            if size > MAX_TRACKS_BYTES || data + size > file_len {
                return Ok(PatchOutcome::Malformed);
            }
            let mut tracks = vec![0u8; size as usize];
            f.seek(SeekFrom::Start(data))?;
            f.read_exact(&mut tracks)?;
            let (outcome, modified) = patch_tracks(&mut tracks);
            if modified {
                f.seek(SeekFrom::Start(data))?;
                f.write_all(&tracks)?;
                f.flush()?;
            }
            return Ok(outcome);
        }
        pos = data + size;
    }
    Ok(PatchOutcome::NoVideoTrack)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: &[u8], data: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend(encode_size(data.len() as u64, min_size_width(data.len() as u64)));
        v.extend_from_slice(data);
        v
    }

    fn video_entry(title: Option<&str>, with_projection: bool) -> Vec<u8> {
        let mut video = [el(&[0xB0], &[0x02, 0x80]), el(&[0xBA], &[0x01, 0x68]), el(&[0x53, 0xB8], &[1])].concat();
        if with_projection {
            video.extend(projection_element());
        }
        let mut body = [el(&[0xD7], &[1]), el(&[0x83], &[1])].concat();
        if let Some(t) = title {
            body.extend(el(&[0x53, 0x6E], t.as_bytes()));
        }
        body.extend(el(&[0xE0], &video));
        body.extend(el(&[0x63, 0xA2], &[1, 2, 3, 4]));
        el(&[0xAE], &body)
    }

    fn audio_entry() -> Vec<u8> {
        el(&[0xAE], &[el(&[0xD7], &[2]), el(&[0x83], &[2])].concat())
    }

    /// Tracks payload with a leading CRC-32 element.
    fn tracks_payload(entries: &[Vec<u8>]) -> Vec<u8> {
        let body = entries.concat();
        let mut t = el(&[0xBF], &crc32(&body).to_le_bytes());
        t.extend(body);
        t
    }

    fn video_children(tracks: &[u8]) -> (Vec<u32>, Vec<u32>) {
        let kids = children(tracks, 0, tracks.len()).unwrap();
        let tk = kids
            .iter()
            .filter(|k| k.id == ID_TRACK_ENTRY)
            .map(|te| children(tracks, te.data_start, te.data_end).unwrap())
            .find(|tk| tk.iter().any(|k| k.id == ID_VIDEO))
            .unwrap();
        let v = tk.iter().find(|k| k.id == ID_VIDEO).unwrap();
        let vk = children(tracks, v.data_start, v.data_end).unwrap();
        (tk.iter().map(|k| k.id).collect(), vk.iter().map(|k| k.id).collect())
    }

    #[test]
    fn vint_round_trip() {
        assert_eq!(read_size(&[0x81], 0), Some((1, 1)));
        assert_eq!(read_size(&[0x40, 0x7F], 0), Some((127, 2)));
        assert_eq!(read_size(&[0xFF], 0), Some((u64::MAX, 1)));
        assert_eq!(read_size(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF], 0), Some((u64::MAX, 8)));
        assert_eq!(min_size_width(126), 1);
        assert_eq!(min_size_width(127), 2);
        assert_eq!(encode_size(127, 2), vec![0x40, 0x7F]);
        assert_eq!(encode_size(5, 1), vec![0x85]);
        assert_eq!(read_id(&[0x1A, 0x45, 0xDF, 0xA3], 0), Some((0x1A45_DFA3, 4)));
        assert_eq!(read_id(&[0x76, 0x70], 0), Some((0x7670, 2)));
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert!(PAD_TITLE.len() > projection_element().len());
        assert_eq!(projection_element().len(), 40);
    }

    #[test]
    fn projection_replaces_padding_title() {
        let mut tracks = tracks_payload(&[audio_entry(), video_entry(Some(PAD_TITLE), false)]);
        let len = tracks.len();
        let (outcome, modified) = patch_tracks(&mut tracks);
        assert_eq!((outcome, modified), (PatchOutcome::Patched, true));
        assert_eq!(tracks.len(), len);
        let (entry_ids, video_ids) = video_children(&tracks);
        assert!(!entry_ids.contains(&ID_NAME), "padding title must be gone");
        assert!(entry_ids.contains(&0x63A2), "CodecPrivate kept");
        assert_eq!(entry_ids.last(), Some(&ID_VOID), "leftover space becomes a Void");
        assert_eq!(video_ids, vec![0xB0, 0xBA, 0x53B8, ID_PROJECTION]);
        // CRC-32 covers everything after the CRC element
        assert_eq!(&tracks[2..6], &crc32(&tracks[6..]).to_le_bytes());
        // idempotent
        let copy = tracks.clone();
        assert_eq!(patch_tracks(&mut tracks), (PatchOutcome::AlreadyPresent, false));
        assert_eq!(tracks, copy);
    }

    #[test]
    fn existing_projection_only_drops_the_padding() {
        let mut tracks = tracks_payload(&[video_entry(Some(PAD_TITLE), true)]);
        assert_eq!(patch_tracks(&mut tracks), (PatchOutcome::AlreadyPresent, true));
        let (entry_ids, video_ids) = video_children(&tracks);
        assert!(!entry_ids.contains(&ID_NAME));
        assert_eq!(video_ids.iter().filter(|i| **i == ID_PROJECTION).count(), 1);
    }

    #[test]
    fn no_room_and_foreign_titles_are_left_alone() {
        for title in [None, Some("my own title that is long enough to hold a projection element")] {
            let mut tracks = tracks_payload(&[video_entry(title, false)]);
            let copy = tracks.clone();
            assert_eq!(patch_tracks(&mut tracks), (PatchOutcome::NoRoom, false));
            assert_eq!(tracks, copy);
        }
        let mut audio_only = tracks_payload(&[audio_entry()]);
        assert_eq!(patch_tracks(&mut audio_only), (PatchOutcome::NoVideoTrack, false));
        let mut junk = vec![0xAE, 0x90, 1, 2];
        assert_eq!(patch_tracks(&mut junk).0, PatchOutcome::Malformed);
    }

    #[test]
    fn one_spare_byte_widens_the_video_size() {
        // Padding exactly one byte longer than the Projection element.
        let mut entry = video_entry(None, false);
        let hdr = 2; // 0xAE + 1-byte size
        let mut body = entry.split_off(hdr);
        body.extend(void_element(projection_element().len() + 1));
        let mut tracks = el(&[0xAE], &body);
        let len = tracks.len();
        assert_eq!(patch_tracks(&mut tracks), (PatchOutcome::Patched, true));
        assert_eq!(tracks.len(), len);
        let (entry_ids, video_ids) = video_children(&tracks);
        assert!(!entry_ids.contains(&ID_VOID));
        assert!(video_ids.contains(&ID_PROJECTION));
    }

    #[test]
    fn file_patch_round_trip() {
        let dir = std::env::temp_dir().join(format!("sh_mkvpatch_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.mkv");
        let tracks = tracks_payload(&[video_entry(Some(PAD_TITLE), false)]);
        let seg_body = [
            el(&[0x15, 0x49, 0xA9, 0x66], &[0x2A, 0xD7, 0xB1, 0x83, 0x0F, 0x42, 0x40]), // Info
            el(&[0x16, 0x54, 0xAE, 0x6B], &tracks),
            el(&[0x1F, 0x43, 0xB6, 0x75], &[0xE7, 0x81, 0x00]), // Cluster
        ]
        .concat();
        let file = [el(&[0x1A, 0x45, 0xDF, 0xA3], &[0x42, 0x82, 0x88, b'm', b'a', b't', b'r', b'o', b's', b'k', b'a']), el(&[0x18, 0x53, 0x80, 0x67], &seg_body)].concat();
        std::fs::write(&path, &file).unwrap();
        assert_eq!(set_equirect_projection(&path).unwrap(), PatchOutcome::Patched);
        let after = std::fs::read(&path).unwrap();
        assert_eq!(after.len(), file.len());
        assert!(after.windows(4).any(|w| w == [0x76, 0x70, 0xA5, 0x76]));
        assert_eq!(set_equirect_projection(&path).unwrap(), PatchOutcome::AlreadyPresent);
        std::fs::write(&path, b"not matroska at all").unwrap();
        assert_eq!(set_equirect_projection(&path).unwrap(), PatchOutcome::Malformed);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
