//! Shared packet and track types: the contract between demuxers, the Matroska
//! writer and the decoders. Extend additively only.

use bytes::Bytes;

/// Codec of an elementary stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    H264,
    Hevc,
    Aac,
    Mp3,
    Opus,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrackKind {
    Video,
    Audio,
}

/// Static description of one elementary stream.
#[derive(Debug, Clone, PartialEq)]
pub struct TrackInfo {
    /// Stable id within one demuxer session (TS PID or MP4 track id).
    pub id: u32,
    pub kind: TrackKind,
    pub codec: Codec,
    /// Ticks per second of `Packet::pts`/`dts` for this track.
    pub timescale: u32,
    /// Video only.
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Audio only.
    pub sample_rate: Option<u32>,
    pub channels: Option<u8>,
    /// Codec configuration in Matroska CodecPrivate form:
    /// avcC for H.264, hvcC for HEVC, AudioSpecificConfig for AAC.
    pub codec_private: Option<Bytes>,
}

/// One access unit (a video frame or an audio frame/group).
#[derive(Debug, Clone, PartialEq)]
pub struct Packet {
    pub track: u32,
    /// Presentation timestamp in the track's timescale, already unwrapped
    /// (monotonic up to B-frame reordering) by the demuxer.
    pub pts: i64,
    /// Decode timestamp, same timescale. Equal to `pts` when the stream has none.
    pub dts: i64,
    /// Duration in the track timescale when known.
    pub duration: Option<i64>,
    /// Video: IDR / IRAP access unit. Audio: always true.
    pub keyframe: bool,
    /// The input had a discontinuity right before this packet (TS discontinuity
    /// indicator, timestamp jump, lost data). Writers re-anchor timestamps here.
    pub discontinuity: bool,
    /// Payload. Video: Annex B (start codes). Audio: raw frames without ADTS headers.
    pub data: Bytes,
}
