//! Desktop front end. Everything shown here comes from the engine's [`Hub`]
//! (atomics and an event channel) or from a snapshot a background thread
//! refreshes, so the UI thread never touches the disk or the network.
//!
//! Layout: sidebar navigation on the left, the selected page in the middle and
//! a status bar at the bottom. The look (palette, chips, cards) is shared with
//! the main StreaMonitor GUI.

mod pages;
pub mod theme;
pub mod tray;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, Color32, Ui};
use parking_lot::Mutex;
use tokio::sync::broadcast;

use crate::catalog::Catalog;
use crate::config::{norm, same_path, Config, Layout, Role};
use crate::engine::Engine;
use crate::host::{Host, Server};
use tray::{Tray, TrayCmd, TrayState};
use crate::library::FolderStatus;
use crate::live::{model_from_path, recorder_stall_after, recorder_state, suffix_match, LiveFile, RecorderState};
use crate::metrics::{Event, Health, Level, Outcome, SsdpKind, StreamStats};
use crate::streamonitor::SmStatus;
use theme as t;

const LOG_CAP: usize = 8000;
const THUMB_REFRESH: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Dashboard,
    Live,
    Streams,
    Library,
    Logs,
    Settings,
}

impl Page {
    const ALL: [Page; 6] = [Page::Dashboard, Page::Live, Page::Streams, Page::Library, Page::Logs, Page::Settings];

    fn label(self) -> &'static str {
        match self {
            Page::Dashboard => "Dashboard",
            Page::Live => "Live recordings",
            Page::Streams => "Streams & clients",
            Page::Library => "Library folders",
            Page::Logs => "Logs",
            Page::Settings => "Settings",
        }
    }

    /// `--tab NAME`; the names of the first GUI are still accepted.
    pub fn parse(name: &str) -> Option<Page> {
        Some(match name.trim().to_ascii_lowercase().as_str() {
            "dashboard" | "home" => Page::Dashboard,
            "live" | "recordings" => Page::Live,
            "streams" | "clients" | "activity" => Page::Streams,
            "library" | "folders" => Page::Library,
            "logs" | "log" | "requests" | "ssdp" => Page::Logs,
            "settings" => Page::Settings,
            _ => return None,
        })
    }
}

/// One recording in progress, as the Live page shows it.
#[derive(Clone)]
pub struct LiveRow {
    pub file: LiveFile,
    pub model: String,
    pub site: String,
    pub created: Option<SystemTime>,
    pub state: RecorderState,
    /// StreaMonitor reports the file but it is not on disk (where we can see it).
    pub missing: bool,
    /// Video size, once the header could be read (MKV only).
    pub resolution: Option<(i32, i32)>,
    /// Inside an enabled library folder, so players can open it.
    pub in_library: bool,
    /// What a player (or VLC/ffplay) opens to watch it; only when `in_library`.
    pub url: Option<String>,
}

/// Width and height from the MKV header; cached, since they never change.
fn resolution_of(path: &str, cache: &mut HashMap<String, (i32, i32)>) -> Option<(i32, i32)> {
    if let Some(r) = cache.get(path) {
        return Some(*r);
    }
    if !path.to_ascii_lowercase().ends_with(".mkv") {
        return None;
    }
    let mut reader = crate::mkv_meta::file_ranges(path, Some(Instant::now() + Duration::from_secs(2)));
    let info = crate::mkv_meta::read(&mut reader).ok().flatten()?;
    (info.width > 0 && info.height > 0).then(|| {
        cache.insert(path.to_owned(), (info.width, info.height));
        (info.width, info.height)
    })
}

/// Everything that needs a lock or a syscall to read; refreshed off-thread.
#[derive(Clone)]
pub struct Snapshot {
    pub cfg: Config,
    pub folders: Vec<FolderStatus>,
    pub live: Vec<LiveRow>,
    pub total_items: usize,
    pub scanning: bool,
    pub sm: SmStatus,
    pub sm_downloads: Option<PathBuf>,
    pub ssdp: String,
    /// The browse tree players get (built off the UI thread).
    pub catalog: Arc<Catalog>,
    /// Role of each entry of `folders`, and whether it was chosen by hand.
    pub roles: Vec<(Role, bool)>,
}

/// One row per recording in progress: everything StreaMonitor reports, plus
/// files that are simply seen growing.
fn take_snapshot(engine: &Engine, res_cache: &mut HashMap<String, (i32, i32)>) -> Snapshot {
    let cfg = engine.config();
    let heuristic = Duration::from_secs(cfg.live.heuristic_secs);
    let stall_after = recorder_stall_after(cfg.live.heuristic_secs, cfg.stall_secs);
    let base = engine.base_url();
    let mut live: Vec<LiveRow> = engine
        .library
        .live
        .snapshot()
        .into_iter()
        .filter_map(|file| {
            let state = recorder_state(file.api, file.grew, file.since_growth, heuristic, stall_after);
            if state == RecorderState::Ended {
                return None;
            }
            let (model, site) = match engine.recording_info(&file.path) {
                Some(r) => (r.username, r.site),
                None => model_from_path(Path::new(&file.path)).unwrap_or_else(|| (file_stem(&file.path), String::new())),
            };
            let entry = crate::library::stat_entry(&file.path);
            let created = entry.as_ref().and_then(|e| e.created);
            let in_library = engine.library.resolve_media(&crate::library::id_for(&file.path)).is_some();
            let url = entry.filter(|_| in_library).map(|e| format!("{base}/media/{}/{}?live=1", e.item_id(true), crate::didl::escape_data_string(&e.name)));
            let resolution = resolution_of(&file.path, res_cache);
            Some(LiveRow { file, model, site, created, state, missing: false, resolution, in_library, url })
        })
        .collect();
    // reported by StreaMonitor, but the file is not where we can see it
    for rec in engine.recordings() {
        let reported = norm(&rec.file);
        if live.iter().any(|r| suffix_match(&norm(&r.file.path), &reported)) {
            continue;
        }
        let path = engine.recording_path(&rec.file);
        if path.as_ref().is_some_and(|p| p.is_file()) {
            continue; // on disk, picked up by the tracker on its next pass
        }
        let path = path.map(|p| p.to_string_lossy().into_owned()).unwrap_or(rec.file);
        live.push(LiveRow {
            file: LiveFile { path, size: 0, rate_bps: 0.0, since_growth: Duration::ZERO, grew: false, api: true, live: true },
            model: rec.username,
            site: rec.site,
            created: None,
            state: RecorderState::Recording,
            missing: true,
            resolution: None,
            in_library: false,
            url: None,
        });
    }
    res_cache.retain(|p, _| live.iter().any(|r| &r.file.path == p));
    let folders = engine.library.folders();
    Snapshot {
        cfg,
        catalog: engine.catalog(),
        roles: folders.iter().map(|f| engine.role_of(&f.path)).collect(),
        folders,
        live,
        total_items: engine.library.total_items(),
        scanning: engine.library.is_scanning(),
        sm: engine.streamonitor_status(),
        sm_downloads: engine.streamonitor_downloads(),
        ssdp: engine.ssdp_status(),
    }
}

fn file_stem(path: &str) -> String {
    Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.to_owned())
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

/// "02:13" or "1:02:13".
pub fn clock(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

/// "just now", "12 s ago", "4 min ago", "2 h ago".
pub fn ago(d: Duration) -> String {
    match d.as_secs() {
        0..=1 => "just now".into(),
        s @ 2..=89 => format!("{s} s ago"),
        s @ 90..=5399 => format!("{} min ago", s / 60),
        s => format!("{} h ago", s / 3600),
    }
}

/// Chip text, colour and a plain-English explanation for a stream.
///
/// `recorder_stalled`: the file is a recording whose recorder stopped writing
/// (see [`RecorderState::RecorderStalled`]); a player waiting at its end is
/// not waiting for a healthy recording.
pub fn describe(health: Health, s: &StreamStats, recorder_stalled: bool) -> (&'static str, Color32, String) {
    let idle = s.idle().as_secs();
    match health {
        Health::WaitingForData if recorder_stalled => (
            "RECORDER STALLED",
            t::ORANGE,
            "The player has everything that was recorded, but the recorder has stopped writing while StreaMonitor still lists the recording. The player and the network are fine; look at StreaMonitor.".to_owned(),
        ),
        Health::Flowing => {
            let why = match s.bottleneck() {
                crate::metrics::Bottleneck::Disk => "Data is flowing. The disk is the slower side: reads take longer than sending.",
                crate::metrics::Bottleneck::Client => "Data is flowing. The player sets the pace, which is normal during playback.",
                _ => "Data is flowing.",
            };
            ("Streaming", t::GREEN, why.to_owned())
        }
        Health::WaitingForData => (
            "Waiting for live data",
            t::ACCENT,
            "The player has caught up with the recording. Waiting for the recorder to write more; this is normal for a live file.".to_owned(),
        ),
        Health::StalledClient => (
            "STALLED (client)",
            t::RED,
            format!("The player has not taken any data for {idle} s although the server has it ready. It is paused, its buffer is full, or the Wi-Fi link is not moving data."),
        ),
        Health::StalledDisk => (
            "STALLED (disk)",
            t::RED,
            format!("A read from the file has been blocked for {idle} s. The drive or network share is not answering (spinning up, busy or disconnected)."),
        ),
        Health::Finished(o) => (
            "Finished",
            if o == Outcome::Error { t::RED } else { t::GREY },
            match o {
                Outcome::Completed | Outcome::Running => "Everything the player asked for was sent.",
                Outcome::ClientDisconnected => "The player closed the connection (normal when it seeks or stops).",
                Outcome::RecordingEnded => "The recording finished, so the stream was ended cleanly.",
                Outcome::Error => "The file could not be read. See Logs for the error.",
            }
            .to_owned(),
        ),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cat {
    Http,
    Ssdp,
    Stream,
    Server,
}

impl Cat {
    const ALL: [Cat; 4] = [Cat::Http, Cat::Ssdp, Cat::Stream, Cat::Server];
    fn label(self) -> &'static str {
        match self {
            Cat::Http => "HTTP",
            Cat::Ssdp => "SSDP",
            Cat::Stream => "STREAM",
            Cat::Server => "SERVER",
        }
    }
    fn color(self) -> Color32 {
        match self {
            Cat::Http => t::ACCENT,
            Cat::Ssdp => t::PURPLE,
            Cat::Stream => t::GREEN,
            Cat::Server => t::GREY,
        }
    }
}

pub struct LogLine {
    pub time: String,
    pub cat: Cat,
    pub level: Level,
    pub text: String,
    lower: String,
    /// Right-aligned extra (request latency).
    pub extra: String,
}

/// Media ids are the whole file path in base64: far too long for a log line.
/// `/media/<id>/<name>` becomes `/media/<first 8>.../<name>`.
pub fn short_path(path: &str) -> String {
    let mut parts = path.splitn(4, '/');
    let (Some(""), Some(kind), Some(id)) = (parts.next(), parts.next(), parts.next()) else { return path.to_owned() };
    if id.len() <= 16 || !id.is_char_boundary(8) {
        return path.to_owned();
    }
    match parts.next() {
        Some(name) => format!("/{kind}/{}.../{name}", &id[..8]),
        None => format!("/{kind}/{}...", &id[..8]),
    }
}

fn log_line(ev: &Event) -> LogLine {
    let (at, cat, level, text, extra) = match ev {
        Event::Request(r) => {
            let level = match r.status {
                500.. => Level::Error,
                400..=499 => Level::Warn,
                _ => Level::Info,
            };
            let detail = if r.detail.is_empty() { String::new() } else { format!("   {}", r.detail) };
            (r.at, Cat::Http, level, format!("{}  {} {}  {}{}", r.status, r.method, short_path(&r.path), r.client, detail), format!("{:.1} ms", r.latency.as_secs_f64() * 1000.0))
        }
        Event::Ssdp(s) => {
            let kind = match s.kind {
                SsdpKind::Search => "search answered",
                SsdpKind::SearchIgnored => "search ignored",
                SsdpKind::NotifyAlive => "alive announced",
                SsdpKind::NotifyByeBye => "byebye announced",
                SsdpKind::Error => "error",
            };
            let level = if s.kind == SsdpKind::Error { Level::Error } else { Level::Info };
            let peer = s.peer.map(|p| format!("  {p}")).unwrap_or_default();
            (s.at, Cat::Ssdp, level, format!("{kind}{peer}  {}", s.detail), String::new())
        }
        Event::Log { at, level, msg } => (*at, Cat::Server, *level, msg.clone(), String::new()),
        Event::StreamStart(s) => (
            s.started_at,
            Cat::Stream,
            Level::Info,
            format!("started  {}  to {} ({})  from byte {}", file_name(&s.path), crate::metrics::device_name(&s.user_agent), s.client, s.range_start),
            String::new(),
        ),
        Event::StreamEnd(s) => {
            let (level, how) = match s.outcome() {
                Outcome::Error => (Level::Error, "read error"),
                Outcome::ClientDisconnected => (Level::Info, "player disconnected"),
                Outcome::RecordingEnded => (Level::Info, "recording ended"),
                _ => (Level::Info, "completed"),
            };
            (
                chrono::Local::now(),
                Cat::Stream,
                level,
                format!("ended ({how})  {}  {} sent in {}", file_name(&s.path), crate::metrics::human_bytes(s.bytes_sent.load(Relaxed)), clock(s.age())),
                String::new(),
            )
        }
    };
    let lower = text.to_lowercase();
    LogLine { time: at.format("%H:%M:%S%.3f").to_string(), cat, level, text, lower, extra }
}

pub(crate) enum Act {
    PickFolders,
    Add(PathBuf),
    Remove(PathBuf),
    Enable(PathBuf, bool),
    Rescan(Option<PathBuf>),
    /// Show a file in the system file manager, selected.
    Reveal(PathBuf),
    /// Open a folder in the system file manager.
    Open(PathBuf),
    /// Choose a folder's role by hand (`None`: detect it again).
    Role(PathBuf, Option<Role>),
    AddServer(String, u16, Layout),
    RemoveServer(Arc<Server>),
    /// Remove a start-up entry of the old launcher (the user asked for it).
    RemoveLegacy(tray::LegacyStartup),
}

fn open_folder(path: &Path) -> std::io::Result<()> {
    let program = if cfg!(windows) { "explorer.exe" } else { "xdg-open" };
    std::process::Command::new(program).arg(path).spawn().map(drop)
}

/// Open Explorer on the file's folder with the file selected.
fn reveal(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // explorer parses its own command line: the path must be quoted as a whole
        std::process::Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", path.display())).spawn().map(drop)
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn().map(drop)
    }
}

pub(crate) struct LogFilter {
    pub cats: [bool; 4],
    /// 0 = everything, 1 = warnings and errors, 2 = errors.
    pub min_level: u8,
    pub search: String,
    pub follow: bool,
    key: (u64, [bool; 4], u8, String),
    pub rows: Vec<u32>,
}

pub(crate) struct SettingsDraft {
    pub cfg: Config,
    pub settings_file: String,
    pub favorites: String,
    /// Other instances by address, comma separated ("192.168.1.37:8200").
    pub peers: String,
}

impl SettingsDraft {
    fn from(cfg: &Config) -> SettingsDraft {
        SettingsDraft {
            cfg: cfg.clone(),
            settings_file: cfg.streamonitor.settings_file.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            favorites: cfg.favorites_dir.display().to_string(),
            peers: cfg.cluster.peers.join(", "),
        }
    }
    pub fn build(&self) -> Config {
        let mut c = self.cfg.clone();
        let f = self.settings_file.trim().trim_matches('"');
        c.streamonitor.settings_file = (!f.is_empty()).then(|| PathBuf::from(f));
        c.favorites_dir = PathBuf::from(self.favorites.trim().trim_matches('"'));
        c.cluster.peers = self.peers.split([',', ';', ' ']).map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned).collect();
        c
    }
}

/// The "Add server" form on the Settings page.
pub(crate) struct NewServer {
    pub name: String,
    pub port: u16,
    pub curated: bool,
}

pub struct App {
    pub(crate) host: Arc<Host>,
    pub(crate) servers: Vec<Arc<Server>>,
    /// The server the pages show.
    pub(crate) engine: Arc<Engine>,
    /// Same, for the worker threads.
    current: Arc<Mutex<Arc<Engine>>>,
    pub(crate) page: Page,
    pub(crate) banner: Option<String>,
    events: Vec<(Arc<Engine>, broadcast::Receiver<Event>)>,
    tray: Option<Tray>,
    /// The window is hidden in the tray.
    hidden: bool,
    quitting: bool,
    tray_checked: Instant,
    pub(crate) autostart: bool,
    pub(crate) new_server: NewServer,
    pub(crate) confirm_remove_server: Option<Arc<Server>>,
    /// Start-up entries of the old launcher script, found at start.
    pub(crate) legacy: Arc<Mutex<Vec<tray::LegacyStartup>>>,
    pub(crate) logs: VecDeque<LogLine>,
    log_gen: u64,
    pub(crate) filter: LogFilter,
    shared: Arc<Mutex<Arc<Snapshot>>>,
    pub(crate) snap: Arc<Snapshot>,
    stop: Arc<AtomicBool>,
    thumb_rx: mpsc::Receiver<(String, egui::ColorImage)>,
    pub(crate) thumbs: HashMap<String, egui::TextureHandle>,
    toast_tx: mpsc::Sender<(Level, String)>,
    toast_rx: mpsc::Receiver<(Level, String)>,
    toasts: Vec<(Instant, Level, String)>,
    pub(crate) confirm_remove: Option<PathBuf>,
    pub(crate) draft: SettingsDraft,
    pub(crate) draft_base: Config,
    /// `StreaDLNA.exe.new` copied next to the program: restart into it.
    update: sm_update::Watch,
    /// Since when the new build waits for the players to stop.
    update_waiting: Option<Instant>,
}

impl App {
    /// `start_hidden`: the window was created invisible (`--minimized`).
    pub fn new(cc: &eframe::CreationContext<'_>, host: Arc<Host>, page: Page, start_hidden: bool, keep_autostart_current: bool) -> App {
        t::apply(&cc.egui_ctx);
        let servers = host.servers();
        let engine = servers.first().expect("the host has at least one server").engine.clone();
        let events = servers.iter().map(|s| (s.engine.clone(), s.engine.hub.subscribe())).collect();
        let first = Arc::new(take_snapshot(&engine, &mut HashMap::new()));
        let shared = Arc::new(Mutex::new(first.clone()));
        let current = Arc::new(Mutex::new(engine.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let tray = match Tray::new(&cc.egui_ctx) {
            Ok(t) => Some(t),
            Err(e) => {
                engine.hub.warn(format!("no tray icon: {e}"));
                None
            }
        };
        if start_hidden && tray.is_none() {
            // nothing to bring the window back with: show it after all
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        }

        // snapshot worker: folder states and live files need locks and stat()
        {
            let (current, shared, stop, ctx) = (current.clone(), shared.clone(), stop.clone(), cc.egui_ctx.clone());
            let _ = std::thread::Builder::new().name("gui-snapshot".into()).spawn(move || {
                let mut res_cache = HashMap::new();
                while !stop.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(600));
                    let engine = current.lock().clone();
                    let snap = Arc::new(take_snapshot(&engine, &mut res_cache));
                    // the selected server may have changed meanwhile
                    if Arc::ptr_eq(&engine, &current.lock()) {
                        *shared.lock() = snap;
                    }
                    ctx.request_repaint();
                }
            });
        }
        // thumbnail worker: preview pictures of recordings (HTTP or a decoded frame)
        let (thumb_tx, thumb_rx) = mpsc::channel();
        {
            let (current, shared, stop, ctx) = (current.clone(), shared.clone(), stop.clone(), cc.egui_ctx.clone());
            let _ = std::thread::Builder::new().name("gui-thumbs".into()).spawn(move || {
                let mut fetched: HashMap<String, Instant> = HashMap::new();
                while !stop.load(Relaxed) {
                    let engine = current.lock().clone();
                    let snap = shared.lock().clone();
                    fetched.retain(|p, _| snap.live.iter().any(|l| &l.file.path == p));
                    for row in &snap.live {
                        let path = &row.file.path;
                        if stop.load(Relaxed) || fetched.get(path).is_some_and(|at| at.elapsed() < THUMB_REFRESH) {
                            continue;
                        }
                        fetched.insert(path.clone(), Instant::now());
                        let Some(img) = engine.live_preview(path).and_then(|jpg| image::load_from_memory(&jpg).ok()) else { continue };
                        let img = img.thumbnail(480, 270).to_rgba8();
                        let size = [img.width() as usize, img.height() as usize];
                        if thumb_tx.send((path.clone(), egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()))).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                    std::thread::sleep(Duration::from_secs(1));
                }
            });
        }

        let (toast_tx, toast_rx) = mpsc::channel();
        let draft_base = first.cfg.clone();
        let hidden = start_hidden && tray.is_some();
        // "Start with Windows" registered for an older build or a moved exe
        if keep_autostart_current {
            if let Some(old) = tray::refresh_autostart(tray::AUTOSTART_VALUE) {
                engine.hub.info(format!("\"Start with Windows\" pointed at {old}; it now starts this program"));
            }
        }
        // how the old launcher script was started at login, if it was (only reported)
        let legacy: Arc<Mutex<Vec<tray::LegacyStartup>>> = Arc::default();
        {
            let (legacy, hub) = (legacy.clone(), engine.hub.clone());
            let _ = std::thread::Builder::new().name("gui-startup-scan".into()).spawn(move || {
                let found = tray::find_legacy_startup();
                for f in &found {
                    hub.warn(format!("the old StreaDLNA launcher still starts at login ({}); see Settings to remove it", f.describe()));
                }
                *legacy.lock() = found;
            });
        }
        App {
            host,
            servers,
            engine,
            current,
            page,
            banner: None,
            events,
            tray,
            hidden,
            quitting: false,
            tray_checked: Instant::now().checked_sub(Duration::from_secs(60)).unwrap_or_else(Instant::now),
            autostart: tray::autostart_enabled(),
            new_server: NewServer { name: String::new(), port: 8202, curated: false },
            confirm_remove_server: None,
            legacy,
            logs: VecDeque::new(),
            log_gen: 0,
            filter: LogFilter { cats: [true; 4], min_level: 0, search: String::new(), follow: true, key: (u64::MAX, [true; 4], 0, String::new()), rows: Vec::new() },
            shared,
            snap: first,
            stop,
            thumb_rx,
            thumbs: HashMap::new(),
            toast_tx,
            toast_rx,
            toasts: Vec::new(),
            confirm_remove: None,
            draft: SettingsDraft::from(&draft_base),
            draft_base,
            update: {
                let wake = cc.egui_ctx.clone();
                sm_update::Watch::start(move || wake.request_repaint())
            },
            update_waiting: None,
        }
    }

    /// Pull everything the workers produced since the last frame.
    fn pump(&mut self, ctx: &egui::Context) {
        // servers added or removed since the last frame
        let servers = self.host.servers();
        if servers.len() != self.servers.len() || servers.iter().zip(&self.servers).any(|(a, b)| !Arc::ptr_eq(a, b)) {
            self.events.retain(|(e, _)| servers.iter().any(|s| Arc::ptr_eq(&s.engine, e)));
            for s in &servers {
                if !self.events.iter().any(|(e, _)| Arc::ptr_eq(e, &s.engine)) {
                    self.events.push((s.engine.clone(), s.engine.hub.subscribe()));
                }
            }
            if !servers.iter().any(|s| Arc::ptr_eq(&s.engine, &self.engine)) {
                self.select(servers[0].engine.clone());
            }
            self.servers = servers;
        }
        let several = self.servers.len() > 1;
        for (engine, rx) in &mut self.events {
            loop {
                match rx.try_recv() {
                    Ok(ev) => {
                        if self.logs.len() == LOG_CAP {
                            self.logs.pop_front();
                        }
                        let mut line = log_line(&ev);
                        if several {
                            // say which server a line is about
                            line.text = format!("[{}]  {}", engine.config().name, line.text);
                            line.lower = line.text.to_lowercase();
                        }
                        self.logs.push_back(line);
                        self.log_gen += 1;
                    }
                    Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        }
        self.banner = self.servers.iter().find(|s| Arc::ptr_eq(&s.engine, &self.engine)).and_then(|s| s.error());
        self.snap = self.shared.lock().clone();
        while let Ok((path, img)) = self.thumb_rx.try_recv() {
            let tex = ctx.load_texture(format!("live:{path}"), img, egui::TextureOptions::LINEAR);
            self.thumbs.insert(path, tex);
        }
        let live = &self.snap.live;
        self.thumbs.retain(|p, _| live.iter().any(|l| &l.file.path == p));
        while let Ok((level, msg)) = self.toast_rx.try_recv() {
            self.toasts.push((Instant::now(), level, msg));
        }
        self.toasts.retain(|(at, ..)| at.elapsed() < Duration::from_secs(5));

        // settings draft follows the live config until the user edits it
        if self.snap.cfg != self.draft_base {
            if self.draft.build() == self.draft_base {
                self.draft = SettingsDraft::from(&self.snap.cfg);
            } else {
                self.draft.cfg.folders = self.snap.cfg.folders.clone();
            }
            self.draft_base = self.snap.cfg.clone();
        }
    }

    /// Show another server on the pages.
    pub(crate) fn select(&mut self, engine: Arc<Engine>) {
        if Arc::ptr_eq(&engine, &self.engine) {
            return;
        }
        *self.current.lock() = engine.clone();
        // one snapshot right away, so no page shows the other server's data
        let snap = Arc::new(take_snapshot(&engine, &mut HashMap::new()));
        *self.shared.lock() = snap.clone();
        self.draft = SettingsDraft::from(&snap.cfg);
        self.draft_base = snap.cfg.clone();
        self.snap = snap;
        self.thumbs.clear();
        self.engine = engine;
    }

    /// State of all servers together, for the tray: tooltip text and badge.
    fn tray_status(&self) -> (String, TrayState) {
        let (mut active, mut stalled, mut lines, mut up) = (0, 0, Vec::new(), 0);
        for s in &self.servers {
            let cfg = s.engine.config();
            let stall_after = Duration::from_secs(cfg.stall_secs.max(1));
            let streams = s.engine.hub.streams();
            let mine: Vec<_> = streams.iter().filter(|x| !x.is_finished()).collect();
            active += mine.len();
            stalled += mine.iter().filter(|x| matches!(x.health(stall_after), Health::StalledClient | Health::StalledDisk)).count();
            let state = if !s.listening() {
                "not running (port in use?)".to_owned()
            } else if s.engine.paused() {
                "paused".to_owned()
            } else {
                up += 1;
                format!("running on port {}", s.engine.port())
            };
            lines.push(format!("{}: {state}", cfg.name));
        }
        let rec_stalled = self.snap.live.iter().filter(|r| r.state == RecorderState::RecorderStalled).count();
        let streams = match (active, stalled) {
            (0, _) => "no active streams".to_owned(),
            (n, 0) => format!("{n} active stream{}", if n == 1 { "" } else { "s" }),
            (n, k) => format!("{n} active stream{}, {k} stalled", if n == 1 { "" } else { "s" }),
        };
        let mut text = format!("{streams}\n{}", lines.join("\n"));
        if rec_stalled > 0 {
            text.push_str(&format!("\n{rec_stalled} recorder{} stalled", if rec_stalled == 1 { "" } else { "s" }));
        }
        let state = if self.host.paused() {
            TrayState::Paused
        } else if up == 0 {
            TrayState::Down
        } else if stalled > 0 || rec_stalled > 0 {
            TrayState::Stalled
        } else if active > 0 {
            TrayState::Streaming
        } else {
            TrayState::Idle
        };
        (text, state)
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_some() {
            self.hidden = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
    }

    fn show_from_tray(&mut self, ctx: &egui::Context) {
        self.hidden = false;
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    pub(crate) fn set_autostart(&mut self, on: bool) {
        if let Err(e) = tray::set_autostart(tray::AUTOSTART_VALUE, on) {
            self.toast(Level::Warn, format!("Cannot change \"Start with Windows\": {e}"));
        }
        self.autostart = tray::autostart_enabled();
        if let Some(t) = &self.tray {
            t.set_autostart_checked(self.autostart);
        }
    }

    fn on_tray(&mut self, cmd: TrayCmd, ctx: &egui::Context) {
        match cmd {
            TrayCmd::Toggle if self.hidden => self.show_from_tray(ctx),
            TrayCmd::Toggle => self.hide_to_tray(ctx),
            TrayCmd::Show => self.show_from_tray(ctx),
            TrayCmd::PauseResume => self.host.set_paused(!self.host.paused()),
            TrayCmd::Rescan => {
                for s in &self.servers {
                    s.engine.rescan(None);
                }
            }
            TrayCmd::OpenFolder(p) => self.run(Act::Open(p)),
            TrayCmd::Autostart => self.set_autostart(!self.autostart),
            TrayCmd::Quit => {
                self.quitting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    /// Runs every pass, also while the window is hidden in the tray: the
    /// close and minimise buttons, tray commands, and the tray's status.
    fn housekeeping(&mut self, ctx: &egui::Context) {
        let to_tray = self.tray.is_some() && self.host.to_tray();
        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting && to_tray {
            // the close button only hides the window; "Quit" in the tray menu exits
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.hide_to_tray(ctx);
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
        // a new build was copied next to the program: switch to it when no
        // player is streaming (at the latest after 30 minutes)
        if self.update.ready() && !self.quitting {
            let since = *self.update_waiting.get_or_insert_with(|| {
                self.engine.hub.info("a new build of StreaDLNA is ready; restarting into it when no stream is running");
                Instant::now()
            });
            let active: usize = self.servers.iter().map(|s| s.engine.hub.active_streams()).sum();
            if active == 0 || since.elapsed() > Duration::from_secs(30 * 60) {
                match sm_update::restart_into_new() {
                    Ok(()) => {
                        self.engine.hub.info("restarting into the new build");
                        self.quitting = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    Err(e) => {
                        self.engine.hub.warn(format!("update not applied: {e}"));
                        self.update = sm_update::Watch::default();
                    }
                }
            } else {
                ctx.request_repaint_after(Duration::from_secs(5));
            }
        }
        if !self.hidden && to_tray && ctx.input(|i| i.viewport().minimized) == Some(true) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            self.hide_to_tray(ctx);
        }
        if self.tray.is_some() && self.tray_checked.elapsed() >= Duration::from_secs(1) {
            self.tray_checked = Instant::now();
            if self.hidden {
                // nothing is drawn while hidden: keep the data for the tooltip fresh
                self.servers = self.host.servers();
                self.snap = self.shared.lock().clone();
                ctx.request_repaint_after(Duration::from_secs(1));
            }
            let (text, state) = self.tray_status();
            let paused = self.host.paused();
            let folders: Vec<PathBuf> = self.servers.iter().flat_map(|s| s.engine.config().folders).filter(|f| f.enabled).map(|f| f.path).collect();
            if let Some(tray) = &mut self.tray {
                tray.set_status(&text, state, paused);
                tray.set_folders(&folders);
            }
        }
    }

    pub(crate) fn refilter(&mut self) {
        let f = &mut self.filter;
        let key = (self.log_gen, f.cats, f.min_level, f.search.to_lowercase());
        if key == f.key {
            return;
        }
        let needle = &key.3;
        f.rows = self
            .logs
            .iter()
            .enumerate()
            .filter(|(_, l)| {
                let lvl = match l.level {
                    Level::Info => 0,
                    Level::Warn => 1,
                    Level::Error => 2,
                };
                f.cats[Cat::ALL.iter().position(|c| *c == l.cat).unwrap_or(0)] && lvl >= f.min_level && (needle.is_empty() || l.lower.contains(needle.as_str()))
            })
            .map(|(i, _)| i as u32)
            .collect();
        f.key = key;
    }

    /// Engine operations touch the disk (config save, scans): run them off the
    /// UI thread and report failures as a toast.
    pub(crate) fn run(&self, act: Act) {
        let (engine, tx, host, legacy) = (self.engine.clone(), self.toast_tx.clone(), self.host.clone(), self.legacy.clone());
        let _ = std::thread::Builder::new().name("gui-op".into()).spawn(move || {
            let add =|p: &Path| match engine.add_folder(p) {
                Ok(()) => {
                    let _ = tx.send((Level::Info, format!("Added {}", p.display())));
                }
                Err(e) => {
                    let _ = tx.send((Level::Warn, e));
                }
            };
            match act {
                Act::PickFolders => {
                    for p in rfd::FileDialog::new().set_title("Add library folders").pick_folders().unwrap_or_default() {
                        add(&p);
                    }
                }
                Act::Add(p) => add(&p),
                Act::Remove(p) => {
                    if engine.remove_folder(&p) {
                        let _ = tx.send((Level::Info, format!("Removed {}", p.display())));
                    }
                }
                Act::Enable(p, on) => engine.set_folder_enabled(&p, on),
                Act::Rescan(p) => engine.rescan(p.as_deref()),
                Act::Reveal(p) => {
                    if let Err(e) = reveal(&p) {
                        let _ = tx.send((Level::Warn, format!("Cannot open the folder: {e}")));
                    }
                }
                Act::Open(p) => {
                    if let Err(e) = open_folder(&p) {
                        let _ = tx.send((Level::Warn, format!("Cannot open {}: {e}", p.display())));
                    }
                }
                Act::Role(p, role) => engine.set_role(&p, role),
                Act::AddServer(name, port, layout) => {
                    let _ = match host.add_server(&name, port, layout) {
                        Ok(s) => match s.error() {
                            Some(e) => tx.send((Level::Warn, format!("Server \"{name}\" added, but: {e}"))),
                            None => tx.send((Level::Info, format!("Server \"{name}\" is running on port {}", s.engine.port()))),
                        },
                        Err(e) => tx.send((Level::Warn, e)),
                    };
                }
                Act::RemoveServer(s) => {
                    let name = s.engine.config().name;
                    if host.remove_server(&s) {
                        let _ = tx.send((Level::Info, format!("Server \"{name}\" removed (its settings file is kept)")));
                    }
                }
                Act::RemoveLegacy(item) => {
                    let _ = match item.remove() {
                        Ok(()) => {
                            legacy.lock().retain(|x| *x != item);
                            tx.send((Level::Info, "Old start-up entry removed".into()))
                        }
                        Err(e) => tx.send((Level::Warn, format!("Cannot remove it: {e}"))),
                    };
                }
            }
        });
    }

    pub(crate) fn apply_settings(&self) {
        let (engine, tx, new) = (self.engine.clone(), self.toast_tx.clone(), self.draft.build());
        let _ = std::thread::Builder::new().name("gui-op".into()).spawn(move || {
            engine.update_config(|c| {
                let folders = std::mem::take(&mut c.folders);
                *c = new;
                c.folders = folders;
            });
            let _ = tx.send((Level::Info, "Settings saved".into()));
        });
    }

    /// Players streaming this file right now: "Kodi (192.168.1.20)".
    pub(crate) fn watchers(&self, path: &str) -> Vec<String> {
        let mut v: Vec<String> = self
            .engine
            .hub
            .streams()
            .iter()
            .filter(|s| !s.is_finished() && same_path(&s.path, Path::new(path)))
            .map(|s| format!("{} ({})", crate::metrics::device_name(&s.user_agent), s.client))
            .collect();
        v.sort();
        v.dedup();
        v
    }

    pub(crate) fn toast(&self, level: Level, msg: impl Into<String>) {
        let _ = self.toast_tx.send((level, msg.into()));
    }

    /// Recordings whose recorder stopped writing (paths, normalised).
    pub(crate) fn stalled_recorders(&self) -> Vec<String> {
        self.snap.live.iter().filter(|r| r.state == RecorderState::RecorderStalled).map(|r| norm(&r.file.path)).collect()
    }

    fn sidebar(&mut self, ui: &mut Ui, active: usize, stalled: usize) {
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("StreaDLNA").size(19.0).strong());
                if self.servers.len() <= 1 {
                    ui.label(t::faint(format!("\"{}\"", self.snap.cfg.name)));
                }
            });
        });
        // one row per server; the pages show the selected one
        if self.servers.len() > 1 {
            ui.add_space(8.0);
            let mut pick = None;
            for s in &self.servers {
                let selected = Arc::ptr_eq(&s.engine, &self.engine);
                let (dot, tip) = if !s.listening() {
                    (t::RED, "Not running")
                } else if s.engine.paused() {
                    (t::GREY, "Paused")
                } else if s.engine.hub.active_streams() > 0 {
                    (t::GREEN, "Streaming")
                } else {
                    (t::ACCENT, "Running")
                };
                let name = s.engine.config().name;
                let resp = egui::Frame::new()
                    .fill(if selected { t::SURFACE_HI } else { Color32::TRANSPARENT })
                    .stroke(egui::Stroke::new(1.0_f32, if selected { t::ACCENT.gamma_multiply(0.6) } else { t::BORDER }))
                    .corner_radius(6)
                    .inner_margin(egui::Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            let (rect, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(rect.center(), 4.0, dot);
                            ui.add(egui::Label::new(egui::RichText::new(name).color(if selected { t::TEXT } else { t::TEXT_DIM }).strong()).truncate().selectable(false));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                ui.add(egui::Label::new(t::faint(format!(":{}", s.engine.port()))).selectable(false));
                            });
                        });
                    })
                    .response
                    .interact(egui::Sense::click())
                    .on_hover_text(format!("{tip}. Click to show this server."));
                if resp.clicked() {
                    pick = Some(s.engine.clone());
                }
                ui.add_space(2.0);
            }
            if let Some(e) = pick {
                self.select(e);
            }
        }
        ui.add_space(12.0);
        let errors = self.logs.iter().rev().take(500).filter(|l| l.level == Level::Error).count();
        let rec_stalled = self.snap.live.iter().filter(|r| r.state == RecorderState::RecorderStalled).count();
        for page in Page::ALL {
            let badge = match page {
                Page::Live if rec_stalled > 0 => Some((format!("{rec_stalled} stalled"), t::ORANGE)),
                Page::Live if !self.snap.live.is_empty() => Some((self.snap.live.len().to_string(), t::RED)),
                Page::Streams if stalled > 0 => Some((format!("{stalled} stalled"), t::RED)),
                Page::Streams if active > 0 => Some((active.to_string(), t::GREEN)),
                Page::Library if self.snap.scanning => Some(("scanning".to_owned(), t::YELLOW)),
                Page::Logs if errors > 0 => Some((errors.to_string(), t::RED)),
                _ => None,
            };
            if t::nav_item(ui, page.label(), self.page == page, badge).clicked() {
                self.page = page;
            }
        }
        ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                let (text, color, tip) = match &self.snap.sm {
                    SmStatus::Disabled => ("StreaMonitor: off".to_owned(), t::GREY, "The StreaMonitor link is turned off in Settings. Live files are detected by growth only.".to_owned()),
                    SmStatus::Connecting => ("StreaMonitor: connecting".to_owned(), t::YELLOW, "Contacting the StreaMonitor web API.".to_owned()),
                    SmStatus::Connected { bots, recording } => ("StreaMonitor: linked".to_owned(), t::GREEN, format!("{bots} models, {recording} recording now.")),
                    SmStatus::NotRunning => ("StreaMonitor: not on this PC".to_owned(), t::GREY, "Nothing answers at the link's address on this PC. Live files here are detected by watching them grow; recordings on another StreaDLNA machine still show under \"Live now\" through the cluster.".to_owned()),
                    SmStatus::Error(e) => ("StreaMonitor: unreachable".to_owned(), t::ORANGE, format!("{e}\nLive files are still detected by watching them grow.")),
                };
                t::chip(ui, &text, color).on_hover_text(tip);
            });
        });
    }

    fn status_bar(&mut self, ui: &mut Ui, active: usize, stalled: usize, rate: f64) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 18.0;
            let item = |ui: &mut Ui, k: &str, v: String, color: Color32| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.label(t::faint(k));
                    ui.label(egui::RichText::new(v).size(12.0).color(color));
                });
            };
            let url = self.engine.base_url();
            if ui.add(egui::Label::new(egui::RichText::new(&url).size(12.0).color(t::ACCENT)).sense(egui::Sense::click())).on_hover_text("Server address. Click to copy.").clicked() {
                ui.ctx().copy_text(url);
            }
            item(ui, "Port", self.engine.port().to_string(), t::TEXT);
            let clients = self.engine.hub.clients().iter().filter(|c| c.last_seen.elapsed() < Duration::from_secs(300)).count();
            item(ui, "Clients", clients.to_string(), t::TEXT);
            item(ui, "Streams", active.to_string(), if active > 0 { t::GREEN } else { t::TEXT });
            if stalled > 0 {
                item(ui, "Stalled", stalled.to_string(), t::RED);
            }
            item(ui, "Sending", crate::metrics::human_rate(rate), t::TEXT);
            item(ui, "Library", format!("{} videos", self.snap.total_items), t::TEXT);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let s = &self.snap.ssdp;
                let (text, color) = if !self.snap.cfg.ssdp {
                    ("SSDP off", t::GREY)
                } else if s.to_ascii_lowercase().contains("fail") || s.to_ascii_lowercase().contains("error") {
                    ("SSDP error", t::RED)
                } else {
                    ("SSDP alive", t::GREEN)
                };
                t::chip(ui, text, color).on_hover_text(if s.is_empty() { "Network discovery" } else { s.as_str() });
            });
        });
    }

    fn toasts_ui(&self, ctx: &egui::Context) {
        if self.toasts.is_empty() {
            return;
        }
        egui::Area::new(egui::Id::new("toasts")).anchor(egui::Align2::RIGHT_BOTTOM, [-16.0, -44.0]).order(egui::Order::Foreground).show(ctx, |ui| {
            for (_, level, msg) in &self.toasts {
                let color = match level {
                    Level::Info => t::GREEN,
                    Level::Warn => t::ORANGE,
                    Level::Error => t::RED,
                };
                egui::Frame::new().fill(t::SURFACE_HI).stroke(egui::Stroke::new(1.0_f32, color.gamma_multiply(0.6))).corner_radius(8).inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
                    ui.label(msg);
                });
            }
        });
    }

    /// Folders dragged onto the window are added to the library.
    fn drag_drop(&mut self, ctx: &egui::Context) {
        let (hovering, dropped) = ctx.input(|i| (!i.raw.hovered_files.is_empty(), i.raw.dropped_files.clone()));
        for f in dropped {
            if let Some(p) = f.path {
                self.page = Page::Library;
                self.run(Act::Add(p));
            }
        }
        if hovering {
            let rect = ctx.content_rect();
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new("drop")));
            p.rect_filled(rect, 0, Color32::from_black_alpha(190));
            let inner = rect.shrink(28.0);
            p.rect_stroke(inner, 14, egui::Stroke::new(2.0_f32, t::ACCENT), egui::StrokeKind::Inside);
            p.text(inner.center(), egui::Align2::CENTER_CENTER, "Drop folders here to share them", egui::FontId::proportional(24.0), Color32::WHITE);
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.housekeeping(ctx);
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.pump(&ctx);

        let stall_after = Duration::from_secs(self.snap.cfg.stall_secs.max(1));
        let streams = self.engine.hub.streams();
        let (mut active, mut stalled, mut rate) = (0, 0, 0.0);
        for s in streams.iter().filter(|s| !s.is_finished()) {
            active += 1;
            rate += s.rate_bps.load(Relaxed) as f64;
            if matches!(s.health(stall_after), Health::StalledClient | Health::StalledDisk) {
                stalled += 1;
            }
        }

        egui::Panel::bottom("status")
            .frame(egui::Frame::new().fill(t::BG).inner_margin(egui::Margin::symmetric(14, 6)))
            .show_inside(ui, |ui| self.status_bar(ui, active, stalled, rate));
        egui::Panel::left("nav")
            .resizable(false)
            .exact_size(206.0)
            .frame(egui::Frame::new().fill(t::PANEL).inner_margin(egui::Margin::symmetric(8, 0)))
            .show_inside(ui, |ui| self.sidebar(ui, active, stalled));
        egui::CentralPanel::default().frame(egui::Frame::new().fill(t::BG).inner_margin(egui::Margin::symmetric(24, 18))).show_inside(ui, |ui| {
            if let Some(b) = &self.banner {
                egui::Frame::new().fill(t::RED.gamma_multiply(0.18)).corner_radius(8).inner_margin(egui::Margin::symmetric(12, 8)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(egui::RichText::new(b).color(t::RED).strong());
                });
                ui.add_space(10.0);
            }
            let ui = &mut ui.new_child(egui::UiBuilder::new().id_salt(("page", self.page as u8)).max_rect(ui.available_rect_before_wrap()));
            match self.page {
                Page::Dashboard => self.dashboard(ui, &streams, stall_after, active, stalled, rate),
                Page::Live => self.live_page(ui),
                Page::Streams => self.streams_page(ui, &streams, stall_after),
                Page::Library => self.library_page(ui),
                Page::Logs => self.logs_page(ui),
                Page::Settings => self.settings_page(ui),
            }
        });

        self.confirm_remove_ui(&ctx);
        self.confirm_remove_server_ui(&ctx);
        self.toasts_ui(&ctx);
        self.drag_drop(&ctx);
        // sparklines and counters move once a second; no need to spin faster
        ctx.request_repaint_after(Duration::from_millis(if active > 0 { 330 } else { 800 }));
    }
}

/// Open the window and block until it is closed.
///
/// `minimized`: start hidden in the tray. `keep_autostart_current`: when
/// "Start with Windows" is on but registered for another executable, point it
/// at this one (off for test instances started with their own config).
pub fn run(host: Arc<Host>, tab: Option<String>, minimized: bool, keep_autostart_current: bool) -> Result<(), String> {
    let page = tab.as_deref().and_then(Page::parse).unwrap_or(Page::Dashboard);
    let servers = host.servers();
    let title = if servers.len() == 1 { format!("StreaDLNA - {}", servers[0].engine.config().name) } else { "StreaDLNA".to_owned() };
    let viewport = egui::ViewportBuilder::default()
        .with_title(title.clone())
        .with_visible(!minimized)
        .with_inner_size([1240.0, 800.0])
        .with_min_inner_size([980.0, 620.0])
        .with_drag_and_drop(true)
        .with_icon(Arc::new(t::app_icon()));
    let native = eframe::NativeOptions { viewport, vsync: true, depth_buffer: 0, stencil_buffer: 0, multisampling: 0, ..Default::default() };
    eframe::run_native(&title, native, Box::new(move |cc| Ok(Box::new(App::new(cc, host, page, minimized, keep_autostart_current))))).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_and_site_come_from_the_recording_folder() {
        let p = Path::new(r"D:\Rec\Some Model [SC]\2025\May\03 show.mkv");
        assert_eq!(model_from_path(p), Some(("Some Model".into(), "StripChat".into())));
        assert_eq!(model_from_path(Path::new(r"D:\Rec\alice [XYZ]\a.mkv")), Some(("alice".into(), "XYZ".into())));
        assert_eq!(model_from_path(Path::new(r"D:\Movies\clip.mp4")), None);
        // a bracket in the file name itself is not a model folder
        assert_eq!(model_from_path(Path::new(r"D:\Movies\clip [SC].mp4")), None);
    }

    #[test]
    fn page_names_include_the_old_tab_names() {
        assert_eq!(Page::parse("Dashboard"), Some(Page::Dashboard));
        assert_eq!(Page::parse("activity"), Some(Page::Streams));
        assert_eq!(Page::parse("ssdp"), Some(Page::Logs));
        assert_eq!(Page::parse("nope"), None);
    }

    #[test]
    fn long_media_ids_are_shortened_in_logs() {
        assert_eq!(short_path("/media/QzpcVXNlcnNceEFzdHJvQm95/big.ts"), "/media/QzpcVXNl.../big.ts");
        assert_eq!(short_path("/thumb/QzpcVXNlcnNceEFzdHJvQm95"), "/thumb/QzpcVXNl...");
        assert_eq!(short_path("/cd/control"), "/cd/control");
        assert_eq!(short_path("/api/status"), "/api/status");
    }

    #[test]
    fn sparkline_axis_ignores_the_startup_burst() {
        let mut h = vec![1000.0_f32; 60];
        assert_eq!(theme::spark_scale(&h), 1000.0);
        h[0] = 20000.0; // one burst
        assert_eq!(theme::spark_scale(&h), 4000.0); // clipped, but never below a fifth of the peak
        assert_eq!(theme::spark_scale(&[0.0, 0.0]), 1.0);
        assert_eq!(theme::spark_scale(&[]), 1.0);
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(clock(Duration::from_secs(133)), "02:13");
        assert_eq!(clock(Duration::from_secs(3733)), "1:02:13");
        assert_eq!(ago(Duration::from_secs(1)), "just now");
        assert_eq!(ago(Duration::from_secs(45)), "45 s ago");
        assert_eq!(ago(Duration::from_secs(600)), "10 min ago");
    }

    #[test]
    fn log_lines_are_levelled_by_status() {
        let req = |status| {
            Event::Request(crate::metrics::RequestLog {
                at: chrono::Local::now(),
                client: "10.0.0.2".parse().unwrap(),
                method: "GET".into(),
                path: "/media/x".into(),
                detail: String::new(),
                status,
                latency: Duration::from_millis(3),
            })
        };
        assert!(log_line(&req(200)).level == Level::Info);
        assert!(log_line(&req(416)).level == Level::Warn);
        assert!(log_line(&req(500)).level == Level::Error);
        assert_eq!(log_line(&req(200)).extra, "3.0 ms");
    }
}
