//! Shared limits: pacing of status requests per site and the cap on
//! simultaneous recordings.

use parking_lot::Mutex;
use sm_core::config::SharedConfig;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// Longest `Retry-After` that is honoured.
pub const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);

#[derive(Default)]
struct PaceState {
    /// Earliest time of the next request (steady pacing).
    next_free: Option<Instant>,
    /// Earliest time of the next first check (start-up stagger).
    next_start: Option<Instant>,
    /// The site asked every client to stay away until then.
    blocked_until: Option<Instant>,
}

/// Paces the status requests of all models of one site.
///
/// * `site_min_request_interval_ms[slug]`: a token bucket of size one per
///   site, refilled once per interval. Requests queue up and leave one
///   interval apart, however many models there are.
/// * `startup_stagger_ms`: the first check of every model is spaced out,
///   so a long list does not hit a site in one burst at start-up.
/// * A `Retry-After` from the site blocks all its requests until then.
///
/// The settings are read on every call, so changes apply at once.
pub struct SitePacers {
    config: Arc<SharedConfig>,
    sites: Mutex<HashMap<String, PaceState>>,
}

impl SitePacers {
    pub fn new(config: Arc<SharedConfig>) -> Arc<Self> {
        Arc::new(Self { config, sites: Mutex::new(HashMap::new()) })
    }

    /// Reserve the next request slot of the site and say when it is.
    fn reserve(&self, slug: &str, first: bool) -> Instant {
        let (interval, stagger) = {
            let cfg = self.config.read();
            (
                Duration::from_millis(cfg.site_min_request_interval_ms.get(slug).copied().unwrap_or(0) as u64),
                Duration::from_millis(cfg.startup_stagger_ms as u64),
            )
        };
        let now = Instant::now();
        let mut sites = self.sites.lock();
        let st = sites.entry(slug.to_owned()).or_default();
        let mut slot = now;
        if let Some(until) = st.blocked_until {
            if until > now {
                slot = until;
            } else {
                st.blocked_until = None;
            }
        }
        if first && !stagger.is_zero() {
            slot = slot.max(st.next_start.unwrap_or(now));
            st.next_start = Some(slot + stagger);
        }
        if !interval.is_zero() {
            slot = slot.max(st.next_free.unwrap_or(now));
            st.next_free = Some(slot + interval);
        }
        slot
    }

    /// Wait for this site's turn. `first` marks the first status check of a
    /// model after monitoring started.
    pub async fn acquire(&self, slug: &str, first: bool) {
        let slot = self.reserve(slug, first);
        tokio::time::sleep_until(slot).await;
        // A Retry-After may have arrived while this request was queued
        while let Some(until) = self.blocked_until(slug) {
            tokio::time::sleep_until(until).await;
        }
    }

    fn blocked_until(&self, slug: &str) -> Option<Instant> {
        self.sites.lock().get(slug).and_then(|s| s.blocked_until).filter(|u| *u > Instant::now())
    }

    /// The site sent `Retry-After`: no request to it for that long.
    /// Returns the time actually applied.
    pub fn block(&self, slug: &str, retry_after: Duration) -> Duration {
        let d = retry_after.clamp(Duration::from_secs(1), MAX_RETRY_AFTER);
        let until = Instant::now() + d;
        let mut sites = self.sites.lock();
        let st = sites.entry(slug.to_owned()).or_default();
        if st.blocked_until.map(|u| u < until).unwrap_or(true) {
            st.blocked_until = Some(until);
        }
        d
    }

    /// How much longer the site is blocked by a `Retry-After`.
    pub fn blocked_for(&self, slug: &str) -> Option<Duration> {
        self.blocked_until(slug).map(|u| u.duration_since(Instant::now()))
    }
}

/// Cap on simultaneous recordings (`max_concurrent_recordings`, 0 = no
/// cap). The limit is read from the settings each time, so it can change
/// while recordings run; lowering it never stops a running recording.
pub struct RecordingSlots {
    config: Arc<SharedConfig>,
    active: Mutex<usize>,
    freed: Notify,
}

/// One recording slot; dropping it frees the slot.
pub struct SlotGuard {
    slots: Arc<RecordingSlots>,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        *self.slots.active.lock() -= 1;
        self.slots.freed.notify_waiters();
    }
}

impl RecordingSlots {
    pub fn new(config: Arc<SharedConfig>) -> Arc<Self> {
        Arc::new(Self { config, active: Mutex::new(0), freed: Notify::new() })
    }

    /// Recordings that hold a slot right now.
    pub fn active(&self) -> usize {
        *self.active.lock()
    }

    pub fn try_acquire(self: &Arc<Self>) -> Option<SlotGuard> {
        let limit = self.config.read().max_concurrent_recordings as usize;
        let mut active = self.active.lock();
        if limit != 0 && *active >= limit {
            return None;
        }
        *active += 1;
        Some(SlotGuard { slots: self.clone() })
    }

    /// Wait for a free slot.
    pub async fn acquire(self: &Arc<Self>) -> SlotGuard {
        loop {
            let freed = self.freed.notified();
            tokio::pin!(freed);
            // Register before looking, so a slot freed in between is not missed
            freed.as_mut().enable();
            if let Some(guard) = self.try_acquire() {
                return guard;
            }
            freed.await;
        }
    }

    /// The limit in the settings changed: let waiting recordings look again.
    pub fn limit_changed(&self) {
        self.freed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sm_core::config::AppConfig;

    fn config(f: impl FnOnce(&mut AppConfig)) -> Arc<SharedConfig> {
        let mut cfg = AppConfig::default();
        cfg.startup_stagger_ms = 0;
        f(&mut cfg);
        Arc::new(SharedConfig::new(cfg))
    }

    async fn waited(p: &SitePacers, slug: &str, first: bool) -> u64 {
        let t = Instant::now();
        p.acquire(slug, first).await;
        t.elapsed().as_millis() as u64
    }

    #[tokio::test(start_paused = true)]
    async fn no_pacing_by_default() {
        let p = SitePacers::new(config(|_| {}));
        for _ in 0..50 {
            assert_eq!(waited(&p, "CB", false).await, 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn requests_to_one_site_are_spaced() {
        let cfg = config(|c| {
            c.site_min_request_interval_ms.insert("CB".into(), 500);
        });
        let p = SitePacers::new(cfg.clone());
        let start = Instant::now();
        // Ten models ask at the same moment
        let mut tasks = Vec::new();
        for _ in 0..10 {
            let p = p.clone();
            tasks.push(tokio::spawn(async move {
                p.acquire("CB", false).await;
                start.elapsed().as_millis() as u64
            }));
        }
        let mut times = Vec::new();
        for t in tasks {
            times.push(t.await.unwrap());
        }
        times.sort();
        assert_eq!(times, (0..10).map(|i| i * 500).collect::<Vec<u64>>());
        // Another site is not held up
        assert_eq!(waited(&p, "SC", false).await, 0);

        // After a quiet time the next request goes out at once, the one
        // after it one interval later
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(waited(&p, "CB", false).await, 0);
        assert_eq!(waited(&p, "CB", false).await, 500);

        // A changed setting applies to the next request
        cfg.update(|c| {
            c.site_min_request_interval_ms.insert("CB".into(), 2000);
        });
        assert_eq!(waited(&p, "CB", false).await, 500);
        assert_eq!(waited(&p, "CB", false).await, 2000);
    }

    #[tokio::test(start_paused = true)]
    async fn first_checks_are_staggered() {
        let p = SitePacers::new(config(|c| c.startup_stagger_ms = 100));
        let start = Instant::now();
        let mut times = Vec::new();
        for _ in 0..4 {
            let slot = p.reserve("CB", true);
            times.push(slot.duration_since(start).as_millis() as u64);
        }
        assert_eq!(times, vec![0, 100, 200, 300]);
        // Later checks are not staggered, other sites start at zero
        assert_eq!(waited(&p, "CB", false).await, 0);
        assert_eq!(p.reserve("SC", true), Instant::now());
    }

    #[tokio::test(start_paused = true)]
    async fn stagger_and_interval_together_use_the_larger_gap() {
        let p = SitePacers::new(config(|c| {
            c.startup_stagger_ms = 100;
            c.site_min_request_interval_ms.insert("CB".into(), 300);
        }));
        let start = Instant::now();
        let times: Vec<u64> =
            (0..3).map(|_| p.reserve("CB", true).duration_since(start).as_millis() as u64).collect();
        assert_eq!(times, vec![0, 300, 600]);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_blocks_the_whole_site() {
        let p = SitePacers::new(config(|_| {}));
        assert_eq!(p.blocked_for("CB"), None);
        assert_eq!(p.block("CB", Duration::from_secs(40)), Duration::from_secs(40));
        assert_eq!(p.blocked_for("CB"), Some(Duration::from_secs(40)));
        // A shorter one does not shorten it
        p.block("CB", Duration::from_secs(5));
        assert_eq!(waited(&p, "CB", false).await, 40_000);
        assert_eq!(waited(&p, "SC", false).await, 0);
        assert_eq!(p.blocked_for("CB"), None);
        assert_eq!(waited(&p, "CB", false).await, 0);
        // Limits
        assert_eq!(p.block("CB", Duration::ZERO), Duration::from_secs(1));
        assert_eq!(p.block("CB", Duration::from_secs(999_999)), MAX_RETRY_AFTER);
    }

    #[tokio::test(start_paused = true)]
    async fn retry_after_reaches_requests_already_queued() {
        let p = SitePacers::new(config(|c| {
            c.site_min_request_interval_ms.insert("CB".into(), 1000);
        }));
        p.acquire("CB", false).await;
        let start = Instant::now();
        let queued = {
            let p = p.clone();
            tokio::spawn(async move {
                p.acquire("CB", false).await;
                start.elapsed().as_secs()
            })
        };
        tokio::task::yield_now().await;
        p.block("CB", Duration::from_secs(30));
        assert_eq!(queued.await.unwrap(), 30);
    }

    #[tokio::test(start_paused = true)]
    async fn slots_limit_and_release() {
        let cfg = config(|c| c.max_concurrent_recordings = 2);
        let slots = RecordingSlots::new(cfg.clone());
        let a = slots.try_acquire().unwrap();
        let _b = slots.acquire().await;
        assert_eq!(slots.active(), 2);
        assert!(slots.try_acquire().is_none());

        let waiter = {
            let slots = slots.clone();
            tokio::spawn(async move {
                let _g = slots.acquire().await;
                Instant::now()
            })
        };
        tokio::time::sleep(Duration::from_secs(50)).await;
        assert!(!waiter.is_finished());
        let freed_at = Instant::now();
        drop(a);
        assert_eq!(waiter.await.unwrap(), freed_at);
        assert_eq!(slots.active(), 1, "the waiter's slot was freed when its task ended");

        // Raising the limit lets a waiter in; 0 means no limit
        let _c = slots.try_acquire().unwrap();
        assert!(slots.try_acquire().is_none());
        let waiter = {
            let slots = slots.clone();
            tokio::spawn(async move { slots.acquire().await })
        };
        tokio::task::yield_now().await;
        cfg.update(|c| c.max_concurrent_recordings = 0);
        slots.limit_changed();
        let _d = waiter.await.unwrap();
        let more: Vec<SlotGuard> = (0..100).map(|_| slots.try_acquire().unwrap()).collect();
        assert_eq!(slots.active(), 103);
        drop(more);
        assert_eq!(slots.active(), 3);
    }
}
