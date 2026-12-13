//! ISO BMFF: box parsing, init segments (avcC / hvcC / esds / dOps), the
//! streaming fragmented-MP4 / CMAF demuxer (moof / traf / tfhd / tfdt / trun
//! with composition offsets, several tracks, init changes) and sample tables
//! of progressive files (used by [`crate::reader`]).
//!
//! Video packets are converted to Annex B; track ids are MP4 track ids and
//! timestamps are in the track's media timescale with the edit list applied.

use crate::aac;
use crate::codec;
use crate::demux::{DemuxEvent, Demuxer, StreamDecl};
use crate::packet::{Codec, Packet, TrackInfo, TrackKind};
use crate::stats::{Warn, Warnings};
use bytes::Bytes;
use std::collections::BTreeMap;

const MAX_BOX: u64 = 512 << 20;
const MAX_SAMPLES: usize = 1 << 16;

fn u16_at(d: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_be_bytes(d.get(o..o + 2)?.try_into().ok()?))
}
fn u32_at(d: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_be_bytes(d.get(o..o + 4)?.try_into().ok()?))
}
fn u64_at(d: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_be_bytes(d.get(o..o + 8)?.try_into().ok()?))
}

/// A box header: `size` is the whole box (0 = up to the end of the data).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoxHeader {
    pub kind: [u8; 4],
    pub header: usize,
    pub size: u64,
}

pub fn read_header(d: &[u8]) -> Option<BoxHeader> {
    let size = u32_at(d, 0)? as u64;
    let kind: [u8; 4] = d.get(4..8)?.try_into().ok()?;
    match size {
        1 => Some(BoxHeader { kind, header: 16, size: u64_at(d, 8)? }),
        _ => Some(BoxHeader { kind, header: 8, size }),
    }
}

fn plausible_kind(k: &[u8; 4]) -> bool {
    k.iter().all(|c| c.is_ascii_alphanumeric() || *c == b' ' || *c == b'-' || *c == 0xa9)
}

/// Child boxes of `d` as (kind, body). Stops at the first damaged box.
pub fn children(d: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let h = read_header(d.get(pos..)?)?;
        let size = if h.size == 0 { (d.len() - pos) as u64 } else { h.size };
        if size < h.header as u64 || pos as u64 + size > d.len() as u64 {
            return None;
        }
        let body = &d[pos + h.header..pos + size as usize];
        pos += size as usize;
        Some((h.kind, body))
    })
}

pub fn find<'a>(d: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    children(d).find(|(k, _)| k == kind).map(|(_, b)| b)
}

pub fn find_path<'a>(d: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let mut cur = d;
    for k in path {
        cur = find(cur, k)?;
    }
    Some(cur)
}

// ── Descriptors / sample entries ─────────────────────────────────────

fn descr_len(d: &[u8], pos: &mut usize) -> Option<usize> {
    let mut len = 0usize;
    for _ in 0..4 {
        let b = *d.get(*pos)?;
        *pos += 1;
        len = (len << 7) | (b & 0x7f) as usize;
        if b & 0x80 == 0 {
            return Some(len);
        }
    }
    Some(len)
}

/// (objectTypeIndication, DecoderSpecificInfo) of an esds body.
pub fn parse_esds(esds: &[u8]) -> Option<(u8, Option<Vec<u8>>)> {
    let d = esds.get(4..)?;
    let mut pos = 0usize;
    if *d.get(pos)? != 3 {
        return None;
    }
    pos += 1;
    descr_len(d, &mut pos)?;
    pos += 2;
    let flags = *d.get(pos)?;
    pos += 1;
    if flags & 0x80 != 0 {
        pos += 2;
    }
    if flags & 0x40 != 0 {
        pos += 1 + *d.get(pos)? as usize;
    }
    if flags & 0x20 != 0 {
        pos += 2;
    }
    if *d.get(pos)? != 4 {
        return None;
    }
    pos += 1;
    let dcd_len = descr_len(d, &mut pos)?;
    let dcd_end = pos + dcd_len;
    let oti = *d.get(pos)?;
    pos += 13;
    let mut dsi = None;
    if pos < dcd_end.min(d.len()) && d.get(pos) == Some(&5) {
        pos += 1;
        let l = descr_len(d, &mut pos)?;
        dsi = d.get(pos..pos + l).map(|s| s.to_vec());
    }
    Some((oti, dsi))
}

/// OpusHead (Matroska CodecPrivate) from an MP4 dOps body.
pub fn opus_head_from_dops(d: &[u8]) -> Option<Vec<u8>> {
    if d.len() < 11 {
        return None;
    }
    let channels = d[1];
    let mut h = b"OpusHead".to_vec();
    h.push(1);
    h.push(channels);
    h.extend_from_slice(&u16_at(d, 2)?.to_le_bytes());
    h.extend_from_slice(&u32_at(d, 4)?.to_le_bytes());
    h.extend_from_slice(&u16_at(d, 8)?.to_le_bytes());
    h.push(d[10]);
    if d[10] != 0 {
        h.extend_from_slice(d.get(11..13 + channels as usize)?);
    }
    Some(h)
}

/// A track of a moov box.
#[derive(Debug, Clone)]
pub struct Mp4Track {
    pub info: TrackInfo,
    pub nal_len: usize,
    pub default_duration: u32,
    pub default_size: u32,
    pub default_flags: Option<u32>,
    /// Subtracted from every timestamp (edit list), in track ticks.
    pub edit_shift: i64,
    /// Why this track cannot be carried, when it cannot.
    pub unsupported: Option<String>,
    /// Sample tables of a progressive file.
    pub stbl: Option<Vec<u8>>,
}

fn sample_entry(kind: [u8; 4], body: &[u8], id: u32, timescale: u32, video: bool) -> (TrackInfo, usize, Option<String>) {
    let mut info = TrackInfo { id, kind: if video { TrackKind::Video } else { TrackKind::Audio }, codec: Codec::Unknown, timescale, width: None, height: None, sample_rate: None, channels: None, codec_private: None };
    let mut nal_len = 4;
    let name = String::from_utf8_lossy(&kind).trim().to_string();
    match &kind {
        b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"dvh1" | b"dvhe" => {
            let hevc = !kind.starts_with(b"avc");
            info.codec = if hevc { Codec::Hevc } else { Codec::H264 };
            info.width = u16_at(body, 24).map(|v| v as u32).filter(|v| *v > 0);
            info.height = u16_at(body, 26).map(|v| v as u32).filter(|v| *v > 0);
            let cfg = body.get(78..).and_then(|c| find(c, if hevc { b"hvcC" } else { b"avcC" }));
            if let Some(cfg) = cfg {
                if let Some((w, h, n)) = codec::record_info(info.codec, cfg) {
                    info.width = Some(w);
                    info.height = Some(h);
                    nal_len = n as usize;
                } else {
                    nal_len = codec::nal_length_size(info.codec, cfg);
                }
                // a record without parameter sets (avc3/hev1) is filled from the stream
                if codec::record_info(info.codec, cfg).is_some() {
                    info.codec_private = Some(Bytes::copy_from_slice(cfg));
                }
            }
            (info, nal_len, None)
        }
        b"mp4a" => {
            let version = u16_at(body, 8).unwrap_or(0);
            info.channels = u16_at(body, 16).map(|c| c.clamp(1, 255) as u8);
            info.sample_rate = u32_at(body, 24).map(|r| r >> 16).filter(|r| *r > 0);
            let extra = match version {
                1 => 16,
                2 => 36,
                _ => 0,
            };
            let esds = body.get(28 + extra..).and_then(|c| find(c, b"esds")).and_then(parse_esds);
            match esds {
                Some((0x40 | 0x66 | 0x67 | 0x68, dsi)) => {
                    info.codec = Codec::Aac;
                    if let Some(asc) = dsi.as_deref().and_then(aac::parse_asc) {
                        info.sample_rate = Some(asc.sample_rate);
                        info.channels = Some(asc.channels);
                    }
                    info.codec_private = dsi.map(Bytes::from);
                    let ok = info.codec_private.is_some();
                    (info, 0, (!ok).then(|| "aac without config".to_string()))
                }
                Some((0x69 | 0x6b, _)) => {
                    info.codec = Codec::Mp3;
                    (info, 0, None)
                }
                Some((oti, _)) => (info, 0, Some(format!("mp4a object type 0x{oti:02x}"))),
                None => (info, 0, Some("mp4a without esds".into())),
            }
        }
        b"Opus" => {
            info.codec = Codec::Opus;
            let head = body.get(28..).and_then(|c| find(c, b"dOps")).and_then(opus_head_from_dops);
            info.sample_rate = Some(48_000);
            if let Some(h) = &head {
                info.channels = Some(h[9]);
            }
            let ok = head.is_some();
            info.codec_private = head.map(Bytes::from);
            (info, 0, (!ok).then(|| "opus without dOps".to_string()))
        }
        b"encv" | b"enca" => (info, 0, Some("encrypted (DRM)".into())),
        _ => (info, 0, Some(name)),
    }
}

fn parse_elst(edts: &[u8], movie_ts: u32, track_ts: u32) -> i64 {
    let Some(elst) = find(edts, b"elst") else { return 0 };
    let v = elst.first().copied().unwrap_or(0);
    let n = u32_at(elst, 4).unwrap_or(0).min(16) as usize;
    let mut delay = 0i64;
    let entry = if v == 1 { 20 } else { 12 };
    for i in 0..n {
        let o = 8 + i * entry;
        let (dur, media) = if v == 1 {
            match (u64_at(elst, o), u64_at(elst, o + 8)) {
                (Some(d), Some(m)) => (d as i64, m as i64),
                _ => break,
            }
        } else {
            match (u32_at(elst, o), u32_at(elst, o + 4)) {
                (Some(d), Some(m)) => (d as i64, m as i32 as i64),
                _ => break,
            }
        };
        if media == -1 {
            if movie_ts > 0 {
                let d = (dur as i128 * track_ts as i128 / movie_ts as i128).clamp(0, 1 << 40) as i64;
                delay = delay.saturating_add(d);
            }
            continue;
        }
        return media.clamp(-(1 << 40), 1 << 40) - delay.min(1 << 40);
    }
    -delay.min(1 << 40)
}

/// Tracks of a moov body.
pub fn parse_moov(moov: &[u8]) -> Vec<Mp4Track> {
    let movie_ts = find(moov, b"mvhd").and_then(|m| if m.first() == Some(&1) { u32_at(m, 20) } else { u32_at(m, 12) }).unwrap_or(1000);
    let mut tracks = Vec::new();
    for (k, trak) in children(moov) {
        if &k != b"trak" {
            continue;
        }
        let Some(tkhd) = find(trak, b"tkhd") else { continue };
        let Some(id) = (if tkhd.first() == Some(&1) { u32_at(tkhd, 20) } else { u32_at(tkhd, 12) }) else { continue };
        let Some(mdia) = find(trak, b"mdia") else { continue };
        let timescale = find(mdia, b"mdhd").and_then(|m| if m.first() == Some(&1) { u32_at(m, 20) } else { u32_at(m, 12) }).unwrap_or(0);
        let handler = find(mdia, b"hdlr").and_then(|h| h.get(8..12)).unwrap_or(&[]);
        let video = handler == b"vide";
        if !video && handler != b"soun" {
            continue;
        }
        let stbl = find_path(mdia, &[b"minf", b"stbl"]);
        let Some(stsd) = stbl.and_then(|s| find(s, b"stsd")) else { continue };
        let Some((kind, body)) = stsd.get(8..).and_then(|e| children(e).next()) else { continue };
        let (info, nal_len, unsupported) = sample_entry(kind, body, id, timescale.max(1), video);
        let edit_shift = find(trak, b"edts").map(|e| parse_elst(e, movie_ts, timescale.max(1))).unwrap_or(0);
        tracks.push(Mp4Track { info, nal_len, default_duration: 0, default_size: 0, default_flags: None, edit_shift, unsupported, stbl: stbl.map(|s| s.to_vec()) });
    }
    if let Some(mvex) = find(moov, b"mvex") {
        for (k, trex) in children(mvex) {
            if &k != b"trex" {
                continue;
            }
            let Some(id) = u32_at(trex, 4) else { continue };
            if let Some(t) = tracks.iter_mut().find(|t| t.info.id == id) {
                t.default_duration = u32_at(trex, 12).unwrap_or(0);
                t.default_size = u32_at(trex, 16).unwrap_or(0);
                t.default_flags = u32_at(trex, 20);
            }
        }
    }
    tracks
}

// ── Fragments ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy)]
struct Sample {
    track: u32,
    /// Absolute stream offset.
    offset: u64,
    size: u32,
    dts: i64,
    cto: i64,
    duration: u32,
    /// None: no flags anywhere, decide from the bitstream.
    sync: Option<bool>,
}

struct TrackState {
    t: Mp4Track,
    next_dts: Option<i64>,
    disc: bool,
}

fn parse_traf(traf: &[u8], moof_pos: u64, implicit_base: &mut u64, tracks: &mut BTreeMap<u32, TrackState>, out: &mut Vec<Sample>, w: &mut Warnings) {
    let Some(tfhd) = find(traf, b"tfhd") else {
        w.bump(Warn::BadBox);
        return;
    };
    let flags = u32_at(tfhd, 0).unwrap_or(0) & 0xff_ffff;
    let Some(id) = u32_at(tfhd, 4) else { return };
    let Some(ts) = tracks.get_mut(&id) else { return };
    let mut p = 8usize;
    let mut take = |present: bool, n: usize| -> Option<usize> {
        if !present {
            return None;
        }
        let at = p;
        p += n;
        Some(at)
    };
    let base_off = take(flags & 1 != 0, 8).and_then(|o| u64_at(tfhd, o));
    take(flags & 2 != 0, 4);
    let def_dur = take(flags & 8 != 0, 4).and_then(|o| u32_at(tfhd, o)).unwrap_or(ts.t.default_duration);
    let def_size = take(flags & 0x10 != 0, 4).and_then(|o| u32_at(tfhd, o)).unwrap_or(ts.t.default_size);
    let def_flags = take(flags & 0x20 != 0, 4).and_then(|o| u32_at(tfhd, o)).or(ts.t.default_flags);
    // Explicit base offsets refer to the source file, which a byte stream
    // of concatenated segments does not have: only use them when they
    // point into this fragment's data.
    let base = match base_off {
        Some(b) if b >= moof_pos => b,
        _ if flags & 0x2_0000 != 0 || base_off.is_some() => moof_pos,
        _ => *implicit_base,
    };
    if let Some(tfdt) = find(traf, b"tfdt") {
        // 62 bits are plenty (146 years at 1 GHz) and keep all sums in range
        let v = if tfdt.first() == Some(&1) { u64_at(tfdt, 4).map(|v| (v & ((1 << 62) - 1)) as i64) } else { u32_at(tfdt, 4).map(|v| v as i64) };
        if let Some(v) = v {
            if ts.next_dts.is_some_and(|n| n.abs_diff(v) > ts.t.info.timescale as u64) {
                ts.disc = true;
            }
            ts.next_dts = Some(v);
        }
    }
    let mut data_pos = base;
    for (k, trun) in children(traf) {
        if &k != b"trun" {
            continue;
        }
        let version = trun.first().copied().unwrap_or(0);
        let tf = u32_at(trun, 0).unwrap_or(0) & 0xff_ffff;
        let Some(count) = u32_at(trun, 4) else { continue };
        let count = count as usize;
        if count > MAX_SAMPLES {
            w.bump(Warn::BadBox);
            continue;
        }
        let mut o = 8usize;
        if tf & 1 != 0 {
            let Some(off) = u32_at(trun, o) else { continue };
            data_pos = base.wrapping_add(off as i32 as i64 as u64);
            o += 4;
        }
        let first_flags = if tf & 4 != 0 {
            let f = u32_at(trun, o);
            o += 4;
            f
        } else {
            None
        };
        let per = [0x100, 0x200, 0x400, 0x800].iter().filter(|b| tf & **b != 0).count() * 4;
        if trun.len() < o + per * count {
            w.bump(Warn::BadBox);
            continue;
        }
        let mut dts = ts.next_dts.unwrap_or(0);
        for i in 0..count {
            let mut f = o + i * per;
            let mut field = |present: bool| -> Option<u32> {
                if !present {
                    return None;
                }
                let v = u32_at(trun, f);
                f += 4;
                v
            };
            let dur = field(tf & 0x100 != 0).unwrap_or(def_dur);
            let size = field(tf & 0x200 != 0).unwrap_or(def_size);
            let sflags = field(tf & 0x400 != 0).or(if i == 0 { first_flags } else { None }).or(def_flags);
            let cto = field(tf & 0x800 != 0).map(|c| if version == 0 { c as i64 } else { c as i32 as i64 }).unwrap_or(0);
            out.push(Sample { track: id, offset: data_pos, size, dts, cto, duration: dur, sync: sflags.map(|f| f & 0x1_0000 == 0) });
            data_pos = data_pos.wrapping_add(size as u64);
            dts = dts.saturating_add(dur as i64).min(1 << 62);
        }
        ts.next_dts = Some(dts);
    }
    *implicit_base = data_pos;
}

/// Streaming demuxer for fragmented MP4 / CMAF byte streams.
pub struct Fmp4Demuxer {
    buf: Vec<u8>,
    /// Stream offset of `buf[0]`.
    pos: u64,
    tracks: BTreeMap<u32, TrackState>,
    configured: BTreeMap<u32, TrackInfo>,
    pending: Vec<Sample>,
    in_sync: bool,
    warnings: Warnings,
}

impl Default for Fmp4Demuxer {
    fn default() -> Self {
        Self::new()
    }
}

const KNOWN: [&[u8; 4]; 12] = [b"ftyp", b"styp", b"moov", b"moof", b"mdat", b"sidx", b"free", b"skip", b"prft", b"emsg", b"mfra", b"uuid"];

impl Fmp4Demuxer {
    pub fn new() -> Self {
        Fmp4Demuxer { buf: Vec::new(), pos: 0, tracks: BTreeMap::new(), configured: BTreeMap::new(), pending: Vec::new(), in_sync: true, warnings: Warnings::default() }
    }

    /// Continue a file at stream offset `pos` with the tracks of `moov`
    /// (used for seeking in fragmented files).
    pub fn resume_at(moov: &[u8], pos: u64, out: &mut Vec<DemuxEvent>) -> Self {
        let mut d = Self::new();
        d.on_moov(moov, out);
        d.pos = pos;
        d
    }

    pub fn tracks(&self) -> Vec<TrackInfo> {
        self.configured.values().cloned().collect()
    }

    /// Bytes buffered but not yet parsed (an incomplete box).
    pub fn pending_bytes(&self) -> usize {
        self.buf.len()
    }

    /// Forget the incomplete box; the next push must resend those bytes
    /// (a reader at the end of a growing file).
    pub fn drop_pending(&mut self) {
        self.buf.clear();
    }

    fn on_moov(&mut self, body: &[u8], out: &mut Vec<DemuxEvent>) {
        let parsed = parse_moov(body);
        if parsed.is_empty() {
            self.warnings.bump(Warn::BadBox);
            return;
        }
        let mut decl = Vec::new();
        let mut new_tracks = BTreeMap::new();
        for t in parsed {
            if t.unsupported.is_none() {
                decl.push(StreamDecl { id: t.info.id, kind: t.info.kind, codec: t.info.codec });
            }
            let id = t.info.id;
            let prev = self.tracks.remove(&id);
            let next_dts = prev.as_ref().and_then(|p| p.next_dts);
            new_tracks.insert(id, TrackState { t, next_dts, disc: prev.is_some() });
        }
        self.tracks = new_tracks;
        out.push(DemuxEvent::Streams(decl));
        let configured: BTreeMap<u32, TrackInfo> = self.tracks.values().filter(|t| t.t.unsupported.is_none() && is_configured(&t.t.info)).map(|t| (t.t.info.id, t.t.info.clone())).collect();
        if configured != self.configured {
            self.configured = configured;
            out.push(DemuxEvent::Tracks(self.configured.values().cloned().collect()));
        }
    }

    fn on_moof(&mut self, body: &[u8], moof_pos: u64) {
        if !self.pending.is_empty() {
            self.warnings.bump(Warn::BadBox); // fragment without media data
            self.pending.clear();
        }
        let mut implicit = moof_pos;
        let mut w = Warnings::default();
        let mut samples = Vec::new();
        for (k, traf) in children(body) {
            if &k == b"traf" {
                parse_traf(traf, moof_pos, &mut implicit, &mut self.tracks, &mut samples, &mut w);
            }
        }
        self.warnings.merge(&w);
        self.pending = samples;
    }

    fn on_mdat(&mut self, data: &[u8], data_pos: u64, out: &mut Vec<DemuxEvent>) {
        let samples = std::mem::take(&mut self.pending);
        let end = data_pos + data.len() as u64;
        for s in samples {
            if s.offset < data_pos || s.offset + s.size as u64 > end {
                self.warnings.bump(Warn::BadBox);
                continue;
            }
            let at = (s.offset - data_pos) as usize;
            let bytes = &data[at..at + s.size as usize];
            self.emit_sample(s, bytes, out);
        }
    }

    fn emit_sample(&mut self, s: Sample, bytes: &[u8], out: &mut Vec<DemuxEvent>) {
        let Some(ts) = self.tracks.get_mut(&s.track) else { return };
        if ts.t.unsupported.is_some() {
            return;
        }
        let info = &mut ts.t.info;
        let (data, keyframe) = match info.codec {
            Codec::H264 | Codec::Hevc => {
                let annexb = codec::length_prefixed_to_annexb(bytes, ts.t.nal_len);
                if annexb.is_empty() {
                    self.warnings.bump(Warn::BadAccessUnit);
                    return;
                }
                // in-band parameter sets: first config of avc3/hev1, size changes
                if let Some(cfg) = codec::config_from_annexb(info.codec, &annexb) {
                    if info.codec_private.is_none() || info.width != Some(cfg.width) || info.height != Some(cfg.height) {
                        info.width = Some(cfg.width);
                        info.height = Some(cfg.height);
                        info.codec_private = Some(Bytes::from(cfg.record));
                        self.configured.insert(info.id, info.clone());
                        out.push(DemuxEvent::Tracks(self.configured.values().cloned().collect()));
                    }
                }
                let key = s.sync.unwrap_or_else(|| codec::is_keyframe(info.codec, &annexb));
                (annexb, key)
            }
            _ => (bytes.to_vec(), true),
        };
        if info.codec_private.is_none() && matches!(info.codec, Codec::H264 | Codec::Hevc | Codec::Aac) {
            self.warnings.bump(Warn::Unconfigured);
            return;
        }
        let shift = ts.t.edit_shift;
        let dts = s.dts.saturating_sub(shift);
        out.push(DemuxEvent::Packet(Packet {
            track: s.track,
            pts: dts.saturating_add(s.cto),
            dts,
            duration: Some(s.duration as i64),
            keyframe,
            discontinuity: std::mem::take(&mut ts.disc),
            data: Bytes::from(data),
        }));
    }

    fn process(&mut self, kind: [u8; 4], body: &[u8], box_pos: u64, header: usize, out: &mut Vec<DemuxEvent>) {
        match &kind {
            b"moov" => self.on_moov(body, out),
            b"moof" => self.on_moof(body, box_pos),
            b"mdat" => self.on_mdat(body, box_pos + header as u64, out),
            _ => {}
        }
    }
}

fn is_configured(t: &TrackInfo) -> bool {
    match t.codec {
        Codec::H264 | Codec::Hevc | Codec::Aac | Codec::Opus => t.codec_private.is_some(),
        Codec::Mp3 => true,
        Codec::Unknown => false,
    }
}

impl Demuxer for Fmp4Demuxer {
    fn push(&mut self, data: &[u8], out: &mut Vec<DemuxEvent>) {
        self.buf.extend_from_slice(data);
        let mut i = 0usize;
        loop {
            let Some(h) = read_header(&self.buf[i..]) else { break };
            let ok = plausible_kind(&h.kind) && (h.size == 0 || (h.size >= h.header as u64 && h.size <= MAX_BOX));
            if !ok {
                if self.in_sync {
                    self.warnings.bump(Warn::SyncLost);
                    self.in_sync = false;
                }
                // next known box type
                let mut j = i + 1;
                let mut found = None;
                while j + 8 <= self.buf.len() {
                    if KNOWN.iter().any(|k| &self.buf[j + 4..j + 8] == *k) {
                        found = Some(j);
                        break;
                    }
                    j += 1;
                }
                match found {
                    Some(j) => {
                        i = j;
                        continue;
                    }
                    None => {
                        i = self.buf.len().saturating_sub(7);
                        break;
                    }
                }
            }
            if h.size == 0 {
                break; // runs to the end: handled at flush
            }
            let size = h.size as usize;
            if self.buf.len() - i < size {
                break;
            }
            self.in_sync = true;
            let body = self.buf[i + h.header..i + size].to_vec();
            self.process(h.kind, &body, self.pos + i as u64, h.header, out);
            i += size;
        }
        self.buf.drain(..i);
        self.pos += i as u64;
    }

    fn flush(&mut self, out: &mut Vec<DemuxEvent>) {
        if let Some(h) = read_header(&self.buf) {
            if (h.size == 0 || h.size > self.buf.len() as u64) && self.buf.len() >= h.header && &h.kind == b"mdat" {
                // truncated or open-ended media data: take what is there
                let body = self.buf[h.header..].to_vec();
                let pos = self.pos;
                self.process(h.kind, &body, pos, h.header, out);
            }
        }
        self.pos += self.buf.len() as u64;
        self.buf.clear();
    }

    fn warnings(&self) -> &Warnings {
        &self.warnings
    }

    fn unsupported(&self) -> Vec<String> {
        self.tracks.values().filter_map(|t| t.t.unsupported.clone()).collect()
    }
}

// ── Progressive sample tables ────────────────────────────────────────

/// One sample of a progressive file.
#[derive(Debug, Clone, Copy)]
pub struct TableSample {
    pub offset: u64,
    pub size: u32,
    pub dts: i64,
    pub cto: i64,
    pub sync: bool,
}

/// Samples of a progressive track from its stbl (bounded, tolerant).
pub fn table_samples(stbl: &[u8], max: usize) -> Vec<TableSample> {
    let mut out = Vec::new();
    let Some(stsz) = find(stbl, b"stsz") else { return out };
    let fixed = u32_at(stsz, 4).unwrap_or(0);
    let count = (u32_at(stsz, 8).unwrap_or(0) as usize).min(max);
    let size_of = |i: usize| if fixed != 0 { Some(fixed) } else { u32_at(stsz, 12 + i * 4) };
    let chunks: Vec<u64> = if let Some(stco) = find(stbl, b"stco") {
        let n = u32_at(stco, 4).unwrap_or(0) as usize;
        (0..n.min(max)).map_while(|i| u32_at(stco, 8 + i * 4).map(|v| v as u64)).collect()
    } else if let Some(co64) = find(stbl, b"co64") {
        let n = u32_at(co64, 4).unwrap_or(0) as usize;
        (0..n.min(max)).map_while(|i| u64_at(co64, 8 + i * 8)).collect()
    } else {
        return out;
    };
    let stsc: Vec<(u32, u32)> = find(stbl, b"stsc")
        .map(|s| {
            let n = u32_at(s, 4).unwrap_or(0) as usize;
            (0..n.min(max)).map_while(|i| Some((u32_at(s, 8 + i * 12)?, u32_at(s, 12 + i * 12)?))).collect()
        })
        .unwrap_or_default();
    let mut deltas = Vec::new();
    if let Some(stts) = find(stbl, b"stts") {
        let n = u32_at(stts, 4).unwrap_or(0) as usize;
        for i in 0..n.min(max) {
            let (Some(c), Some(d)) = (u32_at(stts, 8 + i * 8), u32_at(stts, 12 + i * 8)) else { break };
            deltas.push((c, d));
        }
    }
    let mut ctts = Vec::new();
    if let Some(c) = find(stbl, b"ctts") {
        let n = u32_at(c, 4).unwrap_or(0) as usize;
        for i in 0..n.min(max) {
            let (Some(k), Some(o)) = (u32_at(c, 8 + i * 8), u32_at(c, 12 + i * 8)) else { break };
            ctts.push((k, o as i32 as i64));
        }
    }
    let sync: Option<Vec<u32>> = find(stbl, b"stss").map(|s| {
        let n = u32_at(s, 4).unwrap_or(0) as usize;
        (0..n.min(max)).map_while(|i| u32_at(s, 8 + i * 4)).collect()
    });
    let (mut di, mut dleft, mut dts) = (0usize, deltas.first().map(|d| d.0).unwrap_or(0), 0i64);
    let (mut ci, mut cleft) = (0usize, ctts.first().map(|c| c.0).unwrap_or(0));
    let mut si = 0usize;
    let mut sample = 0usize;
    for (chunk_index, &chunk_off) in chunks.iter().enumerate() {
        let chunk_no = chunk_index as u32 + 1;
        let per = stsc.iter().rev().find(|(first, _)| *first <= chunk_no).map(|e| e.1).unwrap_or(0) as usize;
        let mut off = chunk_off;
        for _ in 0..per.min(max) {
            if sample >= count {
                return out;
            }
            let Some(size) = size_of(sample) else { return out };
            while dleft == 0 && di + 1 < deltas.len() {
                di += 1;
                dleft = deltas[di].0;
            }
            let delta = deltas.get(di).map(|d| d.1).unwrap_or(0);
            dleft = dleft.saturating_sub(1);
            while cleft == 0 && ci + 1 < ctts.len() {
                ci += 1;
                cleft = ctts[ci].0;
            }
            let cto = ctts.get(ci).map(|c| c.1).unwrap_or(0);
            cleft = cleft.saturating_sub(1);
            let n = sample as u32 + 1;
            let is_sync = match &sync {
                None => true,
                Some(list) => {
                    while si < list.len() && list[si] < n {
                        si += 1;
                    }
                    list.get(si) == Some(&n)
                }
            };
            out.push(TableSample { offset: off, size, dts, cto, sync: is_sync });
            off += size as u64;
            dts += delta as i64;
            sample += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::*;

    fn run(data: &[u8], chunk: usize) -> (Vec<DemuxEvent>, Warnings) {
        let mut d = Fmp4Demuxer::new();
        let mut out = Vec::new();
        for c in data.chunks(chunk.max(1)) {
            d.push(c, &mut out);
        }
        d.flush(&mut out);
        (out, *d.warnings())
    }

    fn stream() -> Vec<u8> {
        let s = SynthStream::default().frames(60).with_bframes();
        let mut v = fmp4_init(true);
        for (seg, frames) in s.video.chunks(30).enumerate() {
            let samples: Vec<_> = frames.iter().map(|f| (3000u32, (f.pts - f.dts) as i32, f.key, avcc_sample(&f.data))).collect();
            v.extend(fmp4_fragment(seg as u32 * 2 + 1, 1, frames[0].dts as u64, &samples));
            let audio: Vec<_> = s.audio.iter().filter(|(t, _)| *t >= frames[0].dts && *t < frames[0].dts + 90_000).map(|(_, a)| (1024u32, 0, true, a[7..].to_vec())).collect();
            let base = (seg as u64) * 48_000;
            v.extend(fmp4_fragment(seg as u32 * 2 + 2, 2, base, &audio));
        }
        v
    }

    #[test]
    fn demuxes_init_and_fragments() {
        let data = stream();
        for chunk in [1usize, 5, 333, 1 << 20] {
            let (ev, w) = run(&data, chunk);
            let tracks = ev.iter().find_map(|e| if let DemuxEvent::Tracks(t) = e { Some(t.clone()) } else { None }).unwrap();
            assert_eq!(tracks.len(), 2);
            assert_eq!((tracks[0].width, tracks[0].height), (Some(1280), Some(720)));
            assert_eq!(tracks[1].sample_rate, Some(48000));
            let p: Vec<&Packet> = ev.iter().filter_map(|e| if let DemuxEvent::Packet(p) = e { Some(p) } else { None }).collect();
            let v: Vec<_> = p.iter().filter(|p| p.track == 1).collect();
            assert_eq!(v.len(), 60);
            assert!(v[0].keyframe && !v[1].keyframe && v[30].keyframe);
            assert_eq!(v[1].pts - v[1].dts, 15000 - 3000); // B-frame offset kept
            assert!(v[0].data.starts_with(&[0, 0, 0, 1]));
            assert!(p.iter().filter(|p| p.track == 2).count() > 80);
            assert_eq!(w.total(), 0, "{}", w.summary());
        }
    }

    #[test]
    fn garbage_between_boxes_is_skipped() {
        let mut data = stream();
        let init_len = fmp4_init(true).len();
        data.splice(init_len..init_len, (0..999u32).map(|i| (i * 13) as u8));
        let (ev, w) = run(&data, 4096);
        assert!(w.get(Warn::SyncLost) >= 1);
        assert_eq!(ev.iter().filter(|e| matches!(e, DemuxEvent::Packet(p) if p.track == 1)).count(), 60);
    }

    #[test]
    fn random_bytes_never_panic() {
        let base = stream();
        let mut rng = Rng(99);
        for n in 0..200 {
            let mut d = base.clone();
            for _ in 0..1 + n % 20 {
                let i = rng.below(d.len() as u64) as usize;
                d[i] = rng.next() as u8;
            }
            if n % 3 == 0 {
                d.truncate(rng.below(d.len() as u64) as usize);
            }
            let _ = run(&d, 1 + (rng.below(5000) as usize));
            let noise: Vec<u8> = (0..rng.below(3000)).map(|_| rng.next() as u8).collect();
            let _ = run(&noise, 100);
            let _ = parse_moov(&noise);
            let _ = table_samples(&noise, 1000);
        }
    }
}
