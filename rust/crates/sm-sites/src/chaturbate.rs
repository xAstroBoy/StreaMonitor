//! Chaturbate — `get_edge_hls_url_ajax` (port of src/sites/chaturbate.cpp).
//!
//! The mmcdn edge fingerprints TLS: playlists and segments only load
//! through the browser-impersonating client, so FFmpeg/external tools must
//! not fetch them (`allow_ffmpeg_network_fetch = false`). LL-HLS master
//! tokens are single-use, so orientation checks ask for a new master each
//! time ([`Site::fresh_master_url`]).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use rand::Rng;
use regex::Regex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::{url_encode, HttpRequest};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

const ENDPOINTS: [&str; 2] = [
    "https://chaturbate.com/get_edge_hls_url_ajax/",
    "https://en.chaturbate.com/get_edge_hls_url_ajax/",
];
const MAX_RETRIES: u32 = 5;
const FORM: &str = "application/x-www-form-urlencoded";

/// Stream details of the last successful status check.
#[derive(Default, Clone)]
struct RoomInfo {
    url: String,
    /// CMAF variant of `url` when the edge supports it.
    cmaf_url: Option<String>,
}

pub struct Chaturbate {
    b: SiteBase,
    last_info: Mutex<Option<RoomInfo>>,
    request_failures: AtomicU32,
}

fn parse_room_status(room_status: &str, has_url: bool) -> Status {
    match room_status {
        "public" if has_url => Status::Public,
        "public" => Status::Restricted,
        "private" | "hidden" => Status::Private,
        _ => Status::Offline,
    }
}

/// Standard HLS URL to its CMAF form: `playlist.m3u8` becomes
/// `playlist_sfm4s.m3u8` and `live-…amlst` becomes `live-c-fhls/amlst`.
fn build_cmaf_url(url: &str) -> String {
    static LIVE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"live-.+amlst").expect("static regex"));
    let url = url.replacen("playlist.m3u8", "playlist_sfm4s.m3u8", 1);
    LIVE_RE.replace_all(&url, "live-c-fhls/amlst").into_owned()
}

/// LL-HLS URLs are already the right master; CMAF rewriting breaks them.
fn is_llhls(url: &str) -> bool {
    url.contains("/llhls.m3u8") || url.contains("/v1/edge/streams/")
}

fn form_body(username: &str) -> String {
    format!("room_slug={}&bandwidth=high", url_encode(username))
}

/// The status POST as the room page's own script sends it: same-origin
/// `Origin`, the room page as `Referer`.
fn status_request(endpoint: &str, username: &str) -> HttpRequest {
    let origin = format!("https://{}", sm_net::host_of(endpoint));
    HttpRequest::post(endpoint, form_body(username), FORM)
        .header("Referer", format!("{origin}/{}/", url_encode(username)))
        .header("Origin", origin)
        .headers(&[
            ("X-Requested-With", "XMLHttpRequest"),
            ("Accept", "application/json, text/plain, */*"),
            ("Accept-Language", "en-US,en;q=0.9"),
            ("Cache-Control", "no-cache"),
            ("Pragma", "no-cache"),
        ])
}

/// Headers the edge wants on every playlist, init and segment request
/// (without them the answer is 403 `w3: Forbidden`).
fn with_player_headers(mut source: StreamSource) -> StreamSource {
    for (name, value) in [("Referer", "https://chaturbate.com/"), ("Origin", "https://chaturbate.com")] {
        if !source.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)) {
            source.headers.push((name.to_string(), value.to_string()));
        }
    }
    source
}

impl Chaturbate {
    pub const INFO: SiteInfo = SiteInfo {
        allow_ffmpeg_network_fetch: false,
        master_url_is_single_use: true,
        ..site_info("Chaturbate", "CB", 0xD050D0)
    };

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings {
            sleep_on_offline: 15,
            sleep_on_error: 30,
            sleep_on_rate_limit: 120,
            max_consecutive_errors: 200,
            ..Default::default()
        };
        let b = SiteBase::new(Self::INFO, timings, username, ctx);
        // A persistent session: cookies the site sets are sent back
        b.http().enable_cookie_jar();
        Self {
            b,
            last_info: Mutex::new(None),
            request_failures: AtomicU32::new(0),
        }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    /// The master to record: CMAF when offered, unless the URL is LL-HLS.
    fn stream_master(&self) -> Option<String> {
        let info = self.last_info.lock().clone()?;
        if info.url.is_empty() {
            return None;
        }
        match info.cmaf_url {
            Some(cmaf) if !is_llhls(&info.url) => Some(cmaf),
            _ => Some(info.url),
        }
    }
}

#[async_trait]
impl Site for Chaturbate {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://www.chaturbate.com/{}", self.b.username())
    }

    fn preview_url(&self) -> String {
        format!("https://roomimg.stream.highwebmedia.com/ri/{}.jpg", self.b.username())
    }

    fn supports_bulk_update(&self) -> bool {
        true
    }

    async fn check_status(&self) -> Status {
        let username = self.b.username();

        for (ep_idx, endpoint) in ENDPOINTS.iter().enumerate() {
            for attempt in 0..MAX_RETRIES {
                let last_try = attempt == MAX_RETRIES - 1 && ep_idx == ENDPOINTS.len() - 1;

                // Being stopped: do not sit through retries and backoff
                if self.b.stop_requested() {
                    return Status::ConnectionError;
                }

                // Exponential backoff with jitter
                if attempt > 0 {
                    let jitter: f64 = rand::rng().random_range(0.1..0.5);
                    let delay = 2f64.powi(attempt as i32 - 1) + jitter;
                    if !self.b.http().sleep(Duration::from_secs_f64(delay)).await {
                        return Status::ConnectionError;
                    }
                }

                let req = status_request(endpoint, &username).timeout((15 + attempt * 5).min(45));
                let resp = self.b.http().execute(&req).await;

                if resp.ok() {
                    let parsed: jx::JResult<Status> = (|| {
                        let json = jx::parse(&resp.body)?;
                        self.b.set_last_api_response(resp.text());
                        self.request_failures.store(0, Ordering::Relaxed);

                        let room_status = jx::str_or(&json, "room_status", "");
                        let url = jx::str_or(&json, "url", "");
                        let cmaf_edge = jx::bool_or(&json, "cmaf_edge", false);
                        // nlohmann stored the body before reading the fields
                        let known_url = url.clone().unwrap_or_default();
                        *self.last_info.lock() = Some(RoomInfo { url: known_url, cmaf_url: None });

                        let (room_status, url, cmaf_edge) = (room_status?, url?, cmaf_edge?);
                        if cmaf_edge && !url.is_empty() {
                            if let Some(info) = self.last_info.lock().as_mut() {
                                info.cmaf_url = Some(build_cmaf_url(&url));
                            }
                        }
                        Ok(parse_room_status(&room_status, !url.is_empty()))
                    })();
                    match parsed {
                        Ok(status) => return status,
                        Err(e) => {
                            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
                            log_warn!(self.b, "JSON parse error: {}", e);
                            if last_try {
                                return Status::RateLimit;
                            }
                            continue;
                        }
                    }
                }

                if resp.is_not_found() {
                    self.b.set_last_error("User not found (404)", resp.status);
                    log_info!(self.b, "User not found (404)");
                    return Status::NotExist;
                }

                if resp.is_rate_limit() {
                    self.b.set_last_error("Rate limited (429)", resp.status);
                    log_warn!(self.b, "Rate limited (429)");
                    return Status::RateLimit;
                }

                // Connection error (DNS, timeout, …) is not a rate limit
                if resp.is_connection_error() {
                    self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
                    log_warn!(self.b, "Connection error: {}", resp.error);
                    if last_try {
                        return Status::ConnectionError;
                    }
                    continue;
                }

                if resp.status == 403 || resp.status == 503 {
                    self.b.set_last_error(format!("Blocked: HTTP {}", resp.status), resp.status);
                    log_warn!(self.b, "Blocked ({})", resp.status);
                    if last_try {
                        return Status::RateLimit;
                    }
                    continue;
                }

                if resp.is_server_error() {
                    self.b.set_last_error(format!("Server error: HTTP {}", resp.status), resp.status);
                    log_warn!(self.b, "Server error {}", resp.status);
                    if last_try {
                        return Status::Error;
                    }
                    continue;
                }

                self.b.set_last_error(format!("Unexpected HTTP {}", resp.status), resp.status);
                log_warn!(self.b, "Unexpected HTTP {}", resp.status);
                if last_try {
                    return Status::Error;
                }
            }
        }

        let failures = self.request_failures.fetch_add(1, Ordering::Relaxed) + 1;
        self.b.set_last_error("All endpoints failed after retries", 0);
        log_error!(self.b, "All endpoints failed (failures: {})", failures);
        Status::ConnectionError
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let url = self.stream_master()?;
        Some(with_player_headers(self.b.select_resolution(&url, sel).await))
    }

    /// One light POST with no retry ladder: this runs every ~15 s while
    /// recording and leaves the stored status untouched. It goes through
    /// the plugin's own client: the edge binds the token to the client
    /// (TLS fingerprint, User-Agent, exit IP) that asked for it.
    async fn fresh_master_url(&self, _sel: &ResolutionSelect) -> Option<String> {
        self.light_master().await
    }

    /// A new master token and, from it, new video and audio chunklists
    /// (the `session=` value of both changes with the token).
    async fn fresh_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let _api = self.b.api_lock.lock().await;
        let Some(master) = self.light_master().await else {
            log_warn!(self.b, "fresh_stream: no public stream");
            return None;
        };
        let saved_master = self.b.master_url();
        let source = with_player_headers(self.b.select_resolution(&master, sel).await);
        if !saved_master.is_empty() {
            self.b.set_master_url(&saved_master);
        }
        Some(source)
    }
}

impl Chaturbate {
    /// Master URL from a single status request, None unless the room is
    /// public.
    async fn light_master(&self) -> Option<String> {
        if self.b.stop_requested() {
            return None;
        }
        let req = status_request(ENDPOINTS[0], &self.b.username()).timeout(10);
        let resp = self.b.http().execute(&req).await;
        if !resp.ok() {
            log_debug!(self.b, "Fresh master: HTTP {} {}", resp.status, resp.error);
            return None;
        }
        let json = jx::parse(&resp.body).ok()?;
        if jx::str_or(&json, "room_status", "").ok()? != "public" {
            return None;
        }
        let url = json.get("url").and_then(Value::as_str).filter(|u| !u.is_empty())?;
        let cmaf_edge = json.get("cmaf_edge").and_then(Value::as_bool).unwrap_or(false);
        Some(if cmaf_edge && !is_llhls(url) { build_cmaf_url(url) } else { url.to_string() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn room_status_mapping() {
        assert_eq!(parse_room_status("public", true), Status::Public);
        assert_eq!(parse_room_status("public", false), Status::Restricted);
        assert_eq!(parse_room_status("private", true), Status::Private);
        assert_eq!(parse_room_status("hidden", false), Status::Private);
        assert_eq!(parse_room_status("offline", false), Status::Offline);
        assert_eq!(parse_room_status("away", false), Status::Offline);
    }

    #[test]
    fn cmaf_rewrite() {
        assert_eq!(
            build_cmaf_url("https://edge12-sea.live.mmcdn.com/live-hls/amlst:someone-sd-abc_trns_h264/playlist.m3u8?t=1"),
            "https://edge12-sea.live.mmcdn.com/live-c-fhls/amlst:someone-sd-abc_trns_h264/playlist_sfm4s.m3u8?t=1"
        );
        assert_eq!(build_cmaf_url("https://x/other.m3u8"), "https://x/other.m3u8");
        assert!(is_llhls("https://edge1.live.mmcdn.com/v1/edge/streams/origin.someone.abc/llhls.m3u8?token=x"));
        assert!(!is_llhls("https://edge1.live.mmcdn.com/live-hls/amlst:a/playlist.m3u8"));
    }

    #[test]
    fn status_request_looks_like_the_room_page() {
        let header = |req: &HttpRequest, name: &str| {
            req.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone()).unwrap_or_default()
        };
        let req = status_request(ENDPOINTS[0], "some_room");
        assert_eq!(header(&req, "Referer"), "https://chaturbate.com/some_room/");
        assert_eq!(header(&req, "Origin"), "https://chaturbate.com");
        assert_eq!(&req.body[..], b"room_slug=some_room&bandwidth=high");
        let req = status_request(ENDPOINTS[1], "a b");
        assert_eq!(header(&req, "Referer"), "https://en.chaturbate.com/a%20b/");
        assert_eq!(header(&req, "Origin"), "https://en.chaturbate.com");

        let source = with_player_headers(StreamSource::default());
        assert_eq!(
            source.headers,
            [
                ("Referer".to_string(), "https://chaturbate.com/".to_string()),
                ("Origin".to_string(), "https://chaturbate.com".to_string())
            ]
        );
    }
}
