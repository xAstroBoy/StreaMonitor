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
    /// Site API hint that the broadcaster uses a phone. Only a trigger for
    /// cross-register dual recording, never used for output folders.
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
}

/// Constructor used by the site registry.
pub type SiteFactory = fn(username: &str, ctx: &SiteContext) -> Box<dyn SitePlugin>;

/// Shared resources handed to every plugin at construction.
#[derive(Clone)]
pub struct SiteContext {
    pub config: std::sync::Arc<crate::config::SharedConfig>,
}
