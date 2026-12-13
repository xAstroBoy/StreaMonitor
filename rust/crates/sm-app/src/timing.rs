//! The bot state machine's decisions, free of I/O so they can be tested
//! directly (port of the dispatch in `SitePlugin::threadFunc` /
//! `downloadLoop`; the numbers match Python's bot.py).

use sm_core::Status;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    pub sleep_on_private: Duration,
    pub sleep_on_offline: Duration,
    pub sleep_on_long_offline: Duration,
    pub sleep_on_error: Duration,
    pub sleep_on_rate_limit: Duration,
    /// Cumulative offline time after which the slower offline poll is used.
    pub long_offline_timeout: Duration,
    pub max_consecutive_errors: u32,
    /// Pause after a recording that ended normally, before re-checking.
    pub sleep_after_recording: Duration,
}

impl Default for Timings {
    fn default() -> Self {
        Self {
            sleep_on_private: Duration::from_secs(5),
            sleep_on_offline: Duration::from_secs(5),
            sleep_on_long_offline: Duration::from_secs(15),
            sleep_on_error: Duration::from_secs(20),
            sleep_on_rate_limit: Duration::from_secs(180),
            long_offline_timeout: Duration::from_secs(180),
            max_consecutive_errors: 20,
            sleep_after_recording: Duration::from_secs(2),
        }
    }
}

impl Timings {
    /// The poll intervals a site plugin asks for.
    pub fn from_site(s: sm_core::site::SiteTimings) -> Self {
        let secs = |v: u32| Duration::from_secs(v as u64);
        Self {
            sleep_on_private: secs(s.sleep_on_private),
            sleep_on_offline: secs(s.sleep_on_offline),
            sleep_on_long_offline: secs(s.sleep_on_long_offline),
            sleep_on_error: secs(s.sleep_on_error),
            sleep_on_rate_limit: secs(s.sleep_on_rate_limit),
            long_offline_timeout: secs(s.long_offline_timeout),
            max_consecutive_errors: s.max_consecutive_errors.max(1),
            ..Self::default()
        }
    }
}

/// How long one recording spent in portrait and in landscape, to file it
/// under the orientation it mostly had.
#[derive(Debug, Clone, Copy)]
pub struct OrientationTrack {
    mobile: bool,
    since: tokio::time::Instant,
    portrait: Duration,
    landscape: Duration,
}

impl OrientationTrack {
    pub fn new(mobile: bool) -> Self {
        Self { mobile, since: tokio::time::Instant::now(), portrait: Duration::ZERO, landscape: Duration::ZERO }
    }

    fn settle(&mut self) {
        let now = tokio::time::Instant::now();
        let spent = now.duration_since(self.since);
        if self.mobile {
            self.portrait += spent;
        } else {
            self.landscape += spent;
        }
        self.since = now;
    }

    /// The stream is portrait (or not) from now on. Returns whether that
    /// is a change.
    pub fn set(&mut self, mobile: bool) -> bool {
        if mobile == self.mobile {
            return false;
        }
        self.settle();
        self.mobile = mobile;
        true
    }

    pub fn mobile(&self) -> bool {
        self.mobile
    }

    /// Was the recording portrait for most of its time so far? A tie goes
    /// to the current orientation.
    pub fn mostly_mobile(&self) -> bool {
        let mut t = *self;
        t.settle();
        match t.portrait.cmp(&t.landscape) {
            std::cmp::Ordering::Greater => true,
            std::cmp::Ordering::Less => false,
            std::cmp::Ordering::Equal => t.mobile,
        }
    }
}

/// What the monitor loop carries between status checks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LoopState {
    /// Cumulative offline time; reset when the model is seen online.
    pub offline_time: Duration,
    pub consecutive_errors: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    NotExist,
    Deleted,
}

impl StopReason {
    /// Word used in the auto-removal log lines.
    pub fn word(self) -> &'static str {
        match self {
            StopReason::NotExist => "non-existent",
            StopReason::Deleted => "deleted",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Sleep, then check the status again.
    Sleep(Duration),
    /// Model is public: enter the download loop.
    Download,
    /// Stop the bot (and remove the model when auto-removal is on).
    Stop(StopReason),
}

/// Run before every status check: after `max_consecutive_errors` errors in
/// a row the counter is reset and the bot backs off once.
pub fn error_backoff(ls: &mut LoopState, t: &Timings) -> Option<Duration> {
    if ls.consecutive_errors >= t.max_consecutive_errors {
        ls.consecutive_errors = 0;
        Some(t.sleep_on_long_offline)
    } else {
        None
    }
}

/// Dispatch on a fresh status.
pub fn on_status(status: Status, ls: &mut LoopState, t: &Timings) -> Step {
    if matches!(status, Status::Error | Status::ConnectionError) {
        ls.consecutive_errors += 1;
        return Step::Sleep(t.sleep_on_error);
    }
    // Any other status ends an error streak
    ls.consecutive_errors = 0;

    match status {
        Status::NotExist => Step::Stop(StopReason::NotExist),
        Status::Deleted => Step::Stop(StopReason::Deleted),
        Status::Cloudflare | Status::RateLimit => Step::Sleep(t.sleep_on_rate_limit),
        Status::Offline => {
            ls.offline_time += t.sleep_on_offline;
            if ls.offline_time > t.long_offline_timeout {
                Step::Sleep(t.sleep_on_long_offline)
            } else {
                Step::Sleep(t.sleep_on_offline)
            }
        }
        Status::LongOffline => Step::Sleep(t.sleep_on_long_offline),
        Status::Online | Status::Private => {
            ls.offline_time = Duration::ZERO;
            Step::Sleep(t.sleep_on_private)
        }
        Status::Public => {
            ls.offline_time = Duration::ZERO;
            Step::Download
        }
        // Restricted, Unknown, NotRunning
        _ => Step::Sleep(t.sleep_on_error),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterDownload {
    /// Chunk boundary: go straight to the next file.
    NextFile,
    /// Recording ended normally: short pause, then re-check.
    Pause(Duration),
    /// Recording failed: back off, re-check, retry only while still public.
    RetryAfter(Duration),
}

/// Decide what the download loop does after one recording attempt.
pub fn after_download(success: bool, chunk_reached: bool, t: &Timings) -> AfterDownload {
    if chunk_reached {
        AfterDownload::NextFile
    } else if success {
        AfterDownload::Pause(t.sleep_after_recording)
    } else {
        AfterDownload::RetryAfter(t.sleep_on_error)
    }
}

/// Chunk limit check, run on every progress report.
/// `recording_mode`: 0 continuous, 1 by size, 2 by duration.
pub fn chunk_limit_reached(
    recording_mode: i32,
    chunk_size_mb: i32,
    chunk_duration_min: i32,
    bytes_written: u64,
    elapsed: Duration,
) -> bool {
    match recording_mode {
        1 => bytes_written >= (chunk_size_mb.max(0) as u64) * 1024 * 1024,
        2 => (elapsed.as_secs() / 60) as i64 >= chunk_duration_min as i64,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn defaults_match_python_bot() {
        let t = Timings::default();
        assert_eq!(t.sleep_on_private, S(5));
        assert_eq!(t.sleep_on_offline, S(5));
        assert_eq!(t.sleep_on_long_offline, S(15));
        assert_eq!(t.sleep_on_error, S(20));
        assert_eq!(t.sleep_on_rate_limit, S(180));
        assert_eq!(t.long_offline_timeout, S(180));
        assert_eq!(t.max_consecutive_errors, 20);
    }

    #[test]
    fn offline_turns_into_long_offline_poll() {
        let t = Timings::default();
        let mut ls = LoopState::default();
        // 36 checks × 5 s = 180 s: still the fast poll (strictly greater than)
        for _ in 0..36 {
            assert_eq!(on_status(Status::Offline, &mut ls, &t), Step::Sleep(S(5)));
        }
        assert_eq!(ls.offline_time, S(180));
        assert_eq!(on_status(Status::Offline, &mut ls, &t), Step::Sleep(S(15)));
        assert_eq!(on_status(Status::Offline, &mut ls, &t), Step::Sleep(S(15)));
        // Seeing the model online resets the counter
        assert_eq!(on_status(Status::Private, &mut ls, &t), Step::Sleep(S(5)));
        assert_eq!(ls.offline_time, Duration::ZERO);
        assert_eq!(on_status(Status::Offline, &mut ls, &t), Step::Sleep(S(5)));
        assert_eq!(on_status(Status::Online, &mut ls, &t), Step::Sleep(S(5)));
        assert_eq!(on_status(Status::Public, &mut ls, &t), Step::Download);
        assert_eq!(ls.offline_time, Duration::ZERO);
        // The site's own long-offline status does not touch the counter
        assert_eq!(on_status(Status::LongOffline, &mut ls, &t), Step::Sleep(S(15)));
        assert_eq!(ls.offline_time, Duration::ZERO);
    }

    #[test]
    fn error_streak_backs_off_once_then_resets() {
        let t = Timings::default();
        let mut ls = LoopState::default();
        for i in 0..20 {
            assert_eq!(error_backoff(&mut ls, &t), None, "check {i}");
            let status = if i % 2 == 0 { Status::Error } else { Status::ConnectionError };
            assert_eq!(on_status(status, &mut ls, &t), Step::Sleep(S(20)));
        }
        assert_eq!(ls.consecutive_errors, 20);
        assert_eq!(error_backoff(&mut ls, &t), Some(S(15)));
        assert_eq!(ls.consecutive_errors, 0);
        assert_eq!(error_backoff(&mut ls, &t), None);

        // Any non-error status ends the streak
        ls.consecutive_errors = 7;
        on_status(Status::RateLimit, &mut ls, &t);
        assert_eq!(ls.consecutive_errors, 0);
    }

    #[test]
    fn other_statuses() {
        let t = Timings::default();
        let mut ls = LoopState::default();
        assert_eq!(on_status(Status::RateLimit, &mut ls, &t), Step::Sleep(S(180)));
        assert_eq!(on_status(Status::Cloudflare, &mut ls, &t), Step::Sleep(S(180)));
        assert_eq!(on_status(Status::Restricted, &mut ls, &t), Step::Sleep(S(20)));
        assert_eq!(on_status(Status::Unknown, &mut ls, &t), Step::Sleep(S(20)));
        assert_eq!(on_status(Status::NotRunning, &mut ls, &t), Step::Sleep(S(20)));
        assert_eq!(on_status(Status::NotExist, &mut ls, &t), Step::Stop(StopReason::NotExist));
        assert_eq!(on_status(Status::Deleted, &mut ls, &t), Step::Stop(StopReason::Deleted));
        // Rate limits and restrictions do not count as offline time
        assert_eq!(ls.offline_time, Duration::ZERO);
    }

    #[test]
    fn after_download_decisions() {
        let t = Timings::default();
        assert_eq!(after_download(true, true, &t), AfterDownload::NextFile);
        assert_eq!(after_download(false, true, &t), AfterDownload::NextFile);
        assert_eq!(after_download(true, false, &t), AfterDownload::Pause(S(2)));
        assert_eq!(after_download(false, false, &t), AfterDownload::RetryAfter(S(20)));
    }

    #[test]
    fn chunk_limits() {
        let mb = 1024 * 1024;
        assert!(!chunk_limit_reached(0, 500, 60, u64::MAX, S(999_999)));
        assert!(!chunk_limit_reached(1, 500, 60, 500 * mb - 1, S(999_999)));
        assert!(chunk_limit_reached(1, 500, 60, 500 * mb, S(0)));
        assert!(!chunk_limit_reached(2, 500, 60, u64::MAX, S(60 * 60 - 1)));
        assert!(chunk_limit_reached(2, 500, 60, 0, S(60 * 60)));
    }
}
