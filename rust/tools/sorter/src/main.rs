//! Sorter — organizes StreaMonitor recordings by model / year / month /
//! VR-or-desktop and maintains symlink views. Rust port of `tools/Sorter`.
//!
//! With no arguments the GUI opens, exactly like the original (which ignored
//! its command line; the folder Explorer's context menu passes is still
//! ignored). The headless switches below are additions of the port.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod shell;
mod sorter;

use std::path::PathBuf;
use std::process::ExitCode;

const HELP: &str = "\
Sorter — Video File Organizer

USAGE:
    Sorter [OPTIONS]

With no options the GUI opens.

OPTIONS:
    --sort              Sort without a window, print the log, then exit
                        (exit code 1 when any file failed or the config
                        could not be loaded)
    --symlinks          Rebuild the Mobile / VR / Normal symlink views
                        without a window, then exit
    --config <FILE>     Use this settings file instead of sorter_config.json
                        next to the executable
    -h, --help          Show this help
";

#[derive(Debug, Default, PartialEq)]
struct Cli {
    sort: bool,
    symlinks: bool,
    help: bool,
    config: Option<PathBuf>,
}

/// Unknown arguments (such as the folder Explorer passes) are ignored.
fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Cli {
    let mut cli = Cli::default();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--sort" => cli.sort = true,
            "--symlinks" => cli.symlinks = true,
            "-h" | "--help" => cli.help = true,
            "--config" => cli.config = it.next().map(PathBuf::from),
            _ => {}
        }
    }
    cli
}

/// Give a GUI-subsystem process a console for headless output.
#[cfg(windows)]
fn ensure_console() {
    use windows_sys::Win32::System::Console::{AttachConsole, GetConsoleWindow, ATTACH_PARENT_PROCESS};
    // SAFETY: plain Win32 calls without pointer arguments.
    unsafe {
        if GetConsoleWindow().is_null() {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(not(windows))]
fn ensure_console() {}

fn run_headless(cli: &Cli, app_config: &std::path::Path) -> ExitCode {
    let mut cfg = sorter::SorterConfig::default();
    sorter::load_app_config(app_config, &mut cfg);
    if let Err(e) = sorter::load_config(&cfg.config_path.clone(), &mut cfg) {
        println!("[ERROR] {e}");
        return ExitCode::from(1);
    }
    let log = |l: &str| println!("{l}");
    let mut failed = 0;
    if cli.sort {
        let results = sorter::sort_files(&cfg, &log);
        failed = sorter::count_results(&results).2;
    }
    if cli.symlinks {
        sorter::create_view_symlinks(&cfg, &log);
    }
    ExitCode::from(u8::from(failed > 0))
}

fn main() -> ExitCode {
    let cli = parse_args(std::env::args().skip(1));
    let app_config = cli.config.clone().unwrap_or_else(app::default_app_config_path);

    if cli.help {
        ensure_console();
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if cli.sort || cli.symlinks {
        ensure_console();
        return run_headless(&cli, &app_config);
    }
    match app::run(app_config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Sorter: {e}");
            ExitCode::from(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(a: &[&str]) -> Cli {
        parse_args(a.iter().map(|s| s.to_string()))
    }

    #[test]
    fn cli_parsing() {
        assert_eq!(args(&[]), Cli::default());
        assert!(args(&["--sort"]).sort);
        assert!(args(&["--symlinks"]).symlinks);
        assert!(args(&["-h"]).help);
        assert_eq!(args(&["--config", "x.json", "--sort"]).config, Some(PathBuf::from("x.json")));
        // The folder passed by the Explorer context menu is ignored.
        assert_eq!(args(&[r"C:\Some Folder"]), Cli::default());
    }
}
