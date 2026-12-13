//! Dialogs and secondary windows: add/edit model, remove confirmation,
//! cross-register groups, disk usage, settings, about; and the log panel.

use crate::app::{Action, App};
use crate::bridge::LogLevel;
use crate::settings;
use crate::{theme, util};
use eframe::egui::{self, text::LayoutJob, Color32, FontId, RichText, TextFormat, Ui};
use sm_core::control::SiteSummary;
use sm_core::BotState;
use std::time::Duration;

/// Usernames from free text: split on whitespace, commas and semicolons.
/// A pasted profile URL contributes its last path segment.
pub fn parse_usernames(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in text.split(|c: char| c.is_whitespace() || c == ',' || c == ';') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let name = if tok.contains("://") {
            tok.split(['?', '#']).next().unwrap_or(tok).trim_end_matches('/').rsplit('/').next().unwrap_or("")
        } else {
            tok
        };
        if !name.is_empty() && !out.iter().any(|x| x == name) {
            out.push(name.to_owned());
        }
    }
    out
}

/// Site picker with a type-to-filter box. Returns true when changed.
pub fn site_picker(ui: &mut Ui, id: &str, sites: &[SiteSummary], value: &mut String, filter: &mut String) -> bool {
    let mut changed = false;
    let current = sites.iter().find(|s| &s.slug == value);
    let text = match current {
        Some(s) => RichText::new(&s.name).color(theme::site_color(s.color)),
        None if value.is_empty() => RichText::new("Pick a site"),
        None => RichText::new(value.as_str()),
    };
    egui::ComboBox::from_id_salt(id).selected_text(text).width(220.0).height(360.0).show_ui(ui, |ui| {
        ui.add(egui::TextEdit::singleline(filter).hint_text("Type to filter…").desired_width(200.0)).request_focus();
        let needle = filter.to_lowercase();
        for s in sites {
            if !needle.is_empty() && !s.name.to_lowercase().contains(&needle) && !s.slug.to_lowercase().contains(&needle) {
                continue;
            }
            let label = RichText::new(format!("{}  ({})", s.name, s.slug)).color(theme::site_color(s.color));
            if ui.selectable_label(&s.slug == value, label).clicked() {
                *value = s.slug.clone();
                filter.clear();
                changed = true;
                ui.close();
            }
        }
    });
    changed
}

fn level_color(l: LogLevel) -> Color32 {
    match l {
        LogLevel::Trace => theme::text_faint(),
        LogLevel::Debug => theme::text_dim(),
        LogLevel::Info => theme::green(),
        LogLevel::Warn => theme::yellow(),
        LogLevel::Error => theme::red(),
    }
}

impl App {
    pub fn windows(&mut self, ctx: &egui::Context) {
        self.add_dialog(ctx);
        self.edit_dialog(ctx);
        self.group_dialog_ui(ctx);
        self.confirm_remove_ui(ctx);
        self.settings_window(ctx);
        self.groups_window(ctx);
        self.disk_window(ctx);
        self.about_window(ctx);
        self.live_window_ui(ctx);
    }

    fn add_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.add else { return };
        let mut open = true;
        let mut submit = false;
        let mut cancel = false;
        egui::Window::new("Add model")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -60.0])
            .show(ctx, |ui| {
                egui::Grid::new("add_grid").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                    ui.label("Site");
                    site_picker(ui, "add_site", &self.model.sites, &mut d.site, &mut d.site_filter);
                    ui.end_row();
                    ui.label("Username");
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut d.usernames)
                            .hint_text("name, several names, or a profile URL")
                            .desired_width(320.0),
                    );
                    if std::mem::take(&mut d.focus) {
                        r.request_focus();
                    }
                    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        submit = true;
                    }
                    ui.end_row();
                    ui.label("");
                    ui.checkbox(&mut d.auto_start, "Start monitoring right away");
                    ui.end_row();
                });
                let names = parse_usernames(&d.usernames);
                if names.len() > 1 {
                    ui.label(theme::dim(format!("{} models will be added", names.len())).small());
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let ok = !names.is_empty() && !d.site.is_empty();
                    if ui.add_enabled(ok, theme::accent_button("Add")).clicked() {
                        submit = true;
                    }
                    if ui.button("Close").clicked() {
                        cancel = true;
                    }
                });
            });
        if submit {
            let names = parse_usernames(&d.usernames);
            if !names.is_empty() && !d.site.is_empty() {
                let a = Action::Add { usernames: names, site: d.site.clone(), auto_start: d.auto_start };
                // Stay open for the next name, like the old dialog.
                d.usernames.clear();
                d.focus = true;
                self.dispatch(a);
            }
        }
        if cancel || !open {
            self.add = None;
        }
    }

    fn edit_dialog(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.edit else { return };
        let mut open = true;
        let mut save = false;
        let mut cancel = false;
        egui::Window::new(format!("Edit {}", d.old.username))
            .id(egui::Id::new("edit_model"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -60.0])
            .show(ctx, |ui| {
                egui::Grid::new("edit_grid").num_columns(2).spacing([12.0, 10.0]).show(ui, |ui| {
                    ui.label("Site");
                    site_picker(ui, "edit_site", &self.model.sites, &mut d.site, &mut d.site_filter);
                    ui.end_row();
                    ui.label("Username");
                    let r = ui.add(egui::TextEdit::singleline(&mut d.username).desired_width(280.0));
                    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        save = true;
                    }
                    ui.end_row();
                });
                ui.label(theme::dim("Recordings already on disk keep their old folder.").small());
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let changed = d.username.trim() != d.old.username || d.site != d.old.site;
                    if ui.add_enabled(changed && !d.username.trim().is_empty(), theme::accent_button("Save")).clicked() {
                        save = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if save && !d.username.trim().is_empty() && (d.username.trim() != d.old.username || d.site != d.old.site) {
            let a = Action::Edit { old: d.old.clone(), new_user: d.username.trim().to_owned(), new_site: d.site.clone() };
            self.edit = None;
            self.dispatch(a);
        } else if cancel || !open {
            self.edit = None;
        }
    }

    fn group_dialog_ui(&mut self, ctx: &egui::Context) {
        let Some(d) = &mut self.group_dialog else { return };
        let mut open = true;
        let mut create = false;
        let mut cancel = false;
        egui::Window::new("Create cross-register group")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, -60.0])
            .show(ctx, |ui| {
                ui.label(theme::dim("One person on several sites: the group records whichever account is live,\nin the order below."));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label("Group name");
                    ui.add(egui::TextEdit::singleline(&mut d.name).desired_width(240.0));
                });
                ui.add_space(4.0);
                let mut up = None;
                let mut del = None;
                for (i, m) in d.members.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(theme::dim(format!("{}.", i + 1)));
                        theme::tag(ui, &m.site, self.model.site_color(&m.site));
                        ui.label(&m.username);
                        if i > 0 && ui.small_button("⬆").clicked() {
                            up = Some(i);
                        }
                        if ui.small_button("✖").clicked() {
                            del = Some(i);
                        }
                    });
                }
                if let Some(i) = up {
                    d.members.swap(i, i - 1);
                }
                if let Some(i) = del {
                    d.members.remove(i);
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let ok = !d.name.trim().is_empty() && !d.members.is_empty();
                    if ui.add_enabled(ok, theme::accent_button("Create")).clicked() {
                        create = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if create {
            let members = d.members.iter().map(|m| (m.site.clone(), m.username.clone())).collect();
            let a = Action::CreateGroup { name: d.name.trim().to_owned(), members };
            self.group_dialog = None;
            self.dispatch(a);
        } else if cancel || !open {
            self.group_dialog = None;
        }
    }

    fn confirm_remove_ui(&mut self, ctx: &egui::Context) {
        let Some(list) = &self.confirm_remove else { return };
        let mut decision = None;
        let modal = egui::Modal::new(egui::Id::new("confirm_remove")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.heading(if list.len() == 1 { "Remove model?".to_owned() } else { format!("Remove {} models?", list.len()) });
            ui.add_space(4.0);
            egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                for r in list.iter().take(200) {
                    ui.horizontal(|ui| {
                        theme::tag(ui, &r.site, self.model.site_color(&r.site));
                        ui.label(&r.username);
                    });
                }
            });
            ui.label(theme::dim("Recordings on disk are kept.").small());
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.add(theme::danger_button("Remove")).clicked() {
                    decision = Some(true);
                }
                if ui.button("Cancel").clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                    decision = Some(false);
                }
            });
        });
        if modal.should_close() {
            decision.get_or_insert(false);
        }
        match decision {
            Some(true) => {
                let list = self.confirm_remove.take().unwrap_or_default();
                self.dispatch(Action::Remove(list));
            }
            Some(false) => self.confirm_remove = None,
            None => {}
        }
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let Some(st) = &mut self.settings else { return };
        let mut open = true;
        let mut outcome = settings::Outcome::None;
        egui::Window::new("Settings")
            .open(&mut open)
            .collapsible(false)
            .default_size([760.0, 600.0])
            .min_size([640.0, 380.0])
            .resizable(true)
            .show(ctx, |ui| {
                outcome = settings::show(ui, st, &self.model.sites, &self.bridge.rt);
            });
        match outcome {
            settings::Outcome::Save(cfg) => self.dispatch(Action::SaveConfig(cfg)),
            settings::Outcome::Import(json) => self.dispatch(Action::ImportPython(json)),
            settings::Outcome::None => {}
        }
        if !open {
            self.settings = None;
        }
    }

    /// Find the bot a group member refers to; members may name the site by
    /// slug or by display name.
    fn member_bot(&self, site: &str, username: &str) -> Option<&BotState> {
        self.model.bot(&sm_core::bot_id(username, site)).or_else(|| {
            self.model.snap.bots.iter().find(|b| b.username == username && (b.site_slug == site || b.site_name == site))
        })
    }

    fn groups_window(&mut self, ctx: &egui::Context) {
        if !self.show_groups {
            return;
        }
        let mut open = true;
        let mut actions = Vec::new();
        let selected = self.selected_refs();
        egui::Window::new("Cross-register groups")
            .open(&mut open)
            .default_size([560.0, 520.0])
            .min_size([460.0, 260.0])
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label(theme::dim("A group ties the accounts one person has on different sites together. Only one of them is recorded at a time; the first member that is live wins."));
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.groups_ui.new_name).hint_text("New group name").desired_width(200.0));
                    let ok = !self.groups_ui.new_name.trim().is_empty() && !selected.is_empty();
                    let label = format!("Create from selection ({})", selected.len());
                    if ui.add_enabled(ok, egui::Button::new(label)).on_disabled_hover_text("Select models in the table first and give the group a name").clicked() {
                        actions.push(Action::CreateGroup {
                            name: self.groups_ui.new_name.trim().to_owned(),
                            members: selected.iter().map(|m| (m.site.clone(), m.username.clone())).collect(),
                        });
                        self.groups_ui.new_name.clear();
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    if self.model.snap.groups.is_empty() {
                        ui.label(theme::dim("No groups yet."));
                    }
                    for g in &self.model.snap.groups {
                        let state = self.model.snap.group_states.iter().find(|s| s.group_name == g.group_name);
                        ui.push_id(&g.group_name, |ui| {
                            theme::card().show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(&g.group_name).strong().size(15.0));
                                    if let Some(s) = state {
                                        if s.recording {
                                            theme::chip(ui, "Recording", theme::red());
                                        } else if s.running {
                                            theme::chip(ui, "Running", theme::green());
                                        } else {
                                            theme::chip(ui, "Stopped", theme::text_faint());
                                        }
                                        if !s.active_username.is_empty() {
                                            ui.label(theme::dim(format!("active: {} on {}", s.active_username, s.active_site)).small());
                                        }
                                    }
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        if ui.small_button("🗑").on_hover_text("Delete the group (models are kept)").clicked() {
                                            actions.push(Action::RemoveGroup(g.group_name.clone()));
                                        }
                                        if ui.small_button("⏹ Stop").clicked() {
                                            actions.push(Action::StopGroup(g.group_name.clone()));
                                        }
                                        if ui.small_button("▶ Start").clicked() {
                                            actions.push(Action::StartGroup(g.group_name.clone()));
                                        }
                                    });
                                });
                                if g.link_recording || g.link_status {
                                    ui.horizontal(|ui| {
                                        if g.link_recording {
                                            theme::tag(ui, "linked recording", theme::text_dim());
                                        }
                                        if g.link_status {
                                            theme::tag(ui, "linked status", theme::text_dim());
                                        }
                                    });
                                }
                                for (i, (site, user)) in g.members.iter().enumerate() {
                                    ui.horizontal(|ui| {
                                        let active = state.is_some_and(|s| s.active_pairing_idx == i as i32);
                                        ui.label(if i == 0 { RichText::new("★").color(theme::yellow()) } else { theme::dim(format!("{}", i + 1)) })
                                            .on_hover_text(if i == 0 { "Primary" } else { "Fallback" });
                                        theme::tag(ui, site, self.model.site_color(site));
                                        ui.label(if active { RichText::new(user).strong() } else { RichText::new(user) });
                                        match self.member_bot(site, user) {
                                            Some(b) => {
                                                theme::chip(ui, theme::status_label(b.status, b.recording), theme::status_color(b.status, b.recording));
                                            }
                                            None => {
                                                ui.label(theme::dim("not monitored").small());
                                            }
                                        }
                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                            if ui.small_button("✖").on_hover_text("Remove from group").clicked() {
                                                actions.push(Action::RemoveFromGroup {
                                                    name: g.group_name.clone(),
                                                    site: site.clone(),
                                                    username: user.clone(),
                                                });
                                            }
                                            if i > 0 && ui.small_button("Make primary").clicked() {
                                                actions.push(Action::SetPrimary { name: g.group_name.clone(), idx: i });
                                            }
                                        });
                                    });
                                }
                                if !selected.is_empty() {
                                    let label = format!("Add selection ({})", selected.len());
                                    if ui.small_button(label).clicked() {
                                        actions.push(Action::Many(
                                            selected.iter().map(|m| Action::AddToGroup { name: g.group_name.clone(), bot: m.clone() }).collect(),
                                        ));
                                    }
                                }
                            });
                        });
                    }
                });
            });
        self.show_groups = open;
        for a in actions {
            self.dispatch(a);
        }
    }

    fn disk_window(&mut self, ctx: &egui::Context) {
        if !self.show_disk {
            return;
        }
        self.bridge.refresh_disk(Duration::from_secs(20));
        let mut open = true;
        let mut focus = None;
        egui::Window::new("Disk usage").open(&mut open).default_size([460.0, 480.0]).collapsible(false).show(ctx, |ui| {
            let disk = self.bridge.disk.lock().clone();
            match disk {
                Some((du, at)) => {
                    let used = du.total_bytes.saturating_sub(du.free_bytes);
                    let frac = if du.total_bytes > 0 { used as f32 / du.total_bytes as f32 } else { 0.0 };
                    let free_pct = (1.0 - frac) * 100.0;
                    let col = if free_pct < self.cfg.min_free_disk_percent { theme::red() } else if free_pct < self.cfg.min_free_disk_percent * 2.0 { theme::orange() } else { theme::accent() };
                    ui.add(egui::ProgressBar::new(frac).fill(col).text(format!(
                        "{} used of {} · {} free ({free_pct:.1}%)",
                        util::fmt_bytes(used),
                        util::fmt_bytes(du.total_bytes),
                        util::fmt_bytes(du.free_bytes)
                    )));
                    ui.add_space(4.0);
                    egui::Grid::new("du").num_columns(2).spacing([14.0, 5.0]).show(ui, |ui| {
                        ui.label(theme::dim("Downloads folder"));
                        ui.label(self.cfg.downloads_dir.to_string_lossy());
                        ui.end_row();
                        ui.label(theme::dim("Recordings"));
                        ui.label(format!("{} in {} files", util::fmt_bytes(du.download_dir_bytes), du.file_count));
                        ui.end_row();
                        ui.label(theme::dim("Stop recording below"));
                        ui.label(format!("{:.1}% free", self.cfg.min_free_disk_percent));
                        ui.end_row();
                    });
                    ui.horizontal(|ui| {
                        if self.bridge.disk_refreshing() {
                            ui.spinner();
                        } else if ui.small_button("⟳ Refresh").clicked() {
                            self.bridge.refresh_disk(Duration::ZERO);
                        }
                        ui.label(theme::dim(format!("measured {} s ago", at.elapsed().as_secs())).small());
                    });
                }
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Measuring…");
                    });
                }
            }
            ui.separator();
            ui.label(RichText::new("Largest models").color(theme::accent()).strong());
            let mut top: Vec<&BotState> = self.model.snap.bots.iter().filter(|b| b.total_bytes > 0).collect();
            top.sort_by_key(|b| std::cmp::Reverse(b.total_bytes));
            top.truncate(100);
            let max = top.first().map_or(1, |b| b.total_bytes.max(1));
            egui::ScrollArea::vertical().auto_shrink([false, false]).show_rows(ui, 22.0, top.len(), |ui, range| {
                for b in &top[range] {
                    ui.horizontal(|ui| {
                        let (rect, resp) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), egui::Sense::click());
                        let p = ui.painter_at(rect);
                        let mut bar = rect.shrink2(egui::vec2(0.0, 2.0));
                        bar.set_width(rect.width() * (b.total_bytes as f32 / max as f32));
                        p.rect_filled(bar, egui::CornerRadius::same(4), self.model.color(b).gamma_multiply(if resp.hovered() { 0.35 } else { 0.2 }));
                        p.text(rect.left_center() + egui::vec2(8.0, 0.0), egui::Align2::LEFT_CENTER, format!("{}  ·  {}", b.username, b.site_name), FontId::proportional(12.5), theme::text());
                        p.text(rect.right_center() - egui::vec2(8.0, 0.0), egui::Align2::RIGHT_CENTER, util::fmt_bytes(b.total_bytes), FontId::proportional(12.5), theme::text_dim());
                        if resp.clicked() {
                            focus = Some(b.id.clone());
                        }
                    });
                }
            });
        });
        if let Some(id) = focus {
            self.dispatch(Action::Details(id));
        }
        self.show_disk = open;
    }

    fn about_window(&mut self, ctx: &egui::Context) {
        if !self.show_about {
            return;
        }
        let mut open = true;
        egui::Window::new("About").open(&mut open).collapsible(false).resizable(false).anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0]).show(ctx, |ui| {
            ui.label(RichText::new("StreaMonitor").size(22.0).strong().color(theme::strong()));
            ui.label(theme::dim(format!("Version {}", env!("CARGO_PKG_VERSION"))));
            ui.add_space(6.0);
            ui.label(format!("{} sites supported · {} models monitored", self.model.sites.len(), self.model.snap.bots.len()));
            ui.label(theme::dim("Shortcuts: Ctrl+N add · Ctrl+F search · Ctrl+L log · Ctrl+D disk · Ctrl+, settings\nCtrl+A select all · Del remove · Esc clear selection").small());
        });
        self.show_about = open;
    }

    // ── Log panel ───────────────────────────────────────────────────

    pub fn log_panel(&mut self, ui: &mut Ui) {
        let lv = &mut self.log_view;
        let mut clear = false;
        let mut copy = false;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Log").strong());
            for (i, l) in [LogLevel::Trace, LogLevel::Debug, LogLevel::Info, LogLevel::Warn, LogLevel::Error].into_iter().enumerate() {
                let text = RichText::new(l.label()).small().color(if lv.levels[i] { level_color(l) } else { theme::text_faint() });
                if ui.selectable_label(lv.levels[i], text).clicked() {
                    lv.levels[i] = !lv.levels[i];
                }
            }
            ui.add(egui::TextEdit::singleline(&mut lv.filter).hint_text("Filter by source or text").desired_width(220.0));
            ui.checkbox(&mut lv.autoscroll, "Follow");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("✖").on_hover_text("Hide log (Ctrl+L)").clicked() {
                    self.show_log = false;
                }
                if ui.small_button("Clear").clicked() {
                    clear = true;
                }
                if ui.small_button("Copy").on_hover_text("Copy the filtered lines").clicked() {
                    copy = true;
                }
                ui.label(theme::dim(format!("{} lines", lv.filtered.len())).small());
            });
        });

        let mut logs = self.bridge.logs.lock();
        if clear {
            logs.clear();
        }
        // Re-filter only when lines arrived or the filter changed.
        let key = (lv.filter.to_lowercase(), lv.levels);
        if logs.generation != lv.seen_generation || key != lv.seen_filter {
            lv.seen_generation = logs.generation;
            lv.filtered.clear();
            let dropped = logs.dropped;
            for (i, line) in logs.lines.iter().enumerate() {
                if lv.levels[line.level as usize] && (key.0.is_empty() || line.haystack.contains(&key.0)) {
                    lv.filtered.push(dropped + i as u64);
                }
            }
            lv.seen_filter = key;
        }
        if copy {
            let mut out = String::new();
            for abs in &lv.filtered {
                if let Some(l) = logs.lines.get((abs - logs.dropped) as usize) {
                    out.push_str(&format!("{} {:5} [{}] {}\n", l.time, l.level.label(), l.target, l.message));
                }
            }
            ui.ctx().copy_text(out);
        }

        ui.add_space(4.0);
        let row_h = 18.0;
        let mono = FontId::monospace(12.0);
        ui.spacing_mut().item_spacing.y = 0.0;
        egui::ScrollArea::vertical()
            .id_salt("log_scroll")
            .auto_shrink([false, false])
            .stick_to_bottom(lv.autoscroll)
            .show_rows(ui, row_h, lv.filtered.len(), |ui, range| {
                for abs in &lv.filtered[range] {
                    let Some(l) = abs.checked_sub(logs.dropped).and_then(|i| logs.lines.get(i as usize)) else { continue };
                    let mut job = LayoutJob::default();
                    let fmt = |c: Color32| TextFormat { font_id: mono.clone(), color: c, ..Default::default() };
                    job.append(&l.time, 0.0, fmt(theme::text_faint()));
                    job.append(&format!(" {:5} ", l.level.label()), 0.0, fmt(level_color(l.level)));
                    if !l.target.is_empty() {
                        job.append(&format!("[{}] ", l.target), 0.0, fmt(theme::accent().gamma_multiply(0.8)));
                    }
                    job.append(&l.message, 0.0, fmt(if l.level == LogLevel::Error { theme::red() } else { theme::text() }));
                    ui.allocate_ui(egui::vec2(ui.available_width(), row_h), |ui| {
                        ui.add(egui::Label::new(job).truncate());
                    });
                }
            });
    }
}

#[cfg(test)]
mod tests {
    use super::parse_usernames;

    #[test]
    fn usernames() {
        assert_eq!(parse_usernames(" anna, bella;carla\ndora "), ["anna", "bella", "carla", "dora"]);
        assert_eq!(parse_usernames("https://site.example/model_one/?x=1"), ["model_one"]);
        assert_eq!(parse_usernames("a a  a"), ["a"]);
        assert!(parse_usernames("  ").is_empty());
    }
}
