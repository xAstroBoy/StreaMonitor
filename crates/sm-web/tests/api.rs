//! End-to-end tests: `serve()` with `MockControl` on a free port, driven
//! over real sockets with reqwest and tokio-tungstenite.

use futures::StreamExt;
use reqwest::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG, IF_NONE_MATCH, RANGE, SET_COOKIE};
use reqwest::{Method, StatusCode, Version};
use serde_json::{json, Value};
use sm_core::config::AppConfig;
use sm_core::control::Control;
use sm_core::Status;
use sm_web::mock::MockControl;
use sm_web::{TlsMode, WebConfig};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const BOTS: usize = 40;

struct Srv {
    base: String,
    port: u16,
    ctl: Arc<MockControl>,
    shutdown: CancellationToken,
    http: reqwest::Client,
    token: String,
    dir: tempfile::TempDir,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Drop for Srv {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// Every test client: rustls and no transparent decompression, said out
/// loud. `cargo test --workspace` builds reqwest once with the features of
/// all crates (sm-recorder adds native TLS, gzip and brotli); left to the
/// defaults the client would then use the system TLS (no ALPN, so no
/// HTTP/2) and strip the `content-encoding` headers these tests check.
fn client_builder() -> reqwest::ClientBuilder {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder().use_rustls_tls().no_gzip().no_brotli().no_deflate().no_zstd()
}

fn client() -> reqwest::Client {
    client_builder().danger_accept_invalid_certs(true).timeout(Duration::from_secs(20)).build().unwrap()
}

async fn start_with(tls: bool) -> Srv {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = AppConfig::default();
    cfg.config_dir = dir.path().join("cfg");
    cfg.downloads_dir = dir.path().join("downloads");
    std::fs::create_dir_all(&cfg.downloads_dir).unwrap();
    let ctl = MockControl::with_config(BOTS, cfg);
    let shutdown = CancellationToken::new();
    let port = free_port();
    let web = WebConfig { host: "127.0.0.1".into(), port, tls: if tls { TlsMode::SelfSigned { dir: dir.path().join("cfg") } } else { TlsMode::Off } };
    let task = tokio::spawn(sm_web::serve(ctl.clone() as Arc<dyn Control>, web, shutdown.clone()));
    let base = format!("{}://127.0.0.1:{port}", if tls { "https" } else { "http" });
    let http = client();
    let mut token = String::new();
    for _ in 0..200 {
        if let Ok(r) = http.post(format!("{base}/api/auth/login")).json(&json!({ "username": "admin", "password": "admin" })).send().await {
            assert_eq!(r.status(), 200);
            token = r.json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
            break;
        }
        assert!(!task.is_finished(), "server stopped early");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!token.is_empty(), "server did not come up");
    Srv { base, port, ctl, shutdown, http, token, dir, task }
}

async fn start() -> Srv {
    start_with(false).await
}

impl Srv {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }
    fn req(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http.request(method, self.url(path)).bearer_auth(&self.token)
    }
    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut r = self.req(method, path);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let res = r.send().await.unwrap();
        let status = res.status();
        let text = res.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }
    async fn get(&self, path: &str) -> (StatusCode, Value) {
        self.send(Method::GET, path, None).await
    }
    async fn post(&self, path: &str, body: Value) -> (StatusCode, Value) {
        self.send(Method::POST, path, Some(body)).await
    }
    /// (username, site slug) of a bot matching `f`.
    fn bot(&self, f: impl Fn(&sm_core::BotState) -> bool) -> (String, String) {
        let b = self.ctl.snapshot().bots.into_iter().find(|b| f(b)).expect("no such bot in the mock");
        (b.username, b.site_slug)
    }
    fn state(&self, user: &str, site: &str) -> Option<sm_core::BotState> {
        self.ctl.snapshot().bots.into_iter().find(|b| b.username == user && b.site_slug == site)
    }
    fn downloads(&self) -> PathBuf {
        self.dir.path().join("downloads")
    }
}

/// Every route that needs a session: (method, path).
const PROTECTED: &[(&str, &str)] = &[
    ("GET", "/api/auth/check"),
    ("PUT", "/api/auth/credentials"),
    ("GET", "/api/status"),
    ("GET", "/api/sites"),
    ("GET", "/api/disk"),
    ("GET", "/api/logs"),
    ("GET", "/api/models"),
    ("POST", "/api/models"),
    ("POST", "/api/models/bulk"),
    ("GET", "/api/models/x/CB"),
    ("PUT", "/api/models/x/CB"),
    ("DELETE", "/api/models/x/CB"),
    ("POST", "/api/models/x/CB/remove"),
    ("POST", "/api/models/x/CB/start"),
    ("POST", "/api/models/x/CB/stop"),
    ("POST", "/api/models/x/CB/restart"),
    ("POST", "/api/models/x/CB/resync"),
    ("PUT", "/api/models/x/CB/proxy"),
    ("POST", "/api/models/x/CB/move"),
    ("POST", "/api/start-all"),
    ("POST", "/api/stop-all"),
    ("POST", "/api/resync-all"),
    ("GET", "/api/groups"),
    ("POST", "/api/groups"),
    ("DELETE", "/api/groups/g"),
    ("POST", "/api/groups/g/start"),
    ("POST", "/api/groups/g/stop"),
    ("PUT", "/api/groups/g/primary"),
    ("POST", "/api/groups/g/members"),
    ("DELETE", "/api/groups/g/members"),
    ("GET", "/api/config"),
    ("PUT", "/api/config"),
    ("POST", "/api/save"),
    ("POST", "/api/import-config"),
    ("GET", "/api/update"),
    ("POST", "/api/update/apply"),
    ("POST", "/api/shutdown"),
    ("GET", "/api/files/roots"),
    ("GET", "/api/files"),
    ("GET", "/api/files/download"),
    ("POST", "/api/files/delete"),
    ("POST", "/api/files/move"),
    ("POST", "/api/files/merge"),
    ("POST", "/api/files/process"),
    ("GET", "/api/files/jobs"),
    ("GET", "/api/files/jobs/1"),
    ("GET", "/api/preview/x/CB"),
    ("GET", "/api/stream/x/CB"),
    ("GET", "/api/ws"),
];

#[tokio::test(flavor = "multi_thread")]
async fn auth_is_required_on_every_protected_route() {
    let s = start().await;
    for (m, path) in PROTECTED {
        let res = s.http.request(Method::from_bytes(m.as_bytes()).unwrap(), s.url(path)).send().await.unwrap();
        assert_eq!(res.status(), 401, "{m} {path} without a session");
        let body: Value = res.json().await.unwrap();
        assert_eq!(body["error"], "Authentication required", "{m} {path}");
    }
    // a made-up token is no better
    let res = s.http.get(s.url("/api/models")).bearer_auth("nope").send().await.unwrap();
    assert_eq!(res.status(), 401);
    assert!(!s.ctl.shutdown_called.load(Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread")]
async fn auth_is_accepted_in_every_form() {
    let s = start().await;

    let res = s.http.post(s.url("/api/auth/login")).json(&json!({ "username": "admin", "password": "wrong" })).send().await.unwrap();
    assert_eq!(res.status(), 401);
    assert_eq!(res.json::<Value>().await.unwrap()["error"], "Invalid credentials");
    let res = s.http.post(s.url("/api/auth/login")).body("not json").send().await.unwrap();
    assert_eq!(res.status(), 400);

    // login: token in the body and in an HttpOnly cookie
    let res = s.http.post(s.url("/api/auth/login")).json(&json!({ "username": "admin", "password": "admin" })).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let cookie = res.headers().get(SET_COOKIE).unwrap().to_str().unwrap().to_string();
    assert!(cookie.starts_with("sm_token=") && cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"), "{cookie}");
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["success"], true);
    let token = body["token"].as_str().unwrap().to_string();
    assert!(token.len() >= 32);

    // a JSON body sent as text/plain (how a cross-origin client avoids a preflight) is read too
    let res = s.http.post(s.url("/api/auth/login")).header(CONTENT_TYPE, "text/plain").body(r#"{"username":"admin","password":"admin"}"#).send().await.unwrap();
    assert_eq!(res.status(), 200);

    // Bearer
    let res = s.http.get(s.url("/api/auth/check")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["authenticated"], true);
    assert_eq!(body["username"], "admin");
    // cookie
    let res = s.http.get(s.url("/api/status")).header(COOKIE, format!("other=1; sm_token={token}")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    // ?token=
    let res = s.http.get(s.url(&format!("/api/status?token={token}"))).send().await.unwrap();
    assert_eq!(res.status(), 200);
    // HTTP Basic
    let res = s.http.get(s.url("/api/status")).basic_auth("admin", Some("admin")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let res = s.http.get(s.url("/api/status")).basic_auth("admin", Some("bad")).send().await.unwrap();
    assert_eq!(res.status(), 401);

    // logout ends that session only
    let res = s.http.post(s.url("/api/auth/logout")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.headers().get(SET_COOKIE).unwrap().to_str().unwrap().contains("Max-Age=0"));
    assert_eq!(s.http.get(s.url("/api/status")).bearer_auth(&token).send().await.unwrap().status(), 401);
    assert_eq!(s.get("/api/status").await.0, 200);

    // changing the login needs the current password and ends every session
    let (st, body) = s.send(Method::PUT, "/api/auth/credentials", Some(json!({ "currentPassword": "bad", "password": "x" }))).await;
    assert_eq!((st, body["error"].as_str()), (StatusCode::FORBIDDEN, Some("Current password incorrect")));
    let (st, body) = s.send(Method::PUT, "/api/auth/credentials", Some(json!({ "currentPassword": "admin", "username": "boss", "password": "s3cret" }))).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["success"], true);
    assert_eq!(s.get("/api/status").await.0, 401);
    let res = s.http.post(s.url("/api/auth/login")).json(&json!({ "username": "admin", "password": "admin" })).send().await.unwrap();
    assert_eq!(res.status(), 401);
    let res = s.http.post(s.url("/api/auth/login")).json(&json!({ "username": "boss", "password": "s3cret" })).send().await.unwrap();
    assert_eq!(res.status(), 200);
}

/// The fields the old dashboard (web-dashboard/src/lib/api.ts) reads.
#[tokio::test(flavor = "multi_thread")]
async fn read_routes_keep_the_old_shapes() {
    let s = start().await;

    let (st, v) = s.get("/api/status").await;
    assert_eq!(st, 200);
    assert!(v["version"].is_string());
    assert_eq!(v["totalModels"], BOTS);
    for k in ["onlineModels", "recordingModels"] {
        assert!(v[k].is_u64(), "status.{k}");
    }
    assert!(v["protocol"].is_string());
    for k in ["totalBytes", "freeBytes", "downloadDirBytes", "fileCount"] {
        assert!(v["disk"][k].is_u64(), "status.disk.{k}");
    }

    let (st, v) = s.get("/api/models").await;
    assert_eq!(st, 200);
    let models = v.as_array().unwrap();
    assert_eq!(models.len(), BOTS);
    for m in models {
        for k in ["username", "site", "siteSlug", "status", "prevStatus", "gender", "country", "websiteUrl", "previewUrl", "groupName", "roomId", "currentFile"] {
            assert!(m[k].is_string(), "model.{k} in {m}");
        }
        for k in ["statusCode", "consecutiveErrors", "fileCount", "totalBytes", "uptimeSeconds", "timeSinceStatusChange"] {
            assert!(m[k].is_number(), "model.{k}");
        }
        for k in ["running", "recording", "quitting", "mobile", "useProxy"] {
            assert!(m[k].is_boolean(), "model.{k}");
        }
        for k in ["bytesWritten", "segmentsRecorded", "stallsDetected", "restartsPerformed", "currentSpeed"] {
            assert!(m["recording_stats"][k].is_number(), "model.recording_stats.{k}");
        }
        assert!(m["recording_stats"]["currentFile"].is_string());
        // new fields ride along
        assert!(m["id"].is_string() && m["previewVersion"].is_u64() && m["lastStatusChangeMs"].is_i64());
    }
    let labels = ["Public", "Private", "Offline", "Long Offline", "Online", "Error", "Rate Limited", "Not Found", "Deleted", "Paused", "Unknown", "Cloudflare", "Restricted", "Connection Error"];
    assert!(models.iter().all(|m| labels.contains(&m["status"].as_str().unwrap())));
    let rec = models.iter().find(|m| m["recording"] == true).unwrap();
    assert_eq!((rec["status"].as_str(), rec["statusCode"].as_i64()), (Some("Public"), Some(200)));

    // one model, and the native (WebSocket) shape on request
    let (u, site) = s.bot(|b| b.recording);
    let (st, v) = s.get(&format!("/api/models/{u}/{site}")).await;
    assert_eq!((st, v["username"].as_str()), (StatusCode::OK, Some(u.as_str())));
    assert_eq!(s.get("/api/models/nobody/CB").await.0, 404);
    let (_, v) = s.get("/api/models?native=1").await;
    assert!(v[0]["status"].is_number() && v[0]["statusText"].is_string());

    let (st, v) = s.get("/api/sites").await;
    assert_eq!(st, 200);
    assert!(v.as_array().unwrap().iter().all(|x| x["name"].is_string() && x["slug"].is_string() && x["color"].is_u64()));

    let (st, v) = s.get("/api/disk").await;
    assert_eq!(st, 200);
    for k in ["totalBytes", "freeBytes", "downloadDirBytes", "fileCount", "usedPercent"] {
        assert!(v[k].is_number(), "disk.{k}");
    }

    let (st, v) = s.get("/api/config").await;
    assert_eq!(st, 200);
    for k in ["downloadsDir", "container", "userAgent", "webHost"] {
        assert!(v[k].is_string(), "config.{k}");
    }
    for k in ["wantedResolution", "webPort", "minFreeDiskPercent", "httpTimeoutSec", "chunkSizeMB", "proxyCount"] {
        assert!(v[k].is_number(), "config.{k}");
    }
    for k in ["webEnabled", "debug", "enablePreviewCapture", "stripchatCookiesSet"] {
        assert!(v[k].is_boolean(), "config.{k}");
    }
    assert!(v["encoding"]["crf"].is_number() && v["siteOptions"].is_object());
    // and the app_config.json keys for the new settings page
    assert!(v["downloads_dir"].is_string() && v["recorder"]["max_restarts"].is_number() && v["web_port"].is_number());
    assert!(v.get("ffmpegTuning").is_none() && v.get("ffmpeg").is_none(), "old names are only read");
    // the password never leaves the server
    assert_eq!(v["web_password"], "");
    assert_eq!(v["web_password_set"], true);
    assert!(v.get("webPassword").is_none_or(|p| p == ""));
    // the settings editor asks for the app_config.json keys alone
    let (_, v) = s.get("/api/config?native=1").await;
    assert!(v["downloads_dir"].is_string() && v["web_password_set"] == true);
    assert!(v.get("downloadsDir").is_none() && v.get("siteOptions").is_none() && v.get("proxyCount").is_none());

    let (st, v) = s.get("/api/groups").await;
    assert_eq!(st, 200);
    let g = &v[0];
    assert!(g["name"].is_string() && g["linkRecording"].is_boolean() && g["linkStatus"].is_boolean());
    assert!(g["members"][0]["site"].is_string() && g["members"][0]["username"].is_string());
    for k in ["running", "recording", "activeMobile"] {
        assert!(g["state"][k].is_boolean(), "group.state.{k}");
    }
    for k in ["activeUsername", "activeSite", "activeStatus"] {
        assert!(g["state"][k].is_string(), "group.state.{k}");
    }
    assert!(g["state"]["activePairingIdx"].is_number());
    assert!(g["state"]["pairings"][0]["status"].is_string() && g["state"]["pairings"][0]["mobile"].is_boolean());

    // logs: text lines as before, entries with ?format=json
    s.ctl.log("warn", "test", "hello from the test");
    let (st, v) = s.get("/api/logs").await;
    assert_eq!(st, 200);
    assert!(v.as_array().unwrap().iter().all(Value::is_string));
    assert!(v.as_array().unwrap().iter().any(|l| l.as_str().unwrap().contains("hello from the test")));
    let (_, v) = s.get("/api/logs?format=json&max=1").await;
    assert_eq!(v.as_array().unwrap().len(), 1);
    assert_eq!((v[0]["level"].as_str(), v[0]["message"].as_str()), (Some("warn"), Some("hello from the test")));
    assert!(v[0]["ts_ms"].is_i64());

    let (st, v) = s.get("/api/update").await;
    assert_eq!((st, v["pending"].as_bool()), (StatusCode::OK, Some(false)));
    assert_eq!(s.post("/api/update/apply", json!({})).await.0, 501);
    let (st, v) = s.get("/api/nope").await;
    assert_eq!(st, 404);
    assert!(v["error"].is_string());
}

#[tokio::test(flavor = "multi_thread")]
async fn model_actions() {
    let s = start().await;

    // add
    let (st, v) = s.post("/api/models", json!({ "username": "newone", "site": "CB", "autoStart": true })).await;
    assert_eq!((st, v["success"].as_bool()), (StatusCode::CREATED, Some(true)), "{v}");
    assert!(s.state("newone", "CB").unwrap().running);
    let (st, v) = s.post("/api/models", json!({ "username": "newone", "site": "CB" })).await;
    assert_eq!(st, 400);
    assert!(v["error"].as_str().unwrap().contains("already exists"));
    assert_eq!(s.post("/api/models", json!({ "username": "", "site": "CB" })).await.0, 400);
    assert_eq!(s.post("/api/models", json!({ "username": "x", "site": "NOPE" })).await.0, 400);
    let res = s.req(Method::POST, "/api/models").header(CONTENT_TYPE, "application/json").body("{oops").send().await.unwrap();
    assert_eq!(res.status(), 400);
    // autoStart false, and "SC*" adds the flat and the VR room
    assert_eq!(s.post("/api/models", json!({ "username": "paused1", "site": "BC", "autoStart": false })).await.0, 201);
    assert!(!s.state("paused1", "BC").unwrap().running);
    assert_eq!(s.post("/api/models", json!({ "username": "both", "site": "SC*" })).await.0, 201);
    assert!(s.state("both", "SC").is_some() && s.state("both", "SCVR").is_some());

    // stop / start / restart
    let (st, v) = s.post("/api/models/newone/CB/stop", json!({})).await;
    assert_eq!((st, v["success"].as_bool()), (StatusCode::OK, Some(true)));
    let b = s.state("newone", "CB").unwrap();
    assert!(!b.running && b.status == Status::NotRunning);
    assert_eq!(s.send(Method::POST, "/api/models/newone/CB/start", None).await.0, 200);
    assert!(s.state("newone", "CB").unwrap().running);
    assert_eq!(s.send(Method::POST, "/api/models/newone/CB/restart", None).await.0, 200);
    assert!(s.state("newone", "CB").unwrap().running);
    let (st, v) = s.send(Method::POST, "/api/models/newone/CB/resync", None).await;
    assert_eq!(st, 200);
    assert!(v["message"].as_str().unwrap().contains("resynced"));
    let (st, v) = s.send(Method::POST, "/api/models/newone/CB/move", None).await;
    assert_eq!(st, 200, "{v}");
    for action in ["start", "stop", "restart", "resync", "move"] {
        let (st, v) = s.send(Method::POST, &format!("/api/models/ghost/CB/{action}"), None).await;
        assert_eq!(st, 400, "{action} on a missing model");
        assert!(v["error"].as_str().unwrap().contains("not found"));
    }

    // proxy
    let (st, v) = s.send(Method::PUT, "/api/models/newone/CB/proxy", Some(json!({ "useProxy": true }))).await;
    assert_eq!((st, v["useProxy"].as_bool()), (StatusCode::OK, Some(true)));
    assert!(s.state("newone", "CB").unwrap().use_proxy);
    assert_eq!(s.send(Method::PUT, "/api/models/newone/CB/proxy", Some(json!({}))).await.0, 400);

    // edit
    let (st, v) = s.send(Method::PUT, "/api/models/newone/CB", Some(json!({ "username": "renamed", "site": "BC" }))).await;
    assert_eq!(st, 200, "{v}");
    assert!(s.state("newone", "CB").is_none() && s.state("renamed", "BC").is_some());

    // names with characters that need escaping in a URL
    assert_eq!(s.post("/api/models", json!({ "username": "odd name#1", "site": "CB" })).await.0, 201);
    assert_eq!(s.send(Method::POST, "/api/models/odd%20name%231/CB/stop", None).await.0, 200);
    assert!(!s.state("odd name#1", "CB").unwrap().running);
    assert_eq!(s.send(Method::DELETE, "/api/models/odd%20name%231/CB", None).await.0, 200);

    // remove, both forms
    assert_eq!(s.send(Method::DELETE, "/api/models/renamed/BC", None).await.0, 200);
    assert!(s.state("renamed", "BC").is_none());
    assert_eq!(s.send(Method::DELETE, "/api/models/renamed/BC", None).await.0, 400);
    assert_eq!(s.send(Method::POST, "/api/models/paused1/BC/remove", None).await.0, 200);
    assert!(s.state("paused1", "BC").is_none());

    // bulk
    let items: Vec<Value> = s.ctl.snapshot().bots.iter().take(20).map(|b| json!({ "username": b.username, "site": b.site_slug })).collect();
    let (st, v) = s.post("/api/models/bulk", json!({ "action": "stop", "items": items })).await;
    assert_eq!((st, v["ok"].as_u64(), v["failed"].as_u64()), (StatusCode::OK, Some(20), Some(0)), "{v}");
    assert!(s.ctl.snapshot().bots.iter().take(20).all(|b| !b.running));
    let (_, v) = s.post("/api/models/bulk", json!({ "action": "proxy", "useProxy": true, "items": items })).await;
    assert_eq!(v["ok"], 20);
    assert!(s.ctl.snapshot().bots.iter().take(20).all(|b| b.use_proxy));
    for action in ["start", "restart", "resync", "move"] {
        let (st, v) = s.post("/api/models/bulk", json!({ "action": action, "items": items })).await;
        assert_eq!((st, v["ok"].as_u64()), (StatusCode::OK, Some(20)), "bulk {action}: {v}");
    }
    let mut mixed = items[..2].to_vec();
    mixed.push(json!({ "username": "ghost", "site": "CB" }));
    let (st, v) = s.post("/api/models/bulk", json!({ "action": "remove", "items": mixed })).await;
    assert_eq!((st, v["ok"].as_u64(), v["failed"].as_u64(), v["success"].as_bool()), (StatusCode::OK, Some(2), Some(1), Some(false)));
    assert!(v["errors"][0]["model"].as_str().unwrap().contains("ghost"));
    assert_eq!(s.post("/api/models/bulk", json!({ "action": "explode", "items": [] })).await.0, 400);

    // everything at once
    assert_eq!(s.send(Method::POST, "/api/stop-all", None).await.0, 200);
    assert!(s.ctl.snapshot().bots.iter().all(|b| !b.running && !b.recording));
    assert_eq!(s.send(Method::POST, "/api/start-all", None).await.0, 200);
    assert!(s.ctl.snapshot().bots.iter().all(|b| b.running));
    let (st, v) = s.send(Method::POST, "/api/resync-all", None).await;
    assert_eq!(st, 200);
    assert!(v["message"].as_str().unwrap().contains("Resynced"));
}

#[tokio::test(flavor = "multi_thread")]
async fn group_actions() {
    let s = start().await;
    let bots: Vec<(String, String)> = s.ctl.snapshot().bots.iter().skip(20).take(3).map(|b| (b.site_slug.clone(), b.username.clone())).collect();
    let find = |v: &Value, name: &str| v.as_array().unwrap().iter().find(|g| g["name"] == name).cloned();

    let (st, v) = s.post("/api/groups", json!({ "name": "my group", "members": [{ "site": bots[0].0, "username": bots[0].1 }] })).await;
    assert_eq!((st, v["success"].as_bool()), (StatusCode::CREATED, Some(true)), "{v}");
    assert_eq!(s.post("/api/groups", json!({ "name": "my group" })).await.0, 400);
    assert_eq!(s.post("/api/groups", json!({ "name": "" })).await.0, 400);
    let g = find(&s.get("/api/groups").await.1, "my group").unwrap();
    assert_eq!(g["members"].as_array().unwrap().len(), 1);

    // members (the group name needs escaping)
    let (st, v) = s.post("/api/groups/my%20group/members", json!({ "site": bots[1].0, "username": bots[1].1 })).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(s.post("/api/groups/my%20group/members", json!({ "site": bots[2].0, "username": bots[2].1 })).await.0, 200);
    assert_eq!(s.post("/api/groups/my%20group/members", json!({ "site": bots[2].0, "username": bots[2].1 })).await.0, 400);
    assert_eq!(s.post("/api/groups/my%20group/members", json!({ "site": "" })).await.0, 400);
    assert_eq!(s.post("/api/groups/nope/members", json!({ "site": "CB", "username": "x" })).await.0, 400);

    // primary pairing
    let (st, _) = s.send(Method::PUT, "/api/groups/my%20group/primary", Some(json!({ "index": 2 }))).await;
    assert_eq!(st, 200);
    let g = find(&s.get("/api/groups").await.1, "my group").unwrap();
    assert_eq!(g["members"][0]["username"], bots[2].1.as_str());
    assert_eq!(s.send(Method::PUT, "/api/groups/my%20group/primary", Some(json!({ "index": 9 }))).await.0, 400);

    // remove a member: JSON body (old dashboard) and query string
    let (st, _) = s.send(Method::DELETE, "/api/groups/my%20group/members", Some(json!({ "site": bots[0].0, "username": bots[0].1 }))).await;
    assert_eq!(st, 200);
    let (st, _) = s.send(Method::DELETE, &format!("/api/groups/my%20group/members?site={}&username={}", bots[1].0, bots[1].1), None).await;
    assert_eq!(st, 200);
    assert_eq!(s.send(Method::DELETE, "/api/groups/my%20group/members", None).await.0, 400);
    let g = find(&s.get("/api/groups").await.1, "my group").unwrap();
    assert_eq!(g["members"].as_array().unwrap().len(), 1);

    // stop / start
    assert_eq!(s.send(Method::POST, "/api/groups/my%20group/stop", None).await.0, 200);
    assert_eq!(find(&s.get("/api/groups").await.1, "my group").unwrap()["state"]["running"], false);
    assert_eq!(s.send(Method::POST, "/api/groups/my%20group/start", None).await.0, 200);
    assert_eq!(find(&s.get("/api/groups").await.1, "my group").unwrap()["state"]["running"], true);
    assert_eq!(s.send(Method::POST, "/api/groups/nope/start", None).await.0, 400);

    // delete
    assert_eq!(s.send(Method::DELETE, "/api/groups/my%20group", None).await.0, 200);
    assert!(find(&s.get("/api/groups").await.1, "my group").is_none());
    assert_eq!(s.send(Method::DELETE, "/api/groups/my%20group", None).await.0, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn settings_import_and_shutdown() {
    let s = start().await;

    // app_config.json keys, partial ("ffmpeg": the old name of "recorder", still read)
    let (st, v) = s.send(Method::PUT, "/api/config", Some(json!({ "resolution": 720, "ffmpeg": { "max_restarts": 3 }, "site_options": { "CB": { "enabled": false, "quality": 480 } } }))).await;
    assert_eq!((st, v["success"].as_bool()), (StatusCode::OK, Some(true)), "{v}");
    let c = s.ctl.config();
    assert_eq!((c.resolution, c.recorder.max_restarts, c.recorder.rw_timeout_sec), (720, 3, 5));
    assert!(!c.site_options["CB"].enabled && c.site_options["CB"].quality == 480);
    assert_eq!(c.web_password, "admin", "an absent password stays");
    assert_eq!(c.config_dir, s.dir.path().join("cfg"), "config_dir is not a setting");

    // the old camelCase names, with their clamps
    let (st, v) = s
        .send(
            Method::PUT,
            "/api/config",
            Some(json!({
                "wantedResolution": 1080, "container": "mp4", "debug": true, "minFreeDiskPercent": 7.5, "chunkSizeMB": 5, "recordingMode": 9,
                "httpTimeoutSec": 12, "userAgent": "UA/1", "ffmpegTuning": { "maxRestarts": 4 }, "encoding": { "encoder": 2, "crf": 20 },
                "proxies": ["http://one:1", { "url": "socks5://two:2", "enabled": false, "name": "two" }], "siteOptions": { "SC": { "quality": 720 } },
                "stripchatCookies": "a=b", "webPassword": ""
            })),
        )
        .await;
    assert_eq!(st, 200, "{v}");
    let c = s.ctl.config();
    assert_eq!((c.resolution, c.debug, c.http_timeout_sec, c.user_agent.as_str()), (1080, true, 12, "UA/1"));
    assert_eq!(c.container, sm_core::ContainerFormat::Mp4);
    assert_eq!((c.chunk_size_mb, c.recording_mode), (50, 2), "clamped like the C++ server");
    assert_eq!((c.recorder.max_restarts, c.encoding.crf), (4, 20));
    assert_eq!(c.encoding.encoder, sm_core::EncoderType::X264);
    assert_eq!(c.proxies.len(), 2);
    assert_eq!((c.proxies[0].url.as_str(), c.proxies[0].enabled, c.proxies[1].enabled, c.proxies[1].name.as_str()), ("http://one:1", true, false, "two"));
    assert_eq!(c.site_options["SC"].quality, 720);
    assert!(!c.site_options["CB"].enabled, "other sites untouched");
    assert_eq!(c.stripchat_cookies, "a=b");
    assert_eq!(c.web_password, "admin", "an empty password means keep");
    let (_, v) = s.get("/api/config").await;
    assert_eq!((v["stripchat_cookies_set"].as_bool(), v["stripchatCookiesSet"].as_bool()), (Some(true), Some(true)));
    assert!(v.get("stripchat_cookies").is_none() && v.get("stripchatCookies").is_none(), "the cookie value is not sent back");

    // bad values are refused and change nothing
    let (st, v) = s.send(Method::PUT, "/api/config", Some(json!({ "container": "avi" }))).await;
    assert_eq!(st, 400);
    assert!(v["error"].as_str().unwrap().contains("Invalid settings"));
    assert_eq!(s.send(Method::PUT, "/api/config", Some(json!({ "web_port": "abc" }))).await.0, 400);
    assert_eq!(s.send(Method::PUT, "/api/config", Some(json!([1, 2]))).await.0, 400);
    assert_eq!(s.ctl.config().container, sm_core::ContainerFormat::Mp4);

    // a new port is stored and flagged as needing a restart
    let (st, v) = s.send(Method::PUT, "/api/config", Some(json!({ "web_port": 6001 }))).await;
    assert_eq!((st, v["restartRequired"].as_bool()), (StatusCode::OK, Some(true)));

    // a new password through settings ends the sessions
    let (st, v) = s.send(Method::PUT, "/api/config", Some(json!({ "web_password": "newpw" }))).await;
    assert_eq!((st, v["loginRequired"].as_bool()), (StatusCode::OK, Some(true)));
    assert_eq!(s.get("/api/config").await.0, 401);
    let res = s.http.post(s.url("/api/auth/login")).json(&json!({ "username": "admin", "password": "newpw" })).send().await.unwrap();
    let token = res.json::<Value>().await.unwrap()["token"].as_str().unwrap().to_string();
    let authed = |m: Method, p: &str| s.http.request(m, s.url(p)).bearer_auth(&token);

    let res = authed(Method::POST, "/api/save").send().await.unwrap();
    assert_eq!(res.status(), 200);

    // import of a Python StreaMonitor list (raw body, as the C++ route took it)
    let list = json!([{ "username": "imp1", "site": "CB", "running": true }, { "username": "imp2", "site": "SC" }, { "username": "imp1", "site": "CB" }, { "site": "CB" }]).to_string();
    let res = authed(Method::POST, "/api/import-config").body(list).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let v: Value = res.json().await.unwrap();
    assert_eq!((v["imported"].as_u64(), v["skipped"].as_u64(), v["failed"].as_u64()), (Some(2), Some(1), Some(1)), "{v}");
    assert!(v["message"].as_str().unwrap().contains("2 models imported"));
    assert_eq!(authed(Method::POST, "/api/import-config").send().await.unwrap().status(), 400);
    assert_eq!(authed(Method::POST, "/api/import-config").body("{bad").send().await.unwrap().status(), 400);

    // shutdown answers first, then calls the manager
    assert!(!s.ctl.shutdown_called.load(Ordering::SeqCst));
    assert_eq!(authed(Method::POST, "/api/shutdown").send().await.unwrap().status(), 200);
    for _ in 0..100 {
        if s.ctl.shutdown_called.load(Ordering::SeqCst) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(s.ctl.shutdown_called.load(Ordering::SeqCst));
}

fn is_jpeg(b: &[u8]) -> bool {
    b.len() > 100 && b[..3] == [0xFF, 0xD8, 0xFF] && b[b.len() - 2..] == [0xFF, 0xD9]
}

#[tokio::test(flavor = "multi_thread")]
async fn preview_etag_and_sizes() {
    let s = start().await;
    let previews: Vec<(String, String, bool)> = s
        .ctl
        .snapshot()
        .bots
        .iter()
        .filter(|b| b.preview_version > 0)
        .map(|b| (b.username.clone(), b.site_slug.clone(), s.ctl.preview(&b.id, 0).unwrap().jpeg.is_some()))
        .collect();
    // the mock delivers raw RGBA for some bots and a ready JPEG for others
    let raw = previews.iter().find(|p| !p.2).expect("a bot with an RGBA frame");
    let ready = previews.iter().find(|p| p.2).expect("a bot with a JPEG frame");

    for (u, site, has_jpeg) in [raw, ready] {
        let path = format!("/api/preview/{u}/{site}");
        let res = s.req(Method::GET, &path).send().await.unwrap();
        assert_eq!(res.status(), 200, "{path}");
        assert_eq!(res.headers()[CONTENT_TYPE], "image/jpeg");
        assert_eq!(res.headers()[CACHE_CONTROL], "private, no-cache");
        assert_eq!(res.headers()["x-preview-version"], "1");
        let etag = res.headers()[ETAG].to_str().unwrap().to_string();
        assert!(etag.starts_with("\"1-"), "{etag}");
        let full = res.bytes().await.unwrap();
        assert!(is_jpeg(&full), "full frame is a JPEG (source jpeg: {has_jpeg})");
        let full_w = image::load_from_memory(&full).unwrap().width();
        assert_eq!(full_w, if *has_jpeg { 640 } else { 480 });

        // unchanged: 304, no body
        let res = s.req(Method::GET, &path).header(IF_NONE_MATCH, &etag).send().await.unwrap();
        assert_eq!(res.status(), 304);
        assert_eq!(res.headers()[ETAG].to_str().unwrap(), etag);
        assert!(res.bytes().await.unwrap().is_empty());
        // a list and a weak validator match too; another tag does not
        let res = s.req(Method::GET, &path).header(IF_NONE_MATCH, format!("\"zzz\", W/{etag}")).send().await.unwrap();
        assert_eq!(res.status(), 304);
        let res = s.req(Method::GET, &path).header(IF_NONE_MATCH, "\"0-0\"").send().await.unwrap();
        assert_eq!(res.status(), 200);

        // smaller copies
        let res = s.req(Method::GET, &format!("{path}?w=300")).send().await.unwrap();
        let etag_320 = res.headers()[ETAG].to_str().unwrap().to_string();
        assert_ne!(etag_320, etag, "each size has its own tag");
        let mid = res.bytes().await.unwrap();
        assert!(is_jpeg(&mid));
        let img = image::load_from_memory(&mid).unwrap();
        assert_eq!((img.width(), img.height()), (320, 180));
        assert!(mid.len() < full.len());
        let tiny = s.req(Method::GET, &format!("{path}?w=24")).send().await.unwrap().bytes().await.unwrap();
        assert!(is_jpeg(&tiny) && tiny.len() < 1500, "blur-up placeholder is {} bytes", tiny.len());
        assert_eq!(image::load_from_memory(&tiny).unwrap().width(), 24);
        let res = s.req(Method::GET, &format!("{path}?w=300")).header(IF_NONE_MATCH, &etag_320).send().await.unwrap();
        assert_eq!(res.status(), 304);
        // wider than the frame: the frame as it is
        let big = s.req(Method::GET, &format!("{path}?w=4000")).send().await.unwrap().bytes().await.unwrap();
        assert_eq!(image::load_from_memory(&big).unwrap().width(), full_w);

        // a URL that names the current version may be cached for good
        let res = s.req(Method::GET, &format!("{path}?w=320&v=1")).send().await.unwrap();
        assert!(res.headers()[CACHE_CONTROL].to_str().unwrap().contains("immutable"));
        let res = s.req(Method::GET, &format!("{path}?w=320&v=7")).send().await.unwrap();
        assert_eq!(res.headers()[CACHE_CONTROL], "private, no-cache", "a stale version is not pinned");

        // a new frame: new tag, the old tag no longer matches, new pixels
        s.ctl.push_frame(&sm_core::bot_id(u, site));
        let res = s.req(Method::GET, &path).header(IF_NONE_MATCH, &etag).send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert!(res.headers()[ETAG].to_str().unwrap().starts_with("\"2-"));
        assert_ne!(res.bytes().await.unwrap(), full);
        let mid2 = s.req(Method::GET, &format!("{path}?w=300")).send().await.unwrap().bytes().await.unwrap();
        assert_ne!(mid2, mid, "the resized copy follows the frame");
    }

    // accepted through ?token= as an <img> needs it
    let res = s.http.get(s.url(&format!("/api/preview/{}/{}?token={}", raw.0, raw.1, s.token))).send().await.unwrap();
    assert_eq!(res.status(), 200);

    // no frame: 404, never cached
    let (u, site) = s.bot(|b| b.preview_version == 0);
    let res = s.req(Method::GET, &format!("/api/preview/{u}/{site}")).send().await.unwrap();
    assert_eq!(res.status(), 404);
    assert_eq!(res.headers()[CACHE_CONTROL], "no-store");
    assert_eq!(s.req(Method::GET, "/api/preview/ghost/CB").send().await.unwrap().status(), 404);
}

/// Splits a multipart/x-mixed-replace body into its JPEG parts.
fn take_parts(buf: &mut Vec<u8>) -> Vec<Vec<u8>> {
    // A part: boundary line, headers, empty line, JPEG, CRLF. The head of
    // the next part arrives in the same chunk as the picture before it, so
    // a complete frame is always followed by a complete head.
    const HEAD: &[u8] = b"--frame\r\nContent-Type: image/jpeg\r\n\r\n";
    const NEXT: &[u8] = b"\r\n--frame\r\n";
    let mut out = Vec::new();
    loop {
        if buf.len() < HEAD.len() {
            break;
        }
        assert_eq!(&buf[..HEAD.len()], HEAD, "a part opens with the boundary and its headers");
        let Some(len) = buf[HEAD.len()..].windows(NEXT.len()).position(|w| w == NEXT) else { break };
        out.push(buf[HEAD.len()..HEAD.len() + len].to_vec());
        // keep the boundary: it opens the next part
        buf.drain(..HEAD.len() + len + 2);
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn mjpeg_stream_yields_frames() {
    let s = start().await;
    let (u, site) = s.bot(|b| b.recording);
    let id = sm_core::bot_id(&u, &site);

    let feeder = {
        let (ctl, id) = (s.ctl.clone(), id.clone());
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(120)).await;
                ctl.push_frame(&id);
            }
        })
    };

    let res = s.http.get(s.url(&format!("/api/stream/{u}/{site}?fps=30&token={}", s.token))).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()[CONTENT_TYPE], "multipart/x-mixed-replace; boundary=frame");
    assert!(res.headers()[CACHE_CONTROL].to_str().unwrap().contains("no-store"));
    let mut body = res.bytes_stream();
    let mut buf = Vec::new();
    let mut frames: Vec<Vec<u8>> = Vec::new();
    let read = async {
        while frames.len() < 5 {
            let chunk = body.next().await.expect("stream ended early").unwrap();
            buf.extend_from_slice(&chunk);
            frames.extend(take_parts(&mut buf));
        }
    };
    tokio::time::timeout(Duration::from_secs(10), read).await.expect("five frames within 10 s");
    // nothing is held back: the head of the part to come is all that is left
    assert_eq!(buf, b"--frame\r\nContent-Type: image/jpeg\r\n\r\n", "a frame is complete in the chunk that brings it");
    feeder.abort();
    assert!(frames.iter().all(|f| is_jpeg(f)));
    assert!(frames.windows(2).all(|w| w[0] != w[1]), "each part is a new frame");
    drop(body);

    // a resized stream
    let res = s.http.get(s.url(&format!("/api/stream/{u}/{site}?w=160&token={}", s.token))).send().await.unwrap();
    let mut body = res.bytes_stream();
    let mut buf = Vec::new();
    let first = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            buf.extend_from_slice(&body.next().await.unwrap().unwrap());
            if let Some(f) = take_parts(&mut buf).into_iter().next() {
                break f;
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(image::load_from_memory(&first).unwrap().width(), 160);

    // the stream ends when the server shuts down
    s.shutdown.cancel();
    let ended = tokio::time::timeout(Duration::from_secs(5), async { while let Some(Ok(_)) = body.next().await {} }).await;
    assert!(ended.is_ok(), "stream closed on shutdown");
}

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Next JSON message for which `want` is true (others are skipped).
async fn next_msg(ws: &mut Ws, what: &str, want: impl Fn(&Value) -> bool) -> Value {
    let wait = async {
        loop {
            match ws.next().await.expect("socket closed").unwrap() {
                Message::Text(t) => {
                    let v: Value = serde_json::from_str(t.as_str()).unwrap();
                    if want(&v) {
                        return v;
                    }
                }
                Message::Close(_) => panic!("socket closed while waiting for {what}"),
                _ => {}
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(8), wait).await.unwrap_or_else(|_| panic!("no '{what}' message within 8 s"))
}

fn patch_for<'a>(diff: &'a Value, id: &str) -> Option<&'a Value> {
    diff["up"].as_array()?.iter().find(|p| p["id"] == id)
}

#[tokio::test(flavor = "multi_thread")]
async fn websocket_pushes_state_and_events() {
    let s = start().await;
    let ws_url = format!("ws://127.0.0.1:{}/api/ws", s.port);

    // no session: the upgrade is refused
    let err = tokio_tungstenite::connect_async(&ws_url).await.expect_err("upgrade without a token");
    assert!(err.to_string().contains("401"), "{err}");

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("{ws_url}?token={}", s.token)).await.unwrap();
    let hello = next_msg(&mut ws, "hello", |_| true).await;
    assert_eq!((hello["t"].as_str(), hello["user"].as_str()), (Some("hello"), Some("admin")));
    assert!(hello["version"].is_string());
    assert_eq!(hello["sites"].as_array().unwrap().len(), sm_web::mock::SITES.len());
    let snap = next_msg(&mut ws, "snap", |_| true).await;
    assert_eq!(snap["t"], "snap");
    let bots = snap["bots"].as_array().unwrap();
    assert_eq!(bots.len(), BOTS);
    assert!(bots.iter().all(|b| b["status"].is_number() && b["statusText"].is_string() && b["recordingStats"].is_object()));
    assert_eq!(snap["groups"].as_array().unwrap().len(), 6);
    // same order as the manager
    let order: Vec<String> = s.ctl.snapshot().bots.iter().map(|b| b.id.clone()).collect();
    assert_eq!(bots.iter().map(|b| b["id"].as_str().unwrap().to_string()).collect::<Vec<_>>(), order);

    // disk usage is pushed, not polled
    next_msg(&mut ws, "disk", |v| v["t"] == "disk" && v["totalBytes"].is_u64() && v["freeBytes"].is_u64()).await;

    // a REST action shows up as a diff with only the changed fields
    let (u, site) = s.bot(|b| b.running && !b.recording && b.status == Status::Offline);
    let id = sm_core::bot_id(&u, &site);
    assert_eq!(s.send(Method::POST, &format!("/api/models/{u}/{site}/stop"), None).await.0, 200);
    let diff = next_msg(&mut ws, "diff for stop", |v| v["t"] == "diff" && patch_for(v, &id).is_some()).await;
    let p = patch_for(&diff, &id).unwrap();
    assert_eq!((p["running"].as_bool(), p["status"].as_i64(), p["statusText"].as_str()), (Some(false), Some(2), Some("Paused")));
    assert!(p.get("username").is_none() && p.get("totalBytes").is_none(), "unchanged fields are not sent: {p}");

    // add: the whole new bot; remove: its id
    assert_eq!(s.post("/api/models", json!({ "username": "wsnew", "site": "CB" })).await.0, 201);
    let diff = next_msg(&mut ws, "diff for add", |v| v["t"] == "diff" && patch_for(v, "wsnew_CB").is_some()).await;
    let p = patch_for(&diff, "wsnew_CB").unwrap();
    assert_eq!((p["username"].as_str(), p["siteSlug"].as_str(), p["siteName"].as_str()), (Some("wsnew"), Some("CB"), Some("Chaturbate")));
    assert_eq!(s.send(Method::DELETE, "/api/models/wsnew/CB", None).await.0, 200);
    next_msg(&mut ws, "diff for remove", |v| v["t"] == "diff" && v["rm"].as_array().is_some_and(|r| r.iter().any(|x| x == "wsnew_CB"))).await;

    // a new preview frame bumps previewVersion for the tile
    let (ru, rsite) = s.bot(|b| b.recording);
    let rid = sm_core::bot_id(&ru, &rsite);
    let before = s.state(&ru, &rsite).unwrap().preview_version;
    s.ctl.push_frame(&rid);
    let diff = next_msg(&mut ws, "diff for a frame", |v| v["t"] == "diff" && patch_for(v, &rid).is_some_and(|p| p.get("previewVersion").is_some())).await;
    assert_eq!(patch_for(&diff, &rid).unwrap()["previewVersion"], before + 1);

    // counters that change without an event are caught by the 1 s pass
    s.ctl.step();
    next_msg(&mut ws, "diff for recording counters", |v| v["t"] == "diff" && patch_for(v, &rid).is_some_and(|p| p["recordingStats"]["bytesWritten"].is_u64())).await;

    // groups
    assert_eq!(s.post("/api/groups", json!({ "name": "wsgroup" })).await.0, 201);
    let g = next_msg(&mut ws, "groups", |v| v["t"] == "groups").await;
    assert!(g["groups"].as_array().unwrap().iter().any(|x| x["name"] == "wsgroup"));

    // log lines
    s.ctl.log("error", "test", "boom");
    let l = next_msg(&mut ws, "log", |v| v["t"] == "log" && v["lines"].as_array().is_some_and(|a| a.iter().any(|x| x["message"] == "boom"))).await;
    let line = l["lines"].as_array().unwrap().iter().find(|x| x["message"] == "boom").unwrap();
    assert_eq!((line["level"].as_str(), line["target"].as_str()), (Some("error"), Some("test")));
    assert!(line["ts_ms"].is_i64());

    // manager events (config saved)
    assert_eq!(s.send(Method::POST, "/api/save", None).await.0, 200);
    next_msg(&mut ws, "ev configSaved", |v| v["t"] == "ev" && v["events"].as_array().is_some_and(|a| a.iter().any(|e| e["type"] == "configSaved"))).await;

    // a second client gets the same state; both keep receiving
    let (mut ws2, _) = tokio_tungstenite::connect_async(format!("{ws_url}?token={}", s.token)).await.unwrap();
    let snap2 = next_msg(&mut ws2, "second snap", |v| v["t"] == "snap").await;
    let b2 = snap2["bots"].as_array().unwrap().iter().find(|b| b["id"] == id.as_str()).unwrap();
    assert_eq!(b2["running"], false, "the snapshot has the stop from before");
    assert_eq!(s.send(Method::POST, &format!("/api/models/{u}/{site}/start"), None).await.0, 200);
    for sock in [&mut ws, &mut ws2] {
        let d = next_msg(sock, "diff for start", |v| v["t"] == "diff" && patch_for(v, &id).is_some_and(|p| p["running"] == true)).await;
        assert_eq!(patch_for(&d, &id).unwrap()["statusText"], "Offline");
    }

    // the cookie works for the upgrade too (what a browser sends)
    let mut req = tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(ws_url.as_str()).unwrap();
    req.headers_mut().insert("cookie", format!("sm_token={}", s.token).parse().unwrap());
    let (mut ws3, _) = tokio_tungstenite::connect_async(req).await.unwrap();
    assert_eq!(next_msg(&mut ws3, "hello by cookie", |_| true).await["t"], "hello");

    // shutdown closes the sockets
    s.shutdown.cancel();
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match ws.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "socket closed on shutdown");
}

#[tokio::test(flavor = "multi_thread")]
async fn recording_files() {
    let s = start().await;
    let dl = s.downloads();
    let (u, site) = s.bot(|b| b.recording);
    let (idle_u, idle_site) = s.bot(|b| !b.recording);
    let rec_folder = format!("{u} [{site}]");
    let idle_folder = format!("{idle_u} [{idle_site}]");
    let write = |folder: &str, name: &str, len: usize| {
        let p = dl.join(folder).join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, (0..len).map(|i| (i % 251) as u8).collect::<Vec<u8>>()).unwrap();
        p
    };
    write(&rec_folder, "old.mkv", 5000);
    std::thread::sleep(Duration::from_millis(30));
    write(&rec_folder, "current.mkv", 3000);
    write(&idle_folder, "a.mp4", 4000);
    write(&idle_folder, "sub/b.ts", 1000);
    write(&idle_folder, "notes.txt", 10);
    write("orphan", "x.mkv", 2000);
    let outside = s.dir.path().join("secret.txt");
    std::fs::write(&outside, "secret").unwrap();
    let root = dl.to_string_lossy().to_string();
    let q = |folder: &str| format!("root={}&folder={}", urlenc(&root), urlenc(folder));

    // roots
    let (st, v) = s.get("/api/files/roots").await;
    assert_eq!(st, 200);
    assert_eq!((v["roots"][0]["kind"].as_str(), v["roots"][0]["exists"].as_bool()), (Some("downloads"), Some(true)));
    let folders = v["folders"].as_array().unwrap();
    assert_eq!(folders.len(), 3);
    let f = folders.iter().find(|f| f["name"] == idle_folder.as_str()).unwrap();
    assert_eq!((f["files"].as_u64(), f["bytes"].as_u64(), f["kind"].as_str()), (Some(3), Some(5010), Some("downloads")));
    assert!(f["newest"].as_i64().unwrap() > 0);
    assert_eq!((f["bot"]["username"].as_str(), f["bot"]["recording"].as_bool()), (Some(idle_u.as_str()), Some(false)));
    assert_eq!(folders.iter().find(|f| f["name"] == rec_folder.as_str()).unwrap()["bot"]["recording"], true);
    assert!(folders.iter().find(|f| f["name"] == "orphan").unwrap().get("bot").is_none());

    // one folder, newest first, sub-folders included
    let (st, v) = s.get(&format!("/api/files?{}", q(&idle_folder))).await;
    assert_eq!(st, 200, "{v}");
    let files = v["files"].as_array().unwrap();
    let names: Vec<&str> = files.iter().map(|f| f["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 3);
    assert!(names.contains(&"sub/b.ts") && names.contains(&"a.mp4"));
    assert_eq!(files.iter().find(|f| f["name"] == "notes.txt").unwrap()["video"], false);
    assert_eq!(files.iter().find(|f| f["name"] == "a.mp4").unwrap()["video"], true);
    assert_eq!(s.get("/api/files").await.0, 400);
    assert_eq!(s.get(&format!("/api/files?root={}&folder=nope", urlenc(&root))).await.0, 404);

    // nothing outside the known roots can be named
    let other = urlenc(&s.dir.path().to_string_lossy());
    assert_eq!(s.get(&format!("/api/files?root={other}&folder=downloads")).await.0, 404, "an unknown root");
    assert_eq!(s.get(&format!("/api/files?root={}&folder=..", urlenc(&root))).await.0, 400);
    assert_eq!(s.get(&format!("/api/files?root={}&folder={}", urlenc(&root), urlenc("a/b"))).await.0, 400);
    for bad in ["../secret.txt", "..%2F..%2Fsecret.txt", "sub/../../../secret.txt", "/etc/passwd", "C:%5CWindows%5Cwin.ini", "%5C%5Chost%5Cshare"] {
        let res = s.req(Method::GET, &format!("/api/files/download?{}&file={bad}", q(&idle_folder))).send().await.unwrap();
        assert_eq!(res.status(), 404, "download of {bad}");
    }
    let (st, v) = s.post("/api/files/delete", json!({ "root": root, "folder": idle_folder, "files": ["../../secret.txt", "..\\..\\secret.txt"] })).await;
    assert_eq!(st, 200);
    assert_eq!((v["deleted"].as_array().unwrap().len(), v["skipped"].as_array().unwrap().len()), (0, 2));
    assert!(outside.exists());

    // download: whole file, a range, as an attachment
    let path = format!("/api/files/download?{}&file=a.mp4", q(&idle_folder));
    let res = s.req(Method::GET, &path).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()[CONTENT_TYPE], "video/mp4");
    assert_eq!(res.headers()["accept-ranges"], "bytes");
    assert_eq!(res.bytes().await.unwrap().len(), 4000);
    let res = s.req(Method::GET, &path).header(RANGE, "bytes=1000-1099").send().await.unwrap();
    assert_eq!(res.status(), 206);
    assert_eq!(res.headers()[CONTENT_RANGE], "bytes 1000-1099/4000");
    let part = res.bytes().await.unwrap();
    assert_eq!((part.len(), part[0]), (100, (1000 % 251) as u8));
    let res = s.http.get(s.url(&format!("{path}&dl=1&token={}", s.token))).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.headers()["content-disposition"], "attachment; filename=\"a.mp4\"");
    let res = s.req(Method::GET, &format!("/api/files/download?{}&file={}", q(&idle_folder), urlenc("sub/b.ts"))).send().await.unwrap();
    assert_eq!((res.status(), res.bytes().await.unwrap().len()), (StatusCode::OK, 1000));

    // delete: the file being recorded is left alone
    let (st, v) = s.post("/api/files/delete", json!({ "root": root, "folder": rec_folder, "files": ["old.mkv", "current.mkv", "missing.mkv"] })).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!(v["deleted"], json!(["old.mkv"]));
    assert_eq!(v["freedBytes"], 5000);
    let skipped = v["skipped"].as_array().unwrap();
    assert!(skipped.iter().any(|x| x["name"] == "current.mkv" && x["reason"] == "being recorded"));
    assert!(skipped.iter().any(|x| x["name"] == "missing.mkv" && x["reason"] == "not found"));
    assert!(!dl.join(&rec_folder).join("old.mkv").exists() && dl.join(&rec_folder).join("current.mkv").exists());
    assert_eq!(s.post("/api/files/delete", json!({ "root": root, "folder": "../x", "files": [] })).await.0, 400);

    // merge needs two videos; a job id that does not exist is a 404
    let (st, v) = s.post("/api/files/merge", json!({ "root": root, "folder": "orphan" })).await;
    assert_eq!(st, 400);
    assert!(v["error"].as_str().unwrap().contains("at least two"));
    assert_eq!(s.get("/api/files/jobs/nope").await.0, 404);

    // a merge job runs and reports (the files are not real video, so it fails cleanly);
    // the retired "ffmpeg_path" key of older clients is still accepted and ignored
    write("orphan", "y.mkv", 2000);
    assert_eq!(s.send(Method::PUT, "/api/config", Some(json!({ "ffmpeg_path": "no-such-ffmpeg-binary" }))).await.0, 200);
    let (st, v) = s.post("/api/files/merge", json!({ "root": root, "folder": "orphan", "files": ["x.mkv", "y.mkv"], "output": "joined" })).await;
    assert_eq!(st, 202, "{v}");
    let job = v["job"]["id"].as_str().unwrap().to_string();
    assert_eq!((v["job"]["kind"].as_str(), v["job"]["output"].as_str()), (Some("merge"), Some("joined.mkv")));
    assert_eq!(v["job"]["inputs"], json!(["x.mkv", "y.mkv"]));
    let mut last = Value::Null;
    for _ in 0..100 {
        last = s.get(&format!("/api/files/jobs/{job}")).await.1;
        if last["state"] == "failed" || last["state"] == "done" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(last["state"], "failed", "{last}");
    assert!(last["message"].as_str().unwrap().contains("Merge failed"), "{last}");
    assert!(last["finishedAt"].as_i64().unwrap() > 0);
    assert!(!dl.join("orphan").join("joined.mkv").exists(), "no half-written output");
    assert!(std::fs::read_dir(dl.join("orphan")).unwrap().flatten().all(|e| !e.file_name().to_string_lossy().starts_with(".merge-")), "list file removed");
    assert!(dl.join("orphan").join("x.mkv").exists(), "sources kept after a failed merge");
    let (st, v) = s.get("/api/files/jobs").await;
    assert_eq!((st, v.as_array().unwrap().len()), (StatusCode::OK, 1));

    // StripHelper is not installed next to the test binary
    assert_eq!(s.post("/api/files/process", json!({ "root": root, "folder": "orphan" })).await.0, 501);

    // move: a folder without a bot goes to ../unprocessed; with a bot it is the manager's job
    let (st, v) = s.post("/api/files/move", json!({ "root": root, "folder": "orphan" })).await;
    assert_eq!((st, v["success"].as_bool()), (StatusCode::OK, Some(true)), "{v}");
    let unprocessed = s.dir.path().join("unprocessed");
    assert!(unprocessed.join("orphan").join("x.mkv").exists() && !dl.join("orphan").exists());
    let (st, v) = s.post("/api/files/move", json!({ "root": root, "folder": idle_folder })).await;
    assert_eq!(st, 200);
    assert!(v["message"].as_str().unwrap().contains(&idle_u), "{v}");
    let (st, v) = s.post("/api/files/move", json!({ "all": true })).await;
    assert_eq!((st, v["success"].as_bool()), (StatusCode::OK, Some(true)));
    assert_eq!(s.post("/api/files/move", json!({ "root": root, "folder": "nope" })).await.0, 404);

    // the unprocessed folder is now a root of its own
    let (_, v) = s.get("/api/files/roots").await;
    assert!(v["roots"].as_array().unwrap().iter().any(|r| r["kind"] == "unprocessed"));
    let f = v["folders"].as_array().unwrap().iter().find(|f| f["name"] == "orphan").unwrap().clone();
    assert_eq!(f["kind"], "unprocessed");
    let (st, v) = s.get(&format!("/api/files?root={}&folder=orphan", urlenc(f["root"].as_str().unwrap()))).await;
    assert_eq!((st, v["files"].as_array().unwrap().len()), (StatusCode::OK, 2));
}

/// Names with characters that mean something in a URL reach the manager
/// unchanged when the path is percent-encoded, as the dashboard does.
#[tokio::test(flavor = "multi_thread")]
async fn usernames_with_special_characters() {
    let s = start().await;
    for name in ["asya-", "dot.ted.name", "under_score-", "ünï_cødé", "sp ace", "per%cent", "plus+and&amp", "q?mark#hash"] {
        let (st, v) = s.post("/api/models", json!({ "username": name, "site": "CB", "autoStart": false })).await;
        assert_eq!(st, StatusCode::CREATED, "{name}: {v}");
        let base = format!("/api/models/{}/CB", urlenc(name));
        let (st, v) = s.get(&base).await;
        assert_eq!((st, v["username"].as_str()), (StatusCode::OK, Some(name)), "{name}");
        assert_eq!(s.post(&format!("{base}/start"), json!({})).await.0, 200, "{name}");
        assert!(s.state(name, "CB").unwrap().running, "{name}");
        assert_eq!(s.post(&format!("{base}/stop"), json!({})).await.0, 200, "{name}");
        // no frame yet: a clean 404, not a routing error
        assert_eq!(s.get(&format!("/api/preview/{}/CB", urlenc(name))).await.0, 404, "{name}");
        assert_eq!(s.send(Method::DELETE, &base, None).await.0, 200, "{name}");
        assert!(s.state(name, "CB").is_none(), "{name}");
    }
}

fn urlenc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn dashboard_cors_and_http2() {
    let s = start().await;

    // the embedded dashboard
    let res = s.http.get(s.url("/")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.headers()[CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));
    assert_eq!(res.headers()[CACHE_CONTROL], "no-cache");
    let etag = res.headers()[ETAG].to_str().unwrap().to_string();
    let html = res.text().await.unwrap();
    assert!(html.contains("StreaMonitor"));
    assert_eq!(s.http.get(s.url("/")).header(IF_NONE_MATCH, &etag).send().await.unwrap().status(), 304);
    // client-side routes fall back to the page; missing files do not
    let res = s.http.get(s.url("/some/view")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(res.text().await.unwrap().contains("StreaMonitor"));
    assert_eq!(s.http.get(s.url("/assets/missing.js")).send().await.unwrap().status(), 404);
    // built assets are cached for good and compressed
    if let Some(js) = html.split('"').find(|p| p.starts_with("/assets/") && p.ends_with(".js")) {
        let res = s.http.get(s.url(js)).header("accept-encoding", "gzip").send().await.unwrap();
        assert_eq!(res.status(), 200);
        assert!(res.headers()[CACHE_CONTROL].to_str().unwrap().contains("immutable"));
        assert_eq!(res.headers()["content-encoding"], "gzip");
    }

    // JSON is compressed, pictures are not
    let res = s.req(Method::GET, "/api/models").header("accept-encoding", "gzip").send().await.unwrap();
    assert_eq!(res.headers()["content-encoding"], "gzip");
    let (u, site) = s.bot(|b| b.preview_version > 0);
    let res = s.req(Method::GET, &format!("/api/preview/{u}/{site}")).header("accept-encoding", "gzip").send().await.unwrap();
    assert!(res.headers().get("content-encoding").is_none());

    // CORS: preflight without a session, any origin, private-network opt-in
    let res = s
        .http
        .request(Method::OPTIONS, s.url("/api/models"))
        .header("origin", "http://example.test")
        .header("access-control-request-method", "POST")
        .header("access-control-request-headers", "authorization,content-type")
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "preflight: {}", res.status());
    assert_eq!(res.headers()["access-control-allow-origin"], "*");
    assert!(res.headers()["access-control-allow-methods"].to_str().unwrap().contains("DELETE"));
    assert!(res.headers()["access-control-allow-headers"].to_str().unwrap().to_lowercase().contains("authorization"));
    assert_eq!(res.headers()["access-control-allow-private-network"], "true");
    let res = s.req(Method::GET, "/api/status").header("origin", "http://example.test").send().await.unwrap();
    assert_eq!(res.headers()["access-control-allow-origin"], "*");

    // plain HTTP/1.1 by default, HTTP/2 (h2c) when the client starts with it
    let res = s.req(Method::GET, "/api/status").send().await.unwrap();
    assert_eq!(res.version(), Version::HTTP_11);
    let h2 = client_builder().http2_prior_knowledge().build().unwrap();
    let res = h2.get(s.url("/api/status")).header(AUTHORIZATION, format!("Bearer {}", s.token)).send().await.unwrap();
    assert_eq!((res.status(), res.version()), (StatusCode::OK, Version::HTTP_2));

    // many requests at once
    let mut set = tokio::task::JoinSet::new();
    for i in 0..200 {
        let (http, url, token) = (s.http.clone(), s.url(if i % 2 == 0 { "/api/models" } else { "/api/status" }), s.token.clone());
        set.spawn(async move { http.get(url).bearer_auth(token).send().await.unwrap().status() });
    }
    while let Some(st) = set.join_next().await {
        assert_eq!(st.unwrap(), 200);
    }

    // graceful stop
    s.shutdown.cancel();
    let mut s = s;
    let done = tokio::time::timeout(Duration::from_secs(10), &mut s.task).await.expect("serve() returns after shutdown");
    done.unwrap().unwrap();
    assert!(s.http.get(s.url("/api/status")).send().await.is_err(), "port closed");
}

#[tokio::test(flavor = "multi_thread")]
async fn tls_mode_with_generated_certificate() {
    let s = start_with(true).await;
    let cfg_dir = s.dir.path().join("cfg");
    let cert = std::fs::read_to_string(cfg_dir.join("web_cert.pem")).expect("certificate written");
    assert!(cert.contains("BEGIN CERTIFICATE"));
    assert!(std::fs::read_to_string(cfg_dir.join("web_key.pem")).unwrap().contains("PRIVATE KEY"));

    // HTTPS, HTTP/2 through ALPN
    let res = s.req(Method::GET, "/api/status").send().await.unwrap();
    assert_eq!((res.status(), res.version()), (StatusCode::OK, Version::HTTP_2));
    assert_eq!(res.json::<Value>().await.unwrap()["totalModels"], BOTS);
    // HTTP/1.1 over TLS for clients without h2
    let h1 = client_builder().danger_accept_invalid_certs(true).http1_only().build().unwrap();
    let res = h1.get(s.url("/api/status")).bearer_auth(&s.token).send().await.unwrap();
    assert_eq!((res.status(), res.version()), (StatusCode::OK, Version::HTTP_11));
    // a client that checks certificates refuses the self-signed one
    let strict = client_builder().build().unwrap();
    assert!(strict.get(s.url("/api/status")).send().await.is_err());
    // no plain HTTP on the TLS port
    assert!(s.http.get(format!("http://127.0.0.1:{}/api/status", s.port)).send().await.map(|r| r.status().is_success()).unwrap_or(false) == false);

    // previews and the dashboard work the same
    let (u, site) = s.bot(|b| b.preview_version > 0);
    let res = s.req(Method::GET, &format!("/api/preview/{u}/{site}?w=320")).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let etag = res.headers()[ETAG].to_str().unwrap().to_string();
    assert!(is_jpeg(&res.bytes().await.unwrap()));
    assert_eq!(s.req(Method::GET, &format!("/api/preview/{u}/{site}?w=320")).header(IF_NONE_MATCH, etag).send().await.unwrap().status(), 304);
    assert_eq!(s.http.get(s.url("/")).send().await.unwrap().status(), 200);

    // the certificate is for this machine: localhost and 127.0.0.1 verify against it
    let pinned = client_builder().add_root_certificate(reqwest::Certificate::from_pem(cert.as_bytes()).unwrap()).build().unwrap();
    for host in ["127.0.0.1", "localhost"] {
        let res = pinned.get(format!("https://{host}:{}/api/status", s.port)).bearer_auth(&s.token).send().await;
        assert_eq!(res.unwrap_or_else(|e| panic!("{host} against the generated certificate: {e:?}")).status(), 200);
    }

    // WebSocket over TLS (HTTP/1.1 upgrade inside the TLS stream)
    let roots = {
        let mut r = rustls::RootCertStore::empty();
        for c in rustls_pemfile_certs(&cert) {
            r.add(c).unwrap();
        }
        r
    };
    #[allow(deprecated)]
    let tls = rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    let connector = tokio_tungstenite::Connector::Rustls(Arc::new(tls));
    let url = format!("wss://localhost:{}/api/ws?token={}", s.port, s.token);
    let (mut ws, _) = tokio_tungstenite::connect_async_tls_with_config(url, None, false, Some(connector)).await.expect("wss connect");
    assert_eq!(next_msg(&mut ws, "hello over wss", |_| true).await["t"], "hello");
    assert_eq!(next_msg(&mut ws, "snap over wss", |_| true).await["bots"].as_array().unwrap().len(), BOTS);

    // a restart reuses the stored certificate
    s.shutdown.cancel();
    let port = free_port();
    let shutdown = CancellationToken::new();
    let web = WebConfig { host: "127.0.0.1".into(), port, tls: TlsMode::SelfSigned { dir: cfg_dir.clone() } };
    let task = tokio::spawn(sm_web::serve(s.ctl.clone() as Arc<dyn Control>, web, shutdown.clone()));
    let mut ok = false;
    for _ in 0..100 {
        if let Ok(r) = pinned.get(format!("https://127.0.0.1:{port}/")).send().await {
            ok = r.status() == 200;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ok, "second server accepted with the first server's certificate");
    assert_eq!(std::fs::read_to_string(cfg_dir.join("web_cert.pem")).unwrap(), cert);
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), task).await;

    // PEM files given by the user
    let port = free_port();
    let shutdown = CancellationToken::new();
    let web = WebConfig { host: "127.0.0.1".into(), port, tls: TlsMode::Files { cert: cfg_dir.join("web_cert.pem"), key: cfg_dir.join("web_key.pem") } };
    let task = tokio::spawn(sm_web::serve(s.ctl.clone() as Arc<dyn Control>, web, shutdown.clone()));
    let mut ok = false;
    for _ in 0..100 {
        if let Ok(r) = pinned.get(format!("https://127.0.0.1:{port}/")).send().await {
            ok = r.status() == 200;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ok, "TlsMode::Files serves");
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(10), task).await;

    // missing files are an error, not a silent fallback to plain HTTP
    let web = WebConfig { host: "127.0.0.1".into(), port: free_port(), tls: TlsMode::Files { cert: "nope.pem".into(), key: "nope.key".into() } };
    let err = sm_web::serve(s.ctl.clone() as Arc<dyn Control>, web, CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").contains("nope.pem"), "{err:#}");
}

/// The DER certificates of a PEM text.
fn rustls_pemfile_certs(pem: &str) -> Vec<rustls::pki_types::CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject;
    rustls::pki_types::CertificateDer::pem_slice_iter(pem.as_bytes()).map(|c| c.unwrap()).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn bind_errors_and_open_mode() {
    // a port in use is reported
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let ctl = MockControl::new(3);
    let err = sm_web::serve(ctl.clone() as Arc<dyn Control>, WebConfig { host: "127.0.0.1".into(), port, tls: TlsMode::Off }, CancellationToken::new()).await.unwrap_err();
    assert!(format!("{err:#}").contains("cannot bind"), "{err:#}");

    // WebConfig comes from the app settings
    let mut cfg = AppConfig::default();
    cfg.web_host = "127.0.0.1".into();
    cfg.web_port = 5999;
    let web = WebConfig::from_app(&cfg);
    assert_eq!((web.host.as_str(), web.port, web.tls), ("127.0.0.1", 5999, TlsMode::Off));

    // an empty password turns the login off
    cfg.web_password = String::new();
    cfg.web_port = free_port();
    let ctl = MockControl::with_config(3, cfg.clone());
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(sm_web::serve(ctl as Arc<dyn Control>, WebConfig::from(&cfg), shutdown.clone()));
    let http = client();
    let mut got = None;
    for _ in 0..100 {
        if let Ok(r) = http.get(format!("http://127.0.0.1:{}/api/auth/check", cfg.web_port)).send().await {
            got = Some(r);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let res = got.expect("server up");
    assert_eq!(res.status(), 200);
    assert_eq!(res.json::<Value>().await.unwrap()["authRequired"], false);
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(10), task).await.unwrap().unwrap().unwrap();
}

const EXT_ORIGIN: &str = "chrome-extension://abcdefghijklmnopabcdefghijklmnop";

/// `POST /api/auth/extension` as an extension (or not) would send it.
async fn ext_ask(s: &Srv, origin: Option<&str>, client_id: &str) -> (StatusCode, Value) {
    let mut r = s.http.post(s.url("/api/auth/extension")).header(CONTENT_TYPE, "text/plain;charset=UTF-8").body(json!({ "clientId": client_id, "name": "SC Enhancer" }).to_string());
    if let Some(o) = origin {
        r = r.header("Origin", o);
    }
    let res = r.send().await.unwrap();
    let status = res.status();
    (status, res.json().await.unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn extension_sign_in_needs_an_approval() {
    use sm_core::approvals::Decision;
    let s = start().await;
    let approvals = s.ctl.approvals.clone();
    let (a, b, c) = ("client-aaaaaaaaaaaaaaaa", "client-bbbbbbbbbbbbbbbb", "client-cccccccccccccccc");

    // not an extension: refused before anything else, window or not
    approvals.set_ui(true);
    for origin in [None, Some("https://stripchat.com"), Some("http://127.0.0.1:5000"), Some("null")] {
        let (st, v) = ext_ask(&s, origin, a).await;
        assert_eq!(st, 403, "{origin:?}");
        assert!(v["error"].as_str().unwrap().contains("browser extension"), "{v}");
    }
    assert!(approvals.pending().is_empty(), "no popup for a website");

    // through a proxy the peer address says nothing
    let res = s.http.post(s.url("/api/auth/extension")).header("Origin", EXT_ORIGIN).header("X-Forwarded-For", "8.8.8.8").body(json!({ "clientId": a }).to_string()).send().await.unwrap();
    assert_eq!(res.status(), 403);
    assert!(res.json::<Value>().await.unwrap()["error"].as_str().unwrap().contains("proxy"));

    // a client id is required
    let (st, _) = ext_ask(&s, Some(EXT_ORIGIN), "short").await;
    assert_eq!(st, 400);
    let res = s.http.post(s.url("/api/auth/extension")).header("Origin", EXT_ORIGIN).send().await.unwrap();
    assert_eq!(res.status(), 400);

    // no desktop window: nobody can approve
    approvals.set_ui(false);
    let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), a).await;
    assert_eq!(st, 403);
    assert!(v["error"].as_str().unwrap().contains("without a window"), "{v}");
    assert!(approvals.pending().is_empty());

    // with a window: the request waits, and asking again is the same request
    approvals.set_ui(true);
    let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), a).await;
    assert_eq!(st, 202, "{v}");
    assert_eq!(v["pending"], true);
    assert!(v.get("token").is_none());
    let id = v["requestId"].as_u64().unwrap();
    let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), a).await;
    assert_eq!((st, v["requestId"].as_u64()), (StatusCode::ACCEPTED, Some(id)));
    let waiting = approvals.pending();
    assert_eq!(waiting.len(), 1);
    assert_eq!((waiting[0].id, waiting[0].origin.as_str(), waiting[0].client_id.as_str(), waiting[0].name.as_str()), (id, EXT_ORIGIN, a, "SC Enhancer"));
    assert!(waiting[0].peer.is_loopback());

    // "Allow": a session that works on a protected route, nothing saved
    assert!(approvals.answer(id, Decision::Allow));
    let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), a).await;
    assert_eq!(st, 200, "{v}");
    assert_eq!((v["success"].as_bool(), v["username"].as_str()), (Some(true), Some("admin")));
    let token = v["token"].as_str().unwrap().to_string();
    let res = s.http.get(s.url("/api/status")).query(&[("token", &token)]).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(s.ctl.config().web_extension_clients.is_empty());
    // allowed once: the next sign-in asks again
    let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), a).await;
    assert_eq!(st, 202);
    assert!(approvals.answer(v["requestId"].as_u64().unwrap(), Decision::Deny));

    // "Deny": refused, and no new popup for a while
    for _ in 0..2 {
        let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), a).await;
        assert_eq!(st, 403);
        assert!(v["error"].as_str().unwrap().contains("denied"), "{v}");
    }
    assert!(approvals.pending().is_empty());

    // "Always allow": saved, and from then on no popup and no window needed
    let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), b).await;
    assert_eq!(st, 202);
    assert!(approvals.answer(v["requestId"].as_u64().unwrap(), Decision::AlwaysAllow));
    let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), b).await;
    assert_eq!(st, 200, "{v}");
    let saved = s.ctl.config().web_extension_clients;
    assert_eq!(saved.len(), 1);
    assert_eq!((saved[0].origin.as_str(), saved[0].client_id.as_str(), saved[0].name.as_str(), saved[0].peer.as_str()), (EXT_ORIGIN, b, "SC Enhancer", "127.0.0.1"));
    assert!(saved[0].added > 1_700_000_000);

    approvals.set_ui(false);
    let mut cfg = s.ctl.config();
    cfg.web_password = "not-the-default".into();
    s.ctl.set_config(cfg).await.unwrap();
    let (st, v) = ext_ask(&s, Some(EXT_ORIGIN), b).await;
    assert_eq!(st, 200, "{v}");
    let token = v["token"].as_str().unwrap().to_string();
    let res = s.http.get(s.url("/api/models")).bearer_auth(&token).send().await.unwrap();
    assert_eq!(res.status(), 200);
    assert!(approvals.pending().is_empty());
    assert_eq!(s.ctl.config().web_extension_clients.len(), 1, "not saved twice");
    // the key alone is not enough: another extension, or a website, with it
    let (st, _) = ext_ask(&s, Some("chrome-extension://zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"), b).await;
    assert_eq!(st, 403);
    let (st, _) = ext_ask(&s, Some("https://stripchat.com"), b).await;
    assert_eq!(st, 403);
    let (st, _) = ext_ask(&s, Some(EXT_ORIGIN), c).await;
    assert_eq!(st, 403, "an unknown client and no window");

    // the list is not readable or writable through the settings API
    let res = s.http.get(s.url("/api/config")).bearer_auth(&token).send().await.unwrap();
    let v: Value = res.json().await.unwrap();
    assert!(v.get("web_extension_clients").is_none() && v.get("downloads_dir").is_some(), "{v}");
    let res = s.http.put(s.url("/api/config")).bearer_auth(&token).json(&json!({ "web_extension_clients": [], "debug": true })).send().await.unwrap();
    assert_eq!(res.status(), 200);
    let cfg = s.ctl.config();
    assert!(cfg.debug);
    assert_eq!(cfg.web_extension_clients.len(), 1);
}
