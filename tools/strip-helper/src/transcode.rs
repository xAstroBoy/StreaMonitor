//! Native re-encode: decode, filter, encode, mux. Replaces the `ffmpeg`
//! re-encode commands of the original (salvage, PTS repair, their bare /
//! safe fallbacks, audio normalisation and the concat re-encode).
//!
//! Video: NVDEC → NVENC entirely in GPU memory when the rung is NVENC and
//! the source suits it (H.264 / HEVC, TV range); otherwise `sm-decode`
//! (OpenH264 / HEVC / NVDEC to system memory) → filters → any encoder.
//! Audio: symphonia AAC → remix / resample / align → AAC-LC, always
//! 48 kHz stereo; a silent track when the source has none.

use crate::audio::{self, AacDecoder, AudioChain, AudioTiming};
use crate::avout::AvWriter;
use crate::enc::{self, cuda, nvdec::NvDecoder, Caps, EncodeParams, EncodedFrame, EncoderSpec, HostPic, Picture, VideoEncoder};
use crate::filters::{self, Cfr, Slot};
use crate::media::{next_packet, open_reader, PResult, PipeError};
use sm_media::{Codec, TrackInfo, TrackKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// How output timestamps are made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Timing {
    /// `setpts=PTS-STARTPTS` + `-vsync cfr`, audio `aresample=async=1`:
    /// follow the source timestamps, duplicate / drop to constant rate.
    Follow,
    /// `setpts=N/fps/TB`, `asetpts=N/SR/TB`: every decoded frame becomes one
    /// output frame; audio samples back to back.
    Sequential,
}

#[derive(Debug, Clone)]
pub struct Job {
    /// One file, or several joined in order (concat re-encode).
    pub inputs: Vec<PathBuf>,
    pub output: PathBuf,
    pub timing: Timing,
    pub fps: u32,
    /// Output size; `None`: the first input's size (rounded down to even).
    /// Pictures of another size are scaled to fit (never up) and padded.
    pub geometry: Option<(u32, u32)>,
    pub audio_bitrate: u32,
    /// May the NVDEC → NVENC zero-copy path be used?
    pub gpu_decode: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub frames_in: u64,
    pub frames_out: u64,
    pub dups: u64,
    pub drops: u64,
    pub audio_s: f64,
    pub video_s: f64,
    pub bytes: u64,
    pub gpu_path: bool,
    pub decoder: String,
    pub audio_encoder: String,
    pub elapsed_s: f64,
}

impl Report {
    pub fn fps(&self) -> f64 {
        if self.elapsed_s > 0.0 {
            self.frames_out as f64 / self.elapsed_s
        } else {
            0.0
        }
    }
}

enum Fail {
    Stop,
    Msg(String),
}

impl From<String> for Fail {
    fn from(s: String) -> Self {
        Fail::Msg(s)
    }
}
impl From<&str> for Fail {
    fn from(s: &str) -> Self {
        Fail::Msg(s.to_string())
    }
}

type R<T> = Result<T, Fail>;

/// Run one re-encode with one encoder rung.
#[allow(clippy::too_many_arguments)]
pub fn run(job: &Job, spec: &EncoderSpec, caps: &Caps, stop: &AtomicBool, progress: &mut dyn FnMut(f64, i64, i64), folder: &Path, stage: &str) -> PResult<Report> {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_inner(job, spec, caps, stop, progress)));
    let out = match res {
        Ok(Ok(r)) => return Ok(r),
        Ok(Err(Fail::Stop)) => PipeError::Stop,
        Ok(Err(Fail::Msg(m))) => PipeError::pipeline(folder, stage, m),
        Err(_) => PipeError::pipeline(folder, stage, "internal error while re-encoding (damaged input)"),
    };
    let _ = std::fs::remove_file(&job.output);
    Err(out)
}

struct Src {
    path: PathBuf,
    video: Option<TrackInfo>,
    audio: Option<TrackInfo>,
    full_range: bool,
}

fn even(v: u32) -> u32 {
    (v & !1).max(2)
}

fn sources(job: &Job) -> R<Vec<Src>> {
    let mut v = Vec::new();
    for p in &job.inputs {
        let r = open_reader(p).ok_or_else(|| format!("{}: cannot read", p.display()))?;
        let tracks = r.tracks();
        let video = tracks.iter().find(|t| t.kind == TrackKind::Video && matches!(t.codec, Codec::H264 | Codec::Hevc)).cloned();
        let audio = tracks.iter().find(|t| t.kind == TrackKind::Audio && t.codec == Codec::Aac).cloned();
        let full_range = crate::media::probe_file(p).map(|i| i.sig.v_pix.starts_with("yuvj")).unwrap_or(false);
        if video.is_none() {
            return Err(format!("{}: no H.264 / HEVC video track", p.display()).into());
        }
        v.push(Src { path: p.clone(), video, audio, full_range });
    }
    Ok(v)
}

/// Size of the first input (container, else first keyframe).
fn source_size(s: &Src) -> Option<(u32, u32)> {
    let t = s.video.as_ref()?;
    if let (Some(w), Some(h)) = (t.width, t.height) {
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    let info = crate::media::probe_file(&s.path)?;
    (info.sig.v_w > 0 && info.sig.v_h > 0).then_some((info.sig.v_w as u32, info.sig.v_h as u32))
}

/// Output state shared by all inputs of a job.
struct Out<'a> {
    enc: Box<dyn VideoEncoder>,
    w: u32,
    h: u32,
    fps: u32,
    writer: AvWriter,
    chain: AudioChain,
    au_index: u64,
    frames_out: u64,
    timing: Timing,
    cfr_host: Cfr<HostPic>,
    cfr_gpu: Cfr<()>,
    resizer: fast_image_resize::Resizer,
    stop: &'a AtomicBool,
    progress: &'a mut dyn FnMut(f64, i64, i64),
    last_report: Instant,
}

impl Out<'_> {
    fn frame_ns(&self, i: u64) -> i64 {
        (i as i128 * 1_000_000_000 / self.fps as i128) as i64
    }

    fn write_video(&mut self, frames: Vec<EncodedFrame>) -> R<()> {
        for f in frames {
            let pts = self.frame_ns(self.frames_out);
            let dur = self.frame_ns(self.frames_out + 1) - pts;
            self.frames_out += 1;
            self.writer.video(pts, dur, f.keyframe, f.data)?;
        }
        if self.last_report.elapsed().as_millis() >= 250 {
            self.last_report = Instant::now();
            if self.stop.load(Ordering::Relaxed) {
                return Err(Fail::Stop);
            }
            let t = self.frames_out as f64 / self.fps as f64;
            let b = self.writer.bytes_written() as i64;
            (self.progress)(t, b, 0);
        }
        Ok(())
    }

    fn write_audio(&mut self) -> R<()> {
        for au in self.chain.take() {
            let pts = audio::au_ns(self.au_index);
            let dur = audio::au_ns(self.au_index + 1) - pts;
            self.au_index += 1;
            self.writer.audio(pts, dur, au)?;
        }
        Ok(())
    }

    fn fit(&mut self, mut p: HostPic, full_range: bool) -> HostPic {
        if full_range {
            filters::full_to_tv(&mut p);
        }
        if p.width == self.w && p.height == self.h {
            return p;
        }
        filters::fit_pad(&p, self.w, self.h, &mut self.resizer)
    }

    fn host_slots(&mut self, slots: Vec<Slot<HostPic>>) -> R<()> {
        for s in slots {
            let out = match s {
                Slot::New(p) => self.enc.encode(Some(Picture::Host(&p)))?,
                Slot::Dup => self.enc.encode(None)?,
            };
            self.write_video(out)?;
        }
        Ok(())
    }

    /// One host picture at `t` seconds on the output timeline.
    fn host_frame(&mut self, p: HostPic, t: f64) -> R<()> {
        match self.timing {
            Timing::Follow => {
                let slots = self.cfr_host.push(p, t);
                self.host_slots(slots)
            }
            Timing::Sequential => {
                let out = self.enc.encode(Some(Picture::Host(&p)))?;
                self.write_video(out)
            }
        }
    }

}

fn run_inner(job: &Job, spec: &EncoderSpec, caps: &Caps, stop: &AtomicBool, progress: &mut dyn FnMut(f64, i64, i64)) -> R<Report> {
    let started = Instant::now();
    let srcs = sources(job)?;
    let fps = job.fps.max(1);
    let (w, h) = match job.geometry {
        Some((w, h)) => (even(w), even(h)),
        None => {
            let (w, h) = source_size(&srcs[0]).ok_or("cannot tell the video size")?;
            (even(w), even(h))
        }
    };
    // Zero-copy GPU path: NVENC rung, NVDEC present, TV-range sources.
    let gpu = job.gpu_decode
        && spec.is_nvenc()
        && caps.nvenc.as_ref().is_some_and(|n| n.nvdec)
        && srcs.iter().all(|s| !s.full_range);
    let cuda_ctx = if spec.is_nvenc() { Some(Arc::new(cuda::Context::new()?)) } else { None };
    let encoder = enc::create(spec, caps, EncodeParams { width: w, height: h, fps, ten_bit: false }, cuda_ctx.clone())?;
    let codec = encoder.codec();
    let timing_a = match job.timing {
        Timing::Follow => AudioTiming::Follow,
        Timing::Sequential => AudioTiming::Contiguous,
    };
    let chain = AudioChain::new(timing_a, job.audio_bitrate)?;
    let writer = AvWriter::new(&job.output, Some((codec, w, h)), Some(chain.asc()));
    let mut report = Report { gpu_path: gpu, audio_encoder: chain.encoder_name().to_string(), ..Default::default() };
    let mut out = Out {
        enc: encoder,
        w,
        h,
        fps,
        writer,
        chain,
        au_index: 0,
        frames_out: 0,
        timing: job.timing,
        cfr_host: Cfr::new(fps),
        cfr_gpu: Cfr::new(fps),
        resizer: fast_image_resize::Resizer::new(),
        stop,
        progress,
        last_report: Instant::now(),
    };

    // Start of the current input on the output timeline (seconds).
    let mut seg_start = 0.0f64;
    for (n, src) in srcs.iter().enumerate() {
        if stop.load(Ordering::Relaxed) {
            return Err(Fail::Stop);
        }
        let vt = src.video.as_ref().expect("checked");
        let mut reader = open_reader(&src.path).ok_or_else(|| format!("{}: cannot read", src.path.display()))?;
        let vts = vt.timescale.max(1) as f64;
        let mut adec = match &src.audio {
            Some(a) => Some((a.id, a.timescale.max(1) as f64, AacDecoder::new(a.codec_private.as_deref(), a.sample_rate, a.channels)?)),
            None => None,
        };
        // Decoders.
        let mut nv: Option<NvDecoder> = None;
        let mut host: Option<sm_decode::VideoDecoder> = None;
        if gpu {
            let (sw, sh) = source_size(src).unwrap_or((w, h));
            let target = filters::fit_size(sw, sh, w, h);
            nv = Some(NvDecoder::new(cuda_ctx.clone().expect("nvenc context"), vt, Some(target))?);
            report.decoder = "nvdec (gpu)".into();
        } else {
            host = Some(sm_decode::VideoDecoder::for_track(vt, sm_decode::DecodeMode::All).map_err(|e| format!("video decoder: {e}"))?);
            report.decoder = "sm-decode".into();
        }
        let mut v_first: Option<f64> = None;
        let mut a_first: Option<f64> = None;
        let mut v_last = 0.0f64;
        let mut a_end = 0.0f64;
        let mut count = 0u64;
        let frames_before = report.frames_in;

        loop {
            count += 1;
            if count % 64 == 0 && stop.load(Ordering::Relaxed) {
                return Err(Fail::Stop);
            }
            let pkt = next_packet(reader.as_mut());
            let Some(pkt) = pkt else { break };
            if pkt.track == vt.id {
                if let Some(d) = nv.as_mut() {
                    d.push(&pkt)?;
                    drain_gpu(d, &mut out, &mut report, &mut v_first, &mut v_last, seg_start, vts)?;
                } else if let Some(d) = host.as_mut() {
                    for f in d.decode(&pkt) {
                        let t = f.pts as f64 / vts;
                        host_pic(&mut out, &mut report, &mut v_first, &mut v_last, filters::host_from_yuv(f), t, src.full_range, seg_start)?;
                    }
                }
            } else if let Some((aid, ats, dec)) = adec.as_mut() {
                if pkt.track == *aid {
                    let t = pkt.pts as f64 / *ats;
                    if let Some((pcm, rate, ch)) = dec.decode(&pkt.data) {
                        let rel = t - *a_first.get_or_insert(t);
                        a_end = a_end.max(rel + (pcm.len() / ch.max(1)) as f64 / rate.max(1) as f64);
                        out.chain.push(&pcm, rate, ch, Some(seg_start + rel))?;
                        out.write_audio()?;
                    }
                }
            }
        }
        // End of this input: flush its decoder.
        if let Some(d) = nv.as_mut() {
            d.finish()?;
            drain_gpu(d, &mut out, &mut report, &mut v_first, &mut v_last, seg_start, vts)?;
        } else if let Some(d) = host.as_mut() {
            for f in d.flush() {
                let t = f.pts as f64 / vts;
                host_pic(&mut out, &mut report, &mut v_first, &mut v_last, filters::host_from_yuv(f), t, src.full_range, seg_start)?;
            }
        }
        if v_first.is_none() {
            return Err(format!("{}: no video frame could be decoded", src.path.display()).into());
        }
        let video_len = match job.timing {
            Timing::Follow => v_last + 1.0 / fps as f64,
            Timing::Sequential => (report.frames_in - frames_before) as f64 / fps as f64,
        };
        let seg_len = if src.audio.is_some() { video_len.max(a_end) } else { video_len };
        if n + 1 < srcs.len() || src.audio.is_none() {
            // The next input starts after the longer stream (concat filter);
            // an input without audio gets silence (anullsrc).
            out.chain.pad_to(seg_start + seg_len)?;
            out.write_audio()?;
        }
        seg_start += seg_len;
    }

    // Final pictures.
    let end = (srcs.len() > 1 && job.timing == Timing::Follow).then_some(seg_start);
    if gpu {
        let n = out.cfr_gpu.finish(end).len();
        for _ in 0..n {
            let f = out.enc.encode(None)?;
            out.write_video(f)?;
        }
        report.dups = out.cfr_gpu.dups;
        report.drops = out.cfr_gpu.drops;
    } else {
        let slots = out.cfr_host.finish(end);
        out.host_slots(slots)?;
        report.dups = out.cfr_host.dups;
        report.drops = out.cfr_host.drops;
    }
    let tail = out.enc.flush()?;
    out.write_video(tail)?;
    let rest = out.chain.finish()?;
    for au in rest {
        let pts = audio::au_ns(out.au_index);
        let dur = audio::au_ns(out.au_index + 1) - pts;
        out.au_index += 1;
        out.writer.audio(pts, dur, au)?;
    }
    report.frames_out = out.frames_out;
    report.video_s = out.frames_out as f64 / fps as f64;
    report.audio_s = out.chain.position();
    let (bytes, _dur) = out.writer.finish()?;
    report.bytes = bytes;
    report.elapsed_s = started.elapsed().as_secs_f64();
    (out.progress)(report.video_s, bytes as i64, 0);
    Ok(report)
}

/// `-map 0:v:0 -map 0:a:0 -c:v copy -c:a aac -ar 48000 -ac 2` (or a
/// silent track of the video's length when there is no audio): make a part
/// joinable by a stream copy. Video packets are copied untouched; the A/V
/// offset is kept.
pub fn normalize(src: &Path, dst: &Path, audio_bitrate: u32, stop: &AtomicBool, folder: &Path, stage: &str) -> PResult<()> {
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| normalize_inner(src, dst, audio_bitrate, stop)));
    let e = match r {
        Ok(Ok(())) => return Ok(()),
        Ok(Err(Fail::Stop)) => PipeError::Stop,
        Ok(Err(Fail::Msg(m))) => PipeError::pipeline(folder, stage, m),
        Err(_) => PipeError::pipeline(folder, stage, "internal error while normalising (damaged input)"),
    };
    let _ = std::fs::remove_file(dst);
    Err(e)
}

fn normalize_inner(src: &Path, dst: &Path, audio_bitrate: u32, stop: &AtomicBool) -> R<()> {
    let mut reader = open_reader(src).ok_or_else(|| format!("{}: cannot read", src.display()))?;
    let tracks = reader.tracks().to_vec();
    let vt = tracks.iter().find(|t| t.kind == TrackKind::Video && sm_media::mkv::codec_id(t).is_some()).cloned().ok_or("no video track")?;
    let at = tracks.iter().find(|t| t.kind == TrackKind::Audio).cloned();
    let mut chain = AudioChain::new(AudioTiming::Follow, audio_bitrate)?;
    chain.set_origin(0.0);
    let mut writer = AvWriter::copying_video(dst, &vt, Some(chain.asc()));
    let mut adec = match &at {
        Some(a) if a.codec == Codec::Aac => Some(AacDecoder::new(a.codec_private.as_deref(), a.sample_rate, a.channels)?),
        _ => None,
    };
    let ns = |t: i64, ts: u32| (t as i128 * 1_000_000_000 / ts.max(1) as i128) as i64;
    let mut origin: Option<i64> = None;
    let mut au_index = 0u64;
    let mut v_end = 0i64;
    let mut count = 0u64;
    let mut last_v: Option<i64> = None;
    while let Some(p) = next_packet(reader.as_mut()) {
        count += 1;
        if count % 256 == 0 && stop.load(Ordering::Relaxed) {
            return Err(Fail::Stop);
        }
        if p.track == vt.id {
            let t = ns(p.pts, vt.timescale);
            let o = *origin.get_or_insert(ns(p.dts.min(p.pts), vt.timescale));
            let pts = t - o;
            if pts < 0 {
                continue;
            }
            let dur = p.duration.map(|d| ns(d, vt.timescale)).or_else(|| last_v.map(|l| (pts - l).clamp(1, 1_000_000_000))).unwrap_or(33_333_333);
            last_v = Some(pts);
            v_end = v_end.max(pts + dur);
            writer.video(pts, dur, p.keyframe, p.data.to_vec())?;
        } else if let (Some(a), Some(dec)) = (&at, adec.as_mut()) {
            if p.track != a.id {
                continue;
            }
            let t = ns(p.pts, a.timescale);
            let o = *origin.get_or_insert(t);
            if let Some((pcm, rate, ch)) = dec.decode(&p.data) {
                chain.push(&pcm, rate, ch, Some((t - o) as f64 / 1e9))?;
                for au in chain.take() {
                    let pts = audio::au_ns(au_index);
                    au_index += 1;
                    writer.audio(pts, audio::au_ns(au_index) - pts, au)?;
                }
            }
        }
    }
    if adec.is_none() {
        chain.pad_to(v_end as f64 / 1e9)?;
    }
    for au in chain.finish()? {
        let pts = audio::au_ns(au_index);
        au_index += 1;
        writer.audio(pts, audio::au_ns(au_index) - pts, au)?;
    }
    writer.finish()?;
    Ok(())
}

/// One decoded host picture at `pts_s` (source seconds): range / size
/// filters, then onto the output timeline.
#[allow(clippy::too_many_arguments)]
fn host_pic(out: &mut Out, report: &mut Report, v_first: &mut Option<f64>, v_last: &mut f64, p: HostPic, pts_s: f64, full_range: bool, seg_start: f64) -> R<()> {
    report.frames_in += 1;
    let rel = pts_s - *v_first.get_or_insert(pts_s);
    *v_last = v_last.max(rel);
    let p = out.fit(p, full_range);
    out.host_frame(p, seg_start + rel)
}

/// Put a mapped NVDEC picture into the encoder surface (10-bit pictures go
/// through system memory, reduced to 8 bits).
fn load_gpu(out: &mut Out, pic: &enc::GpuPic) -> R<()> {
    if pic.ten_bit {
        let host = NvDecoder::download(pic)?;
        out.enc.load(Picture::Host(&host))?;
    } else {
        out.enc.load(Picture::Gpu(pic))?;
    }
    Ok(())
}

/// Move every ready NVDEC picture into the encoder.
#[allow(clippy::too_many_arguments)]
fn drain_gpu(d: &mut NvDecoder, out: &mut Out, report: &mut Report, v_first: &mut Option<f64>, v_last: &mut f64, seg_start: f64, vts: f64) -> R<()> {
    while d.has_ready() {
        let r = d.with_next(|pic, ts| -> R<()> {
            report.frames_in += 1;
            let pts_s = ts as f64 / vts;
            let rel = pts_s - *v_first.get_or_insert(pts_s);
            *v_last = v_last.max(rel);
            match out.timing {
                Timing::Follow => {
                    // The slots released now belong to the picture already in
                    // the encoder surface; then the new one replaces it.
                    let n = out.cfr_gpu.push((), seg_start + rel).len();
                    for _ in 0..n {
                        let f = out.enc.encode(None)?;
                        out.write_video(f)?;
                    }
                    load_gpu(out, pic)
                }
                Timing::Sequential => {
                    load_gpu(out, pic)?;
                    let f = out.enc.encode(None)?;
                    out.write_video(f)
                }
            }
        });
        match r {
            None => break,
            Some(Err(e)) => return Err(e.into()),
            Some(Ok(inner)) => inner?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testmedia;

    fn job(inputs: Vec<PathBuf>, output: PathBuf, timing: Timing) -> Job {
        Job { inputs, output, timing, fps: 25, geometry: None, audio_bitrate: 128_000, gpu_decode: true }
    }

    fn sw_caps() -> Caps {
        Caps { openh264: true, ..Default::default() }
    }

    #[test]
    fn follow_and_sequential_keep_length_and_sync() {
        let d = testmedia::dir("transcode");
        let src = d.join("in.mkv");
        testmedia::write_mkv(&src, 3.0, 25, true);
        let stop = AtomicBool::new(false);
        for timing in [Timing::Follow, Timing::Sequential] {
            let out = d.join(format!("{timing:?}.mkv"));
            let r = run(&job(vec![src.clone()], out.clone(), timing), &enc::software_safe(), &sw_caps(), &stop, &mut |_, _, _| {}, &d, "t").unwrap();
            assert_eq!(r.frames_out, 75, "{timing:?}: {r:?}");
            assert!((r.video_s - 3.0).abs() < 0.05 && (r.audio_s - r.video_s).abs() < 0.04, "{r:?}");
            assert!(!r.gpu_path);
            let p = crate::media::probe_file(&out).unwrap();
            assert!((p.best_duration() - 3.0).abs() < 0.1);
        }
        // Two inputs join back to back, the second scaled onto the canvas.
        let out = d.join("join.mkv");
        let r = run(&job(vec![src.clone(), src.clone()], out, Timing::Follow), &enc::software_safe(), &sw_caps(), &stop, &mut |_, _, _| {}, &d, "t").unwrap();
        assert_eq!(r.frames_out, 150, "{r:?}");
        // Damaged input fails cleanly and leaves no output.
        let bad = d.join("bad.mkv");
        let mut bytes = std::fs::read(&src).unwrap();
        bytes.truncate(bytes.len() / 3);
        for b in bytes.iter_mut().skip(600).step_by(97) {
            *b ^= 0x5A;
        }
        std::fs::write(&bad, &bytes).unwrap();
        let out = d.join("bad_out.mkv");
        let _ = run(&job(vec![bad], out.clone(), Timing::Follow), &enc::software_safe(), &sw_caps(), &stop, &mut |_, _, _| {}, &d, "t");
        let none = d.join("missing.mkv");
        assert!(run(&job(vec![none], out.clone(), Timing::Follow), &enc::software_safe(), &sw_caps(), &stop, &mut |_, _, _| {}, &d, "t").is_err());
        assert!(!out.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Manual comparison harness: `STRIPHELPER_CMP_IN=<file>
    /// STRIPHELPER_CMP_OUT=<file> [STRIPHELPER_CMP_ENC=<ladder label>]
    /// [STRIPHELPER_CMP_TIMING=seq] [STRIPHELPER_CMP_GPUDEC=0]
    /// cargo test -p strip-helper --release compare_env -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn compare_env() {
        let (Ok(input), Ok(output)) = (std::env::var("STRIPHELPER_CMP_IN"), std::env::var("STRIPHELPER_CMP_OUT")) else {
            eprintln!("set STRIPHELPER_CMP_IN / STRIPHELPER_CMP_OUT");
            return;
        };
        let caps = Caps::detect();
        for l in caps.describe() {
            println!("caps: {l}");
        }
        let mut all = enc::ladder(&caps, true);
        all.extend(enc::nvenc_bare(&caps));
        all.push(enc::software_safe());
        let want = std::env::var("STRIPHELPER_CMP_ENC").unwrap_or_else(|_| all[0].label.clone());
        let spec = all.iter().find(|s| s.label == want).unwrap_or_else(|| panic!("no rung {want}; have {:?}", all.iter().map(|s| &s.label).collect::<Vec<_>>()));
        let input = PathBuf::from(input);
        let sig = crate::media::probe_file(&input).expect("probe");
        let fps = crate::plan::pick_fps(sig.sig.v_fps, 30).max(1) as u32;
        let timing = if std::env::var("STRIPHELPER_CMP_TIMING").as_deref() == Ok("seq") { Timing::Sequential } else { Timing::Follow };
        let mut j = job(vec![input.clone()], PathBuf::from(output), timing);
        j.fps = fps;
        j.gpu_decode = std::env::var("STRIPHELPER_CMP_GPUDEC").as_deref() != Ok("0");
        let stop = AtomicBool::new(false);
        let folder = input.parent().unwrap().to_path_buf();
        let r = run(&j, spec, &caps, &stop, &mut |_, _, _| {}, &folder, "compare").unwrap();
        println!("rung {} fps_target {fps} timing {timing:?}", spec.label);
        println!("{r:?}");
        println!("encode speed {:.1} fps", r.fps());
    }
}
