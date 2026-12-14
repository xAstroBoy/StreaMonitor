//! Scripted end-to-end run of the real GUI (used by
//! `cargo run -p sm-gui --example mock_gui -- --selftest`).
//!
//! It drives the same code paths a user does (the context-menu entries
//! that are drawn are the ones dispatched here), measures UI cost per
//! frame under load, exercises tray hide/show and the settings editor, and
//! writes screenshots. Results go to the shared [`Report`].

use crate::app::{Action, App, BotRef, StatusFilter, ViewMode};
use crate::settings;
use crate::tray::TrayCmd;
use crate::views::{bot_menu, MenuEntry};
use eframe::egui::{self, ViewportCommand};
use parking_lot::Mutex;
use sm_core::BotState;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Default, Debug)]
pub struct Report {
    pub lines: Vec<String>,
    pub failures: Vec<String>,
    pub checks: usize,
    pub finished: bool,
}

#[derive(Clone)]
pub struct SelfTestConfig {
    /// Screenshots are written here.
    pub out_dir: PathBuf,
    /// Returns and clears the `Control` calls recorded so far, formatted
    /// like `start_bot(user, site)`.
    pub take_calls: Arc<dyn Fn() -> Vec<String> + Send + Sync>,
    /// Number of site preview images downloaded so far.
    pub image_fetches: Arc<dyn Fn() -> u64 + Send + Sync>,
    /// This is the second run on the same data directory: check that the
    /// preferences the first run left behind were applied at startup.
    pub expect_restored: bool,
    pub report: Arc<Mutex<Report>>,
    /// Frames per benchmark phase.
    pub bench_frames: usize,
}

enum Poll {
    Wait,
    Done,
    /// Done, and run these steps next.
    Insert(Vec<Step>),
}

type StepFn = Box<dyn FnMut(&mut App, &egui::Context, &mut SelfTest) -> Poll>;

struct Step {
    name: String,
    started: Option<Instant>,
    timeout: Duration,
    run: StepFn,
}

pub struct SelfTest {
    cfg: SelfTestConfig,
    steps: VecDeque<Step>,
    /// URLs/folders/clipboard texts the app wanted to open or copy.
    pub side_effects: Vec<String>,
    pending_shot: Option<String>,
    hwnd: isize,
}

fn step(name: impl Into<String>, f: impl FnMut(&mut App, &egui::Context, &mut SelfTest) -> Poll + 'static) -> Step {
    Step { name: name.into(), started: None, timeout: Duration::from_secs(25), run: Box::new(f) }
}

/// Run once.
fn once(name: impl Into<String>, mut f: impl FnMut(&mut App, &egui::Context, &mut SelfTest) + 'static) -> Step {
    step(name, move |a, c, t| {
        f(a, c, t);
        Poll::Done
    })
}

fn wait_frames(n: u64) -> Step {
    let mut start = None;
    step(format!("wait {n} frames"), move |a, _, _| {
        let s = *start.get_or_insert(a.stats.frames);
        if a.stats.frames >= s + n { Poll::Done } else { Poll::Wait }
    })
}

fn wait_ms(ms: u64) -> Step {
    let mut start = None;
    step(format!("wait {ms} ms"), move |_, _, _| {
        let s = *start.get_or_insert_with(Instant::now);
        if s.elapsed() >= Duration::from_millis(ms) { Poll::Done } else { Poll::Wait }
    })
}

/// Wait until the runtime finished every action that was dispatched.
fn wait_idle() -> Step {
    let mut calm = 0;
    step("wait idle", move |a, _, _| {
        if a.bridge.busy.load(Ordering::Relaxed) == 0 {
            calm += 1;
        } else {
            calm = 0;
        }
        if calm >= 3 { Poll::Done } else { Poll::Wait }
    })
}

fn screenshot(name: &'static str) -> Vec<Step> {
    vec![
        wait_frames(3),
        once(format!("request screenshot {name}"), move |_, ctx, t| {
            t.pending_shot = Some(name.to_owned());
            ctx.send_viewport_cmd(ViewportCommand::Screenshot(egui::UserData::default()));
        }),
        step(format!("screenshot {name}"), |_, _, t| if t.pending_shot.is_none() { Poll::Done } else { Poll::Wait }),
    ]
}

/// Render `frames` frames back to back and record the UI cost.
fn bench(name: &'static str, mut per_frame: impl FnMut(&mut App, usize) + 'static) -> Step {
    let mut start: Option<(u64, Instant)> = None;
    let mut samples: Vec<f32> = Vec::new();
    let mut last = 0u64;
    step(format!("bench {name}"), move |a, ctx, t| {
        let frames = t.cfg.bench_frames as u64;
        let (f0, t0) = *start.get_or_insert_with(|| (a.stats.frames, Instant::now()));
        if a.stats.frames != last {
            last = a.stats.frames;
            if a.stats.frames > f0 + 5 {
                samples.push(a.stats.last_ms);
            }
        }
        let i = (a.stats.frames - f0) as usize;
        per_frame(a, i);
        ctx.request_repaint();
        if a.stats.frames < f0 + frames + 5 {
            return Poll::Wait;
        }
        let wall = t0.elapsed().as_secs_f32();
        let mut s = samples.clone();
        s.sort_by(|x, y| x.total_cmp(y));
        let n = s.len().max(1);
        let avg = s.iter().sum::<f32>() / n as f32;
        let p95 = s.get(n * 95 / 100).copied().unwrap_or(0.0);
        let p99 = s.get(n * 99 / 100).copied().unwrap_or(0.0);
        let max = s.last().copied().unwrap_or(0.0);
        let fps = (a.stats.frames - f0) as f32 / wall;
        t.line(format!(
            "BENCH {name}: {} bots, {} rows shown, {} textures | ui cost avg {avg:.2} ms, p95 {p95:.2}, p99 {p99:.2}, max {max:.2} | {fps:.0} fps presented",
            a.model.snap.bots.len(),
            a.model.rows.len(),
            a.thumbs.len(),
        ));
        // Budget: a 60 Hz frame is 16.7 ms. The UI must leave most of it free.
        t.check(&format!("{name}: p95 UI cost under 8 ms"), p95 < 8.0, format!("p95 = {p95:.2} ms"));
        t.check(&format!("{name}: worst frame under 33 ms"), max < 33.0, format!("max = {max:.2} ms"));
        a.force_scroll = None;
        Poll::Done
    })
}

impl SelfTest {
    pub fn new(cfg: SelfTestConfig) -> Self {
        let _ = std::fs::create_dir_all(&cfg.out_dir);
        let mut t = Self { cfg, steps: VecDeque::new(), side_effects: Vec::new(), pending_shot: None, hwnd: 0 };
        t.steps.extend(script());
        t
    }

    fn line(&self, s: String) {
        println!("[selftest] {s}");
        self.cfg.report.lock().lines.push(s);
    }

    fn check(&self, what: &str, ok: bool, detail: String) {
        let mut r = self.cfg.report.lock();
        r.checks += 1;
        if ok {
            println!("[selftest] ok   {what}");
        } else {
            println!("[selftest] FAIL {what}: {detail}");
            r.failures.push(format!("{what}: {detail}"));
        }
    }

    fn calls(&self) -> Vec<String> {
        (self.cfg.take_calls)()
    }

    fn window_visible(&self) -> bool {
        win::visible(self.hwnd)
    }
}

/// Called from `App::logic` on every pass (also while hidden).
pub fn step_app(app: &mut App, ctx: &egui::Context) {
    let Some(mut t) = app.selftest.take() else { return };

    // Save a screenshot that arrived.
    let shot = ctx.input(|i| {
        i.events.iter().find_map(|e| match e {
            egui::Event::Screenshot { image, .. } => Some(image.clone()),
            _ => None,
        })
    });
    if let (Some(img), Some(name)) = (shot, t.pending_shot.clone()) {
        let path = t.cfg.out_dir.join(format!("{name}.png"));
        let (w, h) = (img.size[0] as u32, img.size[1] as u32);
        let bytes: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
        let ok = image::RgbaImage::from_raw(w, h, bytes).is_some_and(|im| im.save(&path).is_ok());
        t.check(&format!("screenshot {name} saved"), ok, path.display().to_string());
        t.line(format!("screenshot: {}", path.display()));
        t.pending_shot = None;
    }

    // Run steps until one has to wait.
    loop {
        let Some(mut s) = t.steps.pop_front() else {
            if !t.cfg.report.lock().finished {
                t.cfg.report.lock().finished = true;
                t.line("script finished".into());
                app.begin_close(ctx);
            }
            break;
        };
        let started = *s.started.get_or_insert_with(Instant::now);
        match (s.run)(app, ctx, &mut t) {
            Poll::Done => {}
            Poll::Insert(more) => {
                for m in more.into_iter().rev() {
                    t.steps.push_front(m);
                }
            }
            Poll::Wait => {
                if started.elapsed() > s.timeout {
                    t.check(&format!("step \"{}\" completes", s.name), false, "timed out".into());
                } else {
                    t.steps.push_front(s);
                }
                break;
            }
        }
    }
    // Keep the script moving even when nothing else repaints.
    ctx.request_repaint_after(Duration::from_millis(30));
    app.selftest = Some(t);
}

pub fn tick(app: &mut App, ctx: &egui::Context) {
    step_app(app, ctx);
}

// ── Expected Control calls for menu entries ─────────────────────────────

pub(crate) fn expected_calls(e: &MenuEntry, b: &BotState) -> Option<Vec<String>> {
    let (u, s) = (&b.username, &b.site_slug);
    let g = &b.group_name;
    let one = |x: String| Some(vec![x]);
    if e.submenu.as_deref() == Some("Add to group") {
        return one(format!("add_to_group({}, {s}, {u})", e.label));
    }
    match e.label.as_str() {
        "Start" => one(format!("start_bot({u}, {s})")),
        "Stop" => one(format!("stop_bot({u}, {s})")),
        "Restart" => one(format!("restart_bot({u}, {s})")),
        "Resync status" => one(format!("resync_bot({u}, {s})")),
        "Use proxy" => one(format!("set_use_proxy({u}, {s}, true)")),
        "Use direct connection" => one(format!("set_use_proxy({u}, {s}, false)")),
        "Move recordings to unprocessed" => one(format!("move_to_unprocessed(Some({u}), Some({s}))")),
        "Start group" => one(format!("start_group({g})")),
        "Stop group" => one(format!("stop_group({g})")),
        "Remove from group" => one(format!("remove_from_group({g}, {s}, {u})")),
        // UI-only entries: no Control call by themselves.
        "Live preview" | "Details" | "Open in browser" | "Copy URL" | "Open recordings folder" | "Edit…"
        | "Create cross-register group…" | "Remove…" => Some(vec![]),
        _ => None,
    }
}

/// Dispatch every entry of a bot's context menu and verify the effect.
fn menu_steps(bot_id: String, what: &'static str) -> Step {
    {
        let id = bot_id;
        step(format!("expand menu {what}"), move |app, _, t| {
            app.refresh(true);
            let Some(b) = app.model.bot(&id).cloned() else {
                t.check(&format!("{what}: bot exists"), false, id.clone());
                return Poll::Done;
            };
            app.selection.clear();
            let entries = bot_menu(&app.model, &app.selection, &b);
            t.line(format!("menu [{what}] {} ({}): {}", b.username, b.site_slug, entries.iter().map(|e| e.label.as_str()).collect::<Vec<_>>().join(" | ")));
            let _ = t.calls();
            let mut steps = Vec::new();
            for e in entries {
                if !e.enabled {
                    continue;
                }
                let e1 = e.clone();
                steps.push(once(format!("dispatch {}", e.label), move |app, _, t| {
                    t.side_effects.clear();
                    app.dry_effects = Some(Vec::new());
                    app.dispatch(e1.action.clone());
                    t.side_effects = app.dry_effects.clone().unwrap_or_default();
                }));
                steps.push(wait_idle());
                let (b2, e2) = (b.clone(), e.clone());
                steps.push(step(format!("verify {}", e.label), move |app, _, t| verify_entry(app, t, &e2, &b2, what)));
            }
            Poll::Insert(steps)
        })
    }
}

fn verify_entry(app: &mut App, t: &mut SelfTest, e: &MenuEntry, b: &BotState, what: &str) -> Poll {
    let name = format!("[{what}] \"{}\"", e.label);
    let got = t.calls();
    let Some(want) = expected_calls(e, b) else {
        t.check(&format!("{name} has an expectation"), false, "unknown menu entry".into());
        return Poll::Done;
    };
    t.check(&format!("{name} -> {}", if want.is_empty() { "no Control call".into() } else { want.join(", ") }), got == want, format!("got {got:?}"));

    let r = BotRef::of(b);
    let mut follow = Vec::new();
    match e.label.as_str() {
        "Details" => t.check(&format!("{name} focuses the bot"), app.focus.as_deref() == Some(b.id.as_str()) && app.show_detail, String::new()),
        "Live preview" => {
            // (The window follows another recording model if this one was
            // stopped by an earlier menu entry, so only the window is checked.)
            t.check(&format!("{name} opens the live window"), app.live_window, String::new());
            app.live_window = false;
        }
        "Open in browser" => t.check(&format!("{name} opens the site URL"), t.side_effects == [format!("open {}", b.website_url)], format!("{:?}", t.side_effects)),
        "Copy URL" => t.check(&format!("{name} copies the URL"), t.side_effects == [format!("copy {}", b.website_url)], format!("{:?}", t.side_effects)),
        "Open recordings folder" => {
            let want = format!("open {}", crate::util::model_folder(&app.cfg.downloads_dir, &app.cfg.folder_format, &b.username, &b.site_slug).display());
            t.check(&format!("{name} opens the model folder"), t.side_effects == [want.clone()], format!("{:?} != {want}", t.side_effects));
        }
        "Edit…" => {
            let ok = app.edit.as_ref().is_some_and(|d| d.old == r);
            t.check(&format!("{name} opens the edit dialog"), ok, String::new());
            app.edit = None;
            // Commit an edit the way the dialog's Save button does.
            let new_user = format!("{}_renamed", b.username);
            let (r2, nu, bname) = (r.clone(), new_user.clone(), b.username.clone());
            follow.push(once("edit commit", move |app, _, _| {
                app.dispatch(Action::Edit { old: r2.clone(), new_user: nu.clone(), new_site: r2.site.clone() })
            }));
            follow.push(wait_idle());
            let (site, nu2) = (r.site.clone(), new_user.clone());
            follow.push(once("verify edit", move |_, _, t| {
                let got = t.calls();
                t.check("Edit dialog Save -> edit_bot", got == [format!("edit_bot({bname}, {site}, {nu2}, {site})")], format!("got {got:?}"));
            }));
            // Rename back so later entries still address the bot.
            let (r3, nu3) = (r.clone(), new_user);
            follow.push(once("edit back", move |app, _, _| {
                app.dispatch(Action::Edit {
                    old: BotRef { id: sm_core::bot_id(&nu3, &r3.site), username: nu3.clone(), site: r3.site.clone() },
                    new_user: r3.username.clone(),
                    new_site: r3.site.clone(),
                })
            }));
            follow.push(wait_idle());
            follow.push(once("drain", |_, _, t| {
                let _ = t.calls();
            }));
        }
        "Create cross-register group…" => {
            let ok = app.group_dialog.as_ref().is_some_and(|d| d.members == [r.clone()]);
            t.check(&format!("{name} opens the group dialog"), ok, String::new());
            app.group_dialog = None;
        }
        "Remove…" => {
            let ok = app.confirm_remove.as_deref() == Some(&[r.clone()][..]);
            t.check(&format!("{name} asks for confirmation first"), ok, String::new());
            app.confirm_remove = None;
            let r2 = r.clone();
            follow.push(once("confirm remove", move |app, _, _| app.dispatch(Action::Remove(vec![r2.clone()]))));
            follow.push(wait_idle());
            let (u, s, id) = (b.username.clone(), b.site_slug.clone(), b.id.clone());
            follow.push(wait_frames(8));
            follow.push(once("verify remove", move |app, _, t| {
                let got = t.calls();
                t.check("Remove confirmation -> remove_bot", got == [format!("remove_bot({u}, {s})")], format!("got {got:?}"));
                app.refresh(true);
                t.check("removed bot disappears from the table", app.model.bot(&id).is_none(), String::new());
            }));
        }
        _ => {}
    }
    if follow.is_empty() { Poll::Done } else { Poll::Insert(follow) }
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

fn bulk_steps() -> Step {
    step("bulk menu", |app, _, t| {
        app.set_filter(StatusFilter::All);
        app.refresh(true);
        let picks: Vec<BotState> = app.model.rows.iter().map(|&i| app.model.snap.bots[i].clone()).filter(|b| b.group_name.is_empty()).take(4).collect();
        if picks.len() < 4 {
            t.check("bulk: four bots available", false, String::new());
            return Poll::Done;
        }
        app.selection = picks.iter().map(|b| b.id.clone()).collect();
        let entries = bot_menu(&app.model, &app.selection, &picks[0]);
        t.line(format!("menu [bulk x4]: {}", entries.iter().map(|e| e.label.as_str()).collect::<Vec<_>>().join(" | ")));
        let _ = t.calls();
        let mut steps = Vec::new();
        for e in entries {
            let e1 = e.clone();
            steps.push(once(format!("bulk dispatch {}", e.label), move |app, _, _| app.dispatch(e1.action.clone())));
            steps.push(wait_idle());
            let picks2 = picks.clone();
            let label = e.label.clone();
            let picks = picks.clone();
            steps.push(once(format!("bulk verify {}", e.label), move |app, _, t| {
                let got = sorted(t.calls());
                let per = |f: &dyn Fn(&BotState) -> String| sorted(picks.iter().map(f).collect());
                let label = e.label.as_str();
                let want: Vec<String> = if label.starts_with("Start ") {
                    per(&|b| format!("start_bot({}, {})", b.username, b.site_slug))
                } else if label.starts_with("Stop ") {
                    per(&|b| format!("stop_bot({}, {})", b.username, b.site_slug))
                } else if label.starts_with("Restart ") {
                    per(&|b| format!("restart_bot({}, {})", b.username, b.site_slug))
                } else if label.starts_with("Resync ") {
                    per(&|b| format!("resync_bot({}, {})", b.username, b.site_slug))
                } else if label == "Use proxy" {
                    per(&|b| format!("set_use_proxy({}, {}, true)", b.username, b.site_slug))
                } else if label == "Use direct connection" {
                    per(&|b| format!("set_use_proxy({}, {}, false)", b.username, b.site_slug))
                } else if label.starts_with("Move ") && label.ends_with(" to unprocessed") {
                    per(&|b| format!("move_to_unprocessed(Some({}), Some({}))", b.username, b.site_slug))
                } else {
                    vec![]
                };
                t.check(&format!("[bulk] \"{label}\" -> {} call(s)", want.len()), got == want, format!("got {got:?}\nwant {want:?}"));
                if label.starts_with("Create cross-register") {
                    let ok = app.group_dialog.as_ref().is_some_and(|d| d.members.len() == 4);
                    t.check("[bulk] group dialog lists the selection", ok, String::new());
                    // Press "Create" equivalent.
                    if let Some(d) = app.group_dialog.take() {
                        let members = d.members.iter().map(|m| (m.site.clone(), m.username.clone())).collect();
                        app.dispatch(Action::CreateGroup { name: "selftest-group".into(), members });
                    }
                }
                if label.starts_with("Remove ") {
                    let ok = app.confirm_remove.as_ref().is_some_and(|l| l.len() == 4);
                    t.check("[bulk] remove asks for confirmation with 4 models", ok, String::new());
                    if let Some(list) = app.confirm_remove.take() {
                        app.dispatch(Action::Remove(list));
                    }
                }
            }));
            steps.push(wait_idle());
            steps.push(once("bulk follow-up", move |_, _, t| {
                let got = t.calls();
                if label.starts_with("Create cross-register") {
                    let m: Vec<String> = picks2.iter().map(|b| format!("({}, {})", b.site_slug, b.username)).collect();
                    let want = format!("create_group(selftest-group, [{}])", m.join(", "));
                    t.check("[bulk] group dialog Create -> create_group", got == [want.clone()], format!("got {got:?} want {want}"));
                } else if label.starts_with("Remove ") {
                    let want: Vec<String> = picks2.iter().map(|b| format!("remove_bot({}, {})", b.username, b.site_slug)).collect();
                    t.check("[bulk] confirm -> 4 x remove_bot in table order", got == want, format!("got {got:?}"));
                }
            }));
        }
        Poll::Insert(steps)
    })
}

/// One action, the exact call list it must produce.
fn action_check(name: &'static str, make: impl Fn(&App) -> (Action, Vec<String>) + 'static) -> Vec<Step> {
    let want_slot: Arc<Mutex<Vec<String>>> = Arc::default();
    let w = Arc::clone(&want_slot);
    vec![
        once(format!("dispatch {name}"), move |app, _, t| {
            let _ = t.calls();
            let (a, want) = make(app);
            *w.lock() = want;
            app.dispatch(a);
        }),
        wait_idle(),
        once(format!("verify {name}"), move |_, _, t| {
            let got = t.calls();
            let want = want_slot.lock().clone();
            t.check(&format!("{name} -> {}", want.join(", ")), got == want, format!("got {got:?}"));
        }),
    ]
}

// State the script leaves behind for the `--expect-restored` run.
const FINAL_TILE_W: f32 = 300.0;
const FINAL_VOLUME: f32 = 0.35;
const FINAL_SORT: (crate::app::SortKey, bool) = (crate::app::SortKey::Size, false);
const FINAL_WINDOW: [f32; 2] = [1320.0, 810.0];

/// Site previews for live-but-not-recording models, and the cached last
/// frame for a model whose recording ended.
fn thumbnail_steps() -> Vec<Step> {
    let mut s: Vec<Step> = Vec::new();
    let base = Arc::new(std::sync::atomic::AtomicU64::new(0));

    let b0 = Arc::clone(&base);
    s.push(once("private filter", move |app, _, t| {
        app.view = ViewMode::Grid;
        app.set_filter(StatusFilter::Private);
        app.tile_w = 230.0;
        app.force_scroll = Some(0.0);
        app.thumbs.clear();
        b0.store((t.cfg.image_fetches)(), Ordering::Relaxed);
    }));
    s.push(wait_ms(2500));
    let b1 = Arc::clone(&base);
    s.push(once("site previews loaded", move |app, _, t| {
        let total = app.model.rows.len();
        let (frames, remote, disk) = app.thumbs.kinds();
        let fetched = (t.cfg.image_fetches)() - b1.load(Ordering::Relaxed);
        t.line(format!("site previews: {total} private models, {remote} tiles with a site picture, {fetched} downloads"));
        t.check("live-but-not-recording tiles show the site's preview image", remote > 0 && frames == 0, format!("frames {frames}, remote {remote}, disk {disk}"));
        t.check("only visible tiles are downloaded", remote < total && fetched as usize <= remote + 4, format!("{fetched} downloads, {remote} shown, {total} models"));
        b1.store(fetched, Ordering::Relaxed);
    }));
    s.extend(screenshot("grid_site_previews"));
    s.push(bench("grid, site previews", |_, _| {}));
    let b2 = Arc::clone(&base);
    s.push(wait_ms(6000));
    s.push(once("site previews refreshed", move |app, _, t| {
        // `base` holds the number of downloads of the first round here.
        let first = b2.load(Ordering::Relaxed);
        let (_, remote, _) = app.thumbs.kinds();
        let cached = app.model.rows.iter().filter(|&&i| app.thumbs.cache_path(&app.model.snap.bots[i].id).is_some_and(|p| p.is_file())).count();
        t.check("site previews are written to the disk cache", cached >= remote && remote > 0, format!("{cached} files for {remote} tiles"));
        app.force_scroll = None;
        t.line(format!("site previews: first round {first} downloads, refresh interval {:?}", app.opts.site_preview_refresh));
    }));
    let b3 = Arc::clone(&base);
    s.push(once("refresh pacing", move |app, _, t| {
        let first = b3.load(Ordering::Relaxed).max(1);
        let all = (t.cfg.image_fetches)();
        let _ = app;
        // ~8.5 s with a 4-5.3 s interval: every tile once more, none more than twice more.
        t.check("visible site previews are refreshed on the interval, not continuously", all >= first * 2 && all <= first * 3 + 8, format!("{all} downloads in total for {first} tiles"));
    }));

    // Last frame of a finished recording.
    let target: Arc<Mutex<Option<BotRef>>> = Arc::new(Mutex::new(None));
    let t0 = Arc::clone(&target);
    s.push(once("recording to stop", move |app, _, t| {
        app.set_filter(StatusFilter::All);
        // The background sweep has cached the frames of the first recording bots by now.
        let pick = app.model.snap.bots.iter().find(|b| b.recording && app.thumbs.cache_path(&b.id).is_some_and(|p| p.is_file()));
        t.check("frames of running recordings are cached in the background", pick.is_some(), String::new());
        if let Some(b) = pick {
            app.search = b.username.clone();
            app.rows_dirty = true;
            *t0.lock() = Some(BotRef::of(b));
        }
    }));
    s.push(wait_ms(900));
    let t1 = Arc::clone(&target);
    s.push(once("stop it", move |app, _, t| {
        let Some(r) = t1.lock().clone() else { return };
        t.check("recording tile shows live frames", app.thumbs.kind_of(&r.id) == Some("frame"), format!("{:?}", app.thumbs.kind_of(&r.id)));
        app.dispatch(Action::Stop(r));
    }));
    s.push(wait_idle());
    s.push(wait_ms(900));
    let t2 = Arc::clone(&target);
    s.push(once("stopped tile keeps its picture", move |app, _, t| {
        let Some(r) = t2.lock().clone() else { return };
        let _ = t.calls();
        let b = app.model.bot(&r.id);
        t.check("the recording was stopped", b.is_some_and(|b| !b.recording), String::new());
        t.check("the tile keeps the last frame when the recording ends", app.thumbs.kind_of(&r.id).is_some(), String::new());
        // Like a restart: nothing in memory, only the disk cache.
        app.thumbs.clear();
    }));
    s.push(wait_ms(900));
    let t3 = Arc::clone(&target);
    s.push(once("offline tile from the disk cache", move |app, _, t| {
        let Some(r) = t3.lock().clone() else { return };
        t.check("an offline model shows the cached last frame of its recording", app.thumbs.kind_of(&r.id) == Some("disk"), format!("{:?}", app.thumbs.kind_of(&r.id)));
    }));
    s.extend(screenshot("grid_last_picture"));
    s.push(once("thumbnail cleanup", move |app, _, _| {
        app.search.clear();
        app.rows_dirty = true;
    }));
    s
}

/// Leave a known, non-default state behind and check that it is saved.
fn prefs_steps() -> Vec<Step> {
    let mut s: Vec<Step> = Vec::new();
    s.push(once("light theme", |app, ctx, _| {
        app.set_light(ctx, true);
        app.view = ViewMode::Table;
        app.set_filter(StatusFilter::All);
        app.sort = (crate::app::SortKey::Smart, true);
        app.rows_dirty = true;
    }));
    s.extend(screenshot("light_table"));
    s.push(once("light grid", |app, _, _| {
        app.view = ViewMode::Grid;
        app.tile_w = 230.0;
    }));
    s.push(wait_ms(1500));
    s.extend(screenshot("light_grid"));
    s.push(once("light theme checks", |app, ctx, t| {
        let v = ctx.global_style().visuals.clone();
        t.check("light theme applies light visuals", !v.dark_mode && v.panel_fill == crate::theme::LIGHT.panel, String::new());
        app.set_light(ctx, false);
        let v = ctx.global_style().visuals.clone();
        t.check("dark theme comes back", v.dark_mode && v.panel_fill == crate::theme::DARK.panel, String::new());
    }));
    s.push(once("prefs: known state", |app, ctx, t| {
        t.check("preferences file is configured", app.prefs_path.is_some(), String::new());
        app.view = ViewMode::Grid;
        app.tile_w = FINAL_TILE_W;
        app.volume = FINAL_VOLUME;
        app.sort = FINAL_SORT;
        app.show_log = false;
        app.set_filter(StatusFilter::Recording);
        app.rows_dirty = true;
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(egui::vec2(FINAL_WINDOW[0], FINAL_WINDOW[1])));
    }));
    s.push(wait_ms(3500));
    s.push(once("prefs: saved", |app, _, t| {
        let Some(path) = app.prefs_path.clone() else { return };
        let p = crate::prefs::Prefs::load(&path);
        let got = (p.view, p.tile_w, p.volume, (p.sort, p.sort_ascending), p.filter);
        let want = (ViewMode::Grid, FINAL_TILE_W, FINAL_VOLUME, FINAL_SORT, StatusFilter::Recording);
        t.check("gui_prefs.json holds view, tile size, volume, sort and filter", got == want, format!("{got:?}"));
        let g = p.window;
        let size_ok = g.is_some_and(|g| (g.w - FINAL_WINDOW[0]).abs() <= 2.0 && (g.h - FINAL_WINDOW[1]).abs() <= 2.0 && !g.maximized);
        t.check("gui_prefs.json holds the window geometry", size_ok && g.is_some_and(|g| g.x.is_some() && g.y.is_some()), format!("{g:?}"));
        t.check("gui_prefs.json holds the column widths", p.col_widths.len() == crate::prefs::TABLE_COLUMNS, format!("{:?}", p.col_widths));
        t.line(format!("preferences: {}", path.display()));
    }));
    s
}

fn script() -> Vec<Step> {
    let mut s: Vec<Step> = Vec::new();

    s.push(wait_ms(1200));
    s.push(once("init", |app, ctx, t| {
        t.hwnd = win::find(&app.opts.title);
        if t.cfg.expect_restored {
            // Must run before the script touches anything.
            let got = (app.view, app.tile_w, app.volume, app.sort, app.filter, app.show_log);
            let want = (ViewMode::Grid, FINAL_TILE_W, FINAL_VOLUME, FINAL_SORT, StatusFilter::Recording, false);
            t.check("restart: view, tile size, volume, sort and filter restored", app.prefs_restored && got == want, format!("{got:?}"));
            let inner = ctx.input(|i| i.viewport().inner_rect);
            let outer = ctx.input(|i| i.viewport().outer_rect);
            let size_ok = inner.is_some_and(|r| (r.width() - FINAL_WINDOW[0]).abs() <= 2.0 && (r.height() - FINAL_WINDOW[1]).abs() <= 2.0);
            t.check("restart: window size restored", size_ok, format!("{:?}, wanted {FINAL_WINDOW:?}", inner.map(|r| r.size())));
            let saved = app.prefs_saved.window;
            let pos_ok = match (saved.and_then(|g| g.restorable_pos()), outer) {
                (Some(p), Some(o)) => (o.min.x - p[0]).abs() <= 2.0 && (o.min.y - p[1]).abs() <= 2.0,
                _ => false,
            };
            t.check("restart: window position restored", pos_ok, format!("{:?}, saved {saved:?}", outer.map(|r| r.min)));
            let widths = &app.prefs_saved.col_widths;
            t.check("restart: column widths were saved", widths.len() == crate::prefs::TABLE_COLUMNS, format!("{widths:?}"));
            app.set_filter(StatusFilter::All);
            app.view = ViewMode::Table;
            app.sort = (crate::app::SortKey::Smart, true);
            app.rows_dirty = true;
        }
        app.refresh(true);
        let n = app.model.snap.bots.len();
        let rec = app.model.counts.by_filter[2];
        t.line(format!("{n} bots, {rec} recording, {} sites, {} groups", app.model.sites.len(), app.model.snap.groups.len()));
        t.check("snapshot has bots", n > 0, String::new());
        t.check("tray icon created", app.tray.is_some() || !app.opts.tray, String::new());
        t.check("window is visible at start", t.hwnd == 0 || t.window_visible(), String::new());
        app.show_detail = false;
    }));

    // ── Frame cost ──────────────────────────────────────────────
    s.push(bench("table idle", |app, _| {
        app.view = ViewMode::Table;
    }));
    s.push(bench("table scrolling", |app, i| {
        let max = (app.model.rows.len() as f32 * 33.0 - 600.0).max(0.0);
        app.force_scroll = Some((i as f32 * 90.0) % max.max(1.0));
    }));
    s.extend(screenshot("table"));
    s.push(once("grid", |app, _, _| {
        app.view = ViewMode::Grid;
        app.tile_w = 230.0;
    }));
    s.push(wait_ms(1500));
    s.push(bench("grid live previews", |_, _| {}));
    s.extend(screenshot("grid"));
    s.push(bench("grid scrolling", |app, i| {
        let cols = 6.0;
        let max = (app.model.rows.len() as f32 / cols * 190.0 - 600.0).max(0.0);
        app.force_scroll = Some((i as f32 * 14.0) % max.max(1.0));
    }));
    s.push(once("recording filter", |app, _, _| {
        app.set_filter(StatusFilter::Recording);
        app.tile_w = 180.0;
    }));
    s.push(wait_ms(1500));
    s.push(bench("grid, only recording (all tiles live)", |_, _| {}));
    s.extend(screenshot("grid_recording"));
    s.push(once("texture cache bounded", |app, _, t| {
        let n = app.thumbs.len();
        t.check("only visible tiles hold textures", n > 0 && n < 200, format!("{n} textures"));
    }));
    s.extend(thumbnail_steps());

    // ── Live preview + audio ────────────────────────────────────
    s.push(once("open live", |app, _, t| {
        app.set_filter(StatusFilter::All);
        app.view = ViewMode::Table;
        app.show_detail = true;
        // Keep the test silent; the device still pulls (zeroed) samples.
        app.muted = true;
        match app.model.snap.bots.iter().find(|b| b.recording).map(|b| b.id.clone()) {
            Some(id) => app.dispatch(Action::LivePreview(id)),
            None => t.check("a recording bot exists", false, String::new()),
        }
    }));
    s.push(step("live frame arrives", |app, _, _| if app.live.as_ref().is_some_and(|l| l.tex.is_some()) { Poll::Done } else { Poll::Wait }));
    s.push(wait_ms(2500));
    s.push(once("live checks", |app, _, t| {
        let l = app.live.as_ref();
        t.check("live view has a texture", l.is_some_and(|l| l.tex.is_some()), String::new());
        let fps = l.map_or(0.0, |l| l.fps);
        t.line(format!("live preview: {fps:.1} fps, texture {:?}", l.and_then(|l| l.tex.as_ref()).map(|t| t.size())));
        t.check("live preview keeps updating", fps > 1.0, format!("{fps:.1} fps"));
        if app.opts.audio.is_some() {
            match &app.audio {
                Some(a) => {
                    t.line(format!("audio: playing={}, peak={:.3}, error={:?}", a.playing(), a.peak(), a.error()));
                    t.check("audio stream opened", a.error().is_none(), format!("{:?}", a.error()));
                    t.check("audio device is pulling samples", a.playing(), String::new());
                }
                None => t.check("audio player started", false, "no player".into()),
            }
        }
    }));
    s.extend(screenshot("live"));
    s.push(bench("table + details + live window", |_, _| {}));
    s.push(once("close live", |app, _, _| {
        app.live_window = false;
        app.show_detail = false;
        app.focus = None;
    }));
    s.push(wait_frames(3));
    s.push(once("live stops when closed", |app, _, t| {
        t.check("live follower and audio stop with the window", app.live.is_none() && app.audio.is_none(), String::new());
    }));

    // ── Context menus ───────────────────────────────────────────
    s.push(step("pick menu targets", |app, _, t| {
        app.refresh(true);
        let bots = &app.model.snap.bots;
        let recording = bots.iter().find(|b| b.recording && b.group_name.is_empty() && !b.use_proxy);
        let stopped = bots.iter().find(|b| !b.running && b.group_name.is_empty());
        let grouped = bots.iter().find(|b| !b.group_name.is_empty());
        let proxied = bots.iter().find(|b| b.use_proxy && b.group_name.is_empty() && b.running && !b.recording);
        let mut steps = Vec::new();
        for (b, what) in [(recording, "recording bot"), (stopped, "stopped bot"), (grouped, "grouped bot"), (proxied, "proxied bot")] {
            match b {
                Some(b) => steps.push(menu_steps(b.id.clone(), what)),
                None => t.check(&format!("mock has a {what}"), false, String::new()),
            }
        }
        Poll::Insert(steps)
    }));
    s.push(bulk_steps());

    // ── Global actions, dialogs, groups ─────────────────────────
    s.extend(action_check("Start all", |_| (Action::StartAll, vec!["start_all()".into()])));
    s.extend(action_check("Stop all", |_| (Action::StopAll, vec!["stop_all()".into()])));
    s.extend(action_check("Resync all", |_| (Action::ResyncAll, vec!["resync_all()".into()])));
    s.extend(action_check("Move all to unprocessed", |_| (Action::MoveUnprocessed(None), vec!["move_to_unprocessed(None, None)".into()])));
    s.extend(action_check("Add dialog (two names)", |app| {
        let site = app.model.sites[0].slug.clone();
        let names = crate::dialogs::parse_usernames("selftest_one, https://example.invalid/selftest_two/");
        (
            Action::Add { usernames: names, site: site.clone(), auto_start: true },
            vec![format!("add_bot(selftest_one, {site}, true)"), format!("add_bot(selftest_two, {site}, true)")],
        )
    }));
    s.push(once("added bots appear", |app, _, t| {
        app.refresh(true);
        let site = app.model.sites[0].slug.clone();
        t.check("added bot is in the snapshot", app.model.bot(&sm_core::bot_id("selftest_one", &site)).is_some(), String::new());
    }));
    s.extend(action_check("Group: make primary", |app| {
        let g = app.model.snap.groups[0].group_name.clone();
        (Action::SetPrimary { name: g.clone(), idx: 1 }, vec![format!("set_primary_pairing({g}, 1)")])
    }));
    s.extend(action_check("Group: remove member", |app| {
        let g = &app.model.snap.groups[0];
        let (site, user) = g.members[0].clone();
        (
            Action::RemoveFromGroup { name: g.group_name.clone(), site: site.clone(), username: user.clone() },
            vec![format!("remove_from_group({}, {site}, {user})", g.group_name)],
        )
    }));
    s.extend(action_check("Group: delete", |app| {
        let g = app.model.snap.groups[0].group_name.clone();
        (Action::RemoveGroup(g.clone()), vec![format!("remove_group({g})")])
    }));
    s.extend(action_check("Import python config", |_| (Action::ImportPython("[]".into()), vec!["import_python_config(2 bytes)".into()])));
    s.push(once("groups window", |app, _, _| {
        app.show_groups = true;
        app.show_disk = true;
        app.show_log = true;
        app.show_about = false;
    }));
    s.push(wait_ms(700));
    s.push(once("panels drawn", |app, _, t| {
        t.check("log panel shows lines", !app.log_view.filtered.is_empty(), format!("{}", app.log_view.filtered.len()));
        t.check("disk usage was measured off-thread", app.bridge.disk.lock().is_some(), String::new());
    }));
    s.extend(screenshot("panels"));
    s.push(bench("log + groups + disk windows open", |_, _| {}));
    s.push(once("close panels", |app, _, t| {
        app.show_groups = false;
        app.show_disk = false;
        app.show_log = false;
        let _ = t.calls();
    }));

    // ── Incognito ───────────────────────────────────────────────
    s.push(once("incognito on", |app, _, _| app.set_incognito(true, true)));
    s.push(wait_idle());
    s.push(wait_frames(4));
    s.push(once("incognito checks", |app, _, t| {
        let got = t.calls();
        t.check("incognito toggle is saved with set_config", got == ["set_config"], format!("{got:?}"));
        t.check("incognito shows only errors", app.filter == StatusFilter::Error && app.model.rows.iter().all(|&i| StatusFilter::Error.matches(&app.model.snap.bots[i])), String::new());
        t.check("incognito drops preview textures", app.thumbs.len() == 0 && app.live.is_none(), String::new());
        t.check("config reflects incognito", app.cfg.incognito_mode, String::new());
        app.view = ViewMode::Grid;
    }));
    s.extend(screenshot("incognito"));
    s.push(once("incognito off", |app, _, _| {
        app.set_incognito(false, true);
        app.view = ViewMode::Table;
    }));
    s.push(wait_idle());
    s.push(wait_frames(4));

    // ── Settings round trip ─────────────────────────────────────
    s.push(once("open settings", |app, _, t| {
        let _ = t.calls();
        app.cfg = app.bridge.ctl.config();
        app.settings = Some(settings::SettingsState::new(app.cfg.clone()));
    }));
    for (tab, name) in settings::TABS {
        s.push(once(format!("settings tab {name}"), move |app, _, _| {
            if let Some(st) = &mut app.settings {
                st.tab = tab;
            }
        }));
        s.push(wait_frames(4));
        s.push(once(format!("settings tab {name} unchanged"), move |app, _, t| {
            let st = app.settings.as_ref();
            let same = st.is_some_and(|s| s.draft == s.original && s.draft == app.bridge.ctl.config());
            t.check(&format!("settings tab \"{name}\": drawing does not alter any field"), same, String::new());
        }));
        if matches!(tab, settings::Tab::General | settings::Tab::Network | settings::Tab::Sites) {
            let shot: &'static str = match tab {
                settings::Tab::General => "settings_general",
                settings::Tab::Network => "settings_network",
                _ => "settings_sites",
            };
            s.extend(screenshot(shot));
        }
    }
    s.push(once("settings save", |app, _, t| {
        // Change one field of every kind, then press Save (same path as the button).
        let Some(st) = &mut app.settings else {
            t.check("settings open", false, String::new());
            return;
        };
        st.draft.web_port = st.draft.web_port.wrapping_add(1).max(1);
        st.draft.filename_format.push_str("_x");
        st.draft.downloads_dir.push("sub");
        st.draft.verify_ssl = !st.draft.verify_ssl;
        st.draft.recorder.speed_low_threshold += 0.01;
        st.draft.encoding.crf += 1;
        t.check("edits mark the editor dirty", st.dirty(), String::new());
        let cfg = st.draft.clone();
        app.dispatch(Action::SaveConfig(Box::new(cfg)));
    }));
    s.push(wait_idle());
    s.push(wait_frames(6));
    s.push(once("settings saved", |app, _, t| {
        let got = t.calls();
        t.check("Save -> set_config", got == ["set_config"], format!("{got:?}"));
        let stored = app.bridge.ctl.config();
        let st = app.settings.as_ref();
        t.check("stored config equals the edited draft, field for field", st.is_some_and(|s| s.draft == stored), String::new());
        t.check("editor is clean after ConfigSaved", st.is_some_and(|s| !s.dirty()), String::new());
        t.check("app picked the saved config up", app.cfg == stored, String::new());
        app.settings = None;
    }));

    // ── Tray ────────────────────────────────────────────────────
    s.push(step("tray", |app, _, t| {
        if app.tray.is_none() || t.hwnd == 0 {
            t.line("tray test skipped (no tray icon or window handle)".into());
            return Poll::Done;
        }
        let mut v = Vec::new();
        v.push(once("hide", |app, ctx, _| app.hide_to_tray(ctx)));
        v.push(wait_ms(900));
        v.push(once("hidden", |app, _, t| {
            t.check("hide to tray: window is hidden", !t.window_visible() && app.hidden, String::new());
        }));
        v.push(wait_ms(600));
        v.push(once("still alive hidden", |app, _, t| {
            // logic() keeps running while hidden, otherwise this step would never run.
            t.line(format!("hidden: script still stepping, ui frames {}", app.stats.frames));
            if let Some(tray) = &app.tray {
                tray.inject(TrayCmd::Toggle);
            }
        }));
        v.push(step("tray click shows the window", |app, _, t| if t.window_visible() && !app.hidden { Poll::Done } else { Poll::Wait }));
        v.push(once("shown", |_, _, t| t.check("tray click: window is visible again", t.window_visible(), String::new())));
        let f0 = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let f1 = Arc::clone(&f0);
        v.push(once("frames mark", move |app, _, _| f1.store(app.stats.frames, Ordering::Relaxed)));
        v.push(wait_ms(700));
        v.push(once("minimize", move |app, ctx, t| {
            let drawn = app.stats.frames - f0.load(Ordering::Relaxed);
            t.check("UI draws again after restore", drawn > 3, format!("{drawn} frames in 0.7 s"));
            app.cfg.minimize_to_tray = true;
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }));
        v.push(step("minimize goes to tray", |app, _, t| if app.hidden && !t.window_visible() { Poll::Done } else { Poll::Wait }));
        v.push(once("minimized", |app, _, t| {
            t.check("minimize button: window hidden to tray", app.hidden && !t.window_visible(), String::new());
            if let Some(tray) = &app.tray {
                tray.inject(TrayCmd::Show);
            }
        }));
        v.push(step("restore after minimize", |app, _, t| if t.window_visible() && !app.hidden && !win::iconic(t.hwnd) { Poll::Done } else { Poll::Wait }));
        v.push(once("restored", |_, _, t| {
            t.check("tray restore after minimize: visible and not minimized", t.window_visible() && !win::iconic(t.hwnd), String::new());
        }));
        v.push(wait_ms(500));
        v.push(once("minimize without tray option", |app, ctx, _| {
            app.cfg.minimize_to_tray = false;
            ctx.send_viewport_cmd(ViewportCommand::Minimized(true));
        }));
        v.push(wait_ms(900));
        v.push(once("plain minimize", |app, ctx, t| {
            t.check("minimize_to_tray off: window only minimizes", !app.hidden && t.window_visible() && win::iconic(t.hwnd), String::new());
            ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        }));
        v.push(wait_ms(600));
        v.push(once("tray start all", |app, _, t| {
            let _ = t.calls();
            if let Some(tray) = &app.tray {
                tray.inject(TrayCmd::StartAll);
            }
        }));
        v.push(wait_ms(300));
        v.push(wait_idle());
        v.push(once("tray start all verify", |_, _, t| {
            let got = t.calls();
            t.check("tray menu \"Start all\" -> start_all()", got == ["start_all()"], format!("{got:?}"));
        }));
        Poll::Insert(v)
    }));
    s.extend(prefs_steps());
    s.extend(screenshot("final"));
    s
}

#[cfg(windows)]
mod win {
    use std::ffi::c_void;
    #[link(name = "user32")]
    extern "system" {
        fn IsWindowVisible(hwnd: *mut c_void) -> i32;
        fn IsIconic(hwnd: *mut c_void) -> i32;
        fn FindWindowW(class: *const u16, title: *const u16) -> *mut c_void;
    }
    pub fn find(title: &str) -> isize {
        let w: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `w` is a valid NUL-terminated UTF-16 string for the call.
        unsafe { FindWindowW(std::ptr::null(), w.as_ptr()) as isize }
    }
    pub fn visible(hwnd: isize) -> bool {
        // SAFETY: IsWindowVisible accepts any handle value and only reads.
        hwnd != 0 && unsafe { IsWindowVisible(hwnd as *mut c_void) } != 0
    }
    pub fn iconic(hwnd: isize) -> bool {
        // SAFETY: IsIconic accepts any handle value and only reads.
        hwnd != 0 && unsafe { IsIconic(hwnd as *mut c_void) } != 0
    }
}

#[cfg(not(windows))]
mod win {
    pub fn find(_title: &str) -> isize {
        0
    }
    pub fn visible(_hwnd: isize) -> bool {
        true
    }
    pub fn iconic(_hwnd: isize) -> bool {
        false
    }
}
