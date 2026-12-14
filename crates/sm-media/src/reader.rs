//! Readers for finished or still-growing files: Matroska, MP4 (progressive
//! and fragmented) and MPEG-TS. Used for thumbnails and by the decoders.
//!
//! A truncated file (still being written, or cut by a crash) reads up to
//! its last complete frame; `next_packet` returns `Ok(None)` there and can
//! be called again later when the file has grown.
//!
//! Packets follow the [`crate::packet`] contract: video is Annex B (the
//! codec configuration is in [`TrackInfo::codec_private`], see
//! [`crate::codec::record_to_annexb`]), audio raw frames.

use crate::codec;
use crate::demux::{DemuxEvent, Demuxer};
use crate::ebml::{self, *};
use crate::mkv;
use crate::mp4::{self, Fmp4Demuxer, TableSample};
use crate::packet::{Codec, Packet, TrackInfo, TrackKind};
use crate::stats::{Warn, Warnings};
use crate::ts::TsDemuxer;
use bytes::Bytes;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const MAX_FRAME: u64 = 64 << 20;
const CHUNK: usize = 1 << 20;

pub trait MediaReader: Send {
    /// Tracks; packet timestamps are in each track's `timescale`.
    fn tracks(&self) -> &[TrackInfo];
    /// Next packet in file order; `Ok(None)` at the (current) end.
    fn next_packet(&mut self) -> io::Result<Option<Packet>>;
    /// Continue reading at or before `time_ns` (a keyframe position when the
    /// file has an index; otherwise the nearest earlier cluster/fragment or
    /// an estimated byte position). Callers skip to the next keyframe.
    fn seek(&mut self, time_ns: i64) -> io::Result<()>;
    fn duration_ns(&self) -> Option<i64>;
    fn warnings(&self) -> Warnings;
}

/// Open a media file by content (Matroska, MP4 or MPEG-TS).
pub fn open(path: &Path) -> io::Result<Box<dyn MediaReader>> {
    let mut f = File::open(path)?;
    let mut head = vec![0u8; 1024];
    let n = read_full(&mut f, &mut head)?;
    head.truncate(n);
    f.seek(SeekFrom::Start(0))?;
    match crate::demux::detect(&head) {
        Some(crate::demux::Container::Matroska) => Ok(Box::new(MkvReader::open(f)?)),
        Some(crate::demux::Container::Mp4) => Ok(Box::new(Mp4Reader::open(f)?)),
        Some(crate::demux::Container::MpegTs) => Ok(Box::new(TsReader::open(f)?)),
        None => Err(io::Error::new(io::ErrorKind::InvalidData, "unknown container")),
    }
}

fn read_full<R: Read>(r: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}

fn pread<R: Read + Seek>(r: &mut R, pos: u64, len: usize) -> io::Result<Vec<u8>> {
    r.seek(SeekFrom::Start(pos))?;
    let mut buf = vec![0u8; len];
    let n = read_full(r, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

fn stream_len<R: Seek>(r: &mut R) -> io::Result<u64> {
    r.seek(SeekFrom::End(0))
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

fn to_annexb(codec: Codec, nal_len: usize, data: &[u8]) -> Bytes {
    match codec {
        Codec::H264 | Codec::Hevc => Bytes::from(codec::length_prefixed_to_annexb(data, nal_len)),
        _ => Bytes::copy_from_slice(data),
    }
}

// ── Matroska ─────────────────────────────────────────────────────────

struct ClusterCtx {
    end: Option<u64>,
    ts: i64,
}

pub struct MkvReader<R: Read + Seek> {
    r: R,
    scale: i64,
    duration_ns: Option<i64>,
    tracks: Vec<TrackInfo>,
    nal: Vec<usize>,
    cues: Vec<(i64, u64)>,
    first_cluster: u64,
    pos: u64,
    cluster: Option<ClusterCtx>,
    queue: VecDeque<Packet>,
    warnings: Warnings,
}

impl<R: Read + Seek + Send> MkvReader<R> {
    pub fn open(mut r: R) -> io::Result<Self> {
        let len = stream_len(&mut r)?;
        let head = pread(&mut r, 0, 64)?;
        let (id, size, hl) = ebml::read_header(&head).ok_or_else(|| bad("no EBML header"))?;
        if id != EBML {
            return Err(bad("no EBML header"));
        }
        let seg = hl as u64 + size.unwrap_or(0);
        let sh = pread(&mut r, seg, 12)?;
        let (sid, _, shl) = ebml::read_header(&sh).ok_or_else(|| bad("no Segment"))?;
        if sid != SEGMENT {
            return Err(bad("no Segment"));
        }
        let seg_data = seg + shl as u64;
        let mut me = MkvReader { r, scale: 1_000_000, duration_ns: None, tracks: Vec::new(), nal: Vec::new(), cues: Vec::new(), first_cluster: 0, pos: seg_data, cluster: None, queue: VecDeque::new(), warnings: Warnings::default() };
        let mut cues_pos = None;
        let mut info_pos = None;
        let mut tracks_pos = None;
        let mut duration = None;
        let mut pos = seg_data;
        while pos < len {
            let hb = pread(&mut me.r, pos, 12)?;
            let Some((id, size, hl)) = ebml::read_header(&hb) else { break };
            if id == CLUSTER {
                me.first_cluster = pos;
                break;
            }
            let Some(size) = size else { break };
            let body_len = size.min(16 << 20) as usize;
            match id {
                SEEK_HEAD => {
                    let body = pread(&mut me.r, pos + hl as u64, body_len)?;
                    for (sid, s, _) in ebml::children(&body) {
                        if sid != SEEK {
                            continue;
                        }
                        let mut target = 0u32;
                        let mut at = None;
                        for (k, v, _) in ebml::children(s) {
                            match k {
                                SEEK_ID => target = ebml::read_uint(v) as u32,
                                SEEK_POSITION => at = Some(ebml::read_uint(v)),
                                _ => {}
                            }
                        }
                        match target {
                            CUES => cues_pos = at.map(|a| seg_data + a),
                            INFO => info_pos = at.map(|a| seg_data + a),
                            TRACKS => tracks_pos = at.map(|a| seg_data + a),
                            _ => {}
                        }
                    }
                }
                INFO => {
                    let body = pread(&mut me.r, pos + hl as u64, body_len)?;
                    duration = me.read_info(&body);
                    info_pos = None;
                }
                TRACKS => {
                    let body = pread(&mut me.r, pos + hl as u64, body_len)?;
                    me.tracks = mkv::parse_tracks(&body).into_iter().filter(|t| t.codec != Codec::Unknown).collect();
                }
                _ => {}
            }
            pos += hl as u64 + size;
        }
        // An in-place edit that grew Info or Tracks (VR metadata, a title)
        // moves the element behind the clusters and leaves a Void here;
        // the SeekHead says where it went.
        if let Some(body) = info_pos.map(|p| me.level1_at(p, INFO, len)).transpose()?.flatten() {
            duration = me.read_info(&body);
        }
        if me.tracks.is_empty() {
            if let Some(body) = tracks_pos.map(|p| me.level1_at(p, TRACKS, len)).transpose()?.flatten() {
                me.tracks = mkv::parse_tracks(&body).into_iter().filter(|t| t.codec != Codec::Unknown).collect();
            }
        }
        if me.tracks.is_empty() {
            return Err(bad("no usable tracks"));
        }
        if me.first_cluster == 0 {
            me.first_cluster = pos;
        }
        me.duration_ns = duration.filter(|d| *d > 0.0).map(|d| (d * me.scale as f64) as i64);
        me.nal = me.tracks.iter().map(|t| t.codec_private.as_ref().map(|p| codec::nal_length_size(t.codec, p)).unwrap_or(4)).collect();
        if let Some(cp) = cues_pos.filter(|p| *p < len) {
            let hb = pread(&mut me.r, cp, 12)?;
            if let Some((CUES, Some(size), hl)) = ebml::read_header(&hb) {
                let body = pread(&mut me.r, cp + hl as u64, size.min(64 << 20) as usize)?;
                for (k, point, _) in ebml::children(&body) {
                    if k != CUE_POINT {
                        continue;
                    }
                    let mut time = None;
                    let mut cluster = None;
                    for (pk, pv, _) in ebml::children(point) {
                        match pk {
                            CUE_TIME => time = Some(ebml::read_uint(pv) as i64),
                            CUE_TRACK_POSITIONS => {
                                for (tk, tv, _) in ebml::children(pv) {
                                    if tk == CUE_CLUSTER_POSITION {
                                        cluster = Some(ebml::read_uint(tv));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if let (Some(t), Some(c)) = (time, cluster) {
                        me.cues.push((t * me.scale, seg_data + c));
                    }
                }
            }
        }
        me.pos = me.first_cluster;
        Ok(me)
    }

    /// Info: sets the timestamp scale, returns the duration (in scale units).
    fn read_info(&mut self, body: &[u8]) -> Option<f64> {
        let mut duration = None;
        for (k, v, _) in ebml::children(body) {
            match k {
                TIMESTAMP_SCALE => self.scale = (ebml::read_uint(v) as i64).clamp(1, 1_000_000_000),
                DURATION => duration = ebml::read_float(v),
                _ => {}
            }
        }
        duration
    }

    /// Body of the level-1 element `id` at `pos` (a SeekHead target);
    /// `None` when something else is there.
    fn level1_at(&mut self, pos: u64, id: u32, len: u64) -> io::Result<Option<Vec<u8>>> {
        if pos >= len {
            return Ok(None);
        }
        let hb = pread(&mut self.r, pos, 12)?;
        match ebml::read_header(&hb) {
            Some((found, Some(size), hl)) if found == id => Ok(Some(pread(&mut self.r, pos + hl as u64, size.min(16 << 20) as usize)?)),
            _ => Ok(None),
        }
    }

    fn track_index(&self, number: u64) -> Option<usize> {
        self.tracks.iter().position(|t| t.id as u64 == number)
    }

    fn frame_ns(&self, i: usize) -> i64 {
        let t = &self.tracks[i];
        let rate = t.sample_rate.unwrap_or(48_000).max(1) as i64;
        match t.codec {
            Codec::Aac => 1024 * 1_000_000_000 / rate,
            Codec::Mp3 => 1152 * 1_000_000_000 / rate,
            Codec::Opus => 20_000_000,
            _ => 0,
        }
    }

    fn block(&mut self, body: &[u8], keyframe_override: Option<bool>, duration: Option<i64>) {
        let Some((number, rel, flags, hl)) = mkv::block_header(body) else {
            self.warnings.bump(Warn::BadBox);
            return;
        };
        let Some(i) = self.track_index(number) else { return };
        let ts = self.cluster.as_ref().map(|c| c.ts).unwrap_or(0);
        let pts = (ts + rel as i64) * self.scale;
        let key = keyframe_override.unwrap_or(flags & 0x80 != 0);
        let data = &body[hl..];
        let frames: Vec<&[u8]> = match (flags >> 1) & 3 {
            0 => vec![data],
            lacing => match unlace(data, lacing) {
                Some(f) => f,
                None => {
                    self.warnings.bump(Warn::BadBox);
                    return;
                }
            },
        };
        let step = self.frame_ns(i);
        let (codec, nal, id) = (self.tracks[i].codec, self.nal[i], self.tracks[i].id);
        let count = frames.len();
        for (k, f) in frames.into_iter().enumerate() {
            let t = pts + k as i64 * step;
            self.queue.push_back(Packet {
                track: id,
                pts: t,
                dts: t,
                duration: if count == 1 { duration.map(|d| d * self.scale) } else { Some(step) },
                keyframe: key,
                discontinuity: false,
                data: to_annexb(codec, nal, f),
            });
        }
    }

    fn resync(&mut self, len: u64) -> io::Result<()> {
        self.warnings.bump(Warn::SyncLost);
        let window = pread(&mut self.r, self.pos + 1, CHUNK)?;
        let id = CLUSTER.to_be_bytes();
        match window.windows(4).position(|w| w == id) {
            Some(i) => self.pos = self.pos + 1 + i as u64,
            None => self.pos = (self.pos + 1 + window.len() as u64).min(len),
        }
        self.cluster = None;
        Ok(())
    }
}

/// Frames of a laced block body (lacing: 1 Xiph, 2 fixed, 3 EBML).
fn unlace(d: &[u8], lacing: u8) -> Option<Vec<&[u8]>> {
    let count = *d.first()? as usize + 1;
    let mut pos = 1usize;
    let mut sizes = Vec::with_capacity(count);
    match lacing {
        1 => {
            for _ in 0..count - 1 {
                let mut s = 0usize;
                loop {
                    let b = *d.get(pos)?;
                    pos += 1;
                    s += b as usize;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(s);
            }
        }
        3 => {
            let (first, l) = ebml::read_vint(d.get(pos..)?)?;
            pos += l;
            sizes.push(first as usize);
            let mut prev = first as i64;
            for _ in 1..count - 1 {
                let (raw, l) = ebml::read_vint(d.get(pos..)?)?;
                pos += l;
                let bias = (1i64 << (7 * l - 1)) - 1;
                prev += raw as i64 - bias;
                if prev < 0 {
                    return None;
                }
                sizes.push(prev as usize);
            }
        }
        _ => {
            let total = d.len().checked_sub(pos)?;
            if total % count != 0 {
                return None;
            }
            sizes = vec![total / count; count - 1];
        }
    }
    let used: usize = sizes.iter().sum();
    let last = d.len().checked_sub(pos)?.checked_sub(used)?;
    sizes.push(last);
    let mut out = Vec::with_capacity(count);
    for s in sizes {
        out.push(d.get(pos..pos + s)?);
        pos += s;
    }
    Some(out)
}

impl<R: Read + Seek + Send> MediaReader for MkvReader<R> {
    fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        loop {
            if let Some(p) = self.queue.pop_front() {
                return Ok(Some(p));
            }
            let len = stream_len(&mut self.r)?;
            if let Some(end) = self.cluster.as_ref().and_then(|c| c.end) {
                if self.pos >= end {
                    self.cluster = None;
                }
            }
            if self.pos >= len {
                return Ok(None);
            }
            let hb = pread(&mut self.r, self.pos, 12)?;
            let Some((id, size, hl)) = ebml::read_header(&hb) else {
                if hb.len() < 12 {
                    return Ok(None); // more data may come
                }
                self.resync(len)?;
                continue;
            };
            if self.cluster.is_some() {
                if ebml::is_level1(id) && id != VOID {
                    self.cluster = None; // unknown-size cluster ended
                    continue;
                }
                let Some(size) = size else {
                    self.resync(len)?;
                    continue;
                };
                if size > MAX_FRAME {
                    self.resync(len)?;
                    continue;
                }
                let total = hl as u64 + size;
                if self.pos + total > len {
                    return Ok(None); // frame not complete yet
                }
                match id {
                    TIMESTAMP => {
                        let v = pread(&mut self.r, self.pos + hl as u64, size as usize)?;
                        if let Some(c) = self.cluster.as_mut() {
                            c.ts = ebml::read_uint(&v) as i64;
                        }
                    }
                    SIMPLE_BLOCK => {
                        let body = pread(&mut self.r, self.pos + hl as u64, size as usize)?;
                        self.block(&body, None, None);
                    }
                    BLOCK_GROUP => {
                        let body = pread(&mut self.r, self.pos + hl as u64, size as usize)?;
                        let mut block = None;
                        let mut reference = false;
                        let mut duration = None;
                        for (k, v, _) in ebml::children(&body) {
                            match k {
                                BLOCK => block = Some(v.to_vec()),
                                REFERENCE_BLOCK => reference = true,
                                BLOCK_DURATION => duration = Some(ebml::read_uint(v) as i64),
                                _ => {}
                            }
                        }
                        if let Some(b) = block {
                            self.block(&b, Some(!reference), duration);
                        }
                    }
                    _ => {}
                }
                self.pos += total;
                continue;
            }
            match (id, size) {
                (CLUSTER, size) => {
                    self.cluster = Some(ClusterCtx { end: size.map(|s| self.pos + hl as u64 + s), ts: 0 });
                    self.pos += hl as u64;
                }
                (_, Some(size)) if ebml::is_level1(id) || id == CRC32 => self.pos += hl as u64 + size,
                _ => self.resync(len)?,
            }
        }
    }

    fn seek(&mut self, time_ns: i64) -> io::Result<()> {
        self.queue.clear();
        self.cluster = None;
        if let Some(&(_, pos)) = self.cues.iter().rev().find(|(t, _)| *t <= time_ns).or(self.cues.first()) {
            self.pos = pos;
            return Ok(());
        }
        // no index: walk the cluster headers
        let len = stream_len(&mut self.r)?;
        let mut pos = self.first_cluster;
        let mut best = self.first_cluster;
        while pos < len {
            let hb = pread(&mut self.r, pos, 24)?;
            let Some((id, Some(size), hl)) = ebml::read_header(&hb) else { break };
            if id == CLUSTER {
                if let Some((TIMESTAMP, Some(ts_len), thl)) = hb.get(hl..).and_then(ebml::read_header) {
                    let v = hb.get(hl + thl..hl + thl + ts_len as usize).map(ebml::read_uint).unwrap_or(0) as i64;
                    if v * self.scale > time_ns {
                        break;
                    }
                    best = pos;
                }
            }
            pos += hl as u64 + size;
        }
        self.pos = best;
        Ok(())
    }

    fn duration_ns(&self) -> Option<i64> {
        self.duration_ns
    }

    fn warnings(&self) -> Warnings {
        self.warnings
    }
}

// ── MP4 ──────────────────────────────────────────────────────────────

enum Mp4Mode {
    Progressive { samples: Vec<(usize, TableSample)>, next: usize },
    Fragmented { demux: Box<Fmp4Demuxer>, pos: u64, fragments: Option<Vec<(i64, u64)>> },
}

pub struct Mp4Reader<R: Read + Seek> {
    r: R,
    moov: Vec<u8>,
    tracks: Vec<TrackInfo>,
    mp4: Vec<mp4::Mp4Track>,
    duration_ns: Option<i64>,
    mode: Mp4Mode,
    queue: VecDeque<Packet>,
    warnings: Warnings,
}

impl<R: Read + Seek + Send> Mp4Reader<R> {
    pub fn open(mut r: R) -> io::Result<Self> {
        let len = stream_len(&mut r)?;
        let mut pos = 0u64;
        let mut moov = None;
        let mut first_moof = None;
        while pos + 8 <= len {
            let hb = pread(&mut r, pos, 16)?;
            let Some(h) = mp4::read_header(&hb) else { break };
            let size = if h.size == 0 { len - pos } else { h.size };
            if size < h.header as u64 {
                break;
            }
            match &h.kind {
                b"moov" => {
                    if size > 256 << 20 {
                        return Err(bad("moov too large"));
                    }
                    moov = Some(pread(&mut r, pos + h.header as u64, size as usize - h.header)?);
                }
                b"moof" => {
                    first_moof.get_or_insert(pos);
                }
                _ => {}
            }
            if moov.is_some() && first_moof.is_some() {
                break;
            }
            pos += size;
        }
        let moov = moov.ok_or_else(|| bad("no moov (file not finalised?)"))?;
        let parsed = mp4::parse_moov(&moov);
        let usable: Vec<mp4::Mp4Track> = parsed.into_iter().filter(|t| t.unsupported.is_none()).collect();
        if usable.is_empty() {
            return Err(bad("no usable tracks"));
        }
        let movie_ts = mp4::find(&moov, b"mvhd").and_then(|m| {
            let v1 = m.first() == Some(&1);
            let ts = if v1 { m.get(20..24) } else { m.get(12..16) }.map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))?;
            let d = if v1 { m.get(24..32).map(|b| u64::from_be_bytes(b.try_into().unwrap_or([0; 8]))) } else { m.get(16..20).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64) }?;
            (ts > 0 && d > 0 && d != u32::MAX as u64).then(|| (d as i128 * 1_000_000_000 / ts as i128) as i64)
        });
        let mut samples = Vec::new();
        for (i, t) in usable.iter().enumerate() {
            if let Some(stbl) = &t.stbl {
                for s in mp4::table_samples(stbl, 50_000_000) {
                    if s.offset < len {
                        samples.push((i, s));
                    }
                }
            }
        }
        let tracks: Vec<TrackInfo> = usable.iter().map(|t| t.info.clone()).collect();
        let mode = if !samples.is_empty() {
            samples.sort_by_key(|(_, s)| s.offset);
            Mp4Mode::Progressive { samples, next: 0 }
        } else {
            let mut out = Vec::new();
            let demux = Fmp4Demuxer::resume_at(&moov, first_moof.unwrap_or(len), &mut out);
            Mp4Mode::Fragmented { demux: Box::new(demux), pos: first_moof.unwrap_or(len), fragments: None }
        };
        Ok(Mp4Reader { r, moov, tracks, mp4: usable, duration_ns: movie_ts, mode, queue: VecDeque::new(), warnings: Warnings::default() })
    }

    fn fragment_index(&mut self) -> io::Result<Vec<(i64, u64)>> {
        let len = stream_len(&mut self.r)?;
        let video = self.mp4.iter().find(|t| t.info.kind == TrackKind::Video).or(self.mp4.first()).map(|t| (t.info.id, t.info.timescale.max(1), t.edit_shift));
        let Some((vid, ts, shift)) = video else { return Ok(Vec::new()) };
        let mut out = Vec::new();
        let mut pos = 0u64;
        while pos + 8 <= len {
            let hb = pread(&mut self.r, pos, 16)?;
            let Some(h) = mp4::read_header(&hb) else { break };
            let size = if h.size == 0 { len - pos } else { h.size };
            if size < h.header as u64 {
                break;
            }
            if &h.kind == b"moof" && size < 16 << 20 {
                let body = pread(&mut self.r, pos + h.header as u64, size as usize - h.header)?;
                for (k, traf) in mp4::children(&body) {
                    if &k != b"traf" {
                        continue;
                    }
                    let id = mp4::find(traf, b"tfhd").and_then(|t| t.get(4..8)).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
                    let base = mp4::find(traf, b"tfdt").and_then(|t| if t.first() == Some(&1) { t.get(4..12).map(|b| u64::from_be_bytes(b.try_into().unwrap_or([0; 8]))) } else { t.get(4..8).map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as u64) });
                    if let (Some(id), Some(base)) = (id, base) {
                        if id == vid {
                            out.push((((base as i64 - shift) as i128 * 1_000_000_000 / ts as i128) as i64, pos));
                        }
                    }
                }
            }
            pos += size;
        }
        Ok(out)
    }
}

impl<R: Read + Seek + Send> MediaReader for Mp4Reader<R> {
    fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        loop {
            if let Some(p) = self.queue.pop_front() {
                return Ok(Some(p));
            }
            match &mut self.mode {
                Mp4Mode::Progressive { samples, next } => {
                    let Some(&(i, s)) = samples.get(*next) else { return Ok(None) };
                    let len = stream_len(&mut self.r)?;
                    if s.offset + s.size as u64 > len {
                        return Ok(None);
                    }
                    *next += 1;
                    if s.size as u64 > MAX_FRAME {
                        self.warnings.bump(Warn::BadBox);
                        continue;
                    }
                    let data = pread(&mut self.r, s.offset, s.size as usize)?;
                    let t = &self.mp4[i];
                    let dts = s.dts.saturating_sub(t.edit_shift);
                    return Ok(Some(Packet {
                        track: t.info.id,
                        pts: dts.saturating_add(s.cto),
                        dts,
                        duration: None,
                        keyframe: s.sync,
                        discontinuity: false,
                        data: to_annexb(t.info.codec, t.nal_len, &data),
                    }));
                }
                Mp4Mode::Fragmented { demux, pos, .. } => {
                    let len = stream_len(&mut self.r)?;
                    if *pos >= len {
                        return Ok(None);
                    }
                    let chunk = pread(&mut self.r, *pos, CHUNK)?;
                    *pos += chunk.len() as u64;
                    let mut out = Vec::new();
                    demux.push(&chunk, &mut out);
                    if *pos >= len {
                        // keep the partial tail for when the file grows: re-read it
                        let pending = demux_pending(demux);
                        *pos -= pending as u64;
                        demux.drop_pending();
                    }
                    self.warnings = *demux.warnings();
                    for e in out {
                        if let DemuxEvent::Packet(p) = e {
                            self.queue.push_back(p);
                        }
                    }
                    if self.queue.is_empty() && *pos >= len {
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn seek(&mut self, time_ns: i64) -> io::Result<()> {
        self.queue.clear();
        let need_index = matches!(&self.mode, Mp4Mode::Fragmented { fragments: None, .. });
        let index = if need_index { Some(self.fragment_index()?) } else { None };
        let video = self.mp4.iter().position(|t| t.info.kind == TrackKind::Video);
        match &mut self.mode {
            Mp4Mode::Progressive { samples, next } => {
                let Some(v) = video.or(Some(0)) else { return Ok(()) };
                let t = &self.mp4[v];
                let target = (time_ns as i128 * t.info.timescale as i128 / 1_000_000_000) as i64 + t.edit_shift;
                let key = samples.iter().filter(|(i, s)| *i == v && s.sync && s.dts + s.cto <= target).map(|(_, s)| s.offset).last();
                let off = key.or_else(|| samples.iter().find(|(i, s)| *i == v && s.sync).map(|(_, s)| s.offset)).unwrap_or(0);
                *next = samples.iter().position(|(_, s)| s.offset >= off).unwrap_or(samples.len());
            }
            Mp4Mode::Fragmented { demux, pos, fragments } => {
                if let Some(ix) = index {
                    *fragments = Some(ix);
                }
                let list = fragments.as_deref().unwrap_or(&[]);
                let at = list.iter().rev().find(|(t, _)| *t <= time_ns).or(list.first()).map(|(_, p)| *p);
                if let Some(p) = at {
                    let mut out = Vec::new();
                    **demux = Fmp4Demuxer::resume_at(&self.moov, p, &mut out);
                    *pos = p;
                }
            }
        }
        Ok(())
    }

    fn duration_ns(&self) -> Option<i64> {
        self.duration_ns
    }

    fn warnings(&self) -> Warnings {
        self.warnings
    }
}

fn demux_pending(d: &Fmp4Demuxer) -> usize {
    d.pending_bytes()
}

// ── MPEG-TS ──────────────────────────────────────────────────────────

pub struct TsReader<R: Read + Seek> {
    r: R,
    demux: TsDemuxer,
    pos: u64,
    tracks: Vec<TrackInfo>,
    queue: VecDeque<Packet>,
    first_pts: Option<i64>,
    duration_ns: Option<i64>,
    /// File length when the demuxer was last flushed at the end.
    flushed_at: Option<u64>,
}

impl<R: Read + Seek + Send> TsReader<R> {
    pub fn open(mut r: R) -> io::Result<Self> {
        let len = stream_len(&mut r)?;
        let mut me = TsReader { r, demux: TsDemuxer::new(), pos: 0, tracks: Vec::new(), queue: VecDeque::new(), first_pts: None, duration_ns: None, flushed_at: None };
        // read until every declared stream is configured (or 16 MB)
        let mut declared = None;
        while me.pos < len && me.pos < 16 << 20 {
            let events = me.read_chunk()?;
            for e in events {
                match e {
                    DemuxEvent::Streams(s) => declared = Some(s.len()),
                    DemuxEvent::Tracks(t) => me.tracks = t,
                    DemuxEvent::Packet(p) => {
                        me.first_pts.get_or_insert(p.pts);
                        me.queue.push_back(p);
                    }
                }
            }
            if declared.is_some_and(|n| n > 0 && me.tracks.len() >= n) {
                break;
            }
        }
        if me.tracks.is_empty() {
            return Err(bad("no usable streams"));
        }
        // duration: last timestamp near the end of the file
        if len > 4 << 20 {
            let tail_pos = (len - (2 << 20)) / 188 * 188;
            let tail = pread(&mut me.r, tail_pos, 2 << 20)?;
            let mut d = TsDemuxer::new();
            let mut out = Vec::new();
            // the PMT may not repeat in the tail: prime with the head
            let head = pread(&mut me.r, 0, 1 << 20)?;
            d.push(&head, &mut out);
            out.clear();
            d.push(&tail, &mut out);
            let last = out.iter().filter_map(|e| if let DemuxEvent::Packet(p) = e { Some(p.pts) } else { None }).max();
            if let (Some(a), Some(b)) = (me.first_pts, last) {
                if b > a {
                    me.duration_ns = Some((b - a) * 1_000_000_000 / 90_000);
                }
            }
        }
        Ok(me)
    }

    fn read_chunk(&mut self) -> io::Result<Vec<DemuxEvent>> {
        let chunk = pread(&mut self.r, self.pos, CHUNK)?;
        self.pos += chunk.len() as u64;
        let mut out = Vec::new();
        self.demux.push(&chunk, &mut out);
        Ok(out)
    }
}

impl<R: Read + Seek + Send> MediaReader for TsReader<R> {
    fn tracks(&self) -> &[TrackInfo] {
        &self.tracks
    }

    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        loop {
            if let Some(p) = self.queue.pop_front() {
                return Ok(Some(p));
            }
            let len = stream_len(&mut self.r)?;
            let events = if self.pos >= len {
                if self.flushed_at == Some(len) {
                    return Ok(None);
                }
                // end of the file: the last PES has no successor to end it
                self.flushed_at = Some(len);
                let mut out = Vec::new();
                self.demux.flush(&mut out);
                if out.is_empty() {
                    return Ok(None);
                }
                out
            } else {
                self.read_chunk()?
            };
            for e in events {
                match e {
                    DemuxEvent::Tracks(t) => self.tracks = t,
                    DemuxEvent::Packet(p) => self.queue.push_back(p),
                    DemuxEvent::Streams(_) => {}
                }
            }
        }
    }

    fn seek(&mut self, time_ns: i64) -> io::Result<()> {
        let len = stream_len(&mut self.r)?;
        self.queue.clear();
        let frac = match self.duration_ns {
            Some(d) if d > 0 => (time_ns.max(0) as f64 / d as f64).clamp(0.0, 1.0),
            _ => 0.0,
        };
        let target = ((len as f64 * frac) as u64).saturating_sub(1 << 20) / 188 * 188;
        // keep the PSI/stream state, restart PES assembly at the new position
        let mut d = TsDemuxer::new();
        let mut out = Vec::new();
        let head = pread(&mut self.r, 0, 1 << 20)?;
        d.push(&head, &mut out);
        d.flush_pes();
        self.demux = d;
        self.pos = target;
        self.flushed_at = None;
        Ok(())
    }

    fn duration_ns(&self) -> Option<i64> {
        self.duration_ns
    }

    fn warnings(&self) -> Warnings {
        *self.demux.warnings()
    }
}
