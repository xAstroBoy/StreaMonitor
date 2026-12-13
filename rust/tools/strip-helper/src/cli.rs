//! Command-line parsing. Same flags as the C++ `WinMain` (hand-rolled there
//! too, so unknown flags are ignored rather than rejected).

use crate::config::{Paths, Settings};
use std::path::PathBuf;

/// What the process should do, decided by the first decisive flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Action {
    #[default]
    Run,
    InstallContextMenu,
    UninstallContextMenu,
    Help,
}

/// CLI overrides, applied on top of `settings.json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Cli {
    pub action: Action,
    pub threads: Option<i32>,
    pub symlinks: Option<bool>,
    pub repair_pts: Option<bool>,
    pub delete_ts: Option<bool>,
    pub failed_ts_max_mb: Option<i32>,
    pub target_fps: Option<i32>,
    pub audio_sample_rate: Option<i32>,
    pub audio_channels: Option<i32>,
    pub thumbnail_enabled: Option<bool>,
    pub thumbnail_width: Option<i32>,
    pub thumbnail_cols: Option<i32>,
    pub thumbnail_rows: Option<i32>,
    pub folder_path: String,
    pub config_path: String,
    pub to_process_path: String,
    pub auto_start: bool,
    pub cli_mode: bool,
    pub background: bool,
}

pub const HELP_TEXT: &str = "StripHelper — Remux & Merge Pipeline\n\
=====================================\n\n\
Usage: StripHelper.exe [options] [folder]\n\n\
Options:\n\
\x20 --help, -h                 Show this help\n\
\x20 --cli                      Run in CLI mode (no GUI)\n\
\x20 --background               Start minimised, process the folder, exit when done\n\
\x20 --threads, -t <N>          Worker thread count (1-32)\n\
\x20 --symlinks / --no-symlinks Create symlinks (default: off)\n\
\x20 --repair-pts / --no-repair-pts  PTS timestamp repair (default: on)\n\
\x20 --delete-ts / --no-delete-ts    Delete .ts after remux (default: on)\n\
\x20 --failed-ts-max-mb <N>     Auto-delete failed .ts under N MB\n\
\x20 --target-fps, --fps <N>    Target FPS (default: 30)\n\
\x20 --audio-sr <N>             Audio sample rate (default: 48000)\n\
\x20 --audio-ch <N>             Audio channels (default: 2)\n\
\x20 --thumbnails / --no-thumbnails  Generate contact sheet (default: on)\n\
\x20 --thumb-width <N>          Thumbnail width (default: 1280)\n\
\x20 --thumb-cols <N>           Thumbnail columns (default: 4)\n\
\x20 --thumb-rows <N>           Thumbnail rows (default: 4)\n\
\x20 --config <path>            Path to StreaMonitor config.json\n\
\x20 --to-process <path>        Default processing folder\n\
\x20 --install-context-menu     Install Explorer right-click menu\n\
\x20 --uninstall-context-menu   Remove Explorer right-click menu\n\
\nExamples:\n\
\x20 StripHelper.exe \"D:\\recordings\"\n\
\x20 StripHelper.exe --threads 8 --no-repair-pts \"D:\\recordings\"\n\
\x20 StripHelper.exe --cli --threads 4 \"D:\\recordings\"\n";

impl Cli {
    /// Parse arguments (without the program name).
    pub fn parse<I, S>(args: I) -> Cli
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let args: Vec<String> = args.into_iter().map(Into::into).collect();
        let mut cli = Cli::default();
        let mut i = 0;
        // `nextArgInt`: consumes the next token; -1 (None) when not a number.
        let next_int = |i: &mut usize| -> Option<i32> {
            if *i + 1 < args.len() {
                *i += 1;
                leading_int(&args[*i])
            } else {
                None
            }
        };
        let next_str = |i: &mut usize| -> String {
            if *i + 1 < args.len() {
                *i += 1;
                args[*i].clone()
            } else {
                String::new()
            }
        };
        while i < args.len() {
            let a = args[i].as_str();
            match a {
                // Shell integration: act and exit, ignoring everything after.
                "--install-context-menu" => {
                    cli.action = Action::InstallContextMenu;
                    return cli;
                }
                "--uninstall-context-menu" => {
                    cli.action = Action::UninstallContextMenu;
                    return cli;
                }
                "--help" | "-h" | "-?" => cli.action = Action::Help,
                "--cli" => cli.cli_mode = true,
                "--background" => cli.background = true,
                "--threads" | "-t" => cli.threads = next_int(&mut i),
                "--symlinks" => cli.symlinks = Some(true),
                "--no-symlinks" => cli.symlinks = Some(false),
                "--repair-pts" => cli.repair_pts = Some(true),
                "--no-repair-pts" => cli.repair_pts = Some(false),
                "--delete-ts" => cli.delete_ts = Some(true),
                "--no-delete-ts" => cli.delete_ts = Some(false),
                "--thumbnails" => cli.thumbnail_enabled = Some(true),
                "--no-thumbnails" => cli.thumbnail_enabled = Some(false),
                "--failed-ts-max-mb" => cli.failed_ts_max_mb = next_int(&mut i),
                "--target-fps" | "--fps" => cli.target_fps = next_int(&mut i),
                "--audio-sr" => cli.audio_sample_rate = next_int(&mut i),
                "--audio-ch" => cli.audio_channels = next_int(&mut i),
                "--thumb-width" => cli.thumbnail_width = next_int(&mut i),
                "--thumb-cols" => cli.thumbnail_cols = next_int(&mut i),
                "--thumb-rows" => cli.thumbnail_rows = next_int(&mut i),
                "--config" => cli.config_path = next_str(&mut i),
                "--to-process" => cli.to_process_path = next_str(&mut i),
                _ => {
                    // Positional: folder path (last one wins)
                    if !a.is_empty() && !a.starts_with('-') {
                        cli.folder_path = a.to_string();
                        cli.auto_start = true;
                    }
                }
            }
            i += 1;
        }
        cli
    }

    /// `--config` / `--to-process` override the resolved paths before the
    /// settings file is loaded.
    pub fn apply_paths(&self, paths: &mut Paths) {
        if !self.config_path.is_empty() {
            paths.config_path = PathBuf::from(&self.config_path);
        }
        if !self.to_process_path.is_empty() {
            paths.to_process = PathBuf::from(&self.to_process_path);
        }
    }

    /// Apply overrides with the same guards and clamps as the C++ setters:
    /// counts must be > 0, `--failed-ts-max-mb` may be 0.
    pub fn apply_settings(&self, s: &mut Settings) {
        let pos = |v: Option<i32>| v.filter(|n| *n > 0);
        if let Some(v) = pos(self.threads) {
            s.threads = v.clamp(1, 32);
        }
        if let Some(v) = self.symlinks {
            s.symlinks = v;
        }
        if let Some(v) = self.repair_pts {
            s.repair_pts = v;
        }
        if let Some(v) = self.delete_ts {
            s.delete_ts = v;
        }
        if let Some(v) = self.failed_ts_max_mb.filter(|n| *n >= 0) {
            s.failed_ts_max_mb = v.clamp(0, 10000);
        }
        if let Some(v) = pos(self.target_fps) {
            s.target_fps = v.clamp(1, 120);
        }
        if let Some(v) = pos(self.audio_sample_rate) {
            s.audio_sample_rate = v.clamp(8000, 192000);
        }
        if let Some(v) = pos(self.audio_channels) {
            s.audio_channels = v.clamp(1, 8);
        }
        if let Some(v) = self.thumbnail_enabled {
            s.thumbnail_enabled = v;
        }
        if let Some(v) = pos(self.thumbnail_width) {
            s.thumbnail_width = v.clamp(320, 3840);
        }
        if let Some(v) = pos(self.thumbnail_cols) {
            s.thumbnail_columns = v.clamp(1, 10);
        }
        if let Some(v) = pos(self.thumbnail_rows) {
            s.thumbnail_rows = v.clamp(1, 10);
        }
        if self.background {
            s.auto_close = true;
        }
    }
}

/// `std::stoi` semantics: optional sign, then leading digits; rest ignored.
fn leading_int(s: &str) -> Option<i32> {
    let t = s.trim_start();
    let (neg, digits) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t.strip_prefix('+').unwrap_or(t)),
    };
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let n: i64 = digits[..end].parse().ok()?;
    i32::try_from(if neg { -n } else { n }).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_args_is_plain_gui() {
        let c = Cli::parse(Vec::<String>::new());
        assert_eq!(c, Cli::default());
        assert_eq!(c.action, Action::Run);
        assert!(!c.auto_start);
    }

    #[test]
    fn context_menu_invocation() {
        // What Explorer runs: StripHelper.exe --symlinks "D:\rec\Model [SC]"
        let c = Cli::parse(["--symlinks", r"D:\rec\Model [SC]"]);
        assert_eq!(c.symlinks, Some(true));
        assert_eq!(c.folder_path, r"D:\rec\Model [SC]");
        assert!(c.auto_start);
    }

    #[test]
    fn all_flags() {
        let c = Cli::parse([
            "--cli", "--background", "-t", "8", "--no-symlinks", "--no-repair-pts", "--no-delete-ts",
            "--failed-ts-max-mb", "0", "--fps", "60", "--audio-sr", "44100", "--audio-ch", "6",
            "--no-thumbnails", "--thumb-width", "1920", "--thumb-cols", "5", "--thumb-rows", "3",
            "--config", "C:/sm/config.json", "--to-process", "E:/tp", "--bogus", "D:/in",
        ]);
        assert!(c.cli_mode && c.background);
        assert_eq!(c.threads, Some(8));
        assert_eq!(c.symlinks, Some(false));
        assert_eq!(c.repair_pts, Some(false));
        assert_eq!(c.delete_ts, Some(false));
        assert_eq!(c.failed_ts_max_mb, Some(0));
        assert_eq!(c.target_fps, Some(60));
        assert_eq!(c.audio_sample_rate, Some(44100));
        assert_eq!(c.audio_channels, Some(6));
        assert_eq!(c.thumbnail_enabled, Some(false));
        assert_eq!((c.thumbnail_width, c.thumbnail_cols, c.thumbnail_rows), (Some(1920), Some(5), Some(3)));
        assert_eq!(c.config_path, "C:/sm/config.json");
        assert_eq!(c.to_process_path, "E:/tp");
        assert_eq!(c.folder_path, "D:/in");

        let c2 = Cli::parse(["--threads", "2", "--target-fps", "24", "--repair-pts", "--delete-ts", "--thumbnails"]);
        assert_eq!((c2.threads, c2.target_fps), (Some(2), Some(24)));
        assert_eq!((c2.repair_pts, c2.delete_ts, c2.thumbnail_enabled), (Some(true), Some(true), Some(true)));
    }

    #[test]
    fn decisive_actions() {
        assert_eq!(Cli::parse(["--install-context-menu", "x"]).action, Action::InstallContextMenu);
        assert_eq!(Cli::parse(["--uninstall-context-menu"]).action, Action::UninstallContextMenu);
        for h in ["--help", "-h", "-?"] {
            assert_eq!(Cli::parse([h]).action, Action::Help);
        }
    }

    #[test]
    fn bad_numbers_are_ignored() {
        let c = Cli::parse(["--threads", "abc", "--fps"]);
        assert_eq!(c.threads, None);
        assert_eq!(c.target_fps, None);
        // the non-numeric value was consumed, not treated as a folder
        assert_eq!(c.folder_path, "");
        assert_eq!(leading_int("12abc"), Some(12));
        assert_eq!(leading_int("-3"), Some(-3));
        assert_eq!(leading_int(""), None);
    }

    #[test]
    fn overrides_apply_with_clamps() {
        let mut s = Settings::default();
        let c = Cli::parse([
            "--threads", "64", "--failed-ts-max-mb", "0", "--fps", "500", "--audio-sr", "100",
            "--audio-ch", "0", "--thumb-width", "100", "--thumb-cols", "99", "--symlinks", "--background",
        ]);
        c.apply_settings(&mut s);
        assert_eq!(s.threads, 32);
        assert_eq!(s.failed_ts_max_mb, 0);
        assert_eq!(s.target_fps, 120);
        assert_eq!(s.audio_sample_rate, 8000);
        assert_eq!(s.audio_channels, 2); // 0 is "not given"
        assert_eq!(s.thumbnail_width, 320);
        assert_eq!(s.thumbnail_columns, 10);
        assert!(s.symlinks && s.auto_close);
        assert!(s.repair_pts && s.delete_ts); // untouched

        let mut s2 = Settings::default();
        Cli::parse(["--threads", "-5", "--failed-ts-max-mb", "-1"]).apply_settings(&mut s2);
        assert_eq!(s2, Settings::default());
    }

    #[test]
    fn path_overrides() {
        let mut p = Paths::resolve(|_| None, std::path::Path::new("."));
        Cli::parse(["--config", "X:/c.json"]).apply_paths(&mut p);
        assert_eq!(p.config_path, PathBuf::from("X:/c.json"));
        assert_eq!(p.to_process, PathBuf::from(crate::config::DEFAULT_TO_PROCESS));
    }

    #[test]
    fn help_lists_every_flag() {
        for flag in [
            "--cli", "--background", "--threads, -t", "--symlinks / --no-symlinks", "--repair-pts",
            "--delete-ts", "--failed-ts-max-mb", "--target-fps, --fps", "--audio-sr", "--audio-ch",
            "--thumbnails", "--thumb-width", "--thumb-cols", "--thumb-rows", "--config", "--to-process",
            "--install-context-menu", "--uninstall-context-menu",
        ] {
            assert!(HELP_TEXT.contains(flag), "{flag}");
        }
    }
}
