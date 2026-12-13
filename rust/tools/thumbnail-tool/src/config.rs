//! Config persistence — `thumbnail_config.json` next to the executable
//! (same file name, location and keys as the C++ ThumbnailTool).

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const MAX_THREADS: usize = 32;
pub const DEFAULT_ROOT: &str = "F:\\StripChat";

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub root_dir: String,
    pub thumbnail_width: i32,
    pub thumbnail_columns: i32,
    pub thumbnail_rows: i32,
    pub thread_count: i32,
    pub embed_in_video: bool,
    pub hide_finished: bool,
    pub show_log: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root_dir: DEFAULT_ROOT.to_string(),
            thumbnail_width: 3840,
            thumbnail_columns: 4,
            thumbnail_rows: 4,
            thread_count: 4,
            embed_in_video: true,
            hide_finished: false,
            show_log: true,
        }
    }
}

impl Config {
    /// Path of the config file: next to the executable on Windows,
    /// current directory elsewhere (matches the original).
    pub fn path() -> PathBuf {
        #[cfg(windows)]
        {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    return dir.join("thumbnail_config.json");
                }
            }
        }
        std::env::current_dir()
            .unwrap_or_default()
            .join("thumbnail_config.json")
    }

    /// Merge the keys present in `text` over `self`. Missing keys keep
    /// their current value (same semantics as the original loadConfig).
    pub fn merge_json(&mut self, text: &str) -> Result<(), String> {
        let j: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let obj = j.as_object().ok_or("config root is not an object")?;
        let int = |k: &str| -> Result<Option<i32>, String> {
            match obj.get(k) {
                None => Ok(None),
                Some(v) => v
                    .as_i64()
                    .map(|n| Some(n as i32))
                    .ok_or_else(|| format!("{k}: expected integer")),
            }
        };
        let boolean = |k: &str| -> Result<Option<bool>, String> {
            match obj.get(k) {
                None => Ok(None),
                Some(v) => v
                    .as_bool()
                    .map(Some)
                    .ok_or_else(|| format!("{k}: expected boolean")),
            }
        };
        if let Some(v) = obj.get("rootDir") {
            self.root_dir = v
                .as_str()
                .ok_or("rootDir: expected string")?
                .to_string();
        }
        if let Some(v) = int("thumbnailWidth")? {
            self.thumbnail_width = v;
        }
        if let Some(v) = int("thumbnailColumns")? {
            self.thumbnail_columns = v;
        }
        if let Some(v) = int("thumbnailRows")? {
            self.thumbnail_rows = v;
        }
        if let Some(v) = int("threadCount")? {
            self.thread_count = v;
        }
        if let Some(v) = boolean("embedInVideo")? {
            self.embed_in_video = v;
        }
        if let Some(v) = boolean("hideFinished")? {
            self.hide_finished = v;
        }
        if let Some(v) = boolean("showLog")? {
            self.show_log = v;
        }
        Ok(())
    }

    pub fn to_json(&self) -> String {
        let j = json!({
            "rootDir": self.root_dir,
            "thumbnailWidth": self.thumbnail_width,
            "thumbnailColumns": self.thumbnail_columns,
            "thumbnailRows": self.thumbnail_rows,
            "threadCount": self.thread_count,
            "embedInVideo": self.embed_in_video,
            "hideFinished": self.hide_finished,
            "showLog": self.show_log,
        });
        serde_json::to_string_pretty(&j).unwrap_or_default()
    }

    /// Returns Ok(true) if a file was loaded, Ok(false) if none exists.
    pub fn load_from(&mut self, path: &Path) -> Result<bool, String> {
        if !path.exists() {
            return Ok(false);
        }
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        self.merge_json(&text)?;
        Ok(true)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        std::fs::write(path, self.to_json()).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_original() {
        let c = Config::default();
        assert_eq!(c.thumbnail_width, 3840);
        assert_eq!((c.thumbnail_columns, c.thumbnail_rows), (4, 4));
        assert_eq!(c.thread_count, 4);
        assert!(c.embed_in_video && c.show_log && !c.hide_finished);
        assert_eq!(c.root_dir, "F:\\StripChat");
    }

    #[test]
    fn partial_json_keeps_other_fields() {
        let mut c = Config::default();
        c.merge_json(r#"{"thumbnailColumns": 6, "embedInVideo": false}"#)
            .unwrap();
        assert_eq!(c.thumbnail_columns, 6);
        assert!(!c.embed_in_video);
        assert_eq!(c.thumbnail_width, 3840);
    }

    #[test]
    fn round_trip() {
        let c = Config {
            root_dir: "D:\\Vids".into(),
            thumbnail_width: 1920,
            thumbnail_columns: 5,
            thumbnail_rows: 3,
            thread_count: 8,
            embed_in_video: false,
            hide_finished: true,
            show_log: false,
        };
        let mut d = Config::default();
        d.merge_json(&c.to_json()).unwrap();
        assert_eq!(c, d);
    }

    #[test]
    fn original_key_names_are_written() {
        let s = Config::default().to_json();
        for k in [
            "rootDir",
            "thumbnailWidth",
            "thumbnailColumns",
            "thumbnailRows",
            "threadCount",
            "embedInVideo",
            "hideFinished",
            "showLog",
        ] {
            assert!(s.contains(&format!("\"{k}\"")), "missing {k}");
        }
    }

    #[test]
    fn bad_json_is_an_error_and_leaves_config() {
        let mut c = Config::default();
        assert!(c.merge_json("{nope").is_err());
        assert!(c.merge_json(r#"{"thumbnailWidth": "wide"}"#).is_err());
        assert_eq!(c, Config::default());
    }
}
