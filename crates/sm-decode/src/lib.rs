//! In-process video decoding for StreaMonitor: thumbnails, contact sheets,
//! live preview frames and media probing, with no ffmpeg.exe.
//!
//! * H.264: Cisco OpenH264, built from bundled source into the binary.
//! * HEVC: sm-hevc, a pure-Rust port of FFmpeg's decoder (feature `sm-hevc`,
//!   default, LGPL-2.1-or-later); nanocodec (feature `hevc`) as alternative.
//! * Either codec on an NVIDIA GPU through NVDEC when the driver is present
//!   (loaded at run time, nothing linked); see [`DecoderPreference`]. The
//!   default is the CPU.
//! * Containers: Matroska / WebM and progressive MP4 are read here
//!   (TODO-replace with sm-media's readers); MPEG-TS and fragmented MP4 go
//!   through sm-media; live streams come in as sm-media
//!   [`sm_media::Packet`]s.
//! * Scaling: fast_image_resize (Lanczos3 / bilinear); JPEG/WebP/PNG.
//! * Live audio: AAC to 48 kHz stereo PCM (symphonia).
//!
//! Every decoder call is panic-guarded; damaged or truncated input yields
//! errors or fewer frames, never a crash. Inputs with no native decoder
//! (VP9, AV1, ...) report [`Error::Unsupported`]: there is no ffmpeg
//! fallback.

pub mod audio;
pub mod codec;
mod container;
pub mod encode;
mod error;
/// ffmpeg reference grabs for the PSNR comparison example only (feature
/// `ffmpeg-reference`, never enabled by the applications).
#[cfg(feature = "ffmpeg-reference")]
pub mod fallback;
pub mod frame;
pub mod grab;
pub mod live;
pub mod nvdec;
pub mod params;
pub mod probe;
pub mod scan;

pub use codec::{decoder_preference, set_decoder_preference, supports, DecodeMode, DecodeStats, DecoderPreference, StreamParams, VideoDecoder};
pub use container::Attachment;
pub use error::{Error, Result};
pub use frame::{fit_width, RgbFrame, YuvFrame};
pub use grab::{grab_tiles, Accuracy, FrameGrabber};
pub use live::{first_good_frame, LiveDecoder, LiveImage, LiveOptions};
pub use params::{ColorInfo, Matrix};
pub use probe::{probe, MediaProbe, StreamProbe};

use std::path::Path;

/// One frame at `time` seconds scaled to exactly `w` x `h`, RGB24.
pub fn grab_rgb(path: &Path, time: f64, w: u32, h: u32, accuracy: Accuracy) -> Result<RgbFrame> {
    FrameGrabber::open(path)?.grab_rgb(time, w, h, accuracy)
}

/// A JPEG thumbnail `width` wide (never upscaled, even height) of the first
/// non-black keyframe at or after `time` in the file at `path`.
pub fn thumbnail_jpeg(path: &Path, time: f64, width: u32, quality: u8) -> Result<Vec<u8>> {
    let mut g = FrameGrabber::open(path)?;
    let f = g.first_good_frame(time, 7.0, 4, Accuracy::Keyframe)?;
    let (w, h) = fit_width(f.width, f.height, width);
    let rgb = f.to_rgb(w, h);
    encode::jpeg_rgb(&rgb.rgb, w, h, quality)
}
