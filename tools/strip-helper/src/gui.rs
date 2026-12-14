//! egui front end (port of the Dear ImGui UI in `app.cpp` / `main.cpp`):
//! header, toolbar, folder table, log panel, status bar and the tabbed
//! Settings window.

use crate::cli::Cli;
use crate::config::*;
use crate::engine::{Engine, FolderRow, RowStatus};
use crate::shell;
use eframe::egui::{self, Color32, RichText};
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Duration;

// ── Palette (matches StreaMonitor) ──────────────────────────────────────────
const COL_ACCENT: Color32 = Color32::from_rgb(89, 140, 255);
const COL_TEXT: Color32 = Color32::from_rgb(235, 235, 240);
const COL_TEXT_DIM: Color32 = Color32::from_rgb(128, 128, 140);
const COL_GREEN: Color32 = Color32::from_rgb(64, 217, 89);
const COL_RED: Color32 = Color32::from_rgb(242, 64, 64);
const COL_YELLOW: Color32 = Color32::from_rgb(242, 204, 38);
const COL_CYAN: Color32 = Color32::from_rgb(77, 217, 217);
const COL_ORANGE: Color32 = Color32::from_rgb(242, 140, 38);
const COL_BG: Color32 = Color32::from_rgb(15, 15, 20);
const COL_BG_PANEL: Color32 = Color32::from_rgb(26, 26, 31);
const COL_BTN: Color32 = Color32::from_rgb(46, 46, 56);
const GPU_LABEL: &str = "GPU  (NVENC / QSV / AMF)";
const CPU_LABEL: &str = "CPU  (OpenH264 / Media Foundation)";
const COL_BTN_GREEN: Color32 = Color32::from_rgb(38, 115, 38);
const COL_BTN_RED: Color32 = Color32::from_rgb(140, 31, 31);

fn status_color(s: RowStatus) -> Color32 {
    match s {
        RowStatus::Pending => COL_TEXT_DIM,
        RowStatus::Queued => COL_YELLOW,
        RowStatus::Working => COL_CYAN,
        RowStatus::Done => COL_GREEN,
        RowStatus::Error => COL_RED,
        RowStatus::Skipped => COL_ORANGE,
    }
}

/// Colour a log line by its content (errors red, warnings yellow, ...).
pub fn log_line_color(line: &str) -> Color32 {
    if line.contains("ERROR") || line.contains("FAIL") {
        COL_RED
    } else if line.contains("WARN") {
        COL_YELLOW
    } else if line.contains("OK") || line.contains("complete") || line.contains("Done") || line.contains("saved") {
        COL_GREEN
    } else if line.contains("===") || line.contains("Starting") || line.contains("Found") {
        COL_ACCENT
    } else {
        COL_TEXT_DIM
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Io,
    Video,
    Paths,
    Thumbnails,
    Shell,
    Import,
}

pub struct App {
    engine: Engine,
    paths: Paths,
    settings: Settings,
    sm_config: serde_json::Value,
    path_buf: String,
    import_path: String,
    auto_start: bool,
    started: bool,
    minimize_on_start: bool,
    show_settings: bool,
    show_log: bool,
    tab: SettingsTab,
    styled: bool,
    /// Minimize button → notification area.
    tray: Option<sm_tray::TrayWindow>,
}

impl App {
    pub fn new(mut paths: Paths, cli: &Cli) -> Self {
        let mut settings = Settings::with_paths(&paths);
        let loaded = settings.load(&mut paths);
        // CLI path flags win over settings.json.
        cli.apply_paths(&mut paths);
        cli.apply_settings(&mut settings);

        let sm_config = load_json_file(&paths.config_path);
        let mut path_buf = String::new();
        if loaded && !settings.default_path.is_empty() {
            path_buf = settings.default_path.clone();
        }
        if path_buf.is_empty() {
            path_buf = paths.to_process.to_string_lossy().into_owned();
        }
        let mut auto_start = false;
        if !cli.folder_path.is_empty() {
            path_buf = cli.folder_path.clone();
            auto_start = true;
        }
        let engine = Engine::new(&paths);
        engine.cuda.store(settings.use_cuda, Ordering::SeqCst);
        App {
            engine,
            paths,
            settings,
            sm_config,
            path_buf,
            import_path: String::new(),
            auto_start,
            started: false,
            minimize_on_start: cli.background,
            show_settings: false,
            show_log: true,
            tab: SettingsTab::General,
            styled: false,
            tray: None,
        }
    }

    fn log(&self, line: &str) {
        self.engine.shared.add_log(line);
    }

    fn save_settings(&mut self) {
        self.settings.clamp();
        match self.settings.save(&self.paths) {
            Ok(()) => self.log("Settings saved."),
            Err(e) => self.log(&format!("Failed to save settings: {e}")),
        }
    }

    fn reload_settings(&mut self) {
        self.settings.load(&mut self.paths);
        self.engine.cuda.store(self.settings.use_cuda, Ordering::SeqCst);
    }

    fn start_processing(&mut self) {
        if self.engine.is_running() {
            return;
        }
        let root = Path::new(&self.path_buf).to_path_buf();
        if !root.is_dir() {
            self.log(&format!("ERROR: Not a valid directory: {}", self.path_buf));
            return;
        }
        // Auto-persist current settings (threads, symlinks, etc.)
        self.save_settings();
        if !self.settings.config_path.is_empty() {
            self.paths.config_path = self.settings.config_path.clone().into();
            self.sm_config = load_json_file(&self.paths.config_path);
        }
        if self.engine.start(&root, &self.settings, &self.paths, &self.sm_config) {
            self.started = true;
        }
    }

    fn import_sm_config(&mut self) {
        let path = self.import_path.trim().to_string();
        if path.is_empty() {
            self.log("Please specify a config file path.");
            return;
        }
        if !Path::new(&path).exists() {
            self.log(&format!("Import failed: file not found: {path}"));
            return;
        }
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                self.log(&format!("Import failed: {e}"));
                return;
            }
        };
        match self.settings.import_sm_config(&text, &path, &mut self.paths) {
            Some((lines, _)) => {
                for l in lines {
                    self.log(&l);
                }
                self.sm_config = load_json_file(&self.paths.config_path);
                self.save_settings();
            }
            None => self.log(&format!("Import failed: invalid JSON in {path}")),
        }
    }

    fn apply_style(ctx: &egui::Context) {
        let mut v = egui::Visuals::dark();
        v.panel_fill = COL_BG;
        v.window_fill = Color32::from_rgb(20, 20, 26);
        v.extreme_bg_color = Color32::from_rgb(36, 36, 41);
        v.faint_bg_color = Color32::from_rgb(22, 22, 28);
        v.override_text_color = Some(COL_TEXT);
        v.widgets.inactive.bg_fill = COL_BTN;
        v.widgets.inactive.weak_bg_fill = COL_BTN;
        v.widgets.hovered.bg_fill = COL_ACCENT;
        v.widgets.hovered.weak_bg_fill = COL_ACCENT;
        v.widgets.active.bg_fill = Color32::from_rgb(115, 166, 255);
        v.widgets.active.weak_bg_fill = Color32::from_rgb(115, 166, 255);
        v.selection.bg_fill = Color32::from_rgb(56, 89, 153);
        ctx.set_visuals(v);
        ctx.global_style_mut(|s| {
            s.spacing.item_spacing = egui::vec2(8.0, 6.0);
            s.spacing.button_padding = egui::vec2(8.0, 5.0);
        });
    }

    // ── Sections ───────────────────────────────────────────────────────────

    fn header(&self, ui: &mut egui::Ui) {
        let sh = &self.engine.shared;
        ui.horizontal(|ui| {
            ui.label(RichText::new("StripHelper").color(COL_ACCENT).strong());
            ui.label(RichText::new(" — Remux & Merge Pipeline").color(COL_TEXT_DIM));
            let (done, errs, total) = (
                sh.done.load(Ordering::SeqCst),
                sh.errors.load(Ordering::SeqCst),
                sh.total.load(Ordering::SeqCst),
            );
            if total > 0 {
                let color = if errs > 0 {
                    COL_RED
                } else if done >= total {
                    COL_GREEN
                } else {
                    COL_TEXT_DIM
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(format!("{done} / {total} done  ({errs} errors)")).color(color));
                });
            }
        });
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let right_w = 560.0;
            let w = (ui.available_width() - right_w).max(200.0);
            ui.add(
                egui::TextEdit::singleline(&mut self.path_buf)
                    .hint_text("Folder to process...")
                    .desired_width(w),
            );
            if ui.button(" Browse ").clicked() {
                if let Some(dir) = rfd::FileDialog::new().set_title("Select folder to process").pick_folder() {
                    self.path_buf = dir.to_string_lossy().into_owned();
                }
            }
            ui.add(egui::DragValue::new(&mut self.settings.threads).range(1..=32));
            ui.label(RichText::new("threads").color(COL_TEXT_DIM));
            ui.add_space(8.0);
            ui.checkbox(&mut self.settings.symlinks, "Symlinks");
            ui.checkbox(&mut self.settings.repair_pts, "PTS fix")
                .on_hover_text("Repair broken PTS in .ts files (slower).\nUncheck to skip for faster processing.");

            // CPU / GPU toggle
            let cuda = self.settings.use_cuda;
            let btn = egui::Button::new(if cuda { " GPU " } else { " CPU " })
                .fill(if cuda { Color32::from_rgb(38, 128, 38) } else { COL_BTN });
            let resp = ui.add(btn).on_hover_text(format!(
                "Encoder: {}\nClick to switch to {}.",
                if cuda { GPU_LABEL } else { CPU_LABEL },
                if cuda { "CPU" } else { "GPU" }
            ));
            if resp.clicked() {
                self.settings.use_cuda = !cuda;
                self.engine.cuda.store(self.settings.use_cuda, Ordering::SeqCst);
            }

            ui.add_space(8.0);
            let h = ui.spacing().interact_size.y;
            if !self.engine.is_running() {
                if ui.add_sized([80.0, h], egui::Button::new(" Start ").fill(COL_BTN_GREEN)).clicked() {
                    self.start_processing();
                }
            } else if ui.add_sized([80.0, h], egui::Button::new(" Stop ").fill(COL_BTN_RED)).clicked() {
                self.engine.stop();
            }
            if ui.button("⚙").on_hover_text("Settings").clicked() {
                self.show_settings = true;
            }
        });
    }

    fn table(&self, ui: &mut egui::Ui) {
        let rows: Vec<FolderRow> = self.engine.shared.rows.lock().map(|r| r.clone()).unwrap_or_default();
        egui::ScrollArea::both().id_salt("folders").auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("folders_grid")
                .num_columns(9)
                .striped(true)
                .min_col_width(60.0)
                .spacing([14.0, 6.0])
                .show(ui, |ui| {
                    for h in ["Folder", "Status", "Stage", "Progress", "ETA", "Written", "Target", "Duration", "Info"] {
                        ui.label(RichText::new(h).strong());
                    }
                    ui.end_row();
                    for r in &rows {
                        let col = status_color(r.status);
                        ui.label(&r.rel_path);
                        ui.label(
                            RichText::new(format!(" {} ", r.status.label()))
                                .color(col)
                                .background_color(col.gamma_multiply(0.2)),
                        );
                        ui.label(RichText::new(&r.stage).color(if r.status == RowStatus::Working {
                            COL_CYAN
                        } else {
                            COL_TEXT_DIM
                        }));
                        if matches!(r.status, RowStatus::Working | RowStatus::Done) {
                            let fill = if r.status == RowStatus::Done {
                                Color32::from_rgb(51, 166, 77)
                            } else {
                                Color32::from_rgb(64, 128, 217)
                            };
                            ui.add(
                                egui::ProgressBar::new((r.pct / 100.0).clamp(0.0, 1.0))
                                    .desired_width(130.0)
                                    .fill(fill)
                                    .text(format!("{:.0}%", r.pct)),
                            );
                        } else {
                            ui.label("");
                        }
                        if r.status == RowStatus::Working && r.eta > 0.0 {
                            ui.label(RichText::new(human_eta(r.eta as f64)).color(COL_TEXT_DIM));
                        } else {
                            ui.label("");
                        }
                        ui.label(if r.written > 0 { human_bytes(r.written) } else { String::new() });
                        ui.label(if r.target > 0 { human_bytes(r.target) } else { String::new() });
                        ui.label(RichText::new(&r.dur_info).color(COL_ACCENT))
                            .on_hover_text(&r.size_info);
                        let info_col = match r.status {
                            RowStatus::Error => COL_RED,
                            RowStatus::Done => COL_GREEN,
                            _ => COL_TEXT,
                        };
                        ui.label(RichText::new(&r.info).color(info_col));
                        ui.end_row();
                    }
                });
        });
    }

    fn log_panel(&self, ui: &mut egui::Ui) {
        let lines: Vec<String> = self
            .engine
            .shared
            .log
            .lock()
            .map(|l| l.iter().cloned().collect())
            .unwrap_or_default();
        egui::ScrollArea::vertical()
            .id_salt("log")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for line in &lines {
                    ui.label(RichText::new(line).color(log_line_color(line)).monospace());
                }
            });
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        let sh = &self.engine.shared;
        let (done, total) = (sh.done.load(Ordering::SeqCst), sh.total.load(Ordering::SeqCst));
        let running = self.engine.is_running();
        ui.horizontal(|ui| {
            if total > 0 {
                let frac = done as f32 / total as f32;
                ui.add(
                    egui::ProgressBar::new(frac)
                        .desired_width(200.0)
                        .fill(Color32::from_rgb(51, 140, 77))
                        .text(format!("{:.0}%", frac * 100.0)),
                );
            }
            if running {
                let t = ui.input(|i| i.time) as f32;
                let pulse = ((t * 4.0).sin() + 1.0) * 0.5;
                let c = (51.0 + pulse * 77.0) as u8;
                ui.label(RichText::new("●").color(Color32::from_rgb(255, c, c)));
                ui.label("Processing...");
            } else if total > 0 && done >= total {
                ui.label(RichText::new("✓ Complete").color(COL_GREEN));
            } else {
                ui.label(RichText::new("Ready").color(COL_TEXT_DIM));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button(if self.show_log { "Hide Log" } else { "Show Log" }).clicked() {
                    self.show_log = !self.show_log;
                }
            });
        });
    }

    // ── Settings window ────────────────────────────────────────────────────

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let mut open = true;
        let mut close = false;
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .default_size([700.0, 580.0])
            .min_size([550.0, 400.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    for (tab, label) in [
                        (SettingsTab::General, "General"),
                        (SettingsTab::Io, "I/O"),
                        (SettingsTab::Video, "Video / Audio"),
                        (SettingsTab::Paths, "Paths"),
                        (SettingsTab::Thumbnails, "Thumbnails"),
                        (SettingsTab::Shell, "Shell Integration"),
                        (SettingsTab::Import, "Import"),
                    ] {
                        ui.selectable_value(&mut self.tab, tab, label);
                    }
                });
                ui.separator();
                match self.tab {
                    SettingsTab::General => self.settings_general(ui),
                    SettingsTab::Io => self.settings_io(ui),
                    SettingsTab::Video => self.settings_video(ui),
                    SettingsTab::Paths => self.settings_paths(ui),
                    SettingsTab::Thumbnails => self.settings_thumbnails(ui),
                    SettingsTab::Shell => self.settings_shell(ui),
                    SettingsTab::Import => self.settings_import(ui),
                }
                ui.add_space(6.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui.add_sized([140.0, 34.0], egui::Button::new("Apply & Save").fill(COL_BTN_GREEN)).clicked() {
                        self.save_settings();
                        close = true;
                    }
                    if ui.add_sized([140.0, 34.0], egui::Button::new("Cancel")).clicked() {
                        self.reload_settings(); // revert changes
                        close = true;
                    }
                });
            });
        if !open || close {
            self.show_settings = false;
        }
    }

    fn int_row(ui: &mut egui::Ui, label: &str, hint: &str, v: &mut i32, range: std::ops::RangeInclusive<i32>) {
        ui.horizontal(|ui| {
            let l = ui.add_sized([250.0, 20.0], egui::Label::new(label).halign(egui::Align::Min));
            if !hint.is_empty() {
                l.on_hover_text(hint);
            }
            ui.add(egui::DragValue::new(v).range(range));
        });
    }

    fn settings_general(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        Self::int_row(ui, "Worker threads", "", &mut s.threads, 1..=32);
        ui.checkbox(&mut s.symlinks, "Create symlinks by default")
            .on_hover_text("Create symlinks in the output folder\nfor models found in config.json.");
        ui.checkbox(&mut s.auto_close, "Auto-close when finished")
            .on_hover_text("Automatically close the window once\nall folders have been processed.");
        ui.add_space(6.0);
        ui.label(RichText::new("File Cleanup").color(COL_ACCENT));
        ui.separator();
        ui.checkbox(&mut s.repair_pts, "Repair .ts PTS timestamps (slower, more reliable)").on_hover_text(
            "Re-encode .ts files with broken PTS.\nDisable to skip — much faster but\nmay cause A/V sync issues.",
        );
        ui.checkbox(&mut s.delete_ts, "Delete .ts source after successful remux")
            .on_hover_text("Removes original .ts files after they've been\nsuccessfully remuxed to .mkv.");
        Self::int_row(
            ui,
            "Auto-delete failed .ts max (MB)",
            "Failed .ts files smaller than this are auto-deleted.\nSet 0 to disable.",
            &mut s.failed_ts_max_mb,
            0..=10000,
        );
    }

    fn settings_io(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Encoder Mode").color(COL_ACCENT));
        ui.separator();
        ui.label(
            "Choose the encoder used for re-encode operations (PTS repair, salvage, concat re-encode). \
             Stream-copy operations (normal concat/remux) are always lossless and unaffected.",
        );
        let before = self.settings.use_cuda;
        ui.radio_value(&mut self.settings.use_cuda, false, CPU_LABEL).on_hover_text(
            "Use software encoding (CPU).\nNo GPU or driver needed.\nSlower but always works.",
        );
        ui.radio_value(&mut self.settings.use_cuda, true, GPU_LABEL).on_hover_text(
            "Use hardware encoding: NVIDIA NVENC (with NVDEC decode), then Intel / AMD\nencoders through Media Foundation.\nFalls back to CPU if the GPU fails.",
        );
        if before != self.settings.use_cuda {
            self.engine.cuda.store(self.settings.use_cuda, Ordering::SeqCst);
        }
        ui.label(
            RichText::new(format!("Current: {}", if self.settings.use_cuda { GPU_LABEL } else { CPU_LABEL }))
                .color(COL_TEXT_DIM),
        );
        ui.label(
            RichText::new("Tip: You can also toggle this with the CPU/GPU button in the top bar.").color(COL_TEXT_DIM),
        );
        ui.add_space(6.0);
        ui.label(RichText::new("Concat Strategy").color(COL_ACCENT));
        ui.separator();
        ui.label(
            "Concatenation always uses stream-copy (no re-encoding) by default. Re-encoding only happens as a \
             last resort when files have incompatible codecs or broken timestamps that prevent direct copy.",
        );
    }

    fn settings_video(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        Self::int_row(
            ui,
            "Target FPS",
            "Target frame rate for re-encode operations.\nVideos with higher FPS will be capped.",
            &mut s.target_fps,
            1..=120,
        );
        Self::int_row(ui, "Audio sample rate (Hz)", "", &mut s.audio_sample_rate, 8000..=192000);
        Self::int_row(ui, "Audio channels", "", &mut s.audio_channels, 1..=8);
    }

    fn settings_paths(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.add_sized([250.0, 20.0], egui::Label::new("Default folder").halign(egui::Align::Min))
                .on_hover_text("Default \"To Process\" folder.\nUsed when no path is specified.");
            ui.add(egui::TextEdit::singleline(&mut self.settings.default_path).desired_width(f32::INFINITY));
        });
        ui.horizontal(|ui| {
            ui.add_sized([250.0, 20.0], egui::Label::new("Config JSON path").halign(egui::Align::Min))
                .on_hover_text("Path to StreaMonitor config.json.\nUsed for symlink metadata and model info.");
            ui.add(egui::TextEdit::singleline(&mut self.settings.config_path).desired_width(f32::INFINITY));
        });
        ui.add_space(6.0);
        ui.label(RichText::new("Current Paths").color(COL_ACCENT));
        ui.separator();
        for (k, v) in [
            ("Settings file:", self.paths.settings_path.to_string_lossy().into_owned()),
            ("To Process:", self.paths.to_process.to_string_lossy().into_owned()),
        ] {
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(k).color(COL_TEXT_DIM));
                ui.label(v);
            });
        }
    }

    fn settings_thumbnails(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        ui.checkbox(&mut s.thumbnail_enabled, "Generate thumbnail contact sheet after merge")
            .on_hover_text("Creates a contact sheet and embeds it as cover art\nin the final 0.mkv after a successful merge.");
        if s.thumbnail_enabled {
            Self::int_row(ui, "Width (px)", "", &mut s.thumbnail_width, 320..=3840);
            Self::int_row(ui, "Columns", "", &mut s.thumbnail_columns, 1..=10);
            Self::int_row(ui, "Rows", "", &mut s.thumbnail_rows, 1..=10);
            ui.label(
                RichText::new(format!(
                    "Grid: {}x{} = {} frames",
                    s.thumbnail_columns,
                    s.thumbnail_rows,
                    s.thumbnail_columns * s.thumbnail_rows
                ))
                .color(Color32::from_rgb(128, 178, 255)),
            );
        }
    }

    fn settings_shell(&mut self, ui: &mut egui::Ui) {
        ui.label(format!(
            "Add a \"{}\" option to the right-click context menu in Windows Explorer.",
            shell::MENU_TEXT
        ));
        ui.label("Works both when right-clicking ON a folder and when right-clicking inside a folder (background).");
        ui.add_space(6.0);
        let w = ui.available_width();
        if shell::is_shell_menu_installed() {
            ui.label(RichText::new("Context Menu: Installed").color(COL_GREEN));
            if ui.add_sized([w, 34.0], egui::Button::new("Uninstall Context Menu").fill(COL_BTN_RED)).clicked() {
                shell::uninstall_shell_menu();
                self.log("Context menu uninstalled.");
            }
        } else {
            ui.label(RichText::new("Context Menu: Not installed").color(COL_TEXT_DIM));
            if ui.add_sized([w, 34.0], egui::Button::new("Install Context Menu").fill(COL_BTN_GREEN)).clicked() {
                if shell::install_shell_menu() {
                    self.log("Context menu installed (with --symlinks).");
                } else {
                    self.log("WARNING: Could not install the context menu.");
                }
            }
        }
        ui.label(RichText::new("Uses per-user registry (HKCU) — no admin required.").color(COL_TEXT_DIM));

        if shell::is_legacy_menu_installed() {
            ui.add_space(6.0);
            ui.label(RichText::new("Legacy Cleanup").color(COL_ACCENT));
            ui.separator();
            ui.label(
                RichText::new("Old \"MergeAllFilesSymlink\" entry found (from Python installer)").color(COL_YELLOW),
            );
            if ui
                .add_sized([w, 34.0], egui::Button::new("Remove Legacy Entry").fill(Color32::from_rgb(140, 89, 26)))
                .clicked()
            {
                if shell::uninstall_legacy_menu() {
                    self.log("Legacy MergeAllFilesSymlink entry removed.");
                } else {
                    self.log("WARNING: Could not remove legacy entry (may need admin).");
                }
            }
        }
    }

    fn settings_import(&mut self, ui: &mut egui::Ui) {
        ui.label(
            "Import settings from a StreaMonitor config.json file. This will read model lists, download paths, \
             and other relevant settings.",
        );
        ui.add_space(6.0);
        ui.label(RichText::new("Import StreaMonitor Config").color(COL_ACCENT));
        ui.separator();
        ui.horizontal(|ui| {
            ui.label("Config file:");
            let w = (ui.available_width() - 90.0).max(100.0);
            ui.add(egui::TextEdit::singleline(&mut self.import_path).desired_width(w));
            if ui.button("Browse").clicked() {
                if let Some(f) = rfd::FileDialog::new()
                    .set_title("Select StreaMonitor config.json")
                    .add_filter("JSON Files", &["json"])
                    .add_filter("All Files", &["*"])
                    .pick_file()
                {
                    self.import_path = f.to_string_lossy().into_owned();
                }
            }
        });
        let w = ui.available_width();
        if ui
            .add_sized([w, 34.0], egui::Button::new("Import Config").fill(Color32::from_rgb(51, 102, 166)))
            .clicked()
        {
            self.import_sm_config();
        }
        ui.add_space(6.0);
        ui.label(RichText::new("What gets imported").color(COL_ACCENT));
        ui.separator();
        for l in [
            "Download directory (used as default folder)",
            "Config file path for symlink metadata",
            "Thumbnail settings (if present)",
        ] {
            ui.label(format!("• {l}"));
        }
    }
}

impl eframe::App for App {
    /// Also runs while the window is hidden in the tray.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(t) = &mut self.tray {
            t.logic(ctx, self.engine.is_running() || self.auto_start);
            if t.hidden() {
                ctx.request_repaint_after(Duration::from_millis(if self.engine.is_running() { 250 } else { 1000 }));
            }
        }
        // Auto-start on the first pass when launched with a folder path.
        if self.auto_start && !self.started && !self.engine.is_running() {
            self.auto_start = false;
            self.start_processing();
        }
        // Live auto-close toggle + quit request from the workers.
        self.engine.shared.auto_close.store(self.settings.auto_close, Ordering::SeqCst);
        if self.engine.shared.quit.load(Ordering::SeqCst) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.styled {
            Self::apply_style(&ctx);
            self.styled = true;
            if self.minimize_on_start {
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
        }

        egui::Panel::top("header").show_inside(ui, |ui| {
            ui.add_space(4.0);
            self.header(ui);
            ui.separator();
            self.toolbar(ui);
            ui.add_space(4.0);
        });
        egui::Panel::bottom("status").show_inside(ui, |ui| {
            ui.add_space(2.0);
            self.status_bar(ui);
            ui.add_space(2.0);
        });
        if self.show_log {
            egui::Panel::bottom("log")
                .resizable(true)
                .default_size(220.0)
                .min_size(40.0)
                .frame(egui::Frame::new().fill(COL_BG_PANEL).inner_margin(6.0))
                .show_inside(ui, |ui| self.log_panel(ui));
        }
        egui::CentralPanel::default().show_inside(ui, |ui| self.table(ui));

        self.settings_window(&ctx);

        // ~30 fps while working, otherwise wake twice a second.
        ctx.request_repaint_after(Duration::from_millis(if self.engine.is_running() { 33 } else { 500 }));
    }
}

/// Window / taskbar icon: the same .ico that build.rs embeds in the exe.
/// It is 16x16 pixel art, so it is enlarged without smoothing to stay sharp.
/// Falls back to the platform default if it cannot be decoded.
fn window_icon() -> egui::IconData {
    let ico = include_bytes!("../../../assets/striphelper.ico");
    let Ok(img) = image::load_from_memory_with_format(ico, image::ImageFormat::Ico) else {
        return egui::IconData::default();
    };
    let img = img.to_rgba8();
    let k = (128 / img.width().max(1)).max(1);
    let img = image::imageops::resize(&img, img.width() * k, img.height() * k, image::imageops::FilterType::Nearest);
    egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() }
}

/// Launch the GUI. Blocks until the window closes.
pub fn run(paths: Paths, cli: Cli) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("StripHelper — Remux & Merge")
            .with_inner_size([1600.0, 900.0])
            .with_min_inner_size([900.0, 500.0])
            .with_icon(std::sync::Arc::new(window_icon())),
        ..Default::default()
    };
    eframe::run_native(
        "StripHelper",
        options,
        Box::new(move |cc| {
            let mut app = App::new(paths, &cli);
            app.tray = Some(sm_tray::TrayWindow::new(&cc.egui_ctx, "StripHelper", &window_icon()));
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_colours() {
        assert_eq!(log_line_color("[0] ERROR: boom"), COL_RED);
        assert_eq!(log_line_color("repair PTS FAILED"), COL_RED);
        assert_eq!(log_line_color("[thumb] WARNING: x"), COL_YELLOW);
        assert_eq!(log_line_color("ts streamcopy OK"), COL_GREEN);
        assert_eq!(log_line_color("Settings saved."), COL_GREEN);
        assert_eq!(log_line_color("=== Processing complete ==="), COL_GREEN);
        assert_eq!(log_line_color("Found 3 folders. Starting 3 workers..."), COL_ACCENT);
        assert_eq!(log_line_color("scanning"), COL_TEXT_DIM);
    }

    #[test]
    fn status_colours_distinct() {
        let all = [
            RowStatus::Pending, RowStatus::Queued, RowStatus::Working, RowStatus::Done,
            RowStatus::Error, RowStatus::Skipped,
        ];
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                assert_ne!(status_color(*a), status_color(*b));
            }
        }
    }
}
