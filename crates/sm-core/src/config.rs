//! Application settings (port of src/config/config.{h,cpp}).
//!
//! JSON keys are snake_case and must stay compatible with the files the
//! C++ build wrote. Unknown keys are ignored and missing keys get defaults.
//!
//! Two serialisations exist on purpose:
//! * the serde derives on [`AppConfig`] (used by API layers), and
//! * [`AppConfig::to_file_json`] / [`AppConfig::apply_file_json`], the exact
//!   `app_config.json` shape of the C++ build (snake_case `encoding` keys,
//!   legacy `proxy_url`, clamping). Persistence always goes through the
//!   second pair; the same holds for [`model_to_json`] / [`model_from_json`]
//!   and `config.json`.

use crate::{
    ContainerFormat, EncoderType, EncodingConfig, Gender, ModelConfig, ResolutionPref, Status,
    VrConfig, VrProjection, VrStereoMode,
};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyType {
    #[default]
    None,
    Http,
    Https,
    Socks4,
    Socks4a,
    Socks5,
    Socks5h,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyEntry {
    pub url: String,
    #[serde(rename = "type")]
    pub proxy_type: ProxyType,
    pub rolling: bool,
    pub enabled: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
}
impl Default for ProxyEntry {
    fn default() -> Self {
        Self { url: String::new(), proxy_type: ProxyType::Http, rolling: false, enabled: true, name: String::new() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SiteOptions {
    pub enabled: bool,
    pub quality: i32,
    /// Cookie header value from the user's own browser session
    /// (`name=value; name2=value2`), sent with every request to the site.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub cookies: String,
    /// Extra request headers for the site, by header name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_headers: BTreeMap<String, String>,
}
impl Default for SiteOptions {
    fn default() -> Self {
        Self { enabled: true, quality: 0, cookies: String::new(), extra_headers: BTreeMap::new() }
    }
}
impl SiteOptions {
    /// JSON form used in the config file: `cookies` and `extra_headers`
    /// are written only when set.
    fn to_json(&self) -> Value {
        let mut j = json!({"enabled": self.enabled, "quality": self.quality});
        if !self.cookies.is_empty() {
            j["cookies"] = json!(self.cookies);
        }
        if !self.extra_headers.is_empty() {
            j["extra_headers"] = json!(self.extra_headers);
        }
        j
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
/// Stall detection and restart tuning of the recorder. Keys of older
/// clients that no longer mean anything are ignored when read.
pub struct RecorderTuning {
    /// The muxer may stall this long x6 (slow disk) before it is restarted.
    pub rw_timeout_sec: i32,
    pub max_restarts: i32,
    /// Time to finish a file.
    pub graceful_quit_timeout_sec: i32,
    pub startup_grace_sec: i32,
    pub suspect_stall_sec: i32,
    pub stall_same_time_sec: i32,
    pub speed_low_threshold: f32,
    pub speed_low_sustain_sec: i32,
}
impl Default for RecorderTuning {
    fn default() -> Self {
        Self {
            rw_timeout_sec: 5,
            max_restarts: 15,
            graceful_quit_timeout_sec: 6,
            startup_grace_sec: 10,
            suspect_stall_sec: 25,
            stall_same_time_sec: 20,
            speed_low_threshold: 0.80,
            speed_low_sustain_sec: 25,
        }
    }
}

pub const DEFAULT_RESUME_GRACE_SEC: u32 = 120;
pub const DEFAULT_STARTUP_STAGGER_MS: u32 = 100;

/// Event names for [`NotifyHook::events`].
pub const NOTIFY_EVENTS: [&str; 5] = ["online", "record_start", "record_end", "private", "error"];

/// One notification target: a webhook, a command, or both.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NotifyHook {
    pub enabled: bool,
    /// Receives a POST with the JSON body
    /// `{event, site, username, status, file, ts}`. Placeholders `{event}`,
    /// `{site}`, `{username}`, `{status}`, `{file}` in the URL are replaced
    /// (percent-encoded), e.g. for a Telegram `sendMessage` link.
    pub url: String,
    /// Program to run, with the same placeholders. Run without a shell.
    pub command: String,
    /// Events this hook wants (see [`NOTIFY_EVENTS`]); empty = all.
    pub events: Vec<String>,
}

impl Default for NotifyHook {
    fn default() -> Self {
        Self { enabled: true, url: String::new(), command: String::new(), events: Vec::new() }
    }
}

impl NotifyHook {
    pub fn wants(&self, event: &str) -> bool {
        self.enabled
            && (!self.url.is_empty() || !self.command.is_empty())
            && (self.events.is_empty() || self.events.iter().any(|e| e.eq_ignore_ascii_case(event)))
    }
}

/// A browser extension that was answered "Always allow" in the approval
/// popup: it gets a web session without a password from then on.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ExtensionClient {
    /// `chrome-extension://<id>` and the like, as sent by the browser.
    pub origin: String,
    /// Random id the extension made once and keeps; works like a key.
    pub client_id: String,
    /// What the extension calls itself (shown in the settings).
    pub name: String,
    /// Address it was approved from.
    pub peer: String,
    /// Unix seconds of the approval.
    pub added: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(skip)]
    pub config_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub n_m3u8dl_path: PathBuf,

    pub container: ContainerFormat,
    /// Wanted video height (99999 = best).
    pub resolution: u32,
    pub resolution_pref: ResolutionPref,
    pub segment_time: i32,
    pub filename_format: String,
    pub folder_format: String,
    /// 0 continuous, 1 chunk by size, 2 chunk by duration
    pub recording_mode: i32,
    pub chunk_size_mb: i32,
    pub chunk_duration_min: i32,
    /// How long the recorder rides out an interruption (stream gone,
    /// private, network errors) before it closes the file. Within this
    /// window a show continues in the same file.
    pub resume_grace_sec: u32,
    /// Separate mobile recording: when the stream switches between
    /// portrait and landscape, close the file and continue in a new one in
    /// the other folder. Off: the show stays in one file, which is moved
    /// to the matching folder when it is finished.
    pub split_on_orientation_change: bool,

    /// Smallest gap between two status requests to one site, in ms, by
    /// site slug (0 or absent = no pacing). Saved inside `site_options`.
    pub site_min_request_interval_ms: BTreeMap<String, u32>,
    /// Gap between the first status checks of the models of one site when
    /// monitoring starts, in ms (0 = all at once).
    pub startup_stagger_ms: u32,
    /// Recordings allowed at the same time (0 = unlimited).
    pub max_concurrent_recordings: u32,
    /// Webhooks / commands called on events.
    pub notifications: Vec<NotifyHook>,
    /// Finished recordings are moved here, into a folder per model (empty
    /// = leave them in the downloads folder).
    pub completed_dir: PathBuf,
    /// Program run for every finished recording. Placeholders: `{file}`,
    /// `{site}`, `{username}`, `{dir}`. Run without a shell, one at a time.
    pub post_process_command: String,
    /// Folder for `streamonitor.log` (empty = the config folder).
    pub log_dir: PathBuf,

    pub user_agent: String,
    pub verify_ssl: bool,
    pub http_timeout_sec: i32,

    pub proxy_enabled: bool,
    pub proxies: Vec<ProxyEntry>,
    pub proxy_max_failures: i32,
    pub proxy_disable_sec: i32,
    pub proxy_auto_disable: bool,
    pub vpn_enabled: bool,

    pub web_enabled: bool,
    pub web_host: String,
    pub web_port: u16,
    pub web_username: String,
    pub web_password: String,
    /// Extensions allowed to sign in without the password ("Always allow").
    pub web_extension_clients: Vec<ExtensionClient>,
    pub web_static_dir: PathBuf,

    pub min_free_disk_percent: f32,
    pub minimize_to_tray: bool,
    pub auto_start_on_login: bool,
    pub incognito_mode: bool,
    pub debug: bool,
    pub log_level: String,
    pub auto_remove_non_existent: bool,
    pub spy_private_enabled: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stripchat_cookies: String,
    /// Opt-in: URL of a JSON object `{pkey: pdkey}` whose Stripchat
    /// Mouflon keys are merged into the key store at start-up (empty =
    /// never fetched).
    #[serde(skip_serializing_if = "String::is_empty")]
    pub mouflon_keys_url: String,

    pub enable_preview_capture: bool,
    pub thumbnail_enabled: bool,
    pub thumbnail_width: u32,
    pub thumbnail_columns: u32,
    pub thumbnail_rows: u32,
    /// Video decoder for previews and thumbnails: "cpu" (default), "gpu"
    /// (NVIDIA NVDEC), or "auto" (GPU for the open live view when available,
    /// CPU otherwise).
    pub video_decoder: String,

    pub site_options: BTreeMap<String, SiteOptions>,
    pub site_vr_defaults: BTreeMap<String, VrConfig>,
    pub encoding: EncodingConfig,
    /// Not in `app_config.json`; set through the settings editors.
    pub recorder: RecorderTuning,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            config_dir: ".".into(),
            downloads_dir: "downloads".into(),
            n_m3u8dl_path: "N_m3u8DL-RE".into(),
            container: ContainerFormat::Mkv,
            resolution: 99999,
            resolution_pref: ResolutionPref::Closest,
            segment_time: 0,
            filename_format: "{model}_{site}_{datetime}".into(),
            folder_format: "{model} [{site}]".into(),
            recording_mode: 0,
            chunk_size_mb: 500,
            chunk_duration_min: 60,
            resume_grace_sec: DEFAULT_RESUME_GRACE_SEC,
            split_on_orientation_change: false,
            site_min_request_interval_ms: BTreeMap::new(),
            startup_stagger_ms: DEFAULT_STARTUP_STAGGER_MS,
            max_concurrent_recordings: 0,
            notifications: Vec::new(),
            completed_dir: PathBuf::new(),
            post_process_command: String::new(),
            log_dir: PathBuf::new(),
            user_agent: "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into(),
            verify_ssl: true,
            http_timeout_sec: 30,
            proxy_enabled: false,
            proxies: vec![],
            proxy_max_failures: 5,
            proxy_disable_sec: 60,
            proxy_auto_disable: true,
            vpn_enabled: false,
            web_enabled: true,
            web_host: "0.0.0.0".into(),
            web_port: 5000,
            web_username: "admin".into(),
            web_password: "admin".into(),
            web_extension_clients: vec![],
            web_static_dir: "web".into(),
            min_free_disk_percent: 5.0,
            minimize_to_tray: true,
            auto_start_on_login: false,
            incognito_mode: false,
            debug: false,
            log_level: "info".into(),
            auto_remove_non_existent: false,
            spy_private_enabled: false,
            stripchat_cookies: String::new(),
            mouflon_keys_url: String::new(),
            enable_preview_capture: true,
            thumbnail_enabled: true,
            thumbnail_width: 1280,
            thumbnail_columns: 4,
            thumbnail_rows: 4,
            video_decoder: "cpu".into(),
            site_options: BTreeMap::new(),
            site_vr_defaults: BTreeMap::new(),
            encoding: EncodingConfig::default(),
            recorder: RecorderTuning::default(),
        }
    }
}

/// Resolution selection inputs handed to `SitePlugin::get_stream`.
#[derive(Debug, Clone, Copy)]
pub struct ResolutionSelect {
    pub wanted_height: u32,
    pub pref: ResolutionPref,
}

/// Process-wide settings handle. Cheap reads, rare writes.
#[derive(Debug, Default)]
pub struct SharedConfig {
    inner: RwLock<AppConfig>,
}
impl SharedConfig {
    pub fn new(cfg: AppConfig) -> Self {
        Self { inner: RwLock::new(cfg) }
    }
    pub fn get(&self) -> AppConfig {
        self.inner.read().clone()
    }
    pub fn read(&self) -> parking_lot::RwLockReadGuard<'_, AppConfig> {
        self.inner.read()
    }
    pub fn update(&self, f: impl FnOnce(&mut AppConfig)) {
        f(&mut self.inner.write());
    }
}

// ─────────────────────────────────────────────────────────────────
// String forms used by the config files (port of types.cpp helpers)
// ─────────────────────────────────────────────────────────────────

/// Display / config.json label of a status (C++ `statusToString`).
pub fn status_label(s: Status) -> &'static str {
    match s {
        Status::Unknown => "Unknown",
        Status::NotRunning => "Paused",
        Status::Error => "Error",
        Status::ConnectionError => "Connection Error",
        Status::Restricted => "Restricted",
        Status::Online => "Online",
        Status::Public => "Public",
        Status::NotExist => "Not Found",
        Status::Private => "Private",
        Status::Offline => "Offline",
        Status::LongOffline => "Long Offline",
        Status::Deleted => "Deleted",
        Status::RateLimit => "Rate Limited",
        Status::Cloudflare => "Cloudflare",
    }
}

/// Parse a status from config.json. Accepts the Python names (`PUBLIC`,
/// `LONG_OFFLINE`, …) the C++ parser knew and also the labels the C++
/// writer produced (`Public`, `Long Offline`, …), which its own parser
/// mapped to Unknown.
pub fn parse_status_label(s: &str) -> Status {
    let key: String = s
        .chars()
        .filter(|c| !matches!(c, ' ' | '_' | '-'))
        .flat_map(|c| c.to_uppercase())
        .collect();
    match key.as_str() {
        "PUBLIC" => Status::Public,
        "PRIVATE" => Status::Private,
        "OFFLINE" => Status::Offline,
        "ONLINE" => Status::Online,
        "ERROR" => Status::Error,
        "CONNECTIONERROR" => Status::ConnectionError,
        "RATELIMIT" | "RATELIMITED" => Status::RateLimit,
        "NOTEXIST" | "NOTFOUND" => Status::NotExist,
        "DELETED" => Status::Deleted,
        "RESTRICTED" => Status::Restricted,
        "CLOUDFLARE" => Status::Cloudflare,
        "LONGOFFLINE" => Status::LongOffline,
        "PAUSED" | "NOTRUNNING" => Status::NotRunning,
        _ => Status::Unknown,
    }
}

pub fn parse_container(s: &str) -> ContainerFormat {
    match s.to_ascii_lowercase().as_str() {
        "mp4" => ContainerFormat::Mp4,
        "ts" => ContainerFormat::Ts,
        _ => ContainerFormat::Mkv,
    }
}

pub fn container_str(c: ContainerFormat) -> &'static str {
    match c {
        ContainerFormat::Mp4 => "mp4",
        ContainerFormat::Ts => "ts",
        ContainerFormat::Mkv => "mkv",
    }
}

pub fn vr_projection_str(p: VrProjection) -> &'static str {
    match p {
        VrProjection::None => "none",
        VrProjection::Fisheye180 => "fisheye180",
        VrProjection::Equirect360 => "equirect360",
        VrProjection::Equirect180 => "equirect180",
        VrProjection::Cubemap => "cubemap",
        VrProjection::Eac => "eac",
    }
}

pub fn parse_vr_projection(s: &str) -> VrProjection {
    match s.to_ascii_lowercase().as_str() {
        "fisheye180" | "fisheye" | "fish_eye_180" => VrProjection::Fisheye180,
        "equirect360" | "equirectangular" | "equirectangular360" => VrProjection::Equirect360,
        "equirect180" | "equirectangular180" => VrProjection::Equirect180,
        "cubemap" | "cube" => VrProjection::Cubemap,
        "eac" => VrProjection::Eac,
        _ => VrProjection::None,
    }
}

pub fn vr_stereo_str(m: VrStereoMode) -> &'static str {
    match m {
        VrStereoMode::Mono => "mono",
        VrStereoMode::SideBySide => "side_by_side",
        VrStereoMode::TopBottom => "top_bottom",
        VrStereoMode::Custom => "custom",
    }
}

pub fn parse_vr_stereo(s: &str) -> VrStereoMode {
    match s.to_ascii_lowercase().as_str() {
        "sbs" | "side_by_side" | "sidebyside" | "lr" => VrStereoMode::SideBySide,
        "tb" | "top_bottom" | "topbottom" | "ou" => VrStereoMode::TopBottom,
        "custom" => VrStereoMode::Custom,
        _ => VrStereoMode::Mono,
    }
}

pub fn encoder_str(e: EncoderType) -> &'static str {
    match e {
        EncoderType::Copy => "copy",
        EncoderType::X265 => "x265",
        EncoderType::X264 => "x264",
        EncoderType::NvencHevc => "nvenc_hevc",
        EncoderType::NvencH264 => "nvenc_h264",
    }
}

/// Unknown names fall back to x265, as in the C++ build.
pub fn parse_encoder(s: &str) -> EncoderType {
    match s.to_ascii_lowercase().as_str() {
        "copy" | "none" | "stream_copy" => EncoderType::Copy,
        "x265" | "libx265" | "hevc" => EncoderType::X265,
        "x264" | "libx264" | "h264" | "avc" => EncoderType::X264,
        "nvenc_hevc" | "hevc_nvenc" | "cuda_hevc" => EncoderType::NvencHevc,
        "nvenc_h264" | "h264_nvenc" | "cuda_h264" | "nvenc" => EncoderType::NvencH264,
        _ => EncoderType::X265,
    }
}

pub fn proxy_type_str(t: ProxyType) -> &'static str {
    match t {
        ProxyType::Http => "http",
        ProxyType::Https => "https",
        ProxyType::Socks4 => "socks4",
        ProxyType::Socks4a => "socks4a",
        ProxyType::Socks5 => "socks5",
        ProxyType::Socks5h => "socks5h",
        ProxyType::None => "none",
    }
}

pub fn parse_proxy_type(s: &str) -> ProxyType {
    match s {
        "http" => ProxyType::Http,
        "https" => ProxyType::Https,
        "socks4" => ProxyType::Socks4,
        "socks4a" => ProxyType::Socks4a,
        "socks5" => ProxyType::Socks5,
        "socks5h" => ProxyType::Socks5h,
        _ => ProxyType::None,
    }
}

/// Proxy type from the URL scheme; plain HTTP when nothing matches.
pub fn proxy_type_from_url(url: &str) -> ProxyType {
    if url.starts_with("socks5h://") {
        ProxyType::Socks5h
    } else if url.starts_with("socks5://") {
        ProxyType::Socks5
    } else if url.starts_with("socks4a://") {
        ProxyType::Socks4a
    } else if url.starts_with("socks4://") {
        ProxyType::Socks4
    } else if url.starts_with("https://") {
        ProxyType::Https
    } else {
        ProxyType::Http
    }
}

pub fn parse_resolution_pref(s: &str) -> ResolutionPref {
    match s {
        "exact" => ResolutionPref::Exact,
        "exact_or_least_higher" => ResolutionPref::ExactOrLeastHigher,
        "exact_or_highest_lower" => ResolutionPref::ExactOrHighestLower,
        _ => ResolutionPref::Closest,
    }
}

// ─────────────────────────────────────────────────────────────────
// Folder / file name formats
// ─────────────────────────────────────────────────────────────────

/// Output folder name. Tokens: `{model}`, `{site}`.
pub fn build_folder_name(format: &str, username: &str, site_slug: &str) -> String {
    format.replace("{model}", username).replace("{site}", site_slug)
}

/// Expand every filename token except `{n}`:
/// `{model}`, `{site}`, `{datetime}` (YYYYMMDD-HHMMSS), `{date}`
/// (YYYY-MM-DD), `{time}` (HH-MM-SS).
pub fn expand_format_tokens(
    format: &str,
    username: &str,
    site_slug: &str,
    now: chrono::DateTime<chrono::Local>,
) -> String {
    format
        .replace("{model}", username)
        .replace("{site}", site_slug)
        .replace("{datetime}", &now.format("%Y%m%d-%H%M%S").to_string())
        .replace("{date}", &now.format("%Y-%m-%d").to_string())
        .replace("{time}", &now.format("%H-%M-%S").to_string())
}

// ─────────────────────────────────────────────────────────────────
// JSON access helpers
// ─────────────────────────────────────────────────────────────────

fn j_str(j: &Value, key: &str) -> Option<String> {
    j.get(key).and_then(Value::as_str).map(str::to_owned)
}
fn j_bool(j: &Value, key: &str) -> Option<bool> {
    j.get(key).and_then(Value::as_bool)
}
fn j_int(j: &Value, key: &str) -> Option<i64> {
    let v = j.get(key)?;
    v.as_i64().or_else(|| v.as_f64().map(|f| f as i64))
}
fn j_i32(j: &Value, key: &str) -> Option<i32> {
    j_int(j, key).map(|v| v.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
}
fn j_u32(j: &Value, key: &str) -> Option<u32> {
    j_int(j, key).map(|v| v.clamp(0, u32::MAX as i64) as u32)
}

fn vr_to_json(vr: &VrConfig) -> Value {
    let mut o = Map::new();
    o.insert("projection".into(), json!(vr_projection_str(vr.projection)));
    o.insert("stereoMode".into(), json!(vr_stereo_str(vr.stereo_mode)));
    o.insert("fov".into(), json!(vr.fov));
    o.insert("embedMetadata".into(), json!(vr.embed_metadata));
    if !vr.custom_tags.is_empty() {
        o.insert("customTags".into(), json!(vr.custom_tags));
    }
    Value::Object(o)
}

fn vr_from_json(j: &Value) -> VrConfig {
    let mut vr = VrConfig {
        projection: parse_vr_projection(&j_str(j, "projection").unwrap_or_else(|| "none".into())),
        stereo_mode: parse_vr_stereo(&j_str(j, "stereoMode").unwrap_or_else(|| "mono".into())),
        fov: j_i32(j, "fov").unwrap_or(180),
        embed_metadata: j_bool(j, "embedMetadata").unwrap_or(true),
        custom_tags: BTreeMap::new(),
    };
    if let Some(tags) = j.get("customTags").and_then(Value::as_object) {
        for (k, v) in tags {
            if let Some(s) = v.as_str() {
                vr.custom_tags.insert(k.clone(), s.to_owned());
            }
        }
    }
    vr
}

/// Pretty-print with 2-space indent and object keys in byte order, which is
/// what nlohmann's `dump(2)` produced. Sorting is done here so the output
/// does not depend on serde_json's `preserve_order` feature.
pub fn to_cpp_pretty_json(v: &Value) -> String {
    fn sorted(v: &Value) -> Value {
        match v {
            Value::Object(o) => {
                let mut keys: Vec<&String> = o.keys().collect();
                keys.sort();
                let mut out = Map::new();
                for k in keys {
                    out.insert(k.clone(), sorted(&o[k]));
                }
                Value::Object(out)
            }
            Value::Array(a) => Value::Array(a.iter().map(sorted).collect()),
            other => other.clone(),
        }
    }
    serde_json::to_string_pretty(&sorted(v)).unwrap_or_else(|_| "null".into())
}

/// Write `data` to `path` through `path.tmp`, keeping the previous file as
/// `path.bak`. A crash mid-write only damages the `.tmp` file.
fn atomic_write(path: &Path, data: &str, verify_array: bool) -> std::io::Result<()> {
    let with_suffix = |suffix: &str| {
        let mut s = path.as_os_str().to_owned();
        s.push(suffix);
        PathBuf::from(s)
    };
    let tmp = with_suffix(".tmp");
    let bak = with_suffix(".bak");

    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data.as_bytes())?;
        f.flush()?;
    }

    if verify_array {
        let ok = std::fs::read_to_string(&tmp)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .map(|v| v.is_array())
            .unwrap_or(false);
        if !ok {
            let _ = std::fs::remove_file(&tmp);
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "temp config verification failed",
            ));
        }
    }

    if path.exists() {
        if let Err(e) = std::fs::copy(path, &bak) {
            tracing::warn!("Failed to create config backup: {e}");
        }
    }

    if let Err(e) = std::fs::rename(&tmp, path) {
        tracing::error!("Failed to rename temp config: {e}");
        let copied = std::fs::copy(&tmp, path).map(|_| ());
        let _ = std::fs::remove_file(&tmp);
        copied?;
    }
    Ok(())
}

// ─────────────────────────────────────────────────────────────────
// AppConfig: environment and app_config.json
// ─────────────────────────────────────────────────────────────────

fn env_bool(v: Option<String>, default: bool) -> bool {
    match v {
        Some(s) => matches!(s.as_str(), "1" | "true" | "True" | "yes"),
        None => default,
    }
}

/// `std::stoi` semantics: optional sign and leading digits, rest ignored.
fn env_int(v: Option<String>, default: i32) -> i32 {
    let Some(s) = v else { return default };
    let s = s.trim_start();
    let end = s
        .char_indices()
        .take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && matches!(c, '-' | '+')))
        .map(|(i, c)| i + c.len_utf8())
        .last()
        .unwrap_or(0);
    s[..end].parse().unwrap_or(default)
}

fn env_float(v: Option<String>, default: f32) -> f32 {
    v.and_then(|s| s.trim().parse().ok()).unwrap_or(default)
}

impl AppConfig {
    /// Path of the persisted settings file inside `config_dir`.
    pub fn app_config_path(&self) -> PathBuf {
        self.config_dir.join("app_config.json")
    }

    /// Path of the model list inside `config_dir`.
    pub fn models_path(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }

    /// Apply the `STRMNTR_*` environment variables.
    pub fn load_from_env(&mut self) {
        self.load_from_env_with(|k| std::env::var(k).ok());
    }

    /// Same as [`load_from_env`](Self::load_from_env) with an injectable
    /// lookup. Like the C++ build, `container`, `segment_time` and
    /// `resolution_pref` are reset to their defaults when the variable is
    /// not set, so call this before [`load_from_file`](Self::load_from_file).
    pub fn load_from_env_with(&mut self, get: impl Fn(&str) -> Option<String>) {
        if let Some(v) = get("STRMNTR_CONFIG_DIR") {
            self.config_dir = v.into();
        }
        if let Some(v) = get("STRMNTR_DOWNLOAD_DIR") {
            self.downloads_dir = v.into();
        }
        if let Some(v) = get("STRMNTR_LOG_DIR") {
            self.log_dir = v.into();
        }
        self.container = parse_container(&get("STRMNTR_CONTAINER").unwrap_or_else(|| "mkv".into()));
        self.resolution = env_int(get("STRMNTR_RESOLUTION"), self.resolution.min(i32::MAX as u32) as i32).max(0) as u32;
        if let Some(v) = get("STRMNTR_N_M3U8DL_PATH") {
            self.n_m3u8dl_path = v.into();
        }
        if let Some(v) = get("STRMNTR_USER_AGENT") {
            self.user_agent = v;
        }
        self.verify_ssl = env_bool(get("STRMNTR_VERIFY_SSL"), self.verify_ssl);
        if let Some(v) = get("STRMNTR_HOST") {
            self.web_host = v;
        }
        self.web_port = env_int(get("STRMNTR_PORT"), self.web_port as i32).clamp(0, u16::MAX as i32) as u16;
        if let Some(v) = get("STRMNTR_USERNAME") {
            self.web_username = v;
        }
        if let Some(v) = get("STRMNTR_PASSWORD") {
            self.web_password = v;
        }
        self.web_enabled = env_bool(get("STRMNTR_WEB_ENABLED"), self.web_enabled);
        self.min_free_disk_percent = env_float(get("STRMNTR_MIN_FREE_SPACE"), self.min_free_disk_percent);
        self.debug = env_bool(get("STRMNTR_DEBUG"), self.debug);

        // Single proxy from the environment (backward compatibility)
        if let Some(url) = get("STRMNTR_PROXY").filter(|s| !s.is_empty()) {
            self.proxy_enabled = true;
            self.proxies = vec![ProxyEntry {
                proxy_type: proxy_type_from_url(&url),
                url,
                ..ProxyEntry::default()
            }];
        }

        self.segment_time = env_int(get("STRMNTR_SEGMENT_TIME"), 0).max(0);
        self.resolution_pref =
            parse_resolution_pref(&get("STRMNTR_RESOLUTION_PREF").unwrap_or_else(|| "closest".into()));

        if let Some(enc) = get("STRMNTR_ENCODER").filter(|s| !s.is_empty()) {
            self.encoding.encoder = parse_encoder(&enc);
        }
        self.encoding.enable_cuda = env_bool(get("STRMNTR_CUDA"), self.encoding.enable_cuda);
        self.encoding.crf = env_int(get("STRMNTR_CRF"), self.encoding.crf);
        if let Some(v) = get("STRMNTR_PRESET") {
            self.encoding.preset = v;
        }
        self.encoding.copy_audio = env_bool(get("STRMNTR_COPY_AUDIO"), self.encoding.copy_audio);
        self.encoding.audio_bitrate = env_int(get("STRMNTR_AUDIO_BITRATE"), self.encoding.audio_bitrate);
        self.encoding.threads =
            env_int(get("STRMNTR_ENCODER_THREADS"), self.encoding.threads.min(i32::MAX as u32) as i32).max(0) as u32;
    }

    /// Load `app_config.json`. A missing or empty file is not an error and
    /// leaves the settings untouched; so does a file that is not JSON.
    pub fn load_from_file(&mut self, path: &Path) {
        let Ok(meta) = std::fs::metadata(path) else { return };
        if meta.len() == 0 {
            return;
        }
        let parsed = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|s| serde_json::from_str::<Value>(&s).map_err(|e| e.to_string()));
        match parsed {
            Ok(j) => self.apply_file_json(&j),
            Err(e) => tracing::error!("Failed to load app config: {e}"),
        }
    }

    /// Apply the keys present in an `app_config.json` document.
    pub fn apply_file_json(&mut self, j: &Value) {
        if let Some(v) = j_str(j, "downloads_dir") {
            self.downloads_dir = v.into();
        }
        if let Some(v) = j_str(j, "container") {
            self.container = parse_container(&v);
        }
        if let Some(v) = j_u32(j, "resolution") {
            self.resolution = v;
        }
        if let Some(v) = j_str(j, "n_m3u8dl_path") {
            self.n_m3u8dl_path = v.into();
        }
        if let Some(v) = j_str(j, "user_agent") {
            self.user_agent = v;
        }
        if let Some(v) = j_bool(j, "verify_ssl") {
            self.verify_ssl = v;
        }
        if let Some(v) = j_bool(j, "minimize_to_tray") {
            self.minimize_to_tray = v;
        }
        if let Some(v) = j_bool(j, "auto_start_on_login") {
            self.auto_start_on_login = v;
        }
        if let Some(v) = j_bool(j, "incognito_mode") {
            self.incognito_mode = v;
        }
        if let Some(v) = j_bool(j, "debug") {
            self.debug = v;
        }
        if let Some(v) = j_str(j, "log_level") {
            self.log_level = v;
        }
        if let Some(v) = j_bool(j, "auto_remove_non_existent") {
            self.auto_remove_non_existent = v;
        }
        if let Some(v) = j_bool(j, "spy_private_enabled") {
            self.spy_private_enabled = v;
        }
        if let Some(v) = j_str(j, "stripchat_cookies") {
            self.stripchat_cookies = v;
        }
        if let Some(v) = j_str(j, "mouflon_keys_url") {
            self.mouflon_keys_url = v;
        }
        if let Some(v) = j_i32(j, "segment_time") {
            self.segment_time = v;
        }
        if let Some(v) = j_str(j, "filename_format") {
            self.filename_format = v;
        }
        if let Some(v) = j_str(j, "folder_format") {
            self.folder_format = v;
        }
        if let Some(v) = j_i32(j, "recording_mode") {
            self.recording_mode = v.clamp(0, 2);
        }
        if let Some(v) = j_i32(j, "chunk_size_mb") {
            self.chunk_size_mb = v.clamp(50, 10000);
        }
        if let Some(v) = j_i32(j, "chunk_duration_min") {
            self.chunk_duration_min = v.clamp(1, 1440);
        }
        if let Some(v) = j_u32(j, "resume_grace_sec") {
            self.resume_grace_sec = v.min(3600);
        }
        if let Some(v) = j_bool(j, "split_on_orientation_change") {
            self.split_on_orientation_change = v;
        }
        if let Some(v) = j_str(j, "web_host") {
            self.web_host = v;
        }
        if let Some(v) = j_int(j, "web_port") {
            self.web_port = v.clamp(0, u16::MAX as i64) as u16;
        }
        if let Some(v) = j_str(j, "web_username") {
            self.web_username = v;
        }
        if let Some(v) = j_str(j, "web_password") {
            self.web_password = v;
        }
        if let Some(v) = j_bool(j, "web_enabled") {
            self.web_enabled = v;
        }
        if let Some(arr) = j.get("web_extension_clients").and_then(Value::as_array) {
            self.web_extension_clients = arr
                .iter()
                .map(|c| ExtensionClient {
                    origin: j_str(c, "origin").unwrap_or_default(),
                    client_id: j_str(c, "client_id").unwrap_or_default(),
                    name: j_str(c, "name").unwrap_or_default(),
                    peer: j_str(c, "peer").unwrap_or_default(),
                    added: j_int(c, "added").unwrap_or(0),
                })
                .filter(|c| !c.origin.is_empty() && !c.client_id.is_empty())
                .collect();
        }
        if let Some(v) = j_str(j, "web_static_dir") {
            self.web_static_dir = v.into();
        }
        if let Some(v) = j_bool(j, "enable_preview_capture") {
            self.enable_preview_capture = v;
        }
        if let Some(v) = j_bool(j, "thumbnail_enabled") {
            self.thumbnail_enabled = v;
        }
        if let Some(v) = j_u32(j, "thumbnail_width") {
            self.thumbnail_width = v;
        }
        if let Some(v) = j_u32(j, "thumbnail_columns") {
            self.thumbnail_columns = v;
        }
        if let Some(v) = j_str(j, "video_decoder") {
            self.video_decoder = v;
        }
        if let Some(v) = j_u32(j, "thumbnail_rows") {
            self.thumbnail_rows = v;
        }

        // Per-site options
        if let Some(obj) = j.get("site_options").and_then(Value::as_object) {
            for (slug, so) in obj {
                self.site_options.insert(
                    slug.clone(),
                    SiteOptions {
                        enabled: j_bool(so, "enabled").unwrap_or(true),
                        quality: j_i32(so, "quality").unwrap_or(0),
                        cookies: j_str(so, "cookies").unwrap_or_default(),
                        extra_headers: so
                            .get("extra_headers")
                            .and_then(Value::as_object)
                            .map(|h| {
                                h.iter()
                                    .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    },
                );
                match j_u32(so, "min_request_interval_ms") {
                    Some(ms) if ms > 0 => {
                        self.site_min_request_interval_ms.insert(slug.clone(), ms.min(600_000));
                    }
                    _ => {
                        self.site_min_request_interval_ms.remove(slug);
                    }
                }
            }
        }

        // Settings the C++ build does not have
        if let Some(v) = j_u32(j, "startup_stagger_ms") {
            self.startup_stagger_ms = v.min(60_000);
        }
        if let Some(v) = j_u32(j, "max_concurrent_recordings") {
            self.max_concurrent_recordings = v;
        }
        if let Some(v) = j_str(j, "completed_dir") {
            self.completed_dir = v.into();
        }
        if let Some(v) = j_str(j, "post_process_command") {
            self.post_process_command = v;
        }
        if let Some(v) = j_str(j, "log_dir") {
            self.log_dir = v.into();
        }
        if let Some(list) = j.get("notifications").and_then(Value::as_array) {
            self.notifications = list
                .iter()
                .filter(|h| h.is_object())
                .map(|h| NotifyHook {
                    enabled: j_bool(h, "enabled").unwrap_or(true),
                    url: j_str(h, "url").unwrap_or_default(),
                    command: j_str(h, "command").unwrap_or_default(),
                    events: h
                        .get("events")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(|e| e.as_str().map(str::to_owned)).collect())
                        .unwrap_or_default(),
                })
                .filter(|h| !h.url.is_empty() || !h.command.is_empty())
                .collect();
        }

        // Proxy pool: array format, with the legacy single-proxy fallback
        if let Some(v) = j_bool(j, "proxy_enabled") {
            self.proxy_enabled = v;
        }
        if let Some(v) = j_i32(j, "proxy_max_failures") {
            self.proxy_max_failures = v;
        }
        if let Some(v) = j_i32(j, "proxy_disable_sec") {
            self.proxy_disable_sec = v;
        }
        if let Some(v) = j_bool(j, "proxy_auto_disable") {
            self.proxy_auto_disable = v;
        }
        if let Some(v) = j_bool(j, "vpn_enabled") {
            self.vpn_enabled = v;
        }

        self.proxies.clear();
        if let Some(arr) = j.get("proxies").and_then(Value::as_array) {
            for pj in arr {
                let entry = ProxyEntry {
                    url: j_str(pj, "url").unwrap_or_default(),
                    proxy_type: parse_proxy_type(&j_str(pj, "type").unwrap_or_else(|| "http".into())),
                    rolling: j_bool(pj, "rolling").unwrap_or(false),
                    enabled: j_bool(pj, "enabled").unwrap_or(true),
                    name: j_str(pj, "name").unwrap_or_default(),
                };
                if !entry.url.is_empty() {
                    self.proxies.push(entry);
                }
            }
        } else if let Some(url) = j_str(j, "proxy_url").filter(|u| !u.is_empty()) {
            let proxy_type = match j_str(j, "proxy_type") {
                Some(t) => parse_proxy_type(&t),
                None => proxy_type_from_url(&url),
            };
            self.proxies.push(ProxyEntry { url, proxy_type, ..ProxyEntry::default() });
        }

        // Encoding
        if let Some(enc) = j.get("encoding").filter(|v| v.is_object()) {
            if let Some(v) = j_str(enc, "encoder") {
                self.encoding.encoder = parse_encoder(&v);
            }
            if let Some(v) = j_bool(enc, "enable_cuda") {
                self.encoding.enable_cuda = v;
            }
            if let Some(v) = j_i32(enc, "crf") {
                self.encoding.crf = v;
            }
            if let Some(v) = j_str(enc, "preset") {
                self.encoding.preset = v;
            }
            if let Some(v) = j_bool(enc, "copy_audio") {
                self.encoding.copy_audio = v;
            }
            if let Some(v) = j_i32(enc, "audio_bitrate") {
                self.encoding.audio_bitrate = v;
            }
            if let Some(v) = j_u32(enc, "max_width") {
                self.encoding.max_width = v;
            }
            if let Some(v) = j_u32(enc, "max_height") {
                self.encoding.max_height = v;
            }
            if let Some(v) = j_u32(enc, "threads") {
                self.encoding.threads = v;
            }
        }

        // Per-site VR defaults; known VR sites get fisheye/SBS when absent
        if let Some(obj) = j.get("site_vr_defaults").and_then(Value::as_object) {
            for (slug, vrj) in obj {
                self.site_vr_defaults.insert(slug.clone(), vr_from_json(vrj));
            }
        } else {
            for slug in ["SCVR", "DCVR"] {
                self.site_vr_defaults.insert(
                    slug.into(),
                    VrConfig {
                        projection: VrProjection::Fisheye180,
                        stereo_mode: VrStereoMode::SideBySide,
                        fov: 180,
                        ..VrConfig::default()
                    },
                );
            }
        }
    }

    /// The `app_config.json` document, with the keys the C++ build wrote.
    pub fn to_file_json(&self) -> Value {
        let path = |p: &Path| p.to_string_lossy().into_owned();
        let mut j = Map::new();
        j.insert("downloads_dir".into(), json!(path(&self.downloads_dir)));
        j.insert("container".into(), json!(container_str(self.container)));
        j.insert("resolution".into(), json!(self.resolution));
        j.insert("n_m3u8dl_path".into(), json!(path(&self.n_m3u8dl_path)));
        j.insert("user_agent".into(), json!(self.user_agent));
        j.insert("verify_ssl".into(), json!(self.verify_ssl));
        j.insert("minimize_to_tray".into(), json!(self.minimize_to_tray));
        j.insert("auto_start_on_login".into(), json!(self.auto_start_on_login));
        j.insert("incognito_mode".into(), json!(self.incognito_mode));
        j.insert("debug".into(), json!(self.debug));
        j.insert("log_level".into(), json!(self.log_level));
        j.insert("auto_remove_non_existent".into(), json!(self.auto_remove_non_existent));
        j.insert("spy_private_enabled".into(), json!(self.spy_private_enabled));
        if !self.stripchat_cookies.is_empty() {
            j.insert("stripchat_cookies".into(), json!(self.stripchat_cookies));
        }
        j.insert("segment_time".into(), json!(self.segment_time));
        j.insert("filename_format".into(), json!(self.filename_format));
        j.insert("folder_format".into(), json!(self.folder_format));
        j.insert("recording_mode".into(), json!(self.recording_mode));
        j.insert("chunk_size_mb".into(), json!(self.chunk_size_mb));
        j.insert("chunk_duration_min".into(), json!(self.chunk_duration_min));
        // Not a key of the C++ build: written only when changed, so a
        // settings file from the C++ build is saved back byte for byte.
        if self.resume_grace_sec != DEFAULT_RESUME_GRACE_SEC {
            j.insert("resume_grace_sec".into(), json!(self.resume_grace_sec));
        }
        if self.split_on_orientation_change {
            j.insert("split_on_orientation_change".into(), json!(true));
        }
        j.insert("web_host".into(), json!(self.web_host));
        j.insert("web_port".into(), json!(self.web_port));
        j.insert("web_username".into(), json!(self.web_username));
        j.insert("web_password".into(), json!(self.web_password));
        j.insert("web_enabled".into(), json!(self.web_enabled));
        if !self.web_extension_clients.is_empty() {
            j.insert("web_extension_clients".into(), json!(self.web_extension_clients));
        }
        j.insert("web_static_dir".into(), json!(path(&self.web_static_dir)));
        j.insert("enable_preview_capture".into(), json!(self.enable_preview_capture));
        j.insert("thumbnail_enabled".into(), json!(self.thumbnail_enabled));
        j.insert("thumbnail_width".into(), json!(self.thumbnail_width));
        j.insert("thumbnail_columns".into(), json!(self.thumbnail_columns));
        j.insert("thumbnail_rows".into(), json!(self.thumbnail_rows));
        // New setting: written only when not the default, so a default
        // config stays byte-identical to what the C++ writer produced.
        if !self.video_decoder.eq_ignore_ascii_case("cpu") && !self.video_decoder.is_empty() {
            j.insert("video_decoder".into(), json!(self.video_decoder));
        }

        // Empty maps are written as null, as nlohmann did
        // The pacing interval of a site is saved with its other options
        let mut site_options: Map<String, Value> = self
            .site_options
            .iter()
            .map(|(slug, so)| (slug.clone(), so.to_json()))
            .collect();
        for (slug, ms) in self.site_min_request_interval_ms.iter().filter(|(_, ms)| **ms > 0) {
            let entry = site_options.entry(slug.clone()).or_insert_with(|| SiteOptions::default().to_json());
            entry["min_request_interval_ms"] = json!(ms);
        }
        let site_options = if site_options.is_empty() { Value::Null } else { Value::Object(site_options) };
        j.insert("site_options".into(), site_options);

        // Settings the C++ build does not have: written only when they
        // differ from the default, so its files are saved back unchanged.
        if self.startup_stagger_ms != DEFAULT_STARTUP_STAGGER_MS {
            j.insert("startup_stagger_ms".into(), json!(self.startup_stagger_ms));
        }
        if !self.mouflon_keys_url.is_empty() {
            j.insert("mouflon_keys_url".into(), json!(self.mouflon_keys_url));
        }
        if self.max_concurrent_recordings != 0 {
            j.insert("max_concurrent_recordings".into(), json!(self.max_concurrent_recordings));
        }
        if !self.completed_dir.as_os_str().is_empty() {
            j.insert("completed_dir".into(), json!(path(&self.completed_dir)));
        }
        if !self.post_process_command.is_empty() {
            j.insert("post_process_command".into(), json!(self.post_process_command));
        }
        if !self.log_dir.as_os_str().is_empty() {
            j.insert("log_dir".into(), json!(path(&self.log_dir)));
        }
        if !self.notifications.is_empty() {
            let hooks: Vec<Value> = self
                .notifications
                .iter()
                .map(|h| json!({"enabled": h.enabled, "url": h.url, "command": h.command, "events": h.events}))
                .collect();
            j.insert("notifications".into(), Value::Array(hooks));
        }

        j.insert("proxy_enabled".into(), json!(self.proxy_enabled));
        j.insert("proxy_max_failures".into(), json!(self.proxy_max_failures));
        j.insert("proxy_disable_sec".into(), json!(self.proxy_disable_sec));
        j.insert("proxy_auto_disable".into(), json!(self.proxy_auto_disable));
        j.insert("vpn_enabled".into(), json!(self.vpn_enabled));
        let proxies: Vec<Value> = self
            .proxies
            .iter()
            .map(|p| {
                let mut pj = Map::new();
                pj.insert("url".into(), json!(p.url));
                pj.insert("type".into(), json!(proxy_type_str(p.proxy_type)));
                pj.insert("rolling".into(), json!(p.rolling));
                pj.insert("enabled".into(), json!(p.enabled));
                if !p.name.is_empty() {
                    pj.insert("name".into(), json!(p.name));
                }
                Value::Object(pj)
            })
            .collect();
        j.insert("proxies".into(), Value::Array(proxies));

        let vr_defaults = if self.site_vr_defaults.is_empty() {
            Value::Null
        } else {
            Value::Object(self.site_vr_defaults.iter().map(|(slug, vr)| (slug.clone(), vr_to_json(vr))).collect())
        };
        j.insert("site_vr_defaults".into(), vr_defaults);

        j.insert(
            "encoding".into(),
            json!({
                "encoder": encoder_str(self.encoding.encoder),
                "enable_cuda": self.encoding.enable_cuda,
                "crf": self.encoding.crf,
                "preset": self.encoding.preset,
                "copy_audio": self.encoding.copy_audio,
                "audio_bitrate": self.encoding.audio_bitrate,
                "max_width": self.encoding.max_width,
                "max_height": self.encoding.max_height,
                "threads": self.encoding.threads,
            }),
        );
        Value::Object(j)
    }

    /// Save `app_config.json` atomically (`.tmp` then rename, `.bak` kept).
    pub fn save_to_file(&self, path: &Path) -> std::io::Result<()> {
        atomic_write(path, &to_cpp_pretty_json(&self.to_file_json()), false)
    }
}

// ─────────────────────────────────────────────────────────────────
// Model list (config.json)
// ─────────────────────────────────────────────────────────────────

/// One entry of `config.json`, as the C++ build wrote it.
pub fn model_to_json(m: &ModelConfig) -> Value {
    let mut j = Map::new();
    j.insert("site".into(), json!(m.site));
    j.insert("username".into(), json!(m.username));
    j.insert("running".into(), json!(m.running));
    j.insert("status".into(), json!(status_label(m.last_status)));
    j.insert("recording".into(), json!(m.recording));
    if m.gender != Gender::Unknown {
        j.insert("gender".into(), json!(i32::from(m.gender)));
    }
    if !m.country.is_empty() {
        j.insert("country".into(), json!(m.country));
    }
    if !m.cross_register_group.is_empty() {
        j.insert("crossRegisterGroup".into(), json!(m.cross_register_group));
    }
    if m.use_proxy {
        j.insert("useProxy".into(), json!(true));
    }
    if m.vr_config.is_vr() {
        j.insert("vr".into(), vr_to_json(&m.vr_config));
    }
    Value::Object(j)
}

/// Python StreaMonitor wrote the gender as a word.
pub fn parse_gender_word(g: &str) -> Gender {
    match g.to_ascii_lowercase().as_str() {
        "female" => Gender::Female,
        "male" => Gender::Male,
        "couple" | "malefemale" => Gender::Couple,
        "trans" | "transwoman" => Gender::TransWoman,
        "transman" => Gender::TransMan,
        _ => Gender::Unknown,
    }
}

/// Parse one `config.json` entry. `site` and `username` are required.
pub fn model_from_json(j: &Value) -> Result<ModelConfig, String> {
    let site = j_str(j, "site").ok_or("model entry without \"site\"")?;
    let username = j_str(j, "username").ok_or("model entry without \"username\"")?;
    let mut m = ModelConfig {
        site,
        username,
        running: j_bool(j, "running").unwrap_or(true),
        recording: j_bool(j, "recording").unwrap_or(false),
        last_status: match j.get("status") {
            Some(Value::String(s)) => parse_status_label(s),
            Some(v) => v.as_i64().and_then(|n| Status::try_from(n as i32).ok()).unwrap_or(Status::Unknown),
            None => Status::Offline,
        },
        use_proxy: j_bool(j, "useProxy").unwrap_or(false),
        ..ModelConfig::default()
    };
    match j.get("gender") {
        Some(Value::String(s)) => m.gender = parse_gender_word(s),
        Some(v) => {
            if let Some(n) = v.as_i64() {
                m.gender = Gender::from(n as i32);
            }
        }
        None => {}
    }
    if let Some(v) = j_str(j, "country") {
        m.country = v;
    }
    if let Some(v) = j_str(j, "crossRegisterGroup") {
        m.cross_register_group = v;
    }
    if let Some(vr) = j.get("vr").filter(|v| v.is_object()) {
        m.vr_config = vr_from_json(vr);
    }
    Ok(m)
}

#[derive(Default)]
struct StoreInner {
    models: Vec<ModelConfig>,
    last_path: PathBuf,
}

/// The model list, persisted as a JSON array in `config.json`.
///
/// Site arguments accept a site name or slug in any case once the known
/// sites are registered through [`set_site_aliases`](Self::set_site_aliases);
/// an empty site matches every site.
#[derive(Default)]
pub struct ModelConfigStore {
    inner: Mutex<StoreInner>,
    /// (site name, slug), both as registered.
    sites: RwLock<Vec<(String, String)>>,
}

impl ModelConfigStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the known sites as (name, slug) pairs so that `StripChat`,
    /// `stripchat` and `SC` name the same site.
    pub fn set_site_aliases(&self, sites: Vec<(String, String)>) {
        *self.sites.write() = sites;
    }

    fn canonical_site(&self, site: &str) -> String {
        let lowered = site.to_lowercase();
        for (name, slug) in self.sites.read().iter() {
            let slug_l = slug.to_lowercase();
            if lowered == name.to_lowercase() || lowered == slug_l {
                return slug_l;
            }
        }
        lowered
    }

    fn site_matches(&self, stored: &str, requested: &str) -> bool {
        requested.is_empty() || self.canonical_site(stored) == self.canonical_site(requested)
    }

    /// Load the list. A corrupt or truncated primary file falls back to
    /// `<path>.bak`, which is then copied back over the primary. The path is
    /// remembered for [`save`](Self::save) even when the file is missing.
    pub fn load(&self, path: &Path) {
        let mut inner = self.inner.lock();
        inner.last_path = path.to_path_buf();
        inner.models.clear();

        let Ok(meta) = std::fs::metadata(path) else {
            tracing::info!("Config file not found, starting fresh: {}", path.display());
            return;
        };
        if meta.len() == 0 {
            tracing::info!("Config file is empty, starting fresh: {}", path.display());
            return;
        }

        if let Some(models) = Self::try_load_from(path) {
            tracing::info!("Loaded {} models from config", models.len());
            inner.models = models;
            return;
        }

        let mut bak = path.as_os_str().to_owned();
        bak.push(".bak");
        let bak = PathBuf::from(bak);
        if bak.exists() {
            tracing::warn!("Primary config corrupt, trying backup: {}", bak.display());
            if let Some(models) = Self::try_load_from(&bak) {
                tracing::info!("Recovered {} models from backup config", models.len());
                inner.models = models;
                if std::fs::copy(&bak, path).is_ok() {
                    tracing::info!("Restored backup config over corrupt primary");
                }
                return;
            }
        }
        tracing::error!("Failed to load config from primary and backup — starting fresh");
    }

    fn try_load_from(path: &Path) -> Option<Vec<ModelConfig>> {
        let text = std::fs::read_to_string(path).ok()?;
        let j: Value = match serde_json::from_str(&text) {
            Ok(j) => j,
            Err(e) => {
                tracing::error!("Failed to parse config {}: {e}", path.display());
                return None;
            }
        };
        let Some(arr) = j.as_array() else {
            tracing::warn!("Config is not a JSON array: {}", path.display());
            return None;
        };
        let mut models = Vec::with_capacity(arr.len());
        for entry in arr {
            match model_from_json(entry) {
                Ok(m) => models.push(m),
                Err(e) => {
                    tracing::error!("Failed to parse config {}: {e}", path.display());
                    return None;
                }
            }
        }
        // "[]" from a file that small is treated as truncated: try the backup
        if models.is_empty() {
            let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            if size < 10 {
                tracing::warn!("Config file appears truncated ({size} bytes): {}", path.display());
                return None;
            }
        }
        Some(models)
    }

    /// Save atomically to `path` (does not change the remembered path).
    pub fn save_to(&self, path: &Path) {
        let inner = self.inner.lock();
        let arr = Value::Array(inner.models.iter().map(model_to_json).collect());
        let data = to_cpp_pretty_json(&arr);
        if data.is_empty() || data == "null" {
            tracing::error!("Refusing to save empty/null config — data corruption avoided");
            return;
        }
        match atomic_write(path, &data, true) {
            Ok(()) => tracing::debug!("Saved {} models to config (atomic)", inner.models.len()),
            Err(e) => tracing::error!("Failed to save config: {e}"),
        }
    }

    /// Save to the path given to the last [`load`](Self::load).
    pub fn save(&self) {
        let path = self.inner.lock().last_path.clone();
        if !path.as_os_str().is_empty() {
            self.save_to(&path);
        }
    }

    /// Add a model; a duplicate (same username and site) is ignored.
    pub fn add(&self, model: ModelConfig) {
        let mut inner = self.inner.lock();
        if inner.models.iter().any(|m| m.username == model.username && self.site_matches(&m.site, &model.site)) {
            return;
        }
        tracing::info!("Added model: {} [{}]", model.username, model.site);
        inner.models.push(model);
    }

    pub fn remove(&self, username: &str, site: &str) -> bool {
        let mut inner = self.inner.lock();
        let before = inner.models.len();
        inner.models.retain(|m| !(m.username == username && self.site_matches(&m.site, site)));
        inner.models.len() != before
    }

    /// Change every model matching `username` + `site`. Returns whether any
    /// matched.
    pub fn update(&self, username: &str, site: &str, mut f: impl FnMut(&mut ModelConfig)) -> bool {
        let mut inner = self.inner.lock();
        let mut updated = false;
        for m in inner.models.iter_mut() {
            if m.username == username && self.site_matches(&m.site, site) {
                f(m);
                updated = true;
            }
        }
        updated
    }

    pub fn update_status(&self, username: &str, site: &str, status: Status, recording: bool) -> bool {
        self.update(username, site, |m| {
            m.last_status = status;
            m.recording = recording;
        })
    }

    pub fn update_running(&self, username: &str, site: &str, running: bool) -> bool {
        self.update(username, site, |m| m.running = running)
    }

    pub fn set_cross_register_group(&self, username: &str, site: &str, group: &str) -> bool {
        self.update(username, site, |m| m.cross_register_group = group.to_owned())
    }

    pub fn set_use_proxy(&self, username: &str, site: &str, use_proxy: bool) {
        self.update(username, site, |m| m.use_proxy = use_proxy);
    }

    pub fn get_all(&self) -> Vec<ModelConfig> {
        self.inner.lock().models.clone()
    }

    pub fn find(&self, username: &str, site: &str) -> Option<ModelConfig> {
        let inner = self.inner.lock();
        inner.models.iter().find(|m| m.username == username && self.site_matches(&m.site, site)).cloned()
    }

    pub fn count(&self) -> usize {
        self.inner.lock().models.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "sm-core-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An app_config.json exactly as the C++ `saveToFile` writes it.
    const CPP_APP_CONFIG: &str = r#"{
  "auto_remove_non_existent": true,
  "auto_start_on_login": false,
  "chunk_duration_min": 90,
  "chunk_size_mb": 750,
  "container": "mp4",
  "debug": false,
  "downloads_dir": "D:\\Recordings",
  "enable_preview_capture": false,
  "encoding": {
    "audio_bitrate": 192,
    "copy_audio": false,
    "crf": 20,
    "enable_cuda": true,
    "encoder": "nvenc_hevc",
    "max_height": 1080,
    "max_width": 1920,
    "preset": "slow",
    "threads": 4
  },
  "ffmpeg_path": "ffmpeg",
  "filename_format": "{n}",
  "folder_format": "{model}",
  "incognito_mode": true,
  "log_level": "debug",
  "minimize_to_tray": false,
  "n_m3u8dl_path": "N_m3u8DL-RE",
  "proxies": [
    {
      "enabled": true,
      "name": "home",
      "rolling": true,
      "type": "socks5h",
      "url": "socks5h://127.0.0.1:9050"
    },
    {
      "enabled": false,
      "rolling": false,
      "type": "http",
      "url": "http://10.0.0.1:3128"
    }
  ],
  "proxy_auto_disable": false,
  "proxy_disable_sec": 120,
  "proxy_enabled": true,
  "proxy_max_failures": 3,
  "recording_mode": 2,
  "resolution": 1080,
  "segment_time": 0,
  "site_options": {
    "CB": {
      "enabled": false,
      "quality": 720
    }
  },
  "site_vr_defaults": {
    "SCVR": {
      "customTags": {
        "k": "v"
      },
      "embedMetadata": false,
      "fov": 200,
      "projection": "equirect360",
      "stereoMode": "top_bottom"
    }
  },
  "spy_private_enabled": true,
  "stripchat_cookies": "session_id=abc",
  "thumbnail_columns": 5,
  "thumbnail_enabled": false,
  "thumbnail_rows": 6,
  "thumbnail_width": 1920,
  "user_agent": "UA/1.0",
  "verify_ssl": false,
  "vpn_enabled": true,
  "web_enabled": false,
  "web_host": "127.0.0.1",
  "web_password": "pw",
  "web_port": 8080,
  "web_static_dir": "web",
  "web_username": "me"
}"#;

    #[test]
    fn app_config_loads_cpp_file() {
        let mut cfg = AppConfig::default();
        cfg.apply_file_json(&serde_json::from_str(CPP_APP_CONFIG).unwrap());

        assert_eq!(cfg.downloads_dir, PathBuf::from("D:\\Recordings"));
        assert_eq!(cfg.container, ContainerFormat::Mp4);
        assert_eq!(cfg.resolution, 1080);
        assert_eq!(cfg.filename_format, "{n}");
        assert_eq!(cfg.folder_format, "{model}");
        assert_eq!((cfg.recording_mode, cfg.chunk_size_mb, cfg.chunk_duration_min), (2, 750, 90));
        assert_eq!(cfg.web_port, 8080);
        assert!(!cfg.web_enabled);
        assert!(cfg.auto_remove_non_existent && cfg.incognito_mode && cfg.vpn_enabled);
        assert_eq!(cfg.stripchat_cookies, "session_id=abc");
        assert_eq!(cfg.proxies.len(), 2);
        assert_eq!(cfg.proxies[0].proxy_type, ProxyType::Socks5h);
        assert!(cfg.proxies[0].rolling);
        assert_eq!(cfg.proxies[0].name, "home");
        assert!(!cfg.proxies[1].enabled);
        assert_eq!(cfg.proxy_max_failures, 3);
        assert_eq!(cfg.site_options["CB"], SiteOptions { enabled: false, quality: 720, ..Default::default() });
        let vr = &cfg.site_vr_defaults["SCVR"];
        assert_eq!(vr.projection, VrProjection::Equirect360);
        assert_eq!(vr.stereo_mode, VrStereoMode::TopBottom);
        assert_eq!(vr.fov, 200);
        assert!(!vr.embed_metadata);
        assert_eq!(vr.custom_tags["k"], "v");
        assert!(!cfg.site_vr_defaults.contains_key("DCVR"));
        assert_eq!(cfg.encoding.encoder, EncoderType::NvencHevc);
        assert!(cfg.encoding.enable_cuda && !cfg.encoding.copy_audio);
        assert_eq!((cfg.encoding.crf, cfg.encoding.audio_bitrate), (20, 192));
        assert_eq!((cfg.encoding.max_width, cfg.encoding.max_height, cfg.encoding.threads), (1920, 1080, 4));
    }

    #[test]
    fn app_config_round_trips_through_file() {
        let dir = temp_dir("appcfg");
        let path = dir.join("app_config.json");

        let mut cfg = AppConfig::default();
        cfg.apply_file_json(&serde_json::from_str(CPP_APP_CONFIG).unwrap());
        cfg.save_to_file(&path).unwrap();
        assert!(!dir.join("app_config.json.tmp").exists());

        let mut back = AppConfig::default();
        back.load_from_file(&path);
        assert_eq!(back, cfg);

        // Byte for byte what the C++ writer produced, minus the retired
        // ffmpeg key (read and ignored, never written back)
        let expected = CPP_APP_CONFIG.replace("  \"ffmpeg_path\": \"ffmpeg\",\n", "");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);

        // A second save keeps the previous file as .bak
        cfg.save_to_file(&path).unwrap();
        assert!(dir.join("app_config.json.bak").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn app_config_clamps_and_drops_empty_proxies() {
        let mut cfg = AppConfig::default();
        cfg.apply_file_json(&json!({
            "recording_mode": 7, "chunk_size_mb": 10, "chunk_duration_min": 5000,
            "proxies": [{"url": ""}, {"url": "http://p", "type": "bogus"}]
        }));
        assert_eq!((cfg.recording_mode, cfg.chunk_size_mb, cfg.chunk_duration_min), (2, 50, 1440));
        assert_eq!(cfg.proxies.len(), 1);
        assert_eq!(cfg.proxies[0].proxy_type, ProxyType::None);
        cfg.apply_file_json(&json!({"recording_mode": -3, "chunk_size_mb": 99999, "chunk_duration_min": 0}));
        assert_eq!((cfg.recording_mode, cfg.chunk_size_mb, cfg.chunk_duration_min), (0, 10000, 1));
    }

    #[test]
    fn new_settings_are_written_only_when_set() {
        let defaults = AppConfig::default();
        let j = defaults.to_file_json();
        for key in [
            "startup_stagger_ms",
            "max_concurrent_recordings",
            "completed_dir",
            "post_process_command",
            "log_dir",
            "notifications",
            "video_decoder",
        ] {
            assert!(j.get(key).is_none(), "{key} must not be written by default");
        }
        assert!(j["site_options"].is_null());

        let mut cfg = AppConfig::default();
        cfg.startup_stagger_ms = 0;
        cfg.max_concurrent_recordings = 3;
        cfg.completed_dir = "done".into();
        cfg.post_process_command = "tool \"{file}\" {site}".into();
        cfg.log_dir = "logs".into();
        cfg.video_decoder = "gpu".into();
        cfg.site_min_request_interval_ms.insert("CB".into(), 1500);
        cfg.site_options.insert("SC".into(), SiteOptions { enabled: false, quality: 720, ..Default::default() });
        cfg.site_min_request_interval_ms.insert("SC".into(), 250);
        cfg.notifications = vec![
            NotifyHook { url: "http://localhost:9/hook".into(), events: vec!["record_start".into()], ..NotifyHook::default() },
            NotifyHook { command: "notify-send {username}".into(), enabled: false, ..NotifyHook::default() },
        ];
        let j = cfg.to_file_json();
        assert_eq!(j["site_options"]["CB"], json!({"enabled": true, "quality": 0, "min_request_interval_ms": 1500}));
        assert_eq!(j["site_options"]["SC"], json!({"enabled": false, "quality": 720, "min_request_interval_ms": 250}));
        assert_eq!(j["notifications"][0]["events"], json!(["record_start"]));
        assert_eq!(j["video_decoder"], json!("gpu"));

        let mut back = AppConfig::default();
        back.apply_file_json(&j);
        // Loading created the plain options entry for CB
        cfg.site_options.insert("CB".into(), SiteOptions::default());
        // ...and filled in the VR defaults, as it does for every file
        cfg.site_vr_defaults = back.site_vr_defaults.clone();
        assert_eq!(back, cfg);

        // Hooks with neither URL nor command are dropped; limits apply
        back.apply_file_json(&json!({
            "notifications": [{"events": ["online"]}, "x", {"url": "http://h"}],
            "startup_stagger_ms": 9_999_999,
            "site_options": {"CB": {"enabled": true, "quality": 0}}
        }));
        assert_eq!(back.notifications, vec![NotifyHook { url: "http://h".into(), ..NotifyHook::default() }]);
        assert_eq!(back.startup_stagger_ms, 60_000);
        assert!(!back.site_min_request_interval_ms.contains_key("CB"));
    }

    #[test]
    fn notify_hook_event_filter() {
        let all = NotifyHook { url: "http://h".into(), ..NotifyHook::default() };
        assert!(NOTIFY_EVENTS.iter().all(|e| all.wants(e)));
        let some = NotifyHook { events: vec!["Record_End".into(), "error".into()], ..all.clone() };
        assert!(some.wants("record_end") && some.wants("error") && !some.wants("online"));
        assert!(!NotifyHook { enabled: false, ..all.clone() }.wants("online"));
        assert!(!NotifyHook::default().wants("online"), "nothing to call");
    }

    #[test]
    fn log_dir_from_env() {
        let mut cfg = AppConfig::default();
        cfg.load_from_env_with(|k| (k == "STRMNTR_LOG_DIR").then(|| "D:/logs".to_owned()));
        assert_eq!(cfg.log_dir, PathBuf::from("D:/logs"));
    }

    #[test]
    fn resume_grace_is_written_only_when_changed() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.resume_grace_sec, 120);
        assert!(cfg.to_file_json().get("resume_grace_sec").is_none());

        cfg.resume_grace_sec = 45;
        let j = cfg.to_file_json();
        assert_eq!(j["resume_grace_sec"], json!(45));
        let mut back = AppConfig::default();
        back.apply_file_json(&j);
        assert_eq!(back.resume_grace_sec, 45);

        back.apply_file_json(&json!({"resume_grace_sec": 999999}));
        assert_eq!(back.resume_grace_sec, 3600);

        assert!(cfg.to_file_json().get("split_on_orientation_change").is_none());
        cfg.split_on_orientation_change = true;
        let mut back = AppConfig::default();
        back.apply_file_json(&cfg.to_file_json());
        assert!(back.split_on_orientation_change);
    }

    /// Files written by the C++ build that live in the repo (when present):
    /// loading and saving them again must not change a byte.
    #[test]
    fn repo_files_round_trip_byte_identical() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
        let dir = temp_dir("repo-files");

        for candidate in [root.join("config.json"), root.join("dist/config.json"), root.join("build/config.json")] {
            let Ok(original) = std::fs::read_to_string(&candidate) else { continue };
            if serde_json::from_str::<Value>(&original).map(|v| !v.is_array()).unwrap_or(true) {
                continue;
            }
            let copy = dir.join("config.json");
            std::fs::write(&copy, &original).unwrap();
            let store = ModelConfigStore::new();
            store.load(&copy);
            store.save();
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), original, "{}", candidate.display());
        }

        for candidate in
            [root.join("app_config.json"), root.join("dist/app_config.json"), root.join("build/app_config.json")]
        {
            let Ok(original) = std::fs::read_to_string(&candidate) else { continue };
            let Ok(j) = serde_json::from_str::<Value>(&original) else { continue };
            let mut cfg = AppConfig::default();
            cfg.apply_file_json(&j);
            // Semantically identical always; identical bytes when the file
            // has every key the current C++ writer emits.
            let written = to_cpp_pretty_json(&cfg.to_file_json());
            let mut again = AppConfig::default();
            again.apply_file_json(&serde_json::from_str(&written).unwrap());
            assert_eq!(again, cfg, "{}", candidate.display());
            if j.as_object().map(|o| o.len()) == cfg.to_file_json().as_object().map(|o| o.len()) {
                assert_eq!(written, original, "{}", candidate.display());
            }
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn app_config_defaults_and_legacy_proxy() {
        let mut cfg = AppConfig::default();
        cfg.apply_file_json(&json!({"proxy_url": "socks5://1.2.3.4:1080"}));
        assert_eq!(cfg.proxies.len(), 1);
        assert_eq!(cfg.proxies[0].proxy_type, ProxyType::Socks5);
        assert!(cfg.proxies[0].enabled);
        // VR defaults for the known VR sites when the key is absent
        assert_eq!(cfg.site_vr_defaults["SCVR"].projection, VrProjection::Fisheye180);
        assert_eq!(cfg.site_vr_defaults["DCVR"].stereo_mode, VrStereoMode::SideBySide);

        let mut cfg = AppConfig::default();
        cfg.apply_file_json(&json!({"proxy_url": "socks5://1.2.3.4:1080", "proxy_type": "https"}));
        assert_eq!(cfg.proxies[0].proxy_type, ProxyType::Https);

        // The array wins over the legacy key; empty maps are written as null
        let mut cfg = AppConfig::default();
        cfg.apply_file_json(&json!({"proxy_url": "http://old", "proxies": []}));
        assert!(cfg.proxies.is_empty());
        let j = AppConfig::default().to_file_json();
        assert!(j["site_options"].is_null() && j["site_vr_defaults"].is_null());
        assert!(j.get("stripchat_cookies").is_none());
        assert!(j.get("resolution_pref").is_none() && j.get("recorder").is_none());
    }

    #[test]
    fn app_config_missing_or_bad_file_is_ignored() {
        let dir = temp_dir("appcfg-bad");
        let mut cfg = AppConfig::default();
        cfg.load_from_file(&dir.join("nope.json"));
        std::fs::write(dir.join("empty.json"), "").unwrap();
        cfg.load_from_file(&dir.join("empty.json"));
        std::fs::write(dir.join("bad.json"), "{not json").unwrap();
        cfg.load_from_file(&dir.join("bad.json"));
        assert_eq!(cfg, AppConfig::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn env_overrides() {
        let env = |k: &str| -> Option<String> {
            Some(
                match k {
                    "STRMNTR_CONFIG_DIR" => "/cfg",
                    "STRMNTR_DOWNLOAD_DIR" => "/dl",
                    "STRMNTR_CONTAINER" => "TS",
                    "STRMNTR_RESOLUTION" => "720p",
                    "STRMNTR_PORT" => "6000",
                    "STRMNTR_WEB_ENABLED" => "no",
                    "STRMNTR_VERIFY_SSL" => "True",
                    "STRMNTR_MIN_FREE_SPACE" => "12.5",
                    "STRMNTR_PROXY" => "socks4a://h:1",
                    "STRMNTR_SEGMENT_TIME" => "-5",
                    "STRMNTR_RESOLUTION_PREF" => "exact_or_least_higher",
                    "STRMNTR_ENCODER" => "h264_nvenc",
                    "STRMNTR_CRF" => "x",
                    "STRMNTR_ENCODER_THREADS" => "8",
                    _ => return None,
                }
                .to_owned(),
            )
        };
        let mut cfg = AppConfig { web_enabled: true, verify_ssl: false, ..AppConfig::default() };
        cfg.load_from_env_with(env);
        assert_eq!(cfg.config_dir, PathBuf::from("/cfg"));
        assert_eq!(cfg.downloads_dir, PathBuf::from("/dl"));
        assert_eq!(cfg.container, ContainerFormat::Ts);
        assert_eq!(cfg.resolution, 720);
        assert_eq!(cfg.web_port, 6000);
        assert!(!cfg.web_enabled);
        assert!(cfg.verify_ssl);
        assert_eq!(cfg.min_free_disk_percent, 12.5);
        assert!(cfg.proxy_enabled);
        assert_eq!(cfg.proxies[0].proxy_type, ProxyType::Socks4a);
        assert_eq!(cfg.segment_time, 0);
        assert_eq!(cfg.resolution_pref, ResolutionPref::ExactOrLeastHigher);
        assert_eq!(cfg.encoding.encoder, EncoderType::NvencH264);
        assert_eq!(cfg.encoding.crf, 23);
        assert_eq!(cfg.encoding.threads, 8);

        // Nothing set: container / segment time / preference go back to defaults
        let mut cfg = AppConfig { container: ContainerFormat::Mp4, segment_time: 9, ..AppConfig::default() };
        cfg.load_from_env_with(|_| None);
        assert_eq!(cfg.container, ContainerFormat::Mkv);
        assert_eq!(cfg.segment_time, 0);
        assert_eq!(cfg.web_port, 5000);
    }

    /// A config.json exactly as the C++ `ModelConfigStore::save` writes it.
    const CPP_MODELS: &str = r#"[
  {
    "country": "RO",
    "gender": 1,
    "recording": false,
    "running": true,
    "site": "StripChat",
    "status": "Public",
    "username": "alice"
  },
  {
    "crossRegisterGroup": "alice-all",
    "recording": true,
    "running": false,
    "site": "StripChatVR",
    "status": "Long Offline",
    "useProxy": true,
    "username": "alice",
    "vr": {
      "customTags": {
        "spherical": "1"
      },
      "embedMetadata": true,
      "fov": 180,
      "projection": "fisheye180",
      "stereoMode": "side_by_side"
    }
  },
  {
    "recording": false,
    "running": false,
    "site": "Chaturbate",
    "status": "Paused",
    "username": "bob"
  }
]"#;

    #[test]
    fn models_round_trip_cpp_shape() {
        let dir = temp_dir("models");
        let path = dir.join("config.json");
        std::fs::write(&path, CPP_MODELS).unwrap();

        let store = ModelConfigStore::new();
        store.load(&path);
        let all = store.get_all();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].gender, Gender::Female);
        assert_eq!(all[0].country, "RO");
        assert_eq!(all[0].last_status, Status::Public);
        assert_eq!(all[1].last_status, Status::LongOffline);
        assert_eq!(all[1].cross_register_group, "alice-all");
        assert!(all[1].use_proxy && all[1].recording && !all[1].running);
        assert_eq!(all[1].vr_config.projection, VrProjection::Fisheye180);
        assert_eq!(all[1].vr_config.stereo_mode, VrStereoMode::SideBySide);
        assert_eq!(all[1].vr_config.custom_tags["spherical"], "1");
        assert_eq!(all[2].last_status, Status::NotRunning);
        assert!(!all[2].vr_config.is_vr());

        store.save();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), CPP_MODELS);
        assert!(dir.join("config.json.bak").exists());
        assert!(!dir.join("config.json.tmp").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn models_python_shape_and_status_names() {
        let m = model_from_json(&json!({"site": "BongaCams", "username": "x", "gender": "female", "status": "LONG_OFFLINE"}))
            .unwrap();
        assert_eq!(m.gender, Gender::Female);
        assert_eq!(m.last_status, Status::LongOffline);
        assert!(m.running);
        assert_eq!(model_from_json(&json!({"site": "a", "username": "b"})).unwrap().last_status, Status::Offline);
        assert!(model_from_json(&json!({"username": "b"})).is_err());
        for s in [
            Status::Unknown,
            Status::NotRunning,
            Status::Error,
            Status::ConnectionError,
            Status::Restricted,
            Status::Online,
            Status::Public,
            Status::NotExist,
            Status::Private,
            Status::Offline,
            Status::LongOffline,
            Status::Deleted,
            Status::RateLimit,
            Status::Cloudflare,
        ] {
            assert_eq!(parse_status_label(status_label(s)), s);
        }
        assert_eq!(parse_status_label("CONNECTION_ERROR"), Status::ConnectionError);
        assert_eq!(parse_status_label("NOT_RUNNING"), Status::NotRunning);
    }

    #[test]
    fn models_backup_recovery() {
        let dir = temp_dir("models-bak");
        let path = dir.join("config.json");
        let bak = dir.join("config.json.bak");

        // Corrupt primary, good backup: recovered and restored
        std::fs::write(&path, "[{\"site\": \"Chatur").unwrap();
        std::fs::write(&bak, CPP_MODELS).unwrap();
        let store = ModelConfigStore::new();
        store.load(&path);
        assert_eq!(store.count(), 3);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), CPP_MODELS);

        // Truncated "[]" primary also falls back
        std::fs::write(&path, "[]").unwrap();
        store.load(&path);
        assert_eq!(store.count(), 3);

        // Not an array, and an entry without a username
        std::fs::write(&path, "{\"a\": 1}").unwrap();
        std::fs::remove_file(&bak).unwrap();
        store.load(&path);
        assert_eq!(store.count(), 0);
        std::fs::write(&path, "[{\"site\": \"Chaturbate\"}]").unwrap();
        store.load(&path);
        assert_eq!(store.count(), 0);

        // Missing file: empty, but save() still knows where to write
        let fresh = dir.join("fresh").join("config.json");
        std::fs::create_dir_all(fresh.parent().unwrap()).unwrap();
        store.load(&fresh);
        store.add(ModelConfig { site: "Chaturbate".into(), username: "bob".into(), ..ModelConfig::default() });
        store.save();
        let reloaded = ModelConfigStore::new();
        reloaded.load(&fresh);
        assert_eq!(reloaded.count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_site_matching() {
        let store = ModelConfigStore::new();
        store.set_site_aliases(vec![
            ("StripChat".into(), "SC".into()),
            ("Chaturbate".into(), "CB".into()),
        ]);
        let model = |site: &str, user: &str| ModelConfig { site: site.into(), username: user.into(), ..ModelConfig::default() };
        store.add(model("StripChat", "alice"));
        store.add(model("SC", "alice")); // duplicate by slug
        store.add(model("stripchat", "alice")); // duplicate by case
        store.add(model("Chaturbate", "alice"));
        assert_eq!(store.count(), 2);

        assert!(store.find("alice", "sc").is_some());
        assert!(store.find("alice", "CB").is_some());
        assert!(store.find("alice", "BC").is_none());
        assert_eq!(store.find("alice", "").unwrap().site, "StripChat");

        assert!(store.update_running("alice", "SC", false));
        assert!(!store.find("alice", "StripChat").unwrap().running);
        assert!(store.find("alice", "Chaturbate").unwrap().running);
        assert!(store.update_status("alice", "CB", Status::Public, true));
        assert!(!store.update_status("nobody", "CB", Status::Public, true));
        assert!(store.set_cross_register_group("alice", "StripChat", "g"));
        store.set_use_proxy("alice", "sc", true);
        let sc = store.find("alice", "SC").unwrap();
        assert_eq!(sc.cross_register_group, "g");
        assert!(sc.use_proxy);

        assert!(store.remove("alice", "CB"));
        assert!(!store.remove("alice", "CB"));
        assert!(store.remove("alice", "")); // empty site: any
        assert_eq!(store.count(), 0);
    }

    #[test]
    fn folder_and_filename_tokens() {
        use chrono::TimeZone;
        assert_eq!(build_folder_name("{model} [{site}]", "alice", "SC"), "alice [SC]");
        assert_eq!(build_folder_name("{site}/{model}-{model}", "a", "CB"), "CB/a-a");
        assert_eq!(build_folder_name("plain", "a", "CB"), "plain");

        let now = chrono::Local.with_ymd_and_hms(2025, 7, 10, 14, 30, 22).unwrap();
        assert_eq!(
            expand_format_tokens("{model}_{site}_{datetime}", "alice", "SC", now),
            "alice_SC_20250710-143022"
        );
        assert_eq!(expand_format_tokens("{date} {time} {n}", "a", "b", now), "2025-07-10 14-30-22 {n}");
    }
}
