//! Web server + embedded dashboard (port of src/web/*).
//!
//! Everything goes through [`sm_core::control::Control`]; this crate knows
//! nothing about the manager's internals. The dashboard (Svelte, source in
//! `frontend/`) is compiled into `ui/` and embedded with rust-embed.
//!
//! ```ignore
//! sm_web::serve(ctl, WebConfig::from_app(&cfg), shutdown).await?;
//! ```

mod api;
mod assets;
mod auth;
pub mod compat;
mod files;
#[cfg(feature = "mock")]
pub mod mock;
mod preview;
mod state;
mod tls;
mod ws;

use anyhow::Context;
use axum::handler::Handler;
use axum::http::{header, HeaderName, HeaderValue, Method};
use axum::routing::{delete, get, post, put};
use axum::{middleware, Router};
use sm_core::config::AppConfig;
use sm_core::control::Control;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use tower_http::compression::CompressionLayer;
use tower_http::cors::{Any, CorsLayer};
use tower_http::set_header::SetResponseHeaderLayer;

pub use state::AppState;

/// How the listener is secured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum TlsMode {
    /// Plain HTTP/1.1 + h2c. Works on every device without a certificate.
    #[default]
    Off,
    /// HTTPS with a self-signed certificate kept in `dir` (generated on
    /// first use, reused afterwards).
    SelfSigned { dir: PathBuf },
    /// HTTPS with the given PEM files.
    Files { cert: PathBuf, key: PathBuf },
}

/// Listener settings. Credentials are not here: they are read from
/// `Control::config()` on every login so a change applies at once.
#[derive(Debug, Clone)]
pub struct WebConfig {
    pub host: String,
    pub port: u16,
    pub tls: TlsMode,
}

impl Default for WebConfig {
    fn default() -> Self {
        Self { host: "0.0.0.0".into(), port: 5000, tls: TlsMode::Off }
    }
}

impl WebConfig {
    /// Host and port from the app settings. TLS is opt-in through the
    /// environment, because `AppConfig` has no field for it:
    /// `SM_WEB_TLS=1` (self-signed, stored in the config dir) or
    /// `SM_WEB_CERT` + `SM_WEB_KEY` (PEM files).
    pub fn from_app(cfg: &AppConfig) -> Self {
        let tls = match (std::env::var_os("SM_WEB_CERT"), std::env::var_os("SM_WEB_KEY")) {
            (Some(cert), Some(key)) => TlsMode::Files { cert: cert.into(), key: key.into() },
            _ => match std::env::var("SM_WEB_TLS").as_deref() {
                Ok("1") | Ok("true") => TlsMode::SelfSigned { dir: cfg.config_dir.clone() },
                _ => TlsMode::Off,
            },
        };
        Self { host: cfg.web_host.clone(), port: cfg.web_port, tls }
    }
}

impl From<&AppConfig> for WebConfig {
    fn from(cfg: &AppConfig) -> Self {
        Self::from_app(cfg)
    }
}

/// Builds the router. Public so `sm-app` or tests can mount it elsewhere.
pub fn router(state: AppState) -> Router {
    // JSON API behind the session check.
    let protected = Router::new()
        .route("/auth/check", get(auth::check))
        .route("/auth/credentials", put(auth::credentials))
        .route("/status", get(api::status))
        .route("/sites", get(api::sites))
        .route("/disk", get(api::disk))
        .route("/logs", get(api::logs))
        .route("/models", get(api::models).post(api::add_model))
        .route("/models/bulk", post(api::bulk))
        .route("/models/{username}/{site}", delete(api::remove_model).put(api::edit_model).get(api::get_model))
        .route("/models/{username}/{site}/remove", post(api::remove_model))
        .route("/models/{username}/{site}/start", post(api::start_model))
        .route("/models/{username}/{site}/stop", post(api::stop_model))
        .route("/models/{username}/{site}/restart", post(api::restart_model))
        .route("/models/{username}/{site}/resync", post(api::resync_model))
        .route("/models/{username}/{site}/proxy", put(api::set_proxy))
        .route("/models/{username}/{site}/move", post(api::move_model))
        .route("/start-all", post(api::start_all))
        .route("/stop-all", post(api::stop_all))
        .route("/resync-all", post(api::resync_all))
        .route("/groups", get(api::groups).post(api::create_group))
        .route("/groups/{name}", delete(api::remove_group))
        .route("/groups/{name}/start", post(api::start_group))
        .route("/groups/{name}/stop", post(api::stop_group))
        .route("/groups/{name}/primary", put(api::set_primary))
        .route("/groups/{name}/members", post(api::add_member).delete(api::remove_member))
        .route("/config", get(api::get_config).put(api::put_config))
        .route("/save", post(api::save))
        .route("/import-config", post(api::import_config))
        .route("/update", get(api::update_info))
        .route("/update/apply", post(api::update_apply))
        .route("/shutdown", post(api::shutdown))
        .route("/files/roots", get(files::roots))
        .route("/files", get(files::list))
        .route("/files/delete", post(files::delete))
        .route("/files/move", post(files::move_folder))
        .route("/files/merge", post(files::merge))
        .route("/files/process", post(files::process))
        .route("/files/jobs", get(files::jobs))
        .route("/files/jobs/{id}", get(files::job))
        .layer(CompressionLayer::new())
        // Never compressed: images, the MJPEG stream, video ranges, WebSocket.
        .route("/preview/{username}/{site}", get(preview::preview))
        .route("/stream/{username}/{site}", get(preview::stream))
        .route("/files/download", get(files::download))
        .route("/ws", get(ws::handler))
        .layer(middleware::from_fn_with_state(state.clone(), auth::require));

    let open = Router::new()
        .route("/auth/login", post(auth::login))
        .route("/auth/extension", post(auth::extension))
        .route("/auth/logout", post(auth::logout));

    let api = protected.merge(open).fallback(api::not_found);

    // Same policy as the C++ server: any origin may call the API with a
    // session token (extensions, the DLNA tool, a dev server on :5173).
    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::DELETE, Method::OPTIONS])
        .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION, header::IF_NONE_MATCH])
        .expose_headers([header::ETAG])
        .max_age(Duration::from_secs(86400));

    Router::new()
        .nest("/api", api)
        .fallback(assets::serve.layer(CompressionLayer::new()))
        .layer(cors)
        // outside the CORS layer, so the preflight answer carries it too
        .layer(SetResponseHeaderLayer::if_not_present(
            HeaderName::from_static("access-control-allow-private-network"),
            HeaderValue::from_static("true"),
        ))
        .with_state(state)
}

/// Runs the web server until `shutdown` is cancelled.
pub async fn serve(ctl: Arc<dyn Control>, cfg: impl Into<WebConfig>, shutdown: CancellationToken) -> anyhow::Result<()> {
    let cfg: WebConfig = cfg.into();
    let state = AppState::new(ctl, shutdown.clone());
    tokio::spawn(ws::run_hub(state.clone()));
    let app = router(state);

    let host = if cfg.host.is_empty() { "0.0.0.0" } else { cfg.host.as_str() };
    let addr: SocketAddr = tokio::net::lookup_host((host, cfg.port))
        .await
        .with_context(|| format!("web: cannot resolve {host}:{}", cfg.port))?
        .next()
        .with_context(|| format!("web: no address for {host}:{}", cfg.port))?;

    let shown = if addr.ip().is_unspecified() { tls::local_ip().unwrap_or_else(|| "127.0.0.1".into()) } else { addr.ip().to_string() };

    match &cfg.tls {
        TlsMode::Off => {
            let listener = tokio::net::TcpListener::bind(addr).await.with_context(|| format!("web: cannot bind {addr}"))?;
            tracing::info!("Web dashboard: http://127.0.0.1:{0}  (network: http://{shown}:{0})", cfg.port);
            axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(shutdown.clone().cancelled_owned())
                .await?;
        }
        mode => {
            let rustls_cfg = tls::load(mode).await?;
            let handle = axum_server::Handle::new();
            let h = handle.clone();
            let sd = shutdown.clone();
            tokio::spawn(async move {
                sd.cancelled().await;
                h.graceful_shutdown(Some(Duration::from_secs(3)));
            });
            tracing::info!("Web dashboard: https://127.0.0.1:{0}  (network: https://{shown}:{0}, HTTP/2 + TLS)", cfg.port);
            axum_server::bind_rustls(addr, rustls_cfg)
                .handle(handle)
                .serve(app.into_make_service_with_connect_info::<SocketAddr>())
                .await
                .with_context(|| format!("web: cannot serve on {addr}"))?;
        }
    }
    tracing::info!("Web server stopped");
    Ok(())
}
