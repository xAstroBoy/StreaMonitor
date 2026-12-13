//! Core type definitions (port of src/core/types.h).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::Instant;

/// Model status. Numeric values match the C++/Python versions so
/// config.json stays compatible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(into = "i32", try_from = "i32")]
#[repr(i32)]
pub enum Status {
    Unknown = 1,
    NotRunning = 2,
    Error = 3,
    ConnectionError = 4,
    Restricted = 1403,
    Online = 100,
    Public = 200,
    NotExist = 400,
    Private = 403,
    Offline = 404,
    LongOffline = 410,
    Deleted = 444,
    RateLimit = 429,
    Cloudflare = 503,
}

impl From<Status> for i32 {
    fn from(s: Status) -> i32 {
        s as i32
    }
}

impl TryFrom<i32> for Status {
    type Error = String;
    fn try_from(v: i32) -> Result<Self, String> {
        use Status::*;
        Ok(match v {
            1 => Unknown,
            2 => NotRunning,
            3 => Status::Error,
            4 => ConnectionError,
            1403 => Restricted,
            100 => Online,
            200 => Public,
            400 => NotExist,
            403 => Private,
            404 => Offline,
            410 => LongOffline,
            444 => Deleted,
            429 => RateLimit,
            503 => Cloudflare,
            _ => Unknown,
        })
    }
}

impl Status {
    pub fn as_str(self) -> &'static str {
        use Status::*;
        match self {
            Unknown => "Unknown",
            NotRunning => "Not Running",
            Status::Error => "Error",
            ConnectionError => "Connection Error",
            Restricted => "Restricted",
            Online => "Online",
            Public => "Channel online",
            NotExist => "Nonexistent user",
            Private => "Private show",
            Offline => "No stream",
            LongOffline => "Long offline",
            Deleted => "Deleted account",
            RateLimit => "Rate limited",
            Cloudflare => "Cloudflare",
        }
    }
    pub fn is_recordable(self) -> bool {
        matches!(self, Status::Public | Status::Online)
    }
    pub fn is_temporary_error(self) -> bool {
        matches!(
            self,
            Status::Error | Status::ConnectionError | Status::RateLimit | Status::Cloudflare
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(into = "i32", from = "i32")]
pub enum Gender {
    #[default]
    Unknown = 0,
    Female = 1,
    Male = 2,
    Couple = 3,
    TransWoman = 5,
    TransMan = 6,
    Trans = 7,
    FemaleCouple = 9,
    MaleCouple = 10,
}
impl From<Gender> for i32 {
    fn from(g: Gender) -> i32 {
        g as i32
    }
}
impl From<i32> for Gender {
    fn from(v: i32) -> Self {
        use Gender::*;
        match v {
            1 => Female,
            2 => Male,
            3 => Couple,
            5 => TransWoman,
            6 => TransMan,
            7 => Trans,
            9 => FemaleCouple,
            10 => MaleCouple,
            _ => Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolutionPref {
    #[default]
    Closest,
    Exact,
    ExactOrLeastHigher,
    ExactOrHighestLower,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ContainerFormat {
    #[default]
    Mkv,
    Mp4,
    Ts,
}
impl ContainerFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mkv => ".mkv",
            Self::Mp4 => ".mp4",
            Self::Ts => ".ts",
        }
    }
    pub fn ff_format(self) -> &'static str {
        match self {
            Self::Mkv => "matroska",
            Self::Mp4 => "mp4",
            Self::Ts => "mpegts",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VrProjection {
    #[default]
    None,
    Fisheye180,
    Equirect360,
    Equirect180,
    Cubemap,
    Eac,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VrStereoMode {
    #[default]
    Mono,
    SideBySide,
    TopBottom,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VrConfig {
    pub projection: VrProjection,
    pub stereo_mode: VrStereoMode,
    pub fov: i32,
    pub embed_metadata: bool,
    pub custom_tags: BTreeMap<String, String>,
}
impl Default for VrConfig {
    fn default() -> Self {
        Self {
            projection: VrProjection::None,
            stereo_mode: VrStereoMode::Mono,
            fov: 180,
            embed_metadata: true,
            custom_tags: BTreeMap::new(),
        }
    }
}
impl VrConfig {
    pub fn is_vr(&self) -> bool {
        self.projection != VrProjection::None
    }
}

/// One tracked model, persisted in config.json.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct ModelConfig {
    pub site: String,
    pub username: String,
    pub running: bool,
    #[serde(rename = "status")]
    pub last_status: Status,
    pub recording: bool,
    pub gender: Gender,
    pub country: String,
    pub cross_register_group: String,
    pub vr_config: VrConfig,
    pub use_proxy: bool,
}
impl Default for ModelConfig {
    fn default() -> Self {
        Self {
            site: String::new(),
            username: String::new(),
            running: true,
            last_status: Status::Offline,
            recording: false,
            gender: Gender::Unknown,
            country: String::new(),
            cross_register_group: String::new(),
            vr_config: VrConfig::default(),
            use_proxy: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CrossRegisterGroup {
    pub group_name: String,
    /// (site, username) pairs
    pub members: Vec<(String, String)>,
    pub link_recording: bool,
    pub link_status: bool,
}

/// Small decoded preview frame (RGBA). Used for live tiles.
#[derive(Debug, Clone, Default)]
pub struct PreviewFrame {
    pub rgba: bytes::Bytes,
    pub width: u32,
    pub height: u32,
    pub version: u64,
    /// Pre-encoded JPEG of the same frame, shared with the web server so
    /// each viewer does not re-encode it.
    pub jpeg: Option<bytes::Bytes>,
    /// Media time of the frame in milliseconds, when known. Frames of the
    /// live tier carry it so that viewers can pace playback by it.
    pub pts_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingStats {
    pub bytes_written: u64,
    pub segments_recorded: u32,
    pub stalls_detected: u32,
    pub restarts_performed: u32,
    pub current_speed: f64,
    pub recording_width: u32,
    pub recording_height: u32,
    /// Seconds since the recording started (0 when not recording).
    pub duration_sec: u64,
    pub current_file: String,
    #[serde(skip)]
    pub started: Option<Instant>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HlsVariant {
    pub url: String,
    pub width: u32,
    pub height: u32,
    pub bandwidth: u64,
    pub codecs: String,
    pub audio_group_id: String,
    pub frame_rate: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderType {
    #[default]
    Copy,
    X265,
    X264,
    NvencHevc,
    NvencH264,
}
impl EncoderType {
    pub fn ffmpeg_name(self) -> Option<&'static str> {
        match self {
            Self::Copy => None,
            Self::X265 => Some("libx265"),
            Self::X264 => Some("libx264"),
            Self::NvencHevc => Some("hevc_nvenc"),
            Self::NvencH264 => Some("h264_nvenc"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct EncodingConfig {
    pub encoder: EncoderType,
    pub enable_cuda: bool,
    pub crf: i32,
    pub preset: String,
    pub audio_bitrate: i32,
    pub copy_audio: bool,
    pub max_width: u32,
    pub max_height: u32,
    pub threads: u32,
}
impl Default for EncodingConfig {
    fn default() -> Self {
        Self {
            encoder: EncoderType::Copy,
            enable_cuda: false,
            crf: 23,
            preset: "medium".into(),
            audio_bitrate: 128,
            copy_audio: true,
            max_width: 0,
            max_height: 0,
            threads: 0,
        }
    }
}

/// Snapshot of one bot's observable state (port of BotState).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BotState {
    pub id: String,
    pub username: String,
    pub site_name: String,
    pub site_slug: String,
    pub status: Status,
    pub prev_status: Status,
    pub running: bool,
    pub recording: bool,
    pub quitting: bool,
    pub mobile: bool,
    pub gender: Gender,
    pub country: String,
    pub website_url: String,
    pub preview_url: String,
    pub group_name: String,
    pub room_id: String,
    pub consecutive_errors: u32,
    pub file_count: u32,
    pub total_bytes: u64,
    pub current_file: String,
    /// Unix ms of the last status change.
    pub last_status_change_ms: i64,
    pub recording_stats: RecordingStats,
    pub use_proxy: bool,
    pub last_error: String,
    pub last_http_code: u16,
    /// Version of the latest preview frame (0 = none). Clients use this to
    /// avoid re-fetching an unchanged thumbnail.
    pub preview_version: u64,
    /// The model is live but the recording waits for a free slot
    /// (`max_concurrent_recordings`).
    pub waiting_for_slot: bool,
}

impl BotState {
    pub fn new(site_name: &str, site_slug: &str, username: &str) -> Self {
        Self {
            id: bot_id(username, site_slug),
            username: username.into(),
            site_name: site_name.into(),
            site_slug: site_slug.into(),
            status: Status::NotRunning,
            prev_status: Status::Unknown,
            running: false,
            recording: false,
            quitting: false,
            mobile: false,
            gender: Gender::Unknown,
            country: String::new(),
            website_url: String::new(),
            preview_url: String::new(),
            group_name: String::new(),
            room_id: String::new(),
            consecutive_errors: 0,
            file_count: 0,
            total_bytes: 0,
            current_file: String::new(),
            last_status_change_ms: chrono::Utc::now().timestamp_millis(),
            recording_stats: RecordingStats::default(),
            use_proxy: false,
            last_error: String::new(),
            last_http_code: 0,
            preview_version: 0,
            waiting_for_slot: false,
        }
    }
}

pub fn bot_id(username: &str, site_slug: &str) -> String {
    format!("{username}_{site_slug}")
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PairingState {
    pub site: String,
    pub username: String,
    pub last_status: Option<Status>,
    pub mobile: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelGroupState {
    pub group_name: String,
    pub running: bool,
    pub recording: bool,
    pub active_pairing_idx: i32,
    pub active_site: String,
    pub active_username: String,
    pub active_status: Option<Status>,
    pub active_mobile: bool,
    pub pairings: Vec<PairingState>,
}
