//! CamSoda — chat/react API (port of src/sites/camsoda.cpp).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;

const API_BASE: &str = "https://www.camsoda.com/api/v1/chat/react";

pub struct CamSoda {
    b: SiteBase,
    last_info: Mutex<Value>,
}

impl CamSoda {
    /// The CDN answers 403 to FFmpeg's TLS handshake and to Range
    /// requests, so only the plugin's client may fetch the stream.
    pub const INFO: SiteInfo =
        SiteInfo { allow_ffmpeg_network_fetch: false, ..site_info("CamSoda", "CS", 0x3B78FF) };

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        Self {
            b: SiteBase::new(Self::INFO, SiteTimings::default(), username, ctx),
            last_info: Mutex::new(Value::Null),
        }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }
}

/// Master URL from the `stream` object (None when not streaming).
fn master_url(stream: &Value) -> Option<String> {
    let server = stream.get("edge_servers")?.as_array()?.first()?.as_str()?;
    let stream_name = stream.get("stream_name").and_then(Value::as_str).unwrap_or("");
    if stream_name.is_empty() {
        return None;
    }
    let base = if server.starts_with("http") { server.to_string() } else { format!("https://{server}") };
    let mut url =
        format!("{base}/{stream_name}_v1/index.ll.m3u8?filter=tracks:v4v3v2v1a1a2&multitrack=true");
    if let Some(token) = stream.get("token").and_then(Value::as_str).filter(|t| !t.is_empty()) {
        url.push_str("&token=");
        url.push_str(token);
    }
    Some(url)
}

fn non_empty_list(stream: &Value, key: &str) -> bool {
    stream.get(key).and_then(Value::as_array).is_some_and(|a| !a.is_empty())
}

/// Status from the `stream` object, which is what the player itself
/// goes by: no stream name is offline, edge servers mean a public show,
/// private servers a private one. `chat.status` / `mode` (what the C++
/// build read) only decide when the server lists say nothing.
fn room_status(stream: &Value, chat_status: &str, mode: &str) -> Status {
    let stream_name = stream.get("stream_name").and_then(Value::as_str).unwrap_or("");
    if stream_name.is_empty() {
        return Status::Offline;
    }
    if non_empty_list(stream, "edge_servers") {
        return Status::Public;
    }
    if non_empty_list(stream, "private_servers") {
        return Status::Private;
    }
    // stream.status is a number or a string depending on the response
    let stream_status = stream.get("status").and_then(jx::int_lenient).unwrap_or(-1);
    match (chat_status, mode) {
        ("online", "private") => Status::Private,
        ("offline", _) => Status::Offline,
        // "Public" without an edge server cannot be recorded
        ("online", "public") => Status::Online,
        _ if stream_status == 1 => Status::Online,
        _ => Status::Unknown,
    }
}

#[async_trait]
impl Site for CamSoda {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://www.camsoda.com/{}", self.b.username())
    }

    fn preview_url(&self) -> String {
        format!("https://md.camsoda.com/thumbs/{}.jpg", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let url = format!("{API_BASE}/{}", self.b.username());
        let resp = self.b.http().get(&url, 30).await;

        // A connection error is not a rate limit.
        if resp.is_connection_error() {
            log_warn!(self.b, "Connection error: {}", resp.error);
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            return Status::ConnectionError;
        }
        if resp.is_rate_limit() {
            log_warn!(self.b, "Rate limited (429)");
            self.b.set_last_error("Rate limited (429)", resp.status);
            return Status::RateLimit;
        }
        if resp.status == 403 {
            log_warn!(self.b, "Forbidden (403)");
            self.b.set_last_error("Forbidden (403)", resp.status);
            return Status::RateLimit;
        }
        // Unknown names now answer 404 with {"error":"No username found."}
        // (the C++ build reported that as an error).
        if resp.is_not_found() {
            self.b.set_last_error("Not found (404)", resp.status);
            return Status::NotExist;
        }
        if !resp.ok() {
            log_warn!(self.b, "HTTP {}", resp.status);
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::Error;
        }

        let parsed: jx::JResult<Status> = (|| {
            let json = jx::parse(&resp.body)?;
            *self.last_info.lock() = json.clone();
            self.b.set_last_api_response(resp.text());

            if jx::str_or(&json, "error", "")? == "No username found." {
                return Ok(Status::NotExist);
            }

            let chat = jx::obj(&json, "chat")?;
            let stream = jx::obj(&json, "stream")?;
            let chat_status = jx::str_or(&chat, "status", "")?;
            let mode = jx::str_or(&json, "mode", "")?;
            Ok(room_status(&stream, &chat_status, &mode))
        })();

        parsed.unwrap_or_else(|e| {
            log_error!(self.b, "Parse error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::Error
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let info = self.last_info.lock().clone();
        let url = master_url(info.get("stream")?)?;
        Some(self.b.select_resolution(&url, sel).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_master_url() {
        let stream = json!({"edge_servers": ["edge1.camsoda.com"], "stream_name": "abc-123", "token": "tok"});
        assert_eq!(
            master_url(&stream).as_deref(),
            Some("https://edge1.camsoda.com/abc-123_v1/index.ll.m3u8?filter=tracks:v4v3v2v1a1a2&multitrack=true&token=tok")
        );
        assert_eq!(master_url(&json!({"edge_servers": [], "stream_name": "x"})), None);
        assert_eq!(master_url(&json!({"edge_servers": ["e"], "stream_name": ""})), None);
    }

    #[test]
    fn status_from_stream_object() {
        let public = json!({"stream_name": "abc", "edge_servers": ["e1"], "private_servers": []});
        assert_eq!(room_status(&public, "online", "public"), Status::Public);
        // Server lists win over the chat fields
        assert_eq!(room_status(&public, "offline", ""), Status::Public);
        let private = json!({"stream_name": "abc", "edge_servers": [], "private_servers": ["p1"]});
        assert_eq!(room_status(&private, "online", "public"), Status::Private);
        assert_eq!(room_status(&json!({"edge_servers": ["e1"]}), "online", "public"), Status::Offline);
        assert_eq!(room_status(&json!({"stream_name": ""}), "online", "public"), Status::Offline);
        let bare = json!({"stream_name": "abc"});
        assert_eq!(room_status(&bare, "online", "private"), Status::Private);
        assert_eq!(room_status(&bare, "online", "public"), Status::Online);
        assert_eq!(room_status(&bare, "offline", ""), Status::Offline);
        assert_eq!(room_status(&bare, "", ""), Status::Unknown);
    }
}
