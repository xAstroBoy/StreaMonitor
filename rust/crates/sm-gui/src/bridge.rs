//! Glue between the UI thread and the async world.
//!
//! The UI thread never awaits and never does I/O. It reads
//! `Control::snapshot()` when the `dirty` flag is set and hands every
//! action to the tokio runtime; results come back as toasts.

use eframe::egui;
use parking_lot::Mutex;
use sm_core::control::{Control, CtlResult, DiskUsage, ManagerEvent};
use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const MAX_LOG_LINES: usize = 20_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LogLevel {
    Trace,
    Debug,
    Info,
    Warn,
    Error,
}
impl LogLevel {
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "trace" => Self::Trace,
            "debug" => Self::Debug,
            "warn" | "warning" => Self::Warn,
            "error" | "err" | "critical" => Self::Error,
            _ => Self::Info,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::Trace => "TRACE",
            Self::Debug => "DEBUG",
            Self::Info => "INFO",
            Self::Warn => "WARN",
            Self::Error => "ERROR",
        }
    }
}

pub struct LogLine {
    pub level: LogLevel,
    pub target: String,
    pub message: String,
    pub time: String,
    /// Lower-cased "target message" for filtering.
    pub haystack: String,
}

#[derive(Default)]
pub struct LogStore {
    pub lines: VecDeque<LogLine>,
    /// Bumped on every change so the view knows when to re-filter.
    pub generation: u64,
    /// Total lines ever dropped from the front (keeps filtered indices valid).
    pub dropped: u64,
}
impl LogStore {
    fn push(&mut self, ev: &ManagerEvent) {
        if let ManagerEvent::Log { level, target, message, ts_ms } = ev {
            let time = chrono::DateTime::from_timestamp_millis(*ts_ms)
                .map(|t| t.with_timezone(&chrono::Local).format("%H:%M:%S").to_string())
                .unwrap_or_default();
            let mut haystack = String::with_capacity(target.len() + message.len() + 1);
            haystack.push_str(&target.to_lowercase());
            haystack.push(' ');
            haystack.push_str(&message.to_lowercase());
            self.lines.push_back(LogLine {
                level: LogLevel::parse(level),
                target: target.clone(),
                message: message.clone(),
                time,
                haystack,
            });
            while self.lines.len() > MAX_LOG_LINES {
                self.lines.pop_front();
                self.dropped += 1;
            }
            self.generation += 1;
        }
    }
    pub fn clear(&mut self) {
        self.dropped += self.lines.len() as u64;
        self.lines.clear();
        self.generation += 1;
    }
}

#[derive(Clone)]
pub struct Toast {
    pub text: String,
    pub error: bool,
    pub at: Instant,
}

pub struct Bridge {
    pub ctl: Arc<dyn Control>,
    pub rt: tokio::runtime::Handle,
    pub ctx: egui::Context,
    /// Bot/group state changed; the UI should take a new snapshot.
    pub dirty: AtomicBool,
    pub config_dirty: AtomicBool,
    pub logs: Mutex<LogStore>,
    /// Only repaint for log lines while the log panel is on screen.
    pub log_visible: AtomicBool,
    pub toasts: Mutex<Vec<Toast>>,
    pub busy: AtomicUsize,
    pub disk: Mutex<Option<(DiskUsage, Instant)>>,
    disk_running: AtomicBool,
    /// Set once shutdown() has completed and the window may close.
    pub shutdown_done: AtomicBool,
}

impl Bridge {
    pub fn new(ctl: Arc<dyn Control>, rt: tokio::runtime::Handle, ctx: egui::Context) -> Arc<Self> {
        let b = Arc::new(Self {
            ctl,
            rt,
            ctx,
            dirty: AtomicBool::new(true),
            config_dirty: AtomicBool::new(true),
            logs: Mutex::new(LogStore::default()),
            log_visible: AtomicBool::new(false),
            toasts: Mutex::new(Vec::new()),
            busy: AtomicUsize::new(0),
            disk: Mutex::new(None),
            disk_running: AtomicBool::new(false),
            shutdown_done: AtomicBool::new(false),
        });
        b.spawn_event_pump();
        b
    }

    fn spawn_event_pump(self: &Arc<Self>) {
        let me = Arc::clone(self);
        self.rt.spawn(async move {
            // Backlog first, off the UI thread.
            {
                let recent = me.ctl.recent_logs(MAX_LOG_LINES);
                let mut logs = me.logs.lock();
                for ev in &recent {
                    logs.push(ev);
                }
            }
            let mut rx = me.ctl.subscribe();
            loop {
                match rx.recv().await {
                    Ok(ev) => me.on_event(ev),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        me.dirty.store(true, Ordering::Relaxed);
                        me.ctx.request_repaint_after(Duration::from_millis(100));
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    fn on_event(&self, ev: ManagerEvent) {
        match &ev {
            ManagerEvent::Log { .. } => {
                self.logs.lock().push(&ev);
                if self.log_visible.load(Ordering::Relaxed) {
                    self.ctx.request_repaint_after(Duration::from_millis(200));
                }
            }
            ManagerEvent::ConfigSaved => {
                self.config_dirty.store(true, Ordering::Relaxed);
                self.ctx.request_repaint_after(Duration::from_millis(100));
            }
            _ => {
                // Coalesce bursts: many events inside 100 ms cause one repaint.
                self.dirty.store(true, Ordering::Relaxed);
                self.ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }

    pub fn toast(&self, text: impl Into<String>, error: bool) {
        let mut t = self.toasts.lock();
        t.push(Toast { text: text.into(), error, at: Instant::now() });
        if t.len() > 6 {
            t.remove(0);
        }
        drop(t);
        self.ctx.request_repaint();
    }

    /// Run a control action on the runtime. `Ok(msg)` with a non-empty
    /// message and every `Err` become toasts.
    pub fn act<F, Fut>(self: &Arc<Self>, label: impl Into<String>, f: F)
    where
        F: FnOnce(Arc<dyn Control>) -> Fut + Send + 'static,
        Fut: Future<Output = CtlResult<String>> + Send + 'static,
    {
        let me = Arc::clone(self);
        let label = label.into();
        self.busy.fetch_add(1, Ordering::Relaxed);
        self.rt.spawn(async move {
            let res = f(Arc::clone(&me.ctl)).await;
            me.busy.fetch_sub(1, Ordering::Relaxed);
            match res {
                Ok(msg) if !msg.is_empty() => me.toast(msg, false),
                Ok(_) => {}
                Err(e) => me.toast(format!("{label}: {e}"), true),
            }
            me.dirty.store(true, Ordering::Relaxed);
            me.ctx.request_repaint();
        });
    }

    /// Refresh disk usage in the background if the cached value is older
    /// than `max_age`.
    pub fn refresh_disk(self: &Arc<Self>, max_age: Duration) {
        let fresh = self.disk.lock().as_ref().is_some_and(|(_, at)| at.elapsed() < max_age);
        if fresh || self.disk_running.swap(true, Ordering::AcqRel) {
            return;
        }
        let me = Arc::clone(self);
        self.rt.spawn(async move {
            let du = me.ctl.disk_usage().await;
            *me.disk.lock() = Some((du, Instant::now()));
            me.disk_running.store(false, Ordering::Release);
            me.ctx.request_repaint();
        });
    }

    pub fn disk_refreshing(&self) -> bool {
        self.disk_running.load(Ordering::Relaxed)
    }
}
