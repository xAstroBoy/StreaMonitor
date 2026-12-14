//! The six pages of the window.

use std::path::Path;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, Align, Color32, Layout, RichText, Ui, Vec2};

use super::theme as t;
use super::{ago, clock, describe, file_name, Act, App, Cat, Page};
use crate::catalog::{Catalog, Node};
use crate::config::{Layout as TreeLayout, LiveMode, Role, TitleStyle};
use crate::library::{Library, ROOT_ID};
use crate::live::RecorderState;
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

/// Left-aligned text in a column of fixed width (cut with an ellipsis).
fn fixed(ui: &mut Ui, width: f32, text: RichText) -> egui::Response {
    ui.allocate_ui_with_layout(Vec2::new(width, 20.0), Layout::left_to_right(Align::Center), |ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        ui.add(egui::Label::new(text).truncate())
    })
    .inner
}

/// One dashboard tile: caption, big value, a line of detail.
fn stat(ui: &mut Ui, caption: &str, value: &str, color: Color32, detail: impl FnOnce(&mut Ui)) {
    t::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.set_min_height(92.0);
        ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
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

/// Is this stream reading a recording whose recorder stopped writing?
fn on_stalled_recorder(s: &StreamStats, rec_stalled: &[String]) -> bool {
    s.live && !rec_stalled.is_empty() && rec_stalled.contains(&crate::config::norm(&s.path.to_string_lossy()))
}

/// Full stream card: who, what, where in the file, how fast, and why it is
/// (not) moving.
fn stream_card(ui: &mut Ui, s: &StreamStats, stall_after: Duration, rec_stalled: &[String]) {
    let health = s.health(stall_after);
    let (label, color, why) = describe(health, s, on_stalled_recorder(s, rec_stalled));
    let stalled = matches!(health, Health::StalledClient | Health::StalledDisk);
    // every card has a border so stalled (red) and healthy cards line up
    let frame = t::card().stroke(egui::Stroke::new(1.0_f32, if stalled { t::RED.gamma_multiply(0.7) } else { t::SURFACE }));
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
fn stream_row(ui: &mut Ui, s: &StreamStats, stall_after: Duration, rec_stalled: &[String]) {
    let (label, color, why) = describe(s.health(stall_after), s, on_stalled_recorder(s, rec_stalled));
    t::card().inner_margin(egui::Margin::symmetric(14, 8)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.allocate_ui_with_layout(Vec2::new(84.0, 20.0), Layout::right_to_left(Align::Center), |ui| {
                    ui.set_min_width(84.0);
                    ui.label(RichText::new(human_rate(s.rate_bps.load(Relaxed) as f64)).strong());
                });
                t::sparkline(ui, &s.history(), color, Vec2::new(130.0, 26.0));
                t::chip(ui, label, color).on_hover_text(why);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    fixed(ui, 130.0, RichText::new(device_name(&s.user_agent)).strong());
                    truncated(ui, RichText::new(file_name(&s.path))).on_hover_text(s.path.display().to_string());
                });
            });
        });
    });
    ui.add_space(2.0);
}

/// One line of the "What players see" tree; containers open on click and
/// load their children from the catalog (memory only).
fn tree_node(ui: &mut Ui, cat: &Catalog, lib: &Library, node: &Node, depth: usize) {
    const SHOWN: usize = 150;
    match node {
        Node::Container { id, title, count } => {
            let text = RichText::new(format!("{title}   ({count})")).color(if *count == 0 { t::TEXT_DIM } else { t::TEXT });
            egui::CollapsingHeader::new(text).id_salt(("tree", id, depth)).show(ui, |ui| {
                let children = cat.children(lib, id).unwrap_or_default();
                if children.is_empty() {
                    ui.label(t::faint("empty"));
                }
                for c in children.iter().take(SHOWN) {
                    tree_node(ui, cat, lib, c, depth + 1);
                }
                if children.len() > SHOWN {
                    ui.label(t::faint(format!("and {} more", children.len() - SHOWN)));
                }
            });
        }
        Node::Video { file, live } => {
            // duration and resolution are added once a player lists the video
            let info = crate::mkv_meta::MkvInfo::default();
            ui.horizontal(|ui| {
                ui.add_space(18.0);
                if *live {
                    t::tag(ui, "LIVE", t::RED);
                }
                truncated(ui, RichText::new(cat.title(file, &info, *live).trim_start_matches(crate::didl::LIVE_MARK)).size(12.5).color(t::TEXT_DIM)).on_hover_text(&file.path);
            });
        }
    }
}

impl App {
    pub(crate) fn dashboard(&mut self, ui: &mut Ui, streams: &[Arc<StreamStats>], stall_after: Duration, active: usize, stalled: usize, rate: f64) {
        t::page_header(ui, "Dashboard", "What the server is doing right now.");
        let snap = self.snap.clone();
        scroll(ui, |ui| {
            ui.columns(4, |c| {
                let ok = self.banner.is_none();
                let paused = self.engine.paused();
                let (state, color) = if !ok {
                    ("Not listening", t::RED)
                } else if paused {
                    ("Paused", t::GREY)
                } else {
                    ("Running", t::GREEN)
                };
                stat(&mut c[0], "Server", state, color, |ui| {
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
                let remote = self.engine.cluster.peers().iter().map(|p| p.hello.live.len()).sum::<usize>();
                let total = snap.live.len() + remote;
                stat(&mut c[3], "Live recordings", &total.to_string(), if total == 0 { t::TEXT_DIM } else { t::TEXT }, |ui| {
                    ui.label(t::dim(if remote > 0 {
                        format!("{remote} on other PCs, {} here", snap.live.len())
                    } else {
                        match &snap.sm {
                        SmStatus::Connected { recording, .. } => format!("{recording} reported by StreaMonitor"),
                        SmStatus::Connecting => "Connecting to StreaMonitor".to_owned(),
                        SmStatus::Disabled | SmStatus::NotRunning | SmStatus::Error(_) => "Detected by file growth".to_owned(),
                        }
                    }));
                });
            });

            section(ui, "Active streams");
            let (act, _) = sort_streams(streams, stall_after);
            let rec_stalled = self.stalled_recorders();
            if act.is_empty() {
                empty(ui, "Nobody is watching", "Streams appear here as soon as a player opens a video.");
            }
            for s in act.iter().take(8) {
                stream_row(ui, s, stall_after, &rec_stalled);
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
                        t::chip(ui, &format!("{missing} folder{} not found", if missing == 1 { "" } else { "s" }), t::ORANGE);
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
        let peers = self.engine.cluster.peers();
        let remote: Vec<(String, &str)> = peers.iter().flat_map(|p| p.hello.live.iter().map(|l| (p.label(), l.as_str()))).collect();
        scroll(ui, |ui| {
            if snap.live.is_empty() && remote.is_empty() {
                empty(ui, "Nothing is recording", "A file shows up here while StreaMonitor reports it as recording, or while it keeps growing.");
            }
            if !remote.is_empty() {
                section(ui, "Recording on other PCs");
                for (machine, path) in &remote {
                    let (model, site) = crate::cluster::recording_model(path);
                    t::card().show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(if model.is_empty() { file_name(Path::new(path)) } else { model.clone() }).size(18.0).strong());
                            if !site.is_empty() {
                                t::tag(ui, &site, t::PURPLE);
                            }
                            t::tag(ui, machine, t::ACCENT);
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                t::chip(ui, "RECORDING", t::RED).on_hover_text(format!("Recorded on {machine}. Players see it under \"Live now\" and stream it straight from {machine}."));
                            });
                        });
                        truncated(ui, t::dim(file_name(Path::new(path)))).on_hover_text(*path);
                    });
                    ui.add_space(4.0);
                }
                if !snap.live.is_empty() {
                    section(ui, "Recording on this PC");
                }
            }
            let mut acts = Vec::new();
            for row in &snap.live {
                let stalled = row.state == RecorderState::RecorderStalled;
                // orange for a stuck recorder: red is reserved for players that are stuck
                let edge = if stalled || row.missing { t::ORANGE.gamma_multiply(0.8) } else { t::SURFACE };
                t::card().stroke(egui::Stroke::new(1.0_f32, edge)).show(ui, |ui| {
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
                                ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, if row.missing { "no file" } else { "loading preview" }, egui::FontId::proportional(12.0), t::TEXT_FAINT);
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
                                    if row.missing {
                                        t::chip(ui, "FILE NOT FOUND", t::ORANGE).on_hover_text("StreaMonitor reports this recording, but the file is not at this path on this machine.");
                                    } else if stalled {
                                        t::chip(ui, "RECORDER STALLED", t::ORANGE);
                                    } else {
                                        t::chip(ui, "RECORDING", t::RED).on_hover_text(if row.file.api { "StreaMonitor reports this file as recording." } else { "Detected because the file keeps growing." });
                                    }
                                    ui.label(t::faint(if row.file.api { "reported by StreaMonitor" } else { "detected by file growth" }));
                                });
                            });
                            truncated(ui, t::dim(file_name(Path::new(&row.file.path)))).on_hover_text(&row.file.path);
                            ui.add_space(6.0);
                            let watchers = self.watchers(&row.file.path);
                            let duration = row.created.and_then(|c| c.elapsed().ok()).map_or("unknown".to_owned(), clock);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 30.0;
                                let field = |ui: &mut Ui, k: &str, v: String, color: Color32| {
                                    ui.vertical(|ui| {
                                        t::caption(ui, k);
                                        ui.label(RichText::new(v).size(15.0).color(color));
                                    });
                                };
                                field(ui, "Resolution", row.resolution.map_or("unknown".to_owned(), |(w, h)| format!("{w} x {h}")), if row.resolution.is_some() { t::TEXT } else { t::TEXT_DIM });
                                field(ui, "Duration", duration, t::TEXT);
                                field(ui, "Size", human_bytes(row.file.size), t::TEXT);
                                field(ui, "Growth", human_rate(row.file.rate_bps), if stalled { t::ORANGE } else { t::TEXT });
                                field(ui, "Last write", if row.missing { "never".to_owned() } else { ago(row.file.since_growth) }, if stalled { t::ORANGE } else { t::TEXT });
                            });
                            if stalled {
                                ui.label(
                                    RichText::new(format!(
                                        "StreaMonitor still lists this recording, but the file has not grown for {} s. The recorder is stuck (stream gone, network trouble or a full disk). Players are not the cause.",
                                        row.file.since_growth.as_secs()
                                    ))
                                    .size(12.5)
                                    .color(t::ORANGE),
                                );
                            }
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                if row.in_library {
                                    t::chip(ui, "In library", t::GREEN).on_hover_text("Inside a shared folder: players see it, marked LIVE, and can watch from the start.");
                                } else {
                                    t::chip(ui, "Not in library", t::GREY).on_hover_text("This file is outside every enabled library folder, so players cannot open it. Add its folder under Library folders.");
                                }
                                if watchers.is_empty() {
                                    ui.label(t::dim(if row.in_library { "Nobody is watching" } else { "Not served" }));
                                } else {
                                    ui.label(RichText::new("Watched by").color(t::TEXT_DIM));
                                    for w in &watchers {
                                        t::tag(ui, w, t::GREEN);
                                    }
                                }
                            });
                            ui.horizontal(|ui| {
                                if ui.add_enabled(!row.missing, egui::Button::new("Open folder")).on_hover_text("Show the file in Explorer").clicked() {
                                    acts.push(Act::Reveal(Path::new(&row.file.path).to_path_buf()));
                                }
                                if let Some(url) = &row.url {
                                    if ui.button("Copy stream URL").on_hover_text("For VLC, ffplay or any player that opens a network stream").clicked() {
                                        ui.ctx().copy_text(url.clone());
                                        self.toast(Level::Info, "Stream URL copied");
                                    }
                                    // selectable, so it can also be copied by hand
                                    ui.add(egui::Label::new(RichText::new(url).monospace().size(11.5).color(t::TEXT_DIM)).truncate()).on_hover_text(url);
                                }
                            });
                        });
                    });
                });
                ui.add_space(4.0);
            }
            for a in acts {
                self.run(a);
            }
        });
    }

    pub(crate) fn streams_page(&mut self, ui: &mut Ui, streams: &[Arc<StreamStats>], stall_after: Duration) {
        t::page_header(ui, "Streams & clients", "Every video being sent, and whether the player, the disk or the recording is setting the pace.");
        let (active, done) = sort_streams(streams, stall_after);
        let rec_stalled = self.stalled_recorders();
        scroll(ui, |ui| {
            if active.is_empty() {
                empty(ui, "No active streams", "Open a video on a player and it appears here.");
            }
            for s in &active {
                stream_card(ui, s, stall_after, &rec_stalled);
                ui.add_space(4.0);
            }
            if !done.is_empty() {
                section(ui, "Recently finished");
                for s in done.iter().take(12) {
                    let (_, color, why) = describe(s.health(stall_after), s, false);
                    t::card().inner_margin(egui::Margin::symmetric(14, 7)).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                t::chip(ui, "Finished", color);
                                ui.label(t::dim(format!("{} in {}", human_bytes(s.bytes_sent.load(Relaxed)), clock(s.age()))));
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    fixed(ui, 130.0, t::dim(device_name(&s.user_agent)));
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
                        let r = fixed(ui, cols[i] - 8.0, text);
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
                let n = snap.folders.len();
                ui.label(t::dim(format!("{} videos in {n} folder{}", snap.total_items, if n == 1 { "" } else { "s" })));
            });
        });
        ui.add_space(10.0);
        scroll(ui, |ui| {
            self.players_tree(ui);
            if snap.folders.is_empty() {
                empty(ui, "No folders shared yet", "Press Add folder, or drop a folder anywhere on this window.");
            }
            for (fi, f) in snap.folders.iter().enumerate() {
                let (role, by_hand) = snap.roles.get(fi).copied().unwrap_or((Role::Plain, false));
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
                                    // what the folder is used for; decides where its videos appear on players
                                    let shown = if by_hand { role.label().to_owned() } else { format!("Auto: {}", role.label()) };
                                    egui::ComboBox::from_id_salt(("role", fi)).selected_text(shown).width(170.0).show_ui(ui, |ui| {
                                        if ui.selectable_label(!by_hand, "Detect automatically").clicked() && by_hand {
                                            acts.push(Act::Role(f.path.clone(), None));
                                        }
                                        for r in Role::ALL {
                                            if ui.selectable_label(by_hand && r == role, r.label()).clicked() {
                                                acts.push(Act::Role(f.path.clone(), Some(r)));
                                            }
                                        }
                                    });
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
                                    let usable = f.enabled && f.exists;
                                    if usable && f.scanned {
                                        ui.label(RichText::new(format!("{} videos", f.items)).strong());
                                    }
                                    if let Some(at) = f.last_scan.filter(|_| usable) {
                                        let since = (chrono::Local::now() - at).to_std().unwrap_or_default();
                                        ui.label(t::dim(format!("scanned {} in {:.1} s", ago(since), f.scan_took.as_secs_f64())));
                                    }
                                    if usable && !f.errors.is_empty() {
                                        let n = f.errors.len();
                                        t::chip(ui, &format!("{n} scan error{}", if n == 1 { "" } else { "s" }), t::ORANGE).on_hover_text(f.errors.iter().take(15).cloned().collect::<Vec<_>>().join("\n"));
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

    /// The browse tree exactly as a player gets it, read from the same catalog.
    fn players_tree(&self, ui: &mut Ui) {
        let snap = &self.snap;
        {
            ui.label(RichText::new("What players see").size(15.0).strong());
            let cat = snap.catalog.clone();
            let dupes: usize = cat.videos().iter().map(|v| v.paths - 1).sum();
            ui.label(t::dim(format!(
                "The top level of \"{}\" on a TV or headset, live. {} videos, {} models{}.",
                snap.cfg.name,
                cat.videos().len(),
                cat.model_count(),
                if dupes > 0 { format!("; {dupes} links and duplicates folded into their video") } else { String::new() }
            )));
            ui.add_space(4.0);
            t::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                let lib = self.engine.library.clone();
                let root = cat.children(&lib, ROOT_ID).unwrap_or_default();
                if root.is_empty() {
                    ui.label(t::dim("Nothing yet: add a folder with videos."));
                }
                for node in &root {
                    tree_node(ui, &cat, &lib, node, 0);
                }
            });
            section(ui, "Folders");
        }
    }

    pub(crate) fn confirm_remove_server_ui(&mut self, ctx: &egui::Context) {
        let Some(server) = self.confirm_remove_server.clone() else { return };
        let mut decision = None;
        let modal = egui::Modal::new(egui::Id::new("confirm_remove_server")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.heading("Remove this server?");
            ui.add_space(4.0);
            let cfg = server.engine.config();
            ui.label(RichText::new(format!("{} (port {})", cfg.name, server.engine.port())).strong());
            ui.label(t::dim("It stops and disappears from players. Its settings file is kept, and no video is touched."));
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
            self.confirm_remove_server = None;
            if yes {
                self.run(Act::RemoveServer(server));
            }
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
                    let drawn = ui.painter_at(text_rect).text(text_rect.left_center(), egui::Align2::LEFT_CENTER, &l.text, mono.clone(), color);
                    if drawn.right() > text_rect.right() {
                        // only lines that do not fit need a tooltip
                        resp.on_hover_text(&l.text);
                    }
                }
            });
        });
    }

    pub(crate) fn settings_page(&mut self, ui: &mut Ui) {
        t::page_header(ui, "Settings", "Saved to the configuration file when you press Apply.");
        let dirty = self.draft.build() != self.draft_base;
        ui.horizontal(|ui| {
            // accent colour only while there is something to save
            let apply = if dirty { primary_button("Apply", false) } else { egui::Button::new("Apply") };
            if ui.add_enabled(dirty, apply).clicked() {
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
        let cluster_status = {
            let peers = self.engine.cluster.peers();
            let role = if self.engine.cluster.is_main() { "This PC is the main: players connect here." } else { "Another PC is the main: players reach this one through it." };
            if !self.snap.cfg.cluster.enabled || !self.snap.cfg.ssdp {
                "Off (needs \"Announce on the network\").".to_owned()
            } else if peers.is_empty() {
                "No other instance found yet; serving alone.".to_owned()
            } else {
                let names: Vec<String> = peers.iter().map(|p| format!("{}{}", p.label(), if p.hello.main { " (main)" } else { "" })).collect();
                format!("{role} Fused with: {}.", names.join(", "))
            }
        };
        let d = &mut self.draft;
        // the "Application" group acts at once; its wishes are collected here
        let host = self.host.clone();
        let servers = self.servers.clone();
        let ns = &mut self.new_server;
        let legacy = self.legacy.lock().clone();
        let has_tray = self.tray.is_some();
        let mut autostart = self.autostart;
        let mut ask_remove: Option<Arc<crate::host::Server>> = None;
        let mut acts: Vec<Act> = Vec::new();
        let group =|ui: &mut Ui, title: &str, body: &mut dyn FnMut(&mut Ui)| {
            t::card().show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new(title).size(15.0).strong());
                ui.add_space(6.0);
                body(ui);
            });
            ui.add_space(6.0);
        };
        // label | control | explanation, in fixed columns
        fn row(ui: &mut Ui, label: &str, help: &str, add: impl FnOnce(&mut Ui)) {
            ui.horizontal(|ui| {
                ui.set_min_height(30.0);
                fixed(ui, 250.0, RichText::new(label));
                ui.allocate_ui_with_layout(Vec2::new(270.0, 28.0), Layout::left_to_right(Align::Center), |ui| {
                    ui.set_min_width(270.0);
                    add(ui);
                });
                ui.label(t::faint(help));
            });
        }
        fn secs(v: &mut u64, range: std::ops::RangeInclusive<u64>) -> egui::DragValue<'_> {
            egui::DragValue::new(v).range(range).suffix(" s")
        }
        scroll(ui, |ui| {
            group(ui, "Server", &mut |ui| {
                row(ui, "Name shown on players", "Applies at once; in a cluster players see the main's name.", |ui| {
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
            group(ui, "Cluster (several PCs as one server)", &mut |ui| {
                ui.label(t::faint(&cluster_status));
                ui.add_space(4.0);
                row(ui, "Fuse with other instances", "Instances in the same group show up as one server; if the main goes away another takes over.", |ui| {
                    t::toggle(ui, &mut d.cfg.cluster.enabled);
                });
                row(ui, "Group", "Must be the same on every PC. Changing it changes the server's id on players.", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.cfg.cluster.group).desired_width(240.0));
                });
                row(ui, "Priority", "The highest priority is the main; ties go to the machine name.", |ui| {
                    ui.add(egui::DragValue::new(&mut d.cfg.cluster.priority).range(-100..=100));
                });
                row(ui, "Other instances", "Only when multicast does not reach them: 192.168.1.37:8200, ...", |ui| {
                    ui.add(egui::TextEdit::singleline(&mut d.peers).desired_width(240.0));
                });
            });
            group(ui, "What players see", &mut |ui| {
                row(ui, "Top level", "Curated: Live now, Recent, Models, Favorites, VR... Folders: your folders as they are.", |ui| {
                    let name = |l: TreeLayout| match l {
                        TreeLayout::Curated => "Curated (by model, no duplicates)",
                        TreeLayout::Folders => "Folders as they are",
                    };
                    egui::ComboBox::from_id_salt("tree_layout").selected_text(name(d.cfg.layout)).width(240.0).show_ui(ui, |ui| {
                        for l in [TreeLayout::Curated, TreeLayout::Folders] {
                            ui.selectable_value(&mut d.cfg.layout, l, name(l));
                        }
                    });
                });
                row(ui, "Video titles", "Friendly: \"Model · 2026-11-27 21:04 · 42m · 1080p · VR\".", |ui| {
                    let name = |s: TitleStyle| match s {
                        TitleStyle::Friendly => "Friendly",
                        TitleStyle::FileName => "File name",
                    };
                    egui::ComboBox::from_id_salt("title_style").selected_text(name(d.cfg.titles)).width(240.0).show_ui(ui, |ui| {
                        for s in [TitleStyle::Friendly, TitleStyle::FileName] {
                            ui.selectable_value(&mut d.cfg.titles, s, name(s));
                        }
                    });
                });
                row(ui, "Symbols in section names", "Turn off if a player shows boxes instead of the symbols.", |ui| {
                    t::toggle(ui, &mut d.cfg.emoji);
                });
                row(ui, "Movie and show posters", "Videos without a picture get their poster, looked up online by title (only the title is sent) and kept on disk.", |ui| {
                    t::toggle(ui, &mut d.cfg.posters_online);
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
                        SmStatus::NotRunning => t::chip(ui, "Not running on this PC", t::GREY),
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
                row(ui, "Share the pipeline folders", "unprocessed, unprocessed-2, To Check... next to the downloads folder, new ones too. A folder you remove stays removed.", |ui| {
                    t::toggle(ui, &mut d.cfg.streamonitor.auto_add_pipeline_dirs);
                });
                row(ui, "Check every", "", |ui| {
                    ui.add(secs(&mut d.cfg.streamonitor.poll_secs, 1..=60));
                });
            });
            group(ui, "Application", &mut |ui| {
                ui.label(t::faint("These apply at once, for all servers."));
                row(ui, "Close and minimize to the tray", if has_tray { "The servers keep running; \"Quit\" in the tray menu exits." } else { "No tray icon is available on this system." }, |ui| {
                    let mut on = host.to_tray();
                    if ui.add_enabled_ui(has_tray, |ui| t::toggle(ui, &mut on)).inner.changed() {
                        host.set_to_tray(on);
                    }
                });
                row(ui, "Start with Windows", "Starts hidden in the tray when you sign in.", |ui| {
                    t::toggle(ui, &mut autostart);
                });
                for item in &legacy {
                    ui.horizontal(|ui| {
                        t::chip(ui, "Old launcher", t::ORANGE);
                        truncated(ui, RichText::new(item.describe())).on_hover_text("The old Start-StreaDLNA.ps1 launcher still starts at sign-in. It would start a second copy of the servers.");
                        if ui.button("Remove this entry").clicked() {
                            acts.push(Act::RemoveLegacy(item.clone()));
                        }
                    });
                }
                if host.multi() {
                    ui.add_space(8.0);
                    ui.label(RichText::new("Servers").strong());
                    for s in &servers {
                        let cfg = s.engine.config();
                        ui.horizontal(|ui| {
                            ui.set_min_height(28.0);
                            fixed(ui, 250.0, RichText::new(&cfg.name));
                            fixed(ui, 110.0, t::dim(format!("port {}", s.engine.port())));
                            match s.error() {
                                Some(e) => t::chip(ui, "Not listening", t::RED).on_hover_text(e),
                                None => t::chip(ui, "Running", t::GREEN),
                            };
                            fixed(ui, 190.0, t::faint(match cfg.layout {
                                TreeLayout::Curated => "curated top level",
                                TreeLayout::Folders => "plain folders",
                            }));
                            if ui.add_enabled(servers.len() > 1, egui::Button::new("Remove")).clicked() {
                                ask_remove = Some(s.clone());
                            }
                        });
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut ns.name).hint_text("Name of a new server").desired_width(240.0));
                        ui.add(egui::DragValue::new(&mut ns.port).range(1024..=65535).prefix("port "));
                        ui.checkbox(&mut ns.curated, "Curated top level");
                        let name = ns.name.trim();
                        let taken = servers.iter().any(|s| s.engine.config().name.eq_ignore_ascii_case(name) || s.engine.config().port == ns.port);
                        let ok = !name.is_empty() && !taken;
                        if ui.add_enabled(ok, egui::Button::new("Add server")).on_disabled_hover_text("Give it a name and a port no other server uses.").clicked() {
                            acts.push(Act::AddServer(name.to_owned(), ns.port, if ns.curated { TreeLayout::Curated } else { TreeLayout::Folders }));
                            ns.name.clear();
                            ns.port = ns.port.saturating_add(1);
                        }
                    });
                }
            });
        });
        if autostart != self.autostart {
            self.set_autostart(autostart);
        }
        if ask_remove.is_some() {
            self.confirm_remove_server = ask_remove;
        }
        for a in acts {
            self.run(a);
        }
    }
}
