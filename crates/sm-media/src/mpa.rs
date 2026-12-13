//! MPEG-1/2/2.5 audio (MP2/MP3) frame headers.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MpaHeader {
    /// 1, 2 or 3.
    pub layer: u8,
    pub sample_rate: u32,
    pub channels: u8,
    pub frame_len: usize,
    pub samples: u32,
}

const BITRATES_V1: [[u16; 15]; 3] = [
    [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448],
    [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384],
    [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320],
];
const BITRATES_V2: [[u16; 15]; 3] = [
    [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];

/// Parse the 4-byte header at the start of `d`. Free-format frames are not
/// supported.
pub fn parse_header(d: &[u8]) -> Option<MpaHeader> {
    if d.len() < 4 || d[0] != 0xff || d[1] & 0xe0 != 0xe0 {
        return None;
    }
    let version = (d[1] >> 3) & 3; // 0: 2.5, 1: reserved, 2: v2, 3: v1
    let layer_bits = (d[1] >> 1) & 3;
    if version == 1 || layer_bits == 0 {
        return None;
    }
    let layer = 4 - layer_bits; // 3 -> L1, 2 -> L2, 1 -> L3
    let br_idx = (d[2] >> 4) as usize;
    let sr_idx = ((d[2] >> 2) & 3) as usize;
    if br_idx == 0 || br_idx == 15 || sr_idx == 3 {
        return None;
    }
    let padding = ((d[2] >> 1) & 1) as usize;
    let channels = if d[3] >> 6 == 3 { 1 } else { 2 };
    let base = [44100u32, 48000, 32000][sr_idx];
    let sample_rate = match version {
        3 => base,
        2 => base / 2,
        _ => base / 4,
    };
    let kbps = if version == 3 { BITRATES_V1[layer as usize - 1][br_idx] } else { BITRATES_V2[layer as usize - 1][br_idx] } as usize;
    let br = kbps * 1000;
    let sr = sample_rate as usize;
    let (frame_len, samples) = match layer {
        1 => ((12 * br / sr + padding) * 4, 384),
        2 => (144 * br / sr + padding, 1152),
        _ if version == 3 => (144 * br / sr + padding, 1152),
        _ => (72 * br / sr + padding, 576),
    };
    if frame_len < 4 {
        return None;
    }
    Some(MpaHeader { layer, sample_rate, channels, frame_len, samples })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mp3_header() {
        // MPEG-1 L3 128 kbps 44.1 kHz stereo
        let h = parse_header(&[0xff, 0xfb, 0x90, 0x00]).unwrap();
        assert_eq!((h.layer, h.sample_rate, h.channels, h.frame_len, h.samples), (3, 44100, 2, 417, 1152));
        assert!(parse_header(&[0xff, 0xfb, 0xf0, 0x00]).is_none());
        for n in 0..64u8 {
            let _ = parse_header(&[0xff, n.wrapping_mul(7), n, n]);
        }
    }
}
