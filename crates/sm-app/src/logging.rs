//! Logging: one `tracing` layer that writes the console line, the rotating
//! log file and the in-memory ring buffer behind the log views, and
//! forwards every line as `ManagerEvent::Log`.
//!
//! Lines carry a logger name like the C++ build's `[%n]`: events logged
//! with a `bot = "user [SLUG]"` field use that, everything else uses "sm".

use parking_lot::Mutex;
use sm_core::control::ManagerEvent;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

/// Lines kept for the log views.
pub const LOG_RING_CAPACITY: usize = 500;
const LOG_FILE_MAX_BYTES: u64 = 10 * 1024 * 1024;
const LOG_FILE_BACKUPS: u32 = 3;

const LVL_OFF: u8 = 0;
const LVL_ERROR: u8 = 1;
const LVL_WARN: u8 = 2;
const LVL_INFO: u8 = 3;
const LVL_DEBUG: u8 = 4;
const LVL_TRACE: u8 = 5;

fn level_rank(l: &Level) -> u8 {
    match *l {
        Level::ERROR => LVL_ERROR,
        Level::WARN => LVL_WARN,
        Level::INFO => LVL_INFO,
        Level::DEBUG => LVL_DEBUG,
        Level::TRACE => LVL_TRACE,
    }
}

fn level_name(l: &Level) -> &'static str {
    match *l {
        Level::ERROR => "error",
        Level::WARN => "warning",
        Level::INFO => "info",
        Level::DEBUG => "debug",
        Level::TRACE => "trace",
    }
}

/// Size-rotating log file: `name`, `name.1` … `name.N`.
struct RotatingFile {
    path: PathBuf,
    file: Option<std::fs::File>,
    size: u64,
}

impl RotatingFile {
    fn open(path: &Path) -> Self {
        let file = std::fs::OpenOptions::new().create(true).append(true).open(path).ok();
        let size = file.as_ref().and_then(|f| f.metadata().ok()).map(|m| m.len()).unwrap_or(0);
        Self { path: path.to_path_buf(), file, size }
    }

    fn numbered(&self, n: u32) -> PathBuf {
        let mut s = self.path.as_os_str().to_owned();
        s.push(format!(".{n}"));
        PathBuf::from(s)
    }

    fn rotate(&mut self) {
        self.file = None;
        let _ = std::fs::remove_file(self.numbered(LOG_FILE_BACKUPS));
        for n in (1..LOG_FILE_BACKUPS).rev() {
            let _ = std::fs::rename(self.numbered(n), self.numbered(n + 1));
        }
        let _ = std::fs::rename(&self.path, self.numbered(1));
        *self = Self::open(&self.path);
    }

    fn write_line(&mut self, line: &str) {
        if self.size + line.len() as u64 + 1 > LOG_FILE_MAX_BYTES {
            self.rotate();
        }
        if let Some(f) = self.file.as_mut() {
            if writeln!(f, "{line}").is_ok() {
                self.size += line.len() as u64 + 1;
            }
        }
    }
}

/// Shared log state: level, ring buffer and the event channel.
pub struct LogHub {
    level: AtomicU8,
    console: AtomicBool,
    ring: Mutex<VecDeque<ManagerEvent>>,
    file: Mutex<Option<RotatingFile>>,
    sender: Mutex<Option<broadcast::Sender<ManagerEvent>>>,
}

impl LogHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            level: AtomicU8::new(LVL_INFO),
            console: AtomicBool::new(false),
            ring: Mutex::new(VecDeque::with_capacity(LOG_RING_CAPACITY)),
            file: Mutex::new(None),
            sender: Mutex::new(None),
        })
    }

    /// The layer to install in a `tracing` subscriber.
    pub fn layer(self: &Arc<Self>) -> HubLayer {
        HubLayer { hub: self.clone() }
    }

    /// "trace", "debug", "info", "warn", "error"; "quiet" / "off" / "none"
    /// silence everything. Unknown names mean "info".
    pub fn set_level(&self, name: &str) {
        let lvl = match name.to_ascii_lowercase().as_str() {
            "trace" => LVL_TRACE,
            "debug" => LVL_DEBUG,
            "warn" | "warning" => LVL_WARN,
            "error" | "err" => LVL_ERROR,
            "quiet" | "off" | "none" => LVL_OFF,
            _ => LVL_INFO,
        };
        self.level.store(lvl, Ordering::Relaxed);
    }

    pub fn set_console(&self, on: bool) {
        self.console.store(on, Ordering::Relaxed);
    }

    /// Append to (and rotate) this log file from now on.
    pub fn set_file(&self, path: &Path) {
        *self.file.lock() = Some(RotatingFile::open(path));
    }

    /// Forward every line as `ManagerEvent::Log` on this channel.
    pub fn attach(&self, sender: broadcast::Sender<ManagerEvent>) {
        *self.sender.lock() = Some(sender);
    }

    /// The newest `max` lines, oldest first.
    pub fn recent(&self, max: usize) -> Vec<ManagerEvent> {
        let ring = self.ring.lock();
        ring.iter().skip(ring.len().saturating_sub(max)).cloned().collect()
    }

    fn enabled(&self, level: &Level, target: &str) -> bool {
        let max = self.level.load(Ordering::Relaxed);
        let rank = level_rank(level);
        if rank > max {
            return false;
        }
        // Other crates only get to speak up to info, unless tracing
        let ours = target.starts_with("sm_") || target.starts_with("streamonitor");
        ours || rank <= LVL_INFO || max >= LVL_TRACE
    }

    /// Record one line (also the entry point for tests).
    pub fn record(&self, level: Level, name: &str, message: &str) {
        let now = chrono::Local::now();
        let lvl = level_name(&level);

        if self.console.load(Ordering::Relaxed) {
            let color = match level {
                Level::ERROR => "\x1b[31m",
                Level::WARN => "\x1b[33m",
                Level::INFO => "\x1b[32m",
                Level::DEBUG => "\x1b[36m",
                Level::TRACE => "\x1b[90m",
            };
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "[{}] [{color}{lvl}\x1b[0m] [{name}] {message}", now.format("%H:%M:%S"));
        }
        if let Some(file) = self.file.lock().as_mut() {
            file.write_line(&format!("[{}] [{lvl}] [{name}] {message}", now.format("%Y-%m-%d %H:%M:%S%.3f")));
        }

        let ev = ManagerEvent::Log {
            level: lvl.to_owned(),
            target: name.to_owned(),
            message: message.to_owned(),
            ts_ms: now.timestamp_millis(),
        };
        {
            let mut ring = self.ring.lock();
            if ring.len() >= LOG_RING_CAPACITY {
                ring.pop_front();
            }
            ring.push_back(ev.clone());
        }
        let sender = self.sender.lock().clone();
        if let Some(tx) = sender {
            let _ = tx.send(ev);
        }
    }
}

pub struct HubLayer {
    hub: Arc<LogHub>,
}

#[derive(Default)]
struct LineVisitor {
    message: String,
    bot: Option<String>,
    extra: String,
}

impl Visit for LineVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "message" => self.message.push_str(value),
            "bot" => self.bot = Some(value.to_owned()),
            name => {
                let _ = write!(self.extra, " {name}={value}");
            }
        }
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        match field.name() {
            "message" => {
                let _ = write!(self.message, "{value:?}");
            }
            "bot" => self.bot = Some(format!("{value:?}")),
            name => {
                let _ = write!(self.extra, " {name}={value:?}");
            }
        }
    }
}

impl<S: Subscriber> Layer<S> for HubLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        if !self.hub.enabled(meta.level(), meta.target()) {
            return;
        }
        let mut v = LineVisitor::default();
        event.record(&mut v);
        v.message.push_str(&v.extra);
        self.hub.record(*meta.level(), v.bot.as_deref().unwrap_or("sm"), &v.message);
    }
}

/// Install the global subscriber: console (optional), `streamonitor.log` in
/// `log_dir` and the ring buffer. Safe to call once per process; a second
/// call only returns a hub that is not installed.
pub fn init_logging(log_dir: &Path, console: bool) -> Arc<LogHub> {
    let hub = LogHub::new();
    hub.set_console(console);
    let _ = std::fs::create_dir_all(log_dir);
    hub.set_file(&log_dir.join("streamonitor.log"));
    let _ = tracing_subscriber::registry().with(hub.layer()).try_init();
    hub
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_the_newest_lines() {
        let hub = LogHub::new();
        for i in 0..(LOG_RING_CAPACITY + 10) {
            hub.record(Level::INFO, "sm", &format!("line {i}"));
        }
        let all = hub.recent(usize::MAX);
        assert_eq!(all.len(), LOG_RING_CAPACITY);
        let last = hub.recent(2);
        match (&last[0], &last[1]) {
            (ManagerEvent::Log { message: a, .. }, ManagerEvent::Log { message: b, level, target, .. }) => {
                assert_eq!(a, &format!("line {}", LOG_RING_CAPACITY + 8));
                assert_eq!(b, &format!("line {}", LOG_RING_CAPACITY + 9));
                assert_eq!((level.as_str(), target.as_str()), ("info", "sm"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn layer_filters_names_and_forwards() {
        let hub = LogHub::new();
        let (tx, mut rx) = broadcast::channel(16);
        hub.attach(tx);
        let subscriber = tracing_subscriber::registry().with(hub.layer());
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(bot = %"alice [SC]", "Status: {} → {}", "Offline", "Public");
            tracing::debug!("hidden at info level");
            tracing::warn!(code = 7, "plain");
            hub.set_level("debug");
            tracing::debug!("now visible");
            tracing::debug!(target: "hyper::client", "other crates stay quiet at debug");
            hub.set_level("off");
            tracing::error!("silenced");
        });
        let lines: Vec<(String, String, String)> = hub
            .recent(10)
            .into_iter()
            .map(|e| match e {
                ManagerEvent::Log { level, target, message, .. } => (level, target, message),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(
            lines,
            vec![
                ("info".to_owned(), "alice [SC]".to_owned(), "Status: Offline → Public".to_owned()),
                ("warning".to_owned(), "sm".to_owned(), "plain code=7".to_owned()),
                ("debug".to_owned(), "sm".to_owned(), "now visible".to_owned()),
            ]
        );
        assert!(matches!(rx.try_recv(), Ok(ManagerEvent::Log { .. })));
    }

    #[test]
    fn file_rotation() {
        let dir = crate::paths::test_dir("logrot");
        let path = dir.join("streamonitor.log");
        let mut f = RotatingFile::open(&path);
        f.write_line("first");
        f.size = LOG_FILE_MAX_BYTES; // pretend it is full
        f.write_line("second");
        assert_eq!(std::fs::read_to_string(dir.join("streamonitor.log.1")).unwrap(), "first\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "second\n");
        let _ = std::fs::remove_dir_all(dir);
    }
}
