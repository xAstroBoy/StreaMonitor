//! HTTP access for the segment feeder, behind a small trait.
//!
//! The recorder only needs "GET this URL with these headers". The default
//! is [`NetFetcher`]: `sm-net`'s browser-impersonating client, because
//! stream CDNs reject other TLS/HTTP2 fingerprints and bind playlist URLs
//! to the client that obtained them. [`ReqwestFetcher`] is a plain client
//! for tools and tests. Anything else can be passed through
//! `RecorderOptions::fetcher`.

use async_trait::async_trait;
use bytes::Bytes;
use sm_core::config::{AppConfig, ProxyType};
use std::time::Duration;

#[derive(Debug, Clone, Default)]
pub struct FetchResponse {
    /// HTTP status, 0 when the request never completed.
    pub status: u16,
    pub body: Bytes,
}

/// What a CDN edge means by a 403 whose body starts with `w3:`
/// (Chaturbate's `*.live.mmcdn.com`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Denial {
    /// `w3: claims_denied`: the show ended or went private.
    Ended,
    /// `w3: session_duplicated`, `w3: Forbidden`, ...: this URL no longer
    /// belongs to this client; a newly issued stream is needed.
    NeedFresh,
}

impl FetchResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    /// Classified edge refusal, with its text for the log.
    pub fn denial(&self) -> Option<(Denial, String)> {
        if self.status != 403 {
            return None;
        }
        let head = String::from_utf8_lossy(&self.body[..self.body.len().min(120)]).trim().to_string();
        let reason = head.strip_prefix("w3:")?.trim().to_string();
        let kind = if reason.contains("claims_denied") { Denial::Ended } else { Denial::NeedFresh };
        Some((kind, format!("w3: {reason}")))
    }
}

#[async_trait]
pub trait Fetcher: Send + Sync {
    /// GET `url`. Never fails: transport errors are reported as status 0.
    /// `headers` are the stream's own (`StreamSource::headers`) and go out
    /// on every playlist, init and segment request. No `Range` is ever
    /// added.
    async fn get(&self, url: &str, headers: &[(String, String)], timeout: Duration) -> FetchResponse;
}

/// Default fetcher: `sm-net`'s client, with the same browser profile (and
/// therefore the same User-Agent) as the site plugins.
pub struct NetFetcher {
    client: sm_net::HttpClient,
}

impl NetFetcher {
    /// Own client with the application settings, going out through
    /// `proxy` (URL with scheme, normally `SitePlugin::proxy_url()`).
    pub fn new(cfg: &AppConfig, proxy: Option<&str>) -> Self {
        let client = sm_net::HttpClient::from_config(cfg);
        if let Some(p) = proxy.filter(|p| !p.trim().is_empty()) {
            client.set_proxy(p, ProxyType::None);
        }
        Self { client }
    }

    /// Reuse an existing client (a plugin's own: same proxy, same cookie
    /// jar, same session). The handle is cloned, the state is shared.
    pub fn from_client(client: &sm_net::HttpClient) -> Self {
        Self { client: client.clone() }
    }
}

#[async_trait]
impl Fetcher for NetFetcher {
    async fn get(&self, url: &str, headers: &[(String, String)], timeout: Duration) -> FetchResponse {
        let mut req = sm_net::HttpRequest::get(url).timeout(timeout.as_secs().max(1) as u32);
        for (k, v) in headers {
            if k.eq_ignore_ascii_case("user-agent") {
                // Only applies when impersonation is off: the browser
                // profile brings its own, matching User-Agent.
                req = req.user_agent(v.clone());
            } else if k.eq_ignore_ascii_case("cookie") {
                req = req.cookies(v.clone());
            } else if !k.eq_ignore_ascii_case("range") {
                req = req.header(k, v.clone());
            }
        }
        match self.client.send(&req).await {
            Ok(r) => FetchResponse { status: r.status, body: r.body },
            // A body cut off mid-transfer must not be fed to the muxer.
            Err(_) => FetchResponse::default(),
        }
    }
}

/// The site plugin's own HTTP client (`SitePlugin::fetcher()`): same TLS
/// fingerprint, proxy, cookie jar and session as the requests that
/// obtained the playlist URL. The recorder's first choice.
pub struct SiteFetcher(pub std::sync::Arc<dyn sm_core::site::SegmentFetcher>);

#[async_trait]
impl Fetcher for SiteFetcher {
    async fn get(&self, url: &str, headers: &[(String, String)], timeout: Duration) -> FetchResponse {
        let headers: Vec<(String, String)> = headers.iter().filter(|(k, _)| !k.eq_ignore_ascii_case("range")).cloned().collect();
        let r = self.0.get(url, &headers, timeout).await;
        FetchResponse { status: r.status, body: r.body }
    }
}

/// Plain fetcher without a browser fingerprint: one pooled reqwest client.
pub struct ReqwestFetcher {
    client: reqwest::Client,
}

impl ReqwestFetcher {
    pub fn new(cfg: &AppConfig) -> Self {
        let mut b = reqwest::Client::builder()
            .user_agent(cfg.user_agent.clone())
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(30))
            .danger_accept_invalid_certs(!cfg.verify_ssl);
        // Same rule as the C++ recorder: first enabled proxy of the pool.
        if cfg.proxy_enabled {
            if let Some(p) = cfg.proxies.iter().find(|p| p.enabled && !p.url.is_empty()) {
                let url = if p.url.contains("://") {
                    p.url.clone()
                } else {
                    let scheme = match p.proxy_type {
                        ProxyType::None | ProxyType::Http => "http",
                        ProxyType::Https => "https",
                        ProxyType::Socks4 => "socks4",
                        ProxyType::Socks4a => "socks4a",
                        ProxyType::Socks5 => "socks5",
                        ProxyType::Socks5h => "socks5h",
                    };
                    format!("{scheme}://{}", p.url)
                };
                match reqwest::Proxy::all(&url) {
                    Ok(proxy) => b = b.proxy(proxy),
                    Err(e) => tracing::warn!("recorder: ignoring invalid proxy: {e}"),
                }
            }
        }
        Self { client: b.build().unwrap_or_default() }
    }
}

#[async_trait]
impl Fetcher for ReqwestFetcher {
    async fn get(&self, url: &str, headers: &[(String, String)], timeout: Duration) -> FetchResponse {
        let mut req = self.client.get(url).timeout(timeout);
        for (k, v) in headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(_) => return FetchResponse::default(),
        };
        let status = resp.status().as_u16();
        match resp.bytes().await {
            Ok(body) => FetchResponse { status, body },
            // A body cut off mid-transfer must not be fed to the muxer.
            Err(_) => FetchResponse { status: 0, body: Bytes::new() },
        }
    }
}
