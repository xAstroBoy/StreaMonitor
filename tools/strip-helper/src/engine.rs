//! Batch engine: work-folder table, worker threads, stop handling and the
//! post-merge steps. This is the non-UI half of the C++ `App` class, shared
//! by the egui front end and the headless `--cli` mode.

use crate::config::*;
use crate::media::{head, Ctx, PipeError};
use crate::pipeline::{find_work_folders, purge_temp, Cbs, Pipe, PipeCfg};
use crate::post::{self, FinalizeOpts, ThumbnailConfig};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

const MAX_LOG_LINES: usize = 500;

/// `Queued` / `Skipped` are part of the original status set (and have
/// colours in the table) although the pipeline never assigns them.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    Pending,
    Queued,
    Working,
    Done,
    Error,
    Skipped,
}

impl RowStatus {
    pub fn label(self) -> &'static str {
        match self {
            RowStatus::Pending => "Pending",
            RowStatus::Queued => "Queued",
            RowStatus::Working => "Working",
            RowStatus::Done => "Done",
            RowStatus::Error => "Error",
            RowStatus::Skipped => "Skipped",
        }
    }
}

#[derive(Debug, Clone)]
pub struct FolderRow {
    pub abs_path: PathBuf,
    pub rel_path: String,
    pub status: RowStatus,
    pub stage: String,
    pub pct: f32,
    pub eta: f32,
    pub written: i64,
    pub target: i64,
    pub dur_info: String,
    pub size_info: String,
    pub info: String,
}

impl FolderRow {
    fn new(abs: &Path, root: &Path) -> Self {
        let rel = abs
            .strip_prefix(root)
            .ok()
            .map(|p| p.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| ".".to_string());
        FolderRow {
            abs_path: abs.to_path_buf(),
            rel_path: rel,
            status: RowStatus::Pending,
            stage: String::new(),
            pct: 0.0,
            eta: 0.0,
            written: 0,
            target: 0,
            dur_info: String::new(),
            size_info: String::new(),
            info: String::new(),
        }
    }
}

/// Live `.ts` progress for the Info column, derived from pipeline notes.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct TsTracker {
    pub total: i32,
    pub done: i32,
    pub pts_fixes: i32,
}

fn leading_int(s: &str) -> Option<i32> {
    let digits: String = s.trim_start().chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

impl TsTracker {
    /// Feed one note; returns the Info text once a total is known.
    pub fn feed(&mut self, msg: &str) -> Option<String> {
        // "remux 19 TS parts -> MKV"
        if msg.contains("TS part") {
            if let Some(pos) = msg.find("remux ") {
                if let Some(n) = leading_int(&msg[pos + 6..]) {
                    self.total = n;
                }
            }
        }
        // "convert [1/5] file.tmp.ts"
        if self.total == 0 && msg.contains("convert [") {
            if let Some(sl) = msg.find('/') {
                if let Some(rb) = msg[sl..].find(']') {
                    if let Some(n) = leading_int(&msg[sl + 1..sl + rb]) {
                        self.total = n;
                    }
                }
            }
        }
        if msg.contains("PTS BROKEN") || msg.contains("PTS discontinuity") {
            self.pts_fixes += 1;
        }
        if msg.contains("PTS repair OK")
            || msg.contains("PTS clean")
            || (msg.contains("ts streamcopy") && msg.contains(" OK"))
            || (msg.contains("remux") && msg.contains(" OK") && msg.contains("pass"))
        {
            self.done += 1;
        }
        if self.total > 0 {
            let mut info = format!("{}/{} .ts done", self.done, self.total);
            if self.pts_fixes > 0 {
                info.push_str(&format!(" ({} PTS fix)", self.pts_fixes));
            }
            Some(info)
        } else {
            None
        }
    }
}

/// State shared between the UI thread and the workers.
pub struct Shared {
    pub rows: Mutex<Vec<FolderRow>>,
    pub log: Mutex<VecDeque<String>>,
    pub done: AtomicUsize,
    pub errors: AtomicUsize,
    pub total: AtomicUsize,
    pub running: AtomicBool,
    pub stop_req: AtomicBool,
    pub quit: AtomicBool,
    pub auto_close: AtomicBool,
    next_idx: AtomicUsize,
    /// Mirror every log line to stdout (headless mode).
    echo: AtomicBool,
}

impl Shared {
    fn new() -> Self {
        Shared {
            rows: Mutex::new(Vec::new()),
            log: Mutex::new(VecDeque::new()),
            done: AtomicUsize::new(0),
            errors: AtomicUsize::new(0),
            total: AtomicUsize::new(0),
            running: AtomicBool::new(false),
            stop_req: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            auto_close: AtomicBool::new(false),
            next_idx: AtomicUsize::new(0),
            echo: AtomicBool::new(false),
        }
    }

    pub fn add_log(&self, line: &str) {
        if self.echo.load(Ordering::Relaxed) {
            println!("{line}");
        }
        if let Ok(mut log) = self.log.lock() {
            log.push_back(line.to_string());
            while log.len() > MAX_LOG_LINES {
                log.pop_front();
            }
        }
    }

    fn with_row(&self, idx: usize, f: impl FnOnce(&mut FolderRow)) {
        if let Ok(mut rows) = self.rows.lock() {
            if let Some(r) = rows.get_mut(idx) {
                f(r);
            }
        }
    }
}

/// Immutable inputs of one batch.
struct Job {
    ctx: Arc<Ctx>,
    cfg: PipeCfg,
    cuda: Arc<AtomicBool>,
    purged: AtomicBool,
    thumbs: Option<ThumbnailConfig>,
}

pub struct Engine {
    pub shared: Arc<Shared>,
    /// Encoder mode toggle, readable by running workers.
    pub cuda: Arc<AtomicBool>,
    ctx: Arc<Ctx>,
    workers: Vec<JoinHandle<()>>,
}

impl Engine {
    pub fn new(_paths: &Paths) -> Self {
        Engine {
            shared: Arc::new(Shared::new()),
            cuda: Arc::new(AtomicBool::new(false)),
            ctx: Arc::new(Ctx::new()),
            workers: Vec::new(),
        }
    }

    pub fn set_echo(&self, on: bool) {
        self.shared.echo.store(on, Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::SeqCst)
    }

    /// Scan `root` and launch the workers. Returns false when nothing started.
    pub fn start(&mut self, root: &Path, settings: &Settings, paths: &Paths, sm_config: &serde_json::Value) -> bool {
        let sh = self.shared.clone();
        if self.is_running() {
            return false;
        }
        if !root.is_dir() {
            sh.add_log(&format!("ERROR: Not a valid directory: {}", root.display()));
            return false;
        }
        sh.add_log(&format!("Scanning for work folders in {} ...", root.display()));
        let folders = find_work_folders(root);
        if folders.is_empty() {
            sh.add_log("No work folders found.");
            return false;
        }

        // Join leftovers from a previous batch before reusing shared state.
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
        if let Ok(mut rows) = sh.rows.lock() {
            *rows = folders.iter().map(|f| FolderRow::new(f, root)).collect();
        }
        if let Ok(mut log) = sh.log.lock() {
            log.clear();
        }
        sh.total.store(folders.len(), Ordering::SeqCst);
        sh.done.store(0, Ordering::SeqCst);
        sh.errors.store(0, Ordering::SeqCst);
        sh.next_idx.store(0, Ordering::SeqCst);
        sh.stop_req.store(false, Ordering::SeqCst);
        sh.auto_close.store(settings.auto_close, Ordering::SeqCst);
        self.ctx.reset_stop();
        self.cuda.store(settings.use_cuda, Ordering::SeqCst);
        sh.running.store(true, Ordering::SeqCst);

        let threads = (settings.threads.clamp(1, 32) as usize).min(folders.len());
        sh.add_log(&format!("Found {} folders. Starting {} workers...", folders.len(), settings.threads));
        sh.add_log(&format!("Encoders: {}", self.ctx.caps().describe().join("; ")));

        let job = Arc::new(Job {
            ctx: self.ctx.clone(),
            cfg: PipeCfg::from_settings(settings, paths, sm_config.clone()),
            cuda: self.cuda.clone(),
            purged: AtomicBool::new(false), // re-arm the once-per-batch To Process wipe
            thumbs: settings.thumbnail_enabled.then(|| ThumbnailConfig {
                width: settings.thumbnail_width,
                columns: settings.thumbnail_columns,
                rows: settings.thumbnail_rows,
                ..Default::default()
            }),
        });
        for _ in 0..threads {
            let (sh, job) = (sh.clone(), job.clone());
            self.workers.push(std::thread::spawn(move || worker_main(&sh, &job)));
        }
        true
    }

    /// Interrupt the running jobs and wait for the workers to exit.
    pub fn stop(&mut self) {
        self.shared.stop_req.store(true, Ordering::SeqCst);
        self.ctx.request_stop();
        self.shared.add_log("Stop requested — interrupting active jobs...");
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
        self.shared.running.store(false, Ordering::SeqCst);
    }

    /// Block until the current batch finishes (headless mode).
    pub fn wait(&mut self) {
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shared.stop_req.store(true, Ordering::SeqCst);
        self.ctx.request_stop();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}

fn worker_main(sh: &Shared, job: &Job) {
    while !sh.stop_req.load(Ordering::SeqCst) {
        let idx = sh.next_idx.fetch_add(1, Ordering::SeqCst);
        if idx >= sh.total.load(Ordering::SeqCst) {
            break;
        }
        process_one(sh, job, idx);
    }

    // Finished when every claimed item is accounted for (or on stop).
    let claimed = sh.next_idx.load(Ordering::SeqCst).min(sh.total.load(Ordering::SeqCst));
    let finished = sh.done.load(Ordering::SeqCst) + sh.errors.load(Ordering::SeqCst);
    let stopping = sh.stop_req.load(Ordering::SeqCst);
    if (finished >= claimed || stopping)
        && sh.running.compare_exchange(true, false, Ordering::SeqCst, Ordering::SeqCst).is_ok()
        && !stopping
    {
        sh.add_log("=== Processing complete ===");
        if sh.auto_close.load(Ordering::SeqCst) {
            sh.add_log("Auto-close enabled — exiting...");
            sh.quit.store(true, Ordering::SeqCst);
        }
    }
}

/// Thumbnail + cover + VR + processed tag for a freshly merged `0.mkv`.
fn post_merge(sh: &Shared, job: &Job, folder: &Path, note: &dyn Fn(&str)) -> Result<(), PipeError> {
    let merged = folder.join("0.mkv");
    if !merged.exists() {
        return Ok(());
    }
    let post_log = |m: &str| sh.add_log(&format!("[post] {m}"));
    let thumb_log = |m: &str| sh.add_log(&format!("[thumb] {m}"));

    let mut opts = FinalizeOpts { processed_tag: true, ..Default::default() };
    if post::is_vr_from_path(&folder.to_string_lossy()) {
        note("injecting VR 180° SBS metadata...");
        opts.vr = true;
    }

    let thumb_name = "0.thumb.jpg";
    let thumb_path = folder.join(thumb_name);
    if let Some(tc) = &job.thumbs {
        for name in post::clean_orphan_thumbs(folder) {
            thumb_log(&format!("cleaned orphan: {name}"));
        }
        note("generating thumbnail...");
        if post::generate_contact_sheet(&job.ctx, &merged, &thumb_path, tc, &thumb_log)? && thumb_path.exists() {
            opts.cover = Some(thumb_name.to_string());
        } else {
            thumb_log("WARNING: contact sheet was not generated");
        }
    }

    let result = post::finalize_mkv(&job.ctx, folder, "0.mkv", &opts, &post_log);
    if opts.cover.is_some() {
        match &result {
            Ok(true) => match std::fs::remove_file(&thumb_path) {
                Ok(()) => note("thumbnail embedded & cleaned up"),
                Err(e) => note(&format!("thumbnail embedded (cleanup failed: {e})")),
            },
            // On failure the .jpg is kept alongside the video.
            Ok(false) => thumb_log("WARNING: cover not embedded; 0.thumb.jpg kept next to the video"),
            Err(_) => {}
        }
    }
    result.map(|_| ())
}

fn process_one(sh: &Shared, job: &Job, idx: usize) {
    let mut folder = None;
    sh.with_row(idx, |r| {
        r.status = RowStatus::Working;
        r.stage = "starting".into();
        folder = Some(r.abs_path.clone());
    });
    let Some(folder) = folder else { return };

    let tracker = Mutex::new(TsTracker::default());
    let note = |msg: &str| {
        sh.add_log(&format!("[{idx}] {msg}"));
        let info = tracker.lock().ok().and_then(|mut t| t.feed(msg));
        sh.with_row(idx, |r| {
            r.stage = msg.to_string();
            if let Some(info) = info {
                r.info = info;
            }
        });
    };
    let gui = |pct: f32, eta: f32, written: i64, target: i64| {
        sh.with_row(idx, |r| {
            r.pct = pct;
            r.eta = eta;
            r.written = written;
            r.target = target;
        });
    };
    let metric = |label: &str, src_sz: i64, out_sz: i64, src_dur: f64, out_dur: f64, detail: &str| {
        sh.add_log(&format!(
            "[{idx}] metric {label}: {}->{}  {}->{}  {detail}",
            human_bytes(src_sz),
            human_bytes(out_sz),
            human_secs(src_dur),
            human_secs(out_dur)
        ));
        sh.with_row(idx, |r| {
            r.dur_info = if label == "total" {
                human_secs(src_dur)
            } else {
                format!("{} -> {}", human_secs(src_dur), human_secs(out_dur))
            };
            r.size_info = format!("{} -> {}", human_bytes(src_sz), human_bytes(out_sz));
        });
    };

    let pipe = Pipe { ctx: &job.ctx, cfg: &job.cfg, cuda: &job.cuda, purged: &job.purged };
    let cbs = Cbs { note: &note, gui: Some(&gui), metric: Some(&metric) };

    let result = pipe.merge_folder(&folder, &cbs).and_then(|()| post_merge(sh, job, &folder, &note));
    match result {
        Ok(()) => {
            for name in post::remove_empty_subdirs(&folder) {
                sh.add_log(&format!("[{idx}] removed empty dir: {name}"));
            }
            sh.with_row(idx, |r| {
                r.status = RowStatus::Done;
                r.pct = 100.0;
                r.eta = 0.0;
                r.info = "OK".into();
            });
            sh.done.fetch_add(1, Ordering::SeqCst);
        }
        Err(PipeError::Stop) => {
            // Clean temp files; a stopped folder is neither done nor failed.
            purge_temp(&folder);
            sh.with_row(idx, |r| {
                r.status = RowStatus::Pending;
                r.stage = "stopped".into();
                r.pct = 0.0;
                r.eta = 0.0;
            });
        }
        Err(PipeError::Pipeline { stage, detail, .. }) => {
            let short = head(&detail, 200).to_string();
            sh.with_row(idx, |r| {
                r.status = RowStatus::Error;
                r.info = format!("{stage}: {short}");
            });
            sh.add_log(&format!("[{idx}] ERROR: {stage} {short}"));
            sh.errors.fetch_add(1, Ordering::SeqCst);
        }
        Err(PipeError::Other(msg)) => {
            sh.with_row(idx, |r| {
                r.status = RowStatus::Error;
                r.info = msg.clone();
            });
            sh.add_log(&format!("[{idx}] ERROR: {msg}"));
            sh.errors.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn tracker_follows_remux_notes() {
        let mut t = TsTracker::default();
        assert_eq!(t.feed("starting"), None);
        assert_eq!(t.feed("remux 3 TS parts -> MKV (5 total files)").as_deref(), Some("0/3 .ts done"));
        assert_eq!(t.feed("ts streamcopy [a.ts] OK").as_deref(), Some("1/3 .ts done"));
        assert_eq!(
            t.feed("PTS BROKEN (max gap 00:00:09) in b.ts -> re-encode to b.remux.mkv").as_deref(),
            Some("1/3 .ts done (1 PTS fix)")
        );
        assert_eq!(t.feed("PTS repair OK: b.remux.mkv").as_deref(), Some("2/3 .ts done (1 PTS fix)"));
        assert_eq!(t.feed("remux pass2 OK").as_deref(), Some("3/3 .ts done (1 PTS fix)"));
    }

    #[test]
    fn tracker_follows_convert_notes() {
        let mut t = TsTracker::default();
        assert_eq!(t.feed("convert [1/5] x.tmp.ts").as_deref(), Some("0/5 .ts done"));
        assert_eq!(t.feed("PTS clean (max gap 00:00:00) — normal path").as_deref(), Some("1/5 .ts done"));
        // a later remux summary overrides the total
        assert_eq!(t.feed("remux 1 TS part -> MKV (2 total files)").as_deref(), Some("1/1 .ts done"));
        assert_eq!(t, TsTracker { total: 1, done: 1, pts_fixes: 0 });
    }

    #[test]
    fn row_labels_and_relative_paths() {
        assert_eq!(RowStatus::Working.label(), "Working");
        assert_eq!(RowStatus::Skipped.label(), "Skipped");
        let root = Path::new("D:/rec");
        assert_eq!(FolderRow::new(Path::new("D:/rec"), root).rel_path, ".");
        let r = FolderRow::new(&root.join("a").join("b"), root);
        assert_eq!(PathBuf::from(&r.rel_path), Path::new("a").join("b"));
        assert_eq!(r.status, RowStatus::Pending);
    }

    #[test]
    fn log_is_bounded() {
        let sh = Shared::new();
        for i in 0..(MAX_LOG_LINES + 25) {
            sh.add_log(&format!("line {i}"));
        }
        let log = sh.log.lock().unwrap();
        assert_eq!(log.len(), MAX_LOG_LINES);
        assert_eq!(log.front().unwrap(), "line 25");
    }

    #[test]
    fn start_rejects_bad_roots() {
        let paths = Paths::resolve(|_| None, Path::new("."));
        let mut e = Engine::new(&paths);
        let s = Settings::default();
        assert!(!e.start(Path::new("Z:/definitely/not/here"), &s, &paths, &serde_json::Value::Null));
        assert!(e.shared.log.lock().unwrap().back().unwrap().starts_with("ERROR: Not a valid directory"));

        let empty = std::env::temp_dir().join(format!("sh_engine_empty_{}", std::process::id()));
        let _ = fs::remove_dir_all(&empty);
        fs::create_dir_all(&empty).unwrap();
        assert!(!e.start(&empty, &s, &paths, &serde_json::Value::Null));
        assert_eq!(e.shared.log.lock().unwrap().back().unwrap(), "No work folders found.");
        assert!(!e.is_running());
        let _ = fs::remove_dir_all(&empty);
    }

    #[test]
    fn batch_drops_garbage_and_keeps_real_containers() {
        let root = std::env::temp_dir().join(format!("sh_engine_batch_{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let junk = root.join("clip.mkv");
        fs::write(&junk, b"not really matroska").unwrap();
        // A Matroska-looking file the readers cannot parse must survive.
        let real = root.join("odd.mp4");
        let mut body = vec![0u8; 1024 * 1024 + 16];
        body[4..8].copy_from_slice(b"ftyp");
        fs::write(&real, &body).unwrap();

        let paths = Paths::resolve(|_| None, Path::new("."));
        let mut e = Engine::new(&paths);
        let s = Settings { threads: 2, thumbnail_enabled: false, ..Default::default() };
        assert!(e.start(&root, &s, &paths, &serde_json::Value::Null));
        e.wait();
        assert!(!e.is_running());
        assert_eq!(e.shared.errors.load(Ordering::SeqCst), 0);
        assert_eq!(e.shared.done.load(Ordering::SeqCst), 1);
        assert_eq!(e.shared.rows.lock().unwrap()[0].status, RowStatus::Done);
        assert!(!junk.exists(), "an unreadable 19-byte file is junk");
        assert!(real.exists(), "a real container header is never deleted");
        let log: Vec<String> = e.shared.log.lock().unwrap().iter().cloned().collect();
        assert!(log.iter().any(|l| l.starts_with("Encoders: ")));
        assert!(log.iter().any(|l| l.contains("SKIP unreadable odd.mp4")));
        let _ = fs::remove_dir_all(&root);
    }
}
