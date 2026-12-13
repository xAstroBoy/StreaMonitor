//! File streaming: Range planning, the reader that feeds a response body, and
//! tail-following for recordings that are still growing.
//!
//! Each response body is fed by its own blocking reader thread through a small
//! bounded channel: the thread reads a large chunk, hands the `Bytes` over
//! without copying, and blocks in the hand-off while the client is slow. That
//! split gives exact per-stream timings (disk read vs. waiting for the client
//! vs. waiting for the recorder) for the diagnostics, and a dropped body
//! (client disconnect) ends the thread at the next hand-off.

use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::body::Body;
use bytes::{Bytes, BytesMut};
use tokio::sync::mpsc;

use crate::config::LiveMode;
use crate::library::Library;
use crate::metrics::{Hub, Outcome, StreamState, StreamStats};
use crate::mkv_live::{self, CUES_AT, LIVE_TOTAL};

/// Open for reading without ever getting in the recorder's way: on Windows
/// share read + write + delete (the recorder may keep writing, rename or delete
/// the file) and hint sequential access; no lock is ever taken.
pub fn open_shared(path: &str) -> io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        const FILE_SHARE_WRITE: u32 = 2;
        const FILE_SHARE_DELETE: u32 = 4;
        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        o.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
    }
    o.open(path)
}

// ── Range header ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeReq {
    /// No (usable) Range header: the whole resource.
    None,
    /// `bytes=N-`
    From(u64),
    /// `bytes=N-M`
    FromTo(u64, u64),
    /// `bytes=-N` (the last N bytes)
    Suffix(u64),
    /// Syntactically a byte range, but nonsense (`bytes=5-2`).
    Invalid,
}

/// Parse a `Range` header. Only single ranges are honoured; a multi-range or
/// non-byte request falls back to the whole resource, as HTTP allows.
pub fn parse_range(header: Option<&str>) -> RangeReq {
    let Some(h) = header else { return RangeReq::None };
    let h = h.trim();
    let Some(spec) = h.get(..6).filter(|p| p.eq_ignore_ascii_case("bytes=")).map(|_| h[6..].trim()) else { return RangeReq::None };
    if spec.contains(',') {
        return RangeReq::None;
    }
    let Some((a, b)) = spec.split_once('-') else { return RangeReq::None };
    let (a, b) = (a.trim(), b.trim());
    match (a.is_empty(), b.is_empty()) {
        (true, true) => RangeReq::None,
        (true, false) => b.parse().map(RangeReq::Suffix).unwrap_or(RangeReq::None),
        (false, true) => a.parse().map(RangeReq::From).unwrap_or(RangeReq::None),
        (false, false) => match (a.parse::<u64>(), b.parse::<u64>()) {
            (Ok(s), Ok(e)) if s <= e => RangeReq::FromTo(s, e),
            (Ok(_), Ok(_)) => RangeReq::Invalid,
            _ => RangeReq::None,
        },
    }
}

// ── response plan ────────────────────────────────────────────────────────────

/// What to answer, decided without touching the network (unit-tested).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    /// 200 with Content-Length.
    Full { len: u64 },
    /// 206 `bytes start-end/len`.
    Partial { start: u64, end: u64, len: u64 },
    /// 416 `bytes */len`.
    Unsatisfiable { len: u64 },
    /// Growing file, no length: 200, chunked, follows the tail, ends cleanly
    /// when the recording stops.
    LiveChunked,
    /// Growing file advertised with the fixed virtual size [`LIVE_TOTAL`]:
    /// 206 (200 when `partial` is false) from `start`, following the tail;
    /// `end` set for a closed range.
    LiveVirtual { start: u64, end: Option<u64>, partial: bool },
    /// The virtual Cues region at the end of the advertised size (MKV only).
    LiveCues { start: u64 },
}

pub fn plan(range: RangeReq, len: u64, live: bool, mode: LiveMode, is_mkv: bool) -> Plan {
    if live {
        let virtual_size = match mode {
            LiveMode::Chunked => false,
            LiveMode::VirtualSize => true,
            LiveMode::Auto => range != RangeReq::None,
        };
        if virtual_size {
            return match range {
                RangeReq::None => Plan::LiveVirtual { start: 0, end: None, partial: false },
                RangeReq::Invalid => Plan::Unsatisfiable { len: LIVE_TOTAL },
                RangeReq::From(s) | RangeReq::FromTo(s, _) if s >= LIVE_TOTAL => Plan::Unsatisfiable { len: LIVE_TOTAL },
                RangeReq::From(s) if s >= CUES_AT && is_mkv => Plan::LiveCues { start: s },
                RangeReq::FromTo(s, _) if s >= CUES_AT && is_mkv => Plan::LiveCues { start: s },
                RangeReq::Suffix(n) if is_mkv && n > 0 && n <= LIVE_TOTAL - CUES_AT => Plan::LiveCues { start: LIVE_TOTAL - n },
                RangeReq::Suffix(_) => Plan::Unsatisfiable { len: LIVE_TOTAL },
                RangeReq::From(s) => Plan::LiveVirtual { start: s, end: None, partial: true },
                RangeReq::FromTo(s, e) => Plan::LiveVirtual { start: s, end: Some(e.min(LIVE_TOTAL - 1)), partial: true },
            };
        }
        // chunked: only "everything from the start" follows the tail; any other
        // range is answered from what is on disk right now.
        if matches!(range, RangeReq::None | RangeReq::From(0)) {
            return Plan::LiveChunked;
        }
    }
    match range {
        RangeReq::None => Plan::Full { len },
        RangeReq::Invalid => Plan::Unsatisfiable { len },
        RangeReq::From(s) if s < len => Plan::Partial { start: s, end: len - 1, len },
        RangeReq::FromTo(s, e) if s < len => Plan::Partial { start: s, end: e.min(len - 1), len },
        RangeReq::Suffix(n) if n > 0 && len > 0 => Plan::Partial { start: len.saturating_sub(n), end: len - 1, len },
        _ => Plan::Unsatisfiable { len },
    }
}

// ── reader ───────────────────────────────────────────────────────────────────

pub type Chunk = Result<Bytes, io::Error>;

pub fn channel_body(rx: mpsc::Receiver<Chunk>) -> Body {
    Body::from_stream(futures::stream::unfold(rx, |mut rx| async move { rx.recv().await.map(|item| (item, rx)) }))
}

/// Tail-following parameters of a live read.
#[derive(Debug, Clone, Copy)]
pub struct Follow {
    /// End the response once the file has not grown for this long.
    pub idle_end: Duration,
    /// Finish by aborting the connection (the advertised virtual size was not
    /// reached) instead of ending the body cleanly.
    pub abort_at_end: bool,
    /// Rewrite the MKV header on the fly (duration so far + SeekHead pointing
    /// at the virtual Cues).
    pub patch_header: bool,
}

#[derive(Debug, Clone)]
pub struct ReadJob {
    pub path: String,
    pub start: u64,
    /// Last byte to send (inclusive); `None` = until the recording ends.
    pub end: Option<u64>,
    pub follow: Option<Follow>,
    pub chunk: usize,
}

/// How long the reader sleeps between looks at the tail of a growing file.
const TAIL_POLL: Duration = Duration::from_millis(200);

/// Start the reader thread for `job`; the returned body yields its chunks.
pub fn spawn_reader(job: ReadJob, file: std::fs::File, stats: Arc<StreamStats>, hub: Arc<Hub>, lib: Arc<Library>) -> Body {
    let (tx, rx) = mpsc::channel::<Chunk>(2);
    let (hub2, stats2) = (hub.clone(), stats.clone());
    let spawned = std::thread::Builder::new().name(format!("stream-{}", stats.id)).spawn(move || {
        let abort = job.follow.is_some_and(|f| f.abort_at_end);
        let outcome = read_loop(&job, file, &tx, &stats, &lib);
        if outcome == Outcome::Error || (abort && outcome == Outcome::RecordingEnded) {
            // an errored body makes hyper drop the connection: the client sees a
            // short read rather than a silently truncated "complete" response
            let _ = tx.blocking_send(Err(io::Error::new(io::ErrorKind::ConnectionAborted, "stream ended")));
        }
        hub.stream_end(&stats, outcome);
    });
    if let Err(e) = spawned {
        hub2.error(format!("cannot start stream thread: {e}"));
        hub2.stream_end(&stats2, Outcome::Error);
    }
    channel_body(rx)
}

/// Hand a chunk to the response body; `None` when the client is gone,
/// otherwise how long the hand-off was blocked by the client.
fn send(tx: &mpsc::Sender<Chunk>, stats: &StreamStats, bytes: Bytes) -> Option<Duration> {
    let n = bytes.len();
    stats.set_state(StreamState::SendingToClient);
    let t = Instant::now();
    tx.blocking_send(Ok(bytes)).ok()?;
    let blocked = t.elapsed();
    stats.sent(n, blocked);
    Some(blocked)
}

/// Chunk size for the next read. A slow client gets smaller chunks, so its
/// progress stays visible (a 1 MiB chunk at 100 KiB/s would look like a 10 s
/// stall); a fast one gets the configured size back.
fn adapt_chunk(current: usize, max: usize, blocked: Duration) -> usize {
    const MIN: usize = 32 * 1024;
    if blocked > Duration::from_millis(400) {
        (current / 2).max(MIN.min(max))
    } else if blocked < Duration::from_millis(40) {
        (current * 2).min(max)
    } else {
        current
    }
}

fn read_loop(job: &ReadJob, mut file: std::fs::File, tx: &mpsc::Sender<Chunk>, stats: &StreamStats, lib: &Library) -> Outcome {
    let chunk = job.chunk.clamp(16 * 1024, 8 * 1024 * 1024);
    let limit = job.end.map(|e| e + 1); // exclusive
    let mut pos = job.start;

    if job.start < 65536 && job.follow.is_some_and(|f| f.patch_header) {
        // Header part: give the player a duration ("elapsed so far") so it shows
        // a timeline, and a SeekHead pointing at the virtual Cues.
        stats.set_state(StreamState::ReadingDisk);
        let t = Instant::now();
        let mut hb = vec![0u8; 65536];
        let mut hn = 0usize;
        if file.seek(SeekFrom::Start(0)).is_err() {
            return Outcome::Error;
        }
        while hn < hb.len() {
            match file.read(&mut hb[hn..]) {
                Ok(0) | Err(_) => break,
                Ok(r) => hn += r,
            }
        }
        stats.disk_read(t.elapsed());
        let secs = file.metadata().ok().and_then(|m| m.created().ok()).and_then(|c| c.elapsed().ok()).map_or(0.0, |d| d.as_secs_f64());
        if secs > 0.0 {
            mkv_live::patch_duration(&mut hb, hn, secs);
        }
        mkv_live::patch_seek_head(&mut hb, hn);
        let stop = limit.map_or(hn as u64, |l| l.min(hn as u64)) as usize;
        if (job.start as usize) < stop {
            if send(tx, stats, Bytes::copy_from_slice(&hb[job.start as usize..stop])).is_none() {
                return Outcome::ClientDisconnected;
            }
            pos = stop as u64;
        }
    }
    if file.seek(SeekFrom::Start(pos)).is_err() {
        return Outcome::Error;
    }

    let mut buf = BytesMut::new();
    let mut last_data = Instant::now();
    let mut cur = chunk;
    loop {
        if lib.paused() {
            // the server was paused: drop the connection (logged by the engine)
            return Outcome::ClientDisconnected;
        }
        let want = match limit {
            Some(l) if pos >= l => return Outcome::Completed,
            Some(l) => (l - pos).min(cur as u64) as usize,
            None => cur,
        };
        if buf.len() < want {
            buf = BytesMut::zeroed(chunk);
        }
        stats.set_state(StreamState::ReadingDisk);
        let t = Instant::now();
        let n = match file.read(&mut buf[..want]) {
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Outcome::Error,
        };
        stats.disk_read(t.elapsed());
        if n > 0 {
            last_data = Instant::now();
            // hand the filled part over without copying; the rest of the buffer is reused
            let Some(blocked) = send(tx, stats, buf.split_to(n).freeze()) else { return Outcome::ClientDisconnected };
            cur = adapt_chunk(cur, chunk, blocked);
            pos += n as u64;
            continue;
        }
        // end of file
        let Some(follow) = job.follow else {
            // a finished file that is shorter than promised (truncated meanwhile)
            return if limit.is_some() { Outcome::Error } else { Outcome::Completed };
        };
        // At the live edge. While StreaMonitor reports the file as recording we
        // wait much longer (the recorder may be stalled, not finished).
        let patience = if lib.live.api_reports(&job.path) { follow.idle_end * 10 } else { follow.idle_end };
        if last_data.elapsed() >= patience {
            return Outcome::RecordingEnded;
        }
        stats.set_state(StreamState::WaitingForData);
        std::thread::sleep(TAIL_POLL);
        stats.waited_for_data(TAIL_POLL);
        if tx.is_closed() {
            return Outcome::ClientDisconnected;
        }
    }
}

/// The virtual Cues region of a live MKV: the seek index generated from the
/// clusters recorded so far, followed by a Void element covering the rest of
/// the advertised size. Then a bit of padding, and the connection is left open
/// until the player drops it: aborting right away resets the socket and
/// discards the Cues still in flight.
pub fn cues_body(path: String, start: u64, stats: Arc<StreamStats>, hub: Arc<Hub>) -> Body {
    let (tx, rx) = mpsc::channel::<Chunk>(4);
    tokio::spawn(async move {
        stats.set_state(StreamState::ReadingDisk);
        let t = Instant::now();
        let p = path.clone();
        let cues = tokio::task::spawn_blocking(move || open_shared(&p).map(|mut f| mkv_live::build_cues(&p, &mut f)).unwrap_or_default()).await.unwrap_or_default();
        stats.disk_read(t.elapsed());
        let virt = mkv_live::virtual_cues_tail(&cues, LIVE_TOTAL);
        let off = (start - CUES_AT) as usize;
        let outcome = async {
            stats.set_state(StreamState::SendingToClient);
            if off < virt.len() {
                let part = Bytes::copy_from_slice(&virt[off..]);
                let (n, t) = (part.len(), Instant::now());
                if tx.send(Ok(part)).await.is_err() {
                    return Outcome::ClientDisconnected;
                }
                stats.sent(n, t.elapsed());
            }
            let zeros = Bytes::from(vec![0u8; 256 * 1024]);
            for _ in 0..8 {
                let t = Instant::now();
                if tx.send(Ok(zeros.clone())).await.is_err() {
                    return Outcome::ClientDisconnected;
                }
                stats.sent(zeros.len(), t.elapsed());
            }
            stats.set_state(StreamState::WaitingForData);
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                _ = tx.closed() => return Outcome::ClientDisconnected,
            }
            let _ = tx.send(Err(io::Error::new(io::ErrorKind::ConnectionAborted, "live cues served"))).await;
            Outcome::Completed
        }
        .await;
        hub.stream_end(&stats, outcome);
    });
    channel_body(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use RangeReq::*;

    #[test]
    fn range_header_parsing() {
        assert_eq!(parse_range(Option::None), None);
        assert_eq!(parse_range(Some("bytes=0-")), From(0));
        assert_eq!(parse_range(Some("bytes=100-199")), FromTo(100, 199));
        assert_eq!(parse_range(Some("Bytes = 5-")), None); // malformed unit
        assert_eq!(parse_range(Some("BYTES=5-")), From(5));
        assert_eq!(parse_range(Some("bytes= 7 - 9 ")), FromTo(7, 9));
        assert_eq!(parse_range(Some("bytes=-500")), Suffix(500));
        assert_eq!(parse_range(Some("bytes=5-2")), Invalid);
        assert_eq!(parse_range(Some("bytes=0-1,5-9")), None);
        assert_eq!(parse_range(Some("bytes=abc-")), None);
        assert_eq!(parse_range(Some("items=0-5")), None);
        assert_eq!(parse_range(Some("bytes=-")), None);
        assert_eq!(parse_range(Some("")), None);
    }

    #[test]
    fn plans_for_finished_files() {
        let p = |r| plan(r, 1000, false, LiveMode::Auto, true);
        assert_eq!(p(None), Plan::Full { len: 1000 });
        assert_eq!(p(From(0)), Plan::Partial { start: 0, end: 999, len: 1000 });
        assert_eq!(p(FromTo(100, 199)), Plan::Partial { start: 100, end: 199, len: 1000 });
        assert_eq!(p(FromTo(900, 5000)), Plan::Partial { start: 900, end: 999, len: 1000 });
        assert_eq!(p(Suffix(100)), Plan::Partial { start: 900, end: 999, len: 1000 });
        assert_eq!(p(Suffix(5000)), Plan::Partial { start: 0, end: 999, len: 1000 });
        assert_eq!(p(From(1000)), Plan::Unsatisfiable { len: 1000 });
        assert_eq!(p(FromTo(2000, 3000)), Plan::Unsatisfiable { len: 1000 });
        assert_eq!(p(Suffix(0)), Plan::Unsatisfiable { len: 1000 });
        assert_eq!(p(Invalid), Plan::Unsatisfiable { len: 1000 });
        assert_eq!(plan(None, 0, false, LiveMode::Auto, true), Plan::Full { len: 0 });
        assert_eq!(plan(From(0), 0, false, LiveMode::Auto, true), Plan::Unsatisfiable { len: 0 });
    }

    #[test]
    fn plans_for_live_files() {
        let auto = |r| plan(r, 1000, true, LiveMode::Auto, true);
        // plain GET: chunked tail-follow
        assert_eq!(auto(None), Plan::LiveChunked);
        // a seeking player: virtual size
        assert_eq!(auto(From(0)), Plan::LiveVirtual { start: 0, end: Option::None, partial: true });
        assert_eq!(auto(From(500)), Plan::LiveVirtual { start: 500, end: Option::None, partial: true });
        assert_eq!(auto(FromTo(10, 20)), Plan::LiveVirtual { start: 10, end: Some(20), partial: true });
        assert_eq!(auto(From(CUES_AT)), Plan::LiveCues { start: CUES_AT });
        assert_eq!(auto(Suffix(4096)), Plan::LiveCues { start: LIVE_TOTAL - 4096 });
        assert_eq!(auto(From(LIVE_TOTAL)), Plan::Unsatisfiable { len: LIVE_TOTAL });
        // a live .ts has no cues region: the tail of the virtual size is just far-future data
        assert_eq!(plan(From(CUES_AT), 1000, true, LiveMode::Auto, false), Plan::LiveVirtual { start: CUES_AT, end: Option::None, partial: true });

        let chunked = |r| plan(r, 1000, true, LiveMode::Chunked, true);
        assert_eq!(chunked(None), Plan::LiveChunked);
        assert_eq!(chunked(From(0)), Plan::LiveChunked);
        // ranges inside what is already written behave like a normal file
        assert_eq!(chunked(FromTo(100, 199)), Plan::Partial { start: 100, end: 199, len: 1000 });
        assert_eq!(chunked(From(400)), Plan::Partial { start: 400, end: 999, len: 1000 });
        assert_eq!(chunked(From(5000)), Plan::Unsatisfiable { len: 1000 });

        assert_eq!(plan(None, 1000, true, LiveMode::VirtualSize, true), Plan::LiveVirtual { start: 0, end: Option::None, partial: false });
    }

    #[test]
    fn chunk_size_follows_the_client() {
        let ms = Duration::from_millis;
        let max = 1024 * 1024;
        assert_eq!(adapt_chunk(max, max, ms(1)), max);
        assert_eq!(adapt_chunk(max, max, ms(900)), max / 2);
        assert_eq!(adapt_chunk(max / 2, max, ms(200)), max / 2);
        assert_eq!(adapt_chunk(max / 2, max, ms(1)), max);
        assert_eq!(adapt_chunk(40 * 1024, max, ms(900)), 32 * 1024);
        assert_eq!(adapt_chunk(32 * 1024, max, ms(900)), 32 * 1024);
        // never above the configured size, even when that is tiny
        assert_eq!(adapt_chunk(16 * 1024, 16 * 1024, ms(900)), 16 * 1024);
    }

    #[test]
    fn shared_open_does_not_block_a_writer() {
        use std::io::Write;
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("grow.bin");
        let mut w = std::fs::File::create(&p).unwrap();
        w.write_all(b"abc").unwrap();
        let mut r = open_shared(&p.to_string_lossy()).unwrap();
        // the writer keeps appending, and may even delete/rename the file, while we hold it open
        w.write_all(b"def").unwrap();
        w.flush().unwrap();
        let mut s = String::new();
        r.read_to_string(&mut s).unwrap();
        assert_eq!(s, "abcdef");
        std::fs::rename(&p, d.path().join("renamed.bin")).unwrap();
        std::fs::remove_file(d.path().join("renamed.bin")).unwrap();
    }
}
