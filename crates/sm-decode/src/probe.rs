//! Media probing without ffprobe: container, duration, streams, tags,
//! attachments. The field names follow ffprobe's JSON so callers can map
//! their existing structures one to one.

use crate::container::{self, Demuxer};
use crate::error::Result;
use std::path::Path;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamProbe {
    /// ffprobe stream index: tracks in file order, then attachments.
    pub index: usize,
    /// "video", "audio", "subtitle" or "attachment".
    pub codec_type: String,
    /// ffprobe codec name ("h264", "hevc", "aac", "mjpeg", ...).
    pub codec_name: String,
    pub width: u32,
    pub height: u32,
    /// Average frame rate (0 when unknown).
    pub fps: f64,
    pub sample_rate: u32,
    pub channels: u32,
    /// Cover art (an image attachment / `covr`).
    pub attached_pic: bool,
    /// Tag keys as stored (case kept).
    pub tags: Vec<(String, String)>,
    pub stereo3d: bool,
    pub spherical: bool,
    /// Display rotation in degrees (ffprobe's displaymatrix rotation).
    pub rotation: i32,
    /// Track id for [`crate::FrameGrabber`] (None for attachments).
    pub track_id: Option<u32>,
}

impl StreamProbe {
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaProbe {
    pub format_name: String,
    /// Container duration in seconds; `None` when the header has none
    /// (a recording that is still being written).
    pub duration: Option<f64>,
    /// When `duration` is `None`: the last timestamp found near the end of
    /// the file, relative to `start_time`.
    pub scanned_duration: Option<f64>,
    pub start_time: Option<f64>,
    pub size: u64,
    /// Overall bit rate from size and duration (0 when unknown).
    pub bit_rate: u64,
    /// Container tags.
    pub tags: Vec<(String, String)>,
    pub streams: Vec<StreamProbe>,
    /// The file has a seek index (Cues / sample tables).
    pub indexed: bool,
}

impl MediaProbe {
    /// First real (non cover-art) video stream.
    pub fn video(&self) -> Option<&StreamProbe> {
        self.streams.iter().find(|s| s.codec_type == "video" && !s.attached_pic)
    }
    pub fn audio(&self) -> Option<&StreamProbe> {
        self.streams.iter().find(|s| s.codec_type == "audio")
    }
    pub fn cover(&self) -> Option<&StreamProbe> {
        self.streams.iter().find(|s| s.attached_pic)
    }
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }
    /// The header duration, else the scanned one.
    pub fn best_duration(&self) -> Option<f64> {
        self.duration.or(self.scanned_duration)
    }
}

/// Probe `path` natively. [`crate::Error::Unsupported`] for containers this
/// crate does not read (the caller may then ask ffprobe).
pub fn probe(path: &Path) -> Result<MediaProbe> {
    crate::error::guard(|| {
        let size = std::fs::metadata(path)?.len();
        let mut demux = container::open(path)?;
        Ok(build(demux.as_mut(), size))
    })
}

pub(crate) fn build(demux: &mut dyn Demuxer, size: u64) -> MediaProbe {
    let info = demux.info().clone();
    let mut p = MediaProbe { format_name: info.format_name.clone(), duration: info.duration, size, tags: info.tags.clone(), indexed: info.indexed, ..Default::default() };
    let mut start: Option<f64> = None;
    for e in &info.extra {
        let t = &e.track;
        let is_track = e.codec_type != "subtitle";
        let first = if is_track { demux.first_pts(t.id).map(|pts| pts as f64 / t.timescale.max(1) as f64) } else { None };
        if let Some(f) = first {
            start = Some(start.map_or(f, |s: f64| s.min(f)));
        }
        let mut tags = e.tags.clone();
        if !e.name.is_empty() && !tags.iter().any(|(k, _)| k.eq_ignore_ascii_case("title")) {
            tags.push(("title".into(), e.name.clone()));
        }
        if !e.language.is_empty() && !tags.iter().any(|(k, _)| k.eq_ignore_ascii_case("language")) {
            tags.push(("language".into(), e.language.clone()));
        }
        let mut fps = e.fps.unwrap_or(0.0);
        if e.codec_type == "video" && fps <= 0.0 {
            fps = estimate_fps(demux, t.id, t.timescale).unwrap_or(0.0);
        }
        p.streams.push(StreamProbe {
            index: p.streams.len(),
            codec_type: e.codec_type.to_string(),
            codec_name: e.codec_name.clone(),
            width: t.width.unwrap_or(0),
            height: t.height.unwrap_or(0),
            fps,
            sample_rate: t.sample_rate.unwrap_or(0),
            channels: t.channels.unwrap_or(0) as u32,
            attached_pic: false,
            tags,
            stereo3d: e.stereo_mode.is_some_and(|m| m != 0),
            spherical: e.projection_type.is_some_and(|m| m != 0),
            rotation: e.rotation,
            track_id: is_track.then_some(t.id),
        });
    }
    for a in &info.attachments {
        let mime = a.mime.to_ascii_lowercase();
        let image = mime.starts_with("image/");
        let codec_name = match mime.as_str() {
            "image/jpeg" | "image/jpg" => "mjpeg",
            "image/png" => "png",
            "image/bmp" => "bmp",
            "image/webp" => "webp",
            "image/gif" => "gif",
            m if m.contains("font") || m.contains("truetype") => "ttf",
            _ => "none",
        };
        let mut tags = vec![("filename".to_string(), a.name.clone()), ("mimetype".to_string(), a.mime.clone())];
        if !a.description.is_empty() {
            tags.push(("title".into(), a.description.clone()));
        }
        p.streams.push(StreamProbe {
            index: p.streams.len(),
            codec_type: if image { "video".into() } else { "attachment".into() },
            codec_name: codec_name.into(),
            attached_pic: image,
            tags,
            ..Default::default()
        });
    }
    p.start_time = start;
    if p.duration.is_none() {
        p.scanned_duration = demux.scan_end_time().map(|end| (end - start.unwrap_or(0.0)).max(0.0)).filter(|d| *d > 0.0);
    }
    if let Some(d) = p.best_duration().filter(|d| *d > 0.0) {
        p.bit_rate = (size as f64 * 8.0 / d) as u64;
    }
    p
}

/// Median frame interval over the first video packets.
fn estimate_fps(demux: &mut dyn Demuxer, track: u32, timescale: u32) -> Option<f64> {
    demux.set_filter(Some(track));
    demux.seek(track, 0).ok()?;
    let mut pts = Vec::new();
    while pts.len() < 120 {
        match demux.next_packet() {
            Ok(Some(p)) => pts.push(p.pts),
            _ => break,
        }
    }
    demux.set_filter(None);
    let _ = demux.seek(track, 0);
    pts.sort_unstable();
    let mut deltas: Vec<i64> = pts.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 0).collect();
    if deltas.len() < 4 {
        return None;
    }
    deltas.sort_unstable();
    let median = deltas[deltas.len() / 2] as f64 / timescale.max(1) as f64;
    // Millisecond timestamps make 29.97 look like 33/34 ms: round to common rates.
    let fps = 1.0 / median;
    let common = [23.976, 24.0, 25.0, 29.97, 30.0, 48.0, 50.0, 59.94, 60.0, 15.0, 12.0, 10.0];
    Some(common.iter().copied().find(|c| (c - fps).abs() / c < 0.02).unwrap_or((fps * 100.0).round() / 100.0))
}
