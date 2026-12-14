//! In-place self update (port of src/core/updater.cpp).
//!
//! Deployment is a file copy: put the new build next to the running one as
//! `<exe>.new` (and optionally `StripHelper.exe.new`). The app notices,
//! shows "Update ready", and on request swaps the files and restarts itself
//! through a small detached script.

use std::path::{Path, PathBuf};

/// Smallest size a `.new` file must have to be taken for a build.
const MIN_BUILD_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pending {
    pub available: bool,
    /// `<exe>.new`
    pub new_exe: PathBuf,
    pub bytes: u64,
    /// Local time of the `.new` file, `YYYY-MM-DD HH:MM`.
    pub modified: String,
    /// `StripHelper.exe.new` is waiting too.
    pub strip_helper: bool,
}

/// Path of the running executable (empty when unknown).
pub fn exe_path() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

/// Version of the running build.
pub fn build_stamp() -> String {
    format!("v{}", env!("CARGO_PKG_VERSION"))
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// Is a new build waiting next to the executable?
pub fn check() -> Pending {
    check_for(&exe_path())
}

/// [`check`] for a given executable path.
pub fn check_for(exe: &Path) -> Pending {
    let mut p = Pending::default();
    if exe.as_os_str().is_empty() {
        return p;
    }
    let candidate = with_suffix(exe, ".new");
    let Ok(meta) = std::fs::metadata(&candidate) else { return p };
    if !meta.is_file() {
        return p;
    }
    p.available = true;
    p.bytes = meta.len();
    if let Ok(t) = meta.modified() {
        p.modified = chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d %H:%M").to_string();
    }
    p.new_exe = candidate;
    p.strip_helper = exe.parent().map(|d| d.join("StripHelper.exe.new").is_file()).unwrap_or(false);
    p
}

/// The swap script: wait for `pid` to exit, move the new files in place
/// (keeping the old ones as `.old`), relaunch, delete itself.
///
/// The script runs without a console, so `ping` is the sleep; the PID is
/// matched as a whole column so the check does not depend on the system
/// language. It gives up after about three minutes.
pub fn swap_script(exe: &Path, pid: u32) -> String {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let exe_s = s(exe);
    let old_s = format!("{exe_s}.old");
    let new_s = format!("{exe_s}.new");
    let sh_exe = s(&dir.join("StripHelper.exe"));
    let sh_new = format!("{sh_exe}.new");
    let sh_old = format!("{sh_exe}.old");
    let failed = s(&dir.join("update-failed.txt"));
    let dir_s = s(dir);
    [
        "@echo off".to_owned(),
        "setlocal EnableDelayedExpansion".to_owned(),
        format!("set PID={pid}"),
        "set TRIES=0".to_owned(),
        ":wait".to_owned(),
        "tasklist /FI \"PID eq %PID%\" /NH 2>nul | findstr /C:\" %PID% \" >nul".to_owned(),
        "if not errorlevel 1 (".to_owned(),
        "  set /a TRIES+=1".to_owned(),
        "  if !TRIES! GEQ 180 goto giveup".to_owned(),
        "  ping -n 2 127.0.0.1 >nul".to_owned(),
        "  goto wait".to_owned(),
        ")".to_owned(),
        "ping -n 2 127.0.0.1 >nul".to_owned(),
        format!("if exist \"{old_s}\" del /f /q \"{old_s}\""),
        format!("move /y \"{exe_s}\" \"{old_s}\" >nul"),
        format!("move /y \"{new_s}\" \"{exe_s}\" >nul"),
        // the old build is only a rollback for a failed move: never left behind
        format!("if errorlevel 1 (move /y \"{old_s}\" \"{exe_s}\" >nul) else (del /f /q \"{old_s}\")"),
        format!("if exist \"{sh_old}\" del /f /q \"{sh_old}\""),
        format!("if exist \"{sh_new}\" move /y \"{sh_new}\" \"{sh_exe}\" >nul"),
        format!("cd /d \"{dir_s}\""),
        format!("start \"\" /D \"{dir_s}\" \"{exe_s}\""),
        "goto done".to_owned(),
        ":giveup".to_owned(),
        format!("echo StreaMonitor did not exit in time; update left in place > \"{failed}\""),
        ":done".to_owned(),
        "del /f /q \"%~f0\"".to_owned(),
        String::new(),
    ]
    .join("\r\n")
}

/// Launch the swap script and ask the app to shut down. `request_shutdown`
/// must make the process exit soon (the script waits for the PID to go).
/// On error nothing has been changed.
pub fn apply_and_restart(request_shutdown: impl FnOnce()) -> Result<(), String> {
    let exe = exe_path();
    let pending = check_for(&exe);
    if !pending.available {
        return Err("No update file next to the executable".into());
    }
    if pending.bytes < MIN_BUILD_BYTES {
        return Err("The .new file is too small to be a build".into());
    }
    launch_swap(&exe)?;
    tracing::info!("Update: swap script started, shutting down for restart");
    request_shutdown();
    Ok(())
}

#[cfg(windows)]
fn launch_swap(exe: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

    let pid = std::process::id();
    let script = std::env::temp_dir().join(format!("sm_update_{pid}.cmd"));
    std::fs::write(&script, swap_script(exe, pid)).map_err(|_| "Could not write the update script".to_owned())?;
    let dir = exe.parent().unwrap_or(Path::new(".")).to_path_buf();

    // CREATE_NO_WINDOW gives cmd a hidden console (with no console at all it
    // hangs on the first pipe). Leaving the job object matters when a
    // launcher kills its process tree on exit; retry without if refused.
    let spawn = |flags: u32| {
        std::process::Command::new("cmd.exe")
            .arg("/c")
            .arg(&script)
            .current_dir(&dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(flags)
            .spawn()
    };
    let base = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    if spawn(base | CREATE_BREAKAWAY_FROM_JOB).is_err() && spawn(base).is_err() {
        let _ = std::fs::remove_file(&script);
        return Err("Could not start the update script".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn launch_swap(_exe: &Path) -> Result<(), String> {
    Err("Self-update is implemented for Windows only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_pending_build() {
        let dir = crate::paths::test_dir("updater");
        let exe = dir.join("StreaMonitor.exe");
        assert_eq!(check_for(&exe), Pending::default());
        assert_eq!(check_for(Path::new("")), Pending::default());

        std::fs::write(dir.join("StreaMonitor.exe.new"), vec![0u8; 2048]).unwrap();
        let p = check_for(&exe);
        assert!(p.available && !p.strip_helper);
        assert_eq!(p.bytes, 2048);
        assert_eq!(p.new_exe, dir.join("StreaMonitor.exe.new"));
        assert_eq!(p.modified.len(), "2025-01-01 00:00".len());

        std::fs::write(dir.join("StripHelper.exe.new"), b"x").unwrap();
        assert!(check_for(&exe).strip_helper);
        let _ = std::fs::remove_dir_all(dir);
    }

    // Windows paths: elsewhere `parent()` of "C:\Apps\SM\..." is empty.
    #[cfg(windows)]
    #[test]
    fn script_swaps_and_relaunches() {
        let script = swap_script(Path::new(r"C:\Apps\SM\StreaMonitor.exe"), 4242);
        assert!(script.starts_with("@echo off\r\nsetlocal EnableDelayedExpansion\r\nset PID=4242\r\n"));
        assert!(script.contains("move /y \"C:\\Apps\\SM\\StreaMonitor.exe\" \"C:\\Apps\\SM\\StreaMonitor.exe.old\" >nul\r\n"));
        assert!(script.contains("move /y \"C:\\Apps\\SM\\StreaMonitor.exe.new\" \"C:\\Apps\\SM\\StreaMonitor.exe\" >nul\r\n"));
        assert!(script.contains("if exist \"C:\\Apps\\SM\\StripHelper.exe.new\" move /y \"C:\\Apps\\SM\\StripHelper.exe.new\" \"C:\\Apps\\SM\\StripHelper.exe\" >nul\r\n"));
        assert!(script.contains("else (del /f /q \"C:\\Apps\\SM\\StreaMonitor.exe.old\")\r\n"), "no .old is left behind");
        assert!(script.contains("start \"\" /D \"C:\\Apps\\SM\" \"C:\\Apps\\SM\\StreaMonitor.exe\"\r\n"));
        assert!(script.ends_with("del /f /q \"%~f0\"\r\n"));
    }
}
