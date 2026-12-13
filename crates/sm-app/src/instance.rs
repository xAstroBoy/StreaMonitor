//! Single-instance check (port of `acquireSingleInstance` in src/main.cpp):
//! only one copy may run from a folder. It looks for another process with
//! the same executable name in the same directory. No lock files and no
//! mutexes, so a crash can never leave the app locked out.

use std::path::Path;
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

fn same_path(a: &Path, b: &Path) -> bool {
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('\\', "/");
        if cfg!(windows) {
            s.trim_start_matches("//?/").to_lowercase()
        } else {
            s
        }
    };
    norm(a) == norm(b)
}

/// True when another process runs the executable `exe`.
pub fn another_instance_of(exe: &Path) -> bool {
    let (Some(my_dir), Some(my_name)) = (exe.parent(), exe.file_name()) else {
        return false;
    };
    let my_pid = sysinfo::get_current_pid().ok();
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_exe(UpdateKind::Always),
    );
    sys.processes().iter().any(|(pid, process)| {
        if Some(*pid) == my_pid {
            return false;
        }
        let Some(other) = process.exe() else { return false };
        match (other.parent(), other.file_name()) {
            (Some(dir), Some(name)) => same_path(Path::new(name), Path::new(my_name)) && same_path(dir, my_dir),
            _ => false,
        }
    })
}

/// True when this is the only copy running from its folder (or when that
/// cannot be determined).
pub fn acquire_single_instance() -> bool {
    match std::env::current_exe() {
        Ok(exe) => !another_instance_of(&exe),
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_made_up_executable_has_no_other_instance() {
        assert!(!another_instance_of(Path::new("/definitely/not/here/streamonitor-xyz.exe")));
        assert!(!another_instance_of(Path::new("")));
    }

    #[test]
    fn path_comparison() {
        assert!(same_path(Path::new("a/b"), Path::new("a/b")));
        if cfg!(windows) {
            assert!(same_path(Path::new(r"C:\Apps\SM"), Path::new("c:/apps/sm")));
        }
    }
}
