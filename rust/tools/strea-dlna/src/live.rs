//! Which files are still being recorded.
//!
//! Two sources, in order of trust:
//! 1. StreaMonitor's web API (`recording_stats.currentFile` of recording bots),
//!    fed in by [`crate::streamonitor`];
//! 2. a growth heuristic: a candidate file whose size changed within the last
//!    `heuristic_secs` seconds.
//!
//! Candidates come from the scanner (recently modified files), the file
//! watcher, the API and files being streamed. A poller stats them once a
//! second (a real `stat`, because Windows directory entries are not updated
//! while the recorder holds the file open) and derives the growth rate.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use dashmap::DashMap;
use parking_lot::RwLock;

use crate::config::norm;

#[derive(Debug, Clone)]
pub struct LiveFile {
    pub path: String,
    pub size: u64,
    /// Bytes per second, smoothed.
    pub rate_bps: f64,
    pub since_growth: Duration,
    /// Reported by StreaMonitor (as opposed to inferred from growth).
    pub api: bool,
    pub live: bool,
}

#[derive(Debug, Clone)]
struct Entry {
    path: String,
    size: u64,
    /// Last observed size change (or when tracking started, until `grew`).
    last_growth: Instant,
    /// A size change was actually observed. A recent mtime alone is not enough:
    /// a file that was just copied into the library is complete, not live.
    grew: bool,
    last_poll: Instant,
    rate_bps: f64,
}

impl Entry {
    fn new(path: &str, size: u64, now: Instant) -> Entry {
        Entry { path: path.to_string(), size, last_growth: now, grew: false, last_poll: now, rate_bps: 0.0 }
    }

    /// Fold in a new size observation.
    fn update(&mut self, size: u64, now: Instant) {
        let dt = now.duration_since(self.last_poll).as_secs_f64();
        if size != self.size {
            if size > self.size && dt > 0.0 {
                let inst = (size - self.size) as f64 / dt;
                self.rate_bps = if self.rate_bps > 0.0 { self.rate_bps * 0.6 + inst * 0.4 } else { inst };
            }
            self.size = size;
            self.last_growth = now;
            self.grew = true;
        } else if dt > 0.0 && now.duration_since(self.last_growth).as_secs_f64() > 3.0 {
            self.rate_bps = 0.0;
        }
        self.last_poll = now;
    }
}

pub struct LiveTracker {
    entries: DashMap<String, Entry>,
    /// Normalised paths reported by StreaMonitor (absolute, or relative to its
    /// working directory, in which case they are matched as a path suffix).
    api: RwLock<Vec<String>>,
    heuristic_secs: AtomicU64,
}

impl LiveTracker {
    pub fn new(heuristic_secs: u64) -> LiveTracker {
        LiveTracker { entries: DashMap::new(), api: RwLock::new(Vec::new()), heuristic_secs: AtomicU64::new(heuristic_secs.max(1)) }
    }

    pub fn set_heuristic_secs(&self, s: u64) {
        self.heuristic_secs.store(s.max(1), Relaxed);
    }

    fn window(&self) -> Duration {
        Duration::from_secs(self.heuristic_secs.load(Relaxed))
    }

    /// Register a candidate (recently modified, or being streamed). It becomes
    /// live once the poller sees its size change.
    pub fn observe(&self, path: &str, size: u64) {
        self.entries.entry(norm(path)).or_insert_with(|| Entry::new(path, size, Instant::now()));
    }

    /// The watcher saw a write to this file.
    pub fn touch(&self, path: &str) {
        match std::fs::metadata(path) {
            Ok(md) => {
                let now = Instant::now();
                let mut e = self.entries.entry(norm(path)).or_insert_with(|| Entry::new(path, md.len(), now));
                e.update(md.len(), now);
            }
            Err(_) => {
                self.entries.remove(&norm(path));
            }
        }
    }

    /// Replace the set of files StreaMonitor says it is writing.
    pub fn set_api_files(&self, files: Vec<String>) {
        for f in &files {
            if std::path::Path::new(f).is_absolute() {
                if let Ok(md) = std::fs::metadata(f) {
                    self.observe(f, md.len());
                }
            }
        }
        *self.api.write() = files.iter().map(|f| norm(f)).collect();
    }

    pub fn api_reports(&self, path: &str) -> bool {
        let n = norm(path);
        self.api.read().iter().any(|a| suffix_match(&n, a))
    }

    pub fn is_live(&self, path: &str) -> bool {
        if self.api_reports(path) {
            return true;
        }
        self.entries.get(&norm(path)).is_some_and(|e| e.grew && e.last_growth.elapsed() < self.window())
    }

    /// Seconds since the file last grew, if tracked.
    pub fn since_growth(&self, path: &str) -> Option<Duration> {
        self.entries.get(&norm(path)).filter(|e| e.grew).map(|e| e.last_growth.elapsed())
    }

    /// Stat every candidate; forget the ones that have been quiet for 5 minutes.
    pub fn poll(&self) {
        let now = Instant::now();
        let mut gone = Vec::new();
        for mut e in self.entries.iter_mut() {
            match std::fs::metadata(&e.path) {
                Ok(md) => e.update(md.len(), now),
                Err(_) => gone.push(e.key().clone()),
            }
            if now.duration_since(e.last_growth) > Duration::from_secs(300) {
                gone.push(e.key().clone());
            }
        }
        let api = self.api.read().clone();
        for k in gone {
            if !api.iter().any(|a| suffix_match(&k, a)) || !std::path::Path::new(&k).exists() {
                self.entries.remove(&k);
            }
        }
    }

    /// Files that are live now (or were until very recently), fastest first.
    pub fn snapshot(&self) -> Vec<LiveFile> {
        let window = self.window();
        let mut v: Vec<LiveFile> = self
            .entries
            .iter()
            .map(|e| {
                let api = self.api_reports(&e.path);
                let since = e.last_growth.elapsed();
                (e.grew, LiveFile { path: e.path.clone(), size: e.size, rate_bps: e.rate_bps, since_growth: since, api, live: api || (e.grew && since < window) })
            })
            .filter(|(grew, f)| f.live || (*grew && f.since_growth < Duration::from_secs(60)))
            .map(|(_, f)| f)
            .collect();
        v.sort_by(|a, b| b.live.cmp(&a.live).then(b.rate_bps.total_cmp(&a.rate_bps)));
        v
    }
}

/// `full` equals `reported`, or ends with `\reported` (relative API path).
pub fn suffix_match(full: &str, reported: &str) -> bool {
    if full == reported {
        return true;
    }
    let rel = reported.trim_start_matches(".\\").trim_start_matches('\\');
    !rel.is_empty() && !rel.contains(':') && full.len() > rel.len() && full.ends_with(rel) && full.as_bytes()[full.len() - rel.len() - 1] == b'\\'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_and_rate() {
        let t0 = Instant::now();
        let mut e = Entry::new("x", 1000, t0);
        assert!(!e.grew);
        e.update(1000, t0);
        assert!(!e.grew);
        e.update(3000, t0 + Duration::from_secs(1));
        assert!(e.grew);
        assert_eq!(e.size, 3000);
        assert!((e.rate_bps - 2000.0).abs() < 1.0);
        assert_eq!(e.last_growth, t0 + Duration::from_secs(1));
        // unchanged: growth time stays, rate drops to zero after a few seconds
        e.update(3000, t0 + Duration::from_secs(2));
        assert_eq!(e.last_growth, t0 + Duration::from_secs(1));
        assert!(e.rate_bps > 0.0);
        e.update(3000, t0 + Duration::from_secs(6));
        assert_eq!(e.rate_bps, 0.0);
    }

    #[test]
    fn api_paths_match_absolute_and_relative() {
        assert!(suffix_match(r"f:\dl\model [sc]\a.mkv", r"f:\dl\model [sc]\a.mkv"));
        assert!(suffix_match(r"f:\dl\model [sc]\a.mkv", r"dl\model [sc]\a.mkv"));
        assert!(suffix_match(r"f:\dl\model [sc]\a.mkv", r".\dl\model [sc]\a.mkv"));
        assert!(!suffix_match(r"f:\dl\xmodel [sc]\a.mkv", r"model [sc]\a.mkv"));
        assert!(!suffix_match(r"f:\dl\a.mkv", r"g:\dl\a.mkv"));

        let t = LiveTracker::new(10);
        t.set_api_files(vec![r"downloads/Model [SC]/a.mkv".into()]);
        assert!(t.is_live(r"D:\SM\downloads\Model [SC]\a.mkv"));
        assert!(!t.is_live(r"D:\SM\downloads\Model [SC]\b.mkv"));
        t.set_api_files(vec![]);
        assert!(!t.is_live(r"D:\SM\downloads\Model [SC]\a.mkv"));
    }

    #[test]
    fn heuristic_uses_recent_growth_only() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("old.mkv");
        let new = dir.path().join("new.mkv");
        std::fs::write(&old, b"x").unwrap();
        std::fs::write(&new, b"x").unwrap();
        let (old, new) = (old.to_string_lossy().into_owned(), new.to_string_lossy().into_owned());
        let t = LiveTracker::new(10);
        t.observe(&old, 1);
        t.observe(&new, 1);
        // merely being new (a file just copied in) is not "live"
        t.poll();
        assert!(!t.is_live(&old) && !t.is_live(&new));
        assert!(t.snapshot().is_empty());
        // one of them grows
        std::fs::write(&old, b"xxxx").unwrap();
        t.poll();
        assert!(t.is_live(&old) && !t.is_live(&new));
        let snap = t.snapshot();
        assert_eq!(snap.len(), 1);
        assert!(snap[0].live && !snap[0].api && snap[0].size == 4);
        // a write reported by the file watcher counts as growth too
        std::fs::write(&new, b"xx").unwrap();
        t.touch(&new);
        assert!(t.is_live(&new));
        // deleted files are forgotten
        std::fs::remove_file(&new).unwrap();
        t.poll();
        assert!(!t.is_live(&new));
    }
}
