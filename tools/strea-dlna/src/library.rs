//! The media library: an in-memory index of the shared folders.
//!
//! * Folders are scanned on background threads into a tree of [`DirNode`]s
//!   (directories without any video are pruned).
//! * A `notify` watcher feeds changed directories to [`Library::refresh_dir`],
//!   which rescans just that sub-tree and splices it in; a periodic full rescan
//!   covers what the watcher cannot see (symlinked sub-trees, network shares).
//! * Object ids are reversible (`base64url(path)`), so a media or thumbnail URL
//!   keeps working across restarts and re-scans; requests are still only served
//!   for paths inside an enabled folder.
//!
//! Browse takes a short read lock to copy one page out of the tree; streaming
//! never touches the index after resolving the id.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use chrono::{DateTime, Local};
use dashmap::DashMap;
use notify::{RecursiveMode, Watcher};
use parking_lot::{Mutex, RwLock};

use crate::config::{norm, same_path, FolderConfig};
use crate::didl::extension;
use crate::live::LiveTracker;
use crate::metrics::Hub;
use crate::mkv_meta::{self, MkvInfo};

pub const VIDEO_EXT: [&str; 7] = [".mkv", ".mp4", ".webm", ".mov", ".m4v", ".avi", ".ts"];
pub const ROOT_ID: &str = "0";
const MAX_DEPTH: usize = 32;

pub fn is_video(path: &str) -> bool {
    let e = extension(path);
    VIDEO_EXT.iter().any(|x| e.eq_ignore_ascii_case(x))
}

// ── ids ──────────────────────────────────────────────────────────────────────

/// Reversible id = base64url(path).
pub fn id_for(path: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(path.as_bytes())
}

/// Resolve an id back to its path. Any ".<version>" suffix is ignored
/// (base64url never contains '.').
pub fn try_path(id: &str) -> Option<String> {
    if id.is_empty() || id == ROOT_ID {
        return None;
    }
    let s = id.split('.').next().unwrap_or("").trim_end_matches('=');
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(s).ok()?;
    String::from_utf8(bytes).ok().filter(|p| !p.is_empty())
}

const TICKS_AT_UNIX_EPOCH: i64 = 621_355_968_000_000_000;

/// .NET `DateTime.Ticks` (100 ns since 0001-01-01 UTC); keeps item ids identical
/// to the ones the C# server handed out, so players keep their resume positions.
pub fn ticks(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => TICKS_AT_UNIX_EPOCH + (d.as_nanos() / 100) as i64,
        Err(e) => TICKS_AT_UNIX_EPOCH - (e.duration().as_nanos() / 100) as i64,
    }
}

/// Content-version token appended to an item id: a re-recorded file at the same
/// path gets a new id (no stale thumbnails in the player), while a live file
/// keeps one id for the whole recording.
pub fn version_token(live: bool, created_ticks: i64, mtime_ticks: i64, len: u64) -> String {
    if live {
        format!("live-{created_ticks:x}")
    } else {
        format!("{mtime_ticks:x}-{len:x}")
    }
}

/// Follow file symlinks to the real file (a link itself reports length 0).
pub fn real_path(path: &str) -> String {
    let mut cur = PathBuf::from(path);
    for _ in 0..40 {
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.file_type().is_symlink() => {}
            _ => break,
        }
        let Ok(target) = std::fs::read_link(&cur) else { break };
        cur = if target.is_absolute() { target } else { cur.parent().map(|p| p.join(&target)).unwrap_or(target) };
    }
    cur.to_string_lossy().into_owned()
}

// ── index tree ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct FileEntry {
    pub name: String,
    /// Path inside the shared folder (what the id encodes).
    pub path: String,
    /// The file actually read (differs from `path` for symlinks).
    pub real: String,
    pub size: u64,
    pub mtime: SystemTime,
    pub created: Option<SystemTime>,
}

impl FileEntry {
    pub fn item_id(&self, live: bool) -> String {
        format!("{}.{}", id_for(&self.path), version_token(live, self.created.map(ticks).unwrap_or(0), ticks(self.mtime), self.size))
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DirNode {
    pub name: String,
    pub path: String,
    pub dirs: Vec<DirNode>,
    pub files: Vec<FileEntry>,
    /// Videos in this directory and below.
    pub total: usize,
    /// Last write time of the directory when it was read: it moves when an
    /// entry is added, removed or renamed in it, also on a network share or
    /// behind a link, where the watcher sees nothing.
    pub mtime: Option<SystemTime>,
}

impl DirNode {
    fn empty(path: &str) -> DirNode {
        DirNode { name: crate::didl::folder_title(path).to_string(), path: path.to_string(), ..Default::default() }
    }

    /// Re-sort children, drop empty sub-directories and recompute `total`.
    fn tidy(&mut self) {
        self.dirs.retain(|d| d.total > 0);
        self.dirs.sort_by_cached_key(|d| d.name.to_uppercase());
        self.files.sort_by_cached_key(|f| f.name.to_uppercase());
        self.total = self.files.len() + self.dirs.iter().map(|d| d.total).sum::<usize>();
    }

    fn child(&self, name: &str) -> Option<&DirNode> {
        self.dirs.iter().find(|d| d.name.eq_ignore_ascii_case(name) || d.name.to_lowercase() == name.to_lowercase())
    }

    fn descend(&self, comps: &[&str]) -> Option<&DirNode> {
        comps.iter().try_fold(self, |n, c| n.child(c))
    }

    /// Replace (or remove, when `new` is `None`) the node at `comps` below
    /// `self`, creating intermediate nodes as needed; totals are fixed up on the
    /// way back.
    fn splice(&mut self, comps: &[&str], new: Option<DirNode>) {
        let Some((first, rest)) = comps.split_first() else { return };
        let lower = first.to_lowercase();
        let pos = self.dirs.iter().position(|d| d.name.to_lowercase() == lower);
        if rest.is_empty() {
            match (pos, new) {
                (Some(i), Some(n)) => self.dirs[i] = n,
                (Some(i), None) => {
                    self.dirs.remove(i);
                }
                (None, Some(n)) => self.dirs.push(n),
                (None, None) => {}
            }
        } else {
            let i = match pos {
                Some(i) => i,
                None => {
                    if new.is_none() {
                        return;
                    }
                    let path = Path::new(&self.path).join(first).to_string_lossy().into_owned();
                    self.dirs.push(DirNode { name: first.to_string(), path, ..Default::default() });
                    self.dirs.len() - 1
                }
            };
            self.dirs[i].splice(rest, new);
        }
        self.tidy();
    }

    fn for_each_file(&self, f: &mut dyn FnMut(&FileEntry)) {
        self.files.iter().for_each(&mut *f);
        self.dirs.iter().for_each(|d| d.for_each_file(f));
    }
}

/// Live counters of a running scan (read by the GUI).
#[derive(Debug, Default)]
pub struct ScanProgress {
    pub dirs: AtomicU64,
    pub files: AtomicU64,
    pub cancel: AtomicBool,
}

#[derive(Default)]
struct ScanOutput {
    errors: Vec<String>,
    /// Recently written files: live-recording candidates.
    recent: Vec<(String, u64)>,
}

fn scan_dir(path: &Path, depth: usize, progress: &ScanProgress, out: &mut ScanOutput) -> DirNode {
    let path_s = path.to_string_lossy().into_owned();
    let mut node = DirNode::empty(&path_s);
    if depth > MAX_DEPTH || progress.cancel.load(Relaxed) {
        return node;
    }
    let rd = match std::fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => {
            if out.errors.len() < 200 {
                out.errors.push(format!("{path_s}: {e}"));
            }
            return node;
        }
    };
    progress.dirs.fetch_add(1, Relaxed);
    node.mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
    for entry in rd.flatten() {
        let p = entry.path();
        let Ok(ft) = entry.file_type() else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        // `metadata` follows symlinks: the library's VR/Mobile views are link farms.
        let md = if ft.is_symlink() { std::fs::metadata(&p) } else { entry.metadata() };
        let md = match md {
            Ok(md) => md,
            Err(e) => {
                if is_video(&name) && out.errors.len() < 200 {
                    out.errors.push(format!("{}: {e}", p.display()));
                }
                continue;
            }
        };
        if md.is_dir() {
            let child = scan_dir(&p, depth + 1, progress, out);
            if child.total > 0 {
                node.dirs.push(child);
            }
        } else if is_video(&name) {
            let path = p.to_string_lossy().into_owned();
            let real = if ft.is_symlink() { real_path(&path) } else { path.clone() };
            let mtime = md.modified().unwrap_or(UNIX_EPOCH);
            if SystemTime::now().duration_since(mtime).is_ok_and(|d| d < Duration::from_secs(120)) {
                out.recent.push((real.clone(), md.len()));
            }
            node.files.push(FileEntry { name, path, real, size: md.len(), mtime, created: md.created().ok() });
            progress.files.fetch_add(1, Relaxed);
        }
    }
    node.tidy();
    node
}

// ── folders ──────────────────────────────────────────────────────────────────

struct Folder {
    path: PathBuf,
    enabled: bool,
    tree: Option<DirNode>,
    scanning: bool,
    progress: Arc<ScanProgress>,
    last_scan: Option<DateTime<Local>>,
    scan_took: Duration,
    errors: Vec<String>,
    watched: bool,
}

/// What the GUI shows per folder.
#[derive(Debug, Clone)]
pub struct FolderStatus {
    pub path: PathBuf,
    pub enabled: bool,
    pub exists: bool,
    pub items: usize,
    pub scanned: bool,
    pub scanning: bool,
    pub scan_dirs: u64,
    pub scan_files: u64,
    pub last_scan: Option<DateTime<Local>>,
    pub scan_took: Duration,
    pub errors: Vec<String>,
    pub watched: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Child {
    Dir { path: String, name: String, items: usize },
    File(FileEntry),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub children: Vec<Child>,
    pub total: usize,
}

pub struct Library {
    hub: Arc<Hub>,
    folders: RwLock<Vec<Folder>>,
    update_id: AtomicU32,
    meta: DashMap<String, MetaEntry>,
    pub live: LiveTracker,
    /// Files listed under "Live recordings" instead of in their folder
    /// (normalised real paths); refreshed by [`Library::sync_live`].
    live_set: RwLock<Vec<String>>,
    watcher: Mutex<Option<notify::RecommendedWatcher>>,
}

struct MetaEntry {
    mtime: SystemTime,
    size: u64,
    at: Instant,
    info: MkvInfo,
}

impl Library {
    pub fn new(hub: Arc<Hub>, heuristic_secs: u64) -> Arc<Library> {
        Arc::new(Library {
            hub,
            folders: RwLock::new(Vec::new()),
            update_id: AtomicU32::new(1),
            meta: DashMap::new(),
            live: LiveTracker::new(heuristic_secs),
            live_set: RwLock::new(Vec::new()),
            watcher: Mutex::new(None),
        })
    }

    /// Something outside the index changed what a Browse returns (settings).
    pub fn bump(&self) {
        self.changed();
    }

    pub fn paused(&self) -> bool {
        self.hub.paused()
    }

    // ── live recordings ─────────────────────────────────────────────────────

    /// `path` (normalised) is inside an enabled folder.
    fn shared(&self, n: &str) -> bool {
        self.folders.read().iter().any(|f| f.enabled && under(n, &norm(&f.path.to_string_lossy())))
    }

    /// Recompute which files are being recorded. When the set changed, the
    /// update id is bumped (players refresh) and the folders of recordings
    /// that just finished are re-read, so the finished file shows up in its
    /// real folder with its final size. Returns whether anything changed.
    pub fn sync_live(&self) -> bool {
        let mut now: Vec<String> = self.live.snapshot().into_iter().filter(|f| f.live).map(|f| norm(&f.path)).filter(|n| self.shared(n)).collect();
        now.sort();
        now.dedup();
        let ended: Vec<String> = {
            let mut set = self.live_set.write();
            if *set == now {
                return false;
            }
            let ended = set.iter().filter(|p| !now.contains(p)).cloned().collect();
            *set = now;
            ended
        };
        self.changed();
        for p in ended {
            if let Some(dir) = Path::new(&p).parent() {
                self.refresh_dir(dir);
            }
        }
        true
    }

    /// Listed under "Live recordings" (and therefore hidden in its folder).
    pub fn is_live_listed(&self, real: &str) -> bool {
        let set = self.live_set.read();
        !set.is_empty() && set.contains(&norm(real))
    }

    /// The recordings in progress inside the shared folders, by path.
    pub fn live_files(&self) -> Vec<FileEntry> {
        let set = self.live_set.read().clone();
        let tracked = self.live.snapshot();
        set.iter()
            .filter_map(|n| {
                // the tracker remembers the path with its real case
                let path = tracked.iter().find(|t| &norm(&t.path) == n).map_or(n.as_str(), |t| t.path.as_str());
                stat_entry(path)
            })
            .collect()
    }

    /// The enabled folders with the number of videos indexed in each.
    pub fn roots(&self) -> Vec<(PathBuf, usize)> {
        self.folders.read().iter().filter(|f| f.enabled).map(|f| (f.path.clone(), f.tree.as_ref().map_or(0, |t| t.total))).collect()
    }

    /// Visit every indexed file together with the shared folder it is in.
    pub fn for_each_file_in_folder(&self, mut f: impl FnMut(&Path, &FileEntry)) {
        for folder in self.folders.read().iter().filter(|f| f.enabled) {
            if let Some(t) = &folder.tree {
                t.for_each_file(&mut |e| f(&folder.path, e));
            }
        }
    }

    /// ContentDirectory SystemUpdateID: bumps whenever the index changes.
    pub fn update_id(&self) -> u32 {
        self.update_id.load(Relaxed)
    }

    fn changed(&self) {
        self.update_id.fetch_add(1, Relaxed);
    }

    // ── folder management (live, no restart) ────────────────────────────────

    /// Make the set of folders match `cfgs`: new ones are scanned and watched,
    /// removed ones disappear from the index immediately, enable/disable takes
    /// effect at once (a disabled folder keeps its index for instant re-enable).
    pub fn set_folders(self: &Arc<Self>, cfgs: &[FolderConfig]) {
        let mut to_scan = Vec::new();
        {
            let mut folders = self.folders.write();
            let mut old: Vec<Folder> = std::mem::take(&mut *folders);
            for c in cfgs {
                let mut f = match old.iter().position(|f| same_path(&f.path, &c.path)) {
                    Some(i) => old.remove(i),
                    None => Folder {
                        path: c.path.clone(),
                        enabled: c.enabled,
                        tree: None,
                        scanning: false,
                        progress: Arc::default(),
                        last_scan: None,
                        scan_took: Duration::ZERO,
                        errors: Vec::new(),
                        watched: false,
                    },
                };
                f.enabled = c.enabled;
                if f.enabled && f.tree.is_none() && !f.scanning {
                    to_scan.push(f.path.clone());
                }
                folders.push(f);
            }
            // folders left in `old` were removed: stop their scans
            for f in old {
                f.progress.cancel.store(true, Relaxed);
            }
        }
        self.changed();
        self.sync_watches();
        for p in to_scan {
            self.rescan(Some(&p));
        }
    }

    /// Full rescan of one folder (or all enabled folders) on background threads.
    pub fn rescan(self: &Arc<Self>, only: Option<&Path>) {
        let targets: Vec<(PathBuf, Arc<ScanProgress>)> = {
            let mut folders = self.folders.write();
            folders
                .iter_mut()
                .filter(|f| f.enabled && !f.scanning && only.is_none_or(|p| same_path(&f.path, p)))
                .map(|f| {
                    f.scanning = true;
                    f.progress = Arc::default();
                    (f.path.clone(), f.progress.clone())
                })
                .collect()
        };
        for (path, progress) in targets {
            let lib = self.clone();
            let spawned = std::thread::Builder::new().name("scan".into()).spawn(move || lib.scan_folder(&path, &progress));
            if let Err(e) = spawned {
                self.hub.error(format!("cannot start scan thread: {e}"));
            }
        }
    }

    fn scan_folder(&self, path: &Path, progress: &Arc<ScanProgress>) {
        let started = Instant::now();
        let mut out = ScanOutput::default();
        let exists = path.is_dir();
        let tree = if exists {
            scan_dir(path, 0, progress, &mut out)
        } else {
            out.errors.push(format!("{}: folder not found", path.display()));
            DirNode::empty(&path.to_string_lossy())
        };
        let cancelled = progress.cancel.load(Relaxed);
        for (p, size) in &out.recent {
            self.live.observe(p, *size);
        }
        let total = tree.total;
        {
            let mut folders = self.folders.write();
            // the folder may have been removed (or re-added) while we scanned
            let Some(f) = folders.iter_mut().find(|f| Arc::ptr_eq(&f.progress, progress)) else { return };
            f.scanning = false;
            if cancelled {
                return;
            }
            f.tree = Some(tree);
            f.last_scan = Some(Local::now());
            f.scan_took = started.elapsed();
            f.errors = out.errors.clone();
        }
        self.changed();
        let msg = format!("scanned {}: {} videos in {:.1}s", path.display(), total, started.elapsed().as_secs_f64());
        if out.errors.is_empty() {
            self.hub.info(msg);
        } else {
            self.hub.warn(format!("{msg}, {} errors (first: {})", out.errors.len(), out.errors[0]));
        }
    }

    /// Incremental update: rescan one directory and splice it into the index.
    pub fn refresh_dir(&self, dir: &Path) {
        let dir_n = norm(&dir.to_string_lossy());
        // the enabled, already-scanned folder that contains `dir`
        let Some(root) = self.folders.read().iter().find(|f| f.enabled && f.tree.is_some() && under(&dir_n, &norm(&f.path.to_string_lossy()))).map(|f| f.path.clone()) else {
            return;
        };
        let root_n = norm(&root.to_string_lossy());
        let progress = ScanProgress::default();
        let mut out = ScanOutput::default();
        let new = dir.is_dir().then(|| scan_dir(dir, 0, &progress, &mut out));
        for (p, size) in &out.recent {
            self.live.observe(p, *size);
        }
        let rel = dir_n[root_n.len()..].trim_matches('\\').to_string();
        // component names with their real case come from the path as given
        let depth = rel.split('\\').filter(|c| !c.is_empty()).count();
        let dir_s = dir.to_string_lossy().replace('/', "\\");
        let all: Vec<&str> = dir_s.split('\\').filter(|c| !c.is_empty()).collect();
        let comps: Vec<&str> = all[all.len().saturating_sub(depth)..].to_vec();
        {
            let mut folders = self.folders.write();
            let Some(f) = folders.iter_mut().find(|f| same_path(&f.path, &root)) else { return };
            let Some(tree) = f.tree.as_mut() else { return };
            if comps.is_empty() {
                *tree = new.unwrap_or_else(|| DirNode::empty(&root.to_string_lossy()));
            } else {
                tree.splice(&comps, new.filter(|n| n.total > 0));
            }
        }
        self.changed();
    }

    /// Re-read the directories that changed on disk since they were indexed
    /// (one `stat` per indexed directory). Catches what the watcher misses:
    /// changes made on another PC to a share, or below a linked folder.
    /// Returns how many directories were re-read.
    pub fn verify(&self) -> usize {
        let mut known: Vec<(String, Option<SystemTime>)> = Vec::new();
        {
            let folders = self.folders.read();
            if folders.iter().any(|f| f.scanning) {
                return 0;
            }
            fn walk(n: &DirNode, out: &mut Vec<(String, Option<SystemTime>)>) {
                out.push((n.path.clone(), n.mtime));
                n.dirs.iter().for_each(|d| walk(d, out));
            }
            for f in folders.iter().filter(|f| f.enabled) {
                if let Some(t) = &f.tree {
                    walk(t, &mut known);
                }
            }
        }
        let mut stale: Vec<PathBuf> = known
            .into_iter()
            .filter(|(p, at)| std::fs::metadata(p).and_then(|m| m.modified()).ok() != *at)
            .map(|(p, _)| PathBuf::from(p))
            .collect();
        // a directory below one that is re-read anyway is redundant
        let all = stale.clone();
        stale.retain(|d| !all.iter().any(|a| a != d && d.starts_with(a)));
        for d in &stale {
            self.refresh_dir(d);
        }
        stale.len()
    }

    /// (Re)create the file watcher for the enabled folders.
    fn sync_watches(self: &Arc<Self>) {
        let mut guard = self.watcher.lock();
        *guard = None; // dropping the old watcher ends its event thread
        let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
        let mut watcher = match notify::recommended_watcher(move |ev| {
            let _ = tx.send(ev);
        }) {
            Ok(w) => w,
            Err(e) => {
                self.hub.error(format!("file watcher unavailable: {e}"));
                return;
            }
        };
        {
            let mut folders = self.folders.write();
            for f in folders.iter_mut() {
                f.watched = false;
                if !f.enabled || !f.path.is_dir() {
                    continue;
                }
                match watcher.watch(&f.path, RecursiveMode::Recursive) {
                    Ok(()) => f.watched = true,
                    Err(e) => self.hub.warn(format!("cannot watch {}: {e} (periodic rescan only)", f.path.display())),
                }
            }
        }
        *guard = Some(watcher);
        let lib = Arc::downgrade(self);
        let spawned = std::thread::Builder::new().name("watch".into()).spawn(move || watch_loop(rx, lib));
        if let Err(e) = spawned {
            self.hub.error(format!("cannot start watcher thread: {e}"));
        }
    }

    fn handle_events(&self, events: Vec<notify::Event>) {
        let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
        for ev in events {
            let data_write = matches!(ev.kind, notify::EventKind::Modify(notify::event::ModifyKind::Data(_)) | notify::EventKind::Modify(notify::event::ModifyKind::Any));
            for p in &ev.paths {
                let s = p.to_string_lossy();
                let video = is_video(&s);
                if data_write && video && self.has_file(&s) {
                    // a known file being written: just a live-recording signal
                    self.live.touch(&s);
                    continue;
                }
                // sidecar images, temp files etc. never change the index; a
                // deleted folder with a dot in its name is not one of them
                if !video && !extension(&s).is_empty() && !p.is_dir() && self.with_node(&s, |_, _| ()).is_none() {
                    continue;
                }
                if let Some(parent) = p.parent() {
                    dirs.insert(parent.to_path_buf());
                }
            }
        }
        // a directory whose ancestor is refreshed anyway is redundant
        let all: Vec<PathBuf> = dirs.iter().cloned().collect();
        for d in &all {
            if all.iter().any(|a| a != d && d.starts_with(a)) {
                dirs.remove(d);
            }
        }
        for d in dirs {
            self.refresh_dir(&d);
        }
    }

    // ── lookups ─────────────────────────────────────────────────────────────

    fn with_node<R>(&self, path: &str, f: impl FnOnce(&DirNode, Option<&str>) -> R) -> Option<R> {
        let n = norm(path);
        let folders = self.folders.read();
        for folder in folders.iter().filter(|f| f.enabled) {
            let root_n = norm(&folder.path.to_string_lossy());
            if !under(&n, &root_n) {
                continue;
            }
            let Some(tree) = folder.tree.as_ref() else {
                if n == root_n {
                    // not scanned yet: an empty container rather than "no such object"
                    return Some(f(&DirNode::empty(&folder.path.to_string_lossy()), None));
                }
                continue;
            };
            let rel = n[root_n.len()..].trim_matches('\\');
            let comps: Vec<&str> = rel.split('\\').filter(|c| !c.is_empty()).collect();
            if comps.is_empty() {
                return Some(f(tree, None));
            }
            let parent = tree.descend(&comps[..comps.len() - 1])?;
            let node = parent.child(comps[comps.len() - 1])?;
            return Some(f(node, Some(&parent.path)));
        }
        None
    }

    fn has_file(&self, path: &str) -> bool {
        let lower = crate::didl::file_name(path).to_lowercase();
        crate::didl::dir_name(path).and_then(|d| self.with_node(d, |n, _| n.files.iter().any(|f| f.name.to_lowercase() == lower))).unwrap_or(false)
    }

    /// One page of a container's children (folders first, then files).
    pub fn browse(&self, id: &str, start: usize, count: usize) -> Option<Page> {
        if id == ROOT_ID {
            let folders = self.folders.read();
            let all: Vec<Child> = folders
                .iter()
                .filter(|f| f.enabled)
                .map(|f| {
                    let path = f.path.to_string_lossy().into_owned();
                    Child::Dir { name: crate::didl::folder_title(&path).to_string(), path, items: f.tree.as_ref().map_or(0, |t| t.total) }
                })
                .collect();
            let total = all.len();
            return Some(Page { children: all.into_iter().skip(start).take(count).collect(), total });
        }
        let path = try_path(id)?;
        // recordings in progress are listed under "Live recordings" only
        let live = self.live_set.read().clone();
        self.with_node(&path, |n, _| {
            let dirs = n.dirs.iter().map(|d| Child::Dir { path: d.path.clone(), name: d.name.clone(), items: d.total });
            let shown = |f: &&FileEntry| live.is_empty() || !live.contains(&norm(&f.real));
            let hidden = if live.is_empty() { 0 } else { n.files.iter().filter(|f| !shown(f)).count() };
            let files = n.files.iter().filter(shown).map(|f| Child::File(f.clone()));
            Page { children: dirs.chain(files).skip(start).take(count).collect(), total: n.dirs.len() + n.files.len() - hidden }
        })
    }

    /// (title, parent id, child count) of a container.
    pub fn container(&self, id: &str) -> Option<(String, String, usize)> {
        let path = try_path(id)?;
        self.with_node(&path, |n, parent| (n.name.clone(), parent.map(id_for).unwrap_or_else(|| ROOT_ID.to_string()), n.dirs.len() + n.files.len()))
    }

    /// An indexed file and the id of its container (BrowseMetadata on an item).
    pub fn file(&self, id: &str) -> Option<(FileEntry, String)> {
        let path = try_path(id)?;
        let lower = crate::didl::file_name(&path).to_lowercase();
        let dir = crate::didl::dir_name(&path)?;
        self.with_node(dir, |n, _| n.files.iter().find(|f| f.name.to_lowercase() == lower).map(|f| (f.clone(), id_for(&n.path))))?
    }

    /// Path for a media/thumbnail id, if it is a video inside an enabled folder.
    /// Deliberately independent of the index (works before/while scanning).
    pub fn resolve_media(&self, id: &str) -> Option<String> {
        let path = try_path(id)?;
        if !is_video(&path) || path.split(['\\', '/']).any(|c| c == "..") {
            return None;
        }
        let n = norm(&path);
        self.folders.read().iter().any(|f| f.enabled && under(&n, &norm(&f.path.to_string_lossy()))).then_some(path)
    }

    pub fn folders(&self) -> Vec<FolderStatus> {
        self.folders
            .read()
            .iter()
            .map(|f| FolderStatus {
                path: f.path.clone(),
                enabled: f.enabled,
                exists: f.path.is_dir(),
                items: f.tree.as_ref().map_or(0, |t| t.total),
                scanned: f.tree.is_some(),
                scanning: f.scanning,
                scan_dirs: f.progress.dirs.load(Relaxed),
                scan_files: f.progress.files.load(Relaxed),
                last_scan: f.last_scan,
                scan_took: f.scan_took,
                errors: f.errors.clone(),
                watched: f.watched,
            })
            .collect()
    }

    pub fn total_items(&self) -> usize {
        self.folders.read().iter().filter(|f| f.enabled).filter_map(|f| f.tree.as_ref()).map(|t| t.total).sum()
    }

    pub fn is_scanning(&self) -> bool {
        self.folders.read().iter().any(|f| f.scanning)
    }

    /// Visit every indexed file of the enabled folders.
    pub fn for_each_file(&self, mut f: impl FnMut(&FileEntry)) {
        for folder in self.folders.read().iter().filter(|f| f.enabled) {
            if let Some(t) = &folder.tree {
                t.for_each_file(&mut f);
            }
        }
    }

    // ── metadata ────────────────────────────────────────────────────────────

    /// Header metadata of a file, cached by (mtime, size); a live file's entry is
    /// reused for 30 s instead (its size changes constantly). Never fails:
    /// unreadable / non-MKV files yield an empty [`MkvInfo`].
    pub fn meta(&self, f: &FileEntry, live: bool) -> MkvInfo {
        let key = norm(&f.real);
        if let Some(e) = self.meta.get(&key) {
            if (e.mtime == f.mtime && e.size == f.size) || (live && e.at.elapsed() < Duration::from_secs(30)) {
                return e.info.clone();
            }
        }
        let mut info = MkvInfo::default();
        if f.real.to_lowercase().ends_with(".mkv") {
            // Bounded: a slow / network file must never hang a Browse. On a read
            // error return empty WITHOUT caching so it is retried later.
            let mut reader = mkv_meta::file_ranges(&f.real, Some(Instant::now() + Duration::from_secs(6)));
            match mkv_meta::read(&mut reader) {
                Ok(Some(i)) => info = i,
                Ok(None) => {}
                Err(_) => return info,
            }
        }
        self.meta.insert(key, MetaEntry { mtime: f.mtime, size: f.size, at: Instant::now(), info: info.clone() });
        info
    }
}

/// Fresh `stat` of a file as an index entry (live files, un-indexed requests).
pub fn stat_entry(path: &str) -> Option<FileEntry> {
    let real = real_path(path);
    let md = std::fs::metadata(&real).ok().filter(|m| m.is_file())?;
    Some(FileEntry {
        name: crate::didl::file_name(path).to_string(),
        path: path.to_string(),
        real,
        size: md.len(),
        mtime: md.modified().unwrap_or(UNIX_EPOCH),
        created: md.created().ok(),
    })
}

/// Identity of the physical file (volume serial, file index): equal for every
/// hard link to the same data. `None` when the file cannot be opened.
#[cfg(windows)]
pub fn file_identity(path: &str) -> Option<(u32, u64)> {
    use std::os::windows::io::AsRawHandle;
    #[repr(C)]
    struct ByHandleFileInformation {
        attributes: u32,
        creation: [u32; 2],
        access: [u32; 2],
        write: [u32; 2],
        volume_serial: u32,
        size_high: u32,
        size_low: u32,
        links: u32,
        index_high: u32,
        index_low: u32,
    }
    extern "system" {
        fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut ByHandleFileInformation) -> i32;
    }
    let file = crate::stream::open_shared(path).ok()?;
    let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
    // SAFETY: the handle is open for the duration of the call and `info`
    // points to a writable BY_HANDLE_FILE_INFORMATION-sized struct.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle() as *mut _, info.as_mut_ptr()) };
    if ok == 0 {
        return None;
    }
    // SAFETY: the call succeeded, so the struct was filled in.
    let info = unsafe { info.assume_init() };
    Some((info.volume_serial, (info.index_high as u64) << 32 | info.index_low as u64))
}

#[cfg(unix)]
pub fn file_identity(path: &str) -> Option<(u32, u64)> {
    use std::os::unix::fs::MetadataExt;
    let md = std::fs::metadata(path).ok()?;
    Some((md.dev() as u32, md.ino()))
}

/// `path` is `root` or below it (both normalised).
pub(crate) fn under(path: &str, root: &str) -> bool {
    path == root || (path.starts_with(root) && (root.ends_with('\\') || path.as_bytes().get(root.len()) == Some(&b'\\')))
}

/// Debounce watcher events: wait for 400 ms of quiet (at most 2 s), then apply.
fn watch_loop(rx: mpsc::Receiver<notify::Result<notify::Event>>, lib: std::sync::Weak<Library>) {
    while let Ok(first) = rx.recv() {
        let mut batch = Vec::new();
        batch.extend(first.ok());
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(400)) {
                Ok(ev) => batch.extend(ev.ok()),
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
        let Some(lib) = lib.upgrade() else { return };
        lib.handle_events(batch);
    }
}

/// Run `f` over `items` on up to `max` threads (metadata warm-up for a page).
pub fn par_for_each<T: Sync>(items: &[T], max: usize, f: impl Fn(&T) + Sync) {
    if items.len() <= 1 {
        items.iter().for_each(f);
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..max.min(items.len()) {
            s.spawn(|| loop {
                match items.get(next.fetch_add(1, Relaxed)) {
                    Some(it) => f(it),
                    None => break,
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"data").unwrap();
    }

    fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
        let t = Instant::now();
        while !ok() {
            assert!(t.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn names(page: &Page) -> Vec<String> {
        page.children
            .iter()
            .map(|c| match c {
                Child::Dir { name, items, .. } => format!("[{name}:{items}]"),
                Child::File(f) => f.name.clone(),
            })
            .collect()
    }

    fn lib_with(folders: &[&Path]) -> Arc<Library> {
        let lib = Library::new(Arc::new(Hub::new()), 10);
        let cfgs: Vec<FolderConfig> = folders.iter().map(|p| FolderConfig { path: p.to_path_buf(), enabled: true }).collect();
        lib.set_folders(&cfgs);
        wait_for("initial scan", || lib.folders().iter().all(|f| f.scanned && !f.scanning));
        lib
    }

    #[test]
    fn ids_are_reversible_and_versioned() {
        let p = r"F:\StripChat\Model [SC]\2025\May\03 x.mkv";
        let id = id_for(p);
        assert!(!id.contains('.') && !id.contains('/') && !id.contains('='));
        assert_eq!(try_path(&id).as_deref(), Some(p));
        assert_eq!(try_path(&format!("{id}.1a2b-ff")).as_deref(), Some(p));
        assert_eq!(try_path("0"), None);
        assert_eq!(try_path("!!!"), None);
        assert_eq!(version_token(false, 1, 0x1a2b, 255), "1a2b-ff");
        assert_eq!(version_token(true, 0xabc, 5, 6), "live-abc");
        assert_eq!(ticks(UNIX_EPOCH), TICKS_AT_UNIX_EPOCH);
        assert!(is_video("a.MKV") && is_video("b.ts") && !is_video("c.jpg") && !is_video("mkv"));
    }

    #[test]
    fn scan_builds_sorted_pruned_tree() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        touch(&r.join("b.mkv"));
        touch(&r.join("A.mp4"));
        touch(&r.join("notes.txt"));
        touch(&r.join("Model").join("2025").join("x.mkv"));
        touch(&r.join("Model").join("cover.jpg"));
        touch(&r.join("Empty").join("readme.txt"));
        let lib = lib_with(&[r]);

        let root = lib.browse(ROOT_ID, 0, usize::MAX).unwrap();
        assert_eq!(root.total, 1);
        let Child::Dir { path, items, .. } = &root.children[0] else { panic!() };
        assert_eq!(*items, 3);
        let rid = id_for(path);
        let page = lib.browse(&rid, 0, usize::MAX).unwrap();
        assert_eq!(names(&page), ["[Model:1]", "A.mp4", "b.mkv"]);
        // paging
        let p2 = lib.browse(&rid, 1, 1).unwrap();
        assert_eq!((names(&p2), p2.total), (vec!["A.mp4".to_string()], 3));
        // container metadata + parent chain
        let model = id_for(&r.join("Model").to_string_lossy());
        assert_eq!(lib.container(&model).unwrap(), ("Model".to_string(), rid.clone(), 1));
        assert_eq!(lib.container(&rid).unwrap().1, ROOT_ID);
        let y = id_for(&r.join("model").join("2025").to_string_lossy()); // case-insensitive
        assert_eq!(lib.container(&y).unwrap().1, model);
        assert!(lib.container(&id_for(&r.join("Empty").to_string_lossy())).is_none());
        // items
        let (f, parent) = lib.file(&id_for(&r.join("b.mkv").to_string_lossy())).unwrap();
        assert_eq!((f.name.as_str(), f.size, parent), ("b.mkv", 4, rid));
        assert_eq!(lib.total_items(), 3);
    }

    #[test]
    fn verify_drops_what_was_deleted_behind_the_watchers_back() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        touch(&r.join("keep.mkv"));
        touch(&r.join("2026.12.14").join("gone.mkv"));
        touch(&r.join("Model").join("old.mkv"));
        touch(&r.join("Model").join("new.mkv"));
        // no watcher: only verify() may notice
        let lib = Library::new(Arc::new(Hub::new()), 10);
        lib.folders.write().push(Folder {
            path: r.to_path_buf(),
            enabled: true,
            tree: None,
            scanning: true,
            progress: Arc::default(),
            last_scan: None,
            scan_took: Duration::ZERO,
            errors: Vec::new(),
            watched: false,
        });
        let progress = lib.folders.read()[0].progress.clone();
        lib.scan_folder(r, &progress);
        assert_eq!(lib.total_items(), 4);
        assert_eq!(lib.verify(), 0, "nothing changed yet");

        std::fs::remove_dir_all(r.join("2026.12.14")).unwrap();
        std::fs::remove_file(r.join("Model").join("old.mkv")).unwrap();
        assert!(lib.verify() >= 1);
        assert_eq!(lib.total_items(), 2);
        let model = lib.browse(&id_for(&r.join("Model").to_string_lossy()), 0, usize::MAX).unwrap();
        assert_eq!(names(&model), ["new.mkv"]);
        assert_eq!(lib.verify(), 0, "settled");
    }

    #[test]
    fn media_ids_are_confined_to_enabled_folders() {
        let d = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        touch(&d.path().join("a.mkv"));
        touch(&other.path().join("secret.mkv"));
        let lib = lib_with(&[d.path()]);
        let ok = d.path().join("a.mkv").to_string_lossy().into_owned();
        assert_eq!(lib.resolve_media(&id_for(&ok)), Some(ok.clone()));
        assert_eq!(lib.resolve_media(&format!("{}.live-1", id_for(&ok))), Some(ok));
        assert_eq!(lib.resolve_media(&id_for(&other.path().join("secret.mkv").to_string_lossy())), None);
        assert_eq!(lib.resolve_media(&id_for(&d.path().join("x.txt").to_string_lossy())), None);
        let sneaky = format!("{}\\..\\{}\\secret.mkv", d.path().display(), other.path().file_name().unwrap().to_string_lossy());
        assert_eq!(lib.resolve_media(&id_for(&sneaky)), None);
        // a sibling whose name merely starts with the folder name is outside
        assert!(!under(r"c:\media2\a.mkv", r"c:\media"));
        assert!(under(r"c:\media\a.mkv", r"c:\media") && under(r"c:\a.mkv", r"c:\"));
    }

    #[test]
    fn folders_add_remove_disable_live() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        touch(&a.path().join("a.mkv"));
        touch(&b.path().join("b1.mkv"));
        touch(&b.path().join("b2.mkv"));
        let lib = lib_with(&[a.path()]);
        let id0 = lib.update_id();
        assert_eq!(lib.browse(ROOT_ID, 0, 99).unwrap().total, 1);
        let b_id = id_for(&b.path().to_string_lossy());
        assert!(lib.browse(&b_id, 0, 99).is_none());

        // add
        let mut cfgs = vec![FolderConfig { path: a.path().into(), enabled: true }, FolderConfig { path: b.path().into(), enabled: true }];
        lib.set_folders(&cfgs);
        wait_for("scan of added folder", || lib.total_items() == 3);
        assert!(lib.update_id() > id0);
        assert_eq!(lib.browse(&b_id, 0, 99).unwrap().total, 2);

        // disable: gone from browse and media, index kept
        cfgs[1].enabled = false;
        lib.set_folders(&cfgs);
        assert_eq!(lib.browse(ROOT_ID, 0, 99).unwrap().total, 1);
        assert!(lib.browse(&b_id, 0, 99).is_none());
        assert!(lib.resolve_media(&id_for(&b.path().join("b1.mkv").to_string_lossy())).is_none());
        let st = lib.folders();
        assert!(!st[1].enabled && st[1].items == 2);

        // re-enable is instant (no rescan needed)
        cfgs[1].enabled = true;
        lib.set_folders(&cfgs);
        assert_eq!(lib.browse(&b_id, 0, 99).unwrap().total, 2);

        // remove
        cfgs.remove(0);
        lib.set_folders(&cfgs);
        assert_eq!(lib.folders().len(), 1);
        assert!(lib.browse(&id_for(&a.path().to_string_lossy()), 0, 99).is_none());
        assert_eq!(lib.total_items(), 2);
    }

    #[test]
    fn refresh_dir_splices_changes() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        touch(&r.join("a.mkv"));
        let lib = lib_with(&[r]);
        let rid = id_for(&r.to_string_lossy());

        // new nested directory
        touch(&r.join("New").join("Deep").join("n.mkv"));
        lib.refresh_dir(&r.join("New").join("Deep"));
        assert_eq!(names(&lib.browse(&rid, 0, 99).unwrap()), ["[New:1]", "a.mkv"]);
        let deep = id_for(&r.join("New").join("Deep").to_string_lossy());
        assert_eq!(names(&lib.browse(&deep, 0, 99).unwrap()), ["n.mkv"]);

        // file removed -> empty branches are pruned
        std::fs::remove_file(r.join("New").join("Deep").join("n.mkv")).unwrap();
        lib.refresh_dir(&r.join("New").join("Deep"));
        assert_eq!(names(&lib.browse(&rid, 0, 99).unwrap()), ["a.mkv"]);
        assert!(lib.browse(&deep, 0, 99).is_none());

        // change directly in the root
        touch(&r.join("b.mkv"));
        lib.refresh_dir(r);
        assert_eq!(names(&lib.browse(&rid, 0, 99).unwrap()), ["a.mkv", "b.mkv"]);
        // outside any folder: ignored
        lib.refresh_dir(Path::new(r"Z:\nowhere"));
    }

    #[test]
    fn watcher_picks_up_new_and_deleted_files() {
        let d = tempfile::tempdir().unwrap();
        // canonical path so watcher event paths match the configured folder
        let r = d.path().canonicalize().unwrap();
        let r = PathBuf::from(r.to_string_lossy().trim_start_matches(r"\\?\").to_string());
        touch(&r.join("a.mkv"));
        let lib = lib_with(&[&r]);
        assert!(lib.folders()[0].watched);
        touch(&r.join("Sub").join("new.mkv"));
        wait_for("watcher to index the new file", || lib.total_items() == 2);
        std::fs::remove_file(r.join("a.mkv")).unwrap();
        wait_for("watcher to drop the deleted file", || lib.total_items() == 1);
        let rid = id_for(&r.to_string_lossy());
        assert_eq!(names(&lib.browse(&rid, 0, 99).unwrap()), ["[Sub:1]"]);
    }
}
