//! Scan + multi-threaded processing engine (the non-UI half of the C++
//! `tt::App`). Shared between the egui front-end and the headless CLI.
//!
//! Pipeline per video:
//!   1. Not MKV / fake MKV -> stream-copy remux to real Matroska
//!   2. MKV with broken timestamps / no index -> remux in place
//!   3. Generate the contact sheet
//!   4. Embed it as cover art (or fix existing cover metadata)
//!   5. VR folder -> side-by-side stereo metadata
//!   6. Write the global `THUMBNAILED=done` tag
//! Steps 4-6 are collected into one [`MkvEdits`] batch and applied in a
//! single pass over the file.

use crate::config::{Config, MAX_THREADS};
use crate::contact_sheet::{self, ThumbnailConfig};
use crate::media::{self, MkvEdits};
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering::SeqCst};
use std::sync::Arc;
use std::time::Instant;

/// Video extensions to look for.
pub const VIDEO_EXTS: [&str; 9] = [
    "mp4", "mkv", "ts", "avi", "mov", "flv", "wmv", "webm", "m4v",
];

const LOG_CAP: usize = 2000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ContainerType {
    /// `.mkv` with a real EBML header — embed-ready
    RealMkv = 0,
    /// `.mkv` but actually MP4 inside — needs remux
    FakeMkv = 1,
    /// `.mp4` / `.ts` / etc — needs remux to MKV
    Other = 2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Failed,
    Done,
    Pending,
}

#[derive(Debug, Clone)]
pub struct VideoEntry {
    pub video_path: PathBuf,
    /// Expected sidecar thumbnail path.
    pub thumb_path: PathBuf,
    /// Path relative to the scan root, for display.
    pub rel_display: String,
    pub container: ContainerType,
    pub file_size: i64,
    pub has_thumb: bool,
    pub has_cover_embed: bool,
    pub cover_probed: bool,
    /// Has the THUMBNAILED metadata tag (definitive processed marker).
    pub has_tag: bool,
    pub ts_fixed: bool,
    pub remuxed: bool,
    pub processed: bool,
    pub failed: bool,
    pub regen_queued: bool,
    /// A worker picked this entry up during the current run.
    pub started: bool,
    pub error_msg: String,
}

impl VideoEntry {
    pub fn new(video_path: PathBuf, rel_display: String, container: ContainerType) -> Self {
        let thumb_path = thumb_path_for_video(&video_path);
        Self {
            video_path,
            thumb_path,
            rel_display,
            container,
            file_size: 0,
            has_thumb: false,
            has_cover_embed: false,
            cover_probed: false,
            has_tag: false,
            ts_fixed: false,
            remuxed: false,
            processed: false,
            failed: false,
            regen_queued: false,
            started: false,
            error_msg: String::new(),
        }
    }

    /// Done = processed this session OR tagged by a previous run. Files with
    /// an existing cover but no tag are Pending (need full reprocessing).
    pub fn status(&self) -> Status {
        if self.failed {
            Status::Failed
        } else if self.processed || self.has_tag {
            Status::Done
        } else {
            Status::Pending
        }
    }

    /// Should a generation run pick this entry up?
    pub fn needs_work(&self) -> bool {
        !self.processed && !(self.has_tag && !self.regen_queued)
    }
}

// ── Pure helpers ────────────────────────────────────────────────────

pub fn is_video_file(p: &Path) -> bool {
    p.extension()
        .map(|e| {
            let e = e.to_string_lossy().to_lowercase();
            VIDEO_EXTS.contains(&e.as_str())
        })
        .unwrap_or(false)
}

pub fn thumb_path_for_video(video: &Path) -> PathBuf {
    video.with_extension("jpg")
}

/// Leftover temp files of an interrupted remux must not be scanned.
pub fn is_temp_remux_file(p: &Path) -> bool {
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let name = p
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    (stem.len() > 8 && stem.ends_with("~remuxed")) || name.contains(".remux.mkv")
}

pub fn format_size(bytes: i64) -> String {
    if bytes <= 0 {
        "0 B".to_string()
    } else if bytes >= 1_073_741_824 {
        format!("{:.2} GB", bytes as f64 / 1_073_741_824.0)
    } else if bytes >= 1_048_576 {
        format!("{:.1} MB", bytes as f64 / 1_048_576.0)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

/// `1h02m03s` / `2m03s` / `3s`
pub fn format_eta(secs: i64) -> String {
    let secs = secs.max(0);
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

/// Queue order: real MKV first (no remux = stable I/O), then fake MKV, then
/// other containers; within each group largest files first.
pub fn sort_videos(videos: &mut [VideoEntry]) {
    videos.sort_by(|a, b| {
        a.container
            .cmp(&b.container)
            .then(b.file_size.cmp(&a.file_size))
    });
}

/// Indices of entries that need work, in queue order.
pub fn build_work_queue(videos: &[VideoEntry]) -> Vec<usize> {
    let mut items: Vec<usize> = (0..videos.len())
        .filter(|&i| videos[i].needs_work())
        .collect();
    items.sort_by(|&a, &b| {
        videos[a]
            .container
            .cmp(&videos[b].container)
            .then(videos[b].file_size.cmp(&videos[a].file_size))
    });
    items
}

/// Log filter: level 0 = all, 1 = tagged lines, 2 = warnings + errors,
/// 3 = errors only; `filter_lower` is a lower-cased substring filter.
pub fn log_line_visible(line: &str, level: i32, filter_lower: &str) -> bool {
    let err = line.contains("[ERROR]");
    let warn = line.contains("[WARNING]");
    let pass = match level {
        1 => line.contains("[INFO]") || line.contains("[OK]") || warn || err,
        2 => warn || err,
        3 => err,
        _ => true,
    };
    pass && (filter_lower.is_empty() || line.to_lowercase().contains(filter_lower))
}

/// Rolling-window ETA: speed is re-sampled every 5 s and smoothed
/// 70% new / 30% old to prevent jumps.
#[derive(Debug, Default, Clone)]
pub struct EtaTracker {
    last_bytes: i64,
    since_snapshot: f64,
    rolling_bps: f64,
}

impl EtaTracker {
    /// `dt` = seconds since the previous call, `elapsed` = seconds since the
    /// run started. Returns the estimated seconds remaining.
    pub fn update(&mut self, done_bytes: i64, total_bytes: i64, dt: f64, elapsed: f64) -> Option<i64> {
        if done_bytes <= 0 || total_bytes <= 0 {
            return None;
        }
        self.since_snapshot += dt;
        if self.since_snapshot >= 5.0 || self.rolling_bps <= 0.0 {
            let window = if self.rolling_bps <= 0.0 && self.last_bytes == 0 {
                elapsed
            } else {
                self.since_snapshot
            };
            let delta = done_bytes - self.last_bytes;
            let new_bps = delta as f64 / window.max(0.001);
            self.rolling_bps = if self.rolling_bps > 0.0 {
                self.rolling_bps * 0.3 + new_bps * 0.7
            } else {
                new_bps
            };
            self.last_bytes = done_bytes;
            self.since_snapshot = 0.0;
        }
        let bps = if self.rolling_bps > 0.0 {
            self.rolling_bps
        } else {
            done_bytes as f64 / elapsed.max(0.001)
        };
        Some(((total_bytes - done_bytes) as f64 / bps.max(1.0)) as i64)
    }
}

// ── Shared engine state ─────────────────────────────────────────────

#[derive(Debug, Clone, Default)]
pub struct ThreadSnapshot {
    pub active: bool,
    pub file_path: String,
    pub action: String,
    pub sub_action: String,
    pub file_size: i64,
    pub bytes_processed: i64,
    pub elapsed: f64,
}

struct ThreadInner {
    file_path: String,
    action: String,
    sub_action: String,
    file_size: i64,
    start: Instant,
}

/// Per-thread live status.
pub struct ThreadProgress {
    active: AtomicBool,
    bytes_processed: AtomicI64,
    inner: Mutex<ThreadInner>,
}

impl ThreadProgress {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            bytes_processed: AtomicI64::new(0),
            inner: Mutex::new(ThreadInner {
                file_path: String::new(),
                action: String::new(),
                sub_action: String::new(),
                file_size: 0,
                start: Instant::now(),
            }),
        }
    }

    fn clear(&self) {
        self.active.store(false, SeqCst);
        self.bytes_processed.store(0, SeqCst);
        let mut g = self.inner.lock();
        g.file_path.clear();
        g.action.clear();
        g.sub_action.clear();
        g.file_size = 0;
    }

    fn set(&self, file: &str, action: &str, sub: &str, fsize: i64) {
        let mut g = self.inner.lock();
        g.file_path = file.to_string();
        g.action = action.to_string();
        g.sub_action = sub.to_string();
        if fsize > 0 {
            g.file_size = fsize;
            g.start = Instant::now();
        }
    }

    pub fn snapshot(&self) -> ThreadSnapshot {
        let active = self.active.load(SeqCst);
        let g = self.inner.lock();
        ThreadSnapshot {
            active,
            file_path: g.file_path.clone(),
            action: g.action.clone(),
            sub_action: g.sub_action.clone(),
            file_size: g.file_size,
            bytes_processed: self.bytes_processed.load(SeqCst),
            elapsed: if active && g.file_size > 0 {
                g.start.elapsed().as_secs_f64()
            } else {
                0.0
            },
        }
    }
}

/// Live-updatable settings (changes apply to the next file).
pub struct Settings {
    pub thumbnail_width: AtomicI32,
    pub thumbnail_columns: AtomicI32,
    pub thumbnail_rows: AtomicI32,
    pub embed_in_video: AtomicBool,
    pub thread_count: AtomicI32,
}

pub struct Engine {
    pub settings: Settings,
    pub videos: Mutex<Vec<VideoEntry>>,
    log: Mutex<VecDeque<String>>,
    /// Mirror log lines to stdout (headless mode).
    pub echo_log: AtomicBool,

    // Scan state
    pub scanning: AtomicBool,
    pub scanned: AtomicBool,
    pub scan_progress: AtomicI32,
    pub total_videos: AtomicI32,
    pub with_thumb: AtomicI32,
    pub without_thumb: AtomicI32,

    // Generation state
    pub working: AtomicBool,
    pub cancel_work: AtomicBool,
    pub processed_count: AtomicI32,
    pub total_to_process: AtomicI32,
    next_idx: AtomicI32,
    pub generated: AtomicI32,
    pub errors: AtomicI32,
    pub remuxed_count: AtomicI32,
    pub embedded_count: AtomicI32,
    pub vr_count: AtomicI32,
    pub active_workers: AtomicI32,
    pub bytes_processed: AtomicI64,
    pub total_bytes: AtomicI64,
    pub current_file: Mutex<String>,
    pub start_time: Mutex<Instant>,
    pub thread_progress: Vec<ThreadProgress>,
    /// One shared, pre-sorted queue per run (the C++ version rebuilt it in
    /// every worker, which could desync workers spawned mid-run).
    queue: Mutex<Arc<Vec<usize>>>,
    handles: Mutex<Vec<std::thread::JoinHandle<()>>>,
}

impl Engine {
    pub fn new(cfg: &Config) -> Arc<Self> {
        Arc::new(Self {
            settings: Settings {
                thumbnail_width: AtomicI32::new(cfg.thumbnail_width),
                thumbnail_columns: AtomicI32::new(cfg.thumbnail_columns),
                thumbnail_rows: AtomicI32::new(cfg.thumbnail_rows),
                embed_in_video: AtomicBool::new(cfg.embed_in_video),
                thread_count: AtomicI32::new(cfg.thread_count),
            },
            videos: Mutex::new(Vec::new()),
            log: Mutex::new(VecDeque::new()),
            echo_log: AtomicBool::new(false),
            scanning: AtomicBool::new(false),
            scanned: AtomicBool::new(false),
            scan_progress: AtomicI32::new(0),
            total_videos: AtomicI32::new(0),
            with_thumb: AtomicI32::new(0),
            without_thumb: AtomicI32::new(0),
            working: AtomicBool::new(false),
            cancel_work: AtomicBool::new(false),
            processed_count: AtomicI32::new(0),
            total_to_process: AtomicI32::new(0),
            next_idx: AtomicI32::new(0),
            generated: AtomicI32::new(0),
            errors: AtomicI32::new(0),
            remuxed_count: AtomicI32::new(0),
            embedded_count: AtomicI32::new(0),
            vr_count: AtomicI32::new(0),
            active_workers: AtomicI32::new(0),
            bytes_processed: AtomicI64::new(0),
            total_bytes: AtomicI64::new(0),
            current_file: Mutex::new(String::new()),
            start_time: Mutex::new(Instant::now()),
            thread_progress: (0..MAX_THREADS).map(|_| ThreadProgress::new()).collect(),
            queue: Mutex::new(Arc::new(Vec::new())),
            handles: Mutex::new(Vec::new()),
        })
    }

    // ── Log ─────────────────────────────────────────────────────────

    pub fn add_log(&self, line: impl Into<String>) {
        let line = line.into();
        if self.echo_log.load(SeqCst) {
            println!("{line}");
        }
        let mut log = self.log.lock();
        log.push_back(line);
        while log.len() > LOG_CAP {
            log.pop_front();
        }
    }

    pub fn with_log<R>(&self, f: impl FnOnce(&VecDeque<String>) -> R) -> R {
        f(&self.log.lock())
    }

    pub fn clear_log(&self) {
        self.log.lock().clear();
    }

    // ── Scan ────────────────────────────────────────────────────────

    /// Launch a background scan of `root`. No-op while scanning/working.
    pub fn start_scan(self: &Arc<Self>, root: &str) {
        if self.scanning.load(SeqCst) || self.working.load(SeqCst) {
            return;
        }
        self.join_finished();
        self.videos.lock().clear();
        self.total_videos.store(0, SeqCst);
        self.with_thumb.store(0, SeqCst);
        self.without_thumb.store(0, SeqCst);
        self.generated.store(0, SeqCst);
        self.errors.store(0, SeqCst);
        self.scan_progress.store(0, SeqCst);
        self.scanned.store(false, SeqCst);

        let root_path = PathBuf::from(root);
        if !root_path.is_dir() {
            self.add_log(format!("[ERROR] Not a valid directory: {root}"));
            return;
        }
        self.add_log(format!("[INFO] Scanning {} ...", root_path.display()));
        self.scanning.store(true, SeqCst);

        let me = Arc::clone(self);
        let h = std::thread::spawn(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                me.scan_worker(&root_path)
            }));
            if res.is_err() {
                me.add_log("[ERROR] Scan failed: unknown error");
            }
            me.scanning.store(false, SeqCst);
        });
        self.handles.lock().push(h);
    }

    fn scan_worker(&self, root: &Path) {
        let mut count = 0;
        let mut w_thumb = 0;
        let mut wo_thumb = 0;

        // Iterative recursive walk; unreadable directories are skipped.
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&dir) else { continue };
            for entry in rd.flatten() {
                let path = entry.path();
                let Ok(ft) = entry.file_type() else { continue };
                if ft.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !ft.is_file() || !is_video_file(&path) || is_temp_remux_file(&path) {
                    continue;
                }

                // Verify actual container type — don't trust the extension!
                let is_mkv = path
                    .extension()
                    .map(|e| e.to_string_lossy().eq_ignore_ascii_case("mkv"))
                    .unwrap_or(false);
                let container = if !is_mkv {
                    ContainerType::Other
                } else if media::is_real_matroska(&path) {
                    ContainerType::RealMkv
                } else {
                    ContainerType::FakeMkv
                };
                let rel = path
                    .strip_prefix(root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .into_owned();
                let mut ve = VideoEntry::new(path.clone(), rel, container);
                ve.has_thumb = ve.thumb_path.exists();

                // For real MKV files, check embedded cover art and the
                // definitive THUMBNAILED tag (one metadata-only probe).
                if container == ContainerType::RealMkv {
                    if let Ok(info) = media::probe(&path) {
                        ve.has_cover_embed = info.has_cover_art();
                        ve.has_tag = info.has_processed_tag();
                    }
                    ve.cover_probed = true;
                }
                ve.file_size = entry.metadata().map(|m| m.len() as i64).unwrap_or(0);

                count += 1;
                if ve.has_tag || ve.has_thumb || ve.has_cover_embed {
                    w_thumb += 1;
                } else {
                    wo_thumb += 1;
                }
                // Push into the shared list (the GUI shows it live)
                self.videos.lock().push(ve);
                self.scan_progress.store(count, SeqCst);
            }
        }

        // Finalize — same order as the work queue
        sort_videos(&mut self.videos.lock());
        self.total_videos.store(count, SeqCst);
        self.with_thumb.store(w_thumb, SeqCst);
        self.without_thumb.store(wo_thumb, SeqCst);
        self.scanned.store(true, SeqCst);
        self.scanning.store(false, SeqCst);
        self.add_log(format!(
            "[OK] Found {count} videos ({w_thumb} with thumbnails, {wo_thumb} missing)"
        ));
    }

    // ── Generation ──────────────────────────────────────────────────

    /// Queue every entry for regeneration.
    pub fn queue_all_for_regen(&self) {
        for v in self.videos.lock().iter_mut() {
            v.regen_queued = true;
        }
        self.add_log("[INFO] Queued ALL files for thumbnail regeneration");
    }

    pub fn start_generation(self: &Arc<Self>) {
        if self.working.load(SeqCst) {
            return;
        }
        self.join_finished();
        self.cancel_work.store(false, SeqCst);
        for a in [
            &self.processed_count,
            &self.generated,
            &self.errors,
            &self.remuxed_count,
            &self.embedded_count,
            &self.vr_count,
            &self.next_idx,
        ] {
            a.store(0, SeqCst);
        }
        self.bytes_processed.store(0, SeqCst);

        // Count unprocessed videos and total bytes. Tagged files (processed
        // by a previous run) are marked done unless queued for regeneration.
        let mut skipped = 0;
        let mut total_b = 0i64;
        let queue = {
            let mut videos = self.videos.lock();
            for v in videos.iter_mut() {
                v.started = false;
                if !v.processed && v.has_tag && !v.regen_queued {
                    v.processed = true; // UI shows it as Done
                    skipped += 1;
                }
            }
            let q = build_work_queue(&videos);
            for &i in &q {
                total_b += videos[i].file_size;
            }
            q
        };
        let count = queue.len() as i32;
        self.total_to_process.store(count, SeqCst);
        self.total_bytes.store(total_b, SeqCst);

        if skipped > 0 {
            self.add_log(format!(
                "[INFO] Skipped {skipped} already-processed files (THUMBNAILED tag found)"
            ));
        }
        if count == 0 {
            self.add_log("[INFO] Nothing to process — all videos done");
            return;
        }

        let num_threads = self
            .settings
            .thread_count
            .load(SeqCst)
            .clamp(1, MAX_THREADS as i32);
        self.add_log(format!(
            "[INFO] Processing {count} videos with {num_threads} threads..."
        ));

        *self.queue.lock() = Arc::new(queue);
        self.working.store(true, SeqCst);
        *self.start_time.lock() = Instant::now();
        for tp in &self.thread_progress {
            tp.clear();
        }
        self.active_workers.store(num_threads, SeqCst);
        for t in 0..num_threads as usize {
            self.spawn_worker(t);
        }
    }

    /// Change the worker count. Increases spawn new workers immediately;
    /// decreases let surplus workers exit after their current file.
    pub fn set_thread_count(self: &Arc<Self>, threads: i32) {
        let threads = threads.clamp(1, MAX_THREADS as i32);
        let old = self.settings.thread_count.swap(threads, SeqCst);
        if self.working.load(SeqCst) && threads > old {
            for t in old.max(0) as usize..threads as usize {
                // Only spawn if this slot isn't already active
                if !self.thread_progress[t].active.load(SeqCst) {
                    self.active_workers.fetch_add(1, SeqCst);
                    self.spawn_worker(t);
                    self.add_log(format!("[INFO] Spawned new worker thread {}", t + 1));
                }
            }
        }
    }

    fn spawn_worker(self: &Arc<Self>, idx: usize) {
        // Mark active before the thread starts so a slot is never spawned twice.
        self.thread_progress[idx].active.store(true, SeqCst);
        let me = Arc::clone(self);
        let h = std::thread::spawn(move || {
            let res =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me.worker_loop(idx)));
            if res.is_err() {
                me.add_log(format!("[ERROR] Worker {} crashed", idx + 1));
                me.errors.fetch_add(1, SeqCst);
            }
            me.thread_progress[idx].clear();
            me.worker_exit();
        });
        self.handles.lock().push(h);
    }

    fn cancelled(&self) -> bool {
        self.cancel_work.load(SeqCst)
    }

    fn worker_loop(&self, tidx: usize) {
        let queue = Arc::clone(&self.queue.lock());
        let tp = &self.thread_progress[tidx];

        while !self.cancelled() {
            // Thread count reduced -> exit gracefully BETWEEN files
            if tidx as i32 >= self.settings.thread_count.load(SeqCst) {
                self.add_log(format!(
                    "[INFO] Thread {} exiting (thread count reduced)",
                    tidx + 1
                ));
                break;
            }
            let my = self.next_idx.fetch_add(1, SeqCst);
            if my < 0 || my as usize >= queue.len() {
                break;
            }
            if !self.process_one(queue[my as usize], tp) {
                break; // cancelled mid-file
            }
        }
    }

    /// Process one video. Returns false when the run was cancelled mid-file.
    fn process_one(&self, idx: usize, tp: &ThreadProgress) -> bool {
        // Read settings FRESH for each file (allows live config changes)
        let tc = ThumbnailConfig {
            width: self.settings.thumbnail_width.load(SeqCst),
            columns: self.settings.thumbnail_columns.load(SeqCst),
            rows: self.settings.thumbnail_rows.load(SeqCst),
            ..Default::default()
        };
        let do_embed = self.settings.embed_in_video.load(SeqCst);

        let (mut video, mut thumb, mut already_has_jpg, fsize, orig_container) = {
            let mut videos = self.videos.lock();
            let v = &mut videos[idx];
            v.started = true;
            (
                v.video_path.clone(),
                v.thumb_path.clone(),
                v.has_thumb,
                v.file_size,
                v.container,
            )
        };
        let orig_video_str = video.to_string_lossy().into_owned(); // for VR folder detection
        let vs = |p: &Path| p.to_string_lossy().into_owned();
        let mut video_str = vs(&video);

        tp.bytes_processed.store(0, SeqCst);
        tp.set(&video_str, "Starting", &format_size(fsize), fsize);
        *self.current_file.lock() = video_str.clone();

        let log_cb = |msg: &str| self.add_log(format!("  {msg}"));
        let cancel_cb = || self.cancelled();
        let progress_cb = |bytes: i64| tp.bytes_processed.store(bytes, SeqCst);

        self.add_log(format!(
            "[INFO] Processing: {video_str} ({})",
            format_size(fsize)
        ));

        let mut ts_fixed = false;
        let mut was_remuxed = false;

        // ── STEP 1: Ensure real Matroska container ──────────────────
        if self.cancelled() {
            return false;
        }
        if orig_container != ContainerType::RealMkv {
            tp.set(&video_str, "Remuxing", "Converting to MKV...", 0);
            tp.bytes_processed.store(0, SeqCst);
            self.add_log(format!("[INFO] Remuxing to MKV: {video_str}"));
            let Some(mkv) = media::ensure_real_mkv(&video, &log_cb, &cancel_cb, &progress_cb)
            else {
                if self.cancelled() {
                    let _ = std::fs::remove_file(media::remux_temp_path(&video));
                    return false;
                }
                // Clean up orphaned temp and thumbnail files
                let _ = std::fs::remove_file(media::remux_temp_path(&video));
                if !already_has_jpg {
                    let _ = std::fs::remove_file(&thumb);
                }
                {
                    let mut videos = self.videos.lock();
                    videos[idx].processed = true;
                    videos[idx].failed = true;
                    videos[idx].error_msg = "Remux failed".into();
                }
                self.errors.fetch_add(1, SeqCst);
                self.add_log(format!(
                    "[ERROR] {video_str} — remux failed, cleaned up temp files"
                ));
                self.processed_count.fetch_add(1, SeqCst);
                self.bytes_processed.fetch_add(fsize, SeqCst);
                return true;
            };
            was_remuxed = true;
            ts_fixed = true; // remux inherently normalises DTS/PTS
            self.remuxed_count.fetch_add(1, SeqCst);
            tp.set(&video_str, "Remuxed", "Done", 0);

            // Update paths if the extension changed (e.g. .mp4 -> .mkv)
            let mut videos = self.videos.lock();
            if mkv != video {
                let new_thumb = thumb_path_for_video(&mkv);
                videos[idx].video_path = mkv.clone();
                videos[idx].thumb_path = new_thumb.clone();
                video = mkv;
                thumb = new_thumb;
                video_str = vs(&video);
            }
            videos[idx].container = ContainerType::RealMkv;
            videos[idx].remuxed = true;
        }

        // ── STEP 2: Timestamps / index broken? -> remux ─────────────
        if self.cancelled() {
            return false;
        }
        if !was_remuxed {
            tp.set(&video_str, "Checking", "Analyzing timestamps...", 0);
            if media::has_timestamp_issues(&video, &log_cb) {
                tp.set(&video_str, "Fixing TS", "Remuxing to fix timestamps...", 0);
                tp.bytes_processed.store(0, SeqCst);
                self.add_log(format!(
                    "[INFO] Timestamps broken → remuxing to fix: {video_str}"
                ));
                if media::fix_timestamps(&video, &log_cb, &cancel_cb, &progress_cb) {
                    ts_fixed = true;
                    self.remuxed_count.fetch_add(1, SeqCst);
                } else if self.cancelled() {
                    return false;
                } else {
                    self.add_log(format!("[WARNING] TS fix failed: {video_str}"));
                }
            }
        }

        // ── STEP 3: Has thumbnail? -> No -> generate it ─────────────
        if self.cancelled() {
            return false;
        }
        let (regen_requested, file_has_tag) = {
            let videos = self.videos.lock();
            (videos[idx].regen_queued, videos[idx].has_tag)
        };
        let mut is_regen = regen_requested;
        // An untagged file was never fully processed: regenerate the
        // thumbnail, re-embed and tag, even if a cover already exists.
        if !file_has_tag && !is_regen {
            is_regen = true;
            if already_has_jpg {
                self.add_log(format!("[INFO] Not tagged — reprocessing: {video_str}"));
            }
        }
        if is_regen {
            already_has_jpg = false;
            if regen_requested {
                self.add_log(format!(
                    "[INFO] Regenerating thumbnail (user request): {video_str}"
                ));
            }
        } else if !already_has_jpg {
            tp.set(&video_str, "Probing", "Checking for cover art...", 0);
            let probed = self.videos.lock()[idx].cover_probed;
            if !probed {
                let has_cover = media::has_cover_art(&video);
                let mut videos = self.videos.lock();
                videos[idx].cover_probed = true;
                videos[idx].has_cover_embed = has_cover;
                if has_cover {
                    videos[idx].has_thumb = true;
                    already_has_jpg = true;
                    self.add_log(format!("[INFO] Already has cover art: {video_str}"));
                }
            }
        }

        let mut gen_ok = already_has_jpg;
        if !already_has_jpg {
            tp.set(&video_str, "Generating", "Creating contact sheet...", 0);
            self.add_log(format!("[INFO] Generating thumbnail: {video_str}"));
            match contact_sheet::contact_sheet(&video, &thumb, &tc, &log_cb, &cancel_cb) {
                Ok(_) => gen_ok = true,
                Err(e) => {
                    if self.cancelled() {
                        let _ = std::fs::remove_file(&thumb);
                        return false;
                    }
                    log_cb(&format!("thumbnail: {e:#}"));
                    gen_ok = false;
                }
            }
        }

        let mut any_error = false;
        {
            let mut videos = self.videos.lock();
            videos[idx].ts_fixed = ts_fixed;
            if gen_ok {
                videos[idx].has_thumb = true;
                if !already_has_jpg {
                    self.generated.fetch_add(1, SeqCst);
                }
            } else if !already_has_jpg {
                videos[idx].failed = true;
                videos[idx].error_msg = "Thumbnail generation failed".into();
                self.errors.fetch_add(1, SeqCst);
                any_error = true;
            }
        }
        if any_error {
            self.add_log(format!("[ERROR] Thumbnail failed: {video_str}"));
        }

        // ── STEPS 4-6: cover art, VR metadata, processed tag ────────
        if self.cancelled() {
            return false;
        }
        let info = media::probe(&video).ok();
        let mut edits = MkvEdits::default();
        let mut was_embedded = false;
        let thumb_exists = thumb.exists();

        if gen_ok && do_embed && !any_error {
            tp.set(&video_str, "Embedding", "Checking cover art...", 0);
            was_embedded = info.as_ref().map(|i| i.has_cover_art()).unwrap_or(false);
            if is_regen && was_embedded && thumb_exists {
                self.add_log(format!("[INFO] Replacing cover art: {video_str}"));
                edits.cover = Some(thumb.clone());
            } else if !was_embedded && thumb_exists {
                self.add_log(format!("[INFO] Embedding cover art: {video_str}"));
                edits.cover = Some(thumb.clone());
            } else if was_embedded && !is_regen {
                // Fix existing cover attachment metadata for DLNA compatibility
                edits.fix_cover_meta = info.as_ref().map(|i| !media::cover_meta_ok(i)).unwrap_or(false);
            }
        }

        let is_vr = media::is_vr_from_path(&orig_video_str);
        let vr_present = info.as_ref().map(media::vr_meta_present).unwrap_or(false);
        if is_vr {
            self.add_log(format!(
                "[INFO] VR content → ensuring fisheye 180° SBS metadata: {video_str}"
            ));
            edits.vr180_sbs = !vr_present;
        }
        edits.processed_tag = !any_error;

        let mut tagged = false;
        if !edits.is_empty() {
            let (action, detail) = if edits.cover.is_some() {
                ("Embedding", "Adding cover to MKV...")
            } else if edits.fix_cover_meta {
                ("Fix Meta", "Updating DLNA metadata...")
            } else if edits.vr180_sbs {
                ("VR Meta", "Injecting spatial metadata...")
            } else {
                ("Tagging", "Writing metadata tag...")
            };
            tp.set(&video_str, action, detail, 0);
            tp.bytes_processed.store(0, SeqCst);
            if media::apply_mkv_edits(&video, &edits, &log_cb, &cancel_cb, &progress_cb) {
                if edits.cover.is_some() {
                    self.embedded_count.fetch_add(1, SeqCst);
                    was_embedded = true;
                }
                if edits.processed_tag {
                    tagged = true;
                    log_cb("tag: marked as processed (THUMBNAILED=done)");
                }
                if is_vr {
                    self.vr_count.fetch_add(1, SeqCst);
                }
            } else if self.cancelled() {
                return false;
            } else {
                self.add_log(format!(
                    "[WARNING] Metadata edit failed (cover/VR/tag not written): {video_str}"
                ));
            }
        } else if is_vr && vr_present {
            self.vr_count.fetch_add(1, SeqCst);
        }

        // Cover art is inside the MKV — remove the external .jpg
        if do_embed && was_embedded && thumb.exists() && std::fs::remove_file(&thumb).is_ok() {
            self.add_log("[INFO] Cleaned up external .jpg (embedded in MKV)");
        }

        // Mark processed
        tp.set(&video_str, "Done", "", 0);
        {
            let mut videos = self.videos.lock();
            let v = &mut videos[idx];
            v.processed = true;
            v.has_tag = v.has_tag || tagged;
            v.has_cover_embed = v.has_cover_embed || was_embedded;
            v.regen_queued = false;
        }
        self.processed_count.fetch_add(1, SeqCst);
        self.bytes_processed.fetch_add(fsize, SeqCst);
        true
    }

    /// Last worker to exit handles completion / cancel cleanup.
    fn worker_exit(&self) {
        let rem = self.active_workers.fetch_sub(1, SeqCst) - 1;
        if rem != 0 {
            return;
        }
        self.current_file.lock().clear();

        if self.cancelled() {
            // Delete orphaned sidecar .jpg and ~remuxed.mkv temp files of
            // entries that were in flight when the run was cancelled.
            let mut cleaned = 0;
            for v in self.videos.lock().iter() {
                if !v.started || (v.processed && !v.failed) {
                    continue;
                }
                if v.thumb_path.exists() && std::fs::remove_file(&v.thumb_path).is_ok() {
                    cleaned += 1;
                }
                let tmp = media::remux_temp_path(&v.video_path);
                if tmp.exists() && std::fs::remove_file(&tmp).is_ok() {
                    cleaned += 1;
                }
            }
            self.add_log(format!(
                "[WARNING] Cancelled — cleaned up {cleaned} orphaned files"
            ));
        } else {
            self.add_log(format!(
                "[OK] Complete — {} thumbs, {} remuxed, {} embedded, {} VR, {} errors",
                self.generated.load(SeqCst),
                self.remuxed_count.load(SeqCst),
                self.embedded_count.load(SeqCst),
                self.vr_count.load(SeqCst),
                self.errors.load(SeqCst)
            ));
        }
        self.working.store(false, SeqCst);
    }

    fn join_finished(&self) {
        let mut handles = self.handles.lock();
        let (done, running): (Vec<_>, Vec<_>) =
            handles.drain(..).partition(|h| h.is_finished());
        *handles = running;
        drop(handles);
        for h in done {
            let _ = h.join();
        }
    }

    /// Cancel everything and wait for all threads (app shutdown).
    pub fn shutdown(&self) {
        self.cancel_work.store(true, SeqCst);
        let handles: Vec<_> = self.handles.lock().drain(..).collect();
        for h in handles {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, c: ContainerType, size: i64) -> VideoEntry {
        let mut e = VideoEntry::new(PathBuf::from(name), name.to_string(), c);
        e.file_size = size;
        e
    }

    #[test]
    fn video_extension_matching() {
        for ok in ["a.mp4", "a.MKV", "x/y.Ts", "b.webm", "c.m4v", "d.WMV"] {
            assert!(is_video_file(Path::new(ok)), "{ok}");
        }
        for no in ["a.jpg", "a", "a.mkv.txt", "mp4"] {
            assert!(!is_video_file(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn thumb_path() {
        assert_eq!(
            thumb_path_for_video(Path::new("d/video.name.mkv")),
            Path::new("d/video.name.jpg")
        );
    }

    #[test]
    fn temp_files_are_skipped() {
        assert!(is_temp_remux_file(Path::new("d/video~remuxed.mkv")));
        assert!(is_temp_remux_file(Path::new("d/video.remux.mkv")));
        assert!(!is_temp_remux_file(Path::new("d/~remuxed.mkv"))); // stem must be longer
        assert!(!is_temp_remux_file(Path::new("d/video.mkv")));
    }

    #[test]
    fn sizes_and_eta() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(-5), "0 B");
        assert_eq!(format_size(2048), "2 KB");
        assert_eq!(format_size(5 * 1_048_576), "5.0 MB");
        assert_eq!(format_size(3 * 1_073_741_824 / 2), "1.50 GB");
        assert_eq!(format_eta(5), "5s");
        assert_eq!(format_eta(125), "2m05s");
        assert_eq!(format_eta(3723), "1h02m03s");
        assert_eq!(format_eta(-1), "0s");
    }

    #[test]
    fn status_classification() {
        let mut e = entry("a.mkv", ContainerType::RealMkv, 1);
        assert_eq!(e.status(), Status::Pending);
        e.has_cover_embed = true;
        e.has_thumb = true;
        assert_eq!(e.status(), Status::Pending); // cover without tag is still pending
        e.has_tag = true;
        assert_eq!(e.status(), Status::Done);
        e.failed = true;
        assert_eq!(e.status(), Status::Failed);
    }

    #[test]
    fn needs_work_rules() {
        let mut e = entry("a.mkv", ContainerType::RealMkv, 1);
        assert!(e.needs_work());
        e.has_tag = true;
        assert!(!e.needs_work());
        e.regen_queued = true;
        assert!(e.needs_work());
        e.processed = true;
        assert!(!e.needs_work());
    }

    #[test]
    fn queue_order_mkv_first_then_largest() {
        let mut v = vec![
            entry("small.mp4", ContainerType::Other, 10),
            entry("big.mkv", ContainerType::RealMkv, 500),
            entry("fake.mkv", ContainerType::FakeMkv, 900),
            entry("huge.mkv", ContainerType::RealMkv, 800),
            entry("big.mp4", ContainerType::Other, 700),
            entry("done.mkv", ContainerType::RealMkv, 999),
        ];
        v[5].has_tag = true;
        let q = build_work_queue(&v);
        let names: Vec<&str> = q.iter().map(|&i| v[i].rel_display.as_str()).collect();
        assert_eq!(names, ["huge.mkv", "big.mkv", "fake.mkv", "big.mp4", "small.mp4"]);

        sort_videos(&mut v);
        let names: Vec<&str> = v.iter().map(|e| e.rel_display.as_str()).collect();
        assert_eq!(
            names,
            ["done.mkv", "huge.mkv", "big.mkv", "fake.mkv", "big.mp4", "small.mp4"]
        );
    }

    #[test]
    fn log_filtering() {
        let info = "[INFO] Scanning D:\\Vids";
        let warn = "[WARNING] TS fix failed";
        let err = "[ERROR] boom";
        let plain = "  thumbnail: generated x.jpg";
        assert!(log_line_visible(plain, 0, ""));
        assert!(!log_line_visible(plain, 1, ""));
        assert!(log_line_visible(info, 1, ""));
        assert!(!log_line_visible(info, 2, ""));
        assert!(log_line_visible(warn, 2, ""));
        assert!(!log_line_visible(warn, 3, ""));
        assert!(log_line_visible(err, 3, ""));
        assert!(log_line_visible(info, 0, "d:\\vids"));
        assert!(!log_line_visible(info, 0, "nomatch"));
    }

    #[test]
    fn eta_tracker_smooths() {
        let mut t = EtaTracker::default();
        assert_eq!(t.update(0, 1000, 1.0, 1.0), None);
        // 100 bytes in 10 s -> 10 B/s -> 900 remaining -> 90 s
        assert_eq!(t.update(100, 1000, 10.0, 10.0), Some(90));
        // within the 5 s window the speed is kept
        assert_eq!(t.update(100, 1000, 1.0, 11.0), Some(90));
        // after 5 s: +400 bytes in 5 s = 80 B/s ; 0.3*10 + 0.7*80 = 59 B/s
        let eta = t.update(500, 1000, 4.0, 15.0).unwrap();
        assert_eq!(eta, (500.0f64 / 59.0) as i64);
    }

    #[test]
    fn engine_log_is_capped() {
        let e = Engine::new(&Config::default());
        for i in 0..(LOG_CAP + 50) {
            e.add_log(format!("line {i}"));
        }
        e.with_log(|l| {
            assert_eq!(l.len(), LOG_CAP);
            assert_eq!(l.front().unwrap(), "line 50");
        });
        e.clear_log();
        e.with_log(|l| assert!(l.is_empty()));
    }

    #[test]
    fn generation_with_nothing_to_do() {
        let e = Engine::new(&Config::default());
        let mut done = entry("a.mkv", ContainerType::RealMkv, 5);
        done.has_tag = true;
        e.videos.lock().push(done);
        e.start_generation();
        assert!(!e.working.load(SeqCst));
        assert!(e.videos.lock()[0].processed);
        e.with_log(|l| {
            assert!(l.iter().any(|x| x.contains("Skipped 1 already-processed")));
            assert!(l.iter().any(|x| x.contains("Nothing to process")));
        });
    }

    #[test]
    fn scan_rejects_missing_directory() {
        let e = Engine::new(&Config::default());
        e.start_scan("Z:\\definitely\\not\\here\\42");
        assert!(!e.scanning.load(SeqCst));
        e.with_log(|l| assert!(l.iter().any(|x| x.contains("Not a valid directory"))));
    }
}
