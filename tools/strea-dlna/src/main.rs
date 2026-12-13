//! `strea-dlna`: GUI by default, `--headless` for service / Docker use.
// No console window for the GUI build on Windows; `--headless` re-attaches to
// the parent console (see `attach_console`).
#![cfg_attr(all(windows, feature = "gui", not(debug_assertions)), windows_subsystem = "windows")]

use std::sync::Arc;

use strea_dlna::config::{Cli, USAGE};
use strea_dlna::engine::Engine;
use strea_dlna::host::Host;
use strea_dlna::metrics::{Event, Level, Outcome};

/// A `windows_subsystem = "windows"` binary has no stdout; borrow the parent's
/// console when started from a terminal so `--headless` / `--help` can print.
fn attach_console() {
    #[cfg(all(windows, feature = "gui", not(debug_assertions)))]
    {
        extern "system" {
            fn AttachConsole(pid: u32) -> i32;
        }
        // SAFETY: plain Win32 call without pointers; failure (no parent console) is fine.
        unsafe {
            AttachConsole(u32::MAX);
        }
    }
}

fn main() {
    let cli = Cli::parse(std::env::args().skip(1));
    if cli.help {
        attach_console();
        println!("{USAGE}");
        return;
    }
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("net").build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start async runtime: {e}");
            std::process::exit(1);
        }
    };
    // One server (--name / --config) or every server of the app config. A
    // first run takes over the C# server's folder lists (read-only).
    let host = match Host::load(&cli, runtime.handle().clone()) {
        Ok(h) => h,
        Err(e) => {
            // never overwrite a config we could not read
            attach_console();
            eprintln!("cannot read config: {e}\nfix or delete the file and start again");
            std::process::exit(2);
        }
    };

    let headless = cli.headless || !cfg!(feature = "gui");
    if headless {
        attach_console();
        let code = run_headless(&host, &runtime, cli.verbose);
        std::process::exit(code);
    }

    #[cfg(feature = "gui")]
    {
        host.start_all();
        // a plain start manages "Start with Windows"; an instance started with
        // its own config (tests, the old launcher) leaves the entry alone
        let plain = !cli.single_server() && cli.app_config.is_none();
        if let Err(e) = strea_dlna::gui::run(host.clone(), cli.tab.clone(), cli.minimized, plain) {
            eprintln!("GUI failed: {e}");
        }
        host.stop_all();
    }
}

/// Run until Ctrl+C, logging to stdout.
fn run_headless(host: &Arc<Host>, runtime: &tokio::runtime::Runtime, verbose: bool) -> i32 {
    let servers = host.servers();
    let loggers: Vec<_> = servers.iter().map(|s| runtime.spawn(log_events(s.engine.clone(), verbose, servers.len() > 1))).collect();
    host.start_all();
    if !servers.iter().any(|s| s.listening()) {
        for s in &servers {
            eprintln!("{}: {}", s.engine.config().name, s.error().unwrap_or_default());
        }
        return 1;
    }
    for s in &servers {
        let (engine, cfg) = (&s.engine, s.engine.config());
        match s.error() {
            Some(e) => println!("StreaDLNA '{}' - NOT RUNNING: {e}", cfg.name),
            None => println!("StreaDLNA '{}' - {}", cfg.name, engine.base_url()),
        }
        println!("  config : {}", engine.config_path().map(|p| p.display().to_string()).unwrap_or_default());
        for f in &cfg.folders {
            println!("  folder : {}{}{}  [{}]", f.path.display(), if f.enabled { "" } else { "  (disabled)" }, if f.path.is_dir() { "" } else { "  (MISSING)" }, engine.role_of(&f.path).0.label());
        }
        if cfg.folders.is_empty() {
            println!("  no folders shared yet: pass one on the command line or open {}/", engine.base_url());
        }
        println!("  status : {}/api/status", engine.base_url());
    }
    println!("(Ctrl+C to stop)");
    runtime.block_on(async {
        let _ = tokio::signal::ctrl_c().await;
    });
    println!("stopping...");
    host.stop_all();
    // let the last log lines out
    std::thread::sleep(std::time::Duration::from_millis(100));
    for l in loggers {
        l.abort();
    }
    0
}

/// Print one server's events; with several servers each line names its server.
async fn log_events(engine: Arc<Engine>, verbose: bool, tag: bool) {
    let mut events = engine.hub.subscribe();
    let name = if tag { format!(" [{}]", engine.config().name) } else { String::new() };
    let ts = move |at: &chrono::DateTime<chrono::Local>| format!("{}{name}", at.format("%H:%M:%S"));
    {
        loop {
            match events.recv().await {
                Ok(Event::Log { at, level, msg }) => {
                    let tag = match level {
                        Level::Info => "",
                        Level::Warn => "WARN ",
                        Level::Error => "ERROR ",
                    };
                    println!("{} {tag}{msg}", ts(&at));
                }
                Ok(Event::Request(r)) => {
                    // media / SOAP / thumbs always (playback problems must be diagnosable); the rest with -v
                    if verbose || r.path.starts_with("/media") || r.path.starts_with("/cd/") || r.path.starts_with("/thumb") {
                        let d = if r.detail.is_empty() { String::new() } else { format!(" [{}]", r.detail) };
                        println!("{} {} {} {}{d} -> {} ({:.1} ms)", ts(&r.at), r.client, r.method, r.path, r.status, r.latency.as_secs_f64() * 1000.0);
                    }
                }
                Ok(Event::Ssdp(s)) => {
                    if verbose {
                        println!("{} SSDP {}{}", ts(&s.at), s.detail, s.peer.map(|p| format!(" from {p}")).unwrap_or_default());
                    }
                }
                Ok(Event::StreamStart(s)) => {
                    println!("{} STREAM #{} start {} -> {} from byte {}{}", ts(&s.started_at), s.id, s.title, s.client, s.range_start, if s.live { " (live)" } else { "" });
                }
                Ok(Event::StreamEnd(s)) => {
                    let why = match s.outcome() {
                        Outcome::Completed => "completed",
                        Outcome::ClientDisconnected => "client disconnected",
                        Outcome::RecordingEnded => "recording ended",
                        _ => "error",
                    };
                    println!(
                        "{} STREAM #{} {why}: {} in {:.1}s (disk {:.1}s, waiting for client {:.1}s, waiting for new data {:.1}s)",
                        chrono::Local::now().format("%H:%M:%S"),
                        s.id,
                        strea_dlna::metrics::human_bytes(s.bytes_sent.load(std::sync::atomic::Ordering::Relaxed)),
                        s.age().as_secs_f64(),
                        s.disk_time().as_secs_f64(),
                        s.send_time().as_secs_f64(),
                        s.wait_time().as_secs_f64(),
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => println!("(log overflow: {n} events dropped)"),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }
}
