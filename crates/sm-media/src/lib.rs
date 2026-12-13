//! Pure-Rust media containers for StreaMonitor.
//!
//! * Streaming demuxers: [`ts::TsDemuxer`] (MPEG-TS) and
//!   [`mp4::Fmp4Demuxer`] (fragmented MP4 / CMAF), behind [`Demuxer`].
//! * [`mkv::MkvWriter`]: crash-safe Matroska writer with resume-append and
//!   [`mkv::repair`].
//! * [`timeline::Normaliser`]: monotonic timestamps across wraps, jumps,
//!   gaps, duplicates and reconnects, A/V sync kept.
//! * [`remux::Remuxer`]: the recording pipeline (bytes in, one `.mkv`,
//!   fragmented `.mp4` or `.ts` out; [`sink`]).
//! * [`file::remux_files`]: file to file remux, timestamp repair and joins.
//! * [`reader`]: readers for finished or growing `.mkv` / `.mp4` / `.ts`
//!   files (thumbnails, decoders).
//! * [`codec`], [`h264`], [`hevc`], [`aac`]: SPS parsing (size), keyframe
//!   detection, Annex B / length-prefixed conversion, avcC / hvcC records.
//!
//! Packet and track types live in [`packet`] and are the contract with the
//! decoders in `sm-decode`: change them only additively.

#![forbid(unsafe_code)]

pub mod aac;
pub mod bits;
pub mod codec;
pub mod demux;
pub mod ebml;
pub mod file;
pub mod fmp4mux;
pub mod h264;
pub mod hevc;
pub mod mkv;
pub mod mp4;
pub mod mpa;
pub mod packet;
pub mod reader;
pub mod remux;
pub mod sink;
pub mod stats;
pub mod timeline;
pub mod ts;
pub mod tsmux;

#[cfg(test)]
mod testutil;

pub use demux::{detect, Container, DemuxEvent, Demuxer, StreamDecl};
pub use file::{mux_av, remux_files, FileOptions, FileReport};
pub use mkv::{is_unfinished, repair, Finished, MkvError, MkvOptions, MkvWriter};
pub use sink::{OutputFormat, Sink};
pub use packet::{Codec, Packet, TrackInfo, TrackKind};
pub use reader::{open as open_file, MediaReader};
pub use remux::{RemuxError, RemuxOptions, RemuxStats, Remuxer};
pub use stats::{Warn, Warnings};
