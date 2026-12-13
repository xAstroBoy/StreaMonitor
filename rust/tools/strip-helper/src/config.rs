//! Configuration constants, runtime paths, persisted settings and small
//! formatting helpers. Port of `tools/StripHelper/src/config.h` plus the
//! settings load/save half of `app.cpp`.

use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

// ── Validation thresholds ───────────────────────────────────────────────────
pub const MIN_SIZE_RATIO_GENERIC: f64 = 0.90;
pub const MIN_DUR_RATIO_GENERIC: f64 = 0.90;
pub const MIN_SIZE_RATIO_TS2MUX: f64 = 0.85;
pub const MIN_DUR_RATIO_TS2MUX: f64 = 0.90;

pub const TAIL_TOL_SEC_TS2MUX: f64 = 600.0;
pub const TAIL_TOL_SEC_GENERIC: f64 = 300.0;
pub const TAIL_TOL_SEC_MERGE: f64 = 600.0;

pub const SALVAGE_TRIG_RATIO: f64 = 0.985;
pub const SALVAGE_MIN_DELTA_SEC: f64 = 60.0;
pub const SALVAGE_IGNORE_SIZE: bool = true;

// ── PTS continuity ──────────────────────────────────────────────────────────
/// Max allowed gap between consecutive video packets.
pub const PTS_JUMP_THRESHOLD_SEC: f64 = 2.0;
/// Only probe PTS on files larger than this (5 MiB).
pub const PTS_CHECK_MIN_BYTES: i64 = 5 * 1024 * 1024;

// ── Defaults ────────────────────────────────────────────────────────────────
pub const DEFAULT_CONFIG_PATH: &str = r"F:\config.json";
pub const DEFAULT_TO_PROCESS: &str = r"F:\To Process";

/// Directory containing the running executable.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Runtime-resolved paths (`initPaths()` in the original).
#[derive(Debug, Clone)]
pub struct Paths {
    pub ffmpeg: String,
    pub ffprobe: String,
    pub config_path: PathBuf,
    pub to_process: PathBuf,
    pub settings_path: PathBuf,
}

impl Paths {
    /// Resolve from an environment lookup. `FFMPEG`, `FFPROBE`,
    /// `STRIPHELPER_CONFIG` and `STRIPHELPER_TO_PROCESS` override defaults;
    /// `settings.json` lives next to the executable.
    pub fn resolve(env: impl Fn(&str) -> Option<String>, exe_dir: &Path) -> Self {
        Paths {
            ffmpeg: env("FFMPEG").unwrap_or_else(|| "ffmpeg".into()),
            ffprobe: env("FFPROBE").unwrap_or_else(|| "ffprobe".into()),
            config_path: env("STRIPHELPER_CONFIG")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH)),
            to_process: env("STRIPHELPER_TO_PROCESS")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(DEFAULT_TO_PROCESS)),
            settings_path: exe_dir.join("settings.json"),
        }
    }

    pub fn from_env() -> Self {
        Self::resolve(|k| std::env::var(k).ok(), &exe_dir())
    }
}

// ── Persisted settings (settings.json next to the exe) ──────────────────────

/// Same keys as the C++ tool's `settings.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub threads: i32,
    pub symlinks: bool,
    #[serde(rename = "repairPts")]
    pub repair_pts: bool,
    #[serde(rename = "deleteTs")]
    pub delete_ts: bool,
    #[serde(rename = "failedTsMaxMB")]
    pub failed_ts_max_mb: i32,
    #[serde(rename = "targetFps")]
    pub target_fps: i32,
    #[serde(rename = "audioSampleRate")]
    pub audio_sample_rate: i32,
    #[serde(rename = "audioChannels")]
    pub audio_channels: i32,
    #[serde(rename = "defaultPath")]
    pub default_path: String,
    #[serde(rename = "configPath")]
    pub config_path: String,
    #[serde(rename = "toProcessPath")]
    pub to_process_path: String,
    #[serde(rename = "thumbnailEnabled")]
    pub thumbnail_enabled: bool,
    #[serde(rename = "thumbnailWidth")]
    pub thumbnail_width: i32,
    #[serde(rename = "thumbnailColumns")]
    pub thumbnail_columns: i32,
    #[serde(rename = "thumbnailRows")]
    pub thumbnail_rows: i32,
    #[serde(rename = "autoClose")]
    pub auto_close: bool,
    #[serde(rename = "useCuda")]
    pub use_cuda: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            threads: 4,
            symlinks: false,
            repair_pts: true,
            delete_ts: true,
            failed_ts_max_mb: 100,
            target_fps: 30,
            audio_sample_rate: 48000,
            audio_channels: 2,
            default_path: DEFAULT_TO_PROCESS.into(),
            config_path: DEFAULT_CONFIG_PATH.into(),
            to_process_path: String::new(),
            thumbnail_enabled: true,
            thumbnail_width: 1280,
            thumbnail_columns: 4,
            thumbnail_rows: 4,
            auto_close: false,
            use_cuda: false,
        }
    }
}

impl Settings {
    /// Defaults seeded from the resolved runtime paths (the C++ ctor fills the
    /// path buffers from `TO_PROCESS` / `CONFIG_PATH` before loading).
    pub fn with_paths(paths: &Paths) -> Self {
        Settings {
            default_path: paths.to_process.to_string_lossy().into_owned(),
            config_path: paths.config_path.to_string_lossy().into_owned(),
            ..Default::default()
        }
    }

    /// Merge a `settings.json` document over `self`. Missing keys keep their
    /// current value. Returns false (and leaves `self` untouched) on bad JSON.
    pub fn merge_json(&mut self, text: &str) -> bool {
        let Ok(new) = serde_json::from_str::<serde_json::Value>(&strip_json_comments(text)) else {
            return false;
        };
        let Ok(mut cur) = serde_json::to_value(&*self) else {
            return false;
        };
        let (Some(cur_map), Some(new_map)) = (cur.as_object_mut(), new.as_object()) else {
            return false;
        };
        for (k, v) in new_map {
            cur_map.insert(k.clone(), v.clone());
        }
        match serde_json::from_value::<Settings>(cur) {
            Ok(s) => {
                *self = s;
                self.clamp();
                true
            }
            Err(_) => false,
        }
    }

    /// Clamp every numeric field to the ranges the setters/GUI enforce.
    pub fn clamp(&mut self) {
        self.threads = self.threads.clamp(1, 32);
        self.failed_ts_max_mb = self.failed_ts_max_mb.clamp(0, 10000);
        self.target_fps = self.target_fps.clamp(1, 120);
        self.audio_sample_rate = self.audio_sample_rate.clamp(8000, 192000);
        self.audio_channels = self.audio_channels.clamp(1, 8);
        self.thumbnail_width = self.thumbnail_width.clamp(320, 3840);
        self.thumbnail_columns = self.thumbnail_columns.clamp(1, 10);
        self.thumbnail_rows = self.thumbnail_rows.clamp(1, 10);
    }

    /// Load from disk, applying path side effects (`configPath` /
    /// `toProcessPath` override the runtime paths when non-empty).
    pub fn load(&mut self, paths: &mut Paths) -> bool {
        let Ok(text) = fs::read_to_string(&paths.settings_path) else {
            return false;
        };
        if !self.merge_json(&text) {
            return false;
        }
        if !self.config_path.is_empty() {
            paths.config_path = PathBuf::from(&self.config_path);
        }
        if !self.to_process_path.is_empty() {
            paths.to_process = PathBuf::from(&self.to_process_path);
        }
        true
    }

    /// Serialise exactly like `nlohmann::json::dump(2)` (sorted keys, 2 spaces).
    pub fn to_json(&self, paths: &Paths) -> String {
        let mut s = self.clone();
        s.to_process_path = paths.to_process.to_string_lossy().into_owned();
        // Sort explicitly: serde_json's map order depends on crate features.
        let sorted: std::collections::BTreeMap<String, serde_json::Value> =
            match serde_json::to_value(&s) {
                Ok(serde_json::Value::Object(m)) => m.into_iter().collect(),
                _ => Default::default(),
            };
        serde_json::to_string_pretty(&sorted).unwrap_or_default()
    }

    pub fn save(&self, paths: &Paths) -> std::io::Result<()> {
        if let Some(parent) = paths.settings_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&paths.settings_path, self.to_json(paths))
    }

    /// Values imported from a StreaMonitor `config.json`. Returns the log
    /// lines and the number of settings imported; `None` on invalid JSON.
    pub fn import_sm_config(
        &mut self,
        text: &str,
        path: &str,
        paths: &mut Paths,
    ) -> Option<(Vec<String>, usize)> {
        let j: serde_json::Value = serde_json::from_str(&strip_json_comments(text)).ok()?;
        let mut log = Vec::new();
        let mut imported = 0usize;

        if let Some(dir) = j.get("downloadDir").and_then(|v| v.as_str()) {
            self.default_path = dir.to_string();
            log.push(format!("Imported downloadDir: {dir}"));
            imported += 1;
        }

        self.config_path = path.to_string();
        paths.config_path = PathBuf::from(path);
        log.push(format!("Set config path: {path}"));
        imported += 1;

        let int = |k: &str| j.get(k).and_then(|v| v.as_f64()).map(|v| v as i32);
        if let Some(v) = int("thumbnailWidth") {
            self.thumbnail_width = v;
            imported += 1;
        }
        if let Some(v) = int("thumbnailColumns") {
            self.thumbnail_columns = v;
            imported += 1;
        }
        if let Some(v) = int("thumbnailRows") {
            self.thumbnail_rows = v;
            imported += 1;
        }
        if let Some(v) = j.get("ffmpegPath").and_then(|v| v.as_str()) {
            paths.ffmpeg = v.to_string();
            log.push(format!("Imported ffmpeg path: {v}"));
            imported += 1;
        }
        if let Some(v) = j.get("ffprobePath").and_then(|v| v.as_str()) {
            paths.ffprobe = v.to_string();
            log.push(format!("Imported ffprobe path: {v}"));
            imported += 1;
        }
        log.push(format!("Import complete: {imported} settings imported."));
        Some((log, imported))
    }
}

/// Remove `//` and `/* */` comments outside strings (nlohmann was called with
/// `ignore_comments = true`, so hand-edited files may contain them).
pub fn strip_json_comments(text: &str) -> String {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            out.push(c);
            if c == b'\\' && i + 1 < b.len() {
                out.push(b[i + 1]);
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
            i += 1;
        } else if c == b'"' {
            in_str = true;
            out.push(c);
            i += 1;
        } else if c == b'/' && i + 1 < b.len() && b[i + 1] == b'/' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if c == b'/' && i + 1 < b.len() && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else {
            out.push(c);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Load a JSON file leniently (comments allowed); `Null` when unreadable.
pub fn load_json_file(path: &Path) -> serde_json::Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&strip_json_comments(&t)).ok())
        .unwrap_or(serde_json::Value::Null)
}

// ── Helpers ─────────────────────────────────────────────────────────────────

/// Lower-cased extension including the dot (`".mkv"`), or empty.
pub fn ext_lower(p: &Path) -> String {
    p.extension()
        .map(|e| format!(".{}", e.to_string_lossy().to_ascii_lowercase()))
        .unwrap_or_default()
}

pub fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn file_size(p: &Path) -> i64 {
    fs::metadata(p).map(|m| m.len() as i64).unwrap_or(0)
}

pub fn is_media_ext(ext: &str) -> bool {
    let lo = ext.to_ascii_lowercase();
    lo == ".ts" || lo == ".mp4" || lo == ".mkv"
}

/// MPEG-TS sniffing on a header buffer: two sync bytes (0x47) at a packet
/// spacing of 188/192/204 bytes, or a lone sync byte at offset 0 in a file
/// too short to hold a second packet.
pub fn looks_like_mpeg_ts(buf: &[u8]) -> bool {
    let n = buf.len();
    if n < 4 {
        return false;
    }
    for i in 0..n {
        if buf[i] != 0x47 {
            continue;
        }
        for ps in [188usize, 192, 204] {
            if i + ps < n && buf[i + ps] == 0x47 {
                return true;
            }
        }
        if i == 0 && n < 189 {
            return true;
        }
    }
    false
}

/// Is this `.ts` really an MPEG transport stream (not TypeScript etc.)?
pub fn is_mpeg_ts_video(fp: &Path) -> bool {
    let Ok(mut f) = fs::File::open(fp) else {
        return false;
    };
    let mut buf = [0u8; 1024];
    let mut filled = 0;
    while filled < buf.len() {
        match f.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(_) => return false,
        }
    }
    looks_like_mpeg_ts(&buf[..filled])
}

pub fn human_bytes(n: i64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let mut v = n.max(0) as f64;
    let mut i = 0;
    while v >= 1024.0 && i < 5 {
        v /= 1024.0;
        i += 1;
    }
    format!("{:.1} {}", v, UNITS[i])
}

pub fn human_secs(s: f64) -> String {
    let total = if s.is_finite() && s > 0.0 { s as i64 } else { 0 };
    format!("{:02}:{:02}:{:02}", total / 3600, (total % 3600) / 60, total % 60)
}

pub fn human_eta(secs: f64) -> String {
    human_secs(secs)
}

/// Natural-sort key: alternating digit / non-digit runs, text lower-cased.
fn natkey(s: &str) -> Vec<(bool, String)> {
    let mut parts: Vec<(bool, String)> = Vec::new();
    for ch in s.chars() {
        let is_num = ch.is_ascii_digit();
        match parts.last_mut() {
            Some((n, run)) if *n == is_num => run.push(ch),
            _ => parts.push((is_num, ch.to_string())),
        }
    }
    for (n, run) in parts.iter_mut() {
        if !*n {
            *run = run.to_ascii_lowercase();
        }
    }
    parts
}

/// Natural ordering (`1.ts < 2.ts < 10.ts`), same rules as `natLess`.
pub fn nat_cmp(a: &str, b: &str) -> Ordering {
    let ka = natkey(a);
    let kb = natkey(b);
    for (x, y) in ka.iter().zip(kb.iter()) {
        if x.0 && y.0 {
            let na: i64 = x.1.parse().unwrap_or(0);
            let nb: i64 = y.1.parse().unwrap_or(0);
            if na != nb {
                return na.cmp(&nb);
            }
        } else if x.1 != y.1 {
            return x.1.cmp(&y.1);
        }
    }
    ka.len().cmp(&kb.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_formats() {
        assert_eq!(human_bytes(0), "0.0 B");
        assert_eq!(human_bytes(-5), "0.0 B");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(100 * 1024 * 1024), "100.0 MiB");
        assert_eq!(human_secs(3661.9), "01:01:01");
        assert_eq!(human_secs(-3.0), "00:00:00");
        assert_eq!(human_eta(59.0), "00:00:59");
    }

    #[test]
    fn natural_sort() {
        let mut v = vec!["10.ts", "2.ts", "1.ts", "a10.mkv", "A2.mkv", "1.ts.bak"];
        v.sort_by(|a, b| nat_cmp(a, b));
        assert_eq!(v, vec!["1.ts", "1.ts.bak", "2.ts", "10.ts", "A2.mkv", "a10.mkv"]);
        assert_eq!(nat_cmp("x", "x"), Ordering::Equal);
    }

    #[test]
    fn media_ext() {
        assert!(is_media_ext(".TS"));
        assert!(is_media_ext(".mkv"));
        assert!(!is_media_ext(".jpg"));
        assert_eq!(ext_lower(Path::new("a/b/C.MP4")), ".mp4");
        assert_eq!(ext_lower(Path::new("noext")), "");
    }

    #[test]
    fn mpeg_ts_sniff() {
        let mut buf = vec![0u8; 1024];
        assert!(!looks_like_mpeg_ts(&buf));
        buf[0] = 0x47;
        buf[188] = 0x47;
        assert!(looks_like_mpeg_ts(&buf));
        // offset + 204-byte packets
        let mut b2 = vec![0u8; 1024];
        b2[7] = 0x47;
        b2[7 + 204] = 0x47;
        assert!(looks_like_mpeg_ts(&b2));
        // short file with sync at 0
        let mut b3 = vec![0u8; 100];
        b3[0] = 0x47;
        assert!(looks_like_mpeg_ts(&b3));
        // TypeScript source is not a transport stream
        assert!(!looks_like_mpeg_ts(b"export const x = 1;\n"));
        assert!(!looks_like_mpeg_ts(&[0x47, 0, 0]));
    }

    #[test]
    fn paths_env_overrides() {
        let p = Paths::resolve(
            |k| match k {
                "FFMPEG" => Some("C:/ff/ffmpeg.exe".into()),
                "STRIPHELPER_TO_PROCESS" => Some("D:/tp".into()),
                _ => None,
            },
            Path::new("C:/app"),
        );
        assert_eq!(p.ffmpeg, "C:/ff/ffmpeg.exe");
        assert_eq!(p.ffprobe, "ffprobe");
        assert_eq!(p.to_process, PathBuf::from("D:/tp"));
        assert_eq!(p.config_path, PathBuf::from(DEFAULT_CONFIG_PATH));
        assert_eq!(p.settings_path, Path::new("C:/app").join("settings.json"));
    }

    #[test]
    fn settings_merge_and_clamp() {
        let mut s = Settings::default();
        assert!(s.merge_json(
            r#"{ // comment
                "threads": 99, "symlinks": true, "failedTsMaxMB": 250,
                "useCuda": true, "thumbnailColumns": 0, "unknownKey": 1 }"#
        ));
        assert_eq!(s.threads, 32);
        assert!(s.symlinks);
        assert_eq!(s.failed_ts_max_mb, 250);
        assert!(s.use_cuda);
        assert_eq!(s.thumbnail_columns, 1);
        assert!(s.repair_pts); // untouched default
        let before = s.clone();
        assert!(!s.merge_json("{ not json"));
        assert!(!s.merge_json(r#"{"threads":"four"}"#));
        assert_eq!(s, before);
    }

    #[test]
    fn settings_json_roundtrip_keys() {
        let paths = Paths::resolve(|_| None, Path::new("."));
        let s = Settings::default();
        let text = s.to_json(&paths);
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        // Keys in file order (one `"key": value` per line).
        let keys: Vec<&str> = text
            .lines()
            .filter_map(|l| l.trim().strip_prefix('"'))
            .filter_map(|l| l.split('"').next())
            .collect();
        assert_eq!(
            keys,
            vec![
                "audioChannels", "audioSampleRate", "autoClose", "configPath", "defaultPath",
                "deleteTs", "failedTsMaxMB", "repairPts", "symlinks", "targetFps", "threads",
                "thumbnailColumns", "thumbnailEnabled", "thumbnailRows", "thumbnailWidth",
                "toProcessPath", "useCuda",
            ]
        );
        assert_eq!(v["toProcessPath"], DEFAULT_TO_PROCESS);
        assert!(text.starts_with("{\n  \"audioChannels\": 2,"));
        let mut back = Settings::default();
        assert!(back.merge_json(&text));
        assert_eq!(back.threads, s.threads);
    }

    #[test]
    fn import_streamonitor_config() {
        let mut paths = Paths::resolve(|_| None, Path::new("."));
        let mut s = Settings::default();
        let (log, n) = s
            .import_sm_config(
                r#"{"downloadDir":"D:\\dl","thumbnailWidth":1920,"ffmpegPath":"X:\\ffmpeg.exe"}"#,
                r"D:\sm\config.json",
                &mut paths,
            )
            .unwrap();
        assert_eq!(n, 4);
        assert_eq!(s.default_path, r"D:\dl");
        assert_eq!(s.config_path, r"D:\sm\config.json");
        assert_eq!(s.thumbnail_width, 1920);
        assert_eq!(paths.ffmpeg, r"X:\ffmpeg.exe");
        assert_eq!(paths.config_path, PathBuf::from(r"D:\sm\config.json"));
        assert_eq!(log.last().unwrap(), "Import complete: 4 settings imported.");
        assert!(s.import_sm_config("nope", "x", &mut paths).is_none());
    }

    #[test]
    fn comment_stripping_keeps_strings() {
        let t = strip_json_comments(r#"{"a":"http://x/*y*/", /* c */ "b":1} // tail"#);
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        assert_eq!(v["a"], "http://x/*y*/");
        assert_eq!(v["b"], 1);
    }
}
