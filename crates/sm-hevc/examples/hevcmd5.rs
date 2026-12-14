//! Decode a raw Annex B HEVC stream and print one MD5 per output frame,
//! hashed like `ffmpeg -f framemd5 -pix_fmt yuv420p` (8-bit) or
//! `yuv420p10le` (10-bit), so the two lists can be compared line by line.
//!
//! usage: hevcmd5 <input.hevc> [--time] [--yuv out.yuv] [--threads N]

use md5::{Digest, Md5};
use sm_hevc::{DecodedFrame, Decoder};
use std::io::Write;

/// Split an Annex B stream into access units the way FFmpeg's HEVC parser
/// does: a new AU starts at an AUD / parameter set / prefix SEI or at a VCL
/// NAL with first_slice_segment_in_pic_flag, once the current AU has a VCL.
fn split_aus(data: &[u8]) -> Vec<Vec<u8>> {
    let nals = sm_hevc::bits::annexb_nals(data);
    let mut aus = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut has_vcl = false;
    for n in nals {
        if n.len() < 2 {
            continue;
        }
        let t = (n[0] >> 1) & 0x3f;
        let layer = ((n[0] & 1) << 5) | (n[1] >> 3);
        let starts = if layer > 0 {
            false
        } else if t < 32 {
            n.len() > 2 && n[2] & 0x80 != 0
        } else {
            matches!(t, 32..=35 | 39 | 41..=44 | 48..=55)
        };
        if starts && has_vcl {
            aus.push(std::mem::take(&mut cur));
            has_vcl = false;
        }
        cur.extend_from_slice(&[0, 0, 0, 1]);
        cur.extend_from_slice(n);
        if t < 32 {
            has_vcl = true;
        }
    }
    if !cur.is_empty() {
        aus.push(cur);
    }
    aus
}

fn frame_bytes(f: &DecodedFrame) -> Vec<u8> {
    let mut out = Vec::new();
    for p in [&f.y, &f.u, &f.v] {
        if f.bit_depth > 8 {
            for &s in p.iter() {
                out.extend_from_slice(&s.to_le_bytes());
            }
        } else {
            out.extend(p.iter().map(|&s| s as u8));
        }
    }
    out
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: hevcmd5 <input.hevc> [--time] [--yuv out.yuv]");
        std::process::exit(2);
    }
    let data = std::fs::read(&args[1]).expect("read input");
    let time = args.iter().any(|a| a == "--time");
    let mut yuv = args
        .iter()
        .position(|a| a == "--yuv")
        .and_then(|i| args.get(i + 1))
        .map(|p| std::io::BufWriter::new(std::fs::File::create(p).expect("create yuv")));
    let aus = split_aus(&data);
    let mut dec = Decoder::new();
    if let Some(t) = args.iter().position(|a| a == "--threads").and_then(|i| args.get(i + 1)) {
        dec.threads = t.parse().expect("--threads N");
    }
    let start = std::time::Instant::now();
    let mut n = 0usize;
    let mut emit = |frames: Vec<DecodedFrame>, n: &mut usize| {
        for f in frames {
            if !time {
                let b = frame_bytes(&f);
                let d = Md5::digest(&b);
                let hex: String = d.iter().map(|x| format!("{x:02x}")).collect();
                println!("{} {}x{} {}", *n, f.width, f.height, hex);
                if let Some(w) = yuv.as_mut() {
                    w.write_all(&b).unwrap();
                }
            }
            *n += 1;
        }
    };
    for (i, au) in aus.iter().enumerate() {
        let out = dec.decode(au, Some(i as u64));
        emit(out, &mut n);
    }
    let out = dec.flush();
    emit(out, &mut n);
    let el = start.elapsed().as_secs_f64();
    eprintln!(
        "frames {} decoded {} errors {} concealed {} time {:.3}s fps {:.1}",
        n,
        dec.stats.frames_decoded,
        dec.stats.errors,
        dec.stats.concealed,
        el,
        n as f64 / el
    );
}
