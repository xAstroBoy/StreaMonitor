//! Login and session check.
//!
//! A request is accepted with any of: `Authorization: Bearer <token>`,
//! the `sm_token` cookie, `?token=<token>` (for <img>, WebSocket and
//! clients that want to avoid a CORS preflight), or HTTP Basic with the
//! configured user and password. An empty `web_password` turns the check
//! off.
//!
//! A browser extension can also get a session without the password
//! (`POST /api/auth/extension`): the user approves it once in the desktop
//! window, or it is on the saved list (`web_extension_clients`).

use crate::state::{bad, fail, reply, AppState, Js};
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use base64::Engine;
use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::json;
use sm_core::approvals::{Asked, Decision};
use sm_core::config::{AppConfig, ExtensionClient};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

const SESSION_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
const COOKIE: &str = "sm_token";

#[derive(Default)]
pub struct Sessions {
    tokens: Mutex<HashMap<String, Instant>>,
}

impl Sessions {
    fn create(&self) -> String {
        let mut raw = [0u8; 32];
        getrandom::fill(&mut raw).expect("OS random source");
        let token = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
        let mut t = self.tokens.lock();
        let now = Instant::now();
        t.retain(|_, born| now.duration_since(*born) < SESSION_TTL);
        t.insert(token.clone(), now);
        token
    }
    fn valid(&self, token: &str) -> bool {
        match self.tokens.lock().get(token) {
            Some(born) => born.elapsed() < SESSION_TTL,
            None => false,
        }
    }
    fn remove(&self, token: &str) {
        self.tokens.lock().remove(token);
    }
    pub(crate) fn clear(&self) {
        self.tokens.lock().clear();
    }
}

/// Comparison that does not stop at the first different byte.
fn same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= (*a.get(i).unwrap_or(&0) ^ *b.get(i).unwrap_or(&0)) as usize;
    }
    diff == 0
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    for v in headers.get_all(header::COOKIE) {
        for part in v.to_str().ok()?.split(';') {
            if let Some((k, val)) = part.trim().split_once('=') {
                if k == COOKIE && !val.is_empty() {
                    return Some(val.to_string());
                }
            }
        }
    }
    None
}

fn bearer_token(headers: &HeaderMap) -> Option<String> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    v.strip_prefix("Bearer ").map(|s| s.trim().to_string())
}

fn query_token(query: Option<&str>) -> Option<String> {
    query?.split('&').find_map(|kv| kv.strip_prefix("token=")).filter(|t| !t.is_empty()).map(str::to_string)
}

fn basic_ok(state: &AppState, headers: &HeaderMap) -> bool {
    let Some(v) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return false };
    let Some(b64) = v.strip_prefix("Basic ") else { return false };
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64.trim()) else { return false };
    let Ok(text) = String::from_utf8(raw) else { return false };
    let Some((user, pass)) = text.split_once(':') else { return false };
    let cfg = state.ctl.config();
    same(user, &cfg.web_username) & same(pass, &cfg.web_password)
}

pub(crate) fn authorized(state: &AppState, headers: &HeaderMap, query: Option<&str>) -> bool {
    let s = &state.sessions;
    if bearer_token(headers).is_some_and(|t| s.valid(&t))
        || cookie_token(headers).is_some_and(|t| s.valid(&t))
        || query_token(query).is_some_and(|t| s.valid(&t))
    {
        return true;
    }
    if basic_ok(state, headers) {
        return true;
    }
    state.ctl.config().web_password.is_empty()
}

pub async fn require(State(state): State<AppState>, req: Request<Body>, next: Next) -> Response {
    if authorized(&state, req.headers(), req.uri().query()) {
        next.run(req).await
    } else {
        fail(StatusCode::UNAUTHORIZED, "Authentication required")
    }
}

#[derive(Deserialize)]
pub struct LoginBody {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
}

fn cookie(token: &str, max_age: u64) -> String {
    format!("{COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}")
}

pub async fn login(State(state): State<AppState>, body: Option<Js<LoginBody>>) -> Response {
    let Some(Js(body)) = body else { return bad("Invalid request body") };
    let cfg = state.ctl.config();
    if same(&body.username, &cfg.web_username) & same(&body.password, &cfg.web_password) {
        let token = state.sessions.create();
        tracing::info!("Web login successful for user: {}", body.username);
        ([(header::SET_COOKIE, cookie(&token, SESSION_TTL.as_secs()))], Json(json!({ "success": true, "token": token, "username": cfg.web_username })))
            .into_response()
    } else {
        tracing::warn!("Web login failed for user: {}", body.username);
        // slows password guessing down
        tokio::time::sleep(Duration::from_millis(400)).await;
        fail(StatusCode::UNAUTHORIZED, "Invalid credentials")
    }
}

// ── sign-in of a browser extension, approved in the desktop window ───

/// Where the caller sits, by the address of the TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    Loopback,
    /// Private or link-local: 10/8, 172.16/12, 192.168/16, 169.254/16,
    /// fc00::/7, fe80::/10.
    Lan,
    Other,
}

pub(crate) fn peer_scope(ip: IpAddr) -> Scope {
    // to_canonical: ::ffff:192.168.1.5 is 192.168.1.5
    match ip.to_canonical() {
        IpAddr::V4(v) if v.is_loopback() => Scope::Loopback,
        IpAddr::V4(v) if v.is_private() || v.is_link_local() => Scope::Lan,
        IpAddr::V6(v) if v.is_loopback() => Scope::Loopback,
        IpAddr::V6(v) if v.segments()[0] & 0xfe00 == 0xfc00 || v.segments()[0] & 0xffc0 == 0xfe80 => Scope::Lan,
        _ => Scope::Other,
    }
}

/// An `Origin` only an extension has. The browser sets this header and
/// page script cannot change it, so a website open in the same browser
/// cannot pass, however open the CORS policy is.
pub(crate) fn extension_origin(origin: &str) -> bool {
    origin.len() <= 160
        && ["chrome-extension://", "moz-extension://", "safari-web-extension://"].iter().any(|scheme| {
            origin.strip_prefix(scheme).is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.'))
        })
}

/// A key the extension makes once: long enough not to be guessed.
pub(crate) fn client_id_ok(id: &str) -> bool {
    (16..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Who may use the extension sign-in at all: an extension, connected
/// straight from this machine or the local network.
pub(crate) fn extension_caller(origin: Option<&str>, peer: Option<IpAddr>, proxied: bool) -> Result<(String, IpAddr), &'static str> {
    let origin = origin.filter(|o| extension_origin(o)).ok_or("Only a browser extension can sign in this way")?;
    if proxied {
        return Err("Extension sign-in does not work through a proxy; log in with the password");
    }
    match peer {
        Some(ip) if peer_scope(ip) != Scope::Other => Ok((origin.to_string(), ip.to_canonical())),
        _ => Err("Extension sign-in works on the local network only; log in with the password"),
    }
}

pub(crate) fn listed(cfg: &AppConfig, origin: &str, client_id: &str) -> bool {
    cfg.web_extension_clients.iter().fold(false, |hit, c| hit | (same(&c.origin, origin) & same(&c.client_id, client_id)))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ExtensionBody {
    client_id: String,
    name: String,
}

/// `POST /api/auth/extension {clientId, name}`: a session without the
/// password for a browser extension. A client on the saved list gets it
/// at once; any other gets `202 {pending, requestId}` while the desktop
/// window asks the user, and repeats the call until it is answered.
pub async fn extension(
    State(state): State<AppState>,
    peer: Option<Extension<ConnectInfo<SocketAddr>>>,
    headers: HeaderMap,
    body: Option<Js<ExtensionBody>>,
) -> Response {
    let origin = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let proxied = ["forwarded", "x-forwarded-for", "x-real-ip", "cf-connecting-ip", "via"].iter().any(|h| headers.contains_key(*h));
    let peer = peer.map(|Extension(ConnectInfo(addr))| addr.ip());
    let (origin, ip) = match extension_caller(origin, peer, proxied) {
        Ok(v) => v,
        Err(why) => return fail(StatusCode::FORBIDDEN, why),
    };
    let body = body.map(|Js(b)| b).unwrap_or_default();
    if !client_id_ok(&body.client_id) {
        return bad("clientId is required (16 to 128 letters, digits, - or _)");
    }
    let name: String = body.name.chars().filter(|c| !c.is_control()).take(40).collect();
    let name = if name.trim().is_empty() { "Browser extension".to_string() } else { name };

    let cfg = state.ctl.config();
    let grant = |how: &str| {
        let token = state.sessions.create();
        tracing::info!("Web session for extension {name} ({origin}) at {ip}: {how}");
        ([(header::SET_COOKIE, cookie(&token, SESSION_TTL.as_secs()))], Json(json!({ "success": true, "token": token, "username": cfg.web_username })))
            .into_response()
    };
    if listed(&cfg, &origin, &body.client_id) {
        return grant("on the allowed list");
    }
    let Some(approvals) = state.ctl.approvals().filter(|a| a.has_ui()) else {
        return fail(StatusCode::FORBIDDEN, "This StreaMonitor runs without a window, so nobody can approve the request; log in with the password");
    };
    match approvals.ask(&origin, &body.client_id, &name, ip) {
        Asked::Pending(id) => {
            (StatusCode::ACCEPTED, Json(json!({ "pending": true, "requestId": id, "message": "Approve the request on StreaMonitor" }))).into_response()
        }
        Asked::Busy => fail(StatusCode::TOO_MANY_REQUESTS, "Too many sign-in requests are waiting on StreaMonitor"),
        Asked::Decided(Decision::Deny) => {
            tracing::warn!("Extension {name} ({origin}) at {ip} was denied");
            fail(StatusCode::FORBIDDEN, "The request was denied on StreaMonitor")
        }
        Asked::Decided(Decision::Allow) => grant("allowed once"),
        Asked::Decided(Decision::AlwaysAllow) => {
            let mut cfg2 = state.ctl.config();
            if !listed(&cfg2, &origin, &body.client_id) {
                cfg2.web_extension_clients.push(ExtensionClient {
                    origin: origin.clone(),
                    client_id: body.client_id.clone(),
                    name: name.clone(),
                    peer: ip.to_string(),
                    added: chrono::Utc::now().timestamp(),
                });
                if let Err(e) = state.ctl.set_config(cfg2).await {
                    tracing::warn!("Could not save the allowed extension: {e}");
                }
            }
            grant("always allowed from now on")
        }
    }
}

pub async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    for t in [bearer_token(&headers), cookie_token(&headers)].into_iter().flatten() {
        state.sessions.remove(&t);
    }
    ([(header::SET_COOKIE, cookie("", 0))], Json(json!({ "success": true }))).into_response()
}

pub async fn check(State(state): State<AppState>) -> Response {
    let cfg = state.ctl.config();
    reply(json!({ "authenticated": true, "username": cfg.web_username, "authRequired": !cfg.web_password.is_empty() }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CredentialsBody {
    #[serde(default)]
    username: String,
    #[serde(default)]
    password: String,
    #[serde(default)]
    current_password: String,
}

pub async fn credentials(State(state): State<AppState>, body: Option<Js<CredentialsBody>>) -> Response {
    let Some(Js(body)) = body else { return bad("Invalid request body") };
    let mut cfg = state.ctl.config();
    if !same(&body.current_password, &cfg.web_password) {
        return fail(StatusCode::FORBIDDEN, "Current password incorrect");
    }
    if !body.username.is_empty() {
        cfg.web_username = body.username;
    }
    if !body.password.is_empty() {
        cfg.web_password = body.password;
    }
    let user = cfg.web_username.clone();
    if let Err(e) = state.ctl.set_config(cfg).await {
        return bad(e);
    }
    state.sessions.clear();
    tracing::info!("Web credentials updated. Username: {user}");
    reply(json!({ "success": true, "message": "Credentials updated. Please log in again." }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn peer_scopes() {
        for a in ["127.0.0.1", "127.8.9.1", "::1", "::ffff:127.0.0.1"] {
            assert_eq!(peer_scope(ip(a)), Scope::Loopback, "{a}");
        }
        for a in ["10.0.0.4", "172.16.0.1", "172.31.255.254", "192.168.1.20", "169.254.3.4", "fc00::1", "fd12:3456::9", "fe80::1", "febf::1", "::ffff:192.168.1.20", "::ffff:10.1.2.3"] {
            assert_eq!(peer_scope(ip(a)), Scope::Lan, "{a}");
        }
        for a in ["8.8.8.8", "172.15.0.1", "172.32.0.1", "192.169.0.1", "100.64.0.1", "0.0.0.0", "2001:db8::1", "fec0::1", "fbff::1", "::ffff:8.8.8.8", "::"] {
            assert_eq!(peer_scope(ip(a)), Scope::Other, "{a}");
        }
    }

    #[test]
    fn only_extension_origins() {
        for o in ["chrome-extension://abcdefghijklmnopabcdefghijklmnop", "moz-extension://2c1e0c5e-7b1a-4d1e-9f0a-112233445566", "safari-web-extension://0A1B2C3D-AAAA-BBBB-CCCC-123456789ABC"] {
            assert!(extension_origin(o), "{o}");
        }
        for o in [
            "",
            "null",
            "https://stripchat.com",
            "http://localhost:5000",
            "chrome-extension://",
            "chrome-extension://abc/evil",
            "chrome-extension://abc def",
            "https://chrome-extension://abc",
            "https://evil.example/chrome-extension://abc",
            "Chrome-Extension://abc",
            "file://",
        ] {
            assert!(!extension_origin(o), "{o}");
        }
        assert!(!extension_origin(&format!("chrome-extension://{}", "a".repeat(200))));
    }

    #[test]
    fn who_may_ask() {
        let ext = Some("chrome-extension://abcdefghijklmnop");
        assert_eq!(extension_caller(ext, Some(ip("127.0.0.1")), false).unwrap(), ("chrome-extension://abcdefghijklmnop".to_string(), ip("127.0.0.1")));
        assert_eq!(extension_caller(ext, Some(ip("::ffff:192.168.1.9")), false).unwrap().1, ip("192.168.1.9"));
        assert!(extension_caller(ext, Some(ip("8.8.8.8")), false).unwrap_err().contains("local network"));
        assert!(extension_caller(ext, None, false).unwrap_err().contains("local network"));
        assert!(extension_caller(ext, Some(ip("127.0.0.1")), true).unwrap_err().contains("proxy"));
        assert!(extension_caller(Some("https://stripchat.com"), Some(ip("127.0.0.1")), false).unwrap_err().contains("browser extension"));
        assert!(extension_caller(None, Some(ip("127.0.0.1")), false).unwrap_err().contains("browser extension"));
    }

    #[test]
    fn client_ids_and_the_list() {
        assert!(client_id_ok("0123456789abcdef"));
        assert!(client_id_ok("a1B2-c3_D4e5f6g7h8"));
        assert!(!client_id_ok("short"));
        assert!(!client_id_ok("0123456789abcde/"));
        assert!(!client_id_ok(&"a".repeat(129)));

        let mut cfg = AppConfig::default();
        assert!(!listed(&cfg, "chrome-extension://a", "0123456789abcdef"));
        cfg.web_extension_clients.push(ExtensionClient { origin: "chrome-extension://a".into(), client_id: "0123456789abcdef".into(), ..Default::default() });
        assert!(listed(&cfg, "chrome-extension://a", "0123456789abcdef"));
        assert!(!listed(&cfg, "chrome-extension://b", "0123456789abcdef"), "the origin counts");
        assert!(!listed(&cfg, "chrome-extension://a", "0123456789abcdeX"), "the client id counts");
    }
}
