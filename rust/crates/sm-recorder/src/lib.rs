//! HLS recorder. (recorder agent)
use sm_core::config::AppConfig;
use sm_core::recorder::{RecordOutcome, RecordRequest};

/// Record one stream until it ends, fails, hits a chunk boundary or is
/// cancelled. Emits progress through `req.events`.
pub async fn record(_cfg: &AppConfig, _req: RecordRequest) -> RecordOutcome {
    RecordOutcome::Failed
}

/// Build a contact-sheet thumbnail next to a finished recording.
pub async fn generate_thumbnail(_cfg: &AppConfig, _video: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    anyhow::bail!("not implemented")
}
