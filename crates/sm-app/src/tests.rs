//! The bot state machine and the manager, driven by a scripted site plugin
//! and a scripted recorder on tokio's paused clock: every time below is
//! virtual seconds since the start of the test.

use crate::bot::{Bot, BotDeps, BotEvent};
use crate::group::{GroupDeps, ModelGroup};
use crate::hooks::Outside;
use crate::limits::{RecordingSlots, SitePacers};
use crate::logging::LogHub;
use crate::manager::{BotManager, ManagerOptions};
use crate::paths;
use crate::rec::Recorder;
use crate::sites::{SiteDef, Sites};
use crate::timing::Timings;
use async_trait::async_trait;
use parking_lot::Mutex;
use sm_core::config::{AppConfig, ModelConfigStore, NotifyHook, ResolutionSelect, SharedConfig};
use sm_core::control::ManagerEvent;
use sm_core::recorder::{RecordOutcome, RecordRequest, RecorderEvent};
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, StreamSource};
use sm_core::{RecordingStats, Status};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::time::Instant;

const FAKE: SiteInfo = SiteInfo {
    name: "Fake",
    slug: "FK",
    color: 0x112233,
    prefer_external_recorder: false,
    master_url_is_single_use: false,
    is_vr: false,
};
const OTHER: SiteInfo = SiteInfo { name: "Other", slug: "OT", ..FAKE };
const FAKE_VR: SiteInfo = SiteInfo { name: "FakeVR", slug: "FKVR", is_vr: true, ..FAKE };

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

async fn until(epoch: Instant, t: u64) {
    tokio::time::sleep_until(epoch + secs(t)).await;
}

// ── Scripted site plugin ──────────────────────────────────────────

type StatusAt = Box<dyn Fn(u64) -> Status + Send + Sync>;

struct FakePlugin {
    info: SiteInfo,
    username: Mutex<String>,
    /// Answers in order; when used up, `fallback` repeats.
    queue: Mutex<VecDeque<Status>>,
    fallback: Status,
    /// When set, the status is a function of the time instead.
    by_time: Option<StatusAt>,
    epoch: Instant,
    calls: Mutex<Vec<(u64, Status)>>,
    /// The master playlist says portrait.
    portrait: AtomicBool,
    /// The site API says "phone".
    api_mobile: AtomicBool,
    /// `Retry-After` of the last rate-limit answer.
    retry_after: Mutex<Option<Duration>>,
}

impl FakePlugin {
    fn build(info: SiteInfo, username: &str, queue: &[Status], fallback: Status, by_time: Option<StatusAt>) -> Arc<Self> {
        Arc::new(Self {
            info,
            username: Mutex::new(username.to_owned()),
            queue: Mutex::new(queue.iter().copied().collect()),
            fallback,
            by_time,
            epoch: Instant::now(),
            calls: Mutex::new(Vec::new()),
            portrait: AtomicBool::new(false),
            api_mobile: AtomicBool::new(false),
            retry_after: Mutex::new(None),
        })
    }

    fn new(username: &str, queue: &[Status], fallback: Status) -> Arc<Self> {
        Self::build(FAKE, username, queue, fallback, None)
    }

    fn on(info: SiteInfo, username: &str, queue: &[Status], fallback: Status) -> Arc<Self> {
        Self::build(info, username, queue, fallback, None)
    }

    fn timed(username: &str, f: impl Fn(u64) -> Status + Send + Sync + 'static) -> Arc<Self> {
        Self::build(FAKE, username, &[], Status::Offline, Some(Box::new(f)))
    }

    fn call_times(&self) -> Vec<u64> {
        self.calls.lock().iter().map(|c| c.0).collect()
    }
}

#[async_trait]
impl SitePlugin for FakePlugin {
    fn info(&self) -> SiteInfo {
        self.info
    }
    fn api_mobile_hint(&self) -> bool {
        self.api_mobile.load(Ordering::SeqCst)
    }
    fn retry_after(&self) -> Option<Duration> {
        *self.retry_after.lock()
    }
    fn username(&self) -> String {
        self.username.lock().clone()
    }
    fn set_username(&self, name: &str) {
        *self.username.lock() = name.to_owned();
    }
    async fn check_status(&self) -> Status {
        let now = self.epoch.elapsed().as_secs();
        let status = match &self.by_time {
            Some(f) => f(now),
            None => self.queue.lock().pop_front().unwrap_or(self.fallback),
        };
        self.calls.lock().push((now, status));
        status
    }
    async fn get_stream(&self, _sel: &ResolutionSelect) -> Option<StreamSource> {
        Some(StreamSource {
            media_url: "http://fake.invalid/media.m3u8".into(),
            width: 1920,
            height: 1080,
            portrait: self.portrait.load(Ordering::SeqCst),
            ..StreamSource::default()
        })
    }
    fn website_url(&self) -> String {
        format!("http://fake.invalid/{}", self.username())
    }
}

// ── Scripted recorder ─────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Take {
    /// Write data, run for this long, then return the outcome.
    Hold(u64, RecordOutcome),
    /// Fail after this long without having written anything.
    FailEmpty(u64),
    /// Report this many bytes written after this long, then keep running.
    Stats { after: u64, bytes: u64 },
    /// Report this resolution after this long, then keep running.
    Resolution { after: u64, width: u32, height: u32 },
    /// What the real recorder does: keep the file open, look for the
    /// stream every 5 s, give up (`Ended`) only when it has been gone for
    /// longer than `resume_grace_sec`.
    Resilient,
    UntilCancelled,
}

struct FakeRecorder {
    script: Mutex<VecDeque<Take>>,
    /// Scripts for one model only, by username; they win over `script`.
    by_user: Mutex<HashMap<String, VecDeque<Take>>>,
    epoch: Instant,
    /// (start time, output path) of every `record` call.
    calls: Mutex<Vec<(u64, PathBuf)>>,
    cancelled: AtomicUsize,
    thumbnails: Mutex<Vec<PathBuf>>,
}

impl FakeRecorder {
    fn new(script: &[Take]) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(script.iter().copied().collect()),
            by_user: Mutex::new(HashMap::new()),
            epoch: Instant::now(),
            calls: Mutex::new(Vec::new()),
            cancelled: AtomicUsize::new(0),
            thumbnails: Mutex::new(Vec::new()),
        })
    }
    fn script_for(&self, username: &str, script: &[Take]) {
        self.by_user.lock().insert(username.to_owned(), script.iter().copied().collect());
    }
    /// Calls as a sorted list, for recordings that start at the same time.
    fn calls_sorted(&self) -> Vec<(u64, PathBuf)> {
        let mut calls = self.calls();
        calls.sort();
        calls
    }
    fn calls(&self) -> Vec<(u64, PathBuf)> {
        self.calls.lock().clone()
    }
}

#[async_trait]
impl Recorder for FakeRecorder {
    async fn record(&self, cfg: &AppConfig, req: RecordRequest) -> RecordOutcome {
        self.calls.lock().push((self.epoch.elapsed().as_secs(), req.output.clone()));
        (req.events)(RecorderEvent::Started { file: req.output.clone() });
        let own = self.by_user.lock().get_mut(&req.site.username()).map(|q| q.pop_front());
        let take = match own {
            Some(take) => take.unwrap_or(Take::UntilCancelled),
            None => self.script.lock().pop_front().unwrap_or(Take::UntilCancelled),
        };
        if !matches!(take, Take::FailEmpty(_)) {
            std::fs::write(&req.output, b"video data").unwrap();
        }
        let cancelled = || {
            self.cancelled.fetch_add(1, Ordering::SeqCst);
            RecordOutcome::Cancelled
        };
        match take {
            Take::Hold(d, outcome) => tokio::select! {
                _ = tokio::time::sleep(secs(d)) => outcome,
                _ = req.cancel.cancelled() => cancelled(),
            },
            Take::FailEmpty(d) => tokio::select! {
                _ = tokio::time::sleep(secs(d)) => RecordOutcome::Failed,
                _ = req.cancel.cancelled() => cancelled(),
            },
            Take::Stats { after, bytes } => {
                tokio::select! {
                    _ = tokio::time::sleep(secs(after)) => {}
                    _ = req.cancel.cancelled() => return cancelled(),
                }
                (req.events)(RecorderEvent::Stats(RecordingStats { bytes_written: bytes, ..RecordingStats::default() }));
                req.cancel.cancelled().await;
                cancelled()
            }
            Take::Resolution { after, width, height } => {
                tokio::select! {
                    _ = tokio::time::sleep(secs(after)) => {}
                    _ = req.cancel.cancelled() => return cancelled(),
                }
                (req.events)(RecorderEvent::Resolution { width, height });
                req.cancel.cancelled().await;
                cancelled()
            }
            Take::Resilient => {
                let sel = ResolutionSelect { wanted_height: cfg.resolution, pref: cfg.resolution_pref };
                let mut gone_since: Option<Instant> = None;
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(secs(5)) => {}
                        _ = req.cancel.cancelled() => return cancelled(),
                    }
                    if req.site.fresh_stream(&sel).await.is_some() {
                        gone_since = None;
                    } else {
                        let since = *gone_since.get_or_insert_with(Instant::now);
                        if since.elapsed() > secs(cfg.resume_grace_sec as u64) {
                            return RecordOutcome::Ended;
                        }
                    }
                }
            }
            Take::UntilCancelled => {
                req.cancel.cancelled().await;
                cancelled()
            }
        }
    }

    async fn generate_thumbnail(&self, _cfg: &AppConfig, video: &Path) -> anyhow::Result<PathBuf> {
        self.thumbnails.lock().push(video.to_path_buf());
        Ok(video.with_extension("jpg"))
    }
}

// ── Harness ───────────────────────────────────────────────────────

type Seen = Arc<Mutex<Vec<(u64, BotEvent, Status, bool)>>>;

struct Rig {
    epoch: Instant,
    dir: PathBuf,
    config: Arc<SharedConfig>,
    recorder: Arc<FakeRecorder>,
    plugin: Arc<FakePlugin>,
    bot: Arc<Bot>,
    seen: Seen,
}

fn test_config(tag: &str) -> (PathBuf, AppConfig) {
    let dir = paths::test_dir(tag);
    let mut cfg = AppConfig::default();
    cfg.config_dir = dir.clone();
    cfg.downloads_dir = dir.join("downloads");
    cfg.filename_format = "{n}".into();
    cfg.thumbnail_enabled = false;
    (dir, cfg)
}

fn rig_with(tag: &str, plugin: Arc<FakePlugin>, script: &[Take], tweak: impl FnOnce(&mut AppConfig)) -> Rig {
    let (dir, mut cfg) = test_config(tag);
    tweak(&mut cfg);
    let config = Arc::new(SharedConfig::new(cfg));
    let recorder = FakeRecorder::new(script);
    let deps = BotDeps {
        config: config.clone(),
        recorder: recorder.clone(),
        timings: Some(Timings::default()),
        disk_probe: Arc::new(|_| Some(50.0)),
        pacer: None,
        slots: None,
    };
    let bot = Bot::new(FAKE, plugin.clone(), deps);
    let seen: Seen = Arc::new(Mutex::new(Vec::new()));
    let epoch = Instant::now();
    let sink = seen.clone();
    bot.set_callback(Some(Arc::new(move |ev, st| {
        sink.lock().push((epoch.elapsed().as_secs(), ev.clone(), st.status, st.recording));
    })));
    Rig { epoch, dir, config, recorder, plugin, bot, seen }
}

impl Rig {
    /// `downloads/<folder>/<n>.mkv`
    fn file(&self, n: u32) -> PathBuf {
        let cfg = self.config.get();
        paths::output_folder(&cfg, "alice", "FK").join(format!("{n}{}", cfg.container.extension()))
    }

    /// Statuses in the order they were announced, repeats collapsed.
    fn statuses(&self) -> Vec<Status> {
        let mut out: Vec<Status> = Vec::new();
        for (_, _, status, _) in self.seen.lock().iter() {
            if out.last() != Some(status) {
                out.push(*status);
            }
        }
        out
    }

    /// (time, started?, file) for every recording start and stop.
    fn recordings(&self) -> Vec<(u64, bool, String)> {
        self.seen
            .lock()
            .iter()
            .filter_map(|(t, ev, _, _)| match ev {
                BotEvent::RecordingStarted { file } => Some((*t, true, file.clone())),
                BotEvent::RecordingStopped { file } => Some((*t, false, file.clone())),
                _ => None,
            })
            .collect()
    }

    async fn finish(self) {
        self.bot.stop().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

use Status::{Error, NotExist, Offline, Private, Public, RateLimit};

// ── Bot state machine ─────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn offline_public_offline() {
    let plugin = FakePlugin::new("alice", &[Offline, Offline, Public, Public], Offline);
    let r = rig_with("opo", plugin, &[Take::Hold(60, RecordOutcome::Ended)], |_| {});
    r.bot.start();
    assert!(r.bot.is_running());

    until(r.epoch, 30).await;
    let st = r.bot.get_state();
    assert_eq!((st.status, st.recording, st.running), (Public, true, true));
    assert_eq!(st.current_file, r.file(1).to_string_lossy());
    assert_eq!(st.file_count, 1);

    until(r.epoch, 90).await;
    // 5 s offline polls; a second check when entering the download loop;
    // 2 s after the recording ended the stream is checked again.
    assert_eq!(&r.plugin.call_times()[..7], &[0, 5, 10, 10, 72, 72, 77]);
    assert_eq!(r.recorder.calls(), vec![(10, r.file(1))]);
    let file = r.file(1).to_string_lossy().into_owned();
    assert_eq!(r.recordings(), vec![(10, true, file.clone()), (70, false, file)]);
    assert_eq!(r.statuses(), vec![Offline, Public, Offline]);
    let st = r.bot.get_state();
    assert_eq!((st.status, st.recording), (Offline, false));
    assert_eq!(st.total_bytes, 10);
    assert!(r.file(1).exists());

    let bot = r.bot.clone();
    r.finish().await;
    let st = bot.get_state();
    assert_eq!((st.status, st.running, st.recording), (Status::NotRunning, false, false));
    assert!(!bot.is_alive());
}

#[tokio::test(start_paused = true)]
async fn private_and_long_offline_poll_intervals() {
    let plugin = FakePlugin::new("alice", &[Private, Private], Offline);
    let r = rig_with("longoff", plugin, &[], |_| {});
    r.bot.start();
    until(r.epoch, 240).await;
    let t = r.plugin.call_times();
    // Private: 5 s. Offline: 5 s until 180 s of offline time, then 15 s.
    assert_eq!(&t[..4], &[0, 5, 10, 15]);
    let offline: Vec<u64> = t[2..].to_vec();
    assert_eq!(offline[35], 10 + 175);
    assert_eq!(&offline[36..39], &[190, 205, 220]);
    assert!(r.recorder.calls().is_empty());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn rate_limit_waits_three_minutes() {
    let plugin = FakePlugin::new("alice", &[RateLimit], Offline);
    let r = rig_with("rate", plugin, &[], |_| {});
    r.bot.start();
    until(r.epoch, 100).await;
    assert_eq!(r.bot.get_state().status, RateLimit);
    until(r.epoch, 187).await;
    assert_eq!(r.plugin.call_times(), vec![0, 180, 185]);
    assert_eq!(r.statuses(), vec![RateLimit, Offline]);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn error_streak_backs_off() {
    let plugin = FakePlugin::new("alice", &[], Error);
    let r = rig_with("errors", plugin, &[], |_| {});
    r.bot.start();
    until(r.epoch, 390).await;
    assert_eq!(r.bot.get_state().consecutive_errors, 20);
    until(r.epoch, 440).await;
    let t = r.plugin.call_times();
    // 20 errors 20 s apart, then one extra 15 s pause and a fresh count
    let expected: Vec<u64> = (0..20).map(|i| i * 20).collect();
    assert_eq!(&t[..20], &expected[..]);
    assert_eq!(&t[20..], &[415, 435]);
    assert_eq!(r.bot.get_state().consecutive_errors, 2);
    assert!(r.bot.is_running());
    assert_eq!(r.statuses(), vec![Error]);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn an_error_streak_ends_with_any_other_status() {
    let plugin = FakePlugin::new("alice", &[Error, Error, Offline, Error], Offline);
    let r = rig_with("errreset", plugin, &[], |_| {});
    r.bot.start();
    until(r.epoch, 41).await;
    assert_eq!(r.bot.get_state().consecutive_errors, 0);
    until(r.epoch, 46).await;
    assert_eq!(r.plugin.call_times(), vec![0, 20, 40, 45]);
    assert_eq!(r.bot.get_state().consecutive_errors, 1);
    r.finish().await;
}

async fn nonexistent(auto_remove: bool) {
    let plugin = FakePlugin::new("alice", &[Offline, NotExist], Offline);
    let r = rig_with("gone", plugin, &[], |c| c.auto_remove_non_existent = auto_remove);
    r.bot.start();
    until(r.epoch, 60).await;
    // The bot stopped itself on the spot and does not poll again
    assert_eq!(r.plugin.call_times(), vec![0, 5]);
    assert!(!r.bot.is_running());
    assert!(!r.bot.is_alive());
    assert_eq!(r.bot.get_state().status, Status::NotRunning);
    let asked: Vec<u64> = r
        .seen
        .lock()
        .iter()
        .filter(|(_, ev, _, _)| matches!(ev, BotEvent::AutoRemove { reason: "non-existent" }))
        .map(|e| e.0)
        .collect();
    assert_eq!(asked, if auto_remove { vec![5] } else { vec![] });

    // A manual start tries again
    r.bot.start();
    until(r.epoch, 61).await;
    assert_eq!(r.plugin.call_times(), vec![0, 5, 60]);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn nonexistent_stops_the_bot() {
    nonexistent(false).await;
}

#[tokio::test(start_paused = true)]
async fn nonexistent_asks_for_removal_when_enabled() {
    nonexistent(true).await;
}

#[tokio::test(start_paused = true)]
async fn recorder_chunks_restart_at_once_with_the_next_number() {
    let plugin = FakePlugin::new("alice", &[], Public);
    let script = [Take::Hold(30, RecordOutcome::Chunk), Take::Hold(30, RecordOutcome::Chunk)];
    let r = rig_with("chunk", plugin, &script, |_| {});
    r.bot.start();
    until(r.epoch, 75).await;
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1)), (30, r.file(2)), (60, r.file(3))]);
    // One status check per file plus the one that found the model
    assert_eq!(r.plugin.call_times(), vec![0, 0, 30, 60]);
    let st = r.bot.get_state();
    assert_eq!((st.file_count, st.recording, st.status), (3, true, Public));
    assert_eq!(st.total_bytes, 20);
    assert_eq!(r.statuses(), vec![Public]);
    let (f1, f2, f3) = (r.file(1), r.file(2), r.file(3));
    r.finish().await;
    // finish() removed the folder; the files were there until then
    let _ = (f1, f2, f3);
}

#[tokio::test(start_paused = true)]
async fn size_limit_closes_the_file_and_opens_the_next() {
    let plugin = FakePlugin::new("alice", &[], Public);
    let script = [Take::Stats { after: 10, bytes: 60 * 1024 * 1024 }];
    let r = rig_with("size", plugin, &script, |c| {
        c.recording_mode = 1;
        c.chunk_size_mb = 50;
    });
    r.bot.start();
    until(r.epoch, 15).await;
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1)), (10, r.file(2))]);
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 1);
    assert!(r.file(1).exists() && r.file(2).exists());
    assert!(r.bot.get_state().recording);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn below_the_size_limit_nothing_is_split() {
    let plugin = FakePlugin::new("alice", &[], Public);
    let script = [Take::Stats { after: 10, bytes: 40 * 1024 * 1024 }];
    let r = rig_with("nosplit", plugin, &script, |c| {
        c.recording_mode = 1;
        c.chunk_size_mb = 50;
    });
    r.bot.start();
    until(r.epoch, 600).await;
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1))]);
    assert_eq!(r.bot.get_state().recording_stats.bytes_written, 40 * 1024 * 1024);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn stop_in_the_middle_of_a_recording() {
    let plugin = FakePlugin::new("alice", &[], Public);
    let r = rig_with("cancel", plugin, &[], |c| c.thumbnail_enabled = true);
    r.bot.start();
    until(r.epoch, 30).await;
    assert!(r.bot.get_state().recording);

    r.bot.stop().await;
    assert_eq!(r.epoch.elapsed().as_secs(), 30, "stop must not wait for a timer");
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 1);
    let st = r.bot.get_state();
    assert_eq!((st.status, st.running, st.recording), (Status::NotRunning, false, false));
    assert!(!r.bot.is_alive());
    let file = r.file(1).to_string_lossy().into_owned();
    assert_eq!(r.recordings(), vec![(0, true, file.clone()), (30, false, file)]);
    // The file is kept and finalised like any other recording
    assert!(r.file(1).exists());
    assert_eq!(*r.recorder.thumbnails.lock(), vec![r.file(1)]);
    assert_eq!(st.total_bytes, 10);

    // Nothing happens while stopped
    until(r.epoch, 100).await;
    assert_eq!(r.plugin.call_times(), vec![0, 0]);

    // A new start is a new session with the next number
    r.bot.start();
    until(r.epoch, 101).await;
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1)), (100, r.file(2))]);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn request_quit_then_join() {
    let plugin = FakePlugin::new("alice", &[], Public);
    let r = rig_with("quit", plugin, &[], |_| {});
    r.bot.start();
    until(r.epoch, 5).await;
    r.bot.request_quit();
    r.bot.join().await;
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(r.bot.get_state().status, Status::NotRunning);
    assert!(!r.bot.is_running());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn resync_wakes_a_sleeping_bot() {
    let plugin = FakePlugin::new("alice", &[RateLimit], Offline);
    let r = rig_with("resync", plugin, &[], |_| {});
    r.bot.start();
    until(r.epoch, 50).await;
    r.bot.force_resync();
    until(r.epoch, 51).await;
    assert_eq!(r.plugin.call_times(), vec![0, 50]);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_failed_recording_is_retried_while_still_public() {
    let plugin = FakePlugin::new("alice", &[], Public);
    // First attempt dies without a byte, the second with data on disk
    let script = [Take::FailEmpty(10), Take::Hold(10, RecordOutcome::Failed)];
    let r = rig_with("fail", plugin, &script, |_| {});
    r.bot.start();
    until(r.epoch, 75).await;
    // 20 s after a failure the status is checked, then the next attempt.
    // Nothing was written the first time, so number 1 is used again; the
    // second attempt left data behind, which keeps its number.
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1)), (30, r.file(1)), (60, r.file(2))]);
    assert_eq!(r.bot.get_state().total_bytes, 0);
    assert!(r.file(1).exists(), "a failed recording with data is kept");
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn failed_recording_and_model_gone_leaves_the_download_loop() {
    let plugin = FakePlugin::new("alice", &[Public, Public], Offline);
    let r = rig_with("failgone", plugin, &[Take::FailEmpty(10)], |_| {});
    r.bot.start();
    until(r.epoch, 40).await;
    assert_eq!(r.recorder.calls().len(), 1);
    assert_eq!(&r.plugin.call_times()[..4], &[0, 0, 30, 30]);
    assert_eq!(r.statuses(), vec![Public, Offline]);
    assert!(!r.file(1).exists());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn low_disk_space_blocks_recording() {
    let (dir, cfg) = test_config("disk");
    let config = Arc::new(SharedConfig::new(cfg));
    let recorder = FakeRecorder::new(&[]);
    let plugin = FakePlugin::new("alice", &[], Public);
    let free = Arc::new(Mutex::new(2.0f32));
    let probe = free.clone();
    let deps = BotDeps {
        config,
        recorder: recorder.clone(),
        timings: Some(Timings::default()),
        disk_probe: Arc::new(move |_| Some(*probe.lock())),
        pacer: None,
        slots: None,
    };
    let bot = Bot::new(FAKE, plugin, deps);
    let epoch = Instant::now();
    bot.start();
    until(epoch, 50).await;
    assert!(recorder.calls().is_empty(), "2% free is below the 5% minimum");
    assert!(!bot.get_state().recording);

    *free.lock() = 40.0;
    until(epoch, 75).await;
    assert_eq!(recorder.calls().len(), 1);

    // Space runs out during the recording: checked on progress reports,
    // at most every 30 s
    *free.lock() = 1.0;
    bot.stop().await;
    let _ = std::fs::remove_dir_all(dir);
}

/// A portrait stream that turns to landscape after 20 s, stopped at `stop_at`.
async fn orientation_switch(tag: &str, stop_at: u64, split: bool) -> (Rig, PathBuf) {
    let plugin = FakePlugin::new("alice", &[], Public);
    plugin.portrait.store(true, Ordering::SeqCst);
    let script = [Take::Resolution { after: 20, width: 1920, height: 1080 }];
    let r = rig_with(tag, plugin, &script, |c| c.split_on_orientation_change = split);
    r.bot.start();
    until(r.epoch, 5).await;
    assert!(r.bot.is_mobile());
    until(r.epoch, 25).await;
    assert!(!r.bot.is_mobile());
    until(r.epoch, stop_at).await;
    let folder = r.file(1).parent().unwrap().to_path_buf();
    (r, folder)
}

#[tokio::test(start_paused = true)]
async fn orientation_switch_keeps_one_file_and_refiles_it_at_the_end() {
    let (r, folder) = orientation_switch("orient1", 100, false).await;
    // Still the one recording that started in Mobile/
    assert_eq!(r.recorder.calls(), vec![(0, folder.join("Mobile").join("1.mkv"))]);
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 0);
    assert!(r.bot.get_state().recording);
    assert_eq!(r.bot.active_files(), vec![folder.join("Mobile").join("1.mkv")]);

    r.bot.stop().await;
    // 20 s portrait, 80 s landscape: it belongs to the main folder
    assert!(folder.join("1.mkv").is_file());
    assert!(!folder.join("Mobile").exists());
    let stopped = r.recordings().pop().unwrap();
    assert_eq!(stopped, (100, false, folder.join("1.mkv").to_string_lossy().into_owned()));
    assert_eq!(r.bot.get_state().current_file, folder.join("1.mkv").to_string_lossy());
    assert!(r.bot.active_files().is_empty());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_mostly_portrait_recording_stays_in_mobile() {
    let (r, folder) = orientation_switch("orient2", 30, false).await;
    r.bot.stop().await;
    assert_eq!(r.recorder.calls().len(), 1);
    assert!(folder.join("Mobile").join("1.mkv").is_file());
    assert!(!folder.join("1.mkv").exists());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn separate_mobile_recording_splits_at_the_switch() {
    let (r, folder) = orientation_switch("orient3", 30, true).await;
    assert_eq!(r.recorder.calls(), vec![(0, folder.join("Mobile").join("1.mkv")), (20, folder.join("1.mkv"))]);
    r.bot.stop().await;
    assert!(folder.join("Mobile").join("1.mkv").is_file() && folder.join("1.mkv").is_file());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_wrong_master_playlist_is_corrected_by_the_stream() {
    // The playlist says landscape, the first frames are portrait
    let plugin = FakePlugin::new("alice", &[], Public);
    let script = [Take::Resolution { after: 1, width: 720, height: 1280 }];
    let r = rig_with("orient4", plugin, &script, |_| {});
    r.bot.start();
    until(r.epoch, 60).await;
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1))]);
    assert!(r.bot.is_mobile());
    r.bot.stop().await;
    let folder = r.file(1).parent().unwrap().to_path_buf();
    assert!(folder.join("Mobile").join("1.mkv").is_file());
    assert!(!r.file(1).exists());
    r.finish().await;
}

// ── One show, one file ────────────────────────────────────────────

/// Public, then 30 s of errors, public again, offline from 300 s for
/// longer than the grace time, back at 600 s.
fn interrupted_show(t: u64) -> Status {
    match t {
        0..=19 => Public,
        20..=49 => Error,
        50..=299 => Public,
        300..=599 => Offline,
        _ => Public,
    }
}

#[tokio::test(start_paused = true)]
async fn a_short_interruption_stays_in_one_file() {
    let plugin = FakePlugin::timed("alice", interrupted_show);
    let r = rig_with("grace", plugin, &[Take::Resilient, Take::Resilient], |_| {});
    assert_eq!(r.config.read().resume_grace_sec, 120);
    r.bot.start();

    // In the middle of the errors: still the same recording
    until(r.epoch, 36).await;
    let st = r.bot.get_state();
    assert_eq!((st.status, st.recording), (Public, true));
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1))]);

    // Back online: one record() call, one file
    until(r.epoch, 290).await;
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1))]);
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 0, "the bot must not cancel the recorder");
    assert_eq!(r.statuses(), vec![Public]);
    assert_eq!(r.recordings().len(), 1);

    // Offline, but for less than the grace time so far: unchanged
    until(r.epoch, 400).await;
    assert_eq!(r.recorder.calls().len(), 1);
    assert!(r.bot.get_state().recording);

    // Gone for more than 120 s: the recorder closes the file ...
    until(r.epoch, 430).await;
    let st = r.bot.get_state();
    assert_eq!((st.status, st.recording), (Offline, false));
    let file = r.file(1).to_string_lossy().into_owned();
    assert_eq!(r.recordings(), vec![(0, true, file.clone()), (425, false, file)]);

    // ... and the next show is a new session in the next file
    until(r.epoch, 640).await;
    let calls = r.recorder.calls();
    assert_eq!(calls.len(), 2);
    assert!((600..620).contains(&calls[0 + 1].0), "second recording started at {}", calls[1].0);
    assert_eq!(calls[1].1, r.file(2));
    assert_eq!(r.statuses(), vec![Public, Offline, Public]);
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 0);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn the_bot_does_not_poll_while_the_recorder_runs() {
    // Every answer after the first two would end a session if it were asked for
    let plugin = FakePlugin::new("alice", &[Public, Public], Error);
    let r = rig_with("nopoll", plugin, &[], |_| {});
    r.bot.start();
    until(r.epoch, 3600).await;
    assert_eq!(r.plugin.call_times(), vec![0, 0]);
    assert_eq!(r.recorder.calls(), vec![(0, r.file(1))]);
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 0);
    let st = r.bot.get_state();
    assert_eq!((st.status, st.recording), (Public, true));
    r.finish().await;
}

// ── Manager ───────────────────────────────────────────────────────

static PLUGINS: LazyLock<Mutex<HashMap<String, Arc<FakePlugin>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

/// The site registry builds plugins through a plain function, so the
/// scripted plugin of a test is looked up by its (unique) username.
struct Registered(Arc<FakePlugin>);

#[async_trait]
impl SitePlugin for Registered {
    fn info(&self) -> SiteInfo {
        self.0.info
    }
    fn api_mobile_hint(&self) -> bool {
        self.0.api_mobile_hint()
    }
    fn retry_after(&self) -> Option<Duration> {
        self.0.retry_after()
    }
    fn username(&self) -> String {
        self.0.username()
    }
    fn set_username(&self, name: &str) {
        self.0.set_username(name)
    }
    async fn check_status(&self) -> Status {
        self.0.check_status().await
    }
    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        self.0.get_stream(sel).await
    }
    fn website_url(&self) -> String {
        self.0.website_url()
    }
}

fn registered(info: SiteInfo, username: &str) -> Box<dyn SitePlugin> {
    let plugin = PLUGINS
        .lock()
        .entry(format!("{}:{username}", info.slug))
        .or_insert_with(|| FakePlugin::on(info, username, &[], Offline))
        .clone();
    Box::new(Registered(plugin))
}
fn fake_factory(username: &str, _ctx: &SiteContext) -> Box<dyn SitePlugin> {
    registered(FAKE, username)
}
fn other_factory(username: &str, _ctx: &SiteContext) -> Box<dyn SitePlugin> {
    registered(OTHER, username)
}
fn vr_factory(username: &str, _ctx: &SiteContext) -> Box<dyn SitePlugin> {
    registered(FAKE_VR, username)
}

/// Make a scripted plugin the one the factories hand out for its site and
/// username. Usernames are unique per test.
fn register(plugin: &Arc<FakePlugin>) {
    PLUGINS.lock().insert(format!("{}:{}", plugin.info.slug, plugin.username()), plugin.clone());
}

fn fake_sites() -> Sites {
    Sites::new(vec![
        SiteDef { info: FAKE, factory: fake_factory },
        SiteDef { info: OTHER, factory: other_factory },
        SiteDef { info: FAKE_VR, factory: vr_factory },
    ])
}

struct ManagerRig {
    outside: Arc<FakeOutside>,
    epoch: Instant,
    dir: PathBuf,
    manager: BotManager,
    recorder: Arc<FakeRecorder>,
    events: tokio::sync::broadcast::Receiver<ManagerEvent>,
}

fn manager_rig(tag: &str, plugin: Arc<FakePlugin>, tweak: impl FnOnce(&mut AppConfig)) -> ManagerRig {
    register(&plugin);
    let (dir, mut cfg) = test_config(tag);
    tweak(&mut cfg);
    let recorder = FakeRecorder::new(&[]);
    let outside = FakeOutside::new();
    let manager = manager_with(cfg, recorder.clone(), outside.clone());
    let events = manager.subscribe();
    ManagerRig { epoch: Instant::now(), dir, manager, recorder, outside, events }
}

/// A manager over the config folder in `cfg`, loading what is saved there.
fn manager_over(cfg: AppConfig, recorder: Arc<FakeRecorder>) -> BotManager {
    manager_with(cfg, recorder, FakeOutside::new())
}

/// Stands in for the network and for child processes.
struct FakeOutside {
    epoch: Instant,
    /// (time, URL, body) of every webhook request.
    posts: Mutex<Vec<(u64, String, serde_json::Value)>>,
    /// (start time, arguments) of every command.
    runs: Mutex<Vec<(u64, Vec<String>)>>,
    /// How long a command takes.
    run_secs: Mutex<u64>,
}

impl FakeOutside {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            epoch: Instant::now(),
            posts: Mutex::new(Vec::new()),
            runs: Mutex::new(Vec::new()),
            run_secs: Mutex::new(0),
        })
    }
    /// (event, URL) of every webhook request, in order.
    fn posted(&self) -> Vec<(String, String)> {
        self.posts.lock().iter().map(|(_, url, body)| (body["event"].as_str().unwrap().to_owned(), url.clone())).collect()
    }
}

#[async_trait]
impl Outside for FakeOutside {
    async fn post_json(&self, url: &str, body: &serde_json::Value) -> Result<(), String> {
        self.posts.lock().push((self.epoch.elapsed().as_secs(), url.to_owned(), body.clone()));
        if url.contains("broken") {
            Err("HTTP 500".into())
        } else {
            Ok(())
        }
    }
    async fn run(&self, argv: &[String]) -> Result<(), String> {
        self.runs.lock().push((self.epoch.elapsed().as_secs(), argv.to_vec()));
        let secs = *self.run_secs.lock();
        tokio::time::sleep(Duration::from_secs(secs)).await;
        Ok(())
    }
}

fn manager_with(cfg: AppConfig, recorder: Arc<FakeRecorder>, outside: Arc<FakeOutside>) -> BotManager {
    let models_path = cfg.models_path();
    let store = Arc::new(ModelConfigStore::new());
    let opts = ManagerOptions {
        sites: fake_sites(),
        recorder,
        timings: Some(Timings::default()),
        disk_probe: Arc::new(|_| Some(50.0)),
        logs: LogHub::new(),
        outside,
    };
    let manager = BotManager::with_options(Arc::new(SharedConfig::new(cfg)), store.clone(), opts);
    store.load(&models_path);
    manager.load_from_config();
    manager
}

fn saved_models(dir: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).unwrap()).unwrap()
}

/// `crossRegisterGroup` of a saved model ("" when it has none).
fn saved_group(dir: &Path, username: &str) -> String {
    let models = saved_models(dir);
    let model = models.as_array().unwrap().iter().find(|m| m["username"] == username).expect("model is saved");
    model.get("crossRegisterGroup").and_then(|v| v.as_str()).unwrap_or_default().to_owned()
}

impl ManagerRig {
    fn drain(&mut self) -> Vec<ManagerEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.events.try_recv() {
            if !matches!(ev, ManagerEvent::Log { .. }) {
                out.push(ev);
            }
        }
        out
    }
    async fn finish(self) {
        self.manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test(start_paused = true)]
async fn manager_removes_a_nonexistent_model_when_enabled() {
    let plugin = FakePlugin::new("mgr_gone_on", &[NotExist], Offline);
    let mut r = manager_rig("mgr_on", plugin, |c| c.auto_remove_non_existent = true);
    r.manager.add_bot("mgr_gone_on", "FK", true).unwrap();
    assert_eq!(r.manager.bot_count(), 1);
    assert_eq!(r.manager.store().count(), 1);

    until(r.epoch, 1).await;
    assert_eq!(r.manager.bot_count(), 1, "removal is deferred by 2 s");
    until(r.epoch, 3).await;
    assert_eq!(r.manager.bot_count(), 0);
    assert_eq!(r.manager.store().count(), 0);
    assert!(r.manager.control().snapshot().bots.is_empty());
    let events = r.drain();
    let id = "mgr_gone_on_FK".to_owned();
    assert!(matches!(events.first(), Some(ManagerEvent::BotAdded { id: i }) if *i == id));
    assert!(events.iter().any(|e| matches!(e, ManagerEvent::BotRemoved { id: i } if *i == id)));
    // The saved model list no longer has it
    let saved = std::fs::read_to_string(r.dir.join("config.json")).unwrap();
    assert!(!saved.contains("mgr_gone_on"));
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn manager_keeps_a_nonexistent_model_when_disabled() {
    let plugin = FakePlugin::new("mgr_gone_off", &[NotExist], Offline);
    let mut r = manager_rig("mgr_off", plugin.clone(), |_| {});
    r.manager.add_bot("mgr_gone_off", "FK", true).unwrap();
    until(r.epoch, 60).await;
    assert_eq!(r.manager.bot_count(), 1);
    let st = r.manager.get_bot_state("mgr_gone_off", "FK").unwrap();
    assert_eq!((st.status, st.running), (Status::NotRunning, false));
    assert_eq!(plugin.call_times(), vec![0]);
    assert!(!r.drain().iter().any(|e| matches!(e, ManagerEvent::BotRemoved { .. })));
    let snap = r.manager.control().snapshot();
    assert_eq!(snap.bots.len(), 1);
    assert_eq!((snap.bots[0].status, snap.bots[0].running), (Status::NotRunning, false));
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn control_drives_a_recording_end_to_end() {
    let plugin = FakePlugin::new("mgr_live", &[Offline], Public);
    let mut r = manager_rig("mgr_live", plugin, |_| {});
    let ctl = r.manager.control();
    assert_eq!(ctl.sites().len(), 3);

    ctl.add_bot("mgr_live", "fk", true).await.unwrap();
    assert!(ctl.add_bot("mgr_live", "FK", true).await.is_err(), "duplicate");
    assert!(ctl.add_bot("someone", "nosuchsite", true).await.is_err());

    until(r.epoch, 1).await;
    assert_eq!(ctl.snapshot().bots[0].status, Offline);

    until(r.epoch, 6).await;
    let snap = ctl.snapshot();
    assert_eq!(snap.bots.len(), 1);
    let bot = &snap.bots[0];
    let cfg = ctl.config();
    let file = paths::output_folder(&cfg, "mgr_live", "FK").join("1.mkv");
    assert_eq!((bot.status, bot.running, bot.recording), (Public, true, true));
    assert_eq!(bot.current_file, file.to_string_lossy());
    assert_eq!(bot.id, "mgr_live_FK");
    assert_eq!(r.recorder.calls(), vec![(5, file.clone())]);
    assert_eq!(r.manager.recording_count(), 1);

    let events = r.drain();
    assert!(events.iter().any(|e| matches!(e, ManagerEvent::RecordingStarted { id, file: f }
        if id == "mgr_live_FK" && *f == file.to_string_lossy())));

    // The model list on disk has the canonical site name and running flag
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(r.dir.join("config.json")).unwrap()).unwrap();
    assert_eq!(saved[0]["username"], "mgr_live");
    assert_eq!(saved[0]["site"], "Fake");
    assert_eq!(saved[0]["running"], true);

    ctl.stop_bot("mgr_live", "FK").await.unwrap();
    let snap = ctl.snapshot();
    assert_eq!((snap.bots[0].status, snap.bots[0].running, snap.bots[0].recording), (Status::NotRunning, false, false));
    assert!(r.drain().iter().any(|e| matches!(e, ManagerEvent::RecordingStopped { id, .. } if id == "mgr_live_FK")));
    assert!(file.exists());

    ctl.start_bot("mgr_live", "FK").await.unwrap();
    until(r.epoch, 7).await;
    assert_eq!(r.recorder.calls().len(), 2);
    assert!(r.recorder.calls()[1].1.ends_with("2.mkv"));

    ctl.remove_bot("mgr_live", "FK").await.unwrap();
    assert!(ctl.snapshot().bots.is_empty());
    assert!(ctl.remove_bot("mgr_live", "FK").await.is_err());
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 2);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn manager_reloads_saved_models_and_shuts_down_cleanly() {
    let plugin = FakePlugin::new("mgr_saved", &[], Public);
    let r = manager_rig("mgr_saved", plugin, |_| {});
    r.manager.add_bot("mgr_saved", "FK", true).unwrap();
    r.manager.add_bot("mgr_idle", "FK", false).unwrap();
    until(r.epoch, 1).await;
    assert_eq!(r.manager.recording_count(), 1);
    r.manager.save_config();
    r.manager.shutdown().await;
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 1);

    // A second manager over the same folder finds both models
    let second = manager_over(r.manager.shared_config().get(), FakeRecorder::new(&[]));
    let mut names: Vec<(String, bool)> = second.get_all_states().into_iter().map(|s| (s.username, s.running)).collect();
    names.sort();
    assert_eq!(names, vec![("mgr_idle".to_owned(), false), ("mgr_saved".to_owned(), false)]);
    second.start_all();
    let mut running: Vec<(String, bool)> =
        second.get_all_states().into_iter().map(|s| (s.username, s.running)).collect();
    running.sort();
    assert_eq!(running, vec![("mgr_idle".to_owned(), false), ("mgr_saved".to_owned(), true)]);
    second.shutdown().await;
    let _ = std::fs::remove_dir_all(&r.dir);
}

// ── Model groups ──────────────────────────────────────────────────

struct GroupRig {
    epoch: Instant,
    dir: PathBuf,
    config: Arc<SharedConfig>,
    recorder: Arc<FakeRecorder>,
    group: Arc<ModelGroup>,
}

/// A group with one pairing per plugin, in order. Usernames are unique
/// per test.
fn group_rig(tag: &str, plugins: &[&Arc<FakePlugin>], tweak: impl FnOnce(&mut AppConfig)) -> GroupRig {
    let (dir, mut cfg) = test_config(tag);
    tweak(&mut cfg);
    let config = Arc::new(SharedConfig::new(cfg));
    let recorder = FakeRecorder::new(&[]);
    let deps = GroupDeps {
        config: config.clone(),
        recorder: recorder.clone(),
        sites: fake_sites(),
        ctx: SiteContext { config: config.clone() },
        pacer: None,
        slots: None,
        on_file: None,
    };
    let group = ModelGroup::new(tag, deps);
    for p in plugins {
        register(p);
        assert!(group.add_pairing_stopped(p.info.name, &p.username()));
    }
    GroupRig { epoch: Instant::now(), dir, config, recorder, group }
}

impl GroupRig {
    fn folder(&self, p: &FakePlugin) -> PathBuf {
        paths::output_folder(&self.config.get(), &p.username(), p.info.slug)
    }
    async fn finish(self) {
        self.group.stop().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test(start_paused = true)]
async fn group_cycles_through_its_pairings() {
    let a = FakePlugin::on(FAKE, "gc_a", &[], Offline);
    let b = FakePlugin::on(OTHER, "gc_b", &[Offline, Public], Offline);
    let r = group_rig("gcycle", &[&a, &b], |_| {});
    r.recorder.script_for("gc_b", &[Take::Hold(35, RecordOutcome::Ended)]);
    assert_eq!(r.group.pairings(), vec![("Fake".to_owned(), "gc_a".to_owned()), ("Other".to_owned(), "gc_b".to_owned())]);
    assert!(!r.group.is_running());

    r.group.start();
    assert!(r.group.is_running());
    until(r.epoch, 5).await;
    let st = r.group.get_state();
    assert_eq!((st.running, st.recording, st.active_pairing_idx), (true, false, -1));
    assert_eq!(st.active_status, Some(Offline));

    until(r.epoch, 20).await;
    let st = r.group.get_state();
    assert_eq!((st.recording, st.active_pairing_idx), (true, 1));
    assert_eq!((st.active_site.as_str(), st.active_username.as_str()), ("Other", "gc_b"));
    assert_eq!(st.pairings[1].last_status, Some(Public));
    assert_eq!(r.group.active_files(), vec![r.folder(&b).join("1.mkv")]);

    until(r.epoch, 60).await;
    // Both pairings in every cycle, 10 s apart while all are offline. While
    // the second one records, the first is looked at every 10 s. 2 s after
    // the recording the cycle starts over.
    assert_eq!(a.call_times(), vec![0, 10, 20, 30, 40, 47, 57]);
    assert_eq!(b.call_times(), vec![0, 10, 47, 57]);
    assert_eq!(r.recorder.calls(), vec![(10, r.folder(&b).join("1.mkv"))]);
    let st = r.group.get_state();
    assert_eq!((st.recording, st.active_pairing_idx), (false, -1));
    assert!(r.group.active_files().is_empty());
    assert!(r.folder(&b).join("1.mkv").is_file());

    r.group.stop().await;
    let st = r.group.get_state();
    assert_eq!((st.running, st.recording, st.active_status), (false, false, Some(Status::NotRunning)));
    assert!(!r.group.is_running());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn group_skips_missing_and_rate_limited_pairings() {
    let a = FakePlugin::on(FAKE, "gs_a", &[], NotExist);
    let b = FakePlugin::on(OTHER, "gs_b", &[], RateLimit);
    let c = FakePlugin::on(FAKE_VR, "gs_c", &[], Private);
    let r = group_rig("gskip", &[&a, &b, &c], |_| {});
    r.group.start();
    until(r.epoch, 15).await;
    // A rate limit costs 2 s before the next pairing; all "offline": 10 s
    assert_eq!(a.call_times(), vec![0, 12]);
    assert_eq!(b.call_times(), vec![0, 12]);
    assert_eq!(c.call_times(), vec![2, 14]);
    assert!(r.recorder.calls().is_empty());
    assert!(r.group.is_running(), "a missing pairing does not stop the group");
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn group_switches_back_when_the_primary_returns() {
    let a = FakePlugin::timed("gp_a", |t| if t < 30 { Offline } else { Public });
    let b = FakePlugin::on(OTHER, "gp_b", &[], Public);
    let r = group_rig("gprimary", &[&a, &b], |_| {});
    r.group.start();
    until(r.epoch, 25).await;
    assert_eq!(r.group.get_state().active_pairing_idx, 1);
    until(r.epoch, 35).await;
    assert_eq!(a.call_times(), vec![0, 10, 20, 30, 32]);
    assert_eq!(r.recorder.calls(), vec![(0, r.folder(&b).join("1.mkv")), (32, r.folder(&a).join("1.mkv"))]);
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 1);
    let st = r.group.get_state();
    assert_eq!((st.recording, st.active_pairing_idx, st.active_username.as_str()), (true, 0, "gp_a"));
    // The primary itself is not watched: no more checks while it records
    until(r.epoch, 200).await;
    assert_eq!(a.call_times().len(), 5);
    assert_eq!(b.call_times(), vec![0]);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn group_primary_pairing_can_be_changed() {
    let a = FakePlugin::on(FAKE, "gm_a", &[], Public);
    let b = FakePlugin::on(OTHER, "gm_b", &[], Public);
    let r = group_rig("gmove", &[&a, &b], |_| {});
    assert!(!r.group.set_primary_pairing(0).await);
    assert!(!r.group.set_primary_pairing(2).await);

    r.group.start();
    until(r.epoch, 1).await;
    assert_eq!(r.recorder.calls(), vec![(0, r.folder(&a).join("1.mkv"))]);

    assert!(r.group.set_primary_pairing(1).await);
    assert_eq!(r.group.pairings()[0], ("Other".to_owned(), "gm_b".to_owned()));
    assert_eq!(r.group.get_state().pairings[0].username, "gm_b");
    assert!(r.group.is_running(), "a running group keeps running");
    until(r.epoch, 2).await;
    assert_eq!(r.recorder.calls()[1], (1, r.folder(&b).join("1.mkv")));
    assert_eq!(r.group.get_state().active_username, "gm_b");
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn group_membership_changes_keep_the_running_state() {
    let a = FakePlugin::on(FAKE, "ga_a", &[], Offline);
    let b = FakePlugin::on(OTHER, "ga_b", &[], Offline);
    let r = group_rig("gmembers", &[&a], |_| {});
    register(&b);

    // Stopped group: stays stopped
    assert!(r.group.add_pairing("Other", "ga_b").await);
    assert!(!r.group.add_pairing("Other", "ga_b").await, "no duplicates");
    assert!(!r.group.add_pairing("NoSuchSite", "x").await);
    assert!(!r.group.is_running());
    assert_eq!(r.group.pairing_count(), 2);

    r.group.start();
    until(r.epoch, 1).await;
    assert!(r.group.remove_pairing("Other", "ga_b").await);
    assert!(!r.group.remove_pairing("Other", "ga_b").await);
    assert!(r.group.is_running());
    assert_eq!(r.group.get_state().pairings.len(), 1);
    until(r.epoch, 30).await;
    assert_eq!(b.call_times(), vec![0], "a removed pairing is not checked again");
    assert!(a.call_times().len() >= 3);

    // Removing the last pairing leaves nothing to run
    assert!(r.group.remove_pairing("Fake", "ga_a").await);
    assert!(!r.group.is_running());
    r.group.start();
    assert!(!r.group.is_running(), "an empty group does not start");
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn portrait_stream_starts_dual_recording() {
    let a = FakePlugin::on(FAKE, "gd_a", &[], Public);
    a.portrait.store(true, Ordering::SeqCst);
    let b = FakePlugin::on(OTHER, "gd_b", &[], Public);
    let v = FakePlugin::on(FAKE_VR, "gd_v", &[], Public);
    let r = group_rig("gdual", &[&a, &b, &v], |_| {});
    // The phone stream turns to landscape after 20 s
    r.recorder.script_for("gd_a", &[Take::Resolution { after: 20, width: 1920, height: 1080 }]);
    r.group.start();

    until(r.epoch, 1).await;
    let mut expected = vec![(0, r.folder(&a).join("Mobile").join("1.mkv")), (0, r.folder(&b).join("1.mkv"))];
    expected.sort();
    assert_eq!(r.recorder.calls_sorted(), expected);
    assert!(v.call_times().is_empty(), "VR pairings take no part in dual recording");
    let st = r.group.get_state();
    assert_eq!((st.recording, st.active_mobile, st.pairings[0].mobile), (true, true, true));
    assert_eq!(r.group.active_files().len(), 2);

    // Back on the PC camera: the second recording ends, the first goes on
    // in the same file
    until(r.epoch, 25).await;
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 1);
    assert_eq!(r.recorder.calls().len(), 2);
    assert!(r.group.get_state().recording);
    assert_eq!(r.group.active_files(), vec![r.folder(&a).join("Mobile").join("1.mkv")]);

    until(r.epoch, 100).await;
    r.group.stop().await;
    assert_eq!(r.recorder.calls().len(), 2);
    // 20 s portrait, 80 s landscape: filed in the main folder
    assert!(r.folder(&a).join("1.mkv").is_file());
    assert!(!r.folder(&a).join("Mobile").exists());
    assert!(r.folder(&b).join("1.mkv").is_file());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn stopping_a_group_ends_every_parallel_recording() {
    let a = FakePlugin::on(FAKE, "gx_a", &[], Public);
    a.portrait.store(true, Ordering::SeqCst);
    let b = FakePlugin::on(OTHER, "gx_b", &[], Public);
    let r = group_rig("gstop", &[&a, &b], |_| {});
    r.group.start();
    until(r.epoch, 30).await;
    assert_eq!(r.recorder.calls().len(), 2);
    r.group.stop().await;
    assert_eq!(r.epoch.elapsed().as_secs(), 30);
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 2);
    assert!(r.group.active_files().is_empty());
    assert!(r.folder(&a).join("Mobile").join("1.mkv").is_file());
    assert!(r.folder(&b).join("1.mkv").is_file());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn the_api_phone_flag_alone_starts_no_dual_recording() {
    let a = FakePlugin::on(FAKE, "gh_a", &[], Public);
    a.api_mobile.store(true, Ordering::SeqCst);
    let b = FakePlugin::on(OTHER, "gh_b", &[], Public);
    let r = group_rig("ghint", &[&a, &b], |_| {});
    r.group.start();
    until(r.epoch, 30).await;
    // Landscape stream: one recording, in the main folder
    assert_eq!(r.recorder.calls(), vec![(0, r.folder(&a).join("1.mkv"))]);
    assert!(b.call_times().is_empty());
    assert!(!r.group.get_state().active_mobile);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn a_vr_pairing_never_counts_as_mobile() {
    let a = FakePlugin::on(FAKE_VR, "gv_a", &[], Public);
    a.portrait.store(true, Ordering::SeqCst);
    let b = FakePlugin::on(OTHER, "gv_b", &[], Public);
    let r = group_rig("gvr", &[&a, &b], |_| {});
    r.group.start();
    until(r.epoch, 30).await;
    assert_eq!(r.recorder.calls(), vec![(0, r.folder(&a).join("1.mkv"))]);
    assert!(b.call_times().is_empty());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn manager_groups_are_saved_and_restored() {
    let a = FakePlugin::on(FAKE, "mg_a", &[], Public);
    let b = FakePlugin::on(OTHER, "mg_b", &[], Offline);
    register(&b);
    let mut r = manager_rig("mgroups", a.clone(), |_| {});
    let ctl = r.manager.control();
    ctl.add_bot("mg_a", "Fake", true).await.unwrap();
    ctl.add_bot("mg_b", "Other", false).await.unwrap();
    until(r.epoch, 1).await;
    let folder_a = paths::output_folder(&ctl.config(), "mg_a", "FK");
    assert_eq!(r.recorder.calls(), vec![(0, folder_a.join("1.mkv"))]);

    let pair = |site: &str, user: &str| (site.to_owned(), user.to_owned());
    assert!(ctl.create_group("duo", vec![pair("Fake", "nobody")]).await.is_err(), "unknown member");
    assert!(ctl.create_group("", vec![pair("Fake", "mg_a")]).await.is_err());
    ctl.create_group("duo", vec![pair("Fake", "mg_a"), pair("Other", "mg_b")]).await.unwrap();
    assert!(ctl.create_group("duo", vec![pair("Fake", "mg_a")]).await.is_err(), "name taken");
    assert!(ctl.create_group("solo", vec![pair("Fake", "mg_a")]).await.is_err(), "already in a group");

    // The members stop monitoring on their own; the group is not started yet
    until(r.epoch, 2).await;
    let snap = ctl.snapshot();
    assert!(snap.bots.iter().all(|b| !b.running && !b.recording));
    assert_eq!(snap.groups.len(), 1);
    assert_eq!(snap.groups[0].members, vec![pair("Fake", "mg_a"), pair("Other", "mg_b")]);
    assert_eq!(snap.group_states.len(), 1);
    assert!(!snap.group_states[0].running);
    assert_eq!(saved_group(&r.dir, "mg_a"), "duo");
    assert_eq!(saved_group(&r.dir, "mg_b"), "duo");
    assert!(saved_models(&r.dir).as_array().unwrap().iter().all(|m| m["running"] == false));
    assert_eq!(r.manager.get_group_for_bot("mg_b", "OT").map(|g| g.group_name), Some("duo".to_owned()));
    assert!(r.drain().iter().any(|e| matches!(e, ManagerEvent::GroupsChanged)));

    ctl.start_group("duo").await.unwrap();
    until(r.epoch, 3).await;
    let gs = &ctl.snapshot().group_states[0];
    assert_eq!((gs.running, gs.recording, gs.active_username.as_str()), (true, true, "mg_a"));
    assert_eq!(r.recorder.calls()[1], (2, folder_a.join("2.mkv")));

    // A new member gets a bot entry and is saved with the group
    ctl.add_to_group("duo", "Other", "mg_c").await.unwrap();
    assert_eq!(r.manager.bot_count(), 3);
    assert_eq!(saved_group(&r.dir, "mg_c"), "duo");
    assert_eq!(ctl.snapshot().groups[0].members.len(), 3);
    assert!(ctl.add_to_group("duo", "Other", "mg_c").await.is_err());
    assert!(ctl.add_to_group("nogroup", "Other", "mg_c").await.is_err());
    assert!(ctl.snapshot().group_states[0].running);

    ctl.set_primary_pairing("duo", 1).await.unwrap();
    assert_eq!(ctl.snapshot().groups[0].members[0], pair("Other", "mg_b"));
    assert_eq!(ctl.snapshot().group_states[0].pairings[0].username, "mg_b");
    assert!(ctl.set_primary_pairing("duo", 9).await.is_err());

    ctl.remove_from_group("duo", "Other", "mg_c").await.unwrap();
    assert_eq!(saved_group(&r.dir, "mg_c"), "");
    assert_eq!(ctl.snapshot().groups[0].members.len(), 2);
    assert!(ctl.remove_from_group("duo", "Other", "mg_c").await.is_err());

    // A second manager over the same folder finds the group again
    let second = manager_over(ctl.config(), FakeRecorder::new(&[]));
    let groups = second.get_cross_register_groups();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].group_name, "duo");
    let mut members = groups[0].members.clone();
    members.sort();
    assert_eq!(members, vec![pair("Fake", "mg_a"), pair("Other", "mg_b")]);
    assert_eq!(second.get_all_group_states()[0].pairings.len(), 2);
    second.shutdown().await;

    ctl.stop_group("duo").await.unwrap();
    let gs = &ctl.snapshot().group_states[0];
    assert_eq!((gs.running, gs.recording), (false, false));
    assert!(ctl.stop_group("duo").await.is_err(), "not running");

    ctl.remove_group("duo").await.unwrap();
    assert!(ctl.snapshot().groups.is_empty() && ctl.snapshot().group_states.is_empty());
    assert_eq!(saved_group(&r.dir, "mg_a"), "");
    assert_eq!(saved_group(&r.dir, "mg_b"), "");
    assert!(ctl.remove_group("duo").await.is_err());
    r.finish().await;
}

// ── Move to "unprocessed" ─────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn move_to_unprocessed_leaves_the_running_recording() {
    let a = FakePlugin::on(FAKE, "mv_a", &[], Public);
    let r = manager_rig("mvfiles", a, |_| {});
    let cfg = r.manager.shared_config().get();
    let downloads = cfg.downloads_dir.clone();
    let folder_a = paths::output_folder(&cfg, "mv_a", "FK");
    let folder_b = paths::output_folder(&cfg, "mv_b", "OT");
    let unprocessed = r.dir.join("unprocessed");
    let name_of = |p: &Path| p.file_name().unwrap().to_owned();

    std::fs::create_dir_all(folder_a.join("Mobile")).unwrap();
    std::fs::create_dir_all(&folder_b).unwrap();
    std::fs::create_dir_all(downloads.join("ghost [XX]").join("Mobile")).unwrap();
    std::fs::create_dir_all(downloads.join("empty")).unwrap();
    std::fs::write(folder_a.join("old.mkv"), b"old").unwrap();
    std::fs::write(folder_a.join("Mobile").join("old.mkv"), b"old mobile").unwrap();
    std::fs::write(folder_b.join("a.mkv"), b"b").unwrap();
    std::fs::write(downloads.join("ghost [XX]").join("Mobile").join("x.mkv"), b"ghost").unwrap();

    r.manager.add_bot("mv_a", "Fake", true).unwrap();
    r.manager.add_bot("mv_b", "Other", false).unwrap();
    r.manager.add_bot("mv_none", "Fake", false).unwrap();
    until(r.epoch, 1).await;
    assert_eq!(r.recorder.calls(), vec![(0, folder_a.join("1.mkv"))]);
    std::fs::write(folder_a.join("1.tmp.ts"), b"segment data").unwrap();

    // One model: everything but the file being recorded and its temp file
    let res = r.manager.move_files_to_unprocessed("mv_a", "FK").await;
    assert!(res.success, "{}", res.message);
    assert_eq!((res.moved_files, res.skipped_files), (2, 2), "{}", res.message);
    let dest_a = unprocessed.join(name_of(&folder_a));
    assert_eq!(std::fs::read(dest_a.join("old.mkv")).unwrap(), b"old");
    assert_eq!(std::fs::read(dest_a.join("Mobile").join("old.mkv")).unwrap(), b"old mobile");
    assert!(folder_a.join("1.mkv").is_file() && folder_a.join("1.tmp.ts").is_file());
    assert!(!folder_a.join("old.mkv").exists() && !folder_a.join("Mobile").exists());
    // The recording was not touched
    let st = r.manager.get_bot_state("mv_a", "FK").unwrap();
    assert_eq!((st.running, st.recording), (true, true));
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 0);
    assert_eq!(r.recorder.calls().len(), 1);

    let again = r.manager.move_files_to_unprocessed("mv_a", "FK").await;
    assert_eq!((again.success, again.moved_files, again.skipped_files), (true, 0, 2));
    assert!(again.message.contains("being recorded"), "{}", again.message);

    let res = r.manager.move_files_to_unprocessed("nobody", "FK").await;
    assert_eq!((res.success, res.message.as_str()), (false, "Bot not found"));
    let res = r.manager.move_files_to_unprocessed("mv_none", "FK").await;
    assert_eq!((res.success, res.message.as_str()), (false, "No download folder found"));

    // Everything: the other model, and folders that belong to no model
    let all = r.manager.move_all_files_to_unprocessed().await;
    assert!(all.success, "{}", all.message);
    assert!(all.message.contains("Moved files for 2 folder(s)"), "{}", all.message);
    assert!(all.message.contains("ghost [XX]: moved (orphan)"), "{}", all.message);
    assert_eq!(std::fs::read(unprocessed.join(name_of(&folder_b)).join("a.mkv")).unwrap(), b"b");
    assert_eq!(std::fs::read(unprocessed.join("ghost [XX]").join("Mobile").join("x.mkv")).unwrap(), b"ghost");
    // "Move all" opened a new batch: the earlier move is now `unprocessed 2`
    let older = r.dir.join("unprocessed 2").join(name_of(&folder_a));
    assert_eq!(std::fs::read(older.join("old.mkv")).unwrap(), b"old");
    assert!(!unprocessed.join(name_of(&folder_a)).exists());
    assert!(!folder_b.exists() && !downloads.join("ghost [XX]").exists() && !downloads.join("empty").exists());
    assert!(folder_a.join("1.mkv").is_file(), "still being recorded");
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 0);

    let ctl = r.manager.control();
    assert_eq!(ctl.move_to_unprocessed(None, None).await.unwrap(), "No files to move");
    assert!(!r.dir.join("unprocessed 3").exists(), "no batch is opened when nothing moves");

    // Once the recording is over its file moves like any other
    ctl.stop_bot("mv_a", "FK").await.unwrap();
    let res = r.manager.move_files_to_unprocessed("mv_a", "FK").await;
    assert!(res.success && res.moved_files >= 1 && res.skipped_files == 0, "{}", res.message);
    assert!(dest_a.join("1.mkv").is_file());
    assert!(!folder_a.exists());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn move_to_unprocessed_leaves_a_group_recording() {
    let a = FakePlugin::on(FAKE, "mvg_a", &[], Public);
    let r = manager_rig("mvgroup", a, |_| {});
    let folder = paths::output_folder(&r.manager.shared_config().get(), "mvg_a", "FK");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("1.mkv"), b"earlier").unwrap();
    r.manager.add_bot("mvg_a", "Fake", false).unwrap();
    assert!(r.manager.create_cross_register_group("solo", &[("Fake".to_owned(), "mvg_a".to_owned())]));
    assert!(r.manager.start_group("solo"));
    until(r.epoch, 1).await;
    assert_eq!(r.recorder.calls(), vec![(0, folder.join("2.mkv"))]);

    let res = r.manager.move_files_to_unprocessed("mvg_a", "FK").await;
    assert_eq!((res.success, res.moved_files, res.skipped_files), (true, 1, 1), "{}", res.message);
    assert!(folder.join("2.mkv").is_file() && !folder.join("1.mkv").exists());
    assert_eq!(r.recorder.cancelled.load(Ordering::SeqCst), 0);
    assert!(r.manager.get_all_group_states()[0].recording);
    r.finish().await;
}

// ── Import from Python StreaMonitor ───────────────────────────────

/// A config.json as the Python StreaMonitor writes it (one object per
/// model: site name, username, running flag; newer versions add gender
/// and country), plus the things that go wrong in practice.
const PYTHON_CONFIG: &str = r#"[
    {
        "site": "Fake",
        "username": "py_one",
        "running": true
    },
    {
        "site": "Other",
        "username": "py_two",
        "running": false,
        "gender": "female",
        "country": "DE"
    },
    {
        "site": "fk",
        "username": "py_three",
        "running": true,
        "gender": 2
    },
    {
        "site": "Fake",
        "username": "py_one",
        "running": false
    },
    {
        "site": "RetiredSite",
        "username": "py_lost",
        "running": true
    },
    {
        "site": "Fake",
        "running": true
    },
    {
        "site": "Fake",
        "username": 12345
    },
    "not a model"
]"#;

#[tokio::test(start_paused = true)]
async fn python_config_import() {
    let plugin = FakePlugin::on(FAKE, "py_one", &[], Offline);
    let mut r = manager_rig("pyimport", plugin, |_| {});

    let res = r.manager.import_from_python_config(PYTHON_CONFIG);
    assert_eq!((res.imported, res.skipped, res.failed), (3, 1, 4), "{:?}", res.errors);
    // Every entry that does not have the shape of a model is named
    assert_eq!(
        res.errors,
        vec![
            "Unknown site: RetiredSite (user: py_lost)".to_owned(),
            "Entry 6: missing site or username".to_owned(),
            "Entry 7: \"username\" must be text".to_owned(),
            "Entry 8 is not a model object".to_owned(),
        ]
    );

    let mut bots: Vec<(String, String, bool)> =
        r.manager.get_all_states().into_iter().map(|s| (s.username, s.site_name, s.running)).collect();
    bots.sort();
    assert_eq!(
        bots,
        vec![
            ("py_one".to_owned(), "Fake".to_owned(), true),
            ("py_three".to_owned(), "Fake".to_owned(), true),
            ("py_two".to_owned(), "Other".to_owned(), false),
        ]
    );
    let two = r.manager.get_bot_state("py_two", "OT").unwrap();
    assert_eq!((two.gender, two.country.as_str()), (sm_core::Gender::Female, "DE"));
    assert_eq!(r.manager.get_bot_state("py_three", "FK").unwrap().gender, sm_core::Gender::Male);

    // Saved in our own format, with the canonical site names
    let saved = saved_models(&r.dir);
    let saved = saved.as_array().unwrap();
    assert_eq!(saved.len(), 3);
    let three = saved.iter().find(|m| m["username"] == "py_three").unwrap();
    assert_eq!((three["site"].as_str(), three["running"].as_bool()), (Some("Fake"), Some(true)));
    let two = saved.iter().find(|m| m["username"] == "py_two").unwrap();
    assert_eq!((two["running"].as_bool(), two["country"].as_str()), (Some(false), Some("DE")));
    let events = r.drain();
    assert_eq!(events.iter().filter(|e| matches!(e, ManagerEvent::BotAdded { .. })).count(), 3);

    // The running ones are monitored
    until(r.epoch, 1).await;
    assert_eq!(r.manager.get_bot_state("py_one", "FK").unwrap().status, Offline);

    // Importing the same file again adds nothing
    let ctl = r.manager.control();
    let res = ctl.import_python_config(PYTHON_CONFIG).await.unwrap();
    assert_eq!((res.imported, res.skipped, res.failed), (0, 4, 4));
    assert_eq!(r.manager.bot_count(), 3);

    // Not a model list
    let res = r.manager.import_from_python_config("{\"site\": \"Fake\"}");
    assert_eq!((res.imported, res.skipped, res.failed), (0, 0, 0));
    assert_eq!(res.errors, vec!["Expected a JSON array of models, as in the Python StreaMonitor config.json".to_owned()]);
    // The settings file is a common mix-up
    let settings = AppConfig::default().to_file_json().to_string();
    let res = r.manager.import_from_python_config(&settings);
    assert_eq!(res.errors, vec!["This is a settings file (app_config.json), not a model list (config.json)".to_owned()]);
    assert_eq!(r.manager.bot_count(), 3);
    let res = r.manager.import_from_python_config("[{\"site\": ");
    assert_eq!(res.imported, 0);
    assert!(res.errors[0].starts_with("JSON parse error"));
    let res = r.manager.import_from_python_config("[]");
    assert_eq!((res.imported, res.skipped, res.failed, res.errors.len()), (0, 0, 0, 0));
    r.finish().await;
}

// ── Request pacing ────────────────────────────────────────────────

/// Bots that share one pacer and one set of recording slots.
struct Shared {
    epoch: Instant,
    dir: PathBuf,
    config: Arc<SharedConfig>,
    recorder: Arc<FakeRecorder>,
    pacer: Arc<SitePacers>,
    slots: Arc<RecordingSlots>,
}

fn shared(tag: &str, tweak: impl FnOnce(&mut AppConfig)) -> Shared {
    let (dir, mut cfg) = test_config(tag);
    cfg.startup_stagger_ms = 0;
    tweak(&mut cfg);
    let config = Arc::new(SharedConfig::new(cfg));
    Shared {
        epoch: Instant::now(),
        dir,
        recorder: FakeRecorder::new(&[]),
        pacer: SitePacers::new(config.clone()),
        slots: RecordingSlots::new(config.clone()),
        config,
    }
}

impl Shared {
    fn bot(&self, plugin: &Arc<FakePlugin>) -> Arc<Bot> {
        let deps = BotDeps {
            config: self.config.clone(),
            recorder: self.recorder.clone(),
            timings: Some(Timings::default()),
            disk_probe: Arc::new(|_| Some(50.0)),
            pacer: Some(self.pacer.clone()),
            slots: Some(self.slots.clone()),
        };
        Bot::new(plugin.info, plugin.clone(), deps)
    }
    fn file(&self, plugin: &FakePlugin, n: u32) -> PathBuf {
        paths::output_folder(&self.config.get(), &plugin.username(), plugin.info.slug).join(format!("{n}.mkv"))
    }
}

#[tokio::test(start_paused = true)]
async fn status_requests_to_one_site_are_paced() {
    let s = shared("pace", |c| {
        c.site_min_request_interval_ms.insert("FK".into(), 1000);
    });
    let plugins: Vec<Arc<FakePlugin>> = (0..3).map(|i| FakePlugin::new(&format!("pc_{i}"), &[], Offline)).collect();
    let other = FakePlugin::on(OTHER, "pc_other", &[], Offline);
    let mut bots: Vec<Arc<Bot>> = plugins.iter().map(|p| s.bot(p)).collect();
    bots.push(s.bot(&other));
    for b in &bots {
        b.start();
    }
    until(s.epoch, 30).await;

    // The three models of the paced site never ask within the same second
    let mut firsts: Vec<u64> = plugins.iter().map(|p| p.call_times()[0]).collect();
    firsts.sort();
    assert_eq!(firsts, vec![0, 1, 2]);
    let mut all: Vec<u64> = plugins.iter().flat_map(|p| p.call_times()).collect();
    all.sort();
    assert!(all.len() >= 15);
    assert!(all.windows(2).all(|w| w[1] - w[0] >= 1), "{all:?}");
    // Each keeps its own 5 s rhythm; the other site is not slowed down
    for p in &plugins {
        let t = p.call_times();
        assert!(t.windows(2).all(|w| w[1] - w[0] == 5), "{t:?}");
    }
    assert_eq!(&other.call_times()[..3], &[0, 5, 10]);
    for b in &bots {
        b.stop().await;
    }
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[tokio::test(start_paused = true)]
async fn retry_after_is_honoured_for_the_whole_site() {
    let s = shared("retry", |_| {});
    let a = FakePlugin::new("ra_a", &[RateLimit], Offline);
    *a.retry_after.lock() = Some(secs(40));
    let b = FakePlugin::new("ra_b", &[], Offline);
    let c = FakePlugin::on(OTHER, "ra_c", &[], Offline);
    let (bot_a, bot_b, bot_c) = (s.bot(&a), s.bot(&b), s.bot(&c));

    bot_a.start();
    until(s.epoch, 1).await;
    assert_eq!(bot_a.get_state().status, RateLimit);
    assert_eq!(s.pacer.blocked_for("FK"), Some(secs(39)));
    // Another model of the same site, and one of another site
    bot_b.start();
    bot_c.start();
    until(s.epoch, 58).await;
    // 40 s as the site asked, not the fixed 180 s
    assert_eq!(a.call_times(), vec![0, 40, 45, 50, 55]);
    assert_eq!(b.call_times(), vec![40, 45, 50, 55]);
    assert_eq!(&c.call_times()[..3], &[1, 6, 11]);
    for bot in [bot_a, bot_b, bot_c] {
        bot.stop().await;
    }
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[tokio::test(start_paused = true)]
async fn manager_staggers_the_first_checks() {
    let first = FakePlugin::new("st_a", &[], Offline);
    let r = manager_rig("stagger", first.clone(), |c| c.startup_stagger_ms = 2000);
    let others: Vec<Arc<FakePlugin>> = ["st_b", "st_c"].iter().map(|u| FakePlugin::new(u, &[], Offline)).collect();
    let elsewhere = FakePlugin::on(OTHER, "st_o", &[], Offline);
    for p in others.iter().chain([&elsewhere]) {
        register(p);
    }
    for (user, site) in [("st_a", "Fake"), ("st_b", "Fake"), ("st_c", "Fake"), ("st_o", "Other")] {
        r.manager.add_bot(user, site, true).unwrap();
    }
    until(r.epoch, 12).await;
    assert_eq!(first.call_times(), vec![0, 5, 10]);
    assert_eq!(others[0].call_times(), vec![2, 7]);
    assert_eq!(others[1].call_times(), vec![4, 9]);
    assert_eq!(elsewhere.call_times(), vec![0, 5, 10], "each site has its own queue");
    r.finish().await;
}

// ── Recording slots ───────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn recordings_wait_for_a_free_slot() {
    let s = shared("slots", |c| c.max_concurrent_recordings = 1);
    let a = FakePlugin::new("sl_a", &[], Public);
    let b = FakePlugin::new("sl_b", &[], Public);
    // This one goes offline again while it waits
    let c = FakePlugin::new("sl_c", &[Public, Public, Public], Offline);
    let (bot_a, bot_b, bot_c) = (s.bot(&a), s.bot(&b), s.bot(&c));
    bot_a.start();
    bot_b.start();
    bot_c.start();

    until(s.epoch, 1).await;
    assert_eq!(s.recorder.calls(), vec![(0, s.file(&a, 1))]);
    assert_eq!(s.slots.active(), 1);
    let (sa, sb) = (bot_a.get_state(), bot_b.get_state());
    assert_eq!((sa.recording, sa.waiting_for_slot), (true, false));
    assert_eq!((sb.status, sb.recording, sb.waiting_for_slot), (Public, false, true));
    assert!(bot_c.get_state().waiting_for_slot);

    until(s.epoch, 12).await;
    // While waiting the model is looked at every 5 s
    assert_eq!(b.call_times(), vec![0, 0, 5, 10]);
    let sc = bot_c.get_state();
    assert_eq!((sc.status, sc.waiting_for_slot), (Offline, false));
    assert_eq!(s.recorder.calls().len(), 1);

    // The slot is taken over the moment it is free
    until(s.epoch, 21).await;
    bot_a.stop().await;
    until(s.epoch, 22).await;
    assert_eq!(s.recorder.calls()[1], (21, s.file(&b, 1)));
    let sb = bot_b.get_state();
    assert_eq!((sb.recording, sb.waiting_for_slot), (true, false));
    assert_eq!(s.slots.active(), 1);

    // Stopping a waiting bot leaves nothing behind
    bot_a.start();
    until(s.epoch, 23).await;
    assert!(bot_a.get_state().waiting_for_slot);
    bot_a.stop().await;
    assert!(!bot_a.get_state().waiting_for_slot);
    bot_b.stop().await;
    bot_c.stop().await;
    assert_eq!(s.slots.active(), 0);
    assert_eq!(s.recorder.calls().len(), 2);
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[tokio::test(start_paused = true)]
async fn a_slot_is_kept_across_chunk_restarts() {
    let s = shared("slotchunk", |c| c.max_concurrent_recordings = 1);
    let a = FakePlugin::new("sk_a", &[], Public);
    let b = FakePlugin::new("sk_b", &[], Public);
    s.recorder.script_for("sk_a", &[Take::Hold(10, RecordOutcome::Chunk), Take::Hold(10, RecordOutcome::Chunk)]);
    let (bot_a, bot_b) = (s.bot(&a), s.bot(&b));
    bot_a.start();
    bot_b.start();
    until(s.epoch, 35).await;
    // The waiting model does not slip in between two files of one show
    assert_eq!(s.recorder.calls(), vec![(0, s.file(&a, 1)), (10, s.file(&a, 2)), (20, s.file(&a, 3))]);
    assert!(bot_b.get_state().waiting_for_slot);
    bot_a.stop().await;
    bot_b.stop().await;
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[tokio::test(start_paused = true)]
async fn no_limit_means_no_waiting() {
    let s = shared("noslots", |_| {});
    let plugins: Vec<Arc<FakePlugin>> = (0..5).map(|i| FakePlugin::new(&format!("nl_{i}"), &[], Public)).collect();
    let bots: Vec<Arc<Bot>> = plugins.iter().map(|p| s.bot(p)).collect();
    for b in &bots {
        b.start();
    }
    until(s.epoch, 1).await;
    assert_eq!(s.recorder.calls().len(), 5);
    assert_eq!(s.slots.active(), 5);
    assert!(bots.iter().all(|b| !b.get_state().waiting_for_slot));
    for b in &bots {
        b.stop().await;
    }
    let _ = std::fs::remove_dir_all(&s.dir);
}

#[tokio::test(start_paused = true)]
async fn group_recordings_use_the_slots_too() {
    let a = FakePlugin::on(FAKE, "gsl_a", &[], Public);
    let r = manager_rig("groupslot", a.clone(), |c| c.max_concurrent_recordings = 1);
    let lone = FakePlugin::on(OTHER, "gsl_b", &[], Public);
    register(&lone);
    r.manager.add_bot("gsl_b", "Other", true).unwrap();
    r.manager.add_bot("gsl_a", "Fake", false).unwrap();
    until(r.epoch, 1).await;
    assert!(r.manager.create_cross_register_group("g", &[("Fake".to_owned(), "gsl_a".to_owned())]));
    assert!(r.manager.start_group("g"));
    until(r.epoch, 10).await;
    // The single slot is with the bot; the group waits
    assert_eq!(r.recorder.calls().len(), 1);
    assert_eq!(r.manager.recording_slots().active(), 1);
    r.manager.stop_bot("gsl_b", "OT").await;
    until(r.epoch, 11).await;
    assert_eq!(r.recorder.calls().len(), 2);
    assert!(r.recorder.calls()[1].1.starts_with(paths::output_folder(&r.manager.shared_config().get(), "gsl_a", "FK")));
    r.finish().await;
}

// ── Notifications ─────────────────────────────────────────────────

fn hook(url: &str, command: &str, events: &[&str]) -> NotifyHook {
    NotifyHook {
        url: url.to_owned(),
        command: command.to_owned(),
        events: events.iter().map(|e| e.to_string()).collect(),
        ..NotifyHook::default()
    }
}

#[tokio::test(start_paused = true)]
async fn notifications_for_a_show() {
    let plugin = FakePlugin::new("nt_a", &[Private, Public, Public], Offline);
    let r = manager_rig("notify", plugin, |c| {
        c.notifications = vec![
            hook("http://hook.test/all?u={username}&e={event}&f={file}", "", &[]),
            hook("", "notify-tool {event} \"{username} on {site}\" {file}", &["record_start", "record_end"]),
            hook("http://hook.test/private", "", &["private"]),
            NotifyHook { enabled: false, ..hook("http://hook.test/off", "", &[]) },
            hook("http://broken.test/x", "", &["online"]),
        ];
    });
    r.recorder.script_for("nt_a", &[Take::Hold(30, RecordOutcome::Ended)]);
    r.manager.add_bot("nt_a", "Fake", true).unwrap();
    until(r.epoch, 60).await;

    let file = paths::output_folder(&r.manager.shared_config().get(), "nt_a", "FK").join("1.mkv");
    let file = file.to_string_lossy().into_owned();
    let all = |event: &str, f: &str| (event.to_owned(), format!("http://hook.test/all?u=nt_a&e={event}&f={f}"));
    let encoded = crate::hooks::url_encode(&file);
    assert_eq!(
        r.outside.posted(),
        vec![
            all("private", ""),
            ("private".to_owned(), "http://hook.test/private".to_owned()),
            all("online", ""),
            // This one answers with an error; the others still get theirs
            ("online".to_owned(), "http://broken.test/x".to_owned()),
            all("record_start", &encoded),
            all("record_end", &encoded),
        ]
    );
    let times: Vec<u64> = r.outside.posts.lock().iter().map(|p| p.0).collect();
    assert_eq!(times, vec![0, 0, 5, 5, 5, 35]);

    // The body of a webhook request
    let body = r.outside.posts.lock()[4].2.clone();
    let ts = body["ts"].as_i64().expect("ts is a number");
    assert!(ts > 1_600_000_000);
    assert_eq!(
        body,
        serde_json::json!({
            "event": "record_start", "site": "Fake", "username": "nt_a",
            "status": "Public", "file": file, "ts": ts
        })
    );
    assert_eq!(r.outside.posts.lock()[0].2["status"], "Private");
    assert_eq!(r.outside.posts.lock()[0].2["file"], "");

    // The command hook: its two events only, values as single arguments
    let args = |event: &str| {
        vec!["notify-tool".to_owned(), event.to_owned(), "nt_a on Fake".to_owned(), file.clone()]
    };
    assert_eq!(*r.outside.runs.lock(), vec![(5, args("record_start")), (35, args("record_end"))]);
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn notification_when_errors_pile_up() {
    let plugin = FakePlugin::new("ne_a", &[], Error);
    let r = manager_rig("notifyerr", plugin, |c| c.notifications = vec![hook("http://hook.test/e", "", &["error"])]);
    r.manager.add_bot("ne_a", "Fake", true).unwrap();
    until(r.epoch, 399).await;
    assert!(r.outside.posts.lock().is_empty(), "19 errors are not worth a notice");
    until(r.epoch, 800).await;
    // Once per streak of 20
    let times: Vec<u64> = r.outside.posts.lock().iter().map(|p| p.0).collect();
    assert_eq!(times, vec![400]);
    let body = r.outside.posts.lock()[0].2.clone();
    assert_eq!((body["event"].as_str(), body["username"].as_str()), (Some("error"), Some("ne_a")));
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn no_hooks_no_calls() {
    let plugin = FakePlugin::new("nn_a", &[Private], Public);
    let r = manager_rig("notifynone", plugin, |_| {});
    r.manager.add_bot("nn_a", "Fake", true).unwrap();
    until(r.epoch, 30).await;
    assert_eq!(r.recorder.calls().len(), 1);
    r.manager.stop_bot("nn_a", "FK").await;
    assert!(r.outside.posts.lock().is_empty() && r.outside.runs.lock().is_empty());
    assert_eq!(r.manager.post_processor().pending(), 0);
    r.finish().await;
}

// ── Post-processing ───────────────────────────────────────────────

#[tokio::test(start_paused = true)]
async fn finished_files_are_moved_and_post_processed_in_order() {
    let plugin = FakePlugin::new("pp_a", &[Public, Public, Public], Offline);
    let r = manager_rig("postproc", plugin, |c| {
        c.completed_dir = c.config_dir.join("completed");
        c.post_process_command = "proc --in \"{file}\" {site} {username} {dir}".into();
    });
    // Each command takes 30 s
    *r.outside.run_secs.lock() = 30;
    r.recorder.script_for("pp_a", &[Take::Hold(10, RecordOutcome::Chunk), Take::Hold(10, RecordOutcome::Ended)]);
    r.manager.add_bot("pp_a", "Fake", true).unwrap();
    until(r.epoch, 15).await;
    // The bot went on with the next file at once: it does not wait for
    // the command
    let started: Vec<u64> = r.recorder.calls().iter().map(|c| c.0).collect();
    assert_eq!(started, vec![0, 10]);
    assert_eq!(r.manager.post_processor().pending(), 1);

    until(r.epoch, 100).await;
    assert_eq!(r.manager.post_processor().pending(), 0);
    let cfg = r.manager.shared_config().get();
    let source = paths::output_folder(&cfg, "pp_a", "FK");
    let done = cfg.completed_dir.join(source.file_name().unwrap());
    let runs = r.outside.runs.lock().clone();
    // One after the other: the second starts when the first is done
    assert_eq!(runs.iter().map(|r| r.0).collect::<Vec<_>>(), vec![10, 40]);
    let mut moved = Vec::new();
    for (_, argv) in &runs {
        assert_eq!(argv.len(), 6, "{argv:?}");
        assert_eq!((argv[0].as_str(), argv[1].as_str()), ("proc", "--in"));
        assert_eq!((argv[3].as_str(), argv[4].as_str()), ("Fake", "pp_a"));
        assert_eq!(PathBuf::from(&argv[5]), done);
        let file = PathBuf::from(&argv[2]);
        assert_eq!(file.parent(), Some(done.as_path()));
        assert_eq!(std::fs::read(&file).unwrap(), b"video data", "the command gets the moved file");
        moved.push(file);
    }
    assert_ne!(moved[0], moved[1]);
    let left: Vec<_> = std::fs::read_dir(&source).map(|rd| rd.flatten().collect()).unwrap_or_default();
    assert!(left.is_empty(), "nothing stays in the downloads folder: {left:?}");
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_the_last_recordings_to_be_processed() {
    let plugin = FakePlugin::new("ps_a", &[], Public);
    let r = manager_rig("postshut", plugin, |c| {
        c.completed_dir = c.config_dir.join("completed");
        c.post_process_command = "proc {file}".into();
    });
    *r.outside.run_secs.lock() = 20;
    r.manager.add_bot("ps_a", "Fake", true).unwrap();
    until(r.epoch, 5).await;
    let cfg = r.manager.shared_config().get();
    let folder = paths::output_folder(&cfg, "ps_a", "FK");
    assert!(folder.join("1.mkv").is_file());

    r.manager.shutdown().await;
    // The recording cut by the shutdown was moved and its command ran to
    // the end
    assert_eq!(r.epoch.elapsed().as_secs(), 25);
    let moved = cfg.completed_dir.join(folder.file_name().unwrap()).join("1.mkv");
    assert!(moved.is_file() && !folder.join("1.mkv").exists());
    assert_eq!(*r.outside.runs.lock(), vec![(5, vec!["proc".to_owned(), moved.to_string_lossy().into_owned()])]);
    let _ = std::fs::remove_dir_all(&r.dir);
}

#[tokio::test(start_paused = true)]
async fn failed_recordings_are_not_post_processed() {
    let plugin = FakePlugin::new("pf_a", &[Public, Public], Offline);
    let r = manager_rig("postfail", plugin, |c| c.post_process_command = "proc {file}".into());
    r.recorder.script_for("pf_a", &[Take::Hold(10, RecordOutcome::Failed)]);
    r.manager.add_bot("pf_a", "Fake", true).unwrap();
    until(r.epoch, 60).await;
    assert_eq!(r.recorder.calls().len(), 1);
    assert!(r.outside.runs.lock().is_empty());
    r.finish().await;
}

#[tokio::test(start_paused = true)]
async fn group_recordings_notify_and_are_post_processed() {
    let plugin = FakePlugin::on(FAKE, "gf_a", &[], Public);
    let r = manager_rig("grouphooks", plugin, |c| {
        c.completed_dir = c.config_dir.join("completed");
        c.notifications = vec![hook("http://hook.test/g", "", &["record_start", "record_end"])];
    });
    r.manager.add_bot("gf_a", "Fake", false).unwrap();
    assert!(r.manager.create_cross_register_group("g", &[("Fake".to_owned(), "gf_a".to_owned())]));
    assert!(r.manager.start_group("g"));
    until(r.epoch, 5).await;
    assert!(r.manager.stop_group("g").await);
    r.manager.post_processor().drain().await;

    let events: Vec<String> = r.outside.posted().into_iter().map(|p| p.0).collect();
    assert_eq!(events, vec!["record_start", "record_end"]);
    let body = r.outside.posts.lock()[1].2.clone();
    assert_eq!((body["site"].as_str(), body["username"].as_str()), (Some("Fake"), Some("gf_a")));
    let cfg = r.manager.shared_config().get();
    let folder = paths::output_folder(&cfg, "gf_a", "FK");
    assert!(cfg.completed_dir.join(folder.file_name().unwrap()).join("1.mkv").is_file());
    r.finish().await;
}

// ── Log folder ────────────────────────────────────────────────────

#[test]
fn the_log_file_goes_to_the_configured_folder() {
    let dir = paths::test_dir("logdir");
    let mut cfg = AppConfig::default();
    cfg.config_dir = dir.clone();
    assert_eq!(crate::cli::resolve_log_dir(&cfg), dir);
    cfg.log_dir = dir.join("my logs");
    let log_dir = crate::cli::resolve_log_dir(&cfg);
    assert_eq!(log_dir, dir.join("my logs"));

    std::fs::create_dir_all(&log_dir).unwrap();
    let hub = LogHub::new();
    hub.set_file(&log_dir.join("streamonitor.log"));
    hub.record(tracing::Level::INFO, "sm", "hello from the test");
    drop(hub);
    let text = std::fs::read_to_string(log_dir.join("streamonitor.log")).unwrap();
    assert!(text.contains("hello from the test"), "{text}");
    assert!(!dir.join("streamonitor.log").exists());
    let _ = std::fs::remove_dir_all(dir);
}
