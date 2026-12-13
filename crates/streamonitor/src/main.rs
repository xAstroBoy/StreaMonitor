//! StreaMonitor: the monitor, the web dashboard and the desktop app in one
//! process.
//!
//! * `StreaMonitor`            desktop app (default)
//! * `StreaMonitor --cli`      headless with an interactive console
//! * `StreaMonitor --minimized` desktop app, starting hidden in the tray
//!
//! Both modes serve the web dashboard when `web_enabled` is set.

#![cfg_attr(all(windows, feature = "gui"), windows_subsystem = "windows")]

use futures::future::BoxFuture;
use sm_app::cli::{self, WebHandle, WebStarter};
use sm_core::config::AppConfig;
use sm_core::control::Control;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Without the desktop app (server builds) every run is headless.
    let cli_mode = !cfg!(feature = "gui") || args.iter().any(|a| a == "--cli" || a == "-c" || a == "--help" || a == "-h");
    if cli_mode {
        attach_console();
    }

    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("Cannot start the async runtime: {e}");
            std::process::exit(1);
        }
    };

    let code = if cli_mode {
        let rest: Vec<String> = args.into_iter().filter(|a| a != "--cli" && a != "-c").collect();
        runtime.block_on(cli::run_cli(rest, Some(web_starter())))
    } else {
        run_gui(&runtime, &args)
    };
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    std::process::exit(code);
}

/// Desktop mode: same bootstrap as the CLI, then the egui window on the
/// main thread while the monitor and web server run on the runtime.
#[cfg(not(feature = "gui"))]
fn run_gui(_rt: &tokio::runtime::Runtime, _args: &[String]) -> i32 {
    unreachable!("built without the desktop app")
}

#[cfg(feature = "gui")]
fn run_gui(rt: &tokio::runtime::Runtime, args: &[String]) -> i32 {
    sm_app::crash::install_crash_handler("crashes");
    cli::chdir_to_exe_dir();
    if !sm_app::instance::acquire_single_instance() {
        message_box("StreaMonitor is already running.");
        return 1;
    }
    let config = cli::load_config();
    let log_dir = cli::resolve_log_dir(&config);
    let _ = std::fs::create_dir_all(&log_dir);

    let _guard = rt.enter();
    let hub = sm_app::init_logging(&log_dir, false);
    tracing::info!("StreaMonitor v{} starting (desktop)", env!("CARGO_PKG_VERSION"));
    let http = sm_net::HttpClient::from_config(&config);

    let cli::App { manager, .. } = cli::build_app(config, hub);
    let no_autostart = args.iter().any(|a| a == "--no-autostart");
    if !no_autostart {
        manager.start_all();
        manager.start_all_groups();
    }
    let ctl: Arc<dyn Control> = manager.control();

    // Web dashboard alongside the window.
    let web_stop = CancellationToken::new();
    let web_task = {
        let cfg = ctl.config();
        if cfg.web_enabled {
            let (ctl, stop) = (ctl.clone(), web_stop.clone());
            Some(rt.spawn(async move {
                if let Err(e) = sm_web::serve(ctl, &cfg, stop).await {
                    tracing::error!("Web dashboard failed: {e:#}");
                }
            }))
        } else {
            None
        }
    };

    let opts = sm_gui::GuiOptions {
        images: Some(Arc::new(NetImages { http, rt: rt.handle().clone() })),
        start_minimized: args.iter().any(|a| a == "--minimized"),
        ..Default::default()
    };
    let result = sm_gui::run_with(ctl.clone(), rt.handle().clone(), opts);

    // The window calls Control::shutdown on exit; make sure it happened
    // even if the window failed, then stop the web server.
    rt.block_on(async {
        ctl.shutdown().await;
        web_stop.cancel();
        if let Some(t) = web_task {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), t).await;
        }
    });
    manager.save_config();
    match result {
        Ok(()) => 0,
        Err(e) => {
            tracing::error!("Desktop app failed: {e:#}");
            message_box(&format!("StreaMonitor failed to start its window:\n{e:#}"));
            1
        }
    }
}

/// Site preview images through the app's own HTTP stack (proxy, browser
/// fingerprint), instead of the GUI's plain client.
#[cfg(feature = "gui")]
struct NetImages {
    http: sm_net::HttpClient,
    rt: tokio::runtime::Handle,
}

#[cfg(feature = "gui")]
impl sm_gui::ImageFetcher for NetImages {
    fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let resp = self.rt.block_on(self.http.get(url, 15));
        if !resp.ok() {
            anyhow::bail!("HTTP {} for {url}", resp.status);
        }
        Ok(resp.body.to_vec())
    }
}

/// The web server for the CLI's `web` command and `--web` flag.
fn web_starter() -> WebStarter {
    Arc::new(|ctl: Arc<dyn Control>, cfg: AppConfig| -> BoxFuture<'static, Result<Box<dyn WebHandle>, String>> {
        Box::pin(async move {
            let stop = CancellationToken::new();
            let (host, port) = (cfg.web_host.clone(), cfg.web_port);
            let task = tokio::spawn({
                let stop = stop.clone();
                async move { sm_web::serve(ctl, &cfg, stop).await }
            });
            // Surface bind errors instead of reporting a dead server.
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            if task.is_finished() {
                return match task.await {
                    Ok(Err(e)) => Err(format!("{e:#}")),
                    Ok(Ok(())) => Err("web server stopped immediately".into()),
                    Err(e) => Err(e.to_string()),
                };
            }
            Ok(Box::new(RunningWeb { host, port, stop, task }) as Box<dyn WebHandle>)
        })
    })
}

struct RunningWeb {
    host: String,
    port: u16,
    stop: CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl WebHandle for RunningWeb {
    fn local_url(&self) -> String {
        format!("http://localhost:{}/", self.port)
    }
    fn network_url(&self) -> String {
        let host = if self.host == "0.0.0.0" { local_ip().unwrap_or_else(|| self.host.clone()) } else { self.host.clone() };
        format!("http://{host}:{}/", self.port)
    }
    fn stop(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            self.stop.cancel();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.task).await;
        })
    }
}

/// LAN address of this machine (no packets are sent: UDP connect only
/// picks the outgoing interface).
fn local_ip() -> Option<String> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    Some(s.local_addr().ok()?.ip().to_string())
}

/// A GUI-subsystem exe has no console; borrow the parent's for `--cli`.
fn attach_console() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Console::{AllocConsole, AttachConsole, ATTACH_PARENT_PROCESS};
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            AllocConsole();
        }
    }
}

#[cfg(feature = "gui")]
fn message_box(text: &str) {
    tracing::error!("{text}");
    sm_gui::show_error_dialog("StreaMonitor", text);
}
