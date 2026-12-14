//! The server engine: owns the configuration, the library, the diagnostics hub
//! and the network services. Both front ends (egui GUI and `--headless`) drive
//! the same [`Engine`]; every setting and folder change goes through it, is
//! persisted, and takes effect immediately.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use md5::{Digest, Md5};
use parking_lot::RwLock;

use crate::catalog::{self, Catalog};
use crate::cluster::{self, Cluster};
use crate::config::{same_path, Config, FolderConfig, Layout, Role};
use crate::library::Library;
use crate::roles;
use crate::metrics::Hub;
use crate::streamonitor::{self, SmStatus};
use crate::thumbs::Thumbs;
use crate::{http, ssdp};

/// .NET `new Guid(byte[16]).ToString()`: the first three groups are little-endian.
fn guid_from_bytes(b: [u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[3], b[2], b[1], b[0], b[5], b[4], b[7], b[6], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

/// Stable per machine + name, and identical to the id the C# server used, so
/// players do not accumulate duplicate servers after the switch.
pub fn device_uuid(machine: &str, name: &str) -> String {
    let h: [u8; 16] = Md5::digest(format!("StreaDLNA|{machine}|{name}").as_bytes()).into();
    format!("uuid:{}", guid_from_bytes(h))
}

/// The device id of a cluster group: the same on every machine, so whichever
/// instance is the main, players see one and the same server. It does not
/// depend on the friendly name, which can then be changed freely.
pub fn cluster_uuid(group: &str) -> String {
    device_uuid("cluster", &group.trim().to_lowercase())
}

pub fn machine_name() -> String {
    std::env::var("COMPUTERNAME").or_else(|_| std::env::var("HOSTNAME")).unwrap_or_else(|_| "localhost".into())
}

/// The address of the interface the default route uses (no packet is sent).
pub fn local_ip() -> Ipv4Addr {
    let probe = || -> std::io::Result<IpAddr> {
        let s = std::net::UdpSocket::bind("0.0.0.0:0")?;
        s.connect("8.8.8.8:65530")?;
        Ok(s.local_addr()?.ip())
    };
    match probe() {
        Ok(IpAddr::V4(ip)) if !ip.is_unspecified() => ip,
        _ => Ipv4Addr::LOCALHOST,
    }
}

pub struct Engine {
    pub hub: Arc<Hub>,
    pub library: Arc<Library>,
    pub thumbs: Thumbs,
    cfg: RwLock<Config>,
    config_path: Option<PathBuf>,
    pub uuid: String,
    pub local_ip: Ipv4Addr,
    port: AtomicU16,
    sm_status: RwLock<SmStatus>,
    sm_downloads: RwLock<Option<PathBuf>>,
    sm_recordings: RwLock<Vec<streamonitor::Recording>>,
    /// Separate API session for preview images (never blocks the poller).
    sm_preview: parking_lot::Mutex<Option<streamonitor::Client>>,
    ssdp_status: RwLock<String>,
    ssdp_announcer: parking_lot::Mutex<Option<ssdp::Announcer>>,
    /// Sorter's folders, when its config file was found (role detection).
    sorter: RwLock<Option<roles::SorterDirs>>,
    /// The browse tree, rebuilt when the library's update id (or what the
    /// cluster peers are recording) moves on.
    catalog: parking_lot::Mutex<Option<((u32, u32), Arc<Catalog>)>>,
    /// The other instances of this server's cluster group.
    pub cluster: Arc<Cluster>,
    pub started: Instant,
    stop: AtomicBool,
    /// The friendly name changed: say goodbye and hello again on SSDP so
    /// players fetch the description (and the new name) once more.
    reannounce: AtomicBool,
}

/// A started engine; dropping it does NOT stop the server, call [`Running::stop`].
pub struct Running {
    pub engine: Arc<Engine>,
    pub addr: SocketAddr,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    ssdp: Option<ssdp::Ssdp>,
}

impl Engine {
    /// `config_path = None` keeps everything in memory (tests).
    pub fn new(mut cfg: Config, config_path: Option<PathBuf>) -> Arc<Engine> {
        // the cluster group starts as the server's name and is then kept, so a
        // later rename neither changes the device id nor splits the group
        if cfg.cluster.group.trim().is_empty() && !cfg.name.trim().is_empty() {
            cfg.cluster.group = cfg.name.trim().to_owned();
            if let Some(p) = &config_path {
                let _ = cfg.save(p);
            }
        }
        let hub = Arc::new(Hub::new());
        let library = Library::new(hub.clone(), cfg.live.heuristic_secs);
        let group = cfg.cluster_group();
        let engine = Arc::new(Engine {
            uuid: if cfg.cluster.enabled { cluster_uuid(&group) } else { device_uuid(&machine_name(), &cfg.name) },
            cluster: Cluster::new(&group),
            local_ip: local_ip(),
            port: AtomicU16::new(cfg.port),
            hub,
            library,
            thumbs: Thumbs::default(),
            sm_status: RwLock::new(if cfg.streamonitor.enabled { SmStatus::Connecting } else { SmStatus::Disabled }),
            sm_downloads: RwLock::new(None),
            sm_recordings: RwLock::new(Vec::new()),
            sm_preview: parking_lot::Mutex::new(None),
            ssdp_status: RwLock::new("not started".into()),
            ssdp_announcer: parking_lot::Mutex::new(None),
            sorter: RwLock::new(None),
            catalog: parking_lot::Mutex::new(None),
            cfg: RwLock::new(cfg),
            config_path,
            started: Instant::now(),
            stop: AtomicBool::new(false),
            reannounce: AtomicBool::new(false),
        });
        engine.library.set_folders(&engine.cfg.read().folders.clone());
        engine.refresh_hints();
        engine
    }

    // ── roles and the browse tree ───────────────────────────────────────────

    /// Look again for Sorter's config file next to the shared folders
    /// (read-only; a few small file reads).
    pub fn refresh_hints(&self) {
        let folders: Vec<PathBuf> = self.cfg.read().folders.iter().map(|f| f.path.clone()).collect();
        let mut extra: Vec<PathBuf> = self.sm_downloads.read().as_ref().and_then(|d| d.parent().map(Path::to_path_buf)).into_iter().collect();
        if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
            extra.push(dir);
        }
        let found = roles::find_sorter_dirs(&folders, &extra);
        if *self.sorter.read() != found {
            *self.sorter.write() = found;
            self.library.bump();
        }
    }

    pub fn hints(&self) -> roles::Hints {
        roles::Hints { downloads: self.sm_downloads.read().clone(), sorter: self.sorter.read().clone() }
    }

    /// The role of a shared folder and whether it was chosen by hand.
    pub fn role_of(&self, path: &Path) -> (Role, bool) {
        let cfg = self.cfg.read();
        (roles::effective(&cfg, path, &self.hints()), cfg.roles.contains_key(&crate::config::norm(&path.to_string_lossy())))
    }

    /// Choose a folder's role by hand; `None` goes back to detection.
    pub fn set_role(&self, path: &Path, role: Option<Role>) {
        let key = crate::config::norm(&path.to_string_lossy());
        self.update_config(|c| {
            match role {
                Some(r) => c.roles.insert(key, r),
                None => c.roles.remove(&key),
            };
        });
    }

    /// The browse tree as players see it right now.
    pub fn catalog(&self) -> Arc<Catalog> {
        let id = (self.library.update_id(), self.cluster.version());
        let mut slot = self.catalog.lock();
        if let Some((at, c)) = &*slot {
            if *at == id {
                return c.clone();
            }
        }
        // recordings another instance is writing are served by that instance
        // (listed through the cluster): this one may see them through a share
        let remote: Vec<String> = self.cluster.remote_live_tails();
        let elsewhere = |p: &str| !remote.is_empty() && remote.contains(&cluster::tail(p));
        let cfg = self.config();
        let hints = self.hints();
        let mut folder_roles: Vec<(PathBuf, Role, roles::ViewKind)> = Vec::new();
        let mut role_of = |p: &Path| match folder_roles.iter().find(|(f, ..)| f == p) {
            Some((_, r, v)) => (*r, *v),
            None => {
                let rv = (roles::effective(&cfg, p, &hints), roles::view_kind(p, &hints));
                folder_roles.push((p.to_path_buf(), rv.0, rv.1));
                rv
            }
        };
        let mut sources = Vec::new();
        self.library.for_each_file_in_folder(|folder, f| {
            if elsewhere(&f.real) || elsewhere(&f.path) {
                return;
            }
            let (role, view) = role_of(folder);
            sources.push(catalog::Source { folder: folder.to_path_buf(), role, view, file: f.clone() });
        });
        let roots = self.library.roots().into_iter().map(|(path, items)| catalog::Root { role: role_of(&path).0, path, items }).collect();
        let live = self
            .library
            .live_files()
            .into_iter()
            .filter(|f| !elsewhere(&f.real) && !elsewhere(&f.path))
            .map(|file| {
                let model = self.recording_info(&file.real).map(|r| r.username).or_else(|| crate::live::model_from_path(Path::new(&file.path)).map(|(m, _)| m)).unwrap_or_default();
                catalog::LiveEntry { file, model }
            })
            .collect();
        let opts = catalog::Options { layout: cfg.layout, emoji: cfg.emoji, titles: cfg.titles, always_live: cfg.layout == Layout::Curated || cfg.streamonitor.enabled };
        let main_name = |m: &str| hints.sorter.as_ref().and_then(|s| s.main_name(m)).map(str::to_owned);
        let built = Arc::new(Catalog::build_aliased(opts, &main_name, sources, roots, live, &|p| crate::library::file_identity(p), chrono::Local::now().naive_local()));
        *slot = Some((id, built.clone()));
        built
    }

    // ── cluster ─────────────────────────────────────────────────────────────

    /// The update id players see: this library's, moved on by the peers' as
    /// well while they are merged in (only the main merges them).
    pub fn update_id(&self) -> u32 {
        let own = self.library.update_id();
        if self.cluster.is_main() { own.wrapping_add(self.cluster.peers_update()).wrapping_add(self.cluster.version()) } else { own }
    }

    /// What this instance tells the other instances of its cluster.
    pub fn hello(&self) -> cluster::Hello {
        let cfg = self.cfg.read();
        let mut ips: Vec<String> = ssdp::lan_ipv4s().into_iter().map(|i| i.to_string()).collect();
        if !ips.contains(&self.local_ip.to_string()) {
            ips.insert(0, self.local_ip.to_string());
        }
        let live = self.library.live_files().into_iter().filter(|f| !f.real.is_empty()).map(|f| f.real).collect();
        cluster::Hello {
            proto: cluster::PROTO,
            group: cfg.cluster_group(),
            name: cfg.name.clone(),
            machine: machine_name(),
            instance: self.cluster.instance,
            priority: cfg.cluster.priority,
            port: self.port(),
            ips,
            update_id: self.library.update_id(),
            live,
            main: self.cluster.is_main(),
        }
    }

    fn cluster_local(&self) -> cluster::Local {
        let cfg = self.cfg.read();
        cluster::Local {
            enabled: cfg.cluster.enabled && cfg.ssdp,
            group: cfg.cluster_group(),
            machine: machine_name(),
            priority: cfg.cluster.priority,
            port: self.port(),
            manual: cfg.cluster.peers.clone(),
        }
    }

    // ── pause ───────────────────────────────────────────────────────────────

    pub fn paused(&self) -> bool {
        self.hub.paused()
    }

    /// Pause: say goodbye on SSDP, refuse requests and end the streams; the
    /// library, the watcher and the StreaMonitor link keep running. Resume
    /// announces the server again. Returns the announcement to await.
    pub fn set_paused(&self, on: bool) -> impl std::future::Future<Output = ()> + Send + 'static {
        let was = self.hub.paused();
        let active = self.hub.active_streams();
        self.hub.set_paused(on);
        if was != on {
            self.hub.info(if on { format!("server paused ({active} streams ended)") } else { "server resumed".to_owned() });
        }
        let announcer = self.ssdp_announcer.lock().clone().filter(|_| was != on);
        async move {
            if let Some(a) = announcer {
                a.announce(!on).await;
            }
        }
    }

    pub fn config(&self) -> Config {
        self.cfg.read().clone()
    }

    pub fn config_path(&self) -> Option<&Path> {
        self.config_path.as_deref()
    }

    /// The port actually bound (differs from the configured one for port 0).
    pub fn port(&self) -> u16 {
        self.port.load(Relaxed)
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.local_ip, self.port())
    }

    pub fn streamonitor_status(&self) -> SmStatus {
        self.sm_status.read().clone()
    }

    /// StreaMonitor's downloads directory, when known (API or settings file).
    pub fn streamonitor_downloads(&self) -> Option<PathBuf> {
        self.sm_downloads.read().clone()
    }

    /// Everything StreaMonitor reported as recording at the last poll.
    pub fn recordings(&self) -> Vec<streamonitor::Recording> {
        self.sm_recordings.read().clone()
    }

    /// Absolute path of a file StreaMonitor reported (it may report paths
    /// relative to its downloads directory).
    pub fn recording_path(&self, file: &str) -> Option<PathBuf> {
        let p = Path::new(file);
        if p.is_absolute() {
            return Some(p.to_path_buf());
        }
        let rel = file.trim_start_matches(".\\").trim_start_matches("./").trim_start_matches(['\\', '/']);
        self.sm_downloads.read().as_ref().map(|d| d.join(rel))
    }

    /// What StreaMonitor says about a file it is recording (model, site).
    pub fn recording_info(&self, path: &str) -> Option<streamonitor::Recording> {
        let n = crate::config::norm(path);
        self.sm_recordings.read().iter().find(|r| crate::live::suffix_match(&n, &crate::config::norm(&r.file))).cloned()
    }

    /// A current picture of a recording in progress: StreaMonitor's latest
    /// preview frame when it has one, else a frame grabbed near the end of the
    /// file. Blocking (network / decoding): call from a worker thread.
    pub fn live_preview(&self, path: &str) -> Option<Vec<u8>> {
        if let Some(rec) = self.recording_info(path) {
            let cfg = self.cfg.read().streamonitor.clone();
            let mut slot = self.sm_preview.lock();
            if !slot.as_ref().is_some_and(|c| c.matches(&cfg)) {
                *slot = None;
            }
            if let Some(jpg) = slot.get_or_insert_with(|| streamonitor::Client::new(&cfg)).preview(&rec.username, &rec.site) {
                return Some(jpg);
            }
        }
        let age = std::fs::metadata(path).ok().and_then(|m| m.created().ok()).and_then(|c| c.elapsed().ok()).map_or(0.0, |d| d.as_secs_f64());
        // a little before the live edge; fall back to the first frame
        self.thumbs.grab(path, (age * 0.9 - 2.0).max(0.0) as i32).or_else(|| self.thumbs.grab(path, 0))
    }

    pub fn ssdp_status(&self) -> String {
        self.ssdp_status.read().clone()
    }

    /// Change the configuration; saved and applied at once (only the HTTP
    /// port waits for a restart).
    pub fn update_config(&self, f: impl FnOnce(&mut Config)) {
        let (new, folders_changed) = {
            let mut cfg = self.cfg.write();
            let before = cfg.folders.clone();
            let name_before = cfg.name.clone();
            f(&mut cfg);
            if cfg.name.trim().is_empty() {
                cfg.name = name_before.clone();
            }
            if cfg.name != name_before {
                self.hub.info(format!("name shown on players: {}", cfg.name));
                self.reannounce.store(true, Relaxed);
            }
            (cfg.clone(), before != cfg.folders)
        };
        self.library.live.set_heuristic_secs(new.live.heuristic_secs);
        if folders_changed {
            self.library.set_folders(&new.folders);
            self.refresh_hints();
        }
        // layout, titles and roles change what a Browse returns
        self.library.bump();
        if !new.streamonitor.enabled {
            *self.sm_status.write() = SmStatus::Disabled;
            self.library.live.set_api_files(Vec::new());
        }
        if let Some(p) = &self.config_path {
            if let Err(e) = new.save(p) {
                self.hub.error(format!("cannot save {}: {e}", p.display()));
            }
        }
    }

    pub fn add_folder(&self, path: &Path) -> Result<(), String> {
        let path = PathBuf::from(path.to_string_lossy().trim().trim_matches('"'));
        if path.as_os_str().is_empty() || !path.is_dir() {
            return Err(format!("Not a folder: {}", path.display()));
        }
        if self.cfg.read().has_folder(&path) {
            return Err(format!("Already shared: {}", path.display()));
        }
        self.hub.info(format!("folder added: {}", path.display()));
        self.update_config(|c| {
            c.streamonitor.not_auto.retain(|n| !same_path(n, &path));
            c.folders.push(FolderConfig { path, enabled: true })
        });
        Ok(())
    }

    pub fn remove_folder(&self, path: &Path) -> bool {
        let had = self.cfg.read().has_folder(path);
        if had {
            self.hub.info(format!("folder removed: {}", path.display()));
            self.update_config(|c| {
                c.folders.retain(|f| !same_path(&f.path, path));
                // removed by hand: the automatic sharing must not bring it back
                if !c.streamonitor.not_auto.iter().any(|n| same_path(n, path)) {
                    c.streamonitor.not_auto.push(path.to_path_buf());
                }
            });
        }
        had
    }

    pub fn set_folder_enabled(&self, path: &Path, enabled: bool) {
        self.update_config(|c| {
            for f in c.folders.iter_mut().filter(|f| same_path(&f.path, path)) {
                f.enabled = enabled;
            }
        });
    }

    /// Rescan one folder, or all of them.
    pub fn rescan(&self, path: Option<&Path>) {
        self.library.rescan(path);
    }

    /// Bind the HTTP listener and start SSDP and the background workers.
    pub async fn start(self: &Arc<Self>) -> std::io::Result<Running> {
        let cfg = self.config();
        // the port this engine was created with (a later change in the
        // settings applies to the next start of the program)
        let listener = tokio::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, self.port()))).await?;
        let addr = listener.local_addr()?;
        self.port.store(addr.port(), Relaxed);
        self.stop.store(false, Relaxed);

        let mut tasks = Vec::new();
        let engine = self.clone();
        tasks.push(tokio::spawn(async move {
            if let Err(e) = http::serve(engine.clone(), listener).await {
                engine.hub.error(format!("HTTP server stopped: {e}"));
            }
        }));

        // SSDP failure is not fatal: clients can still be pointed at the URL.
        let ssdp = if cfg.ssdp {
            // fused with other instances: find them before saying anything, so a
            // member does not briefly announce itself as the server
            if cfg.cluster.enabled {
                let (e2, local) = (self.clone(), self.cluster_local());
                let _ = tokio::task::spawn_blocking(move || e2.cluster.tick(&local)).await;
            }
            match ssdp::Ssdp::start(self.local_ip, addr.port(), &self.uuid, self.hub.clone(), self.cluster.beacon.clone()).await {
                Ok(s) => {
                    *self.ssdp_status.write() = format!("advertising on {}", self.local_ip);
                    *self.ssdp_announcer.lock() = Some(s.announcer());
                    // In a cluster players must forget the id this instance had
                    // on its own (otherwise they list the server once per PC plus
                    // the cluster). Repeated for the 30 minutes a player may cache it.
                    let own = device_uuid(&machine_name(), &cfg.name);
                    if cfg.cluster.enabled && own != self.uuid {
                        let a = s.announcer();
                        tasks.push(tokio::spawn(async move {
                            for _ in 0..31 {
                                a.retire(&own).await;
                                tokio::time::sleep(Duration::from_secs(60)).await;
                            }
                        }));
                    }
                    Some(s)
                }
                Err(e) => {
                    *self.ssdp_status.write() = format!("unavailable: {e}");
                    self.hub.error(format!("SSDP unavailable ({e}); discovery is off, the server still works at {}", self.base_url()));
                    None
                }
            }
        } else {
            *self.ssdp_status.write() = "disabled".into();
            None
        };

        // once a second: throughput samples, live-file polling, periodic rescans
        let engine = self.clone();
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut last = Instant::now();
            let mut last_rescan = Instant::now();
            let mut ticks = 0u64;
            loop {
                tick.tick().await;
                engine.hub.sample(last.elapsed(), Duration::from_secs(120));
                last = Instant::now();
                let e2 = engine.clone();
                ticks += 1;
                let _ = tokio::task::spawn_blocking(move || {
                    e2.library.live.poll();
                    // a recording started or ended: players get a new update id
                    e2.library.sync_live();
                    if ticks % 60 == 0 {
                        e2.refresh_hints();
                    }
                    // files and folders deleted or added where the watcher is
                    // blind (shares, linked folders): re-read just those dirs
                    if ticks % 15 == 0 {
                        let n = e2.library.verify();
                        if n > 0 {
                            e2.hub.info(format!("{n} changed folder(s) re-read"));
                        }
                    }
                })
                .await;
                let every = engine.cfg.read().rescan_minutes;
                if every > 0 && last_rescan.elapsed() >= Duration::from_secs(every * 60) {
                    last_rescan = Instant::now();
                    engine.library.rescan(None);
                }
            }
        }));

        // the cluster: keep up with the other instances; take over or step back
        // as the main and tell the players
        let engine = self.clone();
        tasks.push(tokio::spawn(async move {
            let mut was_alone = true;
            loop {
                let (e2, local) = (engine.clone(), engine.cluster_local());
                let changed = tokio::task::spawn_blocking(move || e2.cluster.tick(&local)).await.ok().flatten();
                let peers = engine.cluster.peers();
                if peers.is_empty() != was_alone {
                    was_alone = peers.is_empty();
                    if was_alone {
                        engine.hub.info("cluster: no other instance answers; serving alone");
                    } else {
                        let names: Vec<String> = peers.iter().map(|p| format!("{} at {}", p.hello.machine, p.url)).collect();
                        engine.hub.info(format!("cluster: fused with {}", names.join(", ")));
                    }
                }
                if let Some(main) = changed {
                    let announcer = engine.ssdp_announcer.lock().clone();
                    if main {
                        engine.hub.info("cluster: this instance is now the main (players connect here)");
                    } else {
                        engine.hub.info("cluster: another instance is the main; this one serves its files through it");
                    }
                    if let Some(a) = announcer {
                        if !engine.hub.paused() {
                            a.announce_now(main).await;
                        }
                    }
                    engine.library.bump();
                }
                if engine.reannounce.swap(false, Relaxed) && engine.cluster.is_main() && !engine.hub.paused() {
                    let announcer = engine.ssdp_announcer.lock().clone();
                    if let Some(a) = announcer {
                        a.announce_now(false).await;
                        a.announce_now(true).await;
                    }
                }
                tokio::time::sleep(Cluster::interval()).await;
            }
        }));

        let engine = self.clone();
        let spawned = std::thread::Builder::new().name("streamonitor".into()).spawn(move || engine.streamonitor_loop());
        if let Err(e) = spawned {
            self.hub.error(format!("cannot start StreaMonitor poller: {e}"));
        }

        self.hub.info(format!("{} serving at {} ({})", cfg.name, self.base_url(), self.uuid));
        Ok(Running { engine: self.clone(), addr, tasks, ssdp })
    }

    /// Poll StreaMonitor for the files being recorded and for its downloads dir.
    fn streamonitor_loop(self: Arc<Self>) {
        let mut client: Option<streamonitor::Client> = None;
        let mut last_error = String::new();
        let mut next_dir_check = Instant::now();
        let mut failures = 0u32;
        while !self.stop.load(Relaxed) {
            let cfg = self.cfg.read().streamonitor.clone();
            if !cfg.enabled {
                client = None;
                std::thread::sleep(Duration::from_millis(500));
                continue;
            }
            if !client.as_ref().is_some_and(|c| c.matches(&cfg)) {
                client = None; // endpoint or credentials changed
            }
            let c = client.get_or_insert_with(|| streamonitor::Client::new(&cfg));
            match c.poll() {
                Ok((bots, recs)) => {
                    let files: Vec<String> = recs.iter().map(|r| r.file.clone()).collect();
                    *self.sm_recordings.write() = recs;
                    // Track every reported file, shared or not, so its growth
                    // (and a recorder that stops writing) is visible.
                    for f in &files {
                        if let Some(p) = self.recording_path(f).filter(|p| p.is_file()) {
                            self.library.live.observe(&p.to_string_lossy(), std::fs::metadata(&p).map_or(0, |m| m.len()));
                        }
                    }
                    if !last_error.is_empty() || *self.sm_status.read() == SmStatus::Connecting {
                        self.hub.info(format!("StreaMonitor connected at {} ({bots} bots)", cfg.base_url));
                        last_error.clear();
                    }
                    *self.sm_status.write() = SmStatus::Connected { bots, recording: files.len() };
                    self.library.live.set_api_files(files);
                }
                Err(e) => {
                    let absent = e == streamonitor::NOT_RUNNING;
                    if e != last_error {
                        if absent {
                            self.hub.info(format!("No StreaMonitor at {} on this PC; live files here are detected by growth", cfg.base_url));
                        } else {
                            self.hub.warn(format!("StreaMonitor API: {e} (live files are detected by growth only)"));
                        }
                        last_error = e.clone();
                    }
                    *self.sm_status.write() = if absent { SmStatus::NotRunning } else { SmStatus::Error(e) };
                    self.sm_recordings.write().clear();
                    self.library.live.set_api_files(Vec::new());
                }
            }
            // downloads dir: API first (authoritative), settings file as fallback
            if Instant::now() >= next_dir_check {
                next_dir_check = Instant::now() + Duration::from_secs(30);
                let settings = streamonitor::find_settings(&cfg);
                let from_api = c.downloads_dir().ok().flatten().map(PathBuf::from);
                let dir = match from_api {
                    Some(d) if d.is_absolute() => Some(d),
                    // relative to StreaMonitor's working directory, which only the settings file reveals
                    Some(d) => settings.as_ref().and_then(|s| s.file.parent().map(|b| b.join(&d))),
                    None => settings.and_then(|s| s.downloads_dir),
                };
                if let Some(d) = dir.filter(|d| d.is_dir()) {
                    if self.sm_downloads.read().as_ref() != Some(&d) {
                        *self.sm_downloads.write() = Some(d.clone());
                        self.refresh_hints();
                        self.library.bump(); // the downloads role is known now
                    }
                    let skipped = |p: &Path| cfg.not_auto.iter().any(|n| same_path(n, p));
                    if cfg.auto_add_downloads_dir && !self.cfg.read().has_folder(&d) && !skipped(&d) {
                        match self.add_folder(&d) {
                            Ok(()) => self.hub.info(format!("sharing StreaMonitor downloads folder {}", d.display())),
                            Err(e) => self.hub.warn(e),
                        }
                    }
                    // unprocessed, unprocessed-2, To Check...: new ones as they appear
                    if cfg.auto_add_pipeline_dirs {
                        for p in roles::pipeline_siblings(&d) {
                            if !self.cfg.read().has_folder(&p) && !skipped(&p) && self.add_folder(&p).is_ok() {
                                self.hub.info(format!("sharing pipeline folder {}", p.display()));
                            }
                        }
                    }
                }
            }
            // back off while StreaMonitor is down / rejects the login (no log spam on its side)
            failures = if last_error.is_empty() { 0 } else { (failures + 1).min(5) };
            let wait = Duration::from_secs((cfg.poll_secs.clamp(1, 60) << failures).min(60));
            let t = Instant::now();
            while t.elapsed() < wait && !self.stop.load(Relaxed) {
                std::thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

impl Running {
    /// Say goodbye on SSDP and stop serving.
    pub async fn stop(self) {
        self.engine.stop.store(true, Relaxed);
        if let Some(s) = self.ssdp {
            s.shutdown().await;
        }
        for t in &self.tasks {
            t.abort();
        }
        self.engine.hub.info("server stopped");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uuid_is_stable_and_matches_the_dotnet_layout() {
        assert_eq!(device_uuid("PC", "StreaMonitor"), device_uuid("PC", "StreaMonitor"));
        assert_ne!(device_uuid("PC", "StreaMonitor"), device_uuid("PC", "Movies"));
        let h: [u8; 16] = Md5::digest(b"StreaDLNA|PC|StreaMonitor").into();
        let u = device_uuid("PC", "StreaMonitor");
        assert!(u.starts_with("uuid:"));
        // first group is the first four hash bytes reversed
        assert_eq!(&u[5..13], format!("{:02x}{:02x}{:02x}{:02x}", h[3], h[2], h[1], h[0]));
        assert_eq!(u.len(), 5 + 36);
    }

    #[test]
    fn folder_changes_persist_and_apply() {
        let dir = tempfile::tempdir().unwrap();
        let media = tempfile::tempdir().unwrap();
        std::fs::write(media.path().join("a.mkv"), b"x").unwrap();
        let cfg_path = dir.path().join("c.json");
        let mut cfg = Config::default();
        cfg.streamonitor.enabled = false;
        let e = Engine::new(cfg, Some(cfg_path.clone()));

        assert!(e.add_folder(Path::new("Z:\\definitely\\missing")).is_err());
        e.add_folder(media.path()).unwrap();
        assert!(e.add_folder(media.path()).unwrap_err().contains("Already shared"));
        let saved = Config::load(&cfg_path).unwrap().unwrap();
        assert_eq!(saved.folders, vec![FolderConfig { path: media.path().into(), enabled: true }]);
        assert_eq!(e.library.folders().len(), 1);

        e.set_folder_enabled(media.path(), false);
        assert!(!Config::load(&cfg_path).unwrap().unwrap().folders[0].enabled);
        assert!(!e.library.folders()[0].enabled);

        assert!(e.remove_folder(media.path()));
        assert!(!e.remove_folder(media.path()));
        assert!(Config::load(&cfg_path).unwrap().unwrap().folders.is_empty());
        assert!(e.library.folders().is_empty());
    }
}
