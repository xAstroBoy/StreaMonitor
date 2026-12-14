//! Segment feeder: polls the media playlist, downloads every new segment
//! with the site's headers and hands the raw bytes to the muxer.
//!
//! The muxer never touches the network or an HLS playlist: it sees one
//! continuous fMP4 / MPEG-TS byte stream. Split audio (LL-HLS) is merged
//! here: both init segments become one two-track init and audio fragments
//! are renumbered to track 2.

use crate::http::Fetcher;
use crate::logic::{master_orientation, Recent};
use crate::{fmp4, m3u8};
use bytes::Bytes;
use parking_lot::Mutex;
use sm_core::config::ResolutionSelect;
use sm_core::site::{SitePlugin, StreamSource};
use std::hash::{Hash, Hasher};
use std::sync::atomic::{AtomicI8, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

/// Why the feeder stopped producing data.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedEnd {
    /// Playlist returned 404, carried ENDLIST, or the model left public.
    StreamEnded,
    /// Too many consecutive playlist errors.
    Errors,
    /// The stream switched to a format the running muxer cannot take
    /// (different codec parameters / resolution). Everything before the
    /// boundary was delivered.
    FormatChanged,
    /// The stream turned out to be DRM-protected.
    Drm,
    /// Stopped by the recorder.
    Stopped,
}

/// State the feeder publishes for the recorder.
pub struct FeedShared {
    /// -1 unknown / variants disagree, 0 landscape, 1 portrait.
    pub master_orientation: AtomicI8,
    /// Largest variant of the last master seen (for the Resolution event).
    pub master_best: Mutex<(u32, u32)>,
    pub end: Mutex<Option<FeedEnd>>,
}

/// What the initial fetch learned.
#[derive(Debug, Clone, Copy, Default)]
pub struct FeedStart {
    /// Video size from the fMP4 init segment, when there is one.
    pub init_dimensions: Option<(u32, u32)>,
    pub split_audio: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// The playlist is gone (404 / not a playlist): the stream ended.
    Gone,
    /// Anything else (network, advert playlist, empty playlist).
    Failed,
    /// The stream is fine but cannot continue in the running muxer; the
    /// text says why. Nothing was fed.
    Incompatible(String),
    /// DRM-protected stream (what was found): recording it would only
    /// save undecodable data.
    Drm(String),
}

/// Consecutive 401/403 answers for the playlist before the URL is given
/// up and a fresh stream is requested (expired token).
const DENIED_BEFORE_FRESH: u32 = 3;

/// The error text for a protected stream, or `None` when the playlist is
/// recordable. AES-128 is reported as a plain failure by the caller.
fn drm_in(content: &str) -> Option<String> {
    match m3u8::encryption(content) {
        Some(m3u8::Encryption::Drm(what)) => Some(what),
        _ => None,
    }
}

/// What one output file (one muxer session) has received so far. It
/// outlives the feeders, so a reconnect continues where the last source
/// stopped: nothing is written twice and the timeline stays monotonic.
pub struct Continuity {
    inner: Mutex<ContinuityState>,
    /// Video segments delivered over the whole recording.
    pub segments: AtomicU32,
}

struct ContinuityState {
    /// Segment URLs (without query) already handled, to find the resume
    /// point in a playlist.
    urls: Recent,
    /// Content hashes of delivered segments: the same media under another
    /// URL (CDN switch, new token, new playlist) is not written again.
    bodies: Recent,
    /// Input of the current muxer: fMP4 (true) or MPEG-TS (false).
    fmp4: Option<bool>,
    tracks: Vec<fmp4::TrackInfo>,
    init_hash: u64,
    dims: Option<(u32, u32)>,
    rebaser: fmp4::Rebaser,
    connects: u32,
}

impl Continuity {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(ContinuityState {
                urls: Recent::new(2048),
                bodies: Recent::new(2048),
                fmp4: None,
                tracks: Vec::new(),
                init_hash: 0,
                dims: None,
                rebaser: fmp4::Rebaser::default(),
                connects: 0,
            }),
            segments: AtomicU32::new(0),
        })
    }

    /// A new muxer (new file or new piece) starts: it needs the init
    /// segment again and has its own timeline. What was already delivered
    /// stays remembered.
    pub fn new_muxer(&self) {
        let mut c = self.inner.lock();
        c.fmp4 = None;
        c.tracks.clear();
        c.init_hash = 0;
        c.dims = None;
        c.rebaser = fmp4::Rebaser::default();
    }

    /// Feeders started on this state so far.
    pub fn connects(&self) -> u32 {
        self.inner.lock().connects
    }
}

fn hash_bytes(data: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut h);
    h.finish()
}

/// Identity of a segment URL: tokens and other query parameters rotate.
fn url_key(url: &str) -> u64 {
    hash_bytes(url.split(['?', '#']).next().unwrap_or(url).as_bytes())
}

pub struct Feeder {
    pub rx: mpsc::Receiver<Bytes>,
    pub shared: Arc<FeedShared>,
    pub start: FeedStart,
    stop: CancellationToken,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Feeder {
    /// Stop the background task and wait for it.
    pub async fn stop(mut self) {
        self.stop.cancel();
        self.rx.close();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for Feeder {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

pub struct FeederConfig {
    pub http: Arc<dyn Fetcher>,
    pub site: Arc<dyn SitePlugin>,
    pub source: StreamSource,
    pub select: ResolutionSelect,
    /// Watch the master playlist for orientation flips.
    pub monitor_master: bool,
    pub continuity: Arc<Continuity>,
    pub cancel: CancellationToken,
    pub log: Arc<dyn Fn(tracing::Level, String) + Send + Sync>,
}

/// Seed segments taken from the playlist tail: at the first start (stay
/// close to the live edge) and after a reconnect that found nothing it
/// knows (lose as little as possible).
const SEED_FIRST: usize = 3;
const SEED_RESUME: usize = 12;

enum Delivered {
    Fed,
    Duplicate,
    Stopped,
    Incompatible,
}

const MASTER_POLL_EVERY: u32 = 5;
const MASTER_FAILURES_BEFORE_PROVIDER: u32 = 2;
const AUDIO_TRACK_ID: u32 = 2;

/// CPA / Mouflon advert playlist: served when the playlist keys expired.
pub fn is_cpa_advert(body: &str) -> bool {
    sm_net::is_cpa_advert(body)
}

/// `https://media-hls.doppiocdn.X/b-hls-NN/path` -> `https://b-hls-NN.doppiocdn.live/hls/path`
pub fn rewrite_media_hls_url(url: &str) -> String {
    let Some(rest) = url.strip_prefix("https://media-hls.doppiocdn.") else {
        return url.to_string();
    };
    let Some((tld, path)) = rest.split_once('/') else { return url.to_string() };
    let Some((edge, tail)) = path.split_once('/') else { return url.to_string() };
    let digits = edge.strip_prefix("b-hls-").unwrap_or("");
    let word = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !word(tld) || digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) || tail.is_empty() || tail.starts_with('?') {
        return url.to_string();
    }
    format!("https://{edge}.doppiocdn.live/hls/{tail}")
}

fn fix_segment_url(base: &str, uri: &str) -> String {
    rewrite_media_hls_url(&m3u8::inherit_query(base, &m3u8::resolve_url(base, uri)))
}

/// A warning when segments left the live window before they were fetched:
/// the oldest segment in the playlist is past the one after `last_seq`.
/// Nothing before the first fetch (`last_seq < 0`).
fn rolled_off(kind: &str, last_seq: i64, segments: &[m3u8::Segment]) -> Option<String> {
    if last_seq < 0 {
        return None;
    }
    let lowest = segments.iter().filter(|s| !s.is_map).map(|s| s.seq).min()?;
    let missed = lowest - (last_seq + 1);
    (missed > 0).then(|| {
        format!("feeder: {missed} {kind} segment(s) rolled off the live window before they were fetched (last={last_seq}, playlist now starts at {lowest})")
    })
}

struct Ctx {
    cfg: FeederConfig,
    shared: Arc<FeedShared>,
    stop: CancellationToken,
    tx: mpsc::Sender<Bytes>,
}

impl Ctx {
    fn log(&self, level: tracing::Level, msg: String) {
        (self.cfg.log)(level, msg);
    }
    fn stopped(&self) -> bool {
        self.stop.is_cancelled()
    }
    async fn get(&self, url: &str, secs: u64) -> crate::http::FetchResponse {
        tokio::select! {
            r = self.cfg.http.get(url, &self.cfg.source.headers, Duration::from_secs(secs)) => r,
            _ = self.stop.cancelled() => Default::default(),
        }
    }
    /// GET with retries and a growing delay. 404 is final.
    async fn get_retry(&self, url: &str, attempts: u32, delay_ms: u64, what: &str) -> crate::http::FetchResponse {
        let mut resp = Default::default();
        for attempt in 1..=attempts {
            resp = self.get(url, 15).await;
            if (resp.ok() && !resp.body.is_empty()) || resp.status == 404 || self.stopped() {
                break;
            }
            self.log(tracing::Level::WARN, format!("feeder: {what} failed (HTTP {}) - attempt {attempt}/{attempts}", resp.status));
            if attempt < attempts {
                self.sleep(Duration::from_millis(delay_ms * attempt as u64)).await;
            }
        }
        resp
    }
    async fn sleep(&self, d: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(d) => {}
            _ = self.stop.cancelled() => {}
        }
    }
    fn decode(&self, body: String) -> String {
        if self.cfg.source.needs_playlist_rewrite {
            self.cfg.site.rewrite_playlist(&body)
        } else {
            body
        }
    }
    /// Hand bytes to the muxer. The channel is bounded, so a stuck muxer
    /// applies backpressure here instead of growing memory.
    async fn feed(&self, data: Bytes) -> bool {
        if data.is_empty() {
            return true;
        }
        tokio::select! {
            r = self.tx.send(data) => r.is_ok(),
            _ = self.stop.cancelled() => false,
        }
    }

    /// Hand one downloaded media segment to the muxer unless its content
    /// was already delivered; fMP4 timestamps continue the file timeline.
    async fn deliver(&self, url: &str, body: Bytes, audio: bool) -> Delivered {
        let key = url_key(url);
        let hash = hash_bytes(&body);
        let out = {
            let mut c = self.cfg.continuity.inner.lock();
            if c.bodies.contains(hash) {
                c.urls.insert(key);
                return Delivered::Duplicate;
            }
            if c.fmp4 == Some(true) {
                let mut data = body.to_vec();
                if audio {
                    fmp4::patch_segment_track_id(&mut data, AUDIO_TRACK_ID);
                }
                if c.rebaser.process(&mut data).is_err() {
                    return Delivered::Incompatible;
                }
                Bytes::from(data)
            } else {
                body
            }
        };
        if !self.feed(out).await {
            return Delivered::Stopped;
        }
        let mut c = self.cfg.continuity.inner.lock();
        c.urls.insert(key);
        c.bodies.insert(hash);
        drop(c);
        if !audio {
            self.cfg.continuity.segments.fetch_add(1, Ordering::Relaxed);
        }
        Delivered::Fed
    }

    /// Where to resume in a playlist: right after the last segment this
    /// recording already handled, else the tail.
    fn resume_index(&self, base: &str, media: &[&m3u8::Segment], rejoin: bool) -> usize {
        let c = self.cfg.continuity.inner.lock();
        match media.iter().rposition(|s| c.urls.contains(url_key(&fix_segment_url(base, &s.uri)))) {
            Some(i) => i + 1,
            None => media.len().saturating_sub(if rejoin { SEED_RESUME } else { SEED_FIRST }),
        }
    }
}

/// Start the feeder: initial fetch + validation + seed segments, then the
/// background poll loop.
pub async fn start(cfg: FeederConfig) -> Result<Feeder, StartError> {
    let (tx, rx) = mpsc::channel::<Bytes>(48);
    let shared = Arc::new(FeedShared { master_orientation: AtomicI8::new(-1), master_best: Mutex::new((0, 0)), end: Mutex::new(None) });
    let stop = cfg.cancel.child_token();
    let ctx = Ctx { cfg, shared: shared.clone(), stop: stop.clone(), tx };
    let url = ctx.cfg.source.media_url.clone();

    // ── Initial fetch + validation ──────────────────────────────────
    let mut resp = Default::default();
    for attempt in 1..=3 {
        resp = ctx.get(&url, 15).await;
        if resp.ok() || resp.status == 404 || ctx.stopped() {
            break;
        }
        ctx.log(tracing::Level::WARN, format!("feeder: initial fetch {attempt}/3 failed (HTTP {})", resp.status));
        if attempt < 3 {
            ctx.sleep(Duration::from_secs(1)).await;
        }
    }
    if !resp.ok() {
        if let Some((kind, why)) = resp.denial() {
            ctx.log(tracing::Level::WARN, format!("feeder: playlist refused by the CDN ({why})"));
            return Err(if kind == crate::http::Denial::Ended { StartError::Gone } else { StartError::Failed });
        }
        return Err(if resp.status == 404 || resp.status == 410 { StartError::Gone } else { StartError::Failed });
    }
    let raw = resp.text();
    let content = ctx.decode(raw.clone());
    if is_cpa_advert(&raw) || is_cpa_advert(&content) {
        ctx.log(tracing::Level::WARN, "feeder: CPA advert playlist - keys expired?".into());
        return Err(StartError::Failed);
    }
    if !content.contains("#EXTM3U") {
        return Err(StartError::Gone);
    }
    match m3u8::encryption(&content) {
        Some(m3u8::Encryption::Drm(what)) => return Err(StartError::Drm(what)),
        Some(m3u8::Encryption::Aes128) => {
            ctx.log(tracing::Level::ERROR, "feeder: AES-128 encrypted segments are not supported by the segment feeder".into());
            return Err(StartError::Failed);
        }
        None => {}
    }
    let playlist = m3u8::parse_media(&content, &url);
    if !playlist.segments.iter().any(|s| !s.is_map) {
        ctx.log(tracing::Level::ERROR, "feeder: no segments in playlist".into());
        return Err(if playlist.ended { StartError::Gone } else { StartError::Failed });
    }

    // Init segment (EXT-X-MAP). Seeds come from the playlist tail, so use
    // the LAST map: right after a format switch the window still holds the
    // old one.
    let last_map = playlist.segments.iter().rposition(|s| s.is_map);
    let init_url = last_map.map(|i| fix_segment_url(&url, &playlist.segments[i].uri)).unwrap_or_default();
    let mut video_init = Bytes::new();
    if !init_url.is_empty() {
        let r = ctx.get_retry(&init_url, 5, 500, "init segment").await;
        if r.status == 404 {
            ctx.log(tracing::Level::ERROR, "feeder: init segment not found (404)".into());
            return Err(StartError::Failed);
        }
        if r.ok() && !r.body.is_empty() {
            video_init = r.body;
        } else {
            ctx.log(tracing::Level::WARN, "feeder: init segment unavailable - trying media segments only".into());
        }
    }
    let mut info = FeedStart { init_dimensions: fmp4::video_dimensions(&video_init), split_audio: false };

    // ── Split audio: fetch the audio init and merge both ────────────
    let mut audio_url = ctx.cfg.source.audio_url.clone().filter(|u| !u.is_empty());
    let mut audio_playlist = m3u8::MediaPlaylist::default();
    if audio_url.is_some() && video_init.is_empty() {
        audio_url = None;
    }
    let mut init_out = video_init.clone();
    if let Some(a_url) = audio_url.clone() {
        let mut merged = None;
        let ar = ctx.get_retry(&a_url, 5, 350, "audio playlist").await;
        if ar.ok() && !ar.body.is_empty() {
            audio_playlist = m3u8::parse_media(&ctx.decode(ar.text()), &a_url);
            if let Some(map) = audio_playlist.segments.iter().find(|s| s.is_map) {
                let air = ctx.get_retry(&fix_segment_url(&a_url, &map.uri), 5, 500, "audio init").await;
                if air.ok() && !air.body.is_empty() {
                    merged = fmp4::merge_init_segments(&video_init, &air.body, AUDIO_TRACK_ID);
                }
            }
        }
        let had_audio = ctx.cfg.continuity.inner.lock().tracks.len() > 1;
        match merged {
            Some(m) => {
                ctx.log(tracing::Level::INFO, format!("feeder: merged video+audio init ({} bytes)", m.len()));
                info.split_audio = true;
                init_out = Bytes::from(m);
            }
            None if had_audio => {
                // The file already has an audio track: try again rather
                // than continue without sound.
                ctx.log(tracing::Level::WARN, "feeder: split audio unavailable on reconnect".into());
                return Err(StartError::Failed);
            }
            None => {
                ctx.log(tracing::Level::WARN, "feeder: split audio unavailable - recording video only".into());
                audio_url = None;
            }
        }
    }
    if ctx.stopped() {
        return Err(StartError::Failed);
    }

    // ── Does this stream fit the muxer that is already running? ─────
    let has_init = !init_out.is_empty();
    let tracks = fmp4::tracks(&init_out);
    if fmp4::is_encrypted(&tracks) {
        return Err(StartError::Drm("encrypted sample entries (encv/enca) in the init segment".into()));
    }
    let init_hash = hash_bytes(&init_out);
    let source_dims = (ctx.cfg.source.width > 0 && ctx.cfg.source.height > 0).then_some((ctx.cfg.source.width, ctx.cfg.source.height));
    let dims = info.init_dimensions.or(source_dims);
    let (resumed, rejoin);
    {
        let mut c = ctx.cfg.continuity.inner.lock();
        // same muxer as before / same recording as before
        resumed = c.fmp4.is_some();
        rejoin = c.connects > 0;
        match c.fmp4 {
            None => {
                c.fmp4 = Some(has_init);
                c.tracks = tracks;
                c.init_hash = init_hash;
                c.dims = dims;
                c.rebaser = fmp4::Rebaser::default();
                let state = &mut *c;
                state.rebaser.set_tracks(&state.tracks);
            }
            Some(was_fmp4) => {
                if let (Some(old), Some(new)) = (c.dims, dims) {
                    if old != new {
                        return Err(StartError::Incompatible(format!("resolution changed from {}x{} to {}x{}", old.0, old.1, new.0, new.1)));
                    }
                }
                if was_fmp4 != has_init {
                    return Err(StartError::Incompatible("stream container changed (fMP4 / MPEG-TS)".into()));
                }
                if has_init && c.init_hash != init_hash {
                    if !fmp4::compatible(&c.tracks, &tracks) {
                        return Err(StartError::Incompatible("codec parameters changed (new init segment)".into()));
                    }
                    c.rebaser.set_tracks(&tracks);
                }
                // New connection, new source timeline.
                c.rebaser.discontinuity();
                if c.dims.is_none() {
                    c.dims = dims;
                }
            }
        }
        c.connects += 1;
    }
    if has_init && !resumed {
        ctx.feed(init_out.clone()).await;
    }

    // ── Seed: resume after what was already delivered, else the tail ─
    let first = if init_url.is_empty() { 0 } else { last_map.unwrap_or(0) };
    let media: Vec<&m3u8::Segment> = playlist.segments[first..].iter().filter(|s| !s.is_map).collect();
    let last_seq = media.last().map(|s| s.seq).unwrap_or(-1);
    let mut fed = 0u32;
    let mut downloaded = 0u32;
    for seg in &media[ctx.resume_index(&url, &media, rejoin)..] {
        let seg_url = fix_segment_url(&url, &seg.uri);
        let r = ctx.get(&seg_url, 15).await;
        if r.ok() && !r.body.is_empty() {
            downloaded += 1;
            match ctx.deliver(&seg_url, r.body, false).await {
                Delivered::Fed => fed += 1,
                Delivered::Duplicate => ctx.log(tracing::Level::DEBUG, format!("feeder: seq={} already recorded, skipped", seg.seq)),
                Delivered::Stopped => return Err(StartError::Failed),
                Delivered::Incompatible => return Err(StartError::Incompatible("timestamps cannot continue in this file".into())),
            }
        }
    }
    let mut audio_last_seq = -1i64;
    if let Some(a_url) = &audio_url {
        let a_media: Vec<&m3u8::Segment> = audio_playlist.segments.iter().filter(|s| !s.is_map).collect();
        audio_last_seq = a_media.last().map(|s| s.seq).unwrap_or(-1);
        for seg in &a_media[ctx.resume_index(a_url, &a_media, rejoin)..] {
            let seg_url = fix_segment_url(a_url, &seg.uri);
            let r = ctx.get(&seg_url, 15).await;
            if r.ok() && !r.body.is_empty() {
                if let Delivered::Stopped = ctx.deliver(&seg_url, r.body, true).await {
                    return Err(StartError::Failed);
                }
            }
        }
    }
    if ctx.stopped() {
        return Err(StartError::Failed);
    }
    if downloaded == 0 && !has_init && !resumed {
        ctx.log(tracing::Level::ERROR, "feeder: no init segment and no media segment could be downloaded".into());
        return Err(StartError::Failed);
    }
    if resumed && fed == 0 && playlist.ended {
        // The finished playlist is still being served: nothing to resume.
        return Err(StartError::Gone);
    }
    ctx.log(tracing::Level::DEBUG, format!("feeder: started (lastSeq={last_seq}, {fed} seed segments{})", if resumed { ", resumed" } else { "" }));

    let mut master = MasterWatch { failures: 0, provider_skip: 0, pending: None };
    if ctx.cfg.monitor_master {
        master.check(&ctx).await;
    }

    let state = LoopState { last_seq, audio_last_seq, audio_url, active_init_url: init_url, active_init: video_init, master };
    let task = tokio::spawn(async move {
        let end = run(&ctx, state).await;
        *ctx.shared.end.lock() = Some(if ctx.stopped() { FeedEnd::Stopped } else { end });
        // dropping ctx closes the channel: the muxer drains and sees EOF
    });
    Ok(Feeder { rx, shared, start: info, stop, task: Some(task) })
}

struct LoopState {
    last_seq: i64,
    audio_last_seq: i64,
    audio_url: Option<String>,
    active_init_url: String,
    active_init: Bytes,
    master: MasterWatch,
}

async fn run(ctx: &Ctx, mut st: LoopState) -> FeedEnd {
    let url = ctx.cfg.source.media_url.clone();
    let mut errors = 0u32;
    let mut cpa = 0u32;
    let mut master_counter = 0u32;

    loop {
        ctx.sleep(Duration::from_secs(1)).await;
        if ctx.stopped() {
            return FeedEnd::Stopped;
        }

        master_counter += 1;
        if ctx.cfg.monitor_master && master_counter >= MASTER_POLL_EVERY {
            master_counter = 0;
            st.master.check(ctx).await;
        }

        let resp = ctx.get(&url, 10).await;
        if ctx.stopped() {
            return FeedEnd::Stopped;
        }
        if !resp.ok() {
            errors += 1;
            match resp.denial() {
                Some((crate::http::Denial::Ended, why)) => {
                    ctx.log(tracing::Level::INFO, format!("feeder: show ended or went private ({why})"));
                    return FeedEnd::StreamEnded;
                }
                Some((_, why)) => {
                    ctx.log(tracing::Level::WARN, format!("feeder: playlist URL no longer valid for this client ({why}) - a fresh stream is needed"));
                    return FeedEnd::Errors;
                }
                None => {}
            }
            if (resp.status == 401 || resp.status == 403) && errors >= DENIED_BEFORE_FRESH {
                ctx.log(tracing::Level::WARN, format!("feeder: playlist answered HTTP {} {errors} times (expired token?) - a fresh stream is needed", resp.status));
                return FeedEnd::Errors;
            }
            if resp.status == 404 || resp.status == 410 {
                ctx.log(tracing::Level::INFO, "feeder: stream offline (playlist 404)".into());
                return FeedEnd::StreamEnded;
            }
            // Every 5 consecutive errors ask the site whether the model is
            // still public instead of grinding through all 30.
            if errors % 5 == 0 {
                let status = ctx.cfg.site.check_status().await;
                if !status.is_recordable() && !status.is_temporary_error() {
                    ctx.log(tracing::Level::INFO, format!("feeder: model is now '{}' after {errors} errors - stopping", status.as_str()));
                    return FeedEnd::StreamEnded;
                }
            }
            if errors >= 30 {
                ctx.log(tracing::Level::ERROR, format!("feeder: {errors} consecutive playlist errors, giving up"));
                return FeedEnd::Errors;
            }
            continue;
        }
        errors = 0;

        let raw = resp.text();
        if is_cpa_advert(&raw) {
            cpa += 1;
            if cpa == 1 || cpa % 20 == 0 {
                ctx.log(tracing::Level::WARN, format!("feeder: CPA advert (keys expired?), skipping (count={cpa})"));
            }
            continue;
        }
        cpa = 0;
        let content = ctx.decode(raw);
        if is_cpa_advert(&content) {
            continue;
        }
        if let Some(what) = drm_in(&content) {
            ctx.log(tracing::Level::ERROR, format!("feeder: the stream switched to DRM ({what})"));
            return FeedEnd::Drm;
        }
        let playlist = m3u8::parse_media(&content, &url);

        // ── New video segments ──────────────────────────────────────
        // A segment under a different init segment is a format switch.
        // Same codec parameters: the demuxer keeps going and only the
        // timeline is re-anchored. Anything else: the fMP4 demuxer would
        // ignore the new moov and mux the new frames with stale codec
        // parameters, so stop right before it.
        let mut new_video: Vec<(String, i64, Option<Vec<fmp4::TrackInfo>>)> = Vec::new();
        let mut seg_map = String::new();
        let mut boundary = false;
        let mut switched: Option<Vec<fmp4::TrackInfo>> = None;
        if let Some(msg) = rolled_off("video", st.last_seq, &playlist.segments) {
            ctx.log(tracing::Level::WARN, msg);
        }
        for seg in &playlist.segments {
            if seg.is_map {
                seg_map = fix_segment_url(&url, &seg.uri);
                continue;
            }
            if seg.seq <= st.last_seq {
                continue;
            }
            if !seg_map.is_empty() && seg_map != st.active_init_url {
                let r = ctx.get(&seg_map, 10).await;
                if !r.ok() || r.body.is_empty() {
                    break; // retry this segment on the next poll
                }
                if !st.active_init.is_empty() && r.body != st.active_init {
                    let tracks = fmp4::tracks(&r.body);
                    if fmp4::is_encrypted(&tracks) {
                        ctx.log(tracing::Level::ERROR, "feeder: the stream switched to DRM (encrypted sample entries)".into());
                        return FeedEnd::Drm;
                    }
                    let dims = fmp4::video_dimensions(&r.body);
                    let fits = {
                        let c = ctx.cfg.continuity.inner.lock();
                        let same_size = !matches!((c.dims, dims), (Some(a), Some(b)) if a != b);
                        same_size && fmp4::compatible(&c.tracks, &tracks)
                    };
                    if !fits {
                        ctx.log(tracing::Level::INFO, format!("feeder: init segment changed at seq={} (format switch)", seg.seq));
                        boundary = true;
                        break;
                    }
                    ctx.log(tracing::Level::INFO, format!("feeder: new init segment at seq={} with the same codec parameters - continuing", seg.seq));
                    switched = Some(tracks);
                }
                // same content under a rotated URL, or a compatible init
                st.active_init_url = seg_map.clone();
                st.active_init = r.body;
            }
            if seg.uri.contains("/cpa/") || seg.uri.ends_with("/media.mp4") || seg.uri == "media.mp4" {
                continue;
            }
            new_video.push((fix_segment_url(&url, &seg.uri), seg.seq, switched.take()));
        }

        // ── New audio segments (split audio) ────────────────────────
        let mut new_audio: Vec<(String, i64)> = Vec::new();
        if let Some(a_url) = &st.audio_url {
            let ar = ctx.get(a_url, 10).await;
            if ar.ok() && !ar.body.is_empty() {
                let segs = m3u8::parse_media(&ctx.decode(ar.text()), a_url).segments;
                if let Some(msg) = rolled_off("audio", st.audio_last_seq, &segs) {
                    ctx.log(tracing::Level::WARN, msg);
                }
                for seg in segs {
                    if !seg.is_map && seg.seq > st.audio_last_seq {
                        new_audio.push((fix_segment_url(a_url, &seg.uri), seg.seq));
                    }
                }
            }
        }

        // ── Interleaved download: V[i] A[i] V[i+1] A[i+1] ... ───────
        // Alternating keeps the muxer's interleaving queue short.
        for i in 0..new_video.len().max(new_audio.len()) {
            if ctx.stopped() {
                return FeedEnd::Stopped;
            }
            if let Some((seg_url, seq, switched)) = new_video.get(i) {
                let mut r = ctx.get(seg_url, 15).await;
                if !r.ok() && r.status != 404 && !ctx.stopped() {
                    r = ctx.get(seg_url, 15).await; // one retry for transient errors
                }
                if let Some(tracks) = switched {
                    let mut c = ctx.cfg.continuity.inner.lock();
                    c.rebaser.set_tracks(tracks);
                    c.rebaser.discontinuity();
                }
                if r.ok() && !r.body.is_empty() {
                    match ctx.deliver(seg_url, r.body, false).await {
                        Delivered::Fed => {}
                        Delivered::Duplicate => ctx.log(tracing::Level::DEBUG, format!("feeder: video seq={seq} already recorded, skipped")),
                        Delivered::Stopped => return FeedEnd::Stopped,
                        Delivered::Incompatible => {
                            ctx.log(tracing::Level::WARN, format!("feeder: timestamps of seq={seq} cannot continue in this file"));
                            return FeedEnd::FormatChanged;
                        }
                    }
                } else if let Some((kind, why)) = r.denial() {
                    ctx.log(tracing::Level::WARN, format!("feeder: segment refused by the CDN ({why})"));
                    return if kind == crate::http::Denial::Ended { FeedEnd::StreamEnded } else { FeedEnd::Errors };
                } else {
                    ctx.log(tracing::Level::DEBUG, format!("feeder: video seq={seq} failed (HTTP {}), skipped", r.status));
                }
                st.last_seq = *seq;
            }
            if let Some((seg_url, seq)) = new_audio.get(i) {
                let mut r = ctx.get(seg_url, 15).await;
                if !r.ok() && r.status != 404 && !ctx.stopped() {
                    r = ctx.get(seg_url, 15).await; // one retry, as for video
                }
                if r.ok() && !r.body.is_empty() {
                    if let Delivered::Stopped = ctx.deliver(seg_url, r.body, true).await {
                        return FeedEnd::Stopped;
                    }
                } else {
                    ctx.log(tracing::Level::DEBUG, format!("feeder: audio seq={seq} failed (HTTP {}), skipped", r.status));
                }
                st.audio_last_seq = *seq;
            }
        }

        if boundary {
            return FeedEnd::FormatChanged;
        }
        if playlist.ended {
            ctx.log(tracing::Level::INFO, "feeder: playlist ended (ENDLIST)".into());
            return FeedEnd::StreamEnded;
        }
    }
}

/// Master playlist orientation monitoring.
///
/// Uses the stored master while it works. For single-use masters (token
/// burned by the first fetch) or once the stored one stops working, it asks
/// the site plugin for a fresh stream instead: in the background, at most
/// every third poll, so segment downloads never wait on site API calls.
struct MasterWatch {
    failures: u32,
    provider_skip: u32,
    pending: Option<tokio::task::JoinHandle<Option<StreamSource>>>,
}

impl MasterWatch {
    async fn check(&mut self, ctx: &Ctx) {
        let stored = ctx.cfg.source.master_url.clone().unwrap_or_default();
        let single_use = ctx.cfg.site.info().master_url_is_single_use;
        let use_provider = single_use || stored.is_empty() || self.failures >= MASTER_FAILURES_BEFORE_PROVIDER;

        if use_provider {
            match self.pending.take() {
                None => {
                    self.provider_skip += 1;
                    if (self.provider_skip - 1) % 3 == 0 {
                        let site = ctx.cfg.site.clone();
                        let sel = ctx.cfg.select;
                        self.pending = Some(tokio::spawn(async move { site.get_stream(&sel).await }));
                    }
                }
                Some(handle) if !handle.is_finished() => self.pending = Some(handle),
                Some(handle) => {
                    if let Ok(Some(fresh)) = handle.await {
                        // The plugin already parsed its master for us.
                        let ori = if fresh.width > 0 && fresh.height > 0 {
                            Some(crate::logic::is_portrait(fresh.width, fresh.height))
                        } else {
                            None
                        };
                        self.publish(ctx, ori, (fresh.width, fresh.height));
                    }
                }
            }
            return;
        }

        let resp = ctx.get(&stored, 8).await;
        let variants = if resp.ok() {
            let content = ctx.decode(resp.text());
            if m3u8::is_master(&content) { m3u8::parse_master(&content, &stored) } else { Vec::new() }
        } else {
            Vec::new()
        };
        if variants.is_empty() {
            self.failures += 1;
            if self.failures == MASTER_FAILURES_BEFORE_PROVIDER {
                ctx.log(tracing::Level::INFO, "feeder: stored master unusable for orientation checks - asking the site for fresh ones".into());
            }
            return;
        }
        self.failures = 0;
        let best = variants.iter().filter(|v| v.width > 0 && v.height > 0).max_by_key(|v| v.bandwidth).map(|v| (v.width, v.height)).unwrap_or((0, 0));
        self.publish(ctx, master_orientation(variants.iter().map(|v| (v.width, v.height))), best);
    }

    fn publish(&self, ctx: &Ctx, orientation: Option<bool>, best: (u32, u32)) {
        let value = match orientation {
            Some(true) => 1,
            Some(false) => 0,
            None => -1,
        };
        *ctx.shared.master_best.lock() = best;
        if ctx.shared.master_orientation.swap(value, Ordering::Relaxed) != value {
            let name = ["UNKNOWN", "LANDSCAPE/PC", "PORTRAIT/MOBILE"][(value + 1) as usize];
            ctx.log(tracing::Level::INFO, format!("feeder: master playlist orientation: {name} ({}x{})", best.0, best.1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_hls_gateway_is_rewritten_to_the_edge() {
        assert_eq!(
            rewrite_media_hls_url("https://media-hls.doppiocdn.com/b-hls-12/123/123_720p.m3u8?psch=v1&pkey=x"),
            "https://b-hls-12.doppiocdn.live/hls/123/123_720p.m3u8?psch=v1&pkey=x"
        );
        for same in ["https://edge.example/b-hls-12/1.m3u8", "https://media-hls.doppiocdn.com/other/1.m3u8", "https://media-hls.doppiocdn.com/b-hls-1/"] {
            assert_eq!(rewrite_media_hls_url(same), same);
        }
    }

    #[test]
    fn segments_that_rolled_off_are_reported() {
        let seg = |seq, is_map| m3u8::Segment { uri: String::new(), seq, duration: 2.0, is_map };
        let window = [seg(0, true), seg(10, false), seg(11, false), seg(12, false)];
        assert_eq!(rolled_off("audio", -1, &window), None, "nothing before the first fetch");
        assert_eq!(rolled_off("audio", 9, &window), None, "next segment still listed");
        assert_eq!(rolled_off("audio", 11, &window), None);
        assert_eq!(rolled_off("audio", 20, &window), None, "a restarted sequence is not a loss");
        let msg = rolled_off("video", 6, &window).expect("7, 8 and 9 were missed");
        assert!(msg.contains("3 video segment(s)") && msg.contains("last=6") && msg.contains("starts at 10"), "{msg}");
        assert_eq!(rolled_off("video", 6, &[seg(0, true)]), None, "empty playlist");
    }

    #[test]
    fn advert_detection() {
        assert!(is_cpa_advert("#EXTM3U\n#EXT-X-MOUFLON-ADVERT\n"));
        assert!(is_cpa_advert("#EXTM3U\nhttps://x/cpa/v2/a.mp4\n"));
        assert!(!is_cpa_advert("#EXTM3U\n#EXTINF:2,\nseg.ts\n"));
    }
}
