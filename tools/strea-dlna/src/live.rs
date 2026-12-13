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
    /// Time since the size last changed (since tracking began, until `grew`).
    pub since_growth: Duration,
    /// A size change has been observed.
    pub grew: bool,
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
                (e.grew, LiveFile { path: e.path.clone(), size: e.size, rate_bps: e.rate_bps, since_growth: since, grew: e.grew, api, live: api || (e.grew && since < window) })
            })
            .filter(|(grew, f)| f.live || (*grew && f.since_growth < Duration::from_secs(60)))
            .map(|(_, f)| f)
            .collect();
        v.sort_by(|a, b| b.live.cmp(&a.live).then(b.rate_bps.total_cmp(&a.rate_bps)));
        v
    }
}

/// What the recorder (not any player) is doing with a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecorderState {
    /// The file is being written.
    Recording,
    /// StreaMonitor still reports the recording, but the file has stopped
    /// growing: the recorder itself is stuck. Unlike a client stall (a player
    /// not taking data) or "waiting for live data" (a player that has caught
    /// up with a healthy recording), no player can do anything about this.
    RecorderStalled,
    /// Nothing reports it and it no longer grows: the recording is over.
    Ended,
}

/// Classify a recording. `api`: StreaMonitor lists the file as being recorded;
/// `grew`: a size change was observed; `since_growth`: time since the last one
/// (or since tracking began). Without the API a quiet file cannot be told from
/// a finished one, so only API-reported recordings can be "stalled".
pub fn recorder_state(api: bool, grew: bool, since_growth: Duration, heuristic: Duration, stall_after: Duration) -> RecorderState {
    if api {
        if since_growth >= stall_after {
            RecorderState::RecorderStalled
        } else {
            RecorderState::Recording
        }
    } else if grew && since_growth < heuristic {
        RecorderState::Recording
    } else {
        RecorderState::Ended
    }
}

/// How long an API-reported recording may go without growing before it is
/// flagged: recorders write a segment every few seconds, so allow a few of
/// them (never less than the growth heuristic window).
pub fn recorder_stall_after(heuristic_secs: u64, stall_secs: u64) -> Duration {
    Duration::from_secs(heuristic_secs.max(stall_secs.saturating_mul(3)).max(5))
}

/// StreaMonitor stores recordings under `<Model> [<SITE TAG>]\...`; recover
/// the model and site from the nearest such folder.
pub fn model_from_path(path: &std::path::Path) -> Option<(String, String)> {
    path.parent()?.ancestors().find_map(|dir| {
        let name = dir.file_name()?.to_str()?.trim();
        let (model, tag) = split_site_tag(name)?;
        Some((model.to_owned(), site_name(tag)))
    })
}

/// "Model [SC]" -> ("Model", "SC").
pub fn split_site_tag(name: &str) -> Option<(&str, &str)> {
    let rest = name.trim().strip_suffix(']')?;
    let (model, tag) = rest.rsplit_once('[')?;
    let (model, tag) = (model.trim(), tag.trim());
    (!model.is_empty() && !tag.is_empty()).then_some((model, tag))
}

pub fn site_name(tag: &str) -> String {
    match tag.to_ascii_uppercase().as_str() {
        "SC" => "StripChat",
        "SCVR" => "StripChat VR",
        "CB" => "Chaturbate",
        "BC" => "BongaCams",
        "C4" => "Cam4",
        "CS" => "CamSoda",
        "MFC" => "MyFreeCams",
        "SM" => "Streamate",
        "F4F" => "Flirt4Free",
        _ => return tag.to_owned(),
    }
    .to_owned()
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
    fn recorder_state_classification() {
        use RecorderState::*;
        let s = Duration::from_secs;
        let (heur, stall) = (s(10), s(15));
        // StreaMonitor reports it and it grows: recording
        assert_eq!(recorder_state(true, true, s(2), heur, stall), Recording);
        // reported, quiet but within tolerance (between segments)
        assert_eq!(recorder_state(true, true, s(14), heur, stall), Recording);
        // reported, quiet for too long: the recorder is stuck
        assert_eq!(recorder_state(true, true, s(15), heur, stall), RecorderStalled);
        assert_eq!(recorder_state(true, true, s(600), heur, stall), RecorderStalled);
        // reported but never seen growing since we started watching: same thing
        assert_eq!(recorder_state(true, false, s(3), heur, stall), Recording);
        assert_eq!(recorder_state(true, false, s(40), heur, stall), RecorderStalled);
        // not reported: growth heuristic only, and quiet means finished, never "stalled"
        assert_eq!(recorder_state(false, true, s(2), heur, stall), Recording);
        assert_eq!(recorder_state(false, true, s(10), heur, stall), Ended);
        assert_eq!(recorder_state(false, true, s(600), heur, stall), Ended);
        assert_eq!(recorder_state(false, false, s(0), heur, stall), Ended);
    }

    #[test]
    fn recorder_stall_threshold() {
        assert_eq!(recorder_stall_after(10, 5), Duration::from_secs(15));
        assert_eq!(recorder_stall_after(30, 5), Duration::from_secs(30));
        assert_eq!(recorder_stall_after(0, 0), Duration::from_secs(5));
    }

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
