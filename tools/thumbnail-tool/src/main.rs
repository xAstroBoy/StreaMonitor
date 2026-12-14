//! ThumbnailTool — batch thumbnail generator for video files.
//!
//! Recursively scans a directory, generates high-resolution contact sheets
//! and embeds them as MKV cover art (remuxing / repairing containers on the
//! way, tagging processed files with `THUMBNAILED=done`).
//!
//! Rust port of `tools/ThumbnailTool` (C++ / Dear ImGui). The original had
//! no command-line parsing at all (its Explorer context menu passed the
//! folder as the first argument, which the program ignored); this port
//! honours that positional argument and adds an optional headless mode.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod config;
mod contact_sheet;
mod font;
mod gui;
mod media;
mod pipeline;
mod shell;

use clap::Parser;
use config::Config;
use pipeline::Engine;
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(
    name = "thumbnail-tool",
    version,
    about = "Batch video thumbnail (contact sheet) generator with MKV cover embedding"
)]
struct Cli {
    /// Root directory to scan (as passed by the Explorer context menu).
    /// Overrides `rootDir` from thumbnail_config.json and starts a scan.
    root: Option<PathBuf>,

    /// Run without a window: scan, process everything, print the log, exit.
    #[arg(long)]
    headless: bool,

    /// Headless: regenerate thumbnails for ALL files (ignore existing/tagged).
    #[arg(long)]
    regen: bool,

    /// Generate one contact sheet for a single video and exit.
    #[arg(long, value_name = "VIDEO")]
    sheet: Option<PathBuf>,

    /// Output JPEG for --sheet (default: video path with .jpg extension).
    #[arg(short, long, value_name = "JPEG")]
    output: Option<PathBuf>,

    /// Contact sheet width in pixels (overrides config).
    #[arg(long)]
    width: Option<i32>,

    /// Grid columns (overrides config).
    #[arg(long)]
    columns: Option<i32>,

    /// Grid rows (overrides config).
    #[arg(long)]
    rows: Option<i32>,

    /// Worker threads (overrides config).
    #[arg(long)]
    threads: Option<i32>,

    /// Keep thumbnails as sidecar .jpg files instead of embedding them.
    #[arg(long)]
    no_embed: bool,

    /// Install the Explorer context menu entry and exit.
    #[arg(long)]
    install_shell: bool,

    /// Remove the Explorer context menu entry and exit.
    #[arg(long)]
    uninstall_shell: bool,
}

/// Console output for a GUI-subsystem executable started from a terminal.
fn attach_console() {
    #[cfg(windows)]
    {
        extern "system" {
            fn AttachConsole(process_id: u32) -> i32;
        }
        // SAFETY: plain Win32 call without pointers; failure is harmless.
        unsafe {
            AttachConsole(u32::MAX); // ATTACH_PARENT_PROCESS
        }
    }
}

fn apply_overrides(cfg: &mut Config, cli: &Cli) {
    if let Some(r) = &cli.root {
        cfg.root_dir = r.to_string_lossy().into_owned();
    }
    if let Some(v) = cli.width {
        cfg.thumbnail_width = v.clamp(320, 15360);
    }
    if let Some(v) = cli.columns {
        cfg.thumbnail_columns = v.clamp(1, 16);
    }
    if let Some(v) = cli.rows {
        cfg.thumbnail_rows = v.clamp(1, 24);
    }
    if let Some(v) = cli.threads {
        cfg.thread_count = v.clamp(1, config::MAX_THREADS as i32);
    }
    if cli.no_embed {
        cfg.embed_in_video = false;
    }
}

fn run_headless(cfg: &Config, regen: bool) -> i32 {
    let engine = Engine::new(cfg);
    engine.echo_log.store(true, SeqCst);
    engine.start_scan(&cfg.root_dir);
    while engine.scanning.load(SeqCst) {
        std::thread::sleep(Duration::from_millis(100));
    }
    if !engine.scanned.load(SeqCst) {
        engine.shutdown();
        return 2;
    }
    if regen {
        engine.queue_all_for_regen();
    }
    engine.start_generation();
    while engine.working.load(SeqCst) {
        std::thread::sleep(Duration::from_millis(200));
    }
    engine.shutdown();
    if engine.errors.load(SeqCst) > 0 {
        1
    } else {
        0
    }
}

fn run_single_sheet(cfg: &Config, video: &PathBuf, output: Option<&PathBuf>) -> i32 {
    let tc = contact_sheet::ThumbnailConfig {
        width: cfg.thumbnail_width,
        columns: cfg.thumbnail_columns,
        rows: cfg.thumbnail_rows,
        ..Default::default()
    };
    let out = output
        .cloned()
        .unwrap_or_else(|| pipeline::thumb_path_for_video(video));
    match contact_sheet::generate_thumbnail(video, &out, &tc) {
        Ok(info) => {
            println!(
                "thumbnail: generated {} ({}/{} frames, {}x{}, {} black/duplicate frames skipped)",
                out.display(),
                info.frames_extracted,
                info.total_frames,
                info.width,
                info.height,
                info.frames_rejected
            );
            0
        }
        Err(e) => {
            eprintln!("thumbnail: {e:#}");
            1
        }
    }
}

fn main() {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            attach_console();
            e.exit();
        }
    };

    let mut cfg = Config::default();
    let cfg_path = Config::path();
    let cfg_result = cfg.load_from(&cfg_path);
    apply_overrides(&mut cfg, &cli);

    if cli.install_shell || cli.uninstall_shell {
        attach_console();
        let res = if cli.install_shell {
            shell::install().map(|_| "Context menu installed")
        } else {
            shell::uninstall().map(|_| "Context menu uninstalled")
        };
        match res {
            Ok(m) => println!("{m}"),
            Err(e) => {
                eprintln!("{e}");
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(video) = &cli.sheet {
        attach_console();
        std::process::exit(run_single_sheet(&cfg, video, cli.output.as_ref()));
    }

    if cli.headless {
        attach_console();
        std::process::exit(run_headless(&cfg, cli.regen));
    }

    // ── GUI ─────────────────────────────────────────────────────────
    let engine = Engine::new(&cfg);
    match cfg_result {
        Ok(true) => engine.add_log(format!("[INFO] Loaded settings from {}", cfg_path.display())),
        Ok(false) => {}
        Err(e) => engine.add_log(format!("[WARNING] Failed to load config: {e}")),
    }
    let auto_scan = cli.root.is_some();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("ThumbnailTool \u{2014} Batch Video Thumbnail Generator")
            .with_inner_size([1400.0, 900.0])
            .with_min_inner_size([900.0, 500.0])
            .with_icon(std::sync::Arc::new(window_icon())),
        ..Default::default()
    };
    let result = eframe::run_native(
        "ThumbnailTool",
        options,
        Box::new(move |cc| Ok(Box::new(gui::GuiApp::new(cc, engine, &cfg, auto_scan).with_tray(&cc.egui_ctx, &window_icon())))),
    );
    if let Err(e) = result {
        attach_console();
        eprintln!("failed to start GUI: {e}");
        std::process::exit(1);
    }
}

/// Window / taskbar icon: the same .ico that build.rs embeds in the exe.
/// It is 16x16 pixel art, so it is enlarged without smoothing to stay sharp.
/// Falls back to the platform default if it cannot be decoded.
fn window_icon() -> eframe::egui::IconData {
    let ico = include_bytes!("../../../assets/thumbnailtool.ico");
    let Ok(img) = image::load_from_memory_with_format(ico, image::ImageFormat::Ico) else {
        return eframe::egui::IconData::default();
    };
    let img = img.to_rgba8();
    let k = (128 / img.width().max(1)).max(1);
    let img = image::imageops::resize(&img, img.width() * k, img.height() * k, image::imageops::FilterType::Nearest);
    eframe::egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_positional_root_and_overrides() {
        let cli = Cli::try_parse_from([
            "thumbnail-tool",
            "D:\\Videos",
            "--width",
            "1920",
            "--columns",
            "5",
            "--rows",
            "3",
            "--threads",
            "99",
            "--no-embed",
        ])
        .unwrap();
        let mut cfg = Config::default();
        apply_overrides(&mut cfg, &cli);
        assert_eq!(cfg.root_dir, "D:\\Videos");
        assert_eq!(cfg.thumbnail_width, 1920);
        assert_eq!((cfg.thumbnail_columns, cfg.thumbnail_rows), (5, 3));
        assert_eq!(cfg.thread_count, config::MAX_THREADS as i32);
        assert!(!cfg.embed_in_video);
    }

    #[test]
    fn cli_no_args_keeps_config() {
        let cli = Cli::try_parse_from(["thumbnail-tool"]).unwrap();
        let mut cfg = Config::default();
        apply_overrides(&mut cfg, &cli);
        assert_eq!(cfg, Config::default());
        assert!(!cli.headless && cli.sheet.is_none());
    }

    #[test]
    fn cli_sheet_mode() {
        let cli =
            Cli::try_parse_from(["thumbnail-tool", "--sheet", "a.mkv", "-o", "b.jpg"]).unwrap();
        assert_eq!(cli.sheet.unwrap(), PathBuf::from("a.mkv"));
        assert_eq!(cli.output.unwrap(), PathBuf::from("b.jpg"));
    }
}
