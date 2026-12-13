//! Site lookup (port of `SiteRegistry`), over `sm_sites::registry()` or an
//! injected list.

use sm_core::control::SiteSummary;
use sm_core::site::{SiteContext, SiteFactory, SiteInfo, SitePlugin};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct SiteDef {
    pub info: SiteInfo,
    pub factory: SiteFactory,
}

/// The set of known sites. Cheap to clone.
#[derive(Clone)]
pub struct Sites {
    defs: Arc<Vec<SiteDef>>,
}

impl Sites {
    pub fn new(defs: Vec<SiteDef>) -> Self {
        Self { defs: Arc::new(defs) }
    }

    /// Every site registered in `sm-sites`, in UI order.
    pub fn from_registry() -> Self {
        Self::new(sm_sites::registry().iter().map(|e| SiteDef { info: e.info, factory: e.factory }).collect())
    }

    /// Look a site up by name or slug: exact match first, then ignoring case.
    pub fn find(&self, name_or_slug: &str) -> Option<&SiteDef> {
        self.defs
            .iter()
            .find(|d| d.info.name == name_or_slug)
            .or_else(|| self.defs.iter().find(|d| d.info.slug == name_or_slug))
            .or_else(|| {
                self.defs.iter().find(|d| {
                    d.info.name.eq_ignore_ascii_case(name_or_slug) || d.info.slug.eq_ignore_ascii_case(name_or_slug)
                })
            })
    }

    pub fn has(&self, name_or_slug: &str) -> bool {
        self.find(name_or_slug).is_some()
    }

    /// Slug for a site name or slug; the input itself when unknown.
    pub fn slug_of(&self, name_or_slug: &str) -> String {
        self.find(name_or_slug).map(|d| d.info.slug.to_owned()).unwrap_or_else(|| name_or_slug.to_owned())
    }

    pub fn create(&self, name_or_slug: &str, username: &str, ctx: &SiteContext) -> Option<(SiteInfo, Arc<dyn SitePlugin>)> {
        let def = self.find(name_or_slug)?;
        Some((def.info, Arc::from((def.factory)(username, ctx))))
    }

    pub fn names(&self) -> Vec<String> {
        self.defs.iter().map(|d| d.info.name.to_owned()).collect()
    }

    /// (name, slug) pairs for `ModelConfigStore::set_site_aliases`.
    pub fn aliases(&self) -> Vec<(String, String)> {
        self.defs.iter().map(|d| (d.info.name.to_owned(), d.info.slug.to_owned())).collect()
    }

    pub fn summaries(&self) -> Vec<SiteSummary> {
        self.defs
            .iter()
            .map(|d| SiteSummary { name: d.info.name.into(), slug: d.info.slug.into(), color: d.info.color })
            .collect()
    }
}

/// VR sites and slugs end in "VR" (`SCVR`, `StripChatVR`). They are never
/// treated as mobile and never take part in dual recording.
pub fn is_vr_slug(site_or_slug: &str) -> bool {
    site_or_slug.ends_with("VR")
}
