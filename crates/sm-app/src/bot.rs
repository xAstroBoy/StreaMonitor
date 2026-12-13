//! One monitored model: the status state machine, the download loop and
//! everything around a recording (port of the `SitePlugin` base class in
//! src/core/site_plugin.cpp). Each running bot is one tokio task.

use crate::limits::{RecordingSlots, SitePacers, SlotGuard};
use crate::paths;
use crate::preview::{LiveHub, PreviewBuffer};
use crate::rec::Recorder;
use crate::sites::is_vr_slug;
use crate::timing::{self, AfterDownload, LoopState, OrientationTrack, Step, Timings};
use futures::FutureExt;
use parking_lot::{Mutex, RwLock};
use sm_core::config::{status_label, AppConfig, ResolutionSelect, SharedConfig};
use sm_core::recorder::{RecordOutcome, RecordRequest, RecorderEvent};
use sm_core::site::{SiteInfo, SitePlugin, StreamSource};
use sm_core::{bot_id, BotState, Gender, PreviewFrame, RecordingStats, Status, VrConfig};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Free space in percent of the volume holding a path (`None` = unknown).
pub type DiskProbe = Arc<dyn Fn(&Path) -> Option<f32> + Send + Sync>;

/// How often the free-space guard runs while a recording is in progress.
const DISK_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// How often the cached preview version is refreshed while frames arrive.
const PREVIEW_SYNC_INTERVAL: Duration = Duration::from_secs(1);

/// Everything a bot needs from its surroundings.
#[derive(Clone)]
pub struct BotDeps {
    pub config: Arc<SharedConfig>,
    pub recorder: Arc<dyn Recorder>,
    /// `None`: the intervals the site plugin asks for.
    pub timings: Option<Timings>,
    pub disk_probe: DiskProbe,
    /// Pacing of status requests, shared by every bot of the manager.
    pub pacer: Option<Arc<SitePacers>>,
    /// Cap on simultaneous recordings, shared likewise.
    pub slots: Option<Arc<RecordingSlots>>,
}

impl BotDeps {
    pub fn new(config: Arc<SharedConfig>, recorder: Arc<dyn Recorder>) -> Self {
        Self {
            config,
            recorder,
            timings: None,
            disk_probe: Arc::new(|p| paths::free_disk_percent(p)),
            pacer: None,
            slots: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BotEvent {
    /// Status, running or recording flag changed.
    Changed,
    /// Progress only (bytes, speed, resolution, preview version).
    Stats,
    RecordingStarted { file: String },
    RecordingStopped { file: String },
    /// A recording is finished, checked and has its contact sheet.
    FileCompleted { file: String },
    /// The status check failed `max_consecutive_errors` times in a row.
    ErrorThreshold,
    /// The model does not exist any more and auto-removal is enabled.
    AutoRemove { reason: &'static str },
}

/// Called outside every bot lock, with a copy of the state.
pub type BotCallback = Arc<dyn Fn(&BotEvent, &BotState) + Send + Sync>;

static NEXT_UID: AtomicU64 = AtomicU64::new(1);

pub struct Bot {
    uid: u64,
    info: SiteInfo,
    plugin: Arc<dyn SitePlugin>,
    deps: BotDeps,
    state: Mutex<BotState>,
    vr: Mutex<VrConfig>,
    callback: RwLock<Option<BotCallback>>,

    running: AtomicBool,
    quitting: AtomicBool,
    /// Bumped by every `start`; a finishing task only clears the state of
    /// its own run.
    generation: AtomicU64,
    life: Mutex<CancellationToken>,
    task: Mutex<Option<JoinHandle<()>>>,

    resync_pending: AtomicBool,
    resync_notify: Notify,
    /// The next status check is the first one of this run (start-up stagger).
    first_check: AtomicBool,

    rec_cancel: Mutex<Option<CancellationToken>>,
    chunk_reached: AtomicBool,
    disk_low: AtomicBool,
    mobile: AtomicBool,
    /// Orientation the next recording must start with, set when the stream
    /// switched between portrait and landscape mid-recording.
    orientation_switch: Mutex<Option<bool>>,
    /// Portrait / landscape time of the current recording.
    orientation: Mutex<OrientationTrack>,
    session_files: Mutex<Vec<PathBuf>>,
    /// How the previous recording of this run ended, to explain why a show
    /// continues in a new file.
    last_end: Mutex<Option<RecordingEnd>>,

    preview: PreviewBuffer,
    /// Picture and sound for large live views, and who is watching.
    live: LiveHub,
}

struct RecordingEnd {
    at: Instant,
    file: PathBuf,
    reason: &'static str,
}

macro_rules! blog {
    ($lvl:ident, $bot:expr, $($arg:tt)*) => {
        tracing::$lvl!(bot = %$bot.tag(), $($arg)*)
    };
}

impl Bot {
    pub fn new(info: SiteInfo, plugin: Arc<dyn SitePlugin>, deps: BotDeps) -> Arc<Self> {
        let username = plugin.username();
        let mut state = BotState::new(info.name, info.slug, &username);
        state.website_url = plugin.website_url();
        Arc::new(Self {
            uid: NEXT_UID.fetch_add(1, Ordering::Relaxed),
            info,
            plugin,
            deps,
            state: Mutex::new(state),
            vr: Mutex::new(VrConfig::default()),
            callback: RwLock::new(None),
            running: AtomicBool::new(false),
            quitting: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            life: Mutex::new(CancellationToken::new()),
            task: Mutex::new(None),
            resync_pending: AtomicBool::new(false),
            resync_notify: Notify::new(),
            first_check: AtomicBool::new(true),
            rec_cancel: Mutex::new(None),
            chunk_reached: AtomicBool::new(false),
            disk_low: AtomicBool::new(false),
            mobile: AtomicBool::new(false),
            orientation_switch: Mutex::new(None),
            orientation: Mutex::new(OrientationTrack::new(false)),
            session_files: Mutex::new(Vec::new()),
            last_end: Mutex::new(None),
            preview: PreviewBuffer::new(),
            live: LiveHub::default(),
        })
    }

    // ── Identity ────────────────────────────────────────────────────

    /// Process-unique id that survives username changes.
    pub fn uid(&self) -> u64 {
        self.uid
    }
    pub fn info(&self) -> SiteInfo {
        self.info
    }
    pub fn site_name(&self) -> &'static str {
        self.info.name
    }
    pub fn site_slug(&self) -> &'static str {
        self.info.slug
    }
    pub fn username(&self) -> String {
        self.state.lock().username.clone()
    }
    pub fn id(&self) -> String {
        self.state.lock().id.clone()
    }
    pub fn plugin(&self) -> &Arc<dyn SitePlugin> {
        &self.plugin
    }
    fn tag(&self) -> String {
        format!("{} [{}]", self.state.lock().username, self.info.slug)
    }
    fn timings(&self) -> Timings {
        self.deps.timings.unwrap_or_else(|| Timings::from_site(self.plugin.timings()))
    }
    fn is_vr_site(&self) -> bool {
        self.info.is_vr || is_vr_slug(self.info.slug)
    }

    // ── Settings ────────────────────────────────────────────────────

    pub fn set_callback(&self, cb: Option<BotCallback>) {
        *self.callback.write() = cb;
    }
    pub fn set_gender(&self, g: Gender) {
        self.state.lock().gender = g;
    }
    pub fn set_country(&self, c: &str) {
        self.state.lock().country = c.to_owned();
    }
    pub fn set_use_proxy(&self, v: bool) {
        self.state.lock().use_proxy = v;
    }
    pub fn set_group_name(&self, name: &str) {
        self.state.lock().group_name = name.to_owned();
    }
    /// Per-model VR settings; when not VR the site default from the config
    /// is used.
    pub fn set_vr_config(&self, vr: VrConfig) {
        *self.vr.lock() = vr;
    }
    pub fn vr_config(&self) -> VrConfig {
        self.vr.lock().clone()
    }

    /// Stream-detected portrait flag (decides the `Mobile` subfolder).
    pub fn is_mobile(&self) -> bool {
        self.mobile.load(Ordering::Relaxed)
    }
    pub fn set_mobile(&self, mobile: bool) {
        self.mobile.store(mobile, Ordering::Relaxed);
        self.state.lock().mobile = mobile;
    }

    /// Files a running recording is writing to right now.
    pub fn active_files(&self) -> Vec<PathBuf> {
        let st = self.state.lock();
        if !st.recording {
            return Vec::new();
        }
        let mut files = self.session_files.lock().clone();
        let current = PathBuf::from(&st.current_file);
        if !st.current_file.is_empty() && !files.contains(&current) {
            files.push(current);
        }
        files
    }

    pub fn output_folder(&self, cfg: &AppConfig) -> PathBuf {
        paths::output_folder(cfg, &self.username(), self.info.slug)
    }

    // ── State ───────────────────────────────────────────────────────

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// True while the bot's task has not finished yet.
    pub fn is_alive(&self) -> bool {
        self.task.lock().as_ref().map(|t| !t.is_finished()).unwrap_or(false)
    }

    /// Copy of the observable state. A bot that is not running always
    /// reports `NotRunning`.
    pub fn get_state(&self) -> BotState {
        let mut st = self.state.lock().clone();
        if !st.running {
            st.status = Status::NotRunning;
        }
        st
    }

    pub fn status(&self) -> Status {
        self.state.lock().status
    }

    fn emit(&self, ev: BotEvent) {
        let cb = self.callback.read().clone();
        if let Some(cb) = cb {
            cb(&ev, &self.get_state());
        }
    }

    fn set_status(&self, status: Status) {
        let changed = {
            let mut st = self.state.lock();
            let changed = st.status != status;
            st.prev_status = st.status;
            st.status = status;
            if changed {
                st.last_status_change_ms = chrono::Utc::now().timestamp_millis();
            }
            changed
        };
        if changed {
            self.emit(BotEvent::Changed);
        }
    }

    fn set_recording(&self, rec: bool) {
        self.state.lock().recording = rec;
        self.emit(BotEvent::Changed);
    }

    /// Pull what the plugin learned during its last API call.
    fn sync_from_plugin(&self) {
        let username = self.plugin.username();
        let gender = self.plugin.gender();
        let country = self.plugin.country();
        let room_id = self.plugin.room_id();
        let preview_url = self.plugin.preview_url();
        let website_url = self.plugin.website_url();
        let diag = self.plugin.diagnostics();

        let mut st = self.state.lock();
        if !username.is_empty() && username != st.username {
            tracing::info!(bot = %format!("{} [{}]", st.username, self.info.slug), "Username updated: {} -> {}", st.username, username);
            st.id = bot_id(&username, self.info.slug);
            st.username = username;
        }
        if gender != Gender::Unknown {
            st.gender = gender;
        }
        if !country.is_empty() {
            st.country = country;
        }
        if !room_id.is_empty() {
            st.room_id = room_id;
        }
        st.preview_url = preview_url;
        st.website_url = website_url;
        st.last_error = diag.last_error;
        st.last_http_code = diag.last_http_code;
    }

    fn set_waiting_for_slot(&self, waiting: bool) {
        let changed = {
            let mut st = self.state.lock();
            let changed = st.waiting_for_slot != waiting;
            st.waiting_for_slot = waiting;
            changed
        };
        if changed {
            if waiting {
                blog!(info, self, "Live, waiting for a free recording slot");
            }
            self.emit(BotEvent::Changed);
        }
    }

    /// One status check, when it is this site's turn; a panicking plugin
    /// counts as `Error`.
    async fn check_status(&self) -> Status {
        let first = self.first_check.swap(false, Ordering::SeqCst);
        if let Some(pacer) = &self.deps.pacer {
            pacer.acquire(self.info.slug, first).await;
        }
        let status = match AssertUnwindSafe(self.plugin.check_status()).catch_unwind().await {
            Ok(s) => s,
            Err(_) => {
                blog!(error, self, "Panic in check_status");
                Status::Error
            }
        };
        self.sync_from_plugin();
        status
    }

    // ── Lifecycle ───────────────────────────────────────────────────

    /// Start monitoring. No-op when already running.
    pub fn start(self: &Arc<Self>) {
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        self.quitting.store(false, Ordering::SeqCst);
        self.first_check.store(true, Ordering::SeqCst);
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let life = CancellationToken::new();
        *self.life.lock() = life.clone();
        self.plugin.reset_abort();
        {
            let mut st = self.state.lock();
            st.running = true;
            st.quitting = false;
            st.consecutive_errors = 0;
            st.website_url = self.plugin.website_url();
        }

        let me = self.clone();
        // A previous run may still be finalising its file
        let previous = self.task.lock().take();
        let handle = tokio::spawn(async move {
            if let Some(prev) = previous {
                let _ = prev.await;
                me.plugin.reset_abort();
            }
            if AssertUnwindSafe(me.run(&life)).catch_unwind().await.is_err() {
                blog!(error, me, "FATAL: bot task panicked");
            }
            me.finish(generation);
        });
        *self.task.lock() = Some(handle);
        blog!(info, self, "Started monitoring");
    }

    fn finish(&self, generation: u64) {
        *self.rec_cancel.lock() = None;
        if self.generation.load(Ordering::SeqCst) != generation {
            return; // restarted meanwhile: the state belongs to the new run
        }
        self.running.store(false, Ordering::SeqCst);
        {
            let mut st = self.state.lock();
            st.running = false;
            st.recording = false;
            st.waiting_for_slot = false;
            st.status = Status::NotRunning;
        }
        self.emit(BotEvent::Changed);
    }

    fn signal_stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        self.plugin.abort(); // cut in-flight HTTP short
        self.life.lock().cancel();
    }

    /// Stop and wait until the recording is finalised and the task is gone.
    pub async fn stop(&self) {
        self.signal_stop();
        let handle = self.task.lock().take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        // On-demand status checks of a stopped bot work again
        self.plugin.reset_abort();
        {
            let mut st = self.state.lock();
            st.running = false;
            st.status = Status::NotRunning;
            st.recording = false;
        }
        self.emit(BotEvent::Changed);
        blog!(info, self, "Stopped monitoring");
    }

    /// Ask the bot to stop without waiting for it.
    pub fn request_quit(&self) {
        self.quitting.store(true, Ordering::SeqCst);
        self.state.lock().quitting = true;
        self.signal_stop();
    }

    /// Wait for a task that was asked to quit.
    pub async fn join(&self) {
        let handle = self.task.lock().take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    /// Check the status again right now: wakes a sleeping bot and ends the
    /// current recording so the loop re-evaluates.
    pub fn force_resync(&self) {
        self.resync_pending.store(true, Ordering::SeqCst);
        if let Some(t) = self.rec_cancel.lock().as_ref() {
            t.cancel();
        }
        self.resync_notify.notify_one();
        blog!(info, self, "Force resync requested");
    }

    /// Sleep that ends early on stop or resync.
    async fn sleep(&self, d: Duration, life: &CancellationToken) {
        tokio::select! {
            _ = tokio::time::sleep(d) => {}
            _ = life.cancelled() => {}
            _ = self.resync_notify.notified() => {}
        }
        if self.resync_pending.swap(false, Ordering::SeqCst) {
            blog!(info, self, "Sleep interrupted by resync request");
        }
    }

    // ── Preview ─────────────────────────────────────────────────────

    pub fn consume_preview(&self, since_version: u64) -> Option<PreviewFrame> {
        self.preview.consume(since_version)
    }

    pub async fn wait_preview(&self, since_version: u64, timeout: Duration) -> Option<PreviewFrame> {
        self.preview.wait(since_version, timeout).await
    }

    /// A viewer of the smooth live view; the recorder decodes every frame
    /// for as long as one is held.
    pub fn live_view(&self) -> sm_core::recorder::LiveViewGuard {
        self.live.demand.acquire()
    }

    pub async fn wait_live_frame(&self, since_version: u64, timeout: Duration) -> Option<PreviewFrame> {
        self.live.wait(since_version, timeout).await
    }

    pub fn live_audio(&self) -> tokio::sync::broadcast::Receiver<sm_core::recorder::LiveAudio> {
        self.live.subscribe_audio()
    }

    // ── The state machine ───────────────────────────────────────────

    async fn run(self: &Arc<Self>, life: &CancellationToken) {
        blog!(info, self, "Task started for {}", self.username());
        let t = self.timings();
        let mut ls = LoopState::default();

        while !life.is_cancelled() {
            if let Some(backoff) = timing::error_backoff(&mut ls, &t) {
                blog!(
                    warn,
                    self,
                    "Hit {} consecutive errors, backing off for {}s before retrying",
                    t.max_consecutive_errors,
                    backoff.as_secs()
                );
                self.state.lock().consecutive_errors = 0;
                self.emit(BotEvent::ErrorThreshold);
                self.sleep(backoff, life).await;
                continue;
            }

            let status = tokio::select! {
                s = self.check_status() => s,
                _ = life.cancelled() => break,
            };
            let prev = self.state.lock().status;
            self.set_status(status);
            if status != prev {
                blog!(info, self, "Status: {} → {}", status_label(prev), status_label(status));
            }

            let step = timing::on_status(status, &mut ls, &t);
            self.state.lock().consecutive_errors = ls.consecutive_errors;

            match step {
                Step::Sleep(mut d) => {
                    match status {
                        Status::Cloudflare => blog!(error, self, "Cloudflare challenge detected"),
                        Status::RateLimit => match self.plugin.retry_after() {
                            // The site said how long to stay away: that
                            // goes for all its models, and for this one
                            // instead of the fixed pause.
                            Some(asked) => {
                                d = match &self.deps.pacer {
                                    Some(pacer) => pacer.block(self.info.slug, asked),
                                    None => asked.clamp(Duration::from_secs(1), crate::limits::MAX_RETRY_AFTER),
                                };
                                blog!(warn, self, "Rate limited, the site asks to retry after {}s", d.as_secs());
                            }
                            None => blog!(warn, self, "Rate limited"),
                        },
                        Status::ConnectionError => blog!(debug, self, "Connection error, sleeping {}s", d.as_secs()),
                        _ => {}
                    }
                    self.sleep(d, life).await;
                }
                Step::Download => self.download_loop(life).await,
                Step::Stop(reason) => {
                    let username = self.username();
                    if self.deps.config.read().auto_remove_non_existent {
                        blog!(error, self, "Model {} is {} - auto-removing", username, reason.word());
                        // The manager removes the bot from another task,
                        // after this one has left its loop.
                        self.emit(BotEvent::AutoRemove { reason: reason.word() });
                    } else {
                        blog!(
                            warn,
                            self,
                            "Model {} appears {} — stopping bot (will retry on manual start)",
                            username,
                            reason.word()
                        );
                    }
                    self.running.store(false, Ordering::SeqCst);
                    break;
                }
            }
        }
        blog!(info, self, "Task exiting for {}", self.username());
    }

    async fn download_loop(self: &Arc<Self>, life: &CancellationToken) {
        blog!(info, self, "Entering download loop");
        let t = self.timings();
        let mut slot: Option<SlotGuard> = None;

        while !life.is_cancelled() {
            // Re-verify before every attempt
            let current = tokio::select! {
                s = self.check_status() => s,
                _ = life.cancelled() => break,
            };
            if current != Status::Public {
                self.set_status(current);
                blog!(info, self, "No longer public ({}), exiting download loop", status_label(current));
                break;
            }

            // One slot for the whole show, chunk restarts included
            if let Some(slots) = self.deps.slots.as_ref().filter(|_| slot.is_none()) {
                slot = slots.try_acquire();
                if slot.is_none() {
                    self.set_waiting_for_slot(true);
                    tokio::select! {
                        got = slots.acquire() => slot = Some(got),
                        // Look at the model again from time to time
                        _ = tokio::time::sleep(t.sleep_on_private) => {}
                        _ = life.cancelled() => {}
                        _ = self.resync_notify.notified() => {}
                    }
                    if slot.is_none() {
                        continue;
                    }
                }
                self.set_waiting_for_slot(false);
            }

            self.chunk_reached.store(false, Ordering::SeqCst);
            let success = self.download_once(life).await;
            if life.is_cancelled() {
                break;
            }

            match timing::after_download(success, self.chunk_reached.swap(false, Ordering::SeqCst), &t) {
                AfterDownload::NextFile => {
                    blog!(info, self, "Chunk boundary reached — starting next file");
                }
                AfterDownload::RetryAfter(d) => {
                    self.sleep(d, life).await;
                    if life.is_cancelled() {
                        break;
                    }
                    let post = tokio::select! {
                        s = self.check_status() => s,
                        _ = life.cancelled() => break,
                    };
                    self.set_status(post);
                    if post != Status::Public {
                        blog!(info, self, "No longer public after failed download, exiting");
                        break;
                    }
                    blog!(info, self, "Stream still live, retrying download...");
                }
                AfterDownload::Pause(d) => {
                    blog!(info, self, "Checking if stream is still live...");
                    self.sleep(d, life).await;
                }
            }
        }
        drop(slot);
        self.set_waiting_for_slot(false);
        self.set_recording(false);
    }

    /// VR settings for the next recording: the model's own when it is a VR
    /// model, otherwise the site default.
    fn effective_vr(&self, cfg: &AppConfig) -> VrConfig {
        let own = self.vr.lock().clone();
        if own.is_vr() {
            own
        } else {
            cfg.site_vr_defaults.get(self.info.slug).cloned().unwrap_or(own)
        }
    }

    fn disk_is_low(&self, cfg: &AppConfig) -> Option<f32> {
        if cfg.min_free_disk_percent <= 0.0 {
            return None;
        }
        (self.deps.disk_probe)(&cfg.downloads_dir).filter(|free| *free < cfg.min_free_disk_percent)
    }

    /// One recording attempt. Returns whether a usable file was produced.
    async fn download_once(self: &Arc<Self>, life: &CancellationToken) -> bool {
        let cfg = self.deps.config.get();

        // Free-space guard
        if let Some(free) = self.disk_is_low(&cfg) {
            blog!(
                error,
                self,
                "Low disk space ({:.1}% free, minimum {:.1}%) — not recording",
                free,
                cfg.min_free_disk_percent
            );
            return false;
        }

        let sel = ResolutionSelect { wanted_height: cfg.resolution, pref: cfg.resolution_pref };
        let source: StreamSource = tokio::select! {
            r = AssertUnwindSafe(self.plugin.get_stream(&sel)).catch_unwind() => match r {
                Ok(Some(s)) if !s.media_url.is_empty() => s,
                Ok(_) => {
                    blog!(warn, self, "Empty video URL");
                    return false;
                }
                Err(_) => {
                    blog!(error, self, "Failed to get video URL (plugin panicked)");
                    return false;
                }
            },
            _ = life.cancelled() => return false,
        };
        self.sync_from_plugin();

        // A new recording must never show the last frame of the previous one
        self.preview.reset();
        self.live.reset();

        // Portrait streams go to Mobile/. The master playlist tells us before
        // the first byte; a switch during the previous file overrides it.
        let vr_site = self.is_vr_site();
        let mobile = self.orientation_switch.lock().take().unwrap_or(source.portrait) && !vr_site;
        self.set_mobile(mobile);
        *self.orientation.lock() = OrientationTrack::new(mobile);

        let username = self.username();
        let out = match paths::generate_output_path(&cfg, &username, self.info.slug, mobile, chrono::Local::now()) {
            Ok(o) => o,
            Err(e) => {
                blog!(error, self, "Cannot create output folder: {e}");
                return false;
            }
        };
        let output = out.path;
        let output_str = output.to_string_lossy().into_owned();
        {
            let mut st = self.state.lock();
            st.current_file = output_str.clone();
            st.file_count = out.file_number;
            st.recording_stats = RecordingStats {
                recording_width: source.width,
                recording_height: source.height,
                current_file: output_str.clone(),
                started: Some(std::time::Instant::now()),
                ..RecordingStats::default()
            };
        }
        // The recorder rides out interruptions inside one file. When it has
        // returned anyway, its file is closed and cannot be appended to, so
        // the show goes on in a new one: say why.
        match self.last_end.lock().take() {
            Some(end) if end.at.elapsed() <= Duration::from_secs(cfg.resume_grace_sec as u64) => blog!(
                warn,
                self,
                "Continuing the show in a new file ({}): {} was closed {}s ago and cannot be appended to → {}",
                end.reason,
                end.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                end.at.elapsed().as_secs(),
                output_str
            ),
            _ => blog!(info, self, "Started downloading show → {}", output_str),
        }

        let token = life.child_token();
        *self.rec_cancel.lock() = Some(token.clone());
        self.disk_low.store(false, Ordering::SeqCst);
        self.session_files.lock().clear();
        self.set_recording(true);
        self.emit(BotEvent::RecordingStarted { file: output_str.clone() });

        let req = RecordRequest {
            source,
            site: self.plugin.clone(),
            output: output.clone(),
            vr: self.effective_vr(&cfg),
            cancel: token.clone(),
            events: self.recorder_events(cfg.clone(), token.clone(), vr_site),
            live: self.live.demand.clone(),
        };
        let outcome = match AssertUnwindSafe(self.deps.recorder.record(&cfg, req)).catch_unwind().await {
            Ok(o) => o,
            Err(_) => {
                blog!(error, self, "Recorder panicked");
                RecordOutcome::Failed
            }
        };
        *self.rec_cancel.lock() = None;

        // Every file of the session (the recorder may have opened several)
        let mut files = std::mem::take(&mut *self.session_files.lock());
        if files.is_empty() {
            files.push(output.clone());
        }

        // The show stayed in one file through orientation switches; file it
        // under the orientation it mostly had.
        if !vr_site && !cfg.split_on_orientation_change {
            let mostly_mobile = self.orientation.lock().mostly_mobile();
            if mostly_mobile != mobile {
                for file in files.iter_mut() {
                    let moved = paths::move_to_orientation_folder(file, mostly_mobile);
                    if moved != *file {
                        blog!(
                            info,
                            self,
                            "Recording was mostly {} — moved to {}",
                            if mostly_mobile { "portrait" } else { "landscape" },
                            moved.display()
                        );
                        *file = moved;
                    }
                }
                if let Some(last) = files.last() {
                    let name = last.to_string_lossy().into_owned();
                    let mut st = self.state.lock();
                    st.current_file = name.clone();
                    st.recording_stats.current_file = name;
                }
            }
        }
        let output = files.last().cloned().unwrap_or(output);

        self.set_recording(false);
        // Read the name first: emit() takes the state lock itself
        let stopped_file = self.state.lock().current_file.clone();
        self.emit(BotEvent::RecordingStopped { file: stopped_file });

        // A chunk boundary or an orientation switch means: next file now
        let orientation_switched = self.orientation_switch.lock().is_some();
        if outcome == RecordOutcome::Chunk || orientation_switched {
            self.chunk_reached.store(true, Ordering::SeqCst);
        }
        if self.disk_low.load(Ordering::SeqCst) {
            self.chunk_reached.store(false, Ordering::SeqCst);
        }

        let reason = if self.disk_low.load(Ordering::SeqCst) {
            "disk space was low"
        } else if orientation_switched {
            "the stream switched orientation"
        } else if self.chunk_reached.load(Ordering::SeqCst) {
            "configured chunk limit"
        } else {
            match outcome {
                RecordOutcome::Cancelled => "the recording was cancelled by a resync",
                RecordOutcome::Failed => "the recorder failed",
                _ => "the recorder gave up waiting for the stream",
            }
        };
        *self.last_end.lock() = Some(RecordingEnd { at: Instant::now(), file: output.clone(), reason });

        let mut ok = outcome != RecordOutcome::Failed;

        let mut any_valid = false;
        let mut session_bytes = 0u64;
        for file in &files {
            let len = std::fs::metadata(file).map(|m| m.len()).unwrap_or(0);
            if len == 0 {
                continue;
            }
            if self.post_download_cleanup(&cfg, file, ok).await {
                any_valid = true;
                session_bytes += len;
                blog!(info, self, "Recording ended successfully: {} ({} bytes)", file.display(), len);
            }
        }
        ok = ok && any_valid;

        if ok {
            self.state.lock().total_bytes += session_bytes;
            self.emit(BotEvent::Stats);
        } else {
            // Leave no empty file or dead temp files behind
            for file in &files {
                paths::post_download_cleanup(file, false);
            }
            blog!(warn, self, "Recording failed");
        }
        ok && !self.disk_low.load(Ordering::SeqCst)
    }

    /// File cleanup, then the contact sheet for a good recording.
    async fn post_download_cleanup(&self, cfg: &AppConfig, final_path: &Path, ok: bool) -> bool {
        let ok = paths::post_download_cleanup(final_path, ok);
        if !ok {
            return false;
        }
        if cfg.thumbnail_enabled {
            if let Some(video) = paths::thumbnail_source(final_path) {
                match AssertUnwindSafe(self.deps.recorder.generate_thumbnail(cfg, &video)).catch_unwind().await {
                    Ok(Ok(thumb)) => blog!(
                        info,
                        self,
                        "Contact sheet saved: {}",
                        thumb.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
                    ),
                    Ok(Err(e)) => blog!(debug, self, "Thumbnail generation failed: {e}"),
                    Err(_) => blog!(error, self, "Thumbnail generation panicked"),
                }
            }
        }
        // Hand the finished file on (completed folder, post-processing)
        self.emit(BotEvent::FileCompleted { file: final_path.to_string_lossy().into_owned() });
        true
    }

    /// The hook handed to the recorder. It never blocks.
    fn recorder_events(
        self: &Arc<Self>,
        cfg: AppConfig,
        token: CancellationToken,
        vr_site: bool,
    ) -> Arc<dyn Fn(RecorderEvent) + Send + Sync> {
        let me = self.clone();
        let started = Instant::now();
        let last_disk_check = Mutex::new(started);
        let last_preview_sync = Mutex::new(None::<Instant>);

        Arc::new(move |ev: RecorderEvent| match ev {
            RecorderEvent::Started { file } => {
                let name = file.to_string_lossy().into_owned();
                {
                    let mut st = me.state.lock();
                    st.current_file = name.clone();
                    st.recording_stats.current_file = name;
                }
                let mut files = me.session_files.lock();
                if !files.contains(&file) {
                    files.push(file);
                }
            }
            RecorderEvent::Stats(mut stats) => {
                let bytes = stats.bytes_written;
                {
                    let mut st = me.state.lock();
                    let old = &st.recording_stats;
                    if stats.recording_width == 0 || stats.recording_height == 0 {
                        stats.recording_width = old.recording_width;
                        stats.recording_height = old.recording_height;
                    }
                    if stats.current_file.is_empty() {
                        stats.current_file = old.current_file.clone();
                    }
                    if stats.started.is_none() {
                        stats.started = old.started;
                    }
                    if stats.duration_sec == 0 {
                        stats.duration_sec = started.elapsed().as_secs();
                    }
                    st.recording_stats = stats;
                }

                if timing::chunk_limit_reached(
                    cfg.recording_mode,
                    cfg.chunk_size_mb,
                    cfg.chunk_duration_min,
                    bytes,
                    started.elapsed(),
                ) && !me.chunk_reached.swap(true, Ordering::SeqCst)
                {
                    token.cancel();
                }

                let disk_check_due = {
                    let mut last = last_disk_check.lock();
                    let due = last.elapsed() >= DISK_CHECK_INTERVAL;
                    if due {
                        *last = Instant::now();
                    }
                    due
                };
                if disk_check_due {
                    if let Some(free) = me.disk_is_low(&cfg) {
                        blog!(error, me, "Low disk space ({:.1}% free) — stopping the recording", free);
                        me.disk_low.store(true, Ordering::SeqCst);
                        token.cancel();
                    }
                }
                me.emit(BotEvent::Stats);
            }
            RecorderEvent::Resolution { width, height } => {
                {
                    let mut st = me.state.lock();
                    st.recording_stats.recording_width = width;
                    st.recording_stats.recording_height = height;
                }
                if width > 100 && height > 100 {
                    let mobile = paths::is_portrait(width, height) && !vr_site;
                    blog!(info, me, "Resolution: {}x{} → mobile={}", width, height, mobile);
                    if me.orientation.lock().set(mobile) {
                        me.set_mobile(mobile);
                        if cfg.split_on_orientation_change {
                            // Separate mobile recording: close this file
                            // and continue in the other folder.
                            *me.orientation_switch.lock() = Some(mobile);
                            token.cancel();
                        }
                        // Otherwise the show stays in this file, which is
                        // moved to the matching folder when it is finished.
                    }
                }
                me.emit(BotEvent::Stats);
            }
            RecorderEvent::Preview(frame) => {
                if !cfg.enable_preview_capture {
                    return;
                }
                me.live.publish_tile(frame.clone());
                me.preview.push(frame);
                let due = {
                    let mut last = last_preview_sync.lock();
                    let due = last.map(|t| t.elapsed() >= PREVIEW_SYNC_INTERVAL).unwrap_or(true);
                    if due {
                        *last = Some(Instant::now());
                    }
                    due
                };
                if due {
                    let version = me.preview.version();
                    me.state.lock().preview_version = version;
                    me.emit(BotEvent::Stats);
                }
            }
            RecorderEvent::Live(frame) => {
                if cfg.enable_preview_capture {
                    me.live.publish_live(frame);
                }
            }
            RecorderEvent::LiveAudio(samples) => {
                if cfg.enable_preview_capture {
                    me.live.push_audio(samples);
                }
            }
            RecorderEvent::ChunkBoundary => {
                me.chunk_reached.store(true, Ordering::SeqCst);
            }
            RecorderEvent::Log { level, message } => {
                if level == tracing::Level::ERROR {
                    blog!(error, me, "{}", message);
                } else if level == tracing::Level::WARN {
                    blog!(warn, me, "{}", message);
                } else if level == tracing::Level::INFO {
                    blog!(info, me, "{}", message);
                } else {
                    blog!(debug, me, "{}", message);
                }
            }
        })
    }
}
