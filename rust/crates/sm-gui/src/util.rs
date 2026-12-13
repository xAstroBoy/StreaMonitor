//! Formatting helpers.

use std::path::{Path, PathBuf};

pub fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if b == 0 {
        return "—".into();
    }
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else if v >= 100.0 {
        format!("{v:.0} {}", U[i])
    } else {
        format!("{v:.1} {}", U[i])
    }
}

pub fn fmt_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs / 60) % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// "5 s", "12 min", "3 h", "4 d" since a unix-ms timestamp.
pub fn fmt_ago(ts_ms: i64, now_ms: i64) -> String {
    if ts_ms <= 0 {
        return "—".into();
    }
    let s = ((now_ms - ts_ms) / 1000).max(0);
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s / 60)
    } else if s < 86_400 {
        format!("{} h", s / 3600)
    } else {
        format!("{} d", s / 86_400)
    }
}

pub fn fmt_speed(x: f64) -> String {
    if x <= 0.0 {
        "—".into()
    } else {
        format!("{x:.2}x")
    }
}

/// Port of `buildFolderName`: `{model}` and `{site}` tokens.
pub fn folder_name(format: &str, username: &str, site_slug: &str) -> String {
    sm_core::config::build_folder_name(format, username, site_slug)
}

pub fn model_folder(downloads: &Path, format: &str, username: &str, site_slug: &str) -> PathBuf {
    downloads.join(folder_name(format, username, site_slug))
}

pub fn file_name(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(fmt_bytes(0), "—");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(250 * 1024 * 1024), "250 MB");
        assert_eq!(fmt_duration(59), "0:59");
        assert_eq!(fmt_duration(3723), "1:02:03");
        assert_eq!(fmt_ago(1_000, 6_000), "5 s");
        assert_eq!(fmt_ago(0, 6_000), "—");
        assert_eq!(folder_name("{model} [{site}]", "anna", "SC"), "anna [SC]");
        assert_eq!(file_name(r"C:\a\b.mkv"), "b.mkv");
    }
}
