//! HTTP client (port of src/net/http_client.{h,cpp}).
//!
//! The C++ build loads libcurl-impersonate at runtime so its TLS
//! ClientHello and HTTP/2 SETTINGS match a real Chrome; Chaturbate's mmcdn
//! edge answers "403 w3: Forbidden" to anything else. Here `wreq` (BoringSSL)
//! with a `wreq-util` Chrome profile does the same job, always linked in.
//!
//! `STRMNTR_IMPERSONATE=off` disables the browser profile;
//! `STRMNTR_IMPERSONATE=<profile>` picks one (e.g. `chrome149`,
//! `firefox151`). The default is the newest Chrome profile on Windows.

use bytes::Bytes;
use futures::{Stream, StreamExt};
use once_cell::sync::{Lazy, OnceCell};
use parking_lot::{Mutex, RwLock};
use sm_core::config::{AppConfig, ProxyEntry, ProxyType};
use std::collections::BTreeMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

/// Profile used when `STRMNTR_IMPERSONATE` is unset.
const DEFAULT_PROFILE: wreq_util::Profile = wreq_util::Profile::Chrome149;

/// Chrome's Accept-Encoding list; decoding of all four is compiled in.
const MAX_REDIRECTS: usize = 10;

#[derive(Debug, Clone, thiserror::Error)]
pub enum HttpError {
    /// The client was aborted (bot is stopping).
    #[error("Aborted (stopping)")]
    Aborted,
    #[error("Timeout was reached")]
    Timeout,
    #[error("Couldn't connect to server: {0}")]
    Connect(String),
    #[error("invalid request: {0}")]
    Build(String),
    #[error("invalid proxy '{0}': {1}")]
    Proxy(String, String),
    #[error("{0}")]
    Transport(String),
    #[error("file error: {0}")]
    Io(String),
}

/// One finished HTTP exchange. A transport failure is `status == 0` with
/// `error` set, like the C++ `HttpResponse`.
#[derive(Debug, Clone, Default)]
pub struct HttpResponse {
    pub status: u16,
    pub body: Bytes,
    /// Header names lower-cased; the last value wins for repeated headers.
    pub headers: BTreeMap<String, String>,
    /// Every `Set-Cookie` value, in order.
    pub set_cookies: Vec<String>,
    /// Final URL after redirects.
    pub url: String,
    pub error: String,
    pub total_time_sec: f64,
}

impl HttpResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    pub fn is_rate_limit(&self) -> bool {
        self.status == 429
    }
    pub fn is_not_found(&self) -> bool {
        self.status == 404
    }
    pub fn is_server_error(&self) -> bool {
        self.status >= 500
    }
    /// The request failed before any HTTP response arrived (DNS, connect,
    /// timeout). Not a rate limit.
    pub fn is_connection_error(&self) -> bool {
        self.status == 0 && !self.error.is_empty()
    }
    /// Body as text (invalid UTF-8 replaced).
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
    pub fn json(&self) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    fn from_error(e: &HttpError) -> Self {
        Self { error: e.to_string(), ..Default::default() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Method {
    #[default]
    Get,
    Post,
    Put,
    Delete,
    Head,
}

#[derive(Debug, Clone)]
pub struct HttpRequest {
    pub url: String,
    pub method: Method,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
    pub content_type: String,
    /// 0 = the client's default timeout.
    pub timeout_sec: u32,
    pub verify_ssl: bool,
    pub follow_redirects: bool,
    /// Only used when browser impersonation is off: the profile brings its
    /// own User-Agent and matching sec-ch-ua hints, and pairing a Chrome
    /// handshake with another UA is exactly what bot filters look for.
    pub user_agent: String,
    /// Manual `Cookie` header.
    pub cookie_string: String,
    /// False: send this request through the plain client (no browser TLS /
    /// HTTP2 emulation, ordinary headers, the configured User-Agent).
    pub emulate: bool,
}

impl Default for HttpRequest {
    fn default() -> Self {
        Self {
            url: String::new(),
            method: Method::Get,
            headers: Vec::new(),
            body: Bytes::new(),
            content_type: String::new(),
            timeout_sec: 0,
            verify_ssl: true,
            follow_redirects: true,
            user_agent: String::new(),
            cookie_string: String::new(),
            emulate: true,
        }
    }
}

impl HttpRequest {
    pub fn get(url: impl Into<String>) -> Self {
        Self { url: url.into(), ..Default::default() }
    }
    pub fn post(url: impl Into<String>, body: impl Into<Bytes>, content_type: &str) -> Self {
        Self {
            url: url.into(),
            method: Method::Post,
            body: body.into(),
            content_type: content_type.into(),
            ..Default::default()
        }
    }
    pub fn header(mut self, name: &str, value: impl Into<String>) -> Self {
        set_header(&mut self.headers, name, value.into());
        self
    }
    pub fn headers(mut self, headers: &[(&str, &str)]) -> Self {
        for (k, v) in headers {
            set_header(&mut self.headers, k, (*v).to_string());
        }
        self
    }
    pub fn timeout(mut self, sec: u32) -> Self {
        self.timeout_sec = sec;
        self
    }
    pub fn no_redirects(mut self) -> Self {
        self.follow_redirects = false;
        self
    }
    pub fn user_agent(mut self, ua: impl Into<String>) -> Self {
        self.user_agent = ua.into();
        self
    }
    pub fn cookies(mut self, cookie_string: impl Into<String>) -> Self {
        self.cookie_string = cookie_string.into();
        self
    }
    /// Send without browser emulation (see [`HttpRequest::emulate`]).
    pub fn plain(mut self) -> Self {
        self.emulate = false;
        self
    }
}

fn has_header(headers: &[(String, String)], name: &str) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(name))
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    match headers.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
        Some(slot) => slot.1 = value,
        None => headers.push((name.to_string(), value)),
    }
}

/// Lower-cased host of a URL (no port).
pub fn host_of(url: &str) -> String {
    let start = url.find("://").map(|p| p + 3).unwrap_or(0);
    let rest = &url[start..];
    // Skip userinfo if present before the first path separator.
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let authority = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = authority.split(':').next().unwrap_or(authority);
    host.to_ascii_lowercase()
}

fn host_ends_with(host: &str, suffix: &str) -> bool {
    host == suffix
        || (host.len() > suffix.len()
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.')
}

/// Some CDNs refuse playlist/segment requests that lack the site's
/// Origin/Referer. The browser always sends them because the player runs
/// on the site's page; recorder code uses bare clients, so they are added
/// here by host when absent.
fn add_site_headers(url: &str, headers: &mut Vec<(String, String)>) {
    let host = host_of(url);
    if host_ends_with(&host, "mmcdn.com") {
        // Chaturbate live edge (LL-HLS)
        if !has_header(headers, "Referer") {
            headers.push(("Referer".into(), "https://chaturbate.com/".into()));
        }
        if !has_header(headers, "Origin") {
            headers.push(("Origin".into(), "https://chaturbate.com".into()));
        }
    }
}

// ── Impersonation target ────────────────────────────────────────────

struct Impersonation {
    profile: Option<wreq_util::Profile>,
    name: String,
}

static IMPERSONATION: Lazy<Impersonation> = Lazy::new(|| {
    let raw = std::env::var("STRMNTR_IMPERSONATE").unwrap_or_default();
    let wanted = raw.trim().to_ascii_lowercase();
    if matches!(wanted.as_str(), "off" | "0" | "false" | "none") {
        return Impersonation { profile: None, name: String::new() };
    }
    let name_of = |p: wreq_util::Profile| format!("{p:?}").to_ascii_lowercase();
    if !wanted.is_empty() {
        let key: String = wanted.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        if let Some(p) = wreq_util::Profile::VARIANTS.iter().copied().find(|p| {
            let n: String = name_of(*p).chars().filter(|c| c.is_ascii_alphanumeric()).collect();
            n == key
        }) {
            return Impersonation { profile: Some(p), name: name_of(p) };
        }
        tracing::warn!(
            "HTTP: unknown impersonation target '{raw}', using {}",
            name_of(DEFAULT_PROFILE)
        );
    }
    Impersonation { profile: Some(DEFAULT_PROFILE), name: name_of(DEFAULT_PROFILE) }
});

// One wreq client per TLS-verification mode, shared by every `HttpClient`
// so connections are pooled process-wide. Proxy, redirects and timeouts
// are applied per request.
static CLIENT_VERIFY: OnceCell<wreq::Client> = OnceCell::new();
static CLIENT_INSECURE: OnceCell<wreq::Client> = OnceCell::new();

static PLAIN_VERIFY: OnceCell<wreq::Client> = OnceCell::new();
static PLAIN_INSECURE: OnceCell<wreq::Client> = OnceCell::new();

/// User-Agent of the plain client when the settings have none.
const PLAIN_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 \
     (KHTML, like Gecko) Chrome/149.0.0.0 Safari/537.36";

fn build_wreq(verify: bool, emulate: bool) -> Result<wreq::Client, HttpError> {
    let mut b = wreq::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .redirect(wreq::redirect::Policy::limited(MAX_REDIRECTS))
        .no_proxy();
    if let Some(profile) = IMPERSONATION.profile.filter(|_| emulate) {
        b = b.emulation(
            wreq_util::Emulation::builder()
                .profile(profile)
                .platform(wreq_util::Platform::Windows)
                .build(),
        );
    }
    if !verify {
        b = b.tls_cert_verification(false).tls_verify_hostname(false);
    }
    b.build().map_err(|e| HttpError::Build(e.to_string()))
}

fn wreq_client(verify: bool, emulate: bool) -> Result<wreq::Client, HttpError> {
    let cell = match (emulate, verify) {
        (true, true) => &CLIENT_VERIFY,
        (true, false) => &CLIENT_INSECURE,
        (false, true) => &PLAIN_VERIFY,
        (false, false) => &PLAIN_INSECURE,
    };
    cell.get_or_try_init(|| build_wreq(verify, emulate)).cloned()
}

fn proxy_scheme(t: ProxyType) -> &'static str {
    match t {
        ProxyType::Https => "https",
        ProxyType::Socks4 => "socks4",
        ProxyType::Socks4a => "socks4a",
        ProxyType::Socks5 => "socks5",
        ProxyType::Socks5h => "socks5h",
        ProxyType::Http | ProxyType::None => "http",
    }
}

/// Full proxy URI. A scheme in the URL is authoritative; otherwise the
/// configured type supplies it.
pub fn proxy_uri(url: &str, proxy_type: ProxyType) -> String {
    let url = url.trim();
    if url.contains("://") {
        url.to_string()
    } else {
        format!("{}://{}", proxy_scheme(proxy_type), url)
    }
}

fn map_error(e: wreq::Error) -> HttpError {
    if e.is_timeout() {
        HttpError::Timeout
    } else if e.is_connect() || e.is_dns() || e.is_proxy_connect() {
        HttpError::Connect(error_chain(&e))
    } else if e.is_builder() {
        HttpError::Build(error_chain(&e))
    } else {
        HttpError::Transport(error_chain(&e))
    }
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        let text = s.to_string();
        if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
        src = s.source();
    }
    out
}

// ── Cookie jar ──────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct StoredCookie {
    domain: String,
    /// Host-only cookies match the exact host; domain cookies also match
    /// sub-domains.
    host_only: bool,
    path: String,
    name: String,
    value: String,
}

#[derive(Debug, Default)]
struct CookieJar {
    cookies: Vec<StoredCookie>,
}

fn path_of(url: &str) -> &str {
    let start = url.find("://").map(|p| p + 3).unwrap_or(0);
    let rest = &url[start..];
    match rest.find('/') {
        Some(p) => {
            let path = &rest[p..];
            let end = path.find(['?', '#']).unwrap_or(path.len());
            &path[..end]
        }
        None => "/",
    }
}

impl CookieJar {
    fn store(&mut self, url: &str, set_cookie: &str) {
        let mut parts = set_cookie.split(';');
        let Some((name, value)) = parts.next().and_then(|nv| nv.split_once('=')) else {
            return;
        };
        let (name, value) = (name.trim(), value.trim());
        if name.is_empty() {
            return;
        }
        let host = host_of(url);
        let mut domain = host.clone();
        let mut host_only = true;
        let mut path = "/".to_string();
        let mut expired = false;
        for attr in parts {
            let (k, v) = attr.split_once('=').unwrap_or((attr, ""));
            let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
            match k.as_str() {
                "domain" if !v.is_empty() => {
                    let d = v.trim_start_matches('.').to_ascii_lowercase();
                    // Ignore a Domain the response host is not part of.
                    if host_ends_with(&host, &d) {
                        domain = d;
                        host_only = false;
                    }
                }
                "path" if v.starts_with('/') => path = v.to_string(),
                "max-age" => expired = v.parse::<i64>().map(|n| n <= 0).unwrap_or(false),
                _ => {}
            }
        }
        self.cookies.retain(|c| !(c.name == name && c.domain == domain && c.path == path));
        if !expired {
            self.cookies.push(StoredCookie {
                domain,
                host_only,
                path,
                name: name.to_string(),
                value: value.to_string(),
            });
        }
    }

    fn header_for(&self, url: &str) -> String {
        let host = host_of(url);
        let path = path_of(url);
        self.cookies
            .iter()
            .filter(|c| {
                let domain_ok =
                    if c.host_only { host == c.domain } else { host_ends_with(&host, &c.domain) };
                domain_ok && path.starts_with(c.path.trim_end_matches('/'))
            })
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Every cookie whose domain is `domain` or a sub-domain of it.
    fn all_for_domain(&self, domain: &str) -> Vec<(String, String)> {
        let domain = domain.trim_start_matches('.').to_ascii_lowercase();
        self.cookies
            .iter()
            .filter(|c| host_ends_with(&c.domain, &domain))
            .map(|c| (c.name.clone(), c.value.clone()))
            .collect()
    }
}

// ── Client ──────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
struct Settings {
    default_ua: String,
    default_timeout: u32,
    verify_ssl: bool,
    default_headers: Vec<(String, String)>,
    proxy_url: String,
    proxy_type: ProxyType,
    /// Browser emulation for this client (when the process has it on).
    emulate: bool,
    /// The user's own headers and cookies for the site (settings).
    user_headers: Vec<(String, String)>,
    user_cookies: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            default_ua: String::new(),
            default_timeout: 30,
            verify_ssl: true,
            default_headers: Vec::new(),
            proxy_url: String::new(),
            proxy_type: ProxyType::None,
            emulate: true,
            user_headers: Vec::new(),
            user_cookies: String::new(),
        }
    }
}

struct Inner {
    settings: RwLock<Settings>,
    abort: Mutex<CancellationToken>,
    jar: Mutex<Option<CookieJar>>,
    /// `Retry-After` of the last 429/503 seen by `execute`.
    retry_after: Mutex<Option<Duration>>,
}

/// Longest `Retry-After` that is honoured.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);

/// `Retry-After` value: delay in seconds, or an HTTP-date. Capped at one
/// hour; None for an unreadable value.
pub fn parse_retry_after(value: &str, now: chrono::DateTime<chrono::Utc>) -> Option<Duration> {
    let value = value.trim();
    let wait = match value.parse::<u64>() {
        Ok(secs) => Duration::from_secs(secs),
        Err(_) => {
            let when = chrono::DateTime::parse_from_rfc2822(value).ok()?;
            let secs = (when.with_timezone(&chrono::Utc) - now).num_seconds().max(0);
            Duration::from_secs(secs as u64)
        }
    };
    Some(wait.min(MAX_RETRY_AFTER))
}

/// Streaming response body.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, HttpError>> + Send>>;

/// Response whose body is read incrementally (segment downloads).
pub struct StreamingResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub url: String,
    pub content_length: Option<u64>,
    pub body: ByteStream,
}

impl StreamingResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Browser-impersonating HTTP client. Cloning is cheap and clones share
/// settings, the abort flag and the cookie jar.
#[derive(Clone)]
pub struct HttpClient {
    inner: Arc<Inner>,
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpClient").field("settings", &*self.inner.settings.read()).finish()
    }
}

impl HttpClient {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Inner {
                settings: RwLock::new(Settings::default()),
                abort: Mutex::new(CancellationToken::new()),
                jar: Mutex::new(None),
                retry_after: Mutex::new(None),
            }),
        }
    }

    /// Client with the user agent, timeout and TLS verification from the
    /// application settings (no proxy).
    pub fn from_config(cfg: &AppConfig) -> Self {
        let c = Self::new();
        c.apply_config(cfg);
        c
    }

    pub fn apply_config(&self, cfg: &AppConfig) {
        let mut s = self.inner.settings.write();
        s.default_ua = cfg.user_agent.clone();
        s.default_timeout = cfg.http_timeout_sec.max(1) as u32;
        s.verify_ssl = cfg.verify_ssl;
    }

    // ── Configuration ───────────────────────────────────────────────
    pub fn set_default_user_agent(&self, ua: &str) {
        self.inner.settings.write().default_ua = ua.to_string();
    }
    pub fn set_default_timeout(&self, seconds: u32) {
        self.inner.settings.write().default_timeout = seconds;
    }
    pub fn set_verify_ssl(&self, verify: bool) {
        self.inner.settings.write().verify_ssl = verify;
    }
    pub fn set_default_headers(&self, headers: &[(&str, &str)]) {
        self.inner.settings.write().default_headers =
            headers.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    }

    /// Turn browser emulation off (or back on) for this client and its
    /// clones. Off: requests go out with the TLS stack's own handshake,
    /// ordinary headers and the configured User-Agent. Has no effect when
    /// the process runs with `STRMNTR_IMPERSONATE=off`.
    pub fn set_emulation(&self, on: bool) {
        self.inner.settings.write().emulate = on;
    }
    /// True when this client's requests carry the browser fingerprint.
    pub fn emulation_enabled(&self) -> bool {
        IMPERSONATION.profile.is_some() && self.inner.settings.read().emulate
    }

    /// Headers and cookies from the user's own browser session for this
    /// site (per-site settings). Sent with every request of this client,
    /// after the default headers and before the request's own.
    pub fn set_user_overrides(&self, cookies: &str, headers: &[(String, String)]) {
        let mut s = self.inner.settings.write();
        if s.user_cookies != cookies {
            s.user_cookies = cookies.trim().to_string();
        }
        if s.user_headers != headers {
            s.user_headers = headers.to_vec();
        }
    }

    /// Keep cookies from responses and send them back on matching
    /// requests (off by default, as with libcurl).
    pub fn enable_cookie_jar(&self) {
        let mut jar = self.inner.jar.lock();
        if jar.is_none() {
            *jar = Some(CookieJar::default());
        }
    }

    /// `Cookie` header value the jar would send to `url` ("" without a jar).
    pub fn cookies_for_url(&self, url: &str) -> String {
        self.inner.jar.lock().as_ref().map(|j| j.header_for(url)).unwrap_or_default()
    }

    /// All stored cookies for a domain and its sub-domains, any path.
    pub fn cookies_for_domain(&self, domain: &str) -> Vec<(String, String)> {
        self.inner.jar.lock().as_ref().map(|j| j.all_for_domain(domain)).unwrap_or_default()
    }

    // ── Proxy ───────────────────────────────────────────────────────
    pub fn set_proxy(&self, proxy_url: &str, proxy_type: ProxyType) {
        let mut s = self.inner.settings.write();
        s.proxy_url = proxy_url.to_string();
        s.proxy_type = proxy_type;
    }
    pub fn set_proxy_entry(&self, proxy: &ProxyEntry) {
        self.set_proxy(&proxy.url, proxy.proxy_type);
    }
    pub fn clear_proxy(&self) {
        let mut s = self.inner.settings.write();
        s.proxy_url.clear();
        s.proxy_type = ProxyType::None;
    }
    /// Current proxy URL ("" when direct), for health reporting.
    pub fn current_proxy_url(&self) -> String {
        self.inner.settings.read().proxy_url.clone()
    }

    // ── Cancellation ────────────────────────────────────────────────
    /// Fail in-flight and future requests with [`HttpError::Aborted`]
    /// until [`reset_abort`](Self::reset_abort).
    pub fn abort(&self) {
        self.inner.abort.lock().cancel();
    }
    pub fn reset_abort(&self) {
        let mut t = self.inner.abort.lock();
        if t.is_cancelled() {
            *t = CancellationToken::new();
        }
    }
    pub fn is_aborted(&self) -> bool {
        self.inner.abort.lock().is_cancelled()
    }
    /// Token that fires when the client is aborted (valid until the next
    /// `reset_abort`).
    pub fn abort_token(&self) -> CancellationToken {
        self.inner.abort.lock().clone()
    }
    /// Sleep that ends early (returning false) when the client is aborted.
    pub async fn sleep(&self, dur: Duration) -> bool {
        let token = self.abort_token();
        tokio::select! {
            _ = token.cancelled() => false,
            _ = tokio::time::sleep(dur) => true,
        }
    }

    // ── Simple methods ──────────────────────────────────────────────
    pub async fn get(&self, url: &str, timeout_sec: u32) -> HttpResponse {
        self.execute(&HttpRequest::get(url).timeout(timeout_sec)).await
    }

    pub async fn post(
        &self,
        url: &str,
        body: impl Into<Bytes>,
        content_type: &str,
        timeout_sec: u32,
    ) -> HttpResponse {
        self.execute(&HttpRequest::post(url, body, content_type).timeout(timeout_sec)).await
    }

    pub async fn post_form(&self, url: &str, body: impl Into<Bytes>, timeout_sec: u32) -> HttpResponse {
        self.post(url, body, "application/x-www-form-urlencoded", timeout_sec).await
    }

    pub async fn post_json(&self, url: &str, json_body: impl Into<Bytes>, timeout_sec: u32) -> HttpResponse {
        self.post(url, json_body, "application/json", timeout_sec).await
    }

    /// Body of a 2xx GET as text.
    pub async fn fetch_text(&self, url: &str, timeout_sec: u32) -> Option<String> {
        let resp = self.get(url, timeout_sec).await;
        resp.ok().then(|| resp.text())
    }

    /// Run a request; transport errors come back as a response with
    /// `status == 0` and `error` set.
    pub async fn execute(&self, req: &HttpRequest) -> HttpResponse {
        match self.send(req).await {
            Ok(r) => {
                if matches!(r.status, 429 | 503) {
                    let wait = r.header("retry-after").and_then(|v| parse_retry_after(v, chrono::Utc::now()));
                    *self.inner.retry_after.lock() = wait;
                }
                r
            }
            Err(e) => {
                tracing::debug!("HTTP request failed: {} - {}", req.url, e);
                HttpResponse::from_error(&e)
            }
        }
    }

    /// The `Retry-After` wait (at most one hour) of the last 429/503 that
    /// [`execute`](Self::execute) and the simple methods saw, cleared by
    /// reading it. Requests made through `send`, `open_stream` and the
    /// recorder's fetcher do not count.
    pub fn take_retry_after(&self) -> Option<Duration> {
        self.inner.retry_after.lock().take()
    }

    /// Run a request. Any HTTP status is `Ok`; only transport failures,
    /// timeouts and aborts are errors.
    pub async fn send(&self, req: &HttpRequest) -> Result<HttpResponse, HttpError> {
        let started = Instant::now();
        let token = self.abort_token();
        if token.is_cancelled() {
            return Err(HttpError::Aborted);
        }
        let work = async {
            let resp = self.dispatch(req).await?;
            let status = resp.status().as_u16();
            let url = resp.uri().to_string();
            let (headers, set_cookies) = collect_headers(resp.headers());
            self.remember_cookies(&url, &set_cookies);
            let body = resp.bytes().await.map_err(map_error)?;
            Ok(HttpResponse {
                status,
                body,
                headers,
                set_cookies,
                url,
                error: String::new(),
                total_time_sec: started.elapsed().as_secs_f64(),
            })
        };
        tokio::select! {
            _ = token.cancelled() => Err(HttpError::Aborted),
            r = work => r,
        }
    }

    /// Start a request and hand back the body as a stream. The request
    /// timeout covers the whole transfer; pass a generous `timeout_sec`.
    pub async fn open_stream(&self, req: &HttpRequest) -> Result<StreamingResponse, HttpError> {
        let token = self.abort_token();
        if token.is_cancelled() {
            return Err(HttpError::Aborted);
        }
        let resp = tokio::select! {
            _ = token.cancelled() => return Err(HttpError::Aborted),
            r = self.dispatch(req) => r?,
        };
        let status = resp.status().as_u16();
        let url = resp.uri().to_string();
        let content_length = resp.content_length();
        let (headers, set_cookies) = collect_headers(resp.headers());
        self.remember_cookies(&url, &set_cookies);
        let inner = resp.bytes_stream().map(|r| r.map_err(map_error));
        let body = futures::stream::unfold(
            (Box::pin(inner), token, false),
            |(mut inner, token, done)| async move {
                if done {
                    return None;
                }
                let next = tokio::select! {
                    _ = token.cancelled() => Some(Err(HttpError::Aborted)),
                    n = inner.next() => n,
                };
                match next {
                    Some(Err(e)) => Some((Err(e), (inner, token, true))),
                    Some(Ok(b)) => Some((Ok(b), (inner, token, false))),
                    None => None,
                }
            },
        );
        Ok(StreamingResponse { status, headers, url, content_length, body: Box::pin(body) })
    }

    /// Download `url` to `file_path`. The file is removed on any failure
    /// (including a non-2xx status).
    pub async fn download_to_file(
        &self,
        url: &str,
        file_path: impl AsRef<Path>,
        timeout_sec: u32,
    ) -> Result<u64, HttpError> {
        let path = file_path.as_ref();
        let req = HttpRequest::get(url).timeout(if timeout_sec == 0 { 300 } else { timeout_sec });
        let mut resp = self.open_stream(&req).await?;
        if !resp.ok() {
            return Err(HttpError::Transport(format!("HTTP {}", resp.status)));
        }
        let mut file =
            tokio::fs::File::create(path).await.map_err(|e| HttpError::Io(e.to_string()))?;
        let mut written = 0u64;
        let result: Result<(), HttpError> = async {
            while let Some(chunk) = resp.body.next().await {
                let chunk = chunk?;
                file.write_all(&chunk).await.map_err(|e| HttpError::Io(e.to_string()))?;
                written += chunk.len() as u64;
            }
            file.flush().await.map_err(|e| HttpError::Io(e.to_string()))
        }
        .await;
        drop(file);
        match result {
            Ok(()) => Ok(written),
            Err(e) => {
                let _ = tokio::fs::remove_file(path).await;
                Err(e)
            }
        }
    }

    fn remember_cookies(&self, url: &str, set_cookies: &[String]) {
        if set_cookies.is_empty() {
            return;
        }
        if let Some(jar) = self.inner.jar.lock().as_mut() {
            for c in set_cookies {
                jar.store(url, c);
            }
        }
    }

    async fn dispatch(&self, req: &HttpRequest) -> Result<wreq::Response, HttpError> {
        let settings = self.inner.settings.read().clone();
        let impersonating = IMPERSONATION.profile.is_some() && settings.emulate && req.emulate;
        let client = wreq_client(req.verify_ssl && settings.verify_ssl, impersonating)?;

        let method = match req.method {
            Method::Get => wreq::Method::GET,
            Method::Post => wreq::Method::POST,
            Method::Put => wreq::Method::PUT,
            Method::Delete => wreq::Method::DELETE,
            Method::Head => wreq::Method::HEAD,
        };
        let mut rb = client.request(method, req.url.as_str());

        // Headers: client defaults, then the request's, then per-host extras.
        let mut merged = settings.default_headers.clone();
        for (k, v) in settings.user_headers.iter().chain(&req.headers) {
            set_header(&mut merged, k, v.clone());
        }
        if !req.content_type.is_empty() {
            set_header(&mut merged, "Content-Type", req.content_type.clone());
        }
        add_site_headers(&req.url, &mut merged);

        let ua = if req.user_agent.is_empty() { &settings.default_ua } else { &req.user_agent };
        if !impersonating {
            if !has_header(&merged, "User-Agent") {
                let ua = if ua.is_empty() { PLAIN_USER_AGENT } else { ua.as_str() };
                merged.push(("User-Agent".into(), ua.to_string()));
            }
            // What the emulation profile would have supplied.
            if !has_header(&merged, "Accept") {
                merged.push(("Accept".into(), "*/*".into()));
            }
            if !has_header(&merged, "Accept-Language") {
                merged.push(("Accept-Language".into(), "en-US,en;q=0.9".into()));
            }
        }

        // Cookies: jar first, then the user's, then the manual string.
        let mut cookie = self.cookies_for_url(&req.url);
        for extra in [&settings.user_cookies, &req.cookie_string] {
            if !extra.is_empty() {
                if !cookie.is_empty() {
                    cookie.push_str("; ");
                }
                cookie.push_str(extra);
            }
        }
        if !cookie.is_empty() {
            if let Some((_, existing)) =
                merged.iter_mut().find(|(k, _)| k.eq_ignore_ascii_case("Cookie"))
            {
                existing.push_str("; ");
                existing.push_str(&cookie);
            } else {
                merged.push(("Cookie".into(), cookie));
            }
        }

        for (k, v) in &merged {
            let name = wreq::header::HeaderName::from_bytes(k.as_bytes())
                .map_err(|e| HttpError::Build(format!("header name '{k}': {e}")))?;
            let value = wreq::header::HeaderValue::from_str(v)
                .map_err(|e| HttpError::Build(format!("header '{k}': {e}")))?;
            rb = rb.header(name, value);
        }

        if matches!(req.method, Method::Post | Method::Put) {
            rb = rb.body(req.body.clone());
        }

        if !settings.proxy_url.is_empty() {
            let uri = proxy_uri(&settings.proxy_url, settings.proxy_type);
            let proxy = wreq::Proxy::all(uri.as_str())
                .map_err(|e| HttpError::Proxy(settings.proxy_url.clone(), e.to_string()))?;
            rb = rb.proxy(proxy);
        }

        let timeout = if req.timeout_sec > 0 { req.timeout_sec } else { settings.default_timeout };
        rb = rb.timeout(Duration::from_secs(u64::from(timeout.max(1))));
        if !req.follow_redirects {
            rb = rb.redirect(wreq::redirect::Policy::none());
        }

        rb.send().await.map_err(map_error)
    }

    // ── Statics ─────────────────────────────────────────────────────

    /// Percent-encode like `curl_easy_escape` (everything except
    /// unreserved characters).
    pub fn url_encode(value: &str) -> String {
        url_encode(value)
    }

    /// Log the impersonation state once at startup.
    pub fn global_init() {
        if Self::browser_impersonation_active() {
            tracing::info!(
                "HTTP: browser TLS impersonation active ({})",
                Self::impersonation_target()
            );
        } else {
            tracing::warn!(
                "HTTP: browser impersonation is off (STRMNTR_IMPERSONATE). Chaturbate's CDN \
                 rejects non-browser TLS (403 'w3: Forbidden')."
            );
        }
    }

    /// True when requests carry a real browser TLS/HTTP2 fingerprint.
    pub fn browser_impersonation_active() -> bool {
        IMPERSONATION.profile.is_some()
    }

    /// e.g. "chrome149"; "" when impersonation is off.
    pub fn impersonation_target() -> String {
        IMPERSONATION.name.clone()
    }
}

/// The recorder's view of a site client: same TLS fingerprint, proxy,
/// cookie jar and user overrides as the plugin's own requests.
#[async_trait::async_trait]
impl sm_core::site::SegmentFetcher for HttpClient {
    async fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout: Duration,
    ) -> sm_core::site::FetchedBody {
        let mut req = HttpRequest::get(url).timeout(timeout.as_secs().clamp(1, u64::from(u32::MAX)) as u32);
        for (k, v) in headers {
            // A Cookie in the stream headers repeats the client's own.
            if k.eq_ignore_ascii_case("Cookie") && self.inner.settings.read().user_cookies == *v {
                continue;
            }
            set_header(&mut req.headers, k, v.clone());
        }
        match self.send(&req).await {
            Ok(r) => sm_core::site::FetchedBody { status: r.status, body: r.body },
            // A body cut off mid-transfer must not reach the muxer.
            Err(_) => sm_core::site::FetchedBody::default(),
        }
    }
}

fn collect_headers(map: &wreq::header::HeaderMap) -> (BTreeMap<String, String>, Vec<String>) {
    let mut headers = BTreeMap::new();
    let mut set_cookies = Vec::new();
    for (k, v) in map {
        let value = String::from_utf8_lossy(v.as_bytes()).trim().to_string();
        if k.as_str() == "set-cookie" {
            set_cookies.push(value.clone());
        }
        headers.insert(k.as_str().to_ascii_lowercase(), value);
    }
    (headers, set_cookies)
}

/// Percent-encode everything except RFC 3986 unreserved characters.
pub fn url_encode(value: &str) -> String {
    use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
    const SET: &AsciiSet = &NON_ALPHANUMERIC.remove(b'-').remove(b'.').remove(b'_').remove(b'~');
    utf8_percent_encode(value, SET).to_string()
}

// ── Rate limiter ────────────────────────────────────────────────────

struct LimiterState {
    tokens: f64,
    current_backoff: f64,
    last_refill: Instant,
}

/// Token bucket with exponential error backoff.
pub struct RateLimiter {
    max_tokens: f64,
    refill_rate: f64,
    backoff_min: f64,
    backoff_max: f64,
    state: Mutex<LimiterState>,
}

impl RateLimiter {
    /// `max_requests` per `per_seconds`, backoff between 2 s and 30 s.
    pub fn new(max_requests: u32, per_seconds: f64) -> Self {
        Self::with_backoff(max_requests, per_seconds, 2.0, 30.0)
    }

    pub fn with_backoff(max_requests: u32, per_seconds: f64, backoff_min: f64, backoff_max: f64) -> Self {
        let max_tokens = f64::from(max_requests.max(1));
        Self {
            max_tokens,
            refill_rate: max_tokens / per_seconds.max(f64::EPSILON),
            backoff_min,
            backoff_max,
            state: Mutex::new(LimiterState {
                tokens: max_tokens,
                current_backoff: backoff_min,
                last_refill: Instant::now(),
            }),
        }
    }

    fn take(&self) -> Duration {
        let mut s = self.state.lock();
        let now = Instant::now();
        let elapsed = now.duration_since(s.last_refill).as_secs_f64();
        s.tokens = (s.tokens + elapsed * self.refill_rate).min(self.max_tokens);
        s.last_refill = now;
        if s.tokens < 1.0 {
            let wait = (1.0 - s.tokens) / self.refill_rate;
            s.tokens = 0.0;
            Duration::from_secs_f64(wait)
        } else {
            s.tokens -= 1.0;
            Duration::ZERO
        }
    }

    /// Wait until a request is allowed.
    pub async fn acquire(&self) {
        let wait = self.take();
        if !wait.is_zero() {
            tokio::time::sleep(wait).await;
        }
    }

    /// Double the backoff (capped) and wait it out.
    pub async fn report_error(&self) {
        let wait = {
            let mut s = self.state.lock();
            s.current_backoff = (s.current_backoff * 2.0).min(self.backoff_max);
            s.current_backoff
        };
        if wait > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
    }

    pub fn report_success(&self) {
        self.state.lock().current_backoff = self.backoff_min;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_parsing() {
        assert_eq!(host_of("https://Edge1.MMCDN.com:443/a/b?x=1"), "edge1.mmcdn.com");
        assert_eq!(host_of("http://user:pw@host.example/p"), "host.example");
        assert!(host_ends_with("edge1.mmcdn.com", "mmcdn.com"));
        assert!(host_ends_with("mmcdn.com", "mmcdn.com"));
        assert!(!host_ends_with("notmmcdn.com", "mmcdn.com"));
    }

    #[test]
    fn site_headers_added_once() {
        let mut h = vec![("referer".to_string(), "https://x/".to_string())];
        add_site_headers("https://edge5-fra.live.mmcdn.com/v1/edge/streams/a/llhls.m3u8", &mut h);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].1, "https://x/");
        assert_eq!(h[1], ("Origin".to_string(), "https://chaturbate.com".to_string()));
        let mut none = Vec::new();
        add_site_headers("https://example.com/", &mut none);
        assert!(none.is_empty());
    }

    #[test]
    fn url_encoding_matches_curl() {
        assert_eq!(url_encode("a b/c~d_e-f.g"), "a%20b%2Fc~d_e-f.g");
        assert_eq!(url_encode("{\"slug\":\"x\"}"), "%7B%22slug%22%3A%22x%22%7D");
    }

    #[test]
    fn proxy_uri_scheme() {
        assert_eq!(proxy_uri("1.2.3.4:1080", ProxyType::Socks5h), "socks5h://1.2.3.4:1080");
        assert_eq!(proxy_uri("socks4://h:1", ProxyType::Http), "socks4://h:1");
        assert_eq!(proxy_uri("u:p@h:8080", ProxyType::None), "http://u:p@h:8080");
    }

    #[test]
    fn cookie_jar_round_trip() {
        let mut jar = CookieJar::default();
        jar.store(
            "https://www.manyvids.com/x",
            "CloudFront-Policy=abc_; Domain=.manyvids.com; Path=/; Secure",
        );
        jar.store("https://www.manyvids.com/x", "sess=1; Path=/live");
        assert_eq!(jar.header_for("https://live.manyvids.com/a"), "CloudFront-Policy=abc_");
        assert_eq!(
            jar.header_for("https://www.manyvids.com/live/a"),
            "CloudFront-Policy=abc_; sess=1"
        );
        jar.store("https://www.manyvids.com/x", "sess=; Path=/live; Max-Age=0");
        assert_eq!(jar.header_for("https://www.manyvids.com/live/a"), "CloudFront-Policy=abc_");
        assert_eq!(jar.all_for_domain("manyvids.com").len(), 1);
    }

    #[tokio::test]
    async fn aborted_client_fails_fast() {
        let c = HttpClient::new();
        c.abort();
        let r = c.get("https://example.invalid/", 5).await;
        assert!(r.is_connection_error());
        assert_eq!(r.error, "Aborted (stopping)");
        c.reset_abort();
        assert!(!c.is_aborted());
    }

    #[test]
    fn retry_after_values() {
        use chrono::TimeZone;
        let now = chrono::Utc.with_ymd_and_hms(2026, 12, 13, 19, 0, 0).unwrap();
        assert_eq!(parse_retry_after("120", now), Some(Duration::from_secs(120)));
        assert_eq!(parse_retry_after(" 0 ", now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("86400", now), Some(Duration::from_secs(3600)));
        assert_eq!(
            parse_retry_after("Sun, 13 Dec 2026 19:05:00 GMT", now),
            Some(Duration::from_secs(300))
        );
        assert_eq!(parse_retry_after("Sun, 13 Dec 2026 18:00:00 GMT", now), Some(Duration::ZERO));
        assert_eq!(parse_retry_after("Mon, 14 Dec 2026 19:00:00 GMT", now), Some(Duration::from_secs(3600)));
        assert_eq!(parse_retry_after("soon", now), None);

        let http = HttpClient::new();
        assert_eq!(http.take_retry_after(), None);
        *http.inner.retry_after.lock() = Some(Duration::from_secs(5));
        assert_eq!(http.clone().take_retry_after(), Some(Duration::from_secs(5)));
        assert_eq!(http.take_retry_after(), None);
    }

    #[tokio::test]
    async fn rate_limiter_waits_when_empty() {
        let rl = RateLimiter::new(2, 0.5);
        let t0 = std::time::Instant::now();
        rl.acquire().await;
        rl.acquire().await;
        assert!(t0.elapsed() < Duration::from_millis(100));
        rl.acquire().await;
        assert!(t0.elapsed() >= Duration::from_millis(150));
    }
}
