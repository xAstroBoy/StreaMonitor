//! Cherry.tv — GraphQL persisted query (port of src/sites/cherrytv.cpp).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::url_encode;

const QUERY_HASH: &str = "1fd980c874484de0b139ef4a67c867200a87f44aa51caf54319e93a4108a7510";

pub struct CherryTv {
    b: SiteBase,
    hls_url: Mutex<String>,
}

impl CherryTv {
    pub const INFO: SiteInfo = site_info("CherryTV", "CHTV", 0xFF80FF);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings { max_consecutive_errors: 100, ..Default::default() };
        Self { b: SiteBase::new(Self::INFO, timings, username, ctx), hls_url: Mutex::new(String::new()) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }
}

#[async_trait]
impl Site for CherryTv {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://www.cherry.tv/{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let variables = format!("{{\"slug\":\"{}\"}}", self.b.username());
        let extensions =
            format!("{{\"persistedQuery\":{{\"version\":1,\"sha256Hash\":\"{QUERY_HASH}\"}}}}");
        let url = format!(
            "https://api.cherry.tv/graphql?operationName=findStreamerBySlug&variables={}&extensions={}",
            url_encode(&variables),
            url_encode(&extensions)
        );

        let resp = self.b.http().get(&url, 0).await;
        if resp.is_connection_error() {
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            return Status::ConnectionError;
        }
        if resp.status == 403 && resp.text().contains("Just a moment") {
            // Cloudflare's interactive challenge page, not an API answer
            self.b.set_last_error("Cloudflare challenge", resp.status);
            return Status::Cloudflare;
        }
        if resp.status != 200 {
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::RateLimit;
        }

        let parsed: jx::JResult<Status> = (|| {
            let j = jx::parse(&resp.body)?;
            self.b.set_last_api_response(resp.text());
            let data = jx::obj(&j, "data")?;

            let Some(streamer) = data.get("findStreamerBySlug").filter(|v| !v.is_null()) else {
                return Ok(Status::NotExist);
            };
            let Some(broadcast) = streamer.get("broadcast").filter(|v| !v.is_null()) else {
                return Ok(Status::Offline);
            };

            match jx::str_or(broadcast, "showStatus", "")?.as_str() {
                "public" => {
                    let hls = jx::str_or(broadcast, "hlsUrl", "")?;
                    let status = if hls.is_empty() { Status::Offline } else { Status::Public };
                    *self.hls_url.lock() = hls;
                    Ok(status)
                }
                "private" => Ok(Status::Private),
                _ => Ok(Status::Offline),
            }
        })();

        parsed.unwrap_or_else(|e| {
            log_warn!(self.b, "CherryTV JSON error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::RateLimit
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let url = self.hls_url.lock().clone();
        if url.is_empty() {
            return None;
        }
        Some(self.b.select_resolution(&url, sel).await)
    }
}
