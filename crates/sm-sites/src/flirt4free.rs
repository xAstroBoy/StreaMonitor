//! Flirt4Free — model index lookup, stream URLs, room status (port of
//! src/sites/flirt4free.cpp).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use std::collections::HashMap;

/// seo_name (lower-case) → model id, shared by every instance.
static MODEL_CACHE: Lazy<Mutex<HashMap<String, String>>> = Lazy::new(Default::default);

const INDEX_MARKER: &str = "window.__homePageData__ = ";

#[derive(Default)]
struct State {
    room_id: String,
    hls_url: String,
    last_resolve_was_connection_error: bool,
}

pub struct Flirt4Free {
    b: SiteBase,
    st: Mutex<State>,
}

/// The text of the `models` array (`[` to its matching `]`) in an object
/// literal whose keys may be single-quoted.
fn models_array(literal: &str) -> Option<&str> {
    let key = ["'models'", "\"models\""].iter().filter_map(|k| literal.find(k).map(|p| p + k.len())).min()?;
    let start = key + literal[key..].find('[')?;
    if !literal[key..start].trim().trim_start_matches(':').trim().is_empty() {
        return None;
    }
    let (mut depth, mut in_string, mut escaped) = (0usize, false, false);
    for (i, c) in literal[start..].char_indices() {
        if in_string {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_string = true,
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&literal[start..=start + i]);
                }
            }
            _ => {}
        }
    }
    None
}

/// HLS master from a `get-stream-urls.php` answer ("" when there is
/// none). Current answers list CDNs under `data.hls`; older ones had a
/// single `formats.mp4-hls.url`.
fn stream_url(json: &Value) -> jx::JResult<String> {
    if let Some(first) = json
        .get("data")
        .and_then(|d| d.get("hls"))
        .and_then(Value::as_array)
        .and_then(|list| list.iter().find(|e| e.get("url").and_then(Value::as_str).is_some_and(|u| !u.is_empty())))
    {
        return jx::str_or(first, "url", "");
    }
    match json.get("formats").and_then(|f| f.get("mp4-hls")).filter(|v| v.is_object()) {
        Some(hls) => jx::str_or(hls, "url", ""),
        None => Ok(String::new()),
    }
}

/// The `models` array embedded in the index page (None without the
/// marker).
pub(crate) fn index_models(page: &str) -> jx::JResult<Option<Value>> {
    let Some(pos) = page.find(INDEX_MARKER) else {
        return Ok(None);
    };
    let json_str = page[pos + INDEX_MARKER.len()..].trim_end_matches([';', '\n', '\r', ' ']);
    // The page used to embed strict JSON. It is now a JavaScript object
    // literal ('models': [...], trailing commas) whose `models` array is
    // still JSON, so that array is cut out and parsed on its own.
    match jx::parse(json_str.as_bytes()) {
        Ok(data) => jx::obj(&data, "models").map(Some),
        Err(strict_error) => match models_array(json_str) {
            Some(array) => {
                // The array itself may end with a trailing comma
                let items = array[..array.len() - 1].trim_end().trim_end_matches(',');
                jx::parse(format!("{items}]").as_bytes()).map(Some)
            }
            None => Err(strict_error),
        },
    }
}

/// (seo name, model id) pairs from the index page's embedded JSON.
fn parse_model_index(page: &str) -> jx::JResult<Option<Vec<(String, String)>>> {
    let Some(models) = index_models(page)? else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for m in models.as_array().map(Vec::as_slice).unwrap_or_default() {
        if !m.is_object() {
            continue;
        }
        let seo_name = jx::str_or(m, "model_seo_name", "")?;
        if seo_name.is_empty() {
            continue;
        }
        // model_id is a string or an integer
        let id = match m.get("model_id") {
            Some(Value::String(s)) => s.clone(),
            Some(v) => match jx::as_int(v) {
                Some(n) => n.to_string(),
                None => return Err(jx::JsonError("model_id is not a number".into())),
            },
            None => String::new(),
        };
        if !id.is_empty() {
            out.push((seo_name, id));
        }
    }
    Ok(Some(out))
}

impl Flirt4Free {
    pub const INFO: SiteInfo = site_info("Flirt4Free", "F4F", 0xFFFF80);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings { max_consecutive_errors: 100, ..Default::default() };
        Self { b: SiteBase::new(Self::INFO, timings, username, ctx), st: Mutex::new(State::default()) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    fn set_room(&self, id: &str) {
        self.st.lock().room_id = id.to_string();
        self.b.set_room_id(id);
    }

    async fn resolve_room_id(&self) -> bool {
        if !self.st.lock().room_id.is_empty() {
            return true;
        }
        let username = self.b.username();
        let lower_user = username.to_lowercase();

        if let Some(id) = MODEL_CACHE.lock().get(&lower_user).cloned() {
            self.set_room(&id);
            return true;
        }

        // The JSON model index
        let resp = self.b.http().get("https://www.flirt4free.com/?tpl=index2&model=json", 0).await;
        if resp.is_connection_error() {
            log_warn!(self.b, "Connection error fetching model index: {}", resp.error);
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            self.st.lock().last_resolve_was_connection_error = true;
            return false;
        }
        self.st.lock().last_resolve_was_connection_error = false;
        if resp.status != 200 {
            return false;
        }

        let models = match parse_model_index(&resp.text()) {
            Ok(Some(models)) => models,
            Ok(None) => return false,
            Err(e) => {
                log_warn!(self.b, "F4F room ID resolve error: {}", e);
                return false;
            }
        };

        let found = {
            let mut cache = MODEL_CACHE.lock();
            for (seo_name, id) in &models {
                cache.insert(seo_name.to_lowercase(), id.clone());
            }
            cache.get(&lower_user).cloned()
        };
        let Some(id) = found else {
            return false;
        };
        self.set_room(&id);

        // Canonical casing from model_seo_name
        if let Some((seo_name, _)) =
            models.iter().find(|(n, _)| n.to_lowercase() == lower_user && *n != username)
        {
            log_info!(self.b, "Username case fix: {} → {}", username, seo_name);
            self.b.set_username(seo_name);
        }
        true
    }

    /// Shared handling of the two follow-up API calls' HTTP status.
    fn http_failure(&self, resp: &sm_net::HttpResponse, what: &str) -> Option<Status> {
        if resp.is_connection_error() {
            log_warn!(self.b, "Connection error: {}", resp.error);
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            return Some(Status::ConnectionError);
        }
        if resp.is_rate_limit() {
            self.b.set_last_error("Rate limited", resp.status);
            return Some(Status::RateLimit);
        }
        if resp.status != 200 {
            log_warn!(self.b, "{} HTTP {}", what, resp.status);
            self.b.set_last_error(format!("{what} HTTP {}", resp.status), resp.status);
            return Some(Status::Error);
        }
        None
    }
}

#[async_trait]
impl Site for Flirt4Free {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://www.flirt4free.com/?model={}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        if !self.resolve_room_id().await {
            // A network failure is reported as such; a model missing from
            // the index is simply offline.
            return if self.st.lock().last_resolve_was_connection_error {
                Status::ConnectionError
            } else {
                Status::Offline
            };
        }
        let room_id = self.st.lock().room_id.clone();
        let http = self.b.http();

        // Stream URLs
        let resp = http
            .get(&format!("https://www.flirt4free.com/ws/chat/get-stream-urls.php?model_id={room_id}"), 0)
            .await;
        if let Some(status) = self.http_failure(&resp, "Stream URLs") {
            return status;
        }
        let hls: jx::JResult<String> = (|| {
            let j = jx::parse(&resp.body)?;
            self.b.set_last_api_response(resp.text());
            stream_url(&j)
        })();
        let mut hls_url = match hls {
            Ok(url) => url,
            Err(e) => {
                log_warn!(self.b, "F4F stream URL error: {}", e);
                self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
                return Status::Error;
            }
        };
        if hls_url.starts_with("//") {
            hls_url = format!("https:{hls_url}");
        }
        let has_url = !hls_url.is_empty();
        self.st.lock().hls_url = hls_url;
        if !has_url {
            return Status::Offline;
        }

        // Room status
        let status_resp = http
            .get(
                &format!(
                    "https://www.flirt4free.com/ws/rooms/chat-room-interface.php?a=login_room&model_id={room_id}"
                ),
                0,
            )
            .await;
        if let Some(status) = self.http_failure(&status_resp, "Room status") {
            return status;
        }

        let parsed: jx::JResult<Status> = (|| {
            let sj = jx::parse(&status_resp.body)?;
            // config.room.status
            let config = jx::obj(&sj, "config")?;
            let room = jx::obj(&config, "room")?;
            let room_status = jx::str_or(&room, "status", "")?;
            if jx::int_or(&room, "show_status", 0)? == 44 {
                return Ok(Status::NotExist);
            }
            Ok(match room_status.as_str() {
                "O" => Status::Public,
                "P" => Status::Private,
                // "F" and anything else
                _ => Status::Offline,
            })
        })();

        parsed.unwrap_or_else(|e| {
            log_warn!(self.b, "F4F status error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), status_resp.status);
            Status::Error
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let url = self.st.lock().hls_url.clone();
        if url.is_empty() {
            return None;
        }
        Some(self.b.select_resolution(&url, sel).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_index_page() {
        let page = "<script>\nwindow.__homePageData__ = {\"models\":[{\"model_seo_name\":\"Jane-Doe\",\"model_id\":\"123\"},{\"model_seo_name\":\"other\",\"model_id\":456},{\"model_seo_name\":\"\",\"model_id\":1},5]};\n \n";
        let models = parse_model_index(page).unwrap().unwrap();
        assert_eq!(
            models,
            [("Jane-Doe".to_string(), "123".to_string()), ("other".to_string(), "456".to_string())]
        );
        assert!(parse_model_index("no marker").unwrap().is_none());

        // Current format: a JavaScript object literal
        let page = "\n\nwindow.__homePageData__ = {\n    'models': [\n        {\"room_status\":\"In Open\",\"display\":\"Zoe [x] \\\"N\\\"\",\"model_id\":\"1208517\",\"model_seo_name\":\"zoe-niickels\"},\n        {\"model_id\":\"77\",\"model_seo_name\":\"second\"},\n    ],\n    'favorites': [],\n    'service': \"girls\",\n\n};\n\n\n";
        let models = parse_model_index(page).unwrap().unwrap();
        assert_eq!(
            models,
            [("zoe-niickels".to_string(), "1208517".to_string()), ("second".to_string(), "77".to_string())]
        );
        assert_eq!(models_array("{'models': [1,[2,\"]\"]], 'x': []}"), Some("[1,[2,\"]\"]]"));
        assert_eq!(models_array("{'other': [1]}"), None);
    }

    #[test]
    fn stream_url_shapes() {
        use serde_json::json;
        let current = json!({"code": 0, "data": {
            "hls": [{"name": "cdn5", "url": "//hls.vscdns.com/manifest.m3u8?key=nil&provider=cdn5&model_id=1208517"}],
            "llhls": [{"name": "cdn5", "url": "//hls.vscdns.com/manifest.m3u8?key=nil&is_ll=true"}]}});
        assert_eq!(
            stream_url(&current).unwrap(),
            "//hls.vscdns.com/manifest.m3u8?key=nil&provider=cdn5&model_id=1208517"
        );
        let old = json!({"formats": {"mp4-hls": {"url": "//x/playlist.m3u8"}}});
        assert_eq!(stream_url(&old).unwrap(), "//x/playlist.m3u8");
        assert_eq!(stream_url(&json!({"code": 0, "data": {"hls": []}})).unwrap(), "");
        assert_eq!(stream_url(&json!({})).unwrap(), "");
        assert!(parse_model_index("window.__homePageData__ = {broken").is_err());
    }
}
