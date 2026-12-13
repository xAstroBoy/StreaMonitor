//! Native GUI (eframe/egui). Consumes `sm_core::control::Control`.
//!
//! Design rules, in answer to "the UI is laggy":
//! * the UI thread never awaits and never does I/O: it reads
//!   `Control::snapshot()` (only when an event marked it stale, at most
//!   ~10 times a second) and draws from that cached state;
//! * every action runs on the tokio runtime and reports back as a toast;
//! * repaints happen on input, on coalesced manager events and once a
//!   second for the clocks, not continuously;
//! * lists are virtualized, so cost follows what is on screen, not how
//!   many models exist;
//! * preview images are converted and scaled off-thread and uploaded only
//!   when a visible tile's `preview_version` changed; site preview images
//!   for live-but-not-recording models are downloaded off-thread, only for
//!   visible tiles, and cached on disk together with the last frame of
//!   every recording.
//!
//! UI preferences (view, sort, filters, column widths, theme, window
//! geometry) are kept in `gui_prefs.json` next to the configuration.

mod app;
mod audio;
mod bridge;
mod dialogs;
mod fetch;
mod prefs;
pub mod selftest;
mod settings;
#[cfg(test)]
mod tests;
mod textures;
mod theme;
mod tray;
mod util;
mod views;

use sm_core::control::Control;
use std::sync::Arc;

/// One block of live audio: interleaved f32 stereo at 48 kHz.
pub type AudioChunk = Arc<[f32]>;

/// Source of live audio for the large preview. The default is
/// `Control::live_audio`; `GuiOptions::audio` replaces it.
pub trait AudioTap: Send + Sync + 'static {
    /// Subscribe to a bot's audio (`bot_id` as in `BotState::id`). `None`
    /// when the bot is not recording or audio is not available. Dropping
    /// the receiver unsubscribes.
    fn subscribe_audio(&self, bot_id: &str) -> Option<tokio::sync::broadcast::Receiver<AudioChunk>>;
}

/// Downloads a site's preview image for bots that are live but not being
/// recorded. Blocking: it is only ever called on the tokio blocking pool,
/// a few calls at a time, and only for tiles that are on screen.
pub trait ImageFetcher: Send + Sync + 'static {
    /// The encoded image (JPEG, PNG or WebP) at `url` (http or https).
    fn fetch(&self, url: &str) -> anyhow::Result<Vec<u8>>;
}

#[derive(Clone)]
pub struct GuiOptions {
    /// Live audio provider. `None`: `Control::live_audio`.
    pub audio: Option<Arc<dyn AudioTap>>,
    /// Source of site preview images. `None` uses the built-in HTTP client
    /// (direct connection, no proxy); pass one to route the downloads
    /// through the application's own HTTP stack.
    pub images: Option<Arc<dyn ImageFetcher>>,
    /// How often a visible tile's site preview is downloaded again.
    pub site_preview_refresh: std::time::Duration,
    /// Where `gui_prefs.json` and the thumbnail cache live. `None` uses
    /// `AppConfig::config_dir` (in a dry run: nothing is written).
    pub data_dir: Option<std::path::PathBuf>,
    /// Call `Control::shutdown()` and wait for it before the window closes.
    pub shutdown_on_exit: bool,
    /// Create the tray icon.
    pub tray: bool,
    /// Start hidden in the tray (`--minimized`, e.g. when launched at login).
    pub start_minimized: bool,
    pub title: String,
    /// Leave the OS alone: do not open browsers or folders, write the
    /// clipboard or touch the autostart registry key. For tests and demos.
    pub dry_run: bool,
    /// Scripted run used by `examples/mock_gui --selftest`.
    pub selftest: Option<selftest::SelfTestConfig>,
}

impl Default for GuiOptions {
    fn default() -> Self {
        Self {
            audio: None,
            images: None,
            site_preview_refresh: textures::DEFAULT_REMOTE_REFRESH,
            data_dir: None,
            shutdown_on_exit: true,
            tray: true,
            start_minimized: false,
            title: "StreaMonitor".into(),
            dry_run: false,
            selftest: None,
        }
    }
}

impl GuiOptions {
    /// Directory for the GUI's own files, if it may write any.
    pub(crate) fn data_dir_for(&self, cfg: &sm_core::config::AppConfig) -> Option<std::path::PathBuf> {
        match &self.data_dir {
            Some(d) => Some(d.clone()),
            None if self.dry_run || self.selftest.is_some() => None,
            None if cfg.config_dir.as_os_str().is_empty() => None,
            None => Some(cfg.config_dir.clone()),
        }
    }
}

/// Run the GUI on the calling thread (must be the main thread) until the
/// window is closed.
pub fn run(ctl: Arc<dyn Control>, rt: tokio::runtime::Handle) -> anyhow::Result<()> {
    run_with(ctl, rt, GuiOptions::default())
}

/// Blocking native error box, for failures before or outside the window.
pub fn show_error_dialog(title: &str, text: &str) {
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title(title)
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// Live audio straight from the control surface (`Control::live_audio`).
struct ControlAudio(Arc<dyn Control>);

impl AudioTap for ControlAudio {
    fn subscribe_audio(&self, bot_id: &str) -> Option<tokio::sync::broadcast::Receiver<AudioChunk>> {
        self.0.live_audio(bot_id)
    }
}

pub fn run_with(ctl: Arc<dyn Control>, rt: tokio::runtime::Handle, mut opts: GuiOptions) -> anyhow::Result<()> {
    use eframe::egui;

    if opts.audio.is_none() {
        opts.audio = Some(Arc::new(ControlAudio(Arc::clone(&ctl))));
    }

    let cfg = ctl.config();
    let start_hidden = (cfg.incognito_mode || opts.start_minimized) && opts.tray && opts.selftest.is_none();
    // Window geometry from the last run.
    let geom = opts.data_dir_for(&cfg).and_then(|d| prefs::Prefs::load(&d.join(prefs::FILE_NAME)).window).unwrap_or_default();
    let mut viewport = egui::ViewportBuilder::default()
        .with_title(opts.title.clone())
        .with_inner_size([geom.w.max(1000.0), geom.h.max(520.0)])
        .with_min_inner_size([1000.0, 520.0])
        .with_maximized(geom.maximized)
        .with_visible(!start_hidden);
    if let Some(pos) = geom.restorable_pos() {
        viewport = viewport.with_position(pos);
    }
    if let Some(icon) = tray::window_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let native = eframe::NativeOptions {
        viewport,
        vsync: true,
        // The UI is flat 2D: no depth, stencil or MSAA buffers.
        depth_buffer: 0,
        stencil_buffer: 0,
        multisampling: 0,
        ..Default::default()
    };
    let title = opts.title.clone();
    eframe::run_native(
        &title,
        native,
        Box::new(move |cc| Ok(Box::new(app::App::new(cc, ctl, rt, opts, start_hidden)))),
    )
    .map_err(|e| anyhow::anyhow!("GUI failed: {e}"))
}
