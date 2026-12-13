//! FanslyLive — account lookup then streaming channel (port of
//! src/sites/fanslylive.cpp).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::url_encode;

#[derive(Default)]
struct State {
    room_id: String,
    hls_url: String,
}

pub struct FanslyLive {
    b: SiteBase,
    st: Mutex<State>,
}

impl FanslyLive {
    pub const INFO: SiteInfo = site_info("FanslyLive", "FL", 0xFFFFFF);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings { max_consecutive_errors: 100, ..Default::default() };
        Self { b: SiteBase::new(Self::INFO, timings, username, ctx), st: Mutex::new(State::default()) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    async fn resolve_room_id(&self) -> bool {
        if !self.st.lock().room_id.is_empty() {
            return true;
        }
        let username = self.b.username();
        let url = format!(
            "https://apiv3.fansly.com/api/v1/account?usernames={}&ngsw-bypass=true",
            url_encode(&username)
        );
        let resp = self.b.http().get(&url, 0).await;
        if resp.status != 200 {
            self.b.set_last_error(format!("Resolve HTTP {}", resp.status), resp.status);
            return false;
        }

        let parsed: jx::JResult<bool> = (|| {
            let j = jx::parse(&resp.body)?;
            let response = jx::obj(&j, "response")?;
            let Some(accounts) = response.as_array() else {
                return Ok(false);
            };
            for acct in accounts {
                let uname = jx::str_or(acct, "username", "")?;
                // CDN paths are case-sensitive: adopt the canonical name.
                if uname.to_lowercase() == username.to_lowercase() {
                    if !uname.is_empty() && uname != username {
                        log_info!(self.b, "Username case fix: {} → {}", username, uname);
                        self.b.set_username(&uname);
                    }
                    let id = jx::str_or(acct, "id", "")?;
                    let found = !id.is_empty();
                    if found {
                        self.b.set_room_id(&id);
                    }
                    self.st.lock().room_id = id;
                    return Ok(found);
                }
            }
            Ok(false)
        })();

        parsed.unwrap_or_else(|e| {
            log_warn!(self.b, "FanslyLive resolve error: {}", e);
            false
        })
    }
}

#[async_trait]
impl Site for FanslyLive {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://fansly.com/live/{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        if !self.resolve_room_id().await {
            return Status::NotExist;
        }
        let room_id = self.st.lock().room_id.clone();
        let url =
            format!("https://apiv3.fansly.com/api/v1/streaming/channel/{room_id}?ngsw-bypass=true");
        let resp = self.b.http().get(&url, 0).await;
        if resp.status != 200 {
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::RateLimit;
        }

        let parsed: jx::JResult<Status> = (|| {
            let j = jx::parse(&resp.body)?;
            self.b.set_last_api_response(resp.text());
            let response = jx::obj(&j, "response")?;
            if !response.is_object() {
                return Ok(Status::Offline);
            }
            let stream: Value = jx::obj(&response, "stream")?;
            if !stream.is_object() {
                return Ok(Status::Offline);
            }

            let status = jx::int_or(&stream, "status", 0)?;
            if status == 0 {
                return Ok(Status::Offline);
            }
            let access = jx::bool_or(&stream, "access", false)?;
            let hls = jx::str_or(&stream, "playbackUrl", "")?;
            let has_url = !hls.is_empty();
            self.st.lock().hls_url = hls;

            Ok(match (status, access && has_url) {
                (2, true) => Status::Public,
                (2, false) => Status::Private,
                _ => Status::Offline,
            })
        })();

        parsed.unwrap_or_else(|e| {
            log_warn!(self.b, "FanslyLive status error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::RateLimit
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
