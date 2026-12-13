//! Post-recording media utilities (port of the non-contact-sheet half of
//! src/utils/thumbnail_generator.cpp): validation, remuxing to a real
//! Matroska file, cover art, VR metadata and the "processed" tag.
//! Everything is in-process: sm-media reads and writes the containers,
//! sm-decode checks that frames decode.
//!
//! Everything here is blocking; call it from `spawn_blocking` in async code.

use crate::mkv_edit;
use crate::session::MediaInfo;
use sm_media::{OutputFormat, TrackKind};
use std::path::{Path, PathBuf};

pub use crate::mkv_edit::is_matroska as is_real_matroska;

/// Probe a file in-process.
pub fn probe(video: &Path) -> Result<MediaInfo, String> {
    crate::thumbnail::media_info(video).map_err(|e| e.to_string())
}

/// Packets of the first `max` from the start of `video`.
fn first_packets(video: &Path, max: usize) -> Result<(Vec<sm_media::TrackInfo>, Vec<sm_media::Packet>), String> {
    let mut r = sm_media::open_file(video).map_err(|e| format!("container cannot be read: {e}"))?;
    let tracks = r.tracks().to_vec();
    let mut packets = Vec::new();
    while packets.len() < max {
        match r.next_packet() {
            Ok(Some(p)) => packets.push(p),
            Ok(None) => break,
            Err(e) => return Err(format!("read error: {e}")),
        }
    }
    Ok((tracks, packets))
}

/// What strict file/DLNA players need: a readable container, a finite
/// duration, a video track with a decodable keyframe and, when requested,
/// a readable audio track. Also the gate every remuxed file must pass
/// before it may replace its source.
pub fn check_playback_ready(video: &Path, require_audio: bool) -> Result<MediaInfo, String> {
    let info = probe(video).map_err(|_| "container cannot be opened".to_string())?;
    if info.duration.is_none() {
        return Err("container duration/index is missing".into());
    }
    if !info.has_video {
        return Err("no playable video track was found".into());
    }
    if require_audio && !info.has_audio {
        return Err("required audio track is missing".into());
    }
    // A declared track is not enough: partial files can probe fine and
    // still hold no decodable keyframe or audio payload.
    let (tracks, packets) = first_packets(video, 3000)?;
    let vt = tracks.iter().find(|t| t.kind == TrackKind::Video).ok_or("no playable video track was found")?;
    if sm_decode::first_good_frame(vt, packets.iter().cloned(), packets.len()).is_none() {
        return Err("no decodable frame near the start".into());
    }
    if require_audio {
        let at = tracks.iter().find(|t| t.kind == TrackKind::Audio).ok_or("required audio track is missing")?;
        let mut dec = sm_decode::audio::AudioDecoder48k::for_track(at).ok_or("audio codec cannot be decoded")?;
        if !packets.iter().filter(|p| p.track == at.id).take(50).any(|p| !dec.decode(p).is_empty()) {
            return Err("no decodable audio near the start".into());
        }
    }
    Ok(info)
}

pub fn is_media_playback_ready(video: &Path, require_audio: bool) -> bool {
    check_playback_ready(video, require_audio).is_ok()
}

/// Missing finalization (no duration/index) or timestamp discontinuities
/// (backward jump or a gap over 10 s) within the first 5000 packets.
pub fn has_timestamp_issues(video: &Path) -> bool {
    match probe(video) {
        Ok(info) if info.duration.is_some() => {}
        _ => return true,
    }
    let Ok((tracks, packets)) = first_packets(video, 5000) else { return true };
    // Matroska stores presentation times only: reordered video frames step
    // back a little; real damage steps back further.
    let reorder = if mkv_edit::is_matroska(video) { 1.0 } else { 0.0 };
    let points = packets.iter().filter_map(|p| {
        let i = tracks.iter().position(|t| t.id == p.track)?;
        let t = &tracks[i];
        let ts = if reorder > 0.0 { p.pts } else { p.dts };
        Some((i, ts as f64 / t.timescale.max(1) as f64, t.kind == TrackKind::Video))
    });
    timestamp_jump(points, reorder)
}

/// `(track, seconds, video)` in file order -> true on a backward step
/// (beyond `reorder` seconds for video) or a gap over 10 s.
fn timestamp_jump(points: impl Iterator<Item = (usize, f64, bool)>, reorder: f64) -> bool {
    let mut last: Vec<Option<f64>> = Vec::new();
    for (idx, t, video) in points {
        if idx >= 64 {
            continue;
        }
        if last.len() <= idx {
            last.resize(idx + 1, None);
        }
        let tolerance = if video { reorder } else { 0.0 };
        if let Some(prev) = last[idx] {
            let diff = t - prev;
            if diff < -tolerance || diff > 10.0 {
                return true;
            }
        }
        last[idx] = Some(last[idx].map_or(t, |p| p.max(t)));
    }
    false
}

/// `stream_index,dts_time` lines -> true on a backward step or a gap > 10 s.
pub fn dts_discontinuity(csv: &str) -> bool {
    let points = csv.lines().filter_map(|line| {
        let mut f = line.trim().split(',');
        Some((f.next()?.parse::<usize>().ok()?, f.next()?.parse::<f64>().ok()?, false))
    });
    timestamp_jump(points, 0.0)
}

/// Move `temporary` over `destination`, keeping the old file until the
/// swap succeeded (rolled back on failure).
pub fn promote_verified_file(temporary: &Path, destination: &Path) -> std::io::Result<()> {
    let mut rollback = PathBuf::from(format!("{}.pre-mux", destination.display()));
    let mut n = 1;
    while rollback.exists() {
        rollback = PathBuf::from(format!("{}.pre-mux.{n}", destination.display()));
        n += 1;
    }
    let had = destination.exists();
    if had {
        std::fs::rename(destination, &rollback)?;
    }
    if let Err(e) = std::fs::rename(temporary, destination) {
        if had {
            let _ = std::fs::rename(&rollback, destination);
        }
        return Err(e);
    }
    if had {
        let _ = std::fs::remove_file(&rollback);
    }
    Ok(())
}

/// Stream-copy remux into a clean Matroska file with regenerated,
/// monotonic timestamps; cover art and tags of a Matroska source are kept.
/// The result is validated before it replaces `dest`; on failure nothing
/// is changed.
fn remux_to_mkv(src: &Path, dest: &Path) -> Result<(), String> {
    let tmp = dest.with_extension("remux.tmp.mkv");
    let _ = std::fs::remove_file(&tmp);
    let had_audio = probe(src).map(|i| i.has_audio).unwrap_or(false);
    let mut opts = sm_media::FileOptions { format: Some(OutputFormat::Matroska), ..Default::default() };
    opts.mkv.writing_app = format!("StreaMonitor {}", env!("CARGO_PKG_VERSION"));
    let done = sm_media::remux_files(&[src.to_path_buf()], &tmp, &opts).map_err(|e| e.to_string());
    if done.is_ok() && mkv_edit::is_matroska(src) {
        if let Err(e) = mkv_edit::copy_attachments_and_tags(src, &tmp) {
            tracing::warn!(target: "sm_recorder", "remux of {}: attachments/tags not copied: {e}", src.display());
        }
    }
    let verified = done.and_then(|_| check_playback_ready(&tmp, had_audio).map(|_| ()));
    if let Err(e) = verified {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("remux failed validation: {e}"));
    }
    promote_verified_file(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot replace {}: {e}", dest.display())
    })
}

/// Fix timestamp discontinuities / missing index by remuxing in place.
pub fn fix_timestamps(video: &Path) -> Result<(), String> {
    remux_to_mkv(video, video)
}

/// Make sure `video` is a real Matroska file:
/// - `.mkv` with an EBML header: returned as is;
/// - `.mkv` that is something else inside: remuxed in place;
/// - any other extension: a `.mkv` is created alongside (original kept).
pub fn ensure_real_mkv(video: &Path) -> Result<PathBuf, String> {
    let is_mkv_name = video.extension().is_some_and(|e| e.eq_ignore_ascii_case("mkv"));
    if is_mkv_name {
        if !mkv_edit::is_matroska(video) {
            remux_to_mkv(video, video)?;
        }
        return Ok(video.to_path_buf());
    }
    let dest = video.with_extension("mkv");
    remux_to_mkv(video, &dest)?;
    Ok(dest)
}

/// VR content by path: a `[..VR]` bracket tag (e.g. `[SCVR]`) or a folder
/// named `VR` (but not `NO VR`).
pub fn is_vr_from_path(video: &Path) -> bool {
    let lower = video.to_string_lossy().to_lowercase().replace('\\', "/");
    let mut rest = lower.as_str();
    while let Some(open) = rest.find('[') {
        let after = &rest[open..];
        if let Some(close) = after.find(']') {
            if close >= 3 && after[..close].ends_with("vr") {
                return true;
            }
        }
        rest = &rest[open + 1..];
    }
    let norm = if lower.starts_with('/') { lower.clone() } else { format!("/{lower}") };
    norm.contains("/vr/")
}

pub fn has_cover_art(video: &Path) -> bool {
    if mkv_edit::is_matroska(video) {
        if let Ok(v) = mkv_edit::has_cover_art(video) {
            return v;
        }
    }
    probe(video).map(|i| i.has_cover).unwrap_or(false)
}

/// Embed a JPEG as cover art, in place, and add VR 180 SBS metadata when
/// the path says the recording is VR. Non-Matroska input is remuxed to
/// `.mkv` first. Returns the Matroska file that now carries the cover.
pub fn embed_thumbnail_in_mkv(video: &Path, jpeg: &Path) -> Result<PathBuf, String> {
    let data = std::fs::read(jpeg).map_err(|e| format!("cannot read {}: {e}", jpeg.display()))?;
    let mkv = ensure_real_mkv(video)?;
    mkv_edit::set_cover_art(&mkv, &data).map_err(|e| format!("cover art: {e}"))?;
    if is_vr_from_path(&mkv) {
        inject_vr_spatial_metadata(&mkv)?;
    }
    Ok(mkv)
}

/// StereoMode=1 + equirectangular projection on the first video track.
/// Idempotent, in place.
pub fn inject_vr_spatial_metadata(mkv: &Path) -> Result<(), String> {
    match mkv_edit::set_vr180_sbs(mkv) {
        Ok(true) => Ok(()),
        Ok(false) => Err("no video track found".into()),
        Err(e) => Err(e.to_string()),
    }
}

/// Name/description DLNA players expect on the cover attachment.
pub fn fix_cover_attachment_metadata(mkv: &Path) -> bool {
    mkv_edit::fix_cover_meta(mkv).unwrap_or(false)
}

/// Global tag `THUMBNAILED` present?
pub fn has_processed_tag(video: &Path) -> bool {
    mkv_edit::is_matroska(video) && matches!(mkv_edit::read_tag(video, "THUMBNAILED"), Ok(Some(_)))
}

/// Write `THUMBNAILED=done`, in place. Idempotent.
pub fn write_processed_tag(mkv: &Path) -> bool {
    mkv_edit::is_matroska(mkv) && mkv_edit::write_tag(mkv, "THUMBNAILED", "done").is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vr_paths() {
        assert!(is_vr_from_path(Path::new(r"D:\dl\model [SCVR]\a.mkv")));
        assert!(is_vr_from_path(Path::new("/media/VR/model/a.mkv")));
        assert!(is_vr_from_path(Path::new("VR/a.mkv")));
        assert!(!is_vr_from_path(Path::new("/media/NO VR/model [SC]/a.mkv")));
        assert!(!is_vr_from_path(Path::new("/media/vrchat/model [SC]/a.mkv")));
        assert!(!is_vr_from_path(Path::new("/media/model [SC]/vr.mkv")));
    }

    #[test]
    fn dts_checks() {
        assert!(!dts_discontinuity("0,0.000\n1,0.010\n0,0.033\n1,0.031\n0,0.066\n"));
        assert!(dts_discontinuity("0,1.0\n0,0.5\n"), "backward step");
        assert!(dts_discontinuity("0,1.0\n1,1.0\n0,12.5\n"), "gap over 10 s");
        assert!(!dts_discontinuity("0,N/A\ngarbage\n"));
        // reordered video presentation times are not a discontinuity
        let reordered = [(0usize, 0.0, true), (0, 0.1, true), (0, 0.033, true), (0, 0.066, true), (0, 0.2, true)];
        assert!(!timestamp_jump(reordered.into_iter(), 1.0));
        assert!(timestamp_jump(reordered.into_iter(), 0.0));
    }
}
