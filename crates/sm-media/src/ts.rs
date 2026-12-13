//! MPEG-TS demuxer: PAT/PMT (with version changes), PES reassembly,
//! continuity checks, resync after lost sync bytes, 33-bit timestamp
//! unwrapping, discontinuity indicators. Elementary streams: H.264, HEVC,
//! AAC (ADTS and LATM/LOAS), MPEG audio layer 3.
//!
//! Video packets keep their Annex B payload; audio packets are raw frames
//! (ADTS headers removed). Track ids are PIDs, timescale 90 kHz.

use crate::aac::{self, Latm};
use crate::codec::{self, VideoConfig};
use crate::demux::{DemuxEvent, Demuxer, StreamDecl};
use crate::packet::{Codec, Packet, TrackInfo, TrackKind};
use crate::stats::{Warn, Warnings};
use crate::{h264, hevc, mpa};
use bytes::Bytes;
use std::collections::{BTreeMap, VecDeque};

pub const PACKET: usize = 188;
const SYNC: u8 = 0x47;
const WRAP: i64 = 1 << 33;
const MAX_PES: usize = 32 << 20;
const MAX_AUDIO_BUF: usize = 1 << 20;

// ── CRC-32/MPEG-2 ────────────────────────────────────────────────────

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04c1_1db7 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}
static CRC: [u32; 256] = crc_table();

pub fn crc32_mpeg(data: &[u8]) -> u32 {
    let mut c = 0xffff_ffffu32;
    for &b in data {
        c = (c << 8) ^ CRC[((c >> 24) as u8 ^ b) as usize];
    }
    c
}

fn hash(data: &[u8]) -> u64 {
    // FNV-1a: cheap, only used to tell duplicate packets apart
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in data {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    h
}

// ── PSI sections ─────────────────────────────────────────────────────

#[derive(Default)]
struct Section {
    buf: Vec<u8>,
    active: bool,
    cc: Option<u8>,
}

impl Section {
    fn reset(&mut self) {
        self.buf.clear();
        self.active = false;
    }

    /// Feed one packet payload; returns complete sections with a valid CRC.
    fn push(&mut self, payload: &[u8], pusi: bool, cc: u8, w: &mut Warnings) -> Vec<Vec<u8>> {
        if let Some(last) = self.cc {
            if cc == last {
                return Vec::new(); // repeated packet
            }
            if cc != (last + 1) & 15 {
                self.reset();
            }
        }
        self.cc = Some(cc);
        let mut out = Vec::new();
        if pusi {
            let Some((&ptr, rest)) = payload.split_first() else { return out };
            let ptr = ptr as usize;
            if ptr > rest.len() {
                w.bump(Warn::BadSection);
                self.reset();
                return out;
            }
            if self.active {
                self.buf.extend_from_slice(&rest[..ptr]);
                self.extract(&mut out, w);
            }
            self.buf.clear();
            self.buf.extend_from_slice(&rest[ptr..]);
            self.active = true;
        } else if self.active {
            self.buf.extend_from_slice(payload);
        }
        self.extract(&mut out, w);
        out
    }

    fn extract(&mut self, out: &mut Vec<Vec<u8>>, w: &mut Warnings) {
        while self.active && self.buf.len() >= 3 {
            if self.buf[0] == 0xff {
                self.reset();
                return;
            }
            let len = ((((self.buf[1] & 0x0f) as usize) << 8) | self.buf[2] as usize) + 3;
            if len > 4096 + 3 || len < 3 + 9 {
                w.bump(Warn::BadSection);
                self.reset();
                return;
            }
            if self.buf.len() < len {
                return;
            }
            let s: Vec<u8> = self.buf.drain(..len).collect();
            if crc32_mpeg(&s) == 0 {
                out.push(s);
            } else {
                w.bump(Warn::BadSection);
            }
        }
    }
}

// ── Elementary streams ───────────────────────────────────────────────

struct Au {
    pts: i64,
    dts: i64,
    data: Vec<u8>,
    disc: bool,
}

#[derive(Default)]
struct VideoEs {
    pending: Option<Au>,
    params: Vec<u8>,
    config: Option<VideoConfig>,
}

#[derive(Default)]
struct AudioEs {
    buf: Vec<u8>,
    /// Stream offset of `buf[0]`.
    base: usize,
    /// Stream offset of the end of `buf`.
    end: usize,
    anchors: VecDeque<(usize, i64)>,
    anchor_pts: Option<i64>,
    samples_since: u64,
    in_sync: bool,
    /// (object type / layer, rate, channels) of the current config.
    key: Option<(u8, u32, u8)>,
    latm: Latm,
}

impl AudioEs {
    fn reset(&mut self) {
        self.buf.clear();
        self.base = self.end;
        self.anchors.clear();
        self.anchor_pts = None;
        self.samples_since = 0;
    }

    fn push(&mut self, payload: &[u8], pts: Option<i64>) {
        if self.buf.len() + payload.len() > MAX_AUDIO_BUF {
            self.reset();
        }
        if let Some(p) = pts {
            self.anchors.push_back((self.end, p));
        }
        self.buf.extend_from_slice(payload);
        self.end += payload.len();
    }

    /// Timestamp of the frame starting at stream offset `at`.
    fn timestamp(&mut self, at: usize, samples: u32, rate: u32) -> Option<i64> {
        let mut found = None;
        while let Some(&(p, t)) = self.anchors.front() {
            if p > at {
                break;
            }
            found = Some(t);
            self.anchors.pop_front();
        }
        if let Some(t) = found {
            self.anchor_pts = Some(t);
            self.samples_since = 0;
        }
        let a = self.anchor_pts?;
        if rate == 0 {
            return None;
        }
        let pts = a + (self.samples_since as i64 * 90_000) / rate as i64;
        self.samples_since += samples as u64;
        Some(pts)
    }
}

enum Parser {
    Video(VideoEs),
    Adts(AudioEs),
    Latm(AudioEs),
    Mpa(AudioEs),
}

struct Es {
    codec: Codec,
    #[allow(dead_code)]
    kind: TrackKind,
    stream_type: u8,
    cc: Option<u8>,
    last_hash: u64,
    pes: Vec<u8>,
    pes_active: bool,
    pes_broken: bool,
    disc: bool,
    parser: Parser,
}

enum Emit {
    Config(TrackInfo),
    Packet(Packet),
}

fn stream_kind(stream_type: u8, descriptors: &[u8]) -> Result<(Codec, TrackKind), Option<&'static str>> {
    let reg = registration(descriptors);
    match stream_type {
        0x1b => Ok((Codec::H264, TrackKind::Video)),
        0x24 => Ok((Codec::Hevc, TrackKind::Video)),
        0x0f => Ok((Codec::Aac, TrackKind::Audio)),
        0x11 => Ok((Codec::Aac, TrackKind::Audio)),
        0x03 | 0x04 => Ok((Codec::Mp3, TrackKind::Audio)),
        0x06 if reg == Some(*b"HEVC") => Ok((Codec::Hevc, TrackKind::Video)),
        0x06 if reg == Some(*b"Opus") => Err(Some("opus")),
        0x06 if reg == Some(*b"AC-3") || has_descriptor(descriptors, 0x6a) => Err(Some("ac3")),
        0x06 if reg == Some(*b"EAC3") || has_descriptor(descriptors, 0x7a) => Err(Some("eac3")),
        0x81 => Err(Some("ac3")),
        0x87 => Err(Some("eac3")),
        0x01 | 0x02 => Err(Some("mpeg2video")),
        0x10 => Err(Some("mpeg4")),
        0x42 => Err(Some("cavs")),
        0xd1 => Err(Some("dirac")),
        0xea => Err(Some("vc1")),
        _ => Err(None), // metadata, subtitles, private data: ignored
    }
}

fn descriptors(d: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let tag = *d.get(pos)?;
        let len = *d.get(pos + 1)? as usize;
        let body = d.get(pos + 2..pos + 2 + len)?;
        pos += 2 + len;
        Some((tag, body))
    })
}

fn registration(d: &[u8]) -> Option<[u8; 4]> {
    descriptors(d).find(|(t, b)| *t == 5 && b.len() >= 4).map(|(_, b)| [b[0], b[1], b[2], b[3]])
}

fn has_descriptor(d: &[u8], tag: u8) -> bool {
    descriptors(d).any(|(t, _)| t == tag)
}

impl Es {
    fn new(stream_type: u8, codec: Codec, kind: TrackKind) -> Self {
        let parser = match (codec, stream_type) {
            (Codec::H264 | Codec::Hevc, _) => Parser::Video(VideoEs::default()),
            (Codec::Aac, 0x11) => Parser::Latm(AudioEs::default()),
            (Codec::Aac, _) => Parser::Adts(AudioEs::default()),
            _ => Parser::Mpa(AudioEs::default()),
        };
        Es { codec, kind, stream_type, cc: None, last_hash: 0, pes: Vec::new(), pes_active: false, pes_broken: false, disc: false, parser }
    }

    fn video_flush(&mut self, pid: u16, w: &mut Warnings, out: &mut Vec<Emit>) {
        let codec = self.codec;
        let Parser::Video(v) = &mut self.parser else { return };
        let Some(au) = v.pending.take() else { return };
        let (keyframe, has_vcl, params) = match codec {
            Codec::Hevc => {
                let a = hevc::scan_annexb(&au.data);
                let params: Vec<u8> = a.vps.iter().chain(&a.sps).chain(&a.pps).flat_map(|n| n.iter().copied().chain([0xff, 0xfe])).collect();
                (a.keyframe, a.has_vcl, (!a.sps.is_empty() && !a.pps.is_empty() && !a.vps.is_empty()).then_some(params))
            }
            _ => {
                let a = h264::scan_annexb(&au.data);
                let params: Vec<u8> = a.sps.iter().chain(&a.pps).flat_map(|n| n.iter().copied().chain([0xff, 0xfe])).collect();
                (a.keyframe, a.has_vcl, (!a.sps.is_empty() && !a.pps.is_empty()).then_some(params))
            }
        };
        if let Some(params) = params {
            if params != v.params {
                if let Some(cfg) = codec::config_from_annexb(codec, &au.data) {
                    v.params = params;
                    if v.config.as_ref() != Some(&cfg) {
                        out.push(Emit::Config(TrackInfo {
                            id: pid as u32,
                            kind: TrackKind::Video,
                            codec,
                            timescale: 90_000,
                            width: Some(cfg.width),
                            height: Some(cfg.height),
                            sample_rate: None,
                            channels: None,
                            codec_private: Some(Bytes::from(cfg.record.clone())),
                        }));
                        v.config = Some(cfg);
                    }
                }
            }
        }
        if !has_vcl {
            w.bump(Warn::BadAccessUnit);
            return;
        }
        if v.config.is_none() {
            w.bump(Warn::Unconfigured);
            return;
        }
        out.push(Emit::Packet(Packet {
            track: pid as u32,
            pts: au.pts,
            dts: au.dts,
            duration: None,
            keyframe,
            discontinuity: au.disc,
            data: Bytes::from(au.data),
        }));
    }

    fn audio_config(pid: u16, codec: Codec, a: &mut AudioEs, key: (u8, u32, u8), asc: Option<Vec<u8>>, out: &mut Vec<Emit>) {
        if a.key == Some(key) {
            return;
        }
        a.key = Some(key);
        out.push(Emit::Config(TrackInfo {
            id: pid as u32,
            kind: TrackKind::Audio,
            codec,
            timescale: 90_000,
            width: None,
            height: None,
            sample_rate: Some(key.1),
            channels: Some(key.2.max(1)),
            codec_private: asc.map(Bytes::from),
        }));
    }

    fn audio_packet(pid: u16, a: &mut AudioEs, at: usize, samples: u32, rate: u32, disc: &mut bool, data: Vec<u8>, w: &mut Warnings, out: &mut Vec<Emit>) {
        let Some(pts) = a.timestamp(at, samples, rate) else {
            w.bump(Warn::Unconfigured);
            return;
        };
        let duration = (samples as i64 * 90_000 + rate as i64 / 2) / rate.max(1) as i64;
        out.push(Emit::Packet(Packet { track: pid as u32, pts, dts: pts, duration: Some(duration), keyframe: true, discontinuity: std::mem::take(disc), data: Bytes::from(data) }));
    }

    /// Split buffered audio into frames.
    fn audio_frames(&mut self, pid: u16, w: &mut Warnings, out: &mut Vec<Emit>) {
        let codec = self.codec;
        let disc = &mut self.disc;
        let (a, kind) = match &mut self.parser {
            Parser::Adts(a) => (a, 0),
            Parser::Latm(a) => (a, 1),
            Parser::Mpa(a) => (a, 2),
            Parser::Video(_) => return,
        };
        let mut pos = 0usize;
        loop {
            let rest = &a.buf[pos..];
            // (header ok, frame length) at `pos`
            let frame = match kind {
                0 => aac::parse_adts(rest).map(|h| h.frame_len),
                1 => aac::loas_frame_len(rest),
                _ => mpa::parse_header(rest).filter(|h| h.layer == 3).map(|h| h.frame_len),
            };
            let need = match kind {
                0 => 7,
                1 => 3,
                _ => 4,
            };
            if rest.len() < need {
                break;
            }
            let Some(len) = frame else {
                // lost sync: find the next plausible header
                if a.in_sync {
                    w.bump(Warn::BadAudio);
                    a.in_sync = false;
                }
                let first = if kind == 1 { 0x56 } else { 0xff };
                match rest.iter().skip(1).position(|&b| b == first) {
                    Some(i) => pos += i + 1,
                    None => pos = a.buf.len(),
                }
                continue;
            };
            if rest.len() < len {
                break;
            }
            // After a resync, require the next header too when it is there.
            if !a.in_sync && rest.len() >= len + need {
                let next = &rest[len..];
                let ok = match kind {
                    0 => aac::parse_adts(next).is_some(),
                    1 => aac::loas_frame_len(next).is_some(),
                    _ => mpa::parse_header(next).is_some(),
                };
                if !ok {
                    pos += 1;
                    continue;
                }
            }
            a.in_sync = true;
            let at = a.base + pos;
            let frame_bytes = a.buf[pos..pos + len].to_vec();
            let frame_bytes = &frame_bytes[..];
            match kind {
                0 => {
                    let Some(h) = aac::parse_adts(frame_bytes) else { break };
                    let rate = h.sample_rate;
                    let ch = aac::channels_from_config(h.channel_config).unwrap_or(2);
                    Self::audio_config(pid, codec, a, (h.object_type, rate, ch), Some(aac::asc_from_adts(&h)), out);
                    let raw = frame_bytes[h.header_len..].to_vec();
                    Self::audio_packet(pid, a, at, 1024 * h.blocks as u32, rate, disc, raw, w, out);
                }
                1 => {
                    match a.latm.parse_frame(frame_bytes) {
                        Some(frames) => {
                            if let (Some(info), Some(asc)) = (a.latm.info, a.latm.asc.clone()) {
                                Self::audio_config(pid, codec, a, (info.object_type, info.sample_rate, info.channels), Some(asc), out);
                                for f in frames {
                                    Self::audio_packet(pid, a, at, info.frame_samples, info.sample_rate, disc, f, w, out);
                                }
                            }
                        }
                        None => w.bump(Warn::BadAudio),
                    }
                }
                _ => {
                    let Some(h) = mpa::parse_header(frame_bytes) else { break };
                    Self::audio_config(pid, codec, a, (h.layer, h.sample_rate, h.channels), None, out);
                    Self::audio_packet(pid, a, at, h.samples, h.sample_rate, disc, frame_bytes.to_vec(), w, out);
                }
            }
            pos += len;
        }
        let pos = pos.min(a.buf.len());
        a.buf.drain(..pos);
        a.base += pos;
    }
}

// ── PES ──────────────────────────────────────────────────────────────

struct PesHeader {
    pts: Option<u64>,
    dts: Option<u64>,
    payload: usize,
    /// Total PES size from PES_packet_length (0 = unbounded).
    total: usize,
}

fn read_ts(b: &[u8]) -> Option<u64> {
    let b = b.get(..5)?;
    Some((((b[0] >> 1) & 7) as u64) << 30 | (b[1] as u64) << 22 | ((b[2] >> 1) as u64) << 15 | (b[3] as u64) << 7 | (b[4] >> 1) as u64)
}

fn parse_pes_header(d: &[u8]) -> Option<PesHeader> {
    if d.len() < 6 || d[0] != 0 || d[1] != 0 || d[2] != 1 {
        return None;
    }
    let sid = d[3];
    let len = u16::from_be_bytes([d[4], d[5]]) as usize;
    let total = if len == 0 { 0 } else { 6 + len };
    if matches!(sid, 0xbc | 0xbe | 0xbf | 0xf0 | 0xf1 | 0xf2 | 0xf8 | 0xff) {
        return Some(PesHeader { pts: None, dts: None, payload: 6, total });
    }
    if d.len() < 9 || d[6] & 0xc0 != 0x80 {
        return None;
    }
    let flags = d[7] >> 6;
    let payload = 9 + d[8] as usize;
    if payload > d.len() {
        return None;
    }
    let (pts, dts) = match flags {
        2 if d[8] >= 5 => (read_ts(&d[9..]), None),
        3 if d[8] >= 10 => (read_ts(&d[9..]), read_ts(&d[14..])),
        2 | 3 => return None,
        _ => (None, None),
    };
    Some(PesHeader { pts, dts, payload, total })
}

// ── Demuxer ──────────────────────────────────────────────────────────

/// Streaming MPEG-TS demuxer.
pub struct TsDemuxer {
    buf: Vec<u8>,
    synced: bool,
    pat: Section,
    pmt_pid: Option<u16>,
    pmt: Section,
    pmt_version: Option<u8>,
    es: BTreeMap<u16, Es>,
    tracks: BTreeMap<u16, TrackInfo>,
    unsupported: BTreeMap<u16, String>,
    clock: Option<i64>,
    warnings: Warnings,
}

impl Default for TsDemuxer {
    fn default() -> Self {
        Self::new()
    }
}

impl TsDemuxer {
    pub fn new() -> Self {
        TsDemuxer {
            buf: Vec::new(),
            synced: false,
            pat: Section::default(),
            pmt_pid: None,
            pmt: Section::default(),
            pmt_version: None,
            es: BTreeMap::new(),
            tracks: BTreeMap::new(),
            unsupported: BTreeMap::new(),
            clock: None,
            warnings: Warnings::default(),
        }
    }

    /// Unwrap a 33-bit timestamp to the value nearest the last one seen on
    /// any stream of the program.
    fn unwrap(&mut self, raw: u64) -> i64 {
        let raw = (raw & (WRAP as u64 - 1)) as i64;
        let v = match self.clock {
            None => raw,
            Some(r) => {
                let k = (r - raw + WRAP / 2).div_euclid(WRAP);
                raw + k * WRAP
            }
        };
        self.clock = Some(v);
        v
    }

    fn emit(&mut self, emits: Vec<Emit>, out: &mut Vec<DemuxEvent>) {
        for e in emits {
            match e {
                Emit::Config(t) => {
                    self.tracks.insert(t.id as u16, t);
                    out.push(DemuxEvent::Tracks(self.tracks.values().cloned().collect()));
                }
                Emit::Packet(p) => out.push(DemuxEvent::Packet(p)),
            }
        }
    }

    fn on_pat(&mut self, s: &[u8], out: &mut Vec<DemuxEvent>) {
        if s[0] != 0 || s.len() < 12 || s[5] & 1 == 0 {
            return;
        }
        let end = s.len() - 4;
        let mut pos = 8;
        while pos + 4 <= end {
            let program = u16::from_be_bytes([s[pos], s[pos + 1]]);
            let pid = u16::from_be_bytes([s[pos + 2] & 0x1f, s[pos + 3]]);
            pos += 4;
            if program == 0 {
                continue; // network PID
            }
            if self.pmt_pid != Some(pid) {
                if self.pmt_pid.is_some() {
                    self.flush_all(out);
                    self.mark_discontinuity();
                }
                self.pmt_pid = Some(pid);
                self.pmt = Section::default();
                self.pmt_version = None;
            }
            return; // first program only
        }
    }

    fn mark_discontinuity(&mut self) {
        for es in self.es.values_mut() {
            es.disc = true;
        }
    }

    fn on_pmt(&mut self, s: &[u8], out: &mut Vec<DemuxEvent>) {
        if s[0] != 2 || s.len() < 16 || s[5] & 1 == 0 {
            return;
        }
        let version = (s[5] >> 1) & 0x1f;
        if self.pmt_version == Some(version) {
            return;
        }
        let end = s.len() - 4;
        let pil = (((s[10] & 0x0f) as usize) << 8) | s[11] as usize;
        let mut pos = 12 + pil;
        let mut found: BTreeMap<u16, (u8, Codec, TrackKind)> = BTreeMap::new();
        let mut unsupported = BTreeMap::new();
        while pos + 5 <= end {
            let st = s[pos];
            let pid = u16::from_be_bytes([s[pos + 1] & 0x1f, s[pos + 2]]);
            let esil = (((s[pos + 3] & 0x0f) as usize) << 8) | s[pos + 4] as usize;
            let desc = s.get(pos + 5..(pos + 5 + esil).min(end)).unwrap_or(&[]);
            pos += 5 + esil;
            match stream_kind(st, desc) {
                Ok((codec, kind)) => {
                    found.insert(pid, (st, codec, kind));
                }
                Err(Some(name)) => {
                    unsupported.insert(pid, name.to_string());
                }
                Err(None) => {}
            }
        }
        let first = self.pmt_version.is_none();
        self.pmt_version = Some(version);
        self.unsupported = unsupported;
        // Streams that went away or changed type: flush and forget.
        let gone: Vec<u16> = self.es.iter().filter(|(pid, es)| found.get(pid).map(|f| f.0) != Some(es.stream_type)).map(|(p, _)| *p).collect();
        for pid in gone {
            self.flush_es(pid, out);
            self.es.remove(&pid);
            if self.tracks.remove(&pid).is_some() {
                out.push(DemuxEvent::Tracks(self.tracks.values().cloned().collect()));
            }
        }
        if !first {
            self.mark_discontinuity();
        }
        for (pid, (st, codec, kind)) in &found {
            self.es.entry(*pid).or_insert_with(|| {
                let mut es = Es::new(*st, *codec, *kind);
                es.disc = !first;
                es
            });
        }
        out.push(DemuxEvent::Streams(found.iter().map(|(pid, (_, codec, kind))| StreamDecl { id: *pid as u32, kind: *kind, codec: *codec }).collect()));
    }

    fn on_pes(&mut self, pid: u16, data: Vec<u8>, broken: bool, out: &mut Vec<DemuxEvent>) {
        let Some(h) = parse_pes_header(&data) else {
            self.warnings.bump(Warn::BadPes);
            return;
        };
        let pts = h.pts.map(|v| self.unwrap(v));
        let dts = h.dts.map(|v| self.unwrap(v));
        let end = if h.total > 0 { h.total.min(data.len()) } else { data.len() };
        let payload = data.get(h.payload..end).unwrap_or(&[]);
        let truncated = h.total > 0 && data.len() < h.total;
        let mut w = Warnings::default();
        let mut emits = Vec::new();
        let Some(es) = self.es.get_mut(&pid) else { return };
        if broken || truncated {
            w.bump(Warn::BadPes);
            if matches!(es.parser, Parser::Video(_)) {
                // the frame is damaged; a continuation damages the pending one
                if pts.is_none() {
                    if let Parser::Video(v) = &mut es.parser {
                        v.pending = None;
                    }
                } else {
                    es.video_flush(pid, &mut w, &mut emits);
                }
            } else if let Parser::Adts(a) | Parser::Latm(a) | Parser::Mpa(a) = &mut es.parser {
                a.reset();
            }
        } else if matches!(es.parser, Parser::Video(_)) {
            if let Some(pts) = pts {
                es.video_flush(pid, &mut w, &mut emits);
                let disc = std::mem::take(&mut es.disc);
                let dts = dts.filter(|d| *d <= pts && pts - *d < 90_000 * 10).unwrap_or(pts);
                if let Parser::Video(v) = &mut es.parser {
                    v.pending = Some(Au { pts, dts, data: payload.to_vec(), disc });
                }
            } else if let Parser::Video(v) = &mut es.parser {
                match &mut v.pending {
                    Some(au) if au.data.len() + payload.len() <= MAX_PES => au.data.extend_from_slice(payload),
                    _ => w.bump(Warn::BadPes),
                }
            }
        } else {
            if es.disc {
                if let Parser::Adts(a) | Parser::Latm(a) | Parser::Mpa(a) = &mut es.parser {
                    a.reset();
                }
            }
            if let Parser::Adts(a) | Parser::Latm(a) | Parser::Mpa(a) = &mut es.parser {
                a.push(payload, pts);
            }
            es.audio_frames(pid, &mut w, &mut emits);
        }
        self.warnings.merge(&w);
        self.emit(emits, out);
    }

    /// Complete the PES being assembled on `pid`.
    fn finish_pes(&mut self, pid: u16, out: &mut Vec<DemuxEvent>) {
        let Some(es) = self.es.get_mut(&pid) else { return };
        if !es.pes_active {
            return;
        }
        es.pes_active = false;
        let data = std::mem::take(&mut es.pes);
        let broken = std::mem::take(&mut es.pes_broken);
        self.on_pes(pid, data, broken, out);
    }

    fn flush_es(&mut self, pid: u16, out: &mut Vec<DemuxEvent>) {
        self.finish_pes(pid, out);
        let mut w = Warnings::default();
        let mut emits = Vec::new();
        if let Some(es) = self.es.get_mut(&pid) {
            es.video_flush(pid, &mut w, &mut emits);
        }
        self.warnings.merge(&w);
        self.emit(emits, out);
    }

    fn flush_all(&mut self, out: &mut Vec<DemuxEvent>) {
        let pids: Vec<u16> = self.es.keys().copied().collect();
        for pid in pids {
            self.flush_es(pid, out);
        }
    }

    fn packet(&mut self, p: &[u8], out: &mut Vec<DemuxEvent>) {
        let pid = u16::from_be_bytes([p[1] & 0x1f, p[2]]);
        let tei = p[1] & 0x80 != 0;
        let pusi = p[1] & 0x40 != 0;
        let scrambled = p[3] >> 6 != 0;
        let afc = (p[3] >> 4) & 3;
        let cc = p[3] & 0x0f;
        if pid == 0x1fff {
            return;
        }
        if tei {
            self.warnings.bump(Warn::TransportError);
            if let Some(es) = self.es.get_mut(&pid) {
                es.pes_broken |= es.pes_active;
            }
            return;
        }
        if afc == 0 {
            return;
        }
        let mut pos = 4usize;
        let mut disc_ind = false;
        if afc & 2 != 0 {
            let alen = p[4] as usize;
            pos = 5 + alen;
            if pos > PACKET {
                self.warnings.bump(Warn::BadPes);
                return;
            }
            if alen > 0 {
                disc_ind = p[5] & 0x80 != 0;
            }
        }
        let payload: &[u8] = if afc & 1 != 0 && pos < PACKET { &p[pos..] } else { &[] };

        if pid == 0 {
            if !payload.is_empty() {
                let mut w = Warnings::default();
                let sections = self.pat.push(payload, pusi, cc, &mut w);
                self.warnings.merge(&w);
                for s in sections {
                    self.on_pat(&s, out);
                }
            }
            return;
        }
        if Some(pid) == self.pmt_pid {
            if !payload.is_empty() {
                let mut w = Warnings::default();
                let sections = self.pmt.push(payload, pusi, cc, &mut w);
                self.warnings.merge(&w);
                for s in sections {
                    self.on_pmt(&s, out);
                }
            }
            return;
        }
        if !self.es.contains_key(&pid) {
            return;
        }
        if scrambled {
            self.warnings.bump(Warn::Scrambled);
            return;
        }
        let h = hash(p);
        let mut finish = false;
        {
            let es = self.es.get_mut(&pid).expect("checked above");
            if disc_ind {
                es.disc = true;
                es.cc = None;
            }
            if let Some(last) = es.cc {
                if !payload.is_empty() && cc == last {
                    if h == es.last_hash {
                        self.warnings.bump(Warn::DuplicatePacket);
                        return;
                    }
                    self.warnings.bump(Warn::ContinuityError);
                    es.pes_broken |= es.pes_active;
                } else {
                    let expected = if payload.is_empty() { last } else { (last + 1) & 15 };
                    if cc != expected {
                        self.warnings.bump(Warn::ContinuityError);
                        es.pes_broken |= es.pes_active;
                    }
                }
            }
            es.cc = Some(cc);
            es.last_hash = h;
            if payload.is_empty() {
                return;
            }
            if pusi {
                finish = es.pes_active;
            }
        }
        if finish {
            self.finish_pes(pid, out);
        }
        let es = self.es.get_mut(&pid).expect("checked above");
        if pusi {
            es.pes.clear();
            es.pes.extend_from_slice(payload);
            es.pes_active = true;
            es.pes_broken = false;
        } else if es.pes_active {
            if es.pes.len() + payload.len() > MAX_PES {
                es.pes.clear();
                es.pes_active = false;
                self.warnings.bump(Warn::BadPes);
                return;
            }
            es.pes.extend_from_slice(payload);
        } else {
            return; // continuation without a start: lost
        }
        // Bounded PES: complete as soon as all bytes are there.
        if es.pes.len() >= 6 {
            let len = u16::from_be_bytes([es.pes[4], es.pes[5]]) as usize;
            if len > 0 && es.pes.len() >= 6 + len {
                self.finish_pes(pid, out);
            }
        }
    }

    pub fn tracks(&self) -> Vec<TrackInfo> {
        self.tracks.values().cloned().collect()
    }

    /// Discard partial packets and PES / frames being assembled, keeping
    /// the program and track state (used after seeking in a file).
    pub fn flush_pes(&mut self) {
        self.buf.clear();
        self.synced = false;
        for es in self.es.values_mut() {
            es.pes.clear();
            es.pes_active = false;
            es.pes_broken = false;
            es.cc = None;
            es.disc = true;
            match &mut es.parser {
                Parser::Video(v) => v.pending = None,
                Parser::Adts(a) | Parser::Latm(a) | Parser::Mpa(a) => a.reset(),
            }
        }
        self.clock = None;
    }
}

impl Demuxer for TsDemuxer {
    fn push(&mut self, data: &[u8], out: &mut Vec<DemuxEvent>) {
        self.buf.extend_from_slice(data);
        let mut pos = 0usize;
        let len = self.buf.len();
        while len - pos >= PACKET {
            let here = self.buf[pos] == SYNC;
            let next_known = len - pos >= 2 * PACKET;
            let next_ok = next_known && self.buf[pos + PACKET] == SYNC;
            if here && (next_ok || (!next_known && self.synced)) {
                self.synced = true;
                let p: [u8; PACKET] = self.buf[pos..pos + PACKET].try_into().expect("length checked");
                self.packet(&p, out);
                pos += PACKET;
                continue;
            }
            if here && !next_known {
                break; // wait for more data to confirm sync
            }
            if self.synced {
                self.warnings.bump(Warn::SyncLost);
                self.synced = false;
            }
            // next byte that starts two consecutive packets
            let mut i = pos + 1;
            let mut found = None;
            while i < len {
                if self.buf[i] == SYNC && (i + PACKET >= len || self.buf[i + PACKET] == SYNC) {
                    found = Some(i);
                    break;
                }
                i += 1;
            }
            match found {
                Some(i) => pos = i,
                None => {
                    pos = len;
                    break;
                }
            }
        }
        self.buf.drain(..pos.min(len));
    }

    fn flush(&mut self, out: &mut Vec<DemuxEvent>) {
        if self.buf.len() >= PACKET && self.buf[0] == SYNC {
            let p: [u8; PACKET] = self.buf[..PACKET].try_into().expect("length checked");
            self.packet(&p, out);
        }
        self.buf.clear();
        self.flush_all(out);
    }

    fn warnings(&self) -> &Warnings {
        &self.warnings
    }

    fn unsupported(&self) -> Vec<String> {
        self.unsupported.values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TsWriter, SynthStream};

    fn demux_all(data: &[u8], chunk: usize) -> (Vec<DemuxEvent>, Warnings) {
        let mut d = TsDemuxer::new();
        let mut out = Vec::new();
        for c in data.chunks(chunk.max(1)) {
            d.push(c, &mut out);
        }
        d.flush(&mut out);
        (out, *d.warnings())
    }

    fn packets(ev: &[DemuxEvent]) -> Vec<&Packet> {
        ev.iter().filter_map(|e| if let DemuxEvent::Packet(p) = e { Some(p) } else { None }).collect()
    }

    #[test]
    fn crc() {
        assert_eq!(crc32_mpeg(b"123456789"), 0x0376_e6e7);
    }

    #[test]
    fn synthetic_stream_roundtrip_any_chunking() {
        let s = SynthStream::default().frames(60);
        let ts = TsWriter::default().write(&s, 0);
        for chunk in [1usize, 7, 188, 1000, 1 << 20] {
            let (ev, w) = demux_all(&ts, chunk);
            let p = packets(&ev);
            let v: Vec<_> = p.iter().filter(|p| p.track == 0x100).collect();
            let a: Vec<_> = p.iter().filter(|p| p.track == 0x101).collect();
            assert_eq!(v.len(), 60, "chunk {chunk}");
            assert_eq!(a.len(), s.audio.len(), "chunk {chunk}");
            assert!(v[0].keyframe);
            assert_eq!(w.total(), 0, "{}", w.summary());
            assert!(matches!(ev.iter().find(|e| matches!(e, DemuxEvent::Tracks(_))), Some(DemuxEvent::Tracks(t)) if !t.is_empty()));
        }
    }

    #[test]
    fn unwraps_33_bit_timestamps() {
        let s = SynthStream::default().frames(90);
        let ts = TsWriter::default().write(&s, WRAP - 90_000); // wraps after 1 s
        let (ev, _) = demux_all(&ts, 4096);
        let v: Vec<i64> = packets(&ev).iter().filter(|p| p.track == 0x100).map(|p| p.dts).collect();
        assert_eq!(v.len(), 90);
        assert!(v.windows(2).all(|w| w[1] > w[0]), "monotonic across the wrap");
        assert!(*v.last().unwrap() > WRAP);
    }

    #[test]
    fn survives_garbage_and_lost_bytes() {
        let s = SynthStream::default().frames(60);
        let mut ts = TsWriter::default().write(&s, 0);
        // drop 50 bytes in the middle and insert junk elsewhere
        ts.drain(188 * 40 + 10..188 * 40 + 60);
        let junk: Vec<u8> = (0..333u32).map(|i| (i * 7) as u8).collect();
        let at = 188 * 100;
        ts.splice(at..at, junk);
        let (ev, w) = demux_all(&ts, 1500);
        assert!(w.get(Warn::SyncLost) >= 1);
        assert!(packets(&ev).len() > 60);
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut rng = crate::testutil::Rng(0x1234_5678);
        for n in 0..300 {
            let len = (rng.next() % 5000) as usize;
            let mut data: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            // sprinkle sync bytes so the packet parser is reached
            for i in (0..data.len()).step_by(188) {
                if n % 2 == 0 {
                    data[i] = SYNC;
                }
            }
            let _ = demux_all(&data, 1 + n % 400);
        }
    }
}
