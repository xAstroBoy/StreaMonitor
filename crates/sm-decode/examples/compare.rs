//! Compare native frame grabs with ffmpeg and measure decode cost.
//!
//! cargo run --release -p sm-decode --example compare -- <ffmpeg> <file>...
//!
//! For every file: probe, grab frames at 5 times (exact and keyframe
//! accuracy) natively and through ffmpeg at the same size, print PSNR, then
//! decode the whole video track as a live view would (all frames, and
//! keyframes only) and print the CPU cost per second of video.

use sm_decode::{fallback, Accuracy, FrameGrabber, LiveDecoder, LiveOptions};
use std::path::Path;
use std::time::Instant;

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let mse: f64 = a.iter().zip(b).map(|(x, y)| (*x as f64 - *y as f64).powi(2)).sum::<f64>() / a.len().max(1) as f64;
    if mse == 0.0 {
        99.0
    } else {
        10.0 * (255.0f64 * 255.0 / mse).log10()
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // SM_DECODER=auto|gpu|cpu picks the backend (default auto).
    if let Ok(p) = std::env::var("SM_DECODER") {
        sm_decode::set_decoder_preference(sm_decode::DecoderPreference::parse(&p));
    }
    println!("decoder preference: {:?}, nvdec: {}", sm_decode::decoder_preference(), sm_decode::nvdec::available());
    let ffmpeg = Path::new(&args[0]);
    for file in &args[1..] {
        let path = Path::new(file);
        let t0 = Instant::now();
        let probe = match sm_decode::probe(path) {
            Ok(p) => p,
            Err(e) => {
                println!("{file}: probe failed: {e}");
                continue;
            }
        };
        let v = probe.video().cloned().unwrap_or_default();
        let dur = probe.best_duration().unwrap_or(0.0);
        println!("{file}: {} {}x{} {:.2}fps dur={:?} scanned={:?} start={:?} probe={:?}", v.codec_name, v.width, v.height, v.fps, probe.duration, probe.scanned_duration, probe.start_time, t0.elapsed());
        let (w, h) = sm_decode::fit_width(v.width, v.height, 320);
        let mut g = match FrameGrabber::open(path) {
            Ok(g) => g,
            Err(e) => {
                println!("  grabber: {e}");
                continue;
            }
        };
        let times: Vec<f64> = (0..5).map(|i| dur * (0.1 + 0.2 * i as f64)).collect();
        for &t in &times {
            let t1 = Instant::now();
            let native = g.grab_rgb(t, w, h, Accuracy::Exact);
            let dt = t1.elapsed();
            let t2 = Instant::now();
            let key = g.grab_rgb(t, w, h, Accuracy::Keyframe);
            let kt = t2.elapsed();
            let reference = fallback::grab_rgb(ffmpeg, file, t, w, h);
            match (native, reference) {
                (Ok(n), Ok(r)) => println!(
                    "  t={t:8.2} exact: {:.2} dB (frame {:.3}s, {:?})  keyframe: {} ({:?})",
                    psnr(&n.rgb, &r.rgb),
                    n.time,
                    dt,
                    key.map(|k| format!("frame {:.3}s", k.time)).unwrap_or_else(|e| e.to_string()),
                    kt
                ),
                (n, r) => println!("  t={t:8.2} native={:?} ffmpeg={:?}", n.err(), r.err()),
            }
        }
        // Live cost: decode the whole track at 480 px.
        for keyframes_only in [false, true] {
            let mut demux = FrameGrabber::open(path).unwrap();
            let track = demux.track().clone();
            let mut live = LiveDecoder::new(LiveOptions { width: 960, fps: 30.0, keyframes_only, skip_black: false, scaler: sm_decode::frame::Scaler::Bilinear });
            live.set_track(&track);
            let packets = demux.read_packets(0.0, 30.0 * 60.0);
            let span = packets.last().map(|p| p.pts).unwrap_or(0) - packets.first().map(|p| p.pts).unwrap_or(0);
            let secs = span as f64 / track.timescale as f64;
            let cpu0 = cpu_time();
            let wall = Instant::now();
            let mut out = 0;
            for p in &packets {
                if let Some(img) = live.push(p) {
                    // what the live tier does with every frame
                    let _ = img.jpeg(78);
                    out += 1;
                }
            }
            let cpu = cpu_time() - cpu0;
            println!(
                "  live [{}] keyframes_only={keyframes_only}: {out} frames over {secs:.1}s video, cpu {:.3}s wall {:.3}s => {:.1}% of one core per stream",
                live.describe(),
                cpu,
                wall.elapsed().as_secs_f64(),
                100.0 * cpu / secs.max(0.001)
            );
        }
    }
}

#[cfg(windows)]
fn cpu_time() -> f64 {
    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct FileTime(u32, u32);
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn GetProcessTimes(p: isize, c: *mut FileTime, e: *mut FileTime, k: *mut FileTime, u: *mut FileTime) -> i32;
    }
    let (mut c, mut e, mut k, mut u) = (FileTime::default(), FileTime::default(), FileTime::default(), FileTime::default());
    // SAFETY: plain Win32 call with valid out-pointers.
    unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    let t = |f: FileTime| ((f.1 as u64) << 32 | f.0 as u64) as f64 / 1e7;
    t(k) + t(u)
}

#[cfg(not(windows))]
fn cpu_time() -> f64 {
    std::fs::read_to_string("/proc/self/stat").ok().and_then(|s| {
        let f: Vec<&str> = s.rsplit(')').next()?.split_whitespace().collect();
        Some((f.get(11)?.parse::<f64>().ok()? + f.get(12)?.parse::<f64>().ok()?) / 100.0)
    }).unwrap_or(0.0)
}
