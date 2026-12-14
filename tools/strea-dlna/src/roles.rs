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
    /// Sorter's model aliases (its `config.json`): lowercase alias → the
    /// model's main name. Every name of a model lists under the main one.
    pub aliases: Vec<(String, String)>,
}

/// `"Aliases": { "Main": ["alias", ...] }` of Sorter's `config.json`.
pub fn parse_aliases(text: &str) -> Vec<(String, String)> {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text.strip_prefix('\u{feff}').unwrap_or(text)) else { return Vec::new() };
    let mut out = Vec::new();
    if let Some(map) = v.get("Aliases").and_then(|a| a.as_object()) {
        for (main, list) in map {
            let main = main.trim();
            if main.is_empty() {
                continue;
            }
            for a in list.as_array().into_iter().flatten().filter_map(|a| a.as_str()) {
                let a = a.trim().to_lowercase();
                if !a.is_empty() && a != main.to_lowercase() {
                    out.push((a, main.to_owned()));
                }
            }
        }
    }
    out
}

impl SorterDirs {
    /// The main name of a model, when `name` is one of its aliases.
    pub fn main_name(&self, name: &str) -> Option<&str> {
        let n = name.trim().to_lowercase();
        self.aliases.iter().find(|(a, _)| *a == n).map(|(_, m)| m.as_str())
    }

    pub fn parse(text: &str) -> Option<SorterDirs> {
        let v: serde_json::Value = serde_json::from_str(text.strip_prefix('\u{feff}').unwrap_or(text)).ok()?;
        let dir = |k: &str| v.get(k).and_then(|x| x.as_str()).filter(|s| !s.trim().is_empty()).map(PathBuf::from);
        let d = SorterDirs {
            sorted: dir("sortedDir"),
            unsorted: dir("unsortedDir"),
            new_videos: dir("newVideosDir"),
            mobile: dir("mobileDir"),
            vr: dir("vrDir"),
            normal: dir("normalDir"),
            aliases: Vec::new(),
        };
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
    dirs.iter().find_map(|d| {
        let text = std::fs::read_to_string(d.join("sorter_config.json")).ok()?;
        let mut s = SorterDirs::parse(&text)?;
        // the aliases live in Sorter's own config, which it names ("configPath")
        let named = serde_json::from_str::<serde_json::Value>(text.strip_prefix('\u{feff}').unwrap_or(&text))
            .ok()
            .and_then(|v| v.get("configPath").and_then(|p| p.as_str()).map(PathBuf::from));
        let cfg = named.filter(|p| p.is_file()).unwrap_or_else(|| d.join("config.json"));
        s.aliases = std::fs::read_to_string(cfg).map(|t| parse_aliases(&t)).unwrap_or_default();
        Some(s)
    })
}

fn last_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default()
}

const PIPELINE_NAMES: [&str; 9] = ["unprocessed", "to check", "to save", "to export", "laptop-imported", "imported", "unsorted", "processing", "incoming"];

/// A work folder of the recording pipeline, by its (lowercase) name:
/// "unprocessed", "unprocessed-3", "to check", "downloads-laptop", ...
pub fn is_pipeline_name(lower: &str) -> bool {
    PIPELINE_NAMES.contains(&lower) || lower.starts_with("unprocessed") || lower.starts_with("downloads-") || lower.ends_with("-laptop") || lower.ends_with("-imported")
}

/// The pipeline folders next to StreaMonitor's downloads folder, sorted.
pub fn pipeline_siblings(downloads: &Path) -> Vec<PathBuf> {
    let Some(parent) = downloads.parent() else { return Vec::new() };
    let Ok(rd) = std::fs::read_dir(parent) else { return Vec::new() };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && !same_path(p, downloads) && is_pipeline_name(&last_name(p)))
        .collect();
    out.sort();
    out
}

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
    } else if is_pipeline_name(name) {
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
    fn sorter_aliases_name_the_main_model() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("StripChat")).unwrap();
        let cfg = d.path().join("config.json");
        std::fs::write(&cfg, r#"{ "VR": ["[SCVR]"], "Aliases": { "Carolina-petite": ["caro-petite", "Aurora_petite"], "Empty": [] } }"#).unwrap();
        let sorter = format!(r#"{{ "configPath": {}, "sortedDir": "F:\\StripChat" }}"#, serde_json::to_string(&cfg).unwrap());
        std::fs::write(d.path().join("sorter_config.json"), sorter).unwrap();
        let s = find_sorter_dirs(&[d.path().join("StripChat")], &[]).unwrap();
        assert_eq!(s.main_name("AURORA_petite "), Some("Carolina-petite"));
        assert_eq!(s.main_name("caro-petite"), Some("Carolina-petite"));
        assert_eq!(s.main_name("Carolina-petite"), None);
        assert_eq!(s.main_name("someone"), None);
        assert!(parse_aliases("nope").is_empty());
    }

    #[test]
    fn pipeline_folders_next_to_the_downloads() {
        let d = tempfile::tempdir().unwrap();
        for n in ["downloads", "unprocessed", "unprocessed-1", "unprocessed-3", "To Check", "web", "cache", "laptop-imported"] {
            std::fs::create_dir(d.path().join(n)).unwrap();
        }
        std::fs::write(d.path().join("unprocessed.txt"), b"x").unwrap();
        let names: Vec<String> = pipeline_siblings(&d.path().join("downloads")).iter().map(|p| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, ["To Check", "laptop-imported", "unprocessed", "unprocessed-1", "unprocessed-3"]);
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
