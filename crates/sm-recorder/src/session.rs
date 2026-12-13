//! The muxer of one recording piece, in-process: segment bytes ->
//! [`sm_media::Remuxer`] (stream copy into Matroska, fragmented MP4 or
//! MPEG-TS) on a worker thread, plus a tap thread that decodes the same
//! bytes for the preview tiles and the live audio sink.
//!
//! The worker never waits for the tap: when the tap cannot keep up it is
//! switched off for the rest of the piece and the recording goes on.

use crate::recorder::AudioSink;
use bytes::Bytes;
use parking_lot::Mutex;
use sm_core::config::AppConfig;
use sm_core::{ContainerFormat, PreviewFrame, VrConfig, VrProjection, VrStereoMode};
use sm_media::{OutputFormat, RemuxError, RemuxOptions, Remuxer};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Live preview settings (tiles): frames are decoded from the recorded
/// stream and delivered as JPEG + RGBA.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewOptions {
    pub enabled: bool,
    /// Frame width in pixels (never upscaled).
    pub width: u32,
    /// Upper bound of delivered frames per second.
    pub fps: f32,
    /// 1..=100.
    pub jpeg_quality: u8,
    /// Decode keyframes only. Costs almost no CPU, but the frame rate is
    /// then limited by the stream's GOP length (typically one frame every
    /// 1-2 s).
    pub keyframes_only: bool,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self { enabled: true, width: 480, fps: 2.0, jpeg_quality: 80, keyframes_only: true }
    }
}

/// What a probe found in a media file (see [`crate::thumbnail::media_info`]).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaInfo {
    /// Seconds; `None` when the container has no duration (not finalized).
    pub duration: Option<f64>,
    pub start_time: Option<f64>,
    pub width: u32,
    pub height: u32,
    pub video_codec: String,
    pub audio_codec: String,
    pub fps: f32,
    pub has_video: bool,
    pub has_audio: bool,
    pub has_cover: bool,
    /// Rotation from display matrix side data, degrees.
    pub rotation: i32,
    /// Container-level metadata (upper-cased keys).
    pub tags: Vec<(String, String)>,
    pub format: String,
}

impl MediaInfo {
    /// Size as displayed (after rotation).
    pub fn display_size(&self) -> (u32, u32) {
        if (self.rotation.abs() % 180) == 90 {
            (self.height, self.width)
        } else {
            (self.width, self.height)
        }
    }
    pub fn tag(&self, key: &str) -> Option<&str> {
        self.tags.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }
}

/// Container of an output path, by extension (default: the configured one).
pub fn container_for(path: &Path, default: ContainerFormat) -> ContainerFormat {
    match OutputFormat::from_path(path) {
        Some(OutputFormat::Matroska) => ContainerFormat::Mkv,
        Some(OutputFormat::Mp4) => ContainerFormat::Mp4,
        Some(OutputFormat::MpegTs) => ContainerFormat::Ts,
        None => default,
    }
}

pub fn output_format(c: ContainerFormat) -> OutputFormat {
    match c {
        ContainerFormat::Mkv => OutputFormat::Matroska,
        ContainerFormat::Mp4 => OutputFormat::Mp4,
        ContainerFormat::Ts => OutputFormat::MpegTs,
    }
}

/// Who and what a recording is: written into the file as metadata.
#[derive(Debug, Clone, Default)]
pub struct RecordingMeta {
    pub model: String,
    pub site: String,
    /// The model's page; left out of the file in incognito mode.
    pub url: String,
    /// Recording start, Unix time in ns.
    pub started_unix_ns: i64,
}

impl RecordingMeta {
    pub fn of(site: &dyn sm_core::site::SitePlugin, cfg: &AppConfig) -> Self {
        let info = site.info();
        RecordingMeta {
            model: site.username(),
            site: info.name.to_string(),
            url: if cfg.incognito_mode { String::new() } else { site.website_url() },
            started_unix_ns: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(0),
        }
    }

    /// `2026-12-14 21:05:33` (UTC) of the start.
    fn started_text(&self) -> String {
        let secs = self.started_unix_ns.div_euclid(1_000_000_000);
        let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
        // civil-from-days (Howard Hinnant)
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
        format!("{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
    }
}

/// Writer settings of a recording: container, writing app, title, date,
/// model/site tags, VR metadata (tags, StereoMode and Projection).
pub fn remux_options(cfg: &AppConfig, vr: &VrConfig, output: &Path, meta: Option<&RecordingMeta>) -> RemuxOptions {
    let mut o = RemuxOptions { format: output_format(container_for(output, cfg.container)), ..Default::default() };
    o.mkv.writing_app = format!("StreaMonitor {}", env!("CARGO_PKG_VERSION"));
    if let Some(m) = meta.filter(|m| !m.model.is_empty()) {
        let when = m.started_text();
        let title = format!("{} [{}] {}", m.model, m.site, when);
        o.mkv.title = Some(title.clone());
        o.mkv.date_utc_unix_ns = Some(m.started_unix_ns);
        o.mkv.video_name = Some(format!("{} ({})", m.model, m.site));
        o.mkv.audio_name = Some(format!("{} ({})", m.model, m.site));
        let mut tag = |k: &str, v: &str| o.mkv.tags.push((k.to_string(), v.to_string()));
        tag("TITLE", &title);
        tag("ARTIST", &m.model);
        tag("SITE", &m.site);
        tag("DATE_RECORDED", &format!("{}Z", when.replace(' ', "T")));
        tag("ENCODER", &format!("StreaMonitor {}", env!("CARGO_PKG_VERSION")));
        if !m.url.is_empty() {
            tag("URL", &m.url);
        }
    }
    if vr.embed_metadata && vr.is_vr() {
        o.mkv.projection = match vr.projection {
            VrProjection::Equirect360 => Some(sm_media::mkv::Projection::equirect(360)),
            VrProjection::Equirect180 => Some(sm_media::mkv::Projection::equirect(180)),
            VrProjection::Cubemap => Some(sm_media::mkv::Projection::cubemap()),
            // no standard Matroska projection: the tags carry it
            VrProjection::Fisheye180 | VrProjection::Eac | VrProjection::None => None,
        };
        let (mapping, projection) = match vr.projection {
            VrProjection::Equirect360 => ("equirectangular", "equirectangular"),
            VrProjection::Equirect180 => ("equirectangular_180", "equirectangular_180"),
            VrProjection::Fisheye180 => ("fisheye", "fisheye"),
            VrProjection::Cubemap => ("cubemap", "cubemap"),
            VrProjection::Eac => ("equi-angular-cubemap", "equi_angular_cubemap"),
            VrProjection::None => ("", ""),
        };
        let mut tag = |k: &str, v: &str| o.mkv.tags.push((k.to_ascii_uppercase(), v.to_string()));
        tag("spherical", "true");
        tag("spherical_mapping_type", mapping);
        tag("projection", projection);
        match vr.stereo_mode {
            VrStereoMode::SideBySide => {
                tag("stereo_mode", "left_right");
                tag("stereo3d", "side_by_side");
            }
            VrStereoMode::TopBottom => {
                tag("stereo_mode", "top_bottom");
                tag("stereo3d", "top_bottom");
            }
            VrStereoMode::Mono => tag("stereo_mode", "mono"),
            VrStereoMode::Custom => {}
        }
        if vr.fov > 0 && vr.fov != 360 {
            tag("field_of_view", &vr.fov.to_string());
        }
        for (k, v) in &vr.custom_tags {
            tag(k, v);
        }
        // Matroska StereoMode: 0 mono, 1 side by side (left first), 3 top-bottom (left first)
        o.mkv.stereo_mode = match vr.stereo_mode {
            VrStereoMode::Mono => Some(0),
            VrStereoMode::SideBySide => Some(1),
            VrStereoMode::TopBottom => Some(3),
            VrStereoMode::Custom => None,
        };
    }
    o
}

#[derive(Debug, Default, Clone)]
pub struct Progress {
    /// End of the written media in microseconds.
    pub out_time_us: i64,
    pub total_size: u64,
    /// Video size in the bitstream (follows in-band changes).
    pub input_dims: Option<(u32, u32)>,
    pub has_audio: bool,
    /// The worker has finished.
    pub ended: bool,
    /// Why the muxer stopped, when it failed.
    pub error: Option<String>,
    /// The stream changed in a way this file cannot carry.
    pub split: Option<String>,
    /// Repairs made to the input so far (counters).
    pub warnings: String,
}

impl Progress {
    pub fn error_summary(&self) -> String {
        match (&self.error, &self.split) {
            (Some(e), _) => e.clone(),
            (None, Some(s)) => s.clone(),
            _ if !self.warnings.is_empty() => format!("input repairs: {}", self.warnings),
            _ => String::new(),
        }
    }
}

/// What one muxer session needs.
pub struct Plan<'a> {
    pub cfg: &'a AppConfig,
    pub vr: &'a VrConfig,
    pub output: &'a Path,
    /// Continue `output` (Matroska) instead of creating it.
    pub append: bool,
    pub preview: Option<&'a PreviewOptions>,
    pub audio: Option<AudioSink>,
    /// Model, site and start time, written into the file.
    pub meta: Option<&'a RecordingMeta>,
}

pub struct Session {
    pub progress: Arc<Mutex<Progress>>,
    pub output: PathBuf,
    tx: Option<tokio::sync::mpsc::Sender<Bytes>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

static PREVIEW_VERSION: AtomicU64 = AtomicU64::new(0);

/// Preview / audio tap: bytes -> demuxer -> decoders.
fn tap_loop(rx: std::sync::mpsc::Receiver<Bytes>, preview: Option<PreviewOptions>, audio: Option<AudioSink>, on_preview: Arc<dyn Fn(PreviewFrame) + Send + Sync>) {
    use sm_media::{DemuxEvent, TrackKind};
    let mut head: Vec<u8> = Vec::new();
    let mut demux: Option<Box<dyn sm_media::Demuxer>> = None;
    let mut video = preview.as_ref().map(|p| {
        sm_decode::LiveDecoder::new(sm_decode::LiveOptions { width: p.width.max(16), fps: p.fps.clamp(0.1, 30.0), keyframes_only: p.keyframes_only, skip_black: false, scaler: sm_decode::frame::Scaler::Bilinear })
    });
    let quality = preview.as_ref().map_or(80, |p| p.jpeg_quality.clamp(1, 100));
    let mut video_track: Option<u32> = None;
    let mut audio_dec: Option<sm_decode::audio::AudioDecoder48k> = None;
    let mut events = Vec::new();
    while let Ok(bytes) = rx.recv() {
        match demux.as_mut() {
            Some(d) => d.push(&bytes, &mut events),
            None => {
                head.extend_from_slice(&bytes);
                match sm_media::detect(&head).and_then(sm_media::demux::for_container) {
                    Some(mut d) => {
                        d.push(&std::mem::take(&mut head), &mut events);
                        demux = Some(d);
                    }
                    None if head.len() > (4 << 20) => return,
                    None => continue,
                }
            }
        }
        for ev in events.drain(..) {
            match ev {
                DemuxEvent::Streams(_) => {}
                DemuxEvent::Tracks(tracks) => {
                    for t in &tracks {
                        match t.kind {
                            TrackKind::Video if video_track.is_none_or(|id| id == t.id) => {
                                if let Some(v) = video.as_mut() {
                                    v.set_track(t);
                                }
                                video_track = Some(t.id);
                            }
                            TrackKind::Audio if audio.is_some() && audio_dec.as_ref().is_none_or(|a| a.track() == t.id) => {
                                audio_dec = sm_decode::audio::AudioDecoder48k::for_track(t);
                            }
                            _ => {}
                        }
                    }
                }
                DemuxEvent::Packet(p) => {
                    if video_track == Some(p.track) {
                        if let Some(img) = video.as_mut().and_then(|v| v.push(&p)) {
                            if let Some(jpeg) = img.jpeg(quality) {
                                on_preview(PreviewFrame {
                                    rgba: Bytes::from(img.rgba),
                                    width: img.width,
                                    height: img.height,
                                    version: PREVIEW_VERSION.fetch_add(1, Ordering::Relaxed) + 1,
                                    jpeg: Some(Bytes::from(jpeg)),
                                    pts_ms: None,
                                });
                            }
                        }
                    } else if let (Some(a), Some(sink)) = (audio_dec.as_mut().filter(|a| a.track() == p.track), audio.as_ref()) {
                        let samples = a.decode(&p);
                        if !samples.is_empty() {
                            sink(&samples);
                        }
                    }
                }
            }
        }
    }
}

fn publish(progress: &Mutex<Progress>, r: &Remuxer) {
    let s = r.stats();
    let mut p = progress.lock();
    p.out_time_us = s.out_time_ns / 1000;
    p.total_size = s.bytes;
    p.input_dims = s.dims;
    p.has_audio = s.has_audio;
    p.warnings = s.warnings.summary();
}

impl Session {
    /// Start the muxer for `plan.output`. `on_preview` runs on the tap
    /// thread for every preview frame.
    pub fn spawn(plan: &Plan, on_preview: Arc<dyn Fn(PreviewFrame) + Send + Sync>) -> std::io::Result<Self> {
        let opts = remux_options(plan.cfg, plan.vr, plan.output, plan.meta);
        let remuxer = if plan.append {
            Remuxer::append(plan.output, opts).map_err(|e| std::io::Error::other(e.to_string()))?
        } else {
            Remuxer::create(plan.output, opts)
        };
        let progress = Arc::new(Mutex::new(Progress::default()));
        let (tx, mut rx) = tokio::sync::mpsc::channel::<Bytes>(64);
        let preview = plan.preview.filter(|p| p.enabled).cloned();
        let audio = plan.audio.clone();
        let tap = if preview.is_some() || audio.is_some() {
            let (ttx, trx) = std::sync::mpsc::sync_channel::<Bytes>(256);
            std::thread::Builder::new().name("rec-preview".into()).spawn(move || tap_loop(trx, preview, audio, on_preview))?;
            Some(ttx)
        } else {
            None
        };
        let worker = {
            let progress = progress.clone();
            std::thread::Builder::new().name("rec-mux".into()).spawn(move || {
                let mut r = remuxer;
                let mut tap = tap;
                let mut published = Instant::now();
                while let Some(bytes) = rx.blocking_recv() {
                    if let Some(t) = tap.as_ref() {
                        if t.try_send(bytes.clone()).is_err() {
                            // the decoder is behind or gone: no more preview for this piece
                            tap = None;
                        }
                    }
                    match r.push(&bytes) {
                        Ok(()) => {}
                        Err(RemuxError::SplitRequired(why)) => {
                            progress.lock().split = Some(why);
                            break;
                        }
                        Err(e) => {
                            progress.lock().error = Some(e.to_string());
                            break;
                        }
                    }
                    if published.elapsed() >= Duration::from_millis(250) {
                        publish(&progress, &r);
                        published = Instant::now();
                    }
                }
                drop(tap);
                publish(&progress, &r);
                let result = r.finish();
                let mut p = progress.lock();
                match result {
                    Ok(Some(done)) => {
                        p.total_size = done.bytes;
                        p.out_time_us = p.out_time_us.max(done.duration_ms * 1000);
                    }
                    Ok(None) => {}
                    Err(e) => {
                        if p.error.is_none() {
                            p.error = Some(e.to_string());
                        }
                    }
                }
                p.ended = true;
            })?
        };
        Ok(Session { progress, output: plan.output.to_path_buf(), tx: Some(tx), worker: Some(worker) })
    }

    /// Hand media bytes to the muxer. `false` when it stopped (see
    /// [`Self::split_reason`] and [`Progress::error`]) or stayed full for
    /// `timeout` (disk stalled).
    pub async fn write(&mut self, data: &Bytes, timeout: Duration) -> bool {
        let Some(tx) = self.tx.as_ref() else { return false };
        matches!(tokio::time::timeout(timeout, tx.send(data.clone())).await, Ok(Ok(())))
    }

    /// The muxer stopped by itself: why.
    pub fn exited(&mut self) -> Option<String> {
        let p = self.progress.lock();
        p.ended.then(|| p.error_summary())
    }

    /// The stream changed in a way this file cannot carry.
    pub fn split_reason(&self) -> Option<String> {
        self.progress.lock().split.clone()
    }

    /// End of input: write the index and close the file. `false` when the
    /// muxer failed or did not finish within `timeout`.
    pub async fn finish(mut self, timeout: Duration) -> bool {
        drop(self.tx.take());
        let Some(worker) = self.worker.take() else { return false };
        let joined = tokio::time::timeout(timeout.max(Duration::from_secs(30)), tokio::task::spawn_blocking(move || worker.join().is_ok())).await;
        let ok = matches!(joined, Ok(Ok(true)));
        ok && self.progress.lock().error.is_none()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // closing the channel lets the worker finish the file on its own
        drop(self.tx.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vr_metadata() {
        let cfg = AppConfig::default();
        let vr = VrConfig { projection: VrProjection::Equirect180, stereo_mode: VrStereoMode::SideBySide, ..Default::default() };
        let o = remux_options(&cfg, &vr, Path::new("a.mkv"), None);
        assert_eq!(o.mkv.stereo_mode, Some(1));
        assert!(o.mkv.tags.iter().any(|(k, v)| k == "PROJECTION" && v == "equirectangular_180"));
        let p = o.mkv.projection.expect("equirect 180 projection");
        assert_eq!(p.kind, 1);
        assert_eq!(&p.private[12..16], &0x4000_0000u32.to_be_bytes(), "a quarter cropped on each side");
        assert_eq!(remux_options(&cfg, &vr, Path::new("a.mp4"), None).format, OutputFormat::Mp4);
        assert_eq!(remux_options(&cfg, &VrConfig::default(), Path::new("a.ts"), None).mkv.tags.len(), 0);
    }

    #[test]
    fn recording_metadata() {
        let mut cfg = AppConfig::default();
        let meta = RecordingMeta { model: "alice".into(), site: "StripChat".into(), url: "https://example.com/alice".into(), started_unix_ns: 1_765_746_333_000_000_000 };
        let o = remux_options(&cfg, &VrConfig::default(), Path::new("a.mkv"), Some(&meta));
        assert_eq!(o.mkv.title.as_deref(), Some("alice [StripChat] 2025-12-14 21:05:33"));
        assert_eq!(o.mkv.date_utc_unix_ns, Some(meta.started_unix_ns));
        let tag = |k: &str| o.mkv.tags.iter().find(|(n, _)| n == k).map(|(_, v)| v.clone());
        assert_eq!(tag("ARTIST").as_deref(), Some("alice"));
        assert_eq!(tag("DATE_RECORDED").as_deref(), Some("2025-12-14T21:05:33Z"));
        assert_eq!(tag("URL").as_deref(), Some("https://example.com/alice"));
        assert!(o.mkv.projection.is_none());

        cfg.incognito_mode = true;
        let hidden = RecordingMeta { url: String::new(), ..meta };
        let o = remux_options(&cfg, &VrConfig::default(), Path::new("a.mkv"), Some(&hidden));
        assert!(!o.mkv.tags.iter().any(|(k, _)| k == "URL"));
    }
}
