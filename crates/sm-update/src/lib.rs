//! Automatic self-update for every StreaMonitor program.
//!
//! Deployment stays a file copy: put the new build next to the running one as
//! `<exe>.new`. A background thread notices it, waits until the copy has
//! finished (size and time unchanged for a few seconds, the file can be opened
//! exclusively), and raises a flag. The program then exits at a moment of its
//! choosing (not in the middle of a job) through [`restart_into_new`]: a small
//! detached script waits for the process to end, moves the new build in place
//! (the old one is deleted; it is kept only to put back if the move fails) and
//! starts it again with the same arguments.
//!
//! A `.new` that is already complete when the program starts is taken at once.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Smallest size a `.new` file must have to be taken for a build.
pub const MIN_BUILD_BYTES: u64 = 1024 * 1024;
/// The copy counts as finished when nothing changed for this long.
const SETTLE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_secs(3);

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// `<exe>.new` of the running program.
pub fn new_build_path() -> Option<PathBuf> {
    std::env::current_exe().ok().map(|e| with_suffix(&e, ".new"))
}

/// The file is there, big enough, unchanged for [`SETTLE`] and no longer
/// being written (a file still open by the copier cannot be opened exclusively).
pub fn is_complete(path: &Path, now: SystemTime) -> bool {
    let Ok(md) = std::fs::metadata(path) else { return false };
    if !md.is_file() || md.len() < MIN_BUILD_BYTES {
        return false;
    }
    let settled = md.modified().ok().and_then(|m| now.duration_since(m).ok()).is_some_and(|age| age >= SETTLE);
    settled && not_in_use(path)
}

#[cfg(windows)]
fn not_in_use(path: &Path) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    // share mode 0: fails while another process has the file open
    std::fs::OpenOptions::new().read(true).share_mode(0).open(path).is_ok()
}

#[cfg(not(windows))]
fn not_in_use(path: &Path) -> bool {
    std::fs::File::open(path).is_ok()
}

/// Raised once a complete new build is waiting.
#[derive(Clone, Default)]
pub struct Watch {
    ready: Arc<AtomicBool>,
}

impl Watch {
    /// Start watching for `<exe>.new`; `wake` is called once when it is
    /// ready (e.g. `ctx.request_repaint()`), so a sleeping UI notices.
    pub fn start(wake: impl Fn() + Send + 'static) -> Watch {
        let w = Watch::default();
        // a previous build left behind by an older swap script
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::fs::remove_file(with_suffix(&exe, ".old"));
        }
        let Some(path) = new_build_path() else { return w };
        if is_complete(&path, SystemTime::now()) {
            w.ready.store(true, Ordering::Release);
            wake();
            return w;
        }
        let ready = w.ready.clone();
        let _ = std::thread::Builder::new().name("update-watch".into()).spawn(move || loop {
            std::thread::sleep(POLL);
            if is_complete(&path, SystemTime::now()) {
                ready.store(true, Ordering::Release);
                wake();
                return;
            }
        });
        w
    }

    /// A new build is ready: call [`restart_into_new`] and exit when convenient.
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire)
    }
}

/// Quote one argument for `cmd.exe`'s `start`.
fn quote(arg: &str) -> String {
    format!("\"{}\"", arg.replace('"', "").replace('%', "%%"))
}

/// The swap script: wait for `pid` to exit, move the new build in place
/// (deleting the old one, or putting it back if the move fails), relaunch
/// with `args`, delete itself. Gives up after about three minutes.
pub fn swap_script(exe: &Path, pid: u32, args: &[String]) -> String {
    let dir = exe.parent().unwrap_or(Path::new("."));
    let exe_s = exe.to_string_lossy().into_owned();
    let dir_s = dir.to_string_lossy().into_owned();
    let old_s = format!("{exe_s}.old");
    let new_s = format!("{exe_s}.new");
    let args_s: String = args.iter().map(|a| format!(" {}", quote(a))).collect();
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
        format!("cd /d \"{dir_s}\""),
        format!("start \"\" /D \"{dir_s}\" \"{exe_s}\"{args_s}"),
        "goto done".to_owned(),
        ":giveup".to_owned(),
        format!("echo The program did not exit in time; the update was left in place > \"{}\"", dir.join("update-failed.txt").display()),
        ":done".to_owned(),
        "del /f /q \"%~f0\"".to_owned(),
        String::new(),
    ]
    .join("\r\n")
}

/// Start the swap script. The caller must then exit soon (the script waits
/// for this process to end). On error nothing has changed.
pub fn restart_into_new() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if !is_complete(&with_suffix(&exe, ".new"), SystemTime::now()) {
        return Err("no complete new build next to the program".into());
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    launch(&exe, &args)
}

#[cfg(windows)]
fn launch(exe: &Path, args: &[String]) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    let pid = std::process::id();
    let stem = exe.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let script = std::env::temp_dir().join(format!("{stem}_update_{pid}.cmd"));
    std::fs::write(&script, swap_script(exe, pid, args)).map_err(|e| format!("cannot write the update script: {e}"))?;
    let dir = exe.parent().unwrap_or(Path::new(".")).to_path_buf();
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
        return Err("cannot start the update script".into());
    }
    Ok(())
}

#[cfg(not(windows))]
fn launch(_exe: &Path, _args: &[String]) -> Result<(), String> {
    Err("self-update is implemented for Windows only".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_means_big_settled_and_closed() {
        let dir = std::env::temp_dir().join(format!("sm-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("Tool.exe.new");
        assert!(!is_complete(&p, SystemTime::now()), "missing");
        std::fs::write(&p, vec![0u8; 1024]).unwrap();
        assert!(!is_complete(&p, SystemTime::now() + Duration::from_secs(60)), "too small");
        std::fs::write(&p, vec![0u8; MIN_BUILD_BYTES as usize]).unwrap();
        assert!(!is_complete(&p, SystemTime::now()), "just written");
        assert!(is_complete(&p, SystemTime::now() + Duration::from_secs(10)), "settled");
        #[cfg(windows)]
        {
            let open = std::fs::File::open(&p).unwrap();
            assert!(!is_complete(&p, SystemTime::now() + Duration::from_secs(10)), "still open by the copier");
            drop(open);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    // Windows paths: elsewhere `parent()` of "C:\Apps\SM\..." is empty.
    #[cfg(windows)]
    #[test]
    fn script_swaps_and_relaunches_with_the_arguments() {
        let s = swap_script(Path::new(r"C:\Apps\SM\StreaDLNA.exe"), 4242, &["--minimized".into(), "50%".into()]);
        assert!(s.starts_with("@echo off\r\nsetlocal EnableDelayedExpansion\r\nset PID=4242\r\n"));
        assert!(s.contains("move /y \"C:\\Apps\\SM\\StreaDLNA.exe\" \"C:\\Apps\\SM\\StreaDLNA.exe.old\" >nul\r\n"));
        assert!(s.contains("move /y \"C:\\Apps\\SM\\StreaDLNA.exe.new\" \"C:\\Apps\\SM\\StreaDLNA.exe\" >nul\r\n"));
        assert!(s.contains("else (del /f /q \"C:\\Apps\\SM\\StreaDLNA.exe.old\")\r\n"), "no .old is left behind");
        assert!(s.contains("start \"\" /D \"C:\\Apps\\SM\" \"C:\\Apps\\SM\\StreaDLNA.exe\" \"--minimized\" \"50%%\"\r\n"));
        assert!(s.ends_with("del /f /q \"%~f0\"\r\n"));
    }
}
