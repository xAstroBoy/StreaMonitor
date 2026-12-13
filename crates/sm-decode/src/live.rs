//! Preview frames from a live packet stream.
//!
//! [`LiveDecoder`] sits behind a demuxer: feed it every packet of the
//! stream; it decodes only what the preview needs (keyframes only for
//! tiles, everything for an open live view), drops frames above the
//! requested rate and scales the survivors down to the preview width.
//! Run it on a worker thread, never on a UI thread.

use crate::codec::{DecodeMode, StreamParams, VideoDecoder};
use crate::frame::{fit_width, YuvFrame};
use sm_media::{Packet, TrackInfo, TrackKind};
use std::time::Instant;

#[derive(Debug, Clone, PartialEq)]
pub struct LiveOptions {
    /// Output width (never upscaled; height keeps the aspect, even).
    pub width: u32,
    /// Upper bound of delivered frames per second (0 = unlimited).
    pub fps: f32,
    pub keyframes_only: bool,
    /// Skip black pictures (fade-ins, blank starts).
    pub skip_black: bool,
    pub scaler: crate::frame::Scaler,
}

impl Default for LiveOptions {
    fn default() -> Self {
        Self { width: 480, fps: 2.0, keyframes_only: true, skip_black: false, scaler: crate::frame::Scaler::Lanczos }
    }
}

/// A preview picture, already scaled.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveImage {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    /// Presentation time relative to the first packet, milliseconds.
    pub pts_ms: i64,
    /// Presentation timestamp in the track timescale (as in the packets).
    pub pts: i64,
}

impl LiveImage {
    /// JPEG of this picture.
    pub fn jpeg(&self, quality: u8) -> Option<Vec<u8>> {
        crate::encode::jpeg_rgba(&self.rgba, self.width, self.height, quality).ok()
    }
}

pub struct LiveDecoder {
    opts: LiveOptions,
    track: Option<TrackInfo>,
    dec: Option<VideoDecoder>,
    last_emit_pts: Option<i64>,
    /// Wall time spent decoding and scaling, for CPU accounting.
    busy: std::time::Duration,
    frames: u64,
}

impl LiveDecoder {
    pub fn new(opts: LiveOptions) -> Self {
        Self { opts, track: None, dec: None, last_emit_pts: None, busy: Default::default(), frames: 0 }
    }

    pub fn options(&self) -> &LiveOptions {
        &self.opts
    }

    /// Change options in place (e.g. a live view opened: full decode at 30 fps).
    pub fn set_options(&mut self, opts: LiveOptions) {
        if let Some(d) = self.dec.as_mut() {
            d.set_mode(if opts.keyframes_only { DecodeMode::KeyframesOnly } else { DecodeMode::All });
        }
        self.opts = opts;
    }

    /// The video track changed (new init segment / parameter sets). Packets
    /// of other tracks are ignored.
    pub fn set_track(&mut self, track: &TrackInfo) {
        if track.kind != TrackKind::Video {
            return;
        }
        if self.track.as_ref().is_some_and(|t| t.codec == track.codec && t.codec_private == track.codec_private && t.id == track.id) {
            return;
        }
        self.track = Some(track.clone());
        let mode = if self.opts.keyframes_only { DecodeMode::KeyframesOnly } else { DecodeMode::All };
        let mut params = StreamParams::from_track(track);
        // The GPU decoder can hand out preview-sized pictures directly.
        params.max_width = Some(self.opts.width);
        self.dec = VideoDecoder::new(params, mode).ok().map(|mut d| {
            d.set_auto_gpu(true);
            d
        });
        self.last_emit_pts = None;
    }

    /// The stream jumped (reconnect, discontinuity): resync on the next keyframe.
    pub fn reset(&mut self) {
        if let Some(d) = self.dec.as_mut() {
            d.reset();
        }
        self.last_emit_pts = None;
    }

    /// Whether this codec is decoded natively.
    pub fn active(&self) -> bool {
        self.dec.is_some()
    }

    /// "H264 1920x1080 (gpu)" style summary for logs and status lines.
    pub fn describe(&self) -> String {
        match (&self.track, &self.dec) {
            (Some(t), Some(d)) => format!("{:?} {}x{} ({})", t.codec, t.width.unwrap_or(0), t.height.unwrap_or(0), d.backend_name()),
            (Some(t), None) => format!("{:?}: preview unavailable", t.codec),
            _ => String::new(),
        }
    }

    /// Average processing time per delivered frame.
    pub fn cost_per_frame(&self) -> Option<std::time::Duration> {
        (self.frames > 0).then(|| self.busy / self.frames as u32)
    }

    pub fn total_busy(&self) -> std::time::Duration {
        self.busy
    }

    pub fn stats(&self) -> Option<crate::codec::DecodeStats> {
        self.dec.as_ref().map(|d| d.stats)
    }

    /// Feed one packet; returns a preview picture when one is due.
    pub fn push(&mut self, pkt: &Packet) -> Option<LiveImage> {
        let track = self.track.as_ref()?;
        if pkt.track != track.id {
            return None;
        }
        let timescale = track.timescale.max(1) as i64;
        if pkt.discontinuity {
            self.reset();
        }
        let started = Instant::now();
        let dec = self.dec.as_mut()?;
        // Keyframes-only: drop non-key packets before they reach the decoder.
        if self.opts.keyframes_only && !pkt.keyframe {
            return None;
        }
        let mut frames = dec.decode(pkt);
        if self.opts.keyframes_only && pkt.keyframe && frames.is_empty() {
            frames = dec.flush();
            dec.reset();
        }
        let min_gap = if self.opts.fps > 0.0 { (timescale as f64 / self.opts.fps as f64 * 0.9) as i64 } else { 0 };
        // Newest picture that is due.
        let mut pick: Option<YuvFrame> = None;
        for f in frames {
            if self.opts.skip_black && f.is_black() {
                continue;
            }
            if self.last_emit_pts.is_some_and(|last| f.pts > last && f.pts - last < min_gap) {
                continue;
            }
            pick = Some(f);
        }
        let f = pick?;
        self.last_emit_pts = Some(f.pts);
        let (w, h) = fit_width(f.width, f.height, self.opts.width);
        if w == 0 || h == 0 {
            return None;
        }
        let scaler = self.opts.scaler;
        let rgba = crate::error::guard(|| Ok(f.to_rgba_with(w, h, scaler))).ok()?;
        self.busy += started.elapsed();
        self.frames += 1;
        Some(LiveImage { width: w, height: h, rgba, pts_ms: (f.time * 1000.0) as i64, pts: f.pts })
    }
}

/// The first non-black picture of a packet stream (for thumbnails of a
/// stream that is still being recorded). Reads at most `max_packets`.
pub fn first_good_frame(track: &TrackInfo, packets: impl IntoIterator<Item = Packet>, max_packets: usize) -> Option<YuvFrame> {
    let mut dec = VideoDecoder::new(StreamParams::from_track(track), DecodeMode::KeyframesOnly).ok()?;
    let mut best: Option<YuvFrame> = None;
    for pkt in packets.into_iter().take(max_packets) {
        if pkt.track != track.id || !pkt.keyframe {
            continue;
        }
        let mut frames = dec.decode(&pkt);
        frames.extend(dec.flush());
        dec.reset();
        for f in frames {
            if !f.is_black() {
                return Some(f);
            }
            if best.as_ref().is_none_or(|b| f.luma_mean() > b.luma_mean()) {
                best = Some(f);
            }
        }
    }
    best
}
