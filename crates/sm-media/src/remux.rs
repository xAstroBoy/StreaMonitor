//! Stream-copy remuxer: a byte stream of MPEG-TS or fragmented MP4 (as the
//! recorder's segment feeder delivers it) into one Matroska file.
//!
//! ```text
//! bytes -> demuxer -> track selection -> normaliser -> interleaver -> MkvWriter
//! ```
//!
//! * The first video and the first audio stream are recorded (like
//!   `-map 0:v:0 -map 0:a:0?`).
//! * Nothing is written until the tracks are configured; until then the raw
//!   input is kept, so a caller can hand it to another muxer when the input
//!   turns out to be unsupported ([`RemuxError::Unsupported`]).
//! * A codec change, or a change the file cannot carry (audio rate or
//!   channels, video size without in-band parameter sets), returns
//!   [`RemuxError::SplitRequired`]; [`Remuxer::split_to`] finishes the file
//!   and continues in a new one without losing data. A size change with
//!   in-band parameter sets (MPEG-TS) continues in the same file, like
//!   FFmpeg's stream copy, and is reported in [`RemuxStats::dims`].
//! * A panic inside the demuxer (a bug) is caught, counted and the demuxer
//!   restarted; the recording goes on.

use crate::codec;
use crate::demux::{self, Container, DemuxEvent, Demuxer, StreamDecl};
use crate::mkv::{AppendInfo, Finished, MkvError, MkvOptions, MkvWriter};
use crate::packet::{Codec, Packet, TrackInfo, TrackKind};
use crate::sink::{self, OutputFormat, Sink};
use crate::stats::{Warn, Warnings};
use crate::timeline::{Interleaver, NormConfig, Normaliser, SEC};
use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct RemuxOptions {
    /// Output container (resume-append is Matroska only).
    pub format: OutputFormat,
    /// Writer settings (tags and writing app are used by every format).
    pub mkv: MkvOptions,
    pub timeline: NormConfig,
    /// Wait at most this much media time for all declared streams to be
    /// configured before writing the header with what is known.
    pub max_preroll: i64,
    /// Raw bytes kept for a fallback before giving up on the input.
    pub max_preroll_bytes: usize,
    /// Interleaving window.
    pub max_interleave: i64,
}

impl Default for RemuxOptions {
    fn default() -> Self {
        RemuxOptions { format: OutputFormat::Matroska, mkv: MkvOptions::default(), timeline: NormConfig::default(), max_preroll: 8 * SEC, max_preroll_bytes: 96 << 20, max_interleave: 12 * SEC }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemuxError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    /// Nothing was written. The raw input so far is in
    /// [`Remuxer::take_preroll`].
    #[error("unsupported input: {0}")]
    Unsupported(String),
    /// The stream changed in a way this file cannot carry. Call
    /// [`Remuxer::split_to`] to continue in another file.
    #[error("split required: {0}")]
    SplitRequired(String),
    #[error("cannot continue the file: {0}")]
    Append(String),
}

impl From<MkvError> for RemuxError {
    fn from(e: MkvError) -> Self {
        match e {
            MkvError::Io(e) => RemuxError::Io(e),
            MkvError::Unsupported(s) => RemuxError::Unsupported(s),
            MkvError::NotResumable(s) => RemuxError::Append(s),
        }
    }
}

/// Live numbers for progress reports.
#[derive(Debug, Clone, Default)]
pub struct RemuxStats {
    pub container: Option<Container>,
    /// Current video size (follows in-band changes).
    pub dims: Option<(u32, u32)>,
    pub video_codec: Option<Codec>,
    pub audio_codec: Option<Codec>,
    pub has_audio: bool,
    /// End of the written media (ns), including what was in the file
    /// before an append.
    pub out_time_ns: i64,
    pub bytes: u64,
    pub packets_in: u64,
    pub packets_written: u64,
    pub timeline_epochs: usize,
    /// Largest timestamp correction applied to keep a track monotonic.
    pub max_adjust_ns: i64,
    pub warnings: Warnings,
    pub header_written: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    Video = 0,
    Audio = 1,
}

struct Selected {
    src: u32,
    info: TrackInfo,
    /// Matroska track number.
    number: u64,
    norm_index: usize,
    inband: bool,
}

struct Out {
    number: u64,
    dts: i64,
    pts: i64,
    duration: Option<i64>,
    keyframe: bool,
    data: bytes::Bytes,
    codec: Codec,
}

pub struct Remuxer {
    path: PathBuf,
    opts: RemuxOptions,
    sniff: Vec<u8>,
    demux: Option<Box<dyn Demuxer>>,
    raw: Option<Vec<u8>>,
    events: VecDeque<DemuxEvent>,
    declared: Vec<StreamDecl>,
    configs: Vec<TrackInfo>,
    preroll: Vec<Packet>,
    writer: Option<Box<dyn Sink>>,
    append: Option<(Box<dyn Sink>, AppendInfo)>,
    slots: [Option<Selected>; 2],
    norm: Option<Normaliser>,
    il: Interleaver<Out>,
    seen_key: bool,
    split_pending: Option<String>,
    stats: RemuxStats,
    warnings: Warnings,
    base_ns: i64,
}

fn to_ns(t: i64, timescale: u32) -> i64 {
    if timescale == 0 {
        return 0;
    }
    (t as i128 * 1_000_000_000 / timescale as i128).clamp(i64::MIN as i128 / 4, i64::MAX as i128 / 4) as i64
}

fn slot_of(kind: TrackKind) -> Slot {
    match kind {
        TrackKind::Video => Slot::Video,
        TrackKind::Audio => Slot::Audio,
    }
}

/// Can a file whose track was written with `old` carry packets described
/// by `new`? `Err` says why not.
pub(crate) fn compatible(old: &TrackInfo, new: &TrackInfo, inband: bool) -> Result<(), String> {
    if old.codec != new.codec {
        return Err(format!("codec changed from {:?} to {:?}", old.codec, new.codec));
    }
    match old.kind {
        TrackKind::Video => {
            if old.codec_private != new.codec_private && !inband {
                return Err(format!(
                    "video parameters changed ({}x{} -> {}x{}) without in-band parameter sets",
                    old.width.unwrap_or(0),
                    old.height.unwrap_or(0),
                    new.width.unwrap_or(0),
                    new.height.unwrap_or(0)
                ));
            }
            Ok(())
        }
        TrackKind::Audio => {
            if old.sample_rate != new.sample_rate || old.channels != new.channels {
                return Err(format!(
                    "audio changed from {} Hz/{} ch to {} Hz/{} ch",
                    old.sample_rate.unwrap_or(0),
                    old.channels.unwrap_or(0),
                    new.sample_rate.unwrap_or(0),
                    new.channels.unwrap_or(0)
                ));
            }
            if old.codec == Codec::Aac && old.codec_private != new.codec_private {
                let a = old.codec_private.as_deref().and_then(crate::aac::parse_asc).map(|a| a.object_type);
                let b = new.codec_private.as_deref().and_then(crate::aac::parse_asc).map(|a| a.object_type);
                if a != b {
                    return Err("AAC profile changed".into());
                }
            }
            Ok(())
        }
    }
}

impl Remuxer {
    /// A remuxer that creates `path` once the tracks are known.
    pub fn create(path: &Path, opts: RemuxOptions) -> Self {
        Remuxer {
            path: path.to_path_buf(),
            il: Interleaver::new(2, opts.max_interleave),
            opts,
            sniff: Vec::new(),
            demux: None,
            raw: Some(Vec::new()),
            events: VecDeque::new(),
            declared: Vec::new(),
            configs: Vec::new(),
            preroll: Vec::new(),
            writer: None,
            append: None,
            slots: [None, None],
            norm: None,
            seen_key: false,
            split_pending: None,
            stats: RemuxStats::default(),
            warnings: Warnings::default(),
            base_ns: 0,
        }
    }

    /// Continue an existing Matroska file (resume-append): new media
    /// follows the last complete cluster. The stream must fit the file's
    /// tracks, else the first `push` returns [`RemuxError::Append`].
    pub fn append(path: &Path, opts: RemuxOptions) -> Result<Self, RemuxError> {
        let (w, info) = MkvWriter::append(path, opts.mkv.clone())?;
        let mut r = Self::create(path, opts);
        r.base_ns = info.end_ns;
        r.stats.out_time_ns = info.end_ns;
        r.stats.bytes = w.bytes_written();
        r.append = Some((Box::new(w), info));
        Ok(r)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn stats(&self) -> RemuxStats {
        let mut s = self.stats.clone();
        s.warnings = self.warnings;
        if let Some(d) = &self.demux {
            s.warnings.merge(d.warnings());
        }
        if let Some(w) = &self.writer {
            s.bytes = w.bytes_written();
        }
        if let Some(n) = &self.norm {
            s.timeline_epochs = n.epochs();
            s.max_adjust_ns = n.max_adjust;
        }
        s
    }

    /// Raw input received so far, while nothing has been written (for a
    /// fallback muxer). `None` once the header is written.
    pub fn take_preroll(&mut self) -> Option<Vec<u8>> {
        self.raw.take()
    }

    /// Feed bytes. Errors other than `SplitRequired` are final.
    pub fn push(&mut self, data: &[u8]) -> Result<(), RemuxError> {
        if let Some(raw) = self.raw.as_mut() {
            if raw.len() + data.len() > self.opts.max_preroll_bytes {
                return Err(RemuxError::Unsupported("no recordable stream found in the first bytes of input".into()));
            }
            raw.extend_from_slice(data);
        }
        if self.demux.is_none() {
            self.sniff.extend_from_slice(data);
            match demux::detect(&self.sniff) {
                Some(c @ (Container::MpegTs | Container::Mp4)) => {
                    self.stats.container = Some(c);
                    self.demux = demux::for_container(c);
                    let buffered = std::mem::take(&mut self.sniff);
                    self.demux_bytes(&buffered);
                }
                Some(Container::Matroska) => return Err(RemuxError::Unsupported("Matroska input".into())),
                None if self.sniff.len() > 64 << 10 => return Err(RemuxError::Unsupported("unknown container".into())),
                None => return Ok(()),
            }
        } else {
            self.demux_bytes(data);
        }
        self.process()
    }

    fn demux_bytes(&mut self, data: &[u8]) {
        let Some(d) = self.demux.as_mut() else { return };
        let mut out = Vec::new();
        let r = catch_unwind(AssertUnwindSafe(|| d.push(data, &mut out)));
        if r.is_err() {
            self.warnings.bump(Warn::Panic);
            // restart the demuxer; what it had buffered is lost
            if let Some(old) = self.demux.take() {
                self.warnings.merge(old.warnings());
            }
            self.demux = self.stats.container.and_then(demux::for_container);
        }
        self.events.extend(out);
    }

    fn process(&mut self) -> Result<(), RemuxError> {
        if let Some(why) = &self.split_pending {
            return Err(RemuxError::SplitRequired(why.clone()));
        }
        while let Some(ev) = self.events.pop_front() {
            match ev {
                DemuxEvent::Streams(s) => {
                    self.declared = s;
                    self.check_unsupported()?;
                }
                DemuxEvent::Tracks(t) => {
                    if let Err(why) = self.on_tracks(&t) {
                        self.events.push_front(DemuxEvent::Tracks(t));
                        self.split_pending = Some(why.clone());
                        return Err(RemuxError::SplitRequired(why));
                    }
                }
                DemuxEvent::Packet(p) => {
                    self.stats.packets_in += 1;
                    if self.header_written() {
                        self.route(p)?;
                    } else {
                        self.preroll.push(p);
                        self.try_header(false)?;
                    }
                }
            }
        }
        self.drain(false)
    }

    fn header_written(&self) -> bool {
        self.writer.is_some()
    }

    fn check_unsupported(&self) -> Result<(), RemuxError> {
        let Some(d) = &self.demux else { return Ok(()) };
        let un = d.unsupported();
        if un.is_empty() || self.header_written() {
            return Ok(());
        }
        let has = |k: TrackKind| self.declared.iter().any(|s| s.kind == k);
        let audio_names = ["ac3", "eac3", "opus", "mp4a", "aac without config", "mp4a without esds"];
        let missing_audio = un.iter().any(|u| audio_names.iter().any(|a| u.starts_with(a))) && !has(TrackKind::Audio);
        let missing_video = un.iter().any(|u| !audio_names.iter().any(|a| u.starts_with(a))) && !has(TrackKind::Video);
        if missing_audio || missing_video || self.declared.is_empty() {
            return Err(RemuxError::Unsupported(format!("streams this muxer cannot copy: {}", un.join(", "))));
        }
        Ok(())
    }

    fn on_tracks(&mut self, tracks: &[TrackInfo]) -> Result<(), String> {
        self.configs = tracks.to_vec();
        if !self.header_written() {
            return Ok(());
        }
        for slot in [Slot::Video, Slot::Audio] {
            let Some(sel) = self.slots[slot as usize].as_ref() else { continue };
            // same id, or the first stream of the kind when the id is gone (new PMT)
            let new = tracks.iter().find(|t| t.id == sel.src).or_else(|| tracks.iter().find(|t| slot_of(t.kind) == slot));
            let Some(new) = new else { continue };
            if *new == sel.info || (new.id != sel.src && tracks.iter().any(|t| t.id == sel.src)) {
                continue;
            }
            compatible(&sel.info, new, sel.inband)?;
            let new = new.clone();
            let sel = self.slots[slot as usize].as_mut().expect("checked");
            if slot == Slot::Video {
                if let (Some(w), Some(h)) = (new.width, new.height) {
                    self.stats.dims = Some((w, h));
                }
            }
            sel.src = new.id;
            // keep the written description: compatibility is checked against it
        }
        Ok(())
    }

    /// Choose tracks and write the header when ready (or forced).
    fn try_header(&mut self, force: bool) -> Result<(), RemuxError> {
        self.check_unsupported()?;
        let configured = |k: TrackKind, c: &[TrackInfo]| c.iter().filter(|t| t.kind == k).min_by_key(|t| t.id).cloned();
        let video = configured(TrackKind::Video, &self.configs);
        let audio = configured(TrackKind::Audio, &self.configs);
        let want_video = self.declared.iter().any(|s| s.kind == TrackKind::Video) || video.is_some();
        let want_audio = self.declared.iter().any(|s| s.kind == TrackKind::Audio) || audio.is_some();
        let span = {
            let ds: Vec<i64> = self.preroll.iter().filter_map(|p| self.configs.iter().find(|t| t.id == p.track).map(|t| to_ns(p.dts, t.timescale))).collect();
            match (ds.iter().min(), ds.iter().max()) {
                (Some(a), Some(b)) => b - a,
                _ => 0,
            }
        };
        let preroll_bytes: usize = self.preroll.iter().map(|p| p.data.len()).sum();
        let timed_out = force || span > self.opts.max_preroll || preroll_bytes > self.opts.max_preroll_bytes / 2;
        let video_key = video.as_ref().map(|v| self.preroll.iter().any(|p| p.track == v.id && p.keyframe)).unwrap_or(false);
        let ready = (!want_video || (video.is_some() && video_key)) && (!want_audio || audio.is_some());
        if !(ready || (timed_out && (video_key || (video.is_none() && audio.is_some())))) {
            if timed_out && force {
                self.preroll.clear();
            }
            return Ok(());
        }
        let mut chosen: Vec<TrackInfo> = Vec::new();
        if video_key {
            chosen.extend(video.clone());
        }
        chosen.extend(audio.clone());
        if chosen.is_empty() {
            return Ok(());
        }
        // writer: a new file, or the one being appended to
        let (writer, numbers) = match self.append.take() {
            Some((w, info)) => {
                let mut numbers = Vec::new();
                for t in &chosen {
                    let Some(ft) = info.tracks.iter().find(|f| f.kind == t.kind) else {
                        return Err(RemuxError::Append(format!("the file has no {:?} track", t.kind)));
                    };
                    let inband = t.kind == TrackKind::Video && self.stats.container == Some(Container::MpegTs);
                    compatible(ft, t, inband).map_err(RemuxError::Append)?;
                    numbers.push(ft.id as u64);
                }
                if info.tracks.len() != chosen.len() {
                    return Err(RemuxError::Append(format!("the file has {} tracks, the stream {}", info.tracks.len(), chosen.len())));
                }
                (w, numbers)
            }
            None => {
                let w = sink::create(self.opts.format, &self.path, &chosen, &self.opts.mkv)?;
                let n = (1..=chosen.len() as u64).collect();
                (w, n)
            }
        };
        self.raw = None;
        // first decode time of the media that will be written
        let first_key = video_key.then(|| self.preroll.iter().find(|p| Some(p.track) == video.as_ref().map(|v| v.id) && p.keyframe).map(|p| to_ns(p.dts, video.as_ref().map(|v| v.timescale).unwrap_or(90_000)))).flatten();
        let ids: Vec<u32> = chosen.iter().map(|t| t.id).collect();
        let first_in = self
            .preroll
            .iter()
            .filter(|p| ids.contains(&p.track))
            .filter_map(|p| {
                let t = chosen.iter().find(|t| t.id == p.track)?;
                let d = to_ns(p.dts, t.timescale);
                // video before its first keyframe is not written
                (t.kind == TrackKind::Audio || first_key.is_some_and(|k| d >= k)).then_some(d)
            })
            .min()
            .unwrap_or(0);
        let mut norm = Normaliser::new(self.opts.timeline, self.base_ns, first_in);
        for (t, number) in chosen.iter().zip(numbers) {
            let idx = norm.add_track(t.kind == TrackKind::Video);
            let inband = t.kind == TrackKind::Video && self.stats.container == Some(Container::MpegTs);
            self.slots[slot_of(t.kind) as usize] = Some(Selected { src: t.id, info: t.clone(), number, norm_index: idx, inband });
            match t.kind {
                TrackKind::Video => {
                    self.stats.video_codec = Some(t.codec);
                    if let (Some(w), Some(h)) = (t.width, t.height) {
                        self.stats.dims = Some((w, h));
                    }
                }
                TrackKind::Audio => {
                    self.stats.audio_codec = Some(t.codec);
                    self.stats.has_audio = true;
                }
            }
        }
        self.norm = Some(norm);
        self.writer = Some(writer);
        self.stats.header_written = true;
        for p in std::mem::take(&mut self.preroll) {
            self.route(p)?;
        }
        Ok(())
    }

    fn route(&mut self, p: Packet) -> Result<(), RemuxError> {
        let slot = match self.slots.iter().position(|s| s.as_ref().is_some_and(|s| s.src == p.track)) {
            Some(i) => i,
            None => return Ok(()),
        };
        let sel = self.slots[slot].as_ref().expect("position found");
        let (number, idx, codec, kind) = (sel.number, sel.norm_index, sel.info.codec, sel.info.kind);
        let timescale = self.configs.iter().find(|t| t.id == p.track).map(|t| t.timescale).unwrap_or(sel.info.timescale);
        if kind == TrackKind::Video && !self.seen_key {
            if !p.keyframe {
                self.warnings.bump(Warn::PreKeyframe);
                return Ok(());
            }
            self.seen_key = true;
        }
        let dts = to_ns(p.dts, timescale);
        let pts = to_ns(p.pts, timescale);
        let dur = p.duration.map(|d| to_ns(d, timescale));
        let Some(norm) = self.norm.as_mut() else { return Ok(()) };
        let Some(m) = norm.map(idx, dts, pts, dur, p.discontinuity, &mut self.warnings) else { return Ok(()) };
        self.il.push(slot, m.dts, Out { number, dts: m.dts, pts: m.pts, duration: dur, keyframe: p.keyframe, data: p.data, codec });
        self.drain(false)
    }

    fn drain(&mut self, all: bool) -> Result<(), RemuxError> {
        let Some(w) = self.writer.as_mut() else { return Ok(()) };
        while let Some(q) = self.il.pop(all) {
            let o = q.item;
            let empty = match o.codec {
                Codec::H264 | Codec::Hevc => codec::split_annexb(&o.data).iter().all(|n| n.is_empty()),
                _ => o.data.is_empty(),
            };
            if empty {
                self.warnings.bump(Warn::BadAccessUnit);
                continue;
            }
            w.write(o.number, o.dts, o.pts, o.duration, o.keyframe, &o.data)?;
            self.stats.packets_written += 1;
            self.stats.out_time_ns = self.stats.out_time_ns.max(o.pts + o.duration.unwrap_or(0));
        }
        Ok(())
    }

    fn finish_file(&mut self) -> Result<Option<Finished>, RemuxError> {
        if !self.header_written() && !self.preroll.is_empty() {
            self.try_header(true)?;
        }
        self.drain(true)?;
        match self.writer.take() {
            Some(w) => Ok(Some(w.finish()?)),
            None => match self.append.take() {
                Some((w, _)) => Ok(Some(w.finish()?)),
                None => Ok(None),
            },
        }
    }

    /// The stream changed in a way `path` cannot carry: finish it and go on
    /// in `next`. Nothing that was received is lost.
    pub fn split_to(&mut self, next: &Path) -> Result<Option<Finished>, RemuxError> {
        let done = self.finish_file()?;
        self.path = next.to_path_buf();
        self.slots = [None, None];
        self.norm = None;
        self.il = Interleaver::new(2, self.opts.max_interleave);
        self.seen_key = false;
        self.split_pending = None;
        self.base_ns = 0;
        self.stats = RemuxStats { container: self.stats.container, ..Default::default() };
        self.raw = None;
        Ok(done)
    }

    /// End of input: write what is buffered and finish the file. `None`
    /// when nothing was ever written (no file was created).
    pub fn finish(mut self) -> Result<Option<Finished>, RemuxError> {
        if let Some(d) = self.demux.as_mut() {
            let mut out = Vec::new();
            if catch_unwind(AssertUnwindSafe(|| d.flush(&mut out))).is_err() {
                self.warnings.bump(Warn::Panic);
            }
            self.events.extend(out);
        }
        self.split_pending = None;
        // a pending split at the very end: the rest cannot go into this file
        while let Some(ev) = self.events.pop_front() {
            match ev {
                DemuxEvent::Streams(s) => self.declared = s,
                DemuxEvent::Tracks(t) => {
                    if self.on_tracks(&t).is_err() {
                        break;
                    }
                }
                DemuxEvent::Packet(p) => {
                    if self.header_written() {
                        self.route(p)?;
                    } else {
                        self.preroll.push(p);
                    }
                }
            }
        }
        self.finish_file()
    }
}

/// Remux a whole file or byte buffer (tests, tools).
pub fn remux_bytes(input: &[u8], out: &Path, opts: RemuxOptions, chunk: usize) -> Result<(Option<Finished>, RemuxStats), RemuxError> {
    let mut r = Remuxer::create(out, opts);
    let mut part = 1;
    for c in input.chunks(chunk.max(1)) {
        loop {
            match r.push(c) {
                Ok(()) => break,
                Err(RemuxError::SplitRequired(_)) => {
                    part += 1;
                    let ext = out.extension().and_then(|s| s.to_str()).unwrap_or("mkv");
                    let next = out.with_file_name(format!("{}_part{part}.{ext}", out.file_stem().and_then(|s| s.to_str()).unwrap_or("out")));
                    r.split_to(&next)?;
                    // the chunk was already consumed by the demuxer
                    match r.push(&[]) {
                        Ok(()) => break,
                        Err(RemuxError::SplitRequired(_)) => continue,
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
    let stats = r.stats();
    let done = r.finish()?;
    Ok((done, stats))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reader::{MediaReader, MkvReader};
    use crate::testutil::*;
    use crate::timeline::MS;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("smm-remux-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    fn read_all(p: &Path) -> Vec<Packet> {
        let mut r = MkvReader::open(std::fs::File::open(p).unwrap()).unwrap();
        let mut v = vec![];
        while let Some(p) = r.next_packet().unwrap() {
            v.push(p);
        }
        v
    }

    #[test]
    fn ts_to_mkv() {
        let s = SynthStream::default().frames(150);
        let ts = TsWriter::default().write(&s, 5 * 90_000);
        let out = tmp("ts.mkv");
        let (done, stats) = remux_bytes(&ts, &out, RemuxOptions::default(), 7777).unwrap();
        let done = done.unwrap();
        assert!(done.cues >= 5);
        let pk = read_all(&out);
        let v: Vec<_> = pk.iter().filter(|p| p.track == 1).collect();
        let a: Vec<_> = pk.iter().filter(|p| p.track == 2).collect();
        assert_eq!(v.len(), 150);
        assert_eq!(a.len(), s.audio.len());
        assert_eq!(v[0].pts, 0);
        assert!(stats.warnings.total() == 0, "{}", stats.warnings.summary());
    }

    #[test]
    fn every_output_format_reads_back() {
        let s = SynthStream::default().frames(120).with_bframes();
        let ts = TsWriter::default().write(&s, 3 * 90_000);
        for (name, format) in [("o.mp4", OutputFormat::Mp4), ("o.ts", OutputFormat::MpegTs), ("o.mkv", OutputFormat::Matroska)] {
            let out = tmp(name);
            let opts = RemuxOptions { format, ..Default::default() };
            remux_bytes(&ts, &out, opts, 5000).unwrap();
            let mut r = crate::reader::open(&out).unwrap();
            let (mut v, mut a) = (Vec::new(), 0);
            let vid = r.tracks().iter().find(|t| t.kind == TrackKind::Video).unwrap().id;
            while let Some(p) = r.next_packet().unwrap() {
                if p.track == vid {
                    v.push(p.pts);
                } else {
                    a += 1;
                }
            }
            assert_eq!(v.len(), 120, "{name}");
            assert_eq!(a, s.audio.len(), "{name}");
            v.sort();
            v.dedup();
            assert_eq!(v.len(), 120, "{name}: presentation times stay distinct");
            // joining the file with itself doubles it
            let joined = tmp(&format!("j{name}"));
            let rep = crate::file::remux_files(&[out.clone(), out.clone()], &joined, &Default::default()).unwrap();
            assert_eq!(rep.packets as usize, 2 * (120 + s.audio.len()), "{name}");
        }
    }

    #[test]
    fn fmp4_to_mkv_with_bframes() {
        let s = SynthStream::default().frames(90).with_bframes();
        let mut data = fmp4_init(false);
        for (i, frames) in s.video.chunks(30).enumerate() {
            let samples: Vec<_> = frames.iter().map(|f| (3000u32, (f.pts - f.dts) as i32, f.key, avcc_sample(&f.data))).collect();
            data.extend(fmp4_fragment(i as u32 + 1, 1, frames[0].dts as u64, &samples));
        }
        let out = tmp("b.mkv");
        remux_bytes(&data, &out, RemuxOptions::default(), 999).unwrap();
        let v = read_all(&out);
        assert_eq!(v.len(), 90);
        // presentation order differs from decode order
        assert!(v.windows(2).any(|w| w[1].pts < w[0].pts));
        let mut sorted: Vec<i64> = v.iter().map(|p| p.pts).collect();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), 90);
    }

    #[test]
    fn jumps_and_wraps_stay_monotonic() {
        let s = SynthStream::default().frames(300).jump_at(100 * 3000, 3600 * 90_000).jump_at(200 * 3000, -7200 * 90_000);
        let ts = TsWriter::default().write(&s, (1 << 33) - 3 * 90_000);
        let out = tmp("j.mkv");
        let (_, st) = remux_bytes(&ts, &out, RemuxOptions::default(), 4096).unwrap();
        let pk = read_all(&out);
        let v: Vec<i64> = pk.iter().filter(|p| p.track == 1).map(|p| p.pts).collect();
        assert_eq!(v.len(), 300);
        assert!(v.windows(2).all(|w| w[1] > w[0]));
        assert!(*v.last().unwrap() < 11 * SEC, "gaps closed: {}", v.last().unwrap());
        assert!(st.max_adjust_ns <= 40 * MS);
    }

    #[test]
    fn resume_append_continues_timeline() {
        let s = SynthStream::default().frames(120);
        let ts = TsWriter::default().write(&s, 0);
        let out = tmp("r.mkv");
        remux_bytes(&ts, &out, RemuxOptions::default(), 50_000).unwrap();
        let first = read_all(&out).len();
        let mut r = Remuxer::append(&out, RemuxOptions::default()).unwrap();
        // a new connection: unrelated timestamps
        let ts2 = TsWriter::default().write(&s, 1000 * 90_000);
        r.push(&ts2).unwrap();
        r.finish().unwrap();
        let pk = read_all(&out);
        assert!(pk.len() >= first * 2 - 4);
        let v: Vec<i64> = pk.iter().filter(|p| p.track == 1).map(|p| p.pts).collect();
        assert!(v.windows(2).all(|w| w[1] > w[0]));
        assert!(*v.last().unwrap() < 9 * SEC);
    }

    #[test]
    fn unsupported_input_keeps_raw_bytes() {
        let mut r = Remuxer::create(&tmp("u.mkv"), RemuxOptions::default());
        let junk = vec![0x11u8; 70 << 10];
        let e = r.push(&junk).unwrap_err();
        assert!(matches!(e, RemuxError::Unsupported(_)));
        assert_eq!(r.take_preroll().unwrap().len(), junk.len());
    }

    /// Mutation fuzzing of the whole pipeline: arbitrary damage never
    /// panics and never yields non-monotonic output.
    #[test]
    fn mutated_streams_never_panic_or_go_backwards() {
        let s = SynthStream::default().frames(120).with_bframes();
        let clean_ts = TsWriter::default().write(&s, (1 << 33) - 90_000);
        let mut clean_mp4 = fmp4_init(true);
        for (i, frames) in s.video.chunks(30).enumerate() {
            let samples: Vec<_> = frames.iter().map(|f| (3000u32, (f.pts - f.dts) as i32, f.key, avcc_sample(&f.data))).collect();
            clean_mp4.extend(fmp4_fragment(i as u32 * 2 + 1, 1, frames[0].dts as u64, &samples));
            let audio: Vec<_> = (0..47).map(|k| (1024u32, 0, true, adts_frame(80, k as u8)[7..].to_vec())).collect();
            clean_mp4.extend(fmp4_fragment(i as u32 * 2 + 2, 2, i as u64 * 48_000, &audio));
        }
        let mut rng = Rng(0xfeed);
        for round in 0..120 {
            let mut d = if round % 2 == 0 { clean_ts.clone() } else { clean_mp4.clone() };
            match round % 5 {
                0 => {
                    for _ in 0..1 + rng.below(50) {
                        let i = rng.below(d.len() as u64) as usize;
                        d[i] = rng.next() as u8;
                    }
                }
                1 => {
                    let a = rng.below(d.len() as u64) as usize;
                    let b = (a + rng.below(5000) as usize).min(d.len());
                    d.drain(a..b);
                }
                2 => {
                    let a = rng.below(d.len() as u64) as usize;
                    let b = (a + rng.below(20000) as usize).min(d.len());
                    let dup = d[a..b].to_vec();
                    d.splice(b..b, dup);
                }
                3 => d.truncate(rng.below(d.len() as u64) as usize),
                _ => {
                    let n = rng.below(3000) as usize;
                    let at = rng.below(d.len() as u64) as usize;
                    let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                    d.splice(at..at, junk);
                }
            }
            let out = tmp(&format!("f{round}.mkv"));
            match remux_bytes(&d, &out, RemuxOptions::default(), 1 + rng.below(20_000) as usize) {
                Ok((Some(_), _)) => {
                    let pk = read_all(&out);
                    for track in [1u32, 2] {
                        // decode order of the file: block times may only go back by B-frame reordering
                        let ts: Vec<i64> = pk.iter().filter(|p| p.track == track).map(|p| p.pts).collect();
                        let mut max = i64::MIN / 2;
                        let slack = if track == 1 { SEC } else { 0 };
                        for t in &ts {
                            assert!(*t > max - slack - 1, "round {round} track {track}: {t} after {max}");
                            max = max.max(*t);
                        }
                    }
                }
                Ok((None, _)) | Err(RemuxError::Unsupported(_)) | Err(RemuxError::SplitRequired(_)) => {}
                Err(e) => panic!("round {round}: {e}"),
            }
            let _ = std::fs::remove_file(&out);
        }
    }
}
