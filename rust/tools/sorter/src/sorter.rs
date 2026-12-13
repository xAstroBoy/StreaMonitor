//! File sorting engine (port of `tools/Sorter/src/sorter.cpp`).
//!
//! Reads `config.json` for VR/Desktop tags, aliases and phone-clip patterns,
//! moves files from the unsorted directory into
//! `Sorted/Model/Year/Month/VR|NO VR/[Mobile/]day.ext`, and maintains the
//! symlink views (New Videos, Mobile, VR, Normal).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November",
    "December",
];

/// Configuration: tag lists from `config.json` plus the app settings stored in
/// `sorter_config.json` next to the executable.
#[derive(Debug, Clone, PartialEq)]
pub struct SorterConfig {
    /// e.g. "[SCVR]", "[DCVR]"
    pub vr_tags: Vec<String>,
    /// e.g. "[BC]", "[SC]"
    pub desktop_tags: Vec<String>,
    /// model -> aliases (ordered by model name, like the original's std::map)
    pub aliases: BTreeMap<String, Vec<String>>,
    /// e.g. "-clip", "-phoneclip" (loaded and counted, not used by sorting)
    pub phone_clips: Vec<String>,

    pub config_path: String,
    pub unsorted_dir: String,
    pub sorted_dir: String,
    pub new_videos_dir: String,
    pub mobile_dir: String,
    pub vr_dir: String,
    pub normal_dir: String,

    pub auto_sort_on_startup: bool,
    pub create_symlinks: bool,
    /// Optional suffix for VR symlink names (VR view + New Videos), e.g.
    /// "_180_LR" so SKYBOX detects the format from the file name.
    pub vr_name_suffix: String,
}

impl Default for SorterConfig {
    fn default() -> Self {
        Self {
            vr_tags: Vec::new(),
            desktop_tags: Vec::new(),
            aliases: BTreeMap::new(),
            phone_clips: Vec::new(),
            config_path: "F:\\config.json".into(),
            unsorted_dir: "F:\\Unsorted".into(),
            sorted_dir: "F:\\StripChat".into(),
            new_videos_dir: "F:\\New Videos".into(),
            mobile_dir: "F:\\Stripchat Mobile".into(),
            vr_dir: "F:\\Stripchat VR".into(),
            normal_dir: "F:\\Stripchat Normal".into(),
            auto_sort_on_startup: false,
            create_symlinks: true,
            vr_name_suffix: String::new(),
        }
    }
}

/// Outcome for a single file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SortResult {
    pub source_path: PathBuf,
    pub dest_path: PathBuf,
    pub model_name: String,
    /// e.g. "[SC]"
    pub tag: String,
    /// "VR" or "NO VR"
    pub folder_type: String,
    pub is_mobile: bool,
    pub success: bool,
    /// already exists at destination
    pub skipped: bool,
    pub error: String,
}

pub type Log<'a> = &'a dyn Fn(&str);

// ── Config loading ─────────────────────────────────────────────────

fn string_array(v: &Value, what: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    if let Some(arr) = v.as_array() {
        for item in arr {
            match item.as_str() {
                Some(s) => out.push(s.to_string()),
                None => return Err(format!("JSON parse error: {what}: expected string")),
            }
        }
    }
    Ok(out)
}

/// Parse the text of `config.json` (keys `VR`, `Desktop`, `Aliases`,
/// `PhoneClips`) into `cfg`. Missing keys yield empty lists.
pub fn parse_config(text: &str, cfg: &mut SorterConfig) -> Result<(), String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let j: Value = serde_json::from_str(text).map_err(|e| format!("JSON parse error: {e}"))?;

    let vr = string_array(j.get("VR").unwrap_or(&Value::Null), "VR")?;
    let desktop = string_array(j.get("Desktop").unwrap_or(&Value::Null), "Desktop")?;
    let mut aliases = BTreeMap::new();
    if let Some(obj) = j.get("Aliases").and_then(Value::as_object) {
        for (model, val) in obj {
            aliases.insert(model.clone(), string_array(val, "Aliases")?);
        }
    }
    let phone = string_array(j.get("PhoneClips").unwrap_or(&Value::Null), "PhoneClips")?;

    cfg.vr_tags = vr;
    cfg.desktop_tags = desktop;
    cfg.aliases = aliases;
    cfg.phone_clips = phone;
    Ok(())
}

/// Load `config.json` from `path`.
pub fn load_config(path: &str, cfg: &mut SorterConfig) -> Result<(), String> {
    let bytes = fs::read(path).map_err(|_| format!("Cannot open config: {path}"))?;
    parse_config(&String::from_utf8_lossy(&bytes), cfg)
}

// ── App config (directories + options, saved next to the exe) ──────

/// Serialize the app settings exactly like the original (sorted keys,
/// 2-space indent).
pub fn app_config_json(cfg: &SorterConfig) -> String {
    let mut m: BTreeMap<&str, Value> = BTreeMap::new();
    m.insert("configPath", cfg.config_path.clone().into());
    m.insert("unsortedDir", cfg.unsorted_dir.clone().into());
    m.insert("sortedDir", cfg.sorted_dir.clone().into());
    m.insert("newVideosDir", cfg.new_videos_dir.clone().into());
    m.insert("mobileDir", cfg.mobile_dir.clone().into());
    m.insert("vrDir", cfg.vr_dir.clone().into());
    m.insert("normalDir", cfg.normal_dir.clone().into());
    m.insert("autoSortOnStartup", cfg.auto_sort_on_startup.into());
    m.insert("createSymlinks", cfg.create_symlinks.into());
    m.insert("vrNameSuffix", cfg.vr_name_suffix.clone().into());
    serde_json::to_string_pretty(&m).unwrap_or_default()
}

pub fn save_app_config(path: &Path, cfg: &SorterConfig) -> Result<(), String> {
    fs::write(path, app_config_json(cfg)).map_err(|e| e.to_string())
}

/// Apply the text of `sorter_config.json` to `cfg`. Like the original, keys
/// are applied in a fixed order and a wrongly-typed value stops the load
/// (earlier keys stay applied); returns false in that case.
pub fn parse_app_config(text: &str, cfg: &mut SorterConfig) -> bool {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Ok(j) = serde_json::from_str::<Value>(text) else { return false };
    // A non-object document simply contains none of the keys.
    let Some(obj) = j.as_object() else { return true };

    macro_rules! string_key {
        ($key:literal, $field:ident) => {
            if let Some(v) = obj.get($key) {
                match v.as_str() {
                    Some(s) => cfg.$field = s.to_string(),
                    None => return false,
                }
            }
        };
    }
    macro_rules! bool_key {
        ($key:literal, $field:ident) => {
            if let Some(v) = obj.get($key) {
                match v.as_bool() {
                    Some(b) => cfg.$field = b,
                    None => return false,
                }
            }
        };
    }
    string_key!("configPath", config_path);
    string_key!("unsortedDir", unsorted_dir);
    string_key!("sortedDir", sorted_dir);
    string_key!("newVideosDir", new_videos_dir);
    string_key!("mobileDir", mobile_dir);
    string_key!("vrDir", vr_dir);
    string_key!("normalDir", normal_dir);
    bool_key!("autoSortOnStartup", auto_sort_on_startup);
    bool_key!("createSymlinks", create_symlinks);
    string_key!("vrNameSuffix", vr_name_suffix);
    true
}

pub fn load_app_config(path: &Path, cfg: &mut SorterConfig) -> bool {
    match fs::read(path) {
        Ok(bytes) => parse_app_config(&String::from_utf8_lossy(&bytes), cfg),
        Err(_) => false,
    }
}

// ── Name extraction ────────────────────────────────────────────────

/// Strip VR/Desktop tags (first occurrence of each) from a folder name and
/// resolve aliases (first matching alias only).
pub fn extract_model_name(folder_name: &str, cfg: &SorterConfig, remove_tags: bool) -> String {
    let mut result = folder_name.to_string();

    if remove_tags {
        for tag in cfg.vr_tags.iter().chain(cfg.desktop_tags.iter()) {
            if tag.is_empty() {
                continue;
            }
            if let Some(pos) = result.find(tag.as_str()) {
                result.replace_range(pos..pos + tag.len(), "");
            }
        }
        result = result.trim_matches(' ').to_string();
    }

    for (model, alias_list) in &cfg.aliases {
        for alias in alias_list {
            if let Some(pos) = result.find(alias.as_str()) {
                result.replace_range(pos..pos + alias.len(), model);
                return result;
            }
        }
    }
    result
}

/// Find the first "ModelName [Tag]" path component pattern in a path.
pub fn find_model_name(path: &str, cfg: &SorterConfig, cleaned: bool) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    // `(?s)`: like ECMAScript on Windows paths, the bracket part may contain anything.
    let re = RE.get_or_init(|| Regex::new(r"(?s)([^\\/]+?\[.*?\])").expect("valid regex"));
    match re.captures(path) {
        Some(c) => {
            let name = &c[1];
            if cleaned {
                extract_model_name(name, cfg, true)
            } else {
                name.to_string()
            }
        }
        None => String::new(),
    }
}

/// Extract the first tag like "[SC]" from a string.
pub fn extract_tag(s: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\[[^\]]+\]").expect("valid regex"));
    re.find(s).map(|m| m.as_str().to_string()).unwrap_or_default()
}

/// "VR", "NO VR" or "" by tag.
pub fn identify_folder_type(s: &str, cfg: &SorterConfig) -> &'static str {
    if cfg.vr_tags.iter().any(|t| s.contains(t.as_str())) {
        return "VR";
    }
    if cfg.desktop_tags.iter().any(|t| s.contains(t.as_str())) {
        return "NO VR";
    }
    ""
}

/// `sscanf("%d")`: skip whitespace, optional sign, at least one digit.
fn scan_int(s: &str) -> Option<(i64, &str)> {
    let s = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let (neg, rest) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    let mut v: i64 = 0;
    for b in rest[..digits].bytes() {
        v = v.saturating_mul(10).saturating_add((b - b'0') as i64);
    }
    Some((if neg { -v } else { v }, &rest[digits..]))
}

/// Parse `DD-MM-YYYY...` from a file stem (equivalent of
/// `sscanf("%d-%d-%d")` plus the original's range checks).
pub fn parse_date(stem: &str) -> Option<(i64, usize, i64)> {
    let (day, rest) = scan_int(stem)?;
    let (month, rest) = scan_int(rest.strip_prefix('-')?)?;
    let (year, _) = scan_int(rest.strip_prefix('-')?)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) || year < 2000 {
        return None;
    }
    Some((day, month as usize, year))
}

/// The extension including the dot ("" when none), as `fs::path::extension`.
fn dot_ext(p: &Path) -> String {
    p.extension().map(|e| format!(".{}", e.to_string_lossy())).unwrap_or_default()
}

fn is_video_ext(p: &Path) -> bool {
    matches!(dot_ext(p).to_ascii_lowercase().as_str(), ".mp4" | ".mkv" | ".ts" | ".avi")
}

fn is_link_video_ext(p: &Path) -> bool {
    matches!(dot_ext(p).to_ascii_lowercase().as_str(), ".mp4" | ".mkv")
}

fn file_name_string(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Link name for a VR video: "18.mkv" -> "18_180_LR.mkv".
pub fn vr_link_name(file: &Path, cfg: &SorterConfig) -> String {
    if cfg.vr_name_suffix.is_empty() {
        return file_name_string(file);
    }
    let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    format!("{stem}{}{}", cfg.vr_name_suffix, dot_ext(file))
}

/// Where a file should go, before overwrite protection.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub model_name: String,
    pub tag: String,
    pub folder_type: &'static str,
    pub is_mobile: bool,
    pub day: i64,
    /// extension with the dot
    pub ext: String,
    /// `Sorted/Model/Year/Month/VR|NO VR[/Mobile]`
    pub target_dir: PathBuf,
}

impl Plan {
    /// Preferred target: `day.ext`.
    pub fn primary(&self) -> PathBuf {
        self.target_dir.join(format!("{}{}", self.day, self.ext))
    }
    /// Fallback when the primary exists: `day [TAG].ext`.
    pub fn tagged(&self) -> PathBuf {
        self.target_dir.join(format!("{} {}{}", self.day, self.tag, self.ext))
    }
}

/// Pure planning step: decide the destination folder of one source file, or
/// the (error text, log line) explaining why it cannot be sorted.
pub fn plan_file(source: &Path, cfg: &SorterConfig) -> Result<Plan, (&'static str, String)> {
    let file_name = file_name_string(source);
    let is_mobile = source.parent().map(file_name_string).as_deref() == Some("Mobile");

    let path_str = source.to_string_lossy();
    let model_cleaned = find_model_name(&path_str, cfg, true);
    let model_raw = find_model_name(&path_str, cfg, false);
    if model_cleaned.is_empty() {
        return Err(("Cannot extract model name", format!("[WARNING] Cannot extract model name: {file_name}")));
    }

    let folder_type = identify_folder_type(&model_raw, cfg);
    if folder_type.is_empty() {
        return Err((
            "Cannot identify folder type (VR/Desktop)",
            format!("[WARNING] Cannot identify folder type: {file_name}"),
        ));
    }

    let stem = source.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let Some((day, month, year)) = parse_date(&stem) else {
        return Err(("Filename doesn't match DD-MM-YYYY format", format!("[WARNING] Bad date format: {file_name}")));
    };

    let mut target_dir =
        Path::new(&cfg.sorted_dir).join(&model_cleaned).join(year.to_string()).join(MONTHS[month - 1]).join(folder_type);
    if is_mobile {
        target_dir.push("Mobile");
    }
    Ok(Plan {
        model_name: model_cleaned,
        tag: extract_tag(&model_raw),
        folder_type,
        is_mobile,
        day,
        ext: dot_ext(source),
        target_dir,
    })
}

/// Path of the "New Videos" link for a sorted file, or None when the
/// destination is not under the sorted directory (string prefix test, as in
/// the original).
pub fn new_videos_link(dest: &Path, is_vr: bool, cfg: &SorterConfig) -> Option<PathBuf> {
    let dest_str = dest.to_string_lossy();
    let rel = dest_str.strip_prefix(cfg.sorted_dir.as_str())?;
    // Skip the separator that follows the prefix.
    let mut chars = rel.chars();
    chars.next();
    let mut link = Path::new(&cfg.new_videos_dir).join(chars.as_str());
    if is_vr {
        let name = vr_link_name(&link, cfg);
        link.set_file_name(name);
    }
    Some(link)
}

// ── Filesystem helpers ─────────────────────────────────────────────

fn is_dir(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

fn is_file(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_file()).unwrap_or(false)
}

fn dir_is_empty(p: &Path) -> std::io::Result<bool> {
    Ok(fs::read_dir(p)?.next().is_none())
}

fn subdirs(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = match fs::read_dir(p) {
        Ok(rd) => rd.flatten().map(|e| e.path()).filter(|p| is_dir(p)).collect(),
        Err(_) => Vec::new(),
    };
    v.sort();
    v
}

fn files_in(p: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = match fs::read_dir(p) {
        Ok(rd) => rd.flatten().map(|e| e.path()).filter(|p| is_file(p)).collect(),
        Err(_) => Vec::new(),
    };
    v.sort();
    v
}

#[cfg(windows)]
fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_file(target, link)
}

#[cfg(not(windows))]
fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// True for an NTFS junction (mount point). The original (MSVC
/// `std::filesystem`) classifies those separately from symlinks and leaves
/// them alone; Rust's `is_symlink` reports both, so we must tell them apart.
#[cfg(windows)]
fn is_junction(p: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FindClose, FindFirstFileW, FILE_ATTRIBUTE_REPARSE_POINT, WIN32_FIND_DATAW};
    const IO_REPARSE_TAG_MOUNT_POINT: u32 = 0xA000_0003;
    let wide: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated and `data` is a valid out-pointer.
    unsafe {
        let mut data: WIN32_FIND_DATAW = std::mem::zeroed();
        let h = FindFirstFileW(wide.as_ptr(), &mut data);
        if h == INVALID_HANDLE_VALUE {
            return false;
        }
        FindClose(h);
        data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && data.dwReserved0 == IO_REPARSE_TAG_MOUNT_POINT
    }
}

#[cfg(not(windows))]
fn is_junction(_p: &Path) -> bool {
    false
}

fn clear_walk(dir: &Path, dirs: &mut Vec<PathBuf>, kept: &mut usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let p = entry.path();
        // Classify the entry itself, never its target.
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() && !is_junction(&p) {
            // Never walk into a linked folder. A directory symlink needs
            // remove_dir on Windows, a file symlink remove_file.
            if fs::remove_file(&p).is_err() {
                let _ = fs::remove_dir(&p);
            }
        } else if ft.is_dir() && !ft.is_symlink() {
            dirs.push(p.clone());
            clear_walk(&p, dirs, kept);
        } else {
            // Real file or junction: leave it and don't descend into it.
            *kept += 1;
        }
    }
}

/// Empty a symlink view folder and recreate it. Only symlinks and the
/// folders that become empty are removed; real files are kept.
pub fn clear_link_dir(dir_str: &str, log: Log) {
    let dir = Path::new(dir_str);
    if dir.exists() {
        let mut dirs = Vec::new();
        let mut kept = 0usize;
        clear_walk(dir, &mut dirs, &mut kept);
        // Deepest first, so parents are empty by the time we reach them.
        dirs.sort_by(|a, b| b.as_os_str().len().cmp(&a.as_os_str().len()));
        for d in &dirs {
            if dir_is_empty(d).unwrap_or(false) {
                let _ = fs::remove_dir(d);
            }
        }
        if kept > 0 {
            log(&format!("[WARNING] {dir_str}: kept {kept} real file(s) — only symlinks are cleared"));
        }
    }
    let _ = fs::create_dir_all(dir);
}

/// Create `link -> target` unless something already exists there.
fn link_if_absent(target: &Path, link: &Path) -> std::io::Result<()> {
    if let Some(parent) = link.parent() {
        fs::create_dir_all(parent)?;
    }
    if !link.exists() {
        symlink_file(target, link)?;
    }
    Ok(())
}

// ── File sorting ───────────────────────────────────────────────────

fn sort_recursive(dir: &Path, cfg: &SorterConfig, results: &mut Vec<SortResult>, log: Log, new_videos_cleared: &mut bool) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    // Snapshot the listing: files are moved out while we iterate.
    // On Windows keep the directory's own order (what the original iterated
    // in); elsewhere the order is arbitrary, so make it deterministic.
    let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
    if !cfg!(windows) {
        entries.sort();
    }

    for path in entries {
        if is_dir(&path) {
            sort_recursive(&path, cfg, results, log, new_videos_cleared);
            continue;
        }
        if !is_file(&path) || !is_video_ext(&path) {
            continue;
        }

        let file_name = file_name_string(&path);
        let mut sr = SortResult {
            source_path: path.clone(),
            is_mobile: path.parent().map(file_name_string).as_deref() == Some("Mobile"),
            ..Default::default()
        };

        let plan = match plan_file(&path, cfg) {
            Ok(p) => p,
            Err((error, line)) => {
                // Keep the fields the original had filled in by the time it gave up.
                let path_str = path.to_string_lossy();
                let cleaned = find_model_name(&path_str, cfg, true);
                if !cleaned.is_empty() {
                    let raw = find_model_name(&path_str, cfg, false);
                    sr.model_name = cleaned;
                    sr.tag = extract_tag(&raw);
                    sr.folder_type = identify_folder_type(&raw, cfg).to_string();
                }
                sr.error = error.to_string();
                results.push(sr);
                log(&line);
                continue;
            }
        };
        sr.model_name = plan.model_name.clone();
        sr.tag = plan.tag.clone();
        sr.folder_type = plan.folder_type.to_string();

        // ── Overwrite protection ──
        // If the target already exists, try appending the tag; if that
        // exists too, skip entirely.
        let mut target = plan.primary();
        if target.exists() {
            target = plan.tagged();
            if target.exists() {
                log(&format!("[SKIP] Already sorted: {file_name} -> {}", target.display()));
                sr.dest_path = target;
                sr.skipped = true;
                sr.error = "Already exists at destination".into();
                results.push(sr);
                continue;
            }
        }
        sr.dest_path = target.clone();

        // Create directories and move; rename fails across drives, so fall
        // back to copy + delete (never overwriting).
        let moved = fs::create_dir_all(&plan.target_dir).and_then(|_| fs::rename(&path, &target));
        match moved {
            Ok(()) => {
                sr.success = true;
                log(&format!("[OK] {file_name} -> {}", target.display()));
            }
            Err(_) => match copy_no_overwrite(&path, &target).and_then(|_| fs::remove_file(&path)) {
                Ok(()) => {
                    sr.success = true;
                    log(&format!("[OK] {file_name} -> {} (copied)", target.display()));
                }
                Err(e) => {
                    sr.error = e.to_string();
                    log(&format!("[ERROR] {file_name}: {e}"));
                }
            },
        }

        let success = sr.success;
        let is_vr = plan.folder_type == "VR";
        results.push(sr);
        if !success {
            continue;
        }

        // Clean up empty parent directories (never the unsorted root).
        let unsorted = Path::new(&cfg.unsorted_dir);
        let mut parent = path.parent();
        while let Some(p) = parent {
            if p == unsorted || p.parent().is_none() {
                break;
            }
            match dir_is_empty(p) {
                Ok(true) => {
                    if fs::remove_dir(p).is_err() {
                        break;
                    }
                    log(&format!("[INFO] Removed empty dir: {}", p.display()));
                }
                _ => break,
            }
            parent = p.parent();
        }

        // Symlink in New Videos.
        if cfg.create_symlinks {
            // New Videos shows only this sort's videos: wipe it on the first
            // file actually moved (a sort that finds nothing new leaves the
            // previous list alone).
            if !*new_videos_cleared {
                *new_videos_cleared = true;
                clear_link_dir(&cfg.new_videos_dir, log);
                log(&format!("[INFO] Cleared {}", cfg.new_videos_dir));
            }
            if let Some(link) = new_videos_link(&target, is_vr, cfg) {
                if let Err(e) = link_if_absent(&target, &link) {
                    log(&format!("[WARNING] Symlink failed: {e}"));
                }
            }
        }
    }
}

fn copy_no_overwrite(from: &Path, to: &Path) -> std::io::Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut src = fs::File::open(from)?;
    let mut dst = fs::OpenOptions::new().write(true).create_new(true).open(to)?;
    if let Err(e) = std::io::copy(&mut src, &mut dst) {
        drop(dst);
        let _ = fs::remove_file(to);
        return Err(e);
    }
    Ok(())
}

/// Sort all files from the unsorted directory. `log` is called for each action.
pub fn sort_files(cfg: &SorterConfig, log: Log) -> Vec<SortResult> {
    let mut results = Vec::new();

    if !is_dir(Path::new(&cfg.unsorted_dir)) {
        log(&format!("[ERROR] Unsorted directory not found: {}", cfg.unsorted_dir));
        return results;
    }
    log(&format!("[INFO] Sorting files from {} ...", cfg.unsorted_dir));

    let mut new_videos_cleared = false;
    sort_recursive(Path::new(&cfg.unsorted_dir), cfg, &mut results, log, &mut new_videos_cleared);

    // Regenerate the Mobile / VR / Normal views so they always match the
    // sorted library.
    if cfg.create_symlinks {
        create_view_symlinks(cfg, log);
    }

    let (ok, skip, fail) = count_results(&results);
    log(&format!("[OK] Sort complete — {ok} moved, {skip} skipped, {fail} failed"));
    results
}

/// (moved, skipped, failed)
pub fn count_results(results: &[SortResult]) -> (usize, usize, usize) {
    let ok = results.iter().filter(|r| r.success).count();
    let skip = results.iter().filter(|r| !r.success && r.skipped).count();
    (ok, skip, results.len() - ok - skip)
}

// ── View symlinks ──────────────────────────────────────────────────

/// One link of a view: (source file, link path).
type LinkPlan = (PathBuf, PathBuf);

/// Enumerate `Sorted/Model/Year/Month/<subdir>/*` files and map them into
/// `view_dir/Model/Year/Month/name`.
fn plan_view(sorted: &Path, view_dir: &Path, subdir: &Path, videos_only: bool, vr_names: bool, cfg: &SorterConfig) -> Vec<LinkPlan> {
    let mut out = Vec::new();
    for model in subdirs(sorted) {
        for year in subdirs(&model) {
            for month in subdirs(&year) {
                let target = month.join(subdir);
                if !is_dir(&target) {
                    continue;
                }
                for f in files_in(&target) {
                    if videos_only && !is_link_video_ext(&f) {
                        continue;
                    }
                    let name = if vr_names { vr_link_name(&f, cfg) } else { file_name_string(&f) };
                    let dst = view_dir
                        .join(model.file_name().unwrap_or_default())
                        .join(year.file_name().unwrap_or_default())
                        .join(month.file_name().unwrap_or_default())
                        .join(name);
                    out.push((f, dst));
                }
            }
        }
    }
    out
}

/// All (target, link) pairs for the Mobile, VR and Normal views.
pub fn plan_view_symlinks(cfg: &SorterConfig) -> Vec<LinkPlan> {
    let sorted = Path::new(&cfg.sorted_dir);
    if !is_dir(sorted) {
        return Vec::new();
    }
    // Mobile: NO VR/Mobile/* (every regular file).
    let mut out = plan_view(sorted, Path::new(&cfg.mobile_dir), &Path::new("NO VR").join("Mobile"), false, false, cfg);
    // VR: VR/*.mkv|mp4, optionally with the SKYBOX suffix.
    out.extend(plan_view(sorted, Path::new(&cfg.vr_dir), Path::new("VR"), true, true, cfg));
    // Normal: NO VR/*.mkv|mp4 (the Mobile subfolder is excluded by listing files only).
    out.extend(plan_view(sorted, Path::new(&cfg.normal_dir), Path::new("NO VR"), true, false, cfg));
    out
}

/// Rebuild the Mobile, VR and Normal symlink views from the sorted directory.
pub fn create_view_symlinks(cfg: &SorterConfig, log: Log) {
    log("[INFO] Creating view symlinks...");

    clear_link_dir(&cfg.mobile_dir, log);
    clear_link_dir(&cfg.vr_dir, log);
    clear_link_dir(&cfg.normal_dir, log);

    for (target, link) in plan_view_symlinks(cfg) {
        let _ = link_if_absent(&target, &link);
    }

    log("[OK] View symlinks created");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn cfg() -> SorterConfig {
        let mut c = SorterConfig::default();
        parse_config(
            r#"{"VR":["[SCVR]","[DCVR]"],"Desktop":["[SC]","[CB]"],
                "Aliases":{"Zed":["zed_old"],"Alice":["alice_x","alyce"]},
                "PhoneClips":["-clip"]}"#,
            &mut c,
        )
        .unwrap();
        c
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!("sorter-test-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            TempDir(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn cfg_in(root: &Path) -> SorterConfig {
        let mut c = cfg();
        let s = |n: &str| root.join(n).to_string_lossy().into_owned();
        c.unsorted_dir = s("Unsorted");
        c.sorted_dir = s("Sorted");
        c.new_videos_dir = s("New Videos");
        c.mobile_dir = s("Mobile");
        c.vr_dir = s("VR");
        c.normal_dir = s("Normal");
        c
    }

    fn touch(p: &Path, content: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    fn symlinks_available(root: &Path) -> bool {
        let t = root.join("probe-target");
        fs::write(&t, "x").unwrap();
        let ok = symlink_file(&t, &root.join("probe-link")).is_ok();
        let _ = fs::remove_file(root.join("probe-link"));
        let _ = fs::remove_file(&t);
        ok
    }

    #[test]
    fn config_parsing() {
        let c = cfg();
        assert_eq!(c.vr_tags, ["[SCVR]", "[DCVR]"]);
        assert_eq!(c.desktop_tags, ["[SC]", "[CB]"]);
        assert_eq!(c.aliases["Alice"], ["alice_x", "alyce"]);
        assert_eq!(c.phone_clips, ["-clip"]);
        let mut c2 = SorterConfig::default();
        assert!(parse_config("{}", &mut c2).is_ok());
        assert!(c2.vr_tags.is_empty());
        assert!(parse_config("not json", &mut c2).unwrap_err().starts_with("JSON parse error"));
        assert!(parse_config(r#"{"VR":[1]}"#, &mut c2).is_err());
        assert!(parse_config("\u{feff}{\"VR\":[\"[X]\"]}", &mut c2).is_ok());
        assert_eq!(c2.vr_tags, ["[X]"]);
    }

    #[test]
    fn app_config_roundtrip_and_format() {
        let mut c = SorterConfig::default();
        c.unsorted_dir = "D:\\In".into();
        c.auto_sort_on_startup = true;
        c.vr_name_suffix = "_180_LR".into();
        let text = app_config_json(&c);
        // Sorted keys, 2-space indent, like nlohmann's dump(2).
        assert!(text.starts_with("{\n  \"autoSortOnStartup\": true,\n  \"configPath\": \"F:\\\\config.json\",\n  \"createSymlinks\": true,"));
        assert!(text.ends_with("\"vrNameSuffix\": \"_180_LR\"\n}"));
        let mut back = SorterConfig::default();
        assert!(parse_app_config(&text, &mut back));
        assert_eq!(back, c);
    }

    #[test]
    fn app_config_partial_and_bad_types() {
        let mut c = SorterConfig::default();
        assert!(parse_app_config(r#"{"sortedDir":"X:\\S"}"#, &mut c));
        assert_eq!(c.sorted_dir, "X:\\S");
        assert_eq!(c.unsorted_dir, "F:\\Unsorted");
        // A wrongly-typed key aborts the load; earlier keys stay applied.
        let mut c = SorterConfig::default();
        assert!(!parse_app_config(r#"{"configPath":"a","unsortedDir":5,"sortedDir":"b"}"#, &mut c));
        assert_eq!(c.config_path, "a");
        assert_eq!(c.sorted_dir, "F:\\StripChat");
        assert!(!parse_app_config("garbage", &mut c));
    }

    #[test]
    fn model_name_extraction() {
        let c = cfg();
        assert_eq!(extract_model_name("Bella [SC]", &c, true), "Bella");
        assert_eq!(extract_model_name("Bella [SCVR]", &c, true), "Bella");
        assert_eq!(extract_model_name("Bella [SC]", &c, false), "Bella [SC]");
        assert_eq!(extract_model_name("alyce [CB]", &c, true), "Alice");
        // Alias is a substring replacement, first match only.
        assert_eq!(extract_model_name("zed_old_2 [SC]", &c, true), "Zed_2");
        assert_eq!(extract_model_name("Unknown [XX]", &c, true), "Unknown [XX]");
    }

    #[test]
    fn find_model_and_tag() {
        let c = cfg();
        let p = r"F:\Unsorted\Bella [SCVR]\Mobile\05-03-2024-12-00.mkv";
        assert_eq!(find_model_name(p, &c, false), "Bella [SCVR]");
        assert_eq!(find_model_name(p, &c, true), "Bella");
        assert_eq!(find_model_name("F:/Unsorted/alyce [CB]/x.mp4", &c, true), "Alice");
        assert_eq!(find_model_name(r"F:\Unsorted\NoTag\x.mp4", &c, true), "");
        assert_eq!(extract_tag("Bella [SCVR]"), "[SCVR]");
        assert_eq!(extract_tag("a [X] b [Y]"), "[X]");
        assert_eq!(extract_tag("none"), "");
        assert_eq!(extract_tag("empty []"), "");
        assert_eq!(identify_folder_type("Bella [SCVR]", &c), "VR");
        assert_eq!(identify_folder_type("Bella [CB]", &c), "NO VR");
        assert_eq!(identify_folder_type("Bella [XX]", &c), "");
    }

    #[test]
    fn date_parsing_matches_sscanf() {
        assert_eq!(parse_date("05-03-2024-12-00-01"), Some((5, 3, 2024)));
        assert_eq!(parse_date("5-12-2023"), Some((5, 12, 2023)));
        assert_eq!(parse_date(" 7-01-2025_x"), Some((7, 1, 2025)));
        assert_eq!(parse_date("31-12-2000"), Some((31, 12, 2000)));
        assert_eq!(parse_date("32-12-2024"), None);
        assert_eq!(parse_date("05-13-2024"), None);
        assert_eq!(parse_date("05-03-1999"), None);
        assert_eq!(parse_date("2024-03-05"), None); // day 2024 out of range
        assert_eq!(parse_date("05-03"), None);
        assert_eq!(parse_date("video"), None);
        assert_eq!(parse_date("05_03_2024"), None);
        // "%d-%d" where the second number carries its own sign.
        assert_eq!(parse_date("05--3-2024"), None);
        assert_eq!(parse_date("05-+3-2024"), Some((5, 3, 2024)));
    }

    #[test]
    fn planning() {
        let mut c = cfg();
        c.unsorted_dir = r"F:\Unsorted".into();
        c.sorted_dir = r"F:\StripChat".into();
        let p = plan_file(Path::new(r"F:\Unsorted\alyce [SCVR]\05-03-2024-12-00.mkv"), &c).unwrap();
        assert_eq!(p.model_name, "Alice");
        assert_eq!(p.tag, "[SCVR]");
        assert_eq!(p.folder_type, "VR");
        assert!(!p.is_mobile);
        assert_eq!(p.primary(), Path::new(r"F:\StripChat").join("Alice").join("2024").join("March").join("VR").join("5.mkv"));
        assert_eq!(p.tagged().file_name().unwrap(), "5 [SCVR].mkv");

        let p = plan_file(Path::new(r"F:\Unsorted\Bella [SC]\Mobile\17-11-2023-01-02.MP4"), &c).unwrap();
        assert!(p.is_mobile);
        assert_eq!(
            p.primary(),
            Path::new(r"F:\StripChat").join("Bella").join("2023").join("November").join("NO VR").join("Mobile").join("17.MP4")
        );

        assert_eq!(plan_file(Path::new(r"F:\Unsorted\NoTag\05-03-2024.mkv"), &c).unwrap_err().0, "Cannot extract model name");
        assert_eq!(
            plan_file(Path::new(r"F:\Unsorted\Bella [XX]\05-03-2024.mkv"), &c).unwrap_err().0,
            "Cannot identify folder type (VR/Desktop)"
        );
        assert_eq!(
            plan_file(Path::new(r"F:\Unsorted\Bella [SC]\clip.mkv"), &c).unwrap_err().0,
            "Filename doesn't match DD-MM-YYYY format"
        );
    }

    #[test]
    fn vr_link_names_and_new_videos_path() {
        let mut c = cfg();
        c.sorted_dir = r"F:\StripChat".into();
        c.new_videos_dir = r"F:\New Videos".into();
        assert_eq!(vr_link_name(Path::new("18.mkv"), &c), "18.mkv");
        let dest = Path::new(r"F:\StripChat").join("Alice").join("2024").join("March").join("VR").join("5.mkv");
        let plain = new_videos_link(&dest, true, &c).unwrap();
        assert_eq!(plain.file_name().unwrap(), "5.mkv");
        assert!(plain.starts_with(r"F:\New Videos"));
        c.vr_name_suffix = "_180_LR".into();
        assert_eq!(vr_link_name(Path::new("18.mkv"), &c), "18_180_LR.mkv");
        assert_eq!(new_videos_link(&dest, true, &c).unwrap().file_name().unwrap(), "5_180_LR.mkv");
        assert_eq!(new_videos_link(&dest, false, &c).unwrap().file_name().unwrap(), "5.mkv");
        assert!(new_videos_link(Path::new(r"G:\Else\5.mkv"), true, &c).is_none());
    }

    #[test]
    fn result_counting() {
        let r = |success, skipped| SortResult { success, skipped, ..Default::default() };
        assert_eq!(count_results(&[r(true, false), r(false, true), r(false, false), r(true, false)]), (2, 1, 1));
    }

    #[test]
    fn sorts_tree_end_to_end() {
        let tmp = TempDir::new("e2e");
        let mut c = cfg_in(&tmp.0);
        c.create_symlinks = false;
        let un = Path::new(&c.unsorted_dir).to_path_buf();
        touch(&un.join("alyce [SCVR]").join("05-03-2024-10-00.mkv"), "vr");
        touch(&un.join("Bella [SC]").join("05-03-2024-10-00.mkv"), "first");
        touch(&un.join("Bella [CB]").join("05-03-2024-11-00.mkv"), "second");
        touch(&un.join("Bella [SC]").join("Mobile").join("06-03-2024-10-00.mp4"), "mob");
        touch(&un.join("Bella [SC]").join("notes.txt"), "keep");
        touch(&un.join("Bella [SC]").join("nodate.mkv"), "bad");
        touch(&un.join("Plain").join("05-03-2024.mkv"), "nomodel");

        let lines = RefCell::new(Vec::<String>::new());
        let results = sort_files(&c, &|l| lines.borrow_mut().push(l.to_string()));
        let lines = lines.into_inner();

        let sorted = Path::new(&c.sorted_dir);
        let march = |m: &str| sorted.join(m).join("2024").join("March");
        assert_eq!(fs::read_to_string(march("Alice").join("VR").join("5.mkv")).unwrap(), "vr");
        // "Bella [CB]" sorts before "Bella [SC]", so it wins the plain name.
        assert_eq!(fs::read_to_string(march("Bella").join("NO VR").join("5.mkv")).unwrap(), "second");
        assert_eq!(fs::read_to_string(march("Bella").join("NO VR").join("5 [SC].mkv")).unwrap(), "first");
        assert_eq!(fs::read_to_string(march("Bella").join("NO VR").join("Mobile").join("6.mp4")).unwrap(), "mob");

        // Emptied source folders are removed; non-empty ones and the root stay.
        assert!(!un.join("alyce [SCVR]").exists());
        assert!(!un.join("Bella [CB]").exists());
        assert!(!un.join("Bella [SC]").join("Mobile").exists());
        assert!(un.join("Bella [SC]").join("notes.txt").exists());
        assert!(un.join("Bella [SC]").join("nodate.mkv").exists());
        assert!(un.join("Plain").join("05-03-2024.mkv").exists());
        assert!(un.exists());

        assert_eq!(count_results(&results), (4, 0, 2));
        assert_eq!(lines.last().unwrap(), "[OK] Sort complete — 4 moved, 0 skipped, 2 failed");
        assert!(lines.iter().any(|l| l == "[WARNING] Bad date format: nodate.mkv"));
        assert!(lines.iter().any(|l| l == "[WARNING] Cannot extract model name: 05-03-2024.mkv"));
        assert!(lines.iter().any(|l| l.starts_with("[INFO] Removed empty dir: ")));
    }

    #[test]
    fn never_overwrites_existing_files() {
        let tmp = TempDir::new("skip");
        let mut c = cfg_in(&tmp.0);
        c.create_symlinks = false;
        let dest_dir = Path::new(&c.sorted_dir).join("Bella").join("2024").join("March").join("NO VR");
        touch(&dest_dir.join("5.mkv"), "old1");
        touch(&dest_dir.join("5 [SC].mkv"), "old2");
        let src = Path::new(&c.unsorted_dir).join("Bella [SC]").join("05-03-2024-10-00.mkv");
        touch(&src, "new");

        let results = sort_files(&c, &|_| {});
        assert_eq!(count_results(&results), (0, 1, 0));
        assert!(results[0].skipped);
        assert_eq!(results[0].error, "Already exists at destination");
        assert_eq!(fs::read_to_string(dest_dir.join("5.mkv")).unwrap(), "old1");
        assert_eq!(fs::read_to_string(dest_dir.join("5 [SC].mkv")).unwrap(), "old2");
        assert_eq!(fs::read_to_string(&src).unwrap(), "new");
    }

    #[test]
    fn missing_unsorted_dir_is_an_error() {
        let tmp = TempDir::new("missing");
        let c = cfg_in(&tmp.0);
        let lines = RefCell::new(Vec::<String>::new());
        assert!(sort_files(&c, &|l| lines.borrow_mut().push(l.to_string())).is_empty());
        assert!(lines.borrow()[0].starts_with("[ERROR] Unsorted directory not found: "));
        // Nothing was created.
        assert!(!Path::new(&c.mobile_dir).exists());
    }

    #[test]
    fn view_planning() {
        let tmp = TempDir::new("views");
        let mut c = cfg_in(&tmp.0);
        c.vr_name_suffix = "_180_LR".into();
        let month = Path::new(&c.sorted_dir).join("Bella").join("2024").join("March");
        touch(&month.join("VR").join("5.mkv"), "");
        touch(&month.join("VR").join("5.jpg"), "");
        touch(&month.join("NO VR").join("6.mp4"), "");
        touch(&month.join("NO VR").join("6.ts"), "");
        touch(&month.join("NO VR").join("Mobile").join("7.ts"), "");
        touch(&Path::new(&c.sorted_dir).join("stray.mkv"), "");

        let plans = plan_view_symlinks(&c);
        let rel = |root: &str, name: &str| Path::new(root).join("Bella").join("2024").join("March").join(name);
        assert_eq!(
            plans,
            vec![
                (month.join("NO VR").join("Mobile").join("7.ts"), rel(&c.mobile_dir, "7.ts")),
                (month.join("VR").join("5.mkv"), rel(&c.vr_dir, "5_180_LR.mkv")),
                (month.join("NO VR").join("6.mp4"), rel(&c.normal_dir, "6.mp4")),
            ]
        );
    }

    #[test]
    fn symlink_views_and_clearing() {
        let tmp = TempDir::new("links");
        if !symlinks_available(&tmp.0) {
            eprintln!("skipping: no symlink privilege");
            return;
        }
        let c = cfg_in(&tmp.0);
        let un = Path::new(&c.unsorted_dir);
        touch(&un.join("alyce [SCVR]").join("05-03-2024-10-00.mkv"), "vr");
        touch(&un.join("Bella [SC]").join("Mobile").join("06-03-2024-10-00.mp4"), "mob");
        // Stale content in the views: a dangling link is cleared, a real file is kept.
        let stale_dir = Path::new(&c.vr_dir).join("Gone").join("2020").join("May");
        fs::create_dir_all(&stale_dir).unwrap();
        symlink_file(&tmp.0.join("nowhere.mkv"), &stale_dir.join("1.mkv")).unwrap();
        touch(&Path::new(&c.normal_dir).join("real.mkv"), "real");

        let lines = RefCell::new(Vec::<String>::new());
        let results = sort_files(&c, &|l| lines.borrow_mut().push(l.to_string()));
        assert_eq!(count_results(&results), (2, 0, 0));

        let sub = |root: &str, model: &str| Path::new(root).join(model).join("2024").join("March");
        let vr_link = sub(&c.vr_dir, "Alice").join("5.mkv");
        assert!(fs::symlink_metadata(&vr_link).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&vr_link).unwrap(), "vr");
        assert_eq!(fs::read_to_string(sub(&c.mobile_dir, "Bella").join("6.mp4")).unwrap(), "mob");
        assert_eq!(fs::read_to_string(sub(&c.new_videos_dir, "Alice").join("VR").join("5.mkv")).unwrap(), "vr");
        assert_eq!(
            fs::read_to_string(sub(&c.new_videos_dir, "Bella").join("NO VR").join("Mobile").join("6.mp4")).unwrap(),
            "mob"
        );
        // Mobile files are not in the Normal view.
        assert!(!sub(&c.normal_dir, "Bella").exists());

        assert!(!Path::new(&c.vr_dir).join("Gone").exists());
        assert_eq!(fs::read_to_string(Path::new(&c.normal_dir).join("real.mkv")).unwrap(), "real");
        let lines = lines.into_inner();
        assert!(lines.iter().any(|l| l.contains("kept 1 real file(s)")));
        assert!(lines.iter().any(|l| l.starts_with("[INFO] Cleared ")));

        // A sort that moves nothing leaves New Videos alone.
        sort_files(&c, &|_| {});
        assert!(sub(&c.new_videos_dir, "Alice").join("VR").join("5.mkv").exists());
    }
}
