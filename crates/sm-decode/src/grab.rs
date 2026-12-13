//! "Frame at time T" from a file: seek to the keyframe at or before T and
//! decode forward.

use crate::codec::{DecodeMode, StreamParams, VideoDecoder};
use crate::container::{self, Demuxer};
use crate::error::{guard, Error, Result};
use crate::frame::{RgbFrame, YuvFrame};
use crate::probe::MediaProbe;
use sm_media::{TrackInfo, TrackKind};
use std::path::Path;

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

/// Packets read per grab before giving up (a 10 s GOP at 60 fps is 600).
const MAX_PACKETS: usize = 4000;

/// Reusable frame source for one file.
pub struct FrameGrabber {
    demux: Box<dyn Demuxer>,
    track: TrackInfo,
    params: StreamParams,
    start_pts: i64,
    size: u64,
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
            Ok(Self { demux, track, params, start_pts, size })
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
        guard(|| self.grab_inner(time.max(0.0), accuracy))
    }

    /// [`Self::grab`], scaled and converted to RGB.
    pub fn grab_rgb(&mut self, time: f64, width: u32, height: u32, accuracy: Accuracy) -> Result<RgbFrame> {
        let f = self.grab(time, accuracy)?;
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

    fn grab_inner(&mut self, time: f64, accuracy: Accuracy) -> Result<YuvFrame> {
        let ts = self.track.timescale.max(1) as f64;
        let target = self.start_pts + (time * ts).round() as i64;
        let tolerance = (ts / 1000.0).ceil() as i64; // 1 ms
        let mut backoff = 0.0;
        for attempt in 0..4 {
            let seek_to = target - (backoff * ts) as i64;
            self.demux.seek(self.track.id, seek_to)?;
            let mode = if accuracy == Accuracy::Keyframe { DecodeMode::KeyframesOnly } else { DecodeMode::All };
            let mut dec = VideoDecoder::new(self.params.clone(), mode)?;
            dec.set_start_pts(self.start_pts);
            let mut before: Option<YuvFrame> = None;
            let mut first_key_pts: Option<i64> = None;
            let mut packets = 0;
            let mut eof = false;
            let result = loop {
                let pkt = match self.demux.next_packet() {
                    Ok(Some(p)) => p,
                    Ok(None) | Err(_) => {
                        eof = true;
                        break None;
                    }
                };
                packets += 1;
                if packets > MAX_PACKETS {
                    break None;
                }
                if first_key_pts.is_none() {
                    if !pkt.keyframe {
                        continue;
                    }
                    first_key_pts = Some(pkt.pts);
                    // Landed after the target: seek further back first.
                    if pkt.pts > target + ts as i64 && attempt < 3 && seek_to > self.start_pts {
                        break Some(Err(()));
                    }
                }
                let mut frames = dec.decode(&pkt);
                if accuracy == Accuracy::Keyframe && pkt.keyframe {
                    frames.extend(dec.flush());
                }
                // Pictures come out in presentation order: the first one at
                // or after the target is the answer.
                let mut hit = None;
                for f in frames {
                    if accuracy == Accuracy::Keyframe || f.pts + tolerance >= target {
                        hit = Some(f);
                        break;
                    }
                    before = Some(f);
                }
                if let Some(f) = hit {
                    break Some(Ok(f));
                }
                // Far past the target with nothing at or after it: give up on exactness.
                if before.is_some() && pkt.pts > target + 4 * ts as i64 {
                    break None;
                }
            };
            match result {
                Some(Ok(f)) => return Ok(f),
                Some(Err(())) => {
                    backoff = if backoff == 0.0 { 5.0 } else { backoff * 3.0 };
                    continue;
                }
                None => {}
            }
            let mut tail = dec.flush();
            if let Some(i) = tail.iter().position(|f| accuracy == Accuracy::Keyframe || f.pts + tolerance >= target) {
                return Ok(tail.swap_remove(i));
            }
            if let Some(f) = tail.pop().or(before) {
                // Target past the last frame (or a truncated file): the last
                // picture we have, if it is near.
                if eof && (target - f.pts) as f64 / ts <= 3.0 {
                    return Ok(f);
                }
                if accuracy == Accuracy::Exact && (target - f.pts) as f64 / ts <= 0.5 {
                    return Ok(f);
                }
            }
            return Err(Error::NoFrame);
        }
        Err(Error::NoFrame)
    }
}
