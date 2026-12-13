//! "To Process" symlink creation (port of `makeSymlink` in `pipeline.cpp`).
//! The destination planning is pure; only [`make_symlink`] touches disk.

use crate::config::file_name;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, PartialEq)]
pub struct SymlinkPlan {
    /// Cleaned model name (tags, VR/Desktop tokens removed, aliases applied).
    pub model: String,
    /// `"VR"`, `"NO VR"` or `"UNKNOWN"`.
    pub tag_type: String,
    pub is_mobile: bool,
    /// Site tag from the `[brackets]` of the model folder (may be empty).
    pub site: String,
    /// `to_process / model / tag_type [/ Mobile]`
    pub dst_dir: PathBuf,
}

fn string_array_lower(cfg: &Value, key: &str) -> Vec<String> {
    cfg.get(key)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(|s| s.to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Remove every case-insensitive occurrence of `token` (already lower-case).
fn remove_token(name: &mut String, token: &str) {
    let mut lower = name.to_ascii_lowercase();
    while let Some(pos) = lower.find(token) {
        // ASCII lower-casing keeps byte offsets aligned between both strings.
        if !name.is_char_boundary(pos) || !name.is_char_boundary(pos + token.len()) {
            break;
        }
        name.replace_range(pos..pos + token.len(), "");
        lower.replace_range(pos..pos + token.len(), "");
    }
}

fn trim_end_in_place(s: &mut String) {
    let n = s.trim_end().len();
    s.truncate(n);
}

/// The folder (walking up from `folder`) whose name carries a `[site]` tag.
pub fn find_model_root(folder: &Path) -> PathBuf {
    let mut p = folder;
    loop {
        let Some(parent) = p.parent() else { break };
        if parent.as_os_str().is_empty() && p.file_name().is_none() {
            break;
        }
        let name = file_name(p);
        if name.contains('[') && name.contains(']') {
            return p.to_path_buf();
        }
        p = parent;
    }
    folder.to_path_buf()
}

/// Work out where the symlink for `folder/0.mkv` belongs.
pub fn plan_symlink(folder: &Path, cfg: &Value, to_process: &Path) -> SymlinkPlan {
    let model_root = find_model_root(folder);
    let raw = file_name(&model_root);
    let mut cleaned = raw.clone();

    // Drop the first [tag]
    if let Some(start) = cleaned.find('[') {
        if let Some(rel_end) = cleaned[start..].find(']') {
            cleaned.replace_range(start..start + rel_end + 1, "");
        }
    }
    trim_end_in_place(&mut cleaned);

    let vr_tokens = string_array_lower(cfg, "VR");
    let dt_tokens = string_array_lower(cfg, "Desktop");
    for t in vr_tokens.iter().chain(dt_tokens.iter()) {
        remove_token(&mut cleaned, t);
    }
    trim_end_in_place(&mut cleaned);

    // Aliases: { "Target": ["alias1", "alias2"] }
    if let Some(aliases) = cfg.get("Aliases").and_then(|v| v.as_object()) {
        // nlohmann iterates object keys in sorted order.
        let mut entries: Vec<(&String, &Value)> = aliases.iter().collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        for (target, list) in entries {
            if let Some(list) = list.as_array() {
                for alias in list.iter().filter_map(|v| v.as_str()) {
                    if cleaned.contains(alias) {
                        cleaned = target.clone();
                        break;
                    }
                }
            }
        }
    }

    let lo = raw.to_ascii_lowercase();
    let tag_type = if vr_tokens.iter().any(|t| lo.contains(t.as_str())) {
        "VR"
    } else if dt_tokens.iter().any(|t| lo.contains(t.as_str())) {
        "NO VR"
    } else {
        "UNKNOWN"
    };

    // Inside a "Mobile" subfolder of the model root?
    let mut is_mobile = false;
    let mut p = folder;
    while p != model_root.as_path() {
        if file_name(p).eq_ignore_ascii_case("mobile") {
            is_mobile = true;
            break;
        }
        match p.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => p = parent,
            _ => break,
        }
    }

    let mut dst_dir = to_process.join(&cleaned).join(tag_type);
    if is_mobile {
        dst_dir = dst_dir.join("Mobile");
    }

    let site = match raw.find('[') {
        Some(lb) => raw[lb + 1..].find(']').map(|rb| raw[lb + 1..lb + 1 + rb].to_string()),
        None => None,
    }
    .unwrap_or_default();

    SymlinkPlan { model: cleaned, tag_type: tag_type.to_string(), is_mobile, site, dst_dir }
}

/// Candidate link names: `0.mkv`, `0 [site].mkv`, `0 [site] (2).mkv`, ...
pub fn candidate_name(site: &str, attempt: u32) -> String {
    let site_tag = if site.is_empty() { String::new() } else { format!(" [{site}]") };
    match attempt {
        0 => "0.mkv".to_string(),
        1 => format!("0{site_tag}.mkv"),
        n => format!("0{site_tag} ({n}).mkv"),
    }
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

fn link_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(src, dst)
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(src, dst)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = (src, dst);
        Err(std::io::Error::other("symlinks unsupported"))
    }
}

/// Wipe and recreate the To Process directory.
fn purge_to_process(to_process: &Path) {
    if to_process.exists() {
        let _ = fs::remove_dir_all(to_process);
    }
    let _ = fs::create_dir_all(to_process);
}

/// Create the symlink (or a copy when symlinks are not permitted) for
/// `folder/0.mkv`. `purged` arms the once-per-batch wipe of To Process.
pub fn make_symlink(folder: &Path, cfg: &Value, to_process: &Path, purged: &AtomicBool) {
    if purged.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
        purge_to_process(to_process);
    }
    let src = folder.join("0.mkv");
    if !src.exists() {
        return;
    }
    let plan = plan_symlink(folder, cfg, to_process);
    if fs::create_dir_all(&plan.dst_dir).is_err() {
        return;
    }
    let mut attempt = 0u32;
    let mut dst = plan.dst_dir.join(candidate_name(&plan.site, attempt));
    // `symlink_metadata` so a dangling link still counts as "taken".
    while fs::symlink_metadata(&dst).is_ok() {
        if same_file(&src, &dst) {
            return;
        }
        attempt += 1;
        if attempt > 10_000 {
            return;
        }
        dst = plan.dst_dir.join(candidate_name(&plan.site, attempt));
    }
    if link_file(&src, &dst).is_err() {
        let _ = fs::copy(&src, &dst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg() -> Value {
        json!({
            "VR": ["SCVR", "dcvr"],
            "Desktop": ["SC", "CB"],
            "Aliases": { "RealName": ["oldname", "other_alias"], "Zed": ["zzz"] }
        })
    }

    #[test]
    fn vr_model_in_mobile_subfolder() {
        let folder = Path::new("D:/rec/SomeModel [SCVR]/Mobile");
        let p = plan_symlink(folder, &cfg(), Path::new("F:/To Process"));
        assert_eq!(p.model, "SomeModel");
        assert_eq!(p.tag_type, "VR");
        assert!(p.is_mobile);
        assert_eq!(p.site, "SCVR");
        assert_eq!(p.dst_dir, Path::new("F:/To Process").join("SomeModel").join("VR").join("Mobile"));
    }

    #[test]
    fn desktop_model_and_alias() {
        let folder = Path::new("D:/rec/oldname [CB]");
        let p = plan_symlink(folder, &cfg(), Path::new("T"));
        assert_eq!(p.model, "RealName");
        assert_eq!(p.tag_type, "NO VR");
        assert!(!p.is_mobile);
        assert_eq!(p.site, "CB");
        assert_eq!(p.dst_dir, Path::new("T").join("RealName").join("NO VR"));
    }

    #[test]
    fn unknown_site_and_no_brackets() {
        let p = plan_symlink(Path::new("D:/rec/plainfolder"), &cfg(), Path::new("T"));
        assert_eq!(p.model, "plainfolder");
        assert_eq!(p.tag_type, "UNKNOWN");
        assert_eq!(p.site, "");
        let p = plan_symlink(Path::new("D:/rec/Model [XX]"), &json!(null), Path::new("T"));
        assert_eq!(p.model, "Model");
        assert_eq!(p.tag_type, "UNKNOWN");
        assert_eq!(p.site, "XX");
    }

    #[test]
    fn tokens_removed_case_insensitively() {
        // token text left over outside the brackets is stripped from the name
        let p = plan_symlink(Path::new("D:/rec/Model scvr [SCVR]"), &cfg(), Path::new("T"));
        assert_eq!(p.model, "Model");
        let mut s = "aSCbScc".to_string();
        remove_token(&mut s, "sc");
        assert_eq!(s, "abc");
    }

    #[test]
    fn model_root_found_from_nested_folder() {
        assert_eq!(
            find_model_root(Path::new("D:/rec/M [SC]/2024/Mobile")),
            PathBuf::from("D:/rec/M [SC]")
        );
        assert_eq!(find_model_root(Path::new("D:/rec/none/x")), PathBuf::from("D:/rec/none/x"));
    }

    #[test]
    fn candidate_names() {
        assert_eq!(candidate_name("SC", 0), "0.mkv");
        assert_eq!(candidate_name("SC", 1), "0 [SC].mkv");
        assert_eq!(candidate_name("SC", 2), "0 [SC] (2).mkv");
        assert_eq!(candidate_name("", 1), "0.mkv");
        assert_eq!(candidate_name("", 3), "0 (3).mkv");
    }

    #[test]
    fn link_or_copy_created_once() {
        let base = std::env::temp_dir().join(format!("sh_symlink_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let folder = base.join("rec").join("Model [SC]");
        let tp = base.join("To Process");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("0.mkv"), b"data").unwrap();
        // stale content must be wiped by the once-per-batch purge
        fs::create_dir_all(tp.join("stale")).unwrap();

        let purged = AtomicBool::new(false);
        make_symlink(&folder, &cfg(), &tp, &purged);
        assert!(purged.load(Ordering::SeqCst));
        assert!(!tp.join("stale").exists());
        let dst = tp.join("Model").join("NO VR").join("0.mkv");
        assert_eq!(fs::read(&dst).unwrap(), b"data");

        // second call for the same folder must not create a duplicate
        make_symlink(&folder, &cfg(), &tp, &purged);
        let count = fs::read_dir(dst.parent().unwrap()).unwrap().count();
        // a plain copy (no symlink privilege) is not "the same file", so a
        // second name is acceptable there; a real symlink must stay single.
        let is_link = fs::symlink_metadata(&dst).unwrap().file_type().is_symlink();
        assert_eq!(count, if is_link { 1 } else { 2 });
        let _ = fs::remove_dir_all(&base);
    }
}
