//! Output side of the remuxer: one interface over the Matroska, fragmented
//! MP4 and MPEG-TS writers.
//!
//! Every writer takes video as Annex B access units and audio as raw frames
//! (the [`crate::Packet`] contract), with decode and presentation times in
//! nanoseconds, in decode order. Each one hands complete units (cluster,
//! fragment, PES) to the OS in one write, so a killed process leaves a file
//! that plays up to the last unit.

use crate::codec;
use crate::mkv::{Finished, MkvError, MkvOptions, MkvWriter};
use crate::packet::{Codec, TrackInfo, TrackKind};
use std::path::Path;

/// Container of an output file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OutputFormat {
    #[default]
    Matroska,
    /// Fragmented MP4 (playable while it grows and after a crash).
    Mp4,
    MpegTs,
}

impl OutputFormat {
    /// By file extension; `None` for an unknown one.
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "mkv" | "mka" | "webm" => Some(OutputFormat::Matroska),
            "mp4" | "m4v" | "mov" | "m4a" => Some(OutputFormat::Mp4),
            "ts" | "m2ts" | "mts" => Some(OutputFormat::MpegTs),
            _ => None,
        }
    }
}

/// A container writer. Track numbers are 1-based, in the order of the
/// tracks it was created with.
pub trait Sink: Send {
    /// One packet. `data`: Annex B for video, a raw frame for audio.
    fn write(&mut self, track: u64, dts_ns: i64, pts_ns: i64, duration_ns: Option<i64>, keyframe: bool, data: &[u8]) -> std::io::Result<()>;
    fn bytes_written(&self) -> u64;
    /// Hand buffered data to the OS.
    fn flush(&mut self) -> std::io::Result<()>;
    /// Write the index / trailer and close the file.
    fn finish(self: Box<Self>) -> Result<Finished, MkvError>;
}

impl Sink for MkvWriter {
    fn write(&mut self, track: u64, _dts_ns: i64, pts_ns: i64, duration_ns: Option<i64>, keyframe: bool, data: &[u8]) -> std::io::Result<()> {
        let codec = self.tracks().get(track.wrapping_sub(1) as usize).map(|t| t.codec).unwrap_or(Codec::Unknown);
        match codec {
            Codec::H264 | Codec::Hevc => {
                let lp = codec::annexb_to_length_prefixed(codec, data);
                if lp.is_empty() {
                    return Ok(());
                }
                MkvWriter::write(self, track, pts_ns, duration_ns, keyframe, &lp)
            }
            _ => MkvWriter::write(self, track, pts_ns, duration_ns, keyframe, data),
        }
    }

    fn bytes_written(&self) -> u64 {
        MkvWriter::bytes_written(self)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        MkvWriter::flush(self)
    }

    fn finish(self: Box<Self>) -> Result<Finished, MkvError> {
        MkvWriter::finish(*self)
    }
}

/// Create a writer of `format` for these tracks.
pub fn create(format: OutputFormat, path: &Path, tracks: &[TrackInfo], opts: &MkvOptions) -> Result<Box<dyn Sink>, MkvError> {
    Ok(match format {
        OutputFormat::Matroska => Box::new(MkvWriter::create(path, tracks, opts.clone())?),
        OutputFormat::Mp4 => Box::new(crate::fmp4mux::Fmp4Writer::create(path, tracks, opts)?),
        OutputFormat::MpegTs => Box::new(crate::tsmux::TsWriter::create(path, tracks)?),
    })
}

/// Video track parameter sets as Annex B (prepended to keyframes that do
/// not carry them, for containers without a configuration record).
pub(crate) fn parameter_sets(t: &TrackInfo) -> Vec<u8> {
    match (t.kind, &t.codec_private) {
        (TrackKind::Video, Some(p)) => codec::record_to_annexb(t.codec, p),
        _ => Vec::new(),
    }
}
