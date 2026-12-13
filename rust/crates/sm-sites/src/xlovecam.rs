//! XLoveCam — form-POST API (port of src/sites/xlovecam.{h,cpp}).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::{url_encode, HttpRequest};

const FORM: &str = "application/x-www-form-urlencoded";

pub struct XLoveCam {
    b: SiteBase,
    performer_id: Mutex<String>,
    hls_url: Mutex<String>,
}

/// Responses are now wrapped in a `content` object; older ones were not.
fn payload(response: &Value) -> &Value {
    match response.get("content") {
        Some(content) if content.is_object() => content,
        _ => response,
    }
}

/// A flag sent as a boolean, a number or a numeric string.
fn flag(v: &Value) -> Option<bool> {
    match v {
        Value::String(s) if s.eq_ignore_ascii_case("true") => Some(true),
        Value::String(s) if s.eq_ignore_ascii_case("false") => Some(false),
        other => jx::int_lenient(other).map(|n| n != 0),
    }
}

/// Performer id for a nickname in an `onlineList` response.
fn find_performer_id(list: &Value, username: &str) -> jx::JResult<Option<String>> {
    let Some(performers) = payload(list).get("performerList").and_then(Value::as_array) else {
        return Ok(None);
    };
    let wanted = username.to_lowercase();
    for perf in performers {
        if jx::str_or(perf, "nickname", "")?.to_lowercase() != wanted {
            continue;
        }
        let id = match perf.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(v @ Value::Number(_)) => jx::as_int(v).map(|n| n.to_string()).unwrap_or_default(),
            _ => String::new(),
        };
        return Ok((!id.is_empty()).then_some(id));
    }
    Ok(None)
}

/// Status and free HLS playlist from a `getPerformerRoom` response.
fn parse_room(room: &Value) -> jx::JResult<(Status, String)> {
    let performer = match payload(room).get("performer") {
        None | Some(Value::Null) => return Ok((Status::Unknown, String::new())),
        Some(p) => p,
    };
    // `active` became `enabled`
    if !jx::bool_or(performer, "active", true)? {
        return Ok((Status::NotExist, String::new()));
    }
    if performer.get("enabled").and_then(flag) == Some(false) {
        return Ok((Status::NotExist, String::new()));
    }
    // Numeric (0/1), sometimes as a string; `onlineStatus` became `online`
    let online = ["onlineStatus", "online"]
        .iter()
        .find_map(|key| performer.get(*key))
        .and_then(flag)
        .unwrap_or(false);
    if !online {
        return Ok((Status::Offline, String::new()));
    }
    // A room with a goal set has no free playlist while the model is in
    // public chat: that is "online", not a private show.
    let hls = jx::str_or(performer, "hlsPlaylistFree", "")?;
    Ok(if hls.is_empty() { (Status::Online, hls) } else { (Status::Public, hls) })
}

/// Field names of the performer object, for the debug log.
fn performer_keys(room: &Value) -> String {
    payload(room)
        .get("performer")
        .and_then(Value::as_object)
        .map(|p| p.keys().map(String::as_str).collect::<Vec<_>>().join(", "))
        .unwrap_or_default()
}

impl XLoveCam {
    pub const INFO: SiteInfo = site_info("XLoveCam", "XLC", 0xFFFFFF);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings { max_consecutive_errors: 100, ..Default::default() };
        Self {
            b: SiteBase::new(Self::INFO, timings, username, ctx),
            performer_id: Mutex::new(String::new()),
            hls_url: Mutex::new(String::new()),
        }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    /// Performer id, looked up once through the online list filter.
    async fn resolve_performer_id(&self) -> Option<String> {
        let known = self.performer_id.lock().clone();
        if !known.is_empty() {
            return Some(known);
        }

        let username = self.b.username();
        let body = format!(
            "config%5Bnickname%5D={}&config%5Bfavorite%5D=0&config%5Brecent%5D=0&config%5Bvip%5D=0\
             &config%5Bsort%5D%5Bid%5D=35&offset%5Bfrom%5D=0&offset%5Blength%5D=35\
             &origin=filter-chg&stat=0",
            url_encode(&username)
        );
        let req = HttpRequest::post("https://www.xlovecam.com/hu/performerAction/onlineList", body, FORM);
        let resp = self.b.http().execute(&req).await;
        if resp.status != 200 {
            self.b.set_last_error(format!("Resolve HTTP {}", resp.status), resp.status);
            return None;
        }

        match jx::parse(&resp.body).and_then(|j| find_performer_id(&j, &username)) {
            Ok(Some(id)) => {
                *self.performer_id.lock() = id.clone();
                self.b.set_room_id(&id);
                Some(id)
            }
            Ok(None) => None,
            Err(e) => {
                log_warn!(self.b, "XLC performer resolve error: {}", e);
                None
            }
        }
    }
}

#[async_trait]
impl Site for XLoveCam {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://www.xlovecam.com/{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let Some(performer_id) = self.resolve_performer_id().await else {
            return Status::NotExist;
        };

        let req = HttpRequest::post(
            "https://www.xlovecam.com/hu/performerAction/getPerformerRoom",
            format!("performerId={performer_id}"),
            FORM,
        );
        let resp = self.b.http().execute(&req).await;
        if resp.status != 200 {
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::RateLimit;
        }

        let parsed = jx::parse(&resp.body).and_then(|room| {
            self.b.set_last_api_response(resp.text());
            let parsed = parse_room(&room)?;
            if parsed.0 == Status::Online {
                log_debug!(
                    self.b,
                    "Online without hlsPlaylistFree (room goal?); performer keys: {}",
                    performer_keys(&room)
                );
            }
            Ok(parsed)
        });
        match parsed {
            Ok((status, hls)) => {
                if status == Status::Public || status == Status::Online {
                    *self.hls_url.lock() = hls;
                }
                status
            }
            Err(e) => {
                log_warn!(self.b, "XLC status error: {}", e);
                self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
                Status::RateLimit
            }
        }
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let url = self.hls_url.lock().clone();
        if url.is_empty() {
            return None;
        }
        Some(self.b.select_resolution(&url, sel).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn performer_id_lookup() {
        let list = json!({"performerList": [
            {"nickname": "Other", "id": 1},
            {"nickname": "MissNina", "id": 482913},
            {"nickname": "TextId", "id": "77"},
            {"nickname": "NoId"}
        ]});
        assert_eq!(find_performer_id(&list, "missnina").unwrap().as_deref(), Some("482913"));
        assert_eq!(find_performer_id(&list, "TEXTID").unwrap().as_deref(), Some("77"));
        assert_eq!(find_performer_id(&list, "noid").unwrap(), None);
        assert_eq!(find_performer_id(&list, "gone").unwrap(), None);
        assert_eq!(find_performer_id(&json!({"performerList": {}}), "x").unwrap(), None);
        assert!(find_performer_id(&json!({"performerList": [1]}), "x").is_err());
    }

    #[test]
    fn room_states() {
        let room = |p: Value| json!({ "performer": p });
        assert_eq!(parse_room(&json!({})).unwrap().0, Status::Unknown);
        assert_eq!(parse_room(&json!({"performer": null})).unwrap().0, Status::Unknown);
        assert_eq!(parse_room(&room(json!({"active": false}))).unwrap().0, Status::NotExist);
        assert_eq!(parse_room(&room(json!({"onlineStatus": 0}))).unwrap().0, Status::Offline);
        assert_eq!(parse_room(&room(json!({"onlineStatus": "1"}))).unwrap().0, Status::Online);
        assert_eq!(performer_keys(&room(json!({"online": 1, "goal": {}}))), "goal, online");
        assert_eq!(
            parse_room(&room(json!({"onlineStatus": 1, "hlsPlaylistFree": "https://x/p.m3u8"}))).unwrap(),
            (Status::Public, "https://x/p.m3u8".to_string())
        );
        assert!(parse_room(&room(json!({"onlineStatus": 1, "hlsPlaylistFree": null}))).is_err());

        // Current shape: wrapped in `content`, `online` / `enabled`
        let wrapped = |p: Value| json!({"content": {"document": {}, "performer": p}});
        assert_eq!(
            parse_room(&wrapped(json!({"id": 2585225, "online": 1, "enabled": true,
                "hlsPlaylistFree": "https://x/free/playlist.m3u8"})))
            .unwrap(),
            (Status::Public, "https://x/free/playlist.m3u8".to_string())
        );
        assert_eq!(parse_room(&wrapped(json!({"online": "0", "enabled": true}))).unwrap().0, Status::Offline);
        assert_eq!(parse_room(&wrapped(json!({"online": 1, "enabled": false}))).unwrap().0, Status::NotExist);
        assert_eq!(parse_room(&json!({"content": {}})).unwrap().0, Status::Unknown);
        let list = json!({"content": {"performerList": [{"nickname": "KatarinaNovak", "id": 2585225}]}});
        assert_eq!(find_performer_id(&list, "katarinanovak").unwrap().as_deref(), Some("2585225"));
    }
}
