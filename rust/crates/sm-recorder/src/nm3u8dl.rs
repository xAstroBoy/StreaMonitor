//! External N_m3u8DL-RE recorder (port of src/downloaders/n_m3u8dl_recorder.cpp).
//!
//! The tool writes separate `.mp4` (video) and `.m4a` (audio) files with
//! the broadcast timestamps preserved; they are then muxed here with the
//! measured A/V start offset, validated, and only then moved over the
//! requested output.

use crate::{ffmpeg, media};
use sm_core::config::AppConfig;
use sm_core::recorder::{RecordOutcome, RecordRequest, RecorderEvent};
use sm_core::{RecordingStats, Status};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, BufReader};
use tracing::Level;

/// The binary exists as a file, or answers `--version` from PATH.
pub fn is_available(binary: &Path) -> bool {
    if binary.as_os_str().is_empty() {
        return false;
    }
    if binary.is_file() {
        return true;
    }
    let mut cmd = std::process::Command::new(binary);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd.arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
}

/// Replace every URL in a log line: the tool echoes signed stream URLs
/// and proxy credentials, which must never reach a log.
pub fn redact_urls(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(pos) = rest.find("http") {
        out.push_str(&rest[..pos]);
        out.push_str("[URL REDACTED]");
        let tail = &rest[pos..];
        let end = tail.find([' ', '\t', '\r', '\n', '"', '\'']).unwrap_or(tail.len());
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

fn line_level(line: &str) -> Level {
    if line.contains("ERROR") || line.contains("Unhandled exception") {
        Level::ERROR
    } else if line.contains("WARN ") {
        Level::WARN
    } else {
        Level::DEBUG
    }
}

fn proxy_url(cfg: &AppConfig) -> Option<String> {
    if !cfg.proxy_enabled {
        return None;
    }
    cfg.proxies.iter().find(|p| p.enabled && !p.url.is_empty()).map(|p| p.url.clone())
}

/// Command line (without the program) for one recording.
pub fn build_args(cfg: &AppConfig, url: &str, out_dir: &Path, out_name: &str, headers: &[(String, String)]) -> Vec<String> {
    let s = |v: &str| v.to_string();
    let mut a = vec![s(url), s("--save-dir"), out_dir.to_string_lossy().into_owned(), s("--save-name"), s(out_name)];
    // temp dir inside the output dir keeps things together
    a.extend([s("--tmp-dir"), out_dir.join(".tmp_nm3u8dl").to_string_lossy().into_owned()]);
    // Real-time binary merge keeps the broadcast timestamps in separate
    // video/audio files; the mux with offset correction happens here.
    a.extend([s("--live-real-time-merge"), s("--binary-merge")]);
    // 4 threads: enough for live, gentle on the CDN
    a.extend([s("--thread-count"), s("4"), s("--download-retry-count"), s("5"), s("--auto-select")]);
    // signed query tokens must follow to child playlists and segments
    a.extend([s("--append-url-params"), s("--del-after-done"), s("--disable-update-check"), s("--no-ansi-color"), s("--log-level"), s("INFO")]);
    if cfg.recording_mode == 2 && cfg.chunk_duration_min > 0 {
        let mins = cfg.chunk_duration_min;
        a.extend([s("--live-record-limit"), format!("{:02}:{:02}:00", mins / 60, mins % 60)]);
    }
    if !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("user-agent")) && !cfg.user_agent.is_empty() {
        a.extend([s("-H"), format!("User-Agent: {}", cfg.user_agent)]);
    }
    for (k, v) in headers {
        a.extend([s("-H"), format!("{k}: {v}")]);
    }
    if let Some(p) = proxy_url(cfg) {
        a.extend([s("--custom-proxy"), p]);
    }
    if !cfg.ffmpeg_path.as_os_str().is_empty() && cfg.ffmpeg_path != Path::new("ffmpeg") {
        a.extend([s("--ffmpeg-binary-path"), cfg.ffmpeg_path.to_string_lossy().into_owned()]);
    }
    a
}

/// FFmpeg arguments that mux the sidecar files into `out`.
/// `starts`: (video start, audio start) in seconds when both are known.
pub fn mux_args(video: &Path, audio: Option<&Path>, starts: Option<(f64, f64)>, out: &Path) -> Vec<String> {
    let s = |v: &str| v.to_string();
    let p = |v: &Path| v.to_string_lossy().into_owned();
    let mut a = vec![s("-y"), s("-hide_banner"), s("-loglevel"), s("error"), s("-fflags"), s("+genpts")];
    match audio {
        Some(audio) => {
            // Offsets over 30 s are unrelated clocks, not capture skew:
            // never create minutes of blank lead-in.
            let delta = starts.map(|(v, au)| (au - v).abs()).filter(|d| *d > 0.001 && *d <= 30.0);
            match (delta, starts) {
                // Delay the later stream instead of cutting the other one
                // at a non-keyframe (which shows as a frozen first frame).
                (Some(d), Some((v, au))) if au > v => a.extend([s("-i"), p(video), s("-itsoffset"), format!("{d:.6}"), s("-i"), p(audio)]),
                (Some(d), Some(_)) => a.extend([s("-itsoffset"), format!("{d:.6}"), s("-i"), p(video), s("-i"), p(audio)]),
                _ => a.extend([s("-i"), p(video), s("-i"), p(audio)]),
            }
            a.extend([s("-map"), s("0:v:0"), s("-map"), s("1:a:0")]);
            a.extend([s("-map_metadata"), s("0"), s("-map_chapters"), s("0"), s("-c"), s("copy"), s("-shortest")]);
        }
        None => {
            a.extend([s("-i"), p(video), s("-map"), s("0:v:0")]);
            a.extend([s("-map_metadata"), s("0"), s("-map_chapters"), s("0"), s("-c"), s("copy")]);
        }
    }
    a.extend([s("-avoid_negative_ts"), s("make_zero"), s("-max_interleave_delta"), s("5000000")]);
    if out.extension().is_some_and(|e| e.eq_ignore_ascii_case("mp4")) {
        a.extend([s("-movflags"), s("+faststart")]);
    } else if out.extension().is_some_and(|e| e.eq_ignore_ascii_case("mkv")) {
        a.extend([s("-reserve_index_space"), s("1048576")]);
    }
    a.push(p(out));
    a
}

enum Stop {
    Exited(Option<i32>),
    Cancelled,
    /// Model left public, per the site.
    Status,
    /// Chunk deadline passed.
    Deadline,
}

/// Mux the sidecars into `desired`. Returns the file that holds the
/// recording (the sidecar itself when muxing failed).
fn post_mux(cfg: &AppConfig, dir: &Path, name: &str, desired: &Path, log: &dyn Fn(Level, String)) -> Option<PathBuf> {
    let video = dir.join(format!("{name}.mp4"));
    let audio = dir.join(format!("{name}.m4a"));
    let ext = desired.extension().and_then(|e| e.to_str()).unwrap_or("mkv");
    let tmp = dir.join(format!("{name}.muxing.{ext}"));
    let ff = &cfg.ffmpeg_path;

    if video.exists() && audio.exists() {
        let start = |p: &Path| ffmpeg::probe(ff, p).ok().and_then(|i| i.start_time);
        let starts = start(&video).zip(start(&audio));
        match starts {
            Some((v, a)) => log(Level::INFO, format!("Split A/V: video_start={v:.3}s audio_start={a:.3}s delta={:.3}s", (a - v).abs())),
            None => log(Level::WARN, "Could not probe split A/V start timestamps; regenerating timestamps".into()),
        }
        let _ = std::fs::remove_file(&tmp);
        let (ok, err) = ffmpeg::run_blocking(ff, &mux_args(&video, Some(&audio), starts, &tmp));
        let verified = ok && media::check_playback_ready(ff, &tmp, true).is_ok();
        if verified && media::promote_verified_file(&tmp, desired).is_ok() {
            if video != desired {
                let _ = std::fs::remove_file(&video);
            }
            let _ = std::fs::remove_file(&audio);
            log(Level::INFO, "Post-mux of split A/V complete".into());
            return Some(desired.to_path_buf());
        }
        let _ = std::fs::remove_file(&tmp);
        log(Level::WARN, format!("Post-mux failed validation or replacement ({err}); keeping sidecar files"));
        return Some(video);
    }
    if video.exists() {
        if video == desired {
            return Some(video);
        }
        let _ = std::fs::remove_file(&tmp);
        let (ok, _) = ffmpeg::run_blocking(ff, &mux_args(&video, None, None, &tmp));
        if ok && media::check_playback_ready(ff, &tmp, false).is_ok() && media::promote_verified_file(&tmp, desired).is_ok() {
            let _ = std::fs::remove_file(&video);
            return Some(desired.to_path_buf());
        }
        let _ = std::fs::remove_file(&tmp);
        return Some(video);
    }
    ["mkv", "mp4", "ts"].iter().map(|e| dir.join(format!("{name}.{e}"))).find(|p| p.exists())
}

/// Record with N_m3u8DL-RE until the stream ends, the model leaves
/// public, the chunk limit passes or the request is cancelled.
pub async fn record(cfg: &AppConfig, req: RecordRequest) -> RecordOutcome {
    let emit = req.events.clone();
    let log = |level: Level, message: String| emit(RecorderEvent::Log { level, message });
    let desired = req.output.clone();
    let dir = desired.parent().map(Path::to_path_buf).unwrap_or_default();
    let name = desired.file_stem().and_then(|s| s.to_str()).unwrap_or("recording").to_string();
    let _ = std::fs::create_dir_all(&dir);
    // The URL carries a short-lived signed token: never log it.
    log(Level::INFO, format!("Starting N_m3u8DL-RE recording -> {}", desired.display()));

    // The tool wants the master playlist (it picks video + audio itself).
    // A single-use master was burned when the site plugin read it, so ask
    // for a fresh one; the media playlist is the last resort.
    let mut master = req.source.master_url.clone().filter(|u| !u.is_empty());
    if req.site.info().master_url_is_single_use {
        let select = sm_core::config::ResolutionSelect { wanted_height: cfg.resolution, pref: cfg.resolution_pref };
        master = req.site.get_stream(&select).await.and_then(|s| s.master_url).filter(|u| !u.is_empty());
        if master.is_none() {
            log(Level::WARN, "N_m3u8DL-RE: no fresh master URL, falling back to the media playlist".into());
        }
    }
    let url = master.unwrap_or_else(|| req.source.media_url.clone());
    let args = build_args(cfg, &url, &dir, &name, &req.source.headers);
    let mut cmd = ffmpeg::command(&cfg.n_m3u8dl_path);
    // No FFmpeg pipe: binary merge into separate video/audio files.
    cmd.args(&args).env("N_M3U8DL_NO_FFMPEG_PIPE", "1").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log(Level::ERROR, format!("N_m3u8DL-RE cannot be started ({}): {e}", cfg.n_m3u8dl_path.display()));
            return RecordOutcome::Failed;
        }
    };
    emit(RecorderEvent::Started { file: desired.clone() });

    let mut readers = Vec::new();
    macro_rules! pump {
        ($pipe:expr) => {
            if let Some(pipe) = $pipe {
                let emit = emit.clone();
                readers.push(tokio::spawn(async move {
                    let mut lines = BufReader::new(pipe).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let line = redact_urls(line.trim_end());
                        if !line.is_empty() {
                            emit(RecorderEvent::Log { level: line_level(&line), message: format!("[N_m3u8DL] {line}") });
                        }
                    }
                }));
            }
        };
    }
    pump!(child.stdout.take());
    pump!(child.stderr.take());

    let started = Instant::now();
    let deadline = (cfg.recording_mode == 2 && cfg.chunk_duration_min > 0).then(|| started + Duration::from_secs(cfg.chunk_duration_min as u64 * 60 + 15));
    let mut stats = RecordingStats { started: Some(started), current_file: desired.to_string_lossy().into_owned(), ..Default::default() };
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut next_status = Instant::now() + Duration::from_secs(15);
    let mut non_recordable = 0u32;
    let sidecar = dir.join(format!("{name}.mp4"));

    let stop = loop {
        tokio::select! {
            status = child.wait() => break Stop::Exited(status.ok().and_then(|s| s.code())),
            _ = req.cancel.cancelled() => break Stop::Cancelled,
            _ = tick.tick() => {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    log(Level::INFO, "External recorder exceeded the chunk deadline; finalizing now".into());
                    break Stop::Deadline;
                }
                if Instant::now() >= next_status {
                    next_status = Instant::now() + Duration::from_secs(15);
                    let status = req.site.check_status().await;
                    let ended = matches!(status, Status::Private | Status::Offline | Status::LongOffline | Status::Online | Status::NotExist | Status::Deleted);
                    non_recordable = if ended { non_recordable + 1 } else { 0 };
                    if matches!(status, Status::NotExist | Status::Deleted) || non_recordable >= 2 {
                        log(Level::INFO, format!("Model is no longer live ({}); finalizing external recording", status.as_str()));
                        break Stop::Status;
                    }
                }
                stats.bytes_written = std::fs::metadata(&sidecar).map(|m| m.len()).unwrap_or(stats.bytes_written);
                stats.duration_sec = started.elapsed().as_secs();
                emit(RecorderEvent::Stats(stats.clone()));
            }
        }
    };
    if !matches!(stop, Stop::Exited(_)) {
        let _ = child.start_kill();
        // The process must be gone before its files can be probed or muxed.
        if tokio::time::timeout(Duration::from_secs(15), child.wait()).await.is_err() {
            log(Level::WARN, "Timed out waiting for N_m3u8DL-RE to release its files".into());
        }
    }
    for r in readers {
        let _ = tokio::time::timeout(Duration::from_secs(2), r).await;
    }

    let outcome = match stop {
        Stop::Cancelled => RecordOutcome::Cancelled,
        Stop::Status => RecordOutcome::Ended,
        Stop::Deadline => RecordOutcome::Chunk,
        Stop::Exited(Some(0)) => {
            // --live-record-limit makes the tool exit by itself at the limit
            if deadline.is_some_and(|_| started.elapsed() >= Duration::from_secs(cfg.chunk_duration_min as u64 * 60)) {
                RecordOutcome::Chunk
            } else {
                RecordOutcome::Ended
            }
        }
        Stop::Exited(code) => {
            log(Level::ERROR, format!("N_m3u8DL-RE exited with code {}", code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())));
            RecordOutcome::Failed
        }
    };

    // A partial recording is still worth keeping, whatever stopped it.
    let final_file = {
        let (cfg2, dir2, name2, desired2, emit2) = (cfg.clone(), dir.clone(), name.clone(), desired.clone(), emit.clone());
        tokio::task::spawn_blocking(move || post_mux(&cfg2, &dir2, &name2, &desired2, &|level, message| emit2(RecorderEvent::Log { level, message }))).await.ok().flatten()
    };
    let _ = std::fs::remove_dir_all(dir.join(".tmp_nm3u8dl"));
    match &final_file {
        Some(f) => {
            stats.bytes_written = std::fs::metadata(f).map(|m| m.len()).unwrap_or(0);
            stats.current_file = f.to_string_lossy().into_owned();
            log(Level::INFO, format!("N_m3u8DL-RE recording ended: {} ({} bytes)", f.display(), stats.bytes_written));
        }
        None => log(Level::WARN, "N_m3u8DL-RE produced no output file".into()),
    }
    stats.duration_sec = started.elapsed().as_secs();
    emit(RecorderEvent::Stats(stats));
    if outcome == RecordOutcome::Chunk {
        emit(RecorderEvent::ChunkBoundary);
    }
    if final_file.is_none() && outcome == RecordOutcome::Ended {
        return RecordOutcome::Failed;
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_seq(args: &[String], seq: &[&str]) -> bool {
        args.windows(seq.len()).any(|w| w.iter().zip(seq).all(|(a, b)| a == b))
    }

    #[test]
    fn urls_are_redacted() {
        assert_eq!(redact_urls("INFO : Loading https://cdn/x.m3u8?token=abc done"), "INFO : Loading [URL REDACTED] done");
        assert_eq!(redact_urls("proxy \"http://user:pw@host:1\" and https://b"), "proxy \"[URL REDACTED]\" and [URL REDACTED]");
        assert_eq!(redact_urls("nothing here"), "nothing here");
    }

    #[test]
    fn recorder_args() {
        let mut cfg = AppConfig::default();
        cfg.recording_mode = 2;
        cfg.chunk_duration_min = 90;
        let a = build_args(&cfg, "https://x/m.m3u8", Path::new("out"), "name", &[("Referer".into(), "https://site/".into())]);
        assert_eq!(a[0], "https://x/m.m3u8");
        assert!(has_seq(&a, &["--save-name", "name"]));
        assert!(has_seq(&a, &["--live-record-limit", "01:30:00"]));
        assert!(has_seq(&a, &["-H", "Referer: https://site/"]));
        assert!(a.iter().any(|x| x.starts_with("User-Agent: Mozilla")));
        assert!(!a.iter().any(|x| x == "--ffmpeg-binary-path"));
    }

    #[test]
    fn mux_delays_the_later_stream() {
        let (v, au, out) = (Path::new("a.mp4"), Path::new("a.m4a"), Path::new("a.mkv"));
        let late_audio = mux_args(v, Some(au), Some((10.0, 10.5)), out);
        assert!(has_seq(&late_audio, &["-i", "a.mp4", "-itsoffset", "0.500000", "-i", "a.m4a"]));
        let late_video = mux_args(v, Some(au), Some((10.5, 10.0)), out);
        assert!(has_seq(&late_video, &["-itsoffset", "0.500000", "-i", "a.mp4", "-i", "a.m4a"]));
        for starts in [None, Some((0.0, 400.0)), Some((5.0, 5.0))] {
            let plain = mux_args(v, Some(au), starts, out);
            assert!(!plain.iter().any(|x| x == "-itsoffset"));
            assert!(has_seq(&plain, &["-map", "0:v:0", "-map", "1:a:0"]));
        }
        assert!(has_seq(&mux_args(v, None, None, Path::new("a.mp4")), &["-movflags", "+faststart"]));
    }
}
