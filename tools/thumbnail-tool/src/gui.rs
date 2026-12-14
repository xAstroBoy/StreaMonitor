//! egui front-end — port of the ImGui `tt::App::render*` functions with the
//! same layout: header, toolbar, live processing stats, tabbed file table,
//! filterable log panel, status bar and a settings window.

use crate::config::{Config, MAX_THREADS};
use crate::pipeline::{
    format_eta, format_size, log_line_visible, ContainerType, Engine, EtaTracker, Status,
};
use crate::shell;
use eframe::egui::{self, Color32, RichText};
use std::path::Path;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::Arc;
use std::time::{Duration, Instant};

// ── Colour palette (matches StreaMonitor) ───────────────────────────
const COL_ACCENT: Color32 = Color32::from_rgb(89, 140, 255);
const COL_GREEN: Color32 = Color32::from_rgb(77, 230, 102);
const COL_RED: Color32 = Color32::from_rgb(255, 89, 89);
const COL_YELLOW: Color32 = Color32::from_rgb(255, 204, 51);
const COL_DIM: Color32 = Color32::from_rgb(128, 128, 140);
const COL_TEXT: Color32 = Color32::from_rgb(235, 235, 240);
const COL_PURPLE: Color32 = Color32::from_rgb(178, 128, 255);
const COL_BADGE_OK: Color32 = Color32::from_rgb(50, 180, 80);
const COL_BADGE_ERR: Color32 = Color32::from_rgb(220, 60, 60);
const COL_BADGE_PEND: Color32 = Color32::from_rgb(200, 170, 40);
const COL_BADGE_SKIP: Color32 = Color32::from_rgb(90, 90, 100);
const COL_STATUS_BG: Color32 = Color32::from_rgb(18, 18, 24);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusTab {
    All,
    InProgress,
    Pending,
    Done,
    Failed,
}

/// Row snapshot copied under the lock, rendered lock-free.
struct RowSnap {
    rel: String,
    container: ContainerType,
    file_size: i64,
    has_thumb: bool,
    has_cover_embed: bool,
    has_tag: bool,
    processed: bool,
    failed: bool,
    ts_fixed: bool,
    remuxed: bool,
    error_msg: String,
    video_idx: usize,
}

impl RowSnap {
    fn thumb_key(&self) -> i32 {
        if self.has_cover_embed {
            2
        } else if self.has_thumb {
            1
        } else {
            0
        }
    }
    fn status_key(&self) -> i32 {
        if self.failed {
            0
        } else if self.processed || self.has_tag {
            1
        } else {
            2
        }
    }
}

pub struct GuiApp {
    engine: Arc<Engine>,
    root_dir: String,
    hide_finished: bool,
    show_log: bool,
    show_settings: bool,
    auto_scroll: bool,
    log_filter: String,
    log_level: i32,
    tab: StatusTab,
    /// (column, ascending); None = scan order.
    sort: Option<(usize, bool)>,
    eta: EtaTracker,
    eta_text: String,
    last_frame: Instant,
    was_working: bool,
    /// Minimize button → notification area.
    tray: Option<sm_tray::TrayWindow>,
}

fn setup_style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = Color32::from_rgb(15, 15, 20);
    v.window_fill = Color32::from_rgb(20, 20, 26);
    v.extreme_bg_color = Color32::from_rgb(36, 36, 41);
    v.faint_bg_color = Color32::from_rgb(22, 22, 28);
    v.override_text_color = Some(COL_TEXT);
    v.selection.bg_fill = Color32::from_rgb(56, 89, 153);
    v.widgets.inactive.bg_fill = Color32::from_rgb(46, 46, 56);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(46, 46, 56);
    v.widgets.hovered.bg_fill = COL_ACCENT;
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(70, 110, 200);
    v.widgets.active.bg_fill = Color32::from_rgb(115, 166, 255);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(115, 166, 255);
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = egui::vec2(8.0, 6.0);
        s.spacing.button_padding = egui::vec2(8.0, 4.0);
    });

    // Segoe UI like the original (falls back to egui's default font).
    #[cfg(windows)]
    {
        let windir = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".into());
        if let Ok(bytes) = std::fs::read(Path::new(&windir).join("Fonts").join("segoeui.ttf")) {
            let mut fonts = egui::FontDefinitions::default();
            fonts
                .font_data
                .insert("segoeui".into(), Arc::new(egui::FontData::from_owned(bytes)));
            if let Some(f) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                f.insert(0, "segoeui".into());
            }
            ctx.set_fonts(fonts);
        }
    }
}

fn badge(ui: &mut egui::Ui, text: &str, col: Color32) {
    egui::Frame::new()
        .fill(col)
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::symmetric(6, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(Color32::WHITE).small());
        });
}

fn open_folder(folder: &Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer").arg(folder).spawn();
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(folder).spawn();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(folder).spawn();
}

fn action_color(action: &str) -> Color32 {
    match action {
        "Remuxing" | "Fixing TS" => COL_YELLOW,
        "Generating" => COL_ACCENT,
        "Embedding" | "Fix Meta" | "Done" | "Tagging" => COL_GREEN,
        "VR Meta" => COL_PURPLE,
        "Probing" | "Checking" | "Starting" => COL_DIM,
        _ => COL_TEXT,
    }
}

fn mm_ss(secs: i64) -> String {
    if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

impl GuiApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        engine: Arc<Engine>,
        cfg: &Config,
        auto_scan: bool,
    ) -> Self {
        setup_style(&cc.egui_ctx);
        engine.add_log("[INFO] ThumbnailTool ready — set root directory and click Scan");
        let app = Self {
            engine,
            root_dir: cfg.root_dir.clone(),
            hide_finished: cfg.hide_finished,
            show_log: cfg.show_log,
            show_settings: false,
            auto_scroll: true,
            log_filter: String::new(),
            log_level: 0,
            tab: StatusTab::All,
            sort: None,
            eta: EtaTracker::default(),
            eta_text: String::new(),
            last_frame: Instant::now(),
            was_working: false,
            tray: None,
        };
        if auto_scan {
            app.engine.start_scan(&app.root_dir);
        }
        app
    }

    /// Minimize to the notification area (`icon`: the window icon).
    pub fn with_tray(mut self, ctx: &egui::Context, icon: &egui::IconData) -> Self {
        self.tray = Some(sm_tray::TrayWindow::new(ctx, "ThumbnailTool", icon));
        self
    }

    fn current_config(&self) -> Config {
        let s = &self.engine.settings;
        Config {
            root_dir: self.root_dir.clone(),
            thumbnail_width: s.thumbnail_width.load(SeqCst),
            thumbnail_columns: s.thumbnail_columns.load(SeqCst),
            thumbnail_rows: s.thumbnail_rows.load(SeqCst),
            thread_count: s.thread_count.load(SeqCst),
            embed_in_video: s.embed_in_video.load(SeqCst),
            hide_finished: self.hide_finished,
            show_log: self.show_log,
        }
    }

    fn save_config(&self) {
        let path = Config::path();
        match self.current_config().save_to(&path) {
            Ok(()) => self
                .engine
                .add_log(format!("[INFO] Settings saved to {}", path.display())),
            Err(e) => self
                .engine
                .add_log(format!("[ERROR] Failed to save config: {e}")),
        }
    }

    fn load_config(&mut self) {
        let path = Config::path();
        let mut cfg = self.current_config();
        match cfg.load_from(&path) {
            Ok(true) => {
                let s = &self.engine.settings;
                self.root_dir = cfg.root_dir.clone();
                s.thumbnail_width.store(cfg.thumbnail_width, SeqCst);
                s.thumbnail_columns.store(cfg.thumbnail_columns, SeqCst);
                s.thumbnail_rows.store(cfg.thumbnail_rows, SeqCst);
                s.embed_in_video.store(cfg.embed_in_video, SeqCst);
                self.engine.set_thread_count(cfg.thread_count);
                self.hide_finished = cfg.hide_finished;
                self.show_log = cfg.show_log;
                self.engine
                    .add_log(format!("[INFO] Loaded settings from {}", path.display()));
            }
            Ok(false) => {}
            Err(e) => self
                .engine
                .add_log(format!("[WARNING] Failed to load config: {e}")),
        }
    }

    // ── Toolbar ─────────────────────────────────────────────────────

    fn render_toolbar(&mut self, ui: &mut egui::Ui) {
        let e = Arc::clone(&self.engine);
        let scanning = e.scanning.load(SeqCst);
        let working = e.working.load(SeqCst);
        let total_w = ui.available_width();

        ui.horizontal(|ui| {
            ui.add_enabled(
                !scanning && !working,
                egui::TextEdit::singleline(&mut self.root_dir)
                    .hint_text("Root directory (e.g. F:\\StripChat)")
                    .desired_width(total_w * 0.40),
            );
            if ui
                .add_enabled(!scanning, egui::Button::new("Scan").min_size(egui::vec2(80.0, 0.0)))
                .clicked()
            {
                e.start_scan(&self.root_dir);
            }
            if ui
                .add_enabled(
                    !working && !scanning,
                    egui::Button::new("Generate").min_size(egui::vec2(90.0, 0.0)),
                )
                .clicked()
            {
                self.eta = EtaTracker::default();
                e.start_generation();
            }
            // Regen All — forces regeneration of ALL thumbnails
            if ui
                .add_enabled(
                    !working && !scanning,
                    egui::Button::new("Regen All")
                        .fill(Color32::from_rgb(128, 77, 26))
                        .min_size(egui::vec2(90.0, 0.0)),
                )
                .on_hover_text("Regenerate thumbnails for ALL files (ignores existing)")
                .clicked()
            {
                e.queue_all_for_regen();
                self.eta = EtaTracker::default();
                e.start_generation();
            }

            if scanning {
                ui.colored_label(
                    COL_YELLOW,
                    format!("Scanning... {} files found", e.scan_progress.load(SeqCst)),
                );
            }

            if working {
                let done = e.processed_count.load(SeqCst);
                let total = e.total_to_process.load(SeqCst);
                let frac = if total > 0 { done as f32 / total as f32 } else { 0.0 };
                ui.add(egui::ProgressBar::new(frac).desired_width(100.0));
                ui.colored_label(COL_YELLOW, format!("{done}/{total}"));
                ui.colored_label(COL_DIM, &self.eta_text);
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add(egui::Button::new("Settings").min_size(egui::vec2(90.0, 0.0)))
                    .clicked()
                {
                    self.show_settings = !self.show_settings;
                }
                ui.checkbox(&mut self.hide_finished, "Hide Done");
                if working
                    && ui
                        .add(
                            egui::Button::new(RichText::new("STOP").strong())
                                .fill(Color32::from_rgb(178, 38, 38))
                                .min_size(egui::vec2(70.0, 0.0)),
                        )
                        .clicked()
                {
                    e.cancel_work.store(true, SeqCst);
                }
            });
        });
    }

    fn update_eta(&mut self) {
        let e = &self.engine;
        let now = Instant::now();
        let dt = now.duration_since(self.last_frame).as_secs_f64();
        self.last_frame = now;
        let working = e.working.load(SeqCst);
        if working && !self.was_working {
            self.eta = EtaTracker::default();
        }
        self.was_working = working;
        if !working {
            self.eta_text.clear();
            return;
        }
        let done = e.bytes_processed.load(SeqCst);
        let total = e.total_bytes.load(SeqCst);
        let elapsed = e.start_time.lock().elapsed().as_secs_f64();
        self.eta_text = match self.eta.update(done, total, dt, elapsed) {
            Some(secs) => format!(
                "ETA {}  ({}/{})",
                format_eta(secs),
                format_size(done),
                format_size(total)
            ),
            None => "ETA ...".to_string(),
        };
    }

    // ── Processing stats ────────────────────────────────────────────

    fn render_stats(&self, ui: &mut egui::Ui) {
        let e = &self.engine;
        let s = &e.settings;
        let embed = s.embed_in_video.load(SeqCst);
        let sep = |ui: &mut egui::Ui| {
            ui.colored_label(COL_DIM, "|");
        };
        ui.horizontal(|ui| {
            ui.colored_label(COL_ACCENT, "PROCESSING");
            sep(ui);
            ui.label(format!("{} threads", e.active_workers.load(SeqCst)));
            sep(ui);
            ui.label(format!(
                "{}x{} @ {}px",
                s.thumbnail_columns.load(SeqCst),
                s.thumbnail_rows.load(SeqCst),
                s.thumbnail_width.load(SeqCst)
            ));
            sep(ui);
            ui.colored_label(
                if embed { COL_GREEN } else { COL_DIM },
                format!("Embed: {}", if embed { "ON" } else { "OFF" }),
            );
            let cur = e.current_file.lock().clone();
            if !cur.is_empty() {
                ui.add_space(12.0);
                ui.colored_label(COL_YELLOW, ">>>");
                ui.add(egui::Label::new(cur).truncate());
            }
        });
        ui.horizontal(|ui| {
            ui.label(format!(
                "Progress: {}/{}",
                e.processed_count.load(SeqCst),
                e.total_to_process.load(SeqCst)
            ));
            ui.add_space(8.0);
            let stat = |ui: &mut egui::Ui, label: &str, n: i32, col: Color32| {
                if n > 0 {
                    ui.colored_label(col, format!("{label}: {n}"));
                }
            };
            stat(ui, "Remuxed", e.remuxed_count.load(SeqCst), COL_GREEN);
            stat(ui, "Thumbs", e.generated.load(SeqCst), COL_GREEN);
            stat(ui, "Embedded", e.embedded_count.load(SeqCst), COL_GREEN);
            stat(ui, "VR", e.vr_count.load(SeqCst), COL_ACCENT);
            stat(ui, "Errors", e.errors.load(SeqCst), COL_RED);
        });
    }

    // ── Table ───────────────────────────────────────────────────────

    fn render_table(&mut self, ui: &mut egui::Ui) {
        let e = Arc::clone(&self.engine);
        let has_data = !e.videos.lock().is_empty();
        if !has_data {
            ui.add_space(30.0);
            ui.horizontal(|ui| {
                ui.add_space(20.0);
                if e.scanning.load(SeqCst) {
                    ui.colored_label(COL_YELLOW, "Scanning for videos...");
                } else if e.scanned.load(SeqCst) {
                    ui.colored_label(COL_DIM, "No videos found in the scanned directory.");
                } else {
                    ui.colored_label(
                        COL_DIM,
                        "Enter a root directory and click Scan to discover videos.",
                    );
                }
            });
            return;
        }

        // Status tabs with counts
        let (mut n_all, mut n_pending, mut n_done, mut n_failed) = (0, 0, 0, 0);
        for v in e.videos.lock().iter() {
            n_all += 1;
            match v.status() {
                Status::Failed => n_failed += 1,
                Status::Done => n_done += 1,
                Status::Pending => n_pending += 1,
            }
        }
        let n_progress = e.active_workers.load(SeqCst).max(0);
        ui.horizontal(|ui| {
            for (tab, label) in [
                (StatusTab::All, format!("All ({n_all})")),
                (StatusTab::InProgress, format!("In Progress ({n_progress})")),
                (StatusTab::Pending, format!("Pending ({n_pending})")),
                (StatusTab::Done, format!("Done ({n_done})")),
                (StatusTab::Failed, format!("Failed ({n_failed})")),
            ] {
                if ui.selectable_label(self.tab == tab, label).clicked() {
                    self.tab = tab;
                }
            }
        });
        ui.separator();

        if self.tab == StatusTab::InProgress {
            self.render_in_progress(ui);
            return;
        }

        // Snapshot under lock — copy so rendering is lock-free
        let mut rows: Vec<RowSnap> = Vec::new();
        let total_vids;
        {
            let videos = e.videos.lock();
            total_vids = videos.len();
            rows.reserve(videos.len());
            for (vi, v) in videos.iter().enumerate() {
                let st = v.status();
                let keep = match self.tab {
                    StatusTab::Pending => st == Status::Pending,
                    StatusTab::Done => st == Status::Done,
                    StatusTab::Failed => st == Status::Failed,
                    _ => !(self.hide_finished && st == Status::Done),
                };
                if !keep {
                    continue;
                }
                rows.push(RowSnap {
                    rel: v.rel_display.clone(),
                    container: v.container,
                    file_size: v.file_size,
                    has_thumb: v.has_thumb,
                    has_cover_embed: v.has_cover_embed,
                    has_tag: v.has_tag,
                    processed: v.processed,
                    failed: v.failed,
                    ts_fixed: v.ts_fixed,
                    remuxed: v.remuxed,
                    error_msg: v.error_msg.clone(),
                    video_idx: vi,
                });
            }
        }
        if self.hide_finished && self.tab == StatusTab::All {
            let hidden = total_vids.saturating_sub(rows.len());
            if hidden > 0 {
                ui.colored_label(COL_DIM, format!("({hidden} finished files hidden)"));
            }
        }

        if let Some((col, asc)) = self.sort {
            rows.sort_by(|a, b| {
                let ord = match col {
                    0 => a.rel.cmp(&b.rel),
                    1 => a.file_size.cmp(&b.file_size),
                    2 => a.container.cmp(&b.container),
                    3 => a.thumb_key().cmp(&b.thumb_key()),
                    _ => a.status_key().cmp(&b.status_key()),
                };
                if asc {
                    ord
                } else {
                    ord.reverse()
                }
            });
        }

        // Column widths: File stretches, the rest are fixed
        const W_SIZE: f32 = 90.0;
        const W_CONT: f32 = 90.0;
        const W_THUMB: f32 = 100.0;
        const W_STATUS: f32 = 300.0;
        let spacing = ui.spacing().item_spacing.x;
        let w_file =
            (ui.available_width() - W_SIZE - W_CONT - W_THUMB - W_STATUS - spacing * 4.0 - 16.0)
                .max(120.0);
        let widths = [w_file, W_SIZE, W_CONT, W_THUMB, W_STATUS];
        let row_h = ui.text_style_height(&egui::TextStyle::Body) + 6.0;

        // Header (click to sort: ascending -> descending -> scan order)
        ui.horizontal(|ui| {
            for (i, title) in ["File", "Size", "Container", "Thumbnail", "Status"]
                .iter()
                .enumerate()
            {
                let arrow = match self.sort {
                    Some((c, true)) if c == i => " ^",
                    Some((c, false)) if c == i => " v",
                    _ => "",
                };
                let resp = ui.add_sized(
                    [widths[i], row_h],
                    egui::Button::new(RichText::new(format!("{title}{arrow}")).strong())
                        .fill(Color32::from_rgb(30, 30, 36)),
                );
                if resp.clicked() {
                    self.sort = match self.sort {
                        Some((c, true)) if c == i => Some((i, false)),
                        Some((c, false)) if c == i => None,
                        // Size/Container/Thumbnail/Status prefer descending first
                        _ => Some((i, i == 0)),
                    };
                }
            }
        });

        let mut regen: Option<(usize, String)> = None;
        egui::ScrollArea::vertical()
            .id_salt("videos")
            .auto_shrink([false, false])
            .show_rows(ui, row_h, rows.len(), |ui, range| {
                for i in range {
                    let r = &rows[i];
                    let cell = |ui: &mut egui::Ui, w: f32, add: &mut dyn FnMut(&mut egui::Ui)| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(w, row_h),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.set_min_size(egui::vec2(w, row_h));
                                ui.set_max_width(w);
                                add(ui);
                            },
                        );
                    };
                    ui.horizontal(|ui| {
                        if i % 2 == 1 {
                            let rect = egui::Rect::from_min_size(
                                ui.cursor().min,
                                egui::vec2(ui.available_width(), row_h),
                            );
                            ui.painter()
                                .rect_filled(rect, 0.0, Color32::from_rgba_unmultiplied(20, 20, 26, 100));
                        }
                        // File column — right-click for the context menu
                        cell(ui, widths[0], &mut |ui| {
                            let resp = ui.add(
                                egui::Label::new(&r.rel)
                                    .truncate()
                                    .sense(egui::Sense::click()),
                            );
                            resp.context_menu(|ui| {
                                ui.colored_label(COL_DIM, &r.rel);
                                ui.separator();
                                if ui.button("Regenerate Thumbnail").clicked() {
                                    regen = Some((r.video_idx, r.rel.clone()));
                                    ui.close();
                                }
                                if ui.button("Copy Path").clicked() {
                                    let p = e
                                        .videos
                                        .lock()
                                        .get(r.video_idx)
                                        .map(|v| v.video_path.to_string_lossy().into_owned());
                                    if let Some(p) = p {
                                        ui.ctx().copy_text(p);
                                    }
                                    ui.close();
                                }
                                if ui.button("Open Folder").clicked() {
                                    let folder = e
                                        .videos
                                        .lock()
                                        .get(r.video_idx)
                                        .and_then(|v| v.video_path.parent().map(|p| p.to_path_buf()));
                                    if let Some(f) = folder {
                                        open_folder(&f);
                                    }
                                    ui.close();
                                }
                            });
                        });
                        cell(ui, widths[1], &mut |ui| {
                            ui.label(format_size(r.file_size));
                        });
                        cell(ui, widths[2], &mut |ui| match r.container {
                            ContainerType::RealMkv => badge(ui, "MKV", COL_BADGE_OK),
                            ContainerType::FakeMkv => badge(ui, "Fake MKV", COL_BADGE_PEND),
                            ContainerType::Other => badge(ui, "Other", COL_BADGE_SKIP),
                        });
                        cell(ui, widths[3], &mut |ui| {
                            if r.has_cover_embed {
                                badge(ui, "Embedded", COL_BADGE_OK);
                            } else if r.has_thumb {
                                badge(ui, "Yes", COL_BADGE_OK);
                            } else {
                                badge(ui, "No", COL_BADGE_SKIP);
                            }
                        });
                        cell(ui, widths[4], &mut |ui| {
                            if r.failed {
                                badge(ui, "Failed", COL_BADGE_ERR);
                                if !r.error_msg.is_empty() {
                                    ui.colored_label(COL_DIM, &r.error_msg);
                                }
                            } else if r.processed || r.has_tag {
                                badge(ui, "Done", COL_BADGE_OK);
                                if r.has_tag {
                                    badge(ui, "Tagged", Color32::from_rgb(60, 160, 160));
                                }
                                if r.remuxed {
                                    badge(ui, "Remuxed", Color32::from_rgb(100, 60, 200));
                                }
                                if r.ts_fixed {
                                    badge(ui, "TS Fixed", Color32::from_rgb(60, 130, 200));
                                }
                            } else {
                                badge(ui, "Pending", COL_BADGE_PEND);
                            }
                        });
                    });
                }
            });

        if let Some((idx, rel)) = regen {
            if let Some(v) = e.videos.lock().get_mut(idx) {
                v.regen_queued = true;
                v.processed = false;
                v.failed = false;
                v.error_msg.clear();
            }
            e.add_log(format!("[INFO] Queued for regeneration: {rel}"));
        }
    }

    fn render_in_progress(&self, ui: &mut egui::Ui) {
        let e = &self.engine;
        let n = (e.settings.thread_count.load(SeqCst).max(0) as usize).min(MAX_THREADS);
        let dim = |ui: &mut egui::Ui| {
            ui.colored_label(COL_DIM, "-");
        };
        egui::ScrollArea::both()
            .id_salt("inprogress")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("in_progress_grid")
                    .striped(true)
                    .num_columns(9)
                    .spacing([16.0, 6.0])
                    .show(ui, |ui| {
                        for h in [
                            "#", "Action", "Detail", "Size", "Written", "Speed", "ETA", "Elapsed",
                            "File",
                        ] {
                            ui.label(RichText::new(h).strong());
                        }
                        ui.end_row();

                        for t in 0..n {
                            let s = e.thread_progress[t].snapshot();
                            // I/O speed and ETA
                            let mut speed = 0.0;
                            let mut eta = 0.0;
                            if s.elapsed > 0.5 && s.bytes_processed > 0 {
                                speed = s.bytes_processed as f64 / 1_048_576.0 / s.elapsed;
                                if s.file_size > s.bytes_processed && speed > 0.01 {
                                    eta = (s.file_size - s.bytes_processed) as f64
                                        / 1_048_576.0
                                        / speed;
                                }
                            }

                            ui.colored_label(
                                if s.active { COL_GREEN } else { COL_DIM },
                                format!("{}", t + 1),
                            );
                            if s.active && !s.action.is_empty() {
                                ui.colored_label(action_color(&s.action), &s.action);
                            } else {
                                ui.colored_label(COL_DIM, "Idle");
                            }
                            if s.active && !s.sub_action.is_empty() {
                                ui.label(&s.sub_action);
                            } else {
                                dim(ui);
                            }
                            if s.active && s.file_size > 0 {
                                ui.label(format_size(s.file_size));
                            } else {
                                dim(ui);
                            }
                            if s.active && s.bytes_processed > 0 {
                                if s.file_size > 0 {
                                    let pct = (s.bytes_processed as f64 * 100.0
                                        / s.file_size as f64)
                                        as i64;
                                    ui.label(format!(
                                        "{} ({pct}%)",
                                        format_size(s.bytes_processed)
                                    ));
                                } else {
                                    ui.label(format_size(s.bytes_processed));
                                }
                            } else {
                                dim(ui);
                            }
                            if s.active && speed > 0.01 {
                                if speed >= 100.0 {
                                    ui.colored_label(COL_GREEN, format!("{speed:.0} MB/s"));
                                } else if speed >= 10.0 {
                                    ui.label(format!("{speed:.1} MB/s"));
                                } else {
                                    ui.colored_label(COL_YELLOW, format!("{speed:.2} MB/s"));
                                }
                            } else {
                                dim(ui);
                            }
                            if s.active && eta > 0.5 {
                                ui.label(mm_ss(eta as i64));
                            } else {
                                dim(ui);
                            }
                            if s.active && s.elapsed > 0.0 {
                                ui.label(mm_ss(s.elapsed as i64));
                            } else {
                                dim(ui);
                            }
                            if s.active && !s.file_path.is_empty() {
                                // Relative path from the root dir (same as other tabs)
                                let p = Path::new(&s.file_path);
                                let display = p
                                    .strip_prefix(&self.root_dir)
                                    .map(|r| r.to_string_lossy().into_owned())
                                    .unwrap_or_else(|_| {
                                        p.file_name()
                                            .map(|f| f.to_string_lossy().into_owned())
                                            .unwrap_or_default()
                                    });
                                ui.label(display).on_hover_text(&s.file_path);
                            } else {
                                ui.colored_label(COL_DIM, "Waiting for work...");
                            }
                            ui.end_row();
                        }
                    });
            });
    }

    // ── Log panel ───────────────────────────────────────────────────

    fn render_log(&mut self, ui: &mut egui::Ui) {
        let e = Arc::clone(&self.engine);
        let filter = self.log_filter.to_lowercase();
        ui.horizontal(|ui| {
            for (label, level) in [("All", 0), ("Info", 1), ("Warn", 2), ("Err", 3)] {
                if ui
                    .selectable_label(self.log_level == level, label)
                    .clicked()
                {
                    self.log_level = level;
                }
            }
            ui.add(
                egui::TextEdit::singleline(&mut self.log_filter)
                    .hint_text("Filter logs...")
                    .desired_width(240.0),
            );
            if ui.small_button("Copy").clicked() {
                let text = e.with_log(|log| {
                    let mut all = String::new();
                    for line in log
                        .iter()
                        .filter(|l| log_line_visible(l, self.log_level, &filter))
                    {
                        all.push_str(line);
                        all.push('\n');
                    }
                    all
                });
                if !text.is_empty() {
                    ui.ctx().copy_text(text);
                }
            }
            if ui.small_button("Clear").clicked() {
                e.clear_log();
            }
            ui.checkbox(&mut self.auto_scroll, "Auto-scroll");
        });

        // Filtered snapshot, rendered virtualised
        let lines: Vec<String> = e.with_log(|log| {
            log.iter()
                .filter(|l| log_line_visible(l, self.log_level, &filter))
                .cloned()
                .collect()
        });
        let row_h = ui.text_style_height(&egui::TextStyle::Body);
        egui::ScrollArea::vertical()
            .id_salt("log")
            .auto_shrink([false, false])
            .stick_to_bottom(self.auto_scroll)
            .show_rows(ui, row_h, lines.len(), |ui, range| {
                for line in &lines[range] {
                    let col = if line.contains("[ERROR]") {
                        COL_RED
                    } else if line.contains("[WARNING]") {
                        COL_YELLOW
                    } else if line.contains("[OK]") {
                        COL_GREEN
                    } else if line.contains("[INFO]") {
                        COL_DIM
                    } else {
                        COL_TEXT
                    };
                    let resp = ui.add(
                        egui::Label::new(RichText::new(line).color(col))
                            .truncate()
                            .sense(egui::Sense::click()),
                    );
                    // Right-click copies the individual line
                    if resp.secondary_clicked() {
                        ui.ctx().copy_text(line.clone());
                    }
                    resp.on_hover_text(line);
                }
            });
    }

    // ── Status bar ──────────────────────────────────────────────────

    fn render_status_bar(&mut self, ui: &mut egui::Ui) {
        let e = &self.engine;
        ui.horizontal(|ui| {
            if e.scanning.load(SeqCst) {
                ui.colored_label(
                    COL_YELLOW,
                    format!("Scanning... {} files found", e.scan_progress.load(SeqCst)),
                );
            } else if e.scanned.load(SeqCst) {
                let total: i64 = e.videos.lock().iter().map(|v| v.file_size).sum();
                let gen = e.generated.load(SeqCst);
                ui.colored_label(
                    COL_DIM,
                    format!(
                        "Videos: {} ({})",
                        e.total_videos.load(SeqCst),
                        format_size(total)
                    ),
                );
                ui.colored_label(
                    COL_GREEN,
                    format!("Thumbs: {}", e.with_thumb.load(SeqCst) + gen),
                );
                ui.colored_label(
                    COL_YELLOW,
                    format!("Missing: {}", (e.without_thumb.load(SeqCst) - gen).max(0)),
                );
                let errs = e.errors.load(SeqCst);
                if errs > 0 {
                    ui.colored_label(COL_RED, format!("Errors: {errs}"));
                }
            } else {
                ui.colored_label(COL_DIM, "Ready — scan a directory to begin");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .small_button(if self.show_log { "Hide Log" } else { "Show Log" })
                    .clicked()
                {
                    self.show_log = !self.show_log;
                }
            });
        });
    }

    // ── Settings window ─────────────────────────────────────────────

    fn render_settings(&mut self, ctx: &egui::Context) {
        let e = Arc::clone(&self.engine);
        let s = &e.settings;
        let mut open = self.show_settings;
        let mut close_clicked = false;
        let mut do_save = false;
        let mut do_reload = false;

        egui::Window::new("Thumbnail Settings")
            .open(&mut open)
            .collapsible(false)
            .default_size([460.0, 560.0])
            .show(ctx, |ui| {
                let section = |ui: &mut egui::Ui, title: &str| {
                    ui.add_space(6.0);
                    ui.label(RichText::new(title).color(COL_ACCENT).strong());
                    ui.separator();
                };
                ui.spacing_mut().slider_width = 300.0;

                section(ui, "Thumbnail Grid");
                let mut width = s.thumbnail_width.load(SeqCst);
                ui.label("Image Width (px)");
                if ui
                    .add(egui::Slider::new(&mut width, 1280..=7680).suffix(" px"))
                    .changed()
                {
                    s.thumbnail_width.store(width, SeqCst);
                }
                let mut cols = s.thumbnail_columns.load(SeqCst);
                ui.label("Grid Columns");
                if ui.add(egui::Slider::new(&mut cols, 2..=8)).changed() {
                    s.thumbnail_columns.store(cols, SeqCst);
                }
                let mut rows = s.thumbnail_rows.load(SeqCst);
                ui.label("Grid Rows");
                if ui.add(egui::Slider::new(&mut rows, 2..=12)).changed() {
                    s.thumbnail_rows.store(rows, SeqCst);
                }

                section(ui, "Processing");
                let mut threads = s.thread_count.load(SeqCst);
                ui.label("Worker Threads");
                if ui
                    .add(egui::Slider::new(&mut threads, 1..=MAX_THREADS as i32))
                    .changed()
                {
                    // Increase: spawn immediately; decrease: finish current file
                    e.set_thread_count(threads);
                }
                if e.working.load(SeqCst) {
                    ui.colored_label(COL_GREEN, "Thread changes apply IMMEDIATELY!");
                    ui.colored_label(COL_DIM, "Increase: new workers spawn instantly");
                    ui.colored_label(COL_DIM, "Decrease: workers finish current file then exit");
                }
                let mut embed = s.embed_in_video.load(SeqCst);
                if ui
                    .checkbox(&mut embed, "Embed thumbnail in MKV (native)")
                    .changed()
                {
                    s.embed_in_video.store(embed, SeqCst);
                }

                section(ui, "Shell Integration");
                if cfg!(windows) {
                    ui.horizontal(|ui| {
                        if shell::is_installed() {
                            ui.colored_label(COL_GREEN, "Context menu: Installed");
                            if ui.button("Uninstall").clicked() {
                                match shell::uninstall() {
                                    Ok(()) => e.add_log("[INFO] Context menu uninstalled"),
                                    Err(err) => e.add_log(format!(
                                        "[ERROR] Context menu uninstall failed: {err}"
                                    )),
                                }
                            }
                        } else {
                            ui.colored_label(COL_DIM, "Context menu: Not installed");
                            if ui.button("Install").clicked() {
                                match shell::install() {
                                    Ok(()) => e.add_log("[INFO] Context menu installed"),
                                    Err(err) => e.add_log(format!(
                                        "[ERROR] Context menu install failed: {err}"
                                    )),
                                }
                            }
                        }
                    });
                } else {
                    ui.colored_label(COL_DIM, "Shell integration is Windows-only");
                }

                section(ui, "Configuration");
                ui.horizontal(|ui| {
                    if ui
                        .add(egui::Button::new("Save Settings").min_size(egui::vec2(140.0, 0.0)))
                        .clicked()
                    {
                        do_save = true;
                    }
                    if ui
                        .add(egui::Button::new("Reload Settings").min_size(egui::vec2(140.0, 0.0)))
                        .clicked()
                    {
                        do_reload = true;
                    }
                });

                section(ui, "Info");
                ui.colored_label(
                    COL_DIM,
                    format!("Output: {cols}x{rows} contact sheet per video"),
                );
                ui.colored_label(
                    COL_DIM,
                    format!("Width: {width} px (adaptive: scales up for high-res sources)"),
                );
                ui.colored_label(
                    COL_DIM,
                    "Quality: Lanczos scaling, black/duplicate frames skipped",
                );
                ui.add_space(6.0);
                if ui
                    .add(egui::Button::new("Close").min_size(egui::vec2(120.0, 0.0)))
                    .clicked()
                {
                    close_clicked = true;
                }
            });

        self.show_settings = open && !close_clicked;
        if do_save {
            self.save_config();
        }
        if do_reload {
            self.load_config();
        }
    }
}

impl eframe::App for GuiApp {
    /// Also runs while the window is hidden in the tray.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(t) = &mut self.tray {
            let busy = self.engine.working.load(SeqCst) || self.engine.scanning.load(SeqCst);
            t.logic(ctx, busy);
            if t.hidden() {
                ctx.request_repaint_after(Duration::from_millis(if busy { 250 } else { 1000 }));
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.update_eta();
        let busy = self.engine.working.load(SeqCst) || self.engine.scanning.load(SeqCst);
        // Background threads change state without input events.
        ui.ctx().request_repaint_after(Duration::from_millis(if busy {
            100
        } else {
            500
        }));

        let bar = |fill: Color32| {
            egui::Frame::new()
                .fill(fill)
                .inner_margin(egui::Margin::symmetric(12, 6))
        };

        egui::Panel::top("header")
            .frame(bar(Color32::from_rgb(13, 13, 18)))
            .show_separator_line(false)
            .show_inside(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new("ThumbnailTool").color(COL_ACCENT).strong());
                    ui.colored_label(COL_DIM, " — Batch Video Thumbnail Generator");
                });
            });

        egui::Panel::top("toolbar")
            .frame(bar(Color32::from_rgb(20, 20, 26)))
            .show_separator_line(false)
            .show_inside(ui, |ui| self.render_toolbar(ui));

        if self.engine.working.load(SeqCst) {
            egui::Panel::top("stats")
                .frame(bar(Color32::from_rgb(15, 20, 31)))
                .show_separator_line(false)
                .show_inside(ui, |ui| self.render_stats(ui));
        }

        egui::Panel::bottom("status")
            .frame(bar(COL_STATUS_BG))
            .show_separator_line(false)
            .show_inside(ui, |ui| self.render_status_bar(ui));

        if self.show_log {
            egui::Panel::bottom("log")
                .resizable(true)
                .default_size(260.0)
                .frame(
                    egui::Frame::new()
                        .fill(Color32::from_rgb(10, 10, 15))
                        .inner_margin(egui::Margin::symmetric(6, 4)),
                )
                .show_inside(ui, |ui| self.render_log(ui));
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(15, 15, 20))
                    .inner_margin(egui::Margin::symmetric(6, 4)),
            )
            .show_inside(ui, |ui| self.render_table(ui));

        if self.show_settings {
            let ctx = ui.ctx().clone();
            self.render_settings(&ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.engine.shutdown();
    }
}
