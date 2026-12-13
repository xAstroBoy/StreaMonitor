//! File-to-file stream copy: remux one file into another container, repair
//! its timestamps, or join several files (recording pieces) into one.
//!
//! The first video and the first audio track of the first input are
//! written. Every later input continues the timeline right after the
//! previous one; gaps up to 10 s inside a file are kept, larger jumps and
//! backward steps start a new continuous section (no packet is dropped as
//! a duplicate unless it repeats a decode time).

use crate::mkv::{Finished, MkvOptions};
use crate::packet::{Packet, TrackInfo, TrackKind};
use crate::reader::{self, MediaReader};
use crate::remux::{compatible, RemuxError};
use crate::sink::{self, OutputFormat};
use crate::stats::{Warn, Warnings};
use crate::timeline::{Interleaver, NormConfig, Normaliser};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct FileOptions {
    /// Output container; `None`: by the output's extension (Matroska when
    /// unknown).
    pub format: Option<OutputFormat>,
    pub mkv: MkvOptions,
}

#[derive(Debug, Clone)]
pub struct FileReport {
    pub finished: Finished,
    pub tracks: Vec<TrackInfo>,
    pub packets: u64,
    /// Continuous sections of the output (1 = one unbroken timeline).
    pub epochs: usize,
    pub warnings: Warnings,
}

/// Decode times for inputs that store presentation times only (Matroska):
/// the k-th packet in decode order gets the k-th smallest presentation
/// time, shifted by the reordering delay.
struct DtsGen {
    window: VecDeque<Packet>,
    heap: BinaryHeap<Reverse<i64>>,
    delay: Option<i64>,
    last: Option<i64>,
}

const REORDER: usize = 16;

impl DtsGen {
    fn new() -> Self {
        DtsGen { window: VecDeque::new(), heap: BinaryHeap::new(), delay: None, last: None }
    }

    fn push(&mut self, p: Packet) -> Option<Packet> {
        self.heap.push(Reverse(p.pts));
        self.window.push_back(p);
        (self.window.len() > REORDER).then(|| self.emit()).flatten()
    }

    fn emit(&mut self) -> Option<Packet> {
        if self.delay.is_none() {
            let mut sorted: Vec<i64> = self.window.iter().map(|p| p.pts).collect();
            sorted.sort_unstable();
            let d = self.window.iter().zip(&sorted).map(|(p, s)| s - p.pts).max().unwrap_or(0);
            self.delay = Some(d.max(0));
        }
        let mut p = self.window.pop_front()?;
        let Reverse(smallest) = self.heap.pop()?;
        let mut dts = smallest - self.delay.unwrap_or(0);
        if let Some(l) = self.last {
            dts = dts.max(l + 1);
        }
        self.last = Some(dts);
        p.dts = dts;
        Some(p)
    }

    fn drain(&mut self) -> Vec<Packet> {
        let mut v = Vec::new();
        while let Some(p) = self.emit() {
            v.push(p);
        }
        v
    }
}

struct Input {
    reader: Box<dyn MediaReader>,
    /// Source track id per output slot (video, audio).
    map: [Option<u32>; 2],
    gen: Option<DtsGen>,
    matroska: bool,
}

fn slot_of(k: TrackKind) -> usize {
    match k {
        TrackKind::Video => 0,
        TrackKind::Audio => 1,
    }
}

fn ns(t: i64, timescale: u32) -> i64 {
    (t as i128 * 1_000_000_000 / timescale.max(1) as i128) as i64
}

fn is_matroska(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 4];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head == [0x1A, 0x45, 0xDF, 0xA3]
}

/// Next packet of `track` from `r` (other tracks skipped).
fn next_of(r: &mut dyn MediaReader, track: u32) -> Result<Option<Packet>, RemuxError> {
    while let Some(p) = r.next_packet()? {
        if p.track == track {
            return Ok(Some(p));
        }
    }
    Ok(None)
}

/// Mux the first video track of `video` and the first audio track of
/// `audio` (separate downloads of one stream) into `output`. Their
/// timestamps are kept relative to each other when they are within 30 s;
/// farther apart they are unrelated clocks and both start at 0.
pub fn mux_av(video: &Path, audio: &Path, output: &Path, opts: &FileOptions) -> Result<FileReport, RemuxError> {
    let mut vr = reader::open(video)?;
    let mut ar = reader::open(audio)?;
    let vt = vr.tracks().iter().find(|t| t.kind == TrackKind::Video).cloned().ok_or_else(|| RemuxError::Unsupported(format!("{}: no video track", video.display())))?;
    let at = ar.tracks().iter().find(|t| t.kind == TrackKind::Audio).cloned().ok_or_else(|| RemuxError::Unsupported(format!("{}: no audio track", audio.display())))?;
    let format = opts.format.or_else(|| OutputFormat::from_path(output)).unwrap_or_default();
    let tracks = vec![vt.clone(), at.clone()];
    let mut sink = sink::create(format, output, &tracks, &opts.mkv)?;
    let mut gen = is_matroska(video).then(DtsGen::new);
    let mut warnings = Warnings::default();

    let mut v_next = next_of(vr.as_mut(), vt.id)?;
    while v_next.as_ref().is_some_and(|p| !p.keyframe) {
        warnings.bump(Warn::PreKeyframe);
        v_next = next_of(vr.as_mut(), vt.id)?;
    }
    let mut a_next = next_of(ar.as_mut(), at.id)?;
    let v0 = v_next.as_ref().map(|p| ns(p.dts, vt.timescale)).unwrap_or(0);
    let a0 = a_next.as_ref().map(|p| ns(p.dts, at.timescale)).unwrap_or(0);
    let audio_shift = if (a0 - v0).abs() > 30_000_000_000 { v0 - a0 } else { 0 };
    let mut norm = Normaliser::new(NormConfig::for_files(), 0, v0.min(a0 + audio_shift));
    let (vi, ai) = (norm.add_track(true), norm.add_track(false));
    let mut il: Interleaver<(u64, Packet, i64)> = Interleaver::new(2, 12_000_000_000);
    let mut packets = 0u64;
    let mut end = 0i64;
    let mut pending_video: VecDeque<Packet> = VecDeque::new();
    loop {
        // video through the decode-time generator when needed
        if pending_video.is_empty() {
            match v_next.take() {
                Some(p) => {
                    match gen.as_mut() {
                        Some(g) => pending_video.extend(g.push(p)),
                        None => pending_video.push_back(p),
                    }
                    v_next = next_of(vr.as_mut(), vt.id)?;
                    if v_next.is_none() {
                        if let Some(g) = gen.as_mut() {
                            pending_video.extend(g.drain());
                        }
                    }
                    if pending_video.is_empty() {
                        continue;
                    }
                }
                None => {}
            }
        }
        let vd = pending_video.front().map(|p| ns(p.dts, vt.timescale));
        let ad = a_next.as_ref().map(|p| ns(p.dts, at.timescale) + audio_shift);
        let take_video = match (vd, ad) {
            (None, None) => break,
            (Some(v), Some(a)) => v <= a,
            (Some(_), None) => true,
            (None, Some(_)) => false,
        };
        let (slot, idx, number, p, tsc, shift) = if take_video {
            (0, vi, 1u64, pending_video.pop_front().expect("peeked"), vt.timescale, 0)
        } else {
            let p = a_next.take().expect("peeked");
            a_next = next_of(ar.as_mut(), at.id)?;
            (1, ai, 2u64, p, at.timescale, audio_shift)
        };
        let (dts, pts) = (ns(p.dts, tsc) + shift, ns(p.pts, tsc) + shift);
        let dur = p.duration.map(|d| ns(d, tsc));
        let Some(m) = norm.map(idx, dts, pts, dur, false, &mut warnings) else { continue };
        let mut p = p;
        p.duration = dur;
        il.push(slot, m.dts, (number, p, m.pts));
        while let Some(q) = il.pop(false) {
            let (number, p, pts) = q.item;
            sink.write(number, q.dts, pts, p.duration, p.keyframe, &p.data)?;
            packets += 1;
            end = end.max(pts + p.duration.unwrap_or(0));
        }
    }
    while let Some(q) = il.pop(true) {
        let (number, p, pts) = q.item;
        sink.write(number, q.dts, pts, p.duration, p.keyframe, &p.data)?;
        packets += 1;
        end = end.max(pts + p.duration.unwrap_or(0));
    }
    warnings.merge(&vr.warnings());
    warnings.merge(&ar.warnings());
    let mut finished = sink.finish()?;
    finished.duration_ms = finished.duration_ms.max(end / 1_000_000);
    Ok(FileReport { finished, tracks, packets, epochs: norm.epochs(), warnings })
}

/// Remux (one input) or join (several inputs) into `output`.
/// [`RemuxError::SplitRequired`] when a later input does not fit the
/// first one's tracks; nothing is written then.
pub fn remux_files(inputs: &[PathBuf], output: &Path, opts: &FileOptions) -> Result<FileReport, RemuxError> {
    if inputs.is_empty() {
        return Err(RemuxError::Unsupported("no input".into()));
    }
    let mut readers = Vec::new();
    let mut chosen: Vec<TrackInfo> = Vec::new();
    for (i, path) in inputs.iter().enumerate() {
        let reader = reader::open(path)?;
        let mut map = [None, None];
        let tracks = reader.tracks().to_vec();
        if i == 0 {
            for kind in [TrackKind::Video, TrackKind::Audio] {
                if let Some(t) = tracks.iter().find(|t| t.kind == kind && crate::mkv::codec_id(t).is_some()) {
                    map[slot_of(kind)] = Some(t.id);
                    chosen.push(t.clone());
                }
            }
            if chosen.is_empty() {
                return Err(RemuxError::Unsupported(format!("{}: no track that can be copied", path.display())));
            }
        } else {
            for c in &chosen {
                let t = tracks.iter().find(|t| t.kind == c.kind).ok_or_else(|| RemuxError::SplitRequired(format!("{} has no {:?} track", path.display(), c.kind)))?;
                compatible(c, t, true).map_err(|e| RemuxError::SplitRequired(format!("{}: {e}", path.display())))?;
                map[slot_of(c.kind)] = Some(t.id);
            }
        }
        let matroska = is_matroska(path);
        readers.push(Input { reader, map, gen: None, matroska });
    }
    let format = opts.format.or_else(|| OutputFormat::from_path(output)).unwrap_or_default();
    let mut sink = sink::create(format, output, &chosen, &opts.mkv)?;
    let numbers: Vec<(TrackKind, u64)> = chosen.iter().enumerate().map(|(i, t)| (t.kind, i as u64 + 1)).collect();

    let mut warnings = Warnings::default();
    let mut norm: Option<Normaliser> = None;
    let mut norm_idx = [None, None];
    let mut il: Interleaver<(u64, Packet, i64)> = Interleaver::new(2, 12_000_000_000);
    let mut packets = 0u64;
    let mut written_end = 0i64;

    for (n, input) in readers.iter_mut().enumerate() {
        let timescales: Vec<(u32, u32)> = input.reader.tracks().iter().map(|t| (t.id, t.timescale)).collect();
        let ts_of = |id: u32| timescales.iter().find(|(i, _)| *i == id).map(|(_, t)| *t).unwrap_or(1_000_000_000);
        let mut started = [false, false];
        let mut seen_key = false;
        if input.matroska && input.map[0].is_some() {
            input.gen = Some(DtsGen::new());
        }
        loop {
            let next = input.reader.next_packet()?;
            let eof = next.is_none();
            let mut batch = Vec::new();
            match next {
                Some(p) => {
                    let Some(slot) = input.map.iter().position(|m| *m == Some(p.track)) else { continue };
                    if slot == 0 {
                        if !seen_key && !p.keyframe {
                            warnings.bump(Warn::PreKeyframe);
                            continue;
                        }
                        seen_key = true;
                        match input.gen.as_mut() {
                            Some(g) => batch.extend(g.push(p).map(|p| (0, p))),
                            None => batch.push((0, p)),
                        }
                    } else {
                        batch.push((slot, p));
                    }
                }
                None => {
                    if let Some(g) = input.gen.as_mut() {
                        batch.extend(g.drain().into_iter().map(|p| (0, p)));
                    }
                }
            }
            for (slot, p) in batch {
                let tsc = ts_of(p.track);
                let (dts, pts) = (ns(p.dts, tsc), ns(p.pts, tsc));
                let dur = p.duration.map(|d| ns(d, tsc));
                let nm = norm.get_or_insert_with(|| Normaliser::new(NormConfig::for_files(), 0, dts));
                let idx = match norm_idx[slot] {
                    Some(i) => i,
                    None => {
                        let i = nm.add_track(slot == 0);
                        norm_idx[slot] = Some(i);
                        i
                    }
                };
                let disc = n > 0 && !started[slot];
                started[slot] = true;
                let Some(m) = nm.map(idx, dts, pts, dur, disc, &mut warnings) else { continue };
                let number = numbers.iter().find(|(k, _)| slot_of(*k) == slot).map(|(_, n)| *n).unwrap_or(1);
                let mut p = p;
                p.duration = dur;
                il.push(slot, m.dts, (number, p, m.pts));
                while let Some(q) = il.pop(false) {
                    let (number, p, pts) = q.item;
                    sink.write(number, q.dts, pts, p.duration, p.keyframe, &p.data)?;
                    packets += 1;
                    written_end = written_end.max(pts + p.duration.unwrap_or(0));
                }
            }
            if eof {
                break;
            }
        }
        warnings.merge(&input.reader.warnings());
    }
    while let Some(q) = il.pop(true) {
        let (number, p, pts) = q.item;
        sink.write(number, q.dts, pts, p.duration, p.keyframe, &p.data)?;
        packets += 1;
        written_end = written_end.max(pts + p.duration.unwrap_or(0));
    }
    let mut finished = sink.finish()?;
    finished.duration_ms = finished.duration_ms.max(written_end / 1_000_000);
    Ok(FileReport { finished, tracks: chosen, packets, epochs: norm.map(|n| n.epochs()).unwrap_or(0), warnings })
}
