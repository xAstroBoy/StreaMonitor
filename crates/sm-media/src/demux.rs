//! Streaming demuxer interface and container detection.

use crate::packet::{Codec, Packet, TrackInfo, TrackKind};
use crate::stats::Warnings;

/// Output of a streaming demuxer.
#[derive(Debug, Clone, PartialEq)]
pub enum DemuxEvent {
    /// The elementary streams the demuxer will deliver (from the PMT or the
    /// init segment), before their configuration is known. Writers wait for
    /// these to become configured tracks before writing a header.
    Streams(Vec<StreamDecl>),
    /// A track became configured or its configuration changed (new SPS,
    /// new AAC config, new init segment). Always the full set.
    Tracks(Vec<TrackInfo>),
    Packet(Packet),
}

/// A declared elementary stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamDecl {
    pub id: u32,
    pub kind: TrackKind,
    pub codec: Codec,
}

/// A demuxer fed with arbitrary chunks of a byte stream. Never panics and
/// never fails: damaged input is skipped and counted in [`Demuxer::warnings`].
pub trait Demuxer: Send {
    fn push(&mut self, data: &[u8], out: &mut Vec<DemuxEvent>);
    /// End of input: emit what is still buffered.
    fn flush(&mut self, out: &mut Vec<DemuxEvent>);
    fn warnings(&self) -> &Warnings;
    /// Streams found that this crate cannot carry (codec name per stream).
    fn unsupported(&self) -> Vec<String> {
        Vec::new()
    }
}

/// Container of a byte stream, from its first bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    MpegTs,
    Mp4,
    Matroska,
}

/// Guess the container. `None` when more bytes are needed or the data is
/// not recognised (callers give up after a few hundred KB).
pub fn detect(data: &[u8]) -> Option<Container> {
    if data.len() >= 4 && data[..4] == [0x1a, 0x45, 0xdf, 0xa3] {
        return Some(Container::Matroska);
    }
    if data.len() >= 8 {
        let t = &data[4..8];
        if matches!(t, b"ftyp" | b"styp" | b"moov" | b"moof" | b"sidx" | b"free" | b"mdat" | b"prft" | b"emsg") {
            return Some(Container::Mp4);
        }
    }
    // three sync bytes 188 apart, anywhere in the first packet
    for start in 0..188.min(data.len()) {
        if data[start] != 0x47 {
            continue;
        }
        let hits = (0..4).take_while(|i| data.get(start + i * 188) == Some(&0x47)).count();
        let available = (data.len() - start).div_ceil(188).min(4);
        if hits >= 3 || (hits == available && hits >= 2 && data.len() - start < 4 * 188) {
            return Some(Container::MpegTs);
        }
    }
    None
}

/// A demuxer for a detected streaming container (TS or fragmented MP4).
pub fn for_container(c: Container) -> Option<Box<dyn Demuxer>> {
    match c {
        Container::MpegTs => Some(Box::new(crate::ts::TsDemuxer::new())),
        Container::Mp4 => Some(Box::new(crate::mp4::Fmp4Demuxer::new())),
        Container::Matroska => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects() {
        let mut ts = vec![0u8; 188 * 3];
        ts[0] = 0x47;
        ts[188] = 0x47;
        ts[376] = 0x47;
        assert_eq!(detect(&ts), Some(Container::MpegTs));
        assert_eq!(detect(b"\0\0\0\x18ftypiso6"), Some(Container::Mp4));
        assert_eq!(detect(&[0x1a, 0x45, 0xdf, 0xa3, 1]), Some(Container::Matroska));
        assert_eq!(detect(b"#EXTM3U\n"), None);
    }
}
