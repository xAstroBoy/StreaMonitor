//! SSDP (UPnP discovery): answers M-SEARCH and periodically multicasts
//! ssdp:alive so clients list the server without having to search.
//! Deliberately tolerant: a bad packet or a down interface never breaks the
//! loop. Every packet handled is reported to the diagnostics hub.

use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::metrics::{Hub, SsdpKind};

pub const MCAST: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
pub const PORT: u16 = 1900;
const SERVER: &str = "Windows/10 UPnP/1.0 StreaDLNA/1.0";

pub const TARGETS: [&str; 4] = [
    "upnp:rootdevice",
    "urn:schemas-upnp-org:device:MediaServer:1",
    "urn:schemas-upnp-org:service:ContentDirectory:1",
    "urn:schemas-upnp-org:service:ConnectionManager:1",
];

/// Which of our targets answer a search for `st`.
pub fn match_targets(st: &str, usn_base: &str) -> Vec<String> {
    if st == "ssdp:all" {
        let mut v: Vec<String> = TARGETS.iter().map(|t| t.to_string()).collect();
        v.push(usn_base.to_string());
        return v;
    }
    if st == usn_base {
        return vec![usn_base.to_string()];
    }
    TARGETS.iter().filter(|t| **t == st).take(1).map(|t| t.to_string()).collect()
}

fn usn_for(st: &str, usn_base: &str) -> String {
    if st == usn_base {
        usn_base.to_string()
    } else {
        format!("{usn_base}::{st}")
    }
}

/// RFC 1123 date (`DateTime.UtcNow:R`).
pub fn http_date(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

/// Unicast reply to an M-SEARCH.
pub fn search_response(location: &str, usn_base: &str, st: &str, date: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\n\
         CACHE-CONTROL: max-age=1800\r\n\
         DATE: {date}\r\n\
         EXT:\r\n\
         LOCATION: {location}\r\n\
         SERVER: {SERVER}\r\n\
         ST: {st}\r\n\
         USN: {}\r\n\
         \r\n",
        usn_for(st, usn_base)
    )
}

/// Multicast NOTIFY (ssdp:alive / ssdp:byebye) for one notification type.
pub fn notify_message(location: &str, usn_base: &str, nt: &str, alive: bool) -> String {
    format!(
        "NOTIFY * HTTP/1.1\r\n\
         HOST: {MCAST}:{PORT}\r\n\
         CACHE-CONTROL: max-age=1800\r\n\
         LOCATION: {location}\r\n\
         NT: {nt}\r\n\
         NTS: {}\r\n\
         SERVER: {SERVER}\r\n\
         USN: {}\r\n\r\n",
        if alive { "ssdp:alive" } else { "ssdp:byebye" },
        usn_for(nt, usn_base)
    )
}

/// Notification types announced: root device, the device UUID, then the device/service types.
pub fn announce_targets(usn_base: &str) -> Vec<String> {
    let mut v: Vec<String> = vec!["upnp:rootdevice".into(), usn_base.into()];
    for t in TARGETS {
        if !v.iter().any(|x| x == t) {
            v.push(t.into());
        }
    }
    v
}

/// Case-insensitive header lookup in a raw SSDP message.
pub fn header_value(msg: &str, name: &str) -> Option<String> {
    msg.split("\r\n").find_map(|line| {
        let c = line.find(':').filter(|c| *c > 0)?;
        line[..c].trim().eq_ignore_ascii_case(name).then(|| line[c + 1..].trim().trim_matches('"').to_string())
    })
}

/// The search target of an M-SEARCH datagram, or None for anything else.
pub fn parse_msearch(text: &str) -> Option<String> {
    let is_search = text.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("M-SEARCH"));
    is_search.then(|| header_value(text, "ST").unwrap_or_else(|| "ssdp:all".into()))
}

pub struct Ssdp {
    location: String,
    usn_base: String,
    hub: Arc<Hub>,
    /// Multicast NOTIFYs are only sent by an instance on the real SSDP port.
    announces: bool,
    socket: Arc<UdpSocket>,
    tasks: Vec<JoinHandle<()>>,
}

impl Ssdp {
    /// Bind UDP 1900 (shared), join the multicast group on `local_ip`, start the
    /// receive + alive loops and send the first ssdp:alive burst.
    pub async fn start(local_ip: Ipv4Addr, http_port: u16, uuid: &str, hub: Arc<Hub>) -> std::io::Result<Ssdp> {
        Ssdp::start_on(PORT, local_ip, http_port, uuid, hub).await
    }

    /// Like [`Ssdp::start`] on another UDP port (tests: unicast M-SEARCH only).
    pub async fn start_on(udp_port: u16, local_ip: Ipv4Addr, http_port: u16, uuid: &str, hub: Arc<Hub>) -> std::io::Result<Ssdp> {
        use socket2::{Domain, Protocol, Socket, Type};
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        sock.set_reuse_address(true)?;
        sock.bind(&SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, udp_port)).into())?;
        let _ = sock.join_multicast_v4(&MCAST, &local_ip);
        // Multi-NIC hosts (e.g. the laptop: wired 192.168.10.x link + Wi-Fi LAN) would
        // otherwise send NOTIFYs out the default adapter, never reaching the headset.
        let _ = sock.set_multicast_if_v4(&local_ip);
        let _ = sock.set_ttl(4);
        let _ = sock.set_multicast_ttl_v4(4);
        sock.set_nonblocking(true)?;
        let socket = Arc::new(UdpSocket::from_std(sock.into())?);

        let mut ssdp = Ssdp {
            location: format!("http://{local_ip}:{http_port}/description.xml"),
            usn_base: uuid.to_string(),
            hub: hub.clone(),
            announces: udp_port == PORT,
            socket,
            tasks: Vec::new(),
        };

        // receive loop: answer M-SEARCH
        let (sock, location, usn) = (ssdp.socket.clone(), ssdp.location.clone(), ssdp.usn_base.clone());
        ssdp.tasks.push(tokio::spawn(async move {
            let mut buf = vec![0u8; 8192];
            loop {
                let (n, from) = match sock.recv_from(&mut buf).await {
                    Ok(x) => x,
                    Err(_) => {
                        // keep looping no matter what (e.g. ICMP port-unreachable resets on Windows)
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let text = String::from_utf8_lossy(&buf[..n]);
                let Some(st) = parse_msearch(&text) else { continue };
                if hub.paused() {
                    continue; // a paused server does not answer searches
                }
                let agent = header_value(&text, "USER-AGENT").or_else(|| header_value(&text, "X-AV-Client-Info")).unwrap_or_default();
                let targets = match_targets(&st, &usn);
                let kind = if targets.is_empty() { SsdpKind::SearchIgnored } else { SsdpKind::Search };
                hub.ssdp(Some(from.ip()), kind, format!("M-SEARCH {st}"), &agent);
                let date = http_date(chrono::Utc::now());
                for t in targets {
                    if let Err(e) = sock.send_to(search_response(&location, &usn, &t, &date).as_bytes(), from).await {
                        hub.ssdp(Some(from.ip()), SsdpKind::Error, format!("reply to {from} failed: {e}"), "");
                    }
                }
            }
        }));

        // alive loop
        if ssdp.announces {
            let (sock, location, usn, hub) = (ssdp.socket.clone(), ssdp.location.clone(), ssdp.usn_base.clone(), ssdp.hub.clone());
            ssdp.tasks.push(tokio::spawn(async move {
                loop {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                    if hub.paused() {
                        continue;
                    }
                    announce(&sock, &location, &usn, true, &hub).await;
                }
            }));
        }

        ssdp.announce(true).await;
        Ok(ssdp)
    }

    pub async fn announce(&self, alive: bool) {
        if !self.announces {
            return; // a test instance must not advertise itself on the LAN
        }
        announce(&self.socket, &self.location, &self.usn_base, alive, &self.hub).await;
    }

    /// A detached way to announce alive / byebye (pause and resume).
    pub fn announcer(&self) -> Announcer {
        Announcer { socket: self.socket.clone(), location: self.location.clone(), usn_base: self.usn_base.clone(), hub: self.hub.clone(), announces: self.announces }
    }

    /// Say goodbye (ssdp:byebye) and stop the loops.
    pub async fn shutdown(self) {
        self.announce(false).await;
        for t in &self.tasks {
            t.abort();
        }
    }
}

#[derive(Clone)]
pub struct Announcer {
    socket: Arc<UdpSocket>,
    location: String,
    usn_base: String,
    hub: Arc<Hub>,
    announces: bool,
}

impl Announcer {
    pub async fn announce(&self, alive: bool) {
        if self.announces {
            announce(&self.socket, &self.location, &self.usn_base, alive, &self.hub).await;
        }
    }
}

async fn announce(sock: &UdpSocket, location: &str, usn_base: &str, alive: bool, hub: &Hub) {
    let ep = SocketAddr::V4(SocketAddrV4::new(MCAST, PORT));
    let targets = announce_targets(usn_base);
    let mut failed = None;
    for nt in &targets {
        if let Err(e) = sock.send_to(notify_message(location, usn_base, nt, alive).as_bytes(), ep).await {
            failed = Some(e);
        }
    }
    match failed {
        Some(e) => hub.ssdp(None, SsdpKind::Error, format!("NOTIFY failed: {e}"), ""),
        None => hub.ssdp(
            None,
            if alive { SsdpKind::NotifyAlive } else { SsdpKind::NotifyByeBye },
            format!("NOTIFY {} x{} -> {location}", if alive { "ssdp:alive" } else { "ssdp:byebye" }, targets.len()),
            "",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: &str = "uuid:11111111-2222-3333-4444-555555555555";
    const LOC: &str = "http://192.168.1.5:8200/description.xml";

    #[test]
    fn target_matching() {
        let all = match_targets("ssdp:all", UUID);
        assert_eq!(all.len(), 5);
        assert_eq!(all[0], "upnp:rootdevice");
        assert_eq!(all[4], UUID);
        assert_eq!(match_targets(UUID, UUID), vec![UUID]);
        assert_eq!(match_targets("urn:schemas-upnp-org:device:MediaServer:1", UUID), vec!["urn:schemas-upnp-org:device:MediaServer:1"]);
        assert!(match_targets("urn:schemas-upnp-org:device:MediaRenderer:1", UUID).is_empty());
        assert!(match_targets("uuid:other", UUID).is_empty());
    }

    #[test]
    fn search_response_format() {
        let r = search_response(LOC, UUID, "upnp:rootdevice", "Tue, 15 Nov 1994 08:12:31 GMT");
        assert_eq!(
            r,
            "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=1800\r\nDATE: Tue, 15 Nov 1994 08:12:31 GMT\r\nEXT:\r\n\
             LOCATION: http://192.168.1.5:8200/description.xml\r\nSERVER: Windows/10 UPnP/1.0 StreaDLNA/1.0\r\n\
             ST: upnp:rootdevice\r\nUSN: uuid:11111111-2222-3333-4444-555555555555::upnp:rootdevice\r\n\r\n"
        );
        let r = search_response(LOC, UUID, UUID, "d");
        assert!(r.contains(&format!("ST: {UUID}\r\nUSN: {UUID}\r\n\r\n")));
        let r = search_response(LOC, UUID, TARGETS[2], "d");
        assert!(r.contains(&format!("USN: {UUID}::urn:schemas-upnp-org:service:ContentDirectory:1\r\n")));
    }

    #[test]
    fn notify_format() {
        let n = notify_message(LOC, UUID, TARGETS[1], true);
        assert_eq!(
            n,
            "NOTIFY * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nCACHE-CONTROL: max-age=1800\r\n\
             LOCATION: http://192.168.1.5:8200/description.xml\r\nNT: urn:schemas-upnp-org:device:MediaServer:1\r\n\
             NTS: ssdp:alive\r\nSERVER: Windows/10 UPnP/1.0 StreaDLNA/1.0\r\n\
             USN: uuid:11111111-2222-3333-4444-555555555555::urn:schemas-upnp-org:device:MediaServer:1\r\n\r\n"
        );
        let bye = notify_message(LOC, UUID, UUID, false);
        assert!(bye.contains("NTS: ssdp:byebye\r\n"));
        assert!(bye.contains(&format!("NT: {UUID}\r\n")) && bye.ends_with(&format!("USN: {UUID}\r\n\r\n")));
        assert_eq!(
            announce_targets(UUID),
            vec!["upnp:rootdevice", UUID, TARGETS[1], TARGETS[2], TARGETS[3]]
        );
    }

    #[test]
    fn msearch_parsing() {
        let m = "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 3\r\nst: urn:schemas-upnp-org:device:MediaServer:1\r\n\r\n";
        assert_eq!(parse_msearch(m).as_deref(), Some("urn:schemas-upnp-org:device:MediaServer:1"));
        assert_eq!(header_value(m, "man").as_deref(), Some("ssdp:discover"));
        assert_eq!(header_value(m, "HOST").as_deref(), Some("239.255.255.250:1900"));
        assert_eq!(header_value(m, "NOPE"), None);
        assert_eq!(parse_msearch("m-search * HTTP/1.1\r\n\r\n").as_deref(), Some("ssdp:all"));
        assert_eq!(parse_msearch("NOTIFY * HTTP/1.1\r\nST: x\r\n\r\n"), None);
        assert_eq!(parse_msearch(""), None);
    }

    #[test]
    fn date_format() {
        use chrono::TimeZone;
        let t = chrono::Utc.with_ymd_and_hms(1994, 11, 15, 8, 12, 31).unwrap();
        assert_eq!(http_date(t), "Tue, 15 Nov 1994 08:12:31 GMT");
    }
}
