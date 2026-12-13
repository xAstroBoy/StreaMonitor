//! Output paths, file numbering, post-recording cleanup and the
//! move-to-unprocessed file operations.

use chrono::{DateTime, Local};
use parking_lot::Mutex;
use sm_core::config::{build_folder_name, expand_format_tokens, AppConfig};
use std::path::{Path, PathBuf};

/// Highest sequential file number tried before giving up.
pub const MAX_FILE_NUMBER: u32 = 999_999;

/// Serialises numbering across bots (two bots may share a folder format).
static FILE_NUMBER_LOCK: Mutex<()> = Mutex::new(());

/// Portrait (phone) video: taller than wide. Placeholder sizes are ignored.
pub fn is_portrait(width: u32, height: u32) -> bool {
    width > 100 && height > 100 && (width as f32 / height as f32) < 0.85
}

/// `downloads/<folder format>`.
pub fn output_folder(cfg: &AppConfig, username: &str, slug: &str) -> PathBuf {
    cfg.downloads_dir.join(build_folder_name(&cfg.folder_format, username, slug))
}

fn file_len(p: &Path) -> Option<u64> {
    std::fs::metadata(p).ok().filter(|m| m.is_file()).map(|m| m.len())
}

/// `dir/stem<suffix>` for a final path `dir/stem.ext`.
fn with_stem_suffix(final_path: &Path, suffix: &str) -> PathBuf {
    let stem = final_path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    final_path.with_file_name(format!("{stem}{suffix}"))
}

/// Temp files a recorder may leave next to `final_path`.
pub fn sidecars_for(final_path: &Path) -> Vec<PathBuf> {
    [".tmp.ts", ".ts.tmp", ".segment.tmp", ".part", ".tmp"].iter().map(|s| with_stem_suffix(final_path, s)).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPath {
    pub path: PathBuf,
    /// Sequential number used (0 when the format has no `{n}`).
    pub file_number: u32,
}

/// Pick the output file for a new recording and create its folder.
///
/// * Portrait sessions go into a `Mobile` subfolder.
/// * Zero-byte files with the container's extension are deleted first.
/// * With `{n}` in the format the first free number is used; a number is
///   taken when its file has data or a non-empty sidecar temp file exists
///   (zero-byte ones are removed and the slot reused).
/// * Without `{n}` the expanded name is used, with `_1`, `_2`, … appended
///   when it already exists.
pub fn generate_output_path(
    cfg: &AppConfig,
    username: &str,
    slug: &str,
    mobile: bool,
    now: DateTime<Local>,
) -> std::io::Result<OutputPath> {
    let _guard = FILE_NUMBER_LOCK.lock();

    let mut dir = output_folder(cfg, username, slug);
    if mobile {
        dir.push("Mobile");
    }
    std::fs::create_dir_all(&dir)?;

    let ext = cfg.container.extension(); // ".mkv"
    let ext_bare = ext.trim_start_matches('.');

    // Pass 1: delete zero-byte final files
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            let matches_ext =
                p.extension().map(|e| e.to_string_lossy().eq_ignore_ascii_case(ext_bare)).unwrap_or(false);
            if matches_ext && file_len(&p) == Some(0) && std::fs::remove_file(&p).is_ok() {
                tracing::debug!("Deleted zero-byte file: {}", p.display());
            }
        }
    }

    let name_format = if cfg.filename_format.is_empty() { "{n}" } else { cfg.filename_format.as_str() };

    if name_format.contains("{n}") {
        let base = expand_format_tokens(name_format, username, slug, now);
        for n in 1..=MAX_FILE_NUMBER {
            let candidate = dir.join(format!("{}{ext}", base.replace("{n}", &n.to_string())));
            if candidate.exists() {
                match file_len(&candidate) {
                    Some(0) => {
                        let _ = std::fs::remove_file(&candidate);
                    }
                    _ => continue, // taken (or not a plain file)
                }
            }
            let mut blocked = false;
            for sidecar in sidecars_for(&candidate) {
                if !sidecar.exists() {
                    continue;
                }
                if file_len(&sidecar) == Some(0) {
                    let _ = std::fs::remove_file(&sidecar);
                } else {
                    blocked = true;
                    break;
                }
            }
            if !blocked {
                return Ok(OutputPath { path: candidate, file_number: n });
            }
        }
        tracing::error!("generate_output_path: exhausted {MAX_FILE_NUMBER} slots");
        let fallback = dir.join(format!("{}{ext}", base.replace("{n}", &MAX_FILE_NUMBER.to_string())));
        return Ok(OutputPath { path: fallback, file_number: MAX_FILE_NUMBER });
    }

    let filename = expand_format_tokens(name_format, username, slug, now);
    let mut candidate = dir.join(format!("{filename}{ext}"));
    if candidate.exists() {
        for suffix in 1..=MAX_FILE_NUMBER {
            let suffixed = dir.join(format!("{filename}_{suffix}{ext}"));
            if !suffixed.exists() {
                candidate = suffixed;
                break;
            }
        }
    }
    Ok(OutputPath { path: candidate, file_number: 0 })
}

/// `std::stoi`: leading whitespace, optional sign, then digits; the rest of
/// the string is ignored. `None` when there is no number.
pub fn leading_int(s: &str) -> Option<i64> {
    let s = s.trim_start();
    let (neg, digits) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let end = digits.bytes().take_while(u8::is_ascii_digit).count();
    let n: i64 = digits[..end].parse().ok()?;
    Some(if neg { -n } else { n })
}

/// Output path used by cross-register groups: plain `<n>.<ext>`, one above
/// the highest number present in the folder (any extension).
pub fn group_next_path(cfg: &AppConfig, username: &str, slug: &str, mobile: bool) -> std::io::Result<PathBuf> {
    let _guard = FILE_NUMBER_LOCK.lock();
    let mut dir = output_folder(cfg, username, slug);
    if mobile {
        dir.push("Mobile");
    }
    std::fs::create_dir_all(&dir)?;
    let mut num: i64 = 1;
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            if let Some(n) = p.file_stem().and_then(|s| leading_int(&s.to_string_lossy())) {
                if n >= num {
                    num = n + 1;
                }
            }
        }
    }
    Ok(dir.join(format!("{num}{}", cfg.container.extension())))
}

/// File-system half of the post-download cleanup. Returns the final verdict:
/// `ok` becomes false when the output is missing or empty. On failure,
/// zero-byte outputs and temp files that are empty or contain an HTML error
/// page are removed; temp files with real data are kept.
pub fn post_download_cleanup(final_path: &Path, mut ok: bool) -> bool {
    let tmp_ts = with_stem_suffix(final_path, ".tmp.ts");
    let actual = if tmp_ts.exists() && !final_path.exists() { tmp_ts } else { final_path.to_path_buf() };

    if ok && file_len(&actual).unwrap_or(0) == 0 {
        tracing::error!("Output file is 0 KB or missing: {}", actual.display());
        if actual.exists() && std::fs::remove_file(&actual).is_ok() {
            tracing::info!("Removed zero-byte output file");
        }
        ok = false;
    }

    if !ok {
        if file_len(&actual) == Some(0) && std::fs::remove_file(&actual).is_ok() {
            tracing::info!("Removed failed output file");
        }
        for tmp in sidecars_for(final_path) {
            if !tmp.exists() {
                continue;
            }
            let should_delete = match read_head(&tmp, 512) {
                Ok(head) if head.is_empty() => true,
                Ok(head) => {
                    let sniff = String::from_utf8_lossy(&head).to_lowercase();
                    let html = sniff.contains("<html") || sniff.contains("<!doctype");
                    if html {
                        tracing::warn!("Temp file contains HTML: {}", tmp.display());
                    }
                    html
                }
                Err(_) => true,
            };
            if should_delete && std::fs::remove_file(&tmp).is_ok() {
                tracing::debug!("Cleaned up temp file: {}", tmp.display());
            }
        }
    }
    ok
}

fn read_head(path: &Path, max: usize) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut buf = Vec::with_capacity(max);
    std::fs::File::open(path)?.take(max as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

/// The video file a thumbnail should be made from: the final file, or its
/// `.tmp.ts` when only that exists. `None` when neither has data.
pub fn thumbnail_source(final_path: &Path) -> Option<PathBuf> {
    let tmp_ts = with_stem_suffix(final_path, ".tmp.ts");
    let video = if !final_path.exists() && tmp_ts.exists() { tmp_ts } else { final_path.to_path_buf() };
    (file_len(&video).unwrap_or(0) > 0).then_some(video)
}

// ─────────────────────────────────────────────────────────────────
// Disk
// ─────────────────────────────────────────────────────────────────

/// (total, available) bytes of the volume holding `path`.
pub fn disk_space(path: &Path) -> Option<(u64, u64)> {
    let abs = std::path::absolute(path).ok()?;
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            s.to_lowercase()
        } else {
            s
        }
    };
    let target = norm(&abs);
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .list()
        .iter()
        .filter_map(|d| {
            let mount = norm(d.mount_point());
            let prefix = mount.trim_end_matches('/');
            let under = target == prefix || target.starts_with(&format!("{prefix}/")) || prefix.is_empty();
            under.then(|| (mount.len(), d.total_space(), d.available_space()))
        })
        .max_by_key(|(len, _, _)| *len)
        .map(|(_, total, avail)| (total, avail))
}

/// Free space of the volume holding `path`, in percent.
pub fn free_disk_percent(path: &Path) -> Option<f32> {
    let (total, avail) = disk_space(path)?;
    (total > 0).then(|| avail as f32 * 100.0 / total as f32)
}

// ─────────────────────────────────────────────────────────────────
// Move to "unprocessed"
// ─────────────────────────────────────────────────────────────────

/// `<downloads>/../unprocessed`: the newest batch.
pub fn unprocessed_dir(cfg: &AppConfig) -> PathBuf {
    batch_base(cfg).join(batch_name(0))
}

/// The folder that holds the unprocessed batches: the downloads folder's parent.
pub fn batch_base(cfg: &AppConfig) -> PathBuf {
    cfg.downloads_dir.parent().map(Path::to_path_buf).unwrap_or_default()
}

pub use sm_core::batch::{batch_dirs, batch_for_model, batch_index, batch_name, open_new_batch};

/// Does `dir` hold a file that `skip` would not leave behind?
pub fn has_movable_file(dir: &Path, skip: &dyn Fn(&Path) -> bool) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| {
        let p = e.path();
        if p.is_dir() { has_movable_file(&p, skip) } else { !skip(&p) }
    })
}

/// Destination for `filename` in `dest_dir` that never overwrites: on a
/// clash the file gets the next free number after the highest numeric name
/// with the same extension.
pub fn safe_dest_path(dest_dir: &Path, filename: &Path) -> PathBuf {
    let dst = dest_dir.join(filename);
    if !dst.exists() {
        return dst;
    }
    let ext = filename.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
    let mut max_n: i64 = -1;
    if let Ok(rd) = std::fs::read_dir(dest_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let e_ext = p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default();
            if e_ext != ext {
                continue;
            }
            if let Some(n) = p.file_stem().and_then(|s| leading_int(&s.to_string_lossy())) {
                max_n = max_n.max(n);
            }
        }
    }
    let mut next = (max_n + 1).max(0);
    loop {
        let candidate = dest_dir.join(format!("{next}{ext}"));
        if !candidate.exists() {
            return candidate;
        }
        next += 1;
    }
}

/// What a folder move did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MoveCounts {
    pub moved: usize,
    /// Files left where they are because `skip` said so.
    pub skipped: usize,
}

/// Move everything under `src` into `dst` (recursively, e.g. `Mobile/`),
/// never overwriting. Files for which `skip` answers true stay where they
/// are. Falls back to copy + delete across volumes.
pub fn move_contents(src: &Path, dst: &Path, skip: &dyn Fn(&Path) -> bool) -> MoveCounts {
    let mut counts = MoveCounts::default();
    let Ok(rd) = std::fs::read_dir(src) else { return counts };
    for entry in rd.flatten() {
        let p = entry.path();
        let Some(name) = p.file_name() else { continue };
        if p.is_dir() {
            let sub = move_contents(&p, &dst.join(name), skip);
            counts.moved += sub.moved;
            counts.skipped += sub.skipped;
        } else if skip(&p) {
            counts.skipped += 1;
        } else {
            let _ = std::fs::create_dir_all(dst);
            let target = safe_dest_path(dst, Path::new(name));
            if std::fs::rename(&p, &target).is_ok() {
                counts.moved += 1;
            } else if !target.exists() && std::fs::copy(&p, &target).is_ok() {
                let _ = std::fs::remove_file(&p);
                counts.moved += 1;
            }
        }
    }
    counts
}

/// Move a download folder into `dest`, merging with what is there. The
/// source folder and its subfolders are removed when they end up empty.
pub fn move_folder(source: &Path, dest: &Path, skip: &dyn Fn(&Path) -> bool) -> MoveCounts {
    let counts = move_contents(source, dest, skip);
    remove_empty_dirs(source, true);
    counts
}

/// Is `file` one of the `active` recordings, or a temp file next to one
/// (`<stem>.tmp.ts` and the like)?
pub fn belongs_to_recording(file: &Path, active: &[PathBuf]) -> bool {
    active.iter().any(|a| {
        if file == a {
            return true;
        }
        let (Some(stem), Some(name)) = (a.file_stem(), file.file_name()) else { return false };
        file.parent() == a.parent() && name.to_string_lossy().starts_with(&format!("{}.", stem.to_string_lossy()))
    })
}

/// Put a finished recording into the folder that matches its orientation:
/// `Mobile/` below the model's folder for portrait, the model's folder
/// itself otherwise. Returns where the file is now (unchanged when it is
/// already in the right place or cannot be moved).
pub fn move_to_orientation_folder(file: &Path, mobile: bool) -> PathBuf {
    let (Some(dir), Some(name)) = (file.parent(), file.file_name()) else { return file.to_path_buf() };
    let in_mobile = dir.file_name().map(|n| n == "Mobile").unwrap_or(false);
    if in_mobile == mobile || !file.is_file() {
        return file.to_path_buf();
    }
    let target_dir = if mobile { dir.join("Mobile") } else { dir.parent().map(Path::to_path_buf).unwrap_or_default() };
    let _guard = FILE_NUMBER_LOCK.lock();
    if std::fs::create_dir_all(&target_dir).is_err() {
        return file.to_path_buf();
    }
    let target = safe_dest_path(&target_dir, Path::new(name));
    match std::fs::rename(file, &target) {
        Ok(()) => {
            if in_mobile {
                let _ = std::fs::remove_dir(dir); // only when empty
            }
            target
        }
        Err(e) => {
            tracing::warn!("Cannot move {} to {}: {e}", file.display(), target_dir.display());
            file.to_path_buf()
        }
    }
}

fn dir_is_empty(p: &Path) -> bool {
    std::fs::read_dir(p).map(|mut rd| rd.next().is_none()).unwrap_or(false)
}

/// Remove empty directories under `root`, deepest first; `root` itself too
/// when `include_root` is set and it ends up empty.
pub fn remove_empty_dirs(root: &Path, include_root: bool) {
    fn walk(dir: &Path) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                walk(&p);
                if dir_is_empty(&p) && std::fs::remove_dir(&p).is_ok() {
                    tracing::info!("Removed empty dir: {}", p.display());
                }
            }
        }
    }
    walk(root);
    if include_root && root.is_dir() && dir_is_empty(root) && std::fs::remove_dir(root).is_ok() {
        tracing::info!("Removed empty folder: {}", root.display());
    }
}

/// Does `dir` hold at least one regular file, at any depth?
pub fn has_any_file(dir: &Path) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.flatten().any(|e| {
        let p = e.path();
        if p.is_dir() {
            has_any_file(&p)
        } else {
            p.is_file()
        }
    })
}

/// (bytes, file count) of every regular file under `dir`.
pub fn dir_usage(dir: &Path) -> (u64, u64) {
    let mut total = (0u64, 0u64);
    let Ok(rd) = std::fs::read_dir(dir) else { return total };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() {
            let (b, c) = dir_usage(&p);
            total.0 += b;
            total.1 += c;
        } else if let Some(len) = file_len(&p) {
            total.0 += len;
            total.1 += 1;
        }
    }
    total
}

#[cfg(test)]
pub(crate) fn test_dir(tag: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let dir =
        std::env::temp_dir().join(format!("sm-app-{tag}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn cfg(root: &Path, filename_format: &str) -> AppConfig {
        AppConfig {
            downloads_dir: root.join("downloads"),
            filename_format: filename_format.into(),
            ..AppConfig::default()
        }
    }

    fn now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2025, 7, 10, 14, 30, 22).unwrap()
    }

    fn name(p: &OutputPath) -> String {
        p.path.file_name().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn default_format_is_timestamped_with_suffix_on_clash() {
        let root = test_dir("ts");
        let c = cfg(&root, "{model}_{site}_{datetime}");
        let p = generate_output_path(&c, "alice", "SC", false, now()).unwrap();
        assert_eq!(p.path, root.join("downloads").join("alice [SC]").join("alice_SC_20250710-143022.mkv"));
        assert_eq!(p.file_number, 0);
        assert!(p.path.parent().unwrap().is_dir());

        std::fs::write(&p.path, b"data").unwrap();
        let p2 = generate_output_path(&c, "alice", "SC", false, now()).unwrap();
        assert_eq!(name(&p2), "alice_SC_20250710-143022_1.mkv");
        std::fs::write(&p2.path, b"data").unwrap();
        assert_eq!(name(&generate_output_path(&c, "alice", "SC", false, now()).unwrap()), "alice_SC_20250710-143022_2.mkv");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn mobile_subfolder_folder_format_and_container() {
        let root = test_dir("mobile");
        let mut c = cfg(&root, "{date}_{time}");
        c.folder_format = "{site}-{model}".into();
        c.container = sm_core::ContainerFormat::Mp4;
        let p = generate_output_path(&c, "bob", "CB", true, now()).unwrap();
        assert_eq!(p.path, root.join("downloads").join("CB-bob").join("Mobile").join("2025-07-10_14-30-22.mp4"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sequential_numbering_fills_first_gap() {
        let root = test_dir("seq");
        let c = cfg(&root, "{n}");
        let dir = root.join("downloads").join("alice [SC]");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("1.mkv"), b"x").unwrap();
        std::fs::write(dir.join("2.mkv"), b"").unwrap(); // zero-byte: reused
        std::fs::write(dir.join("3.mkv"), b"x").unwrap();
        std::fs::write(dir.join("9.MKV"), b"").unwrap(); // zero-byte, other case: deleted
        std::fs::write(dir.join("empty.txt"), b"").unwrap(); // other extension: kept

        let p = generate_output_path(&c, "alice", "SC", false, now()).unwrap();
        assert_eq!((name(&p).as_str(), p.file_number), ("2.mkv", 2));
        assert!(!dir.join("2.mkv").exists());
        assert!(!dir.join("9.MKV").exists());
        assert!(dir.join("empty.txt").exists());

        std::fs::write(&p.path, b"x").unwrap();
        let p = generate_output_path(&c, "alice", "SC", false, now()).unwrap();
        assert_eq!((name(&p).as_str(), p.file_number), ("4.mkv", 4));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn sequential_numbering_respects_sidecars() {
        let root = test_dir("sidecar");
        let c = cfg(&root, "{model}-{n}");
        let dir = root.join("downloads").join("alice [SC]");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("alice-1.tmp.ts"), b"partial").unwrap(); // blocks 1
        std::fs::write(dir.join("alice-2.part"), b"").unwrap(); // empty: removed, 2 is free

        let p = generate_output_path(&c, "alice", "SC", false, now()).unwrap();
        assert_eq!((name(&p).as_str(), p.file_number), ("alice-2.mkv", 2));
        assert!(dir.join("alice-1.tmp.ts").exists());
        assert!(!dir.join("alice-2.part").exists());

        // An empty format means "{n}"
        let c = cfg(&root, "");
        assert_eq!(name(&generate_output_path(&c, "alice", "SC", false, now()).unwrap()), "1.mkv");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn group_numbering_is_max_plus_one() {
        let root = test_dir("group");
        let c = cfg(&root, "{model}");
        let dir = root.join("downloads").join("alice [SC]");
        assert_eq!(group_next_path(&c, "alice", "SC", false).unwrap(), dir.join("1.mkv"));
        std::fs::write(dir.join("1.mkv"), b"x").unwrap();
        std::fs::write(dir.join("7.thumb.jpg"), b"x").unwrap();
        std::fs::write(dir.join("notes.txt"), b"x").unwrap();
        assert_eq!(group_next_path(&c, "alice", "SC", false).unwrap(), dir.join("8.mkv"));
        assert_eq!(group_next_path(&c, "alice", "SC", true).unwrap(), dir.join("Mobile").join("1.mkv"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cleanup_verdicts() {
        let root = test_dir("cleanup");
        let f = root.join("1.mkv");

        // Good file stays
        std::fs::write(&f, b"video").unwrap();
        assert!(post_download_cleanup(&f, true));
        assert!(f.exists());

        // "ok" with a zero-byte file: failed and removed
        std::fs::write(&f, b"").unwrap();
        assert!(!post_download_cleanup(&f, true));
        assert!(!f.exists());

        // "ok" with nothing written at all
        assert!(!post_download_cleanup(&f, true));

        // Only the .tmp.ts exists and has data: that is the output
        std::fs::write(root.join("1.tmp.ts"), b"segments").unwrap();
        assert!(post_download_cleanup(&f, true));
        assert_eq!(thumbnail_source(&f), Some(root.join("1.tmp.ts")));
        std::fs::remove_file(root.join("1.tmp.ts")).unwrap();
        assert_eq!(thumbnail_source(&f), None);

        // Failure: empty and HTML temp files go, real partial data stays
        std::fs::write(root.join("1.part"), b"").unwrap();
        std::fs::write(root.join("1.tmp"), b"<!DOCTYPE html><HTML>blocked").unwrap();
        std::fs::write(root.join("1.ts.tmp"), b"\x47real ts data").unwrap();
        std::fs::write(root.join("2.part"), b"").unwrap(); // another recording's
        assert!(!post_download_cleanup(&f, false));
        assert!(!root.join("1.part").exists());
        assert!(!root.join("1.tmp").exists());
        assert!(root.join("1.ts.tmp").exists());
        assert!(root.join("2.part").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn safe_dest_never_overwrites() {
        let root = test_dir("safe");
        assert_eq!(safe_dest_path(&root, Path::new("a.mkv")), root.join("a.mkv"));
        std::fs::write(root.join("a.mkv"), b"x").unwrap();
        assert_eq!(safe_dest_path(&root, Path::new("a.mkv")), root.join("0.mkv"));
        std::fs::write(root.join("5.mkv"), b"x").unwrap();
        std::fs::write(root.join("9.jpg"), b"x").unwrap();
        assert_eq!(safe_dest_path(&root, Path::new("5.mkv")), root.join("6.mkv"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn move_folder_renames_or_merges() {
        let root = test_dir("move");
        let src = root.join("downloads").join("alice [SC]");
        let dst = root.join("unprocessed").join("alice [SC]");
        std::fs::create_dir_all(src.join("Mobile")).unwrap();
        std::fs::write(src.join("1.mkv"), b"one").unwrap();
        std::fs::write(src.join("Mobile").join("1.mkv"), b"mobile").unwrap();

        let none = |_: &Path| false;
        assert_eq!(move_folder(&src, &dst, &none), MoveCounts { moved: 2, skipped: 0 });
        assert!(!src.exists());
        assert_eq!(std::fs::read(dst.join("1.mkv")).unwrap(), b"one");
        assert_eq!(std::fs::read(dst.join("Mobile").join("1.mkv")).unwrap(), b"mobile");

        // Second batch merges; the clashing name gets the next number
        std::fs::create_dir_all(src.join("Mobile")).unwrap();
        std::fs::write(src.join("1.mkv"), b"two").unwrap();
        std::fs::write(src.join("clip.mkv"), b"clip").unwrap();
        move_folder(&src, &dst, &none);
        assert!(!src.exists(), "empty source folders are removed");
        assert_eq!(std::fs::read(dst.join("1.mkv")).unwrap(), b"one");
        assert_eq!(std::fs::read(dst.join("2.mkv")).unwrap(), b"two");
        assert_eq!(std::fs::read(dst.join("clip.mkv")).unwrap(), b"clip");
        assert_eq!(dir_usage(&dst), (3 + 6 + 3 + 4, 4));
        assert!(has_any_file(&dst));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn move_folder_leaves_active_recordings() {
        let root = test_dir("moveskip");
        let src = root.join("downloads").join("alice [SC]");
        let dst = root.join("unprocessed").join("alice [SC]");
        std::fs::create_dir_all(src.join("Mobile")).unwrap();
        for name in ["1.mkv", "2.mkv", "2.tmp.ts", "20.mkv", "Mobile/2.mkv"] {
            std::fs::write(src.join(name), b"x").unwrap();
        }
        let active = vec![src.join("2.mkv")];
        let counts = move_folder(&src, &dst, &|p| belongs_to_recording(p, &active));
        assert_eq!(counts, MoveCounts { moved: 3, skipped: 2 });
        assert!(src.join("2.mkv").exists() && src.join("2.tmp.ts").exists());
        assert!(!src.join("1.mkv").exists() && !src.join("20.mkv").exists());
        assert!(!src.join("Mobile").exists(), "the emptied subfolder is removed");
        assert!(dst.join("1.mkv").exists() && dst.join("20.mkv").exists() && dst.join("Mobile").join("2.mkv").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn orientation_folder_move() {
        let root = test_dir("orient");
        let dir = root.join("alice [SC]");
        std::fs::create_dir_all(dir.join("Mobile")).unwrap();
        std::fs::write(dir.join("3.mkv"), b"new").unwrap();
        std::fs::write(dir.join("Mobile").join("3.mkv"), b"old").unwrap();

        // Already in the right place
        assert_eq!(move_to_orientation_folder(&dir.join("3.mkv"), false), dir.join("3.mkv"));
        // Into Mobile/: the name is taken there, so the next number is used
        let moved = move_to_orientation_folder(&dir.join("3.mkv"), true);
        assert_eq!(moved, dir.join("Mobile").join("4.mkv"));
        assert_eq!(std::fs::read(&moved).unwrap(), b"new");
        assert!(!dir.join("3.mkv").exists());
        // And back out; Mobile/ stays because it still holds a file
        assert_eq!(move_to_orientation_folder(&moved, false), dir.join("4.mkv"));
        assert!(dir.join("Mobile").join("3.mkv").exists());
        assert_eq!(move_to_orientation_folder(&dir.join("Mobile").join("3.mkv"), false), dir.join("3.mkv"));
        assert!(!dir.join("Mobile").exists(), "the emptied Mobile folder is removed");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn helpers() {
        assert!(is_portrait(720, 1280));
        assert!(!is_portrait(1280, 720));
        assert!(!is_portrait(1000, 1100)); // nearly square
        assert!(!is_portrait(50, 100)); // placeholder
        assert_eq!(leading_int("12abc"), Some(12));
        assert_eq!(leading_int(" -3"), Some(-3));
        assert_eq!(leading_int("abc"), None);
        assert_eq!(leading_int(""), None);
        let (total, avail) = disk_space(&std::env::temp_dir()).expect("temp dir is on a disk");
        assert!(total > 0 && avail <= total);
    }
}
