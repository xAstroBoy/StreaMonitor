//! End-to-end recorder tests against a local "live" HLS origin.
//!
//! Fixtures are real HLS streams generated once with ffmpeg (fMP4 and
//! MPEG-TS, landscape and portrait, split audio, a high-bitrate one). A
//! tiny HTTP server publishes their segments on a schedule as a sliding
//! live playlist and can misbehave on purpose: 404 a segment, stop
//! publishing for a while, switch the init segment, flip the master
//! playlist, end the stream.
//!
//! Needs `ffmpeg` on PATH; every test is skipped (with a note) without it.

use async_trait::async_trait;
use sm_core::config::{AppConfig, ResolutionSelect};
use sm_core::recorder::{RecordOutcome, RecordRequest, RecorderEvent};
use sm_core::site::{SiteInfo, SitePlugin, StreamSource};
use sm_core::{EncoderType, PreviewFrame, RecordingStats, Status, VrConfig};
use sm_recorder::{ffmpeg, media, LiveOptions, PreviewOptions, RecorderOptions};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

// ── Fixtures ────────────────────────────────────────────────────────

const SEGMENTS: usize = 80;

fn ffmpeg_bin() -> PathBuf {
    PathBuf::from("ffmpeg")
}

fn have_ffmpeg() -> bool {
    Command::new(ffmpeg_bin()).arg("-version").output().map(|o| o.status.success()).unwrap_or(false)
}

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("sm-recorder-e2e")
}

fn gen(dir: &str, inputs: &[&str], codec: &[&str], seconds: usize, fmp4: bool) {
    let d = root().join(dir);
    if d.join("index.m3u8").exists() {
        return;
    }
    std::fs::create_dir_all(&d).unwrap();
    let mut cmd = Command::new(ffmpeg_bin());
    cmd.current_dir(&d).args(["-hide_banner", "-loglevel", "error", "-y"]);
    cmd.args(inputs).args(["-t", &seconds.to_string()]).args(codec);
    cmd.args(["-f", "hls", "-hls_time", "1", "-hls_list_size", "0"]);
    if fmp4 {
        cmd.args(["-hls_segment_type", "fmp4", "-hls_fmp4_init_filename", "init.mp4", "-hls_segment_filename", "seg%03d.m4s"]);
    } else {
        cmd.args(["-hls_segment_type", "mpegts", "-hls_segment_filename", "seg%03d.ts"]);
    }
    let out = cmd.arg("index.tmp.m3u8").output().expect("run ffmpeg");
    assert!(out.status.success(), "fixture {dir}: {}", String::from_utf8_lossy(&out.stderr));
    std::fs::rename(d.join("index.tmp.m3u8"), d.join("index.m3u8")).unwrap();
}

/// Generate all fixtures once. Returns false when ffmpeg is missing.
fn fixtures() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();
    *READY.get_or_init(|| {
        if !have_ffmpeg() {
            eprintln!("SKIPPED: ffmpeg not found on PATH");
            return false;
        }
        let v = ["-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p", "-g", "30", "-keyint_min", "30", "-sc_threshold", "0"];
        let a = ["-c:a", "aac", "-b:a", "96k"];
        let av: Vec<&str> = v.iter().chain(a.iter()).copied().collect();
        let sine = ["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"];
        let src = |size: &'static str| -> Vec<&'static str> {
            let video: &'static str = Box::leak(format!("testsrc2=size={size}:rate=30").into_boxed_str());
            ["-f", "lavfi", "-i", video].iter().chain(sine.iter()).copied().collect()
        };
        gen("land", &src("640x360"), &av, SEGMENTS, true);
        gen("port", &src("360x640"), &av, SEGMENTS, true);
        gen("ts", &src("640x360"), &av, SEGMENTS, false);
        gen("vonly", &["-f", "lavfi", "-i", "testsrc2=size=640x360:rate=30"], &v, SEGMENTS, true);
        gen("aonly", &sine, &a, SEGMENTS, true);
        // ~3 MB per second, to reach the 50 MB minimum chunk size quickly
        let heavy: Vec<&str> = v.iter().chain(["-b:v", "24M", "-minrate", "24M", "-maxrate", "24M", "-bufsize", "24M", "-nal-hrd", "cbr"].iter()).chain(a.iter()).copied().collect();
        let noise = ["-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=30,noise=alls=60:allf=t+u"];
        let noise_av: Vec<&str> = noise.iter().chain(sine.iter()).copied().collect();
        gen("heavy", &noise_av, &heavy, 40, true);
        true
    })
}

// ── Scripted live origin ────────────────────────────────────────────

#[derive(Clone)]
struct Entry {
    /// URL path of the segment.
    file: String,
    /// URL path of its init segment (fMP4).
    map: Option<String>,
}

fn entries(dir: &str, range: std::ops::Range<usize>) -> Vec<Entry> {
    entries_at("files", dir, range)
}

/// Same media under `/mirror/...`: another CDN node serving the stream.
fn mirrored(dir: &str, range: std::ops::Range<usize>) -> Vec<Entry> {
    entries_at("mirror", dir, range)
}

fn entries_at(prefix: &str, dir: &str, range: std::ops::Range<usize>) -> Vec<Entry> {
    let fmp4 = root().join(dir).join("init.mp4").exists();
    range
        .map(|i| Entry {
            file: format!("/{prefix}/{dir}/seg{i:03}.{}", if fmp4 { "m4s" } else { "ts" }),
            map: fmp4.then(|| format!("/files/{dir}/init.mp4")),
        })
        .collect()
}

type MasterFn = Box<dyn Fn(usize) -> String + Send + Sync>;

struct Scenario {
    /// Playlist path -> its timeline.
    playlists: HashMap<&'static str, Vec<Entry>>,
    /// A new segment is published every `pace`.
    pace: Duration,
    /// Segments visible in the sliding window.
    window: usize,
    /// Segments already published at start.
    initial: usize,
    /// After `n` published segments, publish nothing for the duration.
    pause: Option<(usize, Duration)>,
    /// Segment paths answered with 404.
    missing: Vec<String>,
    endlist: bool,
    /// Master playlist body, by number of published segments.
    master: Option<MasterFn>,
    /// Playlist path -> (appears, disappears) since the scenario start.
    /// Outside of it the playlist is a 404. A playlist that appears later
    /// starts its timeline at its first successful fetch, so what the
    /// recorder finds does not depend on when exactly it reconnects.
    online: HashMap<&'static str, (Duration, Duration)>,
    /// Playlist path -> (seconds after its first fetch, body): from then
    /// on the CDN answers 403 with that body.
    deny: HashMap<&'static str, (f64, &'static str)>,
    /// Once this many segments are published, the playlist carries this
    /// extra tag line (an `#EXT-X-KEY`).
    key_after: Option<(usize, &'static str)>,
    first_fetch: Mutex<HashMap<String, Duration>>,
    start: Instant,
}

impl Scenario {
    fn new(pace_ms: u64) -> Self {
        Self {
            playlists: HashMap::new(),
            pace: Duration::from_millis(pace_ms),
            // 2.5 s of playlist at the usual 4x pace: a poll delayed by a
            // busy machine must not miss segments
            window: 10,
            initial: 3,
            pause: None,
            missing: Vec::new(),
            endlist: true,
            master: None,
            online: HashMap::new(),
            deny: HashMap::new(),
            key_after: None,
            first_fetch: Mutex::new(HashMap::new()),
            start: Instant::now(),
        }
    }
    fn with(mut self, path: &'static str, e: Vec<Entry>) -> Self {
        self.playlists.insert(path, e);
        self
    }
    /// `path` is only served between `from` and `until` seconds.
    fn online(mut self, path: &'static str, from: f64, until: f64) -> Self {
        self.online.insert(path, (Duration::from_secs_f64(from), Duration::from_secs_f64(until)));
        self
    }
    fn published(&self, total: usize, since: Duration) -> usize {
        let mut elapsed = self.start.elapsed().saturating_sub(since);
        if let Some((at, pause)) = self.pause {
            let t_at = self.pace * at.saturating_sub(self.initial) as u32;
            if elapsed > t_at {
                elapsed = t_at + elapsed.saturating_sub(t_at + pause);
            }
        }
        (self.initial + (elapsed.as_millis() / self.pace.as_millis()) as usize).min(total)
    }
    fn playlist(&self, list: &[Entry], since: Duration) -> String {
        let n = self.published(list.len(), since);
        let first = n.saturating_sub(self.window);
        let mut out = format!("#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{first}\n");
        if let Some((_, tag)) = self.key_after.filter(|(at, _)| n >= *at) {
            out.push_str(tag);
            out.push('\n');
        }
        let mut map: Option<&String> = None;
        for e in &list[first..n] {
            if e.map.as_ref() != map {
                if map.is_some() {
                    out.push_str("#EXT-X-DISCONTINUITY\n");
                }
                if let Some(m) = &e.map {
                    out.push_str(&format!("#EXT-X-MAP:URI=\"{m}\"\n"));
                }
                map = e.map.as_ref();
            }
            out.push_str(&format!("#EXTINF:1.000,\n{}\n", e.file));
        }
        if self.endlist && n == list.len() {
            out.push_str("#EXT-X-ENDLIST\n");
        }
        out
    }
    fn respond(&self, path: &str) -> (u16, Vec<u8>) {
        let path = path.split('?').next().unwrap_or(path);
        if let Some(list) = self.playlists.get(path) {
            let (from, until) = self.online.get(path).copied().unwrap_or((Duration::ZERO, Duration::MAX));
            let now = self.start.elapsed();
            if now < from {
                return (404, Vec::new());
            }
            // Every timeline starts at its first fetch: a slow test
            // machine must not change what the recorder gets to see.
            let since = *self.first_fetch.lock().unwrap().entry(path.to_string()).or_insert(now);
            let until = if from.is_zero() { until.saturating_add(since) } else { until };
            if now >= until {
                return (404, Vec::new());
            }
            if let Some((after, body)) = self.deny.get(path) {
                if (now - since).as_secs_f64() >= *after {
                    return (403, body.as_bytes().to_vec());
                }
            }
            return (200, self.playlist(list, since).into_bytes());
        }
        if path == "/master.m3u8" {
            if let Some(m) = &self.master {
                let total = self.playlists.values().map(|l| l.len()).max().unwrap_or(0);
                let since = self.first_fetch.lock().unwrap().values().min().copied().unwrap_or(self.start.elapsed());
                return (200, m(self.published(total, since)).into_bytes());
            }
        }
        if self.missing.iter().any(|m| m == path) {
            return (404, Vec::new());
        }
        if let Some(rel) = path.strip_prefix("/files/").or_else(|| path.strip_prefix("/mirror/")) {
            if !rel.contains("..") {
                if let Ok(data) = std::fs::read(root().join(rel)) {
                    return (200, data);
                }
            }
        }
        (404, Vec::new())
    }
}

struct Origin {
    base: String,
    hits: Arc<Mutex<Vec<String>>>,
    /// Requests that came without the stream's Referer, or with a Range.
    odd: Arc<Mutex<Vec<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn origin(scenario: Scenario) -> Origin {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(Vec::new()));
    let sc = Arc::new(scenario);
    let hits2 = hits.clone();
    let odd = Arc::new(Mutex::new(Vec::new()));
    let odd2 = odd.clone();
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let (sc, hits, odd) = (sc.clone(), hits2.clone(), odd2.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let head = String::from_utf8_lossy(&buf);
                let path = head.split_whitespace().nth(1).unwrap_or("/").to_string();
                hits.lock().unwrap().push(path.clone());
                let lower = head.to_ascii_lowercase();
                if !lower.contains("referer: https://example.test/") || lower.contains("\r\nrange:") {
                    odd.lock().unwrap().push(path.clone());
                }
                let (status, body) = sc.respond(&path);
                let head = format!("HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&body).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Origin { base, hits, odd, task }
}

// ── Recorder harness ────────────────────────────────────────────────

/// `fresh` is what the site hands out when asked for the stream again
/// (a new playlist URL after an interruption).
#[derive(Default)]
struct TestSite {
    fresh: Mutex<Option<StreamSource>>,
}

impl TestSite {
    fn offering(origin: &Origin, playlist: &str) -> Arc<Self> {
        Arc::new(Self { fresh: Mutex::new(Some(StreamSource { media_url: format!("{}{playlist}", origin.base), ..Default::default() })) })
    }
}

#[async_trait]
impl SitePlugin for TestSite {
    fn info(&self) -> SiteInfo {
        SiteInfo { name: "Test", slug: "TS", color: 0, allow_ffmpeg_network_fetch: false, prefer_external_recorder: false, master_url_is_single_use: false, is_vr: false }
    }
    fn username(&self) -> String {
        "tester".into()
    }
    fn set_username(&self, _: &str) {}
    async fn check_status(&self) -> Status {
        Status::Public
    }
    async fn get_stream(&self, _: &ResolutionSelect) -> Option<StreamSource> {
        self.fresh.lock().unwrap().clone()
    }
    fn website_url(&self) -> String {
        String::new()
    }
}

#[derive(Default)]
struct Seen {
    started: Vec<PathBuf>,
    previews: Vec<(Instant, PreviewFrame)>,
    live: Vec<(Instant, PreviewFrame)>,
    live_audio: usize,
    resolutions: Vec<(u32, u32)>,
    chunk_boundaries: usize,
    stats: Option<RecordingStats>,
    logs: Vec<String>,
}

fn collector() -> (Arc<Mutex<Seen>>, Arc<dyn Fn(RecorderEvent) + Send + Sync>) {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let s = seen.clone();
    let events: Arc<dyn Fn(RecorderEvent) + Send + Sync> = Arc::new(move |ev| {
        let mut s = s.lock().unwrap();
        match ev {
            RecorderEvent::Started { file } => s.started.push(file),
            RecorderEvent::Stats(st) => s.stats = Some(st),
            RecorderEvent::Resolution { width, height } => s.resolutions.push((width, height)),
            RecorderEvent::Preview(f) => s.previews.push((Instant::now(), f)),
            RecorderEvent::Live(f) => s.live.push((Instant::now(), f)),
            RecorderEvent::LiveAudio(a) => s.live_audio += a.len(),
            RecorderEvent::ChunkBoundary => s.chunk_boundaries += 1,
            RecorderEvent::Log { level, message } => {
                eprintln!("    [{level}] {message}");
                s.logs.push(message);
            }
        }
    });
    (seen, events)
}

/// Default config, except for a short grace window: these scripted
/// streams really end, and every test would wait two minutes for a
/// stream that never returns.
fn config() -> AppConfig {
    let mut cfg = AppConfig::default();
    cfg.ffmpeg_path = ffmpeg_bin();
    cfg.resume_grace_sec = 3;
    cfg
}

/// Files in the output directory that belong to recording `stem`.
fn files_of(out: &Path) -> Vec<String> {
    let stem = out.file_stem().unwrap().to_string_lossy().into_owned();
    let mut names: Vec<String> = std::fs::read_dir(out.parent().unwrap())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(&format!("{stem}.")) || n.starts_with(&format!("{stem}_")))
        .collect();
    names.sort();
    names
}

/// Largest distance between consecutive video packets, in seconds
/// (`None` without ffprobe). A continuous file has no holes.
fn max_video_gap(path: &Path) -> Option<f64> {
    let out = Command::new("ffprobe").args(["-v", "error", "-select_streams", "v:0", "-show_entries", "packet=pts_time", "-of", "csv=p=0"]).arg(path).output().ok()?;
    let mut times: Vec<f64> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().trim_end_matches(',').parse().ok()).collect();
    if times.len() < 2 {
        return None;
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    times.windows(2).map(|w| w[1] - w[0]).fold(None, |a: Option<f64>, b| Some(a.map_or(b, |a| a.max(b))))
}

/// Cancel `cancel` a moment after the origin served `path`.
fn cancel_after_hit(origin: &Origin, path: &'static str, cancel: CancellationToken) {
    let hits = origin.hits.clone();
    tokio::spawn(async move {
        while !hits.lock().unwrap().iter().any(|h| h == path) {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        tokio::time::sleep(Duration::from_millis(2500)).await;
        cancel.cancel();
    });
}

fn out_path(name: &str) -> PathBuf {
    let dir = root().join("out");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

fn request(origin: &Origin, playlist: &str, output: &Path, events: Arc<dyn Fn(RecorderEvent) + Send + Sync>) -> RecordRequest {
    RecordRequest {
        source: StreamSource { media_url: format!("{}{playlist}", origin.base), headers: vec![("Referer".into(), "https://example.test/".into())], ..Default::default() },
        site: Arc::new(TestSite::default()),
        output: output.to_path_buf(),
        vr: VrConfig::default(),
        cancel: CancellationToken::new(),
        events,
        live: Default::default(),
    }
}

/// The file must satisfy a strict player: finite duration, decodable
/// video keyframe, and audio when expected.
fn verify(path: &Path, audio: bool) -> ffmpeg::MediaInfo {
    assert!(path.exists(), "{} was not produced", path.display());
    let info = media::check_playback_ready(&ffmpeg_bin(), path, audio).unwrap_or_else(|e| panic!("{} is not playable: {e}", path.display()));
    eprintln!("    file {}: {:.2}s {}x{} {}/{} {} bytes", path.file_name().unwrap().to_string_lossy(), info.duration.unwrap(), info.width, info.height, info.video_codec, info.audio_codec, std::fs::metadata(path).unwrap().len());
    info
}

/// Every frame of the file decodes without a single error message.
fn assert_decodes_cleanly(path: &Path) {
    let out = Command::new(ffmpeg_bin()).args(["-v", "error", "-i"]).arg(path).args(["-f", "null", "-"]).output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success() && err.trim().is_empty(), "decode errors in {}: {err}", path.display());
}

fn assert_valid_previews(seen: &Seen, expect_width: u32) {
    for (_, f) in &seen.previews {
        let jpeg = f.jpeg.as_ref().expect("preview carries a JPEG");
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        let decoded = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).expect("valid JPEG");
        assert_eq!((decoded.width(), decoded.height()), (f.width, f.height));
        assert_eq!(f.rgba.len() as u32, f.width * f.height * 4);
        assert_eq!(f.width, expect_width);
        // testsrc2 is colourful: a black frame would mean a broken decode
        let bright = f.rgba.chunks_exact(4).filter(|p| p[0] as u32 + p[1] as u32 + p[2] as u32 > 90).count();
        assert!(bright > f.rgba.len() / 4 / 4, "preview frame is mostly black");
    }
    let versions: Vec<u64> = seen.previews.iter().map(|(_, f)| f.version).collect();
    assert!(versions.windows(2).all(|w| w[1] > w[0]), "preview versions must increase");
}

macro_rules! need_ffmpeg {
    () => {
        if !tokio::task::spawn_blocking(fixtures).await.unwrap() {
            return;
        }
    };
}

// ── Tests ───────────────────────────────────────────────────────────

/// fMP4 A/V stream with one segment that 404s, ending with ENDLIST.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn records_live_stream_to_a_playable_file_despite_a_missing_segment() {
    need_ffmpeg!();
    let mut sc = Scenario::new(250).with("/live.m3u8", entries("land", 0..24));
    sc.missing.push("/files/land/seg009.m4s".into());
    let origin = origin(sc).await;
    let out = out_path("basic.mkv");
    let (seen, events) = collector();
    let outcome = sm_recorder::record(&config(), request(&origin, "/live.m3u8", &out, events)).await;
    assert_eq!(outcome, RecordOutcome::Ended);

    let info = verify(&out, true);
    assert_eq!((info.width, info.height), (640, 360));
    let d = info.duration.unwrap();
    assert!((22.0..=24.6).contains(&d), "duration {d}");
    assert!(origin.hits.lock().unwrap().iter().filter(|h| h.contains("seg009")).count() >= 1);
    // every other segment was fetched exactly once
    for i in (0..24).filter(|i| *i != 9) {
        let name = format!("/files/land/seg{i:03}.m4s");
        assert_eq!(origin.hits.lock().unwrap().iter().filter(|h| **h == name).count(), 1, "{name}");
    }

    let seen = seen.lock().unwrap();
    assert_eq!(seen.started, vec![out.clone()]);
    assert_eq!(seen.resolutions, vec![(640, 360)]);
    assert_eq!(seen.chunk_boundaries, 0);
    let stats = seen.stats.as_ref().unwrap();
    assert_eq!(stats.segments_recorded, 23);
    assert_eq!((stats.recording_width, stats.recording_height), (640, 360));
    assert_eq!(stats.restarts_performed, 0);
    assert!(stats.bytes_written > 100_000);
    // keyframe-only preview: one frame per GOP (1 s of media), 23 s of media
    assert!((18..=24).contains(&seen.previews.len()), "{} previews", seen.previews.len());
    assert_valid_previews(&seen, 480);
    // the stream's headers went out on every playlist, init and segment
    // request, and nothing asked for a byte range
    assert!(origin.odd.lock().unwrap().is_empty(), "{:?}", origin.odd.lock().unwrap());
    // no leftovers next to the recording
    assert_eq!(files_of(&out), vec!["basic.mkv"]);
    // the ended playlist was retried within the grace window, then given up
    assert!(seen.logs.iter().any(|l| l.contains("keeping the file open")));
    assert!(seen.logs.iter().any(|l| l.contains("No recordable stream for 3s")));
}

/// Full-rate preview decode at 2 fps plus the live audio sink, MP4 output.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preview_rate_and_live_audio() {
    need_ffmpeg!();
    let origin = origin(Scenario::new(1000).with("/live.m3u8", entries("land", 0..14))).await;
    let out = out_path("preview.mp4");
    let (seen, events) = collector();
    let samples = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let s2 = samples.clone();
    let opts = RecorderOptions {
        preview: Some(PreviewOptions { enabled: true, width: 320, fps: 2.0, jpeg_quality: 80, keyframes_only: false }),
        audio: Some(Arc::new(move |pcm: &[f32]| {
            assert!(pcm.iter().all(|v| v.is_finite() && v.abs() <= 1.5));
            s2.fetch_add(pcm.len(), std::sync::atomic::Ordering::Relaxed);
        })),
        ..Default::default()
    };
    let outcome = sm_recorder::record_with(&config(), request(&origin, "/live.m3u8", &out, events), opts).await;
    assert_eq!(outcome, RecordOutcome::Ended);
    let info = verify(&out, true);
    assert!((13.0..=14.6).contains(&info.duration.unwrap()));
    assert_decodes_cleanly(&out);

    let seen = seen.lock().unwrap();
    // 14 s of media at 2 fps
    assert!((24..=29).contains(&seen.previews.len()), "{} previews", seen.previews.len());
    assert_valid_previews(&seen, 320);
    // realtime stream: once the seed burst is over, frames arrive ~0.5 s apart
    let times: Vec<Instant> = seen.previews.iter().map(|(t, _)| *t).collect();
    // (the very last frames only leave FFmpeg when the file is closed,
    // after the grace window)
    let tail = &times[times.len() - 14..times.len() - 2];
    let span = tail[tail.len() - 1].duration_since(tail[0]).as_secs_f64();
    let rate = (tail.len() - 1) as f64 / span;
    assert!((1.5..=2.6).contains(&rate), "live preview rate {rate:.2} fps");
    // 14 s of stereo 48 kHz audio
    let n = samples.load(std::sync::atomic::Ordering::Relaxed);
    assert!((48_000 * 2 * 12..=48_000 * 2 * 15).contains(&n), "{n} samples");
}

/// The smooth live view: nothing while nobody watches; with a viewer
/// every frame at the source rate, evenly spaced by the media clock, with
/// audio; it stops again after the viewer left. The recording does not
/// notice any of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn live_view_runs_only_while_watched_and_is_evenly_paced() {
    need_ffmpeg!();
    let origin = origin(Scenario::new(1000).with("/live.m3u8", entries("land", 0..18))).await;
    let out = out_path("liveview.mkv");
    let (seen, events) = collector();
    let req = request(&origin, "/live.m3u8", &out, events);
    let demand = req.live.clone();
    let t0 = Instant::now();
    let (attach, detach) = (Duration::from_secs(4), Duration::from_secs(12));
    let watching = seen.clone();
    tokio::spawn(async move {
        tokio::time::sleep(attach).await;
        assert!(watching.lock().unwrap().live.is_empty(), "live frames without a viewer");
        let guard = demand.acquire();
        tokio::time::sleep(detach - attach).await;
        drop(guard);
    });
    let opts = RecorderOptions { live: Some(LiveOptions { width: 320, linger: Duration::from_secs(1), ..Default::default() }), ..Default::default() };
    let outcome = sm_recorder::record_with(&config(), req, opts).await;
    assert_eq!(outcome, RecordOutcome::Ended);
    let info = verify(&out, true);
    assert!((17.0..=18.6).contains(&info.duration.unwrap()), "{:?}", info.duration);
    assert_decodes_cleanly(&out);

    let seen = seen.lock().unwrap();
    assert!(seen.logs.iter().any(|l| l.contains("live view: decoder started")));
    assert!(seen.logs.iter().any(|l| l.contains("live view: no viewers left")));
    let live: Vec<(f64, &PreviewFrame)> = seen.live.iter().map(|(t, f)| (t.duration_since(t0).as_secs_f64(), f)).collect();
    assert!(live.len() > 150, "{} live frames", live.len());
    // Starts soon after the viewer came, ends soon after it left.
    let (first, last) = (live[0].0, live[live.len() - 1].0);
    assert!((4.0..=6.0).contains(&first), "first live frame at {first:.2}s");
    assert!((11.5..=14.5).contains(&last), "last live frame at {last:.2}s");
    for (_, f) in &live {
        assert_eq!((f.width, f.height), (320, 180));
        assert!(f.rgba.is_empty() && f.pts_ms.is_some());
        let jpeg = f.jpeg.as_ref().expect("jpeg");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]) && jpeg.ends_with(&[0xFF, 0xD9]));
    }
    assert!(live.windows(2).all(|w| w[1].1.version > w[0].1.version && w[1].1.pts_ms > w[0].1.pts_ms));
    // Steady state: 30 fps, each frame on its timestamp.
    let steady: Vec<&(f64, &PreviewFrame)> = live.iter().filter(|(t, _)| (7.0..=11.0).contains(t)).collect();
    let rate = (steady.len() - 1) as f64 / (steady[steady.len() - 1].0 - steady[0].0);
    assert!((28.0..=31.0).contains(&rate), "live rate {rate:.1} fps");
    let mut gaps: Vec<f64> = steady.windows(2).map(|w| (w[1].0 - w[0].0) * 1000.0).collect();
    gaps.sort_by(|a, b| a.total_cmp(b));
    let p95 = gaps[gaps.len() * 95 / 100];
    assert!(p95 < 50.0, "95% of the gaps should be near 33 ms, got {p95:.1} (max {:.1})", gaps[gaps.len() - 1]);
    let drift: Vec<f64> = steady.iter().map(|(t, f)| (t - steady[0].0) * 1000.0 - (f.pts_ms.unwrap() - steady[0].1.pts_ms.unwrap()) as f64).collect();
    assert!(drift.iter().all(|d| d.abs() < 60.0), "delivery strays from the media clock: {:?}", drift.iter().cloned().fold(0.0f64, |a, d| if d.abs() > a.abs() { d } else { a }));
    // Sound for about as long as the picture.
    let audio_sec = seen.live_audio as f64 / 2.0 / 48_000.0;
    assert!((5.0..=11.0).contains(&audio_sec), "{audio_sec:.1}s of live audio");
    // The tile preview went on as before.
    assert!(seen.previews.len() >= 10, "{} tile previews", seen.previews.len());
}

/// Cancelling must leave a finalized, seekable file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancellation_finalizes_the_file() {
    need_ffmpeg!();
    let origin = origin(Scenario::new(250).with("/live.m3u8", entries("land", 0..SEGMENTS))).await;
    let out = out_path("cancel.mkv");
    let (seen, events) = collector();
    let req = request(&origin, "/live.m3u8", &out, events);
    let cancel = req.cancel.clone();
    let t0 = Instant::now();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(6)).await;
        cancel.cancel();
    });
    let outcome = sm_recorder::record(&config(), req).await;
    let took = t0.elapsed();
    assert_eq!(outcome, RecordOutcome::Cancelled);
    assert!(took < Duration::from_secs(10), "cancel took {took:?}");
    let info = verify(&out, true);
    // ~6 s at 4x pace: about 24 s of media, minus muxer latency
    assert!((12.0..=30.0).contains(&info.duration.unwrap()), "{:?}", info.duration);
    assert_decodes_cleanly(&out);
    assert_eq!(seen.lock().unwrap().chunk_boundaries, 0);
}

/// While a recording is still being written, another process (the DLNA
/// streamer) must be able to open the file and play it from the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn growing_file_is_playable_from_the_start_while_recording() {
    need_ffmpeg!();
    for ext in ["mkv", "mp4", "ts"] {
        let origin = origin(Scenario::new(500).with("/live.m3u8", entries("land", 0..SEGMENTS))).await;
        let out = out_path(&format!("growing.{ext}"));
        let (_seen, events) = collector();
        let req = request(&origin, "/live.m3u8", &out, events);
        let cancel = req.cancel.clone();
        let cfg = config();
        let rec = tokio::spawn(async move { sm_recorder::record(&cfg, req).await });

        let mut sizes = Vec::new();
        let mut played = Vec::new();
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_secs(4)).await;
            sizes.push(std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0));
            // Decode from the first frame to the current end of the file,
            // exactly like a player that opened it mid-recording.
            let target = out.clone();
            let run = tokio::task::spawn_blocking(move || Command::new(ffmpeg_bin()).args(["-v", "error", "-i"]).arg(&target).args(["-map", "0:v:0", "-map", "0:a:0", "-f", "null", "-progress", "pipe:1", "-"]).output().unwrap()).await.unwrap();
            let text = String::from_utf8_lossy(&run.stdout).to_string();
            let frames = text.lines().filter_map(|l| l.strip_prefix("frame=")).filter_map(|v| v.trim().parse::<u32>().ok()).max().unwrap_or(0);
            assert!(run.status.success(), "{ext}: reading the growing file failed: {}", String::from_utf8_lossy(&run.stderr));
            played.push(frames);
            // another process may also open it for writing/deleting (no exclusive lock)
            assert!(std::fs::OpenOptions::new().read(true).open(&out).is_ok());
        }
        eprintln!("    {ext}: sizes {sizes:?}, frames playable mid-recording {played:?}");
        assert!(sizes.windows(2).all(|w| w[1] > w[0]), "{ext}: file must grow steadily: {sizes:?}");
        // 2 media seconds per wall second; after 4 s at least a few seconds are on disk
        assert!(played[0] >= 90, "{ext}: only {} frames readable after 4 s", played[0]);
        assert!(played.windows(2).all(|w| w[1] >= w[0] + 150), "{ext}: playable part must keep up: {played:?}");

        cancel.cancel();
        assert_eq!(rec.await.unwrap(), RecordOutcome::Cancelled);
        verify(&out, true);
    }
}

/// The origin stops publishing for a while: the recorder notices, keeps
/// the file open, reconnects, and continues the SAME file. Nothing is
/// lost and the muxer is never restarted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stall_is_bridged_in_the_same_file() {
    need_ffmpeg!();
    let mut sc = Scenario::new(250).with("/live.m3u8", entries("land", 0..36));
    sc.pause = Some((14, Duration::from_secs(10)));
    let origin = origin(sc).await;
    let out = out_path("stall.mkv");
    let (seen, events) = collector();
    let mut cfg = config();
    cfg.resume_grace_sec = 15;
    cfg.ffmpeg.startup_grace_sec = 2;
    cfg.ffmpeg.suspect_stall_sec = 4;
    cfg.ffmpeg.stall_same_time_sec = 30;
    let outcome = sm_recorder::record(&cfg, request(&origin, "/live.m3u8", &out, events)).await;
    assert_eq!(outcome, RecordOutcome::Ended);

    let seen = seen.lock().unwrap();
    let stats = seen.stats.as_ref().unwrap();
    assert!(stats.stalls_detected >= 1, "no stall detected");
    assert_eq!(stats.restarts_performed, 0, "the muxer must survive a source stall");
    assert_eq!(stats.segments_recorded, 36);
    assert!(seen.logs.iter().any(|l| l.contains("stall detected (NoData)")));
    assert!(seen.logs.iter().any(|l| l.contains("Stream is back")));
    assert_eq!(files_of(&out), vec!["stall.mkv"]);
    let info = verify(&out, true);
    let d = info.duration.unwrap();
    assert!((35.0..=36.6).contains(&d), "duration {d}");
    assert_decodes_cleanly(&out);
    assert_eq!(seen.started.len(), 1, "Started is emitted once per file");
    for i in 0..36 {
        let name = format!("/files/land/seg{i:03}.m4s");
        assert_eq!(origin.hits.lock().unwrap().iter().filter(|h| **h == name).count(), 1, "{name}");
    }
}

/// The playlist disappears for 30 s and the stream comes back under a new
/// playlist URL, with the media sequence reset, other timestamps, and
/// (through another CDN path) three segments that were already recorded.
/// Result: exactly one file, continuous, nothing written twice.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn source_drop_of_30s_resumes_into_the_same_file() {
    need_ffmpeg!();
    let mut again = mirrored("land", 17..20);
    again.extend(entries("land", 40..60));
    let mut sc = Scenario::new(250).with("/live.m3u8", entries("land", 0..20)).online("/live.m3u8", 0.0, 5.5).with("/live2.m3u8", again).online("/live2.m3u8", 35.5, 1e6);
    sc.endlist = false;
    let origin = origin(sc).await;
    let out = out_path("drop.mkv");
    let (seen, events) = collector();
    let mut req = request(&origin, "/live.m3u8", &out, events);
    req.site = TestSite::offering(&origin, "/live2.m3u8");
    cancel_after_hit(&origin, "/files/land/seg059.m4s", req.cancel.clone());
    let mut cfg = config();
    cfg.resume_grace_sec = 120;
    let t0 = Instant::now();
    let outcome = sm_recorder::record(&cfg, req).await;
    assert_eq!(outcome, RecordOutcome::Cancelled);
    assert!(t0.elapsed() > Duration::from_secs(38), "{:?}", t0.elapsed());

    assert_eq!(files_of(&out), vec!["drop.mkv"], "one show, one file");
    let info = verify(&out, true);
    // 20 s before the drop + 20 s after it: the 30 s hole and the 20 s
    // timestamp jump are both closed
    let d = info.duration.unwrap();
    assert!((38.5..=40.6).contains(&d), "duration {d}");
    assert_decodes_cleanly(&out);
    assert!(!media::has_timestamp_issues(&ffmpeg_bin(), &out));
    if let Some(gap) = max_video_gap(&out) {
        assert!(gap < 0.2, "hole of {gap:.2}s in the video");
    }
    let seen = seen.lock().unwrap();
    let stats = seen.stats.as_ref().unwrap();
    assert_eq!(stats.segments_recorded, 40, "overlapping segments are not written twice");
    assert_eq!(stats.restarts_performed, 0);
    assert_eq!(seen.started, vec![out.clone()]);
    assert_eq!(seen.chunk_boundaries, 0);
    assert_eq!(seen.logs.iter().filter(|l| l.contains("already recorded")).count(), 3);
    assert!(seen.logs.iter().any(|l| l.contains("Stream is back after")), "{:?}", seen.logs);
    assert!(origin.hits.lock().unwrap().iter().any(|h| h == "/mirror/land/seg018.m4s"));
}

/// The stream stays away longer than the grace window: the file is
/// closed (`Ended`), and the next recording is a second file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drop_longer_than_the_grace_window_gives_two_files() {
    need_ffmpeg!();
    let sc = Scenario::new(250).with("/live.m3u8", entries("land", 0..16)).online("/live.m3u8", 0.0, 4.5).with("/live2.m3u8", entries("land", 30..46)).online("/live2.m3u8", 16.0, 1e6);
    let origin = origin(sc).await;
    let t0 = Instant::now();
    let mut cfg = config();
    cfg.resume_grace_sec = 5;

    let first = out_path("gone-1.mkv");
    let (seen, events) = collector();
    let mut req = request(&origin, "/live.m3u8", &first, events);
    req.site = TestSite::offering(&origin, "/live2.m3u8");
    assert_eq!(sm_recorder::record(&cfg, req).await, RecordOutcome::Ended);
    let took = t0.elapsed().as_secs_f64();
    assert!((8.0..=14.0).contains(&took), "gave up after {took:.1}s");
    assert!(seen.lock().unwrap().logs.iter().any(|l| l.contains("No recordable stream for 5s")));
    assert_eq!(files_of(&first), vec!["gone-1.mkv"]);
    assert!((15.0..=16.6).contains(&verify(&first, true).duration.unwrap()));

    // what the bot loop does once the model is back
    tokio::time::sleep(Duration::from_secs_f64(16.5).saturating_sub(t0.elapsed())).await;
    let second = out_path("gone-2.mkv");
    let (_seen, events) = collector();
    assert_eq!(sm_recorder::record(&cfg, request(&origin, "/live2.m3u8", &second, events)).await, RecordOutcome::Ended);
    assert!((15.0..=16.6).contains(&verify(&second, true).duration.unwrap()));
    assert_decodes_cleanly(&first);
    assert_decodes_cleanly(&second);
}

/// A new session whose timestamps start over (the common case after a
/// broadcaster or encoder restart), for both segment formats.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reconnect_to_a_stream_with_restarted_timestamps_stays_monotonic() {
    need_ffmpeg!();
    for (dir, last) in [("land", "/files/land/seg019.m4s"), ("ts", "/files/ts/seg019.ts")] {
        let mut sc = Scenario::new(250).with("/a.m3u8", entries(dir, 30..45)).online("/a.m3u8", 0.0, 4.0).with("/b.m3u8", entries(dir, 0..20)).online("/b.m3u8", 9.0, 1e6);
        sc.endlist = false;
        let origin = origin(sc).await;
        let out = out_path(&format!("restart-{dir}.mkv"));
        let (seen, events) = collector();
        let mut req = request(&origin, "/a.m3u8", &out, events);
        req.site = TestSite::offering(&origin, "/b.m3u8");
        cancel_after_hit(&origin, last, req.cancel.clone());
        let mut cfg = config();
        cfg.resume_grace_sec = 30;
        assert_eq!(sm_recorder::record(&cfg, req).await, RecordOutcome::Cancelled);

        assert_eq!(files_of(&out), vec![format!("restart-{dir}.mkv")]);
        let info = verify(&out, true);
        let d = info.duration.unwrap();
        assert!((33.5..=35.8).contains(&d), "{dir}: duration {d}");
        if dir == "ts" {
            // MPEG-TS timestamps are continued by FFmpeg's discontinuity
            // handling, which may leave a few audio packets with equal
            // timestamps at the splice. Nothing else may be wrong.
            let run = Command::new(ffmpeg_bin()).args(["-v", "error", "-i"]).arg(&out).args(["-f", "null", "-"]).output().unwrap();
            let err = String::from_utf8_lossy(&run.stderr).to_string();
            let other: Vec<&str> = err.lines().filter(|l| !l.contains("non monotonically increasing dts") && !l.contains("Last message repeated")).collect();
            assert!(run.status.success() && other.is_empty() && err.lines().count() <= 3, "ts: {err}");
        } else {
            assert_decodes_cleanly(&out);
        }
        assert!(!media::has_timestamp_issues(&ffmpeg_bin(), &out), "{dir}");
        if let Some(gap) = max_video_gap(&out) {
            assert!(gap < 0.3, "{dir}: hole of {gap:.2}s in the video");
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.stats.as_ref().unwrap().segments_recorded, 35, "{dir}");
        assert_eq!(seen.stats.as_ref().unwrap().restarts_performed, 0, "{dir}");
    }
}

/// The CDN decides the playlist URL belongs to another client
/// (`403 w3: session_duplicated`): the recorder asks the site for a newly
/// issued stream right away and continues the same file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cdn_refusal_gets_a_fresh_stream_into_the_same_file() {
    need_ffmpeg!();
    let mut sc = Scenario::new(250).with("/live.m3u8", entries("land", 0..40)).with("/live2.m3u8", entries("land", 40..56));
    sc.endlist = false;
    sc.deny.insert("/live.m3u8", (4.0, "w3: session_duplicated"));
    let origin = origin(sc).await;
    let out = out_path("denied.mkv");
    let (seen, events) = collector();
    let mut req = request(&origin, "/live.m3u8", &out, events);
    req.site = TestSite::offering(&origin, "/live2.m3u8");
    cancel_after_hit(&origin, "/files/land/seg055.m4s", req.cancel.clone());
    let mut cfg = config();
    cfg.resume_grace_sec = 30;
    assert_eq!(sm_recorder::record(&cfg, req).await, RecordOutcome::Cancelled);
    assert_eq!(files_of(&out), vec!["denied.mkv"]);
    let seen = seen.lock().unwrap();
    assert!(seen.logs.iter().any(|l| l.contains("w3: session_duplicated") && l.contains("fresh stream")), "{:?}", seen.logs);
    assert!(seen.logs.iter().any(|l| l.contains("Stream is back after")));
    let recorded = seen.stats.as_ref().unwrap().segments_recorded as f64;
    // about 4 s at 4 segments/s before the refusal, then the 16 new ones
    assert!((28.0..=38.0).contains(&recorded), "{recorded} segments");
    let d = verify(&out, true).duration.unwrap();
    assert!((d - recorded).abs() < 0.7, "duration {d} for {recorded} segments: the timeline has a hole or an overlap");
    assert_decodes_cleanly(&out);
}

/// `403 w3: claims_denied` means the show ended or went private: handled
/// like any other end of the stream (grace window, then `Ended`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn claims_denied_is_the_end_of_the_show() {
    need_ffmpeg!();
    let mut sc = Scenario::new(250).with("/live.m3u8", entries("land", 0..SEGMENTS));
    sc.deny.insert("/live.m3u8", (3.0, "w3: claims_denied"));
    let origin = origin(sc).await;
    let out = out_path("claims.mkv");
    let (seen, events) = collector();
    let t0 = Instant::now();
    assert_eq!(sm_recorder::record(&config(), request(&origin, "/live.m3u8", &out, events)).await, RecordOutcome::Ended);
    assert!(t0.elapsed() < Duration::from_secs(14), "{:?}", t0.elapsed());
    let seen = seen.lock().unwrap();
    assert!(seen.logs.iter().any(|l| l.contains("show ended or went private (w3: claims_denied)")), "{:?}", seen.logs);
    verify(&out, true);
}

/// DRM-protected streams are refused with a clear error instead of
/// saving undecodable data: from the start, and when a running stream
/// switches to protected segments.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn drm_protected_stream_is_refused() {
    need_ffmpeg!();
    const KEY: &str = "#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key\",KEYFORMAT=\"com.apple.streamingkeydelivery\",KEYFORMATVERSIONS=\"1\"";
    let mut sc = Scenario::new(250).with("/live.m3u8", entries("land", 0..SEGMENTS));
    sc.key_after = Some((0, KEY));
    let origin1 = origin(sc).await;
    let out = out_path("drm.mkv");
    let (seen, events) = collector();
    let t0 = Instant::now();
    assert_eq!(sm_recorder::record(&config(), request(&origin1, "/live.m3u8", &out, events)).await, RecordOutcome::Failed);
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(!out.exists());
    assert!(seen.lock().unwrap().logs.iter().any(|l| l.contains("DRM-protected stream, cannot record")));
    assert!(!origin1.hits.lock().unwrap().iter().any(|h| h.ends_with(".m4s")), "no segment may be downloaded");

    let mut sc = Scenario::new(250).with("/live.m3u8", entries("land", 0..SEGMENTS));
    sc.key_after = Some((14, KEY));
    let origin2 = origin(sc).await;
    let out = out_path("drm-later.mkv");
    let (seen, events) = collector();
    assert_eq!(sm_recorder::record(&config(), request(&origin2, "/live.m3u8", &out, events)).await, RecordOutcome::Failed);
    assert!(seen.lock().unwrap().logs.iter().any(|l| l.contains("DRM-protected stream, cannot record") && l.contains("kept")));
    // what came before the switch is a valid file
    let d = verify(&out, true).duration.unwrap();
    assert!((8.0..=14.6).contains(&d), "duration {d}");
    assert_decodes_cleanly(&out);
}

/// The broadcaster switches camera: new init segment, new resolution.
/// Stream copy cannot put that into the same Matroska file, so the
/// recording continues in `name_part2.mkv`, within the same `record()`
/// call, and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resolution_change_continues_in_a_part2_file_when_copying() {
    need_ffmpeg!();
    let mut timeline = entries("land", 0..14);
    timeline.extend(entries("port", 14..44));
    let origin = origin(Scenario::new(250).with("/live.m3u8", timeline)).await;

    let first = out_path("switch.mkv");
    let second = sm_recorder::part_path(&first, 1);
    assert_eq!(second.file_name().unwrap(), "switch_part2.mkv");
    let _ = std::fs::remove_file(&second);
    let (seen, events) = collector();
    let outcome = sm_recorder::record(&config(), request(&origin, "/live.m3u8", &first, events)).await;
    assert_eq!(outcome, RecordOutcome::Ended);
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.resolutions, vec![(640, 360), (360, 640)]);
        assert_eq!(seen.started, vec![first.clone(), second.clone()], "Started announces every file");
        assert_eq!(seen.chunk_boundaries, 0, "Chunk is reserved for the configured limits");
        assert_eq!(seen.stats.as_ref().unwrap().restarts_performed, 0, "a format switch is not a failure");
        assert_eq!(seen.stats.as_ref().unwrap().segments_recorded, 44);
        assert!(seen.logs.iter().any(|l| l.contains("Starting a new file") && l.contains("switch_part2.mkv") && l.contains("Stream copy cannot continue")), "{:?}", seen.logs);
    }
    assert_eq!(files_of(&first), vec!["switch.mkv", "switch_part2.mkv"]);
    let info = verify(&first, true);
    assert_eq!((info.width, info.height), (640, 360));
    assert!((13.0..=14.6).contains(&info.duration.unwrap()), "{:?}", info.duration);
    assert_decodes_cleanly(&first);
    let info = verify(&second, true);
    assert_eq!((info.width, info.height), (360, 640));
    assert!((29.0..=30.6).contains(&info.duration.unwrap()), "{:?}", info.duration);
    assert_decodes_cleanly(&second);
}

/// Same switch while transcoding: the new format is scaled to the first
/// resolution and the show stays in ONE file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn resolution_change_stays_in_one_file_when_transcoding() {
    need_ffmpeg!();
    let mut timeline = entries("land", 0..14);
    timeline.extend(entries("port", 14..34));
    let origin = origin(Scenario::new(500).with("/live.m3u8", timeline)).await;
    let out = out_path("switch-enc.mkv");
    let _ = std::fs::remove_file(sm_recorder::part_path(&out, 1));
    let (seen, events) = collector();
    let mut cfg = config();
    cfg.encoding.encoder = EncoderType::X264;
    cfg.encoding.preset = "ultrafast".into();
    cfg.encoding.crf = 30;
    let outcome = sm_recorder::record(&cfg, request(&origin, "/live.m3u8", &out, events)).await;
    assert_eq!(outcome, RecordOutcome::Ended);
    assert_eq!(files_of(&out), vec!["switch-enc.mkv"]);
    let info = verify(&out, true);
    assert_eq!((info.width, info.height), (640, 360));
    let d = info.duration.unwrap();
    assert!((32.5..=34.8).contains(&d), "duration {d}");
    assert_decodes_cleanly(&out);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.started, vec![out.clone()]);
    assert_eq!(seen.resolutions, vec![(640, 360), (360, 640)], "Resolution reports the source stream");
    assert!(seen.logs.iter().any(|l| l.contains("scaled to 640x360")), "{:?}", seen.logs);
    assert!(seen.logs.iter().any(|l| l.contains("Joined 2 recording pieces")));
}

/// In-band camera switch: the stream we record keeps going, only the
/// master playlist flips to portrait. After it disagrees for 8 s the
/// recorder asks the site for the stream again and gets the portrait one,
/// which (stream copy) continues in `_part2`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn master_orientation_flip_fetches_the_new_stream() {
    need_ffmpeg!();
    let mut sc = Scenario::new(500).with("/live.m3u8", entries("land", 0..SEGMENTS)).with("/port.m3u8", entries("port", 0..SEGMENTS));
    sc.endlist = false;
    sc.master = Some(Box::new(|published| {
        let (lo, hi) = if published < 12 { ("640x360", "1280x720") } else { ("360x640", "720x1280") };
        format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION={lo}\n/live.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2500000,RESOLUTION={hi}\n/live.m3u8\n")
    }));
    let origin = origin(sc).await;
    let out = out_path("flip.mkv");
    let second = sm_recorder::part_path(&out, 1);
    let _ = std::fs::remove_file(&second);
    let (seen, events) = collector();
    let mut req = request(&origin, "/live.m3u8", &out, events);
    req.source.master_url = Some(format!("{}/master.m3u8", origin.base));
    req.site = TestSite::offering(&origin, "/port.m3u8");
    let cancel = req.cancel.clone();
    let watched = second.clone();
    tokio::spawn(async move {
        while !watched.exists() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        cancel.cancel();
    });
    let t0 = Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(60), sm_recorder::record(&config(), req)).await.expect("the flip was never acted on");
    assert_eq!(outcome, RecordOutcome::Cancelled);
    let took = t0.elapsed().as_secs_f64();
    // flip at ~4.5 s, noticed within a master poll (~5 s), held for 8 s, then 5 s of part 2
    assert!((17.0..=34.0).contains(&took), "took {took:.1}s");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.resolutions, vec![(640, 360), (360, 640)]);
    assert_eq!(seen.chunk_boundaries, 0);
    assert_eq!(seen.started, vec![out.clone(), second.clone()]);
    assert!(seen.logs.iter().any(|l| l.contains("master playlist switched orientation")));
    assert!(seen.logs.iter().any(|l| l.contains("resolution changed from 640x360 to 360x640")), "{:?}", seen.logs);
    assert!(origin.hits.lock().unwrap().iter().filter(|h| h.as_str() == "/master.m3u8").count() >= 3);
    assert_eq!(verify(&out, true).width, 640);
    assert_eq!(verify(&second, true).width, 360);
}

/// Split audio (LL-HLS style): separate video and audio playlists are
/// merged into one file with both tracks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn split_audio_is_merged() {
    need_ffmpeg!();
    let sc = Scenario::new(250).with("/video.m3u8", entries("vonly", 0..20)).with("/audio.m3u8", entries("aonly", 0..20));
    let origin = origin(sc).await;
    let out = out_path("split.mkv");
    let (seen, events) = collector();
    let mut req = request(&origin, "/video.m3u8", &out, events);
    req.source.audio_url = Some(format!("{}/audio.m3u8", origin.base));
    let outcome = sm_recorder::record(&config(), req).await;
    assert_eq!(outcome, RecordOutcome::Ended);
    let info = verify(&out, true);
    assert_eq!(info.audio_codec, "aac");
    assert_eq!((info.width, info.height), (640, 360));
    assert!((18.5..=20.6).contains(&info.duration.unwrap()), "{:?}", info.duration);
    assert_decodes_cleanly(&out);
    assert!(seen.lock().unwrap().logs.iter().any(|l| l.contains("merged video+audio init")));
    // both tracks cover the whole recording (no dropped audio fragments)
    let probe = Command::new("ffprobe").args(["-v", "error", "-count_packets", "-show_entries", "stream=codec_type,nb_read_packets", "-of", "csv=p=0"]).arg(&out).output();
    if let Ok(p) = probe {
        let text = String::from_utf8_lossy(&p.stdout).to_string();
        let count = |kind: &str| text.lines().find(|l| l.starts_with(kind)).and_then(|l| l.split(',').nth(1)).and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0);
        assert!((560..=600).contains(&count("video")), "video packets: {text}");
        // 20 s of AAC at 48 kHz = ~937 frames
        assert!((880..=945).contains(&count("audio")), "audio packets: {text}");
    }
}

/// MPEG-TS input, x264 transcode with a size limit, preview through the
/// shared decoder.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transcodes_mpegts_with_preview() {
    need_ffmpeg!();
    let origin = origin(Scenario::new(500).with("/live.m3u8", entries("ts", 0..16))).await;
    let out = out_path("transcode.mkv");
    let (seen, events) = collector();
    let mut cfg = config();
    cfg.encoding.encoder = EncoderType::X264;
    cfg.encoding.preset = "ultrafast".into();
    cfg.encoding.crf = 30;
    cfg.encoding.max_height = 240;
    cfg.encoding.copy_audio = false;
    cfg.encoding.audio_bitrate = 64;
    let outcome = sm_recorder::record(&cfg, request(&origin, "/live.m3u8", &out, events)).await;
    assert_eq!(outcome, RecordOutcome::Ended);
    let info = verify(&out, true);
    assert_eq!(info.video_codec, "h264");
    assert_eq!(info.height, 240);
    assert!((14.5..=16.6).contains(&info.duration.unwrap()), "{:?}", info.duration);
    assert_decodes_cleanly(&out);
    let seen = seen.lock().unwrap();
    assert_eq!(seen.resolutions, vec![(640, 360)], "Resolution reports the source stream");
    // full decode is available for free when transcoding: 2 fps
    assert!((26..=33).contains(&seen.previews.len()), "{} previews", seen.previews.len());
    assert_valid_previews(&seen, 480);
}

/// Chunk by size: the file is closed at the limit and the bot loop is
/// told to continue in a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chunk_by_size_closes_the_file_at_the_limit() {
    need_ffmpeg!();
    let origin = origin(Scenario::new(250).with("/live.m3u8", entries("heavy", 0..40))).await;
    let out = out_path("chunk-size.mkv");
    let (seen, events) = collector();
    let mut cfg = config();
    cfg.recording_mode = 1;
    cfg.chunk_size_mb = 50;
    // the playlist-rewrite path (Stripchat) honours the limit as well
    let mut req = request(&origin, "/live.m3u8", &out, events);
    req.source.needs_playlist_rewrite = true;
    let outcome = sm_recorder::record(&cfg, req).await;
    assert_eq!(outcome, RecordOutcome::Chunk);
    let size = std::fs::metadata(&out).unwrap().len();
    // checked once a second while ~12 MB/s arrive
    assert!((50 * 1024 * 1024..90 * 1024 * 1024).contains(&size), "size {size}");
    let info = verify(&out, true);
    assert!(info.duration.unwrap() < 36.0, "stopped before the stream ended");
    assert_eq!(seen.lock().unwrap().chunk_boundaries, 1);
}

/// Chunk by duration (1 minute is the smallest limit, so this one runs for
/// a minute: `cargo test -p sm-recorder --test e2e -- --ignored`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "takes 65 seconds"]
async fn chunk_by_duration_closes_the_file_after_a_minute() {
    need_ffmpeg!();
    let origin = origin(Scenario::new(1000).with("/live.m3u8", entries("land", 0..SEGMENTS))).await;
    let out = out_path("chunk-time.mkv");
    let (seen, events) = collector();
    let mut cfg = config();
    cfg.recording_mode = 2;
    cfg.chunk_duration_min = 1;
    let t0 = Instant::now();
    let outcome = sm_recorder::record(&cfg, request(&origin, "/live.m3u8", &out, events)).await;
    assert_eq!(outcome, RecordOutcome::Chunk);
    assert!((60.0..=66.0).contains(&t0.elapsed().as_secs_f64()), "{:?}", t0.elapsed());
    let info = verify(&out, true);
    // 3 seeded segments + one per second for a minute
    assert!((58.0..=65.0).contains(&info.duration.unwrap()), "{:?}", info.duration);
    assert_decodes_cleanly(&out);
    assert_eq!(seen.lock().unwrap().chunk_boundaries, 1);
}

/// A playlist that is already gone is reported as a failure, quickly, and
/// leaves no file behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_playlist_fails_without_leaving_a_file() {
    need_ffmpeg!();
    let origin = origin(Scenario::new(250)).await;
    let out = out_path("gone.mkv");
    let (seen, events) = collector();
    let t0 = Instant::now();
    let outcome = sm_recorder::record(&config(), request(&origin, "/nope.m3u8", &out, events)).await;
    assert_eq!(outcome, RecordOutcome::Failed);
    assert!(t0.elapsed() < Duration::from_secs(5));
    assert!(!out.exists());
    assert!(seen.lock().unwrap().started.is_empty());
}

/// Contact sheet + in-place Matroska edits on a real recording.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn contact_sheet_and_mkv_edits_on_a_recording() {
    need_ffmpeg!();
    let origin = origin(Scenario::new(100).with("/live.m3u8", entries("land", 0..60))).await;
    let out = out_path("sheet.mkv");
    let (_seen, events) = collector();
    let mut cfg = config();
    cfg.enable_preview_capture = false;
    assert_eq!(sm_recorder::record(&cfg, request(&origin, "/live.m3u8", &out, events)).await, RecordOutcome::Ended);
    let before = verify(&out, true);

    cfg.thumbnail_width = 1600;
    cfg.thumbnail_columns = 4;
    cfg.thumbnail_rows = 3;
    let sheet = sm_recorder::generate_thumbnail(&cfg, &out).await.expect("contact sheet");
    assert_eq!(sheet, out.with_extension("thumb.jpg"));
    let img = image::open(&sheet).expect("sheet decodes");
    assert!(img.width() > 1580 && img.width() <= 1600, "width {}", img.width());
    assert!(std::fs::metadata(&sheet).unwrap().len() > 50_000);

    // the same API the thumbnail tool uses, WebP this time
    let webp = out.with_extension("thumb.webp");
    let opts = sm_recorder::SheetOptions { width: 960, columns: 3, rows: 2, format: sm_recorder::SheetFormat::from_path(&webp), ..Default::default() };
    let (ff, video, target) = (ffmpeg_bin(), out.clone(), webp.clone());
    let info = tokio::task::spawn_blocking(move || sm_recorder::contact_sheet(&ff, &video, &target, &opts)).await.unwrap().unwrap();
    assert_eq!(info.tiles, 6);
    assert!(info.times.windows(2).all(|w| w[1] > w[0]), "tiles are chronological: {:?}", info.times);
    assert_eq!(image::open(&webp).unwrap().width(), info.width);

    // cover art, processed tag and VR metadata, all in place
    let jpeg = std::fs::read(&sheet).unwrap();
    let size_before = std::fs::metadata(&out).unwrap().len();
    assert!(!media::has_cover_art(&ffmpeg_bin(), &out));
    sm_recorder::mkv_edit::set_cover_art(&out, &jpeg).unwrap();
    assert!(media::write_processed_tag(&out));
    media::inject_vr_spatial_metadata(&out).unwrap();
    assert!(media::has_processed_tag(&out));
    assert!(media::has_cover_art(&ffmpeg_bin(), &out));
    // FFmpeg agrees with every edit, and the media is untouched
    let after = verify(&out, true);
    assert_eq!(after.duration, before.duration);
    assert!(after.has_cover, "ffmpeg sees the cover attachment");
    assert_eq!(after.tag("THUMBNAILED"), Some("done"));
    let banner = Command::new(ffmpeg_bin()).args(["-hide_banner", "-i"]).arg(&out).output().unwrap();
    let banner = String::from_utf8_lossy(&banner.stderr).to_string();
    assert!(banner.contains("stereo_mode") && banner.contains("left_right"), "{banner}");
    assert!(banner.to_lowercase().contains("spherical") || banner.to_lowercase().contains("equirectangular"), "{banner}");
    assert_decodes_cleanly(&out);
    assert!(!media::has_timestamp_issues(&ffmpeg_bin(), &out));
    let grown = std::fs::metadata(&out).unwrap().len() - size_before;
    assert!(grown < jpeg.len() as u64 + 4096, "only the attachment was added ({grown} bytes)");
}
