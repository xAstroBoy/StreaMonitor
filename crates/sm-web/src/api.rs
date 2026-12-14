//! REST handlers: models, groups, settings, status.

use crate::compat;
use crate::state::{bad, done, done_msg, fail, ok, reply, AppState, Js};
use crate::ws::{bot_json, groups_json};
use sm_core::control::ManagerEvent;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use sm_core::config::AppConfig;
use sm_core::Status;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

type UserSite = Path<(String, String)>;

pub async fn not_found() -> Response {
    fail(StatusCode::NOT_FOUND, "Unknown API route")
}

// ── status ───────────────────────────────────────────────────────────

pub async fn status(State(st): State<AppState>) -> Response {
    let snap = st.ctl.snapshot();
    let online = snap.bots.iter().filter(|b| matches!(b.status, Status::Public | Status::Online)).count();
    let recording = snap.bots.iter().filter(|b| b.recording).count();
    let running = snap.bots.iter().filter(|b| b.running).count();
    let disk = st.hub.disk(&st).await;
    reply(json!({
        "version": VERSION,
        "totalModels": snap.bots.len(),
        "onlineModels": online,
        "recordingModels": recording,
        "runningModels": running,
        "groups": snap.groups.len(),
        "protocol": "http/1.1, h2",
        "updatePending": false,
        "disk": disk,
    }))
}

pub async fn sites(State(st): State<AppState>) -> Response {
    Json(st.ctl.sites()).into_response()
}

pub async fn disk(State(st): State<AppState>) -> Response {
    let d = st.ctl.disk_usage().await;
    let used = if d.total_bytes > 0 { 100.0 * (1.0 - d.free_bytes as f64 / d.total_bytes as f64) } else { 0.0 };
    let mut v = serde_json::to_value(&d).unwrap_or_default();
    v["usedPercent"] = json!(used);
    reply(v)
}

#[derive(Deserialize)]
pub struct LogsQuery {
    max: Option<usize>,
    format: Option<String>,
}

/// Plain text lines like the C++ server by default; `?format=json` gives
/// the structured entries (`level`, `target`, `message`, `ts_ms`).
pub async fn logs(State(st): State<AppState>, Query(q): Query<LogsQuery>) -> Response {
    let entries = st.ctl.recent_logs(q.max.unwrap_or(1000).min(10_000));
    if q.format.as_deref() == Some("json") {
        return Json(entries).into_response();
    }
    let lines: Vec<String> = entries
        .iter()
        .filter_map(|e| match e {
            ManagerEvent::Log { level, target, message, ts_ms } => {
                let time = chrono::DateTime::from_timestamp_millis(*ts_ms)
                    .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                    .unwrap_or_default();
                Some(if target.is_empty() { format!("[{time}] [{level}] {message}") } else { format!("[{time}] [{level}] [{target}] {message}") })
            }
            _ => None,
        })
        .collect();
    Json(lines).into_response()
}

// ── models ───────────────────────────────────────────────────────────

/// Old field set plus the new fields; `?native=1` gives the same objects
/// the WebSocket sends (numeric `status`).
pub async fn models(State(st): State<AppState>, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let native = q.contains_key("native");
    let bots: Vec<Value> =
        st.ctl.snapshot().bots.iter().map(|b| if native { Value::Object(bot_json(b)) } else { compat::legacy_bot(b) }).collect();
    Json(bots).into_response()
}

pub async fn get_model(State(st): State<AppState>, Path((username, site)): UserSite) -> Response {
    let snap = st.ctl.snapshot();
    match snap.bots.iter().find(|b| b.username == username && b.site_slug.eq_ignore_ascii_case(&site)) {
        Some(b) => reply(compat::legacy_bot(b)),
        None => fail(StatusCode::NOT_FOUND, "Model not found"),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddBody {
    #[serde(default)]
    username: String,
    #[serde(default)]
    site: String,
    auto_start: Option<bool>,
}

pub async fn add_model(State(st): State<AppState>, body: Option<Js<AddBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    let username = b.username.trim();
    let site = b.site.trim();
    if username.is_empty() || site.is_empty() {
        return bad("username and site are required");
    }
    // "SC*" adds the flat and the VR room at once
    let targets: Vec<&str> = if site.eq_ignore_ascii_case("sc*") { vec!["SC", "SCVR"] } else { vec![site] };
    let mut added = 0;
    let mut last_err = String::new();
    for s in targets {
        match st.ctl.add_bot(username, s, b.auto_start.unwrap_or(true)).await {
            Ok(()) => added += 1,
            Err(e) => last_err = e,
        }
    }
    if added > 0 {
        (StatusCode::CREATED, Json(json!({ "success": true, "message": "Model added" }))).into_response()
    } else {
        bad(if last_err.is_empty() { "Failed to add model (already exists or invalid site)".to_string() } else { last_err })
    }
}

pub async fn remove_model(State(st): State<AppState>, Path((u, s)): UserSite) -> Response {
    done(st.ctl.remove_bot(&u, &s).await, "Model removed")
}
pub async fn start_model(State(st): State<AppState>, Path((u, s)): UserSite) -> Response {
    done(st.ctl.start_bot(&u, &s).await, "Model started")
}
pub async fn stop_model(State(st): State<AppState>, Path((u, s)): UserSite) -> Response {
    done(st.ctl.stop_bot(&u, &s).await, "Model stopped")
}
pub async fn restart_model(State(st): State<AppState>, Path((u, s)): UserSite) -> Response {
    done(st.ctl.restart_bot(&u, &s).await, "Model restarted")
}
pub async fn resync_model(State(st): State<AppState>, Path((u, s)): UserSite) -> Response {
    done_msg(st.ctl.resync_bot(&u, &s).await)
}
pub async fn move_model(State(st): State<AppState>, Path((u, s)): UserSite) -> Response {
    done_msg(st.ctl.move_to_unprocessed(Some(&u), Some(&s)).await)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyBody {
    use_proxy: bool,
}

pub async fn set_proxy(State(st): State<AppState>, Path((u, s)): UserSite, body: Option<Js<ProxyBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Missing 'useProxy' boolean field") };
    match st.ctl.set_use_proxy(&u, &s, b.use_proxy).await {
        Ok(()) => reply(json!({ "success": true, "useProxy": b.use_proxy })),
        Err(e) => bad(e),
    }
}

#[derive(Deserialize)]
pub struct EditBody {
    username: Option<String>,
    site: Option<String>,
}

pub async fn edit_model(State(st): State<AppState>, Path((u, s)): UserSite, body: Option<Js<EditBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    let new_user = b.username.as_deref().map(str::trim).filter(|v| !v.is_empty()).unwrap_or(&u).to_string();
    let new_site = b.site.as_deref().map(str::trim).filter(|v| !v.is_empty()).unwrap_or(&s).to_string();
    done(st.ctl.edit_bot(&u, &s, &new_user, &new_site).await, "Model updated")
}

#[derive(Deserialize)]
pub struct BulkItem {
    username: String,
    site: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BulkBody {
    action: String,
    #[serde(default)]
    items: Vec<BulkItem>,
    use_proxy: Option<bool>,
}

async fn bulk_one(ctl: std::sync::Arc<dyn sm_core::control::Control>, action: String, it: BulkItem, use_proxy: bool) -> (String, Result<(), String>) {
    let (u, s) = (it.username.as_str(), it.site.as_str());
    let r = match action.as_str() {
        "start" => ctl.start_bot(u, s).await,
        "stop" => ctl.stop_bot(u, s).await,
        "restart" => ctl.restart_bot(u, s).await,
        "remove" => ctl.remove_bot(u, s).await,
        "resync" => ctl.resync_bot(u, s).await.map(|_| ()),
        "move" => ctl.move_to_unprocessed(Some(u), Some(s)).await.map(|_| ()),
        _ => ctl.set_use_proxy(u, s, use_proxy).await,
    };
    (format!("{u} [{s}]"), r)
}

/// One request for an action on many models: `{action, items:[{username,
/// site}]}` with action start | stop | restart | remove | resync | move |
/// proxy (plus `useProxy`).
pub async fn bulk(State(st): State<AppState>, body: Option<Js<BulkBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    if !matches!(b.action.as_str(), "start" | "stop" | "restart" | "remove" | "resync" | "move" | "proxy") {
        return bad(format!("Unknown action '{}'", b.action));
    }
    let use_proxy = b.use_proxy.unwrap_or(false);
    // eight at a time, each in its own task
    let mut results: Vec<(String, Result<(), String>)> = Vec::with_capacity(b.items.len());
    let mut items = b.items.into_iter().peekable();
    while items.peek().is_some() {
        let mut set = tokio::task::JoinSet::new();
        for it in items.by_ref().take(8) {
            set.spawn(bulk_one(st.ctl.clone(), b.action.clone(), it, use_proxy));
        }
        while let Some(r) = set.join_next().await {
            results.push(r.unwrap_or_else(|e| ("?".into(), Err(e.to_string()))));
        }
    }
    let failed: Vec<Value> = results.iter().filter_map(|(id, r)| r.as_ref().err().map(|e| json!({ "model": id, "error": e }))).collect();
    let okc = results.len() - failed.len();
    let action = b.action.as_str();
    reply(json!({
        "success": failed.is_empty(),
        "ok": okc,
        "failed": failed.len(),
        "errors": failed,
        "message": format!("{action}: {okc} done{}", if failed.is_empty() { String::new() } else { format!(", {} failed", failed.len()) }),
    }))
}

pub async fn start_all(State(st): State<AppState>) -> Response {
    done(st.ctl.start_all().await, "All models started")
}
pub async fn stop_all(State(st): State<AppState>) -> Response {
    done(st.ctl.stop_all().await, "All models stopped")
}
pub async fn resync_all(State(st): State<AppState>) -> Response {
    done_msg(st.ctl.resync_all().await)
}

// ── groups ───────────────────────────────────────────────────────────

pub async fn groups(State(st): State<AppState>) -> Response {
    reply(groups_json(&st.ctl.snapshot()))
}

#[derive(Deserialize)]
pub struct Member {
    #[serde(default)]
    site: String,
    #[serde(default)]
    username: String,
}

#[derive(Deserialize)]
pub struct CreateGroupBody {
    #[serde(default)]
    name: String,
    #[serde(default)]
    members: Vec<Member>,
}

pub async fn create_group(State(st): State<AppState>, body: Option<Js<CreateGroupBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    let name = b.name.trim();
    if name.is_empty() {
        return bad("name is required");
    }
    let members = b.members.into_iter().filter(|m| !m.site.is_empty() && !m.username.is_empty()).map(|m| (m.site, m.username)).collect();
    match st.ctl.create_group(name, members).await {
        Ok(()) => (StatusCode::CREATED, Json(json!({ "success": true, "message": "Group created" }))).into_response(),
        Err(e) => bad(e),
    }
}

pub async fn remove_group(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    done(st.ctl.remove_group(&name).await, "Group removed")
}
pub async fn start_group(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    done(st.ctl.start_group(&name).await, "Group started")
}
pub async fn stop_group(State(st): State<AppState>, Path(name): Path<String>) -> Response {
    done(st.ctl.stop_group(&name).await, "Group stopped")
}

#[derive(Deserialize)]
pub struct PrimaryBody {
    index: usize,
}

pub async fn set_primary(State(st): State<AppState>, Path(name): Path<String>, body: Option<Js<PrimaryBody>>) -> Response {
    let Some(Js(b)) = body else { return bad("index is required") };
    done(st.ctl.set_primary_pairing(&name, b.index).await, "Primary pairing set")
}

pub async fn add_member(State(st): State<AppState>, Path(name): Path<String>, body: Option<Js<Member>>) -> Response {
    let Some(Js(b)) = body else { return bad("Invalid JSON") };
    if b.site.is_empty() || b.username.is_empty() {
        return bad("site and username are required");
    }
    done(st.ctl.add_to_group(&name, &b.site, &b.username).await, "Member added")
}

/// Takes the member from the JSON body (old dashboard) or from
/// `?site=&username=` (a DELETE body is dropped by some proxies).
pub async fn remove_member(
    State(st): State<AppState>,
    Path(name): Path<String>,
    Query(q): Query<std::collections::HashMap<String, String>>,
    body: Option<Js<Member>>,
) -> Response {
    let (site, username) = match body {
        Some(Js(b)) if !b.site.is_empty() => (b.site, b.username),
        _ => (q.get("site").cloned().unwrap_or_default(), q.get("username").cloned().unwrap_or_default()),
    };
    if site.is_empty() || username.is_empty() {
        return bad("site and username are required");
    }
    done(st.ctl.remove_from_group(&name, &site, &username).await, "Member removed")
}

// ── settings ─────────────────────────────────────────────────────────

/// The whole `AppConfig` with the keys of app_config.json. Secrets are
/// replaced by `web_password_set` / `stripchat_cookies_set`. The old
/// camelCase names are added too, unless the caller asks with `?native=1`
/// (the settings editor lists every key it gets).
pub async fn get_config(State(st): State<AppState>, Query(q): Query<std::collections::HashMap<String, String>>) -> Response {
    let cfg = st.ctl.config();
    let mut v = serde_json::to_value(&cfg).unwrap_or_default();
    if let Some(o) = v.as_object_mut() {
        o.insert("web_password".into(), json!(""));
        o.insert("web_password_set".into(), json!(!cfg.web_password.is_empty()));
        o.remove("stripchat_cookies");
        // the client ids are keys; the list is managed in the desktop window
        o.remove("web_extension_clients");
        o.insert("stripchat_cookies_set".into(), json!(!cfg.stripchat_cookies.is_empty()));
        o.insert("config_dir".into(), json!(cfg.config_dir));
        if !q.contains_key("native") {
            compat::add_legacy_config_keys(o);
        }
    }
    reply(v)
}

fn merge(base: &mut Value, patch: Value) {
    match (base, patch) {
        (Value::Object(b), Value::Object(p)) => {
            for (k, v) in p {
                match b.get_mut(&k) {
                    Some(slot) if slot.is_object() && v.is_object() => merge(slot, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, p) => *b = p,
    }
}

/// Partial update: only the keys present in the body change.
pub async fn put_config(State(st): State<AppState>, body: Option<Js<Value>>) -> Response {
    let Some(Js(Value::Object(patch))) = body else { return bad("Invalid JSON: expected an object") };
    let mut p = compat::normalize_config_patch(patch);
    for k in ["config_dir", "web_password_set", "stripchat_cookies_set", "proxy_count", "web_extension_clients"] {
        p.remove(k);
    }
    // an empty password means "keep the current one"
    if p.get("web_password").and_then(Value::as_str).is_some_and(str::is_empty) {
        p.remove("web_password");
    }
    let patch = Value::Object(p);
    let old = st.ctl.config();
    let mut v = match serde_json::to_value(&old) {
        Ok(v) => v,
        Err(e) => return fail(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    merge(&mut v, patch);
    let mut cfg: AppConfig = match serde_json::from_value(v) {
        Ok(c) => c,
        Err(e) => return bad(format!("Invalid settings: {e}")),
    };
    cfg.config_dir = old.config_dir.clone();
    cfg.recording_mode = cfg.recording_mode.clamp(0, 2);
    cfg.chunk_size_mb = cfg.chunk_size_mb.clamp(50, 10_000);
    cfg.chunk_duration_min = cfg.chunk_duration_min.clamp(1, 1440);
    if cfg.web_port == 0 {
        cfg.web_port = old.web_port;
    }
    let listener_changed = cfg.web_port != old.web_port || cfg.web_host != old.web_host;
    let login_changed = cfg.web_username != old.web_username || cfg.web_password != old.web_password;
    if let Err(e) = st.ctl.set_config(cfg).await {
        return bad(e);
    }
    if login_changed {
        st.sessions.clear();
    }
    reply(json!({
        "success": true,
        "message": if listener_changed { "Settings saved. The new web address applies after a restart." } else { "Settings saved" },
        "restartRequired": listener_changed,
        "loginRequired": login_changed,
    }))
}

/// Kept for old clients: settings are written by `set_config` already.
pub async fn save(State(st): State<AppState>) -> Response {
    let cfg = st.ctl.config();
    done(st.ctl.set_config(cfg).await, "Config saved")
}

pub async fn import_config(State(st): State<AppState>, body: String) -> Response {
    if body.trim().is_empty() {
        return bad("Request body must contain the Python SM config.json content");
    }
    match st.ctl.import_python_config(&body).await {
        Ok(r) => reply(json!({
            "success": true,
            "imported": r.imported,
            "skipped": r.skipped,
            "failed": r.failed,
            "errors": r.errors,
            "message": format!("{} models imported, {} skipped, {} failed", r.imported, r.skipped, r.failed),
        })),
        Err(e) => bad(e),
    }
}

// ── update / shutdown ────────────────────────────────────────────────

/// The self-updater is not part of `Control`; the routes exist so old
/// clients get a clear answer.
pub async fn update_info() -> Response {
    reply(json!({ "build": VERSION, "pending": false, "canRestart": false }))
}

pub async fn update_apply() -> Response {
    fail(StatusCode::NOT_IMPLEMENTED, "This build cannot restart itself")
}

pub async fn shutdown(State(st): State<AppState>) -> Response {
    let ctl = st.ctl.clone();
    // answer first, then stop
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        ctl.shutdown().await;
    });
    ok("Shutting down")
}
