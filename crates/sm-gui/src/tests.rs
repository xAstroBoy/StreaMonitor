//! Headless UI tests: the whole app is drawn into an egui context without
//! a window and driven with synthetic mouse and keyboard events, against a
//! `Control` that records every call.

use crate::app::{Action, App, SortKey, StatusFilter, ViewMode};
use crate::selftest::expected_calls;
use crate::settings::{SettingsState, TABS};
use crate::views::bot_menu;
use crate::GuiOptions;
use async_trait::async_trait;
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect};
use parking_lot::Mutex;
use sm_core::config::{AppConfig, ProxyEntry, SiteOptions};
use sm_core::control::*;
use sm_core::*;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

struct TestCtl {
    bots: Mutex<Vec<BotState>>,
    groups: Mutex<Vec<CrossRegisterGroup>>,
    cfg: Mutex<AppConfig>,
    sites: Vec<SiteSummary>,
    calls: Mutex<Vec<String>>,
    tx: tokio::sync::broadcast::Sender<ManagerEvent>,
    /// `preview()` returns a frame for bots that are recording.
    frames: std::sync::atomic::AtomicBool,
    approvals: Arc<sm_core::approvals::Approvals>,
}

impl TestCtl {
    fn new(n: usize) -> Arc<Self> {
        let sites = vec![
            SiteSummary { name: "StripChat".into(), slug: "SC".into(), color: 0xA2252D },
            SiteSummary { name: "Chaturbate".into(), slug: "CB".into(), color: 0xF47321 },
        ];
        let mut bots = Vec::new();
        for i in 0..n {
            let s = &sites[i % 2];
            let mut b = BotState::new(&s.name, &s.slug, &format!("model{i:03}"));
            b.running = i % 5 != 4;
            b.website_url = format!("https://example.invalid/model{i:03}");
            b.preview_url = format!("//thumbs.example.invalid/model{i:03}.jpg");
            b.status = match i % 5 {
                0 => Status::Public,
                1 => Status::Offline,
                2 => Status::Private,
                3 => Status::Error,
                _ => Status::NotRunning,
            };
            b.recording = i % 5 == 0;
            b.preview_version = if b.recording { 1 } else { 0 };
            b.total_bytes = (i as u64 * 37 % 101) * 1_000_000;
            if b.status == Status::Error {
                b.last_error = "boom".into();
            }
            bots.push(b);
        }
        let (tx, _) = tokio::sync::broadcast::channel(256);
        Arc::new(Self {
            bots: Mutex::new(bots),
            groups: Mutex::new(vec![CrossRegisterGroup { group_name: "duo".into(), members: vec![], link_recording: false, link_status: false }]),
            cfg: Mutex::new(AppConfig::default()),
            sites: if n == 0 { vec![] } else { sites },
            calls: Mutex::new(Vec::new()),
            tx,
            frames: std::sync::atomic::AtomicBool::new(false),
            approvals: Arc::default(),
        })
    }
    fn call(&self, s: String) {
        self.calls.lock().push(s);
        let _ = self.tx.send(ManagerEvent::GroupsChanged);
    }
    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock())
    }
    fn with(&self, u: &str, s: &str, f: impl FnOnce(&mut BotState)) -> CtlResult {
        let mut bots = self.bots.lock();
        let b = bots.iter_mut().find(|b| b.username == u && b.site_slug == s).ok_or("no such model")?;
        f(b);
        Ok(())
    }
}

#[async_trait]
impl Control for TestCtl {
    fn snapshot(&self) -> Snapshot {
        Snapshot { bots: self.bots.lock().clone(), groups: self.groups.lock().clone(), group_states: vec![] }
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ManagerEvent> {
        self.tx.subscribe()
    }
    fn sites(&self) -> Vec<SiteSummary> {
        self.sites.clone()
    }
    async fn add_bot(&self, u: &str, s: &str, a: bool) -> CtlResult {
        self.call(format!("add_bot({u}, {s}, {a})"));
        let site = self.sites.iter().find(|x| x.slug == s).ok_or("unknown site")?;
        self.bots.lock().push(BotState::new(&site.name, s, u));
        Ok(())
    }
    async fn remove_bot(&self, u: &str, s: &str) -> CtlResult {
        self.call(format!("remove_bot({u}, {s})"));
        self.bots.lock().retain(|b| !(b.username == u && b.site_slug == s));
        Ok(())
    }
    async fn start_bot(&self, u: &str, s: &str) -> CtlResult {
        self.call(format!("start_bot({u}, {s})"));
        self.with(u, s, |b| b.running = true)
    }
    async fn stop_bot(&self, u: &str, s: &str) -> CtlResult {
        self.call(format!("stop_bot({u}, {s})"));
        self.with(u, s, |b| {
            b.running = false;
            b.recording = false;
        })
    }
    async fn restart_bot(&self, u: &str, s: &str) -> CtlResult {
        self.call(format!("restart_bot({u}, {s})"));
        Ok(())
    }
    async fn resync_bot(&self, u: &str, s: &str) -> CtlResult<String> {
        self.call(format!("resync_bot({u}, {s})"));
        Ok(String::new())
    }
    async fn edit_bot(&self, ou: &str, os: &str, nu: &str, ns: &str) -> CtlResult {
        self.call(format!("edit_bot({ou}, {os}, {nu}, {ns})"));
        Ok(())
    }
    async fn set_use_proxy(&self, u: &str, s: &str, p: bool) -> CtlResult {
        self.call(format!("set_use_proxy({u}, {s}, {p})"));
        self.with(u, s, |b| b.use_proxy = p)
    }
    async fn move_to_unprocessed(&self, u: Option<&str>, s: Option<&str>) -> CtlResult<String> {
        self.call(format!("move_to_unprocessed({u:?}, {s:?})").replace('"', ""));
        Ok(String::new())
    }
    async fn start_all(&self) -> CtlResult {
        self.call("start_all()".into());
        Ok(())
    }
    async fn stop_all(&self) -> CtlResult {
        self.call("stop_all()".into());
        Ok(())
    }
    async fn resync_all(&self) -> CtlResult<String> {
        self.call("resync_all()".into());
        Ok(String::new())
    }
    async fn create_group(&self, n: &str, m: Vec<(String, String)>) -> CtlResult {
        self.call(format!("create_group({n}, {m:?})"));
        Ok(())
    }
    async fn remove_group(&self, n: &str) -> CtlResult {
        self.call(format!("remove_group({n})"));
        Ok(())
    }
    async fn add_to_group(&self, n: &str, s: &str, u: &str) -> CtlResult {
        self.call(format!("add_to_group({n}, {s}, {u})"));
        Ok(())
    }
    async fn remove_from_group(&self, n: &str, s: &str, u: &str) -> CtlResult {
        self.call(format!("remove_from_group({n}, {s}, {u})"));
        Ok(())
    }
    async fn set_primary_pairing(&self, n: &str, i: usize) -> CtlResult {
        self.call(format!("set_primary_pairing({n}, {i})"));
        Ok(())
    }
    async fn start_group(&self, n: &str) -> CtlResult {
        self.call(format!("start_group({n})"));
        Ok(())
    }
    async fn stop_group(&self, n: &str) -> CtlResult {
        self.call(format!("stop_group({n})"));
        Ok(())
    }
    fn config(&self) -> AppConfig {
        self.cfg.lock().clone()
    }
    async fn set_config(&self, cfg: AppConfig) -> CtlResult {
        self.call("set_config".into());
        *self.cfg.lock() = cfg;
        let _ = self.tx.send(ManagerEvent::ConfigSaved);
        Ok(())
    }
    async fn import_python_config(&self, json: &str) -> CtlResult<ImportResult> {
        self.call(format!("import_python_config({} bytes)", json.len()));
        Ok(ImportResult::default())
    }
    async fn disk_usage(&self) -> DiskUsage {
        DiskUsage { total_bytes: 1000, free_bytes: 400, download_dir_bytes: 100, file_count: 3 }
    }
    fn preview(&self, id: &str, since: u64) -> Option<PreviewFrame> {
        if !self.frames.load(Ordering::Relaxed) || since >= 1 {
            return None;
        }
        // Like a real monitor: no frame once the recording is over.
        self.bots.lock().iter().find(|b| b.id == id && b.recording)?;
        let (w, h) = (96u32, 54u32);
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [(i % 200) as u8, 40, 90, 255]).collect();
        Some(PreviewFrame { rgba: rgba.into(), width: w, height: h, version: 1, jpeg: None, pts_ms: None })
    }
    async fn wait_preview(&self, _: &str, _: u64, timeout_ms: u64) -> Option<PreviewFrame> {
        tokio::time::sleep(Duration::from_millis(timeout_ms.min(50))).await;
        None
    }
    fn recent_logs(&self, _: usize) -> Vec<ManagerEvent> {
        vec![ManagerEvent::Log { level: "info".into(), target: "test".into(), message: "hello".into(), ts_ms: 0 }]
    }
    async fn shutdown(&self) {
        self.call("shutdown()".into());
    }
    fn approvals(&self) -> Option<Arc<sm_core::approvals::Approvals>> {
        Some(Arc::clone(&self.approvals))
    }
}

/// A browser extension asks for a session: the popup shows who, and each
/// button gives its answer to the web server.
#[test]
fn extension_approval_popup() {
    use sm_core::approvals::{Asked, Decision};
    let mut h = H::new(5);
    let a = h.ctl.approvals.clone();
    assert!(a.has_ui(), "the window announces itself");
    let probe = |h: &H| h.ctx.data(|d| d.get_temp::<[Rect; 3]>(egui::Id::new("probe_approval")));
    assert!(probe(&h).is_none(), "no popup without a request");

    let peer: std::net::IpAddr = "192.168.1.20".parse().unwrap();
    for (button, client, want) in [(0, "client-always-0000000", Decision::AlwaysAllow), (1, "client-once-000000000", Decision::Allow), (2, "client-deny-000000000", Decision::Deny)] {
        let origin = "chrome-extension://abcdefghijklmnop";
        assert!(matches!(a.ask(origin, client, "SC Enhancer", peer), Asked::Pending(_)));
        h.frames(3);
        let rects = probe(&h).expect("the popup is drawn");
        // clicking beside the popup answers nothing
        h.click(Pos2::new(5.0, 890.0));
        assert_eq!(a.pending().len(), 1);
        h.click(rects[button].center());
        assert!(a.pending().is_empty(), "button {button} answered");
        assert_eq!(a.ask(origin, client, "SC Enhancer", peer), Asked::Decided(want));
    }
    // the window does not write the list itself: the web server does, with the session
    assert_eq!(h.ctl.take(), Vec::<String>::new());

    // while closing nothing can be approved any more
    let ctx = h.ctx.clone();
    h.app.begin_close(&ctx);
    assert!(!a.has_ui());
}

struct H {
    ctx: egui::Context,
    app: App,
    ctl: Arc<TestCtl>,
    _rt: tokio::runtime::Runtime,
    t: f64,
    /// Window width in points.
    width: f32,
}

impl H {
    fn new(n: usize) -> Self {
        Self::with_ctl(TestCtl::new(n))
    }
    fn with_ctl(ctl: Arc<TestCtl>) -> Self {
        let mut h = Self::with_opts(ctl, GuiOptions::default());
        h.app.sort = (SortKey::Name, true);
        h.app.rows_dirty = true;
        h.frames(3);
        h
    }
    /// The app as started with these options (always without a tray and
    /// without touching the OS).
    fn with_opts(ctl: Arc<TestCtl>, opts: GuiOptions) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let ctx = egui::Context::default();
        let opts = GuiOptions { tray: false, dry_run: true, ..opts };
        let app = App::build(&ctx, ctl.clone(), rt.handle().clone(), opts, false);
        let mut h = Self { ctx, app, ctl, _rt: rt, t: 1.0, width: 1500.0 };
        h.frames(3);
        h
    }
    /// Draw frames for `ms` of real time (background loads finish meanwhile).
    fn run_for(&mut self, ms: u64) {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_millis(ms) {
            self.frames(1);
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    /// Draw frames until `done` holds (at most `ms`); returns whether it did.
    fn run_until(&mut self, ms: u64, mut done: impl FnMut(&mut Self) -> bool) -> bool {
        let t0 = Instant::now();
        loop {
            self.frames(1);
            if done(self) {
                return true;
            }
            if t0.elapsed() >= Duration::from_millis(ms) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }
    fn frame(&mut self, events: Vec<Event>, modifiers: Modifiers) {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(self.width, 900.0))),
            time: Some(self.t),
            events,
            modifiers,
            focused: true,
            ..Default::default()
        };
        self.t += 1.0 / 60.0;
        let app = &mut self.app;
        let _ = self.ctx.run_ui(input, |ui| app.draw(ui));
    }
    fn frames(&mut self, n: usize) {
        for _ in 0..n {
            self.frame(vec![], Modifiers::NONE);
        }
    }
    fn click_with(&mut self, pos: Pos2, button: PointerButton, modifiers: Modifiers) {
        self.frame(vec![Event::PointerMoved(pos)], modifiers);
        self.frame(vec![Event::PointerButton { pos, button, pressed: true, modifiers }], modifiers);
        self.frame(vec![Event::PointerButton { pos, button, pressed: false, modifiers }], modifiers);
        self.frames(2);
    }
    fn click(&mut self, pos: Pos2) {
        self.click_with(pos, PointerButton::Primary, Modifiers::NONE);
    }
    fn right_click(&mut self, pos: Pos2) {
        self.click_with(pos, PointerButton::Secondary, Modifiers::NONE);
    }
    fn key(&mut self, key: Key, modifiers: Modifiers) {
        self.frame(vec![Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }], modifiers);
        self.frame(vec![Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers }], modifiers);
        self.frames(1);
    }
    /// Wait for dispatched actions to finish, then let the UI pick up changes.
    fn idle(&mut self) {
        let t0 = Instant::now();
        std::thread::sleep(Duration::from_millis(5));
        while self.app.bridge.busy.load(Ordering::Relaxed) > 0 && t0.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(5));
        self.app.refresh(true);
        self.frames(2);
    }
    fn row(&self, pos: usize) -> Rect {
        self.ctx.data(|d| d.get_temp(egui::Id::new(("probe_row", pos)))).expect("row is on screen")
    }
    /// A point inside row `pos`, in the Model column (clear of the checkbox
    /// and of the column resize handles).
    fn at(&self, pos: usize) -> Pos2 {
        let r = self.row(pos);
        egui::pos2(r.left() + 300.0, r.center().y)
    }
    fn menu_item(&self, label: &str) -> Option<Rect> {
        self.ctx.data(|d| d.get_temp(egui::Id::new(("probe_menu", label.to_owned()))))
    }
    fn forget_menu(&self, label: &str) {
        self.ctx.data_mut(|d| d.remove::<Rect>(egui::Id::new(("probe_menu", label.to_owned()))));
    }
    fn bot_at(&self, pos: usize) -> BotState {
        self.app.model.snap.bots[self.app.model.rows[pos]].clone()
    }
    fn close_popups(&mut self) {
        self.key(Key::Escape, Modifiers::NONE);
        self.app.live_window = false;
        self.app.edit = None;
        self.app.group_dialog = None;
        self.app.confirm_remove = None;
        self.frames(2);
    }
}

#[test]
fn empty_monitor_draws_every_view_and_window() {
    let mut h = H::new(0);
    assert!(h.app.model.rows.is_empty());
    for view in [ViewMode::Table, ViewMode::Grid] {
        h.app.view = view;
        h.frames(3);
    }
    h.app.show_log = true;
    h.app.show_groups = true;
    h.app.show_disk = true;
    h.app.show_about = true;
    h.app.live_window = true;
    h.app.dispatch(Action::AddDialog);
    h.app.toggle_settings();
    for (tab, _) in TABS {
        h.app.settings.as_mut().unwrap().tab = tab;
        h.frames(2);
    }
    h.app.set_incognito(true, false);
    h.frames(3);
    assert_eq!(h.ctl.take(), Vec::<String>::new(), "drawing must not call any action");
}

#[test]
fn every_view_draws_with_bots_and_all_windows_open() {
    let mut h = H::new(120);
    let id = h.bot_at(0).id;
    h.app.dispatch(Action::Details(id.clone()));
    h.app.dispatch(Action::LivePreview(id));
    h.app.show_log = true;
    h.app.show_groups = true;
    h.app.show_disk = true;
    h.app.show_about = true;
    h.app.dispatch(Action::AddDialog);
    let r = crate::app::BotRef::of(&h.bot_at(1));
    h.app.dispatch(Action::EditDialog(r.clone()));
    h.app.dispatch(Action::CreateGroupDialog(vec![r.clone()]));
    h.app.dispatch(Action::AskRemove(vec![r]));
    for view in [ViewMode::Table, ViewMode::Grid] {
        h.app.view = view;
        for off in [0.0, 400.0, 100_000.0] {
            h.app.force_scroll = Some(off);
            h.frames(2);
        }
    }
    assert!(!h.app.log_view.filtered.is_empty(), "log backlog is shown");
    assert_eq!(h.ctl.take(), Vec::<String>::new());
}

#[test]
fn filters_counts_search_and_sorting() {
    let mut h = H::new(100);
    let c = h.app.model.counts.by_filter;
    assert_eq!(c[0], 100);
    assert_eq!(c[1], 20, "live");
    assert_eq!(c[2], 20, "recording");
    assert_eq!(c[3], 20, "private");
    assert_eq!(c[4], 20, "offline");
    assert_eq!(c[5], 20, "errors");
    assert_eq!(c[6], 20, "paused");
    for (k, f) in StatusFilter::ALL.into_iter().enumerate() {
        h.app.set_filter(f);
        h.frames(1);
        assert_eq!(h.app.model.rows.len(), c[k], "{f:?}");
        assert!(h.app.model.rows.iter().all(|&i| f.matches(&h.app.model.snap.bots[i])));
    }
    h.app.set_filter(StatusFilter::All);
    h.app.search = "MODEL01".into();
    h.app.rows_dirty = true;
    h.frames(1);
    assert_eq!(h.app.model.rows.len(), 10, "case-insensitive substring search");
    h.app.search = "chaturbate".into();
    h.app.rows_dirty = true;
    h.frames(1);
    assert_eq!(h.app.model.rows.len(), 50, "search matches the site name");
    h.app.search.clear();
    h.app.site_filter = Some("SC".into());
    h.app.rows_dirty = true;
    h.frames(1);
    assert!(h.app.model.rows.len() == 50 && h.app.model.rows.iter().all(|&i| h.app.model.snap.bots[i].site_slug == "SC"));
    h.app.site_filter = None;

    h.app.sort = (SortKey::Size, true);
    h.app.rows_dirty = true;
    h.frames(1);
    let sizes: Vec<u64> = h.app.model.rows.iter().map(|&i| h.app.model.snap.bots[i].total_bytes).collect();
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "size sorts largest first");
    h.app.sort = (SortKey::Smart, true);
    h.app.rows_dirty = true;
    h.frames(1);
    let first = h.bot_at(0);
    assert!(first.recording, "smart order puts recordings first");
    let ranks: Vec<u8> = h.app.model.rows.iter().map(|&i| crate::app::status_rank(&h.app.model.snap.bots[i])).collect();
    assert!(ranks.windows(2).all(|w| w[0] <= w[1]));
}

#[test]
fn mouse_selection_click_ctrl_shift_and_escape() {
    let mut h = H::new(60);
    let p = |h: &H, i: usize| h.at(i);
    h.click(p(&h, 1));
    assert_eq!(h.app.selection.len(), 1);
    assert_eq!(h.app.focus.as_deref(), Some(h.bot_at(1).id.as_str()), "click focuses the row");
    h.click_with(p(&h, 3), PointerButton::Primary, Modifiers::COMMAND);
    assert_eq!(h.app.selection.len(), 2, "ctrl-click adds");
    h.click_with(p(&h, 6), PointerButton::Primary, Modifiers::SHIFT);
    let want: std::collections::HashSet<String> = (3..=6).map(|i| h.bot_at(i).id).collect();
    assert_eq!(h.app.selection, want, "shift-click selects the range from the anchor");
    h.click(p(&h, 2));
    assert_eq!(h.app.selection.len(), 1, "plain click replaces the selection");
    h.key(Key::A, Modifiers::COMMAND);
    assert_eq!(h.app.selection.len(), 60, "ctrl+A selects all shown");
    h.key(Key::Escape, Modifiers::NONE);
    assert!(h.app.selection.is_empty(), "escape clears");
}

/// Right-click a row, click each menu entry with the mouse and check the
/// `Control` call it produces.
#[test]
fn context_menu_entries_reach_the_right_control_method() {
    let mut h = H::new(40);
    let mut clicked = Vec::new();
    // Row 0 is a recording bot, row 4 a stopped one.
    for pos in [0usize, 4] {
        // Entries change with the bot's state (Stop becomes Start, "Use
        // proxy" becomes "Use direct connection"), so keep going until every
        // label that ever shows up has been clicked once.
        let mut done = std::collections::HashSet::new();
        loop {
            h.close_popups();
            h.app.selection.clear();
            h.ctl.take();
            let b = h.bot_at(pos);
            let entries = bot_menu(&h.app.model, &Default::default(), &b);
            let Some(e) = entries.iter().find(|e| e.submenu.is_none() && !done.contains(&e.label)).cloned() else { break };
            let label = e.label.clone();
            done.insert(label.clone());
            h.forget_menu(&label);
            let at = h.at(pos);
            h.right_click(at);
            let rect = h.menu_item(&label).unwrap_or_else(|| panic!("menu entry \"{label}\" was drawn"));
            if !e.enabled {
                h.click(rect.center());
                h.idle();
                assert_eq!(h.ctl.take(), Vec::<String>::new(), "disabled \"{label}\" does nothing");
                continue;
            }
            h.click(rect.center());
            h.idle();
            let got = h.ctl.take();
            let want = expected_calls(&e, &b).unwrap_or_else(|| panic!("no expectation for \"{label}\""));
            assert_eq!(got, want, "menu entry \"{label}\" on {}", b.username);
            match label.as_str() {
                "Details" => assert_eq!(h.app.focus.as_deref(), Some(b.id.as_str())),
                "Live preview" => assert!(h.app.live_window),
                "Edit…" => assert!(h.app.edit.as_ref().is_some_and(|d| d.old.username == b.username)),
                "Create cross-register group…" => assert!(h.app.group_dialog.is_some()),
                "Remove…" => assert_eq!(h.app.confirm_remove.as_ref().map(|l| l.len()), Some(1)),
                "Open in browser" => assert_eq!(h.app.dry_effects.as_ref().unwrap().last().unwrap(), &format!("open {}", b.website_url)),
                "Copy URL" => assert_eq!(h.app.dry_effects.as_ref().unwrap().last().unwrap(), &format!("copy {}", b.website_url)),
                "Open recordings folder" => assert!(h.app.dry_effects.as_ref().unwrap().last().unwrap().contains(&b.username)),
                _ => {}
            }
            clicked.push(label);
        }
    }
    for must in ["Stop", "Start", "Restart", "Resync status", "Use proxy", "Use direct connection", "Move recordings to unprocessed", "Edit…", "Remove…", "Details", "Live preview", "Open in browser", "Copy URL", "Open recordings folder", "Create cross-register group…"] {
        assert!(clicked.iter().any(|c| c == must), "\"{must}\" was exercised (clicked: {clicked:?})");
    }
}

#[test]
fn context_menu_on_a_selection_acts_on_all_of_it() {
    let mut h = H::new(40);
    let p = |h: &H, i: usize| h.at(i);
    h.click(p(&h, 1));
    h.click_with(p(&h, 2), PointerButton::Primary, Modifiers::COMMAND);
    h.click_with(p(&h, 3), PointerButton::Primary, Modifiers::COMMAND);
    assert_eq!(h.app.selection.len(), 3);
    let names: Vec<String> = (1..=3).map(|i| h.bot_at(i)).map(|b| format!("{}, {}", b.username, b.site_slug)).collect();
    h.ctl.take();
    h.right_click(p(&h, 2));
    assert_eq!(h.app.selection.len(), 3, "right-click inside the selection keeps it");
    let rect = h.menu_item("Stop 3 models").expect("bulk menu is shown");
    h.click(rect.center());
    h.idle();
    let mut got = h.ctl.take();
    got.sort();
    let want: Vec<String> = names.iter().map(|n| format!("stop_bot({n})")).collect();
    assert_eq!(got, want);

    // Right-click outside the selection switches to that single row.
    h.right_click(p(&h, 8));
    assert_eq!(h.app.selection.len(), 1);
    assert!(h.app.selection.contains(&h.bot_at(8).id));
}

#[test]
fn double_click_opens_live_preview_or_details() {
    let mut h = H::new(40);
    let at = h.at(0);
    assert!(h.bot_at(0).recording);
    h.click(at);
    h.click(at);
    assert!(h.app.live_window, "double-click on a recording row opens the live window");
    h.app.live_window = false;
    h.app.focus = None;
    let at = h.at(1);
    h.click(at);
    h.click(at);
    assert!(!h.app.live_window);
    assert_eq!(h.app.focus.as_deref(), Some(h.bot_at(1).id.as_str()));
}

#[test]
fn keyboard_shortcuts_and_add_dialog_typing() {
    let mut h = H::new(10);
    h.key(Key::L, Modifiers::COMMAND);
    assert!(h.app.show_log);
    h.key(Key::D, Modifiers::COMMAND);
    assert!(h.app.show_disk);
    h.key(Key::Comma, Modifiers::COMMAND);
    assert!(h.app.settings.is_some());
    h.key(Key::Comma, Modifiers::COMMAND);
    assert!(h.app.settings.is_none());

    h.key(Key::N, Modifiers::COMMAND);
    assert!(h.app.add.is_some(), "ctrl+N opens the add dialog");
    h.frames(2);
    h.frame(vec![Event::Text("anna, https://example.invalid/bella/".into())], Modifiers::NONE);
    h.frames(1);
    assert_eq!(h.app.add.as_ref().unwrap().usernames, "anna, https://example.invalid/bella/", "the username box has focus");
    h.ctl.take();
    h.key(Key::Enter, Modifiers::NONE);
    h.idle();
    assert_eq!(h.ctl.take(), ["add_bot(anna, SC, true)", "add_bot(bella, SC, true)"]);
    assert!(h.app.model.bot("anna_SC").is_some(), "the new model shows up");
    h.app.add = None;
    h.frames(2);

    // Delete asks before removing.
    h.app.show_disk = false; // (its window would cover the first rows)
    h.frames(2);
    let at = h.at(0);
    h.click(at);
    assert_eq!(h.app.selection.len(), 1, "row selected");
    assert!(!h.ctx.egui_wants_keyboard_input(), "no text field holds the keyboard after the dialog closed");
    h.key(Key::Delete, Modifiers::NONE);
    assert_eq!(h.app.confirm_remove.as_ref().map(|l| l.len()), Some(1));
    assert_eq!(h.ctl.take(), Vec::<String>::new(), "nothing is removed before confirming");
}

/// Values far outside the ranges the widgets allow, in every field: just
/// showing them must not "fix" them.
fn hostile_config() -> AppConfig {
    let mut c = AppConfig {
        resolution: 4_000_000,
        segment_time: -5,
        recording_mode: 7,
        chunk_size_mb: -1,
        chunk_duration_min: 0,
        resume_grace_sec: 1_000_000,
        split_on_orientation_change: true,
        http_timeout_sec: -30,
        proxy_max_failures: 0,
        proxy_disable_sec: -1,
        web_port: 0,
        min_free_disk_percent: 250.0,
        log_level: "LOUD".into(),
        thumbnail_width: 1,
        thumbnail_columns: 0,
        thumbnail_rows: 999,
        downloads_dir: "relative/../odd path/".into(),
        proxies: vec![ProxyEntry { url: String::new(), proxy_type: sm_core::config::ProxyType::None, rolling: true, enabled: false, name: "x".into() }],
        startup_stagger_ms: 4_000_000_000,
        max_concurrent_recordings: 4_000_000_000,
        notifications: vec![
            sm_core::config::NotifyHook { enabled: false, url: "not a url {event}".into(), command: String::new(), events: vec!["ONLINE".into(), "future_event".into()] },
            sm_core::config::NotifyHook { enabled: true, url: String::new(), command: "\"C:\\odd path\\x.exe\" {file}".into(), events: vec![] },
        ],
        completed_dir: "..\\done\\".into(),
        post_process_command: "  spaced  {file} ".into(),
        log_dir: "relative logs".into(),
        mouflon_keys_url: "ftp://not http/{x}".into(),
        ..Default::default()
    };
    c.site_min_request_interval_ms.insert("SC".into(), 4_000_000_000);
    c.site_min_request_interval_ms.insert("CB".into(), 0);
    c.site_min_request_interval_ms.insert("unknown-site".into(), 5);
    let headers: std::collections::BTreeMap<String, String> =
        [("X-Odd Name:".to_owned(), " v ".to_owned()), (String::new(), String::new())].into_iter().collect();
    c.site_options.insert("SC".into(), SiteOptions { enabled: false, quality: -3, cookies: " a=b;\n c=d ".into(), extra_headers: headers });
    c.site_options.insert("gone-site".into(), SiteOptions { enabled: true, quality: 1_000_000, ..Default::default() });
    let mut vr = VrConfig { fov: 9999, ..Default::default() };
    vr.custom_tags.insert("k".into(), "v".into());
    c.site_vr_defaults.insert("StripChat".into(), vr);
    c.encoding.crf = 99;
    c.encoding.audio_bitrate = 1;
    c.encoding.max_width = 1_000_000;
    c.encoding.threads = 100_000;
    c.encoding.preset = "nonsense".into();
    c.recorder.rw_timeout_sec = 0;
    c.recorder.speed_low_threshold = 9.5;
    c.recorder.max_restarts = -7;
    c
}

#[test]
fn settings_editor_shows_without_changing_and_saves_every_field() {
    let ctl = TestCtl::new(6);
    *ctl.cfg.lock() = hostile_config();
    let mut h = H::with_ctl(ctl);
    h.app.settings = Some(SettingsState::new(h.app.cfg.clone()));
    for (tab, name) in TABS {
        // On the Sites tab, also with each site's session editor open
        // (one with cookies and headers, one without an entry at all).
        for session in ["", "SC", "CB"] {
            let st = h.app.settings.as_mut().unwrap();
            st.tab = tab;
            st.session_site = session.into();
            h.frames(3);
            let st = h.app.settings.as_ref().unwrap();
            assert_eq!(st.draft, hostile_config(), "tab {name} (session editor: {session:?}) changed a value by drawing it");
            assert!(!st.dirty());
        }
    }

    // Edit, then press the real Save button.
    let st = h.app.settings.as_mut().unwrap();
    st.draft.web_port = 8123;
    st.draft.encoding.preset = "fast".into();
    st.draft.recorder.max_restarts = 3;
    st.draft.site_options.get_mut("SC").unwrap().quality = 1080;
    let edited = st.draft.clone();
    h.frames(2);
    h.ctl.take();
    let save = find_button(&mut h, "Save");
    h.click(save);
    h.idle();
    assert_eq!(h.ctl.take(), ["set_config"]);
    assert_eq!(h.ctl.config(), edited, "set_config received the draft unchanged");
    h.frames(3);
    assert_eq!(h.app.cfg, edited, "ConfigSaved refreshes the app's config");
    assert!(!h.app.settings.as_ref().unwrap().dirty(), "editor is clean after saving");
}

/// Where the settings Save button was drawn (recorded by a test probe).
fn find_button(h: &mut H, label: &str) -> Pos2 {
    assert_eq!(label, "Save");
    let rect: Rect = h.ctx.data(|d| d.get_temp(egui::Id::new("probe_save"))).expect("settings window is open");
    rect.center()
}

#[test]
fn incognito_hides_previews_and_filters_to_errors() {
    let mut h = H::new(50);
    h.app.view = ViewMode::Grid;
    h.frames(2);
    h.app.set_incognito(true, true);
    h.idle();
    assert_eq!(h.ctl.take(), ["set_config"]);
    assert!(h.ctl.config().incognito_mode);
    assert_eq!(h.app.filter, StatusFilter::Error);
    assert_eq!(h.app.model.rows.len(), 10);
    assert_eq!(h.app.thumbs.len(), 0);
    h.app.dispatch(Action::LivePreview(h.bot_at(0).id));
    h.frames(3);
    assert!(h.app.live.is_none(), "no live frames are fetched in incognito");
}

#[test]
fn closing_calls_shutdown_once() {
    let mut h = H::new(3);
    let ctx = h.ctx.clone();
    h.app.begin_close(&ctx);
    h.app.begin_close(&ctx);
    let t0 = Instant::now();
    while !h.app.bridge.shutdown_done.load(Ordering::Acquire) && t0.elapsed() < Duration::from_secs(3) {
        std::thread::sleep(Duration::from_millis(5));
    }
    h.frames(2);
    assert_eq!(h.ctl.take(), ["shutdown()"]);
}

/// Regression: the first right-click on a row also opens the details
/// panel. That used to change the table's widget ids and close the menu
/// that had just opened.
#[test]
fn context_menu_survives_the_details_panel_opening() {
    let mut h = H::new(40);
    assert!(h.app.focus.is_none());
    let at = h.at(0);
    h.right_click(at);
    assert!(h.app.focus.is_some(), "right-click focuses the row, which shows the details panel");
    h.frames(4);
    assert!(egui::Popup::is_any_open(&h.ctx), "the context menu is still open");
    let item = h.menu_item("Stop").unwrap();
    assert!(item.width() > 150.0, "menu was laid out for real, not only in its sizing pass");
}

/// The same for the grid, plus: toggling the log panel must not disturb it.
#[test]
fn grid_context_menu_and_panel_toggles() {
    let mut h = H::new(40);
    h.app.view = ViewMode::Grid;
    h.frames(3);
    // First tile: top-left of the central area.
    let at = egui::pos2(120.0, 220.0);
    h.right_click(at);
    assert_eq!(h.app.selection.len(), 1, "right-click selected a tile");
    h.app.show_log = true;
    h.frames(3);
    assert!(egui::Popup::is_any_open(&h.ctx));
    let b = h.app.model.bot(h.app.selection.iter().next().unwrap()).unwrap().clone();
    let label = if b.running { "Stop" } else { "Start" };
    let rect = h.menu_item(label).unwrap();
    h.ctl.take();
    h.click(rect.center());
    h.idle();
    let call = if b.running { "stop_bot" } else { "start_bot" };
    assert_eq!(h.ctl.take(), [format!("{call}({}, {})", b.username, b.site_slug)]);
}

// ── Site previews, thumbnail cache, preferences ─────────────────────────

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("sm-gui-test-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Serves one JPEG for every URL and records what was asked for.
struct TestFetcher {
    urls: Mutex<Vec<String>>,
    fail: std::sync::atomic::AtomicBool,
    jpeg: Vec<u8>,
}
impl TestFetcher {
    fn new() -> Arc<Self> {
        let src = image::RgbImage::from_fn(320, 180, |x, y| image::Rgb([(x / 2) as u8, y as u8, 120]));
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(src).write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        Arc::new(Self { urls: Mutex::new(Vec::new()), fail: std::sync::atomic::AtomicBool::new(false), jpeg })
    }
    fn count(&self) -> usize {
        self.urls.lock().len()
    }
}
impl crate::ImageFetcher for TestFetcher {
    fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        self.urls.lock().push(url.to_owned());
        std::thread::sleep(Duration::from_millis(15));
        if self.fail.load(Ordering::Relaxed) {
            anyhow::bail!("HTTP 503");
        }
        Ok(self.jpeg.clone())
    }
}

fn grid_of_private(ctl: Arc<TestCtl>, dir: &std::path::Path, fetcher: &Arc<TestFetcher>, refresh: Duration) -> H {
    let opts = GuiOptions {
        data_dir: Some(dir.to_owned()),
        images: Some(fetcher.clone()),
        site_preview_refresh: refresh,
        ..Default::default()
    };
    let mut h = H::with_opts(ctl, opts);
    h.app.view = ViewMode::Grid;
    h.app.set_filter(StatusFilter::Private);
    h.frames(2);
    h
}

/// Number of textures that show a site preview, once loading has settled.
fn settled_remote(h: &mut H) -> usize {
    let mut last = (usize::MAX, Instant::now());
    h.run_until(8000, |h| {
        let n = h.app.thumbs.kinds().1;
        if n != last.0 {
            last = (n, Instant::now());
        }
        n > 0 && last.1.elapsed() > Duration::from_millis(400)
    });
    h.app.thumbs.kinds().1
}

#[test]
fn site_previews_load_only_for_visible_tiles_and_are_cached() {
    let dir = temp_dir("remote");
    let private = |ctl: &TestCtl| ctl.bots.lock().iter().filter(|b| b.status == Status::Private).count();

    // 1. Live-but-not-recording tiles get the site's picture; tiles that
    //    are scrolled out of view cost nothing.
    let fetcher = TestFetcher::new();
    let ctl = TestCtl::new(400);
    let total = private(&ctl);
    let mut h = grid_of_private(ctl, &dir, &fetcher, Duration::from_secs(45));
    let shown = settled_remote(&mut h);
    let urls = fetcher.urls.lock().clone();
    assert!(shown >= 5, "visible tiles got a picture ({shown})");
    assert!(shown < total, "only visible tiles are loaded: {shown} of {total}");
    assert_eq!(urls.len(), shown, "one download per visible tile");
    let mut unique = urls.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), urls.len(), "no tile was downloaded twice");
    assert!(urls.iter().all(|u| u.starts_with("https://thumbs.example.invalid/model")), "scheme-less URLs become https: {urls:?}");
    for u in &urls {
        let name = u.rsplit('/').next().unwrap().trim_end_matches(".jpg");
        let b = h.app.model.snap.bots.iter().find(|b| b.username == name).unwrap();
        assert_eq!(b.status, Status::Private, "{name} is not in the filtered view");
        assert_eq!(h.app.thumbs.kind_of(&b.id), Some("remote"));
        assert!(h.app.thumbs.cache_path(&b.id).unwrap().is_file(), "{name} is in the disk cache");
    }
    // Nothing is downloaded again before the refresh interval is over.
    h.run_for(700);
    assert_eq!(fetcher.count(), shown, "no refetch within the refresh interval");
    // The details panel shows the same picture without another download.
    let id = h.app.model.snap.bots[h.app.model.rows[0]].id.clone();
    h.app.dispatch(Action::Details(id));
    h.run_for(300);
    assert_eq!(fetcher.count(), shown, "details panel reuses the cached picture");
    drop(h);

    // 2. After a restart the pictures come from the disk cache.
    let fetcher2 = TestFetcher::new();
    let mut h = grid_of_private(TestCtl::new(400), &dir, &fetcher2, Duration::from_secs(45));
    assert_eq!(settled_remote(&mut h), shown);
    assert_eq!(fetcher2.count(), 0, "fresh cache files are reused across restarts");
    drop(h);

    // 3. Once the interval is over, visible tiles are refreshed.
    std::thread::sleep(Duration::from_millis(1500));
    let fetcher3 = TestFetcher::new();
    let mut h = grid_of_private(TestCtl::new(400), &dir, &fetcher3, Duration::from_secs(1));
    assert!(h.run_until(8000, |_| fetcher3.count() >= shown), "stale cache files are downloaded again ({} of {shown})", fetcher3.count());
    h.run_for(300);
    let n = fetcher3.count();
    assert!(n <= shown * 2, "refresh is paced, not a loop: {n} downloads for {shown} tiles");
    // ...and keeps happening while the tiles stay visible.
    assert!(h.run_until(8000, |_| fetcher3.count() >= n + shown), "tiles are refreshed again after another interval");
    drop(h);

    // 4. A failing site: the stale picture from the cache is shown, and
    //    the downloads are not retried in a loop.
    let fetcher4 = TestFetcher::new();
    fetcher4.fail.store(true, Ordering::Relaxed);
    let mut h = grid_of_private(TestCtl::new(400), &dir, &fetcher4, Duration::from_secs(1));
    assert!(h.run_until(8000, |h| h.app.thumbs.len() >= shown), "cached pictures are shown");
    assert!(h.run_until(8000, |_| fetcher4.count() >= shown), "stale tiles try to refresh");
    h.run_for(1500);
    assert_eq!(h.app.thumbs.len(), shown, "the old pictures stay when the download fails");
    assert_eq!(fetcher4.count(), shown, "failed downloads back off instead of retrying in a loop");
    drop(h);

    // 4b. The same with nothing in memory and only stale files on disk.
    std::thread::sleep(Duration::from_millis(1500));
    let mut h = grid_of_private(TestCtl::new(400), &dir, &fetcher4, Duration::from_secs(1));
    assert!(h.run_until(8000, |h| h.app.thumbs.kinds().2 >= shown), "stale cache files are shown when the site is down");
    drop(h);

    // 5. Incognito loads nothing at all.
    let fetcher5 = TestFetcher::new();
    let ctl = TestCtl::new(400);
    ctl.cfg.lock().incognito_mode = true;
    let mut h = grid_of_private(ctl, &temp_dir("remote-incognito"), &fetcher5, Duration::from_secs(1));
    h.run_for(400);
    assert_eq!((fetcher5.count(), h.app.thumbs.len()), (0, 0), "incognito downloads and shows nothing");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn last_frame_of_a_recording_is_kept_for_the_offline_tile() {
    let dir = temp_dir("lastframe");
    let opts = || GuiOptions { data_dir: Some(dir.clone()), ..Default::default() };
    let ctl = TestCtl::new(10);
    ctl.frames.store(true, Ordering::Relaxed);
    let mut h = H::with_opts(ctl.clone(), opts());
    h.app.view = ViewMode::Grid;
    let rec = h.app.model.snap.bots.iter().find(|b| b.recording).unwrap().clone();
    let never = h.app.model.snap.bots.iter().find(|b| b.status == Status::Offline).unwrap().clone();
    let path = h.app.thumbs.cache_path(&rec.id).unwrap();

    // While it records, the tile shows live frames and the newest frame is
    // written to the cache in the background.
    assert!(h.run_until(8000, |h| h.app.thumbs.kind_of(&rec.id) == Some("frame")), "recording tile shows frames");
    assert!(h.run_until(8000, |_| path.is_file()), "the frame of a running recording reaches the cache");

    // The recording ends and the model goes offline: the tile keeps its picture.
    ctl.with(&rec.username, &rec.site_slug, |b| {
        b.recording = false;
        b.preview_version = 0;
        b.status = Status::Offline;
    })
    .unwrap();
    h.app.refresh(true);
    h.run_for(300);
    assert!(h.app.thumbs.kind_of(&rec.id).is_some(), "the tile keeps the last frame when the recording ends");
    drop(h);

    // After a restart the offline tile shows the cached frame; a model that
    // never recorded has a placeholder.
    let mut h = H::with_opts(ctl.clone(), opts());
    h.app.view = ViewMode::Grid;
    assert!(h.run_until(8000, |h| h.app.thumbs.kind_of(&rec.id) == Some("disk")), "offline tile shows the cached last frame");
    assert_eq!(h.app.thumbs.kind_of(&never.id), None, "nothing is invented for a model without pictures");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preferences_survive_a_restart() {
    let dir = temp_dir("prefs");
    let opts = || GuiOptions { data_dir: Some(dir.clone()), ..Default::default() };
    let file = dir.join(crate::prefs::FILE_NAME);

    // Nothing is written in a dry run without a data directory.
    let h = H::new(10);
    assert!(h.app.prefs_path.is_none());
    drop(h);

    let mut h = H::with_opts(TestCtl::new(40), opts());
    assert!(!h.app.prefs_restored, "first run starts from the defaults");
    assert_eq!(h.app.col_widths.len(), crate::prefs::TABLE_COLUMNS, "table column widths are tracked");
    assert!(h.app.col_widths.iter().all(|w| *w > 10.0), "{:?}", h.app.col_widths);
    h.app.view = ViewMode::Grid;
    h.app.tile_w = 300.0;
    h.app.volume = 0.35;
    h.app.muted = true;
    h.app.sort = (SortKey::Size, false);
    h.app.set_filter(StatusFilter::Recording);
    h.app.site_filter = Some("CB".into());
    h.app.show_detail = false;
    h.app.show_log = true;
    h.app.log_view.levels = [true, true, false, true, false];
    h.frames(2);
    // The periodic check writes changes without being asked (off-thread).
    h.app.prefs_checked = Instant::now() - Duration::from_secs(5);
    let ctx = h.ctx.clone();
    h.app.housekeeping(&ctx);
    assert!(h.run_until(5000, |_| file.is_file()), "changes are saved automatically");
    let want = h.app.collect_prefs();
    assert!(h.run_until(5000, |_| crate::prefs::Prefs::load(&file) == want), "file holds the current preferences");
    drop(h);

    let h = H::with_opts(TestCtl::new(40), opts());
    let a = &h.app;
    assert!(a.prefs_restored);
    assert_eq!((a.view, a.tile_w, a.volume, a.muted), (ViewMode::Grid, 300.0, 0.35, true));
    assert_eq!((a.sort, a.filter, a.site_filter.as_deref()), ((SortKey::Size, false), StatusFilter::Recording, Some("CB")));
    assert_eq!((a.show_detail, a.show_log, a.log_view.levels), (false, true, [true, true, false, true, false]));
    assert!(a.model.rows.iter().all(|&i| a.model.snap.bots[i].recording && a.model.snap.bots[i].site_slug == "CB"), "restored filters are applied");
    assert!(!a.model.rows.is_empty());

    // Column widths: what the file says is what the table uses.
    let mut p = h.app.collect_prefs();
    p.view = ViewMode::Table;
    p.filter = StatusFilter::All;
    p.site_filter = Some("no-such-site".into());
    p.col_widths = vec![26.0, 150.0, 260.0, 90.0, 70.0, 111.0, 99.0, 77.0, 88.0, 44.0, 71.0, 39.0, 300.0];
    drop(h);
    p.save(&file).unwrap();
    let mut h = H::with_opts(TestCtl::new(40), opts());
    h.frames(3);
    for i in 1..12 {
        assert!((h.app.col_widths[i] - p.col_widths[i]).abs() < 1.0, "column {i}: {:?}", h.app.col_widths);
    }
    assert_eq!(h.app.site_filter, None, "a filter for a site that no longer exists is dropped");
    // Unchanged preferences are not rewritten.
    let before = std::fs::metadata(&file).unwrap().modified().unwrap();
    h.app.col_widths = p.col_widths.clone();
    h.app.site_filter = p.site_filter.clone();
    h.app.save_prefs(true);
    assert_eq!(std::fs::metadata(&file).unwrap().modified().unwrap(), before);
    drop(h);

    // Incognito forces its own filter but does not overwrite the user's.
    p.filter = StatusFilter::Recording;
    p.site_filter = None;
    p.save(&file).unwrap();
    let ctl = TestCtl::new(40);
    ctl.cfg.lock().incognito_mode = true;
    let mut h = H::with_opts(ctl, opts());
    assert_eq!(h.app.filter, StatusFilter::Error);
    h.app.tile_w = 222.0;
    h.app.save_prefs(true);
    let saved = crate::prefs::Prefs::load(&file);
    assert_eq!((saved.filter, saved.tile_w), (StatusFilter::Recording, 222.0));
    drop(h);

    // A damaged file does not stop the app.
    std::fs::write(&file, "\u{0}garbage").unwrap();
    let h = H::with_opts(TestCtl::new(5), opts());
    assert_eq!(h.app.view, ViewMode::Table);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn default_sort_is_recording_then_live_then_name_ignoring_case() {
    let ctl = TestCtl::new(6);
    {
        let mut bots = ctl.bots.lock();
        let set = |b: &mut BotState, name: &str, status: Status, recording: bool| {
            b.username = name.into();
            b.status = status;
            b.recording = recording;
            b.running = true;
        };
        set(&mut bots[0], "bob", Status::Offline, false);
        set(&mut bots[1], "Zed", Status::Public, true);
        set(&mut bots[2], "carl", Status::Public, false);
        set(&mut bots[3], "amy", Status::Public, true);
        set(&mut bots[4], "Alice", Status::Online, false);
        set(&mut bots[5], "Dora", Status::Private, false);
    }
    // No preferences, nothing overridden: this is what a new user sees.
    let h = H::with_opts(ctl, GuiOptions::default());
    assert_eq!(h.app.sort, (SortKey::Smart, true));
    let names: Vec<&str> = h.app.model.rows.iter().map(|&i| h.app.model.snap.bots[i].username.as_str()).collect();
    assert_eq!(names, ["amy", "Zed", "Alice", "carl", "Dora", "bob"]);
}

/// The two halves of the top bar must not run into each other, from the
/// smallest window the app allows up to a wide one.
#[test]
fn top_bar_fits_at_every_window_width() {
    let mut h = H::new(30);
    for width in [1000.0, 1100.0, 1180.0, 1250.0, 1320.0, 1480.0, 1500.0, 1700.0, 2400.0] {
        for view in [ViewMode::Table, ViewMode::Grid] {
            h.width = width;
            h.app.view = view;
            h.app.search = "a fairly long search text".into();
            h.frames(3);
            let slack: f32 = h.ctx.data(|d| d.get_temp(egui::Id::new("probe_topbar_slack"))).unwrap();
            assert!(slack >= 0.0, "top bar overlaps by {:.0} px at width {width} in {view:?}", -slack);
        }
    }
    // The measurement does notice an overlap: far below the minimum
    // window width nothing can fit.
    h.width = 500.0;
    h.frames(3);
    let slack: f32 = h.ctx.data(|d| d.get_temp(egui::Id::new("probe_topbar_slack"))).unwrap();
    assert!(slack < 0.0, "probe is blind to overlaps ({slack})");
}

#[test]
fn light_theme_draws_everything_and_is_remembered() {
    let dir = temp_dir("light");
    let opts = || GuiOptions { data_dir: Some(dir.clone()), ..Default::default() };
    let mut h = H::with_opts(TestCtl::new(40), opts());
    let ctx = h.ctx.clone();
    assert!(ctx.global_style().visuals.dark_mode, "dark is the default");
    h.app.set_light(&ctx, true);
    for view in [ViewMode::Table, ViewMode::Grid] {
        h.app.view = view;
        h.app.show_log = true;
        h.app.show_groups = true;
        h.app.show_disk = true;
        h.app.show_about = true;
        h.app.toggle_settings();
        let id = h.app.model.snap.bots[0].id.clone();
        h.app.dispatch(Action::Details(id));
        h.frames(4);
        h.app.toggle_settings();
    }
    let v = ctx.global_style().visuals.clone();
    assert!(!v.dark_mode);
    assert_eq!((v.panel_fill, v.override_text_color), (crate::theme::LIGHT.panel, Some(crate::theme::LIGHT.text)));
    h.app.save_prefs(true);
    drop(h);

    let mut h = H::with_opts(TestCtl::new(40), opts());
    assert!(h.app.light, "the theme is restored");
    assert!(!h.ctx.global_style().visuals.dark_mode);
    let ctx = h.ctx.clone();
    h.app.set_light(&ctx, false);
    h.frames(2);
    assert_eq!(ctx.global_style().visuals.panel_fill, crate::theme::DARK.panel);
    let _ = std::fs::remove_dir_all(&dir);
}
