//! Pure recorder decisions: chunk limits, stall detection, speed tracking
//! and orientation tracking. No I/O, every clock value is passed in, so
//! all of it is unit-tested.

use sm_core::config::{AppConfig, RecorderTuning};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

// ── Chunking ────────────────────────────────────────────────────────

/// When a recording must be cut into a new file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkPolicy {
    Continuous,
    BySize { max_bytes: u64 },
    ByDuration { max: Duration },
}

impl ChunkPolicy {
    /// `recording_mode`: 0 continuous, 1 by size, 2 by duration. Limits are
    /// clamped like the C++ config loader (50..10000 MB, 1..1440 min).
    /// In continuous mode the legacy `segment_time` setting (seconds, 0 =
    /// off) still splits by duration, as in the Python version.
    pub fn from_config(cfg: &AppConfig) -> Self {
        match cfg.recording_mode {
            1 => Self::BySize { max_bytes: cfg.chunk_size_mb.clamp(50, 10_000) as u64 * 1024 * 1024 },
            2 => Self::ByDuration { max: Duration::from_secs(cfg.chunk_duration_min.clamp(1, 1440) as u64 * 60) },
            _ if cfg.segment_time > 0 => Self::ByDuration { max: Duration::from_secs(cfg.segment_time.clamp(10, 86_400) as u64) },
            _ => Self::Continuous,
        }
    }

    pub fn reached(&self, bytes_written: u64, elapsed: Duration) -> bool {
        match *self {
            Self::Continuous => false,
            Self::BySize { max_bytes } => bytes_written >= max_bytes,
            Self::ByDuration { max } => elapsed >= max,
        }
    }
}

// ── Speed ───────────────────────────────────────────────────────────

/// Rolling rates over a short window: bytes per second on disk and media
/// seconds per wall second (1.0 = realtime).
#[derive(Debug)]
pub struct SpeedTracker {
    window: Duration,
    samples: VecDeque<(Instant, u64, i64)>,
}

impl SpeedTracker {
    pub fn new(window: Duration) -> Self {
        Self { window, samples: VecDeque::new() }
    }

    pub fn sample(&mut self, now: Instant, bytes: u64, media_us: i64) {
        self.samples.push_back((now, bytes, media_us));
        while let Some(&(t, _, _)) = self.samples.front() {
            if now.duration_since(t) > self.window && self.samples.len() > 2 {
                self.samples.pop_front();
            } else {
                break;
            }
        }
    }

    fn span(&self) -> Option<(f64, u64, i64)> {
        let (t0, b0, m0) = *self.samples.front()?;
        let (t1, b1, m1) = *self.samples.back()?;
        let dt = t1.duration_since(t0).as_secs_f64();
        (dt >= 0.5).then(|| (dt, b1.saturating_sub(b0), m1 - m0))
    }

    pub fn bytes_per_sec(&self) -> f64 {
        self.span().map(|(dt, b, _)| b as f64 / dt).unwrap_or(0.0)
    }

    /// Media time written per wall second. `None` until the window has data.
    pub fn realtime_ratio(&self) -> Option<f64> {
        self.span().map(|(dt, _, m)| m as f64 / 1_000_000.0 / dt)
    }
}

// ── Stalls ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stall {
    /// No segment reached the muxer for `suspect_stall_sec`.
    NoData,
    /// Data keeps arriving but the output timestamp is frozen for
    /// `stall_same_time_sec`.
    Frozen,
    /// Output advanced slower than `speed_low_threshold` x realtime for
    /// `speed_low_sustain_sec`.
    LowSpeed,
}

#[derive(Debug)]
pub struct StallDetector {
    started: Instant,
    last_feed: Instant,
    last_advance: Instant,
    last_media_us: i64,
    low_since: Option<Instant>,
}

impl StallDetector {
    pub fn new(now: Instant) -> Self {
        Self { started: now, last_feed: now, last_advance: now, last_media_us: -1, low_since: None }
    }

    /// A segment was handed to the muxer.
    pub fn on_feed(&mut self, now: Instant) {
        self.last_feed = now;
    }

    /// Muxer progress report. `realtime_ratio` comes from [`SpeedTracker`].
    pub fn on_progress(&mut self, now: Instant, media_us: i64, realtime_ratio: Option<f64>, t: &RecorderTuning) {
        if media_us > self.last_media_us {
            self.last_media_us = media_us;
            self.last_advance = now;
        }
        match realtime_ratio {
            Some(r) if r < t.speed_low_threshold as f64 => {
                self.low_since.get_or_insert(now);
            }
            _ => self.low_since = None,
        }
    }

    pub fn check(&self, now: Instant, t: &RecorderTuning) -> Option<Stall> {
        let secs = |v: i32| Duration::from_secs(v.max(1) as u64);
        if now.duration_since(self.started) <= secs(t.startup_grace_sec) {
            return None;
        }
        if now.duration_since(self.last_feed) > secs(t.suspect_stall_sec) {
            return Some(Stall::NoData);
        }
        if now.duration_since(self.last_advance) > secs(t.stall_same_time_sec) {
            return Some(Stall::Frozen);
        }
        match self.low_since {
            Some(since) if now.duration_since(since) > secs(t.speed_low_sustain_sec) => Some(Stall::LowSpeed),
            _ => None,
        }
    }
}

/// Seconds to wait before restart number `restart` (1-based): 3, 5, 7, 9, 10...
pub fn restart_backoff(restart: u32) -> Duration {
    Duration::from_secs((1 + restart as u64 * 2).min(10))
}

/// Seconds to wait before reconnect attempt `attempt` (0-based) while the
/// output file is kept open: 1, 2, 3, 5, 8, 10, 10...
pub fn reconnect_delay(attempt: u32) -> Duration {
    const STEPS: [u64; 6] = [1, 2, 3, 5, 8, 10];
    Duration::from_secs(STEPS[(attempt as usize).min(STEPS.len() - 1)])
}

/// Bounded set of recently seen ids (segment URLs, content hashes): the
/// oldest entry is forgotten first.
#[derive(Debug)]
pub struct Recent {
    order: VecDeque<u64>,
    set: std::collections::HashSet<u64>,
    capacity: usize,
}

impl Recent {
    pub fn new(capacity: usize) -> Self {
        Self { order: VecDeque::new(), set: Default::default(), capacity: capacity.max(1) }
    }

    pub fn contains(&self, id: u64) -> bool {
        self.set.contains(&id)
    }

    pub fn insert(&mut self, id: u64) {
        if !self.set.insert(id) {
            return;
        }
        self.order.push_back(id);
        while self.order.len() > self.capacity {
            if let Some(old) = self.order.pop_front() {
                self.set.remove(&old);
            }
        }
    }
}

// ── Orientation ─────────────────────────────────────────────────────

/// Portrait = clearly taller than wide (w/h < 0.85); tiny sizes are codec
/// placeholders and never count.
pub fn is_portrait(w: u32, h: u32) -> bool {
    if w <= 100 || h <= 100 || h <= w {
        return false;
    }
    (w as f32 / h as f32) < 0.85
}

/// Orientation announced by a master playlist: `Some` only when every sized
/// variant agrees (a mixed master must never trigger a split).
pub fn master_orientation(sizes: impl IntoIterator<Item = (u32, u32)>) -> Option<bool> {
    let (mut sized, mut portrait) = (0u32, 0u32);
    for (w, h) in sizes {
        if w == 0 || h == 0 {
            continue;
        }
        sized += 1;
        portrait += is_portrait(w, h) as u32;
    }
    match (sized, portrait) {
        (0, _) => None,
        (s, p) if p == s => Some(true),
        (_, 0) => Some(false),
        _ => None,
    }
}

/// Decides when a master/stream orientation disagreement means the
/// broadcaster switched camera (phone <-> PC) and the file must be split.
///
/// It only fires after the master agreed with the stream at least once,
/// so a master that never matches cannot cause a split loop.
#[derive(Debug)]
pub struct OrientationWatch {
    stream_portrait: bool,
    agreed_once: bool,
    mismatch_since: Option<Instant>,
    hold: Duration,
}

impl OrientationWatch {
    pub fn new(stream_portrait: bool) -> Self {
        Self { stream_portrait, agreed_once: false, mismatch_since: None, hold: Duration::from_secs(8) }
    }

    /// Returns true when the recording should be split now.
    pub fn observe(&mut self, master: Option<bool>, now: Instant) -> bool {
        match master {
            Some(m) if m == self.stream_portrait => {
                self.agreed_once = true;
                self.mismatch_since = None;
                false
            }
            Some(_) if self.agreed_once => {
                let since = *self.mismatch_since.get_or_insert(now);
                now.duration_since(since) >= self.hold
            }
            _ => {
                self.mismatch_since = None;
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn secs(s: u64) -> Duration {
        Duration::from_secs(s)
    }

    #[test]
    fn chunk_policy_modes() {
        let mut cfg = AppConfig::default();
        assert_eq!(ChunkPolicy::from_config(&cfg), ChunkPolicy::Continuous);
        assert!(!ChunkPolicy::Continuous.reached(u64::MAX, secs(999_999)));

        cfg.recording_mode = 1;
        cfg.chunk_size_mb = 100;
        let p = ChunkPolicy::from_config(&cfg);
        assert!(!p.reached(100 * 1024 * 1024 - 1, secs(999_999)));
        assert!(p.reached(100 * 1024 * 1024, secs(0)));

        cfg.recording_mode = 2;
        cfg.chunk_duration_min = 30;
        let p = ChunkPolicy::from_config(&cfg);
        assert!(!p.reached(u64::MAX, secs(30 * 60 - 1)));
        assert!(p.reached(0, secs(30 * 60)));
    }

    #[test]
    fn reconnect_delays_and_recent_set() {
        let waits: Vec<u64> = (0..8).map(|a| reconnect_delay(a).as_secs()).collect();
        assert_eq!(waits, vec![1, 2, 3, 5, 8, 10, 10, 10]);

        let mut r = Recent::new(3);
        for id in [1, 2, 3, 2] {
            r.insert(id);
        }
        assert!(r.contains(1) && r.contains(2) && r.contains(3));
        r.insert(4);
        assert!(!r.contains(1), "oldest entry is dropped");
        assert!(r.contains(2) && r.contains(3) && r.contains(4));
    }

    #[test]
    fn chunk_policy_clamps_limits() {
        let mut cfg = AppConfig::default();
        cfg.recording_mode = 1;
        cfg.chunk_size_mb = 1;
        assert_eq!(ChunkPolicy::from_config(&cfg), ChunkPolicy::BySize { max_bytes: 50 * 1024 * 1024 });
        cfg.recording_mode = 2;
        cfg.chunk_duration_min = 0;
        assert_eq!(ChunkPolicy::from_config(&cfg), ChunkPolicy::ByDuration { max: secs(60) });
        cfg.recording_mode = 7;
        assert_eq!(ChunkPolicy::from_config(&cfg), ChunkPolicy::Continuous);
        // legacy segment_time, only without an explicit chunk mode
        cfg.recording_mode = 0;
        cfg.segment_time = 900;
        assert_eq!(ChunkPolicy::from_config(&cfg), ChunkPolicy::ByDuration { max: secs(900) });
        cfg.segment_time = 3;
        assert_eq!(ChunkPolicy::from_config(&cfg), ChunkPolicy::ByDuration { max: secs(10) });
        cfg.recording_mode = 1;
        assert!(matches!(ChunkPolicy::from_config(&cfg), ChunkPolicy::BySize { .. }));
    }

    #[test]
    fn speed_tracker_rates() {
        let t0 = Instant::now();
        let mut s = SpeedTracker::new(secs(10));
        assert_eq!(s.realtime_ratio(), None);
        s.sample(t0, 0, 0);
        s.sample(t0 + secs(2), 2_000_000, 2_000_000);
        assert!((s.realtime_ratio().unwrap() - 1.0).abs() < 1e-9);
        assert!((s.bytes_per_sec() - 1_000_000.0).abs() < 1e-6);
        // old samples leave the window
        for i in 3..40 {
            s.sample(t0 + secs(i), 2_000_000, 2_000_000 + (i as i64 - 2) * 500_000);
        }
        assert!((s.realtime_ratio().unwrap() - 0.5).abs() < 1e-9);
        assert_eq!(s.bytes_per_sec(), 0.0);
    }

    #[test]
    fn stall_grace_then_no_data() {
        let t = RecorderTuning::default();
        let t0 = Instant::now();
        let mut d = StallDetector::new(t0);
        // nothing at all, but still inside the startup grace
        assert_eq!(d.check(t0 + secs(t.startup_grace_sec as u64), &t), None);
        // keep the output advancing so only the feed side is stale
        d.on_progress(t0 + secs(20), 1_000_000, Some(1.0), &t);
        assert_eq!(d.check(t0 + secs(t.suspect_stall_sec as u64 + 1), &t), Some(Stall::NoData));
    }

    #[test]
    fn stall_frozen_output_and_recovery() {
        let t = RecorderTuning::default();
        let t0 = Instant::now();
        let mut d = StallDetector::new(t0);
        for s in 0..60u64 {
            d.on_feed(t0 + secs(s));
            // output time stuck at 5 s from second 5 on
            d.on_progress(t0 + secs(s), (s.min(5) * 1_000_000) as i64, Some(1.0), &t);
        }
        assert_eq!(d.check(t0 + secs(5 + t.stall_same_time_sec as u64), &t), None);
        assert_eq!(d.check(t0 + secs(6 + t.stall_same_time_sec as u64), &t), Some(Stall::Frozen));
        // output moves again
        d.on_progress(t0 + secs(60), 6_000_000, Some(1.0), &t);
        d.on_feed(t0 + secs(60));
        assert_eq!(d.check(t0 + secs(61), &t), None);
    }

    #[test]
    fn stall_low_speed_must_be_sustained() {
        let t = RecorderTuning::default();
        let t0 = Instant::now();
        let mut d = StallDetector::new(t0);
        let mut media = 0i64;
        for s in 0..=(t.speed_low_sustain_sec as u64 + 20) {
            media += 500_000;
            d.on_feed(t0 + secs(s));
            // a dip that recovers at second 10 resets the timer
            let ratio = if s == 10 { 1.0 } else { 0.5 };
            d.on_progress(t0 + secs(s), media, Some(ratio), &t);
            let expect = s > 11 + t.speed_low_sustain_sec as u64;
            assert_eq!(d.check(t0 + secs(s), &t) == Some(Stall::LowSpeed), expect, "second {s}");
        }
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(restart_backoff(1), secs(3));
        assert_eq!(restart_backoff(2), secs(5));
        assert_eq!(restart_backoff(9), secs(10));
    }

    #[test]
    fn portrait_rules() {
        assert!(is_portrait(1080, 1920));
        assert!(!is_portrait(1920, 1080));
        assert!(!is_portrait(1000, 1100)); // near square
        assert!(!is_portrait(90, 160)); // placeholder
        assert_eq!(master_orientation([(1080, 1920), (540, 960)]), Some(true));
        assert_eq!(master_orientation([(1920, 1080), (0, 0)]), Some(false));
        assert_eq!(master_orientation([(1920, 1080), (540, 960)]), None);
        assert_eq!(master_orientation([(0, 0)]), None);
    }

    #[test]
    fn orientation_watch_needs_prior_agreement_and_hold() {
        let t0 = Instant::now();
        // master disagrees from the start: never split
        let mut w = OrientationWatch::new(false);
        for s in 0..60 {
            assert!(!w.observe(Some(true), t0 + secs(s)));
        }
        // agreed, then flipped for 8 s
        let mut w = OrientationWatch::new(false);
        assert!(!w.observe(Some(false), t0));
        assert!(!w.observe(Some(true), t0 + secs(10)));
        assert!(!w.observe(Some(true), t0 + secs(17)));
        assert!(w.observe(Some(true), t0 + secs(18)));
        // a flicker resets the hold
        let mut w = OrientationWatch::new(true);
        assert!(!w.observe(Some(true), t0));
        assert!(!w.observe(Some(false), t0 + secs(1)));
        assert!(!w.observe(None, t0 + secs(5)));
        assert!(!w.observe(Some(false), t0 + secs(10)));
        assert!(w.observe(Some(false), t0 + secs(18)));
    }
}
