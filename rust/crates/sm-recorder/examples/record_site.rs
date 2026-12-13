//! Record a live model through its site plugin for a while and check the
//! file: the same path the app takes (plugin client, stream headers,
//! split audio, playlist rewrite).
//!
//!   cargo run -p sm-recorder --example record_site -- <site> <username|--discover> <seconds> [--keep]
//!
//! `--discover` takes the first model the site lists as online. Only
//! technical facts are printed (events, durations, packet counts). The
//! recording is deleted afterwards unless `--keep` is given.

use sm_core::config::{AppConfig, ResolutionSelect};
use sm_core::recorder::{RecordRequest, RecorderEvent};
use sm_core::site::SitePlugin;
use sm_core::VrConfig;
use sm_recorder::media;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

/// Packets and last timestamp of one stream type, through ffprobe.
fn stream_stats(path: &std::path::Path, kind: &str) -> Option<(usize, f64)> {
    let out = Command::new("ffprobe").args(["-v", "error", "-select_streams", &format!("{kind}:0"), "-show_entries", "packet=pts_time", "-of", "csv=p=0"]).arg(path).output().ok()?;
    let times: Vec<f64> = String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().trim_end_matches(',').parse().ok()).collect();
    let last = times.iter().cloned().fold(f64::MIN, f64::max);
    (!times.is_empty()).then_some((times.len(), last))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let keep = args.iter().any(|a| a == "--keep");
    args.retain(|a| a != "--keep");
    let (Some(site), Some(user), Some(seconds)) = (args.first(), args.get(1), args.get(2).and_then(|s| s.parse::<u64>().ok())) else {
        anyhow::bail!("usage: record_site <site> <username|--discover> <seconds> [--keep]");
    };
    sm_net::HttpClient::global_init();
    let ctx = sm_sites::probe::default_context();
    let username = if user == "--discover" {
        let http = sm_net::HttpClient::from_config(&AppConfig::default());
        let name = sm_sites::find(site).map(|e| e.info.name).ok_or_else(|| anyhow::anyhow!("unknown site {site}"))?;
        let models = sm_sites::discover::online_models(name, &http).await.map_err(|e| anyhow::anyhow!("discover: {e}"))?;
        models.into_iter().next().ok_or_else(|| anyhow::anyhow!("no online model listed"))?
    } else {
        user.clone()
    };
    let plugin: Arc<dyn SitePlugin> = Arc::from(sm_sites::create(site, &username, &ctx).ok_or_else(|| anyhow::anyhow!("unknown site {site}"))?);
    // The model name stays out of the output: it is not needed to judge the result.
    let status = plugin.check_status().await;
    println!("status: {}", status.as_str());
    if !status.is_recordable() {
        anyhow::bail!("model is not public");
    }
    let mut cfg = AppConfig::default();
    cfg.resume_grace_sec = 30;
    let select = ResolutionSelect { wanted_height: cfg.resolution, pref: cfg.resolution_pref };
    let source = plugin.get_stream(&select).await.ok_or_else(|| anyhow::anyhow!("no stream"))?;
    println!(
        "stream: {}x{} split_audio={} rewrite={} headers=[{}] plugin_client={}",
        source.width,
        source.height,
        source.audio_url.is_some(),
        source.needs_playlist_rewrite,
        source.headers.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(", "),
        plugin.fetcher().is_some()
    );

    let output = std::env::temp_dir().join(format!("sm-record-site-{}.mkv", std::process::id()));
    let cancel = CancellationToken::new();
    let previews = Arc::new(AtomicUsize::new(0));
    let p2 = previews.clone();
    let t0 = Instant::now();
    let req = RecordRequest {
        source,
        site: plugin.clone(),
        output: output.clone(),
        vr: VrConfig::default(),
        cancel: cancel.clone(),
        events: Arc::new(move |ev| match ev {
            RecorderEvent::Log { level, message } => println!("[{:>5.1}s] {level} {message}", t0.elapsed().as_secs_f64()),
            RecorderEvent::Resolution { width, height } => println!("[{:>5.1}s] resolution {width}x{height}", t0.elapsed().as_secs_f64()),
            RecorderEvent::Preview(_) => {
                p2.fetch_add(1, Ordering::Relaxed);
            }
            RecorderEvent::Started { .. } => println!("[{:>5.1}s] started", t0.elapsed().as_secs_f64()),
            _ => {}
        }),
    };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        cancel.cancel();
    });
    let outcome = sm_recorder::record(&cfg, req).await;
    println!("outcome: {outcome:?} after {:.1}s, {} preview frames", t0.elapsed().as_secs_f64(), previews.load(Ordering::Relaxed));

    let result = (|| -> anyhow::Result<()> {
        let info = media::check_playback_ready(&cfg.ffmpeg_path, &output, false).map_err(|e| anyhow::anyhow!("not playable: {e}"))?;
        println!(
            "file: {:.2}s {}x{} {} / {} {} bytes",
            info.duration.unwrap_or(0.0),
            info.width,
            info.height,
            info.video_codec,
            if info.audio_codec.is_empty() { "no audio" } else { &info.audio_codec },
            std::fs::metadata(&output)?.len()
        );
        let (v, a) = (stream_stats(&output, "v"), stream_stats(&output, "a"));
        if let (Some((vn, vt)), Some((an, at))) = (v, a) {
            println!("video: {vn} packets, last at {vt:.3}s; audio: {an} packets, last at {at:.3}s; A/V end difference {:.3}s", vt - at);
        }
        let decode = Command::new(&cfg.ffmpeg_path).args(["-v", "error", "-i"]).arg(&output).args(["-f", "null", "-"]).output()?;
        let errors = String::from_utf8_lossy(&decode.stderr).lines().count();
        println!("full decode: {} ({errors} error lines), timestamp issues: {}", if decode.status.success() { "ok" } else { "FAILED" }, media::has_timestamp_issues(&cfg.ffmpeg_path, &output));
        Ok(())
    })();
    if keep {
        println!("kept: {}", output.display());
    } else {
        let _ = std::fs::remove_file(&output);
    }
    result
}
