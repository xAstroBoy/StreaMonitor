//! The bot manager: owns every bot and cross-register group, persists the
//! model list and implements [`sm_core::control::Control`] for the web
//! server and the GUI (port of src/core/bot_manager.cpp).
//!
//! Locking: `state` (bots and groups) is a plain mutex that is never held
//! across an `.await` and never while a bot or group is being stopped.
//! `snapshot()` reads a separate cache that bots update in place through
//! their change callbacks, so it never waits for a manager operation.

use crate::bot::{Bot, BotCallback, BotDeps, BotEvent, DiskProbe};
use crate::group::{GroupDeps, GroupFile, GroupFileEvent, GroupFileHook, ModelGroup};
use crate::hooks::{Notice, Notifier, Outside, RealOutside};
use crate::limits::{RecordingSlots, SitePacers};
use crate::logging::LogHub;
use crate::paths;
use crate::postproc::{FileJob, PostProcessor};
use crate::rec::{NativeRecorder, Recorder};
use crate::sites::Sites;
use crate::timing::Timings;
use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use sm_core::config::{build_folder_name, parse_gender_word, status_label, AppConfig, ModelConfigStore, SharedConfig};
use sm_core::control::{Control, CtlResult, DiskUsage, ImportResult, ManagerEvent, SiteSummary, Snapshot};
use sm_core::site::SiteContext;
use sm_core::{BotState, CrossRegisterGroup, Gender, ModelConfig, ModelGroupState, PreviewFrame, Status};
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::Duration;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio::time::Instant;

/// Pause between stop and start of a restart.
const RESTART_DELAY: Duration = Duration::from_secs(1);
/// Pause before an auto-removed bot is taken out (lets its task finish).
const DEFERRED_REMOVE_DELAY: Duration = Duration::from_secs(2);
/// Progress-only changes are announced at most this often per bot.
const STATS_EVENT_INTERVAL: Duration = Duration::from_secs(1);
/// Longest wait for recordings to finalise at shutdown.
const SHUTDOWN_JOIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest wait at shutdown for the post-processing queue.
const POSTPROCESS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoveResult {
    pub success: bool,
    pub message: String,
    pub moved_files: usize,
    /// Files left in place because they are being recorded.
    pub skipped_files: usize,
}

impl MoveResult {
    fn new(success: bool, message: impl Into<String>) -> Self {
        Self { success, message: message.into(), moved_files: 0, skipped_files: 0 }
    }

    fn from_counts(c: paths::MoveCounts) -> Self {
        let message = match (c.moved, c.skipped) {
            (0, 0) => "No files to move".to_owned(),
            (0, s) => format!("Nothing moved: {s} file(s) are being recorded"),
            (_, 0) => "Files moved successfully".to_owned(),
            (m, s) => format!("Moved {m} file(s); left {s} that are being recorded"),
        };
        Self { success: c.moved > 0 || c.skipped > 0, message, moved_files: c.moved, skipped_files: c.skipped }
    }
}

/// What the manager is built from. `Default` wires the real sites and
/// recorder; tests swap in scripted ones.
pub struct ManagerOptions {
    pub sites: Sites,
    pub recorder: Arc<dyn Recorder>,
    /// `None`: every bot uses the intervals its site plugin asks for.
    pub timings: Option<Timings>,
    pub disk_probe: DiskProbe,
    pub logs: Arc<LogHub>,
    /// Webhook requests and user commands go through this.
    pub outside: Arc<dyn Outside>,
}

impl Default for ManagerOptions {
    fn default() -> Self {
        Self {
            sites: Sites::from_registry(),
            recorder: Arc::new(NativeRecorder),
            timings: None,
            disk_probe: Arc::new(|p| paths::free_disk_percent(p)),
            logs: LogHub::new(),
            outside: Arc::new(RealOutside::new()),
        }
    }
}

fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

struct BotEntry {
    bot: Arc<Bot>,
    auto_start: bool,
}

#[derive(Default)]
struct MState {
    bots: Vec<BotEntry>,
    xgroups: Vec<CrossRegisterGroup>,
    groups: Vec<Arc<ModelGroup>>,
}

#[derive(Default)]
struct Cache {
    snap: Snapshot,
    /// `Bot::uid` of `snap.bots[i]`.
    uids: Vec<u64>,
}

struct Inner {
    config: Arc<SharedConfig>,
    store: Arc<ModelConfigStore>,
    sites: Sites,
    bot_deps: BotDeps,
    group_deps: GroupDeps,
    ctx: SiteContext,
    logs: Arc<LogHub>,
    state: Mutex<MState>,
    cache: RwLock<Cache>,
    events: broadcast::Sender<ManagerEvent>,
    shutdown: AtomicBool,
    background: Mutex<Vec<JoinHandle<()>>>,
    last_stats_event: Mutex<HashMap<u64, Instant>>,
    pacer: Arc<SitePacers>,
    slots: Arc<RecordingSlots>,
    notifier: Arc<Notifier>,
    postproc: Arc<PostProcessor>,
    /// Status each bot was last seen with, to notice transitions.
    seen_status: Mutex<HashMap<u64, Status>>,
    approvals: Arc<sm_core::approvals::Approvals>,
}

#[derive(Clone)]
pub struct BotManager {
    inner: Arc<Inner>,
}

impl BotManager {
    /// Manager over the real sites and recorder.
    pub fn new(config: Arc<SharedConfig>, store: Arc<ModelConfigStore>, logs: Arc<LogHub>) -> Self {
        Self::with_options(config, store, ManagerOptions { logs, ..ManagerOptions::default() })
    }

    pub fn with_options(config: Arc<SharedConfig>, store: Arc<ModelConfigStore>, opts: ManagerOptions) -> Self {
        let (events, _) = broadcast::channel(1024);
        opts.logs.attach(events.clone());
        store.set_site_aliases(opts.sites.aliases());
        let ctx = SiteContext { config: config.clone() };
        let pacer = SitePacers::new(config.clone());
        let slots = RecordingSlots::new(config.clone());
        let notifier = Notifier::new(config.clone(), opts.outside.clone());
        let postproc = PostProcessor::new(config.clone(), opts.outside);
        let bot_deps = BotDeps {
            config: config.clone(),
            recorder: opts.recorder.clone(),
            timings: opts.timings,
            disk_probe: opts.disk_probe,
            pacer: Some(pacer.clone()),
            slots: Some(slots.clone()),
        };
        // Group recordings notify and are post-processed like a bot's
        let on_file: GroupFileHook = {
            let (notifier, postproc) = (notifier.clone(), postproc.clone());
            Arc::new(move |f: &GroupFile<'_>| {
                let file = f.file.to_string_lossy().into_owned();
                let notice = |event| Notice {
                    event,
                    site: f.site.to_owned(),
                    username: f.username.to_owned(),
                    status: status_label(Status::Public).to_owned(),
                    file: file.clone(),
                    ts: unix_now(),
                };
                match f.event {
                    GroupFileEvent::Started => notifier.send(notice("record_start")),
                    GroupFileEvent::Stopped => notifier.send(notice("record_end")),
                    GroupFileEvent::Completed => postproc.enqueue(FileJob {
                        file: f.file.to_path_buf(),
                        site: f.site.to_owned(),
                        slug: f.slug.to_owned(),
                        username: f.username.to_owned(),
                    }),
                }
            })
        };
        let group_deps = GroupDeps {
            config: config.clone(),
            recorder: opts.recorder,
            sites: opts.sites.clone(),
            ctx: ctx.clone(),
            pacer: Some(pacer.clone()),
            slots: Some(slots.clone()),
            on_file: Some(on_file),
        };
        Self {
            inner: Arc::new(Inner {
                config,
                store,
                sites: opts.sites,
                bot_deps,
                group_deps,
                ctx,
                logs: opts.logs,
                state: Mutex::new(MState::default()),
                cache: RwLock::new(Cache::default()),
                events,
                shutdown: AtomicBool::new(false),
                background: Mutex::new(Vec::new()),
                last_stats_event: Mutex::new(HashMap::new()),
                pacer,
                slots,
                notifier,
                postproc,
                seen_status: Mutex::new(HashMap::new()),
                approvals: Arc::default(),
            }),
        }
    }

    /// The queue that moves and post-processes finished recordings.
    pub fn post_processor(&self) -> &Arc<PostProcessor> {
        &self.inner.postproc
    }
    pub fn recording_slots(&self) -> &Arc<RecordingSlots> {
        &self.inner.slots
    }
    pub fn pacers(&self) -> &Arc<SitePacers> {
        &self.inner.pacer
    }

    fn notify(&self, event: &'static str, state: &BotState, file: &str) {
        self.inner.notifier.send(Notice {
            event,
            site: state.site_name.clone(),
            username: state.username.clone(),
            status: status_label(state.status).to_owned(),
            file: file.to_owned(),
            ts: unix_now(),
        });
    }

    /// The trait object the web server and GUI take.
    pub fn control(&self) -> Arc<dyn Control> {
        Arc::new(self.clone())
    }

    pub fn shared_config(&self) -> &Arc<SharedConfig> {
        &self.inner.config
    }
    pub fn store(&self) -> &Arc<ModelConfigStore> {
        &self.inner.store
    }
    pub fn sites(&self) -> &Sites {
        &self.inner.sites
    }
    pub fn logs(&self) -> &Arc<LogHub> {
        &self.inner.logs
    }
    pub fn available_sites(&self) -> Vec<String> {
        self.inner.sites.names()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<ManagerEvent> {
        self.inner.events.subscribe()
    }

    // ── Events and the snapshot cache ───────────────────────────────

    fn emit(&self, ev: ManagerEvent) {
        if !self.inner.shutdown.load(Ordering::SeqCst) {
            let _ = self.inner.events.send(ev);
        }
    }

    fn bot_callback(&self, uid: u64) -> BotCallback {
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        Arc::new(move |ev, state| {
            if let Some(inner) = weak.upgrade() {
                BotManager { inner }.on_bot_event(uid, ev, state);
            }
        })
    }

    fn on_bot_event(&self, uid: u64, ev: &BotEvent, state: &BotState) {
        {
            let mut cache = self.inner.cache.write();
            if let Some(i) = cache.uids.iter().position(|u| *u == uid) {
                let group_name = std::mem::take(&mut cache.snap.bots[i].group_name);
                cache.snap.bots[i] = state.clone();
                cache.snap.bots[i].group_name = group_name;
            }
        }
        let id = state.id.clone();
        match ev {
            BotEvent::Changed => {
                let before = self.inner.seen_status.lock().insert(uid, state.status);
                if before != Some(state.status) {
                    match state.status {
                        Status::Public => self.notify("online", state, ""),
                        Status::Private => self.notify("private", state, ""),
                        _ => {}
                    }
                }
                self.emit(ManagerEvent::BotChanged { id })
            }
            BotEvent::Stats => {
                let due = {
                    let mut last = self.inner.last_stats_event.lock();
                    let now = Instant::now();
                    match last.get(&uid) {
                        Some(t) if now.duration_since(*t) < STATS_EVENT_INTERVAL => false,
                        _ => {
                            last.insert(uid, now);
                            true
                        }
                    }
                };
                if due {
                    self.emit(ManagerEvent::BotChanged { id });
                }
            }
            BotEvent::RecordingStarted { file } => {
                self.notify("record_start", state, file);
                self.emit(ManagerEvent::RecordingStarted { id, file: file.clone() })
            }
            BotEvent::RecordingStopped { file } => {
                self.notify("record_end", state, file);
                self.emit(ManagerEvent::RecordingStopped { id, file: file.clone() })
            }
            BotEvent::FileCompleted { file } => self.inner.postproc.enqueue(FileJob {
                file: file.into(),
                site: state.site_name.clone(),
                slug: state.site_slug.clone(),
                username: state.username.clone(),
            }),
            BotEvent::ErrorThreshold => self.notify("error", state, ""),
            BotEvent::AutoRemove { reason } => {
                tracing::warn!("Auto-removing {} model [{}] {}", reason, state.site_slug, state.username);
                self.defer_remove_bot(&state.username, &state.site_name);
            }
        }
    }

    fn on_group_event(&self, state: &ModelGroupState) {
        {
            let mut cache = self.inner.cache.write();
            if let Some(gs) = cache.snap.group_states.iter_mut().find(|g| g.group_name == state.group_name) {
                *gs = state.clone();
            }
        }
        self.emit(ManagerEvent::GroupsChanged);
    }

    fn attach_group(&self, group: &Arc<ModelGroup>) {
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        group.set_callback(Some(Arc::new(move |state| {
            if let Some(inner) = weak.upgrade() {
                BotManager { inner }.on_group_event(state);
            }
        })));
    }

    /// Rebuild the snapshot cache from the live objects.
    fn refresh_cache(&self) {
        let st = self.inner.state.lock();
        let mut snap = Snapshot::default();
        let mut uids = Vec::with_capacity(st.bots.len());
        for entry in &st.bots {
            let mut state = entry.bot.get_state();
            state.group_name = self
                .find_group_for_bot(&st, &state.username, entry.bot.site_name())
                .map(|g| g.group_name.clone())
                .unwrap_or_default();
            entry.bot.set_group_name(&state.group_name);
            uids.push(entry.bot.uid());
            snap.bots.push(state);
        }
        snap.groups = st.xgroups.clone();
        snap.group_states = st.groups.iter().map(|g| g.get_state()).collect();
        *self.inner.cache.write() = Cache { snap, uids };
    }

    // ── Lookup ──────────────────────────────────────────────────────

    fn site_matches(bot: &Bot, site: &str) -> bool {
        site.is_empty() || bot.site_name().eq_ignore_ascii_case(site) || bot.site_slug().eq_ignore_ascii_case(site)
    }

    fn find_bot(&self, st: &MState, username: &str, site: &str) -> Option<Arc<Bot>> {
        st.bots.iter().find(|e| e.bot.username() == username && Self::site_matches(&e.bot, site)).map(|e| e.bot.clone())
    }

    fn same_site(&self, a: &str, b: &str) -> bool {
        self.inner.sites.slug_of(a).eq_ignore_ascii_case(&self.inner.sites.slug_of(b))
    }

    fn find_group_for_bot<'a>(&self, st: &'a MState, username: &str, site: &str) -> Option<&'a CrossRegisterGroup> {
        st.xgroups
            .iter()
            .find(|g| g.members.iter().any(|(s, u)| u == username && (site.is_empty() || self.same_site(s, site))))
    }

    fn make_bot(&self, site: &str, username: &str) -> Option<Arc<Bot>> {
        let (info, plugin) = self.inner.sites.create(site, username, &self.inner.ctx)?;
        let bot = Bot::new(info, plugin, self.inner.bot_deps.clone());
        bot.set_callback(Some(self.bot_callback(bot.uid())));
        Some(bot)
    }

    fn make_group(&self, name: &str, members: &[(String, String)]) -> Arc<ModelGroup> {
        let group = ModelGroup::new(name, self.inner.group_deps.clone());
        for (site, user) in members {
            group.add_pairing_stopped(site, user);
        }
        self.attach_group(&group);
        group
    }

    fn spawn_background(&self, fut: impl std::future::Future<Output = ()> + Send + 'static) {
        let mut bg = self.inner.background.lock();
        bg.retain(|h| !h.is_finished());
        bg.push(tokio::spawn(fut));
    }

    // ── Initialisation ──────────────────────────────────────────────

    /// Create the bots and groups for everything in the model list.
    pub fn load_from_config(&self) {
        let models = self.inner.store.get_all();
        tracing::info!("Loading {} models from config", models.len());
        {
            let mut st = self.inner.state.lock();
            for model in &models {
                let Some(bot) = self.make_bot(&model.site, &model.username) else {
                    tracing::warn!("Unknown site '{}' for model '{}', skipping", model.site, model.username);
                    continue;
                };
                if model.gender != Gender::Unknown {
                    bot.set_gender(model.gender);
                }
                if !model.country.is_empty() {
                    bot.set_country(&model.country);
                }
                bot.set_use_proxy(model.use_proxy);
                bot.set_vr_config(model.vr_config.clone());
                st.bots.push(BotEntry { bot, auto_start: model.running });
            }
            tracing::info!("Created {} bots", st.bots.len());

            // Groups are stored per model; rebuild them in file order
            let mut members: Vec<(String, Vec<(String, String)>)> = Vec::new();
            let mut grouped: BTreeSet<(String, String)> = BTreeSet::new();
            for model in models.iter().filter(|m| !m.cross_register_group.is_empty()) {
                let Some(bot) = self.find_bot(&st, &model.username, &model.site) else {
                    tracing::warn!(
                        "Skipping missing group member {} [{}] from group '{}'",
                        model.username,
                        model.site,
                        model.cross_register_group
                    );
                    continue;
                };
                if !grouped.insert((model.username.clone(), bot.site_slug().to_owned())) {
                    tracing::warn!("Skipping duplicate group member {} [{}]", model.username, bot.site_name());
                    continue;
                }
                let member = (bot.site_name().to_owned(), model.username.clone());
                match members.iter_mut().find(|(name, _)| *name == model.cross_register_group) {
                    Some((_, list)) => list.push(member),
                    None => members.push((model.cross_register_group.clone(), vec![member])),
                }
            }
            for (name, list) in members {
                tracing::info!("Rebuilt group '{}' with {} member(s)", name, list.len());
                st.groups.push(self.make_group(&name, &list));
                st.xgroups.push(CrossRegisterGroup { group_name: name, members: list, ..CrossRegisterGroup::default() });
            }
            if !st.xgroups.is_empty() {
                tracing::info!("Rebuilt {} cross-register groups from config", st.xgroups.len());
            }
        }
        self.refresh_cache();
    }

    /// Start the bots that were running when the app was last closed.
    /// Members of a group are driven by the group, not started here.
    pub fn start_all(&self) {
        self.repair_unfinished_recordings();
        let mut started = 0;
        {
            let st = self.inner.state.lock();
            for entry in &st.bots {
                let grouped = self.find_group_for_bot(&st, &entry.bot.username(), entry.bot.site_name()).is_some();
                if entry.auto_start && !grouped && !entry.bot.is_running() {
                    entry.bot.start();
                    started += 1;
                }
            }
        }
        self.refresh_cache();
        tracing::info!("Started {started} bots");
    }

    /// In the background, finish the recordings a crash, a kill or a power
    /// cut left unfinished (they play, but have no index). Files being
    /// recorded are left alone. Runs once per process.
    pub fn repair_unfinished_recordings(&self) {
        static ONCE: std::sync::Once = std::sync::Once::new();
        let me = self.clone();
        ONCE.call_once(move || {
            let dirs = {
                let cfg = me.inner.config.get();
                let mut d = vec![cfg.downloads_dir.clone()];
                d.extend(paths::batch_dirs(&paths::batch_base(&cfg)));
                d
            };
            std::thread::Builder::new()
                .name("repair-unfinished".into())
                .spawn(move || {
                    for dir in dirs {
                        for (file, r) in sm_recorder::repair_unfinished(&dir, &|p| me.is_being_recorded(p)) {
                            match r {
                                Ok(()) => tracing::info!("Finished an interrupted recording: {}", file.display()),
                                Err(e) => tracing::warn!("Could not finish interrupted recording {}: {e}", file.display()),
                            }
                        }
                    }
                })
                .ok();
        });
    }

    /// Start every bot and remember them as running.
    pub fn start_all_bots(&self) {
        let mut started = 0;
        {
            let st = self.inner.state.lock();
            for entry in &st.bots {
                let grouped = self.find_group_for_bot(&st, &entry.bot.username(), entry.bot.site_name()).is_some();
                if !grouped && !entry.bot.is_running() {
                    entry.bot.start();
                    started += 1;
                }
                self.inner.store.update_running(&entry.bot.username(), entry.bot.site_slug(), !grouped);
            }
        }
        self.inner.store.save();
        self.refresh_cache();
        tracing::info!("Started all {started} bots");
    }

    /// Stop every bot and remember them as stopped.
    pub async fn stop_all(&self) {
        let bots: Vec<Arc<Bot>> = self.inner.state.lock().bots.iter().map(|e| e.bot.clone()).collect();
        let running: Vec<&Arc<Bot>> = bots.iter().filter(|b| b.is_running()).collect();
        for bot in &running {
            bot.request_quit();
        }
        for bot in &running {
            bot.stop().await;
        }
        for bot in &bots {
            self.inner.store.update_running(&bot.username(), bot.site_slug(), false);
        }
        self.inner.store.save();
        self.refresh_cache();
        tracing::info!("Stopped all bots");
    }

    /// Stop everything and wait for the recordings to be finalised.
    pub async fn shutdown(&self) {
        if self.inner.shutdown.swap(true, Ordering::SeqCst) {
            return;
        }
        tracing::info!("Shutting down bot manager...");
        for handle in self.inner.background.lock().drain(..) {
            handle.abort();
        }
        let (bots, groups) = {
            let mut st = self.inner.state.lock();
            let bots: Vec<Arc<Bot>> = st.bots.drain(..).map(|e| e.bot).collect();
            let groups: Vec<Arc<ModelGroup>> = st.groups.drain(..).collect();
            (bots, groups)
        };
        for g in &groups {
            g.request_quit();
        }
        for b in &bots {
            b.request_quit();
        }
        let join_all = async {
            for g in &groups {
                g.join().await;
            }
            for b in &bots {
                b.join().await;
            }
        };
        if tokio::time::timeout(SHUTDOWN_JOIN_TIMEOUT, join_all).await.is_err() {
            tracing::warn!("Some recordings did not finish within {}s", SHUTDOWN_JOIN_TIMEOUT.as_secs());
        }
        // The callbacks stayed until here, so the files closed by the
        // shutdown were announced and queued like any other.
        for g in &groups {
            g.set_callback(None);
        }
        for b in &bots {
            b.set_callback(None);
        }
        let waiting = self.inner.postproc.pending();
        if waiting > 0 {
            tracing::info!("Waiting for {waiting} finished recording(s) to be post-processed...");
            if tokio::time::timeout(POSTPROCESS_SHUTDOWN_TIMEOUT, self.inner.postproc.drain()).await.is_err() {
                tracing::warn!(
                    "Post-processing did not finish within {}s; {} recording(s) are left as they are",
                    POSTPROCESS_SHUTDOWN_TIMEOUT.as_secs(),
                    self.inner.postproc.pending()
                );
            }
        }
        tracing::info!("Bot manager shut down");
    }

    // ── Bot management ──────────────────────────────────────────────

    pub fn add_bot(&self, username: &str, site: &str, auto_start: bool) -> Result<(), String> {
        let bot = {
            let mut st = self.inner.state.lock();
            if self.find_bot(&st, username, site).is_some() {
                tracing::warn!("Bot already exists: {} [{}]", username, site);
                return Err(format!("Bot already exists: {username} [{site}]"));
            }
            let Some(bot) = self.make_bot(site, username) else {
                tracing::error!("Unknown site: {}", site);
                return Err(format!("Unknown site: {site}"));
            };
            self.inner.store.add(ModelConfig {
                site: bot.site_name().to_owned(),
                username: username.to_owned(),
                running: auto_start,
                ..ModelConfig::default()
            });
            self.inner.store.save();
            if auto_start {
                bot.start();
            }
            st.bots.push(BotEntry { bot: bot.clone(), auto_start });
            bot
        };
        self.refresh_cache();
        self.emit(ManagerEvent::BotAdded { id: bot.id() });
        Ok(())
    }

    pub async fn remove_bot(&self, username: &str, site: &str) -> bool {
        self.remove_bots(&[(username.to_owned(), site.to_owned())]).await == 1
    }

    /// Remove several bots at once. Groups that lose a member are rebuilt
    /// (and dropped when they become empty).
    pub async fn remove_bots(&self, bots: &[(String, String)]) -> usize {
        if bots.is_empty() {
            return 0;
        }
        let mut removed: Vec<Arc<Bot>> = Vec::new();
        let mut affected: BTreeSet<String> = BTreeSet::new();
        {
            let mut st = self.inner.state.lock();
            for (username, site) in bots {
                let Some(pos) =
                    st.bots.iter().position(|e| e.bot.username() == *username && Self::site_matches(&e.bot, site))
                else {
                    continue;
                };
                let bot = st.bots.remove(pos).bot;
                bot.set_callback(None);
                bot.request_quit();
                let site_name = bot.site_name();
                for group in st.xgroups.iter_mut() {
                    let before = group.members.len();
                    group.members.retain(|(s, u)| !(u == username && self.same_site(s, site_name)));
                    if group.members.len() != before {
                        affected.insert(group.group_name.clone());
                    }
                }
                self.inner.store.remove(username, bot.site_slug());
                removed.push(bot);
            }
            st.xgroups.retain(|g| !g.members.is_empty());
            self.inner.store.save();
        }

        for name in &affected {
            let (old, remaining) = {
                let mut st = self.inner.state.lock();
                let remaining = st.xgroups.iter().find(|g| g.group_name == *name).map(|g| g.members.clone());
                let old = st.groups.iter().position(|g| g.name() == name).map(|i| st.groups.remove(i));
                (old, remaining)
            };
            let was_running = old.as_ref().map(|g| g.is_running()).unwrap_or(false);
            if let Some(old) = old {
                old.stop().await;
            }
            if let Some(members) = remaining {
                let replacement = self.make_group(name, &members);
                if was_running {
                    replacement.start();
                }
                self.inner.state.lock().groups.push(replacement);
            }
        }

        // Wait for the recordings to be finalised
        for bot in &removed {
            bot.join().await;
        }
        self.refresh_cache();
        for bot in &removed {
            self.emit(ManagerEvent::BotRemoved { id: bot.id() });
        }
        if !affected.is_empty() {
            self.emit(ManagerEvent::GroupsChanged);
        }
        removed.len()
    }

    /// Remove a bot a little later, from another task. This is what a bot
    /// uses to remove itself.
    pub fn defer_remove_bot(&self, username: &str, site: &str) {
        let (me, u, s) = (self.clone(), username.to_owned(), site.to_owned());
        self.spawn_background(async move {
            tokio::time::sleep(DEFERRED_REMOVE_DELAY).await;
            if !me.inner.shutdown.load(Ordering::SeqCst) {
                me.remove_bot(&u, &s).await;
                tracing::info!("Auto-removed {} [{}]", u, s);
            }
        });
    }

    pub fn start_bot(&self, username: &str, site: &str) -> bool {
        let Some(bot) = self.find_bot(&self.inner.state.lock(), username, site) else { return false };
        if bot.is_running() {
            return false;
        }
        bot.start();
        // Remember it as running for the next launch
        let user = bot.username();
        self.inner.store.update_running(&user, bot.site_slug(), true);
        self.inner.store.update_status(&user, bot.site_slug(), bot.get_state().status, false);
        self.inner.store.save();
        self.refresh_cache();
        self.emit(ManagerEvent::BotChanged { id: bot.id() });
        true
    }

    pub async fn stop_bot(&self, username: &str, site: &str) -> bool {
        let Some(bot) = self.find_bot(&self.inner.state.lock(), username, site) else { return false };
        if !bot.is_running() {
            return false;
        }
        bot.stop().await;
        let user = bot.username();
        self.inner.store.update_running(&user, bot.site_slug(), false);
        self.inner.store.update_status(&user, bot.site_slug(), bot.get_state().status, false);
        self.inner.store.save();
        true
    }

    /// Stop now, start again a second later.
    pub async fn restart_bot(&self, username: &str, site: &str) -> bool {
        self.stop_bot(username, site).await;
        let (me, u, s) = (self.clone(), username.to_owned(), site.to_owned());
        self.spawn_background(async move {
            tokio::time::sleep(RESTART_DELAY).await;
            if !me.inner.shutdown.load(Ordering::SeqCst) {
                me.start_bot(&u, &s);
            }
        });
        true
    }

    /// Change a bot's username and/or site. The bot is recreated; it keeps
    /// running if it was.
    pub async fn edit_bot(&self, old_username: &str, old_site: &str, new_username: &str, new_site: &str) -> bool {
        let (old_bot, new_bot) = {
            let mut st = self.inner.state.lock();
            let Some(pos) =
                st.bots.iter().position(|e| e.bot.username() == old_username && Self::site_matches(&e.bot, old_site))
            else {
                return false;
            };
            let old = st.bots[pos].bot.clone();
            let site_changed = !new_site.is_empty() && !Self::site_matches(&old, new_site);
            let username_changed = !new_username.is_empty() && new_username != old_username;
            if !site_changed && !username_changed {
                return false;
            }
            let final_user = if username_changed { new_username } else { old_username };
            let final_site = if site_changed { new_site } else { old.site_name() };

            // Create the new bot first: if that fails nothing is lost
            let Some(new_bot) = self.make_bot(final_site, final_user) else { return false };
            let was_running = old.is_running();
            old.set_callback(None);
            old.request_quit();

            self.inner.store.remove(old_username, old.site_slug());
            self.inner.store.add(ModelConfig {
                site: new_bot.site_name().to_owned(),
                username: final_user.to_owned(),
                running: was_running,
                ..ModelConfig::default()
            });
            self.inner.store.save();

            if was_running {
                new_bot.start();
            }
            let entry = BotEntry { bot: new_bot.clone(), auto_start: was_running };
            if site_changed {
                st.bots.remove(pos);
                st.bots.push(entry);
            } else {
                st.bots[pos] = entry;
            }
            (old, new_bot)
        };
        old_bot.join().await;
        self.refresh_cache();
        self.emit(ManagerEvent::BotRemoved { id: old_bot.id() });
        self.emit(ManagerEvent::BotAdded { id: new_bot.id() });
        true
    }

    pub fn set_use_proxy(&self, username: &str, site: &str, use_proxy: bool) -> bool {
        let Some(bot) = self.find_bot(&self.inner.state.lock(), username, site) else { return false };
        bot.set_use_proxy(use_proxy);
        self.inner.store.set_use_proxy(username, bot.site_slug(), use_proxy);
        self.inner.store.save();
        self.refresh_cache();
        self.emit(ManagerEvent::BotChanged { id: bot.id() });
        true
    }

    // ── Files ───────────────────────────────────────────────────────

    /// Move a model's recordings to `<downloads>/../unprocessed/<folder>`,
    /// the newest batch. When that batch already has this model's folder, a
    /// new batch is opened first (older batches shift to `unprocessed 2`, …)
    /// so clips of two moves are never merged together.
    /// Monitoring goes on: a file that is being recorded right now (and
    /// its temp files) stays where it is, so the show is not split.
    pub async fn move_files_to_unprocessed(&self, username: &str, site: &str) -> MoveResult {
        self.move_model_files(username, site, None).await
    }

    /// `batch`: the batch folder to move into; `None` picks one with
    /// [`paths::batch_for_model`].
    async fn move_model_files(&self, username: &str, site: &str, batch: Option<PathBuf>) -> MoveResult {
        let Some(bot) = self.find_bot(&self.inner.state.lock(), username, site) else {
            return MoveResult::new(false, "Bot not found");
        };
        let cfg = self.inner.config.get();
        let slug = bot.site_slug();
        let source = bot.output_folder(&cfg);

        if !source.is_dir() {
            return MoveResult::new(false, "No download folder found");
        }
        if std::fs::read_dir(&source).map(|mut rd| rd.next().is_none()).unwrap_or(true) {
            return MoveResult::new(false, "No files to move");
        }

        let folder_name = build_folder_name(&cfg.folder_format, username, slug);
        let base = paths::batch_base(&cfg);
        let me = self.clone();
        let moved = tokio::task::spawn_blocking(move || -> Result<paths::MoveCounts, String> {
            let skip = |p: &Path| me.is_being_recorded(p);
            if batch.is_none() && !paths::has_movable_file(&source, &skip) {
                // Only the running recording is there: no new batch for nothing
                return Ok(paths::move_folder(&source, &base.join(paths::batch_name(0)).join(&folder_name), &skip));
            }
            let batch = match batch {
                Some(b) => b,
                None => paths::batch_for_model(&base, &folder_name)?,
            };
            Ok(paths::move_folder(&source, &batch.join(&folder_name), &skip))
        })
        .await;

        match moved {
            Ok(Ok(counts)) => MoveResult::from_counts(counts),
            Ok(Err(msg)) => {
                tracing::warn!("Move to unprocessed for {}: {}", username, msg);
                MoveResult::new(false, msg)
            }
            Err(e) => {
                tracing::error!("Error moving files for {}: {}", username, e);
                MoveResult::new(false, format!("Error: {e}"))
            }
        }
    }

    /// Is a bot or a group writing to this file right now? Asked for every
    /// file at the moment it is about to be moved.
    fn is_being_recorded(&self, file: &Path) -> bool {
        let (bots, groups) = {
            let st = self.inner.state.lock();
            (st.bots.iter().map(|e| e.bot.clone()).collect::<Vec<_>>(), st.groups.clone())
        };
        bots.iter().any(|b| paths::belongs_to_recording(file, &b.active_files()))
            || groups.iter().any(|g| paths::belongs_to_recording(file, &g.active_files()))
    }

    /// Move every model's recordings, then every other folder left in the
    /// downloads directory.
    /// Everything goes into one new batch: `unprocessed`, with the older
    /// batches renumbered `unprocessed 2`, `unprocessed 3`, … newest first.
    pub async fn move_all_files_to_unprocessed(&self) -> MoveResult {
        let cfg = self.inner.config.get();
        let mut handled: BTreeSet<String> = BTreeSet::new();
        let (mut moved, mut failed) = (0, 0);
        let mut details = String::new();

        let downloads = cfg.downloads_dir.clone();
        let base = paths::batch_base(&cfg);
        let me = self.clone();
        let opened = tokio::task::spawn_blocking(move || -> Result<Option<PathBuf>, String> {
            if !paths::has_movable_file(&downloads, &|p| me.is_being_recorded(p)) {
                return Ok(None);
            }
            paths::open_new_batch(&base).map(Some)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let batch = match opened {
            Ok(Some(b)) => b,
            Ok(None) => return MoveResult::new(true, "No files to move"),
            Err(msg) => return MoveResult::new(false, msg),
        };

        for st in self.get_all_states() {
            let result = self.move_model_files(&st.username, &st.site_slug, Some(batch.clone())).await;
            if result.success && result.moved_files == 0 {
                // Only the file being recorded is there
                details += &format!("  [{}] {}: {}\n", st.site_slug, st.username, result.message);
            } else if result.success {
                moved += 1;
                details += &format!("  [{}] {}: {}\n", st.site_slug, st.username, result.message);
            } else if result.message != "No download folder found" && result.message != "No files to move" {
                failed += 1;
                details += &format!("  [{}] {}: {}\n", st.site_slug, st.username, result.message);
            }
            handled.insert(build_folder_name(&cfg.folder_format, &st.username, &st.site_slug));
        }

        // Folders that belong to no current bot
        let downloads = cfg.downloads_dir.clone();
        let unprocessed = batch.clone();
        let me = self.clone();
        let orphans = tokio::task::spawn_blocking(move || {
            let mut names = Vec::new();
            if let Ok(rd) = std::fs::read_dir(&downloads) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if !p.is_dir() || handled.contains(&name) || !paths::has_any_file(&p) {
                        continue;
                    }
                    let counts = paths::move_folder(&p, &unprocessed.join(&name), &|f| me.is_being_recorded(f));
                    if counts.moved > 0 {
                        names.push(name);
                    }
                }
            }
            paths::remove_empty_dirs(&downloads, false);
            names
        })
        .await
        .unwrap_or_default();
        for name in orphans {
            moved += 1;
            details += &format!("  {name}: moved (orphan)\n");
        }

        if moved == 0 && failed == 0 {
            paths::remove_empty_dirs(&batch, true);
            return MoveResult::new(true, "No files to move");
        }
        let failed_part = if failed > 0 { format!(", {failed} failed") } else { String::new() };
        let into = batch.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        MoveResult::new(failed == 0, format!("Moved files for {moved} folder(s) into '{into}'{failed_part}\n{details}"))
    }

    // ── Resync ──────────────────────────────────────────────────────

    /// Force a fresh status check by restarting the bot.
    pub async fn resync_bot(&self, username: &str, site: &str) -> String {
        let Some(bot) = self.find_bot(&self.inner.state.lock(), username, site) else {
            return "Bot not found".into();
        };
        let slug = bot.site_slug();
        if bot.get_state().recording {
            tracing::info!("Force stopping {} [{}] for resync...", username, slug);
            self.stop_bot(username, slug).await;
            for _ in 0..15 {
                if !bot.get_state().recording {
                    break;
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            if bot.get_state().recording {
                return "Timeout stopping recording for resync".into();
            }
        } else {
            self.stop_bot(username, slug).await;
            tokio::time::sleep(Duration::from_millis(500)).await;
        }

        tracing::info!("Resyncing {} [{}]...", username, slug);
        self.start_bot(username, slug);
        // Give the first status check a moment
        tokio::time::sleep(Duration::from_secs(2)).await;

        let st = bot.get_state();
        let label = status_label(st.status);
        if st.status == Status::Public {
            format!("Resynced and started download ({label})")
        } else {
            format!("Resynced - status: {label}")
        }
    }

    pub async fn resync_all(&self) -> String {
        let states = self.get_all_states();
        let mut resynced = 0;
        let mut details = String::new();
        for st in &states {
            let result = self.resync_bot(&st.username, &st.site_slug).await;
            details += &format!("  [{}] {}: {}\n", st.site_slug, st.username, result);
            if result.contains("Resynced") {
                resynced += 1;
            }
        }
        format!("Resync complete ({}/{} successful)\n{}", resynced, states.len(), details)
    }

    // ── Queries ─────────────────────────────────────────────────────

    pub fn get_all_states(&self) -> Vec<BotState> {
        self.inner.state.lock().bots.iter().map(|e| e.bot.get_state()).collect()
    }

    pub fn get_bot_state(&self, username: &str, site: &str) -> Option<BotState> {
        self.find_bot(&self.inner.state.lock(), username, site).map(|b| b.get_state())
    }

    pub fn get_bot(&self, username: &str, site: &str) -> Option<Arc<Bot>> {
        self.find_bot(&self.inner.state.lock(), username, site)
    }

    fn bot_by_id(&self, bot_id: &str) -> Option<Arc<Bot>> {
        self.inner.state.lock().bots.iter().find(|e| e.bot.id() == bot_id).map(|e| e.bot.clone())
    }

    pub fn bot_count(&self) -> usize {
        self.inner.state.lock().bots.len()
    }

    pub fn recording_count(&self) -> usize {
        self.get_all_states().iter().filter(|s| s.recording).count()
    }

    pub fn online_count(&self) -> usize {
        self.inner.state.lock().bots.iter().filter(|e| matches!(e.bot.status(), Status::Public | Status::Online)).count()
    }

    /// Write every bot's current status and running flag to config.json.
    pub fn save_config(&self) {
        let bots: Vec<Arc<Bot>> = self.inner.state.lock().bots.iter().map(|e| e.bot.clone()).collect();
        for bot in bots {
            let st = bot.get_state();
            self.inner.store.update_status(&st.username, &st.site_slug, st.status, st.recording);
            self.inner.store.update_running(&st.username, &st.site_slug, bot.is_running());
        }
        self.inner.store.save();
        self.emit(ManagerEvent::ConfigSaved);
    }

    // ── Import from Python StreaMonitor ─────────────────────────────

    /// Import a Python StreaMonitor config.json: an array of
    /// `{"site", "username", "running", "gender", "country"}`.
    pub fn import_from_python_config(&self, json: &str) -> ImportResult {
        let mut result = ImportResult::default();
        let parsed: serde_json::Value = match serde_json::from_str(json) {
            Ok(v) => v,
            Err(e) => {
                result.errors.push(format!("JSON parse error: {e}"));
                return result;
            }
        };
        // Shape check: the Python config.json is a list of model objects
        let Some(entries) = parsed.as_array() else {
            let looks_like_settings = ["downloads_dir", "web_port", "container"].iter().any(|k| parsed.get(k).is_some());
            result.errors.push(if looks_like_settings {
                "This is a settings file (app_config.json), not a model list (config.json)".into()
            } else {
                "Expected a JSON array of models, as in the Python StreaMonitor config.json".into()
            });
            return result;
        };

        for (index, entry) in entries.iter().enumerate() {
            let n = index + 1;
            let Some(obj) = entry.as_object() else {
                result.failed += 1;
                result.errors.push(format!("Entry {n} is not a model object"));
                continue;
            };
            let text = |key: &str| -> Result<&str, String> {
                match obj.get(key) {
                    None | Some(serde_json::Value::Null) => Ok(""),
                    Some(serde_json::Value::String(s)) => Ok(s.trim()),
                    Some(_) => Err(format!("Entry {n}: \"{key}\" must be text")),
                }
            };
            let (site, username) = match (text("site"), text("username")) {
                (Ok(s), Ok(u)) => (s, u),
                (Err(e), _) | (_, Err(e)) => {
                    result.failed += 1;
                    result.errors.push(e);
                    continue;
                }
            };
            let running = match obj.get("running") {
                Some(serde_json::Value::Bool(b)) => *b,
                Some(serde_json::Value::Number(x)) => x.as_i64() != Some(0),
                _ => true,
            };
            if site.is_empty() || username.is_empty() {
                result.failed += 1;
                result.errors.push(format!("Entry {n}: missing site or username"));
                continue;
            }
            let Some(def) = self.inner.sites.find(site) else {
                result.failed += 1;
                result.errors.push(format!("Unknown site: {site} (user: {username})"));
                continue;
            };
            let site_name = def.info.name;
            if self.find_bot(&self.inner.state.lock(), username, site_name).is_some() {
                result.skipped += 1;
                continue;
            }
            if self.add_bot(username, site_name, running).is_err() {
                result.skipped += 1;
                continue;
            }

            let gender = match entry.get("gender") {
                Some(serde_json::Value::String(s)) => parse_gender_word(s),
                Some(v) => v.as_i64().map(|n| Gender::from(n as i32)).unwrap_or(Gender::Unknown),
                None => Gender::Unknown,
            };
            let country = entry.get("country").and_then(|v| v.as_str()).unwrap_or_default();
            if gender != Gender::Unknown || !country.is_empty() {
                self.inner.store.update(username, site_name, |m| {
                    if gender != Gender::Unknown {
                        m.gender = gender;
                    }
                    if !country.is_empty() {
                        m.country = country.to_owned();
                    }
                });
                if let Some(bot) = self.find_bot(&self.inner.state.lock(), username, site_name) {
                    if gender != Gender::Unknown {
                        bot.set_gender(gender);
                    }
                    if !country.is_empty() {
                        bot.set_country(country);
                    }
                }
            }
            result.imported += 1;
        }

        if result.imported > 0 {
            self.save_config();
            self.refresh_cache();
        }
        tracing::info!(
            "Python config import: {} imported, {} skipped, {} failed",
            result.imported,
            result.skipped,
            result.failed
        );
        result
    }

    // ── Cross-register groups ───────────────────────────────────────

    /// Create a group from existing bots, given as (site, username). The
    /// member bots stop monitoring on their own; the group takes over once
    /// it is started.
    pub fn create_cross_register_group(&self, name: &str, members: &[(String, String)]) -> bool {
        if name.is_empty() || members.is_empty() {
            return false;
        }
        {
            let mut st = self.inner.state.lock();
            if st.xgroups.iter().any(|g| g.group_name == name) {
                return false;
            }
            let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
            let mut validated: Vec<(String, String, Arc<Bot>)> = Vec::new();
            for (site, user) in members {
                if site.is_empty() || user.is_empty() {
                    return false;
                }
                let Some(bot) = self.find_bot(&st, user, site) else { return false };
                if !seen.insert((bot.site_slug().to_owned(), user.clone()))
                    || self.find_group_for_bot(&st, user, bot.site_name()).is_some()
                    || self.inner.store.find(user, bot.site_name()).is_none()
                {
                    return false;
                }
                validated.push((bot.site_name().to_owned(), user.clone(), bot));
            }

            for (site, user, bot) in &validated {
                self.inner.store.set_cross_register_group(user, site, name);
                self.inner.store.update_running(user, site, false);
                if let Some(entry) = st.bots.iter_mut().find(|e| e.bot.uid() == bot.uid()) {
                    entry.auto_start = false;
                }
                bot.request_quit();
            }
            let list: Vec<(String, String)> = validated.into_iter().map(|(s, u, _)| (s, u)).collect();
            st.groups.push(self.make_group(name, &list));
            tracing::info!("Saved group '{}' with {} member(s)", name, list.len());
            st.xgroups.push(CrossRegisterGroup { group_name: name.to_owned(), members: list, ..CrossRegisterGroup::default() });
            self.inner.store.save();
        }
        self.refresh_cache();
        self.emit(ManagerEvent::ConfigSaved);
        self.emit(ManagerEvent::GroupsChanged);
        true
    }

    pub async fn remove_cross_register_group(&self, name: &str) -> bool {
        let runtime = {
            let mut st = self.inner.state.lock();
            let Some(pos) = st.xgroups.iter().position(|g| g.group_name == name) else { return false };
            for (site, user) in &st.xgroups[pos].members {
                self.inner.store.set_cross_register_group(user, site, "");
            }
            st.xgroups.remove(pos);
            self.inner.store.save();
            st.groups.iter().position(|g| g.name() == name).map(|i| st.groups.remove(i))
        };
        if let Some(group) = runtime {
            group.set_callback(None);
            group.stop().await;
        }
        self.refresh_cache();
        self.emit(ManagerEvent::GroupsChanged);
        true
    }

    /// Add a model to a group, creating its bot entry when it is new.
    pub async fn add_to_cross_register_group(&self, name: &str, site: &str, username: &str) -> bool {
        if site.is_empty() || username.is_empty() {
            return false;
        }
        let (group, site_name) = {
            let mut st = self.inner.state.lock();
            if !st.xgroups.iter().any(|g| g.group_name == name) {
                return false;
            }
            let bot = match self.find_bot(&st, username, site) {
                Some(b) => b,
                None => {
                    let Some(bot) = self.make_bot(site, username) else {
                        tracing::warn!("Unknown site '{}' for cross-register member '{}'", site, username);
                        return false;
                    };
                    if self.inner.store.find(username, bot.site_name()).is_none() {
                        self.inner.store.add(ModelConfig {
                            site: bot.site_name().to_owned(),
                            username: username.to_owned(),
                            running: false,
                            cross_register_group: name.to_owned(),
                            ..ModelConfig::default()
                        });
                    }
                    st.bots.push(BotEntry { bot: bot.clone(), auto_start: false });
                    tracing::info!("Created bot entry for cross-register member {} [{}]", username, site);
                    bot
                }
            };
            let site_name = bot.site_name().to_owned();
            if self.find_group_for_bot(&st, username, &site_name).is_some() {
                return false; // already in this or another group
            }
            if !self.inner.store.set_cross_register_group(username, &site_name, name)
                || !self.inner.store.update_running(username, &site_name, false)
            {
                self.inner.store.set_cross_register_group(username, &site_name, "");
                tracing::error!("Failed to persist {} [{}] in group '{}'", username, site_name, name);
                return false;
            }
            if let Some(entry) = st.bots.iter_mut().find(|e| e.bot.uid() == bot.uid()) {
                entry.auto_start = false;
            }
            bot.request_quit();
            let Some(xg) = st.xgroups.iter_mut().find(|g| g.group_name == name) else { return false };
            xg.members.push((site_name.clone(), username.to_owned()));
            tracing::info!("Saved group '{}' with {} member(s)", name, xg.members.len());
            self.inner.store.save();
            (st.groups.iter().find(|g| g.name() == name).cloned(), site_name)
        };
        if let Some(group) = group {
            group.add_pairing(&site_name, username).await;
        }
        self.refresh_cache();
        self.emit(ManagerEvent::GroupsChanged);
        true
    }

    pub async fn remove_from_cross_register_group(&self, name: &str, site: &str, username: &str) -> bool {
        let (runtime, member_site, now_empty) = {
            let mut st = self.inner.state.lock();
            let Some(gpos) = st.xgroups.iter().position(|g| g.group_name == name) else { return false };
            let Some(mpos) =
                st.xgroups[gpos].members.iter().position(|(s, u)| u == username && self.same_site(s, site))
            else {
                return false;
            };
            let (member_site, member_user) = st.xgroups[gpos].members.remove(mpos);
            self.inner.store.set_cross_register_group(&member_user, &member_site, "");
            let now_empty = st.xgroups[gpos].members.is_empty();
            let rpos = st.groups.iter().position(|g| g.name() == name);
            let runtime = if now_empty {
                st.xgroups.remove(gpos);
                rpos.map(|i| st.groups.remove(i))
            } else {
                rpos.map(|i| st.groups[i].clone())
            };
            self.inner.store.save();
            (runtime, member_site, now_empty)
        };
        if let Some(group) = runtime {
            if now_empty {
                group.set_callback(None);
                group.stop().await;
            } else {
                group.remove_pairing(&member_site, username).await;
            }
        }
        self.refresh_cache();
        self.emit(ManagerEvent::GroupsChanged);
        true
    }

    /// Make member `index` the preferred source of its group.
    pub async fn set_primary_pairing(&self, name: &str, index: usize) -> bool {
        let group = {
            let mut st = self.inner.state.lock();
            let Some(xg) = st.xgroups.iter_mut().find(|g| g.group_name == name) else { return false };
            if index == 0 || index >= xg.members.len() {
                return false;
            }
            let member = xg.members.remove(index);
            xg.members.insert(0, member);
            self.inner.store.save();
            st.groups.iter().find(|g| g.name() == name).cloned()
        };
        if let Some(group) = group {
            group.set_primary_pairing(index).await;
        }
        self.refresh_cache();
        self.emit(ManagerEvent::GroupsChanged);
        true
    }

    pub fn get_cross_register_groups(&self) -> Vec<CrossRegisterGroup> {
        self.inner.state.lock().xgroups.clone()
    }

    pub fn get_group_for_bot(&self, username: &str, site: &str) -> Option<CrossRegisterGroup> {
        let st = self.inner.state.lock();
        self.find_group_for_bot(&st, username, site).cloned()
    }

    pub fn start_group(&self, name: &str) -> bool {
        let Some(group) = self.inner.state.lock().groups.iter().find(|g| g.name() == name).cloned() else {
            return false;
        };
        if group.is_running() {
            return false;
        }
        group.start();
        self.refresh_cache();
        self.emit(ManagerEvent::GroupsChanged);
        group.is_running()
    }

    pub async fn stop_group(&self, name: &str) -> bool {
        let Some(group) = self.inner.state.lock().groups.iter().find(|g| g.name() == name).cloned() else {
            return false;
        };
        if !group.is_running() {
            return false;
        }
        group.stop().await;
        true
    }

    pub fn start_all_groups(&self) {
        let groups: Vec<Arc<ModelGroup>> = self.inner.state.lock().groups.clone();
        for g in groups.iter().filter(|g| !g.is_running() && g.pairing_count() > 0) {
            g.start();
        }
        self.refresh_cache();
    }

    pub async fn stop_all_groups(&self) {
        let groups: Vec<Arc<ModelGroup>> = self.inner.state.lock().groups.clone();
        for g in groups.iter().filter(|g| g.is_running()) {
            g.request_quit();
        }
        for g in &groups {
            g.stop().await;
        }
    }

    pub fn get_all_group_states(&self) -> Vec<ModelGroupState> {
        self.inner.state.lock().groups.iter().map(|g| g.get_state()).collect()
    }

    // ── Disk usage ──────────────────────────────────────────────────

    pub async fn get_disk_usage(&self) -> DiskUsage {
        let dir = self.inner.config.read().downloads_dir.clone();
        tokio::task::spawn_blocking(move || {
            let (total_bytes, free_bytes) = paths::disk_space(&dir).unwrap_or((0, 0));
            let (download_dir_bytes, file_count) = paths::dir_usage(&dir);
            DiskUsage { total_bytes, free_bytes, download_dir_bytes, file_count }
        })
        .await
        .unwrap_or_default()
    }

    // ── Settings ────────────────────────────────────────────────────

    /// Replace the settings and save them to `app_config.json`. The config
    /// directory itself cannot be changed at run time.
    pub fn set_app_config(&self, mut cfg: AppConfig) -> Result<(), String> {
        cfg.config_dir = self.inner.config.read().config_dir.clone();
        cfg.recording_mode = cfg.recording_mode.clamp(0, 2);
        cfg.chunk_size_mb = cfg.chunk_size_mb.clamp(50, 10000);
        cfg.chunk_duration_min = cfg.chunk_duration_min.clamp(1, 1440);
        let path = cfg.app_config_path();
        self.inner.logs.set_level(&cfg.log_level);
        self.inner.config.update(|c| *c = cfg.clone());
        self.inner.slots.limit_changed();
        cfg.save_to_file(&path).map_err(|e| format!("Failed to save {}: {e}", path.display()))?;
        self.emit(ManagerEvent::ConfigSaved);
        Ok(())
    }
}

fn ok_or(done: bool, err: &str) -> CtlResult {
    if done {
        Ok(())
    } else {
        Err(err.to_owned())
    }
}

#[async_trait]
impl Control for BotManager {
    fn snapshot(&self) -> Snapshot {
        self.inner.cache.read().snap.clone()
    }

    fn subscribe(&self) -> broadcast::Receiver<ManagerEvent> {
        self.inner.events.subscribe()
    }

    fn sites(&self) -> Vec<SiteSummary> {
        self.inner.sites.summaries()
    }

    async fn add_bot(&self, username: &str, site: &str, auto_start: bool) -> CtlResult {
        BotManager::add_bot(self, username, site, auto_start)
    }

    async fn remove_bot(&self, username: &str, site: &str) -> CtlResult {
        ok_or(BotManager::remove_bot(self, username, site).await, "Bot not found")
    }

    async fn start_bot(&self, username: &str, site: &str) -> CtlResult {
        ok_or(BotManager::start_bot(self, username, site), "Bot not found or already running")
    }

    async fn stop_bot(&self, username: &str, site: &str) -> CtlResult {
        ok_or(BotManager::stop_bot(self, username, site).await, "Bot not found or not running")
    }

    async fn restart_bot(&self, username: &str, site: &str) -> CtlResult {
        if self.get_bot(username, site).is_none() {
            return Err("Bot not found".into());
        }
        BotManager::restart_bot(self, username, site).await;
        Ok(())
    }

    async fn resync_bot(&self, username: &str, site: &str) -> CtlResult<String> {
        match BotManager::resync_bot(self, username, site).await {
            msg if msg.starts_with("Resynced") => Ok(msg),
            msg => Err(msg),
        }
    }

    async fn edit_bot(&self, old_user: &str, old_site: &str, new_user: &str, new_site: &str) -> CtlResult {
        ok_or(
            BotManager::edit_bot(self, old_user, old_site, new_user, new_site).await,
            "Bot not found, nothing changed or unknown site",
        )
    }

    async fn set_use_proxy(&self, username: &str, site: &str, use_proxy: bool) -> CtlResult {
        ok_or(BotManager::set_use_proxy(self, username, site, use_proxy), "Bot not found")
    }

    async fn move_to_unprocessed(&self, username: Option<&str>, site: Option<&str>) -> CtlResult<String> {
        let result = match username {
            Some(user) => self.move_files_to_unprocessed(user, site.unwrap_or("")).await,
            None => self.move_all_files_to_unprocessed().await,
        };
        if result.success {
            Ok(result.message)
        } else {
            Err(result.message)
        }
    }

    async fn start_all(&self) -> CtlResult {
        self.start_all_bots();
        self.start_all_groups();
        Ok(())
    }

    async fn stop_all(&self) -> CtlResult {
        BotManager::stop_all(self).await;
        Ok(())
    }

    async fn resync_all(&self) -> CtlResult<String> {
        Ok(BotManager::resync_all(self).await)
    }

    async fn create_group(&self, name: &str, members: Vec<(String, String)>) -> CtlResult {
        ok_or(
            self.create_cross_register_group(name, &members),
            "Group not created: the name is taken, a member is unknown or already in a group",
        )
    }

    async fn remove_group(&self, name: &str) -> CtlResult {
        ok_or(self.remove_cross_register_group(name).await, "Group not found")
    }

    async fn add_to_group(&self, name: &str, site: &str, username: &str) -> CtlResult {
        ok_or(
            self.add_to_cross_register_group(name, site, username).await,
            "Not added: unknown group or site, or the model is already in a group",
        )
    }

    async fn remove_from_group(&self, name: &str, site: &str, username: &str) -> CtlResult {
        ok_or(self.remove_from_cross_register_group(name, site, username).await, "Group or member not found")
    }

    async fn set_primary_pairing(&self, name: &str, idx: usize) -> CtlResult {
        ok_or(BotManager::set_primary_pairing(self, name, idx).await, "Group not found or index out of range")
    }

    async fn start_group(&self, name: &str) -> CtlResult {
        ok_or(BotManager::start_group(self, name), "Group not found, empty or already running")
    }

    async fn stop_group(&self, name: &str) -> CtlResult {
        ok_or(BotManager::stop_group(self, name).await, "Group not found or not running")
    }

    fn config(&self) -> AppConfig {
        self.inner.config.get()
    }

    async fn set_config(&self, cfg: AppConfig) -> CtlResult {
        self.set_app_config(cfg)
    }

    fn approvals(&self) -> Option<Arc<sm_core::approvals::Approvals>> {
        Some(Arc::clone(&self.inner.approvals))
    }

    async fn import_python_config(&self, json: &str) -> CtlResult<ImportResult> {
        Ok(self.import_from_python_config(json))
    }

    async fn disk_usage(&self) -> DiskUsage {
        self.get_disk_usage().await
    }

    fn preview(&self, bot_id: &str, since_version: u64) -> Option<PreviewFrame> {
        self.bot_by_id(bot_id)?.consume_preview(since_version)
    }

    async fn wait_preview(&self, bot_id: &str, since_version: u64, timeout_ms: u64) -> Option<PreviewFrame> {
        self.bot_by_id(bot_id)?.wait_preview(since_version, Duration::from_millis(timeout_ms)).await
    }

    fn live_view(&self, bot_id: &str) -> sm_core::recorder::LiveViewGuard {
        self.bot_by_id(bot_id).map(|b| b.live_view()).unwrap_or_default()
    }

    async fn wait_live_frame(&self, bot_id: &str, since_version: u64, timeout_ms: u64) -> Option<PreviewFrame> {
        self.bot_by_id(bot_id)?.wait_live_frame(since_version, Duration::from_millis(timeout_ms)).await
    }

    fn live_audio(&self, bot_id: &str) -> Option<tokio::sync::broadcast::Receiver<sm_core::recorder::LiveAudio>> {
        Some(self.bot_by_id(bot_id)?.live_audio())
    }

    fn recent_logs(&self, max: usize) -> Vec<ManagerEvent> {
        self.inner.logs.recent(max)
    }

    async fn shutdown(&self) {
        self.save_config();
        BotManager::shutdown(self).await;
    }
}
