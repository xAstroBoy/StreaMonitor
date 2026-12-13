//! AmateurTV — REST API, fmp4 quality list (port of src/sites/amateurtv.cpp).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::{m3u8, HttpRequest};

pub struct AmateurTv {
    b: SiteBase,
    last_info: Mutex<Value>,
}

impl AmateurTv {
    pub const INFO: SiteInfo = site_info("AmateurTV", "ATV", 0xC0C0C0);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings {
            sleep_on_offline: 10,
            sleep_on_rate_limit: 60,
            max_consecutive_errors: 80,
            ..Default::default()
        };
        Self { b: SiteBase::new(Self::INFO, timings, username, ctx), last_info: Mutex::new(Value::Null) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    /// Build variants from the API's `qualities` list (e.g. "1280x720")
    /// and apply the resolution preference.
    fn select_best_quality(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let info = self.last_info.lock().clone();
        let qualities = info.get("qualities")?.as_array()?;
        let fmp4_url = info.get("videoTechnologies")?.as_object()?.get("fmp4")?.as_str()?;
        if fmp4_url.is_empty() {
            return None;
        }

        let variants: Vec<(u32, u32, String)> = qualities
            .iter()
            .filter_map(|q| {
                let (w, h) = q.as_str()?.split_once('x')?;
                let width = jx::leading_int(w)?.try_into().ok()?;
                let height: u32 = jx::leading_int(h)?.try_into().ok()?;
                Some((width, height, format!("{fmp4_url}&variant={height}")))
            })
            .collect();
        if variants.is_empty() {
            // The API now sends `qualities: [""]`: play the fMP4 stream at
            // the quality the token allows.
            log_info!(self.b, "No quality list, using the default fMP4 stream");
            return Some(self.b.direct_source(fmp4_url, 0, 0));
        }

        let sizes: Vec<(u32, u32)> = variants.iter().map(|v| (v.0, v.1)).collect();
        let Some(idx) = m3u8::select_by_short_side(&sizes, sel.wanted_height, sel.pref) else {
            log_error!(self.b, "Couldn't select a resolution from qualities");
            return None;
        };
        let (width, height, url) = &variants[idx];
        log_info!(self.b, "Selected quality: {}x{}", width, height);
        self.b.set_recording_resolution(*width, *height);
        self.b.set_master_portrait(m3u8::is_portrait(*width, *height));
        Some(self.b.direct_source(url, *width, *height))
    }
}

#[async_trait]
impl Site for AmateurTv {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://amateur.tv/{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let username = self.b.username();
        let req = HttpRequest::get(format!("https://www.amateur.tv/v3/readmodel/show/{username}/en"))
            .timeout(30)
            .headers(&[("Content-Type", "application/json"), ("Referer", "https://amateur.tv/")]);
        let resp = self.b.http().execute(&req).await;
        // Unknown names now answer 404 with {"result":"KO","message":"NOT_FOUND"}
        // (the C++ build reported that as an error).
        if resp.is_not_found() {
            self.b.set_last_error("Not found (404)", resp.status);
            return Status::NotExist;
        }
        if !resp.ok() {
            log_warn!(self.b, "HTTP {} for {}", resp.status, username);
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::Error;
        }

        let parsed: jx::JResult<Status> = (|| {
            let info = jx::parse(&resp.body)?;
            *self.last_info.lock() = info.clone();
            self.b.set_last_api_response(resp.text());

            if jx::str_or(&info, "message", "")? == "NOT_FOUND" {
                return Ok(Status::NotExist);
            }

            // Canonical username from the API
            let api_username = jx::str_or(&info, "username", "")?;
            if !api_username.is_empty() && api_username != username {
                log_info!(self.b, "Username case fix: {} → {}", username, api_username);
                self.b.set_username(&api_username);
            }

            if jx::str_or(&info, "result", "")? == "KO" {
                return Ok(Status::Error);
            }

            match jx::str_or(&info, "status", "")?.to_lowercase().as_str() {
                // privateChatStatus not null means private
                "online" => Ok(if info.get("privateChatStatus").is_some_and(|v| !v.is_null()) {
                    Status::Private
                } else {
                    Status::Public
                }),
                "offline" => Ok(Status::Offline),
                _ => Ok(Status::Unknown),
            }
        })();

        parsed.unwrap_or_else(|e| {
            log_error!(self.b, "Parse error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::Error
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let source = self.select_best_quality(sel)?;
        self.b.set_master_url(&source.media_url);
        Some(source)
    }
}
