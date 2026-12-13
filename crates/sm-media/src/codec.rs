//! Codec-level helpers shared by demuxers, the Matroska writer and the
//! decoders: Annex B / length-prefixed conversion, keyframe detection,
//! parameter sets to codec configuration records.

use crate::packet::Codec;
use crate::{h264, hevc};

/// Length-prefixed NAL units (4-byte lengths) of an Annex B access unit.
/// Access unit delimiters and filler data are dropped; everything else is
/// kept, including in-band parameter sets.
pub fn annexb_to_length_prefixed(codec: Codec, annexb: &[u8]) -> Vec<u8> {
    match codec {
        Codec::Hevc => hevc::from_annexb(annexb).data,
        _ => h264::from_annexb(annexb).data,
    }
}

/// Annex B (4-byte start codes) of a length-prefixed access unit.
pub fn length_prefixed_to_annexb(data: &[u8], len_size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 16);
    for nal in h264::split_length_prefixed(data, len_size) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(nal);
    }
    out
}

/// NAL units of an Annex B buffer (without start codes).
pub fn split_annexb(data: &[u8]) -> Vec<&[u8]> {
    h264::split_annexb(data)
}

/// Is this Annex B access unit a random access point (IDR/IRAP, or an
/// H.264 recovery point)?
pub fn is_keyframe(codec: Codec, annexb: &[u8]) -> bool {
    match codec {
        Codec::H264 => h264::scan_annexb(annexb).keyframe,
        Codec::Hevc => hevc::scan_annexb(annexb).keyframe,
        _ => true,
    }
}

/// Video configuration found in an access unit or a configuration record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoConfig {
    pub width: u32,
    pub height: u32,
    /// avcC / hvcC with 4-byte NAL lengths.
    pub record: Vec<u8>,
}

/// Configuration from the in-band parameter sets of an Annex B access
/// unit, when it carries all of them.
pub fn config_from_annexb(codec: Codec, annexb: &[u8]) -> Option<VideoConfig> {
    match codec {
        Codec::H264 => {
            let au = h264::scan_annexb(annexb);
            let info = h264::parse_sps(au.sps.first()?)?;
            Some(VideoConfig { width: info.width, height: info.height, record: h264::build_avcc(&au.sps, &au.pps)? })
        }
        Codec::Hevc => {
            let au = hevc::scan_annexb(annexb);
            let info = hevc::parse_sps(au.sps.first()?)?;
            Some(VideoConfig { width: info.width, height: info.height, record: hevc::build_hvcc(&au.vps, &au.sps, &au.pps)? })
        }
        _ => None,
    }
}

/// Width/height and NAL length size of an avcC / hvcC record.
pub fn record_info(codec: Codec, record: &[u8]) -> Option<(u32, u32, u8)> {
    match codec {
        Codec::H264 => {
            let a = h264::parse_avcc(record)?;
            let s = h264::parse_sps(a.sps.first()?)?;
            Some((s.width, s.height, a.nal_length_size))
        }
        Codec::Hevc => {
            let a = hevc::parse_hvcc(record)?;
            let s = hevc::parse_sps(a.sps.first()?)?;
            Some((s.width, s.height, a.nal_length_size))
        }
        _ => None,
    }
}

/// NAL length size of an avcC / hvcC record (4 when unreadable).
pub fn nal_length_size(codec: Codec, record: &[u8]) -> usize {
    let n = match codec {
        Codec::H264 => h264::parse_avcc(record).map(|a| a.nal_length_size),
        Codec::Hevc => hevc::parse_hvcc(record).map(|a| a.nal_length_size),
        _ => None,
    };
    n.unwrap_or(4) as usize
}

/// Parameter sets of a record as Annex B, to prepend to the first frame for
/// decoders that want them in-band.
pub fn record_to_annexb(codec: Codec, record: &[u8]) -> Vec<u8> {
    let sets: Vec<Vec<u8>> = match codec {
        Codec::H264 => h264::parse_avcc(record).map(|a| a.sps.into_iter().chain(a.pps).collect()).unwrap_or_default(),
        Codec::Hevc => hevc::parse_hvcc(record).map(|a| a.vps.into_iter().chain(a.sps).chain(a.pps).collect()).unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for s in sets {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&s);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conversions_roundtrip() {
        let annexb = [0, 0, 0, 1, 0x65, 1, 2, 3, 0, 0, 1, 0x41, 9];
        let lp = annexb_to_length_prefixed(Codec::H264, &annexb);
        assert_eq!(lp, vec![0, 0, 0, 4, 0x65, 1, 2, 3, 0, 0, 0, 2, 0x41, 9]);
        assert_eq!(length_prefixed_to_annexb(&lp, 4), vec![0, 0, 0, 1, 0x65, 1, 2, 3, 0, 0, 0, 1, 0x41, 9]);
        assert!(is_keyframe(Codec::H264, &annexb));
        assert!(!is_keyframe(Codec::H264, &[0, 0, 1, 0x41, 9]));
    }
}
