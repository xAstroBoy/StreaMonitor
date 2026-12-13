//! Folder roles: what each shared folder is used for.
//!
//! A role is either chosen by hand (stored in the config) or detected:
//! 1. StreaMonitor's downloads folder (from its API or `app_config.json`);
//! 2. Sorter's `sorter_config.json` (master library, view folders, unsorted);
//! 3. well-known folder names of the recording pipeline.

use std::path::{Path, PathBuf};

use crate::config::{norm, same_path, Config, Role};

/// Which slice of the library a view (or a sub-folder of the master) holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    Vr,
    Mobile,
    Normal,
    /// "New Videos" and other views without a format of their own.
    Other,
}

/// Sorter's folders, read from `sorter_config.json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SorterDirs {
    pub sorted: Option<PathBuf>,
    pub unsorted: Option<PathBuf>,
    pub new_videos: Option<PathBuf>,
    pub mobile: Option<PathBuf>,
    pub vr: Option<PathBuf>,
    pub normal: Option<PathBuf>,
}

impl SorterDirs {
    pub fn parse(text: &str) -> Option<SorterDirs> {
        let v: serde_json::Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text)).ok()?;
        let dir = |k: &str| v.get(k).and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let d = SorterDirs { sorted: dir("sortedDir"), unsorted: dir("unsortedDir"), new_videos: dir("newVideosDir"), mobile: dir("mobileDir"), vr: dir("vrDir"), normal: dir("normalDir") };
        (d != SorterDirs::default()).then_some(d)
    }
}

/// What is known about the machine when roles are detected.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Hints {
    pub downloads: Option<PathBuf>,
    pub sorter: Option<SorterDirs>,
}

/// Look for `sorter_config.json` next to the shared folders (Sorter keeps it
/// beside its library) and in the given extra directories. Read-only.
pub fn find_sorter_dirs(folders: &[PathBuf], extra: &[PathBuf]) -> Option<SorterDirs> {
    let mut dirs: Vec<PathBuf> = extra.to_vec();
    for f in folders {
        dirs.extend(f.parent().map(Path::to_path_buf));
        dirs.push(f.clone());
    }
    dirs.sort();
    dirs.dedup();
    dirs.iter().find_map(|d| std::fs::read_to_string(d.join("sorter_config.json")).ok().and_then(|t| SorterDirs::parse(&t)))
}

fn last_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
}

const PIPELINE_NAMES: [&str; 9] = ["unprocessed", "to check", "to save", "to export", "laptop-imported", "imported", "unsorted", "processing", "incoming"];

/// Role of a folder from the hints and, failing that, from its name.
pub fn detect(path: &Path, hints: &Hints) -> Role {
    let is = |p: &Option<PathBuf>| p.as_deref().is_some_and(|p| same_path(p, path));
    if is(&hints.downloads) {
        return Role::Downloads;
    }
    if let Some(s) = &hints.sorter {
        if is(&s.sorted) {
            return Role::Master;
        }
        if is(&s.vr) || is(&s.mobile) || is(&s.normal) || is(&s.new_videos) {
            return Role::View;
        }
        if is(&s.unsorted) {
            return Role::Pipeline;
        }
    }
    let name = last_name(path);
    let name = name.as_str();
    if name == "downloads" {
        Role::Downloads
    } else if name == "favorites" || name == "favourites" {
        Role::Favorites
    } else if PIPELINE_NAMES.contains(&name) || name.starts_with("unprocessed") || name.starts_with("downloads-") || name.ends_with("-laptop") {
        Role::Pipeline
    } else if name == "stripchat" {
        Role::Master
    } else if name == "new videos" || (name.starts_with("stripchat ") && view_kind_of_name(name) != ViewKind::Other) {
        Role::View
    } else {
        Role::Plain
    }
}

fn view_kind_of_name(lower: &str) -> ViewKind {
    let has = |w: &str| lower.split([' ', '-', '_']).any(|t| t == w);
    if has("vr") {
        ViewKind::Vr
    } else if has("mobile") {
        ViewKind::Mobile
    } else if has("normal") {
        ViewKind::Normal
    } else {
        ViewKind::Other
    }
}

/// The format a view folder stands for.
pub fn view_kind(path: &Path, hints: &Hints) -> ViewKind {
    if let Some(s) = &hints.sorter {
        let is = |p: &Option<PathBuf>| p.as_deref().is_some_and(|p| same_path(p, path));
        if is(&s.vr) {
            return ViewKind::Vr;
        }
        if is(&s.mobile) {
            return ViewKind::Mobile;
        }
        if is(&s.normal) {
            return ViewKind::Normal;
        }
    }
    view_kind_of_name(&last_name(path))
}

/// The role in effect: the hand-picked one, else the detected one.
pub fn effective(cfg: &Config, path: &Path, hints: &Hints) -> Role {
    cfg.roles.get(&norm(&path.to_string_lossy())).copied().unwrap_or_else(|| detect(path, hints))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SORTER: &str = r#"{ "autoSortOnStartup": true, "mobileDir": "F:\\Stripchat Mobile", "newVideosDir": "F:\\New Videos",
        "normalDir": "F:\\Stripchat Normal", "sortedDir": "G:\\Library", "unsortedDir": "F:\\Inbox", "vrDir": "F:\\Stripchat VR" }"#;

    #[test]
    fn roles_from_names() {
        let h = Hints::default();
        let d = |p: &str| detect(Path::new(p), &h);
        assert_eq!(d(r"C:\SM\downloads"), Role::Downloads);
        for p in [r"C:\SM\To Check", r"C:\SM\To Save", r"C:\SM\to export", r"C:\SM\unprocessed", r"C:\SM\unprocessed-laptop", r"C:\SM\downloads-laptop", r"C:\SM\laptop-imported", r"F:\Unsorted"] {
            assert_eq!(d(p), Role::Pipeline, "{p}");
        }
        assert_eq!(d(r"F:\StripChat"), Role::Master);
        for p in [r"F:\Stripchat VR", r"F:\Stripchat Mobile", r"F:\Stripchat Normal", r"F:\New Videos"] {
            assert_eq!(d(p), Role::View, "{p}");
        }
        assert_eq!(d(r"F:\Favorites\"), Role::Favorites);
        assert_eq!(d(r"D:\Movies"), Role::Plain);
        assert_eq!(d(r"D:\Stripchat stuff"), Role::Plain);
    }

    #[test]
    fn hints_win_over_names() {
        let sorter = SorterDirs::parse(SORTER).unwrap();
        assert_eq!(sorter.sorted.as_deref(), Some(Path::new(r"G:\Library")));
        let h = Hints { downloads: Some(r"D:\rec".into()), sorter: Some(sorter) };
        assert_eq!(detect(Path::new(r"d:\REC\"), &h), Role::Downloads);
        assert_eq!(detect(Path::new(r"G:\Library"), &h), Role::Master);
        assert_eq!(detect(Path::new(r"F:\Inbox"), &h), Role::Pipeline);
        assert_eq!(detect(Path::new(r"F:\Stripchat VR"), &h), Role::View);
        assert_eq!(view_kind(Path::new(r"F:\Stripchat VR"), &h), ViewKind::Vr);
        assert_eq!(view_kind(Path::new(r"F:\Stripchat Mobile"), &Hints::default()), ViewKind::Mobile);
        assert_eq!(view_kind(Path::new(r"F:\New Videos"), &h), ViewKind::Other);
        assert!(SorterDirs::parse("{}").is_none() && SorterDirs::parse("nope").is_none());
    }

    #[test]
    fn hand_picked_role_wins() {
        let mut cfg = Config::default();
        cfg.roles.insert(norm(r"D:\Movies"), Role::Master);
        assert_eq!(effective(&cfg, Path::new(r"d:\movies\"), &Hints::default()), Role::Master);
        assert_eq!(effective(&cfg, Path::new(r"D:\Other"), &Hints::default()), Role::Plain);
    }

    #[test]
    fn sorter_config_is_found_next_to_the_library() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("StripChat")).unwrap();
        assert!(find_sorter_dirs(&[d.path().join("StripChat")], &[]).is_none());
        std::fs::write(d.path().join("sorter_config.json"), SORTER).unwrap();
        assert!(find_sorter_dirs(&[d.path().join("StripChat")], &[]).unwrap().vr.is_some());
    }
}
