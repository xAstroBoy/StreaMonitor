//! Application state, refresh logic, action dispatch and the window chrome
//! (top bar, status bar, toasts, tray handling).

use crate::audio::AudioPlayer;
use crate::bridge::Bridge;
use crate::prefs::{self, Prefs, WindowGeom};
use crate::selftest::SelfTest;
use crate::settings::SettingsState;
use crate::textures::{LiveView, Thumbs};
use crate::tray::{Tray, TrayCmd};
use crate::{theme, util, GuiOptions};
use eframe::egui::{self, Color32, Key, RichText, Ui, ViewportCommand};
use sm_core::config::AppConfig;
use sm_core::control::{Control, SiteSummary, Snapshot};
use sm_core::{BotState, Status};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Identifies a bot for control calls. `site` is the site slug.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct BotRef {
    pub id: String,
    pub username: String,
    pub site: String,
}
impl BotRef {
    pub fn of(b: &BotState) -> Self {
        Self { id: b.id.clone(), username: b.username.clone(), site: b.site_slug.clone() }
    }
}

/// Everything the UI can ask for. Menus and buttons only produce actions;
/// `App::dispatch` is the single place that turns them into `Control`
/// calls or UI state changes.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    Start(BotRef),
    Stop(BotRef),
    Restart(BotRef),
    Resync(BotRef),
    SetProxy(BotRef, bool),
    /// Ask for confirmation first.
    AskRemove(Vec<BotRef>),
    Remove(Vec<BotRef>),
    OpenSite(String),
    CopyUrl(String),
    OpenFolder(BotRef),
    /// `None` = every model.
    MoveUnprocessed(Option<BotRef>),
    EditDialog(BotRef),
    Edit { old: BotRef, new_user: String, new_site: String },
    Details(String),
    LivePreview(String),
    AddDialog,
    Add { usernames: Vec<String>, site: String, auto_start: bool },
    StartAll,
    StopAll,
    ResyncAll,
    Many(Vec<Action>),
    CreateGroupDialog(Vec<BotRef>),
    CreateGroup { name: String, members: Vec<(String, String)> },
    RemoveGroup(String),
    AddToGroup { name: String, bot: BotRef },
    RemoveFromGroup { name: String, site: String, username: String },
    SetPrimary { name: String, idx: usize },
    StartGroup(String),
    StopGroup(String),
    SaveConfig(Box<AppConfig>),
    ImportPython(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum StatusFilter {
    All,
    Live,
    Recording,
    Private,
    Offline,
    Error,
    Paused,
}
impl StatusFilter {
    pub const ALL: [StatusFilter; 7] =
        [Self::All, Self::Live, Self::Recording, Self::Private, Self::Offline, Self::Error, Self::Paused];
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Live => "Live",
            Self::Recording => "Recording",
            Self::Private => "Private",
            Self::Offline => "Offline",
            Self::Error => "Errors",
            Self::Paused => "Paused",
        }
    }
    pub fn color(self) -> Color32 {
        match self {
            Self::All => theme::accent(),
            Self::Live => theme::green(),
            Self::Recording => theme::red(),
            Self::Private => theme::purple(),
            Self::Offline => theme::grey(),
            Self::Error => theme::orange(),
            Self::Paused => theme::text_faint(),
        }
    }
    pub fn matches(self, b: &BotState) -> bool {
        match self {
            Self::All => true,
            Self::Live => matches!(b.status, Status::Public | Status::Online),
            Self::Recording => b.recording,
            Self::Private => matches!(b.status, Status::Private | Status::Restricted),
            Self::Offline => matches!(b.status, Status::Offline | Status::LongOffline),
            Self::Error => {
                matches!(b.status, Status::Error | Status::ConnectionError | Status::RateLimit | Status::Cloudflare)
            }
            Self::Paused => !b.running || b.status == Status::NotRunning,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum SortKey {
    /// Recording, live, private, errors, offline, paused; then by name.
    Smart,
    Name,
    Site,
    Group,
    Resolution,
    Size,
    Speed,
    Uptime,
    Files,
    Since,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
pub enum ViewMode {
    Table,
    Grid,
}

#[derive(Default, Clone, Copy)]
pub struct Counts {
    pub by_filter: [usize; 7],
    pub total_bytes: u64,
}

/// Cached view of the monitor, rebuilt only when something changed.
#[derive(Default)]
pub struct Model {
    pub snap: Snapshot,
    pub sites: Vec<SiteSummary>,
    pub colors: HashMap<String, Color32>,
    pub index: HashMap<String, usize>,
    /// Indices into `snap.bots` after filter and sort.
    pub rows: Vec<usize>,
    pub counts: Counts,
    pub now_ms: i64,
}
impl Model {
    pub fn bot(&self, id: &str) -> Option<&BotState> {
        self.index.get(id).map(|&i| &self.snap.bots[i])
    }
    pub fn color(&self, b: &BotState) -> Color32 {
        self.colors.get(&b.site_slug).copied().unwrap_or_else(|| theme::hash_color(&b.site_slug))
    }
    pub fn site_color(&self, slug: &str) -> Color32 {
        self.colors.get(slug).copied().unwrap_or_else(|| theme::hash_color(slug))
    }
}

pub fn status_rank(b: &BotState) -> u8 {
    if b.recording {
        return 0;
    }
    match b.status {
        Status::Public | Status::Online => 1,
        Status::Private | Status::Restricted => 2,
        Status::Error | Status::ConnectionError | Status::RateLimit | Status::Cloudflare => 3,
        Status::Unknown => 4,
        Status::Offline => 5,
        Status::LongOffline => 6,
        Status::NotExist | Status::Deleted => 7,
        Status::NotRunning => 8,
    }
}

pub struct AddDialog {
    pub usernames: String,
    pub site: String,
    pub site_filter: String,
    pub auto_start: bool,
    pub focus: bool,
}

pub struct EditDialog {
    pub old: BotRef,
    pub username: String,
    pub site: String,
    pub site_filter: String,
}

pub struct GroupDialog {
    pub name: String,
    pub members: Vec<BotRef>,
}

#[derive(Default)]
pub struct LogView {
    pub levels: [bool; 5],
    pub filter: String,
    pub autoscroll: bool,
    /// Absolute line numbers (index + dropped) that pass the filter.
    pub filtered: Vec<u64>,
    pub seen_generation: u64,
    pub seen_filter: (String, [bool; 5]),
}

#[derive(Default)]
pub struct GroupsUi {
    pub new_name: String,
    pub add_user: String,
    pub add_site: String,
}

/// Rolling UI cost, in milliseconds per frame.
pub struct FrameStats {
    pub samples: Vec<f32>,
    pub last_ms: f32,
    pub frames: u64,
}
impl FrameStats {
    pub fn push(&mut self, ms: f32) {
        self.last_ms = ms;
        self.frames += 1;
        if self.samples.len() >= 600 {
            self.samples.remove(0);
        }
        self.samples.push(ms);
    }
}

pub struct App {
    pub bridge: Arc<Bridge>,
    pub opts: GuiOptions,
    pub cfg: AppConfig,
    pub model: Model,

    pub view: ViewMode,
    pub filter: StatusFilter,
    pub site_filter: Option<String>,
    pub search: String,
    pub sort: (SortKey, bool),
    pub rows_dirty: bool,
    pub last_refresh: Instant,

    pub selection: HashSet<String>,
    pub anchor: Option<String>,
    pub focus: Option<String>,
    pub show_detail: bool,
    pub show_log: bool,
    pub show_groups: bool,
    pub show_disk: bool,
    pub show_about: bool,
    pub settings: Option<SettingsState>,
    pub add: Option<AddDialog>,
    pub edit: Option<EditDialog>,
    pub group_dialog: Option<GroupDialog>,
    pub confirm_remove: Option<Vec<BotRef>>,
    pub log_view: LogView,
    pub groups_ui: GroupsUi,

    pub live_window: bool,
    pub live: Option<LiveView>,
    pub audio: Option<AudioPlayer>,
    pub muted: bool,
    pub volume: f32,
    pub thumbs: Thumbs,
    pub tile_w: f32,
    /// Light theme instead of the dark one.
    pub light: bool,
    pub incognito: bool,

    pub tray: Option<Tray>,
    pub hidden: bool,
    pub closing: Option<Instant>,
    pub focus_search: bool,
    /// Scroll offsets forced by the self-test (table, grid).
    pub force_scroll: Option<f32>,
    pub stats: FrameStats,
    pub selftest: Option<SelfTest>,
    /// `Some` in self-test mode: things that would leave the app (open a
    /// browser or folder, write the clipboard or the autostart key) are
    /// recorded here instead of being done.
    pub dry_effects: Option<Vec<String>>,
    pub last_tray_status: Instant,

    /// `gui_prefs.json`; `None` = preferences are not persisted.
    pub prefs_path: Option<PathBuf>,
    /// What the file currently holds.
    pub prefs_saved: Prefs,
    /// A preferences file existed and was applied at startup.
    pub prefs_restored: bool,
    pub prefs_checked: Instant,
    /// Sequence number of the newest state handed to a writer, and of the
    /// newest one that reached the file.
    pub prefs_seq: u64,
    pub prefs_written: Arc<parking_lot::Mutex<u64>>,
    /// Last known placement of the (not minimized, not hidden) window.
    pub window_geom: Option<WindowGeom>,
    /// Column widths to start the table with (from the preferences).
    pub col_init: Vec<f32>,
    /// Column widths as last drawn.
    pub col_widths: Vec<f32>,
    /// Bots that were recording at the last snapshot.
    pub was_recording: HashSet<String>,
    pub last_sweep: Instant,
    /// `StreaMonitor.exe.new` copied next to the program: restart into it.
    pub update: sm_update::Watch,
    pub update_started: bool,
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        ctl: Arc<dyn Control>,
        rt: tokio::runtime::Handle,
        opts: GuiOptions,
        start_hidden: bool,
    ) -> Self {
        Self::build(&cc.egui_ctx, ctl, rt, opts, start_hidden)
    }

    /// Needs only an egui context, so tests can run the app without a window.
    pub fn build(
        ctx: &egui::Context,
        ctl: Arc<dyn Control>,
        rt: tokio::runtime::Handle,
        opts: GuiOptions,
        start_hidden: bool,
    ) -> Self {
        theme::apply(ctx);
        let bridge = Bridge::new(ctl, rt, ctx.clone());
        let cfg = bridge.ctl.config();
        // Browser-extension sign-in requests are approved in this window.
        if let Some(a) = bridge.ctl.approvals() {
            let c = ctx.clone();
            a.set_waker(move || c.request_repaint());
            a.set_ui(true);
        }
        let tray = if opts.tray {
            match Tray::new(ctx) {
                Ok(t) => Some(t),
                Err(e) => {
                    bridge.toast(format!("Tray icon unavailable: {e}"), true);
                    None
                }
            }
        } else {
            None
        };
        let incognito = cfg.incognito_mode;
        let selftest = opts.selftest.clone().map(SelfTest::new);
        let dry_run = opts.dry_run || selftest.is_some();

        let data_dir = opts.data_dir_for(&cfg);
        let prefs_path = data_dir.as_ref().map(|d| d.join(prefs::FILE_NAME));
        let prefs_restored = prefs_path.as_ref().is_some_and(|p| p.is_file());
        let p = prefs_path.as_ref().map(|p| Prefs::load(p)).unwrap_or_default();
        theme::set_theme(ctx, p.light_theme);
        let fetcher: Arc<dyn crate::ImageFetcher> = match &opts.images {
            Some(f) => Arc::clone(f),
            None if dry_run => Arc::new(crate::fetch::NoFetcher),
            None => Arc::new(crate::fetch::HttpFetcher::new()),
        };
        let thumbs = Thumbs::new(fetcher, data_dir.map(|d| d.join("cache").join("thumbs")), opts.site_preview_refresh);

        let mut app = Self {
            bridge,
            opts,
            cfg,
            model: Model::default(),
            view: p.view,
            filter: if incognito { StatusFilter::Error } else { p.filter },
            site_filter: p.site_filter.clone(),
            search: String::new(),
            sort: (p.sort, p.sort_ascending),
            rows_dirty: true,
            last_refresh: Instant::now(),
            selection: HashSet::new(),
            anchor: None,
            focus: None,
            show_detail: p.show_detail,
            show_log: p.show_log,
            show_groups: false,
            show_disk: false,
            show_about: false,
            settings: None,
            add: None,
            edit: None,
            group_dialog: None,
            confirm_remove: None,
            log_view: LogView { levels: p.log_levels, autoscroll: true, ..Default::default() },
            groups_ui: GroupsUi::default(),
            live_window: false,
            live: None,
            audio: None,
            muted: p.muted,
            volume: p.volume,
            thumbs,
            tile_w: p.tile_w,
            light: p.light_theme,
            incognito,
            tray,
            hidden: start_hidden,
            closing: None,
            focus_search: false,
            force_scroll: None,
            stats: FrameStats { samples: Vec::with_capacity(600), last_ms: 0.0, frames: 0 },
            dry_effects: dry_run.then(Vec::new),
            selftest,
            last_tray_status: Instant::now() - Duration::from_secs(60),
            prefs_path,
            prefs_restored,
            prefs_checked: Instant::now(),
            prefs_seq: 0,
            prefs_written: Arc::new(parking_lot::Mutex::new(0)),
            window_geom: p.window,
            col_init: p.col_widths.clone(),
            col_widths: p.col_widths.clone(),
            was_recording: HashSet::new(),
            last_sweep: Instant::now(),
            prefs_saved: p,
            update: if dry_run {
                sm_update::Watch::default()
            } else {
                let c = ctx.clone();
                sm_update::Watch::start(move || c.request_repaint())
            },
            update_started: false,
        };
        app.sync_autostart();
        app.refresh(true);
        // A remembered site filter may name a site that no longer exists.
        if let Some(s) = &app.site_filter {
            if !app.model.sites.iter().any(|x| &x.slug == s) {
                app.site_filter = None;
                app.rows_dirty = true;
            }
        }
        app
    }

    // ── Preferences ─────────────────────────────────────────────────

    /// The preferences as they stand now.
    pub fn collect_prefs(&self) -> Prefs {
        Prefs {
            view: self.view,
            tile_w: self.tile_w.round(),
            volume: (self.volume * 100.0).round() / 100.0,
            muted: self.muted,
            sort: self.sort.0,
            sort_ascending: self.sort.1,
            // Incognito forces its own filter; keep the user's.
            filter: if self.incognito { self.prefs_saved.filter } else { self.filter },
            site_filter: self.site_filter.clone(),
            show_detail: self.show_detail,
            show_log: self.show_log,
            log_levels: self.log_view.levels,
            col_widths: self.col_widths.iter().map(|w| w.round()).collect(),
            window: self.window_geom,
            light_theme: self.light,
        }
    }

    /// Switch between the dark and the light theme.
    pub fn set_light(&mut self, ctx: &egui::Context, on: bool) {
        self.light = on;
        theme::set_theme(ctx, on);
        // Site colors are adjusted to the background: recompute them.
        self.refresh(true);
    }

    /// Write the preferences if they changed. `wait` writes on the calling
    /// thread (used on exit); otherwise the write happens off-thread.
    pub fn save_prefs(&mut self, wait: bool) {
        let Some(path) = self.prefs_path.clone() else { return };
        let p = self.collect_prefs();
        if p == self.prefs_saved {
            return;
        }
        self.prefs_saved = p.clone();
        self.prefs_seq += 1;
        let seq = self.prefs_seq;
        let written = Arc::clone(&self.prefs_written);
        let b = Arc::clone(&self.bridge);
        let write = move || {
            // One writer at a time, and never an older state over a newer one.
            let mut last = written.lock();
            if seq <= *last {
                return;
            }
            match p.save(&path) {
                Ok(()) => *last = seq,
                Err(e) => b.toast(format!("Could not save {}: {e}", path.display()), true),
            }
        };
        if wait {
            write();
        } else {
            self.bridge.rt.spawn_blocking(write);
        }
    }

    /// Remember where the window is, unless it is hidden or minimized.
    fn track_window(&mut self, ctx: &egui::Context) {
        if self.hidden {
            return;
        }
        let (inner, outer, maximized, minimized, fullscreen, scale) = ctx.input(|i| {
            let v = i.viewport();
            (v.inner_rect, v.outer_rect, v.maximized, v.minimized, v.fullscreen, v.native_pixels_per_point)
        });
        let Some(inner) = inner else { return };
        if minimized == Some(true) || fullscreen == Some(true) || inner.width() < 300.0 || inner.height() < 200.0 {
            return;
        }
        let prev = self.window_geom.unwrap_or_default();
        self.window_geom = Some(if maximized == Some(true) {
            // Keep the normal placement for when it is restored.
            WindowGeom { maximized: true, ..prev }
        } else {
            WindowGeom {
                x: outer.map(|r| r.min.x.round()).or(prev.x),
                y: outer.map(|r| r.min.y.round()).or(prev.y),
                w: inner.width().round(),
                h: inner.height().round(),
                maximized: false,
                scale: scale.unwrap_or(prev.scale),
            }
        });
    }

    // ── State refresh ───────────────────────────────────────────────

    /// Take a new snapshot if the manager reported changes (or once a
    /// second, for byte counters and clocks), then re-filter if needed.
    pub fn refresh(&mut self, force: bool) {
        if self.bridge.config_dirty.swap(false, Ordering::Relaxed) {
            self.cfg = self.bridge.ctl.config();
            if let Some(s) = &mut self.settings {
                s.rebase(self.cfg.clone());
            }
            self.sync_autostart();
        }
        let dirty = self.bridge.dirty.swap(false, Ordering::Relaxed);
        if force || dirty || self.last_refresh.elapsed() >= Duration::from_secs(1) {
            self.last_refresh = Instant::now();
            self.model.snap = self.bridge.ctl.snapshot();
            self.model.now_ms = chrono::Utc::now().timestamp_millis();
            if self.model.sites.is_empty() || force {
                self.model.sites = self.bridge.ctl.sites();
                self.model.colors.clear();
                for s in &self.model.sites {
                    let c = theme::site_color(s.color);
                    self.model.colors.insert(s.slug.clone(), c);
                    self.model.colors.insert(s.name.clone(), c);
                }
            }
            self.model.index.clear();
            let mut counts = Counts::default();
            for (i, b) in self.model.snap.bots.iter().enumerate() {
                self.model.index.insert(b.id.clone(), i);
                for (k, f) in StatusFilter::ALL.iter().enumerate() {
                    if f.matches(b) {
                        counts.by_filter[k] += 1;
                    }
                }
                counts.total_bytes += b.total_bytes;
            }
            self.model.counts = counts;
            self.cache_last_frames();
            // Forget selections of bots that no longer exist.
            if !self.selection.is_empty() {
                let index = &self.model.index;
                self.selection.retain(|id| index.contains_key(id));
            }
            self.rows_dirty = true;
        }
        if self.rows_dirty {
            self.rows_dirty = false;
            self.rebuild_rows();
        }
    }

    /// Keep the last frame of every recording on disk, so the grid can
    /// show it once the model is offline (and after a restart): right when
    /// a recording ends, and round-robin while recordings run.
    fn cache_last_frames(&mut self) {
        if self.incognito {
            // Incognito keeps no pictures around.
            self.was_recording.clear();
            return;
        }
        let bots = &self.model.snap.bots;
        let recording = |b: &&BotState| b.recording && b.preview_version > 0;
        // Only allocate when the set of recording bots changed.
        let n = bots.iter().filter(recording).count();
        let same = n == self.was_recording.len() && bots.iter().filter(recording).all(|b| self.was_recording.contains(&b.id));
        if !same {
            let now: HashSet<String> = bots.iter().filter(recording).map(|b| b.id.clone()).collect();
            for id in self.was_recording.difference(&now) {
                if self.model.index.contains_key(id) {
                    self.thumbs.save_frame(&self.bridge, id);
                }
            }
            self.was_recording = now;
        }
        if self.last_sweep.elapsed() >= Duration::from_secs(1) {
            self.last_sweep = Instant::now();
            self.thumbs.sweep(&self.bridge, bots.iter().filter(recording).map(|b| b.id.as_str()));
        }
    }

    fn rebuild_rows(&mut self) {
        let needle = self.search.trim().to_lowercase();
        let bots = &self.model.snap.bots;
        let mut rows: Vec<usize> = (0..bots.len())
            .filter(|&i| {
                let b = &bots[i];
                if !self.filter.matches(b) {
                    return false;
                }
                if let Some(site) = &self.site_filter {
                    if &b.site_slug != site {
                        return false;
                    }
                }
                if !needle.is_empty() {
                    let hit = b.username.to_lowercase().contains(&needle)
                        || b.site_name.to_lowercase().contains(&needle)
                        || b.group_name.to_lowercase().contains(&needle);
                    if !hit {
                        return false;
                    }
                }
                true
            })
            .collect();
        let (key, asc) = self.sort;
        match key {
            SortKey::Smart => rows.sort_by_cached_key(|&i| (status_rank(&bots[i]), bots[i].username.to_lowercase())),
            SortKey::Name => rows.sort_by_cached_key(|&i| bots[i].username.to_lowercase()),
            SortKey::Site => rows.sort_by_cached_key(|&i| (bots[i].site_name.to_lowercase(), bots[i].username.to_lowercase())),
            SortKey::Group => rows.sort_by_cached_key(|&i| (bots[i].group_name.is_empty(), bots[i].group_name.to_lowercase())),
            SortKey::Resolution => rows.sort_by_key(|&i| std::cmp::Reverse(bots[i].recording_stats.recording_height)),
            SortKey::Size => rows.sort_by_key(|&i| std::cmp::Reverse(bots[i].total_bytes)),
            SortKey::Speed => rows.sort_by(|&a, &b| {
                bots[b].recording_stats.current_speed.total_cmp(&bots[a].recording_stats.current_speed)
            }),
            SortKey::Uptime => rows.sort_by_key(|&i| std::cmp::Reverse(bots[i].recording_stats.duration_sec)),
            SortKey::Files => rows.sort_by_key(|&i| std::cmp::Reverse(bots[i].file_count)),
            SortKey::Since => rows.sort_by_key(|&i| std::cmp::Reverse(bots[i].last_status_change_ms)),
        }
        if !asc {
            rows.reverse();
        }
        self.model.rows = rows;
    }

    /// Make the registry match `auto_start_on_login`.
    fn sync_autostart(&mut self) {
        if self.dry_effects.is_some() {
            return;
        }
        let registered = crate::tray::autostart_enabled();
        // An entry left by another build (e.g. the old C++ exe, or a copy in
        // another folder) is taken over so login starts *this* exe.
        let stale = registered && self.cfg.auto_start_on_login && !crate::tray::autostart_is_current();
        if registered != self.cfg.auto_start_on_login || stale {
            if let Err(e) = crate::tray::set_autostart(crate::tray::AUTOSTART_VALUE, self.cfg.auto_start_on_login) {
                if cfg!(windows) {
                    self.bridge.toast(format!("Autostart: {e}"), true);
                }
            }
        }
        if let Some(s) = &mut self.settings {
            s.autostart_registered = crate::tray::autostart_enabled();
        }
    }

    // ── Actions ─────────────────────────────────────────────────────

    pub fn dispatch(&mut self, action: Action) {
        let b = Arc::clone(&self.bridge);
        match action {
            Action::Start(r) => b.act(format!("Start {}", r.username), move |c| async move {
                c.start_bot(&r.username, &r.site).await.map(|_| String::new())
            }),
            Action::Stop(r) => b.act(format!("Stop {}", r.username), move |c| async move {
                c.stop_bot(&r.username, &r.site).await.map(|_| String::new())
            }),
            Action::Restart(r) => b.act(format!("Restart {}", r.username), move |c| async move {
                c.restart_bot(&r.username, &r.site).await.map(|_| String::new())
            }),
            Action::Resync(r) => b.act(format!("Resync {}", r.username), move |c| async move {
                c.resync_bot(&r.username, &r.site).await
            }),
            Action::SetProxy(r, on) => b.act(format!("Proxy {}", r.username), move |c| async move {
                c.set_use_proxy(&r.username, &r.site, on).await.map(|_| String::new())
            }),
            Action::AskRemove(list) => {
                if !list.is_empty() {
                    self.confirm_remove = Some(list);
                }
            }
            Action::Remove(list) => {
                for r in &list {
                    self.selection.remove(&r.id);
                    if self.focus.as_deref() == Some(r.id.as_str()) {
                        self.focus = None;
                    }
                }
                b.act("Remove", move |c| async move {
                    let mut errors = Vec::new();
                    for r in &list {
                        if let Err(e) = c.remove_bot(&r.username, &r.site).await {
                            errors.push(format!("{}: {e}", r.username));
                        }
                    }
                    if errors.is_empty() {
                        Ok(format!("Removed {} model(s)", list.len()))
                    } else {
                        Err(errors.join("; "))
                    }
                });
            }
            Action::OpenSite(url) => {
                if let Some(fx) = &mut self.dry_effects {
                    // The self-test must not launch browsers.
                    fx.push(format!("open {url}"));
                } else if !url.is_empty() {
                    let bb = Arc::clone(&b);
                    b.rt.spawn_blocking(move || {
                        if let Err(e) = open::that_detached(&url) {
                            bb.toast(format!("Could not open {url}: {e}"), true);
                        }
                    });
                }
            }
            Action::CopyUrl(url) => {
                if let Some(fx) = &mut self.dry_effects {
                    fx.push(format!("copy {url}"));
                } else {
                    self.bridge.ctx.copy_text(url);
                }
                self.bridge.toast("URL copied", false);
            }
            Action::OpenFolder(r) => {
                let dir = util::model_folder(&self.cfg.downloads_dir, &self.cfg.folder_format, &r.username, &r.site);
                if let Some(fx) = &mut self.dry_effects {
                    fx.push(format!("open {}", dir.display()));
                    return;
                }
                let root = self.cfg.downloads_dir.clone();
                let bb = Arc::clone(&b);
                b.rt.spawn_blocking(move || {
                    // Fall back to the downloads root when nothing was recorded yet.
                    let target = if dir.is_dir() { dir } else { root };
                    if let Err(e) = open::that_detached(&target) {
                        bb.toast(format!("Could not open {}: {e}", target.display()), true);
                    }
                });
            }
            Action::MoveUnprocessed(r) => b.act("Move to unprocessed", move |c| async move {
                match &r {
                    Some(r) => c.move_to_unprocessed(Some(&r.username), Some(&r.site)).await,
                    None => c.move_to_unprocessed(None, None).await,
                }
            }),
            Action::EditDialog(r) => {
                self.edit = Some(EditDialog {
                    username: r.username.clone(),
                    site: r.site.clone(),
                    site_filter: String::new(),
                    old: r,
                });
            }
            Action::Edit { old, new_user, new_site } => {
                b.act(format!("Edit {}", old.username), move |c| async move {
                    c.edit_bot(&old.username, &old.site, &new_user, &new_site).await.map(|_| String::new())
                })
            }
            Action::Details(id) => {
                self.focus = Some(id);
                self.show_detail = true;
            }
            Action::LivePreview(id) => {
                self.focus = Some(id);
                self.live_window = true;
            }
            Action::AddDialog => {
                let site = self
                    .add
                    .as_ref()
                    .map(|a| a.site.clone())
                    .or_else(|| self.site_filter.clone())
                    .or_else(|| self.model.sites.first().map(|s| s.slug.clone()))
                    .unwrap_or_default();
                self.add = Some(AddDialog {
                    usernames: String::new(),
                    site,
                    site_filter: String::new(),
                    auto_start: true,
                    focus: true,
                });
            }
            Action::Add { usernames, site, auto_start } => b.act("Add model", move |c| async move {
                let mut errors = Vec::new();
                let mut added = 0;
                for u in &usernames {
                    match c.add_bot(u, &site, auto_start).await {
                        Ok(()) => added += 1,
                        Err(e) => errors.push(format!("{u}: {e}")),
                    }
                }
                if errors.is_empty() {
                    Ok(format!("Added {added} model(s)"))
                } else {
                    Err(errors.join("; "))
                }
            }),
            Action::StartAll => b.act("Start all", |c| async move { c.start_all().await.map(|_| "Starting all models".into()) }),
            Action::StopAll => b.act("Stop all", |c| async move { c.stop_all().await.map(|_| "Stopping all models".into()) }),
            Action::ResyncAll => b.act("Resync all", |c| async move { c.resync_all().await }),
            Action::Many(list) => {
                for a in list {
                    self.dispatch(a);
                }
            }
            Action::CreateGroupDialog(members) => {
                let name = members.first().map(|m| m.username.clone()).unwrap_or_default();
                self.group_dialog = Some(GroupDialog { name, members });
            }
            Action::CreateGroup { name, members } => b.act("Create group", move |c| async move {
                c.create_group(&name, members).await.map(|_| format!("Group \"{name}\" created"))
            }),
            Action::RemoveGroup(name) => b.act("Remove group", move |c| async move {
                c.remove_group(&name).await.map(|_| String::new())
            }),
            Action::AddToGroup { name, bot } => b.act("Add to group", move |c| async move {
                c.add_to_group(&name, &bot.site, &bot.username).await.map(|_| String::new())
            }),
            Action::RemoveFromGroup { name, site, username } => b.act("Remove from group", move |c| async move {
                c.remove_from_group(&name, &site, &username).await.map(|_| String::new())
            }),
            Action::SetPrimary { name, idx } => b.act("Set primary", move |c| async move {
                c.set_primary_pairing(&name, idx).await.map(|_| String::new())
            }),
            Action::StartGroup(name) => b.act("Start group", move |c| async move {
                c.start_group(&name).await.map(|_| String::new())
            }),
            Action::StopGroup(name) => b.act("Stop group", move |c| async move {
                c.stop_group(&name).await.map(|_| String::new())
            }),
            Action::SaveConfig(cfg) => b.act("Save settings", move |c| async move {
                c.set_config(*cfg).await.map(|_| "Settings saved".into())
            }),
            Action::ImportPython(json) => b.act("Import", move |c| async move {
                let r = c.import_python_config(&json).await?;
                let mut msg = format!("Imported {}, skipped {}, failed {}", r.imported, r.skipped, r.failed);
                if let Some(e) = r.errors.first() {
                    msg.push_str(&format!(" ({e})"));
                }
                Ok(msg)
            }),
        }
    }

    pub fn selected_refs(&self) -> Vec<BotRef> {
        // Keep table order so bulk actions run top to bottom.
        self.model
            .rows
            .iter()
            .map(|&i| &self.model.snap.bots[i])
            .filter(|b| self.selection.contains(&b.id))
            .map(BotRef::of)
            .collect()
    }

    pub fn set_filter(&mut self, f: StatusFilter) {
        if self.filter != f {
            self.filter = f;
            self.rows_dirty = true;
        }
    }

    pub fn set_incognito(&mut self, on: bool, persist: bool) {
        self.incognito = on;
        self.set_filter(if on { StatusFilter::Error } else { StatusFilter::All });
        if on {
            self.thumbs.clear();
            self.live = None;
            self.audio = None;
            self.live_window = false;
        }
        if persist && self.cfg.incognito_mode != on {
            let mut cfg = self.cfg.clone();
            cfg.incognito_mode = on;
            self.dispatch(Action::SaveConfig(Box::new(cfg)));
        }
    }

    // ── Window / tray ───────────────────────────────────────────────

    pub fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_none() {
            return;
        }
        self.hidden = true;
        // Stop the things nobody can see or hear.
        self.live = None;
        self.audio = None;
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
    }

    pub fn show_from_tray(&mut self, ctx: &egui::Context) {
        self.hidden = false;
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        self.bridge.dirty.store(true, Ordering::Relaxed);
        ctx.request_repaint();
    }

    pub fn on_tray(&mut self, cmd: TrayCmd, ctx: &egui::Context) {
        match cmd {
            TrayCmd::Toggle => {
                if self.hidden {
                    self.show_from_tray(ctx)
                } else {
                    self.hide_to_tray(ctx)
                }
            }
            TrayCmd::Show => self.show_from_tray(ctx),
            TrayCmd::StartAll => self.dispatch(Action::StartAll),
            TrayCmd::StopAll => self.dispatch(Action::StopAll),
            TrayCmd::Exit => self.begin_close(ctx),
        }
    }

    /// Start an orderly exit: shut the monitor down, then close the window.
    pub fn begin_close(&mut self, ctx: &egui::Context) {
        if self.closing.is_some() {
            return;
        }
        self.closing = Some(Instant::now());
        if let Some(a) = self.bridge.ctl.approvals() {
            a.set_ui(false);
        }
        self.track_window(ctx);
        self.save_prefs(true);
        self.live = None;
        self.audio = None;
        if self.opts.shutdown_on_exit {
            let b = Arc::clone(&self.bridge);
            self.bridge.rt.spawn(async move {
                b.ctl.shutdown().await;
                b.shutdown_done.store(true, Ordering::Release);
                b.ctx.send_viewport_cmd(ViewportCommand::Close);
                b.ctx.request_repaint();
            });
        } else {
            self.bridge.shutdown_done.store(true, Ordering::Release);
            ctx.send_viewport_cmd(ViewportCommand::Close);
        }
    }

    /// Runs every pass, also while the window is hidden in the tray.
    pub fn housekeeping(&mut self, ctx: &egui::Context) {
        // Window close button / Alt+F4.
        if ctx.input(|i| i.viewport().close_requested()) && !self.bridge.shutdown_done.load(Ordering::Acquire) {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            self.begin_close(ctx);
        }
        if let Some(t) = self.closing {
            // Never hang on exit: give shutdown 15 s.
            if t.elapsed() > Duration::from_secs(15) && !self.bridge.shutdown_done.swap(true, Ordering::AcqRel) {
                ctx.send_viewport_cmd(ViewportCommand::Close);
            }
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        // Preferences: follow the window, write changes a moment later.
        if self.closing.is_none() {
            self.track_window(ctx);
            if self.prefs_path.is_some() && self.prefs_checked.elapsed() >= Duration::from_millis(1500) {
                self.prefs_checked = Instant::now();
                self.save_prefs(false);
            }
        }

        let mut cmds = Vec::new();
        if let Some(tray) = &self.tray {
            while let Some(c) = tray.poll() {
                cmds.push(c);
            }
        }
        for c in cmds {
            self.on_tray(c, ctx);
        }

        // A new build was copied next to the program: stop the recordings in
        // order, swap and start again (a few seconds of recording are lost).
        if self.update.ready() && !self.update_started && self.closing.is_none() {
            self.update_started = true;
            match sm_update::restart_into_new() {
                Ok(()) => {
                    self.bridge.toast("New build found: restarting StreaMonitor".to_owned(), false);
                    self.begin_close(ctx);
                }
                Err(e) => self.bridge.toast(format!("Update not applied: {e}"), true),
            }
        }

        // A sign-in request needs the window: bring it back from the tray.
        if self.hidden && self.closing.is_none() && self.bridge.ctl.approvals().is_some_and(|a| !a.pending().is_empty()) {
            self.show_from_tray(ctx);
        }

        // Minimize button → tray.
        if !self.hidden
            && self.tray.is_some()
            && self.cfg.minimize_to_tray
            && ctx.input(|i| i.viewport().minimized) == Some(true)
        {
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
            self.hide_to_tray(ctx);
        }

        if self.tray.is_some() && self.last_tray_status.elapsed() > Duration::from_secs(2) {
            self.last_tray_status = Instant::now();
            if self.hidden {
                // The table is not refreshed while hidden; keep counts current.
                self.refresh(false);
                ctx.request_repaint_after(Duration::from_secs(2));
            }
            let c = &self.model.counts.by_filter;
            let text = format!("{} models · {} live · {} recording · {} errors", c[0], c[1], c[2], c[5]);
            if let Some(tray) = &mut self.tray {
                tray.set_status(&text);
            }
        }
    }

    // ── Chrome ──────────────────────────────────────────────────────

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let typing = ctx.egui_wants_keyboard_input();
        let (mut add, mut log, mut settings, mut disk, mut find, mut all, mut del, mut esc) =
            (false, false, false, false, false, false, false, false);
        ctx.input_mut(|i| {
            add = i.consume_key(egui::Modifiers::COMMAND, Key::N);
            log = i.consume_key(egui::Modifiers::COMMAND, Key::L);
            settings = i.consume_key(egui::Modifiers::COMMAND, Key::Comma);
            disk = i.consume_key(egui::Modifiers::COMMAND, Key::D);
            find = i.consume_key(egui::Modifiers::COMMAND, Key::F);
            if !typing {
                all = i.consume_key(egui::Modifiers::COMMAND, Key::A);
                del = i.key_pressed(Key::Delete);
                esc = i.key_pressed(Key::Escape);
            }
        });
        if add {
            self.dispatch(Action::AddDialog);
        }
        if log {
            self.show_log = !self.show_log;
        }
        if settings {
            self.toggle_settings();
        }
        if disk {
            self.show_disk = !self.show_disk;
        }
        if find {
            self.focus_search = true;
        }
        if all {
            self.selection = self.model.rows.iter().map(|&i| self.model.snap.bots[i].id.clone()).collect();
        }
        if del && !self.selection.is_empty() {
            let refs = self.selected_refs();
            self.dispatch(Action::AskRemove(refs));
        }
        if esc && !self.selection.is_empty() {
            self.selection.clear();
        }
    }

    pub fn toggle_settings(&mut self) {
        if self.settings.is_some() {
            self.settings = None;
        } else {
            self.settings = Some(SettingsState::new(self.cfg.clone()));
        }
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        let mut actions = Vec::new();
        // Shorter labels, then fewer buttons, as the window gets narrower.
        let width = ui.available_width();
        let compact = width < 1500.0;
        let narrow = width < 1180.0;
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("StreaMonitor").size(17.0).strong().color(theme::strong()));
            ui.add_space(10.0);
            if ui.add(theme::accent_button("+ Add model")).on_hover_text("Ctrl+N").clicked() {
                actions.push(Action::AddDialog);
            }
            if ui.button(if compact { "▶" } else { "▶ Start all" }).on_hover_text("Start all models").clicked() {
                actions.push(Action::StartAll);
            }
            if ui.button(if compact { "⏹" } else { "⏹ Stop all" }).on_hover_text("Stop all models").clicked() {
                actions.push(Action::StopAll);
            }
            let resync = ui.button(if compact { "⟳" } else { "⟳ Resync" }).on_hover_text("Re-check the status of every model now");
            if resync.clicked() {
                actions.push(Action::ResyncAll);
            }
            let to_unprocessed = ui
                .button(if compact { "📦" } else { "📦 To unprocessed" })
                .on_hover_text("Move every finished recording into a new 'unprocessed' batch\n(older batches become 'unprocessed 2', 'unprocessed 3', …)");
            if to_unprocessed.clicked() {
                actions.push(Action::MoveUnprocessed(None));
            }
            #[cfg(test)]
            let left_end = to_unprocessed.rect.right();

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("☰", |ui| {
                    if narrow {
                        // The toggles that do not fit in a narrow bar.
                        if ui.selectable_label(self.show_detail, "Details panel").clicked() {
                            self.show_detail = !self.show_detail;
                            ui.close();
                        }
                        if ui.selectable_label(self.show_log, "Log panel        Ctrl+L").clicked() {
                            self.show_log = !self.show_log;
                            ui.close();
                        }
                        if ui.selectable_label(self.incognito, "Incognito").clicked() {
                            let on = !self.incognito;
                            self.set_incognito(on, true);
                            ui.close();
                        }
                        ui.separator();
                    }
                    if ui.button("Settings…        Ctrl+,").clicked() {
                        self.toggle_settings();
                        ui.close();
                    }
                    if ui.button("Cross-register groups…").clicked() {
                        self.show_groups = true;
                        ui.close();
                    }
                    if ui.button("Disk usage…      Ctrl+D").clicked() {
                        self.show_disk = true;
                        ui.close();
                    }
                    if ui.button("Move all recordings to unprocessed").clicked() {
                        actions.push(Action::MoveUnprocessed(None));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(if self.light { "Dark theme" } else { "Light theme" }).clicked() {
                        let ctx = ui.ctx().clone();
                        self.set_light(&ctx, !self.light);
                        ui.close();
                    }
                    if self.tray.is_some() && ui.button("Hide to tray").clicked() {
                        let ctx = ui.ctx().clone();
                        self.hide_to_tray(&ctx);
                        ui.close();
                    }
                    if ui.button("About").clicked() {
                        self.show_about = true;
                        ui.close();
                    }
                    if ui.button("Exit").clicked() {
                        let ctx = ui.ctx().clone();
                        self.begin_close(&ctx);
                        ui.close();
                    }
                });
                if ui.selectable_label(self.settings.is_some(), "⚙").on_hover_text("Settings (Ctrl+,)").clicked() {
                    self.toggle_settings();
                }
                if !narrow {
                    if ui.selectable_label(self.show_log, "Log").on_hover_text("Log panel (Ctrl+L)").clicked() {
                        self.show_log = !self.show_log;
                    }
                    if ui.selectable_label(self.show_detail, "Details").on_hover_text("Details side panel").clicked() {
                        self.show_detail = !self.show_detail;
                    }
                    if ui
                        .selectable_label(self.incognito, "Incognito")
                        .on_hover_text("Hide previews and show only models with errors")
                        .clicked()
                    {
                        let on = !self.incognito;
                        self.set_incognito(on, true);
                    }
                    ui.add_space(6.0);
                }

                // Site filter.
                let current = self
                    .site_filter
                    .as_ref()
                    .and_then(|s| self.model.sites.iter().find(|x| &x.slug == s))
                    .map(|s| s.name.clone())
                    .unwrap_or_else(|| "All sites".into());
                egui::ComboBox::from_id_salt("site_filter").selected_text(current).width(if narrow { 96.0 } else { 130.0 }).height(420.0).show_ui(ui, |ui| {
                    if ui.selectable_label(self.site_filter.is_none(), "All sites").clicked() {
                        self.site_filter = None;
                        self.rows_dirty = true;
                    }
                    for s in &self.model.sites {
                        let sel = self.site_filter.as_deref() == Some(s.slug.as_str());
                        let text = RichText::new(&s.name).color(theme::site_color(s.color));
                        if ui.selectable_label(sel, text).clicked() {
                            self.site_filter = Some(s.slug.clone());
                            self.rows_dirty = true;
                        }
                    }
                });

                // The view switch (and the tile size in grid view) still has
                // to fit to the left of the search box.
                let reserve = if self.view == ViewMode::Grid { 236.0 } else { 150.0 };
                let search_w = (ui.available_width() - reserve).clamp(90.0, 230.0);
                let search = ui.add(
                    egui::TextEdit::singleline(&mut self.search)
                        .hint_text(if search_w < 200.0 { "🔍 Search" } else { "🔍 Search model, site, group" })
                        .desired_width(search_w),
                );
                if search.changed() {
                    self.rows_dirty = true;
                }
                if std::mem::take(&mut self.focus_search) {
                    search.request_focus();
                }

                ui.add_space(6.0);
                if self.view == ViewMode::Grid {
                    ui.add(egui::DragValue::new(&mut self.tile_w).range(160.0..=520.0).speed(2.0).suffix(" px"))
                        .on_hover_text("Tile size (drag)");
                }
                if ui.selectable_label(self.view == ViewMode::Grid, "Grid").clicked() {
                    self.view = ViewMode::Grid;
                }
                let table = ui.selectable_label(self.view == ViewMode::Table, "Table");
                if table.clicked() {
                    self.view = ViewMode::Table;
                }
                // Space left between the two halves of the bar (negative = overlap).
                #[cfg(test)]
                ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("probe_topbar_slack"), table.rect.left() - left_end));
            });
        });

        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            for (k, f) in StatusFilter::ALL.iter().enumerate() {
                let n = self.model.counts.by_filter[k];
                if theme::filter_pill(ui, f.label(), n, f.color(), self.filter == *f).clicked() {
                    self.set_filter(*f);
                }
            }
            if self.model.rows.len() != self.model.snap.bots.len() {
                ui.add_space(8.0);
                ui.label(theme::dim(format!("{} shown", self.model.rows.len())));
            }

            if !self.selection.is_empty() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let refs = self.selected_refs();
                    if ui.small_button("✖").on_hover_text("Clear selection (Esc)").clicked() {
                        self.selection.clear();
                    }
                    if ui.add(theme::danger_button("Remove")).clicked() {
                        actions.push(Action::AskRemove(refs.clone()));
                    }
                    if ui.button("Group…").on_hover_text("Create a cross-register group from the selection").clicked() {
                        actions.push(Action::CreateGroupDialog(refs.clone()));
                    }
                    ui.menu_button("Proxy", |ui| {
                        if ui.button("Use proxy").clicked() {
                            actions.push(Action::Many(refs.iter().cloned().map(|r| Action::SetProxy(r, true)).collect()));
                            ui.close();
                        }
                        if ui.button("Direct connection").clicked() {
                            actions.push(Action::Many(refs.iter().cloned().map(|r| Action::SetProxy(r, false)).collect()));
                            ui.close();
                        }
                    });
                    if ui.button("Resync").clicked() {
                        actions.push(Action::Many(refs.iter().cloned().map(Action::Resync).collect()));
                    }
                    if ui.button("Restart").clicked() {
                        actions.push(Action::Many(refs.iter().cloned().map(Action::Restart).collect()));
                    }
                    if ui.button("Stop").clicked() {
                        actions.push(Action::Many(refs.iter().cloned().map(Action::Stop).collect()));
                    }
                    if ui.button("Start").clicked() {
                        actions.push(Action::Many(refs.iter().cloned().map(Action::Start).collect()));
                    }
                    ui.label(RichText::new(format!("{} selected", refs.len())).color(theme::accent()));
                });
            }
        });
        ui.add_space(6.0);
        for a in actions {
            self.dispatch(a);
        }
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        self.bridge.refresh_disk(Duration::from_secs(60));
        ui.horizontal(|ui| {
            let c = &self.model.counts.by_filter;
            ui.label(theme::dim(format!("{} models", c[0])));
            ui.label(RichText::new(format!("● {} live", c[1])).color(theme::green()));
            ui.label(RichText::new(format!("● {} recording", c[2])).color(theme::red()));
            if c[5] > 0 {
                ui.label(RichText::new(format!("● {} errors", c[5])).color(theme::orange()));
            }
            ui.separator();
            ui.label(theme::dim(format!("Recorded {}", util::fmt_bytes(self.model.counts.total_bytes))));
            if let Some((du, _)) = self.bridge.disk.lock().as_ref() {
                if du.total_bytes > 0 {
                    let free_pct = du.free_bytes as f64 * 100.0 / du.total_bytes as f64;
                    let low = free_pct < self.cfg.min_free_disk_percent as f64 * 2.0;
                    let text = format!("Disk free {} ({free_pct:.0}%)", util::fmt_bytes(du.free_bytes));
                    let r = ui.add(
                        egui::Label::new(RichText::new(text).color(if low { theme::orange() } else { theme::text_dim() }))
                            .sense(egui::Sense::click()),
                    );
                    if r.on_hover_text("Open disk usage").clicked() {
                        self.show_disk = true;
                    }
                }
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.cfg.debug || self.dry_effects.is_some() {
                    ui.label(theme::dim(format!("ui {:.1} ms · {} tex", self.stats.last_ms, self.thumbs.len())).small());
                }
                if self.cfg.web_enabled {
                    let url = format!(
                        "http://{}:{}",
                        if self.cfg.web_host == "0.0.0.0" { "localhost" } else { &self.cfg.web_host },
                        self.cfg.web_port
                    );
                    if ui.link(theme::dim(format!("Web UI :{}", self.cfg.web_port)).small()).clicked() {
                        self.dispatch(Action::OpenSite(url));
                    }
                }
                if self.bridge.busy.load(Ordering::Relaxed) > 0 {
                    ui.spinner();
                }
            });
        });
    }

    fn toasts(&mut self, ctx: &egui::Context) {
        let mut toasts = self.bridge.toasts.lock();
        toasts.retain(|t| t.at.elapsed() < Duration::from_secs(if t.error { 9 } else { 4 }));
        if toasts.is_empty() {
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(500));
        let mut dismiss = None;
        egui::Area::new(egui::Id::new("toasts"))
            .anchor(egui::Align2::RIGHT_BOTTOM, [-16.0, -40.0])
            .order(egui::Order::Foreground)
            .interactable(true)
            .show(ctx, |ui| {
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Max), |ui| {
                    for (i, t) in toasts.iter().enumerate().rev() {
                        let color = if t.error { theme::red() } else { theme::green() };
                        let r = egui::Frame::new()
                            .fill(theme::surface_hi())
                            .stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.6)))
                            .corner_radius(egui::CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(12, 8))
                            .show(ui, |ui| {
                                ui.set_max_width(420.0);
                                let mut job = egui::text::LayoutJob::default();
                                let font = egui::FontId::proportional(13.5);
                                job.append(
                                    if t.error { "✖  " } else { "✔  " },
                                    0.0,
                                    egui::TextFormat { font_id: font.clone(), color, ..Default::default() },
                                );
                                job.append(&t.text, 0.0, egui::TextFormat { font_id: font, color: theme::text(), ..Default::default() });
                                ui.add(egui::Label::new(job).wrap());
                            })
                            .response;
                        if r.interact(egui::Sense::click()).clicked() {
                            dismiss = Some(i);
                        }
                    }
                });
            });
        if let Some(i) = dismiss {
            toasts.remove(i);
        }
    }

    /// A browser extension asks for a web session: the user answers here.
    /// One request at a time; clicking beside the popup answers nothing.
    fn approval_popup(&mut self, ctx: &egui::Context) {
        use sm_core::approvals::Decision;
        let Some(approvals) = self.bridge.ctl.approvals() else { return };
        let waiting = approvals.pending();
        let Some(req) = waiting.first() else { return };
        // the request times out when the extension stops asking
        ctx.request_repaint_after(Duration::from_secs(1));
        let mut decision = None;
        egui::Modal::new(egui::Id::new("extension_approval")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading(format!("{} wants to control StreaMonitor", req.name));
            ui.add_space(4.0);
            ui.label(format!("A browser extension at {} asks to sign in to this recorder without the password.", req.peer));
            ui.label(theme::dim(&req.origin).small());
            if waiting.len() > 1 {
                ui.label(theme::dim(format!("{} more requests are waiting.", waiting.len() - 1)).small());
            }
            ui.add_space(4.0);
            ui.label(theme::dim("Allow it only if you just opened the extension yourself. \"Always allow\" remembers it (Settings > Web).").small());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let always = ui.add(theme::accent_button("Always allow"));
                let once = ui.button("Allow").on_hover_text("Until StreaMonitor restarts");
                let deny = ui.add(theme::danger_button("Deny"));
                #[cfg(test)]
                ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new("probe_approval"), [always.rect, once.rect, deny.rect]));
                if always.clicked() {
                    decision = Some(Decision::AlwaysAllow);
                } else if once.clicked() {
                    decision = Some(Decision::Allow);
                } else if deny.clicked() {
                    decision = Some(Decision::Deny);
                }
            });
        });
        if let Some(d) = decision {
            approvals.answer(req.id, d);
            ctx.request_repaint();
        }
    }

    /// Whole UI for one frame. Independent of eframe so it can be driven
    /// headless.
    pub fn draw(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.refresh(false);
        self.thumbs.pump(&ctx);
        self.shortcuts(&ctx);
        self.bridge.log_visible.store(self.show_log, Ordering::Relaxed);

        egui::Panel::top("top")
            .frame(egui::Frame::new().fill(theme::panel()).inner_margin(egui::Margin::symmetric(12, 0)))
            .show_inside(ui, |ui| self.top_bar(ui));
        egui::Panel::bottom("status")
            .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::symmetric(12, 4)))
            .show_inside(ui, |ui| self.status_bar(ui));
        if self.show_log {
            egui::Panel::bottom("log")
                .resizable(true)
                .default_size(220.0)
                .min_size(90.0)
                .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::symmetric(10, 6)))
                .show_inside(ui, |ui| self.log_panel(ui));
        }
        if self.show_detail && self.focus.is_some() {
            egui::Panel::right("detail")
                .resizable(true)
                .default_size(360.0)
                .min_size(300.0)
                .max_size(620.0)
                .frame(egui::Frame::new().fill(theme::panel()).inner_margin(egui::Margin::same(12)))
                .show_inside(ui, |ui| self.detail_panel(ui));
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::bg()).inner_margin(egui::Margin::symmetric(8, 6)))
            .show_inside(ui, |ui| {
                // A fixed id: the central panel's own id depends on how many
                // side panels are shown before it, and a changing id would
                // close an open context menu and reset scroll positions
                // whenever the log or details panel appears.
                let view = self.view;
                ui.scope_builder(egui::UiBuilder::new().id(egui::Id::new(("main_view", view == ViewMode::Grid))), |ui| match view {
                    ViewMode::Table => self.table_view(ui),
                    ViewMode::Grid => self.grid_view(ui),
                });
            });

        self.live_upkeep(&ctx);
        self.windows(&ctx);
        self.toasts(&ctx);
        if self.closing.is_none() {
            self.approval_popup(&ctx);
        }

        if self.closing.is_some() {
            egui::Modal::new(egui::Id::new("closing")).show(&ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Stopping recordings and saving…");
                });
            });
        }

        // Clocks (uptime, "since") tick once a second while visible.
        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.housekeeping(ctx);
        if self.selftest.is_some() {
            let _ = frame;
            crate::selftest::tick(self, ctx);
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let t = Instant::now();
        self.draw(ui);
        self.stats.push(t.elapsed().as_secs_f32() * 1000.0);
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::bg().to_normalized_gamma_f32()
    }
}
