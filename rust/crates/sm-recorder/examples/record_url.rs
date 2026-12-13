//! Record any HLS URL for a while and check the result.
//!
//!   cargo run -p sm-recorder --example record_url -- <m3u8> <seconds> [output]
//!       [--chunk-min N | --chunk-mb N] [--encoder x264|x265] [--all-frames]
//!
//! A master playlist is resolved to its best variant. Afterwards the file
//! is validated and a contact sheet is written next to it.

use async_trait::async_trait;
use sm_core::config::{AppConfig, ResolutionSelect};
use sm_core::recorder::{RecordRequest, RecorderEvent};
use sm_core::site::{SiteInfo, SitePlugin, StreamSource};
use sm_core::{EncoderType, Status, VrConfig};
use sm_recorder::{m3u8, media, Fetcher, PreviewOptions, RecorderOptions, ReqwestFetcher};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

struct AnySite;

#[async_trait]
impl SitePlugin for AnySite {
    fn info(&self) -> SiteInfo {
        SiteInfo { name: "URL", slug: "URL", color: 0, allow_ffmpeg_network_fetch: true, prefer_external_recorder: false, master_url_is_single_use: false, is_vr: false }
    }
    fn username(&self) -> String {
        "url".into()
    }
    fn set_username(&self, _: &str) {}
    async fn check_status(&self) -> Status {
        Status::Public
    }
    async fn get_stream(&self, _: &ResolutionSelect) -> Option<StreamSource> {
        None
    }
    fn website_url(&self) -> String {
        String::new()
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut positional = Vec::new();
    let mut cfg = AppConfig::default();
    let mut preview = PreviewOptions::default();
    let mut i = 0;
    while i < args.len() {
        let value = |i: usize| args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--chunk-min" => {
                cfg.recording_mode = 2;
                cfg.chunk_duration_min = value(i).parse()?;
                i += 1;
            }
            "--chunk-mb" => {
                cfg.recording_mode = 1;
                cfg.chunk_size_mb = value(i).parse()?;
                i += 1;
            }
            "--encoder" => {
                cfg.encoding.encoder = if value(i) == "x265" { EncoderType::X265 } else { EncoderType::X264 };
                cfg.encoding.preset = "veryfast".into();
                i += 1;
            }
            "--all-frames" => preview.keyframes_only = false,
            other => positional.push(other.to_string()),
        }
        i += 1;
    }
    let Some(url) = positional.first().cloned() else {
        anyhow::bail!("usage: record_url <m3u8> <seconds> [output] [--chunk-min N | --chunk-mb N] [--encoder x264|x265] [--all-frames]");
    };
    let seconds: u64 = positional.get(1).and_then(|s| s.parse().ok()).unwrap_or(30);
    let output = PathBuf::from(positional.get(2).cloned().unwrap_or_else(|| "record_url.mkv".into()));

    // Resolve a master playlist to its best variant.
    let http = ReqwestFetcher::new(&cfg);
    let resp = http.get(&url, &[], Duration::from_secs(15)).await;
    anyhow::ensure!(resp.ok(), "cannot fetch {url}: HTTP {}", resp.status);
    let body = resp.text();
    let mut source = StreamSource { media_url: url.clone(), ..Default::default() };
    if m3u8::is_master(&body) {
        let variants = m3u8::parse_master(&body, &url);
        let best = m3u8::best_variant(&variants).ok_or_else(|| anyhow::anyhow!("master playlist without variants"))?;
        println!("master playlist: {} variants, using {}x{} @ {} kb/s", variants.len(), best.width, best.height, best.bandwidth / 1000);
        source = StreamSource { master_url: Some(url.clone()), media_url: best.url.clone(), width: best.width, height: best.height, ..Default::default() };
    }

    let cancel = CancellationToken::new();
    let previews = Arc::new(Mutex::new((0u32, 0usize, Instant::now(), Vec::<f64>::new())));
    let last_jpeg = Arc::new(Mutex::new(None));
    let (p2, j2) = (previews.clone(), last_jpeg.clone());
    let started = Instant::now();
    let events: Arc<dyn Fn(RecorderEvent) + Send + Sync> = Arc::new(move |ev| match ev {
        RecorderEvent::Started { file } => println!("started -> {}", file.display()),
        RecorderEvent::Resolution { width, height } => println!("[{:6.1}s] resolution {width}x{height}", started.elapsed().as_secs_f64()),
        RecorderEvent::ChunkBoundary => println!("[{:6.1}s] chunk boundary", started.elapsed().as_secs_f64()),
        RecorderEvent::Log { level, message } => println!("[{:6.1}s] {level} {message}", started.elapsed().as_secs_f64()),
        RecorderEvent::Stats(s) => {
            if s.duration_sec % 5 == 0 {
                println!("[{:6.1}s] {} bytes, {} segments, {:.0} KB/s, {} stalls, {} restarts", started.elapsed().as_secs_f64(), s.bytes_written, s.segments_recorded, s.current_speed, s.stalls_detected, s.restarts_performed);
            }
        }
        RecorderEvent::Preview(f) => {
            let mut p = p2.lock().unwrap();
            if p.0 > 0 {
                let gap = p.2.elapsed().as_secs_f64();
                p.3.push(gap);
            }
            p.0 += 1;
            p.1 = f.jpeg.as_ref().map(|j| j.len()).unwrap_or(0);
            p.2 = Instant::now();
            if p.0 == 1 {
                println!("[{:6.1}s] first preview {}x{}, {} byte JPEG", started.elapsed().as_secs_f64(), f.width, f.height, p.1);
            }
            *j2.lock().unwrap() = f.jpeg.clone();
        }
        RecorderEvent::Live(_) | RecorderEvent::LiveAudio(_) => {}
    });
    let stop = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        println!("--- time is up, cancelling ---");
        stop.cancel();
    });
    let req = RecordRequest { source, site: Arc::new(AnySite), output: output.clone(), vr: VrConfig::default(), cancel, events, live: Default::default() };
    let opts = RecorderOptions { preview: Some(preview), ..Default::default() };
    let outcome = sm_recorder::record_with(&cfg, req, opts).await;
    println!("outcome: {outcome:?} after {:.1}s", started.elapsed().as_secs_f64());

    {
        let p = previews.lock().unwrap();
        let mut gaps = p.3.clone();
        gaps.sort_by(|a, b| a.total_cmp(b));
        let median = gaps.get(gaps.len() / 2).copied().unwrap_or(0.0);
        println!("previews: {} frames, median gap {median:.2}s, max gap {:.2}s, last JPEG {} bytes", p.0, gaps.last().copied().unwrap_or(0.0), p.1);
    }
    if let Some(jpeg) = last_jpeg.lock().unwrap().as_ref() {
        let path = output.with_extension("preview.jpg");
        std::fs::write(&path, jpeg)?;
        println!("last preview frame: {}", path.display());
    }

    let (ffmpeg, file) = (cfg.ffmpeg_path.clone(), output.clone());
    let check = tokio::task::spawn_blocking(move || media::check_playback_ready(&ffmpeg, &file, false)).await?;
    match check {
        Ok(info) => println!(
            "file OK: {:.1}s, {}x{}, {} / {}, {} bytes",
            info.duration.unwrap_or(0.0),
            info.width,
            info.height,
            info.video_codec,
            if info.has_audio { info.audio_codec.as_str() } else { "no audio" },
            std::fs::metadata(&output).map(|m| m.len()).unwrap_or(0)
        ),
        Err(e) => anyhow::bail!("file is NOT playable: {e}"),
    }
    let sheet = sm_recorder::generate_thumbnail(&cfg, &output).await?;
    println!("contact sheet: {}", sheet.display());
    Ok(())
}
