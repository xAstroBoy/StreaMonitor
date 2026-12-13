//! Desktop front end. Everything shown here comes from the engine's [`Hub`]
//! (atomics and an event channel) or from a snapshot a background thread
//! refreshes, so the UI thread never touches the disk or the network.
//!
//! Layout: sidebar navigation on the left, the selected page in the middle and
//! a status bar at the bottom. The look (palette, chips, cards) is shared with
//! the main StreaMonitor GUI.

mod pages;
pub mod theme;

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{self, Color32, Ui};
use parking_lot::Mutex;
use tokio::sync::broadcast;

use crate::config::{same_path, Config};
use crate::engine::Engine;
use crate::library::FolderStatus;
use crate::live::LiveFile;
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
}

fn take_snapshot(engine: &Engine) -> Snapshot {
    let live = engine
        .library
        .live
        .snapshot()
        .into_iter()
        .filter(|f| f.live)
        .map(|file| {
            let (model, site) = match engine.recording_info(&file.path) {
                Some(r) => (r.username, r.site),
                None => model_from_path(Path::new(&file.path)).unwrap_or_else(|| (file_stem(&file.path), String::new())),
            };
            let created = std::fs::metadata(&file.path).ok().and_then(|m| m.created().ok());
            LiveRow { file, model, site, created }
        })
        .collect();
    Snapshot {
        cfg: engine.config(),
        folders: engine.library.folders(),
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

/// StreaMonitor stores recordings under `<Model> [<SITE TAG>]\...`; recover
/// the model and site from the nearest such folder.
pub fn model_from_path(path: &Path) -> Option<(String, String)> {
    path.parent()?.ancestors().find_map(|dir| {
        let name = dir.file_name()?.to_str()?.trim();
        let rest = name.strip_suffix(']')?;
        let (model, tag) = rest.rsplit_once('[')?;
        let (model, tag) = (model.trim(), tag.trim());
        (!model.is_empty() && !tag.is_empty()).then(|| (model.to_owned(), site_name(tag)))
    })
}

fn site_name(tag: &str) -> String {
    match tag.to_ascii_uppercase().as_str() {
        "SC" => "StripChat",
        "SCVR" => "StripChat VR",
        "CB" => "Chaturbate",
        "BC" => "BongaCams",
        "C4" => "Cam4",
        "CS" => "CamSoda",
        "MFC" => "MyFreeCams",
        "SM" => "Streamate",
        "F4F" => "Flirt4Free",
        _ => return tag.to_owned(),
    }
    .to_owned()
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
pub fn describe(health: Health, s: &StreamStats) -> (&'static str, Color32, String) {
    let idle = s.idle().as_secs();
    match health {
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

fn log_line(ev: &Event) -> LogLine {
    let (at, cat, level, text, extra) = match ev {
        Event::Request(r) => {
            let level = match r.status {
                500.. => Level::Error,
                400..=499 => Level::Warn,
                _ => Level::Info,
            };
            let detail = if r.detail.is_empty() { String::new() } else { format!("   {}", r.detail) };
            (r.at, Cat::Http, level, format!("{}  {} {}  {}{}", r.status, r.method, r.path, r.client, detail), format!("{:.1} ms", r.latency.as_secs_f64() * 1000.0))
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
}

impl SettingsDraft {
    fn from(cfg: &Config) -> SettingsDraft {
        SettingsDraft {
            cfg: cfg.clone(),
            settings_file: cfg.streamonitor.settings_file.as_ref().map(|p| p.display().to_string()).unwrap_or_default(),
            favorites: cfg.favorites_dir.display().to_string(),
        }
    }
    pub fn build(&self) -> Config {
        let mut c = self.cfg.clone();
        let f = self.settings_file.trim().trim_matches('"');
        c.streamonitor.settings_file = (!f.is_empty()).then(|| PathBuf::from(f));
        c.favorites_dir = PathBuf::from(self.favorites.trim().trim_matches('"'));
        c
    }
}

pub struct App {
    pub(crate) engine: Arc<Engine>,
    pub(crate) page: Page,
    pub(crate) banner: Option<String>,
    events: broadcast::Receiver<Event>,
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
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, engine: Arc<Engine>, banner: Option<String>, page: Page) -> App {
        t::apply(&cc.egui_ctx);
        let events = engine.hub.subscribe();
        let first = Arc::new(take_snapshot(&engine));
        let shared = Arc::new(Mutex::new(first.clone()));
        let stop = Arc::new(AtomicBool::new(false));

        // snapshot worker: folder states and live files need locks and stat()
        {
            let (engine, shared, stop, ctx) = (engine.clone(), shared.clone(), stop.clone(), cc.egui_ctx.clone());
            let _ = std::thread::Builder::new().name("gui-snapshot".into()).spawn(move || {
                while !stop.load(Relaxed) {
                    std::thread::sleep(Duration::from_millis(600));
                    *shared.lock() = Arc::new(take_snapshot(&engine));
                    ctx.request_repaint();
                }
            });
        }
        // thumbnail worker: preview pictures of recordings (HTTP or ffmpeg)
        let (thumb_tx, thumb_rx) = mpsc::channel();
        {
            let (engine, shared, stop, ctx) = (engine.clone(), shared.clone(), stop.clone(), cc.egui_ctx.clone());
            let _ = std::thread::Builder::new().name("gui-thumbs".into()).spawn(move || {
                let mut fetched: HashMap<String, Instant> = HashMap::new();
                while !stop.load(Relaxed) {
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
        App {
            engine,
            page,
            banner,
            events,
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
        }
    }

    /// Pull everything the workers produced since the last frame.
    fn pump(&mut self, ctx: &egui::Context) {
        loop {
            match self.events.try_recv() {
                Ok(ev) => {
                    if self.logs.len() == LOG_CAP {
                        self.logs.pop_front();
                    }
                    self.logs.push_back(log_line(&ev));
                    self.log_gen += 1;
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(_) => break,
            }
        }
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
        let (engine, tx) = (self.engine.clone(), self.toast_tx.clone());
        let _ = std::thread::Builder::new().name("gui-op".into()).spawn(move || {
            let add = |p: &Path| match engine.add_folder(p) {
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

    pub(crate) fn watchers(&self, path: &str) -> usize {
        self.engine.hub.streams().iter().filter(|s| !s.is_finished() && same_path(&s.path, Path::new(path))).count()
    }

    fn sidebar(&mut self, ui: &mut Ui, active: usize, stalled: usize) {
        ui.add_space(14.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.label(egui::RichText::new("StreaDLNA").size(19.0).strong());
                ui.label(t::faint(format!("\"{}\"", self.snap.cfg.name)));
            });
        });
        ui.add_space(16.0);
        let errors = self.logs.iter().rev().take(500).filter(|l| l.level == Level::Error).count();
        for page in Page::ALL {
            let badge = match page {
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
        self.toasts_ui(&ctx);
        self.drag_drop(&ctx);
        // sparklines and counters move once a second; no need to spin faster
        ctx.request_repaint_after(Duration::from_millis(if active > 0 { 330 } else { 800 }));
    }
}

/// Open the window and block until it is closed.
pub fn run(engine: Arc<Engine>, start_error: Option<String>, tab: Option<String>) -> Result<(), String> {
    let page = tab.as_deref().and_then(Page::parse).unwrap_or(Page::Dashboard);
    let title = format!("StreaDLNA - {}", engine.config().name);
    let viewport = egui::ViewportBuilder::default()
        .with_title(title.clone())
        .with_inner_size([1240.0, 800.0])
        .with_min_inner_size([980.0, 620.0])
        .with_drag_and_drop(true)
        .with_icon(Arc::new(t::app_icon()));
    let native = eframe::NativeOptions { viewport, vsync: true, depth_buffer: 0, stencil_buffer: 0, multisampling: 0, ..Default::default() };
    eframe::run_native(&title, native, Box::new(move |cc| Ok(Box::new(App::new(cc, engine, start_error, page))))).map_err(|e| e.to_string())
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
