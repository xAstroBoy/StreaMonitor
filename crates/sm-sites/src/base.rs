//! Shared plugin plumbing: per-model state, the HTTP client, resolution
//! selection (site-facing parts of src/core/site_plugin.cpp) and the
//! adapter that turns a [`Site`] into an `sm_core::site::SitePlugin`.

use async_trait::async_trait;
use parking_lot::Mutex;
use sm_core::config::{AppConfig, ResolutionSelect};
use sm_core::site::{
    SegmentFetcher, SiteContext, SiteDiagnostics, SiteInfo, SitePlugin, SiteTimings, StreamSource,
};
use sm_core::{Gender, Status};
use sm_net::{m3u8, HttpClient, ProxyPool};

/// What every site implements. [`Plugin`] adapts it to `SitePlugin`.
#[async_trait]
pub trait Site: Send + Sync + 'static {
    fn base(&self) -> &SiteBase;

    async fn check_status(&self) -> Status;
    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource>;
    fn website_url(&self) -> String;

    fn preview_url(&self) -> String {
        String::new()
    }
    fn api_mobile_hint(&self) -> bool {
        false
    }
    fn supports_bulk_update(&self) -> bool {
        false
    }
    fn rewrite_playlist(&self, body: &str) -> String {
        body.to_string()
    }

    /// Generic: redo the site's normal lookup and return the master it
    /// produced. Only a remote URL is useful here.
    async fn fresh_master_url(&self, sel: &ResolutionSelect) -> Option<String> {
        let b = self.base();
        if b.stop_requested() {
            return None;
        }
        let _api = b.api_lock.lock().await;
        if !self.check_status().await.is_recordable() {
            return None;
        }
        let source = self.get_stream(sel).await?;
        source.master_url.filter(|u| u.starts_with("http"))
    }

    /// Fresh stream with its own auth token. Keeps the stored master URL,
    /// which the running recording may still be using.
    async fn fresh_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let b = self.base();
        let _api = b.api_lock.lock().await;
        let status = self.check_status().await;
        if !status.is_recordable() {
            log_warn!(b, "fresh_stream: model not recordable ({})", status.as_str());
            return None;
        }
        let saved_master = b.master_url();
        let source = self.get_stream(sel).await;
        if !saved_master.is_empty() {
            b.set_master_url(&saved_master);
        }
        source
    }
}

#[derive(Default)]
struct BaseState {
    username: String,
    gender: Gender,
    country: String,
    room_id: String,
    diag: SiteDiagnostics,
    master_url: String,
    master_portrait: bool,
    recording_size: (u32, u32),
    use_proxy: bool,
    proxy_url: String,
}

/// State and helpers shared by all site plugins.
pub struct SiteBase {
    info: SiteInfo,
    timings: SiteTimings,
    ctx: SiteContext,
    http: HttpClient,
    state: Mutex<BaseState>,
    proxy_pool: ProxyPool,
    /// Serialises site-API calls (status checks and stream lookups from
    /// the bot loop and from recorder tasks).
    pub(crate) api_lock: tokio::sync::Mutex<()>,
}

impl SiteBase {
    pub fn new(info: SiteInfo, timings: SiteTimings, username: &str, ctx: &SiteContext) -> Self {
        let http = {
            let cfg = ctx.config.read();
            let http = HttpClient::from_config(&cfg);
            let (cookies, headers) = user_overrides(&cfg, &info);
            http.set_user_overrides(&cookies, &headers);
            http
        };
        Self {
            info,
            timings,
            ctx: ctx.clone(),
            http,
            state: Mutex::new(BaseState { username: username.to_string(), ..Default::default() }),
            proxy_pool: ProxyPool::new(),
            api_lock: tokio::sync::Mutex::new(()),
        }
    }

    pub fn info(&self) -> SiteInfo {
        self.info
    }
    pub fn timings(&self) -> SiteTimings {
        self.timings
    }
    pub fn http(&self) -> &HttpClient {
        &self.http
    }
    pub fn context(&self) -> &SiteContext {
        &self.ctx
    }
    /// Snapshot of the application settings.
    pub fn config(&self) -> AppConfig {
        self.ctx.config.get()
    }

    /// "username [SLUG]", the log prefix.
    pub fn tag(&self) -> String {
        format!("{} [{}]", self.state.lock().username, self.info.slug)
    }

    /// True while the bot is being stopped; long retry loops bail out.
    pub fn stop_requested(&self) -> bool {
        self.http.is_aborted()
    }

    /// Re-read user agent, timeout, TLS verification and the user's
    /// cookies / extra headers for this site from the settings.
    pub fn refresh_config(&self) {
        let cfg = self.ctx.config.read();
        self.http.apply_config(&cfg);
        let (cookies, headers) = user_overrides(&cfg, &self.info);
        self.http.set_user_overrides(&cookies, &headers);
    }

    /// The user's cookies and extra headers for this site (per-site
    /// settings), as request headers.
    pub fn user_headers(&self) -> Vec<(String, String)> {
        let (cookies, mut headers) = user_overrides(&self.ctx.config.read(), &self.info);
        if !cookies.is_empty() {
            headers.push(("Cookie".to_string(), cookies));
        }
        headers
    }

    /// Add the user's headers to a source's request headers, so a
    /// recorder that fetches with its own client sends them too. Headers
    /// the site set itself win.
    pub fn with_user_headers(&self, mut source: StreamSource) -> StreamSource {
        for (name, value) in self.user_headers() {
            if !source.headers.iter().any(|(k, _)| k.eq_ignore_ascii_case(&name)) {
                source.headers.push((name, value));
            }
        }
        source
    }

    // ── Identity / details ──────────────────────────────────────────
    pub fn username(&self) -> String {
        self.state.lock().username.clone()
    }

    /// Redirect / canonical-case updates. Empty or unchanged names are
    /// ignored.
    pub fn set_username(&self, new_username: &str) {
        if new_username.is_empty() {
            return;
        }
        let old = {
            let mut s = self.state.lock();
            if s.username == new_username {
                return;
            }
            std::mem::replace(&mut s.username, new_username.to_string())
        };
        tracing::info!("[{} [{}]] Username updated: {} -> {}", old, self.info.slug, old, new_username);
    }

    pub fn gender(&self) -> Gender {
        self.state.lock().gender
    }
    pub fn set_gender(&self, g: Gender) {
        self.state.lock().gender = g;
    }
    pub fn country(&self) -> String {
        self.state.lock().country.clone()
    }
    pub fn set_country(&self, c: &str) {
        self.state.lock().country = c.to_string();
    }
    pub fn room_id(&self) -> String {
        self.state.lock().room_id.clone()
    }
    pub fn set_room_id(&self, id: &str) {
        self.state.lock().room_id = id.to_string();
    }

    // ── Diagnostics ─────────────────────────────────────────────────
    pub fn set_last_error(&self, err: impl Into<String>, http_code: u16) {
        let mut s = self.state.lock();
        s.diag.last_error = err.into();
        s.diag.last_http_code = http_code;
    }
    pub fn set_last_api_response(&self, body: impl Into<String>) {
        self.state.lock().diag.last_api_response = body.into();
    }
    pub fn diagnostics(&self) -> SiteDiagnostics {
        self.state.lock().diag.clone()
    }

    // ── Master playlist bookkeeping ─────────────────────────────────
    /// Master playlist URL of the last stream lookup.
    pub fn master_url(&self) -> String {
        self.state.lock().master_url.clone()
    }
    pub fn set_master_url(&self, url: &str) {
        self.state.lock().master_url = url.to_string();
    }
    /// The last parsed master had a portrait variant (phone broadcast).
    pub fn last_master_portrait(&self) -> bool {
        self.state.lock().master_portrait
    }
    pub fn set_master_portrait(&self, v: bool) {
        self.state.lock().master_portrait = v;
    }
    /// Size of the variant selected last.
    pub fn recording_resolution(&self) -> (u32, u32) {
        self.state.lock().recording_size
    }
    pub fn set_recording_resolution(&self, width: u32, height: u32) {
        self.state.lock().recording_size = (width, height);
    }

    // ── Proxy ───────────────────────────────────────────────────────
    /// Take the next proxy from the configured pool when the model uses
    /// proxies and they are enabled; go direct otherwise.
    pub fn set_use_proxy(&self, use_proxy: bool) {
        let cfg = self.ctx.config.read();
        let mut chosen = None;
        if use_proxy && cfg.proxy_enabled && !cfg.proxies.is_empty() {
            self.proxy_pool.configure(&cfg);
            chosen = self.proxy_pool.get_next();
        }
        drop(cfg);
        let mut s = self.state.lock();
        s.use_proxy = use_proxy;
        match chosen {
            Some(proxy) => {
                self.http.set_proxy_entry(&proxy);
                s.proxy_url = sm_net::proxy_uri(&proxy.url, proxy.proxy_type);
            }
            None => {
                self.http.clear_proxy();
                s.proxy_url.clear();
            }
        }
    }
    pub fn use_proxy(&self) -> bool {
        self.state.lock().use_proxy
    }
    pub fn proxy_url(&self) -> Option<String> {
        let s = self.state.lock();
        (!s.proxy_url.is_empty()).then(|| s.proxy_url.clone())
    }
    pub fn proxy_pool(&self) -> &ProxyPool {
        &self.proxy_pool
    }

    // ── Resolution selection ────────────────────────────────────────

    /// A source that plays `url` as it is (single-variant sites).
    pub fn direct_source(&self, url: &str, width: u32, height: u32) -> StreamSource {
        StreamSource {
            master_url: Some(url.to_string()),
            media_url: url.to_string(),
            width,
            height,
            portrait: m3u8::is_portrait(width, height),
            ..Default::default()
        }
    }

    /// Fetch a master playlist and pick the variant the settings ask for
    /// (port of Python `getWantedResolutionPlaylist`: the short side is
    /// compared with the wanted height, so portrait streams work).
    ///
    /// When the fetch fails, the URL is a media playlist, or nothing
    /// matches, the URL itself is returned as the media playlist. Split
    /// audio/video masters (Chaturbate LL-HLS) return the matching audio
    /// playlist in `audio_url`.
    pub async fn select_resolution(&self, master_url: &str, sel: &ResolutionSelect) -> StreamSource {
        self.set_master_url(master_url);
        let mut source = StreamSource {
            master_url: Some(master_url.to_string()),
            media_url: master_url.to_string(),
            ..Default::default()
        };

        let resp = self.http.get(master_url, 15).await;
        if !resp.ok() {
            log_warn!(self, "Failed to fetch master playlist: HTTP {}", resp.status);
            return source;
        }
        let body = resp.text();
        if !m3u8::is_master_playlist(&body) {
            return source;
        }
        let master = m3u8::parse_master(&body, master_url);
        if master.variants.is_empty() {
            log_warn!(self, "No variants found in master playlist");
            return source;
        }

        let any_portrait = master.variants.iter().any(|v| m3u8::is_portrait(v.width, v.height));
        self.set_master_portrait(any_portrait);
        source.portrait = any_portrait;

        for v in &master.variants {
            let audio = if v.audio_group_id.is_empty() {
                String::new()
            } else {
                format!(" audio={}", v.audio_group_id)
            };
            log_debug!(self, "  Variant: {}x{} @ {} bps{}", v.width, v.height, v.bandwidth, audio);
        }
        if master.has_split_audio() {
            log_info!(
                self,
                "Detected split audio/video playlist ({} audio renditions)",
                master.audio_renditions.len()
            );
        }

        let sizes: Vec<(u32, u32)> = master.variants.iter().map(|v| (v.width, v.height)).collect();
        let Some(idx) = m3u8::select_by_short_side(&sizes, sel.wanted_height, sel.pref) else {
            log_error!(self, "Couldn't select a resolution");
            return source;
        };
        let selected = &master.variants[idx];
        log_info!(self, "Selected quality: {}x{}", selected.width, selected.height);
        self.set_recording_resolution(selected.width, selected.height);

        source.media_url = m3u8::resolve_url(master_url, &selected.url);
        source.width = selected.width;
        source.height = selected.height;

        if master.has_split_audio() && !selected.audio_group_id.is_empty() {
            match master.audio_for(selected) {
                Some(audio) => {
                    let audio_url = m3u8::resolve_url(master_url, &audio.uri);
                    log_info!(self, "Split audio/video detected — recording both playlists");
                    log_debug!(self, "  video: {}", source.media_url);
                    log_debug!(self, "  audio: {}", audio_url);
                    source.audio_url = Some(audio_url);
                }
                None => log_warn!(
                    self,
                    "Split audio group '{}' not found, using video-only",
                    selected.audio_group_id
                ),
            }
        }
        source
    }
}

/// `(cookies, extra headers)` the settings hold for a site. The options
/// map is keyed by slug; the site name is accepted too.
fn user_overrides(cfg: &AppConfig, info: &SiteInfo) -> (String, Vec<(String, String)>) {
    let Some(opts) = cfg.site_options.get(info.slug).or_else(|| cfg.site_options.get(info.name)) else {
        return (String::new(), Vec::new());
    };
    let headers = opts
        .extra_headers
        .iter()
        .filter(|(k, v)| !k.trim().is_empty() && !v.is_empty())
        .map(|(k, v)| (k.trim().to_string(), v.clone()))
        .collect();
    (opts.cookies.trim().to_string(), headers)
}

/// Adapter from a [`Site`] to the cross-crate plugin trait.
pub struct Plugin<S: Site>(pub S);

impl<S: Site> Plugin<S> {
    pub fn boxed(site: S) -> Box<dyn SitePlugin> {
        Box::new(Self(site))
    }
}

#[async_trait]
impl<S: Site> SitePlugin for Plugin<S> {
    fn info(&self) -> SiteInfo {
        self.0.base().info()
    }
    fn username(&self) -> String {
        self.0.base().username()
    }
    fn set_username(&self, name: &str) {
        self.0.base().set_username(name);
    }

    async fn check_status(&self) -> Status {
        let b = self.0.base();
        b.refresh_config();
        let _api = b.api_lock.lock().await;
        // Only a Retry-After from this check may be reported
        b.http().take_retry_after();
        self.0.check_status().await
    }

    async fn get_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let b = self.0.base();
        let _api = b.api_lock.lock().await;
        let source = self.0.get_stream(sel).await.filter(|s| !s.media_url.is_empty())?;
        Some(b.with_user_headers(source))
    }

    fn website_url(&self) -> String {
        self.0.website_url()
    }
    fn preview_url(&self) -> String {
        self.0.preview_url()
    }
    fn gender(&self) -> Gender {
        self.0.base().gender()
    }
    fn country(&self) -> String {
        self.0.base().country()
    }
    fn room_id(&self) -> String {
        self.0.base().room_id()
    }
    fn api_mobile_hint(&self) -> bool {
        self.0.api_mobile_hint()
    }
    fn diagnostics(&self) -> SiteDiagnostics {
        self.0.base().diagnostics()
    }
    fn rewrite_playlist(&self, body: &str) -> String {
        self.0.rewrite_playlist(body)
    }
    fn abort(&self) {
        self.0.base().http().abort();
    }
    fn reset_abort(&self) {
        self.0.base().http().reset_abort();
    }
    fn timings(&self) -> SiteTimings {
        self.0.base().timings()
    }
    fn set_use_proxy(&self, use_proxy: bool) {
        self.0.base().set_use_proxy(use_proxy);
    }
    fn proxy_url(&self) -> Option<String> {
        self.0.base().proxy_url()
    }
    fn supports_bulk_update(&self) -> bool {
        self.0.supports_bulk_update()
    }
    async fn fresh_master_url(&self, sel: &ResolutionSelect) -> Option<String> {
        self.0.fresh_master_url(sel).await
    }
    async fn fresh_stream(&self, sel: &ResolutionSelect) -> Option<StreamSource> {
        let source = self.0.fresh_stream(sel).await.filter(|s| !s.media_url.is_empty())?;
        Some(self.0.base().with_user_headers(source))
    }
    fn retry_after(&self) -> Option<std::time::Duration> {
        self.0.base().http().take_retry_after()
    }
    fn fetcher(&self) -> Option<std::sync::Arc<dyn SegmentFetcher>> {
        // A clone shares settings, proxy, cookie jar and abort flag.
        Some(std::sync::Arc::new(self.0.base().http().clone()))
    }
}

/// `SiteInfo` with the common defaults.
pub const fn site_info(name: &'static str, slug: &'static str, color: u32) -> SiteInfo {
    SiteInfo {
        name,
        slug,
        color,
        allow_ffmpeg_network_fetch: true,
        prefer_external_recorder: false,
        master_url_is_single_use: false,
        is_vr: false,
    }
}

/// JSON access with nlohmann `value()` semantics, which the site ports
/// rely on: a missing key gives the default, a key of the wrong type (or
/// a lookup on a non-object) is an error the caller reports as a parse
/// failure.
pub mod jx {
    use serde_json::Value;

    #[derive(Debug, Clone, thiserror::Error)]
    #[error("{0}")]
    pub struct JsonError(pub String);

    pub type JResult<T> = Result<T, JsonError>;

    pub fn parse(body: &[u8]) -> JResult<Value> {
        serde_json::from_slice(body).map_err(|e| JsonError(e.to_string()))
    }

    fn type_name(v: &Value) -> &'static str {
        match v {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Number(_) => "number",
            Value::String(_) => "string",
            Value::Array(_) => "array",
            Value::Object(_) => "object",
        }
    }

    fn field<'a>(j: &'a Value, key: &str) -> JResult<Option<&'a Value>> {
        match j {
            Value::Object(map) => Ok(map.get(key)),
            other => Err(JsonError(format!(
                "cannot read '{key}' from a JSON {}",
                type_name(other)
            ))),
        }
    }

    fn mismatch(key: &str, want: &str, got: &Value) -> JsonError {
        JsonError(format!("'{key}' must be {want}, but is {}", type_name(got)))
    }

    pub fn str_or(j: &Value, key: &str, default: &str) -> JResult<String> {
        match field(j, key)? {
            None => Ok(default.to_string()),
            Some(Value::String(s)) => Ok(s.clone()),
            Some(other) => Err(mismatch(key, "string", other)),
        }
    }

    pub fn bool_or(j: &Value, key: &str, default: bool) -> JResult<bool> {
        match field(j, key)? {
            None => Ok(default),
            Some(Value::Bool(b)) => Ok(*b),
            Some(other) => Err(mismatch(key, "boolean", other)),
        }
    }

    /// Any number (floats truncate) or boolean.
    pub fn int_or(j: &Value, key: &str, default: i64) -> JResult<i64> {
        match field(j, key)? {
            None => Ok(default),
            Some(v) => as_int(v).ok_or_else(|| mismatch(key, "number", v)),
        }
    }

    pub fn as_int(v: &Value) -> Option<i64> {
        match v {
            Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
            Value::Bool(b) => Some(i64::from(*b)),
            _ => None,
        }
    }

    /// Number, or a string holding one (APIs that flip between both).
    pub fn int_lenient(v: &Value) -> Option<i64> {
        match v {
            Value::String(s) => leading_int(s),
            other => as_int(other),
        }
    }

    /// Leading integer of a string, like `std::stoll`.
    pub fn leading_int(s: &str) -> Option<i64> {
        let s = s.trim_start();
        let end = s
            .char_indices()
            .find(|(i, c)| !(c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+'))))
            .map(|(i, _)| i)
            .unwrap_or(s.len());
        s[..end].parse().ok()
    }

    /// The value at `key`, whatever its type; an empty object when absent.
    pub fn obj(j: &Value, key: &str) -> JResult<Value> {
        Ok(field(j, key)?.cloned().unwrap_or_else(|| Value::Object(Default::default())))
    }

    /// `key` present on an object (false for non-objects).
    pub fn contains(j: &Value, key: &str) -> bool {
        j.as_object().is_some_and(|m| m.contains_key(key))
    }

    /// An object member that is itself an object, else an empty object.
    pub fn safe_object<'a>(j: &'a Value, key: &str) -> &'a Value {
        static EMPTY: once_cell::sync::Lazy<Value> =
            once_cell::sync::Lazy::new(|| Value::Object(Default::default()));
        match j.get(key) {
            Some(v) if v.is_object() => v,
            _ => &EMPTY,
        }
    }

    /// nlohmann `empty()`: null, or an empty array/object.
    pub fn is_empty(j: &Value) -> bool {
        match j {
            Value::Null => true,
            Value::Array(a) => a.is_empty(),
            Value::Object(o) => o.is_empty(),
            _ => false,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn value_semantics() {
            let j = json!({"s": "x", "n": 3, "f": 2.9, "b": true, "z": null, "o": {"k": 1}});
            assert_eq!(str_or(&j, "s", "d").unwrap(), "x");
            assert_eq!(str_or(&j, "missing", "d").unwrap(), "d");
            assert!(str_or(&j, "z", "d").is_err());
            assert!(str_or(&j, "n", "d").is_err());
            assert!(str_or(&json!([1]), "s", "d").is_err());
            assert!(bool_or(&j, "b", false).unwrap());
            assert!(bool_or(&j, "n", false).is_err());
            assert_eq!(int_or(&j, "n", 0).unwrap(), 3);
            assert_eq!(int_or(&j, "f", 0).unwrap(), 2);
            assert_eq!(int_or(&j, "b", 0).unwrap(), 1);
            assert!(int_or(&j, "s", 0).is_err());
            assert_eq!(obj(&j, "o").unwrap(), json!({"k": 1}));
            assert_eq!(obj(&j, "missing").unwrap(), json!({}));
            assert!(obj(&j, "z").unwrap().is_null());
            assert!(obj(&Value::Null, "x").is_err());
            assert_eq!(int_lenient(&json!("12abc")), Some(12));
            assert_eq!(int_lenient(&json!("abc")), None);
            assert!(safe_object(&j, "s").as_object().unwrap().is_empty());
            assert!(is_empty(&json!({})) && is_empty(&Value::Null) && !is_empty(&json!(0)));
        }
    }
}
