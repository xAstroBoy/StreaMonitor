//! Timing of thumbnail work on a real file: a cover grab (the DLNA
//! thumbnail path) and a contact sheet of `cols x rows` frame-accurate tiles.
//!
//! cargo run --release -p sm-decode --example thumbbench -- FILE [COLS ROWS TILE_W] [--seq]

use sm_decode::{Accuracy, FrameGrabber};
use std::path::Path;
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let seq = args.iter().any(|a| a == "--seq");
    let args: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let path = Path::new(args.first().expect("usage: thumbbench FILE [COLS ROWS TILE_W]").as_str());
    let cols: usize = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(5);
    let rows: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(6);
    let tile_w: u32 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(760);

    let t = Instant::now();
    let probe = sm_decode::probe(path).expect("probe");
    let v = probe.video().expect("video").clone();
    let dur = probe.best_duration().unwrap_or(0.0);
    println!("{}: {} {}x{} {:.0}s, probe {:.0} ms", path.display(), v.codec_name, v.width, v.height, dur, t.elapsed().as_secs_f64() * 1e3);

    // Cover: like strea-dlna (15 % in, 600 px, first non-black keyframe).
    for _ in 0..2 {
        let t = Instant::now();
        let jpg = sm_decode::thumbnail_jpeg(path, dur * 0.15, 600, 85).expect("cover");
        println!("cover: {:.0} ms ({} bytes)", t.elapsed().as_secs_f64() * 1e3, jpg.len());
    }

    let n = cols * rows;
    let times: Vec<f64> = (0..n).map(|i| dur * 0.02 + (i as f64 + 0.5) * dur * 0.97 / n as f64).collect();
    let (w, h) = sm_decode::fit_width(v.width, v.height, tile_w);
    for acc in [Accuracy::Keyframe, Accuracy::Exact] {
        // --no-seq-exact: skip the slow sequential exact pass (huge HEVC).
        let skip_seq = acc == Accuracy::Exact && std::env::args().any(|a| a == "--no-seq-exact");
        let t = Instant::now();
        let mut g = FrameGrabber::open(path).expect("open");
        let mut ok = 0;
        let mut sum = 0u64;
        let mut convert = 0.0;
        for &tm in times.iter().filter(|_| !skip_seq) {
            if let Ok(f) = g.grab(tm, acc) {
                let c = Instant::now();
                let f = f.to_rgb(w, h);
                convert += c.elapsed().as_secs_f64();
                ok += 1;
                sum += f.rgb.iter().step_by(97).map(|&b| b as u64).sum::<u64>();
            }
        }
        println!("sheet sequential {acc:?} {n} tiles {w}x{h}: {:.0} ms ({ok} ok, checksum {sum}; scaling {:.0} ms)", t.elapsed().as_secs_f64() * 1e3, convert * 1e3);
        if seq {
            continue;
        }
        {
            let t = Instant::now();
            let tiles = sm_decode::grab_tiles(path, &times, w, h, acc, 0, &|| false).expect("tiles");
            let ok = tiles.iter().filter(|r| r.is_ok()).count();
            let sum: u64 = tiles.iter().flatten().map(|f| f.rgb.iter().step_by(97).map(|&b| b as u64).sum::<u64>()).sum();
            println!("sheet parallel   {acc:?} {n} tiles {w}x{h}: {:.0} ms ({ok} ok, checksum {sum})", t.elapsed().as_secs_f64() * 1e3);
        }
    }
    if !seq {
        // Contact-sheet policy: a keyframe within 8 % of a slot before the time, else exact.
        let slot = dur * 0.97 / n as f64;
        let t = Instant::now();
        let g = FrameGrabber::open(path).expect("open");
        let tiles = g.parallel(n, 0, &|| false, |g, i| g.grab_near_rgb(times[i], times[i] - slot * 0.08, w, h));
        let ok = tiles.iter().flatten().filter(|r| r.is_ok()).count();
        let off: f64 = tiles.iter().flatten().flatten().zip(&times).map(|(f, t)| (f.time - t).abs()).fold(0.0, f64::max);
        println!("sheet parallel   Near {n} tiles: {:.0} ms ({ok} ok, max offset {off:.2}s, {} jobs)", t.elapsed().as_secs_f64() * 1e3, g.default_jobs());
    }
}
