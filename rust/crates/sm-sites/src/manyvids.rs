//! ManyVids — roompool + player-settings + CloudFront cookies (port of
//! src/sites/manyvids.cpp).
//!
//! The HLS URL is not in any response body: the player-settings call sets
//! signed CloudFront cookies, and the base64 `CloudFront-Policy` cookie
//! names the resource. The C++ build never had a cookie jar, so that path
//! was dead there; here the client keeps cookies and the recorder gets
//! them through `StreamSource::headers`.

use crate::base::{jx, site_info, Plugin, Site, SiteBase};
use async_trait::async_trait;
use base64::Engine;
use parking_lot::Mutex;
use serde_json::Value;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SiteContext, SiteInfo, SitePlugin, SiteTimings, StreamSource};
use sm_core::Status;
use sm_net::HttpRequest;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct ManyVids {
    b: SiteBase,
    last_info: Mutex<Value>,
    site_cookies_fetched: AtomicBool,
}

/// Decode a `CloudFront-Policy` cookie (CloudFront's URL-safe base64:
/// `-` for `+`, `_` for `=`, `~` for `/`).
fn decode_policy(policy: &str) -> Option<Value> {
    use base64::engine::{general_purpose, DecodePaddingMode, GeneralPurpose};
    const ENGINE: GeneralPurpose = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        general_purpose::NO_PAD
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true),
    );
    let normalised: String = policy
        .chars()
        .filter(|c| *c != '_' && *c != '=')
        .map(|c| match c {
            '-' => '+',
            '~' => '/',
            c => c,
        })
        .collect();
    let bytes = ENGINE.decode(normalised.as_bytes()).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// HLS URL named by a policy: `Statement[0].Resource`, with a trailing
/// wildcard replaced by `<username>.m3u8`.
fn cloudfront_url(policy_b64: &str, username: &str) -> Option<String> {
    let policy = decode_policy(policy_b64)?;
    let resource = policy.get("Statement")?.as_array()?.first()?.get("Resource")?.as_str()?;
    if resource.is_empty() {
        return None;
    }
    Some(match resource.strip_suffix('*') {
        Some(prefix) => format!("{prefix}{username}.m3u8"),
        None => resource.to_string(),
    })
}

impl ManyVids {
    pub const INFO: SiteInfo = site_info("ManyVids", "MV", 0x80FF80);

    pub fn new(username: &str, ctx: &SiteContext) -> Self {
        let timings = SiteTimings {
            sleep_on_offline: 10,
            sleep_on_rate_limit: 60,
            max_consecutive_errors: 80,
            ..Default::default()
        };
        let b = SiteBase::new(Self::INFO, timings, username, ctx);
        b.http().enable_cookie_jar();
        Self { b, last_info: Mutex::new(Value::Null), site_cookies_fetched: AtomicBool::new(false) }
    }

    pub fn create(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin> {
        Plugin::boxed(Self::new(username, ctx))
    }

    /// Session cookies from the redirect page (once per plugin).
    async fn update_site_cookies(&self) {
        if self.site_cookies_fetched.load(Ordering::Relaxed) {
            return;
        }
        let req = HttpRequest::get("https://www.manyvids.com/tak-live-redirect.php")
            .timeout(30)
            .no_redirects();
        let resp = self.b.http().execute(&req).await;
        if !resp.is_connection_error() {
            self.site_cookies_fetched.store(true, Ordering::Relaxed);
        }
    }

    /// Body of the player-settings call ("" on failure). The response
    /// also sets the CloudFront cookies.
    async fn request_stream_info(&self) -> String {
        let (api_url, floor_id) = {
            let info = self.last_info.lock();
            if !jx::contains(&info, "publicAPIURL") || !jx::contains(&info, "floorId") {
                return String::new();
            }
            let api_url = info.get("publicAPIURL").and_then(Value::as_str).unwrap_or("").to_string();
            let floor_id = info.get("floorId").and_then(jx::as_int).unwrap_or(0);
            (api_url, floor_id)
        };
        let url = format!("{api_url}/{floor_id}/player-settings/{}", self.b.username());
        let resp = self.b.http().get(&url, 30).await;
        if resp.ok() {
            resp.text()
        } else {
            String::new()
        }
    }

    /// `Cookie` header with the signed CloudFront cookies, if any.
    fn cloudfront_cookies(&self) -> (String, Option<String>) {
        let mut header = Vec::new();
        let mut policy = None;
        for (name, value) in self.b.http().cookies_for_domain("manyvids.com") {
            if name.starts_with("CloudFront-") {
                if name == "CloudFront-Policy" {
                    policy = Some(value.clone());
                }
                header.push(format!("{name}={value}"));
            }
        }
        (header.join("; "), policy)
    }
}

#[async_trait]
impl Site for ManyVids {
    fn base(&self) -> &SiteBase {
        &self.b
    }

    fn website_url(&self) -> String {
        format!("https://www.manyvids.com/live/{}", self.b.username())
    }

    async fn check_status(&self) -> Status {
        self.update_site_cookies().await;

        let username = self.b.username();
        let url = format!("https://roompool.live.manyvids.com/roompool/{username}?private=false");
        let resp = self.b.http().get(&url, 30).await;

        if resp.is_not_found() {
            self.b.set_last_error("Not found (404)", resp.status);
            return Status::NotExist;
        }
        if resp.is_connection_error() {
            log_warn!(self.b, "Connection error: {}", resp.error);
            self.b.set_last_error(format!("Connection error: {}", resp.error), 0);
            return Status::ConnectionError;
        }
        if !resp.ok() {
            log_warn!(self.b, "HTTP {} for {}", resp.status, username);
            self.b.set_last_error(format!("HTTP {}", resp.status), resp.status);
            return Status::Unknown;
        }

        let parsed: jx::JResult<Status> = async {
            let info = jx::parse(&resp.body)?;
            *self.last_info.lock() = info.clone();
            self.b.set_last_api_response(resp.text());

            match jx::str_or(&info, "roomLocationReason", "")?.as_str() {
                "ROOM_VALIDATION_FAILED" => Ok(Status::NotExist),
                "ROOM_OK" => {
                    // Verify the stream is really available
                    let stream_body = self.request_stream_info().await;
                    if stream_body.is_empty() {
                        return Ok(Status::Error);
                    }
                    Ok(match jx::parse(stream_body.as_bytes()) {
                        Ok(stream) if jx::contains(&stream, "withCredentials") => Status::Public,
                        _ => Status::Offline,
                    })
                }
                _ => Ok(Status::Unknown),
            }
        }
        .await;

        parsed.unwrap_or_else(|e| {
            log_error!(self.b, "Parse error: {}", e);
            self.b.set_last_error(format!("JSON parse error: {e}"), resp.status);
            Status::Error
        })
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let stream_body = self.request_stream_info().await;
        if stream_body.is_empty() {
            return None;
        }
        let stream = match jx::parse(stream_body.as_bytes()) {
            Ok(v) => v,
            Err(e) => {
                log_error!(self.b, "ManyVids getVideoUrl error: {}", e);
                return None;
            }
        };

        let (cookie_header, policy) = self.cloudfront_cookies();
        let with_cookies = |mut source: StreamSource| {
            if !cookie_header.is_empty() {
                source.headers.push(("Cookie".to_string(), cookie_header.clone()));
            }
            source
        };

        // The URL comes from the base64 policy cookie
        if stream.get("withCredentials").is_some_and(Value::is_boolean) {
            if let Some(url) = policy.as_deref().and_then(|p| {
                let url = cloudfront_url(p, &self.b.username());
                if url.is_none() {
                    log_error!(self.b, "CloudFront policy decode error");
                }
                url
            }) {
                return Some(with_cookies(self.b.select_resolution(&url, sel).await));
            }
        }

        // Fallback: a direct URL field
        let hls_url = stream.get("url").and_then(Value::as_str).filter(|u| !u.is_empty())?;
        Some(with_cookies(self.b.select_resolution(hls_url, sel).await))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_cookie_to_url() {
        let policy = r#"{"Statement":[{"Resource":"https://dz8a3f0vka6pw.cloudfront.net/abcd/*","Condition":{"DateLessThan":{"AWS:EpochTime":1765550000}}}]}"#;
        // CloudFront cookie encoding: + → -, = → _, / → ~
        let b64 = base64::engine::general_purpose::STANDARD
            .encode(policy)
            .replace('+', "-")
            .replace('=', "_")
            .replace('/', "~");
        assert_eq!(
            cloudfront_url(&b64, "SomeModel").as_deref(),
            Some("https://dz8a3f0vka6pw.cloudfront.net/abcd/SomeModel.m3u8")
        );
        let exact = r#"{"Statement":[{"Resource":"https://x/y.m3u8"}]}"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(exact);
        assert_eq!(cloudfront_url(&b64, "u").as_deref(), Some("https://x/y.m3u8"));
        assert_eq!(cloudfront_url("!!!", "u"), None);
        assert_eq!(cloudfront_url("e30_", "u"), None); // "{}"
    }
}
