//! Remux files (concatenated in order, like the segment feeder does) into
//! one Matroska file with sm-media.
//!
//! `cargo run -p sm-media --example remux -- out.mkv in1.ts [in2.ts ...]`
//! Options: `--chunk N` (bytes per push, default 65536), `--append`
//! (continue out.mkv), `--kill-after N` (abort without finishing after N
//! bytes: crash simulation), `--repair` (only repair out.mkv), `--files`
//! (inputs are finished files: remux / join them). The output container
//! follows the extension (.mkv, .mp4 fragmented, .ts).

use sm_media::{RemuxError, RemuxOptions, Remuxer};
use std::path::PathBuf;

fn main() {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let mut flag = |name: &str| -> Option<String> {
        let i = args.iter().position(|a| a == name)?;
        args.remove(i);
        if i < args.len() && !args[i].starts_with("--") {
            Some(args.remove(i))
        } else {
            Some(String::new())
        }
    };
    let chunk: usize = flag("--chunk").and_then(|v| v.parse().ok()).unwrap_or(65536);
    let append = flag("--append").is_some();
    let repair = flag("--repair").is_some();
    let kill_after: Option<usize> = flag("--kill-after").and_then(|v| v.parse().ok());
    let files = flag("--files").is_some();
    let out = PathBuf::from(args.first().expect("usage: remux out.mkv inputs..."));
    if files {
        // finished files (any container) remuxed / joined
        let inputs: Vec<PathBuf> = args[1..].iter().map(PathBuf::from).collect();
        match sm_media::remux_files(&inputs, &out, &sm_media::FileOptions::default()) {
            Ok(r) => println!("written {} bytes, {:.3}s, {} packets, {} epochs, warnings: {}", r.finished.bytes, r.finished.duration_ms as f64 / 1000.0, r.packets, r.epochs, r.warnings.summary()),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        }
        return;
    }
    if repair {
        match sm_media::repair(&out) {
            Ok(i) => println!("repaired: {} clusters, end {:.3}s, cut {} bytes", i.clusters, i.end_ns as f64 / 1e9, i.truncated_bytes),
            Err(e) => {
                eprintln!("repair failed: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    let opts = RemuxOptions { format: sm_media::OutputFormat::from_path(&out).unwrap_or_default(), ..Default::default() };
    let mut r = if append { Remuxer::append(&out, opts).expect("append") } else { Remuxer::create(&out, opts) };
    let mut fed = 0usize;
    let mut part = 1;
    for input in &args[1..] {
        let data = std::fs::read(input).expect("read input");
        for c in data.chunks(chunk.max(1)) {
            if kill_after.is_some_and(|k| fed >= k) {
                println!("killed after {fed} bytes (file left unfinished)");
                std::mem::forget(r);
                std::process::exit(0);
            }
            fed += c.len();
            let mut res = r.push(c);
            while let Err(RemuxError::SplitRequired(why)) = &res {
                part += 1;
                let ext = out.extension().unwrap_or_default().to_string_lossy().into_owned();
                let next = out.with_file_name(format!("{}_part{part}.{ext}", out.file_stem().unwrap().to_string_lossy()));
                println!("split: {why} -> {}", next.display());
                r.split_to(&next).expect("split");
                res = r.push(&[]);
            }
            if let Err(e) = res {
                eprintln!("error: {e}");
                std::process::exit(2);
            }
        }
    }
    let s = r.stats();
    let done = r.finish().expect("finish");
    println!(
        "dims={:?} audio={} packets in/out={}/{} epochs={} max_adjust={}ms warnings: {}",
        s.dims,
        s.has_audio,
        s.packets_in,
        s.packets_written,
        s.timeline_epochs,
        s.max_adjust_ns / 1_000_000,
        s.warnings.summary()
    );
    if let Some(d) = done {
        println!("written {} bytes, {:.3}s, {} clusters, {} cues", d.bytes, d.duration_ms as f64 / 1000.0, d.clusters, d.cues);
    }
}
