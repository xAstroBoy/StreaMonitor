//! egui front end (port of `tools/Sorter/src/app.cpp`): toolbar, results
//! table, log panel, status bar and the settings window.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use eframe::egui::{self, Color32, RichText};

use crate::shell;
use crate::sorter::{self, SortResult, SorterConfig};

// Palette (matches StreaMonitor).
const COL_ACCENT: Color32 = Color32::from_rgb(89, 140, 255);
const COL_GREEN: Color32 = Color32::from_rgb(77, 230, 102);
const COL_RED: Color32 = Color32::from_rgb(255, 89, 89);
const COL_YELLOW: Color32 = Color32::from_rgb(255, 204, 51);
const COL_DIM: Color32 = Color32::from_rgb(128, 128, 140);
const COL_TEXT: Color32 = Color32::from_rgb(235, 235, 240);
const COL_BADGE_OK: Color32 = Color32::from_rgb(50, 180, 80);
const COL_BADGE_ERR: Color32 = Color32::from_rgb(220, 60, 60);
const COL_BADGE_SKIP: Color32 = Color32::from_rgb(90, 90, 100);
const COL_BADGE_VR: Color32 = Color32::from_rgb(140, 50, 200);
const COL_BADGE_MOBILE: Color32 = Color32::from_rgb(50, 130, 200);
const COL_BG: Color32 = Color32::from_rgb(15, 15, 20);
const COL_HEADER_BG: Color32 = Color32::from_rgb(13, 13, 18);
const COL_TOOLBAR_BG: Color32 = Color32::from_rgb(20, 20, 26);
const COL_LOG_BG: Color32 = Color32::from_rgb(10, 10, 15);
const COL_STATUS_BG: Color32 = Color32::from_rgb(18, 18, 24);

const MAX_LOG_LINES: usize = 5000;

/// State shared between the UI and the worker threads.
#[derive(Default)]
pub struct Shared {
    pub log: Mutex<VecDeque<String>>,
    pub results: Mutex<Vec<SortResult>>,
    pub sorting: AtomicBool,
    pub creating_symlinks: AtomicBool,
}

impl Shared {
    pub fn add_log(&self, line: &str) {
        if let Ok(mut log) = self.log.lock() {
            log.push_back(line.to_string());
            while log.len() > MAX_LOG_LINES {
                log.pop_front();
            }
        }
    }

    pub fn busy(&self) -> bool {
        self.sorting.load(Ordering::SeqCst) || self.creating_symlinks.load(Ordering::SeqCst)
    }
}

/// Color of a log line by its level marker.
pub fn log_color(line: &str) -> Color32 {
    if line.contains("[ERROR]") {
        COL_RED
    } else if line.contains("[WARNING]") || line.contains("[SKIP]") {
        COL_YELLOW
    } else if line.contains("[OK]") {
        COL_GREEN
    } else if line.contains("[INFO]") {
        COL_DIM
    } else {
        COL_TEXT
    }
}

/// `sorter_config.json` next to the executable.
pub fn default_app_config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default())
        .join("sorter_config.json")
}

pub struct App {
    cfg: SorterConfig,
    app_config_path: PathBuf,
    config_loaded: bool,
    config_error: String,
    shared: Arc<Shared>,
    show_settings: bool,
    cfg_path_buf: String,
    styled: bool,
    shell_installed: bool,
    /// Minimize button → notification area.
    tray: Option<sm_tray::TrayWindow>,
}

impl App {
    pub fn new(app_config_path: PathBuf) -> Self {
        let mut cfg = SorterConfig::default();
        sorter::load_app_config(&app_config_path, &mut cfg);
        let shared = Arc::new(Shared::default());

        let (config_loaded, config_error) = match sorter::load_config(&cfg.config_path.clone(), &mut cfg) {
            Ok(()) => {
                shared.add_log(&format!(
                    "[INFO] Config loaded: {} ({} VR tags, {} Desktop tags, {} aliases)",
                    cfg.config_path,
                    cfg.vr_tags.len(),
                    cfg.desktop_tags.len(),
                    cfg.aliases.len()
                ));
                (true, String::new())
            }
            Err(e) => (false, e),
        };
        shared.add_log("[INFO] Sorter ready — click Sort to begin");

        let mut app = Self {
            cfg_path_buf: cfg.config_path.clone(),
            cfg,
            app_config_path,
            config_loaded,
            config_error,
            shared,
            show_settings: false,
            styled: false,
            shell_installed: shell::is_installed(),
            tray: None,
        };
        if app.cfg.auto_sort_on_startup && app.config_loaded {
            app.shared.add_log("[INFO] Auto-sort on startup enabled");
            app.start_sort();
        }
        app
    }

    fn save_settings(&self) {
        match sorter::save_app_config(&self.app_config_path, &self.cfg) {
            Ok(()) => self.shared.add_log(&format!("[INFO] Settings saved to {}", self.app_config_path.display())),
            Err(e) => self.shared.add_log(&format!("[ERROR] Save failed: {e}")),
        }
    }

    fn start_sort(&mut self) {
        if self.shared.busy() {
            return;
        }
        if !self.config_loaded {
            self.shared.add_log("[ERROR] Cannot sort — config not loaded");
            return;
        }
        if let Ok(mut r) = self.shared.results.lock() {
            r.clear();
        }
        self.shared.sorting.store(true, Ordering::SeqCst);
        let shared = self.shared.clone();
        let cfg = self.cfg.clone();
        std::thread::spawn(move || {
            let res = sorter::sort_files(&cfg, &|l| shared.add_log(l));
            if let Ok(mut r) = shared.results.lock() {
                *r = res;
            }
            shared.sorting.store(false, Ordering::SeqCst);
        });
    }

    fn start_symlinks(&mut self) {
        if self.shared.busy() {
            return;
        }
        if !self.config_loaded {
            self.shared.add_log("[ERROR] Cannot create symlinks — config not loaded");
            return;
        }
        self.shared.creating_symlinks.store(true, Ordering::SeqCst);
        let shared = self.shared.clone();
        let cfg = self.cfg.clone();
        std::thread::spawn(move || {
            sorter::create_view_symlinks(&cfg, &|l| shared.add_log(l));
            shared.creating_symlinks.store(false, Ordering::SeqCst);
        });
    }

    fn apply_style(ctx: &egui::Context) {
        let mut visuals = egui::Visuals::dark();
        visuals.panel_fill = COL_BG;
        visuals.window_fill = Color32::from_rgb(20, 20, 26);
        visuals.extreme_bg_color = Color32::from_rgb(10, 10, 14);
        visuals.override_text_color = Some(COL_TEXT);
        visuals.selection.bg_fill = COL_ACCENT.linear_multiply(0.5);
        ctx.set_visuals(visuals);
        ctx.global_style_mut(|s| {
            s.spacing.button_padding = egui::vec2(8.0, 5.0);
            s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        });
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let busy = self.shared.busy();
            ui.add_enabled_ui(!busy, |ui| {
                if ui.add_sized([100.0, 24.0], egui::Button::new("Sort Files")).clicked() {
                    self.start_sort();
                }
                if ui.add_sized([130.0, 24.0], egui::Button::new("Create Symlinks")).clicked() {
                    self.start_symlinks();
                }
            });
            if self.shared.sorting.load(Ordering::SeqCst) {
                ui.colored_label(COL_YELLOW, "Sorting...");
            } else if self.shared.creating_symlinks.load(Ordering::SeqCst) {
                ui.colored_label(COL_YELLOW, "Creating symlinks...");
            }
            if !self.config_loaded {
                ui.colored_label(COL_RED, format!("Config error: {}", self.config_error));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.add_sized([90.0, 24.0], egui::Button::new("Settings")).clicked() {
                    self.show_settings = !self.show_settings;
                }
            });
        });
    }

    fn results_table(&self, ui: &mut egui::Ui) {
        let rows: Vec<SortResult> = self.shared.results.lock().map(|r| r.clone()).unwrap_or_default();
        if rows.is_empty() {
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.add_space(12.0);
                ui.colored_label(COL_DIM, "No sort results yet. Click Sort Files to begin.");
            });
            return;
        }

        // Same proportions as the original columns.
        const WEIGHTS: [f32; 5] = [3.0, 1.5, 0.8, 0.8, 3.0];
        const HEADERS: [&str; 5] = ["File", "Model", "Type", "Status", "Destination"];
        let total: f32 = WEIGHTS.iter().sum();
        let spacing = ui.spacing().item_spacing.x;
        let avail = (ui.available_width() - spacing * 5.0 - 12.0).max(300.0);
        let widths: Vec<f32> = WEIGHTS.iter().map(|w| avail * w / total).collect();
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 6.0;

        let cell = |ui: &mut egui::Ui, width: f32, add: &mut dyn FnMut(&mut egui::Ui)| {
            ui.allocate_ui_with_layout(egui::vec2(width, row_h), egui::Layout::left_to_right(egui::Align::Center), |ui| {
                ui.set_min_width(width);
                ui.set_max_width(width);
                add(ui);
            });
        };
        let text = |ui: &mut egui::Ui, s: &str, color: Color32| {
            ui.add(egui::Label::new(RichText::new(s).color(color)).truncate()).on_hover_text(s);
        };
        let badge = |ui: &mut egui::Ui, s: &str, color: Color32| {
            ui.label(RichText::new(format!(" {s} ")).color(Color32::WHITE).background_color(color));
        };

        ui.horizontal(|ui| {
            for (h, w) in HEADERS.iter().zip(&widths) {
                cell(ui, *w, &mut |ui| {
                    ui.label(RichText::new(*h).strong());
                });
            }
        });
        ui.separator();

        egui::ScrollArea::vertical().id_salt("results").auto_shrink([false, false]).show_rows(
            ui,
            row_h,
            rows.len(),
            |ui, range| {
                for (i, r) in rows[range.clone()].iter().enumerate() {
                    let row = ui.horizontal(|ui| {
                        cell(ui, widths[0], &mut |ui| {
                            let name = r.source_path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            text(ui, &name, COL_TEXT);
                        });
                        cell(ui, widths[1], &mut |ui| text(ui, &r.model_name, COL_TEXT));
                        cell(ui, widths[2], &mut |ui| {
                            if r.folder_type == "VR" {
                                badge(ui, "VR", COL_BADGE_VR);
                            } else if r.is_mobile {
                                badge(ui, "Mobile", COL_BADGE_MOBILE);
                            } else if !r.folder_type.is_empty() {
                                badge(ui, "Desktop", COL_BADGE_OK);
                            }
                        });
                        cell(ui, widths[3], &mut |ui| {
                            if r.success {
                                badge(ui, "Moved", COL_BADGE_OK);
                            } else if r.skipped {
                                badge(ui, "Skipped", COL_BADGE_SKIP);
                            } else {
                                badge(ui, "Failed", COL_BADGE_ERR);
                            }
                        });
                        cell(ui, widths[4], &mut |ui| {
                            if !r.dest_path.as_os_str().is_empty() {
                                text(ui, &r.dest_path.to_string_lossy(), COL_TEXT);
                            } else if !r.error.is_empty() {
                                text(ui, &r.error, COL_RED);
                            }
                        });
                    });
                    if (range.start + i) % 2 == 1 {
                        ui.painter().rect_filled(row.response.rect, 0.0, Color32::from_white_alpha(4));
                    }
                }
            },
        );
    }

    fn log_panel(&self, ui: &mut egui::Ui) {
        let lines: Vec<String> = self.shared.log.lock().map(|l| l.iter().cloned().collect()).unwrap_or_default();
        let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
        egui::ScrollArea::vertical().id_salt("log").auto_shrink([false, false]).stick_to_bottom(true).show_rows(
            ui,
            row_h,
            lines.len(),
            |ui, range| {
                for line in &lines[range] {
                    ui.add(egui::Label::new(RichText::new(line).monospace().color(log_color(line))).extend());
                }
            },
        );
    }

    fn status_bar(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let (ok, skip, fail) = self.shared.results.lock().map(|r| sorter::count_results(&r)).unwrap_or((0, 0, 0));
            if self.shared.sorting.load(Ordering::SeqCst) {
                ui.colored_label(COL_YELLOW, "Sorting files...");
            } else if self.shared.creating_symlinks.load(Ordering::SeqCst) {
                ui.colored_label(COL_YELLOW, "Creating symlinks...");
            } else if ok + fail + skip > 0 {
                ui.colored_label(COL_GREEN, format!("Moved: {ok}"));
                ui.colored_label(COL_DIM, format!("Skipped: {skip}"));
                if fail > 0 {
                    ui.colored_label(COL_RED, format!("Failed: {fail}"));
                }
            } else {
                ui.colored_label(COL_DIM, "Ready");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.colored_label(COL_DIM, format!("Source: {}", self.cfg.unsorted_dir));
            });
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let mut open = true;
        let mut close = false;
        egui::Window::new("Sorter Settings").open(&mut open).collapsible(false).default_size([520.0, 560.0]).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                let section = |ui: &mut egui::Ui, title: &str| {
                    ui.add_space(6.0);
                    ui.label(RichText::new(title).color(COL_ACCENT).strong());
                    ui.separator();
                };
                let dir_input = |ui: &mut egui::Ui, label: &str, val: &mut String| -> egui::Response {
                    ui.label(label);
                    ui.add(egui::TextEdit::singleline(val).desired_width(f32::INFINITY))
                };

                section(ui, "Config Source");
                if dir_input(ui, "config.json Path", &mut self.cfg_path_buf).changed() {
                    self.cfg.config_path = self.cfg_path_buf.clone();
                }
                if ui.button("Reload Config").clicked() {
                    self.cfg.config_path = self.cfg_path_buf.clone();
                    match sorter::load_config(&self.cfg.config_path.clone(), &mut self.cfg) {
                        Ok(()) => {
                            self.config_loaded = true;
                            self.config_error.clear();
                            self.shared.add_log("[INFO] Config reloaded successfully");
                        }
                        Err(e) => {
                            self.config_loaded = false;
                            self.shared.add_log(&format!("[ERROR] {e}"));
                            self.config_error = e;
                        }
                    }
                }

                section(ui, "Directories");
                dir_input(ui, "Unsorted Directory", &mut self.cfg.unsorted_dir);
                dir_input(ui, "Sorted Directory", &mut self.cfg.sorted_dir);
                dir_input(ui, "New Videos Directory", &mut self.cfg.new_videos_dir);
                dir_input(ui, "Mobile Symlinks", &mut self.cfg.mobile_dir);
                dir_input(ui, "VR Symlinks", &mut self.cfg.vr_dir);
                dir_input(ui, "Normal Symlinks", &mut self.cfg.normal_dir);

                section(ui, "Options");
                ui.checkbox(&mut self.cfg.auto_sort_on_startup, "Auto-sort on startup");
                ui.checkbox(&mut self.cfg.create_symlinks, "Create symlinks after sorting");
                dir_input(ui, "VR link name suffix (SKYBOX format tag)", &mut self.cfg.vr_name_suffix).on_hover_text(
                    "Added to VR symlink names so SKYBOX detects the format.\n\
                     _180_LR  = 180 equirect side-by-side (Stripchat VR)\n\
                     _f180_LR = 180 fisheye side-by-side\n\
                     empty    = keep original names",
                );

                section(ui, "Shell Integration");
                if cfg!(windows) {
                    ui.horizontal(|ui| {
                        if self.shell_installed {
                            ui.colored_label(COL_GREEN, "Context menu: Installed");
                            if ui.button("Uninstall").clicked() {
                                shell::uninstall();
                                self.shell_installed = shell::is_installed();
                                self.shared.add_log("[INFO] Context menu uninstalled");
                            }
                        } else {
                            ui.colored_label(COL_DIM, "Context menu: Not installed");
                            if ui.button("Install").clicked() {
                                shell::install();
                                self.shell_installed = shell::is_installed();
                                self.shared.add_log("[INFO] Context menu installed");
                            }
                        }
                    });
                } else {
                    ui.colored_label(COL_DIM, "Shell integration is Windows-only");
                }

                section(ui, "Config Info");
                if self.config_loaded {
                    ui.colored_label(COL_DIM, format!("VR tags: {}", self.cfg.vr_tags.len()));
                    ui.colored_label(COL_DIM, format!("Desktop tags: {}", self.cfg.desktop_tags.len()));
                    ui.colored_label(COL_DIM, format!("Aliases: {}", self.cfg.aliases.len()));
                    ui.colored_label(COL_DIM, format!("Phone clip patterns: {}", self.cfg.phone_clips.len()));
                } else {
                    ui.colored_label(COL_RED, format!("Config not loaded: {}", self.config_error));
                }

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.add_sized([140.0, 24.0], egui::Button::new("Save Settings")).clicked() {
                        self.save_settings();
                    }
                    if ui.add_sized([120.0, 24.0], egui::Button::new("Close")).clicked() {
                        close = true;
                    }
                });
            });
        });
        if !open || close {
            self.show_settings = false;
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(t) = &mut self.tray {
            t.logic(ctx, self.shared.busy());
            if t.hidden() {
                // keep sorting progress moving while hidden
                ctx.request_repaint_after(Duration::from_millis(if self.shared.busy() { 250 } else { 1000 }));
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if !self.styled {
            Self::apply_style(&ctx);
            self.styled = true;
        }

        egui::Panel::top("header").frame(egui::Frame::new().fill(COL_HEADER_BG).inner_margin(egui::Margin::symmetric(12, 8))).show_inside(
            ui,
            |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Sorter").color(COL_ACCENT).strong());
                    ui.colored_label(COL_DIM, "— Video File Organizer");
                });
            },
        );
        egui::Panel::top("toolbar")
            .frame(egui::Frame::new().fill(COL_TOOLBAR_BG).inner_margin(egui::Margin::symmetric(12, 6)))
            .show_inside(ui, |ui| self.toolbar(ui));
        egui::Panel::bottom("status")
            .frame(egui::Frame::new().fill(COL_STATUS_BG).inner_margin(egui::Margin::symmetric(12, 4)))
            .show_inside(ui, |ui| self.status_bar(ui));
        let half = (ui.available_height() * 0.5).max(60.0);
        egui::Panel::bottom("log")
            .resizable(true)
            .default_size(half)
            .min_size(40.0)
            .frame(egui::Frame::new().fill(COL_LOG_BG).inner_margin(6.0))
            .show_inside(ui, |ui| self.log_panel(ui));
        egui::CentralPanel::default().show_inside(ui, |ui| self.results_table(ui));

        self.settings_window(&ctx);

        ctx.request_repaint_after(Duration::from_millis(if self.shared.busy() { 50 } else { 500 }));
    }
}

/// Window / taskbar icon: the same .ico that build.rs embeds in the exe.
/// It is 16x16 pixel art, so it is enlarged without smoothing to stay sharp.
/// Falls back to the platform default if it cannot be decoded.
fn window_icon() -> egui::IconData {
    let ico = include_bytes!("../../../assets/sorter.ico");
    let Ok(img) = image::load_from_memory_with_format(ico, image::ImageFormat::Ico) else {
        return egui::IconData::default();
    };
    let img = img.to_rgba8();
    let k = (128 / img.width().max(1)).max(1);
    let img = image::imageops::resize(&img, img.width() * k, img.height() * k, image::imageops::FilterType::Nearest);
    egui::IconData { width: img.width(), height: img.height(), rgba: img.into_raw() }
}

/// Launch the GUI. Blocks until the window closes.
pub fn run(app_config_path: PathBuf) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Sorter — Video File Organizer")
            .with_inner_size([1400.0, 900.0])
            .with_min_inner_size([700.0, 400.0])
            .with_icon(Arc::new(window_icon())),
        ..Default::default()
    };
    eframe::run_native(
        "Sorter",
        options,
        Box::new(move |cc| {
            let mut app = App::new(app_config_path);
            app.tray = Some(sm_tray::TrayWindow::new(&cc.egui_ctx, "Sorter", &window_icon()));
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_colors() {
        assert_eq!(log_color("[ERROR] x"), COL_RED);
        assert_eq!(log_color("[WARNING] x"), COL_YELLOW);
        assert_eq!(log_color("[SKIP] x"), COL_YELLOW);
        assert_eq!(log_color("[OK] x"), COL_GREEN);
        assert_eq!(log_color("[INFO] x"), COL_DIM);
        assert_eq!(log_color("plain"), COL_TEXT);
    }

    #[test]
    fn log_is_capped() {
        let s = Shared::default();
        for i in 0..MAX_LOG_LINES + 10 {
            s.add_log(&i.to_string());
        }
        let log = s.log.lock().unwrap();
        assert_eq!(log.len(), MAX_LOG_LINES);
        assert_eq!(log.front().unwrap(), "10");
    }
}
