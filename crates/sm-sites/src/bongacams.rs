//! BongaCams — amf.php room data (port of src/sites/bongacams.cpp).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::HttpRequest;

pub struct BongaCams {
    b: SiteBase,
    last_info: Mutex<Value>,
}

/// `//host/path` → `https://host/path`.
fn with_scheme(video_server: &str) -> String {
    if video_server.starts_with("http") {
        video_server.to_string()
    } else {
        format!("https:{video_server}")
    }
}

impl BongaCams {
    pub const INFO: SiteInfo = site_info("BongaCams", "BC", 0xD4B800);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        Self {
            b: SiteBase::new(Self::INFO, SiteTimings::default(), username, ctx),
            last_info: Mutex::new(Value::Null),
        }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    fn playlist_url(&self, video_server: &str) -> String {
        format!("{}/hls/stream_{}/playlist.m3u8", with_scheme(video_server), self.b.username())
    }
}

#[async_trait]
impl Site for BongaCams {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://bongacams.com/{}", self.b.username())
    }

    fn preview_url(&self) -> String {
        format!("https://ri.bongacams.com/stream_snapshot/{}.jpg", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let username = self.b.username();
        // Names like "asya-" are valid; encode them for the form and URL
        let encoded = sm_net::url_encode(&username);
        let body = format!("method=getRoomData&args%5B%5D={encoded}&args%5B%5D=false");
        let req = HttpRequest::post(
            "https://de.bongacams.net/tools/amf.php",
            body,
            "application/x-www-form-urlencoded",
        )
        .timeout(30)
        .header("Referer", format!("https://de.bongacams.net/{encoded}"))
        .headers(&[
            ("Accept", "application/json, text/javascript, */*; q=0.01"),
            ("X-Requested-With", "XMLHttpRequest"),
        ]);

        let resp = self.b.http().execute(&req).await;
        if !resp.ok() {
            log_warn!(self.b, "HTTP {}", resp.status);
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::Error;
        }

        let parsed: jx::JResult<Status> = async {
            let json = jx::parse(&resp.body)?;
            *self.last_info.lock() = json.clone();
            self.b.set_last_api_response(resp.text());

            if jx::str_or(&json, "status", "")? == "error" {
                return Ok(Status::NotExist);
            }

            let pd = jx::obj(&json, "performerData")?;
            let show_type = jx::str_or(&pd, "showType", "")?;

            // CDN paths are case-sensitive: use the canonical username
            // from the API, not what the user typed.
            let perf_username = jx::str_or(&pd, "username", "")?;
            if !perf_username.is_empty() && perf_username != username {
                log_info!(self.b, "Username redirect: {} → {}", username, perf_username);
                self.b.set_username(&perf_username);
            }

            if show_type == "private" || show_type == "group" {
                return Ok(Status::Private);
            }

            let ld = jx::obj(&json, "localData")?;
            if !jx::contains(&ld, "videoServerUrl") {
                return Ok(Status::Offline);
            }

            // Verify the playlist is reachable
            let video_server = jx::str_or(&ld, "videoServerUrl", "")?;
            if !video_server.is_empty() {
                let play = self.b.http().get(&self.playlist_url(&video_server), 10).await;
                if !play.ok() || play.body.len() <= 25 {
                    return Ok(Status::Offline);
                }
            }
            Ok(Status::Public)
        }
        .await;

        parsed.unwrap_or_else(|e| {
            log_error!(self.b, "Parse error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::Error
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let info = self.last_info.lock().clone();
        let video_server = info.get("localData")?.get("videoServerUrl")?.as_str()?.to_string();
        if video_server.is_empty() {
            return None;
        }
        Some(self.b.select_resolution(&self.playlist_url(&video_server), sel).await)
    }
}
