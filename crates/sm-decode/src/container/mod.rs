//! File demuxers producing sm-media [`Packet`]s.
//!
//! TODO-replace: sm-media is getting MKV / MP4 file readers. Until they are
//! exported these private readers cover what decoding and probing need:
//! track headers, tags, attachments, seeking (index or bisection) and
//! packet reading that survives truncated and damaged files.

pub(crate) mod mkv;
pub(crate) mod mp4;
pub(crate) mod reader;

use crate::error::{Error, Result};
use crate::params::ColorInfo;
use sm_media::{Packet, TrackInfo};
use std::path::Path;

/// One attached file (Matroska attachment, MP4 `covr`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attachment {
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub uid: u64,
    pub description: String,
}

pub(crate) fn blank_track() -> TrackInfo {
    TrackInfo {
        id: 0,
        kind: sm_media::TrackKind::Video,
        codec: sm_media::Codec::Unknown,
        timescale: 1000,
        width: None,
        height: None,
        sample_rate: None,
        channels: None,
        codec_private: None,
    }
}

impl Default for TrackExtra {
    fn default() -> Self {
        Self {
            track: blank_track(),
            codec_type: "video",
            codec_name: String::new(),
            name: String::new(),
            language: String::new(),
            default_duration_ns: None,
            display_width: None,
            display_height: None,
            stereo_mode: None,
            projection_type: None,
            rotation: 0,
            color: None,
            tags: Vec::new(),
            uid: 0,
            fps: None,
        }
    }
}

/// Per-track details beyond [`TrackInfo`].
#[derive(Debug, Clone, PartialEq)]
pub struct TrackExtra {
    pub track: TrackInfo,
    /// "video", "audio" or "subtitle".
    pub codec_type: &'static str,
    pub codec_name: String,
    pub name: String,
    pub language: String,
    pub default_duration_ns: Option<u64>,
    pub display_width: Option<u32>,
    pub display_height: Option<u32>,
    pub stereo_mode: Option<u64>,
    pub projection_type: Option<u64>,
    pub rotation: i32,
    pub color: Option<ColorInfo>,
    pub tags: Vec<(String, String)>,
    pub uid: u64,
    /// Average frame rate from the container (default duration / sample table).
    pub fps: Option<f64>,
}

/// Container-level facts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ContainerInfo {
    /// "matroska,webm", "mov,mp4,m4a,3gp,3g2,mj2", ...: ffprobe's names.
    pub format_name: String,
    /// From the header; `None` for unfinalized files.
    pub duration: Option<f64>,
    pub tags: Vec<(String, String)>,
    pub attachments: Vec<Attachment>,
    /// Every track in file order (including subtitles, which have no
    /// [`TrackInfo`] in [`Demuxer::tracks`]).
    pub extra: Vec<TrackExtra>,
    /// The file has a seek index (Cues / sample tables).
    pub indexed: bool,
}

pub(crate) trait Demuxer: Send {
    fn tracks(&self) -> &[TrackInfo];
    fn info(&self) -> &ContainerInfo;
    /// Position so that the next packets of `track` start at a keyframe at
    /// or before `pts` (track timescale) when the file allows it.
    fn seek(&mut self, track: u32, pts: i64) -> Result<()>;
    /// Next packet in file order; `None` at the end (or at a truncation).
    fn next_packet(&mut self) -> Result<Option<Packet>>;
    /// Return only this track's packets (others are skipped unread).
    fn set_filter(&mut self, track: Option<u32>);
    /// Timestamp of the earliest packet (track timescale of `track`).
    fn first_pts(&mut self, track: u32) -> Option<i64>;
    /// Highest timestamp near the end of the file, for files without a
    /// duration (seconds).
    fn scan_end_time(&mut self) -> Option<f64>;
    /// A second reader of the same file sharing the parsed headers and
    /// seek index (no re-scan), positioned at the start. Containers without
    /// support are simply reopened by the caller.
    fn duplicate(&self) -> Result<Box<dyn Demuxer>> {
        Err(Error::unsupported("duplicate"))
    }
}

pub(crate) fn open(path: &Path) -> Result<Box<dyn Demuxer>> {
    let mut head = [0u8; 12];
    let n = {
        use std::io::Read;
        let mut f = std::fs::File::open(path)?;
        let mut n = 0;
        while n < head.len() {
            match f.read(&mut head[n..])? {
                0 => break,
                k => n += k,
            }
        }
        n
    };
    if n >= 4 && head[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Ok(Box::new(mkv::MkvDemuxer::open(path)?));
    }
    if n >= 8 && matches!(&head[4..8], b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip") {
        return match mp4::Mp4Demuxer::open(path) {
            Ok(d) => Ok(Box::new(d)),
            // Fragmented MP4: sm-media reads fragments.
            Err(Error::Unsupported(_)) => Ok(Box::new(reader::SmMediaDemuxer::open(path, "mov,mp4,m4a,3gp,3g2,mj2")?)),
            Err(e) => Err(e),
        };
    }
    if n == 0 {
        return Err(Error::invalid("empty file"));
    }
    if sm_media::detect(&head[..n]) == Some(sm_media::Container::MpegTs) || head[0] == 0x47 {
        return Ok(Box::new(reader::SmMediaDemuxer::open(path, "mpegts")?));
    }
    Err(Error::unsupported("container not handled natively"))
}

/// Codec names as ffprobe prints them.
pub(crate) fn codec_name(codec: sm_media::Codec) -> &'static str {
    match codec {
        sm_media::Codec::H264 => "h264",
        sm_media::Codec::Hevc => "hevc",
        sm_media::Codec::Aac => "aac",
        sm_media::Codec::Mp3 => "mp3",
        sm_media::Codec::Opus => "opus",
        sm_media::Codec::Unknown => "",
    }
}
