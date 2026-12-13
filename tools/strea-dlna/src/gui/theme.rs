//! Dark theme, palette and small painted widgets. The palette, spacing and
//! chips are the same as the main StreaMonitor GUI (`sm-gui/src/theme.rs`) so
//! the two apps look like one product.

use std::sync::Arc;

use eframe::egui::{self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Response, Sense, Stroke, TextStyle, Ui, Vec2};

pub const BG: Color32 = Color32::from_rgb(0x0f, 0x11, 0x15);
pub const PANEL: Color32 = Color32::from_rgb(0x15, 0x18, 0x1e);
pub const SURFACE: Color32 = Color32::from_rgb(0x1c, 0x20, 0x28);
pub const SURFACE_HI: Color32 = Color32::from_rgb(0x26, 0x2b, 0x36);
pub const BORDER: Color32 = Color32::from_rgb(0x2c, 0x32, 0x3e);
pub const TEXT: Color32 = Color32::from_rgb(0xe4, 0xe7, 0xec);
pub const TEXT_DIM: Color32 = Color32::from_rgb(0x8b, 0x93, 0xa1);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(0x5b, 0x63, 0x70);
pub const ACCENT: Color32 = Color32::from_rgb(0x5b, 0x8d, 0xef);
pub const GREEN: Color32 = Color32::from_rgb(0x3f, 0xc9, 0x7a);
pub const RED: Color32 = Color32::from_rgb(0xef, 0x5b, 0x5b);
pub const ORANGE: Color32 = Color32::from_rgb(0xf0, 0x9a, 0x3e);
pub const YELLOW: Color32 = Color32::from_rgb(0xe6, 0xc6, 0x4a);
pub const PURPLE: Color32 = Color32::from_rgb(0xa9, 0x7b, 0xf0);
pub const GREY:Color32 = Color32::from_rgb(0x6a, 0x72, 0x80);

pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);

    let mut style = (*ctx.global_style()).clone();
    style.spacing.item_spacing = Vec2::new(8.0, 6.0);
    style.spacing.button_padding = Vec2::new(10.0, 5.0);
    style.spacing.menu_margin = Margin::same(8);
    style.spacing.window_margin = Margin::same(14);
    style.spacing.interact_size.y = 26.0;
    style.spacing.scroll.bar_width = 9.0;
    style.spacing.scroll.floating = false;
    style.text_styles = [
        (TextStyle::Small, FontId::new(11.5, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(13.5, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(13.5, FontFamily::Proportional)),
        (TextStyle::Heading, FontId::new(18.0, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(12.5, FontFamily::Monospace)),
    ]
    .into();

    let v = &mut style.visuals;
    *v = egui::Visuals::dark();
    v.panel_fill = PANEL;
    v.window_fill = SURFACE;
    v.extreme_bg_color = BG;
    v.faint_bg_color = Color32::from_rgb(0x18, 0x1b, 0x22);
    v.code_bg_color = BG;
    v.window_stroke = Stroke::new(1.0_f32, BORDER);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.override_text_color = Some(TEXT);
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    v.popup_shadow.color = Color32::from_black_alpha(110);
    v.window_shadow.color = Color32::from_black_alpha(110);

    let r = CornerRadius::same(6);
    v.widgets.noninteractive.bg_fill = PANEL;
    v.widgets.noninteractive.weak_bg_fill = PANEL;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT_DIM);
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.inactive.bg_fill = SURFACE_HI;
    v.widgets.inactive.weak_bg_fill = SURFACE_HI;
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.bg_fill = Color32::from_rgb(0x32, 0x39, 0x47);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(0x32, 0x39, 0x47);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(0x46, 0x4f, 0x61));
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.hovered.corner_radius = r;
    v.widgets.hovered.expansion = 0.0;
    v.widgets.active.bg_fill = ACCENT.gamma_multiply(0.6);
    v.widgets.active.weak_bg_fill = ACCENT.gamma_multiply(0.6);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    v.widgets.active.corner_radius = r;
    v.widgets.active.expansion = 0.0;
    v.widgets.open.bg_fill = SURFACE_HI;
    v.widgets.open.weak_bg_fill = SURFACE_HI;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    v.widgets.open.corner_radius = r;
    v.striped = false;
    ctx.set_global_style(style);
}

/// Segoe UI gives the app a native Windows look; egui's bundled fonts stay
/// as fallback.
#[cfg_attr(not(windows), allow(unused_mut))]
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    #[cfg(windows)]
    {
        let dir = std::env::var_os("WINDIR").map(std::path::PathBuf::from).unwrap_or_else(|| "C:\\Windows".into());
        if let Ok(bytes) = std::fs::read(dir.join("Fonts").join("segoeui.ttf")) {
            fonts.font_data.insert("segoe".into(), Arc::new(FontData::from_owned(bytes)));
            fonts.families.entry(FontFamily::Proportional).or_default().insert(0, "segoe".into());
        }
        if let Ok(bytes) = std::fs::read(dir.join("Fonts").join("consola.ttf")) {
            fonts.font_data.insert("consolas".into(), Arc::new(FontData::from_owned(bytes)));
            fonts.families.entry(FontFamily::Monospace).or_default().insert(0, "consolas".into());
        }
    }
    ctx.set_fonts(fonts);
}

/// Rounded pill with a colored dot and label.
pub fn chip(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let font = FontId::new(11.5, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, color);
    let size = Vec2::new(galley.size().x + 24.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(10), color.gamma_multiply(0.16));
        p.circle_filled(rect.left_center() + Vec2::new(9.0, 0.0), 3.0, color);
        p.galley(egui::pos2(rect.left() + 17.0, rect.center().y - galley.size().y / 2.0), galley, color);
    }
    resp
}

/// Small flat tag (site names, counters).
pub fn tag(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let font = FontId::new(11.5, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, color);
    let size = Vec2::new(galley.size().x + 12.0, 18.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(4), color.gamma_multiply(0.14));
        p.galley(egui::pos2(rect.left() + 6.0, rect.center().y - galley.size().y / 2.0), galley, color);
    }
    resp
}

/// Toggleable filter pill.
pub fn filter_pill(ui: &mut Ui, label: &str, color: Color32, selected: bool) -> Response {
    let font = FontId::new(12.5, FontFamily::Proportional);
    let fg = if selected { Color32::WHITE } else { TEXT_DIM };
    let galley = ui.painter().layout_no_wrap(label.to_owned(), font, fg);
    let size = Vec2::new(galley.size().x + 30.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if selected {
            color.gamma_multiply(0.30)
        } else if resp.hovered() {
            SURFACE_HI
        } else {
            SURFACE
        };
        p.rect_filled(rect, CornerRadius::same(13), bg);
        if selected {
            p.rect_stroke(rect, CornerRadius::same(13), Stroke::new(1.0_f32, color), egui::StrokeKind::Inside);
        }
        p.circle_filled(rect.left_center() + Vec2::new(12.0, 0.0), 3.5, color);
        p.galley(egui::pos2(rect.left() + 21.0, rect.center().y - galley.size().y / 2.0), galley, fg);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn card() -> egui::Frame {
    egui::Frame::new().fill(SURFACE).corner_radius(CornerRadius::same(8)).inner_margin(Margin::same(14))
}

pub fn dim(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text).color(TEXT_DIM)
}

pub fn faint(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text).color(TEXT_FAINT).size(11.5)
}

/// Small upper-case caption above a value.
pub fn caption(ui: &mut Ui, text: &str) {
    ui.label(egui::RichText::new(text.to_uppercase()).color(TEXT_FAINT).size(10.5).strong());
}

/// Page title with a one-line explanation.
pub fn page_header(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.label(egui::RichText::new(title).size(22.0).strong());
    ui.label(dim(subtitle));
    ui.add_space(12.0);
}

/// Sidebar entry: icon-less, with an accent bar when selected and an optional
/// count badge.
pub fn nav_item(ui: &mut Ui, label: &str, selected: bool, badge: Option<(String, Color32)>) -> Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 34.0), Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        if selected {
            p.rect_filled(rect, CornerRadius::same(6), SURFACE_HI);
            p.rect_filled(egui::Rect::from_min_size(rect.left_top() + Vec2::new(0.0, 8.0), Vec2::new(3.0, rect.height() - 16.0)), CornerRadius::same(2), ACCENT);
        } else if resp.hovered() {
            p.rect_filled(rect, CornerRadius::same(6), SURFACE);
        }
        let fg = if selected { Color32::WHITE } else if resp.hovered() { TEXT } else { TEXT_DIM };
        p.text(rect.left_center() + Vec2::new(14.0, 0.0), egui::Align2::LEFT_CENTER, label, FontId::new(13.5, FontFamily::Proportional), fg);
        if let Some((text, color)) = badge {
            let g = p.layout_no_wrap(text, FontId::new(11.0, FontFamily::Proportional), color);
            let w = (g.size().x + 12.0).max(20.0);
            let b = egui::Rect::from_center_size(rect.right_center() - Vec2::new(10.0 + w / 2.0, 0.0), Vec2::new(w, 18.0));
            p.rect_filled(b, CornerRadius::same(9), color.gamma_multiply(0.18));
            p.galley(egui::pos2(b.center().x - g.size().x / 2.0, b.center().y - g.size().y / 2.0), g, color);
        }
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// iOS-style switch.
pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response {
    let (rect, mut resp) = ui.allocate_exact_size(Vec2::new(36.0, 20.0), Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    if ui.is_rect_visible(rect) {
        let t = ui.ctx().animate_bool(resp.id, *on);
        let p = ui.painter();
        let bg = egui::lerp(egui::Rgba::from(SURFACE_HI)..=egui::Rgba::from(GREEN.gamma_multiply(0.8)), t);
        p.rect_filled(rect, CornerRadius::same(10), bg);
        let x = egui::lerp(rect.left() + 10.0..=rect.right() - 10.0, t);
        p.circle_filled(egui::pos2(x, rect.center().y), 7.0, Color32::WHITE);
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Thin rounded progress bar.
pub fn progress(ui: &mut Ui, fraction: f32, color: Color32, width: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 6.0), Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(3), BG);
        let f = fraction.clamp(0.0, 1.0);
        if f > 0.0 {
            let mut fill = rect;
            fill.set_width((rect.width() * f).max(6.0));
            p.rect_filled(fill, CornerRadius::same(3), color);
        }
    }
}

/// Samples a full-width sparkline holds (one per second: two minutes).
const SPARK_SAMPLES: usize = 120;

/// Top of the sparkline's value axis. A stream starts with one burst that
/// fills the player's buffer; scaling to that peak would flatten everything
/// after it, so the axis follows the typical level (90th percentile) and the
/// rare peak is clipped at the top edge.
pub fn spark_scale(history: &[f32]) -> f32 {
    let mut sorted: Vec<f32> = history.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let max = sorted.last().copied().unwrap_or(0.0);
    let p90 = sorted.get(sorted.len().saturating_sub(1) * 9 / 10).copied().unwrap_or(0.0);
    (p90 * 1.5).min(max).max(max * 0.2).max(1.0)
}

/// Throughput history as a filled line chart.
pub fn sparkline(ui: &mut Ui, history: &[f32], color: Color32, size: Vec2) {
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    if !ui.is_rect_visible(rect) {
        return;
    }
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(4), BG);
    if history.len() < 2 {
        return;
    }
    let max = spark_scale(history);
    let n = history.len();
    let inner = rect.shrink2(Vec2::new(2.0, 3.0));
    // the newest sample sits at the right edge; a young stream fills in from
    // the right instead of being stretched over the whole width
    let step = inner.width() / (SPARK_SAMPLES.max(n) - 1) as f32;
    let pts: Vec<egui::Pos2> = history
        .iter()
        .enumerate()
        .map(|(i, v)| egui::pos2(inner.right() - step * (n - 1 - i) as f32, inner.bottom() - inner.height() * (v / max).min(1.0)))
        .collect();
    // fill under the curve, one quad per segment (always convex)
    let fill = color.gamma_multiply(0.18);
    for w in pts.windows(2) {
        p.add(egui::Shape::convex_polygon(vec![w[0], w[1], egui::pos2(w[1].x, inner.bottom()), egui::pos2(w[0].x, inner.bottom())], fill, Stroke::NONE));
    }
    p.add(egui::Shape::line(pts, Stroke::new(1.5_f32, color)));
}

/// 64x64 window icon painted in code: accent tile with a "play" triangle and
/// two broadcast arcs.
pub fn app_icon() -> egui::IconData {
    const N: usize = 64;
    let mut rgba = vec![0u8; N * N * 4];
    let put = |buf: &mut [u8], x: usize, y: usize, c: [u8; 3], a: f32| {
        let i = (y * N + x) * 4;
        let old_a = buf[i + 3] as f32 / 255.0;
        for k in 0..3 {
            buf[i + k] = (c[k] as f32 * a + buf[i + k] as f32 * (1.0 - a)) as u8;
        }
        buf[i + 3] = ((a + old_a * (1.0 - a)) * 255.0) as u8;
    };
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            // rounded tile
            let r = 13.0;
            let dx = (fx - 32.0).abs() - (32.0 - r);
            let dy = (fy - 32.0).abs() - (32.0 - r);
            let d = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
            let a = (0.5 - d).clamp(0.0, 1.0);
            if a > 0.0 {
                let t = fy / 64.0;
                put(&mut rgba, x, y, [(0x5b as f32 - 30.0 * t) as u8, (0x8d as f32 - 40.0 * t) as u8, 0xef], a);
            }
            // play triangle (18,20) (18,44) (38,32)
            let inside = fx >= 18.0 && (fy - 32.0).abs() <= (38.0 - fx) * 0.6;
            if inside && a > 0.0 {
                put(&mut rgba, x, y, [255, 255, 255], 1.0);
            }
            // broadcast arcs centred on the triangle tip
            let dist = (fx - 34.0).hypot(fy - 32.0);
            for radius in [12.0_f32, 19.0] {
                let on = 1.0 - ((dist - radius).abs() - 1.3).clamp(0.0, 1.0);
                if on > 0.0 && fx > 34.0 && (fy - 32.0).abs() < (fx - 34.0) * 1.1 && a > 0.0 {
                    put(&mut rgba, x, y, [255, 255, 255], on * 0.9);
                }
            }
        }
    }
    egui::IconData { rgba, width: N as u32, height: N as u32 }
}
