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
    /// Viewers of the smooth live view. While there is at least one, the
    /// recorder also emits [`RecorderEvent::Live`] and
    /// [`RecorderEvent::LiveAudio`].
    pub live: LiveDemand,
}

/// Interleaved stereo f32 samples at 48 kHz.
pub type LiveAudio = Arc<[f32]>;

/// Counts the viewers of one bot's smooth live view. Cloning shares the
/// counter.
#[derive(Clone)]
pub struct LiveDemand {
    viewers: Arc<tokio::sync::watch::Sender<usize>>,
}

impl Default for LiveDemand {
    fn default() -> Self {
        Self { viewers: Arc::new(tokio::sync::watch::channel(0).0) }
    }
}

impl LiveDemand {
    pub fn new() -> Self {
        Self::default()
    }
    /// Register a viewer until the guard is dropped.
    pub fn acquire(&self) -> LiveViewGuard {
        self.viewers.send_modify(|n| *n += 1);
        LiveViewGuard(Some(self.viewers.clone()))
    }
    pub fn viewers(&self) -> usize {
        *self.viewers.borrow()
    }
    /// Receiver that changes whenever a viewer comes or goes.
    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<usize> {
        self.viewers.subscribe()
    }
}

/// One viewer of a live view; dropping it ends the viewing. The default
/// value is not attached to anything.
#[derive(Default)]
pub struct LiveViewGuard(Option<Arc<tokio::sync::watch::Sender<usize>>>);

impl Drop for LiveViewGuard {
    fn drop(&mut self) {
        if let Some(v) = self.0.take() {
            v.send_modify(|n| *n = n.saturating_sub(1));
        }
    }
}

#[derive(Debug, Clone)]
pub enum RecorderEvent {
    Started { file: PathBuf },
    Stats(RecordingStats),
    /// Actual stream resolution seen in the bitstream.
    Resolution { width: u32, height: u32 },
    /// New low-res preview frame (also pre-encoded as JPEG).
    Preview(PreviewFrame),
    /// Frame of the smooth live view (JPEG only, with `pts_ms`), emitted
    /// at the moment it should be shown. Only while `RecordRequest::live`
    /// has viewers.
    Live(PreviewFrame),
    /// Audio of the smooth live view, released in step with `Live`.
    LiveAudio(LiveAudio),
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
