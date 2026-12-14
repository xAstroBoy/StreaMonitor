//! Timestamp normaliser and interleaver.
//!
//! Input: per-track decode/presentation times in ns, already unwrapped by
//! the demuxer, in each track's own order. Output: per track strictly
//! increasing decode times, B-frame composition offsets kept, and every
//! track mapped through the same offset (A/V sync preserved).
//!
//! Timeline changes (reconnects, encoder restarts, discontinuity flags,
//! gaps) start a new *epoch*: the first track to see the jump defines the
//! new offset so the new timeline continues right after the furthest
//! track; the other tracks switch to the epoch when their own timestamps
//! are closer to the new timeline than to the old one. Within an epoch all
//! tracks share one offset, so their relative timing is exactly the
//! source's. Duplicated or reordered packets (a resent segment) are
//! dropped.

use crate::stats::{Warn, Warnings};
use std::collections::VecDeque;

pub const MS: i64 = 1_000_000;
pub const SEC: i64 = 1_000_000_000;

#[derive(Debug, Clone, Copy)]
pub struct NormConfig {
    /// A forward jump larger than this starts a new epoch (gap closed).
    pub max_gap: i64,
    /// A backward step up to this is a duplicate (dropped); larger is a new
    /// timeline.
    pub max_back: i64,
    /// Video packets landing at most this far before the previous one are
    /// moved forward instead of dropped (dropping video breaks decoding).
    pub max_clamp: i64,
    /// Smallest step between two packets of a track after clamping.
    pub min_step: i64,
    /// Keep presentation offsets below the decode time (inputs whose decode
    /// times are synthesised, e.g. Matroska, which stores only PTS).
    pub negative_cto: bool,
}

impl Default for NormConfig {
    fn default() -> Self {
        NormConfig { max_gap: 2 * SEC, max_back: 10 * SEC, max_clamp: 500 * MS, min_step: MS, negative_cto: false }
    }
}

impl NormConfig {
    /// For finished files: keep gaps up to 10 s, treat every backward step
    /// as a new timeline (nothing is dropped as a duplicate).
    pub fn for_files() -> Self {
        NormConfig { max_gap: 10 * SEC, max_back: 0, max_clamp: 500 * MS, min_step: 1000, negative_cto: true }
    }
}

#[derive(Debug, Clone, Copy)]
struct Epoch {
    offset: i64,
    new_start: i64,
}

#[derive(Debug, Clone, Default)]
struct Track {
    epoch: usize,
    last_in: Option<i64>,
    last_out: i64,
    dur: i64,
    video: bool,
}

/// Result for one packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mapped {
    pub dts: i64,
    pub pts: i64,
    /// How far this packet was moved off its epoch mapping (clamping).
    pub adjust: i64,
}

#[derive(Debug, Clone)]
pub struct Normaliser {
    cfg: NormConfig,
    epochs: Vec<Epoch>,
    tracks: Vec<Track>,
    floor: i64,
    pub max_adjust: i64,
}

impl Normaliser {
    /// `first_in` (ns) is mapped to `base` (ns).
    pub fn new(cfg: NormConfig, base: i64, first_in: i64) -> Self {
        Normaliser { cfg, epochs: vec![Epoch { offset: base - first_in, new_start: first_in }], tracks: Vec::new(), floor: base, max_adjust: 0 }
    }

    pub fn add_track(&mut self, video: bool) -> usize {
        self.tracks.push(Track { epoch: self.epochs.len() - 1, video, ..Default::default() });
        self.tracks.len() - 1
    }

    /// Map one packet of track `t`. `None`: drop it.
    pub fn map(&mut self, t: usize, dts: i64, pts: i64, duration: Option<i64>, disc: bool, w: &mut Warnings) -> Option<Mapped> {
        let cfg = self.cfg;
        let latest = self.epochs.len() - 1;
        let tr = self.tracks.get(t)?.clone();
        let mut epoch = tr.epoch;
        let mut adopted = false;
        if let Some(last_in) = tr.last_in {
            if epoch < latest {
                let e = self.epochs[latest];
                let expected = last_in + tr.dur;
                if disc || (dts - e.new_start).abs() < (dts - expected).abs() {
                    epoch = latest;
                    adopted = true;
                }
            }
            if !adopted {
                let delta = dts - last_in;
                let gap = cfg.max_gap.max(4 * tr.dur);
                if !disc && delta <= 0 && delta >= -cfg.max_back {
                    w.bump(Warn::DroppedPacket);
                    return None;
                }
                // A forward step that lands where another track of the same
                // epoch already is: the timeline did not change, this track
                // only has a hole (a lost segment whose audio is a few
                // samples longer than its video trips the jump detection
                // for one track and not for the other). A new epoch here
                // would be this track's alone and shift it against the
                // others for the rest of the file.
                let here = dts + self.epochs[epoch].offset;
                let same_timeline = delta > 0
                    && self.tracks.iter().enumerate().any(|(i, k)| i != t && k.epoch == epoch && k.last_in.is_some() && here <= k.last_out + k.dur + cfg.max_gap && k.last_out > tr.last_out);
                if !same_timeline && (disc || delta > gap || delta < -cfg.max_back) {
                    // new timeline: continue right after the furthest track
                    let resume = self.tracks.iter().filter(|k| k.last_in.is_some()).map(|k| k.last_out + k.dur.max(cfg.min_step)).max().unwrap_or(self.floor);
                    self.epochs.push(Epoch { offset: resume - dts, new_start: dts });
                    epoch = self.epochs.len() - 1;
                    w.bump(Warn::TimelineJump);
                }
            }
        } else {
            epoch = latest;
        }
        let offset = self.epochs[epoch].offset;
        let mut out = dts + offset;
        let mut adjust = 0;
        let started = tr.last_in.is_some();
        let floor = if started { tr.last_out + cfg.min_step } else { self.floor };
        if out < floor {
            let behind = floor - out;
            if tr.video && behind <= cfg.max_clamp {
                adjust = behind;
                out = floor;
                w.bump(Warn::ClampedTimestamp);
            } else if !started && behind <= cfg.max_clamp {
                adjust = behind;
                out = floor;
                w.bump(Warn::ClampedTimestamp);
            } else {
                w.bump(Warn::DroppedPacket);
                // keep the epoch decision so the next packets follow it
                if let Some(k) = self.tracks.get_mut(t) {
                    k.epoch = epoch;
                }
                return None;
            }
        }
        // Audio has no reordering; video reordering beyond 1 s is damage.
        let low = if cfg.negative_cto { -SEC } else { 0 };
        let mut cto = if tr.video { (pts - dts).clamp(low, SEC) } else { 0 };
        if cfg.negative_cto && tr.video {
            // synthesised decode times: a clamp moves the decode time only,
            // the presentation time stays (reordered frames keep their order)
            cto = (cto - adjust).max(low);
        }
        let k = self.tracks.get_mut(t)?;
        let step = tr.last_in.map(|l| dts - l).filter(|d| *d > 0 && *d <= cfg.max_gap);
        k.dur = duration.filter(|d| *d > 0 && *d <= cfg.max_gap).or(step).unwrap_or(k.dur);
        k.epoch = epoch;
        k.last_in = Some(dts);
        k.last_out = out;
        self.max_adjust = self.max_adjust.max(adjust);
        Some(Mapped { dts: out, pts: out + cto, adjust })
    }

    /// Output end of the timeline (last decode time + duration, max over tracks).
    pub fn end(&self) -> i64 {
        self.tracks.iter().map(|k| k.last_out + k.dur).max().unwrap_or(self.floor)
    }

    pub fn epochs(&self) -> usize {
        self.epochs.len()
    }
}

/// One packet waiting in the interleaver.
#[derive(Debug, Clone)]
pub struct Queued<T> {
    pub track: usize,
    pub dts: i64,
    pub item: T,
}

/// Orders packets of several tracks by decode time. A packet leaves when
/// every active track has something queued (nothing earlier can follow),
/// or when it is older than `max_delay`.
pub struct Interleaver<T> {
    queues: Vec<VecDeque<Queued<T>>>,
    last_seen: Vec<Option<i64>>,
    max_delay: i64,
    idle: i64,
}

impl<T> Interleaver<T> {
    pub fn new(tracks: usize, max_delay: i64) -> Self {
        Interleaver { queues: (0..tracks).map(|_| VecDeque::new()).collect(), last_seen: vec![None; tracks], max_delay, idle: max_delay }
    }

    pub fn push(&mut self, track: usize, dts: i64, item: T) {
        if let Some(q) = self.queues.get_mut(track) {
            q.push_back(Queued { track, dts, item });
            self.last_seen[track] = Some(dts);
        }
    }

    fn newest(&self) -> Option<i64> {
        self.last_seen.iter().flatten().copied().max()
    }

    /// Next packet that may be written, if any.
    pub fn pop(&mut self, draining: bool) -> Option<Queued<T>> {
        let newest = self.newest()?;
        let (best, best_dts) = self.queues.iter().enumerate().filter_map(|(i, q)| q.front().map(|p| (i, p.dts))).min_by_key(|(_, d)| *d)?;
        let ready = draining
            || newest - best_dts >= self.max_delay
            || self.queues.iter().enumerate().all(|(i, q)| {
                !q.is_empty()
                    || match self.last_seen[i] {
                        None => false,
                        // a track that stopped delivering does not hold the others back
                        Some(s) => newest - s >= self.idle,
                    }
            });
        if !ready {
            return None;
        }
        self.queues[best].pop_front()
    }

    pub fn len(&self) -> usize {
        self.queues.iter().map(|q| q.len()).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(n: &mut Normaliser, w: &mut Warnings, t: usize, dts: i64) -> Option<i64> {
        n.map(t, dts, dts, None, false, w).map(|m| m.dts)
    }

    #[test]
    fn continuous_stream_is_shifted_only() {
        let mut w = Warnings::default();
        let mut n = Normaliser::new(NormConfig::default(), 0, 10 * SEC);
        let v = n.add_track(true);
        let a = n.add_track(false);
        for i in 0..100 {
            assert_eq!(feed(&mut n, &mut w, v, 10 * SEC + i * 33 * MS), Some(i * 33 * MS));
            assert_eq!(feed(&mut n, &mut w, a, 10 * SEC + i * 21 * MS), Some(i * 21 * MS));
        }
        assert_eq!(w.total(), 0);
    }

    #[test]
    fn reconnect_jump_keeps_sync_and_monotonic() {
        let mut w = Warnings::default();
        let mut n = Normaliser::new(NormConfig::default(), 0, 0);
        let v = n.add_track(true);
        let a = n.add_track(false);
        let mut vout = vec![];
        let mut aout = vec![];
        for i in 0..90 {
            vout.push(feed(&mut n, &mut w, v, i * 33 * MS).unwrap());
            if i % 2 == 0 {
                aout.push(feed(&mut n, &mut w, a, i * 33 * MS + 5 * MS).unwrap());
            }
        }
        // new source: timeline 500 s later, audio 20 ms ahead of video
        let base = 500 * SEC;
        let v0 = feed(&mut n, &mut w, v, base).unwrap();
        let a0 = feed(&mut n, &mut w, a, base - 20 * MS);
        for i in 1..30 {
            feed(&mut n, &mut w, v, base + i * 33 * MS).unwrap();
            feed(&mut n, &mut w, a, base - 20 * MS + i * 21 * MS);
        }
        assert!(v0 > *vout.last().unwrap());
        assert_eq!(w.get(Warn::TimelineJump), 1);
        // audio either landed exactly 20 ms before video or was dropped (overlap)
        if let Some(a0) = a0 {
            assert_eq!(v0 - a0, 20 * MS);
            assert!(a0 > *aout.last().unwrap());
        }
    }

    /// A lost 1 s segment, delivered a whole segment per track (fMP4):
    /// video continues with a hole, and audio, whose demuxer flags the
    /// step because its frames do not end on the segment boundary, must
    /// stay on the same timeline instead of starting one of its own.
    #[test]
    fn one_track_flagging_a_lost_segment_keeps_sync() {
        let mut w = Warnings::default();
        let mut n = Normaliser::new(NormConfig::default(), 0, 0);
        let v = n.add_track(true);
        let a = n.add_track(false);
        for seg in [0i64, 1, 3, 4] {
            for i in 0..30 {
                let dts = seg * SEC + i * 33 * MS;
                assert_eq!(n.map(v, dts, dts, Some(33 * MS), false, &mut w).map(|m| m.dts), Some(dts));
            }
            for i in 0..47 {
                let dts = seg * SEC + 3 * MS + i * 21 * MS;
                // the first audio packet after the hole carries the flag
                let m = n.map(a, dts, dts, Some(21 * MS), seg == 3 && i == 0, &mut w);
                assert_eq!(m.map(|m| m.dts), Some(dts), "audio keeps the shared offset");
            }
        }
        assert_eq!(w.get(Warn::TimelineJump), 0);
        assert_eq!(n.epochs(), 1);
    }

    #[test]
    fn duplicates_dropped_wrap_like_backjump_reanchored() {
        let mut w = Warnings::default();
        let mut n = Normaliser::new(NormConfig::default(), 0, 0);
        let v = n.add_track(true);
        for i in 0..100 {
            feed(&mut n, &mut w, v, i * 40 * MS).unwrap();
        }
        // a resent segment: 2 s back
        for i in 50..100 {
            assert_eq!(feed(&mut n, &mut w, v, i * 40 * MS), None);
        }
        let last = feed(&mut n, &mut w, v, 100 * 40 * MS).unwrap();
        assert_eq!(last, 4 * SEC);
        // encoder restart at 0 with a discontinuity flag
        let r = n.map(v, 0, 0, None, true, &mut w).unwrap().dts;
        assert!(r > last && r <= last + 50 * MS);
        // a large backward step without a flag is a new timeline too
        let r2 = feed(&mut n, &mut w, v, 40 * MS).unwrap();
        let r3 = feed(&mut n, &mut w, v, -100 * SEC).unwrap();
        assert!(r2 > r && r3 > r2);
    }

    #[test]
    fn interleaves_by_dts() {
        let mut il = Interleaver::new(2, 10 * SEC);
        for i in 0..10 {
            il.push(0, i * 100, i);
        }
        assert!(il.pop(false).is_none()); // audio not seen yet
        for i in 0..10 {
            il.push(1, i * 100 + 50, 100 + i);
        }
        let mut order = vec![];
        while let Some(p) = il.pop(false) {
            order.push(p.dts);
        }
        while let Some(p) = il.pop(true) {
            order.push(p.dts);
        }
        assert!(order.windows(2).all(|w| w[0] <= w[1]));
        assert_eq!(order.len(), 20);
    }
}
