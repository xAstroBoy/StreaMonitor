//! Live diagnostics: who is connected, what each stream is doing, and why a
//! stream is not making progress.
//!
//! Hot-path cost is a handful of relaxed atomic stores per chunk on a
//! per-stream [`StreamStats`]; nothing global is locked while streaming.
//! Discrete happenings (requests, SSDP packets, log lines, stream start/end) are
//! published on a broadcast channel that the GUI and the headless logger drain.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use dashmap::DashMap;
use parking_lot::Mutex;
use tokio::sync::broadcast;

// ── events ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct RequestLog {
    pub at: DateTime<Local>,
    pub client: IpAddr,
    pub method: String,
    pub path: String,
    /// `Range` header, or the SOAP action summary.
    pub detail: String,
    pub status: u16,
    /// Time until the response headers were ready.
    pub latency: Duration,
}

#[derive(Debug, Clone)]
pub struct SsdpLog {
    pub at: DateTime<Local>,
    /// `None` for our own multicast announcements.
    pub peer: Option<IpAddr>,
    pub kind: SsdpKind,
    pub detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SsdpKind {
    /// M-SEARCH we answered.
    Search,
    /// M-SEARCH for something we are not.
    SearchIgnored,
    NotifyAlive,
    NotifyByeBye,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub enum Event {
    Request(RequestLog),
    Ssdp(SsdpLog),
    Log { at: DateTime<Local>, level: Level, msg: String },
    StreamStart(Arc<StreamStats>),
    StreamEnd(Arc<StreamStats>),
}

// ── streams ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum StreamState {
    Opening = 0,
    /// Blocked in a disk read.
    ReadingDisk = 1,
    /// Waiting for the client to take the chunk (network back-pressure).
    SendingToClient = 2,
    /// At the end of a growing file, waiting for the recorder to write more.
    WaitingForData = 3,
    Done = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Outcome {
    Running = 0,
    Completed = 1,
    ClientDisconnected = 2,
    /// A live recording stopped growing; the response was ended.
    RecordingEnded = 3,
    Error = 4,
}

/// What the GUI shows in the "why" column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Flowing,
    /// Normal for a live recording: caught up with the recorder.
    WaitingForData,
    /// No progress and we are blocked handing data to the client: the player /
    /// Wi-Fi is not taking bytes.
    StalledClient,
    /// No progress and we are blocked reading the file: disk / network share.
    StalledDisk,
    Finished(Outcome),
}

/// Pure classification so it can be unit-tested.
pub fn classify(state: StreamState, outcome: Outcome, idle: Duration, stall_after: Duration) -> Health {
    if outcome != Outcome::Running || state == StreamState::Done {
        return Health::Finished(outcome);
    }
    match state {
        StreamState::WaitingForData => Health::WaitingForData,
        StreamState::SendingToClient if idle >= stall_after => Health::StalledClient,
        StreamState::ReadingDisk | StreamState::Opening if idle >= stall_after => Health::StalledDisk,
        _ => Health::Flowing,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bottleneck {
    /// Too little data yet.
    Unknown,
    /// Most of the time went into waiting for the client: slow reader / network.
    Client,
    /// Most of the time went into disk reads.
    Disk,
    Balanced,
}

/// Compare cumulative time blocked on the client with time spent reading disk.
pub fn bottleneck(disk: Duration, send: Duration) -> Bottleneck {
    let (d, s) = (disk.as_secs_f64(), send.as_secs_f64());
    if d + s < 0.25 {
        Bottleneck::Unknown
    } else if s > d * 3.0 {
        Bottleneck::Client
    } else if d > s * 3.0 {
        Bottleneck::Disk
    } else {
        Bottleneck::Balanced
    }
}

const HISTORY: usize = 120;

#[derive(Debug)]
pub struct StreamStats {
    pub id: u64,
    pub client: IpAddr,
    pub user_agent: String,
    pub path: PathBuf,
    pub title: String,
    /// First byte requested.
    pub range_start: u64,
    /// Last byte requested (inclusive); `None` = open-ended live tail.
    pub range_end: Option<u64>,
    pub live: bool,
    pub started: Instant,
    pub started_at: DateTime<Local>,
    /// Size of the file when the stream started (0 = unknown).
    pub file_len: AtomicU64,
    pub bytes_sent: AtomicU64,
    state: AtomicU8,
    outcome: AtomicU8,
    /// Milliseconds after `started` of the last successful hand-off to the client.
    last_progress_ms: AtomicU64,
    disk_ns: AtomicU64,
    send_ns: AtomicU64,
    wait_ns: AtomicU64,
    ended_ms: AtomicU64,
    finished: AtomicBool,
    /// Bytes/second, updated once a second by [`Hub::sample`].
    pub rate_bps: AtomicU64,
    sampled_bytes: AtomicU64,
    history: Mutex<VecDeque<f32>>,
}

impl StreamStats {
    pub fn state(&self) -> StreamState {
        match self.state.load(Relaxed) {
            0 => StreamState::Opening,
            1 => StreamState::ReadingDisk,
            2 => StreamState::SendingToClient,
            3 => StreamState::WaitingForData,
            _ => StreamState::Done,
        }
    }
    pub fn outcome(&self) -> Outcome {
        match self.outcome.load(Relaxed) {
            0 => Outcome::Running,
            1 => Outcome::Completed,
            2 => Outcome::ClientDisconnected,
            3 => Outcome::RecordingEnded,
            _ => Outcome::Error,
        }
    }
    pub fn set_state(&self, s: StreamState) {
        self.state.store(s as u8, Relaxed);
    }
    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }
    /// A chunk of `n` bytes was accepted by the client side.
    pub fn sent(&self, n: usize, blocked: Duration) {
        self.bytes_sent.fetch_add(n as u64, Relaxed);
        self.send_ns.fetch_add(blocked.as_nanos() as u64, Relaxed);
        self.last_progress_ms.store(self.now_ms(), Relaxed);
    }
    pub fn disk_read(&self, took: Duration) {
        self.disk_ns.fetch_add(took.as_nanos() as u64, Relaxed);
    }
    pub fn waited_for_data(&self, took: Duration) {
        self.wait_ns.fetch_add(took.as_nanos() as u64, Relaxed);
    }
    pub fn idle(&self) -> Duration {
        Duration::from_millis(self.now_ms().saturating_sub(self.last_progress_ms.load(Relaxed)))
    }
    pub fn disk_time(&self) -> Duration {
        Duration::from_nanos(self.disk_ns.load(Relaxed))
    }
    pub fn send_time(&self) -> Duration {
        Duration::from_nanos(self.send_ns.load(Relaxed))
    }
    pub fn wait_time(&self) -> Duration {
        Duration::from_nanos(self.wait_ns.load(Relaxed))
    }
    pub fn is_finished(&self) -> bool {
        self.finished.load(Relaxed)
    }
    pub fn health(&self, stall_after: Duration) -> Health {
        classify(self.state(), self.outcome(), self.idle(), stall_after)
    }
    pub fn bottleneck(&self) -> Bottleneck {
        bottleneck(self.disk_time(), self.send_time())
    }
    /// Recent throughput samples (bytes/s, one per second, oldest first).
    pub fn history(&self) -> Vec<f32> {
        self.history.lock().iter().copied().collect()
    }
    /// How long the stream ran (frozen once finished).
    pub fn age(&self) -> Duration {
        if self.is_finished() {
            Duration::from_millis(self.ended_ms.load(Relaxed))
        } else {
            self.started.elapsed()
        }
    }
    /// Current position in the file.
    pub fn position(&self) -> u64 {
        self.range_start + self.bytes_sent.load(Relaxed)
    }
}

// ── clients ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct Client {
    pub ip: IpAddr,
    pub user_agent: String,
    pub device: String,
    pub first_seen: Instant,
    pub last_seen: Instant,
    pub requests: u64,
    pub last_ssdp: Option<(Instant, String)>,
    pub last_soap: Option<(Instant, String)>,
    pub last_http: Option<(Instant, String)>,
}

/// Best-effort device name from a User-Agent / SSDP header.
pub fn device_name(user_agent: &str) -> String {
    let ua = user_agent.to_lowercase();
    const KNOWN: [(&str, &str); 14] = [
        ("skybox", "SKYBOX VR"),
        ("oculus", "Meta Quest"),
        ("quest", "Meta Quest"),
        ("vlc", "VLC"),
        ("lavf", "FFmpeg"),
        ("kodi", "Kodi"),
        ("samsung", "Samsung TV"),
        ("sec_hhp", "Samsung TV"),
        ("webos", "LG TV"),
        ("bravia", "Sony TV"),
        ("playstation", "PlayStation"),
        ("xbox", "Xbox"),
        ("bubbleupnp", "BubbleUPnP"),
        ("curl", "curl"),
    ];
    for (needle, name) in KNOWN {
        if ua.contains(needle) {
            return name.to_string();
        }
    }
    // "Product/1.0 ..." -> "Product"
    user_agent.split(['/', ' ']).next().unwrap_or("").chars().take(32).collect()
}

// ── hub ──────────────────────────────────────────────────────────────────────

pub struct Hub {
    events: broadcast::Sender<Event>,
    clients: DashMap<IpAddr, Client>,
    streams: DashMap<u64, Arc<StreamStats>>,
    next_stream: AtomicU64,
    /// Echo log lines to stdout (headless / verbose).
    pub echo: AtomicBool,
    /// The server is paused: requests are refused, streams end, SSDP is quiet.
    paused: AtomicBool,
}

impl Default for Hub {
    fn default() -> Self {
        Hub::new()
    }
}

impl Hub {
    pub fn new() -> Hub {
        Hub { events: broadcast::channel(8192).0, clients: DashMap::new(), streams: DashMap::new(), next_stream: AtomicU64::new(1), echo: AtomicBool::new(false), paused: AtomicBool::new(false) }
    }

    pub fn paused(&self) -> bool {
        self.paused.load(Relaxed)
    }

    pub fn set_paused(&self, on: bool) {
        self.paused.store(on, Relaxed);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn publish(&self, e: Event) {
        let _ = self.events.send(e); // no subscribers is fine
    }

    pub fn log(&self, level: Level, msg: impl Into<String>) {
        self.publish(Event::Log { at: Local::now(), level, msg: msg.into() });
    }
    pub fn info(&self, msg: impl Into<String>) {
        self.log(Level::Info, msg)
    }
    pub fn warn(&self, msg: impl Into<String>) {
        self.log(Level::Warn, msg)
    }
    pub fn error(&self, msg: impl Into<String>) {
        self.log(Level::Error, msg)
    }

    fn touch(&self, ip: IpAddr, user_agent: &str, f: impl FnOnce(&mut Client)) {
        let now = Instant::now();
        let mut c = self.clients.entry(ip).or_insert_with(|| Client {
            ip,
            user_agent: String::new(),
            device: String::new(),
            first_seen: now,
            last_seen: now,
            requests: 0,
            last_ssdp: None,
            last_soap: None,
            last_http: None,
        });
        c.last_seen = now;
        if !user_agent.is_empty() && c.user_agent != user_agent {
            c.user_agent = user_agent.to_string();
            c.device = device_name(user_agent);
        }
        f(&mut c);
    }

    pub fn request(&self, log: RequestLog, user_agent: &str, soap: bool) {
        let summary = if log.detail.is_empty() { format!("{} {}", log.method, log.path) } else { format!("{} {} [{}]", log.method, log.path, log.detail) };
        self.touch(log.client, user_agent, |c| {
            c.requests += 1;
            let slot = if soap { &mut c.last_soap } else { &mut c.last_http };
            *slot = Some((Instant::now(), if soap { log.detail.clone() } else { summary }));
        });
        self.publish(Event::Request(log));
    }

    pub fn ssdp(&self, peer: Option<IpAddr>, kind: SsdpKind, detail: impl Into<String>, user_agent: &str) {
        let detail = detail.into();
        if let Some(ip) = peer {
            self.touch(ip, user_agent, |c| c.last_ssdp = Some((Instant::now(), detail.clone())));
        }
        self.publish(Event::Ssdp(SsdpLog { at: Local::now(), peer, kind, detail }));
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stream_start(&self, client: IpAddr, user_agent: &str, path: PathBuf, title: String, range_start: u64, range_end: Option<u64>, live: bool) -> Arc<StreamStats> {
        let s = Arc::new(StreamStats {
            id: self.next_stream.fetch_add(1, Relaxed),
            client,
            user_agent: user_agent.to_string(),
            path,
            title,
            range_start,
            range_end,
            live,
            started: Instant::now(),
            started_at: Local::now(),
            file_len: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            state: AtomicU8::new(StreamState::Opening as u8),
            outcome: AtomicU8::new(Outcome::Running as u8),
            last_progress_ms: AtomicU64::new(0),
            disk_ns: AtomicU64::new(0),
            send_ns: AtomicU64::new(0),
            wait_ns: AtomicU64::new(0),
            ended_ms: AtomicU64::new(0),
            finished: AtomicBool::new(false),
            rate_bps: AtomicU64::new(0),
            sampled_bytes: AtomicU64::new(0),
            history: Mutex::new(VecDeque::with_capacity(HISTORY)),
        });
        self.streams.insert(s.id, s.clone());
        self.publish(Event::StreamStart(s.clone()));
        s
    }

    pub fn stream_end(&self, s: &Arc<StreamStats>, outcome: Outcome) {
        if s.finished.swap(true, Relaxed) {
            return;
        }
        s.outcome.store(outcome as u8, Relaxed);
        s.set_state(StreamState::Done);
        s.ended_ms.store(s.now_ms(), Relaxed);
        s.rate_bps.store(0, Relaxed);
        self.publish(Event::StreamEnd(s.clone()));
    }

    /// Once a second: update per-stream throughput and forget streams that
    /// finished more than `keep` ago and clients silent for 30 minutes.
    pub fn sample(&self, elapsed: Duration, keep: Duration) {
        let secs = elapsed.as_secs_f64().max(0.001);
        let mut drop_ids = Vec::new();
        for e in self.streams.iter() {
            let s = e.value();
            if s.is_finished() {
                if s.started.elapsed().saturating_sub(s.age()) > keep {
                    drop_ids.push(s.id);
                }
                continue;
            }
            let total = s.bytes_sent.load(Relaxed);
            let prev = s.sampled_bytes.swap(total, Relaxed);
            let rate = (total.saturating_sub(prev)) as f64 / secs;
            s.rate_bps.store(rate as u64, Relaxed);
            let mut h = s.history.lock();
            if h.len() == HISTORY {
                h.pop_front();
            }
            h.push_back(rate as f32);
        }
        for id in drop_ids {
            self.streams.remove(&id);
        }
        self.clients.retain(|_, c| c.last_seen.elapsed() < Duration::from_secs(1800));
    }

    /// All known streams, newest first.
    pub fn streams(&self) -> Vec<Arc<StreamStats>> {
        let mut v: Vec<_> = self.streams.iter().map(|e| e.value().clone()).collect();
        v.sort_by(|a, b| b.id.cmp(&a.id));
        v
    }

    pub fn active_streams(&self) -> usize {
        self.streams.iter().filter(|e| !e.value().is_finished()).count()
    }

    /// Is anyone currently streaming this file?
    pub fn is_streaming(&self, path: &std::path::Path) -> bool {
        self.streams.iter().any(|e| !e.value().is_finished() && e.value().path == path)
    }

    /// Another instance of the cluster browsed this server for a player: the
    /// player counts as one that browsed here (it may favorite / delete).
    pub fn vouch(&self, ip: IpAddr, detail: &str) {
        self.touch(ip, "", |c| c.last_soap = Some((Instant::now(), detail.to_owned())));
    }

    /// This address has browsed the ContentDirectory recently (clients are
    /// forgotten after 30 minutes of silence).
    pub fn browsed_recently(&self, ip: IpAddr) -> bool {
        self.clients.get(&ip).is_some_and(|c| c.last_soap.is_some())
    }

    pub fn clients(&self) -> Vec<Client> {
        let mut v: Vec<_> = self.clients.iter().map(|e| e.value().clone()).collect();
        v.sort_by(|a, b| b.last_seen.cmp(&a.last_seen));
        v
    }
}

pub fn human_bytes(n: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn human_rate(bps: f64) -> String {
    format!("{}/s", human_bytes(bps as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    const STALL: Duration = Duration::from_secs(5);

    #[test]
    fn stall_classification_distinguishes_waiting_from_stalled() {
        use StreamState::*;
        let long = Duration::from_secs(60);
        let short = Duration::from_secs(1);
        assert_eq!(classify(SendingToClient, Outcome::Running, short, STALL), Health::Flowing);
        assert_eq!(classify(SendingToClient, Outcome::Running, long, STALL), Health::StalledClient);
        assert_eq!(classify(ReadingDisk, Outcome::Running, long, STALL), Health::StalledDisk);
        // a live stream at the tail is never a stall, however long it waits
        assert_eq!(classify(WaitingForData, Outcome::Running, long, STALL), Health::WaitingForData);
        assert_eq!(classify(Done, Outcome::ClientDisconnected, long, STALL), Health::Finished(Outcome::ClientDisconnected));
    }

    #[test]
    fn bottleneck_detection() {
        let ms = Duration::from_millis;
        assert_eq!(bottleneck(ms(10), ms(20)), Bottleneck::Unknown);
        assert_eq!(bottleneck(ms(100), ms(5000)), Bottleneck::Client);
        assert_eq!(bottleneck(ms(5000), ms(100)), Bottleneck::Disk);
        assert_eq!(bottleneck(ms(1000), ms(1500)), Bottleneck::Balanced);
    }

    #[test]
    fn hub_tracks_clients_and_streams() {
        let hub = Hub::new();
        let mut rx = hub.subscribe();
        let ip: IpAddr = "192.168.1.50".parse().unwrap();
        hub.ssdp(Some(ip), SsdpKind::Search, "M-SEARCH ssdp:all", "");
        hub.request(
            RequestLog { at: Local::now(), client: ip, method: "POST".into(), path: "/cd/control".into(), detail: "Browse 0".into(), status: 200, latency: Duration::from_millis(3) },
            "SKYBOX/1.0",
            true,
        );
        let c = &hub.clients()[0];
        assert_eq!(c.device, "SKYBOX VR");
        assert_eq!(c.requests, 1);
        assert_eq!(c.last_soap.as_ref().unwrap().1, "Browse 0");
        assert_eq!(c.last_ssdp.as_ref().unwrap().1, "M-SEARCH ssdp:all");

        let s = hub.stream_start(ip, "SKYBOX/1.0", "a.mkv".into(), "a".into(), 100, Some(199), false);
        s.set_state(StreamState::SendingToClient);
        s.sent(50, Duration::from_millis(1));
        hub.sample(Duration::from_secs(1), Duration::from_secs(60));
        assert_eq!(s.rate_bps.load(Relaxed), 50);
        assert_eq!(s.position(), 150);
        assert_eq!(s.history(), vec![50.0]);
        assert!(hub.is_streaming(std::path::Path::new("a.mkv")));
        hub.stream_end(&s, Outcome::Completed);
        hub.stream_end(&s, Outcome::Error); // second end is ignored
        assert_eq!(s.outcome(), Outcome::Completed);
        assert_eq!(hub.active_streams(), 0);
        // finished streams are kept for a while, then dropped
        hub.sample(Duration::from_secs(1), Duration::from_secs(60));
        assert_eq!(hub.streams().len(), 1);
        hub.sample(Duration::from_secs(1), Duration::ZERO);
        std::thread::sleep(Duration::from_millis(5));
        hub.sample(Duration::from_secs(1), Duration::ZERO);
        assert!(hub.streams().is_empty());

        let mut kinds = Vec::new();
        while let Ok(e) = rx.try_recv() {
            kinds.push(match e {
                Event::Ssdp(_) => "ssdp",
                Event::Request(_) => "req",
                Event::StreamStart(_) => "start",
                Event::StreamEnd(_) => "end",
                Event::Log { .. } => "log",
            });
        }
        assert_eq!(kinds, ["ssdp", "req", "start", "end"]);
    }

    #[test]
    fn formatting() {
        assert_eq!(human_bytes(512), "512 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_rate(3.0 * 1024.0 * 1024.0), "3.0 MiB/s");
        assert_eq!(device_name("Lavf/60.16.100"), "FFmpeg");
        assert_eq!(device_name("Foo/2.0 bar"), "Foo");
    }
}
