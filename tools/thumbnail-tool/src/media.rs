//! Video container operations — the Rust counterpart of the C++
//! `utils/thumbnail_generator` (non-contact-sheet half) and `utils/mkv_edit`.
//!
//! The original linked libavformat and patched EBML in place. This port:
//!
//! * probing (cover art, THUMBNAILED tag, duration, streams) -> `sm-decode`,
//!   in-process (no ffprobe)
//! * timestamp check -> `sm-decode` packet scan over the first 5000 packets
//! * remux / timestamp repair -> sm-media stream copy to a temp file,
//!   validated and swapped in with a rollback copy (`sm_recorder::media`)
//! * cover art / VR stereo mode / THUMBNAILED tag -> EBML edits in place
//!   (`sm_recorder::mkv_edit`)
//!
//! No external tool (ffmpeg, ffprobe, mkvpropedit) is used.

#[cfg(test)]
use anyhow::Context;
use anyhow::{anyhow, Result};
#[cfg(test)]
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};

pub type Log<'a> = &'a dyn Fn(&str);
pub type Cancel<'a> = &'a dyn Fn() -> bool;
pub type Progress<'a> = &'a dyn Fn(i64);

pub const PROCESSED_TAG: &str = "THUMBNAILED";
pub const PROCESSED_VALUE: &str = "done";

// ── Probing ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq)]
pub struct StreamInfo {
    pub index: usize,
    pub codec_type: String,
    pub codec_name: String,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub attached_pic: bool,
    /// Lower-cased tag keys.
    pub tags: HashMap<String, String>,
    pub has_stereo3d: bool,
    pub has_spherical: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaInfo {
    pub format_name: String,
    /// Seconds; 0 when the container has no finite duration.
    pub duration: f64,
    pub size: u64,
    pub bit_rate: u64,
    /// Lower-cased tag keys.
    pub tags: HashMap<String, String>,
    pub streams: Vec<StreamInfo>,
}

// ffprobe JSON parsing: probing is in-process now; tests still build
// `MediaInfo` fixtures from ffprobe-style JSON.

/// Parse "30000/1001" / "25/1" / "29.97" into frames per second.
#[cfg(test)]
pub fn parse_rate(s: &str) -> f64 {
    if let Some((n, d)) = s.split_once('/') {
        let n: f64 = n.trim().parse().unwrap_or(0.0);
        let d: f64 = d.trim().parse().unwrap_or(0.0);
        if d > 0.0 {
            n / d
        } else {
            0.0
        }
    } else {
        s.trim().parse().unwrap_or(0.0)
    }
}

#[cfg(test)]
fn num_field(v: &Value, key: &str) -> f64 {
    match v.get(key) {
        Some(Value::String(s)) => s.parse().unwrap_or(0.0),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

#[cfg(test)]
fn tags_of(v: &Value) -> HashMap<String, String> {
    let mut out = HashMap::new();
    if let Some(obj) = v.get("tags").and_then(|t| t.as_object()) {
        for (k, val) in obj {
            if let Some(s) = val.as_str() {
                out.insert(k.to_lowercase(), s.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
impl MediaInfo {
    /// Parse `ffprobe -print_format json -show_format -show_streams` output.
    pub fn parse_json(text: &str) -> Result<Self> {
        let j: Value = serde_json::from_str(text).context("ffprobe returned invalid JSON")?;
        let mut info = MediaInfo::default();
        if let Some(f) = j.get("format") {
            info.format_name = f
                .get("format_name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let d = num_field(f, "duration");
            info.duration = if d.is_finite() && d > 0.0 { d } else { 0.0 };
            info.size = num_field(f, "size") as u64;
            info.bit_rate = num_field(f, "bit_rate") as u64;
            info.tags = tags_of(f);
        }
        if let Some(streams) = j.get("streams").and_then(|s| s.as_array()) {
            for s in streams {
                let str_of = |k: &str| {
                    s.get(k)
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string()
                };
                let mut fps = parse_rate(&str_of("avg_frame_rate"));
                if !(fps > 0.0) {
                    fps = parse_rate(&str_of("r_frame_rate"));
                }
                let side: Vec<String> = s
                    .get("side_data_list")
                    .and_then(|l| l.as_array())
                    .map(|l| {
                        l.iter()
                            .filter_map(|e| e.get("side_data_type").and_then(|t| t.as_str()))
                            .map(|t| t.to_lowercase())
                            .collect()
                    })
                    .unwrap_or_default();
                info.streams.push(StreamInfo {
                    index: s.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
                    codec_type: str_of("codec_type"),
                    codec_name: str_of("codec_name"),
                    width: s.get("width").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
                    height: s.get("height").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
                    fps,
                    attached_pic: s
                        .get("disposition")
                        .and_then(|d| d.get("attached_pic"))
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0)
                        != 0,
                    tags: tags_of(s),
                    has_stereo3d: side.iter().any(|t| t.contains("stereo")),
                    has_spherical: side.iter().any(|t| t.contains("spherical")),
                });
            }
        }
        Ok(info)
    }
}

impl MediaInfo {
    /// First real (non cover-art) video stream.
    pub fn video(&self) -> Option<&StreamInfo> {
        self.streams
            .iter()
            .find(|s| s.codec_type == "video" && !s.attached_pic)
            .or_else(|| self.streams.iter().find(|s| s.codec_type == "video"))
    }

    pub fn audio(&self) -> Option<&StreamInfo> {
        self.streams.iter().find(|s| s.codec_type == "audio")
    }

    /// Cover-art detection, same rule as the original `hasCoverArt`:
    /// any attached-picture stream, else an MJPEG video stream or any
    /// PNG/BMP stream.
    pub fn has_cover_art(&self) -> bool {
        self.streams.iter().any(|s| s.attached_pic)
            || self.streams.iter().any(|s| {
                (s.codec_type == "video" && s.codec_name == "mjpeg")
                    || s.codec_name == "png"
                    || s.codec_name == "bmp"
            })
    }

    /// The attached cover picture stream, if any.
    pub fn cover_stream(&self) -> Option<&StreamInfo> {
        self.streams.iter().find(|s| s.attached_pic)
    }

    /// Global `THUMBNAILED` tag present (any value), like `hasProcessedTag`.
    pub fn has_processed_tag(&self) -> bool {
        self.tags.contains_key(&PROCESSED_TAG.to_lowercase())
    }
}

impl MediaInfo {
    /// From the in-process probe (same stream numbering and fields ffprobe
    /// gave; tag keys lower-cased).
    pub fn from_probe(p: &sm_decode::MediaProbe) -> Self {
        let lower = |tags: &[(String, String)]| tags.iter().map(|(k, v)| (k.to_lowercase(), v.clone())).collect::<HashMap<_, _>>();
        MediaInfo {
            format_name: p.format_name.clone(),
            duration: p.duration.filter(|d| d.is_finite() && *d > 0.0).unwrap_or(0.0),
            size: p.size,
            bit_rate: p.bit_rate,
            tags: lower(&p.tags),
            streams: p
                .streams
                .iter()
                .map(|s| StreamInfo {
                    index: s.index,
                    codec_type: s.codec_type.clone(),
                    codec_name: s.codec_name.clone(),
                    width: s.width as i32,
                    height: s.height as i32,
                    fps: s.fps,
                    attached_pic: s.attached_pic,
                    tags: lower(&s.tags),
                    has_stereo3d: s.stereo3d,
                    has_spherical: s.spherical,
                })
                .collect(),
        }
    }
}

/// Probe a file in-process (no ffprobe).
pub fn probe(path: &Path) -> Result<MediaInfo> {
    let p = sm_decode::probe(path).map_err(|e| anyhow!("cannot read {}: {e}", path.display()))?;
    Ok(MediaInfo::from_probe(&p))
}

/// Check the first 4 bytes for the EBML magic — true only for real Matroska.
pub fn is_real_matroska(path: &Path) -> bool {
    let mut hdr = [0u8; 4];
    match std::fs::File::open(path) {
        Ok(mut f) => f.read_exact(&mut hdr).is_ok() && is_ebml_magic(&hdr),
        Err(_) => false,
    }
}

pub fn is_ebml_magic(hdr: &[u8]) -> bool {
    hdr.len() >= 4 && hdr[..4] == [0x1A, 0x45, 0xDF, 0xA3]
}

pub fn has_cover_art(path: &Path) -> bool {
    probe(path).map(|i| i.has_cover_art()).unwrap_or(false)
}

/// Check if a video path indicates VR content: a `[..VR]` bracket tag
/// (e.g. `[SCVR]`, `[DCVR]`) or a standalone `VR` folder (but not `NO VR`).
pub fn is_vr_from_path(video_path: &str) -> bool {
    let lower = video_path.to_lowercase();
    let b = lower.as_bytes();

    // Check 1: [*VR] bracket tags
    let mut pos = 0usize;
    while let Some(off) = b[pos..].iter().position(|&c| c == b'[') {
        let open = pos + off;
        if let Some(eoff) = b[open..].iter().position(|&c| c == b']') {
            let end = open + eoff;
            if end - open >= 3 && &b[end - 2..end] == b"vr" {
                return true;
            }
        }
        pos = open + 1;
        if pos >= b.len() {
            break;
        }
    }

    // Check 2: /VR/ as a standalone folder segment (but NOT "NO VR")
    let mut norm = lower.replace('\\', "/");
    if !norm.starts_with('/') {
        norm.insert(0, '/');
    }
    let mut from = 0usize;
    while let Some(off) = norm[from..].find("/vr/") {
        let vr_pos = from + off;
        if vr_pos >= 3 && norm.as_bytes()[vr_pos - 3..vr_pos + 1] == *b"/no " {
            from = vr_pos + 4;
            continue;
        }
        return true;
    }
    false
}

// ── Timestamp analysis ──────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq)]
pub struct DtsJump {
    pub packet: usize,
    pub stream: usize,
    pub gap_sec: f64,
}

/// A step backwards or a forward gap of more than 10 s within one stream
/// over the scanned packets (the original `hasTimestampIssues` rule).
/// Times are presentation times, so B-frame reordering of up to 0.5 s is
/// allowed.
pub fn find_dts_jump(packets: &[sm_decode::scan::PacketEntry]) -> Option<DtsJump> {
    sm_decode::scan::find_jump(packets, 10.0, 0.5).map(|j| DtsJump { packet: j.packet, stream: j.stream, gap_sec: j.gap })
}

/// Quick check for missing finalization/index data and timestamp
/// discontinuities. Unreadable files count as broken (returns true).
pub fn has_timestamp_issues(path: &Path, log: Log) -> bool {
    let info = match probe(path) {
        Ok(i) => i,
        Err(_) => {
            log("timestamps: container cannot be opened");
            return true;
        }
    };
    if info.duration <= 0.0 {
        log("timestamps: container duration/index is missing (recording was not finalized)");
        return true;
    }
    let Ok(packets) = sm_decode::scan::packets(path, 5000, None) else {
        log("timestamps: stream information cannot be read");
        return true;
    };
    match find_dts_jump(&packets) {
        Some(j) => {
            log(&format!(
                "timestamps: DTS jump at pkt {} (stream {}, gap {}s)",
                j.packet, j.stream, j.gap_sec as i64
            ));
            true
        }
        None => false,
    }
}

// ── Remuxing ────────────────────────────────────────────────────────

/// Temp output next to the video: `<stem>~remuxed.mkv`.
pub fn remux_temp_path(video: &Path) -> PathBuf {
    let stem = video
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    video
        .parent()
        .unwrap_or_else(|| Path::new(""))
        .join(format!("{stem}~remuxed.mkv"))
}

/// Stream-copy remux of a `.mkv` path to a clean, real Matroska file with
/// regenerated timestamps, replacing it in place (in-process through
/// sm-media; validated before it replaces the original, attachments and
/// tags kept). `cancel` / `progress` are polled only between steps: the
/// remux itself is one call.
pub fn remux_to_real_mkv(path: &Path, log: Log, cancel: Cancel, progress: Progress) -> bool {
    if cancel() {
        log("remux: cancelled by user");
        return false;
    }
    match sm_recorder::media::fix_timestamps(path) {
        Ok(()) => {
            progress(std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0));
            log(&format!("remux: converted to real Matroska: {}", path.display()));
            true
        }
        Err(e) => {
            log(&format!("remux: {e}; keeping original file"));
            false
        }
    }
}

/// Fix timestamps by remuxing in place (stream copy, normalises DTS/PTS).
pub fn fix_timestamps(path: &Path, log: Log, cancel: Cancel, progress: Progress) -> bool {
    log("timestamps: remuxing to fix DTS discontinuities...");
    remux_to_real_mkv(path, log, cancel, progress)
}

/// Remux any video file to a real Matroska `.mkv`.
/// * `.mkv` that is real Matroska -> returned unchanged
/// * fake `.mkv` -> remuxed in place
/// * anything else -> a `.mkv` is created alongside and its path returned
///   (the source file is left untouched, like the original)
/// Returns `None` on failure.
pub fn ensure_real_mkv(
    video: &Path,
    log: Log,
    cancel: Cancel,
    progress: Progress,
) -> Option<PathBuf> {
    let ext = video
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();

    if ext == "mkv" {
        if is_real_matroska(video) {
            return Some(video.to_path_buf());
        }
        log("thumbnail: not a real Matroska container, remuxing in-place...");
        return remux_to_real_mkv(video, log, cancel, progress).then(|| video.to_path_buf());
    }

    let mkv = video.with_extension("mkv");
    if mkv.exists() && is_real_matroska(&mkv) {
        return Some(mkv);
    }
    if cancel() {
        log("remux: cancelled by user");
        return None;
    }
    log(&format!("thumbnail: remuxing .{ext} to MKV (stream copy)..."));
    // In-process (sm-media); the source file is left untouched.
    match sm_recorder::media::ensure_real_mkv(video) {
        Ok(out) => {
            progress(std::fs::metadata(&out).map(|m| m.len() as i64).unwrap_or(0));
            log(&format!("remux: created {} (stream copy)", out.display()));
            Some(out)
        }
        Err(e) => {
            log(&format!("remux: {e}"));
            None
        }
    }
}

// ── MKV metadata edits (cover art, VR, processed tag) ───────────────

/// A batch of metadata edits applied to one Matroska file in one pass.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MkvEdits {
    /// JPEG to attach as `cover.jpg` (replaces any existing cover picture).
    pub cover: Option<PathBuf>,
    /// Rename an existing cover attachment to `cover.jpg` / description
    /// `cover` for DLNA compatibility.
    pub fix_cover_meta: bool,
    /// StereoMode = side-by-side (left eye first) on the first video track,
    /// plus equirectangular projection when the backend supports it.
    pub vr180_sbs: bool,
    /// Write the global `THUMBNAILED=done` tag.
    pub processed_tag: bool,
}

impl MkvEdits {
    pub fn is_empty(&self) -> bool {
        self.cover.is_none() && !self.fix_cover_meta && !self.vr180_sbs && !self.processed_tag
    }
}

/// True when the existing cover attachment already carries DLNA-friendly
/// metadata (file name `cover.*`).
pub fn cover_meta_ok(info: &MediaInfo) -> bool {
    match info.cover_stream() {
        Some(c) => c
            .tags
            .get("filename")
            .map(|f| f.to_lowercase().starts_with("cover."))
            .unwrap_or(false),
        None => true,
    }
}

/// True when the first video track already carries a side-by-side stereo mode.
pub fn vr_meta_present(info: &MediaInfo) -> bool {
    info.video()
        .map(|v| v.has_stereo3d || v.tags.contains_key("stereo_mode"))
        .unwrap_or(false)
}

/// Apply `edits` to a real Matroska file, in place (EBML edits through
/// `sm_recorder::mkv_edit`: no remux, no external tool, instant even on
/// huge files).
pub fn apply_mkv_edits(
    mkv: &Path,
    edits: &MkvEdits,
    log: Log,
    cancel: Cancel,
    _progress: Progress,
) -> bool {
    if edits.is_empty() {
        return true;
    }
    if !mkv.exists() || !is_real_matroska(mkv) {
        log("edit: not a real Matroska file, skipping");
        return false;
    }
    if let Some(cover) = &edits.cover {
        let empty = std::fs::metadata(cover).map(|m| m.len() == 0).unwrap_or(true);
        if empty {
            log("thumbnail: cover image missing or empty");
            return false;
        }
    }
    use sm_recorder::mkv_edit;
    if cancel() {
        log("edit: cancelled by user");
        return false;
    }
    let mut ok = true;
    if let Some(cover) = &edits.cover {
        let result = std::fs::read(cover).and_then(|jpeg| mkv_edit::set_cover_art(mkv, &jpeg));
        if let Err(e) = result {
            log(&format!("thumbnail: embedding the cover failed: {e}"));
            ok = false;
        }
    } else if edits.fix_cover_meta {
        if let Err(e) = mkv_edit::fix_cover_meta(mkv) {
            log(&format!("thumbnail: fixing the cover attachment failed: {e}"));
            ok = false;
        }
    }
    if edits.vr180_sbs {
        match mkv_edit::set_vr180_sbs(mkv) {
            Ok(true) => {}
            Ok(false) => {
                log("vr: no video track found");
                ok = false;
            }
            Err(e) => {
                log(&format!("vr: writing stereo metadata failed: {e}"));
                ok = false;
            }
        }
    }
    if edits.processed_tag {
        if let Err(e) = mkv_edit::write_tag(mkv, PROCESSED_TAG, PROCESSED_VALUE) {
            log(&format!("tag: writing {PROCESSED_TAG} failed: {e}"));
            ok = false;
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"{
      "streams": [
        {"index":0,"codec_name":"h264","codec_type":"video","width":1920,"height":1080,
         "r_frame_rate":"30/1","avg_frame_rate":"30000/1001",
         "disposition":{"attached_pic":0},
         "tags":{"stereo_mode":"left_right"},
         "side_data_list":[{"side_data_type":"Stereo 3D"}]},
        {"index":1,"codec_name":"aac","codec_type":"audio","avg_frame_rate":"0/0",
         "disposition":{"attached_pic":0}},
        {"index":2,"codec_name":"mjpeg","codec_type":"video","width":320,"height":240,
         "disposition":{"attached_pic":1},
         "tags":{"filename":"cover.jpg","mimetype":"image/jpeg"}}
      ],
      "format": {"format_name":"matroska,webm","duration":"40.031000","size":"11151792",
                 "bit_rate":"2228631","tags":{"THUMBNAILED":"done","ENCODER":"Lavf"}}
    }"#;

    #[test]
    fn parses_ffprobe_json() {
        let i = MediaInfo::parse_json(SAMPLE).unwrap();
        assert_eq!(i.streams.len(), 3);
        assert!((i.duration - 40.031).abs() < 1e-6);
        assert_eq!(i.size, 11151792);
        let v = i.video().unwrap();
        assert_eq!((v.index, v.width, v.height), (0, 1920, 1080));
        assert!((v.fps - 29.97).abs() < 0.01);
        assert!(i.has_cover_art());
        assert!(i.has_processed_tag());
        assert!(vr_meta_present(&i));
        assert!(cover_meta_ok(&i));
        assert_eq!(i.cover_stream().unwrap().index, 2);
    }

    #[test]
    fn missing_duration_and_no_cover() {
        let i = MediaInfo::parse_json(
            r#"{"streams":[{"index":0,"codec_name":"h264","codec_type":"video",
                "disposition":{"attached_pic":0}}],"format":{"duration":"N/A"}}"#,
        )
        .unwrap();
        assert_eq!(i.duration, 0.0);
        assert!(!i.has_cover_art());
        assert!(!i.has_processed_tag());
        assert!(!vr_meta_present(&i));
    }

    #[test]
    fn rate_parsing() {
        assert_eq!(parse_rate("25/1"), 25.0);
        assert_eq!(parse_rate("0/0"), 0.0);
        assert!((parse_rate("30000/1001") - 29.97).abs() < 0.01);
        assert_eq!(parse_rate("60"), 60.0);
    }

    #[test]
    fn ebml_magic() {
        assert!(is_ebml_magic(&[0x1A, 0x45, 0xDF, 0xA3, 0x00]));
        assert!(!is_ebml_magic(&[0x00, 0x00, 0x00, 0x18]));
        assert!(!is_ebml_magic(&[0x1A, 0x45]));
    }

    #[test]
    fn vr_path_detection() {
        assert!(is_vr_from_path("F:\\StripChat\\model [SCVR]\\a.mkv"));
        assert!(is_vr_from_path("/data/model [dcvr]/a.mkv"));
        assert!(is_vr_from_path("F:\\Videos\\VR\\a.mkv"));
        assert!(is_vr_from_path("vr/a.mkv"));
        assert!(!is_vr_from_path("F:\\Videos\\NO VR\\a.mkv"));
        assert!(!is_vr_from_path("F:\\Videos\\model [SC]\\a.mkv"));
        assert!(!is_vr_from_path("F:\\Videos\\vrchat\\a.mkv"));
        assert!(!is_vr_from_path("F:\\Videos\\[vr\\a.mkv"));
        assert!(!is_vr_from_path(""));
    }

    fn pk(stream: usize, time: f64, size: usize, keyframe: bool) -> sm_decode::scan::PacketEntry {
        sm_decode::scan::PacketEntry { stream, time, size, keyframe }
    }

    #[test]
    fn dts_jump_detection() {
        let ok = [pk(0, 0.0, 1, true), pk(1, 0.0, 1, true), pk(0, 0.1, 1, false), pk(0, 0.033, 1, false), pk(1, 0.023, 1, false), pk(0, 0.066, 1, false)];
        assert_eq!(find_dts_jump(&ok), None);

        let backward = [pk(0, 1.0, 1, true), pk(0, 2.0, 1, false), pk(0, 1.0, 1, false)];
        let j = find_dts_jump(&backward).unwrap();
        assert_eq!((j.packet, j.stream), (2, 0));
        assert!(j.gap_sec < 0.0);

        let gap = [pk(0, 1.0, 1, true), pk(1, 1.0, 1, true), pk(0, 1.5, 1, false), pk(1, 12.5, 1, false)];
        let j = find_dts_jump(&gap).unwrap();
        assert_eq!((j.packet, j.stream), (3, 1));

        // Different streams never compare against each other.
        assert_eq!(find_dts_jump(&[pk(0, 100.0, 1, true), pk(1, 0.0, 1, true), pk(0, 100.1, 1, false)]), None);
    }

    #[test]
    fn temp_path_naming() {
        let p = remux_temp_path(Path::new("dir/video.mkv"));
        assert_eq!(p, Path::new("dir").join("video~remuxed.mkv"));
    }

    #[test]
    fn edits_emptiness() {
        assert!(MkvEdits::default().is_empty());
        assert!(!MkvEdits { processed_tag: true, ..Default::default() }.is_empty());
    }
}
