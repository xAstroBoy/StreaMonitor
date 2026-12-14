//! Dashboard against a fake manager.
//!
//!   cargo run -p sm-web --example mock_server [-- --bots 1200 --port 5055 --tls]
//!
//! Login: admin / admin. With `npm run dev` in `frontend/` the Vite dev
//! server proxies /api to this one.
//!
//! `--approve allow|always|deny` plays the desktop window for extension
//! sign-in requests and answers each after a moment; `--approve wait`
//! leaves them unanswered. Without it there is "no window".

use sm_core::config::AppConfig;
use sm_web::mock::MockControl;
use sm_web::{TlsMode, WebConfig};
use tokio_util::sync::CancellationToken;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).init();

    let args: Vec<String> = std::env::args().collect();
    let arg = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let bots: usize = arg("--bots").and_then(|v| v.parse().ok()).unwrap_or(500);
    let port: u16 = arg("--port").and_then(|v| v.parse().ok()).unwrap_or(5055);
    let tls = args.iter().any(|a| a == "--tls");

    let scratch = std::env::temp_dir().join("sm-web-mock");
    let mut cfg = AppConfig::default();
    cfg.config_dir = scratch.clone();
    cfg.downloads_dir = arg("--downloads").map(Into::into).unwrap_or_else(|| scratch.join("downloads"));
    cfg.web_port = port;
    if let Some(p) = arg("--password") {
        cfg.web_password = p;
    }
    std::fs::create_dir_all(&cfg.downloads_dir)?;

    let shutdown = CancellationToken::new();
    let ctl = MockControl::with_config(bots, cfg.clone());
    ctl.spawn_activity(shutdown.clone());
    if let Some(how) = arg("--approve") {
        use sm_core::approvals::Decision;
        let approvals = ctl.approvals.clone();
        approvals.set_ui(true);
        let decision = match how.as_str() {
            "allow" => Some(Decision::Allow),
            "always" => Some(Decision::AlwaysAllow),
            "deny" => Some(Decision::Deny),
            _ => None,
        };
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                for r in approvals.pending() {
                    println!("extension request #{} from {} ({}, {}): {how}", r.id, r.peer, r.name, r.origin);
                    if let Some(d) = decision {
                        approvals.answer(r.id, d);
                    }
                }
            }
        });
    }

    let web = WebConfig {
        host: arg("--host").unwrap_or_else(|| "127.0.0.1".into()),
        port,
        tls: if tls { TlsMode::SelfSigned { dir: scratch } } else { TlsMode::Off },
    };
    let sd = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        sd.cancel();
    });
    println!("{bots} fake models, login admin / {}", cfg.web_password);
    sm_web::serve(ctl, web, shutdown).await
}
