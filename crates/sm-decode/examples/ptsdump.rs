//! Debug aid: packet pts in, frame pts out, for the first seconds of a file.
use sm_decode::{DecodeMode, FrameGrabber, VideoDecoder};

fn main() {
    let path = std::env::args().nth(1).expect("file");
    let secs: f64 = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(1.0);
    if let Some(p) = std::env::args().nth(3) {
        sm_decode::set_decoder_preference(sm_decode::DecoderPreference::parse(&p));
    }
    let mut g = FrameGrabber::open(path.as_ref()).expect("open");
    let track = g.track().clone();
    let pkts = g.read_packets(0.0, secs);
    let mut dec = VideoDecoder::for_track(&track, DecodeMode::All).expect("decoder");
    let ts = track.timescale as f64;
    for p in &pkts {
        let out = dec.decode(p);
        let outs: Vec<String> = out.iter().map(|f| format!("{:.3}(y{:.1})", f.pts as f64 / ts, f.luma_mean())).collect();
        println!("in {:.3}{} -> {}", p.pts as f64 / ts, if p.keyframe { "K" } else { " " }, outs.join(" "));
    }
    for f in dec.flush() {
        println!("flush -> {:.3}(y{:.1})", f.pts as f64 / ts, f.luma_mean());
    }
    println!("{:?} backend={}", dec.stats, dec.backend_name());
}
