//! Cam4 — three REST calls (port of src/sites/cam4.cpp).
//!
//! 1. `/rest/v1.0/profile/{user}/info` → online?
//! 2. `webchat.cam4.com/requestAccess?roomname={user}` → private?
//! 3. `/rest/v1.0/profile/{user}/streamInfo` → `cdnURL`

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::HttpRequest;

pub struct Cam4 {
    b: SiteBase,
    hls_url: Mutex<String>,
}

impl Cam4 {
    pub const INFO: SiteInfo = site_info("Cam4", "C4", 0xD03030);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings { max_consecutive_errors: 100, ..Default::default() };
        Self { b: SiteBase::new(Self::INFO, timings, username, ctx), hls_url: Mutex::new(String::new()) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }
}

#[async_trait]
impl Site for Cam4 {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://hu.cam4.com/{}", self.b.username())
    }

    fn preview_url(&self) -> String {
        format!("https://snapshots.cam4.com/thumbnail/{}_600.jpg", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let username = self.b.username();
        let http = self.b.http();

        // Step 1: profile info
        let req = HttpRequest::get(format!("https://hu.cam4.com/rest/v1.0/profile/{username}/info"))
            .header("Accept", "text/html,application/xhtml+xml,application/xml;q=0.9,image/webp,*/*;q=0.8");
        let resp = http.execute(&req).await;
        match resp.status {
            403 => {
                self.b.set_last_error("Restricted (403)", resp.status);
                return Status::Restricted;
            }
            404 => {
                self.b.set_last_error("Not found (404)", resp.status);
                return Status::NotExist;
            }
            200 => {}
            _ => {
                self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
                return Status::RateLimit;
            }
        }
        let online = jx::parse(&resp.body).and_then(|pj| {
            self.b.set_last_api_response(resp.text());
            jx::bool_or(&pj, "online", false)
        });
        match online {
            Ok(true) => {}
            Ok(false) => return Status::Offline,
            Err(_) => {
                self.b.set_last_error("JSON parse error (profile)", resp.status);
                return Status::Error;
            }
        }

        // Step 2: room access
        let room_req = HttpRequest::get(format!("https://webchat.cam4.com/requestAccess?roomname={username}"))
            .header("Accept", "application/json");
        let room = http.execute(&room_req).await;
        if room.status != 200 {
            self.b.set_last_error(format!("Room access HTTP {}", room.status), room.status);
            return Status::Offline;
        }
        // `privateStream` can be true while the show is public (only the
        // chat is restricted), so it is checked against the playlist below.
        let private = jx::parse(&room.body)
            .and_then(|rj| jx::bool_or(&rj, "privateStream", false))
            .unwrap_or(false);

        // Step 3: stream info
        let stream_req =
            HttpRequest::get(format!("https://hu.cam4.com/rest/v1.0/profile/{username}/streamInfo"))
                .header("Accept", "application/json");
        let stream = http.execute(&stream_req).await;
        if private && stream.status != 200 {
            return Status::Private;
        }
        if stream.status == 204 {
            return Status::Offline;
        }
        if stream.status != 200 {
            self.b.set_last_error(format!("StreamInfo HTTP {}", stream.status), stream.status);
            return Status::RateLimit;
        }
        match jx::parse(&stream.body) {
            Ok(sj) => {
                self.b.set_last_api_response(stream.text());
                match sj.get("cdnURL") {
                    Some(serde_json::Value::String(url)) => {
                        // Flagged private: public only when the playlist
                        // really answers.
                        if private && (url.is_empty() || !http.get(url, 15).await.ok()) {
                            return Status::Private;
                        }
                        *self.hls_url.lock() = url.clone();
                        return Status::Public;
                    }
                    Some(other) => {
                        log_warn!(self.b, "Cam4 JSON parse error: cdnURL is not a string ({})", other)
                    }
                    None => {}
                }
            }
            Err(e) => log_warn!(self.b, "Cam4 JSON parse error: {}", e),
        }
        if private {
            Status::Private
        } else {
            Status::Offline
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
