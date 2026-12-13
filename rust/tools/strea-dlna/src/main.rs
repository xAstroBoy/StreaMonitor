//! `strea-dlna`: GUI by default, `--headless` for service / Docker use.
// No console window for the GUI build on Windows; `--headless` re-attaches to
// the parent console (see `attach_console`).
#![cfg_attr(all(windows, feature = "gui", not(debug_assertions)), windows_subsystem = "windows")]

use std::sync::Arc;

use strea_dlna::config::{Cli, Config, USAGE};
use strea_dlna::engine::Engine;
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
    let config_path = cli.config_path();
    let (mut cfg, load_error) = match Config::load(&config_path) {
        Ok(Some(c)) => (c, None),
        Ok(None) => (Config::default(), None),
        Err(e) => (Config::default(), Some(e)),
    };
    if let Some(e) = &load_error {
        // never overwrite a config we could not read
        attach_console();
        eprintln!("cannot read config: {e}\nfix or delete the file and start again");
        std::process::exit(2);
    }
    // First run after the C# server: take over its folder list (read-only; the
    // old `roots.<name>.txt` is left alone).
    if !config_path.exists() && cli.config.is_none() {
        let name = cli.name.as_deref().unwrap_or(&cfg.name);
        let old = strea_dlna::config::app_data_dir().join(format!("roots.{}.txt", strea_dlna::config::safe_name(name)));
        if let Ok(text) = std::fs::read_to_string(old) {
            cfg.folders = strea_dlna::config::folders_from_roots_file(&text);
        }
    }
    cli.apply(&mut cfg);

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().thread_name("net").build() {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot start async runtime: {e}");
            std::process::exit(1);
        }
    };
    let engine = Engine::new(cfg.clone(), Some(config_path.clone()));
    // persist what the command line merged in
    engine.update_config(|_| {});

    let headless = cli.headless || !cfg!(feature = "gui");
    if headless {
        attach_console();
        let code = runtime.block_on(run_headless(engine, cli.verbose));
        std::process::exit(code);
    }

    #[cfg(feature = "gui")]
    {
        let running = match runtime.block_on(engine.start()) {
            Ok(r) => Some(r),
            Err(e) => {
                engine.hub.error(format!("cannot listen on port {}: {e}", cfg.port));
                None
            }
        };
        let start_error = running.is_none().then(|| format!("Cannot listen on port {} (already in use?). Change the port in Settings and restart.", cfg.port));
        if let Err(e) = strea_dlna::gui::run(engine.clone(), start_error, cli.tab.clone()) {
            eprintln!("GUI failed: {e}");
        }
        if let Some(r) = running {
            runtime.block_on(r.stop());
        }
    }
}

/// Run until Ctrl+C, logging to stdout.
async fn run_headless(engine: Arc<Engine>, verbose: bool) -> i32 {
    let mut events = engine.hub.subscribe();
    let cfg = engine.config();
    let running = match engine.start().await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("cannot listen on port {}: {e}", cfg.port);
            return 1;
        }
    };
    println!("StreaDLNA '{}' - {}", cfg.name, engine.base_url());
    println!("  config : {}", engine.config_path().map(|p| p.display().to_string()).unwrap_or_default());
    for f in &cfg.folders {
        println!("  folder : {}{}{}", f.path.display(), if f.enabled { "" } else { "  (disabled)" }, if f.path.is_dir() { "" } else { "  (MISSING)" });
    }
    if cfg.folders.is_empty() {
        println!("  no folders shared yet: pass one on the command line or open {}/", engine.base_url());
    }
    println!("  status : {}/api/status   (Ctrl+C to stop)", engine.base_url());

    let ts = |at: &chrono::DateTime<chrono::Local>| at.format("%H:%M:%S").to_string();
    let logger = tokio::spawn(async move {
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
    });

    let _ = tokio::signal::ctrl_c().await;
    println!("stopping...");
    running.stop().await;
    // let the last log lines out
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    logger.abort();
    0
}
