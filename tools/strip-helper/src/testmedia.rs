//! Real media files for the tests: H.264 (OpenH264) and AAC-LC (pure-Rust
//! encoder) muxed into Matroska, written natively.

use crate::audio::{AacEncode, OxAac, FRAME};
use crate::avout::AvWriter;
use crate::enc::{self, Backend, EncodeParams, EncoderSpec, HostPic, Picture, Rc, VCodec};
use std::path::{Path, PathBuf};

pub const W: u32 = 64;
pub const H: u32 = 48;

/// A fresh scratch directory for one test.
pub fn dir(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("striphelper-test-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Picture `i` of the test pattern: a moving bar over a gradient.
pub fn pattern(i: u32) -> HostPic {
    let mut p = HostPic::black(W, H);
    for y in 0..H {
        for x in 0..W {
            let bar = (x + i * 2) % W < 8;
            p.y[(y * W + x) as usize] = if bar { 235 } else { (16 + (x * 3 + y) % 200) as u8 };
        }
    }
    p
}

fn spec() -> EncoderSpec {
    EncoderSpec { backend: Backend::OpenH264, codec: VCodec::H264, rc: Rc::Quality(26), label: "test".into() }
}

/// Write `secs` seconds at `fps` (64x48 H.264) with an optional 48 kHz
/// stereo 440 Hz tone, timestamps from 0.
pub fn write_mkv(path: &Path, secs: f64, fps: u32, with_audio: bool) {
    write_mkv_with(path, secs, fps, with_audio, |i| i as f64 / fps as f64);
}

/// Like [`write_mkv`] with custom video presentation times (seconds).
pub fn write_mkv_with(path: &Path, secs: f64, fps: u32, with_audio: bool, time_of: impl Fn(u32) -> f64) {
    let caps = enc::Caps { openh264: true, ..Default::default() };
    let mut v = enc::create(&spec(), &caps, EncodeParams { width: W, height: H, fps, ten_bit: false }, None).unwrap();
    let mut a = OxAac::new(48_000, 2, 128_000).unwrap();
    let mut out = AvWriter::new(path, Some((VCodec::H264, W, H)), with_audio.then(|| a.asc()));
    let frames = (secs * fps as f64).round() as u32;
    let dur = 1_000_000_000 / fps as i64;
    for i in 0..frames {
        for f in v.encode(Some(Picture::Host(&pattern(i)))).unwrap() {
            out.video((time_of(i) * 1e9) as i64, dur, f.keyframe, f.data).unwrap();
        }
    }
    if with_audio {
        let n = (secs * 48_000.0) as usize;
        let pcm: Vec<i16> = (0..n).flat_map(|i| {
            let s = ((i as f32 * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 8000.0) as i16;
            [s, s]
        }).collect();
        let mut aus = a.push(&pcm).unwrap();
        aus.extend(a.flush().unwrap());
        aus.truncate(n.div_ceil(FRAME));
        for (k, au) in aus.into_iter().enumerate() {
            out.audio(crate::audio::au_ns(k as u64), crate::audio::au_ns(1), au).unwrap();
        }
    }
    out.finish().unwrap();
}
