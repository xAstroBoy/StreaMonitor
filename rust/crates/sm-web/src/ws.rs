//! Live updates over one WebSocket (`/api/ws`).
//!
//! Server → client messages, all JSON with a `t` field:
//!   hello  {version, user, sites}            once, first
//!   snap   {bots, groups}                    full state, after hello and after a lag
//!   diff   {up:[{id, ...changed fields}], rm:[id]}
//!   groups {groups}                          when groups or their state change
//!   ev     {events:[ManagerEvent]}           recordingStarted/Stopped, configSaved, ...
//!   log    {lines:[{level,target,message,ts_ms}]}
//!   disk   {totalBytes, freeBytes, downloadDirBytes, fileCount}
//!
//! One hub task diffs the manager snapshot for all clients, so the cost
//! does not grow with the number of open dashboards, and a bot that did
//! not change costs nothing on the wire.

use crate::compat::status_label;
use crate::state::AppState;
use axum::extract::ws::{Message, Utf8Bytes, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use sm_core::control::{DiskUsage, ManagerEvent, Snapshot};
use sm_core::BotState;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

type Fields = Map<String, Value>;

/// One bot as the WebSocket sends it: `BotState` as serialized by
/// sm-core (numeric `status`), plus `statusText`.
pub fn bot_json(b: &BotState) -> Fields {
    let mut m = match serde_json::to_value(b) {
        Ok(Value::Object(m)) => m,
        _ => Map::new(),
    };
    m.insert("statusText".into(), json!(status_label(b.status)));
    m
}

/// Groups in the shape of the C++ `GET /api/groups`.
pub fn groups_json(snap: &Snapshot) -> Value {
    let arr: Vec<Value> = snap
        .groups
        .iter()
        .map(|g| {
            let members: Vec<Value> = g.members.iter().map(|(site, user)| json!({ "site": site, "username": user })).collect();
            let state = match snap.group_states.iter().find(|s| s.group_name == g.group_name) {
                Some(s) => json!({
                    "running": s.running,
                    "recording": s.recording,
                    "activePairingIdx": s.active_pairing_idx,
                    "activeUsername": s.active_username,
                    "activeSite": s.active_site,
                    "activeStatus": s.active_status.map(status_label).unwrap_or("Paused"),
                    "activeMobile": s.active_mobile,
                    "pairings": s.pairings.iter().map(|p| json!({
                        "site": p.site,
                        "username": p.username,
                        "status": p.last_status.map(status_label).unwrap_or("Unknown"),
                        "mobile": p.mobile,
                    })).collect::<Vec<_>>(),
                }),
                None => json!({ "running": false, "recording": false, "activeUsername": "", "activeSite": "", "activeStatus": "Paused" }),
            };
            json!({ "name": g.group_name, "members": members, "linkRecording": g.link_recording, "linkStatus": g.link_status, "state": state })
        })
        .collect();
    Value::Array(arr)
}

#[derive(Default)]
struct HubState {
    bots: HashMap<String, Fields>,
    order: Vec<String>,
    groups: Value,
}

pub struct Hub {
    tx: broadcast::Sender<Utf8Bytes>,
    state: Mutex<HubState>,
    disk: tokio::sync::Mutex<Option<(Instant, DiskUsage)>>,
}

fn text(v: Value) -> Utf8Bytes {
    Utf8Bytes::from(v.to_string())
}

impl Hub {
    pub fn new() -> Self {
        Self { tx: broadcast::channel(512).0, state: Mutex::new(HubState::default()), disk: tokio::sync::Mutex::new(None) }
    }

    /// Disk usage, at most 15 s old (walking the downloads folder is slow).
    pub async fn disk(&self, st: &AppState) -> DiskUsage {
        let mut slot = self.disk.lock().await;
        if let Some((at, d)) = slot.as_ref() {
            if at.elapsed() < Duration::from_secs(15) {
                return d.clone();
            }
        }
        let d = st.ctl.disk_usage().await;
        *slot = Some((Instant::now(), d.clone()));
        d
    }

    /// Brings the hub state up to date and broadcasts what changed.
    fn sync(&self, hs: &mut HubState, snap: &Snapshot) {
        let mut up: Vec<Value> = Vec::new();
        let mut seen: HashMap<&str, ()> = HashMap::with_capacity(snap.bots.len());
        for b in &snap.bots {
            seen.insert(b.id.as_str(), ());
            let new = bot_json(b);
            match hs.bots.get_mut(&b.id) {
                Some(old) => {
                    let mut changed = Map::new();
                    for (k, v) in &new {
                        if old.get(k) != Some(v) {
                            changed.insert(k.clone(), v.clone());
                        }
                    }
                    if !changed.is_empty() {
                        changed.insert("id".into(), json!(b.id));
                        up.push(Value::Object(changed));
                        *old = new;
                    }
                }
                None => {
                    up.push(Value::Object(new.clone()));
                    hs.bots.insert(b.id.clone(), new);
                }
            }
        }
        let rm: Vec<String> = hs.bots.keys().filter(|id| !seen.contains_key(id.as_str())).cloned().collect();
        for id in &rm {
            hs.bots.remove(id);
        }
        hs.order = snap.bots.iter().map(|b| b.id.clone()).collect();
        if !up.is_empty() || !rm.is_empty() {
            let _ = self.tx.send(text(json!({ "t": "diff", "up": up, "rm": rm })));
        }
        let groups = groups_json(snap);
        if groups != hs.groups {
            let _ = self.tx.send(text(json!({ "t": "groups", "groups": groups })));
            hs.groups = groups;
        }
    }

    /// Subscribes and returns the full state the following diffs apply to.
    fn join(&self, st: &AppState) -> (broadcast::Receiver<Utf8Bytes>, Utf8Bytes) {
        let snap = st.ctl.snapshot();
        let mut hs = self.state.lock();
        self.sync(&mut hs, &snap);
        let rx = self.tx.subscribe();
        let bots: Vec<&Fields> = hs.order.iter().filter_map(|id| hs.bots.get(id)).collect();
        let msg = text(json!({ "t": "snap", "bots": bots, "groups": hs.groups }));
        (rx, msg)
    }
}

/// Watches the manager and feeds the hub. Idle while no dashboard is open.
pub async fn run_hub(st: AppState) {
    let hub = st.hub.clone();
    let mut rx = st.ctl.subscribe();
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut dirty = false;
    let mut logs: Vec<Value> = Vec::new();
    let mut events: Vec<Value> = Vec::new();
    let mut last_sync = Instant::now();
    let mut last_disk: Option<Instant> = None;
    loop {
        tokio::select! {
            _ = st.shutdown.cancelled() => break,
            ev = rx.recv() => match ev {
                Ok(ev) => {
                    if hub.tx.receiver_count() == 0 { continue; }
                    let v = serde_json::to_value(&ev).unwrap_or_default();
                    match ev {
                        ManagerEvent::Log { .. } => logs.push(v),
                        ManagerEvent::BotChanged { .. } => dirty = true,
                        _ => { dirty = true; events.push(v); }
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => dirty = true,
                Err(broadcast::error::RecvError::Closed) => break,
            },
            _ = tick.tick() => {
                if hub.tx.receiver_count() == 0 {
                    logs.clear();
                    events.clear();
                    last_disk = None;
                    continue;
                }
                if !logs.is_empty() {
                    let _ = hub.tx.send(text(json!({ "t": "log", "lines": std::mem::take(&mut logs) })));
                }
                // Events mark what changed; the 1 s pass also catches
                // counters that move without one (bytes written, duration).
                if dirty || last_sync.elapsed() >= Duration::from_secs(1) {
                    dirty = false;
                    last_sync = Instant::now();
                    let snap = st.ctl.snapshot();
                    hub.sync(&mut hub.state.lock(), &snap);
                }
                if !events.is_empty() {
                    let _ = hub.tx.send(text(json!({ "t": "ev", "events": std::mem::take(&mut events) })));
                }
                if last_disk.is_none_or(|t| t.elapsed() >= Duration::from_secs(30)) {
                    last_disk = Some(Instant::now());
                    let (hub, st) = (hub.clone(), st.clone());
                    tokio::spawn(async move {
                        let d = hub.disk(&st).await;
                        let mut v = serde_json::to_value(&d).unwrap_or_default();
                        v["t"] = json!("disk");
                        let _ = hub.tx.send(text(v));
                    });
                }
            }
        }
    }
}

pub async fn handler(State(st): State<AppState>, ws: WebSocketUpgrade) -> Response {
    ws.on_upgrade(move |socket| client(st, socket))
}

async fn client(st: AppState, mut socket: WebSocket) {
    let hello = json!({
        "t": "hello",
        "version": crate::api::VERSION,
        "user": st.ctl.config().web_username,
        "sites": st.ctl.sites(),
    });
    if socket.send(Message::Text(text(hello))).await.is_err() {
        return;
    }
    let (mut rx, snap) = st.hub.join(&st);
    if socket.send(Message::Text(snap)).await.is_err() {
        return;
    }
    let mut ping = tokio::time::interval(Duration::from_secs(25));
    ping.tick().await;
    loop {
        tokio::select! {
            _ = st.shutdown.cancelled() => {
                let _ = socket.send(Message::Close(None)).await;
                break;
            }
            msg = rx.recv() => match msg {
                Ok(m) => {
                    if socket.send(Message::Text(m)).await.is_err() { break; }
                }
                // too slow to keep up: start again from a full snapshot
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    let (new_rx, snap) = st.hub.join(&st);
                    rx = new_rx;
                    if socket.send(Message::Text(snap)).await.is_err() { break; }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
            _ = ping.tick() => {
                if socket.send(Message::Ping(Default::default())).await.is_err() { break; }
            }
        }
    }
}
