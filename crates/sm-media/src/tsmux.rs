//! MPEG-TS writer (ISO/IEC 13818-1): PAT, PMT, one PES stream per track,
//! PCR on the first track. AAC frames get ADTS headers; video keyframes
//! get their parameter sets when the stream does not carry them in-band.

use crate::aac;
use crate::codec;
use crate::mkv::{Finished, MkvError};
use crate::packet::{Codec, TrackInfo, TrackKind};
use crate::sink::{parameter_sets, Sink};
use crate::ts::crc32_mpeg;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

const PMT_PID: u16 = 0x1000;
const FIRST_PID: u16 = 0x100;
/// Timestamps start here (90 kHz), so B-frame decode times stay positive.
const OFFSET: i64 = 126_000;
const PSI_EVERY: i64 = 500_000_000;

struct Stream {
    pid: u16,
    info: TrackInfo,
    stream_type: u8,
    cc: u8,
    adts: Option<[u8; 7]>,
    sets: Vec<u8>,
}

pub struct TsWriter {
    file: File,
    streams: Vec<Stream>,
    psi_cc: [u8; 2],
    last_psi: Option<i64>,
    bytes: u64,
    end_ns: i64,
    buf: Vec<u8>,
    units: u64,
    last_sync: Instant,
}

fn adts_template(t: &TrackInfo) -> Option<[u8; 7]> {
    let asc = t.codec_private.as_deref().and_then(aac::parse_asc);
    let rate = asc.map(|a| a.sample_rate).or(t.sample_rate)?;
    let sf = aac::SAMPLE_RATES.iter().position(|&r| r == rate)? as u8;
    let ot = asc.map(|a| a.object_type).filter(|o| (1..=4).contains(o)).unwrap_or(2);
    let ch = asc.map(|a| a.channels).or(t.channels).unwrap_or(2);
    let ch = if ch == 8 { 7 } else { ch.min(7) };
    let mut h = [0xFFu8, 0xF1, 0, 0, 0, 0x1F, 0xFC];
    h[2] = ((ot - 1) << 6) | (sf << 2) | (ch >> 2);
    h[3] = (ch & 3) << 6;
    Some(h)
}

fn ts_bytes(t: i64) -> [u8; 5] {
    let t = (t as u64) & ((1 << 33) - 1);
    [(((t >> 29) & 0x0e) | 1) as u8, (t >> 22) as u8, (((t >> 14) & 0xfe) | 1) as u8, (t >> 7) as u8, (((t << 1) & 0xfe) | 1) as u8]
}

fn ns_to_90k(ns: i64) -> i64 {
    (ns as i128 * 90_000 / 1_000_000_000) as i64 + OFFSET
}

impl TsWriter {
    pub fn create(path: &Path, tracks: &[TrackInfo]) -> Result<Self, MkvError> {
        if tracks.is_empty() {
            return Err(MkvError::Unsupported("no tracks".into()));
        }
        let mut streams = Vec::new();
        for (i, t) in tracks.iter().enumerate() {
            let stream_type = match t.codec {
                Codec::H264 => 0x1b,
                Codec::Hevc => 0x24,
                Codec::Aac => 0x0f,
                Codec::Mp3 => 0x03,
                c => return Err(MkvError::Unsupported(format!("{c:?} in MPEG-TS"))),
            };
            let adts = if t.codec == Codec::Aac { Some(adts_template(t).ok_or_else(|| MkvError::Unsupported("AAC without a usable configuration".into()))?) } else { None };
            streams.push(Stream { pid: FIRST_PID + i as u16, info: t.clone(), stream_type, cc: 0, adts, sets: parameter_sets(t) });
        }
        let file = File::create(path)?;
        Ok(TsWriter { file, streams, psi_cc: [0, 0], last_psi: None, bytes: 0, end_ns: 0, buf: Vec::with_capacity(1 << 16), units: 0, last_sync: Instant::now() })
    }

    fn section(&mut self, pid: u16, which: usize, body: &[u8]) {
        let mut p = [0xFFu8; 188];
        p[0] = 0x47;
        p[1] = 0x40 | (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = 0x10 | (self.psi_cc[which] & 0x0f);
        self.psi_cc[which] = self.psi_cc[which].wrapping_add(1);
        p[4] = 0; // pointer field
        let n = body.len().min(183 - 4);
        p[5..5 + n].copy_from_slice(&body[..n]);
        let crc = crc32_mpeg(&body[..n]);
        p[5 + n..9 + n].copy_from_slice(&crc.to_be_bytes());
        self.buf.extend_from_slice(&p);
    }

    fn write_psi(&mut self) {
        // PAT
        let mut pat = vec![0x00, 0xB0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xE0 | (PMT_PID >> 8) as u8, PMT_PID as u8];
        let len = pat.len() - 3 + 4;
        pat[1] = 0xB0 | (len >> 8) as u8;
        pat[2] = len as u8;
        self.section(0, 0, &pat);
        // PMT
        let pcr = self.streams[0].pid;
        let mut pmt = vec![0x02, 0xB0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00, 0xE0 | (pcr >> 8) as u8, pcr as u8, 0xF0, 0x00];
        for s in &self.streams {
            pmt.extend_from_slice(&[s.stream_type, 0xE0 | (s.pid >> 8) as u8, s.pid as u8, 0xF0, 0x00]);
        }
        let len = pmt.len() - 3 + 4;
        pmt[1] = 0xB0 | (len >> 8) as u8;
        pmt[2] = len as u8;
        self.section(PMT_PID, 1, &pmt);
    }

    fn pes(&mut self, index: usize, dts: i64, pts: i64, payload: &[u8], pcr: Option<i64>, random_access: bool) {
        let video = self.streams[index].info.kind == TrackKind::Video;
        let with_dts = dts != pts;
        let hdr_len = if with_dts { 10 } else { 5 };
        let mut pes = Vec::with_capacity(payload.len() + 19);
        pes.extend_from_slice(&[0, 0, 1, if video { 0xE0 } else { 0xC0 }]);
        let total = 3 + hdr_len + payload.len();
        let len = if video || total > 0xffff { 0 } else { total as u16 };
        pes.extend_from_slice(&len.to_be_bytes());
        pes.extend_from_slice(&[0x80, if with_dts { 0xC0 } else { 0x80 }, hdr_len as u8]);
        let mut p = ts_bytes(pts);
        p[0] = (p[0] & 0x0f) | if with_dts { 0x30 } else { 0x20 };
        pes.extend_from_slice(&p);
        if with_dts {
            let mut d = ts_bytes(dts);
            d[0] = (d[0] & 0x0f) | 0x10;
            pes.extend_from_slice(&d);
        }
        pes.extend_from_slice(payload);

        let pid = self.streams[index].pid;
        let mut pos = 0;
        let mut first = true;
        while pos < pes.len() {
            let mut p = [0xFFu8; 188];
            p[0] = 0x47;
            p[1] = (if first { 0x40 } else { 0 }) | (pid >> 8) as u8;
            p[2] = pid as u8;
            let cc = self.streams[index].cc;
            self.streams[index].cc = cc.wrapping_add(1) & 0x0f;
            // adaptation field: PCR / random access on the first packet, stuffing on the last
            let mut af: Vec<u8> = Vec::new();
            if first && (pcr.is_some() || random_access) {
                let mut flags = 0u8;
                if random_access {
                    flags |= 0x40;
                }
                af.push(0);
                if let Some(pcr) = pcr {
                    flags |= 0x10;
                    let base = (pcr as u64) & ((1 << 33) - 1);
                    af.extend_from_slice(&[(base >> 25) as u8, (base >> 17) as u8, (base >> 9) as u8, (base >> 1) as u8, (((base & 1) << 7) as u8) | 0x7e, 0]);
                }
                af[0] = flags;
            }
            let left = pes.len() - pos;
            let room = 184 - if af.is_empty() { 0 } else { 1 + af.len() };
            if af.is_empty() && left >= 184 {
                p[3] = 0x10 | cc;
                p[4..].copy_from_slice(&pes[pos..pos + 184]);
                pos += 184;
            } else {
                // adaptation field (length byte + content), stuffed so the
                // payload ends the packet
                let field = if left < room { 184 - left } else { 1 + af.len() };
                if field >= 2 && af.is_empty() {
                    af.push(0); // flags
                }
                af.resize(field - 1, 0xFF);
                let n = 184 - field;
                p[3] = 0x30 | cc;
                p[4] = (field - 1) as u8;
                p[5..4 + field].copy_from_slice(&af);
                p[4 + field..].copy_from_slice(&pes[pos..pos + n]);
                pos += n;
            }
            first = false;
            self.buf.extend_from_slice(&p);
        }
    }
}

impl Sink for TsWriter {
    fn write(&mut self, track: u64, dts_ns: i64, pts_ns: i64, duration_ns: Option<i64>, keyframe: bool, data: &[u8]) -> std::io::Result<()> {
        let Some(index) = (track as usize).checked_sub(1).filter(|&i| i < self.streams.len()) else { return Ok(()) };
        let video = self.streams[index].info.kind == TrackKind::Video;
        let has_video = self.streams.iter().any(|s| s.info.kind == TrackKind::Video);
        if self.last_psi.is_none_or(|t| dts_ns - t >= PSI_EVERY || dts_ns < t) || (video && keyframe) {
            self.write_psi();
            self.last_psi = Some(dts_ns);
        }
        let dts = ns_to_90k(dts_ns);
        let pts = ns_to_90k(pts_ns.max(dts_ns));
        // PCR (90 kHz base, extension 0) a little ahead of the decode time
        let pcr = (index == 0).then(|| (dts - 9_000).max(0));
        let s = &self.streams[index];
        let payload: Vec<u8> = match s.info.codec {
            Codec::H264 | Codec::Hevc => {
                let mut au = Vec::with_capacity(data.len() + 64);
                let au_nal: &[u8] = if s.info.codec == Codec::H264 { &[0, 0, 0, 1, 0x09, 0xF0] } else { &[0, 0, 0, 1, 0x46, 0x01, 0x50] };
                let inband = codec::config_from_annexb(s.info.codec, data).is_some();
                au.extend_from_slice(au_nal);
                if keyframe && !inband {
                    au.extend_from_slice(&s.sets);
                }
                // the access unit without its own delimiters
                for nal in codec::split_annexb(data) {
                    let t = if s.info.codec == Codec::H264 { nal.first().map(|b| b & 0x1f) == Some(9) } else { nal.first().map(|b| (b >> 1) & 0x3f) == Some(35) };
                    if !t && !nal.is_empty() {
                        au.extend_from_slice(&[0, 0, 0, 1]);
                        au.extend_from_slice(nal);
                    }
                }
                au
            }
            Codec::Aac => {
                if aac::parse_adts(data).is_some() {
                    data.to_vec()
                } else {
                    let mut h = s.adts.unwrap_or([0xFF, 0xF1, 0x50, 0x80, 0, 0x1F, 0xFC]);
                    let len = data.len() + 7;
                    h[3] = (h[3] & 0xC0) | ((len >> 11) & 3) as u8;
                    h[4] = (len >> 3) as u8;
                    h[5] = (((len & 7) << 5) as u8) | 0x1F;
                    let mut v = h.to_vec();
                    v.extend_from_slice(data);
                    v
                }
            }
            _ => data.to_vec(),
        };
        let random_access = keyframe && (video || !has_video);
        self.pes(index, dts, pts, &payload, pcr, random_access);
        self.end_ns = self.end_ns.max(pts_ns + duration_ns.unwrap_or(0));
        self.units += 1;
        if self.buf.len() >= 256 << 10 || (video && keyframe) {
            self.flush()?;
        }
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes + self.buf.len() as u64
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buf.is_empty() {
            self.file.write_all(&self.buf)?;
            self.bytes += self.buf.len() as u64;
            self.buf.clear();
        }
        if self.last_sync.elapsed() >= Duration::from_secs(10) {
            let _ = self.file.sync_data();
            self.last_sync = Instant::now();
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<Finished, MkvError> {
        self.flush()?;
        let _ = self.file.sync_data();
        Ok(Finished { bytes: self.bytes, duration_ms: self.end_ns / 1_000_000, clusters: self.units, cues: 0 })
    }
}
