//! HTTP side of the server: UPnP description + SOAP control, media streaming,
//! thumbnails, the small web admin page and a JSON status endpoint.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use axum::body::Body;
use axum::extract::{ConnectInfo, Form, Path, Query, Request, State};
use axum::http::header::{ACCEPT_RANGES, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, HOST, LAST_MODIFIED, LOCATION, RANGE, USER_AGENT};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::serve::ListenerExt;
use axum::Router;

use crate::config::LiveMode;
use crate::didl::{self, CdAction, VideoItem};
use crate::engine::Engine;
use crate::catalog::{self as catalog_mod, Catalog, Node};
use crate::cluster;
use crate::library::{self, FileEntry, ROOT_ID};
use crate::metrics::{human_bytes, Bottleneck, Health, Outcome, RequestLog};
use crate::mkv_live::LIVE_TOTAL;
use crate::stream::{self, Follow, Plan, ReadJob};
use crate::streamonitor::SmStatus;
use crate::thumbs;

type St = State<Arc<Engine>>;

/// DLNA.ORG_OP=01 (byte seek) / CI=0 (not transcoded) / streaming-mode flags.
pub const DLNA_FEATURES: &str = "DLNA.ORG_OP=01;DLNA.ORG_CI=0;DLNA.ORG_FLAGS=01700000000000000000000000000000";
const SERVER: &str = "Windows/10 UPnP/1.0 StreaDLNA/1.0";

/// What a handler wants shown in the request log (SOAP action, stream plan).
#[derive(Clone)]
struct LogDetail(String);

fn xml(body: impl Into<String>) -> Response {
    ([(CONTENT_TYPE, "text/xml; charset=\"utf-8\"")], body.into()).into_response()
}

fn text(status: StatusCode, body: impl Into<String>) -> Response {
    (status, [(CONTENT_TYPE, "text/plain; charset=utf-8")], body.into()).into_response()
}

fn not_found() -> Response {
    text(StatusCode::NOT_FOUND, "not found")
}

fn set(resp: &mut Response, name: HeaderName, value: impl AsRef<str>) {
    if let Ok(v) = HeaderValue::from_str(value.as_ref()) {
        resp.headers_mut().insert(name, v);
    }
}

fn http_date(t: SystemTime) -> String {
    crate::ssdp::http_date(t.into())
}

pub fn router(engine: Arc<Engine>) -> Router {
    Router::new()
        .route("/description.xml", get(description))
        .route("/cd_scpd.xml", get(|| async { xml(didl::CONTENT_DIRECTORY_SCPD) }))
        .route("/cm_scpd.xml", get(|| async { xml(didl::CONNECTION_MANAGER_SCPD) }))
        .route("/cd/control", post(cd_control))
        .route("/cm/control", post(cm_control))
        // GENA: accept subscriptions so strict control points do not give up
        // (no events are sent; clients poll GetSystemUpdateID / re-browse).
        .route("/cd/event", any(event_sub))
        .route("/cm/event", any(event_sub))
        // Two shapes: /media/{id} and /media/{id}/{name}. Players derive the
        // container and VR layout from the trailing file name.
        .route("/media/{id}", get(media).head(media))
        .route("/media/{id}/{name}", get(media_named).head(media_named))
        .route("/thumb/{id}", get(thumb).head(thumb))
        // the other instances of the cluster ask how this one is (LAN only)
        .route("/cluster/hello", get(cluster_hello))
        // Called by the headset mod when a video is favorited / deleted in the player.
        .merge(
            Router::new()
                .route("/favorite/{id}", get(favorite))
                .route("/delete/{id}", get(delete))
                .layer(axum::middleware::from_fn_with_state(engine.clone(), guard_actions)),
        )
        .merge(
            Router::new()
                .route("/", get(admin))
                .route("/admin/add", post(admin_add))
                .route("/admin/remove", post(admin_remove))
                .route("/api/status", get(api_status))
                .layer(axum::middleware::from_fn_with_state(engine.clone(), guard_admin)),
        )
        .layer(axum::middleware::from_fn_with_state(engine.clone(), request_log))
        .with_state(engine)
}

pub async fn serve(engine: Arc<Engine>, listener: tokio::net::TcpListener) -> std::io::Result<()> {
    // Big media over Wi-Fi: no Nagle delay, and a large kernel send buffer so a
    // short radio hiccup does not immediately stall the reader.
    let listener = listener.tap_io(|tcp| {
        let _ = tcp.set_nodelay(true);
        let _ = socket2::SockRef::from(&*tcp).set_send_buffer_size(4 * 1024 * 1024);
        let _ = socket2::SockRef::from(&*tcp).set_keepalive(true);
    });
    axum::serve(listener, router(engine).into_make_service_with_connect_info::<SocketAddr>()).await
}

// ── access control ──────────────────────────────────────────────────────────

/// Constant-time comparison, so the secret cannot be guessed byte by byte
/// from response timings.
fn secret_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// `Authorization: Basic` with user `admin` and the configured password.
fn basic_auth_ok(headers: &HeaderMap, password: &str) -> bool {
    use base64::Engine as _;
    let Some(v) = headers.get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return false };
    let Some(b64) = v.strip_prefix("Basic ").or_else(|| v.strip_prefix("basic ")) else { return false };
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { return false };
    let Ok(raw) = String::from_utf8(raw) else { return false };
    let Some((user, pass)) = raw.split_once(':') else { return false };
    user == "admin" && secret_eq(pass, password)
}

/// Admin page: this PC always; elsewhere only with the admin password.
async fn guard_admin(State(engine): St, ConnectInfo(peer): ConnectInfo<SocketAddr>, req: Request, next: Next) -> Response {
    if peer.ip().is_loopback() {
        return next.run(req).await;
    }
    let password = engine.config().admin_password;
    if password.is_empty() {
        engine.hub.warn(format!("admin page refused for {} (no admin_password set; it only answers on this PC)", peer.ip()));
        return text(StatusCode::FORBIDDEN, "The admin page is only available on this PC. Set admin_password to allow it from the network.");
    }
    if basic_auth_ok(req.headers(), &password) {
        return next.run(req).await;
    }
    (StatusCode::UNAUTHORIZED, [(axum::http::header::WWW_AUTHENTICATE, "Basic realm=\"StreaDLNA\", charset=\"UTF-8\"")], "Login required").into_response()
}

/// `/favorite` and `/delete`: this PC, a valid `?token=`, or a device that is
/// actually using this server as a DLNA player.
async fn guard_actions(
    State(engine): St,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    req: Request,
    next: Next,
) -> Response {
    let ip = peer.ip();
    let cfg = engine.config();
    let token_ok = !cfg.action_token.is_empty() && q.get("token").is_some_and(|t| secret_eq(t, &cfg.action_token));
    let player_ok = cfg.trust_browsing_clients && engine.hub.browsed_recently(ip);
    if ip.is_loopback() || token_ok || player_ok {
        return next.run(req).await;
    }
    engine.hub.warn(format!("{} {} refused for {ip}: not a known player and no valid token", req.method(), req.uri().path()));
    text(StatusCode::FORBIDDEN, "Not allowed from this device.")
}

/// Every request is published with its latency (time to response headers).
async fn request_log(State(engine): St, ConnectInfo(peer): ConnectInfo<SocketAddr>, req: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let range = req.headers().get(RANGE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let agent = req.headers().get(USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let soap = path.ends_with("/control");
    let mut resp = if engine.hub.paused() {
        // paused from the tray: nothing is served until it is resumed
        let mut r = text(StatusCode::SERVICE_UNAVAILABLE, "server paused");
        set(&mut r, axum::http::header::RETRY_AFTER, "30");
        r
    } else {
        next.run(req).await
    };
    let detail = resp.extensions_mut().remove::<LogDetail>().map(|d| d.0).unwrap_or(range);
    set(&mut resp, axum::http::header::SERVER, SERVER);
    engine.hub.request(
        RequestLog { at: chrono::Local::now(), client: peer.ip(), method, path, detail, status: resp.status().as_u16(), latency: started.elapsed() },
        &agent,
        soap,
    );
    resp
}

/// The URL prefix clients should use: the address they reached us on (right on
/// multi-homed hosts), falling back to the detected LAN address.
fn base_url(engine: &Engine, headers: &HeaderMap) -> String {
    match headers.get(HOST).and_then(|v| v.to_str().ok()).filter(|h| !h.is_empty() && !h.contains(['/', ' ', '"', '<'])) {
        Some(h) => format!("http://{h}"),
        None => engine.base_url(),
    }
}

async fn description(State(engine): St) -> Response {
    xml(didl::description_xml(&engine.config().name, &engine.uuid))
}

async fn event_sub(State(engine): St, method: Method) -> Response {
    let mut r = StatusCode::OK.into_response();
    if method.as_str() == "SUBSCRIBE" {
        set(&mut r, HeaderName::from_static("sid"), format!("{}-sub", engine.uuid));
        set(&mut r, HeaderName::from_static("timeout"), "Second-1800");
    }
    r
}

// ── ContentDirectory / ConnectionManager control ─────────────────────────────

async fn cluster_hello(State(engine): St, ConnectInfo(peer): ConnectInfo<SocketAddr>) -> Response {
    if !cluster::is_lan(peer.ip()) {
        return text(StatusCode::FORBIDDEN, "LAN only");
    }
    let e2 = engine.clone();
    match tokio::task::spawn_blocking(move || e2.hello()).await {
        Ok(h) => axum::Json(h).into_response(),
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

/// Who a Browse is for and whether the other instances may be merged in.
#[derive(Debug, Clone, Copy, Default)]
pub struct BrowseCtx {
    /// The player (for a proxied Browse: the one the main forwarded).
    pub client: Option<std::net::IpAddr>,
    /// Merge the cluster peers in (never for a request from a peer).
    pub merge: bool,
}

async fn cd_control(State(engine): St, ConnectInfo(peer): ConnectInfo<SocketAddr>, headers: HeaderMap, body: String) -> Response {
    let soap_action = headers.get("SOAPACTION").and_then(|v| v.to_str().ok()).unwrap_or("");
    let from_peer = headers.contains_key(cluster::HDR_CLUSTER);
    let forwarded = headers.get(cluster::HDR_CLIENT).and_then(|v| v.to_str().ok()).and_then(|v| v.trim().parse::<std::net::IpAddr>().ok());
    // a player the main browses for may favorite / delete files of this instance
    if let Some(player) = forwarded.filter(|_| from_peer && engine.cluster.is_peer_ip(peer.ip())) {
        engine.hub.vouch(player, "Browse (through the cluster main)");
    }
    let ctx = BrowseCtx { client: Some(forwarded.filter(|_| from_peer).unwrap_or(peer.ip())), merge: !from_peer };
    let (mut resp, detail) = match didl::cd_action(soap_action, &body) {
        CdAction::Browse => {
            let req = didl::parse_browse(&body);
            let count = if req.count == usize::MAX { "all".to_string() } else { req.count.to_string() };
            let what = if req.object_id == ROOT_ID { "root".to_string() } else { library::try_path(&req.object_id).unwrap_or_else(|| req.object_id.clone()) };
            let detail = format!("{} {what} [{}+{count}]{}", req.flag, req.start, if from_peer { " (for the cluster main)" } else { "" });
            let base = base_url(&engine, &headers);
            let e2 = engine.clone();
            match tokio::task::spawn_blocking(move || browse_with(&e2, &req, &base, ctx)).await {
                Ok(Ok(resp)) => (xml(resp), detail),
                Ok(Err((code, msg))) => (fault(code, msg), format!("{detail} -> {msg}")),
                Err(e) => (text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()), detail),
            }
        }
        CdAction::GetSearchCapabilities => (xml(didl::simple_cd_response("GetSearchCapabilities", "SearchCaps", "")), "GetSearchCapabilities".into()),
        CdAction::GetSortCapabilities => (xml(didl::simple_cd_response("GetSortCapabilities", "SortCaps", "")), "GetSortCapabilities".into()),
        CdAction::GetSystemUpdateId => {
            (xml(didl::simple_cd_response("GetSystemUpdateID", "Id", &engine.update_id().to_string())), "GetSystemUpdateID".into())
        }
        CdAction::Unknown => (fault(401, "Invalid Action"), format!("unknown action {soap_action}")),
    };
    resp.extensions_mut().insert(LogDetail(detail));
    resp
}

async fn cm_control(headers: HeaderMap) -> Response {
    let action = headers.get("SOAPACTION").and_then(|v| v.to_str().ok()).unwrap_or("").trim_matches('"').rsplit('#').next().unwrap_or("").to_string();
    let mut resp = xml(didl::PROTOCOL_INFO_RESPONSE);
    resp.extensions_mut().insert(LogDetail(if action.is_empty() { "GetProtocolInfo".into() } else { action }));
    resp
}

fn fault(code: i32, msg: &str) -> Response {
    let mut r = xml(didl::soap_fault(code, msg));
    *r.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    r
}

/// Answer a Browse: the SOAP envelope with the escaped DIDL-Lite result, or a
/// UPnP error (701 = no such object).
pub fn browse(engine: &Engine, req: &didl::BrowseRequest, base: &str) -> Result<String, (i32, &'static str)> {
    browse_with(engine, req, base, BrowseCtx { client: None, merge: true })
}

/// The folder title of another instance's library.
fn peer_title(engine: &Engine, p: &cluster::Peer) -> String {
    if engine.config().emoji { format!("🖧 {}", p.label()) } else { p.label() }
}

/// Browse, merging the other instances of the cluster in when this one is the
/// main: their recordings under Live, their trees in a folder each, and every
/// `!p/...` object answered by the instance it belongs to.
pub fn browse_with(engine: &Engine, req: &didl::BrowseRequest, base: &str, ctx: BrowseCtx) -> Result<String, (i32, &'static str)> {
    let update_id = engine.update_id();
    if let Some(rest) = req.object_id.strip_prefix(cluster::PREFIX) {
        let (key, inner) = rest.split_once('/').ok_or((701, "No such object"))?;
        let peer = engine.cluster.peer(key).ok_or((701, "No such object"))?;
        let mut out = String::from(didl::DIDL_OPEN);
        let meta = req.flag == "BrowseMetadata";
        if meta && inner == ROOT_ID {
            out.push_str(&didl::container_xml(&req.object_id, ROOT_ID, &peer_title(engine, &peer)));
            out.push_str(didl::DIDL_CLOSE);
            return Ok(didl::browse_response(&out, 1, 1, update_id));
        }
        let parent = (!meta).then_some(req.object_id.as_str());
        let page = engine.cluster.browse_peer(&peer, inner, &req.flag, req.start, req.count, ctx.client, parent).ok_or((701, "No such object"))?;
        for e in &page.elements {
            out.push_str(e);
        }
        out.push_str(didl::DIDL_CLOSE);
        let total = if meta { page.elements.len() } else { page.total.max(page.elements.len()) };
        return Ok(didl::browse_response(&out, page.elements.len(), total, update_id));
    }
    let peers = if ctx.merge && engine.cluster.is_main() { engine.cluster.peers() } else { Vec::new() };
    if !peers.is_empty() && req.flag != "BrowseMetadata" && (req.object_id == ROOT_ID || req.object_id == catalog_mod::LIVE) {
        return browse_merged(engine, req, base, ctx, &peers, update_id);
    }
    browse_local(engine, req, base, update_id)
}

/// The root or the Live container with the other instances merged in.
fn browse_merged(engine: &Engine, req: &didl::BrowseRequest, base: &str, ctx: BrowseCtx, peers: &[cluster::Peer], update_id: u32) -> Result<String, (i32, &'static str)> {
    let lib = &engine.library;
    let cat = engine.catalog();
    let local = cat.children(lib, &req.object_id).ok_or((701, "No such object"))?;
    let mut parts: Vec<String> = Vec::new();
    let files: Vec<&FileEntry> = local.iter().filter_map(|c| if let Node::Video { file, .. } = c { Some(file) } else { None }).collect();
    if files.len() > 1 {
        library::par_for_each(&files, 8, |f| {
            lib.meta(f, lib.live.is_live(&f.real));
        });
    }
    let render = |c: &Node| match c {
        Node::Container { id, title, .. } => didl::container_xml(id, &req.object_id, title),
        Node::Video { file, .. } => video_xml(engine, &cat, &req.object_id, file, base),
    };
    if req.object_id == catalog_mod::LIVE {
        parts.extend(local.iter().map(render));
        for p in peers {
            if let Some(page) = engine.cluster.browse_peer(p, catalog_mod::LIVE, "BrowseDirectChildren", 0, usize::MAX, ctx.client, Some(catalog_mod::LIVE)) {
                parts.extend(page.elements);
            }
        }
    } else {
        // root: the live container shows as soon as any instance records
        let has_live = local.iter().any(|c| matches!(c, Node::Container { id, .. } if id == catalog_mod::LIVE));
        if !has_live && peers.iter().any(|p| !p.hello.live.is_empty()) {
            let title = if engine.config().emoji { format!("● {}", "Live now") } else { "Live now".to_owned() };
            parts.push(didl::container_xml(catalog_mod::LIVE, ROOT_ID, &title));
        }
        parts.extend(local.iter().map(render));
        for p in peers {
            parts.push(didl::container_xml(&format!("{}{}/{ROOT_ID}", cluster::PREFIX, p.key), ROOT_ID, &peer_title(engine, p)));
        }
    }
    let total = parts.len();
    let page: Vec<&String> = parts.iter().skip(req.start).take(req.count).collect();
    let mut out = String::from(didl::DIDL_OPEN);
    for s in &page {
        out.push_str(s);
    }
    out.push_str(didl::DIDL_CLOSE);
    Ok(didl::browse_response(&out, page.len(), total, update_id))
}

fn browse_local(engine: &Engine, req: &didl::BrowseRequest, base: &str, update_id: u32) -> Result<String, (i32, &'static str)> {
    let lib = &engine.library;
    let cat = engine.catalog();
    let mut out = String::from(didl::DIDL_OPEN);
    let (total, returned);
    if req.flag == "BrowseMetadata" {
        if req.object_id == ROOT_ID {
            out.push_str(&didl::container_xml(ROOT_ID, "-1", &engine.config().name));
        } else if let Some((title, parent)) = cat.container(lib, &req.object_id) {
            out.push_str(&didl::container_xml(&req.object_id, &parent, &title));
        } else if let Some((file, parent)) = lib.file(&req.object_id) {
            let parent = cat.live_parent(&file.real).unwrap_or(parent);
            out.push_str(&video_xml(engine, &cat, &parent, &file, base));
        } else {
            return Err((701, "No such object"));
        }
        total = 1;
        returned = 1;
    } else {
        let all = cat.children(lib, &req.object_id).ok_or((701, "No such object"))?;
        total = all.len();
        let page: Vec<Node> = all.into_iter().skip(req.start).take(req.count).collect();
        // Warm the metadata of this page in parallel so header reads overlap
        // instead of serialising (matters on network shares); each is bounded.
        let files: Vec<&FileEntry> = page.iter().filter_map(|c| if let Node::Video { file, .. } = c { Some(file) } else { None }).collect();
        if files.len() > 1 {
            library::par_for_each(&files, 8, |f| {
                lib.meta(f, lib.live.is_live(&f.real));
            });
        }
        for c in &page {
            match c {
                Node::Container { id, title, .. } => out.push_str(&didl::container_xml(id, &req.object_id, title)),
                Node::Video { file, .. } => out.push_str(&video_xml(engine, &cat, &req.object_id, file, base)),
            }
        }
        returned = page.len();
    }
    out.push_str(didl::DIDL_CLOSE);
    Ok(didl::browse_response(&out, returned, total, update_id))
}

fn video_xml(engine: &Engine, cat: &Catalog, parent_id: &str, listed: &FileEntry, base: &str) -> String {
    let lib = &engine.library;
    // one object per physical file: a link is answered with the video it leads to
    let indexed = cat.video_for(&listed.real).map_or(listed, |v| &v.file);
    let live = lib.live.is_live(&indexed.real);
    // A live file's indexed size is stale by definition: stat it now.
    let fresh = if live { library::stat_entry(&indexed.path) } else { None };
    let f = fresh.as_ref().unwrap_or(indexed);
    let info = lib.meta(f, live);
    // Live: duration = time since the recording started.
    let duration_sec = if live { f.created.and_then(|c| c.elapsed().ok()).map_or(0.0, |d| d.as_secs_f64()) } else { info.duration_sec };
    // the entry's own timestamp (a symlink's own time), like the file browser shows
    let own = std::fs::symlink_metadata(&f.path).and_then(|m| m.modified()).unwrap_or(f.mtime);
    let mtime: chrono::DateTime<chrono::Local> = own.into();
    let date = crate::catalog::video_date(&f.path, mtime.naive_local());
    let title = cat.title(f, &info, live);
    didl::video_item_xml(&VideoItem { id: &f.item_id(live), parent_id, path: &f.path, title: &title, base_url: base, info: &info, live, size: f.size, duration_sec, date })
}

// ── media ────────────────────────────────────────────────────────────────────

async fn media(State(engine): St, ConnectInfo(peer): ConnectInfo<SocketAddr>, method: Method, Path(id): Path<String>, headers: HeaderMap) -> Response {
    serve_media(engine, peer, method, &id, &headers).await
}

async fn media_named(
    State(engine): St,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    method: Method,
    Path((id, _name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    serve_media(engine, peer, method, &id, &headers).await
}

struct Opened {
    file: std::fs::File,
    real: String,
    len: u64,
    mtime: Option<SystemTime>,
    live: bool,
}

async fn serve_media(engine: Arc<Engine>, peer: SocketAddr, method: Method, id: &str, headers: &HeaderMap) -> Response {
    let Some(path) = engine.library.resolve_media(id) else { return not_found() };
    let e2 = engine.clone();
    let p2 = path.clone();
    // open + stat off the async threads (network shares can be slow)
    let opened = tokio::task::spawn_blocking(move || {
        // serve the real target: a symlink itself reports length 0
        let real = library::real_path(&p2);
        let file = stream::open_shared(&real).ok()?;
        let md = file.metadata().ok().filter(|m| m.is_file())?;
        // anything being streamed is a live candidate: it is polled from now on
        e2.library.live.observe(&real, md.len());
        let live = e2.library.live.is_live(&real);
        Some(Opened { file, len: md.len(), mtime: md.modified().ok(), live, real })
    })
    .await;
    let Ok(Some(o)) = opened else { return not_found() };

    let cfg = engine.config();
    let ctype = didl::content_type(&path);
    let is_mkv = path.to_lowercase().ends_with(".mkv");
    let range_hdr = headers.get(RANGE).and_then(|v| v.to_str().ok());
    let range = stream::parse_range(range_hdr);
    let head = method == Method::HEAD;
    // A HEAD is a player probing size / seekability before it starts issuing
    // Range requests: in auto mode answer it the way those requests will be
    // answered (fixed virtual size), not as a length-less chunked stream.
    let mode = if head && cfg.live.mode == LiveMode::Auto { LiveMode::VirtualSize } else { cfg.live.mode };
    let plan = stream::plan(range, o.len, o.live, mode, is_mkv);
    let agent = headers.get(USER_AGENT).and_then(|v| v.to_str().ok()).unwrap_or("");
    let title = didl::file_name(&path).to_string();

    let mut resp = Response::new(Body::empty());
    resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(ctype));
    resp.headers_mut().insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    // DLNA streaming headers: always sent (harmless for plain HTTP clients,
    // required by strict renderers even when they do not ask).
    resp.headers_mut().insert("transfermode.dlna.org", HeaderValue::from_static("Streaming"));
    resp.headers_mut().insert("contentfeatures.dlna.org", HeaderValue::from_static(DLNA_FEATURES));
    if let Some(m) = o.mtime.filter(|_| !o.live) {
        set(&mut resp, LAST_MODIFIED, http_date(m));
    }
    if o.live {
        resp.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }

    // (status, first byte, last byte, tail-follow parameters)
    let idle_end = Duration::from_secs(cfg.live.idle_end_secs.max(1));
    let (start, end, follow) = match plan {
        Plan::Unsatisfiable { len } => {
            *resp.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            set(&mut resp, CONTENT_RANGE, format!("bytes */{len}"));
            set(&mut resp, CONTENT_LENGTH, "0");
            resp.extensions_mut().insert(LogDetail(format!("{} -> unsatisfiable", range_hdr.unwrap_or(""))));
            return resp;
        }
        Plan::Full { len } => {
            set(&mut resp, CONTENT_LENGTH, len.to_string());
            (0, len.checked_sub(1), None)
        }
        Plan::Partial { start, end, len } => {
            *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            set(&mut resp, CONTENT_LENGTH, (end - start + 1).to_string());
            set(&mut resp, CONTENT_RANGE, format!("bytes {start}-{end}/{len}"));
            (start, Some(end), None)
        }
        Plan::LiveChunked => (0, None, Some(Follow { idle_end, abort_at_end: false, patch_header: false })),
        Plan::LiveVirtual { start, end, partial } => {
            let last = end.unwrap_or(LIVE_TOTAL - 1);
            set(&mut resp, CONTENT_LENGTH, (last - start + 1).to_string());
            if partial {
                *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
                set(&mut resp, CONTENT_RANGE, format!("bytes {start}-{last}/{LIVE_TOTAL}"));
            }
            // a closed range that ends inside what is written must not be aborted
            (start, end, Some(Follow { idle_end, abort_at_end: true, patch_header: is_mkv }))
        }
        Plan::LiveCues { start } => {
            *resp.status_mut() = StatusCode::PARTIAL_CONTENT;
            set(&mut resp, CONTENT_LENGTH, (LIVE_TOTAL - start).to_string());
            set(&mut resp, CONTENT_RANGE, format!("bytes {start}-{}/{LIVE_TOTAL}", LIVE_TOTAL - 1));
            resp.extensions_mut().insert(LogDetail(format!("{} live cues", range_hdr.unwrap_or(""))));
            if !head {
                let stats = engine.hub.stream_start(peer.ip(), agent, o.real.clone().into(), format!("{title} (seek index)"), start, None, true);
                *resp.body_mut() = stream::cues_body(o.real, start, stats, engine.hub.clone());
            }
            return resp;
        }
    };
    let mode = match plan {
        Plan::LiveChunked => " live chunked",
        Plan::LiveVirtual { .. } => " live virtual-size",
        _ => "",
    };
    resp.extensions_mut().insert(LogDetail(format!("{}{mode}", range_hdr.unwrap_or(""))));
    if head && plan == Plan::LiveChunked {
        // no length to report: an unsized (empty) body keeps hyper from adding
        // "Content-Length: 0", which a player would read as an empty file
        *resp.body_mut() = Body::from_stream(futures::stream::empty::<Result<bytes::Bytes, std::io::Error>>());
        return resp;
    }
    if head || (follow.is_none() && end.is_none()) {
        return resp; // HEAD, or an empty file
    }
    let stats = engine.hub.stream_start(peer.ip(), agent, o.real.clone().into(), title, start, end, follow.is_some());
    stats.file_len.store(o.len, std::sync::atomic::Ordering::Relaxed);
    let job = ReadJob { path: o.real, start, end, follow, chunk: cfg.chunk_kib.max(16) * 1024 };
    *resp.body_mut() = stream::spawn_reader(job, o.file, stats, engine.hub.clone(), engine.library.clone());
    resp
}

// ── thumbnails ───────────────────────────────────────────────────────────────

async fn thumb(State(engine): St, method: Method, Path(id): Path<String>) -> Response {
    let Some(path) = engine.library.resolve_media(&id) else { return not_found() };
    let e2 = engine.clone();
    let roots: Option<Vec<std::path::PathBuf>> = {
        let cfg = engine.config();
        cfg.posters_online.then(|| cfg.folders.iter().filter(|f| f.enabled).map(|f| f.path.clone()).collect())
    };
    let img = tokio::task::spawn_blocking(move || {
        let f = library::stat_entry(&path)?;
        let live = e2.library.live.is_live(&f.real);
        e2.thumbs.cover(&e2.library, &f, live, roots.as_deref())
    })
    .await;
    let Ok(Some(img)) = img else { return not_found() };
    let mut resp = Response::new(if method == Method::HEAD { Body::empty() } else { Body::from(bytes::Bytes::copy_from_slice(&img)) });
    resp.headers_mut().insert(CONTENT_TYPE, HeaderValue::from_static(thumbs::image_mime(&img)));
    set(&mut resp, CONTENT_LENGTH, img.len().to_string());
    resp
}

// ── favorite / delete (headset mod) ──────────────────────────────────────────

/// Name of the favorite link: "<model> - <file>" so favourites from different models don't collide.
pub fn favorite_base_name(real: &str) -> String {
    let model = didl::dir_name(real).map(didl::file_name).unwrap_or("");
    if model.is_empty() {
        didl::file_name(real).to_string()
    } else {
        format!("{model} - {}", didl::file_name(real))
    }
}

/// The n-th alternative when the link name is taken: "name (n).ext".
pub fn favorite_numbered(base_name: &str, n: u32) -> String {
    format!("{} ({n}){}", didl::file_stem(base_name), didl::extension(base_name))
}

fn make_link(link: &std::path::Path, real: &str) -> std::io::Result<()> {
    #[cfg(windows)]
    let sym = std::os::windows::fs::symlink_file(real, link); // needs admin / Developer Mode
    #[cfg(not(windows))]
    let sym = std::os::unix::fs::symlink(real, link);
    sym.or_else(|_| std::fs::hard_link(real, link)) // fallback: same-volume hard link
}

fn do_favorite(dir: &std::path::Path, path: &str) -> std::io::Result<Option<&'static str>> {
    let real = library::real_path(path);
    if !std::path::Path::new(&real).is_file() {
        return Ok(None);
    }
    std::fs::create_dir_all(dir)?;
    let base_name = favorite_base_name(&real);
    let mut link = dir.join(&base_name);
    let mut n = 2;
    while link.is_file() && n < 100 {
        link = dir.join(favorite_numbered(&base_name, n));
        n += 1;
    }
    if link.is_file() {
        return Ok(Some("already favorited"));
    }
    make_link(&link, &real)?;
    Ok(Some("favorited"))
}

async fn favorite(State(engine): St, Path(id): Path<String>) -> Response {
    let Some(path) = engine.library.resolve_media(&id) else { return not_found() };
    let dir = engine.config().favorites_dir;
    let p2 = path.clone();
    match tokio::task::spawn_blocking(move || do_favorite(&dir, &p2)).await {
        Ok(Ok(Some(msg))) => {
            engine.hub.info(format!("favorite: {path} ({msg})"));
            text(StatusCode::OK, msg)
        }
        Ok(Ok(None)) => not_found(),
        Ok(Err(e)) => {
            engine.hub.error(format!("favorite {path} failed: {e}"));
            text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn do_delete(path: &str) -> std::io::Result<bool> {
    let real = library::real_path(path);
    let mut any = false;
    if std::path::Path::new(&real).is_file() {
        std::fs::remove_file(&real)?; // the real content
        any = true;
    }
    if real.to_uppercase() != path.to_uppercase() && std::fs::symlink_metadata(path).is_ok() {
        let _ = std::fs::remove_file(path); // and the symlink, if any
    }
    Ok(any)
}

async fn delete(State(engine): St, Path(id): Path<String>) -> Response {
    let Some(path) = engine.library.resolve_media(&id) else { return not_found() };
    if engine.hub.is_streaming(std::path::Path::new(&library::real_path(&path))) {
        // the player usually still holds the stream open; deleting is fine on
        // Windows thanks to FILE_SHARE_DELETE, the stream just ends
        engine.hub.info(format!("deleting a file that is being streamed: {path}"));
    }
    let p2 = path.clone();
    let e2 = engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let r = do_delete(&p2);
        if let Some(parent) = std::path::Path::new(&p2).parent() {
            e2.library.refresh_dir(parent);
        }
        r
    })
    .await;
    match res {
        Ok(Ok(true)) => {
            engine.hub.warn(format!("deleted on client request: {path}"));
            text(StatusCode::OK, "deleted")
        }
        Ok(Ok(false)) => not_found(),
        Ok(Err(e)) => {
            engine.hub.error(format!("delete {path} failed: {e}"));
            text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
        }
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

// ── web admin (folder management from a browser; the GUI does the same) ──────

fn redirect(to: &str) -> Response {
    let mut r = StatusCode::FOUND.into_response();
    set(&mut r, LOCATION, to);
    r
}

async fn admin(State(engine): St, Query(q): Query<HashMap<String, String>>) -> Response {
    let cfg = engine.config();
    let roots: Vec<(String, bool)> = cfg.folders.iter().map(|f| (f.path.to_string_lossy().into_owned(), f.path.is_dir())).collect();
    let err = q.get("err").map(String::as_str).unwrap_or("");
    let page = didl::admin_page(&roots, &cfg.name, &engine.local_ip.to_string(), engine.port(), err);
    ([(CONTENT_TYPE, "text/html; charset=utf-8")], page).into_response()
}

async fn admin_add(State(engine): St, Form(form): Form<HashMap<String, String>>) -> Response {
    let path = form.get("path").cloned().unwrap_or_default();
    match tokio::task::spawn_blocking(move || engine.add_folder(std::path::Path::new(&path))).await {
        Ok(Ok(())) => redirect("/"),
        Ok(Err(e)) => redirect(&format!("/?err={}", didl::escape_data_string(&e))),
        Err(e) => text(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn admin_remove(State(engine): St, Form(form): Form<HashMap<String, String>>) -> Response {
    let path = form.get("path").cloned().unwrap_or_default();
    let _ = tokio::task::spawn_blocking(move || engine.remove_folder(std::path::Path::new(&path))).await;
    redirect("/")
}

/// Machine-readable snapshot of everything the GUI shows (headless diagnosis).
async fn api_status(State(engine): St) -> Response {
    let cfg = engine.config();
    let stall = Duration::from_secs(cfg.stall_secs.max(1));
    let streams: Vec<serde_json::Value> = engine
        .hub
        .streams()
        .iter()
        .map(|s| {
            let health = match s.health(stall) {
                Health::Flowing => "flowing",
                Health::WaitingForData => "waiting-for-new-data",
                Health::StalledClient => "stalled-client-not-reading",
                Health::StalledDisk => "stalled-disk-read",
                Health::Finished(Outcome::Completed) => "completed",
                Health::Finished(Outcome::ClientDisconnected) => "client-disconnected",
                Health::Finished(Outcome::RecordingEnded) => "recording-ended",
                Health::Finished(_) => "error",
            };
            let limited_by = match s.bottleneck() {
                Bottleneck::Client => "client",
                Bottleneck::Disk => "disk",
                Bottleneck::Balanced => "balanced",
                Bottleneck::Unknown => "unknown",
            };
            serde_json::json!({
                "id": s.id, "client": s.client.to_string(), "userAgent": s.user_agent, "file": s.path.to_string_lossy(),
                "live": s.live, "rangeStart": s.range_start, "rangeEnd": s.range_end, "position": s.position(),
                "bytesSent": s.bytes_sent.load(std::sync::atomic::Ordering::Relaxed), "sent": human_bytes(s.bytes_sent.load(std::sync::atomic::Ordering::Relaxed)),
                "rateBps": s.rate_bps.load(std::sync::atomic::Ordering::Relaxed), "idleMs": s.idle().as_millis() as u64,
                "health": health, "limitedBy": limited_by, "diskMs": s.disk_time().as_millis() as u64,
                "clientWaitMs": s.send_time().as_millis() as u64, "waitingForDataMs": s.wait_time().as_millis() as u64,
                "ageSecs": s.age().as_secs(),
            })
        })
        .collect();
    let clients: Vec<serde_json::Value> = engine
        .hub
        .clients()
        .iter()
        .map(|c| {
            let last = |v: &Option<(Instant, String)>| v.as_ref().map(|(t, s)| serde_json::json!({ "secsAgo": t.elapsed().as_secs(), "what": s }));
            serde_json::json!({
                "ip": c.ip.to_string(), "device": c.device, "userAgent": c.user_agent, "requests": c.requests,
                "lastSeenSecsAgo": c.last_seen.elapsed().as_secs(), "lastSsdp": last(&c.last_ssdp), "lastSoap": last(&c.last_soap), "lastHttp": last(&c.last_http),
            })
        })
        .collect();
    let folders: Vec<serde_json::Value> = engine
        .library
        .folders()
        .iter()
        .map(|f| {
            serde_json::json!({
                "path": f.path.to_string_lossy(), "enabled": f.enabled, "exists": f.exists, "items": f.items, "scanning": f.scanning,
                "scanned": f.scanned, "watched": f.watched, "errors": f.errors, "scanSecs": f.scan_took.as_secs_f64(),
            })
        })
        .collect();
    let live: Vec<serde_json::Value> = engine
        .library
        .live
        .snapshot()
        .iter()
        .map(|l| serde_json::json!({ "file": l.path, "size": l.size, "rateBps": l.rate_bps as u64, "live": l.live, "reportedByStreaMonitor": l.api, "secsSinceGrowth": l.since_growth.as_secs() }))
        .collect();
    let sm = match engine.streamonitor_status() {
        SmStatus::Disabled => serde_json::json!({ "state": "disabled" }),
        SmStatus::Connecting => serde_json::json!({ "state": "connecting" }),
        SmStatus::Connected { bots, recording } => serde_json::json!({ "state": "connected", "bots": bots, "recording": recording }),
        SmStatus::NotRunning => serde_json::json!({ "state": "not_running" }),
        SmStatus::Error(e) => serde_json::json!({ "state": "error", "error": e }),
    };
    let mode = match cfg.live.mode {
        LiveMode::Auto => "auto",
        LiveMode::Chunked => "chunked",
        LiveMode::VirtualSize => "virtual-size",
    };
    axum::Json(serde_json::json!({
        "name": cfg.name, "uuid": engine.uuid, "url": engine.base_url(), "uptimeSecs": engine.started.elapsed().as_secs(),
        "ssdp": engine.ssdp_status(), "streaMonitor": sm, "liveMode": mode, "updateId": engine.library.update_id(),
        "items": engine.library.total_items(), "scanning": engine.library.is_scanning(),
        "folders": folders, "liveFiles": live, "clients": clients, "streams": streams,
    }))
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorite_names() {
        assert_eq!(favorite_base_name(r"F:\StripChat\Model\rec.mkv"), "Model - rec.mkv");
        assert_eq!(favorite_base_name("rec.mkv"), "rec.mkv");
        assert_eq!(favorite_numbered("Model - rec.mkv", 2), "Model - rec (2).mkv");
    }

    #[test]
    fn admin_basic_auth() {
        use base64::Engine as _;
        let hdr = |s: &str| {
            let mut h = HeaderMap::new();
            let v = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(s));
            h.insert(axum::http::header::AUTHORIZATION, v.parse().unwrap());
            h
        };
        assert!(basic_auth_ok(&hdr("admin:s3cret"), "s3cret"));
        assert!(!basic_auth_ok(&hdr("admin:wrong"), "s3cret"));
        assert!(!basic_auth_ok(&hdr("other:s3cret"), "s3cret"));
        assert!(!basic_auth_ok(&hdr("admin:s3cre"), "s3cret"));
        assert!(!basic_auth_ok(&HeaderMap::new(), "s3cret"));
        assert!(secret_eq("abc", "abc") && !secret_eq("abc", "abd") && !secret_eq("abc", "ab"));
    }
}
