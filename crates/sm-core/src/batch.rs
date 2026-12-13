//! Unprocessed batches.
//!
//! Every move to "unprocessed" lands in a batch folder next to the downloads
//! folder: `unprocessed` is always the newest batch, older batches are
//! `unprocessed 2`, `unprocessed 3`, … numbered from newest to oldest. A new
//! batch never mixes with an older one, so a merge tool that joins every clip
//! of a model folder never fuses two separate moves.

use parking_lot::Mutex;
use std::path::{Path, PathBuf};

/// Name of batch `i` (0 = newest).
pub fn batch_name(i: usize) -> String {
    if i == 0 { "unprocessed".to_owned() } else { format!("unprocessed {}", i + 1) }
}

/// Batch number of a folder name: `unprocessed` is 1, `unprocessed N` is N
/// (N ≥ 2). Other names (`unprocessed-laptop`, …) are not batches.
pub fn batch_index(name: &str) -> Option<u32> {
    if name.eq_ignore_ascii_case("unprocessed") {
        return Some(1);
    }
    let head = name.get(..12)?;
    if !head.eq_ignore_ascii_case("unprocessed ") {
        return None;
    }
    let n: u32 = name[12..].trim().parse().ok()?;
    (n >= 2).then_some(n)
}

/// The batch folders in `base`, newest first. Order comes from the batch
/// number, not file times: a merge tool writing its output into an old
/// batch must not make that batch look new.
pub fn batch_dirs(base: &Path) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(base) else { return Vec::new() };
    let mut found: Vec<(u32, PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| Some((batch_index(&e.file_name().to_string_lossy())?, e.path())))
        .collect();
    found.sort_by_key(|(n, _)| *n);
    found.into_iter().map(|(_, p)| p).collect()
}

static BATCH_LOCK: Mutex<()> = Mutex::new(());

/// Make room for a new batch: empty batch folders are removed, the others
/// are renamed `unprocessed 2`, `unprocessed 3`, … from newest to oldest,
/// and an empty `unprocessed` is created and returned. All or nothing: when
/// a folder cannot be renamed (a file in it is open, e.g. a merge running
/// on it), every rename is undone and an error is returned.
pub fn open_new_batch(base: &Path) -> Result<PathBuf, String> {
    let _g = BATCH_LOCK.lock();
    open_new_batch_locked(base)
}

/// Batch for moving one model folder: the newest batch, unless that batch
/// already holds a folder with this name (then a new batch is opened, so the
/// model's clips from two moves are never mixed).
pub fn batch_for_model(base: &Path, folder_name: &str) -> Result<PathBuf, String> {
    let _g = BATCH_LOCK.lock();
    let newest = base.join(batch_name(0));
    if newest.is_dir() && !newest.join(folder_name).exists() {
        return Ok(newest);
    }
    open_new_batch_locked(base)
}

fn open_new_batch_locked(base: &Path) -> Result<PathBuf, String> {
    for d in batch_dirs(base) {
        if !has_file(&d) {
            remove_tree_if_empty(&d);
        }
    }
    let plan: Vec<(PathBuf, PathBuf)> = batch_dirs(base)
        .into_iter()
        .enumerate()
        .map(|(i, d)| (d, base.join(batch_name(i + 1))))
        .filter(|(from, to)| from != to)
        .collect();

    let undo = |done: &[(PathBuf, PathBuf)]| {
        for (from, to) in done.iter().rev() {
            let _ = std::fs::rename(to, from);
        }
    };
    // Phase 1: every folder that changes name goes to a temporary name, so
    // no target name is still taken while phase 2 runs.
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut temps: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (from, to) in &plan {
        let tmp = free_temp_name(base);
        if let Err(e) = std::fs::rename(from, &tmp) {
            undo(&done);
            return Err(format!("Cannot renumber '{}' ({e}); is a file in it open?", from.display()));
        }
        done.push((from.clone(), tmp.clone()));
        temps.push((tmp, to.clone()));
    }
    // Phase 2: temporary names to the final ones.
    let mut done2: Vec<(PathBuf, PathBuf)> = Vec::new();
    for (tmp, to) in &temps {
        if let Err(e) = std::fs::rename(tmp, to) {
            undo(&done2);
            undo(&done);
            return Err(format!("Cannot rename to '{}' ({e})", to.display()));
        }
        done2.push((tmp.clone(), to.clone()));
    }

    let newest = base.join(batch_name(0));
    std::fs::create_dir_all(&newest).map_err(|e| format!("Cannot create '{}': {e}", newest.display()))?;
    Ok(newest)
}

fn free_temp_name(base: &Path) -> PathBuf {
    (0u32..)
        .map(|i| base.join(format!(".unprocessed-renumber-{i}")))
        .find(|p| !p.exists())
        .expect("a free temporary name")
}

fn has_file(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| {
        let p = e.path();
        if p.is_dir() { has_file(&p) } else { true }
    })
}

/// Remove `dir` and its subfolders when none of them holds a file.
fn remove_tree_if_empty(dir: &Path) {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.path().is_dir() {
                remove_tree_if_empty(&e.path());
            }
        }
    }
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("sm-batch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names() {
        assert_eq!((batch_name(0), batch_name(1), batch_name(4)), ("unprocessed".into(), "unprocessed 2".into(), "unprocessed 5".into()));
        assert_eq!(batch_index("unprocessed"), Some(1));
        assert_eq!(batch_index("Unprocessed 3"), Some(3));
        for other in ["unprocessed-laptop", "unprocessed 1", "unprocessed x", "unprocessed2", "downloads", "unprocessed é"] {
            assert_eq!(batch_index(other), None, "{other}");
        }
    }

    #[test]
    fn renumbering() {
        let base = test_dir("renumber");
        let put = |dir: &str, body: &[u8]| {
            let p = base.join(dir).join("alice [SC]");
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("1.mkv"), body).unwrap();
        };
        put("unprocessed", b"newest");
        put("unprocessed 2", b"middle");
        put("unprocessed 4", b"oldest"); // a gap: batch 3 was deleted
        put("unprocessed-laptop", b"laptop");
        std::fs::create_dir_all(base.join("unprocessed 7").join("empty")).unwrap();

        let fresh = open_new_batch(&base).unwrap();
        assert_eq!(fresh, base.join("unprocessed"));
        assert!(!has_file(&fresh));
        let read = |dir: &str| std::fs::read(base.join(dir).join("alice [SC]").join("1.mkv")).unwrap();
        assert_eq!(read("unprocessed 2"), b"newest");
        assert_eq!(read("unprocessed 3"), b"middle");
        assert_eq!(read("unprocessed 4"), b"oldest");
        assert_eq!(read("unprocessed-laptop"), b"laptop", "not a batch, untouched");
        assert!(!base.join("unprocessed 5").exists() && !base.join("unprocessed 7").exists(), "empty batch removed");

        // One model: reuse the newest batch until it already has that model
        assert_eq!(batch_for_model(&base, "alice [SC]").unwrap(), base.join("unprocessed"));
        put("unprocessed", b"newer");
        assert_eq!(batch_for_model(&base, "bob [SC]").unwrap(), base.join("unprocessed"));
        assert_eq!(batch_for_model(&base, "alice [SC]").unwrap(), base.join("unprocessed"));
        assert_eq!(read("unprocessed 2"), b"newer", "alice was already there: new batch opened");
        assert_eq!(read("unprocessed 5"), b"oldest");
        let _ = std::fs::remove_dir_all(base);
    }

    #[cfg(windows)]
    #[test]
    fn renumbering_is_undone_when_a_batch_is_in_use() {
        let base = test_dir("inuse");
        for (dir, body) in [("unprocessed", &b"a"[..]), ("unprocessed 2", b"b")] {
            std::fs::create_dir_all(base.join(dir)).unwrap();
            std::fs::write(base.join(dir).join("1.mkv"), body).unwrap();
        }
        // An open handle without delete sharing blocks renaming its folder
        use std::os::windows::fs::OpenOptionsExt;
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(base.join("unprocessed 2").join("1.mkv")).unwrap();
        assert!(open_new_batch(&base).is_err());
        assert_eq!(std::fs::read(base.join("unprocessed").join("1.mkv")).unwrap(), b"a", "first rename undone");
        assert_eq!(std::fs::read(base.join("unprocessed 2").join("1.mkv")).unwrap(), b"b");
        drop(held);
        assert!(open_new_batch(&base).is_ok());
        assert_eq!(std::fs::read(base.join("unprocessed 3").join("1.mkv")).unwrap(), b"b");
        let _ = std::fs::remove_dir_all(base);
    }
}
