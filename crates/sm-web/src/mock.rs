//! An in-memory `Control` with fake models, for developing the dashboard
//! and for the integration tests (`--features mock`).
//!
//! `cargo run -p sm-web --example mock_server`

use async_trait::async_trait;
use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use sm_core::config::AppConfig;
use sm_core::control::*;
use sm_core::{bot_id, BotState, CrossRegisterGroup, Gender, ModelGroupState, PairingState, PreviewFrame, Status};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, Notify};
use tokio_util::sync::CancellationToken;

pub const SITES: &[(&str, &str, u32)] = &[
    ("Chaturbate", "CB", 0xF47321),
    ("StripChat", "SC", 0xA2252D),
    ("StripChatVR", "SCVR", 0xD14B55),
    ("BongaCams", "BC", 0x8E44AD),
    ("Cam4", "C4", 0xFC531D),
    ("CamSoda", "CS", 0x00B4D8),
    ("MyFreeCams", "MFC", 0x2E8B57),
    ("Flirt4Free", "F4F", 0xE91E63),
    ("Streamate", "SM", 0x3F51B5),
    ("CherryTV", "CHTV", 0xD81B60),
    ("XLoveCam", "XLC", 0xC2185B),
];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

pub struct MockControl {
    bots: RwLock<Vec<BotState>>,
    groups: RwLock<Vec<CrossRegisterGroup>>,
    group_running: RwLock<HashMap<String, bool>>,
    config: RwLock<AppConfig>,
    previews: Mutex<HashMap<String, PreviewFrame>>,
    frame_ready: Notify,
    logs: Mutex<VecDeque<ManagerEvent>>,
    tx: broadcast::Sender<ManagerEvent>,
    rng: Mutex<Rng>,
    started: Instant,
    /// Set by `shutdown()`, so a test can see the call.
    pub shutdown_called: AtomicBool,
    /// Extension sign-in requests; a test plays the desktop window on it.
    pub approvals: Arc<sm_core::approvals::Approvals>,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn site_of(slug: &str) -> Option<&'static (&'static str, &'static str, u32)> {
    SITES.iter().find(|s| s.1.eq_ignore_ascii_case(slug) || s.0.eq_ignore_ascii_case(slug))
}

/// A frame that is different for every bot and every version: a colour
/// gradient with a bar that moves, so a refresh is visible.
fn make_frame(seed: u64, version: u64, w: u32, h: u32, as_jpeg: bool) -> PreviewFrame {
    let (r0, g0, b0) = ((seed >> 8) as u8, (seed >> 20) as u8, (seed >> 32) as u8);
    let bar = ((version * 23 + seed % 97) % w as u64) as u32;
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let t = (x * 255 / w) as u8;
            let u = (y * 255 / h) as u8;
            let on_bar = x >= bar && x < bar + w / 24;
            let checker = ((x / 40 + y / 40 + (seed % 2) as u32) % 2) as u8 * 14;
            if on_bar {
                rgba.extend_from_slice(&[245, 245, 250, 255]);
            } else {
                rgba.extend_from_slice(&[
                    (r0 / 2).wrapping_add(t / 3).saturating_add(checker),
                    (g0 / 2).wrapping_add(u / 3).saturating_add(checker),
                    (b0 / 2).wrapping_add(((t as u16 + u as u16) / 6) as u8).saturating_add(checker),
                    255,
                ]);
            }
        }
    }
    if as_jpeg {
        let rgb: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
        let mut out = Vec::new();
        let img = image::RgbImage::from_raw(w, h, rgb).expect("frame size");
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode_image(&img).expect("jpeg");
        PreviewFrame { rgba: Bytes::new(), width: w, height: h, version, jpeg: Some(Bytes::from(out)), pts_ms: None }
    } else {
        PreviewFrame { rgba: Bytes::from(rgba), width: w, height: h, version, jpeg: None, pts_ms: None }
    }
}

impl MockControl {
    pub fn new(count: usize) -> Arc<Self> {
        Self::with_config(count, AppConfig::default())
    }

    pub fn with_config(count: usize, config: AppConfig) -> Arc<Self> {
        const A: &[&str] = &["sweet", "wild", "lady", "miss", "hot", "cute", "dark", "little", "golden", "crazy", "shy", "red", "blue", "sunny", "lucky", "velvet"];
        const B: &[&str] = &["anna", "kitty", "luna", "mia", "rose", "jade", "nova", "ivy", "lola", "zoe", "emma", "bella", "chloe", "sasha", "nika", "aria", "maya", "lexi", "ruby", "eva"];
        const COUNTRIES: &[&str] = &["US", "RO", "CO", "RU", "UA", "DE", "GB", "ES", "BR", "PH", "", ""];
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let mut bots = Vec::with_capacity(count);
        let mut used = std::collections::HashSet::new();
        while bots.len() < count {
            let site = SITES[rng.below(SITES.len())];
            let sep = ["", "_", "-", "x"][rng.below(4)];
            let name = format!("{}{sep}{}{}", A[rng.below(A.len())], B[rng.below(B.len())], if rng.chance(70) { (rng.below(99) + 1).to_string() } else { String::new() });
            if !used.insert(bot_id(&name, site.1)) {
                continue;
            }
            let mut b = BotState::new(site.0, site.1, &name);
            let roll = rng.below(100);
            b.status = match roll {
                0..=13 => Status::Public,
                14..=18 => Status::Private,
                19..=21 => Status::Online,
                22..=62 => Status::Offline,
                63..=82 => Status::LongOffline,
                83..=88 => Status::NotRunning,
                89..=91 => Status::Error,
                92..=93 => Status::RateLimit,
                94..=95 => Status::NotExist,
                96 => Status::Cloudflare,
                97 => Status::Restricted,
                _ => Status::Offline,
            };
            b.prev_status = Status::Offline;
            b.running = b.status != Status::NotRunning;
            b.recording = b.status == Status::Public;
            b.gender = [Gender::Female, Gender::Female, Gender::Female, Gender::Male, Gender::Couple, Gender::Trans, Gender::Unknown][rng.below(7)];
            b.country = COUNTRIES[rng.below(COUNTRIES.len())].to_string();
            b.mobile = rng.chance(10);
            b.website_url = format!("https://example.com/{}/{}", site.1.to_lowercase(), name);
            b.room_id = (100_000 + rng.below(900_000)).to_string();
            b.file_count = rng.below(60) as u32;
            b.total_bytes = rng.next() % (6 << 30);
            b.last_status_change_ms = now_ms() - (rng.next() % 86_400_000) as i64;
            b.use_proxy = rng.chance(8);
            if b.status == Status::Error {
                b.consecutive_errors = 1 + rng.below(5) as u32;
                b.last_error = "HTTP 502 from the room API".into();
                b.last_http_code = 502;
            }
            if b.recording {
                b.recording_stats.started = Some(Instant::now() - Duration::from_secs(rng.next() % 7200));
                b.recording_stats.bytes_written = rng.next() % (3 << 30);
                b.recording_stats.current_speed = 1.0;
                b.recording_stats.recording_width = 1920;
                b.recording_stats.recording_height = 1080;
                b.recording_stats.current_file = format!("{name}_{}_20261213_120000.mkv", site.1);
                b.current_file = b.recording_stats.current_file.clone();
            }
            bots.push(b);
        }
        // a few cross-site groups from the first bots
        let mut groups = Vec::new();
        for (i, pair) in bots.chunks(2).take(6).enumerate() {
            if pair.len() == 2 {
                groups.push(CrossRegisterGroup {
                    group_name: format!("group-{}", i + 1),
                    members: pair.iter().map(|b| (b.site_slug.clone(), b.username.clone())).collect(),
                    link_recording: true,
                    link_status: true,
                });
            }
        }
        for g in &groups {
            for (site, user) in &g.members {
                if let Some(b) = bots.iter_mut().find(|b| b.site_slug == *site && b.username == *user) {
                    b.group_name = g.group_name.clone();
                }
            }
        }
        let me = Arc::new(Self {
            bots: RwLock::new(bots),
            groups: RwLock::new(groups),
            group_running: RwLock::new(HashMap::new()),
            config: RwLock::new(config),
            previews: Mutex::new(HashMap::new()),
            frame_ready: Notify::new(),
            logs: Mutex::new(VecDeque::new()),
            tx: broadcast::channel(4096).0,
            rng: Mutex::new(rng),
            started: Instant::now(),
            shutdown_called: AtomicBool::new(false),
            approvals: Arc::default(),
        });
        // every recording bot starts with a frame
        let ids: Vec<String> = me.bots.read().iter().filter(|b| b.recording).map(|b| b.id.clone()).collect();
        for id in ids {
            me.push_frame(&id);
        }
        me.log("info", "mock", &format!("Mock manager ready with {count} models"));
        me
    }

    fn seed_of(id: &str) -> u64 {
        id.bytes().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ b as u64).wrapping_mul(0x1000_0000_01b3))
    }

    /// Makes a new preview frame for a bot and bumps its `preview_version`.
    pub fn push_frame(&self, id: &str) {
        let seed = Self::seed_of(id);
        let Some(version) = self.bots.read().iter().find(|b| b.id == id).map(|b| b.preview_version + 1) else { return };
        // half of the bots deliver raw RGBA, half a ready JPEG, like the
        // two paths the real recorder may take
        let frame = if seed % 2 == 0 { make_frame(seed, version, 480, 270, false) } else { make_frame(seed, version, 640, 360, true) };
        // the frame is in place before its version number can be seen
        self.previews.lock().insert(id.to_string(), frame);
        if let Some(b) = self.bots.write().iter_mut().find(|b| b.id == id) {
            b.preview_version = version;
        }
        self.frame_ready.notify_waiters();
    }

    pub fn log(&self, level: &str, target: &str, message: &str) {
        let ev = ManagerEvent::Log { level: level.into(), target: target.into(), message: message.into(), ts_ms: now_ms() };
        let mut logs = self.logs.lock();
        if logs.len() >= 2000 {
            logs.pop_front();
        }
        logs.push_back(ev.clone());
        drop(logs);
        let _ = self.tx.send(ev);
    }

    fn emit(&self, ev: ManagerEvent) {
        let _ = self.tx.send(ev);
    }

    fn with_bot<T>(&self, username: &str, site: &str, f: impl FnOnce(&mut BotState) -> T) -> CtlResult<T> {
        let mut bots = self.bots.write();
        let b = bots
            .iter_mut()
            .find(|b| b.username == username && (b.site_slug.eq_ignore_ascii_case(site) || b.site_name.eq_ignore_ascii_case(site)))
            .ok_or_else(|| format!("Model not found: {username} [{site}]"))?;
        let out = f(b);
        let id = b.id.clone();
        drop(bots);
        self.emit(ManagerEvent::BotChanged { id });
        Ok(out)
    }

    fn set_status(b: &mut BotState, status: Status) {
        if b.status != status {
            b.prev_status = b.status;
            b.status = status;
            b.last_status_change_ms = now_ms();
        }
    }

    /// One step of fake activity: status changes, recording counters,
    /// new preview frames, a log line now and then.
    pub fn step(&self) {
        let mut events = Vec::new();
        let mut frames = Vec::new();
        let mut started = Vec::new();
        {
            let mut rng = self.rng.lock();
            let mut bots = self.bots.write();
            let n = bots.len();
            if n == 0 {
                return;
            }
            // a few status flips per step
            for _ in 0..(n / 800).max(1) {
                let b = &mut bots[rng.below(n)];
                if !b.running {
                    continue;
                }
                match b.status {
                    Status::Public => {
                        if rng.chance(30) {
                            Self::set_status(b, if rng.chance(50) { Status::Private } else { Status::Offline });
                            b.recording = false;
                            b.recording_stats.started = None;
                            b.recording_stats.duration_sec = 0;
                            b.file_count += 1;
                            events.push(ManagerEvent::RecordingStopped { id: b.id.clone(), file: b.current_file.clone() });
                            b.current_file.clear();
                        }
                    }
                    Status::Offline | Status::Private | Status::Online | Status::LongOffline => {
                        if rng.chance(35) {
                            Self::set_status(b, Status::Public);
                            b.recording = true;
                            b.recording_stats = Default::default();
                            b.recording_stats.started = Some(Instant::now());
                            b.recording_stats.current_speed = 1.0;
                            b.recording_stats.recording_width = 1920;
                            b.recording_stats.recording_height = 1080;
                            b.current_file = format!("{}_{}_{}.mkv", b.username, b.site_slug, chrono::Local::now().format("%Y%m%d_%H%M%S"));
                            b.recording_stats.current_file = b.current_file.clone();
                            events.push(ManagerEvent::RecordingStarted { id: b.id.clone(), file: b.current_file.clone() });
                            started.push(b.id.clone());
                        }
                    }
                    _ => {
                        if rng.chance(40) {
                            Self::set_status(b, Status::Offline);
                            b.consecutive_errors = 0;
                            b.last_error.clear();
                        }
                    }
                }
                events.push(ManagerEvent::BotChanged { id: b.id.clone() });
            }
            for b in bots.iter_mut().filter(|b| b.recording) {
                let s = &mut b.recording_stats;
                let add = 150_000 + rng.next() % 400_000;
                s.bytes_written += add;
                s.segments_recorded += 1;
                s.current_speed = 0.9 + (rng.next() % 20) as f64 / 100.0;
                s.duration_sec = s.started.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                b.total_bytes += add;
                // about one new frame per bot every two seconds
                if rng.chance(25) {
                    frames.push(b.id.clone());
                }
            }
        }
        // an unoptimized build encodes slowly; keep a step well under its period
        if frames.len() > 64 {
            let k = self.started.elapsed().as_millis() as usize % frames.len();
            frames.rotate_left(k);
            frames.truncate(64);
        }
        // a recording that starts always has its first frame
        for id in started.into_iter().chain(frames) {
            self.push_frame(&id);
        }
        for ev in events {
            if let ManagerEvent::RecordingStarted { id, file } = &ev {
                self.log("info", "recorder", &format!("[{id}] Recording started: {file}"));
            }
            if let ManagerEvent::RecordingStopped { id, .. } = &ev {
                self.log("info", "recorder", &format!("[{id}] Recording stopped"));
            }
            self.emit(ev);
        }
        if self.rng.lock().chance(12) {
            let (level, msg) = [
                ("debug", "Playlist refreshed, 3 new segments"),
                ("info", "Status check round finished"),
                ("warn", "Slow answer from the room API (2.4 s)"),
                ("error", "HTTP 429 from the status endpoint; backing off"),
            ][self.rng.lock().below(4)];
            self.log(level, "mock", msg);
        }
    }

    /// Runs `step()` twice a second until `shutdown`.
    pub fn spawn_activity(self: &Arc<Self>, shutdown: CancellationToken) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(500));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    _ = tick.tick() => {
                        // Encoding the frames is CPU work. On a runtime
                        // worker it would hold back every task this step
                        // wakes (the web hub first of all).
                        let me = me.clone();
                        let _ = tokio::task::spawn_blocking(move || me.step()).await;
                    }
                }
            }
        });
    }

    fn group_states(&self, bots: &[BotState]) -> Vec<ModelGroupState> {
        let running = self.group_running.read();
        self.groups
            .read()
            .iter()
            .map(|g| {
                let pairings: Vec<PairingState> = g
                    .members
                    .iter()
                    .map(|(site, user)| {
                        let b = bots.iter().find(|b| b.site_slug == *site && b.username == *user);
                        PairingState { site: site.clone(), username: user.clone(), last_status: b.map(|b| b.status), mobile: b.is_some_and(|b| b.mobile) }
                    })
                    .collect();
                let active = pairings.iter().position(|p| p.last_status == Some(Status::Public)).unwrap_or(0);
                let a = pairings.get(active).cloned().unwrap_or_default();
                ModelGroupState {
                    group_name: g.group_name.clone(),
                    running: *running.get(&g.group_name).unwrap_or(&true),
                    recording: a.last_status == Some(Status::Public),
                    active_pairing_idx: active as i32,
                    active_site: a.site,
                    active_username: a.username,
                    active_status: a.last_status,
                    active_mobile: a.mobile,
                    pairings,
                }
            })
            .collect()
    }

    fn with_group(&self, name: &str, f: impl FnOnce(&mut CrossRegisterGroup) -> CtlResult) -> CtlResult {
        let mut groups = self.groups.write();
        let g = groups.iter_mut().find(|g| g.group_name == name).ok_or_else(|| format!("Group not found: {name}"))?;
        f(g)?;
        drop(groups);
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }
}

#[async_trait]
impl Control for MockControl {
    fn snapshot(&self) -> Snapshot {
        let bots = self.bots.read().clone();
        let group_states = self.group_states(&bots);
        Snapshot { bots, groups: self.groups.read().clone(), group_states }
    }

    fn subscribe(&self) -> broadcast::Receiver<ManagerEvent> {
        self.tx.subscribe()
    }

    fn sites(&self) -> Vec<SiteSummary> {
        SITES.iter().map(|(name, slug, color)| SiteSummary { name: name.to_string(), slug: slug.to_string(), color: *color }).collect()
    }

    async fn add_bot(&self, username: &str, site: &str, auto_start: bool) -> CtlResult {
        let s = site_of(site).ok_or_else(|| format!("Unknown site: {site}"))?;
        let id = bot_id(username, s.1);
        {
            let mut bots = self.bots.write();
            if bots.iter().any(|b| b.id == id) {
                return Err(format!("{username} [{}] already exists", s.1));
            }
            let mut b = BotState::new(s.0, s.1, username);
            b.running = auto_start;
            b.status = if auto_start { Status::Offline } else { Status::NotRunning };
            b.website_url = format!("https://example.com/{}/{username}", s.1.to_lowercase());
            bots.push(b);
        }
        self.log("info", "manager", &format!("Added {username} [{}]", s.1));
        self.emit(ManagerEvent::BotAdded { id });
        Ok(())
    }

    async fn remove_bot(&self, username: &str, site: &str) -> CtlResult {
        let id = {
            let mut bots = self.bots.write();
            let i = bots
                .iter()
                .position(|b| b.username == username && b.site_slug.eq_ignore_ascii_case(site))
                .ok_or_else(|| format!("Model not found: {username} [{site}]"))?;
            bots.remove(i).id
        };
        self.previews.lock().remove(&id);
        self.emit(ManagerEvent::BotRemoved { id });
        Ok(())
    }

    async fn start_bot(&self, username: &str, site: &str) -> CtlResult {
        self.with_bot(username, site, |b| {
            b.running = true;
            if b.status == Status::NotRunning {
                Self::set_status(b, Status::Offline);
            }
        })
    }

    async fn stop_bot(&self, username: &str, site: &str) -> CtlResult {
        self.with_bot(username, site, |b| {
            b.running = false;
            b.recording = false;
            b.recording_stats = Default::default();
            b.current_file.clear();
            Self::set_status(b, Status::NotRunning);
        })
    }

    async fn restart_bot(&self, username: &str, site: &str) -> CtlResult {
        self.stop_bot(username, site).await?;
        self.start_bot(username, site).await
    }

    async fn resync_bot(&self, username: &str, site: &str) -> CtlResult<String> {
        self.with_bot(username, site, |b| format!("{} [{}] resynced", b.username, b.site_slug))
    }

    async fn edit_bot(&self, old_user: &str, old_site: &str, new_user: &str, new_site: &str) -> CtlResult {
        let s = site_of(new_site).ok_or_else(|| format!("Unknown site: {new_site}"))?;
        let new_id = bot_id(new_user, s.1);
        let old_id = {
            let mut bots = self.bots.write();
            let i = bots
                .iter()
                .position(|b| b.username == old_user && b.site_slug.eq_ignore_ascii_case(old_site))
                .ok_or_else(|| format!("Model not found: {old_user} [{old_site}]"))?;
            if bots[i].id != new_id && bots.iter().any(|b| b.id == new_id) {
                return Err(format!("{new_user} [{}] already exists", s.1));
            }
            let b = &mut bots[i];
            let old = std::mem::replace(&mut b.id, new_id.clone());
            b.username = new_user.into();
            b.site_name = s.0.into();
            b.site_slug = s.1.into();
            old
        };
        if old_id != new_id {
            self.emit(ManagerEvent::BotRemoved { id: old_id });
            self.emit(ManagerEvent::BotAdded { id: new_id });
        }
        Ok(())
    }

    async fn set_use_proxy(&self, username: &str, site: &str, use_proxy: bool) -> CtlResult {
        self.with_bot(username, site, |b| b.use_proxy = use_proxy)
    }

    async fn move_to_unprocessed(&self, username: Option<&str>, site: Option<&str>) -> CtlResult<String> {
        match (username, site) {
            (Some(u), Some(s)) => self.with_bot(u, s, |b| {
                let n = b.file_count;
                b.file_count = 0;
                b.total_bytes = 0;
                format!("Moved {n} file(s) of {} to unprocessed", b.username)
            }),
            _ => Ok("Moved all finished recordings to unprocessed".into()),
        }
    }

    async fn start_all(&self) -> CtlResult {
        for b in self.bots.write().iter_mut() {
            b.running = true;
            if b.status == Status::NotRunning {
                Self::set_status(b, Status::Offline);
            }
        }
        self.emit(ManagerEvent::BotChanged { id: String::new() });
        Ok(())
    }

    async fn stop_all(&self) -> CtlResult {
        for b in self.bots.write().iter_mut() {
            b.running = false;
            b.recording = false;
            b.recording_stats = Default::default();
            Self::set_status(b, Status::NotRunning);
        }
        self.emit(ManagerEvent::BotChanged { id: String::new() });
        Ok(())
    }

    async fn resync_all(&self) -> CtlResult<String> {
        Ok(format!("Resynced {} models", self.bots.read().len()))
    }

    async fn create_group(&self, name: &str, members: Vec<(String, String)>) -> CtlResult {
        {
            let mut groups = self.groups.write();
            if groups.iter().any(|g| g.group_name == name) {
                return Err(format!("Group already exists: {name}"));
            }
            groups.push(CrossRegisterGroup { group_name: name.into(), members, link_recording: true, link_status: true });
        }
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }

    async fn remove_group(&self, name: &str) -> CtlResult {
        {
            let mut groups = self.groups.write();
            let before = groups.len();
            groups.retain(|g| g.group_name != name);
            if groups.len() == before {
                return Err(format!("Group not found: {name}"));
            }
        }
        for b in self.bots.write().iter_mut().filter(|b| b.group_name == name) {
            b.group_name.clear();
        }
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }

    async fn add_to_group(&self, name: &str, site: &str, username: &str) -> CtlResult {
        self.with_group(name, |g| {
            if g.members.iter().any(|(s, u)| s == site && u == username) {
                return Err("Already a member".into());
            }
            g.members.push((site.into(), username.into()));
            Ok(())
        })?;
        let _ = self.with_bot(username, site, |b| b.group_name = name.into());
        Ok(())
    }

    async fn remove_from_group(&self, name: &str, site: &str, username: &str) -> CtlResult {
        self.with_group(name, |g| {
            let before = g.members.len();
            g.members.retain(|(s, u)| !(s == site && u == username));
            if g.members.len() == before {
                return Err("Member not found".into());
            }
            Ok(())
        })?;
        let _ = self.with_bot(username, site, |b| b.group_name.clear());
        Ok(())
    }

    async fn set_primary_pairing(&self, name: &str, idx: usize) -> CtlResult {
        self.with_group(name, |g| {
            if idx >= g.members.len() {
                return Err("Pairing index out of range".into());
            }
            let m = g.members.remove(idx);
            g.members.insert(0, m);
            Ok(())
        })
    }

    async fn start_group(&self, name: &str) -> CtlResult {
        self.with_group(name, |_| Ok(()))?;
        self.group_running.write().insert(name.into(), true);
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }

    async fn stop_group(&self, name: &str) -> CtlResult {
        self.with_group(name, |_| Ok(()))?;
        self.group_running.write().insert(name.into(), false);
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }

    fn config(&self) -> AppConfig {
        self.config.read().clone()
    }

    async fn set_config(&self, cfg: AppConfig) -> CtlResult {
        *self.config.write() = cfg;
        self.emit(ManagerEvent::ConfigSaved);
        Ok(())
    }

    fn approvals(&self) -> Option<Arc<sm_core::approvals::Approvals>> {
        Some(Arc::clone(&self.approvals))
    }

    async fn import_python_config(&self, json: &str) -> CtlResult<ImportResult> {
        let v: serde_json::Value = serde_json::from_str(json).map_err(|e| format!("Invalid JSON: {e}"))?;
        let list = v.as_array().ok_or("Expected a JSON array of models")?;
        let mut r = ImportResult::default();
        for m in list {
            let (Some(u), Some(s)) = (m.get("username").and_then(|x| x.as_str()), m.get("site").and_then(|x| x.as_str())) else {
                r.failed += 1;
                r.errors.push("entry without username/site".into());
                continue;
            };
            match self.add_bot(u, s, m.get("running").and_then(|x| x.as_bool()).unwrap_or(true)).await {
                Ok(()) => r.imported += 1,
                Err(e) if e.contains("already exists") => r.skipped += 1,
                Err(e) => {
                    r.failed += 1;
                    r.errors.push(e);
                }
            }
        }
        Ok(r)
    }

    async fn disk_usage(&self) -> DiskUsage {
        let bots = self.bots.read();
        let used: u64 = bots.iter().map(|b| b.total_bytes).sum();
        let total = 16u64 << 40;
        DiskUsage { total_bytes: total, free_bytes: total.saturating_sub(used + (2u64 << 40)), download_dir_bytes: used, file_count: bots.iter().map(|b| b.file_count as u64).sum() }
    }

    fn preview(&self, bot_id: &str, since_version: u64) -> Option<PreviewFrame> {
        self.previews.lock().get(bot_id).filter(|f| f.version > since_version).cloned()
    }

    async fn wait_preview(&self, bot_id: &str, since_version: u64, timeout_ms: u64) -> Option<PreviewFrame> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let waiting = self.frame_ready.notified();
            if let Some(f) = self.preview(bot_id, since_version) {
                return Some(f);
            }
            if tokio::time::timeout_at(deadline, waiting).await.is_err() {
                return None;
            }
        }
    }

    fn recent_logs(&self, max: usize) -> Vec<ManagerEvent> {
        let logs = self.logs.lock();
        logs.iter().skip(logs.len().saturating_sub(max)).cloned().collect()
    }

    async fn shutdown(&self) {
        let _ = self.started;
        self.shutdown_called.store(true, Ordering::SeqCst);
    }
}
