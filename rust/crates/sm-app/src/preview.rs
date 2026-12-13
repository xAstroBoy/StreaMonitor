//! Live preview buffering between the recorder and the GUI / MJPEG viewers.
//!
//! The recorder decodes frames in bursts (one HLS segment at a time). They
//! are queued here and released one by one at a rate that depends on how
//! full the queue is, so playback is smooth instead of bursty.

use parking_lot::Mutex;
use sm_core::PreviewFrame;
use std::collections::VecDeque;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::Instant;

/// About one second at 30 fps.
pub const MAX_PREVIEW_QUEUE: usize = 30;

#[derive(Default)]
struct Inner {
    queue: VecDeque<PreviewFrame>,
    current: Option<PreviewFrame>,
    version: u64,
    last_pump: Option<Instant>,
}

#[derive(Default)]
pub struct PreviewBuffer {
    inner: Mutex<Inner>,
    notify: Notify,
}

/// Release interval for a queue of `len` frames: faster when it is full
/// (catch up), slower when nearly empty (stretch what is left).
pub fn pump_interval(len: usize) -> Duration {
    Duration::from_millis(match len {
        l if l > 90 => 16,
        l if l > 60 => 22,
        l if l > 30 => 33,
        l if l > 10 => 40,
        _ => 50,
    })
}

impl Inner {
    fn pump(&mut self, now: Instant) {
        if self.queue.is_empty() {
            return;
        }
        if let Some(last) = self.last_pump {
            if now.duration_since(last) < pump_interval(self.queue.len()) {
                return;
            }
        }
        self.version += 1;
        let mut frame = self.queue.pop_front().expect("queue checked non-empty");
        frame.version = self.version;
        self.current = Some(frame);
        self.last_pump = Some(now);
    }

    fn newer_than(&self, since: u64) -> Option<PreviewFrame> {
        self.current.as_ref().filter(|_| self.version > since).cloned()
    }
}

impl PreviewBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Recorder side: queue a frame, dropping the oldest when full.
    pub fn push(&self, frame: PreviewFrame) {
        {
            let mut g = self.inner.lock();
            g.queue.push_back(frame);
            while g.queue.len() > MAX_PREVIEW_QUEUE {
                g.queue.pop_front();
            }
        }
        self.notify.notify_waiters();
    }

    /// Drop everything. The version still moves forward so that viewers
    /// notice the old frame is gone (a new recording must not show the last
    /// frame of the previous one).
    pub fn reset(&self) {
        {
            let mut g = self.inner.lock();
            g.queue.clear();
            g.current = None;
            g.version += 1;
            g.last_pump = None;
        }
        self.notify.notify_waiters();
    }

    /// The frame on display, if it is newer than `since_version`.
    pub fn consume(&self, since_version: u64) -> Option<PreviewFrame> {
        let mut g = self.inner.lock();
        g.pump(Instant::now());
        g.newer_than(since_version)
    }

    /// Wait up to `timeout` for a frame newer than `since_version`.
    pub async fn wait(&self, since_version: u64, timeout: Duration) -> Option<PreviewFrame> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(f) = self.consume(since_version) {
                return Some(f);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            // Wake on a new frame, or after one pump interval
            let nap = Duration::from_millis(33).min(deadline - now);
            let _ = tokio::time::timeout(nap, self.notify.notified()).await;
        }
    }

    /// Version of the frame on display (after releasing one if due).
    pub fn version(&self) -> u64 {
        let mut g = self.inner.lock();
        g.pump(Instant::now());
        g.version
    }
}

/// The picture and sound for large live views of one bot.
///
/// While somebody watches (`demand` has viewers) the recorder delivers
/// the frames of its live tier, already paced; they are handed straight
/// to the viewers. Until those arrive, and whenever they stop, the
/// low-rate tile frames are shown instead, so a view is never empty.
pub struct LiveHub {
    pub demand: sm_core::recorder::LiveDemand,
    slot: Mutex<(Option<PreviewFrame>, Option<std::time::Instant>)>,
    version: tokio::sync::watch::Sender<u64>,
    audio: tokio::sync::broadcast::Sender<sm_core::recorder::LiveAudio>,
}

impl Default for LiveHub {
    fn default() -> Self {
        Self {
            demand: Default::default(),
            slot: Mutex::new((None, None)),
            version: tokio::sync::watch::channel(0).0,
            audio: tokio::sync::broadcast::channel(256).0,
        }
    }
}

/// Tile frames are passed on again when no live frame came for this long.
const LIVE_STALE: Duration = Duration::from_millis(1500);

impl LiveHub {
    fn publish(&self, mut frame: PreviewFrame, live: bool) {
        let mut g = self.slot.lock();
        if live {
            g.1 = Some(std::time::Instant::now());
        } else if g.1.is_some_and(|t| t.elapsed() < LIVE_STALE) {
            return;
        }
        let version = *self.version.borrow() + 1;
        frame.version = version;
        g.0 = Some(frame);
        drop(g);
        self.version.send_replace(version);
    }

    /// A frame of the live tier.
    pub fn publish_live(&self, frame: PreviewFrame) {
        self.publish(frame, true);
    }

    /// A tile frame: shown only while the live tier is not delivering.
    pub fn publish_tile(&self, frame: PreviewFrame) {
        self.publish(frame, false);
    }

    pub fn push_audio(&self, samples: sm_core::recorder::LiveAudio) {
        let _ = self.audio.send(samples);
    }

    pub fn subscribe_audio(&self) -> tokio::sync::broadcast::Receiver<sm_core::recorder::LiveAudio> {
        self.audio.subscribe()
    }

    /// A new recording starts: its viewers must not see the old picture.
    pub fn reset(&self) {
        let mut g = self.slot.lock();
        *g = (None, None);
        let version = *self.version.borrow() + 1;
        drop(g);
        self.version.send_replace(version);
    }

    /// Wait up to `timeout` for a frame newer than `since_version`.
    pub async fn wait(&self, since_version: u64, timeout: Duration) -> Option<PreviewFrame> {
        let mut rx = self.version.subscribe();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(f) = self.slot.lock().0.as_ref().filter(|f| f.version > since_version).cloned() {
                return Some(f);
            }
            match tokio::time::timeout_at(deadline, rx.changed()).await {
                Ok(Ok(())) => {}
                _ => return None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn live_hub_prefers_live_frames_and_wakes_waiters() {
        let hub = std::sync::Arc::new(LiveHub::default());
        assert!(hub.wait(0, Duration::from_millis(20)).await.is_none());
        hub.publish_tile(frame(1));
        let f = hub.wait(0, Duration::from_millis(20)).await.unwrap();
        assert_eq!((f.width, f.version), (1, 1));
        // Not handed out twice
        assert!(hub.wait(1, Duration::from_millis(20)).await.is_none());

        let h2 = hub.clone();
        let waiter = tokio::spawn(async move { h2.wait(1, Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        hub.publish_live(frame(2));
        assert_eq!(waiter.await.unwrap().unwrap().width, 2);
        // While live frames flow, tile frames do not interleave
        hub.publish_tile(frame(3));
        assert!(hub.wait(2, Duration::from_millis(20)).await.is_none());

        hub.reset();
        assert!(hub.wait(0, Duration::from_millis(20)).await.is_none());
        // After a reset a tile frame is welcome again
        hub.publish_tile(frame(4));
        assert_eq!(hub.wait(3, Duration::from_millis(20)).await.unwrap().width, 4);

        // Viewers are counted
        let g = hub.demand.acquire();
        assert_eq!(hub.demand.viewers(), 1);
        drop(g);
        assert_eq!(hub.demand.viewers(), 0);
    }

    fn frame(tag: u32) -> PreviewFrame {
        PreviewFrame { width: tag, height: 1, ..PreviewFrame::default() }
    }

    #[test]
    fn intervals() {
        assert_eq!(pump_interval(1), Duration::from_millis(50));
        assert_eq!(pump_interval(10), Duration::from_millis(50));
        assert_eq!(pump_interval(11), Duration::from_millis(40));
        assert_eq!(pump_interval(31), Duration::from_millis(33));
        assert_eq!(pump_interval(61), Duration::from_millis(22));
        assert_eq!(pump_interval(91), Duration::from_millis(16));
    }

    #[tokio::test(start_paused = true)]
    async fn frames_are_released_at_the_pump_rate() {
        let buf = PreviewBuffer::new();
        assert!(buf.consume(0).is_none());
        for i in 1..=3 {
            buf.push(frame(i));
        }
        // First frame at once
        let f = buf.consume(0).unwrap();
        assert_eq!((f.width, f.version), (1, 1));
        // Same frame is not handed out twice to the same viewer…
        assert!(buf.consume(1).is_none());
        // …but another viewer still gets it
        assert_eq!(buf.consume(0).unwrap().width, 1);

        tokio::time::advance(Duration::from_millis(49)).await;
        assert!(buf.consume(1).is_none());
        tokio::time::advance(Duration::from_millis(1)).await;
        let f = buf.consume(1).unwrap();
        assert_eq!((f.width, f.version), (2, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn queue_is_bounded_and_reset_clears() {
        let buf = PreviewBuffer::new();
        for i in 1..=(MAX_PREVIEW_QUEUE as u32 + 5) {
            buf.push(frame(i));
        }
        // The five oldest were dropped
        assert_eq!(buf.consume(0).unwrap().width, 6);
        let v = buf.version();
        buf.reset();
        assert!(buf.version() > v);
        assert!(buf.consume(0).is_none());
        buf.push(frame(99));
        assert_eq!(buf.consume(v).unwrap().width, 99);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_times_out_or_wakes() {
        let buf = std::sync::Arc::new(PreviewBuffer::new());
        let start = Instant::now();
        assert!(buf.wait(0, Duration::from_millis(500)).await.is_none());
        assert_eq!(start.elapsed(), Duration::from_millis(500));

        let b2 = buf.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            b2.push(frame(7));
        });
        let start = Instant::now();
        let f = buf.wait(0, Duration::from_secs(5)).await.unwrap();
        assert_eq!(f.width, 7);
        assert!(start.elapsed() <= Duration::from_millis(133));
    }
}
