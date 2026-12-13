//! SexChatHU — Adult Performer Network (port of src/sites/sexchathu.cpp).
//!
//! The room id comes from a performer list that is cached for an hour and
//! shared by all models. The C++ constructor did that lookup; here it runs
//! on the first status check, because plugin factories are synchronous.

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::HttpClient;
use std::time::{Duration, Instant};

const PERFORMER_LIST_URL: &str = "https://sexchat.hu/ajax/api/roomList/babes";
const CACHE_TTL: Duration = Duration::from_secs(60 * 60);

struct PerformerCache {
    data: Value,
    fetched: Option<Instant>,
}

static CACHE: tokio::sync::Mutex<PerformerCache> =
    tokio::sync::Mutex::const_new(PerformerCache { data: Value::Null, fetched: None });

/// The performer list; a stale copy when the refresh fails.
async fn fetch_performer_list(http: &HttpClient) -> Value {
    let mut cache = CACHE.lock().await;
    let fresh = cache.fetched.is_some_and(|t| t.elapsed() < CACHE_TTL);
    if !cache.data.is_null() && fresh {
        return cache.data.clone();
    }
    let resp = http.get(PERFORMER_LIST_URL, 30).await;
    if resp.ok() {
        if let Ok(data) = jx::parse(&resp.body) {
            cache.data = data;
            cache.fetched = Some(Instant::now());
        }
    }
    cache.data.clone()
}

/// `(room id, canonical screen name)` for a username, case-insensitive.
fn find_in_list(performers: &Value, username: &str) -> Option<(String, String)> {
    let wanted = username.to_lowercase();
    for perf in performers.as_array()? {
        if !perf.is_object() {
            continue;
        }
        let Some(screenname) = perf.get("screenname").and_then(Value::as_str) else { continue };
        if screenname.to_lowercase() != wanted {
            continue;
        }
        let perfid = perf.get("perfid").and_then(jx::int_lenient).unwrap_or(0);
        if perfid > 0 {
            return Some((perfid.to_string(), screenname.to_string()));
        }
    }
    None
}

pub struct SexChatHu {
    b: SiteBase,
    last_info: Mutex<Value>,
}

impl SexChatHu {
    pub const INFO: SiteInfo = site_info("SexChatHU", "SCHU", 0x808080);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings {
            sleep_on_offline: 10,
            sleep_on_rate_limit: 60,
            max_consecutive_errors: 100,
            ..Default::default()
        };
        let b = SiteBase::new(Self::INFO, timings, username, ctx);
        // A numeric username is the room id itself
        if !username.is_empty() && username.bytes().all(|c| c.is_ascii_digit()) {
            b.set_room_id(username);
        }
        Self { b, last_info: Mutex::new(Value::Null) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    /// Room id, looked up in the performer list when not known yet.
    async fn resolve_room_id(&self) -> Option<String> {
        let known = self.b.room_id();
        if !known.is_empty() {
            return Some(known);
        }
        let username = self.b.username();
        let performers = fetch_performer_list(self.b.http()).await;
        let (room_id, canonical) = find_in_list(&performers, &username)?;
        self.b.set_room_id(&room_id);
        if !canonical.is_empty() && canonical != username {
            log_info!(self.b, "Username case fix: {} \u{2192} {}", username, canonical);
            self.b.set_username(&canonical);
        }
        Some(room_id)
    }

    /// `onlineParams.modeSpecific.main` (empty object when absent).
    fn main_mode(info: &Value) -> jx::JResult<Value> {
        let online_params = jx::obj(info, "onlineParams")?;
        let mode_specific = jx::obj(&online_params, "modeSpecific")?;
        jx::obj(&mode_specific, "main")
    }
}

#[async_trait]
impl Site for SexChatHu {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn supports_bulk_update(&self) -> bool {
        true
    }

    fn website_url(&self) -> String {
        let room_id = self.b.room_id();
        if room_id.is_empty() {
            return "https://sexchat.hu/".to_string();
        }
        format!("https://sexchat.hu/mypage/{room_id}/{}/chat", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let Some(room_id) = self.resolve_room_id().await else {
            return Status::NotExist;
        };

        let url = format!(
            "https://chat.a.apn2.com/chat-api/index.php/room/getRoom?tokenID=guest&roomID={room_id}"
        );
        let resp = self.b.http().get(&url, 30).await;

        if resp.is_not_found() {
            self.b.set_last_error("Not found (404)", resp.status);
            return Status::NotExist;
        }
        if !resp.ok() {
            log_warn!(self.b, "HTTP {} for {}", resp.status, self.b.username());
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::Unknown;
        }

        let parsed: jx::JResult<Status> = (|| {
            let info = jx::parse(&resp.body)?;
            *self.last_info.lock() = info.clone();
            self.b.set_last_api_response(resp.text());

            if !jx::bool_or(&info, "active", false)? {
                return Ok(Status::NotExist);
            }

            Ok(match jx::str_or(&info, "onlineStatus", "")?.to_lowercase().as_str() {
                "free" => {
                    // Public only while an HLS stream is published
                    if jx::contains(&Self::main_mode(&info)?, "hls") {
                        Status::Public
                    } else {
                        Status::Private
                    }
                }
                "vip" | "group" | "priv" => Status::Private,
                "offline" => Status::Offline,
                _ => Status::Unknown,
            })
        })();

        parsed.unwrap_or_else(|e| {
            log_error!(self.b, "Parse error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::Error
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let address: jx::JResult<String> = {
            let info = self.last_info.lock();
            if jx::is_empty(&info) {
                return None;
            }
            Self::main_mode(&info)
                .and_then(|main| jx::obj(&main, "hls"))
                .and_then(|hls| jx::str_or(&hls, "address", ""))
        };
        let mut address = match address {
            Ok(a) => a,
            Err(e) => {
                log_error!(self.b, "Error getting video URL: {}", e);
                return None;
            }
        };
        if address.is_empty() {
            return None;
        }
        // Protocol-relative addresses
        if !address.starts_with("http") {
            address = format!("https:{address}");
        }
        Some(self.b.select_resolution(&address, sel).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn performer_lookup() {
        let list = json!([
            "junk",
            {"screenname": "Other", "perfid": 5},
            {"screenname": "NoId", "perfid": 0},
            {"screenname": "SweetAnna", "perfid": 60123},
            {"screenname": "TextId", "perfid": "777"}
        ]);
        assert_eq!(
            find_in_list(&list, "sweetanna"),
            Some(("60123".to_string(), "SweetAnna".to_string()))
        );
        assert_eq!(find_in_list(&list, "textid"), Some(("777".to_string(), "TextId".to_string())));
        assert_eq!(find_in_list(&list, "noid"), None);
        assert_eq!(find_in_list(&list, "missing"), None);
        assert_eq!(find_in_list(&json!({}), "x"), None);
    }
}
