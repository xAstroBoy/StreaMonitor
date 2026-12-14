//! StripHelper — remux & merge pipeline for StreaMonitor recordings.
//!
//! Rust port of `tools/StripHelper` (C++ / Dear ImGui / libav). Same CLI
//! flags, same `settings.json` next to the executable, same Explorer
//! context-menu registry entries. All media work runs in process: demux and
//! mux through `sm-media`, decode through `sm-decode`, encode through NVENC,
//! Media Foundation or OpenH264 (see `enc`), with no external tools.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod audio;
mod avout;
mod cli;
mod config;
mod enc;
mod engine;
mod filters;
mod font;
mod media;
#[cfg(test)]
mod testmedia;
mod gui;
mod mkv_patch;
mod pardec;
mod pipeline;
mod plan;
mod post;
mod remux;
mod shell;
mod transcode;
mod symlink;
mod validate;

use cli::{Action, Cli};
use config::{load_json_file, Paths, Settings};
use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::Ordering;

/// Give a GUI-subsystem process a console for `--help` / `--cli` output:
/// reuse the parent's when started from a terminal, else open a new one.
/// Returns true when a brand-new console window was created.
#[cfg(windows)]
fn ensure_console() -> bool {
    use windows_sys::Win32::System::Console::{AllocConsole, AttachConsole, GetConsoleWindow, ATTACH_PARENT_PROCESS};
    // SAFETY: plain Win32 calls without pointer arguments.
    unsafe {
        if !GetConsoleWindow().is_null() {
            return false; // console subsystem build (debug) already has one
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) != 0 {
            return false;
        }
        AllocConsole() != 0
    }
}

#[cfg(not(windows))]
fn ensure_console() -> bool {
    false
}

/// Headless batch: process the folder, echo the log, exit non-zero on errors.
fn run_cli(mut paths: Paths, cli: &Cli) -> ExitCode {
    ensure_console();
    let mut settings = Settings::with_paths(&paths);
    settings.load(&mut paths);
    cli.apply_paths(&mut paths);
    cli.apply_settings(&mut settings);

    let folder = if cli.folder_path.is_empty() {
        if settings.default_path.is_empty() {
            paths.to_process.to_string_lossy().into_owned()
        } else {
            settings.default_path.clone()
        }
    } else {
        cli.folder_path.clone()
    };
    let sm_config = load_json_file(&paths.config_path);

    let mut engine = engine::Engine::new(&paths);
    engine.set_echo(true);
    if !engine.start(Path::new(&folder), &settings, &paths, &sm_config) {
        // Nothing to do is not a failure; an invalid folder is.
        return if Path::new(&folder).is_dir() { ExitCode::SUCCESS } else { ExitCode::from(2) };
    }
    engine.wait();
    let sh = &engine.shared;
    let (done, errs, total) = (
        sh.done.load(Ordering::SeqCst),
        sh.errors.load(Ordering::SeqCst),
        sh.total.load(Ordering::SeqCst),
    );
    println!("{done} / {total} done  ({errs} errors)");
    if errs > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse(std::env::args().skip(1));
    match cli.action {
        Action::InstallContextMenu => {
            return if shell::install_shell_menu() { ExitCode::SUCCESS } else { ExitCode::from(1) };
        }
        Action::UninstallContextMenu => {
            shell::uninstall_shell_menu();
            return ExitCode::SUCCESS;
        }
        Action::Help => {
            let fresh_console = ensure_console();
            println!("{}", cli::HELP_TEXT);
            if fresh_console {
                // Our own console closes with the process: keep it readable.
                println!("\nPress Enter to exit...");
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
            }
            return ExitCode::SUCCESS;
        }
        Action::Run => {}
    }

    let paths = Paths::from_env();
    if cli.cli_mode {
        return run_cli(paths, &cli);
    }
    match gui::run(paths, cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("StripHelper: failed to start the GUI: {e}");
            ExitCode::from(1)
        }
    }
}
