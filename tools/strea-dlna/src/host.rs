//! Several DLNA servers in one process.
//!
//! Each server is an [`Engine`] with its own name, port, UUID, folders and
//! config file; the [`Host`] starts and stops them and remembers which ones
//! exist (`strea-dlna.app.json`). A fresh install gets "StreaMonitor" and
//! "Movies" and takes over the folder lists of the C# server's
//! `roots.<name>.txt` files, which are only read.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::{Mutex, RwLock};

use crate::config::{app_data_dir, default_app_config_path, new_profile, safe_name, AppConfig, Cli, Config, Layout, DEFAULT_SERVERS};
use crate::engine::{Engine, Running};

pub struct Server {
    pub engine: Arc<Engine>,
    running: Mutex<Option<Running>>,
    /// Why the server is not listening (port in use).
    error: Mutex<Option<String>>,
}

impl Server {
    fn new(engine: Arc<Engine>) -> Arc<Server> {
        Arc::new(Server { engine, running: Mutex::new(None), error: Mutex::new(None) })
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().clone()
    }

    pub fn listening(&self) -> bool {
        self.running.lock().is_some()
    }
}

pub struct Host {
    rt: tokio::runtime::Handle,
    /// `None`: a single server given on the command line; nothing to persist.
    app_path: Option<PathBuf>,
    app: RwLock<AppConfig>,
    servers: RwLock<Vec<Arc<Server>>>,
}

/// Where the profiles of a fresh install come from: (config to start with,
/// file to save it to), one per default server. Existing per-server config
/// files win over the old roots files. Nothing is written here.
pub fn first_run_profiles(dir: &Path, old_roots_dir: &Path) -> Vec<(Config, PathBuf)> {
    DEFAULT_SERVERS
        .iter()
        .map(|(name, port, layout)| {
            let file = dir.join(format!("strea-dlna.{}.json", safe_name(name)));
            let cfg = match Config::load(&file) {
                Ok(Some(mut c)) => {
                    // a config written before layouts existed: the recordings server gets the curated one
                    if *layout == Layout::Curated && !std::fs::read_to_string(&file).is_ok_and(|t| t.contains("\"layout\"")) {
                        c.layout = Layout::Curated;
                    }
                    c
                }
                _ => {
                    let roots = std::fs::read_to_string(old_roots_dir.join(format!("roots.{}.txt", safe_name(name)))).ok();
                    new_profile(name, *port, *layout, roots.as_deref())
                }
            };
            (cfg, file)
        })
        .collect()
}

impl Host {
    /// Load the servers (creating the default ones on a first run) without
    /// starting them. `Err`: a config file exists but cannot be read; it is
    /// never overwritten.
    pub fn load(cli: &Cli, rt: tokio::runtime::Handle) -> Result<Arc<Host>, String> {
        if cli.single_server() {
            let path = cli.config_path();
            let mut cfg = Config::load(&path)?.unwrap_or_default();
            if !path.exists() && cli.config.is_none() {
                let name = cli.name.as_deref().unwrap_or(&cfg.name);
                if let Ok(text) = std::fs::read_to_string(app_data_dir().join(format!("roots.{}.txt", safe_name(name)))) {
                    cfg.folders = crate::config::folders_from_roots_file(&text);
                }
            }
            cli.apply(&mut cfg);
            let engine = Engine::new(cfg, Some(path));
            engine.update_config(|_| {}); // persist what the command line merged in
            return Ok(Arc::new(Host { rt, app_path: None, app: RwLock::new(AppConfig::default()), servers: RwLock::new(vec![Server::new(engine)]) }));
        }

        let app_path = cli.app_config.clone().unwrap_or_else(default_app_config_path);
        let dir = app_path.parent().map(Path::to_path_buf).unwrap_or_default();
        let (app, profiles) = match AppConfig::load(&app_path)? {
            Some(app) => {
                let mut profiles = Vec::new();
                for rel in &app.servers {
                    let file = if rel.is_absolute() { rel.clone() } else { dir.join(rel) };
                    let cfg = Config::load(&file)?.unwrap_or_else(|| {
                        let name = file.file_stem().map(|s| s.to_string_lossy().trim_start_matches("strea-dlna.").to_owned()).unwrap_or_default();
                        Config { name, ..Default::default() }
                    });
                    profiles.push((cfg, file));
                }
                (app, profiles)
            }
            None => {
                let profiles = first_run_profiles(&dir, &app_data_dir());
                let app = AppConfig { servers: profiles.iter().map(|(_, f)| PathBuf::from(f.file_name().unwrap_or_default())).collect(), ..Default::default() };
                app.save(&app_path).map_err(|e| format!("{}: {e}", app_path.display()))?;
                (app, profiles)
            }
        };
        let servers = profiles
            .into_iter()
            .map(|(mut cfg, file)| {
                // command-line switches that make sense for every server
                if cli.no_ssdp {
                    cfg.ssdp = false;
                }
                if cli.no_streamonitor {
                    cfg.streamonitor.enabled = false;
                }
                let saved_port = cfg.port;
                cfg.port = cfg.port.wrapping_add(cli.port_offset);
                let engine = Engine::new(cfg, Some(file));
                // the shifted port is for this run only
                engine.update_config(|c| c.port = saved_port);
                Server::new(engine)
            })
            .collect();
        Ok(Arc::new(Host { rt, app_path: Some(app_path), app: RwLock::new(app), servers: RwLock::new(servers) }))
    }

    /// A host around engines that already exist (tests).
    pub fn with_engines(engines: Vec<Arc<Engine>>, rt: tokio::runtime::Handle) -> Arc<Host> {
        Arc::new(Host { rt, app_path: None, app: RwLock::new(AppConfig::default()), servers: RwLock::new(engines.into_iter().map(Server::new).collect()) })
    }

    pub fn runtime(&self) -> &tokio::runtime::Handle {
        &self.rt
    }

    pub fn servers(&self) -> Vec<Arc<Server>> {
        self.servers.read().clone()
    }

    /// Servers can be added and removed (not in single-server mode).
    pub fn multi(&self) -> bool {
        self.app_path.is_some()
    }

    fn start_one(&self, s: &Server) {
        if s.running.lock().is_some() {
            return;
        }
        let port = s.engine.port();
        match self.rt.block_on(s.engine.start()) {
            Ok(r) => {
                *s.running.lock() = Some(r);
                *s.error.lock() = None;
            }
            Err(e) => {
                s.engine.hub.error(format!("cannot listen on port {port}: {e}"));
                *s.error.lock() = Some(format!("Cannot listen on port {port} (already in use?). Change the port in Settings and restart."));
            }
        }
    }

    fn stop_one(&self, s: &Server) {
        let running = s.running.lock().take();
        if let Some(r) = running {
            self.rt.block_on(r.stop());
        }
    }

    /// Start every server. Must not be called from a runtime thread.
    pub fn start_all(&self) {
        for s in self.servers() {
            self.start_one(&s);
        }
    }

    pub fn stop_all(&self) {
        for s in self.servers() {
            self.stop_one(&s);
        }
    }

    // ── pause ───────────────────────────────────────────────────────────────

    pub fn paused(&self) -> bool {
        let servers = self.servers.read();
        !servers.is_empty() && servers.iter().all(|s| s.engine.paused())
    }

    /// Pause or resume every server (they keep indexing and watching).
    pub fn set_paused(&self, on: bool) {
        for s in self.servers() {
            self.rt.spawn(s.engine.set_paused(on));
        }
    }

    // ── tray setting ────────────────────────────────────────────────────────

    pub fn to_tray(&self) -> bool {
        self.app.read().to_tray
    }

    pub fn set_to_tray(&self, on: bool) {
        self.app.write().to_tray = on;
        self.save_app();
    }

    fn save_app(&self) {
        if let Some(p) = &self.app_path {
            let app = self.app.read().clone();
            if let Err(e) = app.save(p) {
                if let Some(s) = self.servers.read().first() {
                    s.engine.hub.error(format!("cannot save {}: {e}", p.display()));
                }
            }
        }
    }

    // ── servers ─────────────────────────────────────────────────────────────

    /// Add a server and start it. Must not be called from a runtime thread.
    pub fn add_server(&self, name: &str, port: u16, layout: Layout) -> Result<Arc<Server>, String> {
        let name = name.trim();
        let Some(app_path) = &self.app_path else { return Err("This instance runs a single server.".into()) };
        if name.is_empty() {
            return Err("Give the server a name.".into());
        }
        let taken = self.servers.read().iter().map(|s| s.engine.config()).any(|c| c.name.eq_ignore_ascii_case(name) || (port != 0 && c.port == port));
        if taken {
            return Err(format!("There already is a server named \"{name}\" or on port {port}."));
        }
        let file_name = format!("strea-dlna.{}.json", safe_name(name));
        let file = app_path.parent().map(|d| d.join(&file_name)).unwrap_or_else(|| PathBuf::from(&file_name));
        // a config left over from an earlier server of that name is reused
        let cfg = match Config::load(&file) {
            Ok(Some(mut c)) => {
                c.name = name.to_owned();
                c.port = port;
                c
            }
            _ => new_profile(name, port, layout, None),
        };
        let engine = Engine::new(cfg, Some(file));
        engine.update_config(|_| {});
        let server = Server::new(engine);
        self.start_one(&server);
        self.servers.write().push(server.clone());
        self.app.write().servers.push(PathBuf::from(file_name));
        self.save_app();
        Ok(server)
    }

    /// Stop a server and forget it. Its config file is kept, so adding a
    /// server of the same name later brings its folders back.
    pub fn remove_server(&self, server: &Arc<Server>) -> bool {
        let Some(i) = self.servers.read().iter().position(|s| Arc::ptr_eq(s, server)) else { return false };
        if self.app_path.is_none() || self.servers.read().len() <= 1 {
            return false;
        }
        self.stop_one(server);
        self.servers.write().remove(i);
        let mut app = self.app.write();
        if i < app.servers.len() {
            app.servers.remove(i);
        }
        drop(app);
        self.save_app();
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_run_takes_over_the_old_folder_lists() {
        let dir = tempfile::tempdir().unwrap();
        let old = tempfile::tempdir().unwrap();
        std::fs::write(old.path().join("roots.StreaMonitor.txt"), "F:\\StripChat\r\nC:\\SM\\downloads\r\n").unwrap();
        std::fs::write(old.path().join("roots.Movies.txt"), "").unwrap();
        std::fs::write(old.path().join("roots.Dbg.txt"), "X:\\dbg\r\n").unwrap();
        let p = first_run_profiles(dir.path(), old.path());
        assert_eq!(p.len(), 2);
        let (sm, movies) = (&p[0].0, &p[1].0);
        assert_eq!((sm.name.as_str(), sm.port, sm.layout), ("StreaMonitor", 8200, Layout::Curated));
        assert_eq!(sm.folders.iter().map(|f| f.path.to_string_lossy().into_owned()).collect::<Vec<_>>(), ["F:\\StripChat", "C:\\SM\\downloads"]);
        assert!(sm.streamonitor.enabled);
        assert_eq!((movies.name.as_str(), movies.port, movies.layout), ("Movies", 8201, Layout::Folders));
        assert!(movies.folders.is_empty() && !movies.streamonitor.enabled);
        assert_eq!(p[0].1, dir.path().join("strea-dlna.StreaMonitor.json"));
        // nothing was written, the old files are untouched
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(old.path()).unwrap().count(), 3);

        // an existing per-server config wins over the roots file
        let mut mine = Config { name: "StreaMonitor".into(), port: 9000, ..Default::default() };
        mine.folders = crate::config::folders_from_roots_file("D:\\mine");
        mine.save(&p[0].1).unwrap();
        let again = first_run_profiles(dir.path(), old.path());
        assert_eq!(again[0].0.port, 9000);
        assert_eq!(again[0].0.folders.len(), 1);
    }

    #[test]
    fn servers_are_listed_added_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
        let cli = Cli { app_config: Some(dir.path().join("app.json")), no_ssdp: true, no_streamonitor: true, port_offset: 0, ..Default::default() };
        // a prepared app file, so the test never binds the real default ports
        let mut a = Config { name: "A".into(), port: 0, ..Default::default() };
        a.streamonitor.enabled = false;
        a.save(&dir.path().join("strea-dlna.A.json")).unwrap();
        AppConfig { servers: vec!["strea-dlna.A.json".into()], to_tray: true }.save(&dir.path().join("app.json")).unwrap();

        let host = Host::load(&cli, rt.handle().clone()).unwrap();
        assert!(host.multi() && host.to_tray());
        assert_eq!(host.servers().len(), 1);
        host.start_all();
        assert!(host.servers()[0].listening() && host.servers()[0].error().is_none());

        let b = host.add_server("B", 0, Layout::Folders).unwrap();
        assert!(b.listening());
        assert_ne!(b.engine.uuid, host.servers()[0].engine.uuid);
        assert_ne!(b.engine.port(), host.servers()[0].engine.port());
        assert!(host.add_server("b", 0, Layout::Folders).is_err());
        assert!(host.add_server("  ", 0, Layout::Folders).is_err());
        host.set_to_tray(false);
        let saved = AppConfig::load(&dir.path().join("app.json")).unwrap().unwrap();
        assert_eq!(saved.servers, vec![PathBuf::from("strea-dlna.A.json"), PathBuf::from("strea-dlna.B.json")]);
        assert!(!saved.to_tray);

        assert!(!host.paused());
        host.set_paused(true);
        assert!(host.paused());
        host.set_paused(false);

        assert!(host.remove_server(&b));
        assert!(!b.listening());
        assert_eq!(host.servers().len(), 1);
        // the last server stays
        let last = host.servers()[0].clone();
        assert!(!host.remove_server(&last));
        assert!(dir.path().join("strea-dlna.B.json").exists(), "the removed server's config is kept");
        host.stop_all();
    }
}
