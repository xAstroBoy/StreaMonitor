//! "Frame at time T" from a file: seek to the keyframe at or before T and
//! decode forward, as little as possible.
//!
//! * Packets are read (cheap) before anything is decoded: a later keyframe
//!   at or before T replaces the one the seek landed on, so a coarse seek
//!   index never costs extra decoding.
//! * Keyframe grabs decode exactly one picture.
//! * Exact grabs skip non-reference pictures before T (they are never
//!   output and nothing depends on them) and do not copy the pixels of the
//!   pictures before T that are decoded.
//! * [`FrameGrabber::grab_near`] takes the keyframe when it is close enough
//!   to T, which is what contact sheets want: a correct picture with its
//!   true timestamp for the price of one decode.
//! * [`FrameGrabber::parallel`] spreads independent grabs over worker
//!   threads, each with its own reader (sharing the parsed seek index) and
//!   decoder.

use crate::codec::{DecodeMode, StreamParams, VideoDecoder};
use crate::container::{self, Demuxer};
use crate::error::{guard, Error, Result};
use crate::frame::{RgbFrame, YuvFrame};
use crate::params;
use crate::probe::MediaProbe;
use sm_media::{Codec, Packet, TrackInfo, TrackKind};
use std::path::{Path, PathBuf};

/// How close the returned frame must be to the requested time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Accuracy {
    /// The first frame at or after T, like `ffmpeg -ss T -i file`. Decodes
    /// up to one GOP.
    #[default]
    Exact,
    /// The keyframe at or before T: one decode per grab.
    Keyframe,
}

/// What a grab is after (pts in the track timescale).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goal {
    Exact,
    Keyframe,
    /// The keyframe at or before the target when it is at or after this
    /// pts, else the exact frame.
    Near(i64),
}

/// Packets read per grab before giving up (a 10 s GOP at 60 fps is 600).
const MAX_PACKETS: usize = 4000;

/// Reusable frame source for one file.
pub struct FrameGrabber {
    path: PathBuf,
    demux: Box<dyn Demuxer>,
    track: TrackInfo,
    params: StreamParams,
    start_pts: i64,
    size: u64,
    /// HEVC `sps_max_sub_layers_minus1` (non-reference picture skipping).
    hevc_max_tid: Option<u8>,
}

/// Scan result: the packets from the keyframe holding the target on.
enum Scan {
    /// The first keyframe after the seek is far past the target: seek
    /// further back.
    Retry,
    /// No keyframe at all.
    Nothing,
    Gop { packets: Vec<Packet>, eof: bool },
}

enum Outcome {
    Frame(YuvFrame),
    /// The fallback frame was decoded without pixels: grab again in full.
    NeedPixels,
    None,
}

impl FrameGrabber {
    /// Open the first video track of `path`. [`Error::Unsupported`] when the
    /// container or codec has no native support.
    pub fn open(path: &Path) -> Result<Self> {
        guard(|| {
            let size = std::fs::metadata(path)?.len();
            let mut demux = container::open(path)?;
            let track = demux.tracks().iter().find(|t| t.kind == TrackKind::Video && crate::codec::supports(t.codec)).cloned();
            let Some(track) = track else {
                return Err(if demux.tracks().iter().any(|t| t.kind == TrackKind::Video) { Error::unsupported("video codec has no native decoder") } else { Error::invalid("no video track") });
            };
            let mut params = StreamParams::from_track(&track);
            params.container_color = demux.info().extra.iter().find(|e| e.track.id == track.id).and_then(|e| e.color);
            // Times are relative to the earliest packet of any track, like ffmpeg's -ss.
            let start_pts = demux
                .tracks()
                .to_vec()
                .iter()
                .filter_map(|t| demux.first_pts(t.id).map(|p| p as f64 / t.timescale.max(1) as f64))
                .fold(None, |a: Option<f64>, b| Some(a.map_or(b, |a| a.min(b))))
                .map(|s| (s * track.timescale as f64).round() as i64)
                .unwrap_or(0);
            demux.set_filter(Some(track.id));
            let hevc_max_tid = match (track.codec, &params.config) {
                (Codec::Hevc, Some(c)) => crate::params::hevc_max_temporal_id(c.parameter_sets.iter().map(|p| p.as_slice())),
                _ => None,
            };
            Ok(Self { path: path.to_path_buf(), demux, track, params, start_pts, size, hevc_max_tid })
        })
    }

    /// A second grabber of the same file for another thread: shares the
    /// parsed headers and seek index when the container allows (Matroska),
    /// otherwise reopens the file.
    pub fn try_clone(&self) -> Result<Self> {
        guard(|| {
            let mut demux = match self.demux.duplicate() {
                Ok(d) => d,
                Err(_) => container::open(&self.path)?,
            };
            demux.set_filter(Some(self.track.id));
            Ok(Self {
                path: self.path.clone(),
                demux,
                track: self.track.clone(),
                params: self.params.clone(),
                start_pts: self.start_pts,
                size: self.size,
                hevc_max_tid: self.hevc_max_tid,
            })
        })
    }

    pub fn track(&self) -> &TrackInfo {
        &self.track
    }

    /// Probe of the opened file.
    pub fn probe(&mut self) -> MediaProbe {
        self.demux.set_filter(None);
        let p = crate::probe::build(self.demux.as_mut(), self.size);
        self.demux.set_filter(Some(self.track.id));
        p
    }

    /// The frame at `time` seconds (relative to the start of the file).
    pub fn grab(&mut self, time: f64, accuracy: Accuracy) -> Result<YuvFrame> {
        let goal = match accuracy {
            Accuracy::Exact => Goal::Exact,
            Accuracy::Keyframe => Goal::Keyframe,
        };
        guard(|| self.grab_inner(time.max(0.0), goal))
    }

    /// The keyframe at or before `time` when it is no earlier than
    /// `earliest` (seconds), otherwise the exact frame at `time`. One
    /// decode instead of a GOP's worth whenever a keyframe falls inside the
    /// window; the frame's `time` is its real timestamp either way.
    pub fn grab_near(&mut self, time: f64, earliest: f64) -> Result<YuvFrame> {
        let time = time.max(0.0);
        let ts = self.track.timescale.max(1) as f64;
        let earliest_pts = self.start_pts + (earliest.min(time) * ts).floor() as i64;
        guard(|| self.grab_inner(time, Goal::Near(earliest_pts)))
    }

    /// [`Self::grab`], scaled and converted to RGB.
    pub fn grab_rgb(&mut self, time: f64, width: u32, height: u32, accuracy: Accuracy) -> Result<RgbFrame> {
        let f = self.grab(time, accuracy)?;
        guard(|| Ok(f.to_rgb(width, height)))
    }

    /// [`Self::grab_near`], scaled and converted to RGB.
    pub fn grab_near_rgb(&mut self, time: f64, earliest: f64, width: u32, height: u32) -> Result<RgbFrame> {
        let f = self.grab_near(time, earliest)?;
        guard(|| Ok(f.to_rgb(width, height)))
    }

    /// The first frame from `time` on that is not black, trying up to
    /// `tries` positions `step` seconds apart. Falls back to the brightest
    /// frame seen.
    pub fn first_good_frame(&mut self, time: f64, step: f64, tries: usize, accuracy: Accuracy) -> Result<YuvFrame> {
        let mut best: Option<YuvFrame> = None;
        let mut last_err = Error::NoFrame;
        for i in 0..tries.max(1) {
            match self.grab(time + i as f64 * step, accuracy) {
                Ok(f) if !f.is_black() => return Ok(f),
                Ok(f) => {
                    if best.as_ref().is_none_or(|b| f.luma_mean() > b.luma_mean()) {
                        best = Some(f);
                    }
                }
                Err(e) => last_err = e,
            }
        }
        best.ok_or(last_err)
    }

    /// Run `job(grabber, i)` for every `i` in `0..count` on up to `jobs`
    /// worker threads (0: [`Self::default_jobs`]), each with its own
    /// [`Self::try_clone`]. Results come back in index order; `None` for
    /// indices skipped because `cancelled` returned true (or a worker could
    /// not open the file). Jobs are handed out in index order.
    pub fn parallel<T: Send>(&self, count: usize, jobs: usize, cancelled: &(dyn Fn() -> bool + Sync), job: impl Fn(&mut FrameGrabber, usize) -> T + Sync) -> Vec<Option<T>> {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Mutex;
        if count == 0 {
            return Vec::new();
        }
        let jobs = if jobs == 0 { self.default_jobs() } else { jobs }.clamp(1, count.max(1));
        let slots: Vec<Mutex<Option<T>>> = (0..count).map(|_| Mutex::new(None)).collect();
        let next = AtomicUsize::new(0);
        let work = |g: &mut FrameGrabber| loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= count || cancelled() {
                break;
            }
            let r = job(g, i);
            *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        };
        // Readers are opened here (cheap: the index is shared) and moved to
        // their threads.
        let mut grabbers: Vec<FrameGrabber> = (0..jobs).filter_map(|_| self.try_clone().ok()).collect();
        if grabbers.len() <= 1 {
            if let Some(g) = grabbers.first_mut() {
                work(g);
            }
        } else {
            std::thread::scope(|s| {
                for mut g in grabbers {
                    let work = &work;
                    s.spawn(move || work(&mut g));
                }
            });
        }
        slots.into_iter().map(|m| m.into_inner().unwrap_or_else(|e| e.into_inner())).collect()
    }

    /// Worker threads for [`Self::parallel`]: the logical CPUs, at most 16,
    /// fewer for huge pictures so the decoders' reference frames stay within
    /// about 3 GB (a 5760x2880 HEVC VR file gets 8).
    pub fn default_jobs(&self) -> usize {
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(16);
        let (w, h) = (self.track.width.unwrap_or(1920).max(16) as u64, self.track.height.unwrap_or(1080).max(16) as u64);
        // ~6 reference pictures of 4:2:0 at 16 bits (sm-hevc) or 8 (OpenH264).
        let bytes = if self.track.codec == Codec::Hevc { 2 } else { 1 };
        let per_decoder = w * h * 3 / 2 * bytes * 6 + (64 << 20);
        let by_memory = ((3u64 << 30) / per_decoder).max(1) as usize;
        cpus.min(by_memory).max(1)
    }

    /// The video track's packets from `from` seconds on, at most `max_secs`
    /// of them (tests, benchmarks, re-feeding a decoder).
    pub fn read_packets(&mut self, from: f64, max_secs: f64) -> Vec<sm_media::Packet> {
        let ts = self.track.timescale.max(1) as f64;
        let start = self.start_pts + (from * ts) as i64;
        if self.demux.seek(self.track.id, start).is_err() {
            return Vec::new();
        }
        let end = start + (max_secs * ts) as i64;
        let mut out = Vec::new();
        while let Ok(Some(p)) = self.demux.next_packet() {
            if p.pts > end {
                break;
            }
            out.push(p);
        }
        out
    }

    fn droppable(&self, pkt: &Packet) -> bool {
        !pkt.keyframe && params::is_non_reference(self.params.codec, &pkt.data, self.hevc_max_tid)
    }

    fn grab_inner(&mut self, time: f64, goal: Goal) -> Result<YuvFrame> {
        let ts = self.track.timescale.max(1) as f64;
        let target = self.start_pts + (time * ts).round() as i64;
        let tolerance = (ts / 1000.0).ceil() as i64; // 1 ms
        let mut backoff = 0.0;
        let mut full_pixels = false;
        let mut attempt = 0;
        while attempt < 4 {
            let seek_to = target - (backoff * ts) as i64;
            self.demux.seek(self.track.id, seek_to)?;
            match self.scan(target, tolerance, goal, attempt, seek_to) {
                Scan::Retry => {
                    backoff = if backoff == 0.0 { 5.0 } else { backoff * 3.0 };
                    attempt += 1;
                }
                Scan::Nothing => return Err(Error::NoFrame),
                Scan::Gop { packets, eof } => {
                    let keyframe_ok = match goal {
                        Goal::Keyframe => true,
                        Goal::Near(earliest) => packets[0].pts >= earliest,
                        Goal::Exact => false,
                    };
                    let outcome = if keyframe_ok { self.decode_keyframe(packets)? } else { self.decode_exact(packets, eof, target, tolerance, full_pixels)? };
                    match outcome {
                        Outcome::Frame(f) => return Ok(f),
                        Outcome::NeedPixels if !full_pixels => full_pixels = true,
                        Outcome::NeedPixels | Outcome::None => return Err(Error::NoFrame),
                    }
                }
            }
        }
        Err(Error::NoFrame)
    }

    /// Read (without decoding) from the seek point to the GOP that holds
    /// `target`: the last keyframe at or before it and the packets after
    /// it up to the first one at or past the target. Non-reference
    /// pictures before the target, and everything but the keyframe when
    /// the keyframe alone will do, are left out.
    fn scan(&mut self, target: i64, tol: i64, goal: Goal, attempt: usize, seek_to: i64) -> Scan {
        let ts = self.track.timescale.max(1) as i64;
        let mut gop: Vec<Packet> = Vec::new();
        let mut packets = 0;
        loop {
            let pkt = match self.demux.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) | Err(_) => break,
            };
            packets += 1;
            if packets > MAX_PACKETS {
                return if gop.is_empty() { Scan::Nothing } else { Scan::Gop { packets: gop, eof: false } };
            }
            if pkt.keyframe {
                if self.params.codec == Codec::Hevc && self.hevc_max_tid.is_none() {
                    self.hevc_max_tid = params::hevc_max_temporal_id_annexb(&pkt.data);
                }
                if gop.is_empty() {
                    // Landed after the target: seek further back first.
                    if pkt.pts > target + ts && attempt < 3 && seek_to > self.start_pts {
                        return Scan::Retry;
                    }
                    let past = pkt.pts > target + tol;
                    gop.push(pkt);
                    if past {
                        return Scan::Gop { packets: gop, eof: false };
                    }
                    continue;
                }
                if pkt.pts <= target + tol {
                    // A later keyframe still at or before the target: start there.
                    gop.clear();
                    gop.push(pkt);
                    continue;
                }
                // The next GOP: the target is in the one buffered (or, in a
                // gap, this keyframe is the first frame after it).
                gop.push(pkt);
                return Scan::Gop { packets: gop, eof: false };
            }
            if gop.is_empty() {
                continue; // before the first keyframe
            }
            let key_will_do = match goal {
                Goal::Keyframe => true,
                Goal::Near(earliest) => gop[0].pts >= earliest,
                Goal::Exact => false,
            };
            if pkt.pts + tol < target {
                if !key_will_do && !self.droppable(&pkt) {
                    gop.push(pkt);
                }
                continue;
            }
            // At or past the target in decode order: no later keyframe can
            // be at or before it.
            if !key_will_do {
                gop.push(pkt);
            }
            return Scan::Gop { packets: gop, eof: false };
        }
        if gop.is_empty() {
            Scan::Nothing
        } else {
            Scan::Gop { packets: gop, eof: true }
        }
    }

    fn decoder(&self, mode: DecodeMode) -> Result<VideoDecoder> {
        let mut dec = VideoDecoder::new(self.params.clone(), mode)?;
        dec.set_start_pts(self.start_pts);
        Ok(dec)
    }

    /// Decode the GOP's keyframe alone (or, when it is damaged, the next
    /// keyframe that decodes).
    fn decode_keyframe(&mut self, gop: Vec<Packet>) -> Result<Outcome> {
        let mut dec = self.decoder(DecodeMode::KeyframesOnly)?;
        let mut keys = gop.into_iter().filter(|p| p.keyframe);
        for _ in 0..MAX_PACKETS {
            let pkt = match keys.next() {
                Some(p) => p,
                None => match self.demux.next_packet() {
                    Ok(Some(p)) if p.keyframe => p,
                    Ok(Some(_)) => continue,
                    Ok(None) | Err(_) => break,
                },
            };
            let mut frames = dec.decode(&pkt);
            frames.extend(dec.flush());
            if let Some(f) = frames.into_iter().next() {
                return Ok(Outcome::Frame(f));
            }
        }
        Ok(Outcome::None)
    }

    /// Decode from the GOP's keyframe up to the first picture at or after
    /// `target`. Pictures before it are decoded without copying their
    /// pixels unless `full_pixels`.
    fn decode_exact(&mut self, gop: Vec<Packet>, mut eof: bool, target: i64, tol: i64, full_pixels: bool) -> Result<Outcome> {
        let ts = self.track.timescale.max(1) as f64;
        let mut dec = self.decoder(DecodeMode::All)?;
        if !full_pixels {
            dec.set_discard_before(Some(target - tol));
        }
        let mut before: Option<YuvFrame> = None;
        let mut queued = gop.into_iter();
        let mut packets = 0;
        let hit = 'feed: loop {
            let pkt = match queued.next() {
                Some(p) => p,
                None if eof => break None,
                None => match self.demux.next_packet() {
                    Ok(Some(p)) => p,
                    Ok(None) | Err(_) => {
                        eof = true;
                        break None;
                    }
                },
            };
            packets += 1;
            if packets > MAX_PACKETS {
                break None;
            }
            if pkt.pts + tol < target && self.droppable(&pkt) {
                continue;
            }
            // Pictures come out in presentation order: the first one at or
            // after the target is the answer.
            for f in dec.decode(&pkt) {
                if f.pts + tol >= target {
                    break 'feed Some(f);
                }
                before = Some(f);
            }
            // Far past the target with nothing at or after it: give up on exactness.
            if before.is_some() && pkt.pts > target + 4 * ts as i64 {
                break None;
            }
        };
        if let Some(f) = hit {
            return Ok(Outcome::Frame(f));
        }
        let mut tail = dec.flush();
        if let Some(i) = tail.iter().position(|f| f.pts + tol >= target) {
            return Ok(Outcome::Frame(tail.swap_remove(i)));
        }
        if let Some(f) = tail.pop().or(before) {
            // Target past the last frame (or a truncated file): the last
            // picture we have, if it is near.
            let gap = (target - f.pts) as f64 / ts;
            if (eof && gap <= 3.0) || gap <= 0.5 {
                return Ok(if f.has_pixels() { Outcome::Frame(f) } else { Outcome::NeedPixels });
            }
        }
        Ok(Outcome::None)
    }
}

/// Frames at many times of one file, decoded on worker threads (see
/// [`FrameGrabber::parallel`]) and scaled to `w` x `h` RGB on them. In
/// `times` order; `jobs` 0 picks [`FrameGrabber::default_jobs`].
pub fn grab_tiles(path: &Path, times: &[f64], w: u32, h: u32, accuracy: Accuracy, jobs: usize, cancelled: &(dyn Fn() -> bool + Sync)) -> Result<Vec<Result<RgbFrame>>> {
    let g = FrameGrabber::open(path)?;
    let out = g.parallel(times.len(), jobs, cancelled, |g, i| g.grab_rgb(times[i], w, h, accuracy));
    Ok(out.into_iter().map(|r| r.unwrap_or(Err(Error::NoFrame))).collect())
}
