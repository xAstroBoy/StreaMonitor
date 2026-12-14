//! Persisted configuration (JSON) and command-line options.
//!
//! The config file is the single source of truth for the library folders; the
//! GUI and the `/api/folders` endpoint both edit it through [`crate::engine::Engine`],
//! which saves it atomically after every change.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderConfig {
    pub path: PathBuf,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

/// How a recording that is still growing is presented to a player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LiveMode {
    /// Plain GET -> chunked body with no length that follows the file tail and
    /// ends cleanly; any request carrying a `Range` header -> fixed 1 TB virtual
    /// size with patched MKV duration / virtual Cues (what SKYBOX and FFmpeg need
    /// to treat the stream as seekable).
    Auto,
    /// Never advertise a virtual size: open-ended requests are chunked tail-follow.
    Chunked,
    /// Always advertise the virtual size, even without a `Range` header.
    VirtualSize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveConfig {
    pub mode: LiveMode,
    /// End a tail-following response once the file has not grown for this long
    /// (and StreaMonitor no longer reports it as recording).
    pub idle_end_secs: u64,
    /// Fallback heuristic: a file whose size/mtime changed within this many
    /// seconds counts as "still recording".
    pub heuristic_secs: u64,
}

impl Default for LiveConfig {
    fn default() -> Self {
        LiveConfig { mode: LiveMode::Auto, idle_end_secs: 30, heuristic_secs: 10 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StreaMonitorConfig {
    /// Ask StreaMonitor's web API which files are being recorded right now.
    pub enabled: bool,
    pub base_url: String,
    pub username: String,
    pub password: String,
    /// StreaMonitor's `app_config.json` (downloads_dir, web port, credentials).
    /// Empty = look next to this executable and one directory up.
    pub settings_file: Option<PathBuf>,
    /// Share StreaMonitor's downloads_dir automatically.
    pub auto_add_downloads_dir: bool,
    /// Share the pipeline folders next to the downloads folder by themselves
    /// ("unprocessed", "unprocessed-2", "To Check", ...), new ones included.
    pub auto_add_pipeline_dirs: bool,
    /// Folders that were removed by hand: never added automatically again.
    pub not_auto: Vec<PathBuf>,
    pub poll_secs: u64,
}

impl Default for StreaMonitorConfig {
    fn default() -> Self {
        StreaMonitorConfig {
            enabled: true,
            base_url: "http://127.0.0.1:5000".into(),
            username: "admin".into(),
            password: "admin".into(),
            settings_file: None,
            auto_add_downloads_dir: false,
            auto_add_pipeline_dirs: true,
            not_auto: Vec::new(),
            poll_secs: 3,
        }
    }
}

/// Several StreaDLNA instances on the network (the desktop and the laptop)
/// presenting themselves to players as one server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClusterConfig {
    /// Find the other instances of this group and fuse with them.
    pub enabled: bool,
    /// Instances with the same group fuse. Empty: the server's name.
    pub group: String,
    /// The instance with the highest priority is the one players talk to;
    /// ties go to the machine name. When it goes away the next one takes over.
    pub priority: i32,
    /// Other instances to ask directly ("192.168.1.37:8200"), for networks
    /// where SSDP multicast does not get through.
    pub peers: Vec<String>,
}

impl Default for ClusterConfig {
    fn default() -> Self {
        ClusterConfig { enabled: true, group: String::new(), priority: 0, peers: Vec::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Friendly name shown by DLNA clients.
    pub name: String,
    pub port: u16,
    pub folders: Vec<FolderConfig>,
    pub streamonitor: StreaMonitorConfig,
    pub live: LiveConfig,
    /// A stream with no progress for this long is flagged as stalled.
    pub stall_secs: u64,
    /// Read/send chunk size.
    pub chunk_kib: usize,
    /// Full rescan interval (safety net for what the file watcher cannot see,
    /// e.g. symlinked sub-trees). 0 = never.
    pub rescan_minutes: u64,
    /// Where `/favorite/{id}` drops its links.
    pub favorites_dir: PathBuf,
    /// Advertise on the LAN via SSDP.
    pub ssdp: bool,
    /// What the top level looks like on a player.
    pub layout: Layout,
    /// Symbols in the names of the curated top-level entries ("👤 Models").
    /// Turn off for players that cannot draw them.
    pub emoji: bool,
    pub titles: TitleStyle,
    /// Videos without a picture of their own show the poster of their movie
    /// or show, looked up online by title (IMDb suggestions) and cached.
    pub posters_online: bool,
    /// Folder roles chosen by hand (normalised path -> role). Folders without
    /// an entry are classified automatically, see [`crate::roles`].
    pub roles: BTreeMap<String, Role>,
    /// Password for the web admin page (`/`, `/admin/*`, `/api/status`),
    /// user name `admin`. Empty: the admin page only answers on this PC.
    pub admin_password: String,
    /// Secret that authorises `/favorite` and `/delete` from any device
    /// (`?token=...`). Empty: no token access.
    pub action_token: String,
    /// Let a device that has browsed this server recently (a real DLNA
    /// player, e.g. the headset) call `/favorite` and `/delete` without a
    /// token. Other machines on the network are refused.
    pub trust_browsing_clients: bool,
    pub cluster: ClusterConfig,
}

impl Config {
    /// The cluster group this server belongs to (its name unless set).
    pub fn cluster_group(&self) -> String {
        let g = self.cluster.group.trim();
        if g.is_empty() { self.name.trim().to_owned() } else { g.to_owned() }
    }
}

/// Top level of the browse tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Layout {
    /// The shared folders as they are (plus "Live recordings").
    Folders,
    /// Live now / Recent / Models / Favorites / VR / Mobile / Normal /
    /// Pipeline / Folders, built from the folder roles.
    Curated,
}

/// How a video is named on a player.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TitleStyle {
    /// "Model · 2026-11-27 21:04 · 42m · 1080p · VR"
    Friendly,
    /// The file name without its extension.
    FileName,
}

/// What a shared folder is used for; decides where its videos show up in the
/// curated layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    /// The sorted master library: `<Model>\<Year>\<Month>\...`.
    Master,
    /// A tree of links into the master library (VR / Mobile / Normal / New).
    View,
    /// Links to favourite videos.
    Favorites,
    /// StreaMonitor's downloads folder (recordings in progress).
    Downloads,
    /// A work folder of the recording pipeline (unprocessed, to check, ...).
    Pipeline,
    /// Anything else (movies): browsed as it is.
    Plain,
}

impl Role {
    pub const ALL: [Role; 6] = [Role::Master, Role::View, Role::Favorites, Role::Downloads, Role::Pipeline, Role::Plain];

    pub fn label(self) -> &'static str {
        match self {
            Role::Master => "Library (master)",
            Role::View => "View (links)",
            Role::Favorites => "Favorites",
            Role::Downloads => "Downloads / live",
            Role::Pipeline => "Pipeline",
            Role::Plain => "Plain folder",
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            name: "StreaMonitor".into(),
            port: 8200,
            folders: Vec::new(),
            streamonitor: StreaMonitorConfig::default(),
            live: LiveConfig::default(),
            stall_secs: 5,
            chunk_kib: 1024,
            rescan_minutes: 15,
            favorites_dir: PathBuf::from(r"F:\Favorites"),
            ssdp: true,
            layout: Layout::Folders,
            emoji: true,
            titles: TitleStyle::Friendly,
            posters_online: false,
            roles: BTreeMap::new(),
            admin_password: String::new(),
            action_token: String::new(),
            trust_browsing_clients: true,
            cluster: ClusterConfig::default(),
        }
    }
}

/// The servers of this process (`strea-dlna.app.json`): one DLNA server per
/// entry, each with its own config file, plus what is shared between them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// Config files of the servers; relative paths are next to the app file.
    pub servers: Vec<PathBuf>,
    /// Closing or minimising the window keeps the servers running in the tray.
    pub to_tray: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        AppConfig { servers: Vec::new(), to_tray: true }
    }
}

impl AppConfig {
    pub fn load(path: &Path) -> Result<Option<AppConfig>, String> {
        match std::fs::read_to_string(path) {
            Ok(s) if s.trim().is_empty() => Ok(None),
            Ok(s) => serde_json::from_str(&s).map(Some).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, path)
    }
}

pub fn default_app_config_path() -> PathBuf {
    app_data_dir().join("strea-dlna.app.json")
}

/// The two servers a fresh install starts with.
pub const DEFAULT_SERVERS: [(&str, u16, Layout); 2] = [("StreaMonitor", 8200, Layout::Curated), ("Movies", 8201, Layout::Folders)];

/// A new server profile. `roots_file`: text of the C# server's
/// `roots.<name>.txt`, taken over when present.
pub fn new_profile(name: &str, port: u16, layout: Layout, roots_file: Option<&str>) -> Config {
    let mut cfg = Config { name: name.to_string(), port, layout, ..Default::default() };
    // only the recordings server follows StreaMonitor; the movies one has posters
    cfg.streamonitor.enabled = layout == Layout::Curated;
    cfg.posters_online = layout == Layout::Folders;
    if let Some(text) = roots_file {
        cfg.folders = folders_from_roots_file(text);
    }
    cfg
}

/// `%LOCALAPPDATA%\StreaDLNA` (or the XDG equivalent).
pub fn app_data_dir() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
        .unwrap_or_else(|| PathBuf::from("."));
    base.join("StreaDLNA")
}

/// Name made safe for a file name (invalid characters become '_').
pub fn safe_name(name: &str) -> String {
    name.chars().map(|c| if (c as u32) < 32 || matches!(c, '"' | '<' | '>' | '|' | ':' | '*' | '?' | '\\' | '/') { '_' } else { c }).collect()
}

pub fn default_config_path(name: &str) -> PathBuf {
    app_data_dir().join(format!("strea-dlna.{}.json", safe_name(name)))
}

impl Config {
    /// Missing file -> `Ok(None)`; unreadable/invalid JSON is an error (never
    /// silently replaced by defaults, which would lose the folder list on save).
    pub fn load(path: &Path) -> Result<Option<Config>, String> {
        match std::fs::read_to_string(path) {
            Ok(s) if s.trim().is_empty() => Ok(None),
            Ok(s) => serde_json::from_str(&s).map(Some).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Atomic save: write `<file>.tmp`, then rename over the target.
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self).map_err(std::io::Error::other)?)?;
        std::fs::rename(&tmp, path)
    }

    pub fn has_folder(&self, path: &Path) -> bool {
        self.folders.iter().any(|f| same_path(&f.path, path))
    }
}

/// The C# server's `roots.<name>.txt`: one folder per line.
pub fn folders_from_roots_file(text: &str) -> Vec<FolderConfig> {
    let mut out: Vec<FolderConfig> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if !out.iter().any(|f| same_path(&f.path, Path::new(line))) {
            out.push(FolderConfig { path: PathBuf::from(line), enabled: true });
        }
    }
    out
}

/// Case-insensitive, separator-insensitive path comparison (Windows semantics;
/// harmless elsewhere for our purposes).
pub fn same_path(a: &Path, b: &Path) -> bool {
    norm(&a.to_string_lossy()) == norm(&b.to_string_lossy())
}

/// Lower-case, back-slashed, no trailing separator.
pub fn norm(p: &str) -> String {
    let mut s = p.replace('/', "\\").to_lowercase();
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

// ── command line ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cli {
    pub headless: bool,
    pub verbose: bool,
    pub help: bool,
    pub port: Option<u16>,
    pub name: Option<String>,
    pub roots: Vec<PathBuf>,
    pub config: Option<PathBuf>,
    pub streamonitor: Option<String>,
    pub no_streamonitor: bool,
    pub no_ssdp: bool,
    pub live_mode: Option<LiveMode>,
    /// GUI page to open first (dashboard, live, streams, library, logs, settings).
    pub tab: Option<String>,
    /// Start hidden in the system tray.
    pub minimized: bool,
    /// The file listing the servers (default `strea-dlna.app.json`).
    pub app_config: Option<PathBuf>,
    /// Added to every server's port (a second instance next to a running one).
    pub port_offset: u16,
}

pub const USAGE: &str = "\
strea-dlna - DLNA/UPnP media server for the StreaMonitor library

usage: strea-dlna [options] [FOLDER...]

  --headless              no window: run as a service / in Docker (log to stdout)
  -p, --port PORT         HTTP port (default 8200)
  -n, --name NAME         friendly name shown by DLNA clients (default StreaMonitor)
  -r, --root FOLDER       share FOLDER (repeatable; bare paths work too)
  --config FILE           config file (default %LOCALAPPDATA%\\StreaDLNA\\strea-dlna.<name>.json)
  --streamonitor URL      StreaMonitor web API base URL (default http://127.0.0.1:5000)
  --no-streamonitor       do not query StreaMonitor; detect live files by growth only
  --live-mode MODE        auto | chunked | virtual-size
  --no-ssdp               do not advertise via SSDP
  --tab NAME              GUI page to open: dashboard | live | streams | library | logs | settings
  --minimized             start hidden in the system tray
  --app-config FILE       the list of servers (default %LOCALAPPDATA%\\StreaDLNA\\strea-dlna.app.json)
  --port-offset N         add N to every server's port (run next to another instance)
  -v, --verbose           log every request
  -h, --help              this text

Without --name / --config all servers of the app config run in this one process
(a fresh install starts with \"StreaMonitor\" on 8200 and \"Movies\" on 8201, taking
over the folder lists of the old roots.<name>.txt files). With --name or --config
only that one server runs.
Options given on the command line are merged into the config file and saved.";

impl Cli {
    /// Tolerant parser in the spirit of the original tool: unknown flags are
    /// ignored, anything that is not a flag is a folder to share.
    pub fn parse<I: IntoIterator<Item = String>>(args: I) -> Cli {
        let mut cli = Cli::default();
        let mut it = args.into_iter();
        while let Some(a) = it.next() {
            match a.as_str() {
                "--headless" => cli.headless = true,
                "-v" | "--verbose" => cli.verbose = true,
                "-h" | "--help" | "/?" => cli.help = true,
                "-p" | "--port" => cli.port = it.next().and_then(|v| v.parse().ok()).or(cli.port),
                "-n" | "--name" => cli.name = it.next().or(cli.name.take()),
                "-r" | "--root" => cli.roots.extend(it.next().map(PathBuf::from)),
                "--config" => cli.config = it.next().map(PathBuf::from),
                "--streamonitor" => cli.streamonitor = it.next(),
                "--no-streamonitor" => cli.no_streamonitor = true,
                "--no-ssdp" => cli.no_ssdp = true,
                "--tab" => cli.tab = it.next(),
                "--minimized" | "--tray" => cli.minimized = true,
                "--app-config" => cli.app_config = it.next().map(PathBuf::from),
                "--port-offset" => cli.port_offset = it.next().and_then(|v| v.parse().ok()).unwrap_or(0),
                "--live-mode" => {
                    cli.live_mode = match it.next().as_deref() {
                        Some("auto") => Some(LiveMode::Auto),
                        Some("chunked") => Some(LiveMode::Chunked),
                        Some("virtual-size") | Some("virtual") => Some(LiveMode::VirtualSize),
                        _ => cli.live_mode,
                    }
                }
                // accepted for compatibility with the old launcher script; no-ops now
                "--posters" | "--no-posters" => {}
                s if s.starts_with('-') => {}
                _ => cli.roots.push(PathBuf::from(a)),
            }
        }
        cli
    }

    /// `--name` / `--config` select one server (the way the old launcher
    /// started it); otherwise every server of the app config runs.
    pub fn single_server(&self) -> bool {
        self.name.is_some() || self.config.is_some()
    }

    pub fn config_path(&self) -> PathBuf {
        self.config.clone().unwrap_or_else(|| default_config_path(self.name.as_deref().unwrap_or("StreaMonitor")))
    }

    /// Merge the command line into a loaded (or default) config.
    pub fn apply(&self, cfg: &mut Config) {
        if let Some(p) = self.port {
            cfg.port = p;
        }
        if let Some(n) = &self.name {
            cfg.name = n.clone();
        }
        for r in &self.roots {
            if !cfg.has_folder(r) {
                cfg.folders.push(FolderConfig { path: r.clone(), enabled: true });
            }
        }
        if let Some(u) = &self.streamonitor {
            cfg.streamonitor.base_url = u.trim_end_matches('/').to_string();
            cfg.streamonitor.enabled = true;
        }
        if self.no_streamonitor {
            cfg.streamonitor.enabled = false;
        }
        if self.no_ssdp {
            cfg.ssdp = false;
        }
        if let Some(m) = self.live_mode {
            cfg.live.mode = m;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn cli_parsing() {
        let c = Cli::parse(args(&["--headless", "-p", "9000", "--name", "Den", "-r", r"C:\a", r"D:\b", "--bogus", "-v", "--live-mode", "chunked"]));
        assert!(c.headless && c.verbose);
        assert_eq!(c.port, Some(9000));
        assert_eq!(c.name.as_deref(), Some("Den"));
        assert_eq!(c.roots, vec![PathBuf::from(r"C:\a"), PathBuf::from(r"D:\b")]);
        assert_eq!(c.live_mode, Some(LiveMode::Chunked));
        // a bad port keeps the default
        assert_eq!(Cli::parse(args(&["--port", "x"])).port, None);
    }

    #[test]
    fn cli_merges_into_config() {
        let mut cfg = Config::default();
        cfg.folders.push(FolderConfig { path: r"C:\A".into(), enabled: false });
        let c = Cli::parse(args(&[r"c:\a\", r"D:\b", "--no-ssdp", "--streamonitor", "http://10.0.0.2:5000/"]));
        c.apply(&mut cfg);
        // the existing (disabled) folder is not duplicated or re-enabled
        assert_eq!(cfg.folders.len(), 2);
        assert!(!cfg.folders[0].enabled);
        assert!(!cfg.ssdp);
        assert_eq!(cfg.streamonitor.base_url, "http://10.0.0.2:5000");
    }

    #[test]
    fn config_round_trip_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("sub").join("c.json");
        assert_eq!(Config::load(&p), Ok(None));
        let mut cfg = Config::default();
        cfg.folders.push(FolderConfig { path: "X:/v".into(), enabled: true });
        cfg.live.mode = LiveMode::VirtualSize;
        cfg.save(&p).unwrap();
        assert_eq!(Config::load(&p).unwrap().unwrap(), cfg);
        // partial files fill in defaults
        std::fs::write(&p, r#"{"port": 1234, "folders": [{"path": "Y:/z"}]}"#).unwrap();
        let c = Config::load(&p).unwrap().unwrap();
        assert_eq!(c.port, 1234);
        assert!(c.folders[0].enabled);
        assert_eq!(c.live, LiveConfig::default());
        // a corrupt file is an error, not silently defaults
        std::fs::write(&p, "{ nope").unwrap();
        assert!(Config::load(&p).is_err());
    }

    #[test]
    fn path_normalisation() {
        assert!(same_path(Path::new(r"C:\Foo\Bar\"), Path::new("c:/foo/bar")));
        assert!(!same_path(Path::new(r"C:\Foo"), Path::new(r"C:\Foo2")));
        assert_eq!(norm(r"C:\"), r"c:\");
        assert_eq!(safe_name("a:b/c"), "a_b_c");
        let f = folders_from_roots_file("F:\\StripChat\r\n\r\n  F:\\Stripchat VR \nf:\\stripchat\\\n");
        assert_eq!(f.iter().map(|x| x.path.to_string_lossy().into_owned()).collect::<Vec<_>>(), ["F:\\StripChat", "F:\\Stripchat VR"]);
    }
}
