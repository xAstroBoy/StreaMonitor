//! Runs the GUI against a fake monitor.
//!
//! ```text
//! cargo run -p sm-gui --example mock_gui                      # play with it
//! cargo run -p sm-gui --example mock_gui -- --bots 1500
//! cargo run --release -p sm-gui --example mock_gui -- --selftest --bots 1500 --out <dir>
//! ```
//!
//! `--selftest` drives the real window through every feature, checks that
//! each UI action reaches the right `Control` method (the mock records
//! every call), measures frame cost and exits non-zero on any failure.
//! Run it a second time with `--expect-restored` (same `--out`) to check
//! that view, sort, filters and window geometry came back from
//! `gui_prefs.json`. `--data <dir>` chooses where preferences and the
//! thumbnail cache go.

use async_trait::async_trait;
use parking_lot::Mutex;
use sm_core::config::{AppConfig, ProxyEntry, RecorderTuning, ProxyType, SiteOptions};
use sm_core::control::*;
use sm_core::*;
use sm_gui::selftest::{Report, SelfTestConfig};
use sm_gui::{AudioChunk, AudioTap, GuiOptions, ImageFetcher};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

const SITES: &[(&str, &str, u32)] = &[
    ("StripChat", "SC", 0xA2252D),
    ("Chaturbate", "CB", 0xF47321),
    ("BongaCams", "BC", 0x8B1A1A),
    ("Cam4", "C4", 0xFC531D),
    ("CamSoda", "CS", 0x29B6F6),
    ("Flirt4Free", "F4F", 0x7E57C2),
    ("MyFreeCams", "MFC", 0x2E7D32),
    ("Streamate", "SM", 0x1565C0),
    ("StripChatVR", "SCVR", 0xD81B60),
    ("Cherry.tv", "CHTV", 0xC2185B),
    ("ManyVids", "MV", 0x26A69A),
    ("XLoveCam", "XLC", 0x101010),
];

const NAMES: &[&str] = &[
    "aurora", "bella", "coral", "dahlia", "ember", "freya", "gaia", "hazel", "iris", "juno", "kira", "luna", "mira",
    "nova", "opal", "piper", "quinn", "raven", "sage", "tessa", "uma", "violet", "willow", "xena", "yara", "zoe",
];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

struct State {
    bots: Vec<BotState>,
    groups: Vec<CrossRegisterGroup>,
    config: AppConfig,
}

struct MockControl {
    state: Mutex<State>,
    calls: Mutex<Vec<String>>,
    events: broadcast::Sender<ManagerEvent>,
    logs: Mutex<Vec<ManagerEvent>>,
    start: Instant,
    stop: AtomicBool,
    log_seq: AtomicU64,
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn seed_of(id: &str) -> u64 {
    id.bytes().fold(1469598103934665603u64, |h, b| (h ^ b as u64).wrapping_mul(1099511628211))
}

impl MockControl {
    fn new(n: usize, config: AppConfig) -> Arc<Self> {
        let mut rng = Rng(0x9E3779B97F4A7C15);
        let mut bots = Vec::with_capacity(n);
        for i in 0..n {
            let (site, slug, _) = SITES[i % SITES.len()];
            let username = format!("{}_{}{}", NAMES[i % NAMES.len()], NAMES[(i / NAMES.len() + i * 7) % NAMES.len()], i);
            let mut b = BotState::new(site, slug, &username);
            b.website_url = format!("https://{}.example/{}", site.to_lowercase(), username);
            b.preview_url = format!("https://img.{}.example/{}.jpg", site.to_lowercase(), username);
            b.running = true;
            b.gender = Gender::from((i % 4) as i32);
            b.country = ["US", "DE", "RO", "CO", "", "UA"][i % 6].into();
            b.last_status_change_ms = now_ms() - rng.below(86_400_000 * 3) as i64;
            b.file_count = rng.below(40) as u32;
            b.total_bytes = rng.below(60) * 1_073_741_824 / 4;
            b.room_id = format!("{}", 100_000 + i);
            match i % 10 {
                0..=3 => {
                    b.status = Status::Public;
                    b.recording = true;
                    b.mobile = i % 20 == 0;
                    let (w, h) = [(1920, 1080), (1280, 720), (2560, 1440), (3840, 2160)][i % 4];
                    b.recording_stats.recording_width = if b.mobile { h } else { w };
                    b.recording_stats.recording_height = if b.mobile { w } else { h };
                    b.recording_stats.duration_sec = rng.below(4 * 3600);
                    b.recording_stats.bytes_written = b.recording_stats.duration_sec * 500_000;
                    b.recording_stats.current_speed = 1.0;
                    b.current_file = format!("downloads/{username} [{slug}]/{username}_{slug}_2026-12-13_10-00-00.mkv");
                    b.recording_stats.current_file = b.current_file.clone();
                }
                4 => b.status = Status::Private,
                5 | 6 => b.status = Status::Offline,
                7 => {
                    b.status = if i % 20 == 7 { Status::LongOffline } else { Status::NotRunning };
                    b.running = b.status != Status::NotRunning;
                }
                8 => {
                    b.status = [Status::Error, Status::RateLimit, Status::Cloudflare, Status::ConnectionError][(i / 10) % 4];
                    b.last_error = ["HTTP 500 from API", "429 Too Many Requests", "Cloudflare challenge", "connection timed out"][(i / 10) % 4].into();
                    b.last_http_code = [500, 429, 503, 0][(i / 10) % 4];
                    b.consecutive_errors = 1 + rng.below(8) as u32;
                }
                _ => {
                    b.status = Status::Offline;
                    b.use_proxy = true;
                }
            }
            bots.push(b);
        }
        // A few cross-register groups of three offline accounts each.
        let mut groups = Vec::new();
        let candidates: Vec<usize> = (0..n).filter(|i| matches!(i % 10, 5 | 6)).take(12).collect();
        for (g, chunk) in candidates.chunks(3).enumerate() {
            if chunk.len() < 3 {
                break;
            }
            let name = format!("{}-group", NAMES[g % NAMES.len()]);
            let mut members = Vec::new();
            for &i in chunk {
                bots[i].group_name = name.clone();
                members.push((bots[i].site_slug.clone(), bots[i].username.clone()));
            }
            groups.push(CrossRegisterGroup { group_name: name, members, link_recording: true, link_status: g % 2 == 0 });
        }

        let (events, _) = broadcast::channel(4096);
        Arc::new(Self {
            state: Mutex::new(State { bots, groups, config }),
            calls: Mutex::new(Vec::new()),
            events,
            logs: Mutex::new(Vec::new()),
            start: Instant::now(),
            stop: AtomicBool::new(false),
            log_seq: AtomicU64::new(0),
        })
    }

    fn call(&self, s: String) {
        self.calls.lock().push(s);
    }
    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock())
    }
    fn emit(&self, ev: ManagerEvent) {
        let _ = self.events.send(ev);
    }
    fn log(&self, level: &str, target: &str, message: String) {
        let ev = ManagerEvent::Log { level: level.into(), target: target.into(), message, ts_ms: now_ms() };
        let mut logs = self.logs.lock();
        logs.push(ev.clone());
        if logs.len() > 5000 {
            logs.drain(..1000);
        }
        drop(logs);
        self.emit(ev);
    }

    /// Frame version of a recording bot at this instant: every bot has
    /// its own period, 4 to 8 frames a second.
    fn version_now(&self, id: &str) -> u64 {
        let period = 125 + seed_of(id) % 125;
        1 + self.start.elapsed().as_millis() as u64 / period
    }

    fn with_bot<R>(&self, username: &str, site: &str, f: impl FnOnce(&mut BotState) -> R) -> CtlResult<R> {
        let mut st = self.state.lock();
        let b = st
            .bots
            .iter_mut()
            .find(|b| b.username == username && (b.site_slug == site || b.site_name == site))
            .ok_or_else(|| format!("no such model {username} on {site}"))?;
        let r = f(b);
        let id = b.id.clone();
        drop(st);
        self.emit(ManagerEvent::BotChanged { id });
        Ok(r)
    }

    /// Simulated network latency of an action.
    async fn lag(&self) {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    /// Background churn: recording counters move, statuses flip, logs flow.
    fn spawn_activity(self: &Arc<Self>, rt: &tokio::runtime::Handle) {
        let me = Arc::clone(self);
        rt.spawn(async move {
            let mut rng = Rng(0xD1B54A32D192ED03);
            let mut tick = 0u64;
            while !me.stop.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(100)).await;
                tick += 1;
                let mut changed = Vec::new();
                {
                    let mut st = me.state.lock();
                    let n = st.bots.len();
                    if n == 0 {
                        continue;
                    }
                    if tick.is_multiple_of(10) {
                        for b in st.bots.iter_mut().filter(|b| b.recording) {
                            b.recording_stats.duration_sec += 1;
                            b.recording_stats.bytes_written += 480_000 + rng.below(80_000);
                            b.recording_stats.segments_recorded += 1;
                            b.recording_stats.current_speed = 0.9 + rng.below(20) as f64 / 100.0;
                            b.total_bytes += 500_000;
                        }
                    }
                    // ~60 change events a second.
                    for _ in 0..6 {
                        let i = rng.below(n as u64) as usize;
                        let b = &mut st.bots[i];
                        if rng.below(40) == 0 && b.running && !b.recording && b.group_name.is_empty() && !b.use_proxy {
                            b.prev_status = b.status;
                            b.status = if b.status == Status::Offline { Status::Private } else { Status::Offline };
                            b.last_status_change_ms = now_ms();
                        }
                        changed.push(b.id.clone());
                    }
                }
                for id in changed {
                    me.emit(ManagerEvent::BotChanged { id });
                }
                for _ in 0..2 {
                    let k = me.log_seq.fetch_add(1, Ordering::Relaxed);
                    let (level, msg) = match k % 23 {
                        0 => ("warn", format!("stall suspected, speed 0.{}x", 40 + k % 40)),
                        7 => ("error", "segment download failed: HTTP 502".to_owned()),
                        3 | 11 => ("debug", format!("playlist refreshed, {} new segments", 1 + k % 4)),
                        _ => ("info", format!("segment {} written", k)),
                    };
                    let (site, _, _) = SITES[(k as usize) % SITES.len()];
                    me.log(level, &format!("{site}/{}", NAMES[(k as usize) % NAMES.len()]), msg);
                }
            }
        });
    }
}

/// Synthetic camera frame: colored gradient, a moving band and a bouncing
/// blob, so it is obvious on screen whether tiles really update.
fn gen_frame(seed: u64, version: u64, portrait: bool) -> PreviewFrame {
    let (w, h) = if portrait { (270u32, 480u32) } else { (480u32, 270u32) };
    let mut rgba = vec![0u8; (w * h * 4) as usize];
    let base = [
        60 + (seed % 150) as i32,
        60 + ((seed >> 8) % 150) as i32,
        60 + ((seed >> 16) % 150) as i32,
    ];
    let t = version as i32;
    let band = (t * 9).rem_euclid(w as i32 + h as i32);
    let (cx, cy) = (
        (w as i32 / 2) + (((t * 7) % 200) - 100).abs() - 50,
        (h as i32 / 2) + (((t * 5) % 120) - 60).abs() - 30,
    );
    let r2 = (h as i32 / 5).pow(2);
    for y in 0..h as i32 {
        let shade = 255 - (y * 140 / h as i32);
        let row = (y as u32 * w * 4) as usize;
        for x in 0..w as i32 {
            let mut c = [base[0] * shade / 255, base[1] * shade / 255, base[2] * shade / 255];
            let d = (x + y - band).abs();
            if d < 14 {
                let k = (14 - d) * 9;
                c = [c[0] + k, c[1] + k, c[2] + k];
            }
            let (dx, dy) = (x - cx, y - cy);
            if dx * dx + dy * dy < r2 {
                c = [235, 200 - (seed % 60) as i32, 170];
            }
            // Fine checker detail so scaling quality is visible.
            if (x / 4 + y / 4) % 2 == 0 {
                c = [c[0] - 6, c[1] - 6, c[2] - 6];
            }
            let i = row + x as usize * 4;
            rgba[i] = c[0].clamp(0, 255) as u8;
            rgba[i + 1] = c[1].clamp(0, 255) as u8;
            rgba[i + 2] = c[2].clamp(0, 255) as u8;
            rgba[i + 3] = 255;
        }
    }
    PreviewFrame { rgba: rgba.into(), width: w, height: h, version, jpeg: None, pts_ms: None }
}

#[async_trait]
impl Control for MockControl {
    fn snapshot(&self) -> Snapshot {
        let st = self.state.lock();
        let mut bots = st.bots.clone();
        for b in bots.iter_mut().filter(|b| b.recording) {
            b.preview_version = self.version_now(&b.id);
        }
        let group_states = st
            .groups
            .iter()
            .map(|g| {
                let pairings: Vec<PairingState> = g
                    .members
                    .iter()
                    .map(|(site, user)| {
                        let b = st.bots.iter().find(|b| &b.username == user && &b.site_slug == site);
                        PairingState { site: site.clone(), username: user.clone(), last_status: b.map(|b| b.status), mobile: false }
                    })
                    .collect();
                ModelGroupState {
                    group_name: g.group_name.clone(),
                    running: true,
                    recording: false,
                    active_pairing_idx: 0,
                    active_site: g.members.first().map(|m| m.0.clone()).unwrap_or_default(),
                    active_username: g.members.first().map(|m| m.1.clone()).unwrap_or_default(),
                    active_status: pairings.first().and_then(|p| p.last_status),
                    active_mobile: false,
                    pairings,
                }
            })
            .collect();
        Snapshot { bots, groups: st.groups.clone(), group_states }
    }

    fn subscribe(&self) -> broadcast::Receiver<ManagerEvent> {
        self.events.subscribe()
    }

    fn sites(&self) -> Vec<SiteSummary> {
        SITES.iter().map(|(n, s, c)| SiteSummary { name: (*n).into(), slug: (*s).into(), color: *c }).collect()
    }

    async fn add_bot(&self, username: &str, site: &str, auto_start: bool) -> CtlResult {
        self.call(format!("add_bot({username}, {site}, {auto_start})"));
        self.lag().await;
        let (name, slug, _) = SITES.iter().find(|(n, s, _)| *s == site || *n == site).ok_or("unknown site")?;
        let mut st = self.state.lock();
        if st.bots.iter().any(|b| b.username == username && b.site_slug == *slug) {
            return Err("already exists".into());
        }
        let mut b = BotState::new(name, slug, username);
        b.running = auto_start;
        b.status = if auto_start { Status::Unknown } else { Status::NotRunning };
        b.website_url = format!("https://{}.example/{username}", name.to_lowercase());
        let id = b.id.clone();
        st.bots.push(b);
        drop(st);
        self.emit(ManagerEvent::BotAdded { id });
        Ok(())
    }
    async fn remove_bot(&self, username: &str, site: &str) -> CtlResult {
        self.call(format!("remove_bot({username}, {site})"));
        self.lag().await;
        let mut st = self.state.lock();
        let before = st.bots.len();
        st.bots.retain(|b| !(b.username == username && b.site_slug == site));
        if st.bots.len() == before {
            return Err("no such model".into());
        }
        drop(st);
        self.emit(ManagerEvent::BotRemoved { id: bot_id(username, site) });
        Ok(())
    }
    async fn start_bot(&self, username: &str, site: &str) -> CtlResult {
        self.call(format!("start_bot({username}, {site})"));
        self.lag().await;
        self.with_bot(username, site, |b| {
            b.running = true;
            if b.status == Status::NotRunning {
                b.status = Status::Offline;
            }
        })
    }
    async fn stop_bot(&self, username: &str, site: &str) -> CtlResult {
        self.call(format!("stop_bot({username}, {site})"));
        self.lag().await;
        self.with_bot(username, site, |b| {
            b.running = false;
            b.recording = false;
            b.status = Status::NotRunning;
        })
    }
    async fn restart_bot(&self, username: &str, site: &str) -> CtlResult {
        self.call(format!("restart_bot({username}, {site})"));
        self.lag().await;
        self.with_bot(username, site, |b| b.running = true)
    }
    async fn resync_bot(&self, username: &str, site: &str) -> CtlResult<String> {
        self.call(format!("resync_bot({username}, {site})"));
        self.lag().await;
        self.with_bot(username, site, |b| format!("{}: {}", b.username, b.status.as_str()))
    }
    async fn edit_bot(&self, old_user: &str, old_site: &str, new_user: &str, new_site: &str) -> CtlResult {
        self.call(format!("edit_bot({old_user}, {old_site}, {new_user}, {new_site})"));
        self.lag().await;
        let (name, slug, _) = SITES.iter().find(|(n, s, _)| *s == new_site || *n == new_site).ok_or("unknown site")?;
        let old_id = bot_id(old_user, old_site);
        self.with_bot(old_user, old_site, |b| {
            b.username = new_user.into();
            b.site_name = (*name).into();
            b.site_slug = (*slug).into();
            b.id = bot_id(new_user, slug);
        })?;
        self.emit(ManagerEvent::BotRemoved { id: old_id });
        Ok(())
    }
    async fn set_use_proxy(&self, username: &str, site: &str, use_proxy: bool) -> CtlResult {
        self.call(format!("set_use_proxy({username}, {site}, {use_proxy})"));
        self.lag().await;
        self.with_bot(username, site, |b| b.use_proxy = use_proxy)
    }
    async fn move_to_unprocessed(&self, username: Option<&str>, site: Option<&str>) -> CtlResult<String> {
        self.call(format!("move_to_unprocessed({username:?}, {site:?})").replace('"', ""));
        self.lag().await;
        Ok("Moved 3 files to unprocessed".into())
    }
    async fn start_all(&self) -> CtlResult {
        self.call("start_all()".into());
        self.lag().await;
        for b in self.state.lock().bots.iter_mut().filter(|b| !b.running) {
            b.running = true;
            b.status = Status::Offline;
        }
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }
    async fn stop_all(&self) -> CtlResult {
        self.call("stop_all()".into());
        self.lag().await;
        // Keep the mock lively: only pause the bots that are not recording.
        for b in self.state.lock().bots.iter_mut().filter(|b| !b.recording && b.group_name.is_empty() && !b.use_proxy) {
            b.running = false;
            b.status = Status::NotRunning;
        }
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }
    async fn resync_all(&self) -> CtlResult<String> {
        self.call("resync_all()".into());
        self.lag().await;
        Ok(format!("Resynced {} models", self.state.lock().bots.len()))
    }

    async fn create_group(&self, name: &str, members: Vec<(String, String)>) -> CtlResult {
        let m: Vec<String> = members.iter().map(|(s, u)| format!("({s}, {u})")).collect();
        self.call(format!("create_group({name}, [{}])", m.join(", ")));
        self.lag().await;
        let mut st = self.state.lock();
        for (s, u) in &members {
            if let Some(b) = st.bots.iter_mut().find(|b| &b.username == u && &b.site_slug == s) {
                b.group_name = name.into();
            }
        }
        st.groups.push(CrossRegisterGroup { group_name: name.into(), members, link_recording: true, link_status: false });
        drop(st);
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }
    async fn remove_group(&self, name: &str) -> CtlResult {
        self.call(format!("remove_group({name})"));
        self.lag().await;
        let mut st = self.state.lock();
        st.groups.retain(|g| g.group_name != name);
        for b in st.bots.iter_mut().filter(|b| b.group_name == name) {
            b.group_name.clear();
        }
        drop(st);
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }
    async fn add_to_group(&self, name: &str, site: &str, username: &str) -> CtlResult {
        self.call(format!("add_to_group({name}, {site}, {username})"));
        self.lag().await;
        let mut st = self.state.lock();
        let g = st.groups.iter_mut().find(|g| g.group_name == name).ok_or("no such group")?;
        g.members.push((site.into(), username.into()));
        if let Some(b) = st.bots.iter_mut().find(|b| b.username == username && b.site_slug == site) {
            b.group_name = name.into();
        }
        drop(st);
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }
    async fn remove_from_group(&self, name: &str, site: &str, username: &str) -> CtlResult {
        self.call(format!("remove_from_group({name}, {site}, {username})"));
        self.lag().await;
        let mut st = self.state.lock();
        let g = st.groups.iter_mut().find(|g| g.group_name == name).ok_or("no such group")?;
        g.members.retain(|(s, u)| !(s == site && u == username));
        if let Some(b) = st.bots.iter_mut().find(|b| b.username == username && b.site_slug == site) {
            b.group_name.clear();
        }
        drop(st);
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }
    async fn set_primary_pairing(&self, name: &str, idx: usize) -> CtlResult {
        self.call(format!("set_primary_pairing({name}, {idx})"));
        self.lag().await;
        let mut st = self.state.lock();
        let g = st.groups.iter_mut().find(|g| g.group_name == name).ok_or("no such group")?;
        if idx >= g.members.len() {
            return Err("index out of range".into());
        }
        let m = g.members.remove(idx);
        g.members.insert(0, m);
        drop(st);
        self.emit(ManagerEvent::GroupsChanged);
        Ok(())
    }
    async fn start_group(&self, name: &str) -> CtlResult {
        self.call(format!("start_group({name})"));
        self.lag().await;
        Ok(())
    }
    async fn stop_group(&self, name: &str) -> CtlResult {
        self.call(format!("stop_group({name})"));
        self.lag().await;
        Ok(())
    }

    fn config(&self) -> AppConfig {
        self.state.lock().config.clone()
    }
    async fn set_config(&self, cfg: AppConfig) -> CtlResult {
        self.call("set_config".into());
        self.lag().await;
        self.state.lock().config = cfg;
        self.emit(ManagerEvent::ConfigSaved);
        Ok(())
    }
    async fn import_python_config(&self, json: &str) -> CtlResult<ImportResult> {
        self.call(format!("import_python_config({} bytes)", json.len()));
        self.lag().await;
        Ok(ImportResult { imported: 0, skipped: 0, failed: 0, errors: vec![] })
    }
    async fn disk_usage(&self) -> DiskUsage {
        // Walking a downloads folder is slow; the UI must not care.
        tokio::time::sleep(Duration::from_millis(400)).await;
        let st = self.state.lock();
        let used: u64 = st.bots.iter().map(|b| b.total_bytes).sum();
        DiskUsage {
            total_bytes: 8_000_000_000_000,
            free_bytes: 8_000_000_000_000u64.saturating_sub(used).max(600_000_000_000),
            download_dir_bytes: used,
            file_count: st.bots.iter().map(|b| b.file_count as u64).sum(),
        }
    }

    fn preview(&self, bot_id: &str, since_version: u64) -> Option<PreviewFrame> {
        let (recording, mobile) = {
            let st = self.state.lock();
            let b = st.bots.iter().find(|b| b.id == bot_id)?;
            (b.recording, b.mobile)
        };
        if !recording {
            return None;
        }
        let v = self.version_now(bot_id);
        (v > since_version).then(|| gen_frame(seed_of(bot_id), v, mobile))
    }
    async fn wait_preview(&self, bot_id: &str, since_version: u64, timeout_ms: u64) -> Option<PreviewFrame> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            if let Some(f) = self.preview(bot_id, since_version) {
                return Some(f);
            }
            if Instant::now() >= deadline {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    }

    fn recent_logs(&self, max: usize) -> Vec<ManagerEvent> {
        let logs = self.logs.lock();
        logs[logs.len().saturating_sub(max)..].to_vec()
    }
    async fn shutdown(&self) {
        self.call("shutdown()".into());
        self.stop.store(true, Ordering::Relaxed);
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// Live audio: a soft two-tone chord per bot, 20 ms chunks.
struct MockAudio {
    ctl: Arc<MockControl>,
    rt: tokio::runtime::Handle,
}
impl AudioTap for MockAudio {
    fn subscribe_audio(&self, bot_id: &str) -> Option<broadcast::Receiver<AudioChunk>> {
        let recording = self.ctl.state.lock().bots.iter().any(|b| b.id == bot_id && b.recording);
        if !recording {
            return None;
        }
        let (tx, rx) = broadcast::channel::<AudioChunk>(64);
        let freq = 220.0 + (seed_of(bot_id) % 220) as f32;
        self.rt.spawn(async move {
            let mut n = 0u64;
            let mut tick = tokio::time::interval(Duration::from_millis(20));
            loop {
                tick.tick().await;
                if tx.receiver_count() == 0 {
                    break;
                }
                let mut buf = Vec::with_capacity(960 * 2);
                for _ in 0..960 {
                    let t = n as f32 / 48_000.0;
                    let env = 0.5 + 0.5 * (t * 2.0 * std::f32::consts::PI * 0.5).sin();
                    let l = (t * freq * std::f32::consts::TAU).sin() * 0.12 * env;
                    let r = (t * freq * 1.5 * std::f32::consts::TAU).sin() * 0.12 * env;
                    buf.push(l);
                    buf.push(r);
                    n += 1;
                }
                let _ = tx.send(buf.into());
            }
        });
        Some(rx)
    }
}

/// A config in which every single field differs from the default, so a
/// round trip through the settings editor proves no field is dropped.
fn custom_config() -> AppConfig {
    let mut vr = VrConfig { projection: VrProjection::Equirect180, stereo_mode: VrStereoMode::TopBottom, fov: 200, embed_metadata: false, custom_tags: BTreeMap::new() };
    vr.custom_tags.insert("spherical".into(), "true".into());
    let mut site_options = BTreeMap::new();
    let mut headers = BTreeMap::new();
    headers.insert("X-Requested-With".to_owned(), "XMLHttpRequest".to_owned());
    site_options.insert("SC".to_owned(), SiteOptions { enabled: false, quality: 720, cookies: "sid=1; age=ok".into(), extra_headers: headers });
    site_options.insert("CB".to_owned(), SiteOptions { enabled: true, quality: 1080, ..Default::default() });
    let mut site_min_request_interval_ms = BTreeMap::new();
    site_min_request_interval_ms.insert("SC".to_owned(), 750u32);
    let mut site_vr_defaults = BTreeMap::new();
    site_vr_defaults.insert("SCVR".to_owned(), vr);
    AppConfig {
        config_dir: "mock-config".into(),
        downloads_dir: "D:/mock/downloads".into(),
        n_m3u8dl_path: "C:/tools/N_m3u8DL-RE.exe".into(),
        container: ContainerFormat::Mp4,
        resolution: 1080,
        resolution_pref: ResolutionPref::ExactOrLeastHigher,
        segment_time: 600,
        filename_format: "{site}-{model}-{datetime}".into(),
        folder_format: "{site}/{model}".into(),
        recording_mode: 2,
        chunk_size_mb: 2048,
        chunk_duration_min: 30,
        resume_grace_sec: 45,
        split_on_orientation_change: true,
        user_agent: "MockAgent/1.0".into(),
        verify_ssl: false,
        http_timeout_sec: 45,
        proxy_enabled: true,
        proxies: vec![
            ProxyEntry { url: "user:pw@10.0.0.1:1080".into(), proxy_type: ProxyType::Socks5h, rolling: true, enabled: false, name: "rotating".into() },
            ProxyEntry { url: "10.0.0.2:8080".into(), proxy_type: ProxyType::Https, rolling: false, enabled: true, name: String::new() },
        ],
        proxy_max_failures: 9,
        proxy_disable_sec: 120,
        proxy_auto_disable: false,
        vpn_enabled: true,
        web_enabled: false,
        web_host: "127.0.0.1".into(),
        web_port: 6001,
        web_username: "mock".into(),
        web_password: "s3cret".into(),
        web_extension_clients: vec![sm_core::config::ExtensionClient {
            origin: "chrome-extension://abcdefghijklmnopabcdefghijklmnop".into(),
            client_id: "mock-client-0123456789".into(),
            name: "SC Enhancer".into(),
            peer: "192.168.1.20".into(),
            added: 1_765_000_000,
        }],
        web_static_dir: "D:/mock/web".into(),
        min_free_disk_percent: 7.5,
        minimize_to_tray: false,
        auto_start_on_login: true,
        incognito_mode: true,
        debug: true,
        log_level: "debug".into(),
        auto_remove_non_existent: true,
        spy_private_enabled: true,
        stripchat_cookies: "session=abc".into(),
        enable_preview_capture: false,
        thumbnail_enabled: false,
        thumbnail_width: 1920,
        thumbnail_columns: 5,
        thumbnail_rows: 6,
        video_decoder: "gpu".into(),
        site_options,
        site_vr_defaults,
        site_min_request_interval_ms,
        startup_stagger_ms: 250,
        max_concurrent_recordings: 12,
        notifications: vec![sm_core::config::NotifyHook {
            enabled: false,
            url: "https://hooks.example/{event}".into(),
            command: "notify.exe {username}".into(),
            events: vec!["record_start".into(), "error".into()],
        }],
        completed_dir: "D:/mock/completed".into(),
        post_process_command: "postproc.exe {file}".into(),
        log_dir: "D:/mock/logs".into(),
        mouflon_keys_url: "https://keys.example/mouflon.json".into(),
        encoding: EncodingConfig {
            encoder: EncoderType::NvencHevc,
            enable_cuda: true,
            crf: 21,
            preset: "slow".into(),
            audio_bitrate: 192,
            copy_audio: false,
            max_width: 1920,
            max_height: 1080,
            threads: 8,
        },
        recorder: RecorderTuning {
            rw_timeout_sec: 7,
            max_restarts: 20,
            graceful_quit_timeout_sec: 9,
            startup_grace_sec: 14,
            suspect_stall_sec: 30,
            stall_same_time_sec: 22,
            speed_low_threshold: 0.7,
            speed_low_sustain_sec: 28,
        },
    }
}

/// Leaf values of a JSON tree as `path = value`.
fn leaves(v: &serde_json::Value, path: &str, out: &mut BTreeMap<String, String>) {
    match v {
        serde_json::Value::Object(m) if !m.is_empty() => {
            for (k, v) in m {
                leaves(v, &format!("{path}.{k}"), out);
            }
        }
        other => {
            out.insert(path.to_owned(), other.to_string());
        }
    }
}

/// Stands in for the sites' image servers: a generated JPEG per URL, after
/// a network-like delay. Counts the downloads.
struct MockImages {
    fetches: AtomicU64,
}

impl ImageFetcher for MockImages {
    fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let n = self.fetches.fetch_add(1, Ordering::Relaxed);
        let seed = seed_of(url);
        std::thread::sleep(Duration::from_millis(40 + seed % 120));
        // A different picture on every download, so refreshes are visible.
        let f = gen_frame(seed, n, seed.is_multiple_of(9));
        let rgb: Vec<u8> = f.rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
        let mut out = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80).encode(&rgb, f.width, f.height, image::ExtendedColorType::Rgb8)?;
        Ok(out)
    }
}

/// Fields of `custom_config()` that still equal the default (should be none).
fn uncovered_config_fields() -> Vec<String> {
    let (mut d, mut c) = (BTreeMap::new(), BTreeMap::new());
    leaves(&serde_json::to_value(AppConfig::default()).unwrap(), "", &mut d);
    let custom = serde_json::to_value(custom_config()).unwrap();
    // Compare the shapes the default has; maps and lists are covered by being non-empty.
    leaves(&custom, "", &mut c);
    d.iter().filter(|(k, v)| c.get(*k) == Some(v)).map(|(k, _)| k.clone()).collect()
}

fn arg(name: &str) -> Option<String> {
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        if a == name {
            return it.next();
        }
    }
    None
}

fn main() -> anyhow::Result<()> {
    let selftest = std::env::args().any(|a| a == "--selftest");
    let n: usize = arg("--bots").and_then(|s| s.parse().ok()).unwrap_or(400);
    let frames: usize = arg("--frames").and_then(|s| s.parse().ok()).unwrap_or(240);
    let out = arg("--out").map(std::path::PathBuf::from).unwrap_or_else(|| std::env::temp_dir().join("sm-gui-selftest"));

    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    let mut cfg = if selftest { custom_config() } else { AppConfig::default() };
    if selftest {
        // The script turns these on itself where it tests them.
        cfg.incognito_mode = false;
    }
    let ctl = MockControl::new(n, cfg);
    ctl.spawn_activity(rt.handle());
    for i in 0..300 {
        ctl.log("info", "mock", format!("startup line {i}"));
    }

    // Preferences and the thumbnail cache of the mock live in their own
    // directory (`--data`), never next to a real configuration.
    let data = arg("--data").map(std::path::PathBuf::from).unwrap_or_else(|| {
        if selftest {
            out.join("data")
        } else {
            std::env::temp_dir().join("sm-gui-mock")
        }
    });
    let images = Arc::new(MockImages { fetches: AtomicU64::new(0) });
    let report = Arc::new(Mutex::new(Report::default()));
    let mut opts = GuiOptions {
        audio: Some(Arc::new(MockAudio { ctl: Arc::clone(&ctl), rt: rt.handle().clone() })),
        images: Some(images.clone()),
        data_dir: Some(data.clone()),
        title: "StreaMonitor (mock)".into(),
        // A demo must not register itself for autostart or open fake URLs.
        dry_run: true,
        ..Default::default()
    };
    if selftest {
        let c = Arc::clone(&ctl);
        // Short, so the script can watch a refresh happen.
        opts.site_preview_refresh = Duration::from_secs(4);
        opts.selftest = Some(SelfTestConfig {
            out_dir: out.clone(),
            take_calls: Arc::new(move || c.take_calls()),
            image_fetches: Arc::new(move || images.fetches.load(Ordering::Relaxed)),
            expect_restored: std::env::args().any(|a| a == "--expect-restored"),
            report: Arc::clone(&report),
            bench_frames: frames,
        });
    }

    let started = Instant::now();
    sm_gui::run_with(ctl.clone(), rt.handle().clone(), opts)?;

    if selftest {
        let mut r = report.lock();
        let uncovered = uncovered_config_fields();
        r.checks += 3;
        if !uncovered.is_empty() {
            r.failures.push(format!("test config leaves fields at their default: {uncovered:?}"));
        }
        if !r.finished {
            r.failures.push("script did not run to the end".into());
        }
        let tail = ctl.take_calls();
        if !tail.iter().any(|c| c == "shutdown()") {
            r.failures.push(format!("closing the window must call shutdown(); got {tail:?}"));
        }
        println!("\n===== self-test summary ({:.0} s, {n} bots) =====", started.elapsed().as_secs_f32());
        for l in &r.lines {
            println!("{l}");
        }
        println!("{} checks, {} failed", r.checks, r.failures.len());
        for f in &r.failures {
            println!("FAILED: {f}");
        }
        println!("screenshots in {}", out.display());
        if !r.failures.is_empty() {
            std::process::exit(1);
        }
    }
    Ok(())
}
