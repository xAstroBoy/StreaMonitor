//! ISO BMFF (MP4 / MOV) reader for progressive files with a `moov` sample
//! table. Fragmented files are left to the fallback.
//!
//! TODO-replace with sm-media's MP4 reader once it is exported.

use super::{Attachment, ContainerInfo, Demuxer, TrackExtra};
use crate::error::{Error, Result};
use crate::params::{self, ColorInfo};
use bytes::Bytes;
use sm_media::{Codec, Packet, TrackInfo, TrackKind};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAX_MOOV: u64 = 256 << 20;
const MAX_SAMPLE: u32 = 64 << 20;

/// Boxes of an in-memory buffer: (type, payload). Tolerant of truncation.
fn boxes(d: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + 8 <= d.len() {
        let size32 = u32::from_be_bytes(d[pos..pos + 4].try_into().unwrap()) as u64;
        let kind: [u8; 4] = d[pos + 4..pos + 8].try_into().unwrap();
        let (header, size) = match size32 {
            0 => (8u64, (d.len() - pos) as u64),
            1 => {
                if pos + 16 > d.len() {
                    break;
                }
                (16, u64::from_be_bytes(d[pos + 8..pos + 16].try_into().unwrap()))
            }
            s => (8, s),
        };
        if size < header {
            break;
        }
        let end = (pos as u64).saturating_add(size).min(d.len() as u64) as usize;
        out.push((kind, &d[pos + header as usize..end]));
        pos = end;
    }
    out
}

fn child<'a>(d: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(d).into_iter().find(|(k, _)| k == kind).map(|(_, v)| v)
}

fn be32(d: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(at..at + 4)?.try_into().ok()?))
}
fn be64(d: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(d.get(at..at + 8)?.try_into().ok()?))
}
fn be16(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(at..at + 2)?.try_into().ok()?))
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    offset: u64,
    size: u32,
    pts: i64,
    key: bool,
}

struct Track {
    info: TrackInfo,
    samples: Vec<Sample>,
    nal_length_size: Option<usize>,
}

pub struct Mp4Demuxer {
    file: File,
    len: u64,
    tracks: Vec<Track>,
    track_infos: Vec<TrackInfo>,
    info: ContainerInfo,
    /// (offset, track index, sample index) in file order.
    order: Vec<(u64, u16, u32)>,
    cursor: usize,
    filter: Option<u32>,
}

impl Mp4Demuxer {
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut pos = 0u64;
        let mut moov = None;
        let mut ftyp = None;
        let mut fragmented = false;
        while pos + 8 <= len {
            file.seek(SeekFrom::Start(pos))?;
            let mut h = [0u8; 16];
            let n = file.read(&mut h)?;
            if n < 8 {
                break;
            }
            let size32 = be32(&h, 0).unwrap_or(0) as u64;
            let kind: [u8; 4] = h[4..8].try_into().unwrap();
            let (header, size) = match size32 {
                0 => (8, len - pos),
                1 if n >= 16 => (16, be64(&h, 8).unwrap_or(0)),
                s => (8, s),
            };
            if size < header {
                break;
            }
            match &kind {
                b"moov" if size <= MAX_MOOV => {
                    file.seek(SeekFrom::Start(pos + header))?;
                    let mut buf = Vec::new();
                    (&mut file).take(size - header).read_to_end(&mut buf)?;
                    moov = Some(buf);
                }
                b"ftyp" if size <= 4096 => {
                    file.seek(SeekFrom::Start(pos + header))?;
                    let mut buf = Vec::new();
                    (&mut file).take(size - header).read_to_end(&mut buf)?;
                    ftyp = Some(buf);
                }
                b"moof" => fragmented = true,
                _ => {}
            }
            pos = pos.saturating_add(size);
        }
        let moov = moov.ok_or_else(|| if fragmented { Error::unsupported("fragmented MP4") } else { Error::invalid("no moov box (file not finalized?)") })?;
        let mut me = Self { file, len, tracks: Vec::new(), track_infos: Vec::new(), info: ContainerInfo { format_name: "mov,mp4,m4a,3gp,3g2,mj2".into(), indexed: true, ..Default::default() }, order: Vec::new(), cursor: 0, filter: None };
        if let Some(f) = ftyp {
            if f.len() >= 8 {
                me.info.tags.push(("major_brand".into(), String::from_utf8_lossy(&f[..4]).trim().to_string()));
                me.info.tags.push(("minor_version".into(), be32(&f, 4).unwrap_or(0).to_string()));
                let brands: String = f[8..].chunks_exact(4).map(|c| String::from_utf8_lossy(c).to_string()).collect();
                me.info.tags.push(("compatible_brands".into(), brands));
            }
        }
        me.parse_moov(&moov);
        if me.tracks.iter().all(|t| t.samples.is_empty()) && fragmented {
            return Err(Error::unsupported("fragmented MP4"));
        }
        for (ti, t) in me.tracks.iter().enumerate() {
            for (si, s) in t.samples.iter().enumerate() {
                me.order.push((s.offset, ti as u16, si as u32));
            }
        }
        me.order.sort_unstable();
        me.track_infos = me.tracks.iter().map(|t| t.info.clone()).collect();
        Ok(me)
    }

    fn parse_moov(&mut self, moov: &[u8]) {
        let mut movie_ts = 1000;
        if let Some(mvhd) = child(moov, b"mvhd") {
            let (ts, dur) = if mvhd.first() == Some(&1) { (be32(mvhd, 20), be64(mvhd, 24)) } else { (be32(mvhd, 12), be32(mvhd, 16).map(|d| d as u64)) };
            if let Some(ts) = ts.filter(|&t| t > 0) {
                movie_ts = ts;
            }
            if let (Some(ts), Some(dur)) = (ts, dur) {
                if ts > 0 && dur > 0 && dur != u32::MAX as u64 && dur != u64::MAX {
                    self.info.duration = Some(dur as f64 / ts as f64);
                }
            }
        }
        for (kind, trak) in boxes(moov) {
            if &kind == b"trak" {
                self.parse_trak(trak, movie_ts);
            } else if &kind == b"udta" {
                self.parse_udta(trak);
            }
        }
    }

    fn parse_udta(&mut self, udta: &[u8]) {
        let Some(meta) = child(udta, b"meta") else { return };
        // ISO meta is a full box; QuickTime's is not.
        let meta = if meta.get(4..8) == Some(b"hdlr") { meta } else { meta.get(4..).unwrap_or(&[]) };
        let Some(ilst) = child(meta, b"ilst") else { return };
        for (kind, item) in boxes(ilst) {
            let data = boxes(item).into_iter().find(|(k, _)| k == b"data").map(|(_, v)| v);
            let Some(data) = data.filter(|d| d.len() >= 8) else { continue };
            let (ty, value) = (be32(data, 0).unwrap_or(0) & 0xFFFFFF, &data[8..]);
            if &kind == b"covr" {
                let mime = if ty == 14 || value.starts_with(b"\x89PNG") { "image/png" } else { "image/jpeg" };
                self.info.attachments.push(Attachment { name: "cover".into(), mime: mime.into(), size: value.len() as u64, uid: 0, description: String::new() });
                continue;
            }
            let key = match &kind {
                b"\xa9nam" => "title".to_string(),
                b"\xa9too" => "encoder".into(),
                b"\xa9ART" => "artist".into(),
                b"\xa9alb" => "album".into(),
                b"\xa9cmt" => "comment".into(),
                b"\xa9day" => "date".into(),
                b"desc" => "description".into(),
                b"----" => match boxes(item).into_iter().find(|(k, _)| k == b"name") {
                    Some((_, n)) if n.len() > 4 => String::from_utf8_lossy(&n[4..]).to_string(),
                    _ => continue,
                },
                k => String::from_utf8_lossy(k).trim_start_matches('\u{a9}').to_string(),
            };
            if ty == 1 || ty == 0 {
                self.info.tags.push((key, String::from_utf8_lossy(value).to_string()));
            }
        }
    }

    fn parse_trak(&mut self, trak: &[u8], movie_ts: u32) {
        let mut extra = TrackExtra::default();
        let mut info = super::blank_track();
        if let Some(tkhd) = child(trak, b"tkhd") {
            let v1 = tkhd.first() == Some(&1);
            info.id = be32(tkhd, if v1 { 20 } else { 12 }).unwrap_or(0);
            let m = if v1 { 52 } else { 40 };
            if let (Some(a), Some(b)) = (be32(tkhd, m), be32(tkhd, m + 4)) {
                let (a, b) = (a as i32 as f64, b as i32 as f64);
                extra.rotation = -(b.atan2(a).to_degrees().round() as i32);
            }
        }
        let Some(mdia) = child(trak, b"mdia") else { return };
        let mut duration = None;
        if let Some(mdhd) = child(mdia, b"mdhd") {
            let v1 = mdhd.first() == Some(&1);
            info.timescale = be32(mdhd, if v1 { 20 } else { 12 }).unwrap_or(1000).max(1);
            duration = if v1 { be64(mdhd, 24) } else { be32(mdhd, 16).map(|d| d as u64) };
        }
        let handler = child(mdia, b"hdlr").and_then(|h| h.get(8..12)).map(|h| [h[0], h[1], h[2], h[3]]).unwrap_or([0; 4]);
        extra.codec_type = match &handler {
            b"vide" => "video",
            b"soun" => "audio",
            b"subt" | b"text" | b"sbtl" => "subtitle",
            _ => return,
        };
        info.kind = if extra.codec_type == "audio" { TrackKind::Audio } else { TrackKind::Video };
        let Some(stbl) = child(mdia, b"minf").and_then(|m| child(m, b"stbl")) else { return };
        let mut nal_length_size = None;
        if let Some(stsd) = child(stbl, b"stsd") {
            if let Some((fmt, entry)) = boxes(stsd.get(8..).unwrap_or(&[])).into_iter().next() {
                let fmt_s = String::from_utf8_lossy(&fmt).to_string();
                match &fmt {
                    b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"mp4v" | b"jpeg" | b"mjpa" | b"av01" | b"vp09" => {
                        info.width = be16(entry, 24).map(|v| v as u32);
                        info.height = be16(entry, 26).map(|v| v as u32);
                        let kids = boxes(entry.get(78..).unwrap_or(&[]));
                        for (k, v) in &kids {
                            match k {
                                b"avcC" => {
                                    info.codec_private = Some(Bytes::copy_from_slice(v));
                                    nal_length_size = params::parse_avcc(v).map(|c| c.nal_length_size);
                                }
                                b"hvcC" => {
                                    info.codec_private = Some(Bytes::copy_from_slice(v));
                                    nal_length_size = params::parse_hvcc(v).map(|c| c.nal_length_size);
                                }
                                b"colr" if v.get(..4) == Some(b"nclx") => {
                                    if let (Some(m), Some(r)) = (be16(v, 8), v.get(10)) {
                                        extra.color = Some(ColorInfo::from_h273(m as u8, r & 0x80 != 0));
                                    }
                                }
                                b"st3d" => extra.stereo_mode = v.get(4).map(|&m| m as u64),
                                b"sv3d" => extra.projection_type = Some(1),
                                _ => {}
                            }
                        }
                        info.codec = match &fmt {
                            b"avc1" | b"avc3" => Codec::H264,
                            b"hvc1" | b"hev1" => Codec::Hevc,
                            _ => Codec::Unknown,
                        };
                        extra.codec_name = match &fmt {
                            b"mp4v" => "mpeg4".into(),
                            b"jpeg" | b"mjpa" => "mjpeg".into(),
                            b"av01" => "av1".into(),
                            b"vp09" => "vp9".into(),
                            _ => super::codec_name(info.codec).into(),
                        };
                    }
                    _ if extra.codec_type == "audio" => {
                        let version = be16(entry, 8).unwrap_or(0);
                        info.channels = be16(entry, 16).map(|c| c as u8);
                        info.sample_rate = be32(entry, 24).map(|r| r >> 16);
                        let skip = match version {
                            1 => 44,
                            2 => 64,
                            _ => 28,
                        };
                        info.codec = match &fmt {
                            b"mp4a" => Codec::Aac,
                            b"Opus" => Codec::Opus,
                            b".mp3" => Codec::Mp3,
                            _ => Codec::Unknown,
                        };
                        if info.codec == Codec::Aac {
                            if let Some(esds) = child(entry.get(skip..).unwrap_or(&[]), b"esds") {
                                // objectTypeIndication 0x6B / 0x69 is MP3 inside mp4a.
                                if let Some(i) = esds.windows(1).position(|w| w[0] == 0x04) {
                                    let oti = esds.get(i + 2).copied();
                                    if matches!(oti, Some(0x6B) | Some(0x69)) {
                                        info.codec = Codec::Mp3;
                                    }
                                }
                            }
                        }
                        extra.codec_name = match info.codec {
                            Codec::Unknown => fmt_s.trim().to_lowercase(),
                            c => super::codec_name(c).into(),
                        };
                    }
                    _ => extra.codec_name = fmt_s.trim().to_lowercase(),
                }
            }
        }
        let mut samples = build_samples(stbl).unwrap_or_default();
        let mut shift = child(trak, b"edts").and_then(|e| child(e, b"elst")).map_or(0, |elst| edit_shift(elst, movie_ts, info.timescale));
        if info.kind == TrackKind::Audio {
            // An audio edit that starts late is encoder priming: players
            // (and ffmpeg) skip those samples rather than move the timeline.
            shift = shift.max(0);
        }
        if shift != 0 {
            for s in &mut samples {
                s.pts += shift;
            }
        }
        if extra.codec_type == "video" && samples.len() > 1 {
            let span = duration.unwrap_or(0) as f64 / info.timescale as f64;
            if span > 0.0 {
                extra.fps = Some(samples.len() as f64 / span);
            }
        }
        extra.track = info.clone();
        extra.language = "und".into();
        self.info.extra.push(extra);
        if self.info.extra.last().is_some_and(|e| e.codec_type != "subtitle") {
            self.tracks.push(Track { info, samples, nal_length_size });
        }
    }

    fn sample_packet(&mut self, ti: usize, si: usize) -> Result<Option<Packet>> {
        let t = &self.tracks[ti];
        let s = t.samples[si];
        if s.offset + s.size as u64 > self.len {
            return Ok(None);
        }
        if s.size > MAX_SAMPLE {
            return Err(Error::invalid("sample too large"));
        }
        self.file.seek(SeekFrom::Start(s.offset))?;
        let mut buf = vec![0u8; s.size as usize];
        self.file.read_exact(&mut buf)?;
        let data = match t.nal_length_size {
            Some(n) if t.info.kind == TrackKind::Video => Bytes::from(params::length_prefixed_to_annexb(&buf, n)),
            _ => Bytes::from(buf),
        };
        Ok(Some(Packet { track: t.info.id, pts: s.pts, dts: s.pts, duration: None, keyframe: s.key, discontinuity: false, data }))
    }
}

/// The presentation offset an edit list applies to a track (media
/// timescale), as players and ffmpeg apply it: leading empty edits delay
/// the track, and the first real edit's `media_time` is where it starts
/// (x264 B-frame streams start at the ctts delay, e.g. two frames).
fn edit_shift(elst: &[u8], movie_ts: u32, media_ts: u32) -> i64 {
    let v1 = elst.first() == Some(&1);
    let n = be32(elst, 4).unwrap_or(0).min(1024) as usize;
    let size = if v1 { 20 } else { 12 };
    let mut delay = 0i64;
    for e in 0..n {
        let at = 8 + e * size;
        let (dur, media_time) = if v1 {
            (be64(elst, at).map(|d| d as i64), be64(elst, at + 8).map(|m| m as i64))
        } else {
            (be32(elst, at).map(|d| d as i64), be32(elst, at + 4).map(|m| m as i32 as i64))
        };
        let (Some(dur), Some(media_time)) = (dur, media_time) else { break };
        if media_time == -1 {
            delay += dur * media_ts as i64 / movie_ts.max(1) as i64;
            continue;
        }
        return delay - media_time;
    }
    delay
}

fn build_samples(stbl: &[u8]) -> Option<Vec<Sample>> {
    let stsz = child(stbl, b"stsz")?;
    let fixed = be32(stsz, 4)?;
    let count = be32(stsz, 8)? as usize;
    let count = count.min(50_000_000);
    let size_of = |i: usize| if fixed != 0 { Some(fixed) } else { be32(stsz, 12 + i * 4) };
    // chunk offsets
    let chunks: Vec<u64> = if let Some(stco) = child(stbl, b"stco") {
        let n = be32(stco, 4)? as usize;
        (0..n).map_while(|i| be32(stco, 8 + i * 4).map(|v| v as u64)).collect()
    } else {
        let co64 = child(stbl, b"co64")?;
        let n = be32(co64, 4)? as usize;
        (0..n).map_while(|i| be64(co64, 8 + i * 8)).collect()
    };
    let stsc = child(stbl, b"stsc")?;
    let stsc_n = be32(stsc, 4)? as usize;
    let runs: Vec<(u32, u32)> = (0..stsc_n).map_while(|i| Some((be32(stsc, 8 + i * 12)?, be32(stsc, 12 + i * 12)?))).collect();
    let stts = child(stbl, b"stts")?;
    let stts_n = be32(stts, 4)? as usize;
    let ctts = child(stbl, b"ctts");
    let keys: Option<Vec<u32>> = child(stbl, b"stss").map(|s| {
        let n = be32(s, 4).unwrap_or(0) as usize;
        (0..n).map_while(|i| be32(s, 8 + i * 4)).collect()
    });

    let mut samples = Vec::with_capacity(count);
    // offsets
    let mut si = 0usize;
    for (ci, &chunk_off) in chunks.iter().enumerate() {
        let chunk_no = ci as u32 + 1;
        let run = runs.iter().rev().find(|(first, _)| *first <= chunk_no).map(|r| r.1).unwrap_or(0);
        let mut off = chunk_off;
        for _ in 0..run {
            if si >= count {
                break;
            }
            let size = size_of(si)?;
            samples.push(Sample { offset: off, size, pts: 0, key: true });
            off += size as u64;
            si += 1;
        }
    }
    // timestamps
    let mut dts = 0i64;
    let mut i = 0usize;
    'outer: for e in 0..stts_n {
        let (n, delta) = (be32(stts, 8 + e * 8)?, be32(stts, 12 + e * 8)?);
        for _ in 0..n {
            let Some(s) = samples.get_mut(i) else { break 'outer };
            s.pts = dts;
            dts += delta as i64;
            i += 1;
        }
    }
    if let Some(ctts) = ctts {
        let n = be32(ctts, 4)? as usize;
        let mut i = 0usize;
        'c: for e in 0..n {
            let (cnt, off) = (be32(ctts, 8 + e * 8)?, be32(ctts, 12 + e * 8)? as i32);
            for _ in 0..cnt {
                let Some(s) = samples.get_mut(i) else { break 'c };
                s.pts += off as i64;
                i += 1;
            }
        }
    }
    if let Some(keys) = keys {
        for s in samples.iter_mut() {
            s.key = false;
        }
        for k in keys {
            if let Some(s) = (k as usize).checked_sub(1).and_then(|i| samples.get_mut(i)) {
                s.key = true;
            }
        }
    }
    Some(samples)
}

impl Demuxer for Mp4Demuxer {
    fn tracks(&self) -> &[TrackInfo] {
        &self.track_infos
    }
    fn info(&self) -> &ContainerInfo {
        &self.info
    }
    fn set_filter(&mut self, track: Option<u32>) {
        self.filter = track;
    }

    fn seek(&mut self, track: u32, pts: i64) -> Result<()> {
        let Some(ti) = self.tracks.iter().position(|t| t.info.id == track) else { return Err(Error::invalid("no such track")) };
        let t = &self.tracks[ti];
        // Last keyframe (in decode order) whose pts is at or before the target.
        let mut pick = None;
        for (i, s) in t.samples.iter().enumerate() {
            if s.key {
                if s.pts <= pts || pick.is_none() {
                    pick = Some(i);
                } else {
                    break;
                }
            }
        }
        let Some(si) = pick else { return Ok(()) };
        let off = t.samples[si].offset;
        self.cursor = self.order.partition_point(|&(o, _, _)| o < off);
        Ok(())
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        while self.cursor < self.order.len() {
            let (_, ti, si) = self.order[self.cursor];
            self.cursor += 1;
            if self.filter.is_some_and(|f| f != self.tracks[ti as usize].info.id) {
                continue;
            }
            return self.sample_packet(ti as usize, si as usize);
        }
        Ok(None)
    }

    fn first_pts(&mut self, track: u32) -> Option<i64> {
        let t = self.tracks.iter().find(|t| t.info.id == track)?;
        t.samples.iter().take(64).map(|s| s.pts).min()
    }

    fn scan_end_time(&mut self) -> Option<f64> {
        self.tracks.iter().filter_map(|t| t.samples.iter().map(|s| s.pts).max().map(|m| m as f64 / t.info.timescale as f64)).fold(None, |a: Option<f64>, b| Some(a.map_or(b, |a| a.max(b))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_walk_is_tolerant() {
        let mut d = Vec::new();
        d.extend_from_slice(&12u32.to_be_bytes());
        d.extend_from_slice(b"free");
        d.extend_from_slice(&[1, 2, 3, 4]);
        d.extend_from_slice(&100u32.to_be_bytes());
        d.extend_from_slice(b"mdat");
        d.extend_from_slice(&[9, 9]);
        let b = boxes(&d);
        assert_eq!(b.len(), 2);
        assert_eq!(&b[0].0, b"free");
        assert_eq!(b[1].1, &[9, 9]);
        assert!(boxes(&[0, 0, 0, 4, b'x', b'x', b'x', b'x']).is_empty());
        assert!(build_samples(&[]).is_none());
    }
}
