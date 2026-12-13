//! Shared run context, errors and native media probing.
//!
//! Probing reads the container with `sm-media`'s readers (Matroska, MP4,
//! MPEG-TS); nothing is spawned. The numbers mirror what the pipeline used
//! to read from `ffprobe`: container duration, first video / audio stream
//! signature, packet timestamps.

use crate::enc::Caps;
use sm_media::{Codec, MediaReader, TrackKind};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

// ── Errors ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub enum PipeError {
    /// The user hit Stop. Never treated as a normal failure.
    Stop,
    /// A pipeline stage failed (`PipelineError` in the original).
    Pipeline { folder: PathBuf, stage: String, detail: String },
    /// Any other failure (filesystem etc.).
    Other(String),
}

impl PipeError {
    pub fn pipeline(folder: &Path, stage: &str, detail: impl Into<String>) -> Self {
        PipeError::Pipeline { folder: folder.to_path_buf(), stage: stage.to_string(), detail: detail.into() }
    }
    pub fn is_pipeline(&self) -> bool {
        matches!(self, PipeError::Pipeline { .. })
    }
    /// The `detail` of a pipeline error (empty otherwise).
    pub fn detail(&self) -> &str {
        match self {
            PipeError::Pipeline { detail, .. } => detail,
            PipeError::Other(s) => s,
            PipeError::Stop => "",
        }
    }
}

impl fmt::Display for PipeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PipeError::Stop => write!(f, "Processing stopped by user"),
            PipeError::Pipeline { stage, detail, .. } => write!(f, "{stage}: {detail}"),
            PipeError::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for PipeError {}

impl From<std::io::Error> for PipeError {
    fn from(e: std::io::Error) -> Self {
        PipeError::Other(e.to_string())
    }
}

pub type PResult<T> = Result<T, PipeError>;

/// Truncate to at most `n` bytes on a char boundary (`substr(0, n)`).
pub fn head(s: &str, n: usize) -> &str {
    if s.len() <= n {
        return s;
    }
    let mut end = n;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

// ── Callback types ──────────────────────────────────────────────────────────

pub type NoteCb<'a> = &'a (dyn Fn(&str) + Sync);
/// `(stage, src_size, out_size, src_dur, out_dur, info)`
pub type MetricCb<'a> = &'a (dyn Fn(&str, i64, i64, f64, f64, &str) + Sync);
/// `(pct, eta_secs, written, target)`
pub type GuiCb<'a> = &'a (dyn Fn(f32, f32, i64, i64) + Sync);

// ── Probe data ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeSig {
    pub has_v: bool,
    pub has_a: bool,
    pub v_codec: String,
    /// `yuv420p`, or `yuvj420p` when the stream signals full range.
    pub v_pix: String,
    pub a_codec: String,
    pub v_w: i32,
    pub v_h: i32,
    pub a_sr: i32,
    pub a_ch: i32,
    pub v_fps: f64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamInfo {
    pub codec_type: String,
    pub duration: f64,
}

/// Everything the pipeline needs to know about one file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ProbeInfo {
    pub nb_streams: usize,
    pub format_duration: f64,
    pub streams: Vec<StreamInfo>,
    pub sig: ProbeSig,
}

impl ProbeInfo {
    pub fn ok(&self) -> bool {
        self.nb_streams > 0
    }

    /// Container duration, else the first stream that has one.
    pub fn duration(&self) -> f64 {
        if self.format_duration > 0.0 {
            return self.format_duration;
        }
        self.streams.iter().map(|s| s.duration).find(|d| *d > 0.0).unwrap_or(0.0)
    }

    /// Duration of stream `sel` (`"v:0"`, `"a:0"`), falling back to the
    /// container duration when the stream exists but carries none.
    pub fn stream_duration(&self, sel: &str) -> f64 {
        let ty = match sel.chars().next() {
            Some('v') | Some('V') => "video",
            Some('a') | Some('A') => "audio",
            _ => return 0.0,
        };
        let idx: usize = sel.split(':').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
        match self.streams.iter().filter(|s| s.codec_type == ty).nth(idx) {
            Some(st) if st.duration > 0.0 => st.duration,
            Some(_) => self.format_duration.max(0.0),
            None => 0.0,
        }
    }

    /// Container duration, else max of v:0 / a:0.
    pub fn best_duration(&self) -> f64 {
        let d = self.duration();
        if d > 0.0 {
            return d;
        }
        d.max(self.stream_duration("v:0")).max(self.stream_duration("a:0"))
    }
}

/// Largest absolute gap between consecutive timestamps of one sample window.
pub fn max_pts_jump(pts: &[f64]) -> f64 {
    pts.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f64::max)
}

/// The 20 evenly spaced sample points used for the PTS-jump scan.
pub fn pts_sample_points(duration: f64) -> Vec<f64> {
    const NUM_SAMPLES: usize = 20;
    if duration <= 0.0 {
        return Vec::new();
    }
    let interval = duration / (NUM_SAMPLES as f64 + 1.0);
    (0..NUM_SAMPLES).map(|i| (i as f64 + 1.0) * interval).collect()
}

/// Frame rate from presentation timestamps (seconds): the median step,
/// which ignores single dropped frames and B-frame reordering.
pub fn fps_from_pts(pts: &[f64]) -> f64 {
    let mut sorted: Vec<f64> = pts.iter().copied().filter(|t| t.is_finite()).collect();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mut steps: Vec<f64> = sorted.windows(2).map(|w| w[1] - w[0]).filter(|d| *d > 1e-4 && *d < 1.0).collect();
    if steps.is_empty() {
        return 0.0;
    }
    steps.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = steps[steps.len() / 2];
    if mid > 0.0 {
        1.0 / mid
    } else {
        0.0
    }
}

pub fn codec_name(c: Codec) -> &'static str {
    match c {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Aac => "aac",
        Codec::Mp3 => "mp3",
        Codec::Opus => "opus",
        Codec::Unknown => "unknown",
    }
}

/// Does the H.264 / HEVC configuration signal full-range (JPEG) levels?
fn full_range(codec: Codec, record: Option<&[u8]>) -> bool {
    let Some(rec) = record else { return false };
    if codec != Codec::H264 {
        return false;
    }
    sm_decode::params::parse_avcc(rec)
        .map(|cfg| {
            cfg.parameter_sets
                .iter()
                .filter(|ps| ps.first().is_some_and(|b| b & 0x1F == 7))
                .filter_map(|ps| sm_decode::params::parse_h264_sps(ps))
                .any(|s| s.color.is_some_and(|c| c.full_range))
        })
        .unwrap_or(false)
}

/// Open a media file, never panicking on damaged input.
pub fn open_reader(path: &Path) -> Option<Box<dyn MediaReader>> {
    std::panic::catch_unwind(|| sm_media::open_file(path).ok()).ok().flatten()
}

/// Read packets, swallowing errors and decoder panics (damaged data ends
/// the read like an EOF).
pub fn next_packet(r: &mut dyn MediaReader) -> Option<sm_media::Packet> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.next_packet())) {
        Ok(Ok(p)) => p,
        _ => None,
    }
}

/// Files up to this size get a full packet scan when the container has no
/// duration (cheap, and exact for short or truncated recordings).
const SCAN_DURATION_MAX_BYTES: u64 = 256 << 20;

/// Native replacement for `ffprobe -show_format -show_streams`.
pub fn probe_file(path: &Path) -> Option<ProbeInfo> {
    let mut r = open_reader(path)?;
    let tracks = r.tracks().to_vec();
    if tracks.is_empty() {
        return None;
    }
    let mut info = ProbeInfo { nb_streams: tracks.len(), ..Default::default() };
    if let Some(ns) = r.duration_ns().filter(|d| *d > 0) {
        info.format_duration = ns as f64 / 1e9;
    }
    let video = tracks.iter().find(|t| t.kind == TrackKind::Video);
    let audio = tracks.iter().find(|t| t.kind == TrackKind::Audio);
    if let Some(v) = video {
        info.sig.has_v = true;
        info.sig.v_codec = codec_name(v.codec).into();
        info.sig.v_w = v.width.unwrap_or(0) as i32;
        info.sig.v_h = v.height.unwrap_or(0) as i32;
        info.sig.v_pix = if full_range(v.codec, v.codec_private.as_deref()) { "yuvj420p" } else { "yuv420p" }.into();
    }
    if let Some(a) = audio {
        info.sig.has_a = true;
        info.sig.a_codec = codec_name(a.codec).into();
        info.sig.a_sr = a.sample_rate.unwrap_or(0) as i32;
        info.sig.a_ch = a.channels.unwrap_or(0) as i32;
    }
    // Frame rate (and dimensions the container left out) from the first packets.
    let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let scan_all = info.format_duration <= 0.0 && size <= SCAN_DURATION_MAX_BYTES;
    let mut vpts = Vec::new();
    let mut first: Option<f64> = None;
    let mut last: f64 = 0.0;
    let mut n = 0usize;
    while let Some(p) = next_packet(r.as_mut()) {
        n += 1;
        let Some(t) = tracks.iter().find(|t| t.id == p.track) else { continue };
        let ts = p.pts as f64 / t.timescale.max(1) as f64;
        first = Some(first.map_or(ts, |f: f64| f.min(ts)));
        last = last.max(ts + p.duration.unwrap_or(0) as f64 / t.timescale.max(1) as f64);
        if Some(t.id) == video.map(|v| v.id) && vpts.len() < 240 {
            vpts.push(ts);
            if info.sig.v_w == 0 && p.keyframe {
                if let Some(cfg) = sm_media::codec::config_from_annexb(t.codec, &p.data) {
                    info.sig.v_w = cfg.width as i32;
                    info.sig.v_h = cfg.height as i32;
                }
            }
        }
        if !scan_all && (vpts.len() >= 240 || (video.is_none() && n > 64) || n > 20_000) {
            break;
        }
    }
    info.sig.v_fps = fps_from_pts(&vpts);
    if scan_all {
        if let Some(f) = first {
            info.format_duration = (last - f).max(0.0);
        }
    }
    for t in &tracks {
        info.streams.push(StreamInfo {
            codec_type: if t.kind == TrackKind::Video { "video" } else { "audio" }.into(),
            duration: 0.0,
        });
    }
    Some(info)
}

/// Highest packet end time across all streams, relative to the first
/// packet (reads every packet: slow, but exact for truncated files).
pub fn last_packet_time(path: &Path, stop: &AtomicBool) -> f64 {
    let Some(mut r) = open_reader(path) else { return 0.0 };
    let tracks = r.tracks().to_vec();
    let mut first: Option<f64> = None;
    let mut last = 0.0f64;
    let mut n = 0u64;
    while let Some(p) = next_packet(r.as_mut()) {
        n += 1;
        if n % 4096 == 0 && stop.load(Ordering::Relaxed) {
            break;
        }
        let Some(t) = tracks.iter().find(|t| t.id == p.track) else { continue };
        let ts = p.pts as f64 / t.timescale.max(1) as f64;
        first = Some(first.map_or(ts, |f: f64| f.min(ts)));
        last = last.max(ts);
    }
    first.map(|f| (last - f).max(0.0)).unwrap_or(0.0)
}

/// Largest PTS gap between consecutive video packets, sampled in 20
/// windows of 100 packets spread evenly through the file.
pub fn max_video_pts_jump(path: &Path, stop: &AtomicBool) -> f64 {
    let Some(info) = probe_file(path) else { return 0.0 };
    if !info.sig.has_v || info.format_duration <= 0.0 {
        return 0.0;
    }
    let Some(mut r) = open_reader(path) else { return 0.0 };
    let Some(v) = r.tracks().iter().find(|t| t.kind == TrackKind::Video).cloned() else { return 0.0 };
    let ts = v.timescale.max(1) as f64;
    // Seek targets are relative to the first timestamp of the file.
    let origin = {
        let mut o = None;
        for _ in 0..64 {
            match next_packet(r.as_mut()) {
                Some(p) if p.track == v.id => {
                    o = Some(p.pts as f64 / ts);
                    break;
                }
                Some(_) => {}
                None => break,
            }
        }
        o.unwrap_or(0.0)
    };
    let mut max_jump = 0.0f64;
    for t in pts_sample_points(info.format_duration) {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| r.seek(((origin + t) * 1e9) as i64)));
        if !matches!(ok, Ok(Ok(()))) {
            continue;
        }
        let mut pts = Vec::with_capacity(100);
        let mut read = 0;
        while pts.len() < 100 && read < 4000 {
            read += 1;
            match next_packet(r.as_mut()) {
                Some(p) if p.track == v.id => pts.push(p.pts as f64 / ts),
                Some(_) => {}
                None => break,
            }
        }
        // A seek lands at or before the target; only gaps inside the window count.
        max_jump = max_jump.max(max_pts_jump(&pts));
    }
    max_jump
}

// ── Run context ─────────────────────────────────────────────────────────────

/// Shared per-engine state: the global stop flag and the cached encoder
/// capabilities of this machine.
pub struct Ctx {
    stop: AtomicBool,
    caps: OnceLock<Caps>,
}

impl Default for Ctx {
    fn default() -> Self {
        Self::new()
    }
}

impl Ctx {
    pub fn new() -> Self {
        Ctx { stop: AtomicBool::new(false), caps: OnceLock::new() }
    }

    pub fn stop_requested(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    pub fn stop_flag(&self) -> &AtomicBool {
        &self.stop
    }

    /// Set the stop flag; every running operation polls it and unwinds.
    pub fn request_stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    pub fn reset_stop(&self) {
        self.stop.store(false, Ordering::SeqCst);
    }

    pub fn check(&self) -> PResult<()> {
        if self.stop_requested() {
            Err(PipeError::Stop)
        } else {
            Ok(())
        }
    }

    /// Encoders available on this machine (probed once).
    pub fn caps(&self) -> &Caps {
        self.caps.get_or_init(Caps::detect)
    }

    fn full_path(fp: &Path, cwd: &Path) -> PathBuf {
        if fp.is_absolute() || cwd.as_os_str().is_empty() {
            fp.to_path_buf()
        } else {
            cwd.join(fp.file_name().unwrap_or(fp.as_os_str()))
        }
    }

    pub fn probe(&self, fp: &Path, cwd: &Path) -> Option<ProbeInfo> {
        probe_file(&Self::full_path(fp, cwd))
    }

    pub fn probe_ok(&self, fp: &Path, cwd: &Path) -> bool {
        self.probe(fp, cwd).is_some_and(|p| p.ok())
    }

    pub fn best_duration(&self, fp: &Path, cwd: &Path) -> f64 {
        self.probe(fp, cwd).map(|p| p.best_duration()).unwrap_or(0.0)
    }

    pub fn probe_signature(&self, fp: &Path, cwd: &Path) -> ProbeSig {
        self.probe(fp, cwd).map(|p| p.sig).unwrap_or_default()
    }

    pub fn last_packet_pts(&self, fp: &Path, cwd: &Path) -> f64 {
        last_packet_time(&Self::full_path(fp, cwd), &self.stop)
    }

    pub fn detect_max_pts_jump(&self, fp: &Path, cwd: &Path) -> f64 {
        max_video_pts_jump(&Self::full_path(fp, cwd), &self.stop)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testmedia;

    #[test]
    fn probe_info_helpers() {
        let mut p = ProbeInfo {
            nb_streams: 3,
            format_duration: 13.25,
            streams: vec![
                StreamInfo { codec_type: "video".into(), duration: 12.5 },
                StreamInfo { codec_type: "audio".into(), duration: 0.0 },
                StreamInfo { codec_type: "audio".into(), duration: 11.0 },
            ],
            sig: ProbeSig::default(),
        };
        assert!(p.ok());
        assert_eq!(p.duration(), 13.25);
        assert_eq!(p.stream_duration("v:0"), 12.5);
        assert_eq!(p.stream_duration("a:0"), 13.25); // falls back to container
        assert_eq!(p.stream_duration("a:1"), 11.0);
        assert_eq!(p.stream_duration("a:5"), 0.0);
        assert_eq!(p.stream_duration("s:0"), 0.0);
        p.format_duration = 0.0;
        assert_eq!(p.duration(), 12.5);
        assert_eq!(p.best_duration(), 12.5);
        assert!(!ProbeInfo::default().ok());
        assert_eq!(ProbeInfo::default().best_duration(), 0.0);
    }

    #[test]
    fn pts_jump_math() {
        assert_eq!(max_pts_jump(&[]), 0.0);
        assert_eq!(max_pts_jump(&[1.0]), 0.0);
        let j = max_pts_jump(&[0.0, 0.04, 0.08, 5.08, 5.04]);
        assert!((j - 5.0).abs() < 1e-9);
    }

    #[test]
    fn sample_points() {
        let p = pts_sample_points(210.0);
        assert_eq!(p.len(), 20);
        assert!((p[0] - 10.0).abs() < 1e-9);
        assert!((p[19] - 200.0).abs() < 1e-9);
        assert!(pts_sample_points(0.0).is_empty());
    }

    #[test]
    fn fps_estimate() {
        let pts: Vec<f64> = (0..60).map(|i| i as f64 / 30.0).collect();
        assert!((fps_from_pts(&pts) - 30.0).abs() < 0.01);
        // B-frame order and one dropped frame do not change the median
        let mut p2 = vec![0.0, 0.08, 0.04, 0.12, 0.16, 0.24, 0.28, 0.32];
        p2.push(0.36);
        assert!((fps_from_pts(&p2) - 25.0).abs() < 0.01);
        assert_eq!(fps_from_pts(&[]), 0.0);
    }

    #[test]
    fn head_respects_char_boundaries() {
        assert_eq!(head("hello", 10), "hello");
        assert_eq!(head("hello", 2), "he");
        assert_eq!(head("h\u{e9}llo", 2), "h");
    }

    #[test]
    fn error_display() {
        let e = PipeError::pipeline(Path::new("x"), "remux", "boom");
        assert_eq!(e.to_string(), "remux: boom");
        assert!(e.is_pipeline());
        assert_eq!(e.detail(), "boom");
        assert_eq!(PipeError::Stop.to_string(), "Processing stopped by user");
        assert!(!PipeError::Stop.is_pipeline());
    }

    #[test]
    fn native_probe_of_written_file() {
        let d = testmedia::dir("probe");
        let f = d.join("clip.mkv");
        testmedia::write_mkv(&f, 2.0, 30, true);
        let ctx = Ctx::new();
        let p = ctx.probe(&f, Path::new("")).expect("probe");
        assert!(p.ok() && p.sig.has_v && p.sig.has_a);
        assert_eq!((p.sig.v_w, p.sig.v_h, p.sig.v_codec.as_str()), (64, 48, "h264"));
        assert_eq!((p.sig.a_sr, p.sig.a_ch, p.sig.a_codec.as_str()), (48000, 2, "aac"));
        assert!((p.sig.v_fps - 30.0).abs() < 0.5, "{}", p.sig.v_fps);
        assert!((p.best_duration() - 2.0).abs() < 0.1, "{}", p.best_duration());
        assert!((ctx.last_packet_pts(&f, Path::new("")) - 2.0).abs() < 0.1);
        assert!(ctx.detect_max_pts_jump(&f, Path::new("")) < 0.1);
        // garbage and missing files are "unprobeable", never a panic
        std::fs::write(d.join("junk.mkv"), b"\x1a\x45\xdf\xa3garbage").unwrap();
        assert!(!ctx.probe_ok(&d.join("junk.mkv"), Path::new("")));
        assert!(!ctx.probe_ok(&d.join("missing.mkv"), Path::new("")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn stop_flag() {
        let c = Ctx::new();
        assert!(c.check().is_ok());
        c.request_stop();
        assert_eq!(c.check(), Err(PipeError::Stop));
        c.reset_stop();
        assert!(!c.stop_requested());
    }
}
