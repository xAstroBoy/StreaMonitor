//! Crash handling: a panic hook that writes `crashes/crash_<time>.txt`
//! with the message, location, thread and a backtrace (the Rust
//! counterpart of src/core/crash_handler.cpp; no minidump).
//!
//! A panic inside a bot or group task is caught by that task and only
//! logged here. A panic on the main thread ends the process; in that case
//! the app is relaunched once with `--crash-restart` plus the extra
//! arguments set through [`set_crash_restart_args`].

use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

static RESTART_ARGS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static RESTART_ATTEMPTED: AtomicBool = AtomicBool::new(false);
static RESTART_ENABLED: AtomicBool = AtomicBool::new(true);

/// Extra arguments for the relaunch after a fatal crash.
pub fn set_crash_restart_args(args: &[&str]) {
    *RESTART_ARGS.lock() = args.iter().map(|s| (*s).to_owned()).collect();
}

/// Turn the relaunch after a main-thread panic on or off (on by default).
pub fn set_crash_restart_enabled(enabled: bool) {
    RESTART_ENABLED.store(enabled, Ordering::SeqCst);
}

/// The text of a crash report.
pub fn format_report(message: &str, location: &str, thread: &str, backtrace: &str) -> String {
    format!(
        "StreaMonitor crash report\n\
         =========================\n\
         Time:     {}\n\
         Version:  {}\n\
         OS:       {} {}\n\
         Thread:   {thread}\n\
         Location: {location}\n\
         Message:  {message}\n\
         \n\
         Backtrace:\n{backtrace}\n",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
    )
}

/// Write a crash report into `dir`; returns its path.
pub fn write_report(dir: &Path, report: &str) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let stamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let mut path = dir.join(format!("crash_{stamp}.txt"));
    let mut n = 1;
    while path.exists() {
        path = dir.join(format!("crash_{stamp}_{n}.txt"));
        n += 1;
    }
    std::fs::write(&path, report)?;
    Ok(path)
}

fn relaunch_once() {
    if !RESTART_ENABLED.load(Ordering::SeqCst) || RESTART_ATTEMPTED.swap(true, Ordering::SeqCst) {
        return;
    }
    // A relaunched process that crashes again is not relaunched a second time
    if std::env::args().any(|a| a == "--crash-restart") {
        return;
    }
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg("--crash-restart").args(RESTART_ARGS.lock().iter());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NEW_CONSOLE);
    }
    let _ = cmd.spawn();
}

/// Install the panic hook. Call once at the very start of `main`.
pub fn install_crash_handler(crash_dir: impl Into<PathBuf>) {
    let dir: PathBuf = crash_dir.into();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_owned());
        let location = info.location().map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column())).unwrap_or_default();
        let thread = std::thread::current();
        let thread_name = thread.name().unwrap_or("<unnamed>").to_owned();
        let backtrace = std::backtrace::Backtrace::force_capture().to_string();

        let report = format_report(&message, &location, &thread_name, &backtrace);
        match write_report(&dir, &report) {
            Ok(path) => eprintln!("StreaMonitor crashed: {message} ({location}). Report: {}", path.display()),
            Err(_) => {
                // Last resort, as the C++ handler did
                let _ = std::fs::write("crash_emergency.txt", &report);
            }
        }
        previous(info);

        if thread_name == "main" {
            relaunch_once();
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_is_written_with_unique_names() {
        let dir = crate::paths::test_dir("crash").join("crashes");
        let report = format_report("boom", "src/x.rs:1:2", "main", "0: frame");
        assert!(report.contains("Message:  boom"));
        assert!(report.contains("Location: src/x.rs:1:2"));
        assert!(report.contains("Thread:   main"));
        assert!(report.contains("0: frame"));

        let a = write_report(&dir, &report).unwrap();
        let b = write_report(&dir, &report).unwrap();
        assert_ne!(a, b);
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("crash_") && name.ends_with(".txt"));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), report);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }
}
