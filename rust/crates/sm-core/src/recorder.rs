//! Recorder contract shared by `sm-app` (bot loop) and `sm-recorder`.

use crate::site::{SitePlugin, StreamSource};
use crate::{PreviewFrame, RecordingStats, VrConfig};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
pub struct RecordRequest {
    pub source: StreamSource,
    /// Plugin, for playlist rewrites and fresh master URLs.
    pub site: Arc<dyn SitePlugin>,
    /// Final output path including extension.
    pub output: PathBuf,
    pub vr: VrConfig,
    pub cancel: CancellationToken,
    /// Hook the recorder calls for every event. Must not block.
    pub events: Arc<dyn Fn(RecorderEvent) + Send + Sync>,
}

#[derive(Debug, Clone)]
pub enum RecorderEvent {
    Started { file: PathBuf },
    Stats(RecordingStats),
    /// Actual stream resolution seen in the bitstream.
    Resolution { width: u32, height: u32 },
    /// New low-res preview frame (also pre-encoded as JPEG).
    Preview(PreviewFrame),
    /// Size/duration chunk boundary reached; the bot loop should start a
    /// new file immediately.
    ChunkBoundary,
    Log { level: tracing::Level, message: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordOutcome {
    /// Stream ended normally (model went offline / playlist ended).
    Ended,
    /// Cancelled by the user / shutdown.
    Cancelled,
    /// Chunk boundary: restart recording at once.
    Chunk,
    /// Failed (network, ffmpeg, etc.).
    Failed,
}
