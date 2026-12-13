//! StripChat and StripChatVR (port of src/sites/stripchat.cpp and
//! src/sites/stripchatvr.cpp).
//!
//! Status comes from `/api/front/v2/models/{id}/cam`; the numeric id is
//! resolved once through `/api/front/users/user-ids/{name}`. Playlists
//! come from the doppiocdn edges and are Mouflon-protected: the master
//! names a public key, the variant URL is rewritten with the key pair and
//! every media playlist must be decoded ([`Site::rewrite_playlist`]).
//!
//! The VR plugin is the same code with a `_vr` stream suffix; it reports
//! Offline unless the model is broadcasting in VR.

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use rand::seq::SliceRandom;
use rand::Rng;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::{Gender, Status};
use sm_net::{m3u8, url_encode, HttpClient, HttpRequest, HttpResponse, MouflonInfo, MouflonKeys};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const CHROME_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) \
     AppleWebKit/537.36 (KHTML, like Gecko) Chrome/136.0.0.0 Safari/537.36";

const BROWSER_HEADERS: [(&str, &str); 6] = [
    ("Accept", "application/json, text/plain, */*"),
    ("Accept-Language", "en-US,en;q=0.9"),
    ("Referer", "https://stripchat.com/"),
    ("Sec-Fetch-Dest", "empty"),
    ("Sec-Fetch-Mode", "cors"),
    ("Sec-Fetch-Site", "same-origin"),
];

/// doppiocdn.media is what the site itself uses now.
const CDN_TLDS: [&str; 5] = ["media", "org", "com", "net", "live"];
const PLAYLIST_ATTEMPTS: u32 = 5;
const PLAYLIST_RETRY_DELAY: Duration = Duration::from_secs(3);

const VR_SETTING_KEYS: [&str; 10] = [
    "frameFormat",
    "stereoPacking",
    "horizontalAngle",
    "verticalAngle",
    "frame_format",
    "stereo_packing",
    "horizontal_angle",
    "vertical_angle",
    "packing",
    "angle",
];

#[derive(Default)]
struct State {
    last_info: Value,
    model_id: i64,
    /// HTTP status of the last id lookup (0 = network failure).
    last_resolve_status: u16,
    hls_stream_name: String,
    api_mobile_hint: bool,
    /// Recording a private show through a spy session.
    spy_recording: bool,
    last_vr_capable: bool,
    /// Keys of the last master, for media playlists without a key line.
    mouflon: MouflonInfo,
}

pub struct StripChat {
    b: SiteBase,
    vr: bool,
    s: Mutex<State>,
}

/// 16 random lowercase alphanumerics (the `uniq` cache buster).
fn generate_uniq() -> String {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let mut rng = rand::rng();
    (0..16).map(|_| CHARS[rng.random_range(0..CHARS.len())] as char).collect()
}

fn shuffled_hosts() -> Vec<&'static str> {
    let mut hosts = CDN_TLDS.to_vec();
    hosts.shuffle(&mut rand::rng());
    hosts
}

fn master_url(tld: &str, stream_name: &str, vr: bool) -> String {
    // The VR master carries "_auto" exactly like the flat one:
    // https://edge-hls.doppiocdn.media/hls/<id>_vr/master/<id>_vr_auto.m3u8
    let vr = if vr { "_vr" } else { "" };
    format!("https://edge-hls.doppiocdn.{tld}/hls/{stream_name}{vr}/master/{stream_name}{vr}_auto.m3u8")
}

fn api_request(url: &str, timeout_sec: u32) -> HttpRequest {
    HttpRequest::get(url).timeout(timeout_sec).user_agent(CHROME_USER_AGENT).headers(&BROWSER_HEADERS)
}

fn mentions_cloudflare(resp: &HttpResponse) -> bool {
    let body = resp.text();
    body.contains("cloudflare") || body.contains("Cloudflare")
}

/// The API refused the client itself (418, or a 403 that is not a
/// Cloudflare challenge). Reported for clients with browser TLS
/// emulation; a plain client with ordinary headers gets 200.
fn refused_client(resp: &HttpResponse) -> bool {
    resp.status == 418 || (resp.status == 403 && !mentions_cloudflare(resp))
}

/// API requests go out without browser emulation. Set for the whole
/// process by the first request that only worked that way (and cleared
/// again if the site flips).
static API_PLAIN_MODE: AtomicBool = AtomicBool::new(false);

/// The opt-in key list URL is fetched once per process.
static KEY_URL_MERGED: AtomicBool = AtomicBool::new(false);

/// Model id from one of the id lookup answers: `{"id": N}` (user-ids),
/// `{"user": {"id": N}}` / `{"item": {"id": N}}` (users/username) or
/// `{"models": [{"id": N, "username": ..}]}` (model list, where the entry
/// must be the model asked for). 0 when there is none.
fn id_from_lookup(json: &Value, username: &str) -> i64 {
    let id_of = |v: &Value| v.get("id").and_then(jx::int_lenient).filter(|id| *id != 0);
    if let Some(models) = json.get("models").and_then(Value::as_array) {
        return models
            .iter()
            .find(|m| {
                m.get("username").and_then(Value::as_str).is_some_and(|u| u.eq_ignore_ascii_case(username))
            })
            .and_then(id_of)
            .unwrap_or(0);
    }
    id_of(json)
        .or_else(|| json.get("user").and_then(|u| id_of(u).or_else(|| u.get("user").and_then(id_of))))
        .or_else(|| json.get("item").and_then(id_of))
        .unwrap_or(0)
}

/// Why no keyed stream could be produced.
#[derive(Debug, PartialEq, Eq)]
enum PlaylistError {
    /// No CDN host served the master (or the bot is stopping).
    Unavailable,
    /// The master only announces pkeys we hold no pdkey for.
    NoKey(String),
}

/// Details read from a `/cam` response.
#[derive(Debug, Default, PartialEq)]
struct CamInfo {
    deleted: bool,
    geo_banned: bool,
    status: String,
    id: i64,
    username: String,
    gender: Option<Gender>,
    country: String,
    mobile: bool,
    stream_name: String,
    cam_available: bool,
    live: bool,
    /// `user.user.isOnline`
    online: bool,
}

impl CamInfo {
    /// A "public" room that is really broadcasting. `/cam` has dropped
    /// fields more than once (`isCamActive`, then `isLive` on some
    /// answers), so any of the three flags counts.
    fn broadcasting(&self) -> bool {
        self.cam_available || self.live || self.online
    }
}

fn parse_cam(json: &Value) -> jx::JResult<CamInfo> {
    let user_outer = jx::safe_object(json, "user");
    let user_inner = jx::safe_object(user_outer, "user");
    let cam = jx::safe_object(json, "cam");
    let string_at = |j: &Value, key: &str| j.get(key).and_then(Value::as_str).map(str::to_string);

    let mut info = CamInfo {
        deleted: jx::bool_or(user_inner, "isDeleted", false)?,
        ..Default::default()
    };
    if info.deleted {
        return Ok(info);
    }
    info.geo_banned = jx::bool_or(user_outer, "isGeoBanned", false)?;
    if info.geo_banned {
        return Ok(info);
    }

    info.status = jx::str_or(user_inner, "status", "")?;
    info.id = user_inner.get("id").and_then(jx::int_lenient).unwrap_or(0);
    info.username = jx::str_or(user_inner, "username", "")?;

    let gender = ["broadcastGender", "genderCategory", "gender"]
        .iter()
        .find_map(|key| string_at(user_inner, key))
        .unwrap_or_default();
    info.gender = match gender.to_lowercase().as_str() {
        "female" => Some(Gender::Female),
        "male" => Some(Gender::Male),
        "couple" => Some(Gender::Couple),
        "trans" => Some(Gender::Trans),
        _ => None,
    };
    info.country = jx::str_or(user_inner, "country", "")?;

    // API-reported broadcaster device; only a hint
    if let Some(settings) = cam.get("broadcastSettings").filter(|s| s.is_object()) {
        info.mobile = jx::bool_or(settings, "isMobile", false)?;
    }
    if !info.mobile {
        info.mobile = jx::bool_or(user_inner, "isMobile", false)?;
    }

    info.stream_name = string_at(cam, "streamName")
        .filter(|s| !s.is_empty())
        .or_else(|| string_at(user_inner, "streamName"))
        .unwrap_or_default();
    info.cam_available = cam.get("isCamAvailable").and_then(Value::as_bool).unwrap_or(false);
    info.live = jx::bool_or(user_inner, "isLive", false)?;
    info.online = user_inner.get("isOnline").and_then(Value::as_bool).unwrap_or(false);
    Ok(info)
}

// ── VR detection ────────────────────────────────────────────────────

/// First non-null value found at any of the key paths.
fn find_in_paths<'a>(root: &'a Value, paths: &[&[&str]]) -> Option<&'a Value> {
    paths.iter().find_map(|path| {
        let mut current = root;
        for key in *path {
            current = current.as_object()?.get(*key)?;
        }
        (!current.is_null()).then_some(current)
    })
}

/// First non-null value stored under `key` anywhere in the document.
fn recursive_find<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    match root {
        Value::Object(map) => {
            if let Some(v) = map.get(key) {
                return (!v.is_null()).then_some(v);
            }
            map.values().find_map(|v| recursive_find(v, key))
        }
        Value::Array(items) => items.iter().find_map(|v| recursive_find(v, key)),
        _ => None,
    }
}

fn non_empty_object(v: &Value) -> bool {
    v.as_object().is_some_and(|m| !m.is_empty())
}

fn find_vr_cam_settings(info: &Value) -> Option<&Value> {
    const PATHS: [&[&str]; 10] = [
        &["vrCameraSettings"],
        &["broadcastSettings", "vrCameraSettings"],
        &["cam", "broadcastSettings", "vrCameraSettings"],
        &["cam", "vrCameraSettings"],
        &["model", "broadcastSettings", "vrCameraSettings"],
        &["model", "vrCameraSettings"],
        &["user", "broadcastSettings", "vrCameraSettings"],
        &["user", "user", "broadcastSettings", "vrCameraSettings"],
        &["user", "user", "vrCameraSettings"],
        &["settings", "vrCameraSettings"],
    ];
    if info.is_null() {
        return None;
    }
    find_in_paths(info, &PATHS)
        .filter(|v| non_empty_object(v))
        .or_else(|| recursive_find(info, "vrCameraSettings").filter(|v| non_empty_object(v)))
}

/// The model is broadcasting in VR: an explicit `isVr` flag decides,
/// otherwise VR camera settings anywhere in the response count.
fn is_vr_capable(info: &Value) -> bool {
    const IS_VR_PATHS: [&[&str]; 5] =
        [&["isVr"], &["model", "isVr"], &["user", "user", "isVr"], &["user", "isVr"], &["cam", "isVr"]];
    const SETTINGS_PATHS: [&[&str]; 5] = [
        &["broadcastSettings"],
        &["cam", "broadcastSettings"],
        &["model", "broadcastSettings"],
        &["user", "broadcastSettings"],
        &["user", "user", "broadcastSettings"],
    ];
    if info.is_null() {
        return false;
    }

    if let Some(flag) = find_in_paths(info, &IS_VR_PATHS).and_then(Value::as_bool) {
        return flag;
    }

    if let Some(settings) = find_vr_cam_settings(info) {
        if VR_SETTING_KEYS.iter().any(|k| jx::contains(settings, k)) {
            return true;
        }
    }

    if let Some(bs) = find_in_paths(info, &SETTINGS_PATHS).filter(|v| non_empty_object(v)) {
        if let Some(vr) = bs.get("vrCameraSettings").filter(|v| non_empty_object(v)) {
            if VR_SETTING_KEYS[..4].iter().any(|k| jx::contains(vr, k)) {
                return true;
            }
        }
        if bs.get("isVr").and_then(Value::as_bool) == Some(true) {
            return true;
        }
    }
    false
}

/// VR projection suffix for file names, e.g. `_SBS_F180` ("" without VR
/// camera settings).
fn vr_suffix(info: &Value) -> String {
    let Some(settings) = find_vr_cam_settings(info) else { return String::new() };
    let first_string = |keys: &[&str]| {
        keys.iter().find_map(|k| settings.get(*k).and_then(Value::as_str)).map(str::to_string)
    };

    let packing = first_string(&["stereoPacking", "stereo_packing", "packing"]).unwrap_or_else(|| "M".into());
    let raw_format = first_string(&["frameFormat", "frame_format"]).unwrap_or_default();
    let frame_format = match raw_format.as_str() {
        "FISHEYE" => "F".to_string(),
        "PANORAMIC" => "P".to_string(),
        "CIRCULAR" => "C".to_string(),
        "EQUIRECTANGULAR" => "E".to_string(),
        other => other.chars().next().map_or_else(|| "X".to_string(), |c| c.to_ascii_uppercase().to_string()),
    };
    let angle = ["horizontalAngle", "horizontal_angle", "angle"]
        .iter()
        .find_map(|k| settings.get(*k))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            other => jx::as_int(other).map(|n| n.to_string()),
        })
        .unwrap_or_else(|| "0".to_string());

    format!("_{packing}_{frame_format}{angle}")
}

impl StripChat {
    pub const INFO: SiteInfo = site_info("StripChat", "SC", 0x30C030);
    pub const INFO_VR: SiteInfo = SiteInfo { is_vr: true, ..site_info("StripChatVR", "SCVR", 0x30C0C0) };

    fn with_info(info: SiteInfo, vr: bool, username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings {
            sleep_on_rate_limit: 120,
            // Fast retry: the next lookup lands on another CDN edge
            sleep_on_error: 5,
            max_consecutive_errors: 200,
            ..Default::default()
        };
        Self { b: SiteBase::new(info, timings, username, ctx), vr, s: Mutex::new(State::default()) }
    }

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        Self::with_info(Self::INFO, false, username, ctx)
    }

    pub fn new_vr(username: &str, ctx: &SiteContext) -> Self {
        Self::with_info(Self::INFO_VR, true, username, ctx)
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    pub fn create_vr(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new_vr(username, ctx))
    }

    /// VR projection suffix of the current broadcast (see [`vr_suffix`]).
    pub fn vr_suffix(&self) -> String {
        vr_suffix(&self.s.lock().last_info)
    }

    /// Key extraction runs once per process, on first use rather than at
    /// start-up, through a Chrome-shaped session of its own.
    async fn ensure_mouflon_init(&self) {
        let keys = MouflonKeys::global();
        if keys.is_initialized() {
            return;
        }
        let http = HttpClient::new();
        http.set_default_user_agent(CHROME_USER_AGENT);
        http.set_default_headers(&BROWSER_HEADERS);
        keys.initialize(&http).await;
        self.merge_key_url(false).await;
    }

    /// Merge the key list from the opt-in `mouflon_keys_url` setting:
    /// once per process, or again with `force` (a master announced a key
    /// we do not have). True when new keys arrived.
    async fn merge_key_url(&self, force: bool) -> bool {
        let url = self.b.context().config.read().mouflon_keys_url.trim().to_string();
        if url.is_empty() || (KEY_URL_MERGED.swap(true, Ordering::Relaxed) && !force) {
            return false;
        }
        // A plain client: the list is a static file on a third-party host
        let http = HttpClient::new();
        http.set_emulation(false);
        match MouflonKeys::global().merge_from_url(&http, &url).await {
            Ok(added) => added > 0,
            Err(e) => {
                log_warn!(self.b, "Mouflon key list not loaded: {}", e);
                false
            }
        }
    }

    /// GET an API URL. When the site refuses the client (418 / plain 403)
    /// the request is repeated once in the other mode (without browser
    /// emulation, or with it), and the mode that worked is kept for the
    /// process.
    async fn api_get(&self, url: &str, timeout_sec: u32) -> HttpResponse {
        let plain = API_PLAIN_MODE.load(Ordering::Relaxed);
        let request = |plain: bool| {
            let req = api_request(url, timeout_sec);
            if plain {
                req.plain()
            } else {
                req
            }
        };
        let resp = self.b.http().execute(&request(plain)).await;
        if !refused_client(&resp) || !HttpClient::browser_impersonation_active() {
            return resp;
        }
        let retry = self.b.http().execute(&request(!plain)).await;
        if retry.is_connection_error() || refused_client(&retry) {
            return resp;
        }
        if API_PLAIN_MODE.swap(!plain, Ordering::Relaxed) == plain {
            log_info!(
                self.b,
                "API answered HTTP {} {} browser emulation and {} {} it: switching mode",
                resp.status,
                if plain { "without" } else { "with" },
                retry.status,
                if plain { "with" } else { "without" }
            );
        }
        retry
    }

    fn log_blocked_response(&self, resp: &HttpResponse) {
        let snippet: String = resp
            .text()
            .chars()
            .take(200)
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        log_warn!(
            self.b,
            "Blocked response for model {}: HTTP {} server={} body: {}",
            self.s.lock().model_id,
            resp.status,
            resp.header("server").unwrap_or("?"),
            snippet
        );
    }

    /// Numeric model id through the username lookup endpoint.
    async fn resolve_model_id(&self) -> bool {
        let username = self.b.username();
        let name = url_encode(&username);
        // The id endpoint the site uses, then the two other places the
        // id has been seen.
        let endpoints = [
            format!("https://stripchat.com/api/front/users/user-ids/{name}"),
            format!("https://stripchat.com/api/front/v2/users/username/{name}"),
            format!("https://stripchat.com/api/models?modelsList={name}&limit=1"),
        ];

        // Status to report when no endpoint has the id: the first
        // endpoint's. The other two only count when they produce an id
        // (on 2026-12-13 they answered 418 and 404 for every name, so
        // their "not found" says nothing about the model).
        let mut verdict: Option<u16> = None;
        for (idx, url) in endpoints.iter().enumerate() {
            if self.b.stop_requested() {
                break;
            }
            let resp = self.api_get(url, 30).await;
            if verdict.is_none() {
                verdict = Some(resp.status);
            }
            if !resp.ok() {
                let reason =
                    if resp.is_connection_error() { resp.error.clone() } else { format!("HTTP {}", resp.status) };
                if idx == 0 {
                    log_warn!(self.b, "Failed to get room ID for {}: {}", username, reason);
                } else {
                    log_debug!(self.b, "Room ID source {} for {}: {}", idx + 1, username, reason);
                }
                continue;
            }
            let id = match jx::parse(&resp.body) {
                Ok(data) => id_from_lookup(&data, &username),
                Err(e) => {
                    log_warn!(self.b, "Failed to parse room ID response for {}: {}", username, e);
                    0
                }
            };
            if id != 0 {
                let mut s = self.s.lock();
                s.model_id = id;
                s.last_resolve_status = resp.status;
                drop(s);
                log_info!(self.b, "Resolved model ID for {}: {}", username, id);
                self.b.set_room_id(&id.to_string());
                return true;
            }
        }
        self.s.lock().last_resolve_status = verdict.unwrap_or(0);
        false
    }

    /// HLS stream name from `/v2/broadcasts/{id}`; the id itself when the
    /// lookup has nothing (it has always equalled the id for public shows).
    async fn fetch_broadcast_stream_name(&self, model_id: i64) -> String {
        let id = model_id.to_string();
        let url = format!("https://stripchat.com/api/front/v2/broadcasts/{id}");
        let resp = self.api_get(&url, 15).await;
        if !resp.ok() {
            log_debug!(self.b, "broadcasts lookup HTTP {} — using model ID as stream name", resp.status);
            return id;
        }
        let parsed: jx::JResult<String> = (|| {
            let item = jx::obj(&jx::parse(&resp.body)?, "item")?;
            if jx::bool_or(&item, "isMobile", false)? {
                self.s.lock().api_mobile_hint = true;
            }
            jx::str_or(&item, "streamName", "")
        })();
        match parsed {
            Ok(name) if !name.is_empty() => name,
            Ok(_) => id,
            Err(e) => {
                log_debug!(self.b, "broadcasts parse error: {}", e);
                id
            }
        }
    }

    /// The `/cam` answer for the model, resolving the numeric id first
    /// when it is not known. `Err` is the status to report when the id
    /// cannot be resolved.
    async fn cam_response(&self) -> Result<(i64, HttpResponse), Status> {
        if self.s.lock().model_id == 0 {
            self.resolve_model_id().await;
        }
        let (model_id, resolve_status) = {
            let s = self.s.lock();
            (s.model_id, s.last_resolve_status)
        };
        if model_id == 0 {
            // Only a real "not found" means the model does not exist; a
            // block or network failure must not stop the bot.
            self.b.set_last_error("Failed to resolve numeric user ID", resolve_status);
            log_warn!(self.b, "Could not resolve ID for {} (HTTP {})", self.b.username(), resolve_status);
            return Err(match resolve_status {
                404 | 200 => Status::NotExist,
                0 => Status::ConnectionError,
                403 | 418 | 503 => Status::Cloudflare,
                429 => Status::RateLimit,
                _ => Status::Error,
            });
        }
        let url = format!(
            "https://stripchat.com/api/front/v2/models/{model_id}/cam?uniq={}",
            generate_uniq()
        );
        Ok((model_id, self.api_get(&url, 30).await))
    }

    async fn base_status(&self) -> Status {
        self.ensure_mouflon_init().await;

        // /cam is still authoritative for status; the id lookup only
        // supplies the numeric id the endpoint needs.
        let had_cached_id = self.s.lock().model_id != 0;
        let (mut model_id, mut resp) = match self.cam_response().await {
            Ok(found) => found,
            Err(status) => return status,
        };
        // A 404 for a remembered id can mean the room was renamed or
        // recreated: look the id up again once before giving up.
        if resp.is_not_found() && had_cached_id {
            log_info!(self.b, "/cam answered 404 for id {} — resolving the id again", model_id);
            self.s.lock().model_id = 0;
            (model_id, resp) = match self.cam_response().await {
                Ok(found) => found,
                Err(status) => return status,
            };
        }

        if resp.is_connection_error() {
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            log_warn!(self.b, "Connection error: {}", resp.error);
            return Status::ConnectionError;
        }
        if resp.is_not_found() {
            self.b.set_last_error("User not found (404)", resp.status);
            log_info!(self.b, "User not found");
            return Status::NotExist;
        }
        if resp.status == 403 {
            if mentions_cloudflare(&resp) {
                self.b.set_last_error("Cloudflare challenge detected", resp.status);
                self.log_blocked_response(&resp);
                return Status::Cloudflare;
            }
            self.b.set_last_error("Forbidden (403)", resp.status);
            return Status::Restricted;
        }
        if resp.is_server_error() {
            self.b.set_last_error(format!("Server error: {}", resp.status), resp.status);
            log_warn!(self.b, "Server error: {}", resp.status);
            return Status::RateLimit;
        }
        if resp.status == 418 {
            self.b.set_last_error("Blocked as bot/teapot (418)", resp.status);
            self.log_blocked_response(&resp);
            return Status::Cloudflare;
        }
        if resp.is_rate_limit() {
            self.b.set_last_error("Rate limited (429)", resp.status);
            return Status::RateLimit;
        }
        if !resp.ok() {
            self.b.set_last_error(format!("HTTP error: {}", resp.status), resp.status);
            log_warn!(self.b, "HTTP {}", resp.status);
            return Status::Error;
        }

        let parsed = jx::parse(&resp.body).and_then(|json| {
            let info = parse_cam(&json);
            self.s.lock().last_info = json;
            self.b.set_last_api_response(resp.text());
            info
        });
        let info = match parsed {
            Ok(info) => info,
            Err(e) => {
                self.b.set_last_error(format!("JSON parse error: {e}"), 0);
                log_error!(self.b, "Parse error: {}", e);
                return Status::RateLimit;
            }
        };

        if info.deleted {
            return Status::Deleted;
        }
        if info.geo_banned {
            return Status::Restricted;
        }

        let model_id = if info.id != 0 {
            self.s.lock().model_id = info.id;
            self.b.set_room_id(&info.id.to_string());
            info.id
        } else {
            model_id
        };

        let username = self.b.username();
        if !info.username.is_empty() && info.username != username {
            log_info!(self.b, "Username case fix: {} \u{2192} {}", username, info.username);
            self.b.set_username(&info.username);
        }
        if let Some(gender) = info.gender {
            self.b.set_gender(gender);
        }
        if !info.country.is_empty() {
            self.b.set_country(&info.country);
        }

        let status_lower = info.status.to_lowercase();
        self.s.lock().api_mobile_hint = info.mobile;

        // /cam no longer carries the stream name; the player gets it
        // from /v2/broadcasts/{id}.
        let mut stream_name = info.stream_name.clone();
        if stream_name.is_empty() && model_id != 0 && (info.live || info.online || status_lower == "public") {
            stream_name = self.fetch_broadcast_stream_name(model_id).await;
        }
        self.s.lock().hls_stream_name = stream_name;

        match status_lower.as_str() {
            "public" => {
                if info.broadcasting() {
                    Status::Public
                } else {
                    Status::Online
                }
            }
            "private" | "groupshow" | "p2p" | "virtualprivate" | "p2pvoice" | "p2pvideo"
            | "recordingprivate" => {
                let cfg = self.b.context().config.read();
                let spy = cfg.spy_private_enabled && !cfg.stripchat_cookies.is_empty();
                drop(cfg);
                self.s.lock().spy_recording = spy;
                if spy {
                    log_info!(self.b, "Model in {} — spy recording enabled", info.status);
                    Status::Public
                } else {
                    Status::Private
                }
            }
            "off" | "idle" => Status::Offline,
            "connected" => Status::Online,
            _ => {
                log_debug!(self.b, "Unknown StripChat status: {}", info.status);
                Status::Offline
            }
        }
    }

    /// Master playlist with Mouflon keys: the selected variant, rewritten
    /// to the direct CDN with the key pair.
    async fn playlist_with_keys(&self, sel: &ResolutionSelect) -> Result<StreamSource, PlaylistError> {
        use PlaylistError::Unavailable;
        let mouflon = MouflonKeys::global();
        let stream_name = self.s.lock().hls_stream_name.clone();
        let mut hosts = shuffled_hosts();

        // The model may have just gone live: CDN propagation lags
        for attempt in 0..PLAYLIST_ATTEMPTS {
            if self.b.stop_requested() {
                return Err(Unavailable);
            }

            let mut found: Option<(String, String)> = None;
            for tld in &hosts {
                if self.b.stop_requested() {
                    return Err(Unavailable);
                }
                let url = master_url(tld, &stream_name, self.vr);
                log_debug!(self.b, "Fetching playlist from: {}", url);
                let resp = self.b.http().get(&url, 10).await;
                if resp.ok() {
                    log_debug!(self.b, "Playlist OK from doppiocdn.{}", tld);
                    found = Some((url, resp.text()));
                    break;
                }
                log_debug!(self.b, "Playlist {} from doppiocdn.{}", resp.status, tld);
            }

            let Some((playlist_url, doc)) = found else {
                if attempt < PLAYLIST_ATTEMPTS - 1 {
                    log_info!(
                        self.b,
                        "Playlist not on any CDN yet, waiting {}s... (attempt {}/{})",
                        PLAYLIST_RETRY_DELAY.as_secs(),
                        attempt + 1,
                        PLAYLIST_ATTEMPTS
                    );
                    if !self.b.http().sleep(PLAYLIST_RETRY_DELAY).await {
                        return Err(Unavailable);
                    }
                    hosts = shuffled_hosts();
                    continue;
                }
                log_error!(self.b, "Failed to fetch playlist from any CDN host");
                return Err(Unavailable);
            };

            let mut info = mouflon.extract_from_playlist(&doc);
            if info.pkey.is_empty() {
                // The master announces a key we do not hold. Without it
                // the CDN only serves its advert clip, so there is no
                // stream to return.
                if let Some((_, announced)) = MouflonKeys::announced_pkey(&doc) {
                    if self.merge_key_url(true).await {
                        info = mouflon.extract_from_playlist(&doc);
                    }
                    if info.pkey.is_empty() {
                        return Err(PlaylistError::NoKey(announced));
                    }
                }
            }
            log_debug!(
                self.b,
                "Mouflon: psch={}, pkey={}, pdkey={}",
                info.psch,
                info.pkey,
                if info.pdkey.is_empty() { "(none)" } else { "***" }
            );
            if info.pkey.is_empty() {
                log_warn!(self.b, "No mouflon pkey found in playlist — keys may not be extracted");
                log_debug!(self.b, "Known keys: {}", mouflon.keys().len());
            }
            let has_keys = !info.pkey.is_empty();
            self.s.lock().mouflon = info.clone();
            let with_keys = |url: &str| {
                if has_keys {
                    MouflonKeys::rewrite_variant_url(url, &info.psch, &info.pkey, &info.pdkey)
                } else {
                    url.to_string()
                }
            };

            let mut source = StreamSource {
                master_url: Some(playlist_url.clone()),
                needs_playlist_rewrite: true,
                ..Default::default()
            };

            if !m3u8::is_master_playlist(&doc) {
                // Already a media playlist
                source.media_url = with_keys(&playlist_url);
                return Ok(source);
            }

            // Kept for orientation monitoring
            self.b.set_master_url(&playlist_url);

            let master = m3u8::parse_master(&doc, &playlist_url);
            if master.variants.is_empty() {
                log_warn!(self.b, "No variants in master playlist");
                return Err(Unavailable);
            }
            let any_portrait = master.variants.iter().any(|v| m3u8::is_portrait(v.width, v.height));
            self.b.set_master_portrait(any_portrait);

            let Some(selected) = m3u8::select_variant(&master, sel.wanted_height, sel.pref) else {
                log_error!(self.b, "Could not select a resolution variant");
                return Err(Unavailable);
            };
            log_info!(self.b, "Selected quality: {}x{}", selected.width, selected.height);
            self.b.set_recording_resolution(selected.width, selected.height);

            let variant_url = m3u8::resolve_url(&playlist_url, &selected.url);
            source.media_url = with_keys(&variant_url);
            if has_keys {
                let shown: String = source.media_url.chars().take(80).collect();
                log_info!(self.b, "Rewritten URL with mouflon keys: {}...", shown);
            }
            source.width = selected.width;
            source.height = selected.height;
            source.portrait = any_portrait;
            return Ok(source);
        }
        Err(Unavailable)
    }

    /// [`playlist_with_keys`](Self::playlist_with_keys) for callers that
    /// only want a stream; a missing key becomes the model's last error.
    async fn keyed_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        match self.playlist_with_keys(sel).await {
            Ok(source) => Some(source),
            Err(PlaylistError::NoKey(pkey)) => {
                self.report_missing_key(&pkey);
                None
            }
            Err(PlaylistError::Unavailable) => None,
        }
    }

    fn report_missing_key(&self, pkey: &str) {
        let message = format!("no Mouflon key for pkey {pkey}");
        log_error!(
            self.b,
            "{} — add the pair to stripchat_mouflon_keys.json (or set mouflon_keys_url); not recording the advert stream",
            message
        );
        self.b.set_last_error(message, 0);
    }

    /// Join a private show as a spy with the configured session cookies.
    async fn spy_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let (cookies, user_agent) = {
            let cfg = self.b.context().config.read();
            (cfg.stripchat_cookies.clone(), cfg.user_agent.clone())
        };
        let model_id = self.s.lock().model_id;
        if cookies.is_empty() || model_id == 0 {
            return None;
        }

        let req = HttpRequest::post(
            format!("https://stripchat.com/api/front/v2/models/{model_id}/spyOn"),
            "{}",
            "application/json",
        )
        .timeout(15)
        .user_agent(user_agent)
        .cookies(cookies)
        .header("Referer", format!("https://stripchat.com/{}", self.b.username()))
        .header("Origin", "https://stripchat.com");

        let resp = HttpClient::new().execute(&req).await;
        if !resp.ok() {
            let snippet: String = resp.text().chars().take(200).collect();
            log_warn!(self.b, "Spy API returned {}: {}", resp.status, snippet);
            match resp.status {
                402 => log_error!(self.b, "Spy requires tokens — insufficient balance"),
                403 => log_error!(self.b, "Spy not available for this show type"),
                _ => {}
            }
            return None;
        }

        let json = match jx::parse(&resp.body) {
            Ok(json) => json,
            Err(e) => {
                log_error!(self.b, "Spy response parse error: {}", e);
                return None;
            }
        };
        let string_field = |key: &str| -> jx::JResult<Option<String>> {
            if jx::contains(&json, key) {
                jx::str_or(&json, key, "").map(Some)
            } else {
                Ok(None)
            }
        };
        let fields = (|| Ok::<_, jx::JsonError>((string_field("streamName")?, string_field("url")?, string_field("hlsUrl")?)))();
        match fields {
            Ok((Some(stream_name), _, _)) => {
                log_info!(self.b, "Spy session started, stream: {}", stream_name);
                self.s.lock().hls_stream_name = stream_name;
                self.keyed_stream(sel).await
            }
            Ok((None, Some(url), _)) => {
                log_info!(self.b, "Got direct spy stream URL");
                Some(self.b.direct_source(&url, 0, 0))
            }
            Ok((None, None, Some(url))) => Some(self.b.direct_source(&url, 0, 0)),
            Ok((None, None, None)) => {
                // Success without a URL: the normal CDN URL may now serve
                // the private stream.
                log_info!(self.b, "Spy session confirmed, trying CDN with auth cookies");
                self.keyed_stream(sel).await
            }
            Err(e) => {
                log_error!(self.b, "Spy response parse error: {}", e);
                None
            }
        }
    }
}

#[async_trait]
impl Site for StripChat {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        if self.vr {
            format!("https://vr.stripchat.com/cam/{}", self.b.username())
        } else {
            format!("https://stripchat.com/{}", self.b.username())
        }
    }

    fn preview_url(&self) -> String {
        let s = self.s.lock();
        let user = jx::safe_object(jx::safe_object(&s.last_info, "user"), "user");
        ["previewUrl", "snapshotUrl", "avatarUrl"]
            .iter()
            .find_map(|key| user.get(*key).and_then(Value::as_str).filter(|u| !u.is_empty()))
            .unwrap_or("")
            .to_string()
    }

    /// Only a trigger for dual recording; real detection is the stream
    /// size. VR streams are never mobile.
    fn api_mobile_hint(&self) -> bool {
        !self.vr && self.s.lock().api_mobile_hint
    }

    fn supports_bulk_update(&self) -> bool {
        !self.vr
    }

    async fn check_status(&self) -> Status {
        let status = self.base_status().await;
        if !self.vr {
            return status;
        }

        let mut s = self.s.lock();
        s.api_mobile_hint = false;
        if status != Status::Public {
            return status;
        }
        let capable = is_vr_capable(&s.last_info);
        let was_capable = std::mem::replace(&mut s.last_vr_capable, capable);
        drop(s);
        if capable {
            if !was_capable {
                log_info!(self.b, "{} VR capability restored", self.b.username());
            }
            Status::Public
        } else {
            if was_capable {
                log_info!(self.b, "{} is public but not VR-capable — going offline", self.b.username());
            }
            Status::Offline
        }
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        self.ensure_mouflon_init().await;

        let (stream_name, spy) = {
            let s = self.s.lock();
            (s.hls_stream_name.clone(), s.spy_recording)
        };
        if stream_name.is_empty() {
            log_warn!(self.b, "Missing stream name");
            return None;
        }

        if spy {
            if let Some(source) = self.spy_stream(sel).await {
                log_info!(self.b, "Using spy stream URL");
                return Some(source);
            }
            log_warn!(self.b, "Failed to get spy stream URL, falling back to normal URL");
        }

        // There is no fallback to the variant URL without keys (the C++
        // build had one): the CDN answers it with its advert clip.
        match self.playlist_with_keys(sel).await {
            Ok(source) => Some(source),
            Err(PlaylistError::NoKey(pkey)) => {
                self.report_missing_key(&pkey);
                None
            }
            Err(PlaylistError::Unavailable) => {
                if !self.b.stop_requested() {
                    self.b.set_last_error("Master playlist not available on any CDN host", 0);
                }
                None
            }
        }
    }

    fn rewrite_playlist(&self, body: &str) -> String {
        let fallback = self.s.lock().mouflon.clone();
        MouflonKeys::global().decode_playlist_with(body, &fallback)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cam_response() {
        let json = json!({
            "user": {"isGeoBanned": false, "user": {
                "id": 189420462, "username": "Some_Model", "status": "public", "isLive": true,
                "broadcastGender": "female", "gender": "male", "country": "ro",
                "isDeleted": false, "previewUrl": "https://img/p.jpg"}},
            "cam": {"isCamAvailable": true, "streamName": "", "broadcastSettings": {"isMobile": true}}
        });
        let info = parse_cam(&json).unwrap();
        assert_eq!(info.id, 189420462);
        assert_eq!(info.username, "Some_Model");
        assert_eq!(info.status, "public");
        assert_eq!(info.gender, Some(Gender::Female));
        assert_eq!(info.country, "ro");
        assert!(info.mobile && info.live && info.cam_available);
        assert_eq!(info.stream_name, "");

        // #370: non-object members must not be parse errors
        let odd = json!({"user": {"user": {"id": "42", "status": "off", "streamName": "42_x"}}, "cam": null});
        let info = parse_cam(&odd).unwrap();
        assert_eq!((info.id, info.stream_name.as_str()), (42, "42_x"));
        assert!(!info.cam_available);

        assert!(parse_cam(&json!({"user": {"user": {"isDeleted": true}}})).unwrap().deleted);
        assert!(parse_cam(&json!({"user": {"isGeoBanned": true, "user": {}}})).unwrap().geo_banned);
        assert!(parse_cam(&json!({"user": {"user": {"status": 5}}})).is_err());
        assert_eq!(parse_cam(&json!([])).unwrap(), CamInfo::default());
    }

    #[test]
    fn live_check_survives_dropped_fields() {
        // Dec 2026: no isCamActive, isLive missing on some answers
        let json = json!({"user": {"user": {"id": 7, "status": "public", "isOnline": true}}, "cam": {}});
        let info = parse_cam(&json).unwrap();
        assert!(info.online && !info.live && !info.cam_available);
        assert!(info.broadcasting());
        let idle = parse_cam(&json!({"user": {"user": {"id": 7, "status": "public"}}})).unwrap();
        assert!(!idle.broadcasting());
    }

    #[test]
    fn id_lookup_shapes() {
        assert_eq!(id_from_lookup(&json!({"id": 189420462}), "x"), 189420462);
        assert_eq!(id_from_lookup(&json!({"id": "42"}), "x"), 42);
        assert_eq!(id_from_lookup(&json!({"user": {"id": 5, "username": "x"}}), "x"), 5);
        assert_eq!(id_from_lookup(&json!({"user": {"user": {"id": 6}}}), "x"), 6);
        assert_eq!(id_from_lookup(&json!({"item": {"id": 8}}), "x"), 8);
        let list = json!({"models": [{"id": 1, "username": "Other"}, {"id": 2, "username": "Some_Model"}]});
        assert_eq!(id_from_lookup(&list, "some_model"), 2);
        assert_eq!(id_from_lookup(&list, "missing"), 0);
        assert_eq!(id_from_lookup(&json!({"models": []}), "x"), 0);
        assert_eq!(id_from_lookup(&json!({}), "x"), 0);
    }

    #[test]
    fn client_refusals() {
        let resp = |status: u16, body: &str| HttpResponse {
            status,
            body: body.as_bytes().to_vec().into(),
            ..Default::default()
        };
        assert!(refused_client(&resp(418, "")));
        assert!(refused_client(&resp(403, "{\"error\":\"forbidden\"}")));
        assert!(!refused_client(&resp(403, "<title>Attention Required! | Cloudflare</title>")));
        assert!(!refused_client(&resp(404, "")) && !refused_client(&resp(200, "")));
    }

    #[test]
    fn vr_detection() {
        assert!(!is_vr_capable(&Value::Null));
        assert!(is_vr_capable(&json!({"user": {"user": {"isVr": true}}})));
        // An explicit false wins over camera settings
        assert!(!is_vr_capable(&json!({"cam": {"isVr": false, "vrCameraSettings": {"frameFormat": "FISHEYE"}}})));
        assert!(is_vr_capable(&json!({"cam": {"broadcastSettings": {"vrCameraSettings": {"stereoPacking": "SBS"}}}})));
        assert!(is_vr_capable(&json!({"deep": [{"x": {"vrCameraSettings": {"angle": 180}}}]})));
        assert!(is_vr_capable(&json!({"cam": {"broadcastSettings": {"isVr": true}}})));
        assert!(!is_vr_capable(&json!({"cam": {"broadcastSettings": {"vrCameraSettings": {}}}})));
        assert!(!is_vr_capable(&json!({"user": {"user": {"status": "public"}}})));
    }

    #[test]
    fn vr_suffixes() {
        let info = json!({"cam": {"broadcastSettings": {"vrCameraSettings": {
            "stereoPacking": "SBS", "frameFormat": "FISHEYE", "horizontalAngle": 180}}}});
        assert_eq!(vr_suffix(&info), "_SBS_F180");
        let info = json!({"vrCameraSettings": {"frame_format": "dome", "angle": "200"}});
        assert_eq!(vr_suffix(&info), "_M_D200");
        assert_eq!(vr_suffix(&json!({"vrCameraSettings": {"other": 1}})), "_M_X0");
        assert_eq!(vr_suffix(&json!({})), "");
    }

    #[test]
    fn urls_and_uniq() {
        assert_eq!(
            master_url("media", "189420462", false),
            "https://edge-hls.doppiocdn.media/hls/189420462/master/189420462_auto.m3u8"
        );
        assert_eq!(
            master_url("org", "189420462", true),
            "https://edge-hls.doppiocdn.org/hls/189420462_vr/master/189420462_vr_auto.m3u8"
        );
        let uniq = generate_uniq();
        assert_eq!(uniq.len(), 16);
        assert!(uniq.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()));
        let mut hosts = shuffled_hosts();
        hosts.sort_unstable();
        assert_eq!(hosts, ["com", "live", "media", "net", "org"]);
    }
}
