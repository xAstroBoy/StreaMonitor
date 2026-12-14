//! StreaDLNA: a DLNA/UPnP MediaServer for the StreaMonitor library.
//!
//! The crate is a server engine with two front ends that share it:
//!
//! * [`engine::Engine`] owns the configuration ([`config`]), the indexed
//!   library ([`library`], with a file watcher and live-recording tracking in
//!   [`live`] / [`streamonitor`]), the network services ([`ssdp`], [`http`],
//!   [`stream`]) and the diagnostics hub ([`metrics`]).
//! * The `strea-dlna` binary runs it behind an egui window (`gui`, the default)
//!   or without one (`--headless`).
//!
//! Pure protocol pieces live in [`didl`] (DIDL-Lite / SOAP / description XML),
//! [`mkv_meta`] (EBML header parsing: resolution, duration, VR stereo mode and
//! projection, cover art) and [`mkv_live`] (on-the-fly header patching and a
//! virtual seek index for recordings that are still being written).

//!
//! One process can run several servers ([`host`]). What a player sees when it
//! browses one is decided by [`catalog`] from the folder roles ([`roles`]).

pub mod catalog;
pub mod cluster;
pub mod config;
pub mod didl;
pub mod engine;
#[cfg(feature = "gui")]
pub mod gui;
pub mod host;
pub mod http;
pub mod library;
pub mod live;
pub mod metrics;
pub mod mkv_live;
pub mod mkv_meta;
pub mod poster;
pub mod roles;
pub mod ssdp;
pub mod stream;
pub mod streamonitor;
pub mod thumbs;
