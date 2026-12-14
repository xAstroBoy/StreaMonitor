//! Control surface of the running monitor. `sm-app`'s BotManager
//! implements it; the web server and the native GUI only use this trait,
//! so neither depends on manager internals.

use crate::config::AppConfig;
use crate::recorder::{LiveAudio, LiveViewGuard};
use crate::{BotState, CrossRegisterGroup, ModelGroupState, PreviewFrame};
use async_trait::async_trait;
use serde::Serialize;

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiskUsage {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub download_dir_bytes: u64,
    pub file_count: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SiteSummary {
    pub name: String,
    pub slug: String,
    pub color: u32,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportResult {
    pub imported: u32,
    pub skipped: u32,
    pub failed: u32,
    pub errors: Vec<String>,
}

/// Change notification. Consumers re-read state through `snapshot()`; the
/// event only says what to refresh.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ManagerEvent {
    BotAdded { id: String },
    BotRemoved { id: String },
    BotChanged { id: String },
    RecordingStarted { id: String, file: String },
    RecordingStopped { id: String, file: String },
    GroupsChanged,
    ConfigSaved,
    Log { level: String, target: String, message: String, ts_ms: i64 },
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub bots: Vec<BotState>,
    pub groups: Vec<CrossRegisterGroup>,
    pub group_states: Vec<ModelGroupState>,
}

/// Errors are human-readable strings for display.
pub type CtlResult<T = ()> = Result<T, String>;

#[async_trait]
pub trait Control: Send + Sync + 'static {
    /// Cheap, never blocks for long (clone of cached state).
    fn snapshot(&self) -> Snapshot;
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ManagerEvent>;
    fn sites(&self) -> Vec<SiteSummary>;

    async fn add_bot(&self, username: &str, site: &str, auto_start: bool) -> CtlResult;
    async fn remove_bot(&self, username: &str, site: &str) -> CtlResult;
    async fn start_bot(&self, username: &str, site: &str) -> CtlResult;
    async fn stop_bot(&self, username: &str, site: &str) -> CtlResult;
    async fn restart_bot(&self, username: &str, site: &str) -> CtlResult;
    async fn resync_bot(&self, username: &str, site: &str) -> CtlResult<String>;
    async fn edit_bot(&self, old_user: &str, old_site: &str, new_user: &str, new_site: &str) -> CtlResult;
    async fn set_use_proxy(&self, username: &str, site: &str, use_proxy: bool) -> CtlResult;
    async fn move_to_unprocessed(&self, username: Option<&str>, site: Option<&str>) -> CtlResult<String>;
    async fn start_all(&self) -> CtlResult;
    async fn stop_all(&self) -> CtlResult;
    async fn resync_all(&self) -> CtlResult<String>;

    async fn create_group(&self, name: &str, members: Vec<(String, String)>) -> CtlResult;
    async fn remove_group(&self, name: &str) -> CtlResult;
    async fn add_to_group(&self, name: &str, site: &str, username: &str) -> CtlResult;
    async fn remove_from_group(&self, name: &str, site: &str, username: &str) -> CtlResult;
    async fn set_primary_pairing(&self, name: &str, idx: usize) -> CtlResult;
    async fn start_group(&self, name: &str) -> CtlResult;
    async fn stop_group(&self, name: &str) -> CtlResult;

    fn config(&self) -> AppConfig;
    async fn set_config(&self, cfg: AppConfig) -> CtlResult;
    async fn import_python_config(&self, json: &str) -> CtlResult<ImportResult>;
    async fn disk_usage(&self) -> DiskUsage;

    /// Latest live preview frame for a bot, if newer than `since_version`.
    fn preview(&self, bot_id: &str, since_version: u64) -> Option<PreviewFrame>;
    /// Wait up to `timeout_ms` for a frame newer than `since_version`.
    async fn wait_preview(&self, bot_id: &str, since_version: u64, timeout_ms: u64) -> Option<PreviewFrame>;

    /// Ask for the smooth live view of a bot (every frame, up to 30 fps,
    /// with audio) for as long as the guard is held. Without viewers a
    /// recording only produces the low-rate tile preview.
    fn live_view(&self, _bot_id: &str) -> LiveViewGuard {
        LiveViewGuard::default()
    }
    /// Next frame for a large live view: frames of the live tier while it
    /// runs, tile frames otherwise. Versions are of this stream only; do
    /// not mix them with those of `preview`.
    async fn wait_live_frame(&self, bot_id: &str, since_version: u64, timeout_ms: u64) -> Option<PreviewFrame> {
        self.wait_preview(bot_id, since_version, timeout_ms).await
    }
    /// Audio of the live view (only flows while someone holds a
    /// `live_view` guard).
    fn live_audio(&self, _bot_id: &str) -> Option<tokio::sync::broadcast::Receiver<LiveAudio>> {
        None
    }

    /// Where browser-extension sign-in requests wait for the user's click
    /// (filed by the web server, shown by the desktop window). `None`:
    /// this control surface cannot approve anything.
    fn approvals(&self) -> Option<std::sync::Arc<crate::approvals::Approvals>> {
        None
    }

    /// Recent log lines (ring buffer) for the log views.
    fn recent_logs(&self, max: usize) -> Vec<ManagerEvent>;
    async fn shutdown(&self);
}
