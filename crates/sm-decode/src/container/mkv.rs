//! Matroska / WebM reader (headers, tags, attachments, cues, blocks).
//!
//! TODO-replace with sm-media's MKV reader once it is exported.

use super::{Attachment, ContainerInfo, Demuxer, TrackExtra};
use crate::error::{Error, Result};
use crate::params::{self, ColorInfo};
use bytes::Bytes;
use sm_media::{Codec, Packet, TrackInfo, TrackKind};
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

const EBML: u32 = 0x1A45DFA3;
const SEGMENT: u32 = 0x18538067;
const SEEKHEAD: u32 = 0x114D9B74;
const INFO: u32 = 0x1549A966;
const TRACKS: u32 = 0x1654AE6B;
const CUES: u32 = 0x1C53BB6B;
const TAGS: u32 = 0x1254C367;
const ATTACHMENTS: u32 = 0x1941A469;
const CHAPTERS: u32 = 0x1043A770;
const CLUSTER: u32 = 0x1F43B675;
const TIMESTAMP: u32 = 0xE7;
const SIMPLEBLOCK: u32 = 0xA3;
const BLOCKGROUP: u32 = 0xA0;
const BLOCK: u32 = 0xA1;
const REFERENCEBLOCK: u32 = 0xFB;

const LEVEL1: [u32; 8] = [SEEKHEAD, INFO, TRACKS, CUES, TAGS, ATTACHMENTS, CHAPTERS, CLUSTER];
/// Largest header element read into memory.
const MAX_MASTER: u64 = 64 << 20;
/// Largest block read (a 4K keyframe is a few MB).
const MAX_BLOCK: u64 = 64 << 20;

/// Byte source with a tracked position.
struct Src {
    r: BufReader<File>,
    pos: u64,
    len: u64,
}

impl Src {
    fn seek(&mut self, pos: u64) -> Result<()> {
        if pos != self.pos {
            self.r.seek(SeekFrom::Start(pos))?;
            self.pos = pos;
        }
        Ok(())
    }
    fn read(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut v = vec![0u8; n];
        self.r.read_exact(&mut v)?;
        self.pos += n as u64;
        Ok(v)
    }
    /// Read up to `n` bytes (fewer at the end of the file).
    fn read_some(&mut self, n: usize) -> Result<Vec<u8>> {
        let mut v = Vec::with_capacity(n);
        (&mut self.r).take(n as u64).read_to_end(&mut v)?;
        self.pos += v.len() as u64;
        Ok(v)
    }
    fn byte(&mut self) -> Result<u8> {
        let mut b = [0u8; 1];
        self.r.read_exact(&mut b)?;
        self.pos += 1;
        Ok(b[0])
    }
}

#[derive(Debug, Clone, Copy)]
struct Header {
    id: u32,
    /// `None`: unknown size.
    size: Option<u64>,
    /// Offset of the data.
    data: u64,
}

impl Header {
    fn end(&self) -> Option<u64> {
        self.size.map(|s| self.data + s)
    }
}

/// Read an element header at the current position.
fn read_header(s: &mut Src) -> Result<Header> {
    let start = s.pos;
    if start >= s.len {
        return Err(Error::invalid("end of file"));
    }
    let first = s.byte()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 4 {
        return Err(Error::invalid(format!("bad element id at {start}")));
    }
    let mut id = first as u32;
    for _ in 1..len {
        id = (id << 8) | s.byte()? as u32;
    }
    let first = s.byte()?;
    let slen = first.leading_zeros() as usize + 1;
    if slen > 8 {
        return Err(Error::invalid(format!("bad element size at {start}")));
    }
    let mut size = (first as u64) & (0xFF >> slen);
    let mut all_ones = size == (0xFF >> slen) as u64;
    for _ in 1..slen {
        let b = s.byte()?;
        all_ones &= b == 0xFF;
        size = (size << 8) | b as u64;
    }
    Ok(Header { id, size: if all_ones { None } else { Some(size) }, data: s.pos })
}

/// Parse a vint from memory (marker removed). Returns (value, length).
fn vint(d: &[u8]) -> Option<(u64, usize)> {
    let first = *d.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || d.len() < len {
        return None;
    }
    let mut v = (first as u64) & (0xFF >> len);
    for &b in &d[1..len] {
        v = (v << 8) | b as u64;
    }
    Some((v, len))
}

/// Children of an in-memory master element. Tolerant: a child that runs
/// past the end is cut to what is there; garbage ends the walk.
fn children(d: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < d.len() {
        let first = d[pos];
        let len = first.leading_zeros() as usize + 1;
        if len > 4 || pos + len > d.len() {
            break;
        }
        let mut id = 0u32;
        for &b in &d[pos..pos + len] {
            id = (id << 8) | b as u32;
        }
        pos += len;
        let Some((size, slen)) = vint(&d[pos..]) else { break };
        pos += slen;
        let unknown = size == (1u64 << (7 * slen)) - 1;
        let end = if unknown { d.len() } else { pos.saturating_add(size as usize).min(d.len()) };
        out.push((id, &d[pos..end]));
        pos = end;
    }
    out
}

fn uint(d: &[u8]) -> u64 {
    d.iter().take(8).fold(0u64, |v, &b| (v << 8) | b as u64)
}

fn float(d: &[u8]) -> f64 {
    match d.len() {
        4 => f32::from_be_bytes([d[0], d[1], d[2], d[3]]) as f64,
        8 => f64::from_be_bytes([d[0], d[1], d[2], d[3], d[4], d[5], d[6], d[7]]),
        _ => 0.0,
    }
}

fn string(d: &[u8]) -> String {
    let end = d.iter().position(|&b| b == 0).unwrap_or(d.len());
    String::from_utf8_lossy(&d[..end]).trim().to_string()
}

#[derive(Debug, Clone)]
struct Track {
    number: u64,
    info: TrackInfo,
    extra: TrackExtra,
    nal_length_size: Option<usize>,
    /// Header-stripping compression prefix.
    strip_prefix: Option<Vec<u8>>,
    unsupported_encoding: bool,
    subtitle: bool,
}

impl Default for Track {
    fn default() -> Self {
        Self { number: 0, info: super::blank_track(), extra: TrackExtra::default(), nal_length_size: None, strip_prefix: None, unsupported_encoding: false, subtitle: false }
    }
}

#[derive(Debug, Clone, Copy)]
struct Cue {
    time: u64,
    track: u64,
    cluster: u64,
}

pub struct MkvDemuxer {
    path: std::path::PathBuf,
    src: Src,
    seg_data: u64,
    seg_end: u64,
    timestamp_scale: u64,
    tracks: Vec<Track>,
    track_infos: Vec<TrackInfo>,
    info: ContainerInfo,
    cues: Vec<Cue>,
    first_cluster: Option<u64>,
    // reader state
    in_cluster: bool,
    cluster_end: Option<u64>,
    cluster_ts: i64,
    queue: VecDeque<Packet>,
    filter: Option<u32>,
}

impl MkvDemuxer {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut src = Src { r: BufReader::with_capacity(256 << 10, file), pos: 0, len };
        let h = read_header(&mut src)?;
        if h.id != EBML {
            return Err(Error::invalid("not an EBML file"));
        }
        let ebml = src.read(h.size.unwrap_or(0).min(4096) as usize)?;
        let doctype = children(&ebml).into_iter().find(|(id, _)| *id == 0x4282).map(|(_, d)| string(d)).unwrap_or_default();
        if !doctype.is_empty() && doctype != "matroska" && doctype != "webm" {
            return Err(Error::unsupported(format!("EBML doctype {doctype}")));
        }
        src.seek(h.data + h.size.unwrap_or(ebml.len() as u64))?;
        // Skip anything (Void) before the Segment.
        let seg = loop {
            let h = read_header(&mut src)?;
            if h.id == SEGMENT {
                break h;
            }
            src.seek(h.end().ok_or_else(|| Error::invalid("no segment"))?)?;
        };
        let seg_data = seg.data;
        let seg_end = seg.end().map_or(len, |e| e.min(len));
        let mut me = Self {
            path: path.to_path_buf(),
            src,
            seg_data,
            seg_end,
            timestamp_scale: 1_000_000,
            tracks: Vec::new(),
            track_infos: Vec::new(),
            info: ContainerInfo { format_name: "matroska,webm".into(), ..Default::default() },
            cues: Vec::new(),
            first_cluster: None,
            in_cluster: false,
            cluster_end: None,
            cluster_ts: 0,
            queue: VecDeque::new(),
            filter: None,
        };
        me.read_headers()?;
        if me.tracks.is_empty() {
            return Err(Error::invalid("no tracks"));
        }
        me.rewind()?;
        Ok(me)
    }

    fn rewind(&mut self) -> Result<()> {
        let start = self.first_cluster.unwrap_or(self.seg_data);
        self.src.seek(start)?;
        self.in_cluster = false;
        self.cluster_end = None;
        self.queue.clear();
        Ok(())
    }

    fn read_headers(&mut self) -> Result<()> {
        let mut seen: Vec<u32> = Vec::new();
        let mut seeks: Vec<(u32, u64)> = Vec::new();
        let mut info = None;
        let mut tracks = None;
        let mut tags = Vec::new();
        let mut cues = None;
        let mut atts = None;
        self.src.seek(self.seg_data)?;
        // Linear pass up to the first cluster.
        for _ in 0..4096 {
            if self.src.pos >= self.seg_end {
                break;
            }
            let at = self.src.pos;
            let Ok(h) = read_header(&mut self.src) else { break };
            if h.id == CLUSTER {
                self.first_cluster = Some(at);
                break;
            }
            let Some(end) = h.end() else { break };
            if [SEEKHEAD, INFO, TRACKS, TAGS, CUES, ATTACHMENTS].contains(&h.id) && h.size.unwrap_or(0) <= MAX_MASTER {
                let avail = end.min(self.seg_end).saturating_sub(h.data) as usize;
                let data = self.src.read_some(avail)?;
                seen.push(h.id);
                match h.id {
                    SEEKHEAD => seeks.extend(parse_seekhead(&data)),
                    INFO => info = Some(data),
                    TRACKS => tracks = Some(data),
                    TAGS => tags.push(data),
                    CUES => cues = Some(data),
                    _ => atts = Some(data),
                }
            }
            self.src.seek(end)?;
        }
        // Elements after the clusters, found through the SeekHead(s).
        let mut i = 0;
        while i < seeks.len() && i < 64 {
            let (id, rel) = seeks[i];
            i += 1;
            if id == CLUSTER || (seen.contains(&id) && id != SEEKHEAD) {
                continue;
            }
            let at = self.seg_data + rel;
            if at >= self.seg_end || self.src.seek(at).is_err() {
                continue;
            }
            let Ok(h) = read_header(&mut self.src) else { continue };
            if h.id != id || h.size.unwrap_or(u64::MAX) > MAX_MASTER {
                continue;
            }
            let avail = h.end().unwrap_or(self.seg_end).min(self.seg_end).saturating_sub(h.data) as usize;
            let Ok(data) = self.src.read_some(avail) else { continue };
            seen.push(id);
            match id {
                SEEKHEAD => seeks.extend(parse_seekhead(&data)),
                INFO => info = Some(data),
                TRACKS => tracks = Some(data),
                TAGS => tags.push(data),
                CUES => cues = Some(data),
                ATTACHMENTS => atts = Some(data),
                _ => {}
            }
        }
        if let Some(d) = info {
            self.parse_info(&d);
        }
        if let Some(d) = tracks {
            self.parse_tracks(&d);
        }
        for d in &tags {
            self.parse_tags(d);
        }
        if let Some(d) = cues {
            self.parse_cues(&d);
        }
        if let Some(d) = atts {
            self.parse_attachments(&d);
        }
        if self.first_cluster.is_none() {
            self.first_cluster = find_cluster(&mut self.src, self.seg_data, self.seg_end, 32 << 20).map(|(p, _)| p);
        }
        Ok(())
    }

    fn parse_info(&mut self, d: &[u8]) {
        let mut duration = None;
        for (id, v) in children(d) {
            match id {
                0x2AD7B1 => self.timestamp_scale = uint(v).clamp(1, 1_000_000_000),
                0x4489 => duration = Some(float(v)),
                0x7BA9 => self.info.tags.push(("title".into(), string(v))),
                0x4D80 => self.info.tags.push(("encoder".into(), string(v))),
                _ => {}
            }
        }
        self.info.duration = duration.map(|d| d * self.timestamp_scale as f64 / 1e9).filter(|d| d.is_finite() && *d > 0.0);
    }

    fn timescale(&self) -> u32 {
        (1_000_000_000 / self.timestamp_scale).clamp(1, u32::MAX as u64) as u32
    }

    fn parse_tracks(&mut self, d: &[u8]) {
        for (id, entry) in children(d) {
            if id != 0xAE {
                continue;
            }
            let mut t = Track::default();
            let mut kind = 0;
            let mut codec_id = String::new();
            let mut lang = "eng".to_string();
            for (id, v) in children(entry) {
                match id {
                    0xD7 => t.number = uint(v),
                    0x73C5 => t.extra.uid = uint(v),
                    0x83 => kind = uint(v),
                    0x86 => codec_id = string(v),
                    0x63A2 => t.info.codec_private = Some(Bytes::copy_from_slice(v)),
                    0x23E383 => t.extra.default_duration_ns = Some(uint(v)).filter(|&d| d > 0),
                    0x536E => t.extra.name = string(v),
                    0x22B59C => lang = string(v),
                    0xE0 => {
                        for (id, v) in children(v) {
                            match id {
                                0xB0 => t.info.width = Some(uint(v) as u32),
                                0xBA => t.info.height = Some(uint(v) as u32),
                                0x54B0 => t.extra.display_width = Some(uint(v) as u32),
                                0x54BA => t.extra.display_height = Some(uint(v) as u32),
                                0x53B8 => t.extra.stereo_mode = Some(uint(v)),
                                0x55B0 => {
                                    let mut matrix = 2u8;
                                    let mut full = false;
                                    let mut any = false;
                                    for (id, v) in children(v) {
                                        match id {
                                            0x55B1 => {
                                                matrix = uint(v) as u8;
                                                any = true;
                                            }
                                            0x55B9 => {
                                                full = uint(v) == 2;
                                                any = true;
                                            }
                                            _ => {}
                                        }
                                    }
                                    if any {
                                        t.extra.color = Some(ColorInfo::from_h273(matrix, full));
                                    }
                                }
                                0x7670 => {
                                    for (id, v) in children(v) {
                                        match id {
                                            0x7671 => t.extra.projection_type = Some(uint(v)),
                                            0x7675 => t.extra.rotation = -(float(v).round() as i32),
                                            _ => {}
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    0xE1 => {
                        for (id, v) in children(v) {
                            match id {
                                0xB5 => t.info.sample_rate = Some(float(v) as u32),
                                0x9F => t.info.channels = Some(uint(v) as u8),
                                _ => {}
                            }
                        }
                    }
                    0x6D80 => {
                        // ContentEncodings: header stripping is supported, anything else is not.
                        for (_, enc) in children(v).into_iter().filter(|(id, _)| *id == 0x6240) {
                            for (id, comp) in children(enc) {
                                if id == 0x5034 {
                                    let mut algo = 0;
                                    let mut settings = Vec::new();
                                    for (id, v) in children(comp) {
                                        match id {
                                            0x4254 => algo = uint(v),
                                            0x4255 => settings = v.to_vec(),
                                            _ => {}
                                        }
                                    }
                                    if algo == 3 {
                                        t.strip_prefix = Some(settings);
                                    } else {
                                        t.unsupported_encoding = true;
                                    }
                                } else if id == 0x5035 {
                                    t.unsupported_encoding = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            t.extra.language = lang;
            t.info.id = t.number as u32;
            t.info.timescale = self.timescale();
            t.info.kind = if kind == 2 { TrackKind::Audio } else { TrackKind::Video };
            t.info.codec = match codec_id.as_str() {
                "V_MPEG4/ISO/AVC" => Codec::H264,
                "V_MPEGH/ISO/HEVC" => Codec::Hevc,
                c if c.starts_with("A_AAC") => Codec::Aac,
                "A_OPUS" => Codec::Opus,
                "A_MPEG/L3" => Codec::Mp3,
                _ => Codec::Unknown,
            };
            t.extra.codec_name = match t.info.codec {
                Codec::Unknown => mkv_codec_name(&codec_id).to_string(),
                c => super::codec_name(c).to_string(),
            };
            t.nal_length_size = match t.info.codec {
                Codec::H264 => t.info.codec_private.as_deref().and_then(params::parse_avcc).map(|c| c.nal_length_size),
                Codec::Hevc => t.info.codec_private.as_deref().and_then(params::parse_hvcc).map(|c| c.nal_length_size),
                _ => None,
            };
            t.extra.fps = t.extra.default_duration_ns.map(|d| 1e9 / d as f64);
            t.extra.codec_type = match kind {
                1 => "video",
                2 => "audio",
                _ => "subtitle",
            };
            t.subtitle = kind == 17;
            t.extra.track = t.info.clone();
            // Video, audio and subtitles count as streams; buttons/complex/logo do not.
            if kind == 1 || kind == 2 || kind == 17 {
                self.tracks.push(t);
            }
        }
        self.track_infos = self.tracks.iter().filter(|t| !t.subtitle).map(|t| t.info.clone()).collect();
        self.info.extra = self.tracks.iter().map(|t| t.extra.clone()).collect();
    }

    fn parse_tags(&mut self, d: &[u8]) {
        for (id, tag) in children(d) {
            if id != 0x7373 {
                continue;
            }
            let mut track_uid = 0;
            let mut other_target = false;
            let mut simple = Vec::new();
            for (id, v) in children(tag) {
                match id {
                    0x63C0 => {
                        for (id, v) in children(v) {
                            match id {
                                0x63C5 => track_uid = uint(v),
                                0x63C6 | 0x63C4 | 0x63C9 => other_target |= uint(v) != 0,
                                _ => {}
                            }
                        }
                    }
                    0x67C8 => collect_simple_tags(v, "", &mut simple),
                    _ => {}
                }
            }
            if other_target {
                continue;
            }
            if track_uid == 0 {
                self.info.tags.extend(simple);
            } else if let Some(i) = self.tracks.iter().position(|t| t.extra.uid == track_uid) {
                self.tracks[i].extra.tags.extend(simple.clone());
                self.info.extra[i].tags.extend(simple);
            }
        }
    }

    fn parse_cues(&mut self, d: &[u8]) {
        for (id, point) in children(d) {
            if id != 0xBB {
                continue;
            }
            let mut time = None;
            for (id, v) in children(point) {
                match id {
                    0xB3 => time = Some(uint(v)),
                    0xB7 => {
                        let (mut track, mut cluster) = (0, None);
                        for (id, v) in children(v) {
                            match id {
                                0xF7 => track = uint(v),
                                0xF1 => cluster = Some(uint(v)),
                                _ => {}
                            }
                        }
                        if let (Some(time), Some(cluster)) = (time, cluster) {
                            self.cues.push(Cue { time, track, cluster });
                        }
                    }
                    _ => {}
                }
            }
        }
        self.cues.sort_by_key(|c| (c.track, c.time));
        self.info.indexed = !self.cues.is_empty();
    }

    fn parse_attachments(&mut self, d: &[u8]) {
        for (id, file) in children(d) {
            if id != 0x61A7 {
                continue;
            }
            let mut a = Attachment::default();
            for (id, v) in children(file) {
                match id {
                    0x466E => a.name = string(v),
                    0x4660 => a.mime = string(v),
                    0x465C => a.size = v.len() as u64,
                    0x46AE => a.uid = uint(v),
                    0x467E => a.description = string(v),
                    _ => {}
                }
            }
            self.info.attachments.push(a);
        }
    }

    fn track_by_number(&self, n: u64) -> Option<&Track> {
        self.tracks.iter().find(|t| t.number == n)
    }

    /// Skip to the next cluster after damage. `false` at the end.
    fn resync(&mut self, from: u64) -> Result<bool> {
        self.in_cluster = false;
        match find_cluster(&mut self.src, from, self.seg_end, u64::MAX) {
            Some((p, _)) => {
                self.src.seek(p)?;
                Ok(true)
            }
            None => {
                self.src.seek(self.seg_end)?;
                Ok(false)
            }
        }
    }

    fn push_block(&mut self, data: &[u8], keyframe_flag: Option<bool>) {
        let Some((track, n)) = vint(data) else { return };
        if data.len() < n + 3 {
            return;
        }
        let Some(t) = self.track_by_number(track) else { return };
        if self.filter.is_some_and(|f| f != t.info.id) || t.unsupported_encoding {
            return;
        }
        let rel = i16::from_be_bytes([data[n], data[n + 1]]) as i64;
        let flags = data[n + 2];
        let keyframe = keyframe_flag.unwrap_or(flags & 0x80 != 0) || t.info.kind == TrackKind::Audio;
        let pts = self.cluster_ts + rel;
        let body = &data[n + 3..];
        let frames = match (flags >> 1) & 3 {
            0 => vec![body],
            lacing => match unlace(body, lacing) {
                Some(f) => f,
                None => return,
            },
        };
        let duration = t.extra.default_duration_ns.map(|d| (d / self.timestamp_scale) as i64);
        let (id, nls, prefix, video) = (t.info.id, t.nal_length_size, t.strip_prefix.clone(), t.info.kind == TrackKind::Video);
        for frame in frames {
            let mut raw;
            let mut f: &[u8] = frame;
            if let Some(p) = &prefix {
                raw = p.clone();
                raw.extend_from_slice(frame);
                f = &raw;
            }
            let payload = match nls {
                Some(len) if video && !(f.starts_with(&[0, 0, 0, 1]) || f.starts_with(&[0, 0, 1])) => {
                    raw = params::length_prefixed_to_annexb(f, len);
                    Bytes::from(raw)
                }
                _ => Bytes::copy_from_slice(f),
            };
            self.queue.push_back(Packet { track: id, pts, dts: pts, duration, keyframe, discontinuity: false, data: payload });
        }
    }

    fn bisect(&mut self, target: u64) -> Result<()> {
        let Some(first) = self.first_cluster else { return self.rewind() };
        let (mut lo, mut hi) = (first, self.seg_end);
        let mut best = first;
        for _ in 0..40 {
            if hi <= lo + (64 << 10) {
                break;
            }
            let mid = lo + (hi - lo) / 2;
            match find_cluster(&mut self.src, mid, hi, 16 << 20) {
                Some((p, ts)) if ts <= target => {
                    best = p;
                    lo = p + 1;
                }
                _ => hi = mid,
            }
        }
        self.src.seek(best)?;
        self.in_cluster = false;
        self.queue.clear();
        Ok(())
    }
}

fn collect_simple_tags(d: &[u8], prefix: &str, out: &mut Vec<(String, String)>) {
    let mut name = String::new();
    let mut value = None;
    let mut nested = Vec::new();
    for (id, v) in children(d) {
        match id {
            0x45A3 => name = string(v),
            0x4487 => value = Some(string(v)),
            0x67C8 => nested.push(v),
            _ => {}
        }
    }
    let key = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
    if key.is_empty() {
        return;
    }
    if let Some(v) = value {
        out.push((key.clone(), v));
    }
    for n in nested {
        collect_simple_tags(n, &key, out);
    }
}

fn parse_seekhead(d: &[u8]) -> Vec<(u32, u64)> {
    let mut out = Vec::new();
    for (id, seek) in children(d) {
        if id != 0x4DBB {
            continue;
        }
        let (mut sid, mut pos) = (0u32, None);
        for (id, v) in children(seek) {
            match id {
                0x53AB => sid = uint(v) as u32,
                0x53AC => pos = Some(uint(v)),
                _ => {}
            }
        }
        if let Some(p) = pos {
            out.push((sid, p));
        }
    }
    out
}

fn unlace(body: &[u8], lacing: u8) -> Option<Vec<&[u8]>> {
    let count = *body.first()? as usize + 1;
    let mut pos = 1;
    let mut sizes = Vec::with_capacity(count);
    match lacing {
        1 => {
            for _ in 0..count - 1 {
                let mut size = 0usize;
                loop {
                    let b = *body.get(pos)?;
                    pos += 1;
                    size += b as usize;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(size);
            }
        }
        2 => {
            let each = (body.len() - 1) / count;
            sizes = vec![each; count - 1];
        }
        _ => {
            let (first, n) = vint(&body[pos..])?;
            pos += n;
            sizes.push(first as usize);
            let mut last = first as i64;
            for _ in 1..count - 1 {
                let (raw, n) = vint(&body[pos..])?;
                pos += n;
                let bias = (1i64 << (7 * n - 1)) - 1;
                last += raw as i64 - bias;
                if last < 0 {
                    return None;
                }
                sizes.push(last as usize);
            }
        }
    }
    let mut frames = Vec::with_capacity(count);
    for s in sizes {
        frames.push(body.get(pos..pos + s)?);
        pos += s;
    }
    frames.push(body.get(pos..)?);
    Some(frames)
}

/// Find a cluster at or after `from` (before `end`, scanning at most
/// `limit` bytes): its offset and timestamp.
fn find_cluster(s: &mut Src, from: u64, end: u64, limit: u64) -> Option<(u64, u64)> {
    const CHUNK: usize = 1 << 20;
    let mut at = from;
    let stop = end.min(from.saturating_add(limit));
    while at < stop {
        s.seek(at).ok()?;
        let buf = s.read_some(CHUNK + 3).ok()?;
        if buf.len() < 4 {
            return None;
        }
        let mut i = 0;
        while i + 4 <= buf.len() {
            if buf[i..i + 4] == [0x1F, 0x43, 0xB6, 0x75] {
                let cand = at + i as u64;
                if let Some(ts) = cluster_timestamp(s, cand, end) {
                    return Some((cand, ts));
                }
            }
            i += 1;
        }
        at += CHUNK as u64;
    }
    None
}

/// Validate a cluster header at `pos` and read its Timestamp.
fn cluster_timestamp(s: &mut Src, pos: u64, end: u64) -> Option<u64> {
    s.seek(pos).ok()?;
    let h = read_header(s).ok()?;
    if h.id != CLUSTER || h.end().is_some_and(|e| e > end + (1 << 20)) {
        return None;
    }
    let c = read_header(s).ok()?;
    if c.id != TIMESTAMP || c.size? > 8 {
        return None;
    }
    let v = s.read(c.size? as usize).ok()?;
    Some(uint(&v))
}

fn mkv_codec_name(id: &str) -> &'static str {
    match id {
        "V_VP8" => "vp8",
        "V_VP9" => "vp9",
        "V_AV1" => "av1",
        "V_MJPEG" => "mjpeg",
        "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP" => "mpeg4",
        "V_MPEG2" => "mpeg2video",
        "A_VORBIS" => "vorbis",
        "A_FLAC" => "flac",
        "A_AC3" => "ac3",
        "A_EAC3" => "eac3",
        "A_DTS" => "dts",
        "A_MPEG/L2" => "mp2",
        "S_TEXT/UTF8" => "subrip",
        "S_TEXT/ASS" | "S_ASS" => "ass",
        "S_TEXT/WEBVTT" => "webvtt",
        "S_HDMV/PGS" => "hdmv_pgs_subtitle",
        "S_VOBSUB" => "dvd_subtitle",
        c if c.starts_with("A_PCM") => "pcm_s16le",
        _ => "unknown",
    }
}

impl Demuxer for MkvDemuxer {
    fn tracks(&self) -> &[TrackInfo] {
        &self.track_infos
    }

    fn info(&self) -> &ContainerInfo {
        &self.info
    }

    fn set_filter(&mut self, track: Option<u32>) {
        self.filter = track;
    }

    fn duplicate(&self) -> Result<Box<dyn Demuxer>> {
        let file = File::open(&self.path)?;
        let len = file.metadata()?.len();
        let mut d = MkvDemuxer {
            path: self.path.clone(),
            src: Src { r: BufReader::with_capacity(256 << 10, file), pos: 0, len },
            seg_data: self.seg_data,
            seg_end: self.seg_end.min(len),
            timestamp_scale: self.timestamp_scale,
            tracks: self.tracks.clone(),
            track_infos: self.track_infos.clone(),
            info: self.info.clone(),
            cues: self.cues.clone(),
            first_cluster: self.first_cluster,
            in_cluster: false,
            cluster_end: None,
            cluster_ts: 0,
            queue: VecDeque::new(),
            filter: self.filter,
        };
        d.rewind()?;
        Ok(Box::new(d))
    }

    fn seek(&mut self, track: u32, pts: i64) -> Result<()> {
        let target = pts.max(0) as u64;
        let cues: Vec<&Cue> = self.cues.iter().filter(|c| c.track == track as u64).collect();
        let cues = if cues.is_empty() { self.cues.iter().collect() } else { cues };
        if !cues.is_empty() {
            let idx = cues.partition_point(|c| c.time <= target);
            let cue = cues[idx.saturating_sub(1)];
            let at = self.seg_data + cue.cluster;
            if at < self.seg_end {
                self.src.seek(at)?;
                self.in_cluster = false;
                self.queue.clear();
                return Ok(());
            }
        }
        self.bisect(target)
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        for _ in 0..1_000_000 {
            if let Some(p) = self.queue.pop_front() {
                return Ok(Some(p));
            }
            if self.src.pos >= self.seg_end {
                return Ok(None);
            }
            if self.in_cluster && self.cluster_end.is_some_and(|e| self.src.pos >= e) {
                self.in_cluster = false;
            }
            let at = self.src.pos;
            let h = match read_header(&mut self.src) {
                Ok(h) => h,
                Err(_) => {
                    if !self.resync(at + 1)? {
                        return Ok(None);
                    }
                    continue;
                }
            };
            match h.id {
                CLUSTER => {
                    self.in_cluster = true;
                    self.cluster_end = h.end().map(|e| e.min(self.seg_end));
                    self.cluster_ts = 0;
                    continue;
                }
                SEGMENT => continue, // chained segment
                id if LEVEL1.contains(&id) || id == EBML => {
                    self.in_cluster = false;
                    match h.end() {
                        Some(e) => self.src.seek(e)?,
                        None => {
                            if !self.resync(h.data)? {
                                return Ok(None);
                            }
                        }
                    }
                    continue;
                }
                _ => {}
            }
            let Some(size) = h.size else {
                if !self.resync(h.data)? {
                    return Ok(None);
                }
                continue;
            };
            let end = h.data + size;
            if end > self.src.len {
                // Truncated mid-element: the file is still being written or cut.
                self.src.seek(self.seg_end)?;
                return Ok(None);
            }
            if self.in_cluster && self.cluster_end.is_some_and(|e| end > e) {
                if !self.resync(at + 1)? {
                    return Ok(None);
                }
                continue;
            }
            match h.id {
                TIMESTAMP if size <= 8 => {
                    let v = self.src.read(size as usize)?;
                    self.cluster_ts = uint(&v) as i64;
                }
                SIMPLEBLOCK | BLOCKGROUP if size <= MAX_BLOCK => {
                    if let Some(f) = self.filter {
                        // Peek the track number and skip foreign blocks unread.
                        let peek = self.src.read(size.min(12) as usize)?;
                        let body = if h.id == BLOCKGROUP { children(&peek).first().filter(|(id, _)| *id == BLOCK).map(|(_, d)| *d) } else { Some(&peek[..]) };
                        let num = body.and_then(vint).map(|(n, _)| n);
                        let ours = num.and_then(|n| self.track_by_number(n)).map(|t| t.info.id == f);
                        if ours == Some(false) {
                            self.src.seek(end)?;
                            continue;
                        }
                        self.src.seek(h.data)?;
                    }
                    let data = self.src.read(size as usize)?;
                    if h.id == SIMPLEBLOCK {
                        self.push_block(&data, None);
                    } else {
                        let kids = children(&data);
                        let key = !kids.iter().any(|(id, _)| *id == REFERENCEBLOCK);
                        if let Some((_, b)) = kids.iter().find(|(id, _)| *id == BLOCK) {
                            self.push_block(b, Some(key));
                        }
                    }
                }
                _ => self.src.seek(end)?,
            }
        }
        Err(Error::invalid("no packet after a million elements"))
    }

    fn first_pts(&mut self, track: u32) -> Option<i64> {
        let save = (self.src.pos, self.in_cluster, self.cluster_end, self.cluster_ts, self.filter, std::mem::take(&mut self.queue));
        self.rewind().ok()?;
        self.filter = None;
        // The minimum over the first packets settles B-frame reordering.
        let mut best: Option<i64> = None;
        for _ in 0..256 {
            match self.next_packet() {
                Ok(Some(p)) if p.track == track => best = Some(best.map_or(p.pts, |b| b.min(p.pts))),
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        let _ = self.src.seek(save.0);
        self.in_cluster = save.1;
        self.cluster_end = save.2;
        self.cluster_ts = save.3;
        self.filter = save.4;
        self.queue = save.5;
        best
    }

    fn scan_end_time(&mut self) -> Option<f64> {
        let first = self.first_cluster?;
        let mut found = None;
        for step in 1..=8u64 {
            let from = self.seg_end.saturating_sub(step * (4 << 20)).max(first);
            if let Some(c) = find_cluster(&mut self.src, from, self.seg_end, u64::MAX) {
                found = Some(c.0);
                break;
            }
            if from == first {
                break;
            }
        }
        let start = found?;
        let filter = self.filter.take();
        self.src.seek(start).ok()?;
        self.in_cluster = false;
        self.queue.clear();
        let mut max: Option<i64> = None;
        while let Ok(Some(p)) = self.next_packet() {
            max = Some(max.map_or(p.pts, |m| m.max(p.pts)));
        }
        self.filter = filter;
        let _ = self.rewind();
        max.map(|m| m as f64 * self.timestamp_scale as f64 / 1e9)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vints_and_lacing() {
        assert_eq!(vint(&[0x81]), Some((1, 1)));
        assert_eq!(vint(&[0x40, 0x02]), Some((2, 2)));
        assert_eq!(vint(&[0x00]), None);
        // Xiph: 3 frames, sizes 2, 1, rest
        let body = [2, 2, 1, b'a', b'a', b'b', b'c', b'c', b'c'];
        let f = unlace(&body, 1).unwrap();
        assert_eq!(f, vec![&b"aa"[..], b"b", b"ccc"]);
        // fixed: 2 frames
        assert_eq!(unlace(&[1, 1, 2, 3, 4], 2).unwrap(), vec![&[1, 2][..], &[3, 4]]);
        assert!(unlace(&[5, 200], 1).is_none());
        // EBML lacing: 3 frames: first 2, second 2+(-1)=1
        let body = [2, 0x82, 0xBE, 9, 9, 8, 7, 7];
        assert_eq!(unlace(&body, 3).unwrap(), vec![&[9, 9][..], &[8], &[7, 7]]);
    }

    #[test]
    fn tolerant_children() {
        // Info with TimestampScale then a truncated Duration
        let d = [0x2A, 0xD7, 0xB1, 0x83, 0x0F, 0x42, 0x40, 0x44, 0x89, 0x88, 0x40];
        let c = children(&d);
        assert_eq!(c[0], (0x2AD7B1, &[0x0F, 0x42, 0x40][..]));
        assert_eq!(c[1].0, 0x4489);
        assert_eq!(c[1].1.len(), 1);
        assert!(children(&[0x00, 0x01]).is_empty());
    }
}
