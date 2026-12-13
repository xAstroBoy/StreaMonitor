//! Post-recording media utilities (port of the non-contact-sheet half of
//! src/utils/thumbnail_generator.cpp): validation, remuxing to a real
//! Matroska file, cover art, VR metadata and the "processed" tag.
//!
//! Everything here is blocking; call it from `spawn_blocking` in async code.

use crate::ffmpeg::{self, MediaInfo};
use crate::mkv_edit;
use std::path::{Path, PathBuf};
use std::process::Stdio;

pub use crate::mkv_edit::is_matroska as is_real_matroska;

fn strings(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

/// `ffprobe` next to the configured ffmpeg, else from PATH.
fn ffprobe_path(ffmpeg: &Path) -> PathBuf {
    let name = if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" };
    match ffmpeg.parent().map(|d| d.join(name)) {
        Some(p) if p.is_file() => p,
        _ => PathBuf::from("ffprobe"),
    }
}

/// What strict file/DLNA players need: a readable container, a finite
/// duration, a video track with a decodable keyframe and, when requested,
/// a readable audio track. Also the gate every remuxed file must pass
/// before it may replace its source.
pub fn check_playback_ready(ffmpeg: &Path, video: &Path, require_audio: bool) -> Result<MediaInfo, String> {
    let info = ffmpeg::probe(ffmpeg, video).map_err(|_| "container cannot be opened".to_string())?;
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
    let mut args = strings(&["-v", "error", "-i"]);
    args.push(video.to_string_lossy().into_owned());
    args.extend(strings(&["-map", "0:v:0", "-frames:v", "1"]));
    if require_audio {
        args.extend(strings(&["-map", "0:a:0", "-frames:a", "1"]));
    }
    args.extend(strings(&["-f", "null", "-"]));
    let (ok, err) = ffmpeg::run_blocking(ffmpeg, &args);
    if !ok {
        return Err(format!("no decodable frame near the start ({err})"));
    }
    Ok(info)
}

pub fn is_media_playback_ready(ffmpeg: &Path, video: &Path, require_audio: bool) -> bool {
    check_playback_ready(ffmpeg, video, require_audio).is_ok()
}

/// Missing finalization (no duration/index) or DTS discontinuities
/// (backward jump or a gap over 10 s) within the first 5000 packets.
/// The packet check needs ffprobe; without it only finalization is checked.
pub fn has_timestamp_issues(ffmpeg: &Path, video: &Path) -> bool {
    match ffmpeg::probe(ffmpeg, video) {
        Ok(info) if info.duration.is_some() => {}
        _ => return true,
    }
    let out = std::process::Command::new(ffprobe_path(ffmpeg))
        .args(["-v", "error", "-read_intervals", "%+#5000", "-show_entries", "packet=stream_index,dts_time", "-of", "csv=p=0"])
        .arg(video)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else { return false };
    dts_discontinuity(&String::from_utf8_lossy(&out.stdout))
}

/// `stream_index,dts_time` lines -> true on a backward step or a gap > 10 s.
pub fn dts_discontinuity(csv: &str) -> bool {
    let mut last: Vec<Option<f64>> = Vec::new();
    for line in csv.lines() {
        let mut f = line.trim().split(',');
        let (Some(idx), Some(dts)) = (f.next().and_then(|v| v.parse::<usize>().ok()), f.next().and_then(|v| v.parse::<f64>().ok())) else { continue };
        if idx >= 64 {
            continue;
        }
        if last.len() <= idx {
            last.resize(idx + 1, None);
        }
        if let Some(prev) = last[idx] {
            let diff = dts - prev;
            if diff < 0.0 || diff > 10.0 {
                return true;
            }
        }
        last[idx] = Some(dts);
    }
    false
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
/// monotonic timestamps. The result is validated before it replaces
/// `dest`; on failure nothing is changed.
fn remux_to_mkv(ffmpeg: &Path, src: &Path, dest: &Path) -> Result<(), String> {
    let tmp = dest.with_extension("remux.tmp.mkv");
    let _ = std::fs::remove_file(&tmp);
    let had_audio = ffmpeg::probe(ffmpeg, src).map(|i| i.has_audio).unwrap_or(false);
    let mut args = strings(&["-hide_banner", "-loglevel", "error", "-fflags", "+genpts+igndts", "-i"]);
    args.push(src.to_string_lossy().into_owned());
    args.extend(strings(&["-map", "0:v?", "-map", "0:a?", "-map", "0:t?", "-map_metadata", "0", "-c", "copy"]));
    args.extend(strings(&["-avoid_negative_ts", "make_zero", "-max_interleave_delta", "5000000", "-reserve_index_space", "1048576", "-f", "matroska", "-y"]));
    args.push(tmp.to_string_lossy().into_owned());
    let (ok, err) = ffmpeg::run_blocking(ffmpeg, &args);
    let verified = if ok { check_playback_ready(ffmpeg, &tmp, had_audio).map(|_| ()) } else { Err(err) };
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
pub fn fix_timestamps(ffmpeg: &Path, video: &Path) -> Result<(), String> {
    remux_to_mkv(ffmpeg, video, video)
}

/// Make sure `video` is a real Matroska file:
/// - `.mkv` with an EBML header: returned as is;
/// - `.mkv` that is something else inside: remuxed in place;
/// - any other extension: a `.mkv` is created alongside (original kept).
pub fn ensure_real_mkv(ffmpeg: &Path, video: &Path) -> Result<PathBuf, String> {
    let is_mkv_name = video.extension().is_some_and(|e| e.eq_ignore_ascii_case("mkv"));
    if is_mkv_name {
        if !mkv_edit::is_matroska(video) {
            remux_to_mkv(ffmpeg, video, video)?;
        }
        return Ok(video.to_path_buf());
    }
    let dest = video.with_extension("mkv");
    remux_to_mkv(ffmpeg, video, &dest)?;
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

pub fn has_cover_art(ffmpeg: &Path, video: &Path) -> bool {
    if mkv_edit::is_matroska(video) {
        if let Ok(v) = mkv_edit::has_cover_art(video) {
            return v;
        }
    }
    ffmpeg::probe(ffmpeg, video).map(|i| i.has_cover).unwrap_or(false)
}

/// Embed a JPEG as cover art, in place, and add VR 180 SBS metadata when
/// the path says the recording is VR. Non-Matroska input is remuxed to
/// `.mkv` first. Returns the Matroska file that now carries the cover.
pub fn embed_thumbnail_in_mkv(ffmpeg: &Path, video: &Path, jpeg: &Path) -> Result<PathBuf, String> {
    let data = std::fs::read(jpeg).map_err(|e| format!("cannot read {}: {e}", jpeg.display()))?;
    let mkv = ensure_real_mkv(ffmpeg, video)?;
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
    }
}
