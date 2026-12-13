//! FFmpeg child process: argument building, progress parsing, preview
//! frame extraction and graceful shutdown.
//!
//! Pipes: stdin = media bytes from the feeder, stdout = MJPEG preview
//! frames, stderr = log lines + `-progress` key/value pairs.

use bytes::Bytes;
use parking_lot::Mutex;
use sm_core::config::AppConfig;
use sm_core::{ContainerFormat, EncoderType, PreviewFrame, VrConfig, VrProjection, VrStereoMode};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};

/// Live preview settings. Frames are produced by a second, low-cost
/// FFmpeg output and delivered already encoded.
#[derive(Debug, Clone, PartialEq)]
pub struct PreviewOptions {
    pub enabled: bool,
    /// Frame width in pixels (never upscaled).
    pub width: u32,
    /// Upper bound of delivered frames per second.
    pub fps: f32,
    /// 1..=100.
    pub jpeg_quality: u8,
    /// Stream-copy recordings only: decode keyframes only. Costs almost no
    /// CPU, but the frame rate is then limited by the stream's GOP length
    /// (typically one frame every 1-2 s).
    pub keyframes_only: bool,
}

impl Default for PreviewOptions {
    fn default() -> Self {
        Self { enabled: true, width: 480, fps: 2.0, jpeg_quality: 80, keyframes_only: true }
    }
}

/// Where FFmpeg reads from.
#[derive(Debug, Clone)]
pub enum Input {
    /// Bytes written to stdin by the segment feeder.
    Pipe,
    /// FFmpeg fetches the HLS URL itself (fallback for plain sites only).
    Url { url: String, headers: Vec<(String, String)>, user_agent: String },
}

#[derive(Debug, Clone)]
pub struct Plan<'a> {
    pub cfg: &'a AppConfig,
    pub vr: &'a VrConfig,
    pub input: Input,
    pub output: &'a Path,
    /// Encoder actually used (after NVENC fallback decisions).
    pub encoder: EncoderType,
    pub preview: Option<&'a PreviewOptions>,
    /// `tcp://127.0.0.1:port` receiving f32le stereo 48 kHz PCM.
    pub audio_sink: Option<String>,
    /// Transcoding only: encode at exactly this size (letterboxed), so a
    /// stream that changed resolution can continue the same file.
    pub force_size: Option<(u32, u32)>,
}

/// Encoder to use for `cfg`: NVENC needs `enable_cuda`, otherwise the
/// matching software encoder is used.
pub fn effective_encoder(cfg: &AppConfig) -> EncoderType {
    match cfg.encoding.encoder {
        e @ (EncoderType::NvencHevc | EncoderType::NvencH264) if !cfg.encoding.enable_cuda => software_fallback(e),
        e => e,
    }
}

pub fn software_fallback(e: EncoderType) -> EncoderType {
    match e {
        EncoderType::NvencHevc => EncoderType::X265,
        EncoderType::NvencH264 => EncoderType::X264,
        other => other,
    }
}

fn push(args: &mut Vec<String>, items: &[&str]) {
    args.extend(items.iter().map(|s| s.to_string()));
}

/// MJPEG qscale (2 best .. 31 worst) for a 1..=100 quality.
fn jpeg_qscale(quality: u8) -> u32 {
    ((100u32.saturating_sub(quality as u32)) / 4).clamp(2, 31)
}

fn preview_filter(p: &PreviewOptions) -> String {
    let interval = 1.0 / p.fps.clamp(0.1, 30.0);
    // `select` only ever drops frames (never duplicates), so it caps the
    // rate for both full decoding and keyframe-only decoding.
    format!(
        "select='isnan(prev_selected_t)+gte(t-prev_selected_t,{interval:.3})',scale='min({w},iw)':-2:flags=fast_bilinear",
        w = p.width.max(16)
    )
}

/// Container, timestamp and metadata options of the recording output.
/// Shared by live recording, part joining and remuxing.
pub fn mux_output_args(container: ContainerFormat, vr: &VrConfig) -> Vec<String> {
    let mut a = Vec::new();
    push(&mut a, &["-avoid_negative_ts", "make_zero", "-max_interleave_delta", "16000000", "-max_muxing_queue_size", "4096"]);
    if vr.embed_metadata && vr.is_vr() {
        let (mapping, projection) = match vr.projection {
            VrProjection::Equirect360 => ("equirectangular", "equirectangular"),
            VrProjection::Equirect180 => ("equirectangular_180", "equirectangular_180"),
            VrProjection::Fisheye180 => ("fisheye", "fisheye"),
            VrProjection::Cubemap => ("cubemap", "cubemap"),
            VrProjection::Eac => ("equi-angular-cubemap", "equi_angular_cubemap"),
            VrProjection::None => ("", ""),
        };
        let mut meta = |k: &str, v: &str| {
            a.push("-metadata".into());
            a.push(format!("{k}={v}"));
        };
        meta("spherical", "true");
        meta("spherical_mapping_type", mapping);
        meta("projection", projection);
        match vr.stereo_mode {
            VrStereoMode::SideBySide => {
                meta("stereo_mode", "left_right");
                meta("stereo3d", "side_by_side");
            }
            VrStereoMode::TopBottom => {
                meta("stereo_mode", "top_bottom");
                meta("stereo3d", "top_bottom");
            }
            VrStereoMode::Mono => meta("stereo_mode", "mono"),
            VrStereoMode::Custom => {}
        }
        if vr.fov > 0 && vr.fov != 360 {
            meta("field_of_view", &vr.fov.to_string());
        }
        for (k, v) in &vr.custom_tags {
            meta(k, v);
        }
        // Stream level: Matroska StereoMode element + spherical hints.
        let mut smeta = |k: &str, v: &str| {
            a.push("-metadata:s:v:0".into());
            a.push(format!("{k}={v}"));
        };
        if container == ContainerFormat::Mkv {
            match vr.stereo_mode {
                VrStereoMode::Mono => smeta("stereo_mode", "mono"),
                VrStereoMode::SideBySide => smeta("stereo_mode", "left_right"),
                VrStereoMode::TopBottom => smeta("stereo_mode", "top_bottom"),
                VrStereoMode::Custom => {}
            }
        }
        smeta("spherical", "true");
        smeta("projection", projection);
    }
    match container {
        // Reserve room for the seek index at the front so the trailer can
        // write Cues + Duration with one seek (1 MiB is roughly 20 hours).
        // No cues_to_front: when the space runs out FFmpeg then puts the
        // index at the end instead of shifting gigabytes of data while the
        // recorder waits for it to exit.
        // Short clusters: other processes (DLNA streaming) read the file
        // while it grows and only see complete clusters.
        ContainerFormat::Mkv => push(&mut a, &["-reserve_index_space", "1048576", "-cluster_time_limit", "2000"]),
        // Fragmented MP4 stays playable when the process is killed.
        ContainerFormat::Mp4 => push(&mut a, &["-movflags", "+frag_keyframe+empty_moov+default_base_moof"]),
        ContainerFormat::Ts => {}
    }
    // Hand every packet to the OS at once: the growing file is playable
    // from the start by other processes, and a crash loses almost nothing.
    // (FFmpeg opens its output without exclusive locks.)
    push(&mut a, &["-flush_packets", "1", "-f", container.ff_format()]);
    a
}

/// Container of an output path, by extension (default: the configured one).
pub fn container_for(path: &Path, default: ContainerFormat) -> ContainerFormat {
    match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
        Some("mkv") => ContainerFormat::Mkv,
        Some("mp4") | Some("m4v") | Some("mov") => ContainerFormat::Mp4,
        Some("ts") => ContainerFormat::Ts,
        _ => default,
    }
}

fn video_encoder_args(a: &mut Vec<String>, cfg: &AppConfig, encoder: EncoderType) {
    let enc = &cfg.encoding;
    let Some(name) = encoder.ffmpeg_name() else {
        push(a, &["-c:v", "copy"]);
        return;
    };
    push(a, &["-c:v", name]);
    let crf = enc.crf.to_string();
    match encoder {
        EncoderType::NvencHevc | EncoderType::NvencH264 => {
            // Constant-quality VBR with adaptive quantization: bits only
            // where they show (fixed QP made files as big as the source).
            push(a, &["-rc", "vbr", "-cq", &crf, "-b:v", "0", "-preset", "p5", "-tune", "hq"]);
            push(a, &["-spatial_aq", "1", "-temporal_aq", "1", "-multipass", "qres", "-pix_fmt", "nv12"]);
        }
        _ => {
            push(a, &["-crf", &crf, "-preset", &enc.preset, "-pix_fmt", "yuv420p"]);
            if encoder == EncoderType::X265 {
                push(a, &["-x265-params", "log-level=warning:no-info=1"]);
            }
        }
    }
    // Cap threads per recorder: auto would start ~2 per core per encoder
    // and starve the machine with several recordings.
    let threads = if enc.threads > 0 { enc.threads } else { 4 };
    push(a, &["-threads", &threads.to_string()]);
}

fn scale_limit_filter(cfg: &AppConfig) -> Option<String> {
    let (mw, mh) = (cfg.encoding.max_width, cfg.encoding.max_height);
    if mw == 0 && mh == 0 {
        return None;
    }
    let w = if mw > 0 { format!("'min(iw,{mw})'") } else { "iw".into() };
    let h = if mh > 0 { format!("'min(ih,{mh})'") } else { "ih".into() };
    Some(format!("scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=bicubic"))
}

/// Full FFmpeg command line (without the program name).
pub fn build_args(p: &Plan) -> Vec<String> {
    let cfg = p.cfg;
    let mut a: Vec<String> = Vec::new();
    let transcode = p.encoder != EncoderType::Copy;
    let preview = p.preview.filter(|pv| pv.enabled);

    push(&mut a, &["-hide_banner", "-loglevel", "info", "-nostats", "-progress", "pipe:2", "-stats_period", "1"]);
    push(&mut a, &["-probesize", &cfg.ffmpeg.probe_size, "-analyzeduration", &cfg.ffmpeg.analyze_duration]);
    if !transcode && preview.is_some_and(|pv| pv.keyframes_only) {
        // Copy mode never uses the decoder for the recording itself, so
        // the preview may skip everything but keyframes.
        push(&mut a, &["-skip_frame", "nokey"]);
    }
    match &p.input {
        Input::Pipe => {
            push(&mut a, &["-nostdin", "-fflags", "+igndts+genpts+discardcorrupt", "-i", "pipe:0"]);
        }
        Input::Url { url, headers, user_agent } => {
            let timeout = (cfg.ffmpeg.rw_timeout_sec.max(1) as i64 * 1_000_000).to_string();
            push(&mut a, &["-fflags", "+igndts+genpts+discardcorrupt", "-rw_timeout", &timeout]);
            if !user_agent.is_empty() {
                push(&mut a, &["-user_agent", user_agent]);
            }
            let hdr: String = headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("user-agent")).map(|(k, v)| format!("{k}: {v}\r\n")).collect();
            if !hdr.is_empty() {
                push(&mut a, &["-headers", &hdr]);
            }
            push(&mut a, &["-reconnect", "1", "-reconnect_streamed", "1", "-reconnect_on_network_error", "1"]);
            push(&mut a, &["-reconnect_delay_max", &cfg.ffmpeg.reconnect_delay_max.to_string()]);
            push(&mut a, &["-live_start_index", &format!("-{}", cfg.ffmpeg.live_last_segments.max(1))]);
            push(&mut a, &["-i", url]);
        }
    }

    // ── Output 0: the recording (must stay first: -progress reports it) ──
    let limit = match (transcode, p.force_size) {
        (false, _) => None,
        (true, Some((w, h))) => Some(format!("scale={w}:{h}:force_original_aspect_ratio=decrease:force_divisible_by=2:flags=bicubic,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1")),
        (true, None) => scale_limit_filter(cfg),
    };
    let mut preview_label = "0:v:0".to_string();
    if transcode && preview.is_some() {
        let main = limit.clone().unwrap_or_else(|| "null".into());
        let pv = preview_filter(preview.unwrap());
        push(&mut a, &["-filter_complex", &format!("[0:v:0]split=2[m][p];[m]{main}[vout];[p]{pv}[pout]")]);
        push(&mut a, &["-map", "[vout]"]);
        preview_label = "[pout]".into();
    } else {
        push(&mut a, &["-map", "0:v:0"]);
        if let Some(f) = &limit {
            push(&mut a, &["-vf", f]);
        }
    }
    push(&mut a, &["-map", "0:a:0?"]);
    video_encoder_args(&mut a, cfg, p.encoder);
    if transcode && !cfg.encoding.copy_audio {
        push(&mut a, &["-c:a", "aac", "-b:a", &format!("{}k", cfg.encoding.audio_bitrate.max(16))]);
    } else {
        push(&mut a, &["-c:a", "copy"]);
    }
    let container = container_for(p.output, cfg.container);
    a.extend(mux_output_args(container, p.vr));
    push(&mut a, &["-y", &p.output.to_string_lossy()]);

    // ── Output 1: preview frames as MJPEG on stdout ──────────────────
    if let Some(pv) = preview {
        push(&mut a, &["-map", &preview_label]);
        if preview_label == "0:v:0" {
            push(&mut a, &["-vf", &preview_filter(pv)]);
        }
        push(&mut a, &["-an", "-fps_mode", "vfr", "-c:v", "mjpeg", "-q:v", &jpeg_qscale(pv.jpeg_quality).to_string()]);
        push(&mut a, &["-threads", "1", "-flush_packets", "1", "-f", "image2pipe", "pipe:1"]);
    }

    // ── Output 2: live audio PCM ─────────────────────────────────────
    if let Some(sink) = &p.audio_sink {
        push(&mut a, &["-map", "0:a:0", "-vn", "-ac", "2", "-ar", "48000", "-c:a", "pcm_f32le", "-flush_packets", "1", "-f", "f32le", sink]);
    }
    a
}

// ── Progress / stderr parsing ───────────────────────────────────────

#[derive(Debug, Default, Clone)]
pub struct Progress {
    /// Output timestamp of the recording in microseconds.
    pub out_time_us: i64,
    pub total_size: u64,
    /// Video size FFmpeg found in the input.
    pub input_dims: Option<(u32, u32)>,
    pub has_audio: bool,
    pub ended: bool,
    /// Last log lines, for error reports.
    pub tail: VecDeque<String>,
    seen_output: bool,
}

/// `WxH` of a "Stream ... Video: ..." log line.
pub fn parse_video_dims(line: &str) -> Option<(u32, u32)> {
    let rest = &line[line.find("Video:")?..];
    for token in rest.split([',', ' ', '[']) {
        if let Some((w, h)) = token.split_once('x') {
            if let (Ok(w), Ok(h)) = (w.parse::<u32>(), h.parse::<u32>()) {
                if w >= 16 && h >= 16 {
                    return Some((w, h));
                }
            }
        }
    }
    None
}

impl Progress {
    /// Feed one stderr line.
    pub fn on_line(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        if let Some((key, value)) = line.split_once('=') {
            let known = match key {
                "out_time_us" | "out_time_ms" => {
                    if let Ok(v) = value.parse::<i64>() {
                        self.out_time_us = self.out_time_us.max(v);
                    }
                    true
                }
                "total_size" => {
                    if let Ok(v) = value.parse::<u64>() {
                        self.total_size = v;
                    }
                    true
                }
                "progress" => {
                    self.ended |= value == "end";
                    true
                }
                "frame" | "fps" | "bitrate" | "out_time" | "dup_frames" | "drop_frames" | "speed" => true,
                k => k.starts_with("stream_"),
            };
            if known {
                return;
            }
        }
        if line.starts_with("Output #") {
            self.seen_output = true;
        }
        if !self.seen_output && line.contains("Stream #0") {
            if line.contains("Video:") && self.input_dims.is_none() {
                self.input_dims = parse_video_dims(line);
            }
            self.has_audio |= line.contains("Audio:");
        }
        if self.tail.len() >= 24 {
            self.tail.pop_front();
        }
        self.tail.push_back(line.to_string());
    }

    pub fn error_summary(&self) -> String {
        let bad: Vec<&str> = self.tail.iter().map(|s| s.as_str()).filter(|l| {
            let l = l.to_ascii_lowercase();
            l.contains("error") || l.contains("invalid") || l.contains("failed") || l.contains("unable") || l.contains("no such")
        }).collect();
        match bad.last() {
            Some(l) => l.to_string(),
            None => self.tail.back().cloned().unwrap_or_default(),
        }
    }
}

// ── MJPEG stream splitting ──────────────────────────────────────────

/// Splits a concatenated JPEG byte stream into single images by walking
/// the marker structure (a plain search for FFD9 could hit table data).
#[derive(Default)]
pub struct JpegSplitter {
    buf: Vec<u8>,
}

/// Length of the first complete JPEG in `b`: `Ok(Some(len))`, `Ok(None)`
/// when more data is needed, `Err(skip)` when `b` does not start with a
/// JPEG and `skip` bytes should be dropped.
fn jpeg_len(b: &[u8]) -> Result<Option<usize>, usize> {
    if b.len() < 2 {
        return Ok(None);
    }
    if b[0] != 0xFF || b[1] != 0xD8 {
        let next = b.windows(2).skip(1).position(|w| w == [0xFF, 0xD8]).map(|p| p + 1);
        return Err(next.unwrap_or(b.len().saturating_sub(1)).max(1));
    }
    let mut pos = 2;
    loop {
        if pos + 2 > b.len() {
            return Ok(None);
        }
        if b[pos] != 0xFF {
            return Err(pos);
        }
        let marker = b[pos + 1];
        match marker {
            0xFF => pos += 1, // fill byte
            0xD9 => return Ok(Some(pos + 2)),
            0x01 | 0xD0..=0xD8 => pos += 2,
            _ => {
                if pos + 4 > b.len() {
                    return Ok(None);
                }
                let len = u16::from_be_bytes([b[pos + 2], b[pos + 3]]) as usize;
                if len < 2 {
                    return Err(pos);
                }
                pos += 2 + len;
                if marker == 0xDA {
                    // entropy-coded data: runs until the next real marker
                    loop {
                        if pos + 2 > b.len() {
                            return Ok(None);
                        }
                        if b[pos] == 0xFF && !matches!(b[pos + 1], 0x00 | 0xD0..=0xD7 | 0xFF) {
                            break;
                        }
                        pos += 1;
                    }
                }
            }
        }
    }
}

impl JpegSplitter {
    pub fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            match jpeg_len(&self.buf) {
                Ok(Some(len)) => out.push(self.buf.drain(..len).collect()),
                Ok(None) => break,
                Err(skip) => {
                    self.buf.drain(..skip.min(self.buf.len()));
                }
            }
        }
        // A broken stream must not grow the buffer without bound.
        if self.buf.len() > 16 * 1024 * 1024 {
            self.buf.clear();
        }
        out
    }
}

static PREVIEW_VERSION: AtomicU64 = AtomicU64::new(0);

/// Decode one preview JPEG into a [`PreviewFrame`] (RGBA + the same JPEG).
pub fn preview_frame_from_jpeg(jpeg: Vec<u8>) -> Option<PreviewFrame> {
    let img = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(PreviewFrame {
        rgba: Bytes::from(img.into_raw()),
        width,
        height,
        version: PREVIEW_VERSION.fetch_add(1, Ordering::Relaxed) + 1,
        jpeg: Some(Bytes::from(jpeg)),
        pts_ms: None,
    })
}

// ── Process ─────────────────────────────────────────────────────────

pub fn command(program: &Path) -> Command {
    let mut cmd = Command::new(program);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd.kill_on_drop(true);
    cmd
}

pub struct Session {
    child: Child,
    stdin: Option<ChildStdin>,
    pub progress: Arc<Mutex<Progress>>,
    pub output: PathBuf,
    interactive: bool,
    readers: Vec<tokio::task::JoinHandle<()>>,
}

impl Session {
    /// Start FFmpeg. `on_preview` runs on a reader task for every frame.
    pub fn spawn(program: &Path, plan: &Plan, on_preview: Arc<dyn Fn(PreviewFrame) + Send + Sync>) -> std::io::Result<Self> {
        let args = build_args(plan);
        tracing::debug!(target: "sm_recorder", "ffmpeg {}", args.join(" "));
        let mut child = command(program).args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let progress = Arc::new(Mutex::new(Progress::default()));
        let mut readers = Vec::new();

        if let Some(stderr) = child.stderr.take() {
            let progress = progress.clone();
            readers.push(tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::new();
                // FFmpeg separates some messages with '\r' only.
                while let Ok(n) = reader.read_until(b'\n', &mut line).await {
                    if n == 0 {
                        break;
                    }
                    let text = String::from_utf8_lossy(&line).into_owned();
                    let mut p = progress.lock();
                    for part in text.split(['\r', '\n']) {
                        p.on_line(part);
                    }
                    drop(p);
                    line.clear();
                }
            }));
        }
        if let Some(mut stdout) = child.stdout.take() {
            readers.push(tokio::spawn(async move {
                let mut splitter = JpegSplitter::default();
                let mut buf = vec![0u8; 64 * 1024];
                while let Ok(n) = stdout.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    for jpeg in splitter.push(&buf[..n]) {
                        // Decoding a 480 px JPEG takes about a millisecond.
                        if let Some(frame) = preview_frame_from_jpeg(jpeg) {
                            on_preview(frame);
                        }
                    }
                }
            }));
        }
        let stdin = child.stdin.take();
        Ok(Self { child, stdin, progress, output: plan.output.to_path_buf(), interactive: matches!(plan.input, Input::Url { .. }), readers })
    }

    /// Write media bytes to FFmpeg. `false` when the pipe is closed.
    pub async fn write(&mut self, data: &[u8], timeout: Duration) -> bool {
        let Some(stdin) = self.stdin.as_mut() else { return false };
        matches!(tokio::time::timeout(timeout, stdin.write_all(data)).await, Ok(Ok(())))
    }

    /// Exit status if FFmpeg already exited.
    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// End the input and let FFmpeg write the trailer; kill it when it
    /// does not finish within `timeout`. Returns true on a clean exit.
    pub async fn finish(mut self, timeout: Duration) -> bool {
        if let Some(mut stdin) = self.stdin.take() {
            if self.interactive {
                let _ = stdin.write_all(b"q").await;
            }
            let _ = stdin.shutdown().await;
            drop(stdin);
        }
        let clean = match tokio::time::timeout(timeout, self.child.wait()).await {
            Ok(Ok(status)) => status.success(),
            Ok(Err(_)) => false,
            Err(_) => {
                let _ = self.child.kill().await;
                false
            }
        };
        for r in self.readers.drain(..) {
            let _ = tokio::time::timeout(Duration::from_secs(2), r).await;
        }
        clean
    }
}

// ── Probing with the ffmpeg binary alone (no ffprobe needed) ────────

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

fn parse_clock(s: &str) -> Option<f64> {
    let mut parts = s.trim().split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let sec: f64 = parts.next()?.parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// Parse the banner `ffmpeg -i FILE` prints on stderr.
pub fn parse_media_info(stderr: &str) -> MediaInfo {
    let mut info = MediaInfo::default();
    let mut in_global_meta = false;
    let mut seen_stream = false;
    for raw in stderr.lines() {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("Input #0, ") {
            info.format = rest.split(", from").next().unwrap_or("").to_string();
        } else if line == "Metadata:" {
            in_global_meta = !seen_stream;
        } else if let Some(rest) = line.strip_prefix("Duration:") {
            in_global_meta = false;
            let mut fields = rest.split(',');
            info.duration = fields.next().and_then(parse_clock).filter(|d| *d > 0.0);
            for f in fields {
                if let Some(v) = f.trim().strip_prefix("start:") {
                    info.start_time = v.trim().parse().ok();
                }
            }
        } else if line.starts_with("Stream #0") {
            seen_stream = true;
            in_global_meta = false;
            if let Some(pos) = line.find("Video:") {
                if line.contains("(attached pic)") {
                    info.has_cover = true;
                } else if !info.has_video {
                    info.has_video = true;
                    info.video_codec = line[pos + 6..].trim().split([' ', ',']).next().unwrap_or("").to_string();
                    if let Some((w, h)) = parse_video_dims(line) {
                        info.width = w;
                        info.height = h;
                    }
                    info.fps = line.split(',').find_map(|t| t.trim().strip_suffix(" fps").and_then(|v| v.parse().ok())).unwrap_or(0.0);
                }
            } else if let Some(pos) = line.find("Audio:") {
                if !info.has_audio {
                    info.has_audio = true;
                    info.audio_codec = line[pos + 6..].trim().split([' ', ',']).next().unwrap_or("").to_string();
                }
            } else if line.contains("Attachment:") && (line.contains("mjpeg") || line.contains("png")) {
                info.has_cover = true;
            }
        } else if let Some(pos) = line.find("rotation of ") {
            if let Some(deg) = line[pos + 12..].split_whitespace().next().and_then(|v| v.parse::<f64>().ok()) {
                info.rotation = deg.round() as i32;
            }
        } else if in_global_meta {
            if let Some((k, v)) = line.split_once(':') {
                info.tags.push((k.trim().to_ascii_uppercase(), v.trim().to_string()));
            }
        }
    }
    info
}

/// Blocking probe of a media file.
pub fn probe(ffmpeg: &Path, file: &Path) -> anyhow::Result<MediaInfo> {
    let mut cmd = std::process::Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.args(["-hide_banner", "-i"]).arg(file).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output()?;
    let text = String::from_utf8_lossy(&out.stderr);
    if !text.contains("Input #0") {
        anyhow::bail!("cannot open {}: {}", file.display(), text.lines().last().unwrap_or("").trim());
    }
    Ok(parse_media_info(&text))
}

/// Blocking run of ffmpeg with arguments; returns (success, stderr tail).
pub fn run_blocking(ffmpeg: &Path, args: &[String]) -> (bool, String) {
    let mut cmd = std::process::Command::new(ffmpeg);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    match cmd.args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output() {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stderr);
            let tail: Vec<&str> = text.lines().rev().take(4).collect();
            (out.status.success(), tail.into_iter().rev().collect::<Vec<_>>().join(" | "))
        }
        Err(e) => (false, e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_seq(args: &[String], seq: &[&str]) -> bool {
        args.windows(seq.len()).any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
    }

    #[test]
    fn copy_plan_with_preview() {
        let cfg = AppConfig::default();
        let vr = VrConfig::default();
        let pv = PreviewOptions::default();
        let out = PathBuf::from("out/rec.mkv");
        let args = build_args(&Plan { cfg: &cfg, vr: &vr, input: Input::Pipe, output: &out, encoder: EncoderType::Copy, preview: Some(&pv), audio_sink: None, force_size: None });
        assert!(has_seq(&args, &["-skip_frame", "nokey"]));
        assert!(has_seq(&args, &["-i", "pipe:0"]));
        assert!(has_seq(&args, &["-c:v", "copy"]));
        assert!(has_seq(&args, &["-reserve_index_space", "1048576"]));
        assert!(has_seq(&args, &["-flush_packets", "1", "-f", "matroska", "-y", "out/rec.mkv"]));
        assert!(has_seq(&args, &["-f", "image2pipe", "pipe:1"]));
        // recording output comes before the preview output
        let rec = args.iter().position(|a| a == "out/rec.mkv").unwrap();
        let prev = args.iter().position(|a| a == "pipe:1").unwrap();
        assert!(rec < prev);
    }

    #[test]
    fn transcode_plan_never_skips_frames_and_limits_size() {
        let mut cfg = AppConfig::default();
        cfg.encoding.encoder = EncoderType::NvencHevc;
        cfg.encoding.max_height = 1080;
        cfg.encoding.copy_audio = false;
        assert_eq!(effective_encoder(&cfg), EncoderType::X265); // CUDA disabled
        cfg.encoding.enable_cuda = true;
        assert_eq!(effective_encoder(&cfg), EncoderType::NvencHevc);
        let vr = VrConfig::default();
        let pv = PreviewOptions::default();
        let out = PathBuf::from("rec.mp4");
        let args = build_args(&Plan { cfg: &cfg, vr: &vr, input: Input::Pipe, output: &out, encoder: EncoderType::NvencHevc, preview: Some(&pv), audio_sink: None, force_size: None });
        // a later piece of the same file keeps the first piece's frame size
        let forced = build_args(&Plan { cfg: &cfg, vr: &vr, input: Input::Pipe, output: &out, encoder: EncoderType::X264, preview: None, audio_sink: None, force_size: Some((640, 360)) });
        assert!(forced.iter().any(|a| a.starts_with("scale=640:360:") && a.contains("pad=640:360:")), "{forced:?}");
        assert!(!args.iter().any(|a| a == "-skip_frame"));
        assert!(has_seq(&args, &["-c:v", "hevc_nvenc", "-rc", "vbr", "-cq", "23"]));
        assert!(has_seq(&args, &["-c:a", "aac", "-b:a", "128k"]));
        assert!(has_seq(&args, &["-map", "[vout]"]));
        assert!(has_seq(&args, &["-map", "[pout]"]));
        assert!(has_seq(&args, &["-movflags", "+frag_keyframe+empty_moov+default_base_moof", "-flush_packets", "1", "-f", "mp4"]));
        let fc = &args[args.iter().position(|a| a == "-filter_complex").unwrap() + 1];
        assert!(fc.contains("min(ih,1080)"), "{fc}");
    }

    #[test]
    fn vr_metadata_args() {
        let vr = VrConfig { projection: VrProjection::Equirect180, stereo_mode: VrStereoMode::SideBySide, fov: 180, embed_metadata: true, custom_tags: Default::default() };
        let args = mux_output_args(ContainerFormat::Mkv, &vr);
        assert!(has_seq(&args, &["-metadata", "projection=equirectangular_180"]));
        assert!(has_seq(&args, &["-metadata", "stereo_mode=left_right"]));
        assert!(has_seq(&args, &["-metadata:s:v:0", "stereo_mode=left_right"]));
        assert!(has_seq(&args, &["-metadata", "field_of_view=180"]));
        let none = mux_output_args(ContainerFormat::Ts, &VrConfig::default());
        assert!(!none.iter().any(|a| a.starts_with("-metadata")));
        assert!(has_seq(&none, &["-f", "mpegts"]));
    }

    #[test]
    fn progress_lines() {
        let mut p = Progress::default();
        for l in [
            "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'pipe:0':",
            "  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(tv, bt709, progressive), 1280x720 [SAR 1:1 DAR 16:9], 2500 kb/s, 30 fps, 30 tbr, 90k tbn (default)",
            "  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 48000 Hz, stereo, fltp, 128 kb/s (default)",
            "Output #0, matroska, to 'x.mkv':",
            "  Stream #0:0(und): Video: h264 (High) (avc1 / 0x31637661), yuv420p, 640x360, q=2-31",
            "frame=10",
            "out_time_us=4000000",
            "total_size=123456",
            "progress=continue",
        ] {
            p.on_line(l);
        }
        assert_eq!(p.input_dims, Some((1280, 720)));
        assert!(p.has_audio);
        assert_eq!(p.out_time_us, 4_000_000);
        assert_eq!(p.total_size, 123_456);
        assert!(!p.ended);
        p.on_line("progress=end");
        assert!(p.ended);
        p.on_line("[in#0 @ 0x1] Error opening input: Invalid data found when processing input");
        assert!(p.error_summary().contains("Invalid data"));
    }

    #[test]
    fn jpeg_stream_is_split_at_real_markers() {
        // SOI, DQT whose payload contains FF D9, SOS + stuffed data, EOI
        let one: Vec<u8> = [
            &[0xFF, 0xD8][..],
            &[0xFF, 0xDB, 0x00, 0x05, 0xFF, 0xD9, 0x01],
            &[0xFF, 0xDA, 0x00, 0x03, 0x00],
            &[0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56],
            &[0xFF, 0xD9],
        ]
        .concat();
        let stream = [one.clone(), one.clone(), one[..9].to_vec()].concat();
        let mut s = JpegSplitter::default();
        let mut frames = Vec::new();
        // arbitrary chunking
        for chunk in stream.chunks(5) {
            frames.extend(s.push(chunk));
        }
        assert_eq!(frames, vec![one.clone(), one.clone()]);
        // garbage before a frame is skipped
        let mut s = JpegSplitter::default();
        let frames = s.push(&[&[1u8, 2, 3][..], &one].concat());
        assert_eq!(frames, vec![one]);
    }

    #[test]
    fn media_info_from_banner() {
        let banner = "Input #0, matroska,webm, from 'a.mkv':\n  Metadata:\n    THUMBNAILED     : done\n    ENCODER         : Lavf61.1.100\n  Duration: 00:01:02.50, start: 0.000000, bitrate: 2633 kb/s\n  Stream #0:0: Video: hevc (Main), yuv420p(tv), 1920x1080, SAR 1:1 DAR 16:9, 29.97 fps, 30 tbr, 1k tbn (default)\n      Metadata:\n        DURATION        : 00:01:02.500000000\n  Stream #0:1: Audio: aac (LC), 48000 Hz, stereo, fltp (default)\n  Stream #0:2: Video: mjpeg (Baseline), yuvj420p(pc), 1280x720, 90k tbr, 90k tbn (attached pic)\nAt least one output file must be specified\n";
        let i = parse_media_info(banner);
        assert_eq!(i.duration, Some(62.5));
        assert_eq!((i.width, i.height), (1920, 1080));
        assert_eq!(i.video_codec, "hevc");
        assert_eq!(i.audio_codec, "aac");
        assert!((i.fps - 29.97).abs() < 0.001);
        assert!(i.has_video && i.has_audio && i.has_cover);
        assert_eq!(i.tag("thumbnailed"), Some("done"));
        assert_eq!(i.tags.len(), 2);
        let na = parse_media_info("Input #0, matroska,webm, from 'b.mkv':\n  Duration: N/A, start: 0.000000, bitrate: N/A\n");
        assert_eq!(na.duration, None);
    }
}
