//! Seam between the bot loop and the recorder crate, so the loop can be
//! driven by a scripted recorder in tests.

use async_trait::async_trait;
use sm_core::config::AppConfig;
use sm_core::recorder::{RecordOutcome, RecordRequest};
use std::path::{Path, PathBuf};

#[async_trait]
pub trait Recorder: Send + Sync + 'static {
    /// Record one stream until it ends, fails, hits a chunk boundary or is
    /// cancelled.
    async fn record(&self, cfg: &AppConfig, req: RecordRequest) -> RecordOutcome;
    /// Build the contact sheet for a finished recording.
    async fn generate_thumbnail(&self, cfg: &AppConfig, video: &Path) -> anyhow::Result<PathBuf>;
}

/// The real recorder (`sm-recorder`).
pub struct NativeRecorder;

#[async_trait]
impl Recorder for NativeRecorder {
    async fn record(&self, cfg: &AppConfig, req: RecordRequest) -> RecordOutcome {
        sm_recorder::record(cfg, req).await
    }
    async fn generate_thumbnail(&self, cfg: &AppConfig, video: &Path) -> anyhow::Result<PathBuf> {
        sm_recorder::generate_thumbnail(cfg, video).await
    }
}
