//! Site plugin contract (port of the virtual interface in site_plugin.h).
//!
//! One plugin instance exists per tracked model. The bot loop in `sm-app`
//! owns the lifecycle; implementations in `sm-sites` only talk to the site.

use crate::{Gender, Status};
use async_trait::async_trait;

/// What a site hands the recorder for one recording attempt.
#[derive(Debug, Clone, Default)]
pub struct StreamSource {
    /// Master playlist URL, if the site exposes one (used for periodic
    /// orientation / resolution re-checks).
    pub master_url: Option<String>,
    /// Selected media playlist (video, or muxed A/V).
    pub media_url: String,
    /// Separate audio media playlist for split-audio LL-HLS (Chaturbate).
    pub audio_url: Option<String>,
    /// Extra headers every segment/playlist request must carry.
    pub headers: Vec<(String, String)>,
    pub width: u32,
    pub height: u32,
    /// True when the selected variant is portrait (phone broadcast).
    pub portrait: bool,
    /// Mouflon / Stripchat-style encrypted segment names need the site to
    /// rewrite playlist lines. When set, the recorder passes every media
    /// playlist body through `SitePlugin::rewrite_playlist`.
    pub needs_playlist_rewrite: bool,
}

/// Debug info a plugin exposes for the UI's inspect panel.
#[derive(Debug, Clone, Default)]
pub struct SiteDiagnostics {
    pub last_error: String,
    pub last_http_code: u16,
    pub last_api_response: String,
}

/// Static description of a site, for the registry and the UI.
#[derive(Debug, Clone, Copy)]
pub struct SiteInfo {
    pub name: &'static str,
    pub slug: &'static str,
    /// Accent colour for the UI, as 0xRRGGBB.
    pub color: u32,
    /// Sites that only accept our browser-impersonating client must not let
    /// FFmpeg fetch the network itself.
    pub allow_ffmpeg_network_fetch: bool,
    pub prefer_external_recorder: bool,
    pub master_url_is_single_use: bool,
    pub is_vr: bool,
}

#[async_trait]
pub trait SitePlugin: Send + Sync {
    fn info(&self) -> SiteInfo;

    fn username(&self) -> String;
    /// Sites that follow redirects / renames update the username here.
    fn set_username(&self, name: &str);

    /// Query the site API and return the model's current status.
    async fn check_status(&self) -> Status;

    /// Resolve the stream for recording. Called right after `check_status`
    /// returned a recordable status. `wanted_height` / `pref` come from config.
    async fn get_stream(&self, sel: &crate::config::ResolutionSelect) -> Option<StreamSource>;

    fn website_url(&self) -> String;
    fn preview_url(&self) -> String {
        String::new()
    }
    fn gender(&self) -> Gender {
        Gender::Unknown
    }
    fn country(&self) -> String {
        String::new()
    }
    fn room_id(&self) -> String {
        String::new()
    }
    /// Site API hint that the broadcaster uses a phone. Informational only:
    /// dual recording is triggered by a portrait master playlist, and output
    /// folders follow the orientation seen in the stream itself.
    fn api_mobile_hint(&self) -> bool {
        false
    }
    fn diagnostics(&self) -> SiteDiagnostics {
        SiteDiagnostics::default()
    }

    /// Rewrite a media playlist body before parsing (Mouflon decryption etc.).
    fn rewrite_playlist(&self, body: &str) -> String {
        body.to_string()
    }

    /// Abort in-flight HTTP requests quickly (called on stop).
    fn abort(&self) {}
    /// Reset the abort flag (called on start).
    fn reset_abort(&self) {}

    // ── Added by the net/sites port ─────────────────────────────────

    /// Per-site poll intervals and error budget for the bot loop.
    fn timings(&self) -> SiteTimings {
        SiteTimings::default()
    }

    /// Route this plugin's requests through the configured proxy pool
    /// (per-model `use_proxy`). Call before the first status check and
    /// again when the setting or the proxy list changes.
    fn set_use_proxy(&self, _use_proxy: bool) {}

    /// Proxy the plugin currently uses (URL with scheme), so the recorder
    /// can fetch playlists and segments through the same exit.
    fn proxy_url(&self) -> Option<String> {
        None
    }

    /// How long the site asked us to stay away (`Retry-After`) with the
    /// last answer that made `check_status` return `RateLimit`. The bot
    /// loop waits that long, for every model of the site, instead of its
    /// fixed rate-limit pause.
    fn retry_after(&self) -> Option<std::time::Duration> {
        None
    }

    /// The site has a cheap way to refresh many models at once.
    fn supports_bulk_update(&self) -> bool {
        false
    }

    /// A newly issued master playlist URL for the recorder's periodic
    /// orientation check: the fallback when the stored master stops
    /// working, and always for sites whose master is single-use. The
    /// default redoes the normal lookup; sites override with something
    /// lighter.
    async fn fresh_master_url(&self, sel: &crate::config::ResolutionSelect) -> Option<String> {
        if !self.check_status().await.is_recordable() {
            return None;
        }
        let source = self.get_stream(sel).await?;
        source.master_url.filter(|u| u.starts_with("http"))
    }

    /// A fresh stream with its own auth token (session-bound tokens).
    /// The default redoes status check + stream lookup.
    async fn fresh_stream(&self, sel: &crate::config::ResolutionSelect) -> Option<StreamSource> {
        if !self.check_status().await.is_recordable() {
            return None;
        }
        self.get_stream(sel).await
    }

    /// The plugin's own HTTP client, type-erased, for the recorder's
    /// playlist and segment requests. CDNs that bind a playlist URL to the
    /// client that obtained it (Chaturbate) need the same TLS fingerprint,
    /// User-Agent, proxy and cookies for every later request. `None`: the
    /// recorder uses its own client.
    fn fetcher(&self) -> Option<std::sync::Arc<dyn SegmentFetcher>> {
        None
    }
}

/// Result of [`SegmentFetcher::get`].
#[derive(Debug, Clone, Default)]
pub struct FetchedBody {
    /// HTTP status, 0 when the request never completed or the body was cut
    /// off mid-transfer.
    pub status: u16,
    pub body: bytes::Bytes,
}

impl FetchedBody {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// "GET this URL with these headers" through a site plugin's HTTP client.
/// Implemented by `sm_net::HttpClient`; `sm-core` cannot name that type.
#[async_trait]
pub trait SegmentFetcher: Send + Sync {
    /// GET `url` with `headers` added to the client's own. Never fails:
    /// transport errors are reported as status 0. Pass
    /// `StreamSource::headers` here on every playlist, init and segment
    /// request.
    async fn get(&self, url: &str, headers: &[(String, String)], timeout: std::time::Duration) -> FetchedBody;
}

/// Bot-loop sleep settings (seconds), with the Python bot.py defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SiteTimings {
    pub sleep_on_private: u32,
    pub sleep_on_offline: u32,
    pub sleep_on_long_offline: u32,
    pub sleep_on_error: u32,
    pub sleep_on_rate_limit: u32,
    pub long_offline_timeout: u32,
    pub max_consecutive_errors: u32,
}

impl Default for SiteTimings {
    fn default() -> Self {
        Self {
            sleep_on_private: 5,
            sleep_on_offline: 5,
            sleep_on_long_offline: 15,
            sleep_on_error: 20,
            sleep_on_rate_limit: 180,
            long_offline_timeout: 180,
            max_consecutive_errors: 20,
        }
    }
}

/// Constructor used by the site registry.
pub type SiteFactory = fn(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin>;

/// Shared resources handed to every plugin at construction.
#[derive(Clone)]
pub struct SiteContext {
    pub config: std::sync::Arc<crate::config::SharedConfig>,
}
