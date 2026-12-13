//! Video container operations — the Rust counterpart of the C++
//! `utils/thumbnail_generator` (non-contact-sheet half) and `utils/mkv_edit`.
//!
//! The original linked libavformat and patched EBML in place. This port
//! drives `ffprobe` / `ffmpeg` child processes instead:
//!
//! * probing (cover art, THUMBNAILED tag, duration, streams) -> one `ffprobe` call
//! * timestamp check -> `ffprobe` over the first 5000 packets
//! * remux / timestamp repair -> `ffmpeg -c copy` to a temp file, validated
//!   and swapped in with a rollback copy (same safety rules as the original)
//! * cover art / VR stereo mode / THUMBNAILED tag -> all requested edits are
//!   batched into ONE pass: in place via `mkvpropedit` when it is installed,
//!   otherwise a single stream-copy remux with `ffmpeg`.

use anyhow::{anyhow, Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub type Log<'a> = &'a dyn Fn(&str);
pub type Cancel<'a> = &'a dyn Fn() -> bool;
pub type Progress<'a> = &'a dyn Fn(i64);

pub const PROCESSED_TAG: &str = "THUMBNAILED";
pub const PROCESSED_VALUE: &str = "done";

// ── Tool discovery / process helpers ────────────────────────────────

fn find_tool(name: &str, env_var: &str) -> PathBuf {
    if let Some(p) = std::env::var_os(env_var) {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    let file = if cfg!(windows) {
        format!("{name}.exe")
    } else {
        name.to_string()
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let cand = dir.join(&file);
            if cand.is_file() {
                return cand;
            }
        }
    }
    PathBuf::from(name)
}

pub fn ffmpeg_bin() -> PathBuf {
    find_tool("ffmpeg", "FFMPEG_PATH")
}

pub fn ffprobe_bin() -> PathBuf {
    find_tool("ffprobe", "FFPROBE_PATH")
}

/// `mkvpropedit` if it can be found (env, next to the exe, PATH, or the
/// default MKVToolNix install dir). Result is cached.
pub fn mkvpropedit_bin() -> Option<PathBuf> {
    static CACHE: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    CACHE
        .get_or_init(|| {
            let mut cands = vec![find_tool("mkvpropedit", "MKVPROPEDIT_PATH")];
            if cfg!(windows) {
                cands.push(PathBuf::from(
                    "C:\\Program Files\\MKVToolNix\\mkvpropedit.exe",
                ));
            }
            cands.into_iter().find(|c| {
                command(c)
                    .arg("--version")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .map(|s| s.success())
                    .unwrap_or(false)
            })
        })
        .clone()
}

/// A `Command` that never pops up a console window and has no stdin.
pub fn command(bin: impl AsRef<OsStr>) -> Command {
    let mut c = Command::new(bin);
    c.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

fn last_line(s: &str) -> &str {
    s.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim()
}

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

/// Parse "30000/1001" / "25/1" / "29.97" into frames per second.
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

fn num_field(v: &Value, key: &str) -> f64 {
    match v.get(key) {
        Some(Value::String(s)) => s.parse().unwrap_or(0.0),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        _ => 0.0,
    }
}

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

pub fn probe(path: &Path) -> Result<MediaInfo> {
    let out = command(ffprobe_bin())
        .args(["-v", "error", "-print_format", "json", "-show_format", "-show_streams"])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .context("failed to run ffprobe (is FFmpeg installed and on PATH?)")?;
    if !out.status.success() {
        return Err(anyhow!(
            "ffprobe failed: {}",
            last_line(&String::from_utf8_lossy(&out.stderr))
        ));
    }
    MediaInfo::parse_json(&String::from_utf8_lossy(&out.stdout))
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

/// Scan `ffprobe -show_entries packet=stream_index,dts_time -of csv=p=0`
/// output for a backward DTS step or a forward gap of more than 10 s
/// within one stream (same rule as the original `hasTimestampIssues`).
pub fn find_dts_jump(csv: &str, max_packets: usize) -> Option<DtsJump> {
    let mut last: HashMap<usize, f64> = HashMap::new();
    let mut count = 0usize;
    for line in csv.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split(',');
        let si = parts.next().and_then(|s| s.trim().parse::<usize>().ok());
        let dts = parts.next().and_then(|s| s.trim().parse::<f64>().ok());
        if let (Some(si), Some(dts)) = (si, dts) {
            if let Some(&prev) = last.get(&si) {
                let diff = dts - prev;
                if diff < 0.0 || diff > 10.0 {
                    return Some(DtsJump {
                        packet: count,
                        stream: si,
                        gap_sec: diff,
                    });
                }
            }
            last.insert(si, dts);
        }
        count += 1;
        if count >= max_packets {
            break;
        }
    }
    None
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
    let out = command(ffprobe_bin())
        .args([
            "-v",
            "error",
            "-read_intervals",
            "%+#5000",
            "-show_entries",
            "packet=stream_index,dts_time",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    let Ok(out) = out else {
        log("timestamps: stream information cannot be read");
        return true;
    };
    match find_dts_jump(&String::from_utf8_lossy(&out.stdout), 5000) {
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

/// Validate what strict file/DLNA players need: readable container, finite
/// duration, a video track with a keyframe near the start and (optionally)
/// an audio track.
pub fn is_media_playback_ready(path: &Path, require_audio: bool, log: Log) -> bool {
    let info = match probe(path) {
        Ok(i) => i,
        Err(_) => {
            log("validation: container cannot be opened");
            return false;
        }
    };
    let video = info
        .streams
        .iter()
        .find(|s| s.codec_type == "video" && !s.attached_pic);
    let finite = info.duration > 0.0;
    let audio_ok = !require_audio || info.audio().is_some();
    if !finite {
        log("validation: container duration/index is missing");
    }
    if video.is_none() {
        log("validation: no playable video track was found");
    }
    if !audio_ok {
        log("validation: required audio track is missing");
    }
    let Some(video) = video else { return false };
    if !finite || !audio_ok {
        return false;
    }

    let out = command(ffprobe_bin())
        .args(["-v", "error", "-select_streams"])
        .arg(video.index.to_string())
        .args([
            "-read_intervals",
            "%+#300",
            "-show_entries",
            "packet=size,flags",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    let text = out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let (packet, keyframe) = scan_packets_for_keyframe(&text);
    if !packet {
        log("validation: video track contains no readable packets");
    } else if !keyframe {
        log("validation: no video keyframe was found near the start");
    }
    packet && keyframe
}

/// Returns (any non-empty packet, any keyframe) for `packet=size,flags` CSV.
pub fn scan_packets_for_keyframe(csv: &str) -> (bool, bool) {
    let mut packet = false;
    let mut key = false;
    for line in csv.lines() {
        let mut parts = line.trim().split(',');
        let size = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
        let flags = parts.next().unwrap_or("");
        if size > 0 {
            packet = true;
            if flags.contains('K') {
                key = true;
            }
        }
        if packet && key {
            break;
        }
    }
    (packet, key)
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

/// Matroska muxer options for broad DLNA compatibility: small clusters and
/// front-of-file space reserved for Cues so strict players can seek.
fn matroska_output_args() -> Vec<&'static str> {
    vec![
        "-avoid_negative_ts",
        "make_zero",
        "-max_interleave_delta",
        "5000000",
        "-cluster_size_limit",
        "5242880",
        "-cluster_time_limit",
        "5000",
        "-reserve_index_space",
        "1048576",
        "-f",
        "matroska",
    ]
}

/// Run an ffmpeg stream-copy job. `args` are everything between the global
/// flags and the output path. Reports `total_size` through `progress` and
/// kills the child when `cancel` turns true.
fn run_ffmpeg(args: &[String], output: &Path, log: Log, cancel: Cancel, progress: Progress) -> bool {
    let mut cmd = command(ffmpeg_bin());
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-nostats", "-progress", "pipe:1"])
        .args(args)
        .arg(output)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log(&format!("remux: failed to start ffmpeg: {e}"));
            return false;
        }
    };
    let stderr = child.stderr.take();
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut e) = stderr {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let mut cancelled = false;
    if let Some(stdout) = child.stdout.take() {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(v) = line.strip_prefix("total_size=") {
                if let Ok(n) = v.trim().parse::<i64>() {
                    progress(n);
                }
            }
            if cancel() {
                cancelled = true;
                let _ = child.kill();
                break;
            }
        }
    }
    let status = child.wait();
    let err_text = err_thread.join().unwrap_or_default();
    if cancelled {
        log("remux: cancelled by user");
        return false;
    }
    match status {
        Ok(s) if s.success() => true,
        _ => {
            let msg = last_line(&err_text);
            if msg.is_empty() {
                log("remux: write error, aborting");
            } else {
                log(&format!("remux: ffmpeg failed: {msg}"));
            }
            false
        }
    }
}

/// Size / magic sanity check of a freshly written temp file.
/// Returns an error description when the output must be rejected.
pub fn check_remux_output(tmp_size: u64, orig_size: u64, is_matroska: bool) -> Result<(), String> {
    if tmp_size == 0 || (orig_size > 0 && tmp_size < orig_size / 4) {
        return Err(format!(
            "output corrupt/too small ({tmp_size} vs {orig_size} bytes)"
        ));
    }
    if !is_matroska {
        return Err("output is not valid Matroska".to_string());
    }
    Ok(())
}

/// Replace `original` with `tmp` using a same-volume rollback file, so a
/// failed second rename can never lose the recording.
fn replace_with_rollback(tmp: &Path, original: &Path, log: Log) -> bool {
    let rollback_name = |suffix: u32| -> PathBuf {
        let mut s = original.as_os_str().to_os_string();
        s.push(".pre-remux");
        if suffix > 0 {
            s.push(format!(".{suffix}"));
        }
        PathBuf::from(s)
    };
    let mut rollback = rollback_name(0);
    let mut suffix = 1;
    while rollback.exists() {
        rollback = rollback_name(suffix);
        suffix += 1;
    }

    if let Err(e) = std::fs::rename(original, &rollback) {
        log(&format!("remux: failed to preserve original: {e}"));
        let _ = std::fs::remove_file(tmp);
        return false;
    }
    if let Err(e) = std::fs::rename(tmp, original) {
        match std::fs::rename(&rollback, original) {
            Ok(()) => log(&format!(
                "remux: replacement failed, original was restored: {e}"
            )),
            Err(_) => log(&format!(
                "remux: replacement failed and rollback could not be restored: {e}; rollback remains at {}",
                rollback.display()
            )),
        }
        let _ = std::fs::remove_file(tmp);
        return false;
    }
    if std::fs::remove_file(&rollback).is_err() {
        log(&format!(
            "remux: repaired file is active; could not remove rollback copy: {}",
            rollback.display()
        ));
    }
    true
}

/// Validate `tmp` (size, EBML magic, playback readiness) then swap it in
/// place of `original`.
fn validate_and_replace(tmp: &Path, original: &Path, log: Log) -> bool {
    let tmp_sz = std::fs::metadata(tmp).map(|m| m.len()).unwrap_or(0);
    let orig_sz = std::fs::metadata(original).map(|m| m.len()).unwrap_or(0);
    if let Err(e) = check_remux_output(tmp_sz, orig_sz, is_real_matroska(tmp)) {
        let _ = std::fs::remove_file(tmp);
        log(&format!("remux: {e}, keeping original"));
        return false;
    }
    if !is_media_playback_ready(tmp, false, log) {
        let _ = std::fs::remove_file(tmp);
        log("remux: repaired output failed playback validation, keeping original");
        return false;
    }
    replace_with_rollback(tmp, original, log)
}

fn s(v: &str) -> String {
    v.to_string()
}

/// Stream-copy remux of a `.mkv` path to a clean, real Matroska file,
/// replacing it in place. Keeps video, audio, subtitles, attachments,
/// global/stream metadata and chapters.
pub fn remux_to_real_mkv(path: &Path, log: Log, cancel: Cancel, progress: Progress) -> bool {
    let tmp = remux_temp_path(path);
    let mut args = vec![s("-i"), path.to_string_lossy().into_owned()];
    for m in ["0:v?", "0:a?", "0:s?", "0:t?"] {
        args.push(s("-map"));
        args.push(s(m));
    }
    args.extend(["-c", "copy", "-map_metadata", "0", "-map_chapters", "0"].map(s));
    args.extend(matroska_output_args().into_iter().map(s));

    if !run_ffmpeg(&args, &tmp, log, cancel, progress) {
        let _ = std::fs::remove_file(&tmp);
        log("remux: failed, keeping original file");
        return false;
    }
    if !validate_and_replace(&tmp, path, log) {
        return false;
    }
    log(&format!("remux: converted to real Matroska: {}", path.display()));
    true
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
    log(&format!("thumbnail: remuxing .{ext} to MKV (stream copy)..."));

    let tmp = remux_temp_path(&mkv);
    let mut args = vec![s("-i"), video.to_string_lossy().into_owned()];
    for m in ["0:v?", "0:a?", "0:s?"] {
        args.push(s("-map"));
        args.push(s(m));
    }
    args.extend(["-c", "copy"].map(s));
    args.extend(matroska_output_args().into_iter().map(s));

    if !run_ffmpeg(&args, &tmp, log, cancel, progress) {
        let _ = std::fs::remove_file(&tmp);
        log("remux: failed");
        return None;
    }
    let tmp_sz = std::fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    let orig_sz = std::fs::metadata(video).map(|m| m.len()).unwrap_or(0);
    if let Err(e) = check_remux_output(tmp_sz, orig_sz, is_real_matroska(&tmp)) {
        let _ = std::fs::remove_file(&tmp);
        log(&format!("remux: {e}, aborting"));
        return None;
    }
    if mkv.exists() {
        let _ = std::fs::remove_file(&mkv);
    }
    if let Err(e) = std::fs::rename(&tmp, &mkv) {
        log(&format!("remux: rename failed: {e}"));
        let _ = std::fs::remove_file(&tmp);
        return None;
    }
    log(&format!("remux: created {} (stream copy)", mkv.display()));
    Some(mkv)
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

/// Build the ffmpeg arguments (between global flags and output path) that
/// apply `edits` to `mkv` in one stream-copy pass. Pure — unit tested.
pub fn build_edit_args(mkv: &Path, info: &MediaInfo, edits: &MkvEdits) -> Vec<String> {
    let mut args = vec![s("-i"), mkv.to_string_lossy().into_owned()];
    // "V" = video without attached pictures: drops the old cover when a new
    // one is attached. "v" keeps existing cover pictures.
    let video_map = if edits.cover.is_some() { "0:V?" } else { "0:v?" };
    for m in [video_map, "0:a?", "0:s?", "0:t?"] {
        args.push(s("-map"));
        args.push(s(m));
    }
    args.extend(["-c", "copy", "-map_metadata", "0", "-map_chapters", "0"].map(s));

    if let Some(cover) = &edits.cover {
        // The attached file becomes the last attachment stream of the output.
        let n = info
            .streams
            .iter()
            .filter(|st| st.codec_type == "attachment")
            .count();
        args.push(s("-attach"));
        args.push(cover.to_string_lossy().into_owned());
        for kv in ["mimetype=image/jpeg", "filename=cover.jpg", "title=cover"] {
            args.push(format!("-metadata:s:t:{n}"));
            args.push(s(kv));
        }
    } else if edits.fix_cover_meta {
        // Position of the cover among the output's video streams.
        let mut vpos = 0usize;
        for st in info.streams.iter().filter(|st| st.codec_type == "video") {
            if st.attached_pic {
                let name = if st.codec_name == "png" { "cover.png" } else { "cover.jpg" };
                args.push(format!("-metadata:s:v:{vpos}"));
                args.push(format!("filename={name}"));
                args.push(format!("-metadata:s:v:{vpos}"));
                args.push(s("title=cover"));
                break;
            }
            vpos += 1;
        }
    }
    if edits.vr180_sbs {
        // The main video keeps output position 0 only if no cover picture
        // precedes it; address it by its position among video streams.
        let mut vpos = 0usize;
        for st in info.streams.iter().filter(|st| st.codec_type == "video") {
            if !st.attached_pic {
                break;
            }
            if edits.cover.is_none() {
                vpos += 1;
            }
        }
        args.push(format!("-metadata:s:v:{vpos}"));
        args.push(s("stereo_mode=left_right"));
    }
    if edits.processed_tag {
        args.push(s("-metadata"));
        args.push(format!("{PROCESSED_TAG}={PROCESSED_VALUE}"));
    }
    args.extend(matroska_output_args().into_iter().map(s));
    args
}

fn xml_escape(v: &str) -> String {
    v.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Global-tags XML for `mkvpropedit --tags global:` — existing global tags
/// are carried over (mkvpropedit replaces the whole set) and
/// `THUMBNAILED=done` is added/updated.
pub fn build_global_tags_xml(existing: &HashMap<String, String>) -> String {
    let mut pairs: Vec<(String, String)> = existing
        .iter()
        // These come from the Segment Info element, not from Tags.
        .filter(|(k, _)| !matches!(k.as_str(), "title" | "encoder" | "creation_time"))
        .filter(|(k, _)| k.as_str() != PROCESSED_TAG.to_lowercase())
        .map(|(k, v)| (k.to_uppercase(), v.clone()))
        .collect();
    pairs.sort();
    pairs.push((PROCESSED_TAG.to_string(), PROCESSED_VALUE.to_string()));
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<Tags>\n  <Tag>\n");
    for (k, v) in pairs {
        xml.push_str(&format!(
            "    <Simple>\n      <Name>{}</Name>\n      <String>{}</String>\n    </Simple>\n",
            xml_escape(&k),
            xml_escape(&v)
        ));
    }
    xml.push_str("  </Tag>\n</Tags>\n");
    xml
}

/// In-place edit through mkvpropedit (instant even on huge files).
fn apply_edits_mkvpropedit(
    tool: &Path,
    mkv: &Path,
    info: &MediaInfo,
    edits: &MkvEdits,
    log: Log,
) -> bool {
    let mut cmd = command(tool);
    cmd.arg(mkv);
    let mut tag_file: Option<PathBuf> = None;

    if let Some(cover) = &edits.cover {
        if let Some(old) = info.cover_stream() {
            let mime = if old.codec_name == "png" { "image/png" } else { "image/jpeg" };
            cmd.arg("--delete-attachment").arg(format!("mime-type:{mime}"));
        }
        cmd.args([
            "--attachment-name",
            "cover.jpg",
            "--attachment-mime-type",
            "image/jpeg",
            "--attachment-description",
            "cover",
            "--add-attachment",
        ])
        .arg(cover);
    } else if edits.fix_cover_meta {
        if let Some(old) = info.cover_stream() {
            let (name, mime) = if old.codec_name == "png" {
                ("cover.png", "image/png")
            } else {
                ("cover.jpg", "image/jpeg")
            };
            cmd.args(["--attachment-name", name, "--attachment-description", "cover"])
                .arg("--update-attachment")
                .arg(format!("mime-type:{mime}"));
        }
    }
    if edits.vr180_sbs {
        cmd.args([
            "--edit",
            "track:v1",
            "--set",
            "stereo-mode=1",
            "--set",
            "projection-type=1",
            "--set",
            "projection-pose-yaw=0",
            "--set",
            "projection-pose-pitch=0",
            "--set",
            "projection-pose-roll=0",
        ]);
    }
    if edits.processed_tag {
        let mut name = mkv.as_os_str().to_os_string();
        name.push(".tags.xml");
        let path = PathBuf::from(name);
        if std::fs::write(&path, build_global_tags_xml(&info.tags)).is_err() {
            log("tag: could not write temporary tag file");
            return false;
        }
        cmd.arg("--tags").arg({
            let mut a = std::ffi::OsString::from("global:");
            a.push(&path);
            a
        });
        tag_file = Some(path);
    }

    let out = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    if let Some(t) = tag_file {
        let _ = std::fs::remove_file(t);
    }
    match out {
        // mkvpropedit: 0 = ok, 1 = warnings, 2 = error
        Ok(o) if o.status.code().map(|c| c <= 1).unwrap_or(false) => true,
        Ok(o) => {
            log(&format!(
                "mkvpropedit failed: {}",
                last_line(&String::from_utf8_lossy(&o.stdout))
            ));
            false
        }
        Err(e) => {
            log(&format!("mkvpropedit could not be started: {e}"));
            false
        }
    }
}

/// Apply `edits` to a real Matroska file. Uses mkvpropedit (in place) when
/// available, otherwise one ffmpeg stream-copy remux that is validated and
/// swapped in with a rollback copy.
pub fn apply_mkv_edits(
    mkv: &Path,
    edits: &MkvEdits,
    log: Log,
    cancel: Cancel,
    progress: Progress,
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
    let info = match probe(mkv) {
        Ok(i) => i,
        Err(e) => {
            log(&format!("edit: {e}"));
            return false;
        }
    };

    if let Some(tool) = mkvpropedit_bin() {
        if apply_edits_mkvpropedit(&tool, mkv, &info, edits, log) {
            return true;
        }
        log("edit: in-place edit failed, falling back to ffmpeg remux");
    }

    if edits.vr180_sbs {
        log("vr: mkvpropedit not found - writing StereoMode only (install MKVToolNix for the Projection element)");
    }
    let tmp = remux_temp_path(mkv);
    let args = build_edit_args(mkv, &info, edits);
    if !run_ffmpeg(&args, &tmp, log, cancel, progress) {
        let _ = std::fs::remove_file(&tmp);
        return false;
    }
    validate_and_replace(&tmp, mkv, log)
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

    #[test]
    fn dts_jump_detection() {
        let ok = "0,0.000\n1,0.000\n0,0.033\n1,0.023\n2,N/A\n0,0.066\n";
        assert_eq!(find_dts_jump(ok, 5000), None);

        let backward = "0,1.0\n0,2.0\n0,1.5\n";
        let j = find_dts_jump(backward, 5000).unwrap();
        assert_eq!((j.packet, j.stream), (2, 0));
        assert!(j.gap_sec < 0.0);

        let gap = "0,1.0\n1,1.0\n0,1.5\n1,12.5\n";
        let j = find_dts_jump(gap, 5000).unwrap();
        assert_eq!((j.packet, j.stream), (3, 1));

        // Jump beyond the packet limit is not seen.
        assert_eq!(find_dts_jump(backward, 2), None);
        // Different streams never compare against each other.
        assert_eq!(find_dts_jump("0,100.0\n1,0.0\n0,100.1\n", 5000), None);
    }

    #[test]
    fn keyframe_scan() {
        assert_eq!(scan_packets_for_keyframe("16450,K__\n6373,___\n"), (true, true));
        assert_eq!(scan_packets_for_keyframe("6373,___\n100,___\n"), (true, false));
        assert_eq!(scan_packets_for_keyframe("0,K__\n"), (false, false));
        assert_eq!(scan_packets_for_keyframe(""), (false, false));
    }

    #[test]
    fn remux_output_checks() {
        assert!(check_remux_output(0, 100, true).is_err());
        assert!(check_remux_output(20, 100, true).is_err());
        assert!(check_remux_output(25, 100, true).is_ok());
        assert!(check_remux_output(90, 100, false).is_err());
        assert!(check_remux_output(90, 0, true).is_ok());
    }

    #[test]
    fn temp_path_naming() {
        let p = remux_temp_path(Path::new("dir/video.mkv"));
        assert_eq!(p, Path::new("dir").join("video~remuxed.mkv"));
    }

    fn pos(args: &[String], needle: &str) -> Option<usize> {
        args.iter().position(|a| a == needle)
    }

    #[test]
    fn edit_args_new_cover_drops_old_pictures() {
        let info = MediaInfo::parse_json(SAMPLE).unwrap();
        let edits = MkvEdits {
            cover: Some(PathBuf::from("c.jpg")),
            processed_tag: true,
            vr180_sbs: true,
            ..Default::default()
        };
        let a = build_edit_args(Path::new("in.mkv"), &info, &edits);
        assert!(pos(&a, "0:V?").is_some());
        assert!(pos(&a, "0:v?").is_none());
        let at = pos(&a, "-attach").unwrap();
        assert_eq!(a[at + 1], "c.jpg");
        // No pre-existing non-picture attachments -> new one is t:0
        assert!(pos(&a, "-metadata:s:t:0").is_some());
        assert!(pos(&a, "filename=cover.jpg").is_some());
        assert!(pos(&a, "THUMBNAILED=done").is_some());
        let st = pos(&a, "stereo_mode=left_right").unwrap();
        assert_eq!(a[st - 1], "-metadata:s:v:0");
        assert_eq!(a.last().unwrap(), "matroska");
    }

    #[test]
    fn edit_args_attachment_index_counts_existing_attachments() {
        let mut info = MediaInfo::parse_json(SAMPLE).unwrap();
        info.streams.push(StreamInfo {
            index: 3,
            codec_type: "attachment".into(),
            codec_name: "ttf".into(),
            ..Default::default()
        });
        let edits = MkvEdits {
            cover: Some(PathBuf::from("c.jpg")),
            ..Default::default()
        };
        let a = build_edit_args(Path::new("in.mkv"), &info, &edits);
        assert!(pos(&a, "-metadata:s:t:1").is_some());
        assert!(pos(&a, "-metadata:s:t:0").is_none());
    }

    #[test]
    fn edit_args_fix_meta_targets_cover_stream() {
        let info = MediaInfo::parse_json(SAMPLE).unwrap();
        let edits = MkvEdits {
            fix_cover_meta: true,
            ..Default::default()
        };
        let a = build_edit_args(Path::new("in.mkv"), &info, &edits);
        assert!(pos(&a, "0:v?").is_some());
        // cover is the 2nd video-type stream
        let f = pos(&a, "filename=cover.jpg").unwrap();
        assert_eq!(a[f - 1], "-metadata:s:v:1");
        assert!(pos(&a, "-attach").is_none());
    }

    #[test]
    fn tags_xml_preserves_existing_and_escapes() {
        let mut t = HashMap::new();
        t.insert("artist".to_string(), "A & B <x>".to_string());
        t.insert("encoder".to_string(), "Lavf".to_string());
        t.insert("thumbnailed".to_string(), "old".to_string());
        let xml = build_global_tags_xml(&t);
        assert!(xml.contains("<Name>ARTIST</Name>"));
        assert!(xml.contains("A &amp; B &lt;x&gt;"));
        assert!(!xml.contains("ENCODER"));
        assert_eq!(xml.matches("<Name>THUMBNAILED</Name>").count(), 1);
        assert!(xml.contains("<String>done</String>"));
        assert!(!xml.contains("<String>old</String>"));
    }

    #[test]
    fn edits_emptiness() {
        assert!(MkvEdits::default().is_empty());
        assert!(!MkvEdits { processed_tag: true, ..Default::default() }.is_empty());
    }
}
