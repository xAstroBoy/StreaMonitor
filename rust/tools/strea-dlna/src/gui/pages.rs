//! The six pages of the window.

use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Align, Color32, Layout, RichText, Ui, Vec2};

use super::theme as t;
use super::{ago, clock, describe, file_name, Act, App, Cat, Page};
use crate::config::LiveMode;
use crate::metrics::{device_name, human_bytes, human_rate, Health, Level, StreamStats};
use crate::streamonitor::SmStatus;

fn scroll(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        ui.set_width(ui.available_width() - 6.0);
        add(ui);
        ui.add_space(12.0);
    });
}

fn section(ui: &mut Ui, title: &str) {
    ui.add_space(14.0);
    ui.label(RichText::new(title).size(15.0).strong());
    ui.add_space(4.0);
}

/// Friendly placeholder for an empty list.
fn empty(ui: &mut Ui, title: &str, hint: &str) {
    t::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.add_space(10.0);
        ui.vertical_centered(|ui| {
            ui.label(RichText::new(title).size(15.0).color(t::TEXT_DIM));
            ui.label(t::faint(hint));
        });
        ui.add_space(10.0);
    });
}

fn truncated(ui: &mut Ui, text: RichText) -> egui::Response {
    ui.add(egui::Label::new(text).truncate())
}

/// One dashboard tile: caption, big value, a line of detail.
fn stat(ui: &mut Ui, caption: &str, value: &str, color: Color32, detail: impl FnOnce(&mut Ui)) {
    t::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.set_min_height(86.0);
        t::caption(ui, caption);
        ui.label(RichText::new(value).size(30.0).strong().color(color));
        detail(ui);
    });
}

fn primary_button(text: &str, big: bool) -> egui::Button<'static> {
    let b = egui::Button::new(RichText::new(text).color(Color32::WHITE).strong().size(if big { 15.0 } else { 13.5 })).fill(t::ACCENT.gamma_multiply(0.85));
    if big {
        b.min_size(Vec2::new(150.0, 38.0))
    } else {
        b
    }
}

fn sort_streams(streams: &[Arc<StreamStats>], stall_after: Duration) -> (Vec<Arc<StreamStats>>, Vec<Arc<StreamStats>>) {
    let (mut active, mut done): (Vec<_>, Vec<_>) = streams.iter().cloned().partition(|s| !s.is_finished());
    // trouble first, then newest
    active.sort_by_key(|s| (!matches!(s.health(stall_after), Health::StalledClient | Health::StalledDisk), std::cmp::Reverse(s.id)));
    done.sort_by_key(|s| std::cmp::Reverse(s.id));
    (active, done)
}

/// Full stream card: who, what, where in the file, how fast, and why it is
/// (not) moving.
fn stream_card(ui: &mut Ui, s: &StreamStats, stall_after: Duration) {
    let health = s.health(stall_after);
    let (label, color, why) = describe(health, s);
    let stalled = matches!(health, Health::StalledClient | Health::StalledDisk);
    let mut frame = t::card();
    if stalled {
        frame = frame.stroke(egui::Stroke::new(1.0_f32, t::RED.gamma_multiply(0.7)));
    }
    frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let spark_w = 190.0;
            let left_w = (ui.available_width() - spark_w - 16.0).max(200.0);
            ui.vertical(|ui| {
                ui.set_width(left_w);
                ui.horizontal(|ui| {
                    ui.label(RichText::new(device_name(&s.user_agent)).strong());
                    ui.label(t::dim(s.client.to_string())).on_hover_text(if s.user_agent.is_empty() { "no User-Agent sent" } else { s.user_agent.as_str() });
                    if s.live {
                        t::tag(ui, "LIVE", t::RED);
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        t::chip(ui, label, color);
                    });
                });
                truncated(ui, RichText::new(file_name(&s.path)).size(15.0)).on_hover_text(s.path.display().to_string());
                ui.add_space(2.0);
                let (pos, len) = (s.position(), s.file_len.load(Relaxed).max(s.position()));
                t::progress(ui, if len > 0 { pos as f32 / len as f32 } else { 0.0 }, color, left_w);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 14.0;
                    ui.label(t::dim(format!("at {} of {}", human_bytes(pos), human_bytes(len)))).on_hover_text(if s.live { "Position in the file. The file is still growing." } else { "Position in the file." });
                    ui.label(t::dim(format!("{} sent", human_bytes(s.bytes_sent.load(Relaxed)))));
                    ui.label(t::dim(format!("running {}", clock(s.age()))));
                    if !s.is_finished() {
                        ui.label(t::dim(format!("last data {}", ago(s.idle()))));
                    }
                });
                ui.label(RichText::new(why).size(12.5).color(if stalled { t::RED } else { t::TEXT_DIM }));
            });
            ui.vertical(|ui| {
                t::sparkline(ui, &s.history(), color, Vec2::new(spark_w, 48.0));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(if s.is_finished() { "ended".to_owned() } else { human_rate(s.rate_bps.load(Relaxed) as f64) }).strong());
                    ui.label(t::faint("last 2 min"));
                });
            });
        });
    });
}

/// One-line version for the dashboard.
fn stream_row(ui: &mut Ui, s: &StreamStats, stall_after: Duration) {
    let (label, color, why) = describe(s.health(stall_after), s);
    t::card().inner_margin(egui::Margin::symmetric(14, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_sized([86.0, 18.0], egui::Label::new(RichText::new(human_rate(s.rate_bps.load(Relaxed) as f64)).strong()));
                t::sparkline(ui, &s.history(), color, Vec2::new(130.0, 26.0));
                t::chip(ui, label, color).on_hover_text(why);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add_sized([130.0, 18.0], egui::Label::new(RichText::new(device_name(&s.user_agent)).strong()).truncate().halign(Align::Min));
                    truncated(ui, RichText::new(file_name(&s.path))).on_hover_text(s.path.display().to_string());
                });
            });
        });
    });
    ui.add_space(2.0);
}

impl App {
    pub(crate) fn dashboard(&mut self, ui: &mut Ui, streams: &[Arc<StreamStats>], stall_after: Duration, active: usize, stalled: usize, rate: f64) {
        t::page_header(ui, "Dashboard", "What the server is doing right now.");
        let snap = self.snap.clone();
        scroll(ui, |ui| {
            ui.columns(4, |c| {
                let ok = self.banner.is_none();
                stat(&mut c[0], "Server", if ok { "Running" } else { "Not listening" }, if ok { t::GREEN } else { t::RED }, |ui| {
                    ui.label(t::dim(format!("{}   up {}", self.engine.base_url(), clock(self.engine.started.elapsed()))));
                });
                stat(&mut c[1], "Active streams", &active.to_string(), if active > 0 { t::TEXT } else { t::TEXT_DIM }, |ui| {
                    ui.label(t::dim(format!("{} total", human_rate(rate))));
                });
                stat(&mut c[2], "Stalled", &stalled.to_string(), if stalled > 0 { t::RED } else { t::TEXT_DIM }, |ui| {
                    if stalled > 0 {
                        if ui.link(RichText::new("See why on Streams & clients").color(t::RED)).clicked() {
                            self.page = Page::Streams;
                        }
                    } else {
                        ui.label(t::dim("Nothing is stuck"));
                    }
                });
                stat(&mut c[3], "Live recordings", &snap.live.len().to_string(), if snap.live.is_empty() { t::TEXT_DIM } else { t::TEXT }, |ui| {
                    ui.label(t::dim(match &snap.sm {
                        SmStatus::Connected { recording, .. } => format!("StreaMonitor reports {recording} recording"),
                        SmStatus::Disabled => "Detected by file growth".to_owned(),
                        SmStatus::Connecting => "Connecting to StreaMonitor".to_owned(),
                        SmStatus::Error(_) => "StreaMonitor unreachable; using file growth".to_owned(),
                    }));
                });
            });

            section(ui, "Active streams");
            let (act, _) = sort_streams(streams, stall_after);
            if act.is_empty() {
                empty(ui, "Nobody is watching", "Streams appear here as soon as a player opens a video.");
            }
            for s in act.iter().take(8) {
                stream_row(ui, s, stall_after);
            }
            if act.len() > 8 && ui.link(format!("and {} more", act.len() - 8)).clicked() {
                self.page = Page::Streams;
            }

            ui.columns(2, |c| {
                section(&mut c[0], "Library");
                t::card().show(&mut c[0], |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(74.0);
                    let enabled = snap.folders.iter().filter(|f| f.enabled).count();
                    ui.label(RichText::new(format!("{} videos", snap.total_items)).size(18.0).strong());
                    ui.label(t::dim(format!("in {} of {} folders", enabled, snap.folders.len())));
                    let missing = snap.folders.iter().filter(|f| f.enabled && !f.exists).count();
                    if snap.scanning {
                        t::chip(ui, "Scanning", t::YELLOW);
                    } else if missing > 0 {
                        t::chip(ui, &format!("{missing} folder(s) missing"), t::ORANGE);
                    } else if snap.folders.is_empty() {
                        if ui.link("Add a folder to share").clicked() {
                            self.page = Page::Library;
                        }
                    } else {
                        t::chip(ui, "Up to date", t::GREEN);
                    }
                });
                section(&mut c[1], "Recent problems");
                t::card().show(&mut c[1], |ui| {
                    ui.set_width(ui.available_width());
                    ui.set_min_height(74.0);
                    let mut any = false;
                    for l in self.logs.iter().rev().filter(|l| l.level != Level::Info).take(4) {
                        any = true;
                        ui.horizontal(|ui| {
                            ui.label(t::faint(&l.time[..8]));
                            truncated(ui, RichText::new(&l.text).size(12.5).color(if l.level == Level::Error { t::RED } else { t::ORANGE })).on_hover_text(&l.text);
                        });
                    }
                    if !any {
                        ui.label(t::dim("No warnings or errors."));
                    }
                });
            });
        });
    }

    pub(crate) fn live_page(&mut self, ui: &mut Ui) {
        t::page_header(ui, "Live recordings", "Files that are still being written. Players can open them and watch from the start.");
        let snap = self.snap.clone();
        scroll(ui, |ui| {
            if snap.live.is_empty() {
                empty(ui, "Nothing is recording", "A file shows up here while StreaMonitor reports it as recording, or while it keeps growing.");
            }
            for row in &snap.live {
                t::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let size = Vec2::new(224.0, 126.0);
                        match self.thumbs.get(&row.file.path) {
                            Some(tex) => {
                                ui.add(egui::Image::new(tex).fit_to_exact_size(size).corner_radius(6));
                            }
                            None => {
                                let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                                ui.painter().rect_filled(rect, 6, t::BG);
                                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, "loading preview", egui::FontId::proportional(12.0), t::TEXT_FAINT);
                            }
                        }
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(&row.model).size(18.0).strong());
                                if !row.site.is_empty() {
                                    t::tag(ui, &row.site, t::PURPLE);
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    t::chip(ui, "LIVE", t::RED).on_hover_text(if row.file.api { "StreaMonitor reports this file as recording." } else { "Detected because the file keeps growing." });
                                });
                            });
                            truncated(ui, t::dim(file_name(Path::new(&row.file.path)))).on_hover_text(&row.file.path);
                            ui.add_space(8.0);
                            let watchers = self.watchers(&row.file.path);
                            let duration = row.created.and_then(|c| c.elapsed().ok()).map_or("unknown".to_owned(), clock);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 34.0;
                                let field = |ui: &mut Ui, k: &str, v: String, color: Color32| {
                                    ui.vertical(|ui| {
                                        t::caption(ui, k);
                                        ui.label(RichText::new(v).size(15.0).color(color));
                                    });
                                };
                                field(ui, "Duration", duration, t::TEXT);
                                field(ui, "Size", human_bytes(row.file.size), t::TEXT);
                                field(ui, "Growth", human_rate(row.file.rate_bps), t::TEXT);
                                field(ui, "Watchers", watchers.to_string(), if watchers > 0 { t::GREEN } else { t::TEXT_DIM });
                                field(ui, "Last write", ago(row.file.since_growth), t::TEXT);
                            });
                        });
                    });
                });
                ui.add_space(4.0);
            }
        });
    }

    pub(crate) fn streams_page(&mut self, ui: &mut Ui, streams: &[Arc<StreamStats>], stall_after: Duration) {
        t::page_header(ui, "Streams & clients", "Every video being sent, and whether the player, the disk or the recording is setting the pace.");
        let (active, done) = sort_streams(streams, stall_after);
        scroll(ui, |ui| {
            if active.is_empty() {
                empty(ui, "No active streams", "Open a video on a player and it appears here.");
            }
            for s in &active {
                stream_card(ui, s, stall_after);
                ui.add_space(4.0);
            }
            if !done.is_empty() {
                section(ui, "Recently finished");
                for s in done.iter().take(12) {
                    let (_, color, why) = describe(s.health(stall_after), s);
                    t::card().inner_margin(egui::Margin::symmetric(14, 7)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                t::chip(ui, "Finished", color);
                                ui.label(t::dim(format!("{} in {}", human_bytes(s.bytes_sent.load(Relaxed)), clock(s.age()))));
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    ui.add_sized([130.0, 18.0], egui::Label::new(t::dim(device_name(&s.user_agent))).truncate().halign(Align::Min));
                                    truncated(ui, RichText::new(file_name(&s.path))).on_hover_text(format!("{}\n{why}", s.path.display()));
                                    ui.label(t::faint(why));
                                });
                            });
                        });
                    });
                    ui.add_space(1.0);
                }
            }

            section(ui, "Devices seen on the network");
            let mut clients = self.engine.hub.clients();
            clients.sort_by_key(|c| c.last_seen.elapsed());
            if clients.is_empty() {
                empty(ui, "No device has talked to the server yet", "Players show up after they search the network (SSDP) or browse the library.");
            } else {
                t::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let w = ui.available_width();
                    let cols = [0.20, 0.13, 0.11, 0.08, 0.16, 0.16, 0.16].map(|f| (w * f).max(60.0));
                    let cell = |ui: &mut Ui, i: usize, text: RichText, tip: &str| {
                        let r = ui.add_sized([cols[i] - 8.0, 20.0], egui::Label::new(text).truncate().halign(Align::Min));
                        if !tip.is_empty() {
                            r.on_hover_text(tip);
                        }
                    };
                    ui.horizontal(|ui| {
                        for (i, h) in ["Device", "Address", "Last seen", "Requests", "Last search (SSDP)", "Last browse (SOAP)", "Last download"].into_iter().enumerate() {
                            cell(ui, i, RichText::new(h.to_uppercase()).color(t::TEXT_FAINT).size(10.5).strong(), "");
                        }
                    });
                    for c in &clients {
                        ui.separator();
                        ui.horizontal(|ui| {
                            let last = |v: &Option<(std::time::Instant, String)>| match v {
                                Some((at, what)) => (RichText::new(ago(at.elapsed())), what.clone()),
                                None => (t::faint("never"), String::new()),
                            };
                            cell(ui, 0, RichText::new(&c.device).strong(), &c.user_agent);
                            cell(ui, 1, t::dim(c.ip.to_string()), "");
                            cell(ui, 2, RichText::new(ago(c.last_seen.elapsed())), "");
                            cell(ui, 3, RichText::new(c.requests.to_string()), "");
                            for (i, v) in [&c.last_ssdp, &c.last_soap, &c.last_http].into_iter().enumerate() {
                                let (text, tip) = last(v);
                                cell(ui, 4 + i, text, &tip);
                            }
                        });
                    }
                });
            }
        });
    }

    pub(crate) fn library_page(&mut self, ui: &mut Ui) {
        t::page_header(ui, "Library folders", "Folders whose videos are offered to players. Changes apply at once; no restart needed.");
        let snap = self.snap.clone();
        let mut acts = Vec::new();
        ui.horizontal(|ui| {
            if ui.add(primary_button("+  Add folder", true)).on_hover_text("Choose one or more folders to share").clicked() {
                acts.push(Act::PickFolders);
            }
            if ui.add(egui::Button::new("Rescan all").min_size(Vec2::new(0.0, 38.0))).clicked() {
                acts.push(Act::Rescan(None));
            }
            if let Some(dir) = snap.sm_downloads.as_ref().filter(|d| !snap.cfg.has_folder(d)) {
                if ui.add(egui::Button::new("Add StreaMonitor downloads folder").min_size(Vec2::new(0.0, 38.0))).on_hover_text(dir.display().to_string()).clicked() {
                    acts.push(Act::Add(dir.clone()));
                }
            }
            ui.label(t::dim("or drag folders onto this window"));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(t::dim(format!("{} videos in {} folders", snap.total_items, snap.folders.len())));
            });
        });
        ui.add_space(10.0);
        scroll(ui, |ui| {
            if snap.folders.is_empty() {
                empty(ui, "No folders shared yet", "Press Add folder, or drop a folder anywhere on this window.");
            }
            for f in &snap.folders {
                t::card().show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let mut on = f.enabled;
                        if t::toggle(ui, &mut on).on_hover_text(if f.enabled { "Shared. Click to hide this folder from players." } else { "Hidden. Click to share this folder." }).changed() {
                            acts.push(Act::Enable(f.path.clone(), on));
                        }
                        ui.add_space(6.0);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ui.add(egui::Button::new(RichText::new("Remove").color(t::RED))).on_hover_text("Stop sharing this folder. Files on disk are not touched.").clicked() {
                                self.confirm_remove = Some(f.path.clone());
                            }
                            if ui.add_enabled(f.enabled && !f.scanning, egui::Button::new("Rescan")).clicked() {
                                acts.push(Act::Rescan(Some(f.path.clone())));
                            }
                            ui.add_space(10.0);
                            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                                ui.horizontal(|ui| {
                                    truncated(ui, RichText::new(f.path.display().to_string()).size(15.0).strong().color(if f.enabled { t::TEXT } else { t::TEXT_DIM }));
                                });
                                ui.horizontal(|ui| {
                                    if !f.enabled {
                                        t::chip(ui, "Disabled", t::GREY);
                                    } else if !f.exists {
                                        t::chip(ui, "Folder not found", t::RED).on_hover_text("The drive may be unplugged or the share offline. It is rescanned automatically when it returns.");
                                    } else if f.scanning {
                                        t::chip(ui, &format!("Scanning: {} videos in {} folders so far", f.scan_files, f.scan_dirs), t::YELLOW);
                                    } else if !f.scanned {
                                        t::chip(ui, "Waiting to scan", t::YELLOW);
                                    } else if f.watched {
                                        t::chip(ui, "Watching for changes", t::GREEN).on_hover_text("New, renamed and deleted files show up on players within a few seconds.");
                                    } else {
                                        t::chip(ui, "Scanned", t::ACCENT).on_hover_text("Change notifications are not available for this folder; it is rescanned periodically.");
                                    }
                                    if f.enabled && f.scanned {
                                        ui.label(RichText::new(format!("{} videos", f.items)).strong());
                                    }
                                    if let Some(at) = f.last_scan {
                                        let since = (chrono::Local::now() - at).to_std().unwrap_or_default();
                                        ui.label(t::dim(format!("scanned {} in {:.1} s", ago(since), f.scan_took.as_secs_f64())));
                                    }
                                    if !f.errors.is_empty() {
                                        t::chip(ui, &format!("{} scan errors", f.errors.len()), t::ORANGE).on_hover_text(f.errors.iter().take(15).cloned().collect::<Vec<_>>().join("\n"));
                                    }
                                });
                            });
                        });
                    });
                });
                ui.add_space(4.0);
            }
        });
        for a in acts {
            self.run(a);
        }
    }

    pub(crate) fn confirm_remove_ui(&mut self, ctx: &egui::Context) {
        let Some(path) = self.confirm_remove.clone() else { return };
        let mut decision = None;
        let modal = egui::Modal::new(egui::Id::new("confirm_remove")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Stop sharing this folder?");
            ui.add_space(4.0);
            ui.label(RichText::new(path.display().to_string()).strong());
            ui.label(t::dim("Players will no longer see its videos. Nothing is deleted from disk."));
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new(RichText::new("Remove").color(Color32::WHITE).strong()).fill(t::RED.gamma_multiply(0.75))).clicked() {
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
        if let Some(yes) = decision {
            self.confirm_remove = None;
            if yes {
                self.run(Act::Remove(path));
            }
        }
    }

    pub(crate) fn logs_page(&mut self, ui: &mut Ui) {
        t::page_header(ui, "Logs", "Requests with their latency, network discovery traffic, stream starts and ends, and server messages.");
        ui.horizontal(|ui| {
            for (i, cat) in Cat::ALL.into_iter().enumerate() {
                if t::filter_pill(ui, cat.label(), cat.color(), self.filter.cats[i]).clicked() {
                    self.filter.cats[i] = !self.filter.cats[i];
                }
            }
            ui.add_space(10.0);
            for (lvl, label, color) in [(0, "All levels", t::GREY), (1, "Warnings", t::ORANGE), (2, "Errors", t::RED)] {
                if t::filter_pill(ui, label, color, self.filter.min_level == lvl).clicked() {
                    self.filter.min_level = lvl;
                }
            }
            ui.add_space(10.0);
            ui.add(egui::TextEdit::singleline(&mut self.filter.search).hint_text("Search").desired_width(200.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Clear").clicked() {
                    self.logs.clear();
                    self.log_gen += 1;
                }
                ui.checkbox(&mut self.filter.follow, "Follow");
            });
        });
        ui.add_space(8.0);
        self.refilter();
        let total = self.filter.rows.len();
        t::card().inner_margin(egui::Margin::symmetric(6, 6)).fill(t::PANEL).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.set_min_height(ui.available_height());
            if total == 0 {
                ui.centered_and_justified(|ui| ui.label(t::dim(if self.logs.is_empty() { "Nothing logged yet." } else { "No line matches the filters." })));
                return;
            }
            let row_h = 21.0;
            let mono = egui::FontId::monospace(12.5);
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::vertical().auto_shrink([false, false]).stick_to_bottom(self.filter.follow).show_rows(ui, row_h, total, |ui, range| {
                for i in range {
                    let Some(l) = self.logs.get(self.filter.rows[i] as usize) else { continue };
                    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), egui::Sense::hover());
                    let p = ui.painter_at(rect);
                    if resp.hovered() {
                        p.rect_filled(rect, 3, t::SURFACE);
                    }
                    let y = rect.center().y;
                    let color = match l.level {
                        Level::Info => t::TEXT,
                        Level::Warn => t::ORANGE,
                        Level::Error => t::RED,
                    };
                    p.text(egui::pos2(rect.left() + 6.0, y), egui::Align2::LEFT_CENTER, &l.time, mono.clone(), t::TEXT_FAINT);
                    p.text(egui::pos2(rect.left() + 104.0, y), egui::Align2::LEFT_CENTER, l.cat.label(), egui::FontId::proportional(11.0), l.cat.color());
                    let mut right = rect.right() - 8.0;
                    if !l.extra.is_empty() {
                        let r = p.text(egui::pos2(right, y), egui::Align2::RIGHT_CENTER, &l.extra, mono.clone(), t::TEXT_DIM);
                        right = r.left() - 10.0;
                    }
                    let text_rect = egui::Rect::from_min_max(egui::pos2(rect.left() + 162.0, rect.top()), egui::pos2(right, rect.bottom()));
                    ui.painter_at(text_rect).text(text_rect.left_center(), egui::Align2::LEFT_CENTER, &l.text, mono.clone(), color);
                    resp.on_hover_text(&l.text);
                }
            });
        });
    }

    pub(crate) fn settings_page(&mut self, ui: &mut Ui) {
        t::page_header(ui, "Settings", "Saved to the configuration file when you press Apply.");
        let dirty = self.draft.build() != self.draft_base;
        ui.horizontal(|ui| {
            if ui.add_enabled(dirty, primary_button("Apply", false)).clicked() {
                self.apply_settings();
            }
            if ui.add_enabled(dirty, egui::Button::new("Revert")).clicked() {
                self.draft = super::SettingsDraft::from(&self.draft_base);
            }
            if dirty {
                t::chip(ui, "Unsaved changes", t::YELLOW);
            }
            if let Some(p) = self.engine.config_path() {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    truncated(ui, t::faint(p.display().to_string())).on_hover_text("Configuration file");
                });
            }
        });
        ui.add_space(10.0);
        let sm_status = self.snap.sm.clone();
        let live_port = self.engine.port();
        let d = &mut self.draft;
        let group = |ui: &mut Ui, title: &str, body: &mut dyn FnMut(&mut Ui)| {
            t::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).size(15.0).strong());
                ui.add_space(6.0);
                egui::Grid::new(title).num_columns(3).spacing([16.0, 9.0]).show(ui, body);
            });
            ui.add_space(6.0);
        };
        fn row(ui: &mut Ui, label: &str, help: &str, add: impl FnOnce(&mut Ui)) {
            ui.add_sized([190.0, 20.0], egui::Label::new(label).halign(Align::Min));
            ui.horizontal(add);
            ui.label(t::faint(help));
            ui.end_row();
        }
        fn secs(v: &mut u64, range: std::ops::RangeInclusive<u64>) -> egui::DragValue<'_> {
            egui::DragValue::new(v).range(range).suffix(" s")
        }
        scroll(ui, |ui| {
            group(ui, "Server", &mut |ui| {
                row(ui, "Name shown on players", "Applies after a restart.", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.cfg.name).desired_width(240.0));
                });
                let port_help = if d.cfg.port != live_port { format!("Now on {live_port}; the new port applies after a restart.") } else { "Applies after a restart.".to_owned() };
                row(ui, "HTTP port", &port_help, |ui| {
                    ui.add(egui::DragValue::new(&mut d.cfg.port).range(1..=65535));
                });
                row(ui, "Announce on the network", "SSDP discovery, so players find the server by themselves.", |ui| {
                    t::toggle(ui, &mut d.cfg.ssdp);
                });
                row(ui, "Favorites folder", "Where a player's \"favorite\" action places its link.", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.favorites).desired_width(240.0));
                });
            });
            group(ui, "Streaming", &mut |ui| {
                row(ui, "Flag a stream as stalled after", "No progress for this long turns the stream red.", |ui| {
                    ui.add(secs(&mut d.cfg.stall_secs, 1..=120));
                });
                row(ui, "Largest read / send chunk", "Bigger is smoother for large files over Wi-Fi.", |ui| {
                    ui.add(egui::DragValue::new(&mut d.cfg.chunk_kib).range(64..=8192).suffix(" KiB"));
                });
                row(ui, "Full rescan every", "Safety net next to the file watcher. 0 = never.", |ui| {
                    ui.add(egui::DragValue::new(&mut d.cfg.rescan_minutes).range(0..=1440).suffix(" min"));
                });
            });
            group(ui, "Live recordings", &mut |ui| {
                row(ui, "How growing files are served", "Automatic suits both seeking players and plain downloads.", |ui| {
                    let name = |m: LiveMode| match m {
                        LiveMode::Auto => "Automatic",
                        LiveMode::Chunked => "Always follow the file (no size)",
                        LiveMode::VirtualSize => "Always advertise a large size",
                    };
                    egui::ComboBox::from_id_salt("live_mode").selected_text(name(d.cfg.live.mode)).width(240.0).show_ui(ui, |ui| {
                        for m in [LiveMode::Auto, LiveMode::Chunked, LiveMode::VirtualSize] {
                            ui.selectable_value(&mut d.cfg.live.mode, m, name(m));
                        }
                    });
                });
                row(ui, "End a stream when the file is quiet for", "After the recorder stops writing.", |ui| {
                    ui.add(secs(&mut d.cfg.live.idle_end_secs, 3..=600));
                });
                row(ui, "Treat a file as live if it grew within", "Used when StreaMonitor does not report the file.", |ui| {
                    ui.add(secs(&mut d.cfg.live.heuristic_secs, 2..=120));
                });
            });
            group(ui, "StreaMonitor link", &mut |ui| {
                row(ui, "Ask StreaMonitor what is recording", "", |ui| {
                    t::toggle(ui, &mut d.cfg.streamonitor.enabled);
                    match &sm_status {
                        SmStatus::Disabled => t::chip(ui, "Off", t::GREY),
                        SmStatus::Connecting => t::chip(ui, "Connecting", t::YELLOW),
                        SmStatus::Connected { bots, recording } => t::chip(ui, &format!("Linked: {bots} models, {recording} recording"), t::GREEN),
                        SmStatus::Error(e) => t::chip(ui, "Unreachable", t::ORANGE).on_hover_text(e),
                    };
                });
                row(ui, "Web address", "StreaMonitor's web interface.", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.cfg.streamonitor.base_url).desired_width(240.0));
                });
                row(ui, "User name", "", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.cfg.streamonitor.username).desired_width(240.0));
                });
                row(ui, "Password", "", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.cfg.streamonitor.password).password(true).desired_width(240.0));
                });
                row(ui, "Settings file", "app_config.json. Empty = look next to this program.", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.settings_file).hint_text("automatic").desired_width(240.0));
                });
                row(ui, "Share its downloads folder", "Adds StreaMonitor's downloads folder to the library.", |ui| {
                    t::toggle(ui, &mut d.cfg.streamonitor.auto_add_downloads_dir);
                });
                row(ui, "Check every", "", |ui| {
                    ui.add(secs(&mut d.cfg.streamonitor.poll_secs, 1..=60));
                });
            });
        });
    }
}
