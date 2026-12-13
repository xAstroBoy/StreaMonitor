//! Record a live model through its site plugin for a while and check the
//! file: the same path the app takes (plugin client, stream headers,
//! split audio, playlist rewrite).
//!
//!   cargo run -p sm-recorder --example record_site -- <site> <username|--discover> <seconds> [--keep] [--live]
//!
//! `--live` attaches a viewer 8 s in and reports rate and spacing of the
//! frames of both preview tiers, and the CPU time of the live decoder.
//! `--discover` takes the first model the site lists as online. Only
//! technical facts are printed (events, durations, packet counts). The
//! recording is deleted afterwards unless `--keep` is given.

use sm_core::config::{AppConfig, ResolutionSelect};
use sm_core::recorder::{LiveDemand, RecordRequest, RecorderEvent};
use std::sync::Mutex;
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

/// CPU time a process has used so far, in seconds.
fn cpu_seconds(pid: usize) -> Option<f64> {
    if pid == 0 {
        return None;
    }
    let out = Command::new("powershell").args(["-NoProfile", "-Command", &format!("(Get-Process -Id {pid}).TotalProcessorTime.TotalSeconds")]).output().ok()?;
    String::from_utf8_lossy(&out.stdout).trim().replace(',', ".").parse().ok()
}

/// Delivered rate and spacing of a series of frame arrivals.
fn report_intervals(what: &str, times: &[Instant]) {
    if times.len() < 3 {
        println!("{what}: {} frames", times.len());
        return;
    }
    let mut gaps: Vec<f64> = times.windows(2).map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0).collect();
    let span = (times[times.len() - 1] - times[0]).as_secs_f64();
    let mean = gaps.iter().sum::<f64>() / gaps.len() as f64;
    let sd = (gaps.iter().map(|g| (g - mean).powi(2)).sum::<f64>() / gaps.len() as f64).sqrt();
    gaps.sort_by(|a, b| a.total_cmp(b));
    let pct = |p: f64| gaps[((gaps.len() - 1) as f64 * p) as usize];
    println!(
        "{what}: {} frames in {span:.1}s = {:.1} fps; gap mean {mean:.1} ms, median {:.1}, p95 {:.1}, p99 {:.1}, max {:.1}; jitter (std dev) {sd:.1} ms",
        times.len(),
        gaps.len() as f64 / span,
        pct(0.5),
        pct(0.95),
        pct(0.99),
        pct(1.0)
    );
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let keep = args.iter().any(|a| a == "--keep");
    let live = args.iter().any(|a| a == "--live");
    args.retain(|a| a != "--keep" && a != "--live");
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
    let demand = LiveDemand::new();
    let tile_times = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let live_frames = Arc::new(Mutex::new(Vec::<(Instant, i64, usize, u32, u32)>::new()));
    let audio_samples = Arc::new(AtomicUsize::new(0));
    let live_pid = Arc::new(AtomicUsize::new(0));
    let (tt, lf, asamp, lpid) = (tile_times.clone(), live_frames.clone(), audio_samples.clone(), live_pid.clone());
    let req = RecordRequest {
        source,
        site: plugin.clone(),
        output: output.clone(),
        vr: VrConfig::default(),
        cancel: cancel.clone(),
        events: Arc::new(move |ev| match ev {
            RecorderEvent::Log { level, message } => {
                if let Some(pid) = message.split("decoder started (pid ").nth(1).and_then(|r| r.split(',').next()).and_then(|p| p.parse::<usize>().ok()) {
                    lpid.store(pid, Ordering::Relaxed);
                }
                println!("[{:>5.1}s] {level} {message}", t0.elapsed().as_secs_f64())
            }
            RecorderEvent::Resolution { width, height } => println!("[{:>5.1}s] resolution {width}x{height}", t0.elapsed().as_secs_f64()),
            RecorderEvent::Preview(_) => {
                p2.fetch_add(1, Ordering::Relaxed);
                tt.lock().unwrap().push(Instant::now());
            }
            RecorderEvent::Live(f) => lf.lock().unwrap().push((Instant::now(), f.pts_ms.unwrap_or(0), f.jpeg.as_ref().map_or(0, |j| j.len()), f.width, f.height)),
            RecorderEvent::LiveAudio(s) => {
                asamp.fetch_add(s.len(), Ordering::Relaxed);
            }
            RecorderEvent::Started { .. } => println!("[{:>5.1}s] started", t0.elapsed().as_secs_f64()),
            _ => {}
        }),
        live: demand.clone(),
    };
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        cancel.cancel();
    });
    // A viewer opens the live view 8 s into the recording and stays.
    let cpu = Arc::new(Mutex::new(None::<(f64, f64, f64)>));
    if live {
        let (demand, live_pid, cpu) = (demand.clone(), live_pid.clone(), cpu.clone());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(8)).await;
            let _guard = demand.acquire();
            println!("[{:>5.1}s] viewer attached", t0.elapsed().as_secs_f64());
            tokio::time::sleep(Duration::from_secs(6)).await;
            let pid = live_pid.load(Ordering::Relaxed);
            let (a, at) = (cpu_seconds(pid), Instant::now());
            tokio::time::sleep(Duration::from_secs(seconds.saturating_sub(8 + 6 + 3).max(1))).await;
            let (b, bt) = (cpu_seconds(pid), Instant::now());
            if let (Some(a), Some(b)) = (a, b) {
                *cpu.lock().unwrap() = Some((b - a, (bt - at).as_secs_f64(), 0.0));
            }
            std::future::pending::<()>().await;
        });
    }
    let outcome = sm_recorder::record(&cfg, req).await;
    println!("outcome: {outcome:?} after {:.1}s, {} preview frames", t0.elapsed().as_secs_f64(), previews.load(Ordering::Relaxed));
    if live {
        let tiles = tile_times.lock().unwrap().clone();
        report_intervals("tile tier (before)", &tiles);
        let frames = live_frames.lock().unwrap().clone();
        // The first second is the start-up of the view.
        let steady: Vec<_> = frames.iter().skip(30).cloned().collect();
        report_intervals("live tier (after)", &steady.iter().map(|f| f.0).collect::<Vec<_>>());
        if let (Some(first), Some(last)) = (steady.first(), steady.last()) {
            // How far delivery strays from the media clock.
            let errs: Vec<f64> = steady.iter().map(|f| (f.0 - first.0).as_secs_f64() * 1000.0 - (f.1 - first.1) as f64).collect();
            let (min, max) = errs.iter().fold((f64::MAX, f64::MIN), |(lo, hi), e| (lo.min(*e), hi.max(*e)));
            let bytes: usize = steady.iter().map(|f| f.2).sum();
            println!(
                "live tier: {}x{}, media time covered {:.1}s in {:.1}s wall, delivery vs media clock {:+.0}..{:+.0} ms, avg JPEG {} KiB",
                last.3,
                last.4,
                (last.1 - first.1) as f64 / 1000.0,
                (last.0 - first.0).as_secs_f64(),
                min,
                max,
                bytes / steady.len() / 1024
            );
        }
        let hitches: Vec<String> = frames
            .windows(2)
            .skip(30)
            .filter(|w| (w[1].0 - w[0].0).as_millis() > 100)
            .map(|w| format!("{:.0} ms at {:.1}s", (w[1].0 - w[0].0).as_secs_f64() * 1000.0, (w[1].0 - t0).as_secs_f64()))
            .collect();
        println!("live tier: {} gaps over 100 ms{}{}", hitches.len(), if hitches.is_empty() { "" } else { ": " }, hitches.join(", "));
        if let Some(first) = frames.first() {
            println!("live tier: first frame {:.1}s after the viewer attached", (first.0 - t0).as_secs_f64() - 8.0);
        }
        println!("live audio: {:.1}s of samples", audio_samples.load(Ordering::Relaxed) as f64 / 2.0 / 48_000.0);
        match *cpu.lock().unwrap() {
            Some((used, wall, _)) => println!("live decoder CPU: {used:.1}s over {wall:.1}s = {:.0}% of one core", used / wall * 100.0),
            None => println!("live decoder CPU: not measured"),
        }
    }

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
