//! Cross-register group: one model with accounts on several sites
//! ("pairings"), watched by a single cycling task (port of
//! src/core/model_group.cpp).
//!
//! Each cycle checks the pairings in order with no delay in between and
//! records from the first one that is public. Pairing 0 is the preferred
//! source: while recording from another one, a watcher checks every ~10 s
//! whether the primary came back and, if so, ends the recording so the
//! cycle restarts from the primary. When the live stream is portrait (a
//! phone camera), every other non-VR pairing that is public is recorded in
//! parallel to capture both cameras. VR pairings never take part in that.

use crate::limits::{RecordingSlots, SitePacers};
use crate::paths;
use crate::rec::Recorder;
use crate::sites::{is_vr_slug, Sites};
use crate::timing::OrientationTrack;
use futures::FutureExt;
use parking_lot::{Mutex, RwLock};
use sm_core::config::{status_label, AppConfig, ResolutionSelect, SharedConfig};
use sm_core::recorder::{RecordOutcome, RecordRequest, RecorderEvent};
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, StreamSource};
use sm_core::{ModelGroupState, PairingState, Status};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// How often the primary pairing is re-checked while an alternative records.
const PRIMARY_WATCH_INTERVAL: Duration = Duration::from_secs(10);
/// Pause before the next pairing after a rate limit / Cloudflare answer.
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct GroupDeps {
    pub config: Arc<SharedConfig>,
    pub recorder: Arc<dyn Recorder>,
    pub sites: Sites,
    pub ctx: SiteContext,
    /// Pacing of status requests, shared with the bots.
    pub pacer: Option<Arc<SitePacers>>,
    /// Cap on simultaneous recordings, shared with the bots.
    pub slots: Option<Arc<RecordingSlots>>,
    /// Told about every recording of the group.
    pub on_file: Option<GroupFileHook>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupFileEvent {
    Started,
    Stopped,
    /// The file is finished and has data.
    Completed,
}

/// What happened to which file of which pairing.
pub struct GroupFile<'a> {
    pub event: GroupFileEvent,
    /// Site name of the pairing.
    pub site: &'a str,
    pub slug: &'a str,
    pub username: &'a str,
    pub file: &'a Path,
}

pub type GroupFileHook = Arc<dyn Fn(&GroupFile<'_>) + Send + Sync>;

pub type GroupCallback = Arc<dyn Fn(&ModelGroupState) + Send + Sync>;

struct Pairing {
    /// Site name as stored in the group (e.g. "StripChat").
    site: String,
    username: String,
    info: SiteInfo,
    plugin: Arc<dyn SitePlugin>,
    last_status: Mutex<Status>,
    last_mobile: AtomicBool,
    /// Orientation seen in the stream itself during the last recording.
    stream_mobile: AtomicBool,
}

impl Pairing {
    fn is_vr(&self) -> bool {
        self.info.is_vr || is_vr_slug(&self.site) || is_vr_slug(self.info.slug)
    }
}

pub struct ModelGroup {
    name: String,
    deps: GroupDeps,
    pairings: Mutex<Vec<Arc<Pairing>>>,
    state: Mutex<ModelGroupState>,
    callback: RwLock<Option<GroupCallback>>,
    running: AtomicBool,
    generation: AtomicU64,
    life: Mutex<CancellationToken>,
    /// Cancels the recording of the active pairing (primary watcher).
    rec_cancel: Mutex<Option<CancellationToken>>,
    task: Mutex<Option<JoinHandle<()>>>,
    /// Files being written right now.
    active_files: Mutex<Vec<PathBuf>>,
    sleep_all_offline_secs: AtomicU64,
    sleep_after_download_secs: AtomicU64,
}

impl ModelGroup {
    pub fn new(name: &str, deps: GroupDeps) -> Arc<Self> {
        Arc::new(Self {
            name: name.to_owned(),
            deps,
            pairings: Mutex::new(Vec::new()),
            state: Mutex::new(ModelGroupState {
                group_name: name.to_owned(),
                active_pairing_idx: -1,
                active_status: Some(Status::NotRunning),
                ..ModelGroupState::default()
            }),
            callback: RwLock::new(None),
            running: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            life: Mutex::new(CancellationToken::new()),
            rec_cancel: Mutex::new(None),
            task: Mutex::new(None),
            active_files: Mutex::new(Vec::new()),
            sleep_all_offline_secs: AtomicU64::new(10),
            sleep_after_download_secs: AtomicU64::new(2),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
    pub fn pairing_count(&self) -> usize {
        self.pairings.lock().len()
    }
    /// (site, username) of every pairing, in order.
    pub fn pairings(&self) -> Vec<(String, String)> {
        self.pairings.lock().iter().map(|p| (p.site.clone(), p.username.clone())).collect()
    }
    /// Files the group's recordings are writing to right now.
    pub fn active_files(&self) -> Vec<PathBuf> {
        self.active_files.lock().clone()
    }
    pub fn get_state(&self) -> ModelGroupState {
        self.state.lock().clone()
    }
    pub fn set_callback(&self, cb: Option<GroupCallback>) {
        *self.callback.write() = cb;
    }
    pub fn set_sleep_all_offline(&self, d: Duration) {
        self.sleep_all_offline_secs.store(d.as_secs(), Ordering::Relaxed);
    }
    pub fn set_sleep_after_download(&self, d: Duration) {
        self.sleep_after_download_secs.store(d.as_secs(), Ordering::Relaxed);
    }

    fn emit(&self) {
        let cb = self.callback.read().clone();
        if let Some(cb) = cb {
            cb(&self.get_state());
        }
    }

    fn rebuild_pairing_states(&self) {
        let list: Vec<PairingState> = self
            .pairings
            .lock()
            .iter()
            .map(|p| PairingState {
                site: p.site.clone(),
                username: p.username.clone(),
                last_status: Some(*p.last_status.lock()),
                mobile: p.last_mobile.load(Ordering::Relaxed),
            })
            .collect();
        self.state.lock().pairings = list;
    }

    // ── Pairing management ──────────────────────────────────────────
    // The cycling task is stopped while the list changes and restarted
    // afterwards if it was running.

    pub async fn add_pairing(self: &Arc<Self>, site: &str, username: &str) -> bool {
        let was_running = self.is_running();
        if was_running {
            self.stop().await;
        }
        let added = self.add_pairing_stopped(site, username);
        if was_running {
            self.start();
        }
        added
    }

    /// Add a pairing to a group that is not running (setup).
    pub fn add_pairing_stopped(&self, site: &str, username: &str) -> bool {
        {
            let mut pairings = self.pairings.lock();
            if pairings.iter().any(|p| p.site == site && p.username == username) {
                return false;
            }
            let Some((info, plugin)) = self.deps.sites.create(site, username, &self.deps.ctx) else {
                tracing::error!("[Group:{}] Unknown site '{}' for pairing '{}'", self.name, site, username);
                return false;
            };
            pairings.push(Arc::new(Pairing {
                site: site.to_owned(),
                username: username.to_owned(),
                info,
                plugin,
                last_status: Mutex::new(Status::Offline),
                last_mobile: AtomicBool::new(false),
                stream_mobile: AtomicBool::new(false),
            }));
        }
        self.rebuild_pairing_states();
        tracing::info!("[Group:{}] Added pairing: {} [{}]", self.name, username, site);
        true
    }

    pub async fn remove_pairing(self: &Arc<Self>, site: &str, username: &str) -> bool {
        let was_running = self.is_running();
        if was_running {
            self.stop().await;
        }
        let removed = {
            let mut pairings = self.pairings.lock();
            let before = pairings.len();
            pairings.retain(|p| !(p.site == site && p.username == username));
            pairings.len() != before
        };
        self.rebuild_pairing_states();
        if was_running && self.pairing_count() > 0 {
            self.start();
        }
        removed
    }

    /// Move pairing `index` to the front.
    pub async fn set_primary_pairing(self: &Arc<Self>, index: usize) -> bool {
        let was_running = self.is_running();
        if was_running {
            self.stop().await;
        }
        let moved = {
            let mut pairings = self.pairings.lock();
            if index == 0 || index >= pairings.len() {
                false
            } else {
                let p = pairings.remove(index);
                tracing::info!("[Group:{}] Set primary: {} [{}]", self.name, p.username, p.site);
                pairings.insert(0, p);
                true
            }
        };
        self.rebuild_pairing_states();
        if was_running {
            self.start();
        }
        moved
    }

    // ── Lifecycle ───────────────────────────────────────────────────

    pub fn start(self: &Arc<Self>) {
        if self.pairing_count() == 0 {
            tracing::warn!("[Group:{}] No pairings, nothing to start", self.name);
            return;
        }
        if self.running.swap(true, Ordering::SeqCst) {
            return;
        }
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let life = CancellationToken::new();
        *self.life.lock() = life.clone();
        for p in self.pairings.lock().iter() {
            p.plugin.reset_abort();
        }
        self.state.lock().running = true;

        let me = self.clone();
        let previous = self.task.lock().take();
        let handle = tokio::spawn(async move {
            if let Some(prev) = previous {
                let _ = prev.await;
            }
            if AssertUnwindSafe(me.run(&life)).catch_unwind().await.is_err() {
                tracing::error!("[Group:{}] FATAL: cycling task panicked", me.name);
            }
            me.finish(generation);
        });
        *self.task.lock() = Some(handle);
        tracing::info!("[Group:{}] Started with {} pairings", self.name, self.pairing_count());
    }

    fn reset_state(&self) {
        let mut st = self.state.lock();
        st.running = false;
        st.recording = false;
        st.active_status = Some(Status::NotRunning);
        st.active_pairing_idx = -1;
    }

    fn finish(&self, generation: u64) {
        *self.rec_cancel.lock() = None;
        if self.generation.load(Ordering::SeqCst) != generation {
            return;
        }
        self.running.store(false, Ordering::SeqCst);
        self.reset_state();
        self.emit();
    }

    fn signal_stop(&self) {
        self.running.store(false, Ordering::SeqCst);
        for p in self.pairings.lock().iter() {
            p.plugin.abort();
        }
        self.life.lock().cancel();
    }

    /// Stop and wait until every recording of the group is finalised.
    pub async fn stop(&self) {
        self.signal_stop();
        let handle = self.task.lock().take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        for p in self.pairings.lock().iter() {
            p.plugin.reset_abort();
        }
        self.reset_state();
        self.emit();
        tracing::info!("[Group:{}] Stopped", self.name);
    }

    pub fn request_quit(&self) {
        self.signal_stop();
    }

    pub async fn join(&self) {
        let handle = self.task.lock().take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
    }

    async fn sleep(&self, d: Duration, life: &CancellationToken) {
        tokio::select! {
            _ = tokio::time::sleep(d) => {}
            _ = life.cancelled() => {}
        }
    }

    // ── The cycling task ────────────────────────────────────────────

    fn tell(&self, event: GroupFileEvent, p: &Pairing, file: &Path) {
        if let Some(hook) = &self.deps.on_file {
            hook(&GroupFile { event, site: p.info.name, slug: p.info.slug, username: &p.username, file });
        }
    }

    async fn check(&self, p: &Pairing) -> Status {
        if let Some(pacer) = &self.deps.pacer {
            pacer.acquire(p.info.slug, false).await;
        }
        match AssertUnwindSafe(p.plugin.check_status()).catch_unwind().await {
            Ok(s) => s,
            Err(_) => {
                tracing::error!("[Group:{}] {} [{}] check_status panicked", self.name, p.username, p.site);
                Status::RateLimit
            }
        }
    }

    fn note_status(&self, idx: usize, p: &Pairing, status: Status, mobile: bool) {
        *p.last_status.lock() = status;
        p.last_mobile.store(mobile, Ordering::Relaxed);
        let mut st = self.state.lock();
        if let Some(ps) = st.pairings.get_mut(idx) {
            ps.last_status = Some(status);
            ps.mobile = mobile;
        }
    }

    async fn run(self: &Arc<Self>, life: &CancellationToken) {
        tracing::info!("[Group:{}] Cycling task started ({} pairings)", self.name, self.pairing_count());

        while !life.is_cancelled() {
            let mut any_live = false;
            let pairings: Vec<Arc<Pairing>> = self.pairings.lock().clone();

            for (i, pairing) in pairings.iter().enumerate() {
                if life.is_cancelled() {
                    break;
                }
                {
                    let mut st = self.state.lock();
                    st.active_pairing_idx = i as i32;
                    st.active_site = pairing.site.clone();
                    st.active_username = pairing.username.clone();
                }

                // No delay between pairings
                let status = tokio::select! {
                    s = self.check(pairing) => s,
                    _ = life.cancelled() => break,
                };
                // The site's own "phone" flag is only shown, never acted on
                let api_mobile = pairing.plugin.api_mobile_hint();
                self.note_status(i, pairing, status, api_mobile);
                {
                    let mut st = self.state.lock();
                    st.active_status = Some(status);
                    st.active_mobile = api_mobile;
                }
                self.emit();
                tracing::debug!(
                    "[Group:{}] {} [{}] → {}",
                    self.name,
                    pairing.username,
                    pairing.site,
                    status_label(status)
                );

                if status == Status::Public {
                    any_live = true;
                    self.record_live_pairing(life, &pairings, i).await;
                    let pause = Duration::from_secs(self.sleep_after_download_secs.load(Ordering::Relaxed));
                    self.sleep(pause, life).await;
                    break; // restart the cycle from the primary
                }
                if matches!(status, Status::NotExist | Status::Deleted) {
                    tracing::warn!(
                        "[Group:{}] {} [{}] does not exist, skipping in cycle",
                        self.name,
                        pairing.username,
                        pairing.site
                    );
                    continue;
                }
                if matches!(status, Status::RateLimit | Status::Cloudflare) {
                    self.sleep(RATE_LIMIT_PAUSE, life).await;
                    continue;
                }
                // Offline, private, anything else: next pairing at once
            }

            if !any_live && !life.is_cancelled() {
                {
                    let mut st = self.state.lock();
                    st.active_pairing_idx = -1;
                    st.active_status = Some(Status::Offline);
                }
                self.emit();
                let nap = Duration::from_secs(self.sleep_all_offline_secs.load(Ordering::Relaxed));
                tracing::debug!("[Group:{}] All pairings offline, sleeping {}s", self.name, nap.as_secs());
                self.sleep(nap, life).await;
            }
        }
        tracing::info!("[Group:{}] Cycling task exiting", self.name);
    }

    /// Pairing `i` is public: record it, plus the other cameras when the
    /// stream is a phone stream.
    async fn record_live_pairing(self: &Arc<Self>, life: &CancellationToken, pairings: &[Arc<Pairing>], i: usize) {
        let pairing = &pairings[i];
        let cfg = self.deps.config.get();

        // Resolve the stream first: its real resolution decides about dual
        // recording, never the site's API flag.
        let source = self.get_stream(pairing, &cfg, life).await;
        let stream_portrait = source.as_ref().map(|s| s.portrait).unwrap_or(false);
        self.note_status(i, pairing, Status::Public, stream_portrait);
        self.state.lock().active_mobile = stream_portrait;
        self.emit();

        let Some(source) = source else {
            tracing::warn!("[Group:{}] {} [{}] get_stream failed, skipping", self.name, pairing.username, pairing.site);
            return;
        };

        let mobile_multi = stream_portrait && !pairing.is_vr();
        let mut parallel: Vec<(CancellationToken, JoinHandle<bool>)> = Vec::new();
        // Ends the parallel recordings: on stop, and as soon as the live
        // stream turns to landscape.
        let parallel_stop = life.child_token();

        if mobile_multi {
            tracing::info!(
                "[Group:{}] {} [{}] is MOBILE (portrait stream) — checking other pairings for dual recording",
                self.name,
                pairing.username,
                pairing.site
            );
            for (j, other) in pairings.iter().enumerate() {
                if life.is_cancelled() {
                    break;
                }
                if j == i || other.is_vr() {
                    continue;
                }
                let other_status = self.check(other).await;
                self.note_status(j, other, other_status, other.plugin.api_mobile_hint());
                if other_status == Status::Public {
                    tracing::info!(
                        "[Group:{}] {} [{}] also PUBLIC — starting parallel download",
                        self.name,
                        other.username,
                        other.site
                    );
                    let token = parallel_stop.child_token();
                    let (me, other, cfg, t) = (self.clone(), other.clone(), cfg.clone(), token.clone());
                    parallel
                        .push((token, tokio::spawn(async move { me.download_from(&other, &cfg, &t, None, None).await })));
                }
            }
        }

        tracing::info!(
            "[Group:{}] {} [{}] is LIVE{} — downloading",
            self.name,
            pairing.username,
            pairing.site,
            if mobile_multi { " (MOBILE portrait, dual-recording)" } else { "" }
        );
        self.state.lock().recording = true;
        self.emit();

        let token = life.child_token();
        *self.rec_cancel.lock() = Some(token.clone());

        // While an alternative records, watch for the primary coming back
        let watcher = (i > 0 && !mobile_multi).then(|| {
            let (me, primary, token) = (self.clone(), pairings[0].clone(), token.clone());
            tokio::spawn(async move {
                tracing::info!("[Group:{}] Primary-source watcher started", me.name);
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(PRIMARY_WATCH_INTERVAL) => {}
                        _ = token.cancelled() => break,
                    }
                    if me.check(&primary).await == Status::Public {
                        tracing::info!(
                            "[Group:{}] Primary {} [{}] is back ONLINE — switching back from alternative",
                            me.name,
                            primary.username,
                            primary.site
                        );
                        token.cancel();
                        break;
                    }
                }
            })
        });

        let on_landscape = (!parallel.is_empty()).then(|| parallel_stop.clone());
        self.download_from(pairing, &cfg, &token, Some(source), on_landscape).await;

        *self.rec_cancel.lock() = None;
        if let Some(w) = watcher {
            w.abort();
            let _ = w.await;
        }
        self.state.lock().recording = false;
        self.emit();

        if !parallel.is_empty() {
            // Started on the phone but now on the PC: one camera is enough.
            // Also when the group is being stopped.
            let now_mobile = pairing.stream_mobile.load(Ordering::Relaxed);
            if !now_mobile || life.is_cancelled() {
                if !now_mobile {
                    tracing::info!(
                        "[Group:{}] {} [{}] switched from MOBILE to PC — cancelling {} parallel recorder(s), keeping primary",
                        self.name,
                        pairing.username,
                        pairing.site,
                        parallel.len()
                    );
                }
                for (t, _) in &parallel {
                    t.cancel();
                }
            }
            tracing::info!("[Group:{}] Waiting for {} parallel download(s) to finish", self.name, parallel.len());
            for (_, handle) in parallel {
                let _ = handle.await;
            }
        }
    }

    async fn get_stream(&self, p: &Pairing, cfg: &AppConfig, cancel: &CancellationToken) -> Option<StreamSource> {
        let sel = ResolutionSelect { wanted_height: cfg.resolution, pref: cfg.resolution_pref };
        let res = tokio::select! {
            r = AssertUnwindSafe(p.plugin.get_stream(&sel)).catch_unwind() => r,
            _ = cancel.cancelled() => return None,
        };
        match res {
            Ok(Some(s)) if !s.media_url.is_empty() => Some(s),
            Ok(_) => None,
            Err(_) => {
                tracing::error!("[Group:{}] {} [{}] get_stream panicked", self.name, p.username, p.site);
                None
            }
        }
    }

    /// Record one pairing until its stream ends or `token` is cancelled.
    /// Files are numbered `<n>.<ext>` in the pairing's own folder. A stream
    /// that switches between portrait and landscape stays in its file,
    /// which is moved to (or out of) `Mobile/` when it is finished; with
    /// `split_on_orientation_change` the file is closed at the switch
    /// instead. `on_landscape` is cancelled when the stream turns landscape.
    async fn download_from(
        self: &Arc<Self>,
        pairing: &Arc<Pairing>,
        cfg: &AppConfig,
        token: &CancellationToken,
        mut prefetched: Option<StreamSource>,
        on_landscape: Option<CancellationToken>,
    ) -> bool {
        let vr = pairing.is_vr();
        // One slot for everything this pairing records now
        let _slot = match &self.deps.slots {
            None => None,
            Some(slots) => match slots.try_acquire() {
                Some(guard) => Some(guard),
                None => {
                    tracing::info!(
                        "[Group:{}] {} [{}] is live, waiting for a free recording slot",
                        self.name,
                        pairing.username,
                        pairing.site
                    );
                    // The stream found earlier may be gone by then
                    prefetched = None;
                    tokio::select! {
                        guard = slots.acquire() => Some(guard),
                        _ = token.cancelled() => return false,
                    }
                }
            },
        };
        let mut next_orientation: Option<bool> = None;
        let mut any_valid = false;
        let mut all_ok = true;

        loop {
            let source = match prefetched.take() {
                Some(s) => s,
                None => match self.get_stream(pairing, cfg, token).await {
                    Some(s) => s,
                    None => {
                        tracing::warn!("[Group:{}] {} [{}] empty video URL", self.name, pairing.username, pairing.site);
                        return any_valid && all_ok;
                    }
                },
            };

            let mobile = next_orientation.take().unwrap_or(source.portrait) && !vr;
            pairing.stream_mobile.store(mobile, Ordering::Relaxed);
            let orient = Arc::new(Mutex::new(OrientationTrack::new(mobile)));
            let split = cfg.split_on_orientation_change;
            let output = match paths::group_next_path(cfg, &pairing.username, pairing.info.slug, mobile) {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!("[Group:{}] Cannot create output folder: {e}", self.name);
                    return false;
                }
            };
            tracing::info!(
                "[Group:{}] Recording {} [{}] to: {}",
                self.name,
                pairing.username,
                pairing.site,
                output.display()
            );

            let rec_token = token.child_token();
            let files: Arc<Mutex<Vec<PathBuf>>> = Arc::new(Mutex::new(Vec::new()));
            let switched: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
            self.active_files.lock().push(output.clone());
            self.tell(GroupFileEvent::Started, pairing, &output);
            let events: Arc<dyn Fn(RecorderEvent) + Send + Sync> = {
                let (files, switched, rec_token, pairing, me) =
                    (files.clone(), switched.clone(), rec_token.clone(), pairing.clone(), self.clone());
                let (orient, on_landscape) = (orient.clone(), on_landscape.clone());
                Arc::new(move |ev| match ev {
                    RecorderEvent::Started { file } => {
                        {
                            let mut active = me.active_files.lock();
                            if !active.contains(&file) {
                                active.push(file.clone());
                            }
                        }
                        let mut f = files.lock();
                        if !f.contains(&file) {
                            f.push(file);
                        }
                    }
                    RecorderEvent::Resolution { width, height } if width > 100 && height > 100 => {
                        let now_mobile = paths::is_portrait(width, height) && !vr;
                        tracing::info!("[Group:{}] Resolution: {width}x{height} (mobile={now_mobile})", me.name);
                        if orient.lock().set(now_mobile) {
                            pairing.stream_mobile.store(now_mobile, Ordering::Relaxed);
                            if !now_mobile {
                                // Back on the PC camera: one recording is enough
                                if let Some(t) = &on_landscape {
                                    t.cancel();
                                }
                            }
                            if split {
                                *switched.lock() = Some(now_mobile);
                                rec_token.cancel();
                            }
                        }
                    }
                    _ => {}
                })
            };

            let req = RecordRequest {
                source,
                site: pairing.plugin.clone(),
                output: output.clone(),
                vr: cfg.site_vr_defaults.get(pairing.info.slug).cloned().unwrap_or_default(),
                cancel: rec_token.clone(),
                events,
                live: Default::default(),
            };
            let outcome = match AssertUnwindSafe(self.deps.recorder.record(cfg, req)).catch_unwind().await {
                Ok(o) => o,
                Err(_) => RecordOutcome::Failed,
            };
            all_ok &= outcome != RecordOutcome::Failed;

            let mut recorded = std::mem::take(&mut *files.lock());
            if recorded.is_empty() {
                recorded.push(output.clone());
            }
            self.active_files.lock().retain(|f| *f != output && !recorded.contains(f));
            // One file through orientation switches: file it under the
            // orientation it mostly had.
            let mostly_mobile = orient.lock().mostly_mobile();
            let refile = !vr && !split && mostly_mobile != mobile;
            for mut file in recorded {
                if refile {
                    file = paths::move_to_orientation_folder(&file, mostly_mobile);
                }
                self.tell(GroupFileEvent::Stopped, pairing, &file);
                match std::fs::metadata(&file).map(|m| m.len()) {
                    Ok(0) => {
                        let _ = std::fs::remove_file(&file);
                        tracing::warn!("[Group:{}] Removed zero-byte output", self.name);
                    }
                    Ok(len) => {
                        any_valid = true;
                        tracing::info!("[Group:{}] Recording complete: {} ({} bytes)", self.name, file.display(), len);
                        if outcome != RecordOutcome::Failed {
                            self.tell(GroupFileEvent::Completed, pairing, &file);
                        }
                    }
                    Err(_) => {}
                }
            }

            // Continue in the other folder after an orientation switch, or
            // with the next file after a chunk boundary.
            let orientation = switched.lock().take();
            if token.is_cancelled() {
                break;
            }
            if orientation.is_some() || outcome == RecordOutcome::Chunk {
                next_orientation = orientation;
                continue;
            }
            break;
        }
        all_ok && any_valid
    }
}
