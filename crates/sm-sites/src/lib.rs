//! Site plugins: one module per site, each implementing
//! `sm_core::site::SitePlugin` through the shared [`base`] plumbing.

use sm_core::site::{SiteContext, SiteFactory, SiteInfo, SitePlugin};

// Per-model log lines, prefixed "[username [SLUG]]" like the C++ loggers.
// Defined before the modules so they can use them.
macro_rules! log_info {
    ($base:expr, $($arg:tt)+) => {
        tracing::info!("[{}] {}", $base.tag(), format_args!($($arg)+))
    };
}
macro_rules! log_warn {
    ($base:expr, $($arg:tt)+) => {
        tracing::warn!("[{}] {}", $base.tag(), format_args!($($arg)+))
    };
}
macro_rules! log_error {
    ($base:expr, $($arg:tt)+) => {
        tracing::error!("[{}] {}", $base.tag(), format_args!($($arg)+))
    };
}
macro_rules! log_debug {
    ($base:expr, $($arg:tt)+) => {
        tracing::debug!("[{}] {}", $base.tag(), format_args!($($arg)+))
    };
}

pub mod base;

pub mod amateurtv;
pub mod bongacams;
pub mod cam4;
pub mod camscom;
pub mod camsoda;
pub mod chaturbate;
pub mod cherrytv;
pub mod discover;
pub mod dreamcam;
pub mod fanslylive;
pub mod flirt4free;
pub mod manyvids;
pub mod myfreecams;
pub mod probe;
pub mod sexchathu;
pub mod streamate;
pub mod stripchat;
pub mod xlovecam;

pub use base::{Plugin, Site, SiteBase};

/// One registered site.
pub struct SiteEntry {
    pub info: SiteInfo,
    pub factory: SiteFactory,
}

static REGISTRY: [SiteEntry; 18] = [
    SiteEntry { info: amateurtv::AmateurTv::INFO, factory: amateurtv::AmateurTv::create },
    SiteEntry { info: bongacams::BongaCams::INFO, factory: bongacams::BongaCams::create },
    SiteEntry { info: cam4::Cam4::INFO, factory: cam4::Cam4::create },
    SiteEntry { info: camsoda::CamSoda::INFO, factory: camsoda::CamSoda::create },
    SiteEntry { info: camscom::CamsCom::INFO, factory: camscom::CamsCom::create },
    SiteEntry { info: chaturbate::Chaturbate::INFO, factory: chaturbate::Chaturbate::create },
    SiteEntry { info: cherrytv::CherryTv::INFO, factory: cherrytv::CherryTv::create },
    SiteEntry { info: dreamcam::DreamCam::INFO, factory: dreamcam::DreamCam::create },
    SiteEntry { info: dreamcam::DreamCam::INFO_VR, factory: dreamcam::DreamCam::create_vr },
    SiteEntry { info: fanslylive::FanslyLive::INFO, factory: fanslylive::FanslyLive::create },
    SiteEntry { info: flirt4free::Flirt4Free::INFO, factory: flirt4free::Flirt4Free::create },
    SiteEntry { info: manyvids::ManyVids::INFO, factory: manyvids::ManyVids::create },
    SiteEntry { info: myfreecams::MyFreeCams::INFO, factory: myfreecams::MyFreeCams::create },
    SiteEntry { info: sexchathu::SexChatHu::INFO, factory: sexchathu::SexChatHu::create },
    SiteEntry { info: streamate::StreaMate::INFO, factory: streamate::StreaMate::create },
    SiteEntry { info: stripchat::StripChat::INFO, factory: stripchat::StripChat::create },
    SiteEntry { info: stripchat::StripChat::INFO_VR, factory: stripchat::StripChat::create_vr },
    SiteEntry { info: xlovecam::XLoveCam::INFO, factory: xlovecam::XLoveCam::create },
];

/// All sites, in UI order (by name, as the C++ registry listed them).
pub fn registry() -> &'static [SiteEntry] {
    &REGISTRY
}

/// The site with this name or slug (exact first, then ignoring case).
pub fn find(site: &str) -> Option<&'static SiteEntry> {
    REGISTRY
        .iter()
        .find(|e| e.info.name == site || e.info.slug == site)
        .or_else(|| {
            REGISTRY
                .iter()
                .find(|e| e.info.name.eq_ignore_ascii_case(site) || e.info.slug.eq_ignore_ascii_case(site))
        })
}

/// Create a plugin by site name or slug.
pub fn create(site: &str, username: &str, ctx: &SiteContext) -> Option<Box<dyn SitePlugin>> {
    find(site).map(|e| (e.factory)(username, ctx))
}

/// Site names in UI order.
pub fn site_names() -> Vec<&'static str> {
    REGISTRY.iter().map(|e| e.info.name).collect()
}

pub fn slug_to_name(slug: &str) -> Option<&'static str> {
    REGISTRY.iter().find(|e| e.info.slug == slug).map(|e| e.info.name)
}

pub fn name_to_slug(name: &str) -> Option<&'static str> {
    REGISTRY.iter().find(|e| e.info.name == name).map(|e| e.info.slug)
}

pub fn has_site(site: &str) -> bool {
    REGISTRY.iter().any(|e| e.info.name == site || e.info.slug == site)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn registry_is_complete_and_unique() {
        let entries = registry();
        assert_eq!(entries.len(), 18);
        let names: HashSet<_> = entries.iter().map(|e| e.info.name).collect();
        let slugs: HashSet<_> = entries.iter().map(|e| e.info.slug).collect();
        assert_eq!(names.len(), 18);
        assert_eq!(slugs.len(), 18);
        let mut sorted = site_names();
        sorted.sort_unstable();
        assert_eq!(sorted, site_names());
    }

    #[test]
    fn lookups() {
        assert_eq!(slug_to_name("SC"), Some("StripChat"));
        assert_eq!(name_to_slug("Chaturbate"), Some("CB"));
        assert!(has_site("SCVR") && has_site("DreamCamVR") && !has_site("nope"));
        assert_eq!(find("chaturbate").map(|e| e.info.slug), Some("CB"));
        let cb = find("CB").expect("CB");
        assert!(!cb.info.allow_ffmpeg_network_fetch && cb.info.master_url_is_single_use);
        assert!(find("SCVR").expect("SCVR").info.is_vr);
    }

    #[test]
    fn plugins_report_their_site() {
        let ctx = SiteContext { config: Default::default() };
        for entry in registry() {
            let plugin = (entry.factory)("some_user", &ctx);
            assert_eq!(plugin.info().name, entry.info.name);
            assert_eq!(plugin.username(), "some_user");
            assert!(plugin.website_url().starts_with("https://"));
        }
    }
}
