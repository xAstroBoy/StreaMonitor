//! StreaMonitor recorder: native HLS recording with an in-process muxer
//! (sm-media), the external N_m3u8DL-RE recorder, live previews, contact
//! sheets and in-place Matroska metadata editing.
//!
//! Entry points:
//! - [`record`] / [`record_with`]: record one stream.
//! - [`generate_thumbnail`] / [`contact_sheet`]: contact sheet of a file.
//! - [`mkv_edit`], [`media`]: post-processing helpers.

pub mod feeder;
pub mod fmp4;
pub mod http;
pub mod live;
pub mod logic;
pub mod m3u8;
pub mod media;
pub mod mkv_edit;
pub mod nm3u8dl;
mod recorder;
pub mod session;
pub mod thumbnail;

pub use session::{MediaInfo, PreviewOptions};
pub use live::LiveOptions;
pub use http::{Denial, FetchResponse, Fetcher, NetFetcher, ReqwestFetcher, SiteFetcher};
pub use recorder::{part_path, AudioSink, RecorderOptions};
pub use thumbnail::{contact_sheet, contact_sheet_with_cancel, SheetFormat, SheetInfo, SheetOptions};

use sm_core::config::AppConfig;
use sm_core::recorder::{RecordOutcome, RecordRequest};
use std::path::{Path, PathBuf};

/// Record one stream until it ends, fails, hits a chunk boundary or is
/// cancelled. Emits progress through `req.events`.
pub async fn record(cfg: &AppConfig, req: RecordRequest) -> RecordOutcome {
    record_with(cfg, req, RecorderOptions::default()).await
}

/// [`record`] with explicit options (preview settings, HTTP client, live
/// audio sink).
///
/// Sites that prefer the external recorder get N_m3u8DL-RE when it is
/// installed, previews are disabled (it cannot provide them) and files are
/// not chunked by size; everything else uses the built-in recorder.
pub async fn record_with(cfg: &AppConfig, req: RecordRequest, opts: RecorderOptions) -> RecordOutcome {
    apply_decoder_setting(cfg);
    let preview_wanted = opts.preview.as_ref().map(|p| p.enabled).unwrap_or(cfg.enable_preview_capture);
    if req.site.info().prefer_external_recorder && !preview_wanted && opts.audio.is_none() && cfg.recording_mode != 1 {
        let binary = cfg.n_m3u8dl_path.clone();
        if tokio::task::spawn_blocking(move || nm3u8dl::is_available(&binary)).await.unwrap_or(false) {
            return nm3u8dl::record(cfg, req).await;
        }
    }
    recorder::run(cfg, req, opts).await
}

/// Apply `AppConfig::video_decoder` (auto | gpu | cpu) to every in-process
/// decoder created from now on. Cheap; called whenever a config arrives.
pub fn apply_decoder_setting(cfg: &AppConfig) {
    sm_decode::set_decoder_preference(sm_decode::DecoderPreference::parse(&cfg.video_decoder));
}

/// Finish every `.mkv` below `dir` that a crash, a kill or a power cut left
/// unfinished (no index, unknown size), except the ones `skip` names (files
/// being recorded right now). Returns (file, outcome) for each one touched.
pub fn repair_unfinished(dir: &Path, skip: &dyn Fn(&Path) -> bool) -> Vec<(PathBuf, Result<(), String>)> {
    fn walk(dir: &Path, skip: &dyn Fn(&Path) -> bool, out: &mut Vec<(PathBuf, Result<(), String>)>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, skip, out);
                continue;
            }
            let is_mkv = p.extension().is_some_and(|x| x.eq_ignore_ascii_case("mkv"));
            // A file written in the last 2 minutes may be a live recording
            // (they write every couple of seconds): never touch it.
            let quiet = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(120));
            if !is_mkv || !quiet || skip(&p) || !sm_media::is_unfinished(&p) {
                continue;
            }
            let r = std::panic::catch_unwind(|| sm_media::repair(&p))
                .map_err(|_| "repair panicked".to_string())
                .and_then(|r| r.map(|_| ()).map_err(|e| e.to_string()));
            out.push((p, r));
        }
    }
    let mut out = Vec::new();
    walk(dir, skip, &mut out);
    out
}

/// Path of the contact sheet that belongs to `video`: `name.thumb.jpg`.
pub fn thumbnail_path(video: &Path) -> PathBuf {
    video.with_extension("thumb.jpg")
}

/// Build a contact-sheet thumbnail next to a finished recording, with the
/// layout from `AppConfig::thumbnail_*`.
pub async fn generate_thumbnail(cfg: &AppConfig, video: &Path) -> anyhow::Result<PathBuf> {
    apply_decoder_setting(cfg);
    let video = video.to_path_buf();
    let output = thumbnail_path(&video);
    let opts = SheetOptions::from_config(cfg);
    let info = tokio::task::spawn_blocking(move || contact_sheet(&video, &output, &opts)).await??;
    Ok(info.path)
}
