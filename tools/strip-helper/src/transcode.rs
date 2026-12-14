//! Native re-encode: decode, filter, encode, mux. Replaces the `ffmpeg`
//! re-encode commands of the original (salvage, PTS repair, their bare /
//! safe fallbacks, audio normalisation and the concat re-encode).
//!
//! Video: NVDEC → NVENC entirely in GPU memory when the rung is NVENC and
//! the source suits it (H.264 / HEVC, TV range); otherwise `sm-decode`
//! (OpenH264 / HEVC / NVDEC to system memory) → filters → any encoder, as a
//! threaded pipeline: decode (GOP-parallel, [`crate::pardec`], or one
//! decoder thread) → demux / CFR thread → filter thread → encoder thread,
//! joined by bounded queues.
//! Audio: symphonia AAC → remix / resample / align → AAC-LC, always
//! 48 kHz stereo; a silent track when the source has none.

use crate::audio::{self, AacDecoder, AudioChain, AudioTiming};
use crate::avout::AvWriter;
use crate::enc::{self, cuda, nvdec::NvDecoder, Caps, EncodeParams, EncodedFrame, EncoderSpec, HostPic, Picture, VideoEncoder};
use crate::filters::{self, Cfr, Slot};
use crate::media::{next_packet, open_reader, PResult, PipeError};
use crate::pardec::{self, ParDecoder};
use sm_media::{Codec, TrackInfo, TrackKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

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

/// Bytes of decoded pictures the GOP-parallel decoder may hold ahead of
/// the encoder (`STRIPHELPER_DEC_MB` overrides, in MiB).
fn dec_budget() -> usize {
    let mb = std::env::var("STRIPHELPER_DEC_MB").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(512);
    mb.clamp(64, 8192) << 20
}

/// Pictures queued between two pipeline stages (each 1080p I420 picture is
/// 3 MB: two queues of this depth stay under ~50 MB).
const QUEUE: usize = 8;

/// Work for the filter / encoder threads, in output order.
enum VJob {
    /// A new picture; `true`: full range, convert to TV range first.
    Pic(HostPic, bool),
    /// The previous picture again (CFR duplicate).
    Dup,
    /// End of stream: return everything still queued.
    Flush,
}

/// The system-memory half of the video path on its own threads:
/// main (demux, decode, CFR) → filter thread (range, scale, pad) → encoder
/// thread. Bounded queues keep the stages running concurrently, so the
/// encoder never waits for a decode that a previous stage could have done
/// while it was busy.
struct EncStage {
    tx: Option<SyncSender<VJob>>,
    rx: Receiver<Result<Vec<EncodedFrame>, String>>,
    abort: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl EncStage {
    fn new(mut enc: Box<dyn VideoEncoder>, w: u32, h: u32) -> Self {
        let (tx, frx) = sync_channel::<VJob>(QUEUE);
        let (etx, erx) = sync_channel::<VJob>(QUEUE);
        let (rtx, rx) = channel();
        let abort = Arc::new(AtomicBool::new(false));
        let a = abort.clone();
        let filter = std::thread::Builder::new()
            .name("transcode-filter".into())
            .spawn(move || {
                let mut resizer = fast_image_resize::Resizer::new();
                let mut scratch = None;
                for job in frx {
                    if a.load(Ordering::Relaxed) {
                        break;
                    }
                    let job = match job {
                        VJob::Pic(mut p, full) => {
                            if full {
                                filters::full_to_tv(&mut p);
                            }
                            if p.width != w || p.height != h {
                                p = filters::fit_pad_pooled(&p, w, h, &mut resizer, &mut scratch);
                            }
                            VJob::Pic(p, false)
                        }
                        other => other,
                    };
                    if etx.send(job).is_err() {
                        break;
                    }
                }
            })
            .expect("spawn filter thread");
        let a = abort.clone();
        let encoder = std::thread::Builder::new()
            .name("transcode-encode".into())
            .spawn(move || {
                enc::thread_init();
                for job in erx {
                    if a.load(Ordering::Relaxed) {
                        break;
                    }
                    let (r, end) = match job {
                        VJob::Pic(p, _) => (enc.encode_owned(p), false),
                        VJob::Dup => (enc.encode(None), false),
                        VJob::Flush => (enc.flush(), true),
                    };
                    let failed = r.is_err();
                    if rtx.send(r).is_err() || failed || end {
                        break;
                    }
                }
                // The encoder (and its COM / GPU objects) is released here,
                // on the thread that drove it.
                drop(enc);
            })
            .expect("spawn encoder thread");
        EncStage { tx: Some(tx), rx, abort, threads: vec![filter, encoder] }
    }

    /// Queue a job (blocks while the filter queue is full). `false`: the
    /// pipeline has stopped (an encoder error is waiting in `rx`).
    fn send(&mut self, j: VJob) -> bool {
        self.tx.as_ref().is_some_and(|t| t.send(j).is_ok())
    }

    /// Results that are ready now.
    fn ready(&mut self) -> Vec<Result<Vec<EncodedFrame>, String>> {
        self.rx.try_iter().collect()
    }

    /// Close the input and wait for every remaining result.
    fn finish(&mut self) -> Vec<Result<Vec<EncodedFrame>, String>> {
        self.tx = None;
        self.rx.iter().collect()
    }
}

impl Drop for EncStage {
    fn drop(&mut self) {
        self.tx = None;
        self.abort.store(true, Ordering::Relaxed);
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
    }
}

/// Messages from the decoder thread.
enum DecOut {
    Frame(HostPic, i64),
    /// The decoder was flushed: every frame of the input has been sent.
    Done,
}

/// CPU video decoding on its own thread, fed packets by the demuxing
/// thread. Frames come back with their pts (track timescale).
struct DecStage {
    tx: Option<SyncSender<Option<sm_media::Packet>>>,
    rx: Receiver<DecOut>,
    _thread: JoinHandle<()>,
}

impl DecStage {
    fn new(mut d: sm_decode::VideoDecoder) -> Self {
        let (tx, prx) = sync_channel::<Option<sm_media::Packet>>(64);
        let (ftx, rx) = sync_channel::<DecOut>(QUEUE);
        let thread = std::thread::Builder::new()
            .name("transcode-decode".into())
            .spawn(move || {
                for pkt in prx {
                    let frames = match &pkt {
                        Some(p) => d.decode(p),
                        None => d.flush(),
                    };
                    for f in frames {
                        let pts = f.pts;
                        if ftx.send(DecOut::Frame(filters::host_from_yuv(f), pts)).is_err() {
                            return;
                        }
                    }
                    if pkt.is_none() {
                        let _ = ftx.send(DecOut::Done);
                        return;
                    }
                }
            })
            .expect("spawn decoder thread");
        DecStage { tx: Some(tx), rx, _thread: thread }
    }
}
// Dropping a DecStage closes both queues: the decoder thread returns at
// its next send or receive (it is detached, never joined: an abandoned
// decode must not hold up an error or a stop).

/// Output state shared by all inputs of a job.
struct Out<'a> {
    /// The encoder, driven on this thread (NVDEC → NVENC GPU path).
    enc: Option<Box<dyn VideoEncoder>>,
    /// The encoder on its own threads (system-memory path).
    stage: Option<EncStage>,
    fps: u32,
    writer: AvWriter,
    chain: AudioChain,
    au_index: u64,
    frames_out: u64,
    timing: Timing,
    cfr_host: Cfr<(HostPic, bool)>,
    cfr_gpu: Cfr<()>,
    stop: &'a AtomicBool,
    progress: &'a mut dyn FnMut(f64, i64, i64),
    last_report: Instant,
}

impl Out<'_> {
    fn gpu_enc(&mut self) -> &mut dyn VideoEncoder {
        self.enc.as_deref_mut().expect("GPU path encoder")
    }

    /// Write whatever the encoder thread has finished.
    fn drain(&mut self) -> R<()> {
        let Some(st) = self.stage.as_mut() else { return Ok(()) };
        for r in st.ready() {
            self.write_video(r?)?;
        }
        Ok(())
    }

    /// Hand one job to the encoder threads.
    fn submit(&mut self, j: VJob) -> R<()> {
        let st = self.stage.as_mut().expect("host path stage");
        if !st.send(j) {
            // The encoder stopped: its error is in the results.
            for r in st.finish() {
                r?;
            }
            return Err("video encoder stopped".into());
        }
        self.drain()
    }

    /// End of stream on the host path: flush and write everything.
    fn finish_stage(&mut self) -> R<()> {
        let Some(st) = self.stage.as_mut() else { return Ok(()) };
        let sent = st.send(VJob::Flush);
        let results = st.finish();
        for r in results {
            self.write_video(r?)?;
        }
        if !sent {
            return Err("video encoder stopped".into());
        }
        Ok(())
    }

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

    fn host_slots(&mut self, slots: Vec<Slot<(HostPic, bool)>>) -> R<()> {
        for s in slots {
            match s {
                Slot::New((p, full)) => self.submit(VJob::Pic(p, full))?,
                Slot::Dup => self.submit(VJob::Dup)?,
            }
        }
        Ok(())
    }

    /// One decoded host picture at `t` seconds on the output timeline.
    /// Range / size filters run later, on the filter thread, and only for
    /// pictures the CFR scheduler keeps.
    fn host_frame(&mut self, p: HostPic, full_range: bool, t: f64) -> R<()> {
        match self.timing {
            Timing::Follow => {
                let slots = self.cfr_host.push((p, full_range), t);
                self.host_slots(slots)
            }
            Timing::Sequential => self.submit(VJob::Pic(p, full_range)),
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
    let (enc_direct, stage) = if gpu { (Some(encoder), None) } else { (None, Some(EncStage::new(encoder, w, h))) };
    let mut out = Out {
        enc: enc_direct,
        stage,
        fps,
        writer,
        chain,
        au_index: 0,
        frames_out: 0,
        timing: job.timing,
        cfr_host: Cfr::new(fps),
        cfr_gpu: Cfr::new(fps),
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
        let mut host: Option<DecStage> = None;
        let mut par: Option<ParDecoder> = None;
        if gpu {
            let (sw, sh) = source_size(src).unwrap_or((w, h));
            let target = filters::fit_size(sw, sh, w, h);
            nv = Some(NvDecoder::new(cuda_ctx.clone().expect("nvenc context"), vt, Some(target))?);
            report.decoder = "nvdec (gpu)".into();
        } else {
            let d = sm_decode::VideoDecoder::for_track(vt, sm_decode::DecodeMode::All).map_err(|e| format!("video decoder: {e}"))?;
            let (sw, sh) = source_size(src).unwrap_or((w, h));
            let n = pardec::workers_for(sw, sh);
            if n > 1 {
                report.decoder = format!("sm-decode {} ({n} threads, GOP-parallel)", d.backend_name());
                par = Some(ParDecoder::new(vt, n, dec_budget())?);
            } else {
                report.decoder = format!("sm-decode {} (own thread)", d.backend_name());
                host = Some(DecStage::new(d));
            }
        }
        let full_range = src.full_range;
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
                } else if let Some(d) = par.as_mut() {
                    d.feed(pkt, |p, pts| host_pic(&mut out, &mut report, &mut v_first, &mut v_last, p, pts as f64 / vts, full_range, seg_start))?;
                } else if let Some(d) = host.as_mut() {
                    feed_dec(d, Some(pkt), |m| match m {
                        DecOut::Frame(p, pts) => host_pic(&mut out, &mut report, &mut v_first, &mut v_last, p, pts as f64 / vts, full_range, seg_start),
                        DecOut::Done => Ok(()),
                    })?;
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
        } else if let Some(d) = par.take() {
            d.finish(|p, pts| host_pic(&mut out, &mut report, &mut v_first, &mut v_last, p, pts as f64 / vts, full_range, seg_start))?;
        } else if let Some(mut d) = host.take() {
            let done = std::cell::Cell::new(false);
            let mut on = |m: DecOut| match m {
                DecOut::Frame(p, pts) => host_pic(&mut out, &mut report, &mut v_first, &mut v_last, p, pts as f64 / vts, full_range, seg_start),
                DecOut::Done => {
                    done.set(true);
                    Ok(())
                }
            };
            feed_dec(&mut d, None, &mut on)?;
            while !done.get() {
                match d.rx.recv() {
                    Ok(m) => on(m)?,
                    Err(_) => return Err("video decoder stopped".into()),
                }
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
            let f = out.gpu_enc().encode(None)?;
            out.write_video(f)?;
        }
        report.dups = out.cfr_gpu.dups;
        report.drops = out.cfr_gpu.drops;
        let tail = out.gpu_enc().flush()?;
        out.write_video(tail)?;
    } else {
        let slots = out.cfr_host.finish(end);
        out.host_slots(slots)?;
        report.dups = out.cfr_host.dups;
        report.drops = out.cfr_host.drops;
        out.finish_stage()?;
    }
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

/// One decoded host picture at `pts_s` (source seconds) onto the output
/// timeline (range / size filters follow on the filter thread).
#[allow(clippy::too_many_arguments)]
fn host_pic(out: &mut Out, report: &mut Report, v_first: &mut Option<f64>, v_last: &mut f64, p: HostPic, pts_s: f64, full_range: bool, seg_start: f64) -> R<()> {
    report.frames_in += 1;
    let rel = pts_s - *v_first.get_or_insert(pts_s);
    *v_last = v_last.max(rel);
    out.host_frame(p, full_range, seg_start + rel)
}

/// Give the decoder thread one packet (`None`: flush), handling decoded
/// frames while its queue is full, then every frame that is ready now.
/// Handling frames while waiting is what keeps the two threads from
/// blocking on each other.
fn feed_dec(d: &mut DecStage, msg: Option<sm_media::Packet>, mut on: impl FnMut(DecOut) -> R<()>) -> R<()> {
    let tx = d.tx.as_ref().ok_or("video decoder closed")?;
    let mut msg = Some(msg);
    while let Some(m) = msg.take() {
        match tx.try_send(m) {
            Ok(()) => {}
            Err(TrySendError::Full(back)) => {
                msg = Some(back);
                match d.rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(f) => on(f)?,
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => return Err("video decoder stopped".into()),
                }
            }
            Err(TrySendError::Disconnected(_)) => return Err("video decoder stopped".into()),
        }
    }
    while let Ok(f) = d.rx.try_recv() {
        on(f)?;
    }
    Ok(())
}

/// Put a mapped NVDEC picture into the encoder surface (10-bit pictures go
/// through system memory, reduced to 8 bits).
fn load_gpu(out: &mut Out, pic: &enc::GpuPic) -> R<()> {
    if pic.ten_bit {
        let host = NvDecoder::download(pic)?;
        out.gpu_enc().load(Picture::Host(&host))?;
    } else {
        out.gpu_enc().load(Picture::Gpu(pic))?;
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
                        let f = out.gpu_enc().encode(None)?;
                        out.write_video(f)?;
                    }
                    load_gpu(out, pic)
                }
                Timing::Sequential => {
                    load_gpu(out, pic)?;
                    let f = out.gpu_enc().encode(None)?;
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

    /// Decode-only speed of the CPU decoder: `STRIPHELPER_CMP_IN=<file>
    /// cargo test -p strip-helper --release decode_env -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn decode_env() {
        let Ok(input) = std::env::var("STRIPHELPER_CMP_IN") else {
            eprintln!("set STRIPHELPER_CMP_IN");
            return;
        };
        let mut reader = open_reader(Path::new(&input)).expect("open");
        let vt = reader.tracks().iter().find(|t| t.kind == TrackKind::Video).cloned().expect("video");
        let mut d = sm_decode::VideoDecoder::for_track(&vt, sm_decode::DecodeMode::All).unwrap();
        let workers = pardec::workers_for(vt.width.unwrap_or(1920), vt.height.unwrap_or(1080));
        let mut par = (workers > 1).then(|| ParDecoder::new(&vt, workers, dec_budget()).unwrap());
        let t = Instant::now();
        let (mut n, mut keys, mut pkts) = (0u64, 0u64, 0u64);
        let mut last = i64::MIN;
        let mut ordered = true;
        while let Some(p) = next_packet(reader.as_mut()) {
            if p.track == vt.id {
                pkts += 1;
                keys += p.keyframe as u64;
                match par.as_mut() {
                    Some(pd) => pd
                        .feed(p, |_, pts| -> Result<(), String> {
                            ordered &= pts > last;
                            last = pts;
                            n += 1;
                            Ok(())
                        })
                        .unwrap(),
                    None => n += d.decode(&p).len() as u64,
                }
            }
        }
        match par.take() {
            Some(pd) => pd
                .finish(|_, pts| -> Result<(), String> {
                    ordered &= pts > last;
                    last = pts;
                    n += 1;
                    Ok(())
                })
                .unwrap(),
            None => n += d.flush().len() as u64,
        }
        let s = t.elapsed().as_secs_f64();
        println!("decode {n} frames ({pkts} packets, {keys} keyframes) in {s:.2}s: {:.1} fps, backend {}, {workers} worker(s), in order {ordered}", n as f64 / s, d.backend_name());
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
