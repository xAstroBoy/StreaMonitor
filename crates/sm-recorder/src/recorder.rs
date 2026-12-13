//! Native HLS recorder (port of src/downloaders/hls_recorder.cpp).
//!
//! Design: segments are fetched here (site headers, playlist rewrite hook)
//! and piped into an `ffmpeg` child that remuxes or transcodes. A second
//! FFmpeg output produces the live preview frames.
//!
//! One show, one file. The muxer (FFmpeg child + its stdin) outlives the
//! source: when the playlist disappears, errors out, ends or stops
//! delivering, the file stays open while a fresh stream is requested from
//! the site plugin with a backoff, for up to `AppConfig::resume_grace_sec`.
//! The new segments go into the same muxer; [`crate::feeder::Continuity`]
//! drops what was already written and keeps the timeline monotonic.
//!
//! A second file is only started when it cannot be avoided, and the log
//! says why:
//! - the configured size/duration limit was reached (`RecordOutcome::Chunk`,
//!   the caller opens the next file);
//! - stream copy and the stream changed codec parameters or resolution:
//!   the recording continues in `name_part2.ext` (`Started` is emitted
//!   for it). When transcoding, the new format is scaled to the first
//!   resolution and stays in the same file.
//!
//! When the muxer itself has to be restarted (FFmpeg died or froze) the
//! file is written in *pieces* (`name.piece02.ext`) that are joined by
//! stream copy at the end.

use crate::feeder::{self, Continuity, FeedEnd, Feeder, FeederConfig, StartError};
use crate::ffmpeg::{self, Input, Plan, PreviewOptions, Session};
use crate::live::LiveTier;
use crate::http::{Fetcher, NetFetcher, SiteFetcher};
use crate::logic::{is_portrait, reconnect_delay, restart_backoff, ChunkPolicy, OrientationWatch, SpeedTracker, Stall, StallDetector};
use bytes::Bytes;
use sm_core::config::{AppConfig, ResolutionSelect};
use sm_core::recorder::{RecordOutcome, RecordRequest, RecorderEvent};
use sm_core::site::{SitePlugin, StreamSource};
use sm_core::{EncoderType, RecordingStats, VrConfig};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::Level;

/// Receives live audio: interleaved stereo f32 samples at 48 kHz.
pub type AudioSink = Arc<dyn Fn(&[f32]) + Send + Sync>;

/// Optional knobs of [`crate::record_with`]. `Default` gives exactly what
/// [`crate::record`] does.
#[derive(Clone, Default)]
pub struct RecorderOptions {
    /// Live preview settings. `None`: defaults, enabled by
    /// `AppConfig::enable_preview_capture`.
    pub preview: Option<PreviewOptions>,
    /// HTTP client for playlists and segments. `None`: the plugin's own
    /// client (`SitePlugin::fetcher()`), else a [`NetFetcher`]
    /// (browser-impersonating `sm-net` client) going out through
    /// `SitePlugin::proxy_url()`.
    pub fetcher: Option<Arc<dyn Fetcher>>,
    /// Live audio for the stream view. Adds a PCM output to FFmpeg; the
    /// stream must have an audio track.
    pub audio: Option<AudioSink>,
    /// Keep `name.pieceNN.ext` files instead of joining them when the
    /// muxer had to be restarted.
    pub keep_parts: bool,
    /// Settings of the on-demand smooth live view (`RecordRequest::live`).
    /// `None`: defaults.
    pub live: Option<crate::live::LiveOptions>,
}

type LogFn = Arc<dyn Fn(Level, String) + Send + Sync>;

enum PartEnd {
    Cancelled,
    /// No recordable stream within the grace window.
    StreamEnded,
    /// Size/duration limit reached.
    Chunk,
    /// The stream continues in a format this muxer cannot take.
    NewPart { why: String },
    /// The muxer has to be restarted.
    Restart { why: String },
    /// DRM-protected stream: nothing more can be recorded.
    Drm { what: String },
}

const DRM_MESSAGE: &str = "DRM-protected stream, cannot record";

/// Everything a (re)connect needs, owned, so attempts can run as tasks
/// while the muxer loop keeps ticking.
#[derive(Clone)]
struct Connector {
    http: Arc<dyn Fetcher>,
    site: Arc<dyn SitePlugin>,
    select: ResolutionSelect,
    continuity: Arc<Continuity>,
    cancel: CancellationToken,
    log: LogFn,
    single_use_master: bool,
}

type Connected = (Result<Feeder, StartError>, StreamSource);

impl Connector {
    fn config(&self, source: StreamSource) -> FeederConfig {
        FeederConfig {
            http: self.http.clone(),
            site: self.site.clone(),
            monitor_master: source.master_url.is_some() || self.single_use_master,
            source,
            select: self.select,
            continuity: self.continuity.clone(),
            cancel: self.cancel.clone(),
            log: self.log.clone(),
        }
    }

    async fn start(&self, source: &StreamSource) -> Result<Feeder, StartError> {
        feeder::start(self.config(source.clone())).await
    }

    /// One reconnect attempt: a freshly issued stream first (new token,
    /// new CDN node, new playlist), then the last known one. Returns the
    /// source the result belongs to.
    async fn reconnect(self, last: StreamSource) -> Connected {
        let fresh = tokio::time::timeout(Duration::from_secs(20), self.site.fresh_stream(&self.select)).await.ok().flatten().filter(|s| !s.media_url.is_empty());
        if let Some(src) = fresh {
            let same = src.media_url == last.media_url;
            match self.start(&src).await {
                Ok(f) => return (Ok(f), src),
                Err(e @ (StartError::Incompatible(_) | StartError::Drm(_))) => return (Err(e), src),
                Err(e) if same => return (Err(e), src),
                Err(_) => {}
            }
        }
        (self.start(&last).await, last)
    }
}

struct Shared<'a> {
    cfg: &'a AppConfig,
    req: &'a RecordRequest,
    chunk: ChunkPolicy,
    started: Instant,
    log: LogFn,
    direct: bool,
    transcode: bool,
    http: Arc<dyn Fetcher>,
    connector: Connector,
    /// How long the file is kept open without a source.
    grace: Duration,
}

/// The source is gone and the file is being kept open.
struct Outage {
    since: Instant,
    attempts: u32,
    next_try: Instant,
    task: Option<JoinHandle<Connected>>,
    /// A feeder is connected but has not delivered anything yet.
    connected_at: Option<Instant>,
}

/// Output file number `index` of a recording: the output itself, then
/// `name_part2.ext`, `name_part3.ext`, ... (only when the stream changed
/// to a format that cannot continue in the same file).
pub fn part_path(output: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return output.to_path_buf();
    }
    let stem = output.file_stem().and_then(|s| s.to_str()).unwrap_or("recording");
    let ext = output.extension().and_then(|s| s.to_str()).unwrap_or("mkv");
    output.with_file_name(format!("{stem}_part{}.{ext}", index + 1))
}

/// Temporary piece `index` of one output file (muxer restarts); piece 0
/// is the file itself.
fn piece_path(file: &Path, index: usize) -> PathBuf {
    if index == 0 {
        return file.to_path_buf();
    }
    let stem = file.file_stem().and_then(|s| s.to_str()).unwrap_or("recording");
    let ext = file.extension().and_then(|s| s.to_str()).unwrap_or("mkv");
    file.with_file_name(format!("{stem}.piece{:02}.{ext}", index + 1))
}

async fn recv_opt(feeder: &mut Option<Feeder>) -> Option<Bytes> {
    match feeder {
        Some(f) => f.rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Result of the running reconnect attempt, if there is one.
async fn connect_result(outage: &mut Option<Outage>) -> Option<Connected> {
    let Some(task) = outage.as_mut().and_then(|o| o.task.as_mut()) else {
        return std::future::pending().await;
    };
    let result = task.await.ok();
    if let Some(o) = outage.as_mut() {
        o.task = None;
    }
    result
}

async fn sleep_or_cancel(req: &RecordRequest, d: Duration) {
    tokio::select! {
        _ = tokio::time::sleep(d) => {}
        _ = req.cancel.cancelled() => {}
    }
}

/// Accept FFmpeg's PCM connection and forward samples to the sink.
async fn audio_listener(sink: AudioSink) -> Option<(String, JoinHandle<()>)> {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.ok()?;
    let port = listener.local_addr().ok()?.port();
    let task = tokio::spawn(async move {
        let Ok(Ok((mut sock, _))) = tokio::time::timeout(Duration::from_secs(120), listener.accept()).await else { return };
        let mut buf = vec![0u8; 16 * 1024];
        let mut pending: Vec<u8> = Vec::new();
        let mut samples: Vec<f32> = Vec::new();
        while let Ok(n) = sock.read(&mut buf).await {
            if n == 0 {
                break;
            }
            pending.extend_from_slice(&buf[..n]);
            // whole stereo frames only (8 bytes)
            let usable = pending.len() / 8 * 8;
            samples.clear();
            samples.extend(pending[..usable].chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])));
            pending.drain(..usable);
            if !samples.is_empty() {
                sink(&samples);
            }
        }
    });
    Some((format!("tcp://127.0.0.1:{port}"), task))
}

struct PartResult {
    end: PartEnd,
    /// Media time written to this part.
    media_us: i64,
    ran: Duration,
}

/// The source stopped: open (or continue) an outage. `false` when the
/// file must be closed right away because no grace window is configured.
fn lose_source(sh: &Shared<'_>, outage: &mut Option<Outage>, why: &str, immediate: bool) -> bool {
    let now = Instant::now();
    match outage {
        Some(o) => {
            o.connected_at = None;
            o.attempts += 1;
            o.next_try = now + reconnect_delay(o.attempts);
            true
        }
        None if sh.grace.is_zero() => {
            (sh.log)(Level::INFO, format!("Stream interrupted ({why}) - closing the file (resume_grace_sec is 0)"));
            false
        }
        None => {
            (sh.log)(Level::WARN, format!("Stream interrupted ({why}) - keeping the file open and reconnecting for up to {}s", sh.grace.as_secs()));
            let wait = if immediate { Duration::ZERO } else { reconnect_delay(0) };
            *outage = Some(Outage { since: now, attempts: 0, next_try: now + wait, task: None, connected_at: None });
            true
        }
    }
}

/// Feed one FFmpeg session until something ends it, then close the file.
/// Source interruptions are bridged here: the session stays open while
/// the source is reconnected.
#[allow(clippy::too_many_arguments)]
async fn run_part(
    sh: &Shared<'_>,
    feeder: &mut Option<Feeder>,
    source: &mut StreamSource,
    mut session: Session,
    prior_bytes: u64,
    stats: &mut RecordingStats,
    dims: &mut Option<(u32, u32)>,
    watch: &mut Option<OrientationWatch>,
    live: &mut LiveTier,
) -> PartResult {
    let cfg = sh.cfg;
    let emit = &sh.req.events;
    let part_started = Instant::now();
    let mut stall = StallDetector::new(part_started);
    let mut speed = SpeedTracker::new(Duration::from_secs(30));
    let write_timeout = Duration::from_secs(cfg.ffmpeg.rw_timeout_sec.max(1) as u64 * 6);
    // A reconnected source that delivers nothing for this long is dropped.
    let silent_limit = Duration::from_secs(cfg.ffmpeg.suspect_stall_sec.clamp(5, 15) as u64);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut media_us = 0i64;
    let mut outage: Option<Outage> = None;

    let end = loop {
        tokio::select! {
            biased;
            _ = sh.req.cancel.cancelled() => break PartEnd::Cancelled,
            _ = live.changed() => live.upkeep().await,
            data = recv_opt(feeder) => match data {
                Some(bytes) => {
                    let now = Instant::now();
                    if let Some(o) = outage.take() {
                        live.resync();
                        (sh.log)(Level::INFO, format!("Stream is back after {}s - continuing the same file", now.duration_since(o.since).as_secs()));
                        stall = StallDetector::new(now);
                        speed = SpeedTracker::new(Duration::from_secs(30));
                    }
                    stall.on_feed(now);
                    let ok = tokio::select! {
                        ok = session.write(&bytes, write_timeout) => ok,
                        _ = sh.req.cancel.cancelled() => break PartEnd::Cancelled,
                    };
                    if !ok {
                        let summary = session.progress.lock().error_summary();
                        break PartEnd::Restart { why: format!("ffmpeg stopped accepting data: {summary}") };
                    }
                    // Same bytes for the live view, when someone watches.
                    live.chunk(&bytes).await;
                }
                None => {
                    let end = feeder.as_ref().and_then(|f| *f.shared.end.lock());
                    if let Some(f) = feeder.take() {
                        f.stop().await;
                    }
                    let why = match end {
                        Some(FeedEnd::FormatChanged) => break PartEnd::NewPart { why: "the stream switched to different codec parameters".into() },
                        Some(FeedEnd::Drm) => break PartEnd::Drm { what: "the stream switched to encrypted segments".into() },
                        Some(FeedEnd::Stopped) if sh.req.cancel.is_cancelled() => break PartEnd::Cancelled,
                        Some(FeedEnd::StreamEnded) => "playlist ended or went away",
                        Some(FeedEnd::Errors) => "too many playlist errors",
                        _ => "source stopped",
                    };
                    if !lose_source(sh, &mut outage, why, false) {
                        break PartEnd::StreamEnded;
                    }
                }
            },
            result = connect_result(&mut outage) => {
                let now = Instant::now();
                match result {
                    Some((Ok(f), src)) => {
                        *source = src;
                        *feeder = Some(f);
                        if let Some(o) = outage.as_mut() {
                            o.connected_at = Some(now);
                        }
                    }
                    Some((Err(StartError::Incompatible(why)), src)) => {
                        *source = src;
                        break PartEnd::NewPart { why };
                    }
                    Some((Err(StartError::Drm(what)), _)) => break PartEnd::Drm { what },
                    _ => {
                        if let Some(o) = outage.as_mut() {
                            o.attempts += 1;
                            o.next_try = now + reconnect_delay(o.attempts);
                        }
                    }
                }
            },
            _ = tick.tick() => {
                let now = Instant::now();
                live.upkeep().await;
                if let Some(status) = session.exited() {
                    let summary = session.progress.lock().error_summary();
                    if sh.direct {
                        // FFmpeg read the URL itself: ask whether the playlist is still there.
                        let probe = sh.http.get(&source.media_url, &source.headers, Duration::from_secs(8)).await;
                        if !probe.ok() || !probe.text().contains("#EXTM3U") {
                            break PartEnd::StreamEnded;
                        }
                    }
                    break PartEnd::Restart { why: format!("ffmpeg exited ({status}): {summary}") };
                }
                let (out_us, total_size, input_dims) = {
                    let p = session.progress.lock();
                    (p.out_time_us, p.total_size, p.input_dims)
                };
                media_us = out_us;
                let on_disk = std::fs::metadata(&session.output).map(|m| m.len()).unwrap_or(0);
                let file_bytes = on_disk.max(total_size);
                speed.sample(now, file_bytes, out_us);
                if outage.is_none() {
                    if sh.direct {
                        stall.on_feed(now);
                    }
                    stall.on_progress(now, out_us, speed.realtime_ratio(), &cfg.ffmpeg);
                }

                // Actual resolution, as FFmpeg sees it in the bitstream.
                if let Some(d) = input_dims {
                    if *dims != Some(d) {
                        *dims = Some(d);
                        emit(RecorderEvent::Resolution { width: d.0, height: d.1 });
                    }
                }
                if let (Some(d), None) = (*dims, watch.as_ref()) {
                    *watch = Some(OrientationWatch::new(is_portrait(d.0, d.1)));
                }

                stats.bytes_written = prior_bytes + file_bytes;
                stats.duration_sec = sh.started.elapsed().as_secs();
                stats.current_speed = if outage.is_some() { 0.0 } else { speed.bytes_per_sec() / 1024.0 };
                stats.segments_recorded = sh.connector.continuity.segments.load(Ordering::Relaxed);
                if let Some((w, h)) = *dims {
                    stats.recording_width = w;
                    stats.recording_height = h;
                }
                emit(RecorderEvent::Stats(stats.clone()));

                if sh.chunk.reached(stats.bytes_written, sh.started.elapsed()) {
                    (sh.log)(Level::INFO, "Chunk limit reached - closing the file, the recording continues in a new one".into());
                    break PartEnd::Chunk;
                }

                // ── No source: reconnect within the grace window ────────
                if let Some(o) = outage.as_mut() {
                    if now.duration_since(o.since) >= sh.grace {
                        (sh.log)(Level::INFO, format!("No recordable stream for {}s - closing the file", sh.grace.as_secs()));
                        break PartEnd::StreamEnded;
                    }
                    if feeder.is_some() {
                        if o.connected_at.is_some_and(|t| now.duration_since(t) > silent_limit) {
                            // Reachable but stale: look for another one.
                            if let Some(f) = feeder.take() {
                                f.stop().await;
                            }
                            lose_source(sh, &mut outage, "", false);
                        }
                    } else if o.task.is_none() && now >= o.next_try {
                        o.task = Some(tokio::spawn(sh.connector.clone().reconnect(source.clone())));
                    }
                    continue;
                }

                // Master playlist says the camera flipped but the stream we
                // record still has the old orientation: get the new stream.
                if let (Some(f), Some(w)) = (feeder.as_ref(), watch.as_mut()) {
                    let master = match f.shared.master_orientation.load(Ordering::Relaxed) {
                        1 => Some(true),
                        0 => Some(false),
                        _ => None,
                    };
                    if w.observe(master, now) {
                        let (bw, bh) = *f.shared.master_best.lock();
                        *watch = None;
                        if let Some(f) = feeder.take() {
                            f.stop().await;
                        }
                        if !lose_source(sh, &mut outage, &format!("master playlist switched orientation to {bw}x{bh}, fetching the new stream"), true) {
                            break PartEnd::StreamEnded;
                        }
                        continue;
                    }
                }
                match stall.check(now, &cfg.ffmpeg) {
                    None => {}
                    // The source dried up: the muxer is fine, keep it.
                    Some(kind) if !sh.direct && (kind == Stall::NoData || (kind == Stall::LowSpeed && !sh.transcode)) => {
                        stats.stalls_detected += 1;
                        if let Some(f) = feeder.take() {
                            f.stop().await;
                        }
                        if !lose_source(sh, &mut outage, &format!("stall detected ({kind:?})"), true) {
                            break PartEnd::StreamEnded;
                        }
                    }
                    Some(kind) => {
                        stats.stalls_detected += 1;
                        break PartEnd::Restart { why: format!("stall detected ({kind:?})") };
                    }
                }
            }
        }
    };
    if let Some(task) = outage.and_then(|o| o.task) {
        task.abort();
    }
    // Stopped by the user: what is already downloaded still belongs in
    // the file (a slow muxer may be a few segments behind).
    if let (PartEnd::Cancelled, Some(f)) = (&end, feeder.as_mut()) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while let Ok(bytes) = f.rx.try_recv() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !session.write(&bytes, left).await {
                break;
            }
        }
    }

    // Close the file: end of input lets FFmpeg write index + duration.
    let grace = Duration::from_secs(cfg.ffmpeg.graceful_quit_timeout_sec.max(3) as u64);
    let progress = session.progress.clone();
    let output = session.output.clone();
    if !session.finish(grace).await && !matches!(end, PartEnd::Restart { .. }) {
        (sh.log)(Level::WARN, format!("ffmpeg did not exit cleanly for {}: {}", output.display(), progress.lock().error_summary()));
    }
    media_us = media_us.max(progress.lock().out_time_us);
    PartResult { end, media_us, ran: part_started.elapsed() }
}

/// Join the pieces of one output file (stream copy). On any failure the
/// pieces are kept untouched.
async fn join_pieces(cfg: &AppConfig, vr: &VrConfig, target: &Path, pieces: &[PathBuf], log: &LogFn) -> bool {
    let stem = target.file_stem().and_then(|s| s.to_str()).unwrap_or("recording").to_string();
    let ext = target.extension().and_then(|s| s.to_str()).unwrap_or("mkv").to_string();
    let list = target.with_file_name(format!("{stem}.concat.txt"));
    let tmp = target.with_file_name(format!("{stem}.joining.{ext}"));
    let body: String = pieces.iter().map(|p| format!("file '{}'\n", p.to_string_lossy().replace('\\', "/").replace('\'', "'\\''"))).collect();
    if std::fs::write(&list, body).is_err() {
        return false;
    }
    let container = ffmpeg::container_for(target, cfg.container);
    let mut args: Vec<String> = ["-hide_banner", "-loglevel", "error", "-f", "concat", "-safe", "0", "-i"].iter().map(|s| s.to_string()).collect();
    args.push(list.to_string_lossy().into_owned());
    args.extend(["-map", "0", "-c", "copy"].iter().map(|s| s.to_string()));
    args.extend(ffmpeg::mux_output_args(container, vr));
    args.extend(["-y".to_string(), tmp.to_string_lossy().into_owned()]);
    let program = cfg.ffmpeg_path.clone();
    let (ok, err) = tokio::task::spawn_blocking(move || ffmpeg::run_blocking(&program, &args)).await.unwrap_or((false, "join task failed".into()));
    let _ = std::fs::remove_file(&list);
    let expected: u64 = pieces.iter().filter_map(|p| std::fs::metadata(p).ok()).map(|m| m.len()).sum();
    let joined = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    // A joined file much smaller than its pieces lost data: keep the pieces.
    if !ok || joined < expected / 2 {
        log(Level::WARN, format!("Could not join {} recording pieces ({err}); keeping them as separate files", pieces.len()));
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    for p in pieces {
        let _ = std::fs::remove_file(p);
    }
    if let Err(e) = std::fs::rename(&tmp, target) {
        log(Level::WARN, format!("Joined recording left at {}: {e}", tmp.display()));
        return false;
    }
    log(Level::INFO, format!("Joined {} recording pieces into {}", pieces.len(), target.display()));
    true
}

/// Get a source for a new muxer while media is already on disk: the
/// current source first, then reconnect attempts within the grace window.
/// `Err(Some(what))`: the stream is DRM-protected. `Err(None)`: no stream
/// within the grace window, or cancelled.
async fn acquire(sh: &Shared<'_>, source: &mut StreamSource) -> Result<Feeder, Option<String>> {
    let started = Instant::now();
    let mut attempt = 0u32;
    loop {
        if sh.req.cancel.is_cancelled() {
            return Err(None);
        }
        let result = if attempt == 0 { (sh.connector.start(source).await, source.clone()) } else { sh.connector.clone().reconnect(source.clone()).await };
        match result {
            (Ok(f), src) => {
                *source = src;
                return Ok(f);
            }
            (Err(StartError::Drm(what)), _) => return Err(Some(what)),
            _ => {}
        }
        if started.elapsed() >= sh.grace {
            (sh.log)(Level::INFO, format!("No recordable stream for {}s - finishing the recording", sh.grace.as_secs()));
            return Err(None);
        }
        sleep_or_cancel(sh.req, reconnect_delay(attempt)).await;
        attempt += 1;
    }
}

pub(crate) async fn run(cfg: &AppConfig, req: RecordRequest, opts: RecorderOptions) -> RecordOutcome {
    let emit = req.events.clone();
    let log: LogFn = {
        let emit = emit.clone();
        Arc::new(move |level, message| emit(RecorderEvent::Log { level, message }))
    };
    if let Some(dir) = req.output.parent().filter(|d| !d.as_os_str().is_empty()) {
        if let Err(e) = std::fs::create_dir_all(dir) {
            log(Level::ERROR, format!("Cannot create output directory {}: {e}", dir.display()));
            return RecordOutcome::Failed;
        }
    }
    // Signed URLs stay out of the log; the output path identifies the job.
    log(Level::INFO, format!("Starting HLS recording -> {}", req.output.display()));

    // Same browser fingerprint and the same exit as the site plugin:
    // CDNs bind playlist URLs to the client that obtained them.
    // First choice: the plugin's own client; else an equally emulating
    // client through the plugin's proxy.
    let http: Arc<dyn Fetcher> = match (opts.fetcher.clone(), req.site.fetcher()) {
        (Some(f), _) => f,
        (None, Some(site_client)) => Arc::new(SiteFetcher(site_client)),
        (None, None) => Arc::new(NetFetcher::new(cfg, req.site.proxy_url().as_deref())),
    };
    let preview = opts.preview.clone().unwrap_or(PreviewOptions { enabled: cfg.enable_preview_capture, ..PreviewOptions::default() });
    let on_preview: Arc<dyn Fn(sm_core::PreviewFrame) + Send + Sync> = {
        let emit = emit.clone();
        Arc::new(move |frame| emit(RecorderEvent::Preview(frame)))
    };
    let mut live = LiveTier::new(req.live.clone(), opts.live.clone().unwrap_or_default(), &cfg.ffmpeg_path, preview.enabled, emit.clone(), log.clone());
    let info = req.site.info();
    let select = ResolutionSelect { wanted_height: cfg.resolution, pref: cfg.resolution_pref };
    let can_direct = info.allow_ffmpeg_network_fetch && !req.source.needs_playlist_rewrite && req.source.audio_url.is_none();
    let max_restarts = cfg.ffmpeg.max_restarts.max(0) as u32;
    let continuity = Continuity::new();
    let connector = Connector {
        http: http.clone(),
        site: req.site.clone(),
        select,
        continuity: continuity.clone(),
        cancel: req.cancel.clone(),
        log: log.clone(),
        single_use_master: info.master_url_is_single_use,
    };

    let mut encoder = ffmpeg::effective_encoder(cfg);
    let mut sh = Shared {
        cfg,
        req: &req,
        chunk: ChunkPolicy::from_config(cfg),
        started: Instant::now(),
        log: log.clone(),
        direct: false,
        transcode: encoder != EncoderType::Copy,
        http: http.clone(),
        connector,
        grace: Duration::from_secs(cfg.resume_grace_sec as u64),
    };
    let mut stats = RecordingStats { started: Some(sh.started), current_file: req.output.to_string_lossy().into_owned(), ..Default::default() };
    if req.source.width > 0 && req.source.height > 0 {
        stats.recording_width = req.source.width;
        stats.recording_height = req.source.height;
    }

    let mut source = req.source.clone();
    // Output files of this recording, each with the pieces it was written in.
    let mut files: Vec<Vec<PathBuf>> = vec![Vec::new()];
    let mut announced = 0usize;
    let mut pieces_total = 0usize;
    let mut prior_bytes = 0u64;
    let mut restarts = 0u32;
    // Transcoding: frame size of the first piece, kept for the whole file.
    let mut force_size: Option<(u32, u32)> = None;
    let mut dims: Option<(u32, u32)> = None;
    let mut watch: Option<OrientationWatch> = None;

    let outcome = loop {
        if req.cancel.is_cancelled() {
            break RecordOutcome::Cancelled;
        }
        continuity.new_muxer();

        // ── Input: segment feeder (or FFmpeg itself as a last resort) ──
        let mut feed: Option<Feeder> = None;
        if !sh.direct && pieces_total > 0 {
            // Media is on disk already: same patience as a live outage.
            match acquire(&sh, &mut source).await {
                Ok(f) => feed = Some(f),
                Err(Some(what)) => {
                    log(Level::ERROR, format!("{DRM_MESSAGE} ({what})"));
                    break RecordOutcome::Failed;
                }
                Err(None) if req.cancel.is_cancelled() => break RecordOutcome::Cancelled,
                Err(None) => break RecordOutcome::Ended,
            }
        } else if !sh.direct {
            // Retries ask the site for a newly issued stream first: the
            // URL we were given may be bound to another client or expired.
            let started = if restarts == 0 {
                sh.connector.start(&source).await
            } else {
                let (result, src) = sh.connector.clone().reconnect(source.clone()).await;
                if result.is_ok() {
                    source = src;
                }
                result
            };
            match started {
                Ok(f) => feed = Some(f),
                Err(_) if req.cancel.is_cancelled() => break RecordOutcome::Cancelled,
                Err(StartError::Drm(what)) => {
                    log(Level::ERROR, format!("{DRM_MESSAGE} ({what})"));
                    break RecordOutcome::Failed;
                }
                Err(StartError::Gone) => {
                    log(Level::INFO, "Stream is no longer available".into());
                    break RecordOutcome::Ended;
                }
                Err(_) if restarts == 0 && can_direct => {
                    log(Level::WARN, "Segment feeder failed, letting FFmpeg read the HLS URL".into());
                    sh.direct = true;
                }
                Err(_) => {
                    restarts += 1;
                    stats.restarts_performed += 1;
                    if restarts > max_restarts {
                        log(Level::ERROR, format!("Max restarts ({max_restarts}) exceeded"));
                        break RecordOutcome::Failed;
                    }
                    let wait = restart_backoff(restarts);
                    log(Level::WARN, format!("Restart {restarts}/{max_restarts}: cannot start segment feeder (retry in {}s)", wait.as_secs()));
                    sleep_or_cancel(&req, wait).await;
                    continue;
                }
            }
        }
        if let Some(d) = feed.as_ref().and_then(|f| f.start.init_dimensions) {
            if dims != Some(d) {
                dims = Some(d);
                stats.recording_width = d.0;
                stats.recording_height = d.1;
                emit(RecorderEvent::Resolution { width: d.0, height: d.1 });
            }
        }

        // ── Muxer ──────────────────────────────────────────────────────
        let file_index = files.len() - 1;
        let file = part_path(&req.output, file_index);
        let piece = piece_path(&file, files[file_index].len());
        let audio = match &opts.audio {
            Some(sink) => audio_listener(sink.clone()).await,
            None => None,
        };
        let input = if sh.direct {
            let ua = source.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("user-agent")).map(|(_, v)| v.clone()).unwrap_or_else(|| cfg.user_agent.clone());
            Input::Url { url: source.media_url.clone(), headers: source.headers.clone(), user_agent: ua }
        } else {
            Input::Pipe
        };
        sh.transcode = encoder != EncoderType::Copy;
        let plan = Plan { cfg, vr: &req.vr, input, output: &piece, encoder, preview: Some(&preview), audio_sink: audio.as_ref().map(|(url, _)| url.clone()), force_size };
        let session = match Session::spawn(&cfg.ffmpeg_path, &plan, on_preview.clone()) {
            Ok(s) => s,
            Err(e) => {
                log(Level::ERROR, format!("Cannot start ffmpeg ({}): {e}", cfg.ffmpeg_path.display()));
                if let Some(f) = feed.take() {
                    f.stop().await;
                }
                break RecordOutcome::Failed;
            }
        };
        if announced <= file_index {
            announced = file_index + 1;
            stats.current_file = file.to_string_lossy().into_owned();
            emit(RecorderEvent::Started { file: file.clone() });
        }

        let result = run_part(&sh, &mut feed, &mut source, session, prior_bytes, &mut stats, &mut dims, &mut watch, &mut live).await;
        if let Some(f) = feed.take() {
            f.stop().await;
        }
        if let Some((_, mut task)) = audio {
            // FFmpeg has exited: let the last samples through, then stop.
            if tokio::time::timeout(Duration::from_secs(2), &mut task).await.is_err() {
                task.abort();
            }
        }

        // Keep the piece only when it holds media (an MKV with just the
        // header and the reserved index space is still ~1 MiB).
        let size = std::fs::metadata(&piece).map(|m| m.len()).unwrap_or(0);
        let produced = result.media_us > 0 && size > 0;
        if produced {
            prior_bytes += size;
            files[file_index].push(piece.clone());
            pieces_total += 1;
        } else {
            let _ = std::fs::remove_file(&piece);
        }
        // Final numbers of this piece (the last tick may be a second old).
        stats.bytes_written = prior_bytes;
        stats.segments_recorded = continuity.segments.load(Ordering::Relaxed);

        match result.end {
            PartEnd::Cancelled => break RecordOutcome::Cancelled,
            PartEnd::StreamEnded => break RecordOutcome::Ended,
            PartEnd::Chunk => break RecordOutcome::Chunk,
            PartEnd::Drm { what } => {
                log(Level::ERROR, format!("{DRM_MESSAGE} ({what}) - what was recorded before is kept"));
                break RecordOutcome::Failed;
            }
            PartEnd::NewPart { why } => {
                watch = None;
                if !produced {
                    // Guards against a stream that keeps changing without
                    // ever delivering media.
                    restarts += 1;
                    if restarts > max_restarts {
                        log(Level::ERROR, format!("Max restarts ({max_restarts}) exceeded: {why}"));
                        break RecordOutcome::Failed;
                    }
                }
                if files[file_index].is_empty() {
                    log(Level::INFO, format!("Stream format changed before anything was written ({why}) - restarting {}", file.display()));
                    continue;
                }
                if sh.transcode && force_size.is_none() {
                    let (program, first) = (cfg.ffmpeg_path.clone(), files[file_index][0].clone());
                    force_size = tokio::task::spawn_blocking(move || ffmpeg::probe(&program, &first)).await.ok().and_then(|r| r.ok()).map(|i| (i.width, i.height)).filter(|(w, h)| *w > 0 && *h > 0);
                }
                match force_size {
                    Some((w, h)) if sh.transcode => {
                        log(Level::INFO, format!("Stream format changed ({why}) - continuing {} with the video scaled to {w}x{h}", file.display()));
                    }
                    _ => {
                        let next = part_path(&req.output, file_index + 1);
                        log(
                            Level::WARN,
                            format!("Starting a new file {}: {why}. Stream copy cannot continue this format in {}", next.display(), file.display()),
                        );
                        files.push(Vec::new());
                    }
                }
            }
            PartEnd::Restart { why } => {
                let nvenc = matches!(encoder, EncoderType::NvencHevc | EncoderType::NvencH264);
                if nvenc && !produced && result.ran < Duration::from_secs(30) {
                    encoder = ffmpeg::software_fallback(encoder);
                    log(Level::WARN, format!("NVENC failed ({why}) - falling back to software encoding"));
                    continue;
                }
                restarts += 1;
                stats.restarts_performed += 1;
                if restarts > max_restarts {
                    log(Level::ERROR, format!("Max restarts ({max_restarts}) exceeded: {why}"));
                    break RecordOutcome::Failed;
                }
                log(Level::WARN, format!("Restart {restarts}/{max_restarts}: {why} - the muxer is restarted and the pieces are joined into {} at the end", file.display()));
                sleep_or_cancel(&req, Duration::from_secs(2)).await;
            }
        }
    };

    // ── Finalize ───────────────────────────────────────────────────────
    let mut joined_any = false;
    if !opts.keep_parts {
        for (index, pieces) in files.iter().enumerate().filter(|(_, p)| p.len() > 1) {
            joined_any |= join_pieces(cfg, &req.vr, &part_path(&req.output, index), pieces, &log).await;
        }
    }
    if joined_any {
        let total: u64 = (0..files.len()).filter_map(|i| std::fs::metadata(part_path(&req.output, i)).ok()).map(|m| m.len()).sum();
        if total > 0 {
            stats.bytes_written = total;
        }
    }
    stats.duration_sec = sh.started.elapsed().as_secs();
    stats.current_speed = 0.0;
    emit(RecorderEvent::Stats(stats.clone()));
    if matches!(outcome, RecordOutcome::Chunk) {
        emit(RecorderEvent::ChunkBoundary);
    }
    let written = files.iter().filter(|p| !p.is_empty()).count();
    log(
        Level::INFO,
        format!(
            "Recording finished: {} bytes in {written} file(s), {} segments, {}s, {} restarts",
            stats.bytes_written, stats.segments_recorded, stats.duration_sec, stats.restarts_performed
        ),
    );
    // The stream ended (or never started) without a single frame on disk.
    if pieces_total == 0 && outcome == RecordOutcome::Ended {
        return RecordOutcome::Failed;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_names() {
        let out = Path::new("dl/model [SC]/model_2026.mkv");
        assert_eq!(part_path(out, 0), out);
        assert_eq!(part_path(out, 1), Path::new("dl/model [SC]/model_2026_part2.mkv"));
        assert_eq!(part_path(out, 11), Path::new("dl/model [SC]/model_2026_part12.mkv"));
        assert_eq!(piece_path(out, 0), out);
        assert_eq!(piece_path(&part_path(out, 1), 2), Path::new("dl/model [SC]/model_2026_part2.piece03.mkv"));
    }
}
