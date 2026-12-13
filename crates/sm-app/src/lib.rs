//! StreaMonitor application core: the bot state machine, cross-register
//! groups and the [`BotManager`], which implements
//! [`sm_core::control::Control`] for the web server and the GUI. Also the
//! process-level pieces: logging, crash reports, self update, the
//! single-instance check and the headless console.

pub mod bot;
pub mod cli;
pub mod crash;
pub mod group;
pub mod hooks;
pub mod instance;
pub mod limits;
pub mod logging;
pub mod manager;
pub mod paths;
pub mod postproc;
pub mod preview;
pub mod rec;
pub mod sites;
pub mod timing;
pub mod updater;

pub use bot::{Bot, BotDeps, BotEvent};
pub use group::ModelGroup;
pub use logging::{init_logging, LogHub};
pub use manager::{BotManager, ManagerOptions, MoveResult};
pub use rec::{NativeRecorder, Recorder};
pub use sites::{is_vr_slug, SiteDef, Sites};
pub use timing::Timings;

#[cfg(test)]
mod tests;
