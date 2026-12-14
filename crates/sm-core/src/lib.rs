//! StreaMonitor core: shared types, config and the cross-crate contracts
//! (site plugin trait, recorder request/events). Every other crate builds
//! against the definitions here, so change them with care.

pub mod approvals;
pub mod batch;
pub mod config;
pub mod control;
pub mod site;
pub mod recorder;
pub mod types;

pub use types::*;
