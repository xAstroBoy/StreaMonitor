//! StreaMate — Naiadsystems manifest API (port of src/sites/streamate.cpp).

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use parking_lot::Mutex;
use serde_json::{json, Value};
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::{m3u8, HttpRequest};

pub struct StreaMate {
    b: SiteBase,
    last_info: Mutex<Value>,
}

/// What `formats.mp4-hls` offers.
#[derive(Debug, PartialEq, Eq)]
enum Encoding {
    None,
    /// No encodings array: the master playlist, for the generic selector.
    Manifest(String),
    /// The encoding picked for the resolution settings.
    Selected { url: String, width: u32, height: u32 },
    /// Encodings exist but none satisfies the preference.
    NoMatch,
}

fn select_encoding(info: &Value, sel: &ResolutionSelect) -> jx::JResult<Encoding> {
    let Some(mp4hls) = info.get("formats").and_then(|f| f.get("mp4-hls")) else {
        return Ok(Encoding::None);
    };
    let Some(encodings) = mp4hls.get("encodings").and_then(Value::as_array) else {
        let manifest = jx::str_or(mp4hls, "manifest", "")?;
        return Ok(if manifest.is_empty() { Encoding::None } else { Encoding::Manifest(manifest) });
    };

    let mut variants: Vec<(u32, u32, String)> = Vec::new();
    for enc in encodings {
        let location = jx::str_or(enc, "location", "")?;
        let width = jx::int_or(enc, "videoWidth", 0)?;
        let height = jx::int_or(enc, "videoHeight", 0)?;
        if !location.is_empty() && height > 0 {
            variants.push((width.max(0) as u32, height as u32, location));
        }
    }
    if variants.is_empty() {
        return Ok(Encoding::None);
    }

    let sizes: Vec<(u32, u32)> = variants.iter().map(|v| (v.0, v.1)).collect();
    Ok(match m3u8::select_by_short_side(&sizes, sel.wanted_height, sel.pref) {
        Some(idx) => {
            let (width, height, url) = variants.swap_remove(idx);
            Encoding::Selected { url, width, height }
        }
        None => Encoding::NoMatch,
    })
}

impl StreaMate {
    pub const INFO: SiteInfo = site_info("StreaMate", "SM", 0xA0A0A0);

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

    /// The manifest server answers 404 for every performer that is not
    /// streaming, offline accounts included. The player's setupstream call
    /// tells them apart: 200 with `config.performer` for a real account,
    /// 400 for an unknown one.
    async fn check_performer_exists(&self) -> Status {
        let body = json!({
            "performerName": self.b.username(),
            "version": "32.15.22",
            "platform": "scp",
            "sakey": "",
            "sabasic": "",
            "sk": "streamate.com",
            "clientUrl": self.website_url(),
            "isGoldOnly": false,
        });
        let req = HttpRequest::post(
            "https://hybridclient.naiadsystems.com/api/v3/setupstream/",
            body.to_string(),
            "application/json",
        )
        .timeout(20)
        .headers(&[("Origin", "https://streamate.com"), ("Referer", "https://streamate.com/")]);

        let resp = self.b.http().execute(&req).await;
        if resp.is_connection_error() {
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            return Status::ConnectionError;
        }
        if resp.ok() {
            let has_performer = jx::parse(&resp.body)
                .and_then(|j| jx::obj(&j, "config"))
                .and_then(|c| jx::obj(&c, "performer"))
                .map(|p| jx::contains(&p, "id"));
            match has_performer {
                // The account exists: offline, or in a private/exclusive show
                Ok(true) => self.b.set_last_error("", 0),
                Ok(false) => {}
                Err(e) => log_debug!(self.b, "setupstream parse error: {}", e),
            }
            // 200 without a performer: do not risk a false removal
            return Status::Offline;
        }
        if resp.status == 400 || resp.is_not_found() {
            self.b.set_last_error("Performer not found", resp.status);
            return Status::NotExist;
        }
        if resp.is_rate_limit() {
            return Status::RateLimit;
        }
        // Unknown answer from the lookup: offline is the safe default
        Status::Offline
    }
}

#[async_trait]
impl Site for StreaMate {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://streamate.com/cam/{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        let username = self.b.username();
        let req = HttpRequest::get(format!(
            "https://manifest-server.naiadsystems.com/live/s:{username}.json?last=load&format=mp4-hls"
        ))
        .timeout(30)
        .headers(&[("Content-Type", "application/json"), ("Referer", "https://streamate.com/")]);

        let resp = self.b.http().execute(&req).await;

        // A connection error is not a rate limit
        if resp.is_connection_error() {
            log_warn!(self.b, "Connection error: {}", resp.error);
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            return Status::ConnectionError;
        }

        if resp.ok() {
            return match jx::parse(&resp.body) {
                Ok(info) => {
                    *self.last_info.lock() = info;
                    self.b.set_last_api_response(resp.text());
                    Status::Public
                }
                Err(e) => {
                    log_error!(self.b, "JSON parse error: {}", e);
                    self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
                    Status::Error
                }
            };
        }

        if resp.is_not_found() {
            return self.check_performer_exists().await;
        }
        if resp.status == 403 {
            self.b.set_last_error("Private (403)", resp.status);
            return Status::Private;
        }
        if resp.is_rate_limit() {
            self.b.set_last_error("Rate limited", resp.status);
            return Status::RateLimit;
        }

        log_warn!(self.b, "HTTP {} for {}", resp.status, username);
        self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
        Status::Unknown
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let (encoding, manifest) = {
            let info = self.last_info.lock();
            let manifest = info
                .get("formats")
                .and_then(|f| f.get("mp4-hls"))
                .and_then(|m| m.get("manifest"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            (select_encoding(&info, sel), manifest)
        };

        let mut source = match encoding {
            Ok(Encoding::Manifest(url)) => self.b.select_resolution(&url, sel).await,
            Ok(Encoding::Selected { url, width, height }) => {
                log_info!(self.b, "Selected encoding: {}x{}", width, height);
                let mut source = self.b.select_resolution(&url, sel).await;
                // The encoding is a media playlist with no size of its own
                if source.width == 0 || source.height == 0 {
                    source.width = width;
                    source.height = height;
                    source.portrait = m3u8::is_portrait(width, height);
                    self.b.set_recording_resolution(width, height);
                }
                source
            }
            Ok(Encoding::NoMatch) => {
                log_error!(self.b, "Couldn't select encoding resolution");
                return None;
            }
            Ok(Encoding::None) => return None,
            Err(e) => {
                log_error!(self.b, "Encoding list error: {}", e);
                return None;
            }
        };

        // The API also returns a real multi-variant master: that is the
        // one to watch for orientation changes, not the chosen variant.
        if !manifest.is_empty() {
            self.b.set_master_url(&manifest);
            source.master_url = Some(manifest);
        }
        Some(source)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sm_core::types::ResolutionPref;

    fn sel(wanted_height: u32, pref: ResolutionPref) -> ResolutionSelect {
        ResolutionSelect { wanted_height, pref }
    }

    #[test]
    fn encoding_selection() {
        let info = json!({"formats": {"mp4-hls": {
            "manifest": "https://sea1c-edge.naiadsystems.com/master.m3u8",
            "encodings": [
                {"location": "https://e/360.m3u8", "videoWidth": 640, "videoHeight": 360},
                {"location": "https://e/720.m3u8", "videoWidth": 1280, "videoHeight": 720},
                {"location": "https://e/1080.m3u8", "videoWidth": 1920, "videoHeight": 1080},
                {"location": "", "videoWidth": 1, "videoHeight": 1},
                {"location": "https://e/audio.m3u8", "videoWidth": 0, "videoHeight": 0}
            ]}}});
        assert_eq!(
            select_encoding(&info, &sel(720, ResolutionPref::Closest)).unwrap(),
            Encoding::Selected { url: "https://e/720.m3u8".into(), width: 1280, height: 720 }
        );
        assert_eq!(
            select_encoding(&info, &sel(99999, ResolutionPref::Closest)).unwrap(),
            Encoding::Selected { url: "https://e/1080.m3u8".into(), width: 1920, height: 1080 }
        );
        assert_eq!(select_encoding(&info, &sel(500, ResolutionPref::Exact)).unwrap(), Encoding::NoMatch);

        let manifest_only = json!({"formats": {"mp4-hls": {"manifest": "https://m/master.m3u8"}}});
        assert_eq!(
            select_encoding(&manifest_only, &sel(720, ResolutionPref::Closest)).unwrap(),
            Encoding::Manifest("https://m/master.m3u8".into())
        );
        assert_eq!(select_encoding(&json!({}), &sel(720, ResolutionPref::Closest)).unwrap(), Encoding::None);
        assert_eq!(
            select_encoding(&json!({"formats": {"mp4-hls": {"encodings": []}}}), &sel(1, ResolutionPref::Closest))
                .unwrap(),
            Encoding::None
        );
    }
}
