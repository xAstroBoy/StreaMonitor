//! Matroska output for encoded audio / video: waits for the first video
//! keyframe (its parameter sets become the CodecPrivate), then interleaves
//! the two streams by presentation time.

use crate::enc::VCodec;
use bytes::Bytes;
use sm_media::{Codec, MkvOptions, TrackInfo, TrackKind};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};

struct Unit {
    pts: i64,
    dur: Option<i64>,
    key: bool,
    data: Vec<u8>,
}

pub struct AvWriter {
    path: PathBuf,
    opts: MkvOptions,
    video: Option<(VCodec, u32, u32)>,
    audio_asc: Option<Vec<u8>>,
    sink: Option<Box<dyn sm_media::Sink>>,
    vq: VecDeque<Unit>,
    aq: VecDeque<Unit>,
    v_track: u64,
    a_track: u64,
    video_started: bool,
    copied: Option<TrackInfo>,
    pub video_units: u64,
    pub audio_units: u64,
    end_ns: i64,
}

/// Units kept per stream before the older head is written regardless.
const WINDOW: usize = 600;

pub fn mkv_options() -> MkvOptions {
    MkvOptions { writing_app: format!("StripHelper {}", env!("CARGO_PKG_VERSION")), ..MkvOptions::default() }
}

impl AvWriter {
    /// `video`: codec and size of the encoded video (None: audio only).
    /// `audio_asc`: AudioSpecificConfig of the AAC track (None: no audio).
    pub fn new(path: &Path, video: Option<(VCodec, u32, u32)>, audio_asc: Option<Vec<u8>>) -> Self {
        AvWriter {
            path: path.to_path_buf(),
            opts: mkv_options(),
            video,
            audio_asc,
            sink: None,
            vq: VecDeque::new(),
            aq: VecDeque::new(),
            v_track: 1,
            a_track: if video.is_some() { 2 } else { 1 },
            video_started: false,
            copied: None,
            video_units: 0,
            audio_units: 0,
            end_ns: 0,
        }
    }

    pub fn bytes_written(&self) -> u64 {
        self.sink.as_ref().map(|s| s.bytes_written()).unwrap_or(0)
    }

    /// Output whose video is copied from `track` (its CodecPrivate is kept).
    pub fn copying_video(path: &Path, track: &TrackInfo, audio_asc: Option<Vec<u8>>) -> Self {
        let codec = if track.codec == Codec::Hevc { VCodec::Hevc } else { VCodec::H264 };
        let mut w = AvWriter::new(path, Some((codec, track.width.unwrap_or(0), track.height.unwrap_or(0))), audio_asc);
        w.copied = Some(track.clone());
        w
    }

    fn open(&mut self, first_key: Option<&[u8]>) -> Result<(), String> {
        let mut tracks = Vec::new();
        if let Some(t) = self.copied.as_ref().filter(|t| t.codec_private.is_some()) {
            let mut t = t.clone();
            t.id = 1;
            tracks.push(t);
        } else if let Some((codec, w, h)) = self.video {
            let rec = first_key.and_then(|k| sm_media::codec::config_from_annexb(codec.media(), k)).ok_or("encoded video has no parameter sets")?;
            tracks.push(TrackInfo {
                id: 1,
                kind: TrackKind::Video,
                codec: codec.media(),
                timescale: 1_000_000_000,
                width: Some(w),
                height: Some(h),
                sample_rate: None,
                channels: None,
                codec_private: Some(Bytes::from(rec.record)),
            });
        }
        if let Some(asc) = &self.audio_asc {
            let (sr, ch) = crate::audio::parse_asc(asc).unwrap_or((crate::audio::OUT_RATE, 2));
            tracks.push(TrackInfo {
                id: 2,
                kind: TrackKind::Audio,
                codec: Codec::Aac,
                timescale: 1_000_000_000,
                width: None,
                height: None,
                sample_rate: Some(sr),
                channels: Some(ch as u8),
                codec_private: Some(Bytes::from(asc.clone())),
            });
        }
        if tracks.is_empty() {
            return Err("nothing to write".into());
        }
        let s = sm_media::sink::create(sm_media::OutputFormat::Matroska, &self.path, &tracks, &self.opts).map_err(|e| format!("create {}: {e}", self.path.display()))?;
        self.sink = Some(s);
        Ok(())
    }

    pub fn video(&mut self, pts_ns: i64, dur_ns: i64, key: bool, data: Vec<u8>) -> Result<(), String> {
        if self.video.is_none() || data.is_empty() {
            return Ok(());
        }
        if !self.video_started {
            if !key {
                return Ok(());
            }
            self.video_started = true;
            self.open(Some(&data))?;
        }
        self.vq.push_back(Unit { pts: pts_ns, dur: Some(dur_ns), key, data });
        self.drain(false)
    }

    pub fn audio(&mut self, pts_ns: i64, dur_ns: i64, data: Vec<u8>) -> Result<(), String> {
        if self.audio_asc.is_none() || data.is_empty() {
            return Ok(());
        }
        if self.video.is_none() && self.sink.is_none() {
            self.open(None)?;
        }
        self.aq.push_back(Unit { pts: pts_ns, dur: Some(dur_ns), key: true, data });
        self.drain(false)
    }

    fn write_unit(&mut self, video: bool) -> Result<(), String> {
        let u = if video { self.vq.pop_front() } else { self.aq.pop_front() };
        let Some(u) = u else { return Ok(()) };
        let track = if video { self.v_track } else { self.a_track };
        let Some(s) = self.sink.as_mut() else { return Ok(()) };
        s.write(track, u.pts, u.pts, u.dur, u.key, &u.data).map_err(|e| format!("write {}: {e}", self.path.display()))?;
        self.end_ns = self.end_ns.max(u.pts + u.dur.unwrap_or(0));
        if video {
            self.video_units += 1;
        } else {
            self.audio_units += 1;
        }
        Ok(())
    }

    fn drain(&mut self, all: bool) -> Result<(), String> {
        if self.sink.is_none() {
            // Audio before the first video keyframe waits (bounded).
            if self.aq.len() > WINDOW * 20 {
                self.aq.pop_front();
            }
            return Ok(());
        }
        loop {
            let pick = match (self.vq.front(), self.aq.front()) {
                (Some(v), Some(a)) => Some(v.pts <= a.pts),
                (Some(_), None) if all || self.audio_asc.is_none() || self.vq.len() > WINDOW => Some(true),
                (None, Some(_)) if all || self.video.is_none() || self.aq.len() > WINDOW => Some(false),
                _ => None,
            };
            match pick {
                Some(v) => self.write_unit(v)?,
                None => return Ok(()),
            }
        }
    }

    /// Write everything and close. Returns (bytes, duration seconds).
    pub fn finish(mut self) -> Result<(u64, f64), String> {
        if self.sink.is_none() {
            if self.video.is_some() {
                return Err("no video frame was encoded".into());
            }
            self.open(None)?;
        }
        self.drain(true)?;
        let s = self.sink.take().ok_or("output not open")?;
        let f = s.finish().map_err(|e| format!("finish {}: {e}", self.path.display()))?;
        Ok((f.bytes, (f.duration_ms as f64 / 1000.0).max(self.end_ns as f64 / 1e9)))
    }
}
