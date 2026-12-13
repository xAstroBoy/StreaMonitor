//! DreamCam and DreamCamVR — broadcasts REST API (port of
//! src/sites/dreamcam.cpp and dreamcamvr.cpp). The VR site reads the
//! `video3D` stream instead of `video2D`.

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;

pub struct DreamCam {
    b: SiteBase,
    stream_url: Mutex<String>,
    /// "video2D", or "video3D" for the VR site.
    stream_type: &'static str,
}

/// DreamCamVR frame-format letters (FISHEYE → F, ...), for file suffixes.
pub fn vr_frame_format_letter(format: &str) -> Option<&'static str> {
    match format {
        "FISHEYE" => Some("F"),
        "PANORAMIC" => Some("P"),
        "CIRCULAR" => Some("C"),
        _ => None,
    }
}

impl DreamCam {
    pub const INFO: SiteInfo = site_info("DreamCam", "DC", 0x6CB6FF);
    pub const INFO_VR: SiteInfo =
        SiteInfo { is_vr: true, ..site_info("DreamCamVR", "DCVR", 0x7FFFFF) };

    fn with(info: SiteInfo, stream_type: &'static str, username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings { max_consecutive_errors: 80, ..Default::default() };
        Self {
            b: SiteBase::new(info, timings, username, ctx),
            stream_url: Mutex::new(String::new()),
            stream_type,
        }
    }

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        Self::with(Self::INFO, "video2D", username, ctx)
    }

    pub fn new_vr(username: &str, ctx: &SiteContext) -> Self {
        Self::with(Self::INFO_VR, "video3D", username, ctx)
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    pub fn create_vr(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new_vr(username, ctx))
    }
}

#[async_trait]
impl Site for DreamCam {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://dreamcamtrue.com/{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let url = format!(
            "https://bss.dreamcamtrue.com/api/clients/v1/broadcasts/models/{}",
            self.b.username()
        );
        let resp = self.b.http().get(&url, 0).await;

        if resp.is_connection_error() {
            log_warn!(self.b, "Connection error: {}", resp.error);
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            return Status::ConnectionError;
        }
        if resp.status == 404 {
            self.b.set_last_error("Not found (404)", resp.status);
            return Status::NotExist;
        }
        if resp.is_rate_limit() {
            self.b.set_last_error("Rate limited", resp.status);
            return Status::RateLimit;
        }
        if resp.status != 200 {
            log_warn!(self.b, "HTTP {}", resp.status);
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::Error;
        }

        let parsed: jx::JResult<Status> = (|| {
            let j = jx::parse(&resp.body)?;
            self.b.set_last_api_response(resp.text());

            match jx::str_or(&j, "broadcastStatus", "offline")?.as_str() {
                "public" => {
                    // First stream of our type with a URL
                    let mut found = String::new();
                    if let Some(streams) = j.get("streams").and_then(|s| s.as_array()) {
                        for stream in streams {
                            let stream_type = jx::str_or(stream, "streamType", "")?;
                            let url = jx::str_or(stream, "url", "")?;
                            if stream_type == self.stream_type && !url.is_empty() {
                                found = url;
                                break;
                            }
                        }
                    }
                    let status = if found.is_empty() { Status::Offline } else { Status::Public };
                    *self.stream_url.lock() = found;
                    Ok(status)
                }
                "private" => Ok(Status::Private),
                // "away" and anything else
                _ => Ok(Status::Offline),
            }
        })();

        parsed.unwrap_or_else(|e| {
            log_warn!(self.b, "DreamCam JSON error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::Error
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let url = self.stream_url.lock().clone();
        if url.is_empty() {
            return None;
        }
        // 3D streams are published as `fmp4s://` (fragmented MP4 over a
        // WebSocket), which is not a playlist to fetch.
        let mut source = if url.starts_with("http") {
            self.b.select_resolution(&url, sel).await
        } else {
            self.b.set_master_url(&url);
            self.b.direct_source(&url, 0, 0)
        };
        if self.b.info().is_vr {
            // VR streams are never phone broadcasts.
            source.portrait = false;
        }
        Some(source)
    }
}
