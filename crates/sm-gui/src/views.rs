//! Main views: model table, preview grid, details side panel and the
//! large live preview window. Also the context menu shared by all of them.

use crate::app::{Action, App, BotRef, Model, SortKey};
use crate::audio::AudioPlayer;
use crate::textures::{cover_uv, fit_rect, LiveView, Thumb, Want};
use crate::{theme, util};
use eframe::egui::{self, Align2, Color32, CornerRadius, FontId, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2};
use egui_extras::{Column, TableBuilder};
use sm_core::{BotState, Gender, Status};
use std::collections::HashSet;

// ── Context menu ────────────────────────────────────────────────────────

#[derive(Clone, Debug)]
pub struct MenuEntry {
    pub label: String,
    pub action: Action,
    pub enabled: bool,
    pub sep_before: bool,
    /// Entries with the same submenu title are folded into one submenu.
    pub submenu: Option<String>,
    pub danger: bool,
}

fn entry(label: impl Into<String>, action: Action) -> MenuEntry {
    MenuEntry { label: label.into(), action, enabled: true, sep_before: false, submenu: None, danger: false }
}
impl MenuEntry {
    fn sep(mut self) -> Self {
        self.sep_before = true;
        self
    }
    fn enabled(mut self, on: bool) -> Self {
        self.enabled = on;
        self
    }
    fn sub(mut self, title: &str) -> Self {
        self.submenu = Some(title.to_owned());
        self
    }
    fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

/// Context menu for a bot. When the bot is part of a multi-selection the
/// menu acts on the whole selection.
pub fn bot_menu(model: &Model, selection: &HashSet<String>, bot: &BotState) -> Vec<MenuEntry> {
    if selection.len() > 1 && selection.contains(&bot.id) {
        let refs: Vec<BotRef> = model
            .rows
            .iter()
            .map(|&i| &model.snap.bots[i])
            .filter(|b| selection.contains(&b.id))
            .map(BotRef::of)
            .collect();
        let n = refs.len();
        let many = |f: &dyn Fn(BotRef) -> Action| Action::Many(refs.iter().cloned().map(f).collect());
        return vec![
            entry(format!("Start {n} models"), many(&Action::Start)),
            entry(format!("Stop {n} models"), many(&Action::Stop)),
            entry(format!("Restart {n} models"), many(&Action::Restart)),
            entry(format!("Resync {n} models"), many(&Action::Resync)),
            entry("Use proxy", many(&|r| Action::SetProxy(r, true))).sep(),
            entry("Use direct connection", many(&|r| Action::SetProxy(r, false))),
            entry(format!("Move {n} models to unprocessed"), many(&|r| Action::MoveUnprocessed(Some(r)))).sep(),
            entry("Create cross-register group…", Action::CreateGroupDialog(refs.clone())).sep(),
            entry(format!("Remove {n} models…"), Action::AskRemove(refs.clone())).sep().danger(),
        ];
    }

    let r = BotRef::of(bot);
    let mut m = Vec::with_capacity(20);
    if bot.running {
        m.push(entry("Stop", Action::Stop(r.clone())));
    } else {
        m.push(entry("Start", Action::Start(r.clone())));
    }
    m.push(entry("Restart", Action::Restart(r.clone())).enabled(bot.running));
    m.push(entry("Resync status", Action::Resync(r.clone())));

    m.push(entry("Live preview", Action::LivePreview(bot.id.clone())).sep().enabled(bot.recording || bot.preview_version > 0));
    m.push(entry("Details", Action::Details(bot.id.clone())));
    m.push(entry("Open in browser", Action::OpenSite(bot.website_url.clone())).enabled(!bot.website_url.is_empty()));
    m.push(entry("Copy URL", Action::CopyUrl(bot.website_url.clone())).enabled(!bot.website_url.is_empty()));
    m.push(entry("Open recordings folder", Action::OpenFolder(r.clone())));
    m.push(entry("Move recordings to unprocessed", Action::MoveUnprocessed(Some(r.clone()))));

    if bot.use_proxy {
        m.push(entry("Use direct connection", Action::SetProxy(r.clone(), false)).sep());
    } else {
        m.push(entry("Use proxy", Action::SetProxy(r.clone(), true)).sep());
    }
    m.push(entry("Edit…", Action::EditDialog(r.clone())));

    if bot.group_name.is_empty() {
        m.push(entry("Create cross-register group…", Action::CreateGroupDialog(vec![r.clone()])).sep());
        for g in &model.snap.groups {
            m.push(
                entry(g.group_name.clone(), Action::AddToGroup { name: g.group_name.clone(), bot: r.clone() })
                    .sub("Add to group"),
            );
        }
    } else {
        let g = bot.group_name.clone();
        m.push(entry("Start group", Action::StartGroup(g.clone())).sep());
        m.push(entry("Stop group", Action::StopGroup(g.clone())));
        m.push(entry(
            "Remove from group",
            Action::RemoveFromGroup { name: g, site: r.site.clone(), username: r.username.clone() },
        ));
    }

    m.push(entry("Remove…", Action::AskRemove(vec![r])).sep().danger());
    m
}

/// Draw menu entries; returns the chosen action.
pub fn show_menu(ui: &mut Ui, entries: &[MenuEntry]) -> Option<Action> {
    let mut chosen = None;
    ui.set_min_width(210.0);
    let mut i = 0;
    while i < entries.len() {
        let e = &entries[i];
        if e.sep_before {
            ui.separator();
        }
        if let Some(title) = &e.submenu {
            let end = entries[i..].iter().position(|x| x.submenu.as_ref() != Some(title)).map_or(entries.len(), |p| i + p);
            ui.menu_button(title, |ui| {
                egui::ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                    for e in &entries[i..end] {
                        if ui.add_enabled(e.enabled, egui::Button::new(&e.label)).clicked() {
                            chosen = Some(e.action.clone());
                            ui.close();
                        }
                    }
                });
            });
            i = end;
            continue;
        }
        let text = if e.danger { RichText::new(&e.label).color(theme::red()) } else { RichText::new(&e.label) };
        let resp = ui.add_enabled(e.enabled, egui::Button::new(text));
        #[cfg(test)]
        ui.ctx().data_mut(|d| d.insert_temp(egui::Id::new(("probe_menu", e.label.clone())), resp.rect));
        if resp.clicked() {
            chosen = Some(e.action.clone());
            ui.close();
        }
        i += 1;
    }
    chosen
}

fn gender_label(g: Gender) -> &'static str {
    match g {
        Gender::Unknown => "",
        Gender::Female => "Female",
        Gender::Male => "Male",
        Gender::Couple => "Couple",
        Gender::TransWoman => "Trans woman",
        Gender::TransMan => "Trans man",
        Gender::Trans => "Trans",
        Gender::FemaleCouple => "Female couple",
        Gender::MaleCouple => "Male couple",
    }
}

fn resolution_text(b: &BotState) -> String {
    let s = &b.recording_stats;
    if s.recording_width > 0 && s.recording_height > 0 {
        format!("{}×{}", s.recording_width, s.recording_height)
    } else {
        String::new()
    }
}

/// What a click on a row/tile did.
#[derive(Default)]
struct Clicks {
    /// (position in `model.rows`, ctrl, shift)
    primary: Option<(usize, bool, bool)>,
    toggle: Option<usize>,
    double: Option<usize>,
    /// Right-click on an unselected row selects it first.
    secondary: Option<usize>,
    actions: Vec<Action>,
}

impl App {
    fn apply_clicks(&mut self, c: Clicks) {
        let id_at = |app: &App, pos: usize| app.model.rows.get(pos).map(|&i| app.model.snap.bots[i].id.clone());
        if let Some(pos) = c.toggle {
            if let Some(id) = id_at(self, pos) {
                if !self.selection.remove(&id) {
                    self.selection.insert(id.clone());
                    self.anchor = Some(id);
                }
            }
        }
        if let Some((pos, ctrl, shift)) = c.primary {
            if let Some(id) = id_at(self, pos) {
                if shift {
                    let anchor_pos = self
                        .anchor
                        .as_ref()
                        .and_then(|a| self.model.rows.iter().position(|&i| &self.model.snap.bots[i].id == a))
                        .unwrap_or(pos);
                    let (lo, hi) = (anchor_pos.min(pos), anchor_pos.max(pos));
                    if !ctrl {
                        self.selection.clear();
                    }
                    for p in lo..=hi {
                        if let Some(id) = id_at(self, p) {
                            self.selection.insert(id);
                        }
                    }
                } else if ctrl {
                    if !self.selection.remove(&id) {
                        self.selection.insert(id.clone());
                    }
                    self.anchor = Some(id.clone());
                } else {
                    self.selection.clear();
                    self.selection.insert(id.clone());
                    self.anchor = Some(id.clone());
                }
                self.focus = Some(id);
            }
        }
        if let Some(pos) = c.secondary {
            if let Some(id) = id_at(self, pos) {
                if !self.selection.contains(&id) {
                    self.selection.clear();
                    self.selection.insert(id.clone());
                    self.anchor = Some(id.clone());
                    self.focus = Some(id);
                }
            }
        }
        if let Some(pos) = c.double {
            if let Some(id) = id_at(self, pos) {
                let live = self.model.bot(&id).is_some_and(|b| b.recording || b.preview_version > 0);
                self.dispatch(if live && !self.incognito { Action::LivePreview(id) } else { Action::Details(id) });
            }
        }
        for a in c.actions {
            self.dispatch(a);
        }
    }

    fn empty_state(&self, ui: &mut Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.3);
            if self.model.snap.bots.is_empty() {
                ui.label(RichText::new("No models yet").size(20.0).color(theme::text_dim()));
                ui.label(theme::dim("Press Ctrl+N or \"Add model\" to start monitoring someone."));
            } else {
                ui.label(RichText::new("Nothing matches the current filter").size(18.0).color(theme::text_dim()));
                if self.incognito {
                    ui.label(theme::dim("Incognito mode shows only models with errors."));
                }
            }
        });
    }

    // ── Table ───────────────────────────────────────────────────────

    pub fn table_view(&mut self, ui: &mut Ui) {
        if self.model.rows.is_empty() {
            self.empty_state(ui);
            return;
        }
        let mut clicks = Clicks::default();
        let mut sort = self.sort;
        let mut select_all: Option<bool> = None;
        let model = &self.model;
        let selection = &self.selection;
        let all_selected = !model.rows.is_empty() && selection.len() >= model.rows.len();
        let now_ms = model.now_ms;
        let row_h = 30.0;

        let header = |ui: &mut Ui, title: &str, key: SortKey, sort: &mut (SortKey, bool)| {
            let active = sort.0 == key;
            let text = if active { format!("{title} {}", if sort.1 { "⏶" } else { "⏷" }) } else { title.to_owned() };
            let rt = RichText::new(text).small().color(if active { theme::text() } else { theme::text_dim() });
            if ui.add(egui::Label::new(rt).selectable(false).sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                *sort = if active { (key, !sort.1) } else { (key, true) };
            }
        };

        let mut table = TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .auto_shrink([false, false])
            .column(Column::exact(26.0));
        // (default width, minimum width, clip) of the resizable columns;
        // the width from the last run wins over the default.
        const COLS: [(f32, f32, bool); 11] = [
            (118.0, 80.0, false),
            (210.0, 110.0, true),
            (120.0, 60.0, true),
            (110.0, 50.0, true),
            (92.0, 50.0, false),
            (84.0, 50.0, false),
            (62.0, 40.0, false),
            (76.0, 40.0, false),
            (50.0, 30.0, false),
            (66.0, 40.0, false),
            (54.0, 30.0, false),
        ];
        for (i, (default, min, clip)) in COLS.into_iter().enumerate() {
            let w = self.col_init.get(i + 1).copied().filter(|w| w.is_finite() && *w >= min).unwrap_or(default);
            table = table.column(Column::initial(w).at_least(min).clip(clip));
        }
        table = table.column(Column::remainder().at_least(80.0).clip(true));
        if let Some(off) = self.force_scroll {
            table = table.vertical_scroll_offset(off);
        }

        let mut widths = [0.0_f32; crate::prefs::TABLE_COLUMNS];
        table
            .header(24.0, |mut h| {
                let mut n = 0;
                // Header cell that also notes the column's current width.
                let mut col = |h: &mut egui_extras::TableRow<'_, '_>, add: &mut dyn FnMut(&mut Ui)| {
                    let mut w = 0.0;
                    h.col(|ui| {
                        w = ui.max_rect().width();
                        add(ui)
                    });
                    widths[n] = w;
                    n += 1;
                };
                col(&mut h, &mut |ui| {
                    let mut all = all_selected;
                    if ui.checkbox(&mut all, "").on_hover_text("Select all shown").changed() {
                        select_all = Some(all);
                    }
                });
                for (title, key) in [
                    ("Status", SortKey::Smart),
                    ("Model", SortKey::Name),
                    ("Site", SortKey::Site),
                    ("Group", SortKey::Group),
                    ("Resolution", SortKey::Resolution),
                    ("Size", SortKey::Size),
                    ("Speed", SortKey::Speed),
                    ("Uptime", SortKey::Uptime),
                    ("Files", SortKey::Files),
                    ("Since", SortKey::Since),
                ] {
                    col(&mut h, &mut |ui| header(ui, title, key, &mut sort));
                }
                col(&mut h, &mut |ui| {
                    ui.label(RichText::new("Proxy").small().color(theme::text_dim()));
                });
                col(&mut h, &mut |ui| {
                    ui.label(RichText::new("URL / last error").small().color(theme::text_dim()));
                });
            })
            .body(|body| {
                body.rows(row_h, model.rows.len(), |mut row| {
                    let pos = row.index();
                    let b = &model.snap.bots[model.rows[pos]];
                    let selected = selection.contains(&b.id);
                    row.set_selected(selected);

                    row.col(|ui| {
                        let mut s = selected;
                        if ui.checkbox(&mut s, "").changed() {
                            clicks.toggle = Some(pos);
                        }
                    });
                    row.col(|ui| {
                        let r = theme::chip(ui, theme::status_label(b.status, b.recording), theme::status_color(b.status, b.recording));
                        if b.status.is_temporary_error() && !b.last_error.is_empty() {
                            r.on_hover_text(&b.last_error);
                        }
                    });
                    row.col(|ui| {
                        let name = if b.running {
                            RichText::new(&b.username).color(theme::text())
                        } else {
                            RichText::new(&b.username).color(theme::text_dim())
                        };
                        ui.add(egui::Label::new(name).selectable(false).truncate());
                        if b.mobile {
                            ui.label(RichText::new("📱").small()).on_hover_text("Mobile broadcast");
                        }
                        if !b.country.is_empty() {
                            ui.label(RichText::new(&b.country).small().color(theme::text_faint()));
                        }
                    });
                    row.col(|ui| {
                        theme::tag(ui, &b.site_name, model.color(b));
                    });
                    row.col(|ui| {
                        if !b.group_name.is_empty() {
                            ui.add(egui::Label::new(RichText::new(&b.group_name).color(theme::text_dim())).selectable(false).truncate());
                        }
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(theme::dim(resolution_text(b))).selectable(false));
                    });
                    row.col(|ui| {
                        let r = ui.add(egui::Label::new(util::fmt_bytes(b.total_bytes)).selectable(false));
                        if b.recording {
                            r.on_hover_text(format!(
                                "{}\nThis file: {}",
                                util::file_name(&b.current_file),
                                util::fmt_bytes(b.recording_stats.bytes_written)
                            ));
                        }
                    });
                    row.col(|ui| {
                        if b.recording {
                            let sp = b.recording_stats.current_speed;
                            let col = if sp > 0.0 && sp < 0.8 { theme::orange() } else { theme::text_dim() };
                            ui.add(egui::Label::new(RichText::new(util::fmt_speed(sp)).color(col)).selectable(false));
                        }
                    });
                    row.col(|ui| {
                        if b.recording {
                            ui.add(egui::Label::new(RichText::new(util::fmt_duration(b.recording_stats.duration_sec)).color(theme::red())).selectable(false));
                        }
                    });
                    row.col(|ui| {
                        if b.file_count > 0 {
                            ui.add(egui::Label::new(theme::dim(b.file_count.to_string())).selectable(false));
                        }
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(theme::dim(util::fmt_ago(b.last_status_change_ms, now_ms))).selectable(false));
                    });
                    row.col(|ui| {
                        if b.use_proxy {
                            theme::tag(ui, "proxy", theme::accent());
                        }
                    });
                    row.col(|ui| {
                        if !b.last_error.is_empty() && b.status.is_temporary_error() {
                            ui.add(egui::Label::new(RichText::new(&b.last_error).color(theme::orange()).small()).selectable(false).truncate());
                        } else {
                            ui.add(egui::Label::new(RichText::new(&b.website_url).color(theme::text_faint()).small()).selectable(false).truncate());
                        }
                    });

                    let resp = row.response();
                    #[cfg(test)]
                    resp.ctx.data_mut(|d| d.insert_temp(egui::Id::new(("probe_row", pos)), resp.rect));
                    if resp.double_clicked() {
                        clicks.double = Some(pos);
                    } else if resp.clicked() {
                        let m = resp.ctx.input(|i| i.modifiers);
                        clicks.primary = Some((pos, m.command, m.shift));
                    }
                    if resp.secondary_clicked() {
                        clicks.secondary = Some(pos);
                    }
                    resp.context_menu(|ui| {
                        if let Some(a) = show_menu(ui, &bot_menu(model, selection, b)) {
                            clicks.actions.push(a);
                        }
                    });
                });
            });

        if sort != self.sort {
            self.sort = sort;
            self.rows_dirty = true;
        }
        if widths.iter().all(|w| *w > 0.0) {
            self.col_widths.clear();
            self.col_widths.extend_from_slice(&widths);
        }
        if let Some(all) = select_all {
            if all {
                self.selection = self.model.rows.iter().map(|&i| self.model.snap.bots[i].id.clone()).collect();
            } else {
                self.selection.clear();
            }
        }
        self.apply_clicks(clicks);
    }

    // ── Grid ────────────────────────────────────────────────────────

    pub fn grid_view(&mut self, ui: &mut Ui) {
        if self.model.rows.is_empty() {
            self.empty_state(ui);
            return;
        }
        let gap = 10.0;
        let avail = ui.available_width() - 12.0;
        let cols = (((avail + gap) / (self.tile_w + gap)).floor() as usize).max(1);
        // Stretch tiles so the row fills the width exactly.
        let tile_w = ((avail + gap) / cols as f32 - gap).floor();
        let img_h = (tile_w * 9.0 / 16.0).round();
        let tile_h = img_h + 46.0;
        let n = self.model.rows.len();
        let n_rows = n.div_ceil(cols);
        let ppp = ui.ctx().pixels_per_point();
        let want_px = (tile_w * ppp).ceil() as u32;

        let mut clicks = Clicks::default();
        let model = &self.model;
        let selection = &self.selection;
        let thumbs = &mut self.thumbs;
        let bridge = &self.bridge;
        let incognito = self.incognito;

        ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
        let mut area = egui::ScrollArea::vertical().id_salt("grid").auto_shrink([false, false]);
        if let Some(off) = self.force_scroll {
            area = area.vertical_scroll_offset(off);
        }
        area.show_rows(ui, tile_h, n_rows, |ui, range| {
            for r in range {
                ui.horizontal(|ui| {
                    for c in 0..cols {
                        let pos = r * cols + c;
                        if pos >= n {
                            break;
                        }
                        let b = &model.snap.bots[model.rows[pos]];
                        let (rect, resp) = ui.allocate_exact_size(Vec2::new(tile_w, tile_h), Sense::click());
                        if ui.is_rect_visible(rect) {
                            let thumb = if incognito { None } else { thumbs.get(bridge, &b.id, thumb_source(b), want_px) };
                            paint_tile(ui, rect, img_h, b, model, selection.contains(&b.id), resp.hovered(), thumb, incognito);
                        }
                        if resp.double_clicked() {
                            clicks.double = Some(pos);
                        } else if resp.clicked() {
                            let m = ui.input(|i| i.modifiers);
                            clicks.primary = Some((pos, m.command, m.shift));
                        }
                        if resp.secondary_clicked() {
                            clicks.secondary = Some(pos);
                        }
                        resp.context_menu(|ui| {
                            if let Some(a) = show_menu(ui, &bot_menu(model, selection, b)) {
                                clicks.actions.push(a);
                            }
                        });
                    }
                });
            }
        });
        self.apply_clicks(clicks);
    }

    // ── Live view upkeep ────────────────────────────────────────────

    /// Start/stop the live frame follower and the audio player so they run
    /// exactly while something shows (or plays) them.
    pub fn live_upkeep(&mut self, ctx: &egui::Context) {
        if self.live_window {
            // Parity with the old Stream View: follow a recording model.
            let ok = self.focus.as_ref().and_then(|id| self.model.bot(id)).is_some_and(|b| b.recording || b.preview_version > 0);
            if !ok {
                if let Some(b) = self.model.snap.bots.iter().find(|b| b.recording) {
                    self.focus = Some(b.id.clone());
                }
            }
        }
        let target = self
            .focus
            .as_ref()
            .and_then(|id| self.model.bot(id))
            .filter(|b| !self.incognito && !self.hidden && (b.recording || b.preview_version > 0))
            .filter(|_| self.live_window || self.show_detail)
            .map(|b| (b.id.clone(), b.recording));

        match &target {
            Some((id, _)) => {
                // The large window gets the smooth tier (every frame); the
                // small picture in the detail panel is content with tiles.
                let smooth = self.live_window;
                if self.live.as_ref().is_none_or(|l| &l.bot_id != id || l.smooth != smooth) {
                    self.live = Some(LiveView::start(&self.bridge, id, smooth));
                }
            }
            None => self.live = None,
        }
        if let Some(l) = &mut self.live {
            l.pump(ctx);
        }

        let audio_target = target.filter(|(_, rec)| *rec && self.live_window).map(|(id, _)| id);
        match (&audio_target, &self.opts.audio) {
            (Some(id), Some(tap)) => {
                if self.audio.as_ref().is_none_or(|a| &a.bot_id != id) {
                    self.audio = AudioPlayer::start(&self.bridge.rt, tap, id, 0.0);
                }
                if let Some(a) = &self.audio {
                    a.set_volume(if self.muted { 0.0 } else { self.volume });
                }
            }
            _ => self.audio = None,
        }
    }

    /// Preview image of the focused bot, letterboxed into `rect`.
    /// `still` is shown while there is no live frame: the site's preview
    /// image or the last picture cached for the bot.
    fn paint_live(&self, ui: &Ui, rect: Rect, b: &BotState, radius: u8, still: Option<Thumb>) {
        let p = ui.painter_at(rect);
        p.rect_filled(rect, CornerRadius::same(radius), Color32::BLACK);
        let live = self.live.as_ref().filter(|l| l.bot_id == b.id).and_then(|l| l.tex.as_ref()).map(|t| (t.id(), t.size_vec2()));
        let is_live = live.is_some();
        let tex = live.or(still.map(|t| (t.id, t.size)));
        match tex {
            Some((id, size)) if !self.incognito => {
                let r = fit_rect(rect, size);
                if r.width() < rect.width() - 2.0 || r.height() < rect.height() - 2.0 {
                    // Dim, zoomed copy behind portrait/4:3 frames instead of black bars.
                    p.image(id, rect, cover_uv(rect, size), Color32::from_gray(46));
                }
                let tint = if !is_live && is_stale_picture(b) { Color32::from_gray(150) } else { Color32::WHITE };
                p.image(id, r, Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)), tint);
                if !is_live {
                    let note = if is_stale_picture(b) { "last picture" } else { "site preview" };
                    pill(&p, rect.left_bottom() + Vec2::new(8.0, -8.0), Align2::LEFT_BOTTOM, note, theme::text_dim(), theme::scrim());
                }
            }
            _ => {
                let text = if self.incognito {
                    "Previews hidden (incognito)"
                } else if b.recording {
                    "Waiting for the first frame…"
                } else {
                    "No live preview"
                };
                p.text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(13.0), theme::text_faint());
            }
        }
    }

    // ── Details side panel ──────────────────────────────────────────

    pub fn detail_panel(&mut self, ui: &mut Ui) {
        let Some(b) = self.focus.as_ref().and_then(|id| self.model.bot(id)).cloned() else {
            ui.horizontal(|ui| {
                ui.label(theme::dim("This model was removed."));
                if ui.small_button("✖").clicked() {
                    self.focus = None;
                }
            });
            return;
        };
        let r = BotRef::of(&b);
        let mut actions = Vec::new();

        ui.horizontal(|ui| {
            ui.label(RichText::new(&b.username).size(17.0).strong().color(theme::strong()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("✖").on_hover_text("Close details").clicked() {
                    self.focus = None;
                }
            });
        });
        ui.horizontal(|ui| {
            theme::tag(ui, &b.site_name, self.model.color(&b));
            theme::chip(ui, theme::status_label(b.status, b.recording), theme::status_color(b.status, b.recording));
            if b.use_proxy {
                theme::tag(ui, "proxy", theme::accent());
            }
            if b.mobile {
                theme::tag(ui, "mobile", theme::text_dim());
            }
        });
        ui.add_space(4.0);

        let w = ui.available_width();
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, (w * 9.0 / 16.0).round()), Sense::click());
        let still = if self.incognito || (b.recording && b.preview_version > 0) {
            None
        } else {
            let px = (rect.width() * ui.ctx().pixels_per_point()).ceil() as u32;
            self.thumbs.get(&self.bridge, &b.id, thumb_source(&b), px)
        };
        self.paint_live(ui, rect, &b, 8, still);
        if resp.on_hover_text("Open the large live preview").clicked() && (b.recording || b.preview_version > 0) {
            actions.push(Action::LivePreview(b.id.clone()));
        }
        ui.add_space(6.0);

        ui.horizontal_wrapped(|ui| {
            if b.running {
                if ui.button("⏹ Stop").clicked() {
                    actions.push(Action::Stop(r.clone()));
                }
                if ui.button("⟳ Restart").clicked() {
                    actions.push(Action::Restart(r.clone()));
                }
            } else if ui.add(theme::accent_button("▶ Start")).clicked() {
                actions.push(Action::Start(r.clone()));
            }
            if ui.button("Resync").clicked() {
                actions.push(Action::Resync(r.clone()));
            }
            if ui.button("🌐 Site").clicked() {
                actions.push(Action::OpenSite(b.website_url.clone()));
            }
            if ui.button("📁 Folder").clicked() {
                actions.push(Action::OpenFolder(r.clone()));
            }
            ui.menu_button("More", |ui| {
                if let Some(a) = show_menu(ui, &bot_menu(&self.model, &HashSet::new(), &b)) {
                    actions.push(a);
                }
            });
        });
        ui.separator();

        egui::ScrollArea::vertical().id_salt("detail_scroll").auto_shrink([false, false]).show(ui, |ui| {
            let s = &b.recording_stats;
            let fact = |ui: &mut Ui, k: &str, v: String| {
                if !v.is_empty() {
                    ui.label(theme::dim(k));
                    ui.add(egui::Label::new(v).wrap());
                    ui.end_row();
                }
            };
            egui::Grid::new("facts").num_columns(2).spacing([14.0, 5.0]).show(ui, |ui| {
                fact(ui, "Status", b.status.as_str().to_owned());
                fact(ui, "Since", format!("{} ago", util::fmt_ago(b.last_status_change_ms, self.model.now_ms)));
                if b.recording {
                    fact(ui, "File", util::file_name(&b.current_file).to_owned());
                    fact(ui, "Resolution", resolution_text(&b));
                    fact(ui, "Duration", util::fmt_duration(s.duration_sec));
                    fact(ui, "This file", util::fmt_bytes(s.bytes_written));
                    fact(ui, "Speed", util::fmt_speed(s.current_speed));
                    fact(ui, "Segments", s.segments_recorded.to_string());
                    fact(ui, "Stalls / restarts", format!("{} / {}", s.stalls_detected, s.restarts_performed));
                }
                fact(ui, "Recorded", format!("{} in {} file(s)", util::fmt_bytes(b.total_bytes), b.file_count));
                fact(ui, "Group", b.group_name.clone());
                fact(ui, "Gender", gender_label(b.gender).to_owned());
                fact(ui, "Country", b.country.clone());
                fact(ui, "Room ID", b.room_id.clone());
                fact(ui, "Connection", if b.use_proxy { "Proxy".into() } else { "Direct".into() });
                if b.consecutive_errors > 0 {
                    fact(ui, "Errors in a row", b.consecutive_errors.to_string());
                }
                if b.last_http_code != 0 {
                    fact(ui, "Last HTTP code", b.last_http_code.to_string());
                }
            });
            if !b.last_error.is_empty() {
                ui.add_space(4.0);
                ui.label(theme::dim("Last error"));
                ui.label(RichText::new(&b.last_error).color(theme::orange()));
            }
            if !b.website_url.is_empty() {
                ui.add_space(4.0);
                if ui.link(RichText::new(&b.website_url).small()).clicked() {
                    actions.push(Action::OpenSite(b.website_url.clone()));
                }
            }
        });

        for a in actions {
            self.dispatch(a);
        }
    }

    // ── Large live preview ──────────────────────────────────────────

    pub fn live_window_ui(&mut self, ctx: &egui::Context) {
        if !self.live_window {
            return;
        }
        let bot = self.focus.as_ref().and_then(|id| self.model.bot(id)).cloned();
        let title = match &bot {
            Some(b) => format!("Live · {} · {}", b.username, b.site_name),
            None => "Live preview".to_owned(),
        };
        let mut open = true;
        let mut switch: Option<String> = None;
        egui::Window::new(title)
            .id(egui::Id::new("live_window"))
            .open(&mut open)
            .default_size([960.0, 600.0])
            .min_size([420.0, 300.0])
            .resizable(true)
            .collapsible(false)
            .show(ctx, |ui| {
                let Some(b) = &bot else {
                    ui.centered_and_justified(|ui| {
                        ui.label(theme::dim("Nothing is being recorded right now."));
                    });
                    return;
                };
                let bar_h = 34.0;
                let size = Vec2::new(ui.available_width(), (ui.available_height() - bar_h).max(120.0));
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                self.paint_live(ui, rect, b, 6, None);

                ui.horizontal(|ui| {
                    // Cycle through the models that are recording.
                    let recording: Vec<&BotState> = self.model.snap.bots.iter().filter(|x| x.recording).collect();
                    let cur = recording.iter().position(|x| x.id == b.id);
                    if ui.add_enabled(recording.len() > 1, egui::Button::new("◀")).on_hover_text("Previous recording").clicked() {
                        let i = cur.map_or(0, |i| (i + recording.len() - 1) % recording.len());
                        switch = Some(recording[i].id.clone());
                    }
                    if ui.add_enabled(recording.len() > 1, egui::Button::new("▶")).on_hover_text("Next recording").clicked() {
                        let i = cur.map_or(0, |i| (i + 1) % recording.len());
                        switch = Some(recording[i].id.clone());
                    }
                    ui.separator();

                    if self.opts.audio.is_some() {
                        if ui.selectable_label(self.muted, if self.muted { "🔇" } else { "🔊" }).on_hover_text("Mute").clicked() {
                            self.muted = !self.muted;
                        }
                        ui.spacing_mut().slider_width = 110.0;
                        let mut pct = self.volume * 100.0;
                        if ui.add(egui::Slider::new(&mut pct, 0.0..=100.0).show_value(false)).changed() {
                            self.volume = pct / 100.0;
                            self.muted = false;
                        }
                        match &self.audio {
                            Some(a) => {
                                if let Some(e) = a.error() {
                                    ui.label(RichText::new(format!("Audio: {e}")).color(theme::orange()).small());
                                } else {
                                    // Level meter.
                                    let (r, _) = ui.allocate_exact_size(Vec2::new(60.0, 8.0), Sense::hover());
                                    let p = ui.painter();
                                    p.rect_filled(r, CornerRadius::same(4), theme::surface_hi());
                                    let lvl = a.peak().clamp(0.0, 1.0).sqrt();
                                    let mut f = r;
                                    f.set_width(r.width() * lvl);
                                    p.rect_filled(f, CornerRadius::same(4), theme::green());
                                    // Keep the meter moving while audio plays.
                                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(66));
                                }
                            }
                            None => {
                                ui.label(theme::dim("no audio").small());
                            }
                        }
                    } else {
                        ui.label(theme::dim("Audio not available").small());
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(l) = &self.live {
                            if let Some(t) = &l.tex {
                                let sz = t.size();
                                ui.label(theme::dim(format!("preview {}×{} · {:.0} fps · jitter {:.0} ms", sz[0], sz[1], l.fps, l.jitter_ms)).small())
                                    .on_hover_text("Frames shown per second and how unevenly they are spaced");
                            }
                        }
                        let res = resolution_text(b);
                        if !res.is_empty() {
                            ui.label(theme::dim(format!("stream {res}")).small());
                        }
                        if b.recording {
                            ui.label(RichText::new(format!("● REC {}", util::fmt_duration(b.recording_stats.duration_sec))).color(theme::red()).small());
                        }
                    });
                });
            });
        if let Some(id) = switch {
            self.focus = Some(id);
        }
        if !open {
            self.live_window = false;
        }
    }
}

/// Where a bot's still picture comes from: frames of the running
/// recording, else the site's preview image while the model is live or
/// private, else the last picture cached for it.
pub fn thumb_source(b: &BotState) -> Want<'_> {
    if b.recording && b.preview_version > 0 {
        Want::Frames(b.preview_version)
    } else if !b.preview_url.is_empty()
        && (b.recording || matches!(b.status, Status::Public | Status::Online | Status::Private | Status::Restricted))
    {
        Want::Remote(&b.preview_url)
    } else {
        Want::Cached
    }
}

/// The picture is not current: the model is neither recording nor live.
fn is_stale_picture(b: &BotState) -> bool {
    !b.recording && !matches!(b.status, Status::Public | Status::Online | Status::Private | Status::Restricted)
}

// ── Tile painting ───────────────────────────────────────────────────────

fn pill(p: &egui::Painter, anchor: egui::Pos2, align: Align2, text: &str, fg: Color32, bg: Color32) {
    let galley = p.layout_no_wrap(text.to_owned(), FontId::proportional(11.0), fg);
    let size = galley.size() + Vec2::new(12.0, 6.0);
    let rect = align.anchor_size(anchor, size);
    p.rect_filled(rect, CornerRadius::same(9), bg);
    p.galley(rect.min + Vec2::new(6.0, 3.0), galley, fg);
}

#[allow(clippy::too_many_arguments)]
fn paint_tile(
    ui: &Ui,
    rect: Rect,
    img_h: f32,
    b: &BotState,
    model: &Model,
    selected: bool,
    hovered: bool,
    thumb: Option<crate::textures::Thumb>,
    incognito: bool,
) {
    let p = ui.painter_at(rect);
    let radius = CornerRadius::same(8);
    let site_col = model.color(b);
    let status_col = theme::status_color(b.status, b.recording);
    p.rect_filled(rect, radius, if hovered { theme::surface_hi() } else { theme::surface() });

    let img_rect = Rect::from_min_size(rect.min, Vec2::new(rect.width(), img_h));
    let top = CornerRadius { nw: 8, ne: 8, sw: 0, se: 0 };
    p.rect_filled(img_rect, top, Color32::from_rgb(0x0a, 0x0b, 0x0e));
    match thumb {
        Some(t) => {
            let r = fit_rect(img_rect, t.size);
            let fills = (r.width() - img_rect.width()).abs() < 1.5 && (r.height() - img_rect.height()).abs() < 1.5;
            if !fills {
                // Dim, zoomed copy behind portrait/4:3 frames instead of black bars.
                egui::Image::from_texture(egui::load::SizedTexture::new(t.id, t.size))
                    .uv(cover_uv(img_rect, t.size))
                    .tint(Color32::from_gray(46))
                    .corner_radius(top)
                    .paint_at(ui, img_rect);
            }
            // A picture of a model that is no longer live is shown dimmed.
            let stale = is_stale_picture(b);
            egui::Image::from_texture(egui::load::SizedTexture::new(t.id, t.size))
                .corner_radius(if fills { top } else { CornerRadius::ZERO })
                .tint(if stale { Color32::from_gray(135) } else { Color32::WHITE })
                .paint_at(ui, r);
            if stale {
                pill(
                    &p,
                    img_rect.left_bottom() + Vec2::new(6.0, -6.0),
                    Align2::LEFT_BOTTOM,
                    "last picture",
                    theme::text_dim(),
                    theme::scrim(),
                );
            }
        }
        None => {
            // Placeholder: site-colored initial and the status.
            let c = img_rect.center() - Vec2::new(0.0, 8.0);
            let rad = (img_h * 0.22).clamp(14.0, 34.0);
            p.circle_filled(c, rad, site_col.gamma_multiply(0.18));
            let initial = b.username.chars().find(|ch| ch.is_alphanumeric()).unwrap_or('?').to_uppercase().to_string();
            p.text(c, Align2::CENTER_CENTER, initial, FontId::proportional(rad * 1.05), site_col.gamma_multiply(0.9));
            let text = if incognito && b.preview_version > 0 {
                "preview hidden"
            } else if b.recording {
                "waiting for preview…"
            } else {
                theme::status_label(b.status, false)
            };
            p.text(
                egui::pos2(c.x, c.y + rad + 12.0),
                Align2::CENTER_CENTER,
                text,
                FontId::proportional(11.5),
                theme::text_faint(),
            );
        }
    }

    // Overlays.
    let scrim = theme::scrim();
    pill(&p, img_rect.left_top() + Vec2::new(6.0, 6.0), Align2::LEFT_TOP, theme::status_label(b.status, b.recording), status_col, scrim);
    pill(&p, img_rect.right_top() + Vec2::new(-6.0, 6.0), Align2::RIGHT_TOP, &b.site_name, site_col, scrim);
    if b.recording {
        let res = resolution_text(b);
        if !res.is_empty() {
            pill(&p, img_rect.right_bottom() + Vec2::new(-6.0, -6.0), Align2::RIGHT_BOTTOM, &res, theme::text(), scrim);
        }
        pill(
            &p,
            img_rect.left_bottom() + Vec2::new(6.0, -6.0),
            Align2::LEFT_BOTTOM,
            &format!("● {}", util::fmt_duration(b.recording_stats.duration_sec)),
            theme::red(),
            scrim,
        );
    }

    // Footer.
    let foot = Rect::from_min_max(egui::pos2(rect.left() + 10.0, img_rect.bottom()), egui::pos2(rect.right() - 10.0, rect.bottom()));
    let fp = p.with_clip_rect(foot);
    fp.text(
        egui::pos2(foot.left(), foot.top() + 7.0),
        Align2::LEFT_TOP,
        &b.username,
        FontId::proportional(13.5),
        if b.running { theme::text() } else { theme::text_dim() },
    );
    let mut sub = String::new();
    if b.recording {
        sub.push_str(&util::fmt_bytes(b.recording_stats.bytes_written));
        if b.recording_stats.current_speed > 0.0 {
            sub.push_str(&format!(" · {}", util::fmt_speed(b.recording_stats.current_speed)));
        }
    } else if b.total_bytes > 0 {
        sub.push_str(&format!("{} · {} files", util::fmt_bytes(b.total_bytes), b.file_count));
    }
    if !b.group_name.is_empty() {
        if !sub.is_empty() {
            sub.push_str(" · ");
        }
        sub.push_str(&b.group_name);
    }
    fp.text(egui::pos2(foot.left(), foot.top() + 26.0), Align2::LEFT_TOP, sub, FontId::proportional(11.5), theme::text_dim());

    if selected {
        p.rect_stroke(rect, radius, Stroke::new(2.0_f32, theme::accent()), StrokeKind::Inside);
    } else if hovered {
        p.rect_stroke(rect, radius, Stroke::new(1.0_f32, theme::border()), StrokeKind::Inside);
    }
}
