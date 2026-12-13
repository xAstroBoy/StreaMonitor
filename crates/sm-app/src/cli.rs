//! Headless mode: startup, the interactive `sm>` console and shutdown
//! (port of src/main_cli.cpp and the process setup in src/main.cpp).

use crate::crash;
use crate::instance;
use crate::logging::{self, LogHub};
use crate::manager::BotManager;
use futures::future::BoxFuture;
use sm_core::config::{container_str, parse_container, parse_encoder, status_label, AppConfig, ModelConfigStore, SharedConfig};
use sm_core::control::Control;
use sm_core::{EncoderType, Status};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

pub const APP_NAME: &str = "StreaMonitor";

mod ansi {
    pub const RESET: &str = "\x1b[0m";
    pub const RED: &str = "\x1b[31m";
    pub const GREEN: &str = "\x1b[32m";
    pub const YELLOW: &str = "\x1b[33m";
    pub const MAGENTA: &str = "\x1b[35m";
    pub const CYAN: &str = "\x1b[36m";
    pub const WHITE: &str = "\x1b[37m";
    pub const GRAY: &str = "\x1b[90m";
    pub const BOLD: &str = "\x1b[1m";
}
use ansi::*;

// ─────────────────────────────────────────────────────────────────
// Web server hook
// ─────────────────────────────────────────────────────────────────

/// A running web dashboard.
pub trait WebHandle: Send {
    fn local_url(&self) -> String;
    fn network_url(&self) -> String;
    fn stop(self: Box<Self>) -> BoxFuture<'static, ()>;
}

/// Starts the web dashboard for a manager. The headless binary gets one
/// from whoever links the web server in; with `None` the dashboard is
/// reported as unavailable.
pub type WebStarter =
    Arc<dyn Fn(Arc<dyn Control>, AppConfig) -> BoxFuture<'static, Result<Box<dyn WebHandle>, String>> + Send + Sync>;

// ─────────────────────────────────────────────────────────────────
// Arguments
// ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliArgs {
    pub no_autostart: bool,
    /// `--web` / `--no-web`; `None` keeps the configured value.
    pub web: Option<bool>,
    pub port: Option<u16>,
    pub host: Option<String>,
    pub help: bool,
    pub no_duplicate_check: bool,
    pub crash_restart: bool,
}

/// Parse the command line (without the program name). Unknown arguments
/// such as `--cli` are ignored.
pub fn parse_args<S: AsRef<str>>(args: &[S]) -> CliArgs {
    let mut out = CliArgs::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_ref() {
            "--no-autostart" => out.no_autostart = true,
            "--web" => out.web = Some(true),
            "--no-web" => out.web = Some(false),
            "--port" if i + 1 < args.len() => {
                i += 1;
                out.port = args[i].as_ref().parse().ok();
            }
            "--host" if i + 1 < args.len() => {
                i += 1;
                out.host = Some(args[i].as_ref().to_owned());
            }
            "--help" | "-h" => out.help = true,
            "--no-duplicate-check" => out.no_duplicate_check = true,
            "--crash-restart" => {
                out.crash_restart = true;
                out.no_duplicate_check = true;
            }
            _ => {}
        }
        i += 1;
    }
    out
}

pub fn usage() -> String {
    format!(
        "{APP_NAME} v{} - Stream Monitor & Recorder\n\n\
         Usage: streamonitor-cli [options]\n\n\
         Options:\n\
         \x20 --web                  Enable web dashboard (default: on)\n\
         \x20 --no-web               Disable web dashboard\n\
         \x20 --port <port>          Web server port (default: 5000)\n\
         \x20 --host <host>          Web server host (default: 0.0.0.0)\n\
         \x20 --no-autostart         Don't auto-start monitoring\n\
         \x20 --no-duplicate-check   Allow a second copy from the same folder\n\
         \x20 -h, --help             Show this help\n",
        env!("CARGO_PKG_VERSION")
    )
}

// ─────────────────────────────────────────────────────────────────
// Display helpers
// ─────────────────────────────────────────────────────────────────

fn status_color(s: Status) -> &'static str {
    match s {
        Status::Public => GREEN,
        Status::Private => MAGENTA,
        Status::Offline => YELLOW,
        Status::LongOffline | Status::NotRunning => GRAY,
        Status::Online => CYAN,
        Status::Error | Status::RateLimit | Status::NotExist => RED,
        _ => WHITE,
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < 4 {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

pub fn status_table(manager: &BotManager) -> String {
    let states = manager.get_all_states();
    let mut o = String::new();
    let _ = writeln!(
        o,
        "\n{BOLD}{CYAN}╔══════════════════════════════════════════════════════════════════╗\n\
         ║{:^66}║\n\
         ╚══════════════════════════════════════════════════════════════════╝{RESET}",
        format!("{APP_NAME} v{}", env!("CARGO_PKG_VERSION"))
    );
    let _ = writeln!(
        o,
        "{BOLD}{:<22}{:<14}{:<14}{:<10}{:<10}{:<12}{RESET}",
        "  Username", "Site", "Status", "Running", "REC", "Size"
    );
    let _ = writeln!(o, "  {}", "-".repeat(80));

    let (mut online, mut recording) = (0, 0);
    for st in &states {
        let _ = write!(
            o,
            "  {:<22}{:<14}{}{:<14}{RESET}{:<10}",
            st.username,
            st.site_slug,
            status_color(st.status),
            status_label(st.status),
            if st.running { "yes" } else { "no" }
        );
        if st.recording {
            let _ = write!(o, "{RED}{:<10}{RESET}{:<12}", "REC", format_bytes(st.recording_stats.bytes_written));
            recording += 1;
        } else if st.waiting_for_slot {
            let _ = write!(o, "{YELLOW}{:<10}{RESET}{:<12}", "WAIT", "-");
        } else {
            let _ = write!(o, "{:<10}{:<12}", "-", "-");
        }
        if matches!(st.status, Status::Public | Status::Online) {
            online += 1;
        }
        o.push('\n');
    }
    let _ = writeln!(o, "  {}", "-".repeat(80));
    let _ = writeln!(
        o,
        "{BOLD}  Total: {} | {GREEN}Online: {online}{RESET}{BOLD} | {RED}Recording: {recording}{RESET}\n",
        states.len()
    );
    o
}

pub fn help_text() -> String {
    let rows: [(&str, &str, &str); 17] = [
        ("add", " <username> <site>", "Add a model to monitor (site SC* = SC and SCVR)"),
        ("remove", " <username>", "Remove a model"),
        ("start", " <username|*>", "Start monitoring"),
        ("stop", " <username|*>", "Stop monitoring"),
        ("restart", " <username>", "Restart a bot"),
        ("move", " <username|*>", "Move files to unprocessed folder"),
        ("resync", " <username|*>", "Force status recheck & restart"),
        ("status", "", "Show status table"),
        ("sites", "", "List available sites"),
        ("save", "", "Save config"),
        ("import", " <path>", "Import Python SM config.json"),
        ("config", "", "Show current config"),
        ("set", " <key> <value>", "Change a setting (e.g. set container mkv)"),
        ("web", " [off]", "Start / stop the web dashboard, show its URL"),
        ("cls", "", "Clear screen"),
        ("quit", "", "Stop all and exit"),
        ("help", "", "Show this help"),
    ];
    let mut o = format!("{BOLD}{CYAN}\nAvailable Commands:\n{RESET}");
    for (cmd, args, what) in rows {
        let pad = 26usize.saturating_sub(cmd.len() + args.len());
        let _ = writeln!(o, "  {BOLD}{cmd}{RESET}{args}{} - {what}", " ".repeat(pad));
    }
    o.push('\n');
    o
}

pub const SETTING_KEYS: &str = "Keys: container, wantedResolution, downloadsDir,\n\
  filenameFormat, folderFormat, recordingMode, chunkSizeMB, chunkDurationMin,\n\
  resumeGraceSec, splitOnOrientationChange,\n\
  maxConcurrentRecordings (0=unlimited), startupStaggerMs,\n\
  minRequestIntervalMs.<SITE SLUG> (0=off), logDir (after restart),\n\
  completedDir, postProcessCommand ({file} {site} {username} {dir}; '-' clears),\n\
  logLevel, minFreeDiskPercent, thumbnailEnabled, thumbnailWidth,\n\
  thumbnailColumns, thumbnailRows, autoRemoveNonExistent,\n\
  proxyEnabled, vpnEnabled, webEnabled, webHost, webPort, webUsername,\n\
  webPassword, encoding.crf, encoding.preset,\n\
  encoding.maxWidth, encoding.maxHeight, encoding.enableCuda,\n\
  encoding.encoder (0=Copy,1=x265,2=x264,3=NVENC-HEVC,4=NVENC-H264),\n\
  spyPrivateEnabled, enablePreviewCapture, httpTimeoutSec, verifySsl\n";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetError {
    UnknownKey,
    InvalidValue,
}

/// Apply `set <key> <value>` to the settings.
pub fn apply_setting(cfg: &mut AppConfig, key: &str, val: &str) -> Result<(), SetError> {
    fn num<T: std::str::FromStr>(v: &str) -> Result<T, SetError> {
        v.trim().parse().map_err(|_| SetError::InvalidValue)
    }
    let flag = matches!(val, "true" | "1" | "on" | "yes");
    match key {
        "container" => cfg.container = parse_container(val),
        "wantedResolution" => cfg.resolution = num(val)?,
        "downloadsDir" => cfg.downloads_dir = val.into(),
        "filenameFormat" => cfg.filename_format = val.into(),
        "folderFormat" => cfg.folder_format = val.into(),
        "recordingMode" => cfg.recording_mode = num::<i32>(val)?.clamp(0, 2),
        "chunkSizeMB" => cfg.chunk_size_mb = num::<i32>(val)?.clamp(50, 10000),
        "chunkDurationMin" => cfg.chunk_duration_min = num::<i32>(val)?.clamp(1, 1440),
        "resumeGraceSec" => cfg.resume_grace_sec = num::<u32>(val)?.min(3600),
        "splitOnOrientationChange" => cfg.split_on_orientation_change = flag,
        "maxConcurrentRecordings" => cfg.max_concurrent_recordings = num(val)?,
        "startupStaggerMs" => cfg.startup_stagger_ms = num::<u32>(val)?.min(60_000),
        "completedDir" => cfg.completed_dir = if val == "-" { PathBuf::new() } else { val.into() },
        "postProcessCommand" => cfg.post_process_command = if val == "-" { String::new() } else { val.into() },
        "logDir" => cfg.log_dir = if val == "-" { PathBuf::new() } else { val.into() },
        _ if key.starts_with("minRequestIntervalMs.") => {
            let slug = &key["minRequestIntervalMs.".len()..];
            let ms = num::<u32>(val)?.min(600_000);
            if slug.is_empty() {
                return Err(SetError::UnknownKey);
            }
            if ms == 0 {
                cfg.site_min_request_interval_ms.remove(slug);
            } else {
                cfg.site_min_request_interval_ms.insert(slug.to_owned(), ms);
            }
        }
        "logLevel" => cfg.log_level = val.into(),
        "minFreeDiskPercent" => cfg.min_free_disk_percent = num(val)?,
        "thumbnailEnabled" => cfg.thumbnail_enabled = flag,
        "thumbnailWidth" => cfg.thumbnail_width = num(val)?,
        "thumbnailColumns" => cfg.thumbnail_columns = num(val)?,
        "thumbnailRows" => cfg.thumbnail_rows = num(val)?,
        "autoRemoveNonExistent" => cfg.auto_remove_non_existent = flag,
        "proxyEnabled" => cfg.proxy_enabled = flag,
        "vpnEnabled" => cfg.vpn_enabled = flag,
        "webEnabled" => cfg.web_enabled = flag,
        "webHost" => cfg.web_host = val.into(),
        "webPort" => cfg.web_port = num(val)?,
        "webUsername" => cfg.web_username = val.into(),
        "webPassword" => cfg.web_password = val.into(),
        "httpTimeoutSec" => cfg.http_timeout_sec = num(val)?,
        "encoding.encoder" => {
            cfg.encoding.encoder = match val.trim() {
                "0" => EncoderType::Copy,
                "1" => EncoderType::X265,
                "2" => EncoderType::X264,
                "3" => EncoderType::NvencHevc,
                "4" => EncoderType::NvencH264,
                name if name.parse::<i64>().is_err() => parse_encoder(name),
                _ => return Err(SetError::InvalidValue),
            }
        }
        "encoding.crf" => cfg.encoding.crf = num(val)?,
        "encoding.preset" => cfg.encoding.preset = val.into(),
        "encoding.maxWidth" => cfg.encoding.max_width = num(val)?,
        "encoding.maxHeight" => cfg.encoding.max_height = num(val)?,
        "encoding.enableCuda" => cfg.encoding.enable_cuda = flag,
        "spyPrivateEnabled" => cfg.spy_private_enabled = flag,
        "enablePreviewCapture" => cfg.enable_preview_capture = flag,
        "verifySsl" => cfg.verify_ssl = flag,
        _ => return Err(SetError::UnknownKey),
    }
    Ok(())
}

pub fn config_text(c: &AppConfig) -> String {
    let b = |v: bool| if v { "true" } else { "false" };
    let mut o = format!("{BOLD}{CYAN}\nCurrent Configuration:\n{RESET}{GRAY}─────────────────────────────────────\n{RESET}");
    let mut row = |k: &str, v: String| {
        let _ = writeln!(o, "  {:<21}{v}", format!("{k}:"));
    };
    row("downloadsDir", c.downloads_dir.display().to_string());
    row("container", container_str(c.container).to_owned());
    row("wantedResolution", c.resolution.to_string());
    row("filenameFormat", c.filename_format.clone());
    row("folderFormat", c.folder_format.clone());
    row("recordingMode", c.recording_mode.to_string());
    row("chunkSizeMB", c.chunk_size_mb.to_string());
    row("chunkDurationMin", c.chunk_duration_min.to_string());
    row("logLevel", c.log_level.clone());
    row("minFreeDiskPercent", c.min_free_disk_percent.to_string());
    row("thumbnailEnabled", b(c.thumbnail_enabled).into());
    row("thumbnailWidth", c.thumbnail_width.to_string());
    row("thumbnailColumns", c.thumbnail_columns.to_string());
    row("thumbnailRows", c.thumbnail_rows.to_string());
    row("autoRemoveNonExist", b(c.auto_remove_non_existent).into());
    row("proxyEnabled", b(c.proxy_enabled).into());
    row("proxies", format!("{} configured", c.proxies.len()));
    row("webEnabled", b(c.web_enabled).into());
    row("webHost", c.web_host.clone());
    row("webPort", c.web_port.to_string());
    row(
        "encoding.encoder",
        format!("{} (0=Copy,1=x265,2=x264,3=NVENC-HEVC,4=NVENC-H264)", c.encoding.encoder as i32),
    );
    row("encoding.crf", c.encoding.crf.to_string());
    row("encoding.preset", c.encoding.preset.clone());
    row("encoding.maxWidth", c.encoding.max_width.to_string());
    row("encoding.maxHeight", c.encoding.max_height.to_string());
    row("spyPrivateEnabled", b(c.spy_private_enabled).into());
    row("enablePreviewCapture", b(c.enable_preview_capture).into());
    let _ = write!(
        o,
        "{GRAY}─────────────────────────────────────\n{RESET}{GRAY}Use 'set <key> <value>' to change a setting\n{RESET}"
    );
    o
}

// ─────────────────────────────────────────────────────────────────
// The console
// ─────────────────────────────────────────────────────────────────

/// State of the interactive console.
pub struct Console {
    pub manager: BotManager,
    web_starter: Option<WebStarter>,
    web: Option<Box<dyn WebHandle>>,
}

/// What a command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput {
    pub text: String,
    pub quit: bool,
}

impl Console {
    pub fn new(manager: BotManager, web_starter: Option<WebStarter>) -> Self {
        Self { manager, web_starter, web: None }
    }

    pub fn web_running(&self) -> bool {
        self.web.is_some()
    }

    fn web_urls(&self, headline: &str) -> String {
        match &self.web {
            Some(w) => format!("{GREEN}{headline}\n   Local:   {}\n   Network: {}\n{RESET}", w.local_url(), w.network_url()),
            None => String::new(),
        }
    }

    /// Start the web dashboard through the hook.
    pub async fn start_web(&mut self) -> String {
        let Some(starter) = self.web_starter.clone() else {
            return format!("{YELLOW}Web dashboard is not available in this build\n{RESET}");
        };
        match starter(self.manager.control(), self.manager.shared_config().get()).await {
            Ok(handle) => {
                self.web = Some(handle);
                self.web_urls("Web dashboard running:")
            }
            Err(e) => format!("{RED}Failed to start web server: {e}\n{RESET}"),
        }
    }

    pub async fn stop_web(&mut self) {
        if let Some(w) = self.web.take() {
            w.stop().await;
        }
    }

    /// Site slug of the first bot with this username.
    fn slug_of(&self, username: &str) -> Option<String> {
        self.manager.get_all_states().into_iter().find(|s| s.username == username).map(|s| s.site_slug)
    }

    /// Run one console line.
    pub async fn execute(&mut self, line: &str) -> CommandOutput {
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let mut o = String::new();
        let Some(&cmd) = tokens.first() else {
            return CommandOutput { text: o, quit: false };
        };
        let arg = tokens.get(1).copied();
        let not_found = |name: &str| format!("{RED}Not found: {name}\n{RESET}");
        let m = self.manager.clone();

        match cmd {
            "quit" | "exit" | "q" => return CommandOutput { text: o, quit: true },
            "help" | "h" | "?" => o = help_text(),
            "status" | "s" => o = status_table(&m),
            "sites" => {
                o.push_str("Available sites:\n");
                for name in m.available_sites() {
                    let _ = writeln!(o, "  - {name}");
                }
            }
            "add" => match (arg, tokens.get(2)) {
                (Some(user), Some(site)) => {
                    // SC* adds both StripChat and StripChatVR
                    let sites: Vec<&str> = if site.eq_ignore_ascii_case("sc*") {
                        let _ = writeln!(o, "{CYAN}SC* combo: adding both SC and SCVR{RESET}");
                        vec!["SC", "SCVR"]
                    } else {
                        vec![site]
                    };
                    for site in sites {
                        match m.add_bot(user, site, true) {
                            Ok(()) => {
                                let _ = writeln!(o, "{GREEN}Added {user} [{site}]{RESET}");
                            }
                            Err(e) => {
                                let _ = writeln!(o, "{RED}Error adding [{site}]: {e}{RESET}");
                            }
                        }
                    }
                }
                _ => o = format!("{RED}Usage: add <username> <site>\n{RESET}"),
            },
            "remove" | "rm" => match arg {
                None => o = format!("{RED}Usage: remove <username>\n{RESET}"),
                Some(user) => match self.slug_of(user) {
                    Some(slug) => {
                        m.remove_bot(user, &slug).await;
                        o = format!("{YELLOW}Removed {user}\n{RESET}");
                    }
                    None => o = not_found(user),
                },
            },
            "start" => match arg {
                None | Some("*") => {
                    m.start_all_bots();
                    m.start_all_groups();
                    o = format!("{GREEN}Started all bots\n{RESET}");
                }
                Some(user) => match self.slug_of(user) {
                    Some(slug) => {
                        m.start_bot(user, &slug);
                        o = format!("{GREEN}Started {user}\n{RESET}");
                    }
                    None => o = not_found(user),
                },
            },
            "stop" => match arg {
                None | Some("*") => {
                    m.stop_all().await;
                    m.stop_all_groups().await;
                    o = format!("{YELLOW}Stopped all bots\n{RESET}");
                }
                Some(user) => match self.slug_of(user) {
                    Some(slug) => {
                        m.stop_bot(user, &slug).await;
                        o = format!("{YELLOW}Stopped {user}\n{RESET}");
                    }
                    None => o = not_found(user),
                },
            },
            "restart" => match arg {
                None => o = format!("{RED}Usage: restart <username>\n{RESET}"),
                Some(user) => match self.slug_of(user) {
                    Some(slug) => {
                        m.restart_bot(user, &slug).await;
                        o = format!("{CYAN}Restarted {user}\n{RESET}");
                    }
                    None => o = not_found(user),
                },
            },
            "move" => match arg {
                None => o = format!("{RED}Usage: move <username|*>\n{RESET}"),
                Some("*") => {
                    let r = m.move_all_files_to_unprocessed().await;
                    let color = if r.success { GREEN } else { YELLOW };
                    o = format!("{CYAN}Moving all files to unprocessed...\n{RESET}{color}{}\n{RESET}", r.message.trim_end());
                }
                Some(user) => match self.slug_of(user) {
                    Some(slug) => {
                        let r = m.move_files_to_unprocessed(user, &slug).await;
                        let color = if r.success { GREEN } else { RED };
                        o = format!("{CYAN}Moving files for {user}...\n{RESET}{color}[{slug}] {user}: {}\n{RESET}", r.message);
                    }
                    None => o = not_found(user),
                },
            },
            "resync" => match arg {
                None => o = format!("{RED}Usage: resync <username|*>\n{RESET}"),
                Some("*") => {
                    let r = m.resync_all().await;
                    o = format!("{CYAN}Resyncing all bots...\n{RESET}{GREEN}{}\n{RESET}", r.trim_end());
                }
                Some(user) => match self.slug_of(user) {
                    Some(slug) => {
                        let r = m.resync_bot(user, &slug).await;
                        o = format!("{CYAN}Resyncing {user}...\n{RESET}{GREEN}[{slug}] {user}: {r}\n{RESET}");
                    }
                    None => o = not_found(user),
                },
            },
            "cls" | "clear" => o = "\x1b[2J\x1b[H".into(),
            "save" => {
                m.save_config();
                o = format!("{GREEN}Config saved\n{RESET}");
            }
            "import" => {
                if tokens.len() < 2 {
                    o = format!("{YELLOW}Usage: import <path-to-python-sm-config.json>\n{RESET}");
                } else {
                    let path = tokens[1..].join(" "); // the path may contain spaces
                    match std::fs::read_to_string(&path) {
                        Err(_) => o = format!("{RED}Could not open file: {path}\n{RESET}"),
                        Ok(json) => {
                            let r = m.import_from_python_config(&json);
                            let _ = writeln!(
                                o,
                                "{GREEN}Import complete: {} imported, {} skipped, {} failed{RESET}",
                                r.imported, r.skipped, r.failed
                            );
                            for err in r.errors {
                                let _ = writeln!(o, "{YELLOW}  - {err}{RESET}");
                            }
                        }
                    }
                }
            }
            "config" | "cfg" => o = config_text(&m.shared_config().get()),
            "set" => {
                if tokens.len() < 3 {
                    o = format!("{RED}Usage: set <key> <value>\n{RESET}{SETTING_KEYS}");
                } else {
                    let key = tokens[1];
                    let val = tokens[2..].join(" ");
                    let mut cfg = m.shared_config().get();
                    match apply_setting(&mut cfg, key, &val) {
                        Ok(()) => match m.set_app_config(cfg) {
                            Ok(()) => o = format!("{GREEN}Set {key} = {val} (saved)\n{RESET}"),
                            Err(e) => o = format!("{RED}{e}\n{RESET}"),
                        },
                        Err(SetError::UnknownKey) => o = format!("{RED}Unknown setting: {key}\n{RESET}"),
                        Err(SetError::InvalidValue) => o = format!("{RED}Invalid value for {key}\n{RESET}"),
                    }
                }
            }
            "web" => {
                let off = arg == Some("off");
                o = match (self.web_running(), off) {
                    (true, true) => {
                        self.stop_web().await;
                        format!("{YELLOW}Web dashboard stopped\n{RESET}")
                    }
                    (true, false) => self.web_urls("Web dashboard is running:"),
                    (false, true) => format!("{GRAY}Web dashboard is already off\n{RESET}"),
                    (false, false) => self.start_web().await,
                };
            }
            other => o = format!("{RED}Unknown command: {other} (type 'help')\n{RESET}"),
        }
        CommandOutput { text: o, quit: false }
    }
}

// ─────────────────────────────────────────────────────────────────
// Process setup and the main loop
// ─────────────────────────────────────────────────────────────────

/// Work from the executable's folder: config files are relative to it, and
/// a start from the Windows "Run" key begins in System32.
pub fn chdir_to_exe_dir() {
    // Containers/services keep their data elsewhere: work in the config dir.
    if let Some(dir) = std::env::var_os("STRMNTR_CONFIG_DIR").filter(|d| !d.is_empty()) {
        let _ = std::fs::create_dir_all(&dir);
        if std::env::set_current_dir(&dir).is_ok() {
            return;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let _ = std::env::set_current_dir(dir);
        }
    }
}

/// Everything the headless app is made of, ready to run.
pub struct App {
    pub manager: BotManager,
    pub hub: Arc<LogHub>,
}

/// The settings: environment first, then `app_config.json`.
pub fn load_config() -> AppConfig {
    let mut config = AppConfig::default();
    config.load_from_env();
    let app_config_path = config.app_config_path();
    if app_config_path.exists() {
        config.load_from_file(&app_config_path);
    }
    config
}

/// Where `streamonitor.log` goes: `log_dir` from the settings (or
/// `STRMNTR_LOG_DIR`), otherwise the config folder.
pub fn resolve_log_dir(config: &AppConfig) -> PathBuf {
    if config.log_dir.as_os_str().is_empty() {
        config.config_dir.clone()
    } else {
        config.log_dir.clone()
    }
}

/// Load the model list and build the manager.
pub fn build_app(config: AppConfig, hub: Arc<LogHub>) -> App {
    hub.set_level(&config.log_level);
    tracing::info!("App settings: {}", config.app_config_path().display());

    let store = Arc::new(ModelConfigStore::new());
    let models_path = config.models_path();
    let manager = BotManager::new(Arc::new(SharedConfig::new(config)), store.clone(), hub.clone());
    // Always load, so save() knows the path even on a first launch
    store.load(&models_path);
    tracing::info!("Loaded {} model configs", store.count());
    manager.load_from_config();
    App { manager, hub }
}

fn print(text: &str) {
    let mut out = std::io::stdout().lock();
    let _ = out.write_all(text.as_bytes());
    let _ = out.flush();
}

/// Run the headless app until `quit`, end of input or Ctrl+C. Returns the
/// process exit code. `web` starts the web dashboard (see [`WebStarter`]).
pub async fn run_cli(args: Vec<String>, web: Option<WebStarter>) -> i32 {
    let parsed = parse_args(&args);
    if parsed.help {
        print(&usage());
        return 0;
    }

    crash::install_crash_handler("crashes");
    crash::set_crash_restart_args(&["--cli"]);
    chdir_to_exe_dir();
    if parsed.crash_restart {
        // Let the crashed process release its files and sockets
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    if !parsed.no_duplicate_check && !instance::acquire_single_instance() {
        eprintln!("{APP_NAME} is already running.");
        return 1;
    }

    // The settings come first: they say where the log file goes
    let config = load_config();
    let log_dir = resolve_log_dir(&config);
    if let Err(e) = std::fs::create_dir_all(&log_dir) {
        eprintln!("Cannot create the log folder {}: {e}", log_dir.display());
    }
    let hub = logging::init_logging(&log_dir, true);
    tracing::info!("{APP_NAME} v{} starting (CLI mode)", env!("CARGO_PKG_VERSION"));

    let App { manager, .. } = build_app(config, hub);
    print(&format!("{CYAN}Registered sites: {RESET}{}\n", manager.available_sites().join(" ")));

    manager.shared_config().update(|c| {
        if let Some(port) = parsed.port {
            c.web_port = port;
        }
        if let Some(host) = &parsed.host {
            c.web_host = host.clone();
        }
    });

    if !parsed.no_autostart {
        manager.start_all();
        manager.start_all_groups();
    }

    let mut console = Console::new(manager.clone(), web);
    if parsed.web.unwrap_or_else(|| manager.shared_config().read().web_enabled) {
        print(&console.start_web().await);
    } else {
        print(&format!("{YELLOW}Web dashboard disabled (use --web to enable)\n{RESET}"));
    }
    print(&help_text());
    print(&status_table(&manager));

    // stdin is read on its own thread; the loop also ends on Ctrl+C
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    std::thread::Builder::new()
        .name("stdin".into())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut line = String::new();
            loop {
                line.clear();
                match stdin.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim_end_matches(['\r', '\n']).to_owned()).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .ok();

    loop {
        print(&format!("{BOLD}{CYAN}sm> {RESET}"));
        let line = tokio::select! {
            line = rx.recv() => line,
            _ = shutdown_signal() => {
                print("\nReceived signal, shutting down...\n");
                None
            }
        };
        let Some(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let out = console.execute(&line).await;
        print(&out.text);
        if out.quit {
            break;
        }
    }

    // Stop everything and let the recordings be finalised before exiting
    print(&format!("{YELLOW}\nStopping all bots...{RESET}\n"));
    console.stop_web().await;
    manager.save_config();
    manager.shutdown().await;
    print(&format!("{GREEN}Goodbye!\n{RESET}"));
    0
}

/// Resolves on Ctrl+C, and also when the console window is closed, the user
/// logs off or the machine shuts down (Windows), or on SIGTERM/SIGHUP (unix),
/// so the recordings get finalised instead of being cut off mid-write.
pub async fn shutdown_signal() {
    #[cfg(windows)]
    {
        use tokio::signal::windows;
        let (mut close, mut logoff, mut shut) = match (windows::ctrl_close(), windows::ctrl_logoff(), windows::ctrl_shutdown()) {
            (Ok(a), Ok(b), Ok(c)) => (a, b, c),
            _ => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = close.recv() => {}
            _ = logoff.recv() => {}
            _ = shut.recv() => {}
        }
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let (Ok(mut term), Ok(mut hup)) = (signal(SignalKind::terminate()), signal(SignalKind::hangup())) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn args() {
        assert_eq!(parse_args::<&str>(&[]), CliArgs::default());
        let a = parse_args(&["--cli", "--no-autostart", "--no-web", "--port", "8080", "--host", "127.0.0.1"]);
        assert!(a.no_autostart);
        assert_eq!(a.web, Some(false));
        assert_eq!(a.port, Some(8080));
        assert_eq!(a.host.as_deref(), Some("127.0.0.1"));
        assert!(!a.help && !a.no_duplicate_check);

        assert_eq!(parse_args(&["--web"]).web, Some(true));
        assert!(parse_args(&["-h"]).help);
        let a = parse_args(&["--crash-restart"]);
        assert!(a.crash_restart && a.no_duplicate_check);
        // A flag that needs a value but has none is ignored
        assert_eq!(parse_args(&["--port"]).port, None);
        assert_eq!(parse_args(&["--port", "abc"]).port, None);
    }

    #[test]
    fn settings() {
        let mut c = AppConfig::default();
        assert_eq!(apply_setting(&mut c, "container", "MP4"), Ok(()));
        assert_eq!(c.container, sm_core::ContainerFormat::Mp4);
        assert_eq!(apply_setting(&mut c, "wantedResolution", "720"), Ok(()));
        assert_eq!(c.resolution, 720);
        assert_eq!(apply_setting(&mut c, "wantedResolution", "big"), Err(SetError::InvalidValue));
        assert_eq!(apply_setting(&mut c, "filenameFormat", "{model} {n}"), Ok(()));
        assert_eq!(c.filename_format, "{model} {n}");
        assert_eq!(apply_setting(&mut c, "chunkSizeMB", "1"), Ok(()));
        assert_eq!(c.chunk_size_mb, 50);
        assert_eq!(apply_setting(&mut c, "thumbnailEnabled", "off"), Ok(()));
        assert!(!c.thumbnail_enabled);
        assert_eq!(apply_setting(&mut c, "autoRemoveNonExistent", "yes"), Ok(()));
        assert!(c.auto_remove_non_existent);
        assert_eq!(apply_setting(&mut c, "encoding.encoder", "3"), Ok(()));
        assert_eq!(c.encoding.encoder, EncoderType::NvencHevc);
        assert_eq!(apply_setting(&mut c, "encoding.encoder", "x264"), Ok(()));
        assert_eq!(c.encoding.encoder, EncoderType::X264);
        assert_eq!(apply_setting(&mut c, "encoding.encoder", "9"), Err(SetError::InvalidValue));
        assert_eq!(apply_setting(&mut c, "webPort", "70000"), Err(SetError::InvalidValue));
        assert_eq!(apply_setting(&mut c, "nope", "1"), Err(SetError::UnknownKey));

        assert_eq!(apply_setting(&mut c, "maxConcurrentRecordings", "4"), Ok(()));
        assert_eq!(c.max_concurrent_recordings, 4);
        assert_eq!(apply_setting(&mut c, "minRequestIntervalMs.CB", "1500"), Ok(()));
        assert_eq!(c.site_min_request_interval_ms["CB"], 1500);
        assert_eq!(apply_setting(&mut c, "minRequestIntervalMs.CB", "0"), Ok(()));
        assert!(c.site_min_request_interval_ms.is_empty());
        assert_eq!(apply_setting(&mut c, "minRequestIntervalMs.", "5"), Err(SetError::UnknownKey));
        assert_eq!(apply_setting(&mut c, "postProcessCommand", "tool \"{file}\" {site}"), Ok(()));
        assert_eq!(c.post_process_command, "tool \"{file}\" {site}");
        assert_eq!(apply_setting(&mut c, "postProcessCommand", "-"), Ok(()));
        assert!(c.post_process_command.is_empty());
        assert_eq!(apply_setting(&mut c, "completedDir", "D:/done"), Ok(()));
        assert_eq!(c.completed_dir, PathBuf::from("D:/done"));
    }

    #[test]
    fn log_dir_resolution() {
        let mut c = AppConfig::default();
        c.config_dir = "cfg".into();
        assert_eq!(resolve_log_dir(&c), PathBuf::from("cfg"));
        c.log_dir = "D:/logs/sm".into();
        assert_eq!(resolve_log_dir(&c), PathBuf::from("D:/logs/sm"));
    }

    #[test]
    fn text_helpers() {
        assert_eq!(format_bytes(0), "0.0 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024 * 1024), "5.0 GB");
        assert!(help_text().contains("resync"));
        assert!(usage().contains("--no-autostart"));
        assert!(config_text(&AppConfig::default()).contains("wantedResolution:    99999"));
    }
}
