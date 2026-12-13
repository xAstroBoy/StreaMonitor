//! Application settings (port of src/config/config.{h,cpp}).
//!
//! JSON keys are snake_case and must stay compatible with the files the
//! C++ build wrote. Unknown keys are ignored and missing keys get defaults.
//! TODO(core agent): port loadFromEnv, ModelConfigStore (config.json model
//! list, with backup/fallback loading), buildFolderName, legacy proxy_url.

use crate::{ContainerFormat, EncodingConfig, ResolutionPref, VrConfig};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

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
}
impl Default for SiteOptions {
    fn default() -> Self {
        Self { enabled: true, quality: 0 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FfmpegTuning {
    pub live_last_segments: i32,
    pub rw_timeout_sec: i32,
    pub socket_timeout_sec: i32,
    pub reconnect_delay_max: i32,
    pub max_restarts: i32,
    pub graceful_quit_timeout_sec: i32,
    pub startup_grace_sec: i32,
    pub suspect_stall_sec: i32,
    pub stall_same_time_sec: i32,
    pub speed_low_threshold: f32,
    pub speed_low_sustain_sec: i32,
    pub max_single_lag_sec: i32,
    pub playlist_probe_interval_sec: i32,
    pub probe_size: String,
    pub analyze_duration: String,
}
impl Default for FfmpegTuning {
    fn default() -> Self {
        Self {
            live_last_segments: 3,
            rw_timeout_sec: 5,
            socket_timeout_sec: 5,
            reconnect_delay_max: 10,
            max_restarts: 15,
            graceful_quit_timeout_sec: 6,
            startup_grace_sec: 10,
            suspect_stall_sec: 25,
            stall_same_time_sec: 20,
            speed_low_threshold: 0.80,
            speed_low_sustain_sec: 25,
            max_single_lag_sec: 12,
            playlist_probe_interval_sec: 8,
            probe_size: "4M".into(),
            analyze_duration: "10000000".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    #[serde(skip)]
    pub config_dir: PathBuf,
    pub downloads_dir: PathBuf,
    pub ffmpeg_path: PathBuf,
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

    pub enable_preview_capture: bool,
    pub thumbnail_enabled: bool,
    pub thumbnail_width: u32,
    pub thumbnail_columns: u32,
    pub thumbnail_rows: u32,

    pub site_options: BTreeMap<String, SiteOptions>,
    pub site_vr_defaults: BTreeMap<String, VrConfig>,
    pub encoding: EncodingConfig,
    pub ffmpeg: FfmpegTuning,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            config_dir: ".".into(),
            downloads_dir: "downloads".into(),
            ffmpeg_path: "ffmpeg".into(),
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
            enable_preview_capture: true,
            thumbnail_enabled: true,
            thumbnail_width: 1280,
            thumbnail_columns: 4,
            thumbnail_rows: 4,
            site_options: BTreeMap::new(),
            site_vr_defaults: BTreeMap::new(),
            encoding: EncodingConfig::default(),
            ffmpeg: FfmpegTuning::default(),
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
