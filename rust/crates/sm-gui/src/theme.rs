//! Dark theme, palette and small painted widgets (chips, dots).

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Response,
    Sense, Stroke, TextStyle, Ui, Vec2,
};
use sm_core::Status;
use std::sync::Arc;

/// The colors of one theme.
pub struct Palette {
    pub bg: Color32,
    pub panel: Color32,
    pub surface: Color32,
    pub surface_hi: Color32,
    pub border: Color32,
    /// Row striping.
    pub faint: Color32,
    pub hover: Color32,
    pub hover_stroke: Color32,
    /// Headings.
    pub strong: Color32,
    pub text: Color32,
    pub text_dim: Color32,
    pub text_faint: Color32,
    pub accent: Color32,
    pub green: Color32,
    pub red: Color32,
    pub orange: Color32,
    pub yellow: Color32,
    pub purple: Color32,
    pub grey: Color32,
    pub gone: Color32,
}

const fn rgb(v: u32) -> Color32 {
    Color32::from_rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

pub const DARK: Palette = Palette {
    bg: rgb(0x0f1115),
    panel: rgb(0x15181e),
    surface: rgb(0x1c2028),
    surface_hi: rgb(0x262b36),
    border: rgb(0x2c323e),
    faint: rgb(0x181b22),
    hover: rgb(0x323947),
    hover_stroke: rgb(0x464f61),
    strong: Color32::WHITE,
    text: rgb(0xe4e7ec),
    text_dim: rgb(0x8b93a1),
    text_faint: rgb(0x5b6370),
    accent: rgb(0x5b8def),
    green: rgb(0x3fc97a),
    red: rgb(0xef5b5b),
    orange: rgb(0xf09a3e),
    yellow: rgb(0xe6c64a),
    purple: rgb(0xa97bf0),
    grey: rgb(0x6a7280),
    gone: rgb(0xb05a5a),
};

/// Darker accents than the dark theme: they are read as text on white.
pub const LIGHT: Palette = Palette {
    bg: rgb(0xeceef2),
    panel: rgb(0xf6f7f9),
    surface: rgb(0xffffff),
    surface_hi: rgb(0xe1e5eb),
    border: rgb(0xc9cfd9),
    faint: rgb(0xf1f3f6),
    hover: rgb(0xd3d9e2),
    hover_stroke: rgb(0xb3bcc9),
    strong: rgb(0x0e1116),
    text: rgb(0x1d2128),
    text_dim: rgb(0x586170),
    text_faint: rgb(0x8a93a1),
    accent: rgb(0x2a66d9),
    green: rgb(0x178a49),
    red: rgb(0xd13b3b),
    orange: rgb(0xbf6a12),
    yellow: rgb(0x957708),
    purple: rgb(0x7446cf),
    grey: rgb(0x687180),
    gone: rgb(0x9c4a4a),
};

static LIGHT_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn is_light() -> bool {
    LIGHT_ON.load(std::sync::atomic::Ordering::Relaxed)
}

/// The active palette.
pub fn pal() -> &'static Palette {
    if is_light() {
        &LIGHT
    } else {
        &DARK
    }
}

macro_rules! colors {
    ($($name:ident),*) => {$(
        #[inline]
        pub fn $name() -> Color32 {
            pal().$name
        }
    )*};
}
colors!(bg, panel, surface, surface_hi, border, strong, text, text_dim, text_faint, accent, green, red, orange, yellow, purple, grey);

/// Backdrop of the labels painted over preview images.
pub fn scrim() -> Color32 {
    if is_light() {
        Color32::from_white_alpha(225)
    } else {
        Color32::from_black_alpha(170)
    }
}

/// Fonts and the current theme. Call once at startup.
pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    set_theme(ctx, is_light());
}

/// Switch between the dark and the light theme.
pub fn set_theme(ctx: &egui::Context, light: bool) {
    LIGHT_ON.store(light, std::sync::atomic::Ordering::Relaxed);
    let c = if light { &LIGHT } else { &DARK };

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
    *v = if light { egui::Visuals::light() } else { egui::Visuals::dark() };
    v.panel_fill = c.panel;
    v.window_fill = c.surface;
    v.extreme_bg_color = if light { c.surface } else { c.bg };
    v.faint_bg_color = c.faint;
    v.code_bg_color = c.bg;
    v.window_stroke = Stroke::new(1.0_f32, c.border);
    v.window_corner_radius = CornerRadius::same(10);
    v.menu_corner_radius = CornerRadius::same(8);
    v.override_text_color = Some(c.text);
    v.hyperlink_color = c.accent;
    v.selection.bg_fill = c.accent.gamma_multiply(if light { 0.25 } else { 0.35 });
    v.selection.stroke = Stroke::new(1.0_f32, c.accent);
    let shadow = Color32::from_black_alpha(if light { 50 } else { 110 });
    v.popup_shadow.color = shadow;
    v.window_shadow.color = shadow;

    let r = CornerRadius::same(6);
    v.widgets.noninteractive.bg_fill = c.panel;
    v.widgets.noninteractive.weak_bg_fill = c.panel;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, c.border);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, c.text_dim);
    v.widgets.noninteractive.corner_radius = r;
    v.widgets.inactive.bg_fill = c.surface_hi;
    v.widgets.inactive.weak_bg_fill = c.surface_hi;
    v.widgets.inactive.bg_stroke = Stroke::NONE;
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, c.text);
    v.widgets.inactive.corner_radius = r;
    v.widgets.hovered.bg_fill = c.hover;
    v.widgets.hovered.weak_bg_fill = c.hover;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, c.hover_stroke);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, c.strong);
    v.widgets.hovered.corner_radius = r;
    v.widgets.hovered.expansion = 0.0;
    v.widgets.active.bg_fill = c.accent.gamma_multiply(0.6);
    v.widgets.active.weak_bg_fill = c.accent.gamma_multiply(0.6);
    v.widgets.active.bg_stroke = Stroke::new(1.0_f32, c.accent);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, c.strong);
    v.widgets.active.corner_radius = r;
    v.widgets.active.expansion = 0.0;
    v.widgets.open.bg_fill = c.surface_hi;
    v.widgets.open.weak_bg_fill = c.surface_hi;
    v.widgets.open.bg_stroke = Stroke::new(1.0_f32, c.accent);
    v.widgets.open.corner_radius = r;
    v.striped = false;
    ctx.set_global_style(style);
}

/// Segoe UI gives the app a native Windows look; egui's bundled fonts stay
/// as fallback (they carry the icon glyphs).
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

/// `0xRRGGBB` site color to a Color32, lifted a little when too dark to
/// read on the dark background (and lowered when too bright for the
/// light one).
pub fn site_color(rgb: u32) -> Color32 {
    let (r, g, b) = ((rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8);
    let lum = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
    if is_light() {
        if lum > 150.0 {
            let k = 150.0 / lum;
            let lower = |c: u8| (c as f32 * k) as u8;
            return Color32::from_rgb(lower(r), lower(g), lower(b));
        }
        return Color32::from_rgb(r, g, b);
    }
    if lum < 70.0 {
        let k = (70.0 - lum) / 255.0;
        let lift = |c: u8| (c as f32 + (255.0 - c as f32) * (k + 0.25)).min(255.0) as u8;
        Color32::from_rgb(lift(r), lift(g), lift(b))
    } else {
        Color32::from_rgb(r, g, b)
    }
}

/// Stable fallback color for a site that is not in `Control::sites()`.
pub fn hash_color(s: &str) -> Color32 {
    let mut h: u32 = 2166136261;
    for b in s.bytes() {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    let hue = (h % 360) as f32 / 360.0;
    if is_light() {
        egui::ecolor::Hsva::new(hue, 0.75, 0.6, 1.0).into()
    } else {
        egui::ecolor::Hsva::new(hue, 0.55, 0.9, 1.0).into()
    }
}

pub fn status_color(status: Status, recording: bool) -> Color32 {
    let c = pal();
    if recording {
        return c.red;
    }
    match status {
        Status::Public | Status::Online => c.green,
        Status::Private | Status::Restricted => c.purple,
        Status::Offline | Status::LongOffline => c.grey,
        Status::Error | Status::ConnectionError => c.orange,
        Status::RateLimit | Status::Cloudflare => c.yellow,
        Status::NotExist | Status::Deleted => c.gone,
        Status::NotRunning | Status::Unknown => c.text_faint,
    }
}

pub fn status_label(status: Status, recording: bool) -> &'static str {
    if recording {
        return "Recording";
    }
    match status {
        Status::Unknown => "Unknown",
        Status::NotRunning => "Paused",
        Status::Error => "Error",
        Status::ConnectionError => "Conn. error",
        Status::Restricted => "Restricted",
        Status::Online => "Online",
        Status::Public => "Live",
        Status::NotExist => "Not found",
        Status::Private => "Private",
        Status::Offline => "Offline",
        Status::LongOffline => "Long offline",
        Status::Deleted => "Deleted",
        Status::RateLimit => "Rate limited",
        Status::Cloudflare => "Cloudflare",
    }
}

/// Rounded pill with a colored dot and label. Painted directly, so it is
/// cheap enough for every table row.
pub fn chip(ui: &mut Ui, text: &str, color: Color32) -> Response {
    let font = FontId::new(11.5, FontFamily::Proportional);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, color);
    let size = Vec2::new(galley.size().x + 24.0, 20.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::hover());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(10), color.gamma_multiply(0.16));
        p.circle_filled(rect.left_center() + Vec2::new(9.0, 0.0), 3.0, color);
        p.galley(
            egui::pos2(rect.left() + 17.0, rect.center().y - galley.size().y / 2.0),
            galley,
            color,
        );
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
        p.galley(
            egui::pos2(rect.left() + 6.0, rect.center().y - galley.size().y / 2.0),
            galley,
            color,
        );
    }
    resp
}

/// Toggleable filter pill with a count.
pub fn filter_pill(ui: &mut Ui, label: &str, count: usize, color: Color32, selected: bool) -> Response {
    let text = format!("{label}  {count}");
    let font = FontId::new(12.5, FontFamily::Proportional);
    let fg = if selected { strong() } else { text_dim() };
    let galley = ui.painter().layout_no_wrap(text, font, fg);
    let size = Vec2::new(galley.size().x + 30.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let p = ui.painter();
        let bg = if selected {
            color.gamma_multiply(0.30)
        } else if resp.hovered() {
            surface_hi()
        } else {
            surface()
        };
        p.rect_filled(rect, CornerRadius::same(13), bg);
        if selected {
            p.rect_stroke(rect, CornerRadius::same(13), Stroke::new(1.0_f32,color), egui::StrokeKind::Inside);
        }
        p.circle_filled(rect.left_center() + Vec2::new(12.0, 0.0), 3.5, color);
        p.galley(
            egui::pos2(rect.left() + 21.0, rect.center().y - galley.size().y / 2.0),
            galley,
            fg,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn card() -> egui::Frame {
    egui::Frame::new()
        .fill(surface())
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

pub fn section(ui: &mut Ui, title: &str) {
    ui.add_space(6.0);
    ui.label(egui::RichText::new(title).color(accent()).strong());
    ui.add_space(2.0);
}

pub fn dim(text: impl Into<String>) -> egui::RichText {
    egui::RichText::new(text).color(text_dim())
}

pub fn accent_button(text: &str) -> egui::Button<'_> {
    let fill = if is_light() { accent() } else { accent().gamma_multiply(0.75) };
    egui::Button::new(egui::RichText::new(text).color(Color32::WHITE)).fill(fill)
}

pub fn danger_button(text: &str) -> egui::Button<'_> {
    let fill = if is_light() { red() } else { red().gamma_multiply(0.6) };
    egui::Button::new(egui::RichText::new(text).color(Color32::WHITE)).fill(fill)
}
