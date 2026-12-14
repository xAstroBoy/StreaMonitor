//! GOP-parallel CPU video decoding for the re-encode paths.
//!
//! The CPU decoders (OpenH264, sm-hevc) are single-threaded and are the
//! slowest stage of a system-memory transcode. An IDR picture resets every
//! decoder state, so the stream is cut into chunks at IDR access units and
//! each chunk is decoded by a fresh [`sm_decode::VideoDecoder`] on a pool of
//! worker threads. Pictures come back strictly in stream order, so the
//! result equals one decoder reading the whole stream: no picture after an
//! IDR can reference one before it (or display before it).
//!
//! Only IDR pictures cut chunks (H.264 NAL 5, HEVC IDR_W_RADL / IDR_N_LP):
//! open-GOP random access points (HEVC CRA, H.264 recovery points) have
//! leading pictures that need the previous GOP, so they stay inside a chunk.
//!
//! Memory: chunks ahead of the one being consumed may hold at most `cap`
//! decoded pictures between them (a budget in bytes); the chunk being
//! consumed streams through a short queue.

use crate::enc::HostPic;
use crate::filters;
use sm_media::{Codec, Packet, TrackInfo};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// Pictures the chunk being consumed may have waiting.
const FRONT_QUEUE: usize = 8;

/// Does this Annex B access unit hold an IDR picture?
pub fn is_idr(codec: Codec, au: &[u8]) -> bool {
    let mut i = 0;
    while i + 3 < au.len() {
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            let b = au[i + 3];
            let hit = match codec {
                Codec::H264 => b & 0x1F == 5,
                Codec::Hevc => matches!((b >> 1) & 0x3F, 19 | 20),
                _ => false,
            };
            if hit {
                return true;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    false
}

/// Worker threads for parallel decoding of a `w` x `h` stream (`1`: decode
/// on one thread, no chunking). `STRIPHELPER_DEC_THREADS` overrides.
pub fn workers_for(w: u32, h: u32) -> usize {
    if let Some(n) = std::env::var("STRIPHELPER_DEC_THREADS").ok().and_then(|v| v.parse::<usize>().ok()) {
        return n.clamp(1, 16);
    }
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    // Leave most cores to the encoder; tiny pictures decode fast enough alone.
    if (w as u64) * (h as u64) < 640 * 360 {
        return 1;
    }
    (cores / 3).clamp(1, 6)
}

struct Shared {
    /// Index of the chunk being consumed.
    front: AtomicU64,
    /// Pictures decoded and not yet consumed, over all chunks.
    buffered: AtomicUsize,
    cap: usize,
    abort: AtomicBool,
}

struct ChunkJob {
    index: u64,
    packets: Vec<Packet>,
    out: Sender<(HostPic, i64)>,
    /// Pictures of this chunk not yet consumed.
    pending: Arc<AtomicUsize>,
}

struct Chunk {
    rx: Receiver<(HostPic, i64)>,
    pending: Arc<AtomicUsize>,
}

pub struct ParDecoder {
    codec: Codec,
    cur: Vec<Packet>,
    jobs: Option<Sender<ChunkJob>>,
    chunks: VecDeque<Chunk>,
    next_index: u64,
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    /// Chunks dispatched and not yet fully consumed, at most.
    max_inflight: usize,
}

impl ParDecoder {
    /// `workers` threads; `budget` bytes of decoded pictures held ahead.
    pub fn new(track: &TrackInfo, workers: usize, budget: usize) -> Result<Self, String> {
        // Fail early, here, if the codec has no decoder.
        sm_decode::VideoDecoder::for_track(track, sm_decode::DecodeMode::All).map_err(|e| format!("video decoder: {e}"))?;
        let (w, h) = (track.width.unwrap_or(1920).max(16) as usize, track.height.unwrap_or(1080).max(16) as usize);
        let frame = w * h * 3 / 2;
        let cap = (budget / frame).max(FRONT_QUEUE * 2);
        let shared = Arc::new(Shared { front: AtomicU64::new(0), buffered: AtomicUsize::new(0), cap, abort: AtomicBool::new(false) });
        let (jtx, jrx) = channel::<ChunkJob>();
        let jrx = Arc::new(Mutex::new(jrx));
        let mut threads = Vec::new();
        for i in 0..workers.max(1) {
            let jrx = jrx.clone();
            let sh = shared.clone();
            let track = track.clone();
            let t = std::thread::Builder::new()
                .name(format!("transcode-decode-{i}"))
                .spawn(move || loop {
                    let job = match jrx.lock() {
                        Ok(r) => r.recv(),
                        Err(_) => return,
                    };
                    let Ok(job) = job else { return };
                    if !decode_chunk(&track, job, &sh) {
                        return;
                    }
                })
                .map_err(|e| format!("spawn decoder: {e}"))?;
            threads.push(t);
        }
        Ok(ParDecoder {
            codec: track.codec,
            cur: Vec::new(),
            jobs: Some(jtx),
            chunks: VecDeque::new(),
            next_index: 0,
            shared,
            workers: threads,
            max_inflight: workers.max(1) + 1,
        })
    }

    fn dispatch(&mut self) -> Result<(), String> {
        if self.cur.is_empty() {
            return Ok(());
        }
        let (tx, rx) = channel();
        let pending = Arc::new(AtomicUsize::new(0));
        let job = ChunkJob { index: self.next_index, packets: std::mem::take(&mut self.cur), out: tx, pending: pending.clone() };
        self.next_index += 1;
        self.chunks.push_back(Chunk { rx, pending });
        self.jobs.as_ref().ok_or("decoder closed")?.send(job).map_err(|_| "video decoder stopped".to_string())
    }

    /// Hand over pictures of the front chunk. `wait`: block until one
    /// arrives or the front chunk ends. Returns false when nothing is in flight.
    fn pump<E>(&mut self, wait: bool, on: &mut impl FnMut(HostPic, i64) -> Result<(), E>) -> Result<bool, E> {
        loop {
            let Some(front) = self.chunks.front() else { return Ok(false) };
            let got = if wait {
                match front.rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(f) => Ok(f),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => Err(TryRecvError::Disconnected),
                }
            } else {
                front.rx.try_recv()
            };
            match got {
                Ok((p, pts)) => {
                    front.pending.fetch_sub(1, Ordering::AcqRel);
                    self.shared.buffered.fetch_sub(1, Ordering::AcqRel);
                    on(p, pts)?;
                    if wait {
                        return Ok(true);
                    }
                }
                Err(TryRecvError::Empty) => return Ok(true),
                Err(TryRecvError::Disconnected) => {
                    // The chunk is complete and consumed: the next one is front.
                    self.chunks.pop_front();
                    self.shared.front.fetch_add(1, Ordering::AcqRel);
                    if wait {
                        return Ok(true);
                    }
                }
            }
        }
    }

    /// One packet in decode order; `on` gets every picture that is ready.
    pub fn feed<E: From<String>>(&mut self, pkt: Packet, mut on: impl FnMut(HostPic, i64) -> Result<(), E>) -> Result<(), E> {
        if pkt.keyframe && !self.cur.is_empty() && is_idr(self.codec, &pkt.data) {
            self.dispatch()?;
            while self.chunks.len() > self.max_inflight {
                self.pump(true, &mut on)?;
            }
        }
        self.cur.push(pkt);
        self.pump(false, &mut on)?;
        Ok(())
    }

    /// End of the stream: every remaining picture, in order.
    pub fn finish<E: From<String>>(mut self, mut on: impl FnMut(HostPic, i64) -> Result<(), E>) -> Result<(), E> {
        self.dispatch()?;
        self.jobs = None;
        while self.pump(true, &mut on)? {}
        Ok(())
    }
}

impl Drop for ParDecoder {
    fn drop(&mut self) {
        self.shared.abort.store(true, Ordering::Relaxed);
        self.jobs = None;
        // Closing the chunk queues makes busy workers return at their next send.
        self.chunks.clear();
        for t in self.workers.drain(..) {
            let _ = t.join();
        }
    }
}

/// Decode one chunk; false: stop the worker (aborted).
fn decode_chunk(track: &TrackInfo, job: ChunkJob, sh: &Shared) -> bool {
    let Ok(mut d) = sm_decode::VideoDecoder::for_track(track, sm_decode::DecodeMode::All) else { return true };
    let send = |f: sm_decode::YuvFrame| -> bool {
        // Ahead of the consumer: wait while the shared budget is spent.
        // The front chunk only waits on its own short queue, so the
        // consumer always makes progress.
        loop {
            if sh.abort.load(Ordering::Relaxed) {
                return false;
            }
            let front = sh.front.load(Ordering::Acquire) == job.index;
            let ok = if front { job.pending.load(Ordering::Acquire) < FRONT_QUEUE } else { sh.buffered.load(Ordering::Acquire) < sh.cap };
            if ok {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let pts = f.pts;
        job.pending.fetch_add(1, Ordering::AcqRel);
        sh.buffered.fetch_add(1, Ordering::AcqRel);
        if job.out.send((filters::host_from_yuv(f), pts)).is_err() {
            job.pending.fetch_sub(1, Ordering::AcqRel);
            sh.buffered.fetch_sub(1, Ordering::AcqRel);
            return false;
        }
        true
    };
    for p in &job.packets {
        for f in d.decode(p) {
            if !send(f) {
                return !sh.abort.load(Ordering::Relaxed);
            }
        }
    }
    for f in d.flush() {
        if !send(f) {
            return !sh.abort.load(Ordering::Relaxed);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::avout::AvWriter;
    use crate::enc::{self, Backend, EncodeParams, EncoderSpec, Picture, Rc, VCodec};
    use crate::media::{next_packet, open_reader};
    use crate::testmedia::{self, H, W};
    use sm_media::TrackKind;

    /// Five closed GOPs (each from a fresh encoder, so each starts at an IDR).
    fn write_gops(path: &std::path::Path, gops: u32, len: u32) {
        let caps = enc::Caps { openh264: true, ..Default::default() };
        let spec = EncoderSpec { backend: Backend::OpenH264, codec: VCodec::H264, rc: Rc::Quality(26), label: "t".into() };
        let mut out = AvWriter::new(path, Some((VCodec::H264, W, H)), None);
        let dur = 40_000_000i64;
        let mut i = 0u32;
        for _ in 0..gops {
            let mut v = enc::create(&spec, &caps, EncodeParams { width: W, height: H, fps: 25, ten_bit: false }, None).unwrap();
            for _ in 0..len {
                for f in v.encode(Some(Picture::Host(&testmedia::pattern(i)))).unwrap() {
                    out.video(i as i64 * dur, dur, f.keyframe, f.data).unwrap();
                }
                i += 1;
            }
        }
        out.finish().unwrap();
    }

    #[test]
    fn parallel_decode_matches_sequential() {
        let d = testmedia::dir("pardec");
        let path = d.join("gops.mkv");
        write_gops(&path, 5, 30);
        let mut r = open_reader(&path).unwrap();
        let vt = r.tracks().iter().find(|t| t.kind == TrackKind::Video).cloned().unwrap();
        let mut pkts = Vec::new();
        while let Some(p) = next_packet(r.as_mut()) {
            if p.track == vt.id {
                pkts.push(p);
            }
        }
        assert_eq!(pkts.iter().filter(|p| is_idr(Codec::H264, &p.data)).count(), 5);
        let mut seq = Vec::new();
        let mut dec = sm_decode::VideoDecoder::for_track(&vt, sm_decode::DecodeMode::All).unwrap();
        for p in &pkts {
            seq.extend(dec.decode(p).into_iter().map(|f| (f.pts, f.y)));
        }
        seq.extend(dec.flush().into_iter().map(|f| (f.pts, f.y)));
        assert_eq!(seq.len(), 150);
        // A budget of zero forces the smallest look-ahead (workers wait often).
        for (workers, budget) in [(3usize, 0usize), (4, 64 << 20)] {
            let mut par = Vec::new();
            let mut pd = ParDecoder::new(&vt, workers, budget).unwrap();
            for p in &pkts {
                pd.feed(p.clone(), |pic, pts| -> Result<(), String> {
                    par.push((pts, pic.y));
                    Ok(())
                })
                .unwrap();
            }
            pd.finish(|pic, pts| -> Result<(), String> {
                par.push((pts, pic.y));
                Ok(())
            })
            .unwrap();
            assert!(par == seq, "{workers} workers: {} vs {} pictures", par.len(), seq.len());
        }
        // Dropping a decoder mid-stream stops its workers.
        let mut pd = ParDecoder::new(&vt, 3, 0).unwrap();
        for p in pkts.iter().take(70) {
            pd.feed(p.clone(), |_, _| -> Result<(), String> { Ok(()) }).unwrap();
        }
        drop(pd);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn idr_detection() {
        assert!(is_idr(Codec::H264, &[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 9]));
        assert!(!is_idr(Codec::H264, &[0, 0, 0, 1, 0x41, 9]));
        assert!(is_idr(Codec::Hevc, &[0, 0, 1, 19 << 1, 1, 7]));
        assert!(!is_idr(Codec::Hevc, &[0, 0, 1, 21 << 1, 1, 7]));
    }
}
