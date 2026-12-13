//! Site plugins. (net/sites agent)
use sm_core::site::{SiteFactory, SiteInfo};

/// One registered site.
pub struct SiteEntry {
    pub info: SiteInfo,
    pub factory: SiteFactory,
}

/// All sites, in UI order.
pub fn registry() -> &'static [SiteEntry] {
    &[]
}
