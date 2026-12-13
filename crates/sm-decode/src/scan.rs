//! Packet-level scans of a file: the checks tools used to run with
//! `ffprobe -show_entries packet=...`.

use std::path::Path;

use crate::container;
use crate::error::{guard, Result};

/// One demuxed packet, without its payload.
#[derive(Debug, Clone, PartialEq)]
pub struct PacketEntry {
    /// Stream index as [`crate::MediaProbe`] numbers it.
    pub stream: usize,
    /// Presentation time in seconds (container timestamps).
    pub time: f64,
    pub size: usize,
    pub keyframe: bool,
}

/// The first `max` packets of every track, in file order. `stream` is
/// `Some(index)` to read only that probe stream.
pub fn packets(path: &Path, max: usize, stream: Option<usize>) -> Result<Vec<PacketEntry>> {
    guard(|| {
        let mut demux = container::open(path)?;
        // Same numbering as the probe: every track entry in file order.
        let tracks: Vec<(u32, u32)> = demux.info().extra.iter().map(|e| (e.track.id, e.track.timescale.max(1))).collect();
        if let Some(i) = stream {
            let Some(&(id, _)) = tracks.get(i) else { return Ok(Vec::new()) };
            demux.set_filter(Some(id));
        }
        let mut out = Vec::new();
        // A damaged file can yield errors between good packets: tolerate a few.
        let mut errors = 0;
        while out.len() < max {
            match demux.next_packet() {
                Ok(Some(p)) => {
                    let Some(index) = tracks.iter().position(|&(id, _)| id == p.track) else { continue };
                    let ts = tracks[index].1 as f64;
                    out.push(PacketEntry { stream: index, time: p.pts as f64 / ts, size: p.data.len(), keyframe: p.keyframe });
                }
                Ok(None) => break,
                Err(_) if errors < 8 => errors += 1,
                Err(e) if out.is_empty() => return Err(e),
                Err(_) => break,
            }
        }
        Ok(out)
    })
}

/// A timestamp discontinuity found by [`find_jump`].
#[derive(Debug, Clone, PartialEq)]
pub struct TimestampJump {
    /// Index of the offending packet in the scanned list.
    pub packet: usize,
    pub stream: usize,
    /// Seconds; negative for a step backwards.
    pub gap: f64,
}

/// A step backwards or a forward gap of more than `max_gap` seconds within
/// one stream. Times are presentation times, so B-frame reordering (up to
/// `reorder` seconds behind the latest packet) is not a step backwards.
pub fn find_jump(packets: &[PacketEntry], max_gap: f64, reorder: f64) -> Option<TimestampJump> {
    let mut latest: std::collections::HashMap<usize, f64> = std::collections::HashMap::new();
    for (i, p) in packets.iter().enumerate() {
        if let Some(&prev) = latest.get(&p.stream) {
            let gap = p.time - prev;
            if gap < -reorder || gap > max_gap {
                return Some(TimestampJump { packet: i, stream: p.stream, gap });
            }
        }
        let e = latest.entry(p.stream).or_insert(p.time);
        *e = e.max(p.time);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(stream: usize, time: f64) -> PacketEntry {
        PacketEntry { stream, time, size: 1, keyframe: false }
    }

    #[test]
    fn reordering_is_not_a_jump() {
        let list = [p(0, 0.0), p(0, 0.1), p(0, 0.033), p(0, 0.067), p(1, 0.0), p(0, 0.2)];
        assert_eq!(find_jump(&list, 10.0, 0.5), None);
    }

    #[test]
    fn finds_backward_and_forward_jumps() {
        let back = [p(0, 5.0), p(0, 5.04), p(0, 1.0)];
        assert_eq!(find_jump(&back, 10.0, 0.5).map(|j| j.packet), Some(2));
        let fwd = [p(0, 0.0), p(1, 0.0), p(1, 30.0)];
        let j = find_jump(&fwd, 10.0, 0.5).unwrap();
        assert_eq!((j.packet, j.stream), (2, 1));
    }
}
