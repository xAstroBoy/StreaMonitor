//! Fragmented MP4 writer (ISO/IEC 14496-12): `ftyp` + `moov` with empty
//! sample tables and `mvex`, then one `moof` + `mdat` per fragment. A
//! fragment starts at a video keyframe (at least 1 s after the previous
//! one) or after 2 s; each is written in one piece, so the file plays up
//! to the last complete fragment after a crash.

use crate::mkv::{record_with_4_byte_lengths, Finished, MkvError, MkvOptions};
use crate::packet::{Codec, TrackInfo, TrackKind};
use crate::sink::Sink;
use crate::codec;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::{Duration, Instant};

const MIN_FRAGMENT: i64 = 1_000_000_000;
const MAX_FRAGMENT: i64 = 2_000_000_000;

struct Sample {
    dts: i64,
    pts: i64,
    duration: Option<i64>,
    key: bool,
    data: Vec<u8>,
}

struct Track {
    info: TrackInfo,
    timescale: u32,
    samples: Vec<Sample>,
    last_delta: i64,
}

pub struct Fmp4Writer {
    file: File,
    tracks: Vec<Track>,
    seq: u32,
    frag_start: Option<i64>,
    bytes: u64,
    end_ns: i64,
    last_sync: Instant,
    duration_pos: u64,
    mehd_pos: u64,
}

fn bx(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(body.len() + 8);
    v.extend_from_slice(&((body.len() + 8) as u32).to_be_bytes());
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version, (flags >> 16) as u8, (flags >> 8) as u8, flags as u8];
    b.extend_from_slice(body);
    bx(kind, &b)
}

fn cat(parts: &[Vec<u8>]) -> Vec<u8> {
    parts.concat()
}

const MATRIX: [u32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let n = body.len() as u32;
    let mut v = vec![tag, 0x80 | ((n >> 21) & 0x7f) as u8, 0x80 | ((n >> 14) & 0x7f) as u8, 0x80 | ((n >> 7) & 0x7f) as u8, (n & 0x7f) as u8];
    v.extend_from_slice(body);
    v
}

fn esds(object_type: u8, dsi: Option<&[u8]>) -> Vec<u8> {
    let mut dc = vec![object_type, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    if let Some(d) = dsi {
        dc.extend(descriptor(5, d));
    }
    let mut es = vec![0, 1, 0];
    es.extend(descriptor(4, &dc));
    es.extend(descriptor(6, &[2]));
    full(b"esds", 0, 0, &descriptor(3, &es))
}

/// OpusHead (Ogg mapping) to the body of a `dOps` box.
fn dops_from_opus_head(h: &[u8]) -> Option<Vec<u8>> {
    if h.len() < 19 || &h[..8] != b"OpusHead" {
        return None;
    }
    let mut d = vec![0, h[9]];
    d.extend_from_slice(&u16::from_le_bytes([h[10], h[11]]).to_be_bytes());
    d.extend_from_slice(&u32::from_le_bytes([h[12], h[13], h[14], h[15]]).to_be_bytes());
    d.extend_from_slice(&i16::from_le_bytes([h[16], h[17]]).to_be_bytes());
    d.push(h[18]);
    if h[18] != 0 {
        d.extend_from_slice(h.get(19..21 + h[9] as usize)?);
    }
    Some(d)
}

fn sample_entry(t: &TrackInfo) -> Result<Vec<u8>, MkvError> {
    let unsupported = || MkvError::Unsupported(format!("{:?} in MP4", t.codec));
    match t.kind {
        TrackKind::Video => {
            let record = t.codec_private.as_deref().ok_or_else(|| MkvError::Unsupported("video without a configuration record".into()))?;
            let record = record_with_4_byte_lengths(t.codec, record);
            let (kind, cfg) = match t.codec {
                Codec::H264 => (b"avc1", bx(b"avcC", &record)),
                Codec::Hevc => (b"hvc1", bx(b"hvcC", &record)),
                _ => return Err(unsupported()),
            };
            let mut b = vec![0u8; 6];
            b.extend_from_slice(&1u16.to_be_bytes()); // data reference index
            b.extend_from_slice(&[0u8; 16]);
            b.extend_from_slice(&(t.width.unwrap_or(0) as u16).to_be_bytes());
            b.extend_from_slice(&(t.height.unwrap_or(0) as u16).to_be_bytes());
            b.extend_from_slice(&0x0048_0000u32.to_be_bytes());
            b.extend_from_slice(&0x0048_0000u32.to_be_bytes());
            b.extend_from_slice(&[0, 0, 0, 0, 0, 1]);
            b.extend_from_slice(&[0u8; 32]);
            b.extend_from_slice(&[0, 0x18, 0xff, 0xff]);
            b.extend(cfg);
            Ok(bx(kind, &b))
        }
        TrackKind::Audio => {
            let rate = t.sample_rate.unwrap_or(48_000);
            let channels = t.channels.unwrap_or(2) as u16;
            let (kind, cfg): (&[u8; 4], Vec<u8>) = match t.codec {
                Codec::Aac => (b"mp4a", esds(0x40, t.codec_private.as_deref())),
                Codec::Mp3 => (b"mp4a", esds(0x6B, None)),
                Codec::Opus => {
                    let d = t.codec_private.as_deref().and_then(dops_from_opus_head).ok_or_else(unsupported)?;
                    (b"Opus", bx(b"dOps", &d))
                }
                _ => return Err(unsupported()),
            };
            let mut b = vec![0u8; 6];
            b.extend_from_slice(&1u16.to_be_bytes());
            b.extend_from_slice(&[0u8; 8]);
            b.extend_from_slice(&channels.to_be_bytes());
            b.extend_from_slice(&16u16.to_be_bytes());
            b.extend_from_slice(&[0u8; 4]);
            let r = if rate > 0xffff { 0 } else { rate };
            b.extend_from_slice(&(r << 16).to_be_bytes());
            b.extend(cfg);
            Ok(bx(kind, &b))
        }
    }
}

fn trak(id: u32, t: &TrackInfo, timescale: u32) -> Result<Vec<u8>, MkvError> {
    let video = t.kind == TrackKind::Video;
    let mut tk = Vec::new();
    tk.extend_from_slice(&[0u8; 8]);
    tk.extend_from_slice(&id.to_be_bytes());
    tk.extend_from_slice(&[0u8; 4 + 4 + 8]);
    tk.extend_from_slice(&0u16.to_be_bytes()); // layer
    tk.extend_from_slice(&0u16.to_be_bytes()); // alternate group
    tk.extend_from_slice(&(if video { 0u16 } else { 0x0100 }).to_be_bytes());
    tk.extend_from_slice(&[0, 0]);
    for m in MATRIX {
        tk.extend_from_slice(&m.to_be_bytes());
    }
    tk.extend_from_slice(&((t.width.unwrap_or(0) * if video { 1 } else { 0 }) << 16).to_be_bytes());
    tk.extend_from_slice(&((t.height.unwrap_or(0) * if video { 1 } else { 0 }) << 16).to_be_bytes());
    let tkhd = full(b"tkhd", 0, 3, &tk);

    let mut md = vec![0u8; 8];
    md.extend_from_slice(&timescale.to_be_bytes());
    md.extend_from_slice(&0u32.to_be_bytes());
    md.extend_from_slice(&[0x55, 0xc4, 0, 0]); // language "und"
    let mdhd = full(b"mdhd", 0, 0, &md);
    let mut hd = vec![0u8; 4];
    hd.extend_from_slice(if video { b"vide" } else { b"soun" });
    hd.extend_from_slice(&[0u8; 12]);
    hd.extend_from_slice(if video { b"VideoHandler\0" } else { b"SoundHandler\0" });
    let hdlr = full(b"hdlr", 0, 0, &hd);
    let xmhd = if video { full(b"vmhd", 0, 1, &[0u8; 8]) } else { full(b"smhd", 0, 0, &[0u8; 4]) };
    let dinf = bx(b"dinf", &full(b"dref", 0, 0, &cat(&[1u32.to_be_bytes().to_vec(), full(b"url ", 0, 1, &[])])));
    let mut sd = 1u32.to_be_bytes().to_vec();
    sd.extend(sample_entry(t)?);
    let stbl = bx(
        b"stbl",
        &cat(&[
            full(b"stsd", 0, 0, &sd),
            full(b"stts", 0, 0, &[0u8; 4]),
            full(b"stsc", 0, 0, &[0u8; 4]),
            full(b"stsz", 0, 0, &[0u8; 8]),
            full(b"stco", 0, 0, &[0u8; 4]),
        ]),
    );
    let minf = bx(b"minf", &cat(&[xmhd, dinf, stbl]));
    let mdia = bx(b"mdia", &cat(&[mdhd, hdlr, minf]));
    Ok(bx(b"trak", &cat(&[tkhd, mdia])))
}

fn to_ts(ns: i64, timescale: u32) -> i64 {
    (ns as i128 * timescale as i128 / 1_000_000_000) as i64
}

impl Fmp4Writer {
    pub fn create(path: &Path, tracks: &[TrackInfo], opts: &MkvOptions) -> Result<Self, MkvError> {
        if tracks.is_empty() {
            return Err(MkvError::Unsupported("no tracks".into()));
        }
        let mut traks = Vec::new();
        let mut trex = Vec::new();
        let mut list = Vec::new();
        for (i, t) in tracks.iter().enumerate() {
            let id = i as u32 + 1;
            let timescale = match t.kind {
                TrackKind::Video => 90_000,
                TrackKind::Audio => t.sample_rate.filter(|&r| r > 0).unwrap_or(48_000),
            };
            traks.push(trak(id, t, timescale)?);
            let mut tx = id.to_be_bytes().to_vec();
            tx.extend_from_slice(&1u32.to_be_bytes());
            tx.extend_from_slice(&[0u8; 12]);
            trex.push(full(b"trex", 0, 0, &tx));
            list.push(Track { info: t.clone(), timescale, samples: Vec::new(), last_delta: 0 });
        }
        let mut mv = vec![0u8; 8];
        mv.extend_from_slice(&1000u32.to_be_bytes());
        mv.extend_from_slice(&0u32.to_be_bytes());
        mv.extend_from_slice(&0x0001_0000u32.to_be_bytes());
        mv.extend_from_slice(&0x0100u16.to_be_bytes());
        mv.extend_from_slice(&[0u8; 10]);
        for m in MATRIX {
            mv.extend_from_slice(&m.to_be_bytes());
        }
        mv.extend_from_slice(&[0u8; 24]);
        mv.extend_from_slice(&(tracks.len() as u32 + 1).to_be_bytes());
        let mvhd = full(b"mvhd", 0, 0, &mv);
        let mut udta = Vec::new();
        if !opts.writing_app.is_empty() || !opts.tags.is_empty() {
            // iTunes-style tool tag only; other tags go into Matroska files
            let mut ilst = Vec::new();
            if !opts.writing_app.is_empty() {
                let mut data = vec![0, 0, 0, 1, 0, 0, 0, 0];
                data.extend_from_slice(opts.writing_app.as_bytes());
                ilst.extend(bx(b"\xa9too", &bx(b"data", &data)));
            }
            let mut hd = vec![0u8; 4];
            hd.extend_from_slice(b"mdir");
            hd.extend_from_slice(b"appl");
            hd.extend_from_slice(&[0u8; 9]);
            let meta = full(b"meta", 0, 0, &cat(&[full(b"hdlr", 0, 0, &hd), bx(b"ilst", &ilst)]));
            udta = bx(b"udta", &meta);
        }
        let ftyp = bx(b"ftyp", b"iso5\0\0\x02\0iso5iso6mp41");
        // durations are patched in by finish(): mvhd (ms) and mehd (fragment duration)
        // moov header, mvhd header, version/flags, two times, timescale
        let duration_pos = (ftyp.len() + 8 + 8 + 4 + 8 + 4) as u64;
        let traks = traks.concat();
        let mehd_pos = (ftyp.len() + 8 + mvhd.len() + traks.len() + 8 + 12) as u64;
        let mvex = bx(b"mvex", &cat(&[full(b"mehd", 1, 0, &[0u8; 8]), trex.concat()]));
        let moov = bx(b"moov", &cat(&[mvhd, traks, mvex, udta]));
        let mut file = File::create(path)?;
        let head = cat(&[ftyp, moov]);
        file.write_all(&head)?;
        Ok(Fmp4Writer { file, tracks: list, seq: 0, frag_start: None, bytes: head.len() as u64, end_ns: 0, last_sync: Instant::now(), duration_pos, mehd_pos })
    }

    fn flush_fragment(&mut self, next: Option<(usize, i64)>) -> std::io::Result<()> {
        if self.tracks.iter().all(|t| t.samples.is_empty()) {
            return Ok(());
        }
        self.seq += 1;
        let mut trafs: Vec<(Vec<u8>, usize)> = Vec::new(); // (traf without trun data offset patched, offset of data_offset field)
        let mut payload: Vec<u8> = Vec::new();
        let mut payload_starts = Vec::new();
        for (i, t) in self.tracks.iter_mut().enumerate() {
            if t.samples.is_empty() {
                continue;
            }
            let ts = t.timescale;
            let dts: Vec<i64> = t.samples.iter().map(|s| to_ts(s.dts, ts)).collect();
            let next_dts = match next {
                Some((ti, ns)) if ti == i => Some(to_ts(ns, ts)),
                _ => None,
            };
            let mut entries = Vec::new();
            payload_starts.push(payload.len());
            for (k, s) in t.samples.iter().enumerate() {
                let d = match dts.get(k + 1).copied().or(next_dts) {
                    Some(n) if n > dts[k] => n - dts[k],
                    _ => s.duration.map(|d| to_ts(d, ts)).filter(|&d| d > 0).unwrap_or(t.last_delta.max(1)),
                };
                t.last_delta = d;
                let cto = to_ts(s.pts, ts) - dts[k];
                entries.extend_from_slice(&(d as u32).to_be_bytes());
                entries.extend_from_slice(&(s.data.len() as u32).to_be_bytes());
                let flags: u32 = if s.key { 0x0200_0000 } else { 0x0101_0000 };
                entries.extend_from_slice(&flags.to_be_bytes());
                entries.extend_from_slice(&(cto.clamp(i32::MIN as i64, i32::MAX as i64) as i32).to_be_bytes());
                payload.extend_from_slice(&s.data);
            }
            let tfhd = full(b"tfhd", 0, 0x02_0000, &(i as u32 + 1).to_be_bytes());
            let tfdt = full(b"tfdt", 1, 0, &(dts[0].max(0) as u64).to_be_bytes());
            let mut tr = (t.samples.len() as u32).to_be_bytes().to_vec();
            let data_offset_at = tr.len();
            tr.extend_from_slice(&0i32.to_be_bytes());
            tr.extend_from_slice(&entries);
            let trun = full(b"trun", 1, 0x0001 | 0x0100 | 0x0200 | 0x0400 | 0x0800, &tr);
            // offset of the data_offset field inside the traf
            let field = 8 + tfhd.len() + tfdt.len() + 12 + data_offset_at;
            trafs.push((bx(b"traf", &cat(&[tfhd, tfdt, trun])), field));
            t.samples.clear();
        }
        let mfhd = full(b"mfhd", 0, 0, &self.seq.to_be_bytes());
        let moof_len = 8 + mfhd.len() + trafs.iter().map(|(t, _)| t.len()).sum::<usize>();
        let mut moof_body = mfhd.clone();
        for (k, (traf, field)) in trafs.iter_mut().enumerate() {
            let off = (moof_len + 8 + payload_starts[k]) as i32;
            traf[*field..*field + 4].copy_from_slice(&off.to_be_bytes());
            moof_body.extend_from_slice(traf);
        }
        let moof = bx(b"moof", &moof_body);
        let mut out = moof;
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(b"mdat");
        out.extend_from_slice(&payload);
        self.file.write_all(&out)?;
        self.bytes += out.len() as u64;
        if self.last_sync.elapsed() >= Duration::from_secs(10) {
            let _ = self.file.sync_data();
            self.last_sync = Instant::now();
        }
        Ok(())
    }
}

impl Sink for Fmp4Writer {
    fn write(&mut self, track: u64, dts_ns: i64, pts_ns: i64, duration_ns: Option<i64>, keyframe: bool, data: &[u8]) -> std::io::Result<()> {
        let Some(index) = (track as usize).checked_sub(1).filter(|&i| i < self.tracks.len()) else { return Ok(()) };
        let kind = self.tracks[index].info.codec;
        let video = self.tracks[index].info.kind == TrackKind::Video;
        let has_video = self.tracks.iter().any(|t| t.info.kind == TrackKind::Video);
        let since = self.frag_start.map_or(0, |s| dts_ns - s);
        // video fragments start at keyframes; without keyframes for long, cut anyway
        let at_key = video && keyframe;
        let cut = (at_key && since >= MIN_FRAGMENT) || (since >= MAX_FRAGMENT && (!has_video || since >= 4 * MAX_FRAGMENT));
        if cut || since < 0 {
            self.flush_fragment(Some((index, dts_ns)))?;
            self.frag_start = None;
        }
        if self.frag_start.is_none() {
            self.frag_start = Some(dts_ns);
        }
        let data = match kind {
            Codec::H264 | Codec::Hevc => codec::annexb_to_length_prefixed(kind, data),
            _ => data.to_vec(),
        };
        if data.is_empty() {
            return Ok(());
        }
        self.tracks[index].samples.push(Sample { dts: dts_ns, pts: pts_ns, duration: duration_ns, key: keyframe || !video, data });
        self.end_ns = self.end_ns.max(pts_ns + duration_ns.unwrap_or(0));
        Ok(())
    }

    fn bytes_written(&self) -> u64 {
        self.bytes + self.tracks.iter().flat_map(|t| t.samples.iter()).map(|s| s.data.len() as u64).sum::<u64>()
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<Finished, MkvError> {
        use std::io::{Seek, SeekFrom};
        self.flush_fragment(None)?;
        let ms = (self.end_ns.max(0) / 1_000_000) as u64;
        self.file.seek(SeekFrom::Start(self.duration_pos))?;
        self.file.write_all(&(ms.min(u32::MAX as u64) as u32).to_be_bytes())?;
        self.file.seek(SeekFrom::Start(self.mehd_pos))?;
        self.file.write_all(&ms.to_be_bytes())?;
        let _ = self.file.sync_data();
        Ok(Finished { bytes: self.bytes, duration_ms: self.end_ns / 1_000_000, clusters: self.seq as u64, cues: 0 })
    }
}
