//! Native stream copy: remux one or several files into Matroska without
//! touching the coded data. Replaces every `ffmpeg -c copy` command of the
//! original (the three repair passes, plain stream copy, re-wrap, finalize
//! and the concat-demuxer join).
//!
//! Timestamp handling per pass:
//! * [`TsMode::Gaps2s`] (pass A): `sm_media::timeline::Normaliser` with its
//!   default limits (jumps over 2 s are closed, backward steps re-anchored).
//! * [`TsMode::Files`] (pass B, stream copy, joins): limits for whole files
//!   (pauses up to 10 s kept).
//! * [`TsMode::Raw`] (pass C, `-copyts -start_at_zero`): timestamps kept as
//!   they are, only shifted so the file starts at 0.

use crate::media::{next_packet, open_reader, PResult, PipeError};
use sm_media::timeline::{Interleaver, NormConfig, Normaliser};
use sm_media::{Packet, TrackInfo, TrackKind, Warnings};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TsMode {
    Gaps2s,
    Files,
    Raw,
}

/// Which tracks a copy keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackSel {
    /// `-map 0:v:0? -map 0:a?`: first video, every audio track.
    FirstVideoAllAudio,
    /// `-map 0`: every track that Matroska can carry.
    All,
}

#[derive(Debug, Clone, Default)]
pub struct CopyReport {
    /// Packet count and output duration: checked by the tests.
    #[cfg_attr(not(test), allow(dead_code))]
    pub packets: u64,
    #[cfg_attr(not(test), allow(dead_code))]
    pub duration_s: f64,
    pub epochs: usize,
    pub warnings: String,
}

/// Decode times for inputs that store presentation times only (Matroska):
/// the k-th packet in decode order gets the k-th smallest presentation
/// time, shifted by the reordering delay.
/// TODO-replace: same as the private `DtsGen` of `sm_media::file`.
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
        if self.window.len() > REORDER {
            self.emit()
        } else {
            None
        }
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

fn ns(t: i64, timescale: u32) -> i64 {
    (t as i128 * 1_000_000_000 / timescale.max(1) as i128) as i64
}

fn is_matroska(path: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 4];
    std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)).is_ok() && head == [0x1A, 0x45, 0xDF, 0xA3]
}

/// Can a later part continue an output track? TODO-replace: mirrors the
/// crate-private `sm_media::remux::compatible`.
pub fn compatible(old: &TrackInfo, new: &TrackInfo) -> Result<(), String> {
    if old.codec != new.codec {
        return Err(format!("codec changed from {:?} to {:?}", old.codec, new.codec));
    }
    match old.kind {
        TrackKind::Video => {
            let dims = |t: &TrackInfo| (t.width.unwrap_or(0), t.height.unwrap_or(0));
            if old.codec_private != new.codec_private && dims(old) != dims(new) && dims(old) != (0, 0) && dims(new) != (0, 0) {
                return Err(format!("video size changed ({}x{} -> {}x{})", dims(old).0, dims(old).1, dims(new).0, dims(new).1));
            }
            Ok(())
        }
        TrackKind::Audio => {
            if old.sample_rate != new.sample_rate || old.channels != new.channels || (old.codec_private.is_some() && new.codec_private.is_some() && old.codec_private != new.codec_private) {
                return Err(format!(
                    "audio changed from {} Hz/{} ch to {} Hz/{} ch",
                    old.sample_rate.unwrap_or(0),
                    old.channels.unwrap_or(0),
                    new.sample_rate.unwrap_or(0),
                    new.channels.unwrap_or(0)
                ));
            }
            Ok(())
        }
    }
}

fn copyable(t: &TrackInfo) -> bool {
    sm_media::mkv::codec_id(t).is_some()
}

struct Input {
    reader: Box<dyn sm_media::MediaReader>,
    /// Output slot of each source track id.
    map: Vec<(u32, usize)>,
    matroska: bool,
    /// Annex B parameter sets to put in front of keyframes when this part's
    /// configuration differs from the output's.
    inband: Option<Vec<u8>>,
}

/// Stream-copy `inputs` (joined in order) into `output`.
#[allow(clippy::too_many_arguments)]
pub fn copy(
    inputs: &[PathBuf],
    output: &Path,
    mode: TsMode,
    sel: TrackSel,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(f64, i64, i64),
    folder: &Path,
    stage: &str,
) -> PResult<CopyReport> {
    let fail = |m: String| PipeError::pipeline(folder, stage, m);
    if inputs.is_empty() {
        return Err(fail("no input".into()));
    }
    let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| copy_inner(inputs, output, mode, sel, stop, progress)));
    match run {
        Ok(Ok(r)) => Ok(r),
        Ok(Err(CopyErr::Stop)) => {
            let _ = std::fs::remove_file(output);
            Err(PipeError::Stop)
        }
        Ok(Err(CopyErr::Fail(m))) => Err(fail(m)),
        Err(_) => Err(fail("internal error while copying (damaged input)".into())),
    }
}

enum CopyErr {
    Stop,
    Fail(String),
}

impl From<String> for CopyErr {
    fn from(s: String) -> Self {
        CopyErr::Fail(s)
    }
}

fn copy_inner(inputs: &[PathBuf], output: &Path, mode: TsMode, sel: TrackSel, stop: &AtomicBool, progress: &mut dyn FnMut(f64, i64, i64)) -> Result<CopyReport, CopyErr> {
    let mut chosen: Vec<TrackInfo> = Vec::new();
    let mut readers: Vec<Input> = Vec::new();
    for (i, path) in inputs.iter().enumerate() {
        let reader = open_reader(path).ok_or_else(|| format!("{}: cannot read", path.display()))?;
        let tracks = reader.tracks().to_vec();
        let mut map = Vec::new();
        let mut inband = None;
        if i == 0 {
            let mut first_video = true;
            for t in tracks.iter().filter(|t| copyable(t)) {
                let keep = match (sel, t.kind) {
                    (TrackSel::All, _) => true,
                    (TrackSel::FirstVideoAllAudio, TrackKind::Audio) => true,
                    (TrackSel::FirstVideoAllAudio, TrackKind::Video) => std::mem::replace(&mut first_video, false),
                };
                if keep {
                    map.push((t.id, chosen.len()));
                    chosen.push(t.clone());
                }
            }
            if chosen.is_empty() {
                return Err(format!("{}: no track that can be copied", path.display()).into());
            }
        } else {
            let mut used = vec![false; tracks.len()];
            for (slot, c) in chosen.iter().enumerate() {
                let found = tracks.iter().enumerate().find(|(k, t)| !used[*k] && t.kind == c.kind && copyable(t));
                let Some((k, t)) = found else {
                    return Err(format!("{} has no {:?} track to continue", path.display(), c.kind).into());
                };
                compatible(c, t).map_err(|e| format!("{}: {e}", path.display()))?;
                used[k] = true;
                map.push((t.id, slot));
                if t.kind == TrackKind::Video && t.codec_private != c.codec_private {
                    inband = t.codec_private.as_deref().map(|r| sm_media::codec::record_to_annexb(t.codec, r)).filter(|v| !v.is_empty());
                }
            }
        }
        readers.push(Input { reader, map, matroska: is_matroska(path), inband });
    }

    let mut sink = sm_media::sink::create(sm_media::OutputFormat::Matroska, output, &chosen, &crate::avout::mkv_options()).map_err(|e| format!("create {}: {e}", output.display()))?;
    let cfg = match mode {
        TsMode::Gaps2s => Some(NormConfig::default()),
        TsMode::Files => Some(NormConfig::for_files()),
        TsMode::Raw => None,
    };
    let mut warnings = Warnings::default();
    let mut norm: Option<Normaliser> = None;
    let mut norm_idx: Vec<Option<usize>> = vec![None; chosen.len()];
    let mut il: Interleaver<(u64, Packet, i64)> = Interleaver::new(chosen.len(), 12_000_000_000);
    let mut packets = 0u64;
    let mut end = 0i64;
    let mut raw_base: Option<i64> = None;
    let mut raw_offset = 0i64;
    let mut last_report = Instant::now();

    let write = |q: sm_media::timeline::Queued<(u64, Packet, i64)>, sink: &mut Box<dyn sm_media::Sink>, packets: &mut u64, end: &mut i64| -> Result<(), CopyErr> {
        let (number, p, pts) = q.item;
        sink.write(number, q.dts, pts, p.duration, p.keyframe, &p.data).map_err(|e| format!("write {}: {e}", output.display()))?;
        *packets += 1;
        *end = (*end).max(pts + p.duration.unwrap_or(0));
        Ok(())
    };

    for (n, input) in readers.iter_mut().enumerate() {
        let timescales: Vec<(u32, u32)> = input.reader.tracks().iter().map(|t| (t.id, t.timescale)).collect();
        let ts_of = |id: u32| timescales.iter().find(|(i, _)| *i == id).map(|(_, t)| *t).unwrap_or(1_000_000_000);
        let video_slot = chosen.iter().position(|t| t.kind == TrackKind::Video);
        let mut gen = (input.matroska && video_slot.is_some()).then(DtsGen::new);
        let mut started = vec![false; chosen.len()];
        let mut seen_key = false;
        let part_start_end = end;
        let mut part_first: Option<i64> = None;
        let mut count = 0u64;
        loop {
            if count % 256 == 0 && stop.load(Ordering::Relaxed) {
                return Err(CopyErr::Stop);
            }
            count += 1;
            let next = next_packet(input.reader.as_mut());
            let eof = next.is_none();
            let mut batch: Vec<(usize, Packet)> = Vec::new();
            match next {
                Some(mut p) => {
                    let Some(&(_, slot)) = input.map.iter().find(|(id, _)| *id == p.track) else { continue };
                    if Some(slot) == video_slot {
                        if !seen_key && !p.keyframe {
                            continue;
                        }
                        seen_key = true;
                        if p.keyframe {
                            if let Some(ps) = &input.inband {
                                let mut d = ps.clone();
                                d.extend_from_slice(&p.data);
                                p.data = d.into();
                            }
                        }
                        match gen.as_mut() {
                            Some(g) => batch.extend(g.push(p).map(|p| (slot, p))),
                            None => batch.push((slot, p)),
                        }
                    } else {
                        batch.push((slot, p));
                    }
                }
                None => {
                    if let Some(g) = gen.as_mut() {
                        batch.extend(g.drain().into_iter().map(|p| (video_slot.unwrap_or(0), p)));
                    }
                }
            }
            for (slot, p) in batch {
                let tsc = ts_of(p.track);
                let (dts, pts) = (ns(p.dts, tsc), ns(p.pts, tsc));
                let dur = p.duration.map(|d| ns(d, tsc));
                let (m_dts, m_pts) = match &cfg {
                    Some(c) => {
                        let nm = norm.get_or_insert_with(|| Normaliser::new(c.clone(), 0, dts));
                        let idx = *norm_idx[slot].get_or_insert_with(|| nm.add_track(chosen[slot].kind == TrackKind::Video));
                        let disc = (n > 0 && !started[slot]) || p.discontinuity;
                        started[slot] = true;
                        let Some(m) = nm.map(idx, dts, pts, dur, disc, &mut warnings) else { continue };
                        (m.dts, m.pts)
                    }
                    None => {
                        // -copyts -start_at_zero: shift only; later parts follow on.
                        let first = *part_first.get_or_insert(dts.min(pts));
                        if n == 0 {
                            raw_base.get_or_insert(first);
                        } else {
                            raw_offset = part_start_end - first;
                        }
                        let base = if n == 0 { raw_base.unwrap_or(0) } else { -raw_offset };
                        let (d, q) = (dts - base, pts - base);
                        if q < 0 {
                            continue;
                        }
                        (d.max(0), q)
                    }
                };
                let number = slot as u64 + 1;
                let mut p = p;
                p.duration = dur;
                il.push(slot, m_dts, (number, p, m_pts));
                while let Some(q) = il.pop(false) {
                    write(q, &mut sink, &mut packets, &mut end)?;
                }
            }
            if last_report.elapsed().as_millis() >= 250 {
                last_report = Instant::now();
                progress(end as f64 / 1e9, sink.bytes_written() as i64, 0);
            }
            if eof {
                break;
            }
        }
        warnings.merge(&input.reader.warnings());
    }
    while let Some(q) = il.pop(true) {
        write(q, &mut sink, &mut packets, &mut end)?;
    }
    if packets == 0 {
        drop(sink);
        let _ = std::fs::remove_file(output);
        return Err("no packets could be copied".to_string().into());
    }
    let finished = sink.finish().map_err(|e| format!("finish {}: {e}", output.display()))?;
    progress(end as f64 / 1e9, finished.bytes as i64, 0);
    Ok(CopyReport {
        packets,
        duration_s: (finished.duration_ms as f64 / 1000.0).max(end as f64 / 1e9),
        epochs: norm.map(|n| n.epochs()).unwrap_or(1),
        warnings: warnings.summary(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::probe_file;
    use crate::testmedia;

    fn run(inputs: &[PathBuf], out: &Path, mode: TsMode) -> PResult<CopyReport> {
        let stop = AtomicBool::new(false);
        copy(inputs, out, mode, TrackSel::FirstVideoAllAudio, &stop, &mut |_, _, _| {}, Path::new("."), "test")
    }

    #[test]
    fn copy_modes_keep_duration() {
        let d = testmedia::dir("remux");
        let src = d.join("a.mkv");
        testmedia::write_mkv(&src, 2.0, 30, true);
        for (i, m) in [TsMode::Gaps2s, TsMode::Files, TsMode::Raw].into_iter().enumerate() {
            let out = d.join(format!("o{i}.mkv"));
            let r = run(std::slice::from_ref(&src), &out, m).unwrap();
            assert!(r.packets > 60, "{m:?}");
            let p = probe_file(&out).unwrap();
            assert!((p.best_duration() - 2.0).abs() < 0.1, "{m:?} {}", p.best_duration());
            assert!(p.sig.has_v && p.sig.has_a);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn join_continues_timeline_and_rejects_mismatch() {
        let d = testmedia::dir("join");
        let (a, b, c) = (d.join("a.mkv"), d.join("b.mkv"), d.join("c.mkv"));
        testmedia::write_mkv(&a, 1.0, 30, true);
        testmedia::write_mkv(&b, 1.5, 30, true);
        testmedia::write_mkv(&c, 1.0, 30, false);
        let out = d.join("j.mkv");
        let r = run(&[a.clone(), b.clone()], &out, TsMode::Files).unwrap();
        assert!((r.duration_s - 2.5).abs() < 0.15, "{}", r.duration_s);
        assert!((probe_file(&out).unwrap().best_duration() - 2.5).abs() < 0.15);
        let raw = run(&[a.clone(), b], &d.join("r.mkv"), TsMode::Raw).unwrap();
        assert!((raw.duration_s - 2.5).abs() < 0.15, "{}", raw.duration_s);
        // a part without audio cannot continue a file with audio
        assert!(run(&[a, c], &d.join("x.mkv"), TsMode::Files).unwrap_err().is_pipeline());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn damaged_inputs_fail_cleanly() {
        let d = testmedia::dir("remux-bad");
        let src = d.join("a.mkv");
        testmedia::write_mkv(&src, 2.0, 30, true);
        let bytes = std::fs::read(&src).unwrap();
        // truncated: still copies what is there
        let t = d.join("t.mkv");
        std::fs::write(&t, &bytes[..bytes.len() / 2]).unwrap();
        let r = run(&[t], &d.join("t_out.mkv"), TsMode::Files).unwrap();
        assert!(r.packets > 0);
        // garbage in the middle, garbage files, missing files: errors, no panic
        let mut g = bytes.clone();
        let mid = g.len() / 3;
        g[mid..mid + 4000].iter_mut().for_each(|b| *b = 0xA5);
        let gp = d.join("g.mkv");
        std::fs::write(&gp, &g).unwrap();
        let _ = run(&[gp], &d.join("g_out.mkv"), TsMode::Gaps2s);
        std::fs::write(d.join("junk.ts"), vec![0x47u8; 188 * 50]).unwrap();
        assert!(run(&[d.join("junk.ts")], &d.join("j_out.mkv"), TsMode::Files).is_err());
        assert!(run(&[d.join("missing.mkv")], &d.join("m_out.mkv"), TsMode::Files).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stop_interrupts_copy() {
        let d = testmedia::dir("remux-stop");
        let src = d.join("a.mkv");
        testmedia::write_mkv(&src, 3.0, 30, true);
        let stop = AtomicBool::new(true);
        let out = d.join("o.mkv");
        let r = copy(&[src], &out, TsMode::Files, TrackSel::All, &stop, &mut |_, _, _| {}, &d, "t");
        assert_eq!(r.unwrap_err(), PipeError::Stop);
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}
