//! Smooth live view, on demand.
//!
//! The recording muxer only produces the cheap tile preview (keyframes, a
//! couple of frames per second). While somebody watches a bot
//! (`RecordRequest::live` has viewers) a second FFmpeg process is fed the
//! very same bytes the muxer gets and decodes every frame: scaled MJPEG
//! on stdout, PCM audio on a local socket. The recording itself is never
//! touched: starting, stopping or a crash of this process cannot disturb
//! the file.
//!
//! Segments arrive in bursts and decode faster than real time, so frames
//! and audio pass through a [`Pacer`]: a playout clock tied to the media
//! timestamps releases them at the moment they should be shown. Viewers
//! get [`RecorderEvent::Live`] and [`RecorderEvent::LiveAudio`] already
//! evenly spaced.

use crate::ffmpeg::{self, JpegSplitter};
use bytes::Bytes;
use sm_core::recorder::{LiveAudio, LiveDemand, RecorderEvent};
use sm_core::PreviewFrame;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::Level;

/// Settings of the live tier.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveOptions {
    /// Frame width in pixels (never upscaled; the aspect is kept).
    pub width: u32,
    /// Frames per second: the source rate, but at most this.
    pub max_fps: f32,
    /// 1..=100.
    pub jpeg_quality: u8,
    /// Keep decoding this long after the last viewer left.
    pub linger: Duration,
}

impl Default for LiveOptions {
    fn default() -> Self {
        Self { width: 960, max_fps: 30.0, jpeg_quality: 78, linger: Duration::from_secs(5) }
    }
}

type Emit = Arc<dyn Fn(RecorderEvent) + Send + Sync>;
type LogFn = Arc<dyn Fn(Level, String) + Send + Sync>;

/// Media kept for a quick start: at most this many chunks / bytes.
// (with split audio every second chunk is sound only)
const RECENT_CHUNKS: usize = 4;
const RECENT_BYTES: usize = 24 * 1024 * 1024;

static LIVE_VERSION: AtomicU64 = AtomicU64::new(0);

// ── Pacing ──────────────────────────────────────────────────────────

/// Delay between the arrival of the first frame and its display: the
/// cushion that absorbs late segments.
const CUSHION_MS: i64 = 350;
/// The same after the picture ran dry.
const REBUFFER_MS: i64 = 1000;
/// Audio is released this much ahead of the picture, to make up for the
/// buffering of the audio output.
const AUDIO_LEAD_MS: i64 = 150;
/// More than this queued means the view fell behind (source stalled and
/// caught up): skip ahead. Well above what a start hands over at once
/// (the last few segments).
const MAX_SPAN_MS: i64 = 15_000;
const KEEP_AFTER_SKIP_MS: i64 = 2000;

#[derive(Debug, PartialEq)]
pub(crate) enum Out {
    Video { pts_ms: i64, jpeg: Bytes },
    Audio(LiveAudio),
}

/// Playout clock. All times are milliseconds on one monotonic clock;
/// `base + pts` is when a frame is due.
#[derive(Default)]
pub(crate) struct Pacer {
    base: Option<i64>,
    last_pts: i64,
    video: VecDeque<(i64, Bytes)>,
    audio: VecDeque<(i64, LiveAudio)>,
    /// Times the clock had to be moved (late data or a jump).
    pub rebuffers: u32,
}

impl Pacer {
    pub fn push_video(&mut self, now: i64, pts: i64, jpeg: Bytes) {
        let restart = match self.base {
            None => true,
            // Timestamps jumped: a different timeline.
            Some(_) if pts < self.last_pts - 1000 || pts > self.last_pts + 10_000 => {
                self.video.clear();
                self.audio.clear();
                true
            }
            // Nothing left to show and this one is overdue: the cushion
            // was used up, build it again.
            Some(b) => self.video.is_empty() && b + pts < now - 15,
        };
        if restart {
            // A view that ran dry once gets a larger cushion, so it does
            // not stop again at the next late segment.
            let cushion = if self.base.is_some() { REBUFFER_MS } else { CUSHION_MS };
            if self.base.is_some() {
                self.rebuffers += 1;
            }
            self.base = Some(now + cushion - pts);
        }
        self.last_pts = pts;
        self.video.push_back((pts, jpeg));

        let first = self.video.front().map(|f| f.0).unwrap_or(pts);
        if pts - first > MAX_SPAN_MS {
            let base = now - (pts - KEEP_AFTER_SKIP_MS);
            self.base = Some(base);
            self.rebuffers += 1;
            while self.video.front().is_some_and(|f| base + f.0 < now) {
                self.video.pop_front();
            }
            while self.audio.front().is_some_and(|a| base + a.0 < now) {
                self.audio.pop_front();
            }
        }
    }

    pub fn push_audio(&mut self, pts: i64, samples: LiveAudio) {
        self.audio.push_back((pts, samples));
        // Without a picture nothing is played; do not pile it up.
        while self.audio.len() > 600 {
            self.audio.pop_front();
        }
    }

    /// When the next item is due.
    pub fn next_due(&self) -> Option<i64> {
        let base = self.base?;
        let v = self.video.front().map(|f| base + f.0);
        let a = self.audio.front().map(|a| base + a.0 - AUDIO_LEAD_MS);
        match (v, a) {
            (Some(v), Some(a)) => Some(v.min(a)),
            (v, a) => v.or(a),
        }
    }

    /// Everything that is due at `now`, in order. Of several overdue
    /// pictures only the newest is worth showing.
    pub fn pop_due(&mut self, now: i64) -> Vec<Out> {
        let mut out = Vec::new();
        let Some(base) = self.base else { return out };
        while let Some((pts, _)) = self.audio.front() {
            let due = base + pts - AUDIO_LEAD_MS;
            if due > now {
                break;
            }
            let (_, samples) = self.audio.pop_front().expect("front checked");
            // Audio that missed its slot by far would only add delay.
            if now - due < 500 {
                out.push(Out::Audio(samples));
            }
        }
        let mut picture = None;
        while self.video.front().is_some_and(|f| base + f.0 <= now) {
            picture = self.video.pop_front();
        }
        if let Some((pts_ms, jpeg)) = picture {
            out.push(Out::Video { pts_ms, jpeg });
        }
        out
    }
}

/// Width and height from a JPEG's frame header.
pub fn jpeg_dimensions(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 4 || b[0] != 0xFF || b[1] != 0xD8 {
        return None;
    }
    let mut pos = 2;
    while pos + 9 <= b.len() {
        if b[pos] != 0xFF {
            return None;
        }
        let marker = b[pos + 1];
        match marker {
            0xFF => pos += 1,
            0x01 | 0xD0..=0xD8 => pos += 2,
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => {
                let h = u16::from_be_bytes([b[pos + 5], b[pos + 6]]) as u32;
                let w = u16::from_be_bytes([b[pos + 7], b[pos + 8]]) as u32;
                return Some((w, h));
            }
            0xDA | 0xD9 => return None,
            _ => pos += 2 + u16::from_be_bytes([b[pos + 2], b[pos + 3]]) as usize,
        }
    }
    None
}

/// `pts_time` of a `showinfo` log line, in milliseconds.
fn showinfo_pts_ms(line: &str) -> Option<i64> {
    if !line.contains("Parsed_showinfo") {
        return None;
    }
    let rest = &line[line.find("pts_time:")? + 9..];
    let value = rest.split_whitespace().next()?;
    value.parse::<f64>().ok().map(|s| (s * 1000.0).round() as i64)
}

/// Rate cap, scaling and the timestamp log of the live picture.
fn live_filter(o: &LiveOptions) -> String {
    // A little under the frame interval, so a 30 fps source keeps every
    // frame despite timestamp rounding. `select` only ever drops.
    let interval = 0.97 / o.max_fps.clamp(1.0, 60.0);
    format!(
        "select='isnan(prev_selected_t)+gte(t-prev_selected_t,{interval:.4})',scale='min({w},iw)':-2:flags=fast_bilinear,showinfo=checksum=0",
        w = o.width.max(16)
    )
}

/// FFmpeg command line of the live decoder (without the program name).
pub fn live_args(o: &LiveOptions, audio_sink: Option<&str>) -> Vec<String> {
    let q = ((100u32.saturating_sub(o.jpeg_quality as u32)) / 4).clamp(2, 31).to_string();
    let mut a: Vec<String> = Vec::new();
    let mut push = |items: &[&str]| a.extend(items.iter().map(|s| s.to_string()));
    push(&["-hide_banner", "-loglevel", "info", "-nostats", "-nostdin"]);
    push(&["-probesize", "2000000", "-analyzeduration", "1000000"]);
    push(&["-fflags", "+genpts+discardcorrupt+nobuffer", "-flags", "low_delay", "-i", "pipe:0"]);
    push(&["-map", "0:v:0", "-vf", &live_filter(o), "-an", "-fps_mode", "passthrough"]);
    push(&["-c:v", "mjpeg", "-q:v", &q, "-flush_packets", "1", "-f", "image2pipe", "pipe:1"]);
    if let Some(sink) = audio_sink {
        // `first_pts=0` puts sample 0 at time 0 of the same timeline the
        // picture timestamps are on; `async` keeps it there across gaps.
        push(&["-map", "0:a:0", "-vn", "-af", "aresample=async=1:first_pts=0", "-ac", "2", "-ar", "48000"]);
        push(&["-c:a", "pcm_f32le", "-flush_packets", "1", "-f", "f32le", sink]);
    }
    a
}

// ── Decoder process ─────────────────────────────────────────────────

enum Item {
    Video { pts_ms: i64, jpeg: Bytes },
    Audio { pts_ms: i64, samples: LiveAudio },
}

struct Proc {
    child: Child,
    input: mpsc::Sender<Bytes>,
    tasks: Vec<JoinHandle<()>>,
    started: Instant,
    /// The decoder fell behind or its pipe closed.
    broken: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.child.start_kill();
        for t in &self.tasks {
            t.abort();
        }
    }
}

impl Proc {
    async fn spawn(program: &Path, opts: &LiveOptions, with_audio: bool, emit: Emit) -> std::io::Result<Self> {
        let listener = if with_audio { tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok() } else { None };
        let sink = listener.as_ref().and_then(|l| l.local_addr().ok()).map(|a| format!("tcp://127.0.0.1:{}", a.port()));
        let args = live_args(opts, sink.as_deref());
        tracing::debug!(target: "sm_recorder", "live view: ffmpeg {}", args.join(" "));
        let mut child = ffmpeg::command(program).args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
        let broken = Arc::new(AtomicBool::new(false));
        let mut tasks = Vec::new();
        let (items, item_rx) = std::sync::mpsc::channel::<Item>();

        // stdin: media bytes
        let (input, mut input_rx) = mpsc::channel::<Bytes>(128);
        if let Some(mut stdin) = child.stdin.take() {
            let broken = broken.clone();
            tasks.push(tokio::spawn(async move {
                while let Some(bytes) = input_rx.recv().await {
                    if stdin.write_all(&bytes).await.is_err() {
                        broken.store(true, Ordering::Relaxed);
                        break;
                    }
                }
            }));
        }

        // stderr: one showinfo line per frame, in frame order
        let (pts_tx, mut pts_rx) = mpsc::unbounded_channel::<i64>();
        if let Some(stderr) = child.stderr.take() {
            tasks.push(tokio::spawn(async move {
                let mut reader = BufReader::new(stderr);
                let mut line = Vec::new();
                while let Ok(n) = reader.read_until(b'\n', &mut line).await {
                    if n == 0 {
                        break;
                    }
                    if let Some(pts) = showinfo_pts_ms(&String::from_utf8_lossy(&line)) {
                        let _ = pts_tx.send(pts);
                    }
                    line.clear();
                }
            }));
        }

        // stdout: the frames
        if let Some(mut stdout) = child.stdout.take() {
            let items = items.clone();
            let step = (1000.0 / opts.max_fps.clamp(1.0, 60.0)) as i64;
            tasks.push(tokio::spawn(async move {
                let mut splitter = JpegSplitter::default();
                let mut buf = vec![0u8; 256 * 1024];
                let mut last = -step;
                while let Ok(n) = stdout.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    for jpeg in splitter.push(&buf[..n]) {
                        // The filter logs a frame before it is encoded.
                        let pts_ms = match tokio::time::timeout(Duration::from_millis(500), pts_rx.recv()).await {
                            Ok(Some(p)) => p,
                            _ => last + step,
                        };
                        last = pts_ms;
                        let _ = items.send(Item::Video { pts_ms, jpeg: Bytes::from(jpeg) });
                    }
                }
            }));
        }

        // socket: PCM audio, timed by counting samples
        if let Some(listener) = listener {
            let items = items.clone();
            tasks.push(tokio::spawn(async move {
                let Ok(Ok((mut sock, _))) = tokio::time::timeout(Duration::from_secs(60), listener.accept()).await else { return };
                let mut buf = vec![0u8; 8 * 1024];
                let mut pending: Vec<u8> = Vec::new();
                let mut frames = 0u64;
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    pending.extend_from_slice(&buf[..n]);
                    // whole stereo frames only (8 bytes)
                    let usable = pending.len() / 8 * 8;
                    if usable == 0 {
                        continue;
                    }
                    let samples: Vec<f32> = pending[..usable].chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
                    pending.drain(..usable);
                    let pts_ms = (frames * 1000 / 48_000) as i64;
                    frames += (usable / 8) as u64;
                    let _ = items.send(Item::Audio { pts_ms, samples: samples.into() });
                }
            }));
        }
        drop(items);

        // The playout clock. A thread of its own: async timers are only
        // as fine as the system tick (15.6 ms on Windows), which at 30 fps
        // shows as judder; a sleeping thread gets a high-resolution timer.
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::Builder::new().name("live-pacer".into()).spawn(move || {
            let epoch = Instant::now();
            let now_ms = move || epoch.elapsed().as_millis() as i64;
            let mut pacer = Pacer::default();
            let mut open = true;
            while !stopped.load(Ordering::Relaxed) {
                while open {
                    match item_rx.try_recv() {
                        Ok(Item::Video { pts_ms, jpeg }) => {
                            let before = pacer.rebuffers;
                            pacer.push_video(now_ms(), pts_ms, jpeg);
                            if pacer.rebuffers != before {
                                emit(RecorderEvent::Log { level: Level::DEBUG, message: format!("live view: picture ran dry or jumped, buffering again ({} so far)", pacer.rebuffers) });
                            }
                        }
                        Ok(Item::Audio { pts_ms, samples }) => pacer.push_audio(pts_ms, samples),
                        Err(std::sync::mpsc::TryRecvError::Empty) => break,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => open = false,
                    }
                }
                let now = now_ms();
                let due = pacer.next_due();
                if !open && due.is_none() {
                    break;
                }
                if due.is_none_or(|d| d > now) {
                    // New data is looked at every few milliseconds.
                    let nap = due.map_or(4, |d| (d - now).clamp(1, 4));
                    std::thread::sleep(Duration::from_millis(nap as u64));
                    continue;
                }
                for out in pacer.pop_due(now) {
                    match out {
                        Out::Audio(samples) => emit(RecorderEvent::LiveAudio(samples)),
                        Out::Video { pts_ms, jpeg } => {
                            let (width, height) = jpeg_dimensions(&jpeg).unwrap_or((0, 0));
                            emit(RecorderEvent::Live(PreviewFrame {
                                rgba: Bytes::new(),
                                width,
                                height,
                                version: LIVE_VERSION.fetch_add(1, Ordering::Relaxed) + 1,
                                jpeg: Some(jpeg),
                                pts_ms: Some(pts_ms),
                            }));
                        }
                    }
                }
            }
        })?;

        Ok(Self { child, input, tasks, started: Instant::now(), broken, stop })
    }

    fn feed(&self, bytes: &Bytes) {
        if self.input.try_send(bytes.clone()).is_err() {
            self.broken.store(true, Ordering::Relaxed);
        }
    }

    fn dead(&mut self) -> bool {
        self.broken.load(Ordering::Relaxed) || !matches!(self.child.try_wait(), Ok(None))
    }
}

// ── Tier control ────────────────────────────────────────────────────

fn is_fmp4_init(b: &[u8]) -> bool {
    b.len() >= 8 && (&b[4..8] == b"ftyp" || &b[4..8] == b"moov")
}

/// Starts and stops the live decoder with the demand and keeps what a
/// new decoder needs to start at once.
pub(crate) struct LiveTier {
    demand: LiveDemand,
    changes: tokio::sync::watch::Receiver<usize>,
    opts: LiveOptions,
    program: PathBuf,
    emit: Emit,
    log: LogFn,
    enabled: bool,
    init: Option<Bytes>,
    recent: VecDeque<Bytes>,
    proc: Option<Proc>,
    idle_since: Option<Instant>,
    with_audio: bool,
    failures: u32,
    retry_at: Option<Instant>,
}

impl LiveTier {
    pub fn new(demand: LiveDemand, opts: LiveOptions, program: &Path, enabled: bool, emit: Emit, log: LogFn) -> Self {
        let changes = demand.subscribe();
        Self {
            demand,
            changes,
            opts,
            program: program.to_path_buf(),
            emit,
            log,
            enabled,
            init: None,
            recent: VecDeque::new(),
            proc: None,
            idle_since: None,
            with_audio: true,
            failures: 0,
            retry_at: None,
        }
    }

    /// Resolves when a viewer came or went.
    pub async fn changed(&mut self) {
        if self.changes.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// The bytes that were just handed to the muxer.
    pub async fn chunk(&mut self, bytes: &Bytes) {
        if !self.enabled {
            return;
        }
        if is_fmp4_init(bytes) {
            // New muxer or new stream parameters: a new timeline.
            self.init = Some(bytes.clone());
            self.recent.clear();
            self.proc = None;
        } else {
            self.recent.push_back(bytes.clone());
            while self.recent.len() > RECENT_CHUNKS || self.recent.iter().map(|b| b.len()).sum::<usize>() > RECENT_BYTES {
                if self.recent.len() == 1 {
                    break;
                }
                self.recent.pop_front();
            }
            if let Some(p) = &self.proc {
                p.feed(bytes);
            }
        }
        self.upkeep().await;
    }

    /// The source was replaced (reconnect): timestamps and continuity
    /// counters may not line up for a decoder that is already running.
    pub fn resync(&mut self) {
        self.recent.clear();
        self.proc = None;
    }

    /// Start or stop the decoder as needed. Cheap; call it often.
    pub async fn upkeep(&mut self) {
        if !self.enabled {
            return;
        }
        let now = Instant::now();
        if let Some(p) = self.proc.as_mut() {
            if p.dead() {
                let ran = p.started.elapsed();
                self.proc = None;
                self.failures += 1;
                if ran < Duration::from_secs(8) && self.with_audio {
                    // Most likely a stream without an audio track.
                    self.with_audio = false;
                    self.retry_at = Some(now);
                } else {
                    self.retry_at = Some(now + Duration::from_secs(self.failures.min(10) as u64));
                }
                (self.log)(Level::DEBUG, format!("live view: decoder stopped after {:.1}s", ran.as_secs_f32()));
            } else if p.started.elapsed() > Duration::from_secs(30) {
                self.failures = 0;
            }
        }
        if self.demand.viewers() > 0 {
            self.idle_since = None;
            let ready = !self.recent.is_empty() && self.retry_at.is_none_or(|t| now >= t);
            if self.proc.is_none() && ready {
                match Proc::spawn(&self.program, &self.opts, self.with_audio, self.emit.clone()).await {
                    Ok(p) => {
                        if let Some(init) = &self.init {
                            p.feed(init);
                        }
                        for b in &self.recent {
                            p.feed(b);
                        }
                        (self.log)(
                            Level::DEBUG,
                            format!("live view: decoder started (pid {}, {}px, up to {} fps)", p.child.id().unwrap_or(0), self.opts.width, self.opts.max_fps),
                        );
                        self.proc = Some(p);
                    }
                    Err(e) => {
                        self.failures += 1;
                        self.retry_at = Some(now + Duration::from_secs(5));
                        (self.log)(Level::WARN, format!("live view: cannot start the decoder: {e}"));
                    }
                }
            }
        } else if self.proc.is_some() {
            let since = *self.idle_since.get_or_insert(now);
            if now.duration_since(since) >= self.opts.linger {
                self.proc = None;
                self.idle_since = None;
                (self.log)(Level::DEBUG, "live view: no viewers left, decoder stopped".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn jpeg(tag: u8) -> Bytes {
        Bytes::from(vec![tag])
    }

    #[test]
    fn frames_of_a_burst_are_released_by_timestamp() {
        let mut p = Pacer::default();
        // One segment decoded at once: 30 frames within 30 ms.
        for i in 0..30i64 {
            p.push_video(1000 + i, 5000 + i * 33, jpeg(i as u8));
        }
        assert_eq!(p.next_due(), Some(1000 + CUSHION_MS));
        assert!(p.pop_due(1000 + CUSHION_MS - 1).is_empty());
        let mut shown = Vec::new();
        for now in (1000 + CUSHION_MS)..(1000 + CUSHION_MS + 1000) {
            for out in p.pop_due(now) {
                if let Out::Video { pts_ms, .. } = out {
                    shown.push((now, pts_ms));
                }
            }
        }
        assert_eq!(shown.len(), 30);
        // Every frame exactly on its timestamp: 33 ms apart.
        assert!(shown.windows(2).all(|w| w[1].0 - w[0].0 == 33));
        assert_eq!(p.rebuffers, 0);
    }

    #[test]
    fn a_late_segment_rebuilds_the_cushion_once() {
        let mut p = Pacer::default();
        p.push_video(0, 0, jpeg(0));
        assert_eq!(p.pop_due(CUSHION_MS).len(), 1);
        // The next frame should have been shown at 33 + cushion, but
        // only arrives a second later.
        p.push_video(1500, 33, jpeg(1));
        assert_eq!(p.rebuffers, 1);
        assert_eq!(p.next_due(), Some(1500 + REBUFFER_MS));
        // Frames that follow in time keep the new clock.
        p.push_video(1501, 66, jpeg(2));
        assert_eq!(p.rebuffers, 1);
        assert_eq!(p.pop_due(1500 + REBUFFER_MS).len(), 1);
        assert_eq!(p.next_due(), Some(1500 + REBUFFER_MS + 33));
    }

    #[test]
    fn audio_leads_the_picture_and_stale_audio_is_dropped() {
        let mut p = Pacer::default();
        let a: LiveAudio = vec![0.0f32; 4].into();
        p.push_audio(0, a.clone());
        assert_eq!(p.next_due(), None, "nothing plays before the first picture");
        p.push_video(100, 0, jpeg(0));
        assert_eq!(p.next_due(), Some(100 + CUSHION_MS - AUDIO_LEAD_MS));
        assert_eq!(p.pop_due(100 + CUSHION_MS - AUDIO_LEAD_MS), vec![Out::Audio(a.clone())]);
        assert_eq!(p.pop_due(100 + CUSHION_MS).len(), 1);
        // Audio from long ago is not played.
        p.push_audio(40, a);
        assert!(p.pop_due(100 + CUSHION_MS + 2000).is_empty());
    }

    #[test]
    fn falling_far_behind_skips_ahead() {
        let mut p = Pacer::default();
        // Twenty seconds of frames arrive at once (stall, then catch-up).
        for i in 0..600i64 {
            p.push_video(0, i * 33, jpeg(0));
        }
        assert!(p.rebuffers >= 1);
        // The oldest seconds are gone; what is shown next is recent.
        let out = p.pop_due(50);
        assert!(matches!(out.last(), Some(Out::Video { pts_ms, .. }) if *pts_ms > 12_000), "{out:?}");
        assert!(p.video.len() < 250);
    }

    #[test]
    fn timestamp_jump_starts_a_new_clock() {
        let mut p = Pacer::default();
        p.push_video(0, 50_000, jpeg(0));
        p.push_video(10, 50_033, jpeg(1));
        p.push_video(20, 100, jpeg(2));
        assert_eq!(p.rebuffers, 1);
        assert_eq!(p.next_due(), Some(20 + REBUFFER_MS));
    }

    #[test]
    fn parses_showinfo_and_jpeg_headers() {
        let line = "[Parsed_showinfo_2 @ 000001] n:   4 pts:  12012 pts_time:0.133467 duration:   3003 duration_time:0.0334 fmt:yuvj420p";
        assert_eq!(showinfo_pts_ms(line), Some(133));
        assert_eq!(showinfo_pts_ms("frame=  10 fps=0.0 pts_time:1"), None);
        // SOI, APP0 (length 4), SOF0 with 540x960
        let j = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x02, 0x1C, 0x03, 0xC0, 0x03];
        assert_eq!(jpeg_dimensions(&j), Some((960, 540)));
        assert_eq!(jpeg_dimensions(&[0u8; 8]), None);
    }

    #[test]
    fn arguments() {
        let a = live_args(&LiveOptions::default(), Some("tcp://127.0.0.1:9"));
        let joined = a.join(" ");
        assert!(joined.contains("scale='min(960,iw)':-2"));
        assert!(joined.contains("gte(t-prev_selected_t,0.0323)"));
        assert!(joined.contains("-f image2pipe pipe:1"));
        assert!(joined.ends_with("-f f32le tcp://127.0.0.1:9"));
        assert!(!live_args(&LiveOptions::default(), None).join(" ").contains("f32le"));
        assert!(is_fmp4_init(b"\0\0\0\x18ftypiso5"));
        assert!(!is_fmp4_init(b"\0\0\0\x18moof...."));
    }
}
