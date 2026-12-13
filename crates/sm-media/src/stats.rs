//! Counted, non-fatal problems. Nothing counted here ever aborts a recording:
//! damaged input is skipped and the counter says how much.

/// One kind of problem.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Warn {
    /// Bytes skipped to find the next TS sync byte or MP4 box.
    SyncLost,
    /// TS packets with the transport error indicator.
    TransportError,
    /// TS continuity counter jumps (lost packets).
    ContinuityError,
    /// Exact duplicate TS packets dropped.
    DuplicatePacket,
    /// PSI sections with a bad CRC or length.
    BadSection,
    /// PES packets dropped (damaged, truncated, oversized).
    BadPes,
    /// Video access units without usable NAL units.
    BadAccessUnit,
    /// Audio bytes that were not a frame (ADTS, LATM, MPEG audio).
    BadAudio,
    /// MP4 / Matroska structures out of bounds or inconsistent.
    BadBox,
    /// Packets dropped by the timeline normaliser (duplicates, reordering).
    DroppedPacket,
    /// Leading video frames dropped until the first keyframe.
    PreKeyframe,
    /// Timeline jumps re-anchored (wraps, discontinuities, gaps, reconnects).
    TimelineJump,
    /// Timestamps nudged forward by at most a few ms to stay monotonic.
    ClampedTimestamp,
    /// Scrambled TS packets.
    Scrambled,
    /// Packets of a track that was not configured yet (no SPS / no header).
    Unconfigured,
    /// A panic caught inside the pipeline (a bug; the input was skipped).
    Panic,
}

pub const WARN_COUNT: usize = 16;

impl Warn {
    pub const ALL: [Warn; WARN_COUNT] = [
        Warn::SyncLost,
        Warn::TransportError,
        Warn::ContinuityError,
        Warn::DuplicatePacket,
        Warn::BadSection,
        Warn::BadPes,
        Warn::BadAccessUnit,
        Warn::BadAudio,
        Warn::BadBox,
        Warn::DroppedPacket,
        Warn::PreKeyframe,
        Warn::TimelineJump,
        Warn::ClampedTimestamp,
        Warn::Scrambled,
        Warn::Unconfigured,
        Warn::Panic,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Warn::SyncLost => "sync_lost",
            Warn::TransportError => "transport_error",
            Warn::ContinuityError => "continuity_error",
            Warn::DuplicatePacket => "duplicate_packet",
            Warn::BadSection => "bad_section",
            Warn::BadPes => "bad_pes",
            Warn::BadAccessUnit => "bad_access_unit",
            Warn::BadAudio => "bad_audio",
            Warn::BadBox => "bad_box",
            Warn::DroppedPacket => "dropped_packet",
            Warn::PreKeyframe => "pre_keyframe",
            Warn::TimelineJump => "timeline_jump",
            Warn::ClampedTimestamp => "clamped_timestamp",
            Warn::Scrambled => "scrambled",
            Warn::Unconfigured => "unconfigured",
            Warn::Panic => "panic",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Warning counters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Warnings {
    counts: [u64; WARN_COUNT],
}

impl Warnings {
    pub fn bump(&mut self, w: Warn) {
        self.add(w, 1);
    }
    pub fn add(&mut self, w: Warn, n: u64) {
        let c = &mut self.counts[w.index()];
        *c = c.saturating_add(n);
    }
    pub fn get(&self, w: Warn) -> u64 {
        self.counts[w.index()]
    }
    pub fn total(&self) -> u64 {
        self.counts.iter().fold(0u64, |a, b| a.saturating_add(*b))
    }
    pub fn merge(&mut self, other: &Warnings) {
        for w in Warn::ALL {
            self.add(w, other.get(w));
        }
    }
    /// Non-zero counters as `(name, count)`.
    pub fn nonzero(&self) -> Vec<(&'static str, u64)> {
        Warn::ALL.iter().filter(|w| self.get(**w) > 0).map(|w| (w.name(), self.get(*w))).collect()
    }
    /// `name=count` of the non-zero counters, for logs.
    pub fn summary(&self) -> String {
        let parts: Vec<String> = self.nonzero().into_iter().map(|(n, c)| format!("{n}={c}")).collect();
        if parts.is_empty() {
            "none".into()
        } else {
            parts.join(" ")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_summary() {
        let mut w = Warnings::default();
        assert_eq!(w.summary(), "none");
        w.bump(Warn::SyncLost);
        w.add(Warn::Panic, 2);
        assert_eq!(w.total(), 3);
        assert_eq!(w.summary(), "sync_lost=1 panic=2");
        let mut m = Warnings::default();
        m.merge(&w);
        assert_eq!(m, w);
        assert_eq!(Warn::ALL.len(), WARN_COUNT);
        for (i, w) in Warn::ALL.iter().enumerate() {
            assert_eq!(w.index(), i);
        }
    }
}
