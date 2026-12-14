//! Several StreaDLNA instances (the desktop and the laptop) shown to players
//! as ONE server.
//!
//! * Every instance of a cluster group answers a private SSDP search
//!   ([`crate::ssdp::CLUSTER_ST`]) with the address of its `/cluster/hello`,
//!   so the instances find each other on every adapter; peers can also be
//!   listed by hand.
//! * They all derive the same device UUID from the group, and exactly one of
//!   them, the *main* (highest priority, then machine name), advertises it.
//!   When the main stops answering, the next one takes over within seconds and
//!   announces the same device from its own address: the player keeps one
//!   server in its list.
//! * The main merges the others into what players browse: their recordings in
//!   progress appear under "Live now", and each one gets a folder with its
//!   whole tree. Their media URLs point straight at the instance that owns the
//!   file, so a recording is always streamed by the machine writing it (never
//!   through a network share, where a growing file stalls).
//! * A recording another instance is writing is hidden from the main's own
//!   listing (it may see the same file through a share).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};

use crate::didl::{esc, html_decode, xml_arg};
use crate::ssdp::{self, Beacon};

/// Version of the hello / proxy protocol.
pub const PROTO: u32 = 1;
/// Set on requests one instance sends another: the answer must be its own
/// content only (no merging of its peers, which could loop).
pub const HDR_CLUSTER: &str = "x-streadlna-cluster";
/// The player a proxied Browse was made for.
pub const HDR_CLIENT: &str = "x-streadlna-client";
/// Id prefix of objects that live on another instance: `!p/<peer key>/<id>`.
pub const PREFIX: &str = "!p/";

const TICK: Duration = Duration::from_secs(3);
/// A peer that has not answered for this long is gone.
const PEER_TIMEOUT: Duration = Duration::from_secs(10);
const DISCOVER_EVERY: Duration = Duration::from_secs(15);

/// What an instance tells the others about itself (`GET /cluster/hello`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Hello {
    pub proto: u32,
    pub group: String,
    /// Friendly name.
    pub name: String,
    pub machine: String,
    /// Random per process start: tells a restarted instance from the old one
    /// and an instance from itself.
    pub instance: u64,
    pub priority: i32,
    pub port: u16,
    /// Its LAN addresses (the one on the player's network is used in URLs).
    pub ips: Vec<String>,
    pub update_id: u32,
    /// Real paths of the files it is recording right now.
    pub live: Vec<String>,
    /// Whether it currently considers itself the main.
    pub main: bool,
}

#[derive(Debug, Clone)]
pub struct Peer {
    pub hello: Hello,
    /// `http://ip:port` it answered on.
    pub url: String,
    pub last_ok: Instant,
    pub key: String,
}

impl Peer {
    /// "Laptop" style label for the folder of this instance's library.
    pub fn label(&self) -> String {
        self.hello.machine.clone()
    }
}

/// Order of precedence: higher priority, then machine name, then instance.
fn rank(priority: i32, machine: &str, instance: u64) -> (std::cmp::Reverse<i32>, String, u64) {
    (std::cmp::Reverse(priority), machine.to_lowercase(), instance)
}

/// The instance (by id) that should be the main among these candidates.
pub fn elect<'a>(cands: impl IntoIterator<Item = (i32, &'a str, u64)>) -> Option<u64> {
    cands.into_iter().min_by(|a, b| rank(a.0, a.1, a.2).cmp(&rank(b.0, b.1, b.2))).map(|c| c.2)
}

/// Stable short key of a peer for object ids (machine + port).
pub fn peer_key(machine: &str, port: u16) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("{}:{port}", machine.to_lowercase()))
}

/// `F:\a\Model [SC]\3.mkv` -> `model [sc]\3.mkv`: how the same recording is
/// recognised through a share (the folder above differs, these two do not).
/// From the `Model [SC]` folder on, so `Model [SC]\Mobile\3.mkv` keeps the
/// model; without such a folder, the last two parts.
pub fn tail(path: &str) -> String {
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    let n = parts.len();
    let from = parts[..n.saturating_sub(1)]
        .iter()
        .rposition(|d| d.rfind(" [").is_some_and(|i| d[i..].ends_with(']')))
        .unwrap_or(n.saturating_sub(2));
    parts[from..].join("\\").to_lowercase()
}

/// Model and site tag of a recording path, from its `Model [SC]` folder (which
/// may sit above a `Mobile` / `VR` sub-folder): `("Model", "SC")`. Without
/// such a folder: the parent folder's name and no tag.
pub fn recording_model(path: &str) -> (String, String) {
    let parts: Vec<&str> = path.split(['\\', '/']).filter(|s| !s.is_empty()).collect();
    let dirs = &parts[..parts.len().saturating_sub(1)];
    for d in dirs.iter().rev() {
        if let Some(open) = d.rfind(" [") {
            if let Some(tag) = d[open + 2..].strip_suffix(']') {
                return (d[..open].to_owned(), tag.to_owned());
            }
        }
    }
    (dirs.last().map_or_else(String::new, |d| (*d).to_owned()), String::new())
}

/// Private LAN address (RFC 1918, loopback, link-local): the cluster
/// endpoints are not answered for anyone else.
pub fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_loopback() || v.is_link_local(),
        IpAddr::V6(v) => v.is_loopback() || v.to_ipv4_mapped().is_some_and(|m| m.is_private() || m.is_loopback()),
    }
}

/// The address of `ips` on the same /24 as `client`, if any.
pub fn same_subnet(ips: &[String], client: IpAddr) -> Option<String> {
    let IpAddr::V4(c) = client else { return None };
    ips.iter().find(|ip| ip.parse::<Ipv4Addr>().is_ok_and(|a| a.octets()[..3] == c.octets()[..3])).cloned()
}

/// The top-level `<item>` / `<container>` elements of a DIDL-Lite document,
/// with their ids moved under `!p/<key>/` and their parent set to `parent`
/// (`None`: the parent is moved under the prefix too).
pub fn rewrite_elements(didl: &str, key: &str, parent: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = didl;
    loop {
        let item = rest.find("<item ");
        let cont = rest.find("<container ");
        let (at, close) = match (item, cont) {
            (Some(i), Some(c)) if i < c => (i, "</item>"),
            (Some(i), None) => (i, "</item>"),
            (_, Some(c)) => (c, "</container>"),
            (None, None) => break,
        };
        let Some(end) = rest[at..].find(close).map(|e| at + e + close.len()) else { break };
        out.push(rewrite_one(&rest[at..end], key, parent));
        rest = &rest[end..];
    }
    out
}

fn rewrite_one(el: &str, key: &str, parent: Option<&str>) -> String {
    // only the opening tag carries the attributes
    let open_end = el.find('>').unwrap_or(el.len());
    let (head, body) = el.split_at(open_end);
    let mut head = head.to_owned();
    if let Some(v) = attr(&head, "id") {
        head = head.replacen(&format!(" id=\"{v}\""), &format!(" id=\"{PREFIX}{key}/{v}\""), 1);
    }
    if let Some(v) = attr(&head, "parentID") {
        let new = match parent {
            Some(p) => esc(p),
            None => format!("{PREFIX}{key}/{v}"),
        };
        head = head.replacen(&format!(" parentID=\"{v}\""), &format!(" parentID=\"{new}\""), 1);
    }
    head + body
}

fn attr(head: &str, name: &str) -> Option<String> {
    let pat = format!(" {name}=\"");
    let i = head.find(&pat)? + pat.len();
    let j = head[i..].find('"')? + i;
    Some(head[i..j].to_owned())
}

fn browse_body(object_id: &str, flag: &str, start: usize, count: usize) -> String {
    format!(
        r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://schemas.xmlsoap.org/soap/envelope/" s:encodingStyle="http://schemas.xmlsoap.org/soap/encoding/"><s:Body><u:Browse xmlns:u="urn:schemas-upnp-org:service:ContentDirectory:1"><ObjectID>{}</ObjectID><BrowseFlag>{}</BrowseFlag><Filter>*</Filter><StartingIndex>{start}</StartingIndex><RequestedCount>{}</RequestedCount><SortCriteria></SortCriteria></u:Browse></s:Body></s:Envelope>"#,
        esc(object_id),
        esc(flag),
        if count == usize::MAX { 0 } else { count }
    )
}

/// One page of another instance's tree.
#[derive(Debug, Clone, Default)]
pub struct RemotePage {
    pub elements: Vec<String>,
    pub total: usize,
}

pub struct Cluster {
    pub beacon: Arc<Beacon>,
    pub instance: u64,
    peers: RwLock<Vec<Peer>>,
    /// Hello URLs found by discovery, with when they were last heard of.
    known: Mutex<HashMap<String, Instant>>,
    is_main: AtomicBool,
    /// Moves on whenever a peer joins / leaves or what it records changes.
    version: AtomicU32,
    agent: ureq::Agent,
    last_discovery: Mutex<Option<Instant>>,
}

/// What [`Cluster::tick`] needs to know about this instance.
#[derive(Debug, Clone)]
pub struct Local {
    pub enabled: bool,
    pub group: String,
    pub machine: String,
    pub priority: i32,
    pub port: u16,
    pub manual: Vec<String>,
}

impl Cluster {
    pub fn new(group: &str) -> Arc<Cluster> {
        let instance = {
            let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as u64);
            t ^ (std::process::id() as u64).rotate_left(32)
        };
        Arc::new(Cluster {
            beacon: Beacon::new(true, group),
            instance,
            peers: RwLock::new(Vec::new()),
            known: Mutex::new(HashMap::new()),
            is_main: AtomicBool::new(true),
            version: AtomicU32::new(0),
            agent: ureq::AgentBuilder::new().timeout(Duration::from_secs(4)).timeout_connect(Duration::from_millis(1500)).build(),
            last_discovery: Mutex::new(None),
        })
    }

    pub fn is_main(&self) -> bool {
        self.is_main.load(Relaxed)
    }

    pub fn version(&self) -> u32 {
        self.version.load(Relaxed)
    }

    /// The instances this one is fused with right now.
    pub fn peers(&self) -> Vec<Peer> {
        self.peers.read().clone()
    }

    pub fn peer(&self, key: &str) -> Option<Peer> {
        self.peers.read().iter().find(|p| p.key == key).cloned()
    }

    /// Whether `ip` is one of the peers' addresses.
    pub fn is_peer_ip(&self, ip: IpAddr) -> bool {
        let s = ip.to_string();
        self.peers.read().iter().any(|p| p.hello.ips.contains(&s) || p.url.contains(&format!("//{s}:")))
    }

    /// Recordings in progress on the other instances (see [`tail`]).
    pub fn remote_live_tails(&self) -> Vec<String> {
        self.peers.read().iter().flat_map(|p| p.hello.live.iter().map(|l| tail(l))).collect()
    }

    /// Sum of the peers' update ids, to fold into ours.
    pub fn peers_update(&self) -> u32 {
        self.peers.read().iter().fold(0u32, |a, p| a.wrapping_add(p.hello.update_id))
    }

    /// Send the cluster search on every LAN adapter and collect the hello URLs
    /// of instances of `group` (this one included; filtered later).
    pub fn discover(group: &str) -> Vec<String> {
        use socket2::{Domain, Protocol, Socket, Type};
        let mut found = Vec::new();
        let Ok(sock) = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)) else { return found };
        if sock.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0)).into()).is_err() {
            return found;
        }
        let _ = sock.set_multicast_ttl_v4(4);
        let dest: SocketAddr = SocketAddrV4::new(ssdp::MCAST, ssdp::PORT).into();
        let msg = ssdp::cluster_search();
        for ip in ssdp::lan_ipv4s() {
            if sock.set_multicast_if_v4(&ip).is_ok() {
                let _ = sock.send_to(msg.as_bytes(), &dest.into());
            }
        }
        let sock: std::net::UdpSocket = sock.into();
        let until = Instant::now() + Duration::from_millis(1500);
        let mut buf = [0u8; 2048];
        while let Some(left) = until.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
            let _ = sock.set_read_timeout(Some(left));
            let Ok((n, _)) = sock.recv_from(&mut buf) else { break };
            let text = String::from_utf8_lossy(&buf[..n]);
            let st = ssdp::header_value(&text, "ST").unwrap_or_default();
            let g = ssdp::header_value(&text, "X-STREA-GROUP").unwrap_or_default();
            if st == ssdp::CLUSTER_ST && g.eq_ignore_ascii_case(group) {
                if let Some(loc) = ssdp::header_value(&text, "LOCATION").filter(|l| l.starts_with("http://")) {
                    if !found.contains(&loc) {
                        found.push(loc);
                    }
                }
            }
        }
        found
    }

    fn fetch_hello(&self, url: &str) -> Option<Hello> {
        let resp = self.agent.get(url).set(HDR_CLUSTER, "1").call().ok()?;
        resp.into_json::<Hello>().ok()
    }

    /// One round: discovery now and then, ask every known instance how it is,
    /// drop the silent ones and elect the main. Blocking (network).
    /// Returns `Some(is_main)` when this instance's role changed.
    pub fn tick(&self, me: &Local) -> Option<bool> {
        if !me.enabled {
            if !self.peers.read().is_empty() {
                self.peers.write().clear();
                self.version.fetch_add(1, Relaxed);
            }
            return self.set_main(true);
        }
        *self.beacon.group.write() = me.group.clone();
        let due = self.last_discovery.lock().is_none_or(|t| t.elapsed() >= DISCOVER_EVERY);
        if due {
            *self.last_discovery.lock() = Some(Instant::now());
            let found = Cluster::discover(&me.group);
            let mut known = self.known.lock();
            for u in found {
                known.insert(u, Instant::now());
            }
            // forget addresses nobody has announced for a while
            known.retain(|_, t| t.elapsed() < Duration::from_secs(300));
        }
        let mut urls: Vec<String> = self.known.lock().keys().cloned().collect();
        for m in &me.manual {
            let m = m.trim().trim_end_matches('/');
            if m.is_empty() {
                continue;
            }
            let base = if m.starts_with("http://") { m.to_owned() } else { format!("http://{m}") };
            urls.push(format!("{base}/cluster/hello"));
        }
        // the peers' own addresses keep them reachable between discoveries
        for p in self.peers.read().iter() {
            urls.push(format!("{}/cluster/hello", p.url));
        }
        urls.sort();
        urls.dedup();

        let mut heard: Vec<(Hello, String)> = Vec::new();
        for u in urls {
            if let Some(h) = self.fetch_hello(&u) {
                if h.instance == self.instance || !h.group.eq_ignore_ascii_case(&me.group) || h.proto != PROTO {
                    continue;
                }
                let base = u.trim_end_matches("/cluster/hello").to_owned();
                if !heard.iter().any(|(x, _)| x.instance == h.instance) {
                    heard.push((h, base));
                }
            }
        }
        let now = Instant::now();
        let changed = {
            let mut peers = self.peers.write();
            let before: Vec<(u64, Vec<String>, u32)> = peers.iter().map(|p| (p.hello.instance, p.hello.live.clone(), p.hello.update_id)).collect();
            for (h, url) in heard {
                // a restarted instance replaces its old self (same machine and port)
                peers.retain(|p| p.hello.instance == h.instance || !(p.hello.machine.eq_ignore_ascii_case(&h.machine) && p.hello.port == h.port));
                let key = peer_key(&h.machine, h.port);
                match peers.iter_mut().find(|p| p.hello.instance == h.instance) {
                    Some(p) => {
                        p.hello = h;
                        p.last_ok = now;
                    }
                    None => peers.push(Peer { hello: h, url, last_ok: now, key }),
                }
            }
            peers.retain(|p| now.duration_since(p.last_ok) < PEER_TIMEOUT);
            peers.sort_by(|a, b| a.hello.machine.to_lowercase().cmp(&b.hello.machine.to_lowercase()));
            let after: Vec<(u64, Vec<String>, u32)> = peers.iter().map(|p| (p.hello.instance, p.hello.live.clone(), p.hello.update_id)).collect();
            before != after
        };
        if changed {
            self.version.fetch_add(1, Relaxed);
        }
        let main = {
            let peers = self.peers.read();
            let cands = peers.iter().map(|p| (p.hello.priority, p.hello.machine.as_str(), p.hello.instance)).chain(std::iter::once((me.priority, me.machine.as_str(), self.instance)));
            elect(cands) == Some(self.instance)
        };
        self.set_main(main)
    }

    fn set_main(&self, main: bool) -> Option<bool> {
        self.beacon.advertise.store(main, Relaxed);
        (self.is_main.swap(main, Relaxed) != main).then_some(main)
    }

    pub fn interval() -> Duration {
        TICK
    }

    /// Browse another instance's tree for a player. `client`: the player (its
    /// network decides which of the peer's addresses the media URLs use).
    pub fn browse_peer(&self, peer: &Peer, object_id: &str, flag: &str, start: usize, count: usize, client: Option<IpAddr>, parent: Option<&str>) -> Option<RemotePage> {
        let port = peer.hello.port;
        let mut bases = Vec::new();
        if let Some(ip) = client.and_then(|c| same_subnet(&peer.hello.ips, c)) {
            bases.push(format!("http://{ip}:{port}"));
        }
        if !bases.contains(&peer.url) {
            bases.push(peer.url.clone());
        }
        let body = browse_body(object_id, flag, start, count);
        for base in bases {
            let mut req = self
                .agent
                .post(&format!("{base}/cd/control"))
                .set("Content-Type", "text/xml; charset=\"utf-8\"")
                .set("SOAPACTION", "\"urn:schemas-upnp-org:service:ContentDirectory:1#Browse\"")
                .set(HDR_CLUSTER, "1");
            if let Some(c) = client {
                req = req.set(HDR_CLIENT, &c.to_string());
            }
            let Ok(resp) = req.send_string(&body) else { continue };
            let Ok(text) = resp.into_string() else { continue };
            let didl = xml_arg(&text, "Result").unwrap_or_default();
            let total = xml_arg(&text, "TotalMatches").and_then(|t| t.trim().parse().ok()).unwrap_or(0);
            let elements = rewrite_elements(&html_decode_once(&didl), &peer.key, parent);
            return Some(RemotePage { elements, total });
        }
        None
    }
}

/// `xml_arg` already decodes the entities of the Result text once, which is
/// exactly the DIDL document; kept as a function so the intent is visible.
fn html_decode_once(s: &str) -> String {
    if s.contains("&lt;") && !s.contains('<') { html_decode(s) } else { s.to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn election_prefers_priority_then_machine() {
        assert_eq!(elect([(0, "LAPTOP", 1), (0, "DESKTOP", 2)]), Some(2));
        assert_eq!(elect([(5, "LAPTOP", 1), (0, "DESKTOP", 2)]), Some(1));
        assert_eq!(elect([(0, "pc", 9), (0, "PC", 3)]), Some(3));
        assert_eq!(elect(std::iter::empty::<(i32, &str, u64)>()), None);
    }

    #[test]
    fn tails_match_a_recording_through_a_share() {
        assert_eq!(tail(r"C:\Users\x\Desktop\StreamMonitor\downloads\ahvi_ebony [SC]\3.mkv"), r"ahvi_ebony [sc]\3.mkv");
        assert_eq!(tail(r"C:\Users\x\Desktop\StreaMonitor\downloads-laptop\Ahvi_Ebony [SC]\3.mkv"), r"ahvi_ebony [sc]\3.mkv");
        assert_eq!(tail("3.mkv"), "3.mkv");
        // a Mobile / VR sub-folder keeps the model, so models do not collide
        assert_eq!(tail(r"C:\x\downloads\KellyOlsen_ [SC]\Mobile\1.mkv"), r"kellyolsen_ [sc]\mobile\1.mkv");
        assert_ne!(tail(r"C:\x\downloads\KellyOlsen_ [SC]\Mobile\1.mkv"), tail(r"F:\y\Other [SC]\Mobile\1.mkv"));
        assert_eq!(tail(r"F:\Unsorted\clip\1.mkv"), r"clip\1.mkv");
    }

    #[test]
    fn model_of_a_recording() {
        assert_eq!(recording_model(r"C:\x\downloads\JasmineRose7 [SC]\Mobile\2.mkv"), ("JasmineRose7".into(), "SC".into()));
        assert_eq!(recording_model(r"C:\x\downloads\a [b] c [CB]\3.mkv"), ("a [b] c".into(), "CB".into()));
        assert_eq!(recording_model(r"F:\Unsorted\clip\1.mkv"), ("clip".into(), String::new()));
        assert_eq!(recording_model("1.mkv"), (String::new(), String::new()));
    }

    #[test]
    fn addresses() {
        let ips = vec!["192.168.10.1".to_string(), "192.168.1.37".to_string()];
        assert_eq!(same_subnet(&ips, "192.168.1.9".parse().unwrap()).as_deref(), Some("192.168.1.37"));
        assert_eq!(same_subnet(&ips, "10.0.0.2".parse().unwrap()), None);
        assert!(is_lan("192.168.1.9".parse().unwrap()) && is_lan("127.0.0.1".parse().unwrap()) && !is_lan("8.8.8.8".parse().unwrap()));
    }

    #[test]
    fn elements_move_under_the_peer_prefix() {
        let didl = r#"<DIDL-Lite xmlns="x"><container id="!live/QW15" parentID="!live" restricted="1"><dc:title>Amy</dc:title></container><item id="QzpcYS5ta3Y.live-1" parentID="!live" restricted="1"><dc:title>a &amp; b</dc:title><res protocolInfo="p">http://192.168.1.37:8200/media/QzpcYS5ta3Y.live-1/a.mkv?live=1</res></item></DIDL-Lite>"#;
        let els = rewrite_elements(didl, "K", Some("!live"));
        assert_eq!(els.len(), 2);
        assert!(els[0].starts_with(r#"<container id="!p/K/!live/QW15" parentID="!live" "#), "{}", els[0]);
        assert!(els[1].starts_with(r#"<item id="!p/K/QzpcYS5ta3Y.live-1" parentID="!live" "#), "{}", els[1]);
        // the media URL still points at the owner
        assert!(els[1].contains("http://192.168.1.37:8200/media/QzpcYS5ta3Y.live-1/a.mkv?live=1"));
        let nested = rewrite_elements(didl, "K", None);
        assert!(nested[1].contains(r#"parentID="!p/K/!live""#));
        assert!(rewrite_elements("<DIDL-Lite></DIDL-Lite>", "K", None).is_empty());
    }

    #[test]
    fn browse_request_body() {
        let b = browse_body("!live", "BrowseDirectChildren", 0, usize::MAX);
        assert!(b.contains("<ObjectID>!live</ObjectID>") && b.contains("<RequestedCount>0</RequestedCount>"));
        let req = crate::didl::parse_browse(&b);
        assert_eq!((req.object_id.as_str(), req.flag.as_str(), req.start, req.count), ("!live", "BrowseDirectChildren", 0, usize::MAX));
    }
}
