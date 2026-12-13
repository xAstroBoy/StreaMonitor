//! Cams.com — beta-api + fixed CDN URL (port of src/sites/camscom.cpp).
//!
//! Online flags: 0=Off, 1=Public, 2=Nude, 3=Private, 4=Admin, 6=Ticket,
//! 7=Voyeur, 10=Party, 11=GoalUp, 12=GoalDown, 13=Group, 14=C2C

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;

const PUBLIC_CODES: [i64; 6] = [1, 2, 6, 10, 11, 12];
const PRIVATE_CODES: [i64; 5] = [3, 4, 7, 13, 14];

pub struct CamsCom {
    b: SiteBase,
    last_info: Mutex<Value>,
}

fn map_online_code(code: i64, stream_name: &str) -> Status {
    if stream_name.is_empty() {
        Status::NotExist
    } else if code == 0 {
        Status::Offline
    } else if PUBLIC_CODES.contains(&code) {
        Status::Public
    } else if PRIVATE_CODES.contains(&code) || code > 0 {
        // Unknown positive codes are treated as private.
        Status::Private
    } else {
        Status::Unknown
    }
}

impl CamsCom {
    pub const INFO: SiteInfo = site_info("CamsCom", "CC", 0xFF6B6B);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings {
            sleep_on_offline: 10,
            sleep_on_rate_limit: 60,
            max_consecutive_errors: 100,
            ..Default::default()
        };
        Self { b: SiteBase::new(Self::INFO, timings, username, ctx), last_info: Mutex::new(Value::Null) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }
}

#[async_trait]
impl Site for CamsCom {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://cams.com/{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let username = self.b.username();
        let url = format!("https://beta-api.cams.com/models/stream/{username}/");
        let resp = self.b.http().get(&url, 30).await;
        if !resp.ok() {
            log_warn!(self.b, "HTTP {} for {}", resp.status, username);
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::Error;
        }

        let parsed: jx::JResult<Status> = (|| {
            let info = jx::parse(&resp.body)?;
            *self.last_info.lock() = info.clone();
            self.b.set_last_api_response(resp.text());

            let stream_name = jx::str_or(&info, "stream_name", "")?;
            // "online" is a number or a numeric string
            let online = info.get("online").and_then(jx::int_lenient).unwrap_or(-1);
            Ok(map_online_code(online, &stream_name))
        })();

        parsed.unwrap_or_else(|e| {
            log_error!(self.b, "Parse error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::Error
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        // Fixed CDN pattern with the lower-cased username. The site moved
        // from camscdn.cams.com/camscdn (now 404 for every model) to the
        // host its player config calls `hlsPlaybackUrl`.
        let url = format!("https://camshls.cams.com/cdn-{}.m3u8", self.b.username().to_lowercase());
        Some(self.b.select_resolution(&url, sel).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn online_codes() {
        assert_eq!(map_online_code(1, ""), Status::NotExist);
        assert_eq!(map_online_code(0, "s"), Status::Offline);
        for c in PUBLIC_CODES {
            assert_eq!(map_online_code(c, "s"), Status::Public);
        }
        for c in PRIVATE_CODES {
            assert_eq!(map_online_code(c, "s"), Status::Private);
        }
        assert_eq!(map_online_code(99, "s"), Status::Private);
        assert_eq!(map_online_code(-1, "s"), Status::Unknown);
    }
}
