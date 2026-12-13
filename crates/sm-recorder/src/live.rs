//! Smooth live view, on demand.
//!
//! The recording muxer only produces the cheap tile preview (keyframes, a
//! couple of frames per second). While somebody watches a bot
//! (`RecordRequest::live` has viewers) an in-process decoder thread is fed
//! the very same bytes the muxer gets: sm-media demuxes them, sm-decode
//! decodes every frame (NVDEC / OpenH264 / pure-Rust HEVC) to scaled JPEG
//! and the AAC audio to 48 kHz stereo PCM. The recording itself is never
//! touched: starting, stopping or a failure of this decoder cannot disturb
//! the file, and every decoder call is panic-guarded.
//!
//! Segments arrive in bursts and decode faster than real time, so frames
//! and audio pass through a [`Pacer`]: a playout clock tied to the media
//! timestamps releases them at the moment they should be shown. Viewers
//! get [`RecorderEvent::Live`] and [`RecorderEvent::LiveAudio`] already
//! evenly spaced.

use bytes::Bytes;
use sm_core::recorder::{LiveAudio, LiveDemand, RecorderEvent};
use sm_core::PreviewFrame;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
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

/// Decoder settings of the live picture: every frame, rate-capped a little
/// under the frame interval (so a 30 fps source keeps every frame despite
/// timestamp rounding), bilinear scaling, GPU decode when available.
fn decoder_options(o: &LiveOptions) -> sm_decode::LiveOptions {
    sm_decode::LiveOptions {
        width: o.width.max(16),
        fps: o.max_fps.clamp(1.0, 60.0) / 0.97,
        keyframes_only: false,
        skip_black: false,
        scaler: sm_decode::frame::Scaler::Bilinear,
    }
}

// ── Decoder thread ──────────────────────────────────────────────────

enum Item {
    Video { pts_ms: i64, jpeg: Bytes },
    Audio { pts_ms: i64, samples: LiveAudio },
}

struct Proc {
    input: std::sync::mpsc::SyncSender<Bytes>,
    started: Instant,
    /// The decoder fell behind, gave up, or its thread ended.
    broken: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
}

impl Drop for Proc {
    fn drop(&mut self) {
        // The decoder thread ends when the input channel closes (with this
        // struct); the pacer thread checks `stop`.
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Milliseconds of a packet timestamp.
fn ms(pts: i64, timescale: u32) -> i64 {
    (pts as i128 * 1000 / timescale.max(1) as i128) as i64
}

/// The decoder thread: bytes -> sm-media demuxer -> picture and sound.
fn decode_loop(input: std::sync::mpsc::Receiver<Bytes>, opts: LiveOptions, with_audio: bool, items: std::sync::mpsc::Sender<Item>, broken: Arc<AtomicBool>, log: LogFn) {
    use sm_media::{DemuxEvent, TrackKind};
    let mut head: Vec<u8> = Vec::new();
    let mut demux: Option<Box<dyn sm_media::Demuxer>> = None;
    let mut video = sm_decode::LiveDecoder::new(decoder_options(&opts));
    let mut video_track: Option<(u32, u32)> = None; // (id, timescale)
    let mut audio: Option<(sm_decode::audio::AudioDecoder48k, u32)> = None;
    let mut origin: Option<i64> = None;
    let mut events = Vec::new();
    let mut warned = false;
    let mut described = false;
    while let Ok(bytes) = input.recv() {
        if demux.is_none() {
            head.extend_from_slice(&bytes);
            match sm_media::detect(&head).and_then(sm_media::demux::for_container) {
                Some(mut d) => {
                    d.push(&std::mem::take(&mut head), &mut events);
                    demux = Some(d);
                }
                None if head.len() > (2 << 20) => {
                    log(Level::WARN, "live view unavailable: the stream container is not recognised".into());
                    break;
                }
                None => continue,
            }
        } else if let Some(d) = demux.as_mut() {
            d.push(&bytes, &mut events);
        }
        for ev in events.drain(..) {
            match ev {
                DemuxEvent::Streams(_) => {}
                DemuxEvent::Tracks(tracks) => {
                    for t in &tracks {
                        match t.kind {
                            TrackKind::Video if video_track.is_none_or(|(id, _)| id == t.id) => {
                                video.set_track(t);
                                video_track = Some((t.id, t.timescale));
                                described = false;
                                if !video.active() && !warned {
                                    warned = true;
                                    log(Level::WARN, format!("live view unavailable: no decoder for {:?} video", t.codec));
                                }
                            }
                            TrackKind::Audio if with_audio && audio.as_ref().is_none_or(|(a, _)| a.track() == t.id) => {
                                audio = sm_decode::audio::AudioDecoder48k::for_track(t).map(|a| (a, t.timescale));
                            }
                            _ => {}
                        }
                    }
                }
                DemuxEvent::Packet(p) => {
                    if video_track.is_some_and(|(id, _)| id == p.track) {
                        let ts = video_track.map_or(90_000, |v| v.1);
                        let base = *origin.get_or_insert(ms(p.pts, ts));
                        if let Some(img) = video.push(&p) {
                            if !described {
                                // The backend (GPU / CPU) is picked at the first packet.
                                described = true;
                                log(Level::INFO, format!("live view: decoding {}", video.describe()));
                            }
                            if let Some(jpeg) = img.jpeg(opts.jpeg_quality) {
                                let _ = items.send(Item::Video { pts_ms: ms(img.pts, ts) - base, jpeg: Bytes::from(jpeg) });
                            }
                        }
                    } else if let Some((a, ts)) = audio.as_mut().filter(|(a, _)| a.track() == p.track) {
                        let pts_ms = ms(p.pts, *ts);
                        let base = *origin.get_or_insert(pts_ms);
                        let samples = a.decode(&p);
                        if !samples.is_empty() {
                            let _ = items.send(Item::Audio { pts_ms: pts_ms - base, samples: samples.into() });
                        }
                    }
                }
            }
        }
    }
    broken.store(true, Ordering::Relaxed);
}

impl Proc {
    fn spawn(opts: &LiveOptions, with_audio: bool, emit: Emit, log: LogFn) -> std::io::Result<Self> {
        let broken = Arc::new(AtomicBool::new(false));
        let (items, item_rx) = std::sync::mpsc::channel::<Item>();
        let (input, input_rx) = std::sync::mpsc::sync_channel::<Bytes>(128);
        {
            let (opts, broken) = (opts.clone(), broken.clone());
            std::thread::Builder::new().name("live-decode".into()).spawn(move || decode_loop(input_rx, opts, with_audio, items, broken, log))?;
        }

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

        Ok(Self { input, started: Instant::now(), broken, stop })
    }

    fn feed(&self, bytes: &Bytes) {
        if self.input.try_send(bytes.clone()).is_err() {
            // Full (the decoder cannot keep up) or closed (it gave up).
            self.broken.store(true, Ordering::Relaxed);
        }
    }

    fn dead(&mut self) -> bool {
        self.broken.load(Ordering::Relaxed)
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
    pub fn new(demand: LiveDemand, opts: LiveOptions, enabled: bool, emit: Emit, log: LogFn) -> Self {
        let changes = demand.subscribe();
        Self {
            demand,
            changes,
            opts,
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
                match Proc::spawn(&self.opts, self.with_audio, self.emit.clone(), self.log.clone()) {
                    Ok(p) => {
                        if let Some(init) = &self.init {
                            p.feed(init);
                        }
                        for b in &self.recent {
                            p.feed(b);
                        }
                        (self.log)(
                            Level::DEBUG,
                            format!("live view: decoder started (in-process, {}px, up to {} fps)", self.opts.width, self.opts.max_fps),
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
    fn parses_jpeg_headers() {
        // SOI, APP0 (length 4), SOF0 with 540x960
        let j = [0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x02, 0x1C, 0x03, 0xC0, 0x03];
        assert_eq!(jpeg_dimensions(&j), Some((960, 540)));
        assert_eq!(jpeg_dimensions(&[0u8; 8]), None);
    }

    #[test]
    fn decoder_settings() {
        let d = decoder_options(&LiveOptions::default());
        assert_eq!(d.width, 960);
        assert!(!d.keyframes_only);
        // 30 fps sources keep every frame: the cap sits a little above 30.
        assert!(d.fps > 30.0 && d.fps < 31.5);
        assert!(is_fmp4_init(b"\0\0\0\x18ftypiso5"));
        assert!(!is_fmp4_init(b"\0\0\0\x18moof...."));
    }

    /// The whole decoder thread on a real TS stream: frames and audio come
    /// out, timed from zero, and garbage before / inside it is survived.
    #[test]
    fn decodes_a_transport_stream() {
        let Ok(ts) = std::fs::read(std::env::var("SM_LIVE_TS").unwrap_or_default()) else { return };
        let (tx, rx) = std::sync::mpsc::sync_channel::<Bytes>(1024);
        let (items, item_rx) = std::sync::mpsc::channel::<Item>();
        let broken = Arc::new(AtomicBool::new(false));
        let log: LogFn = Arc::new(|_, _| {});
        let opts = LiveOptions::default();
        let h = std::thread::spawn({
            let broken = broken.clone();
            move || decode_loop(rx, opts, true, items, broken, log)
        });
        for chunk in ts.chunks(64 * 1024) {
            tx.send(Bytes::copy_from_slice(chunk)).unwrap();
        }
        drop(tx);
        h.join().unwrap();
        let (mut v, mut a) = (0, 0);
        while let Ok(i) = item_rx.try_recv() {
            match i {
                Item::Video { pts_ms, jpeg } => {
                    assert!(pts_ms >= -1000);
                    assert!(jpeg_dimensions(&jpeg).is_some());
                    v += 1;
                }
                Item::Audio { .. } => a += 1,
            }
        }
        assert!(v > 10 && a > 10, "video {v} audio {a}");
    }
}
