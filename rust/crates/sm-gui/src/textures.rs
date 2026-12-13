//! Preview textures.
//!
//! `Thumbs` serves the grid tiles. A tile asks for its texture every frame
//! it is on screen and says where the picture should come from:
//!
//! * `Want::Frames` – the bot is recording: frames from `Control::preview`,
//!   fetched only when `preview_version` moved on;
//! * `Want::Remote` – the bot is live or private but not recording: the
//!   site's own preview image, downloaded at most once per refresh interval
//!   and kept in a disk cache, so a restart or scrolling back costs no
//!   request;
//! * `Want::Cached` – anything else: the last picture known for the bot
//!   (last frame of its last recording, or the last site preview).
//!
//! All I/O, decoding and scaling runs on the blocking pool; the UI thread
//! only uploads finished pixels, a few per frame. Textures of tiles that
//! scrolled away are freed.
//!
//! `LiveView` follows one bot with `Control::wait_preview` for the detail
//! panel and the large preview window.

use crate::bridge::Bridge;
use crate::ImageFetcher;
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};
use parking_lot::Mutex;
use sm_core::PreviewFrame;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_INFLIGHT: usize = 6;
/// Downloads are slow; they get their own budget so they never hold up
/// the frames of recording bots.
const MAX_REMOTE_INFLIGHT: usize = 4;
const MAX_UPLOADS_PER_FRAME: usize = 8;
/// A tile is refreshed at most this often, however fast frames arrive.
const TILE_MIN_INTERVAL: Duration = Duration::from_millis(400);
const EVICT_FRAMES_AFTER: Duration = Duration::from_secs(8);
/// Still pictures are cheap to keep and annoying to reload.
const EVICT_STILLS_AFTER: Duration = Duration::from_secs(90);
const MAX_TEXTURES: usize = 400;
const REMOTE_RETRY: Duration = Duration::from_secs(30);
const DISK_RETRY: Duration = Duration::from_secs(60);
/// Each recording bot's latest frame is written to the cache this often.
const SAVE_INTERVAL: Duration = Duration::from_secs(90);
const SAVES_PER_SWEEP: usize = 3;
/// Default time between downloads of one bot's site preview.
pub const DEFAULT_REMOTE_REFRESH: Duration = Duration::from_secs(45);

pub fn tex_options() -> TextureOptions {
    TextureOptions {
        magnification: egui::TextureFilter::Linear,
        minification: egui::TextureFilter::Linear,
        wrap_mode: egui::TextureWrapMode::ClampToEdge,
        mipmap_mode: None,
    }
}

/// Scale down to at most `max_w` pixels wide (0 = keep) and convert.
fn rgba_to_image(rgba: image::RgbaImage, max_w: u32) -> ColorImage {
    let rgba = if max_w > 0 && rgba.width() > max_w {
        let nh = ((rgba.height() as u64 * max_w as u64) / rgba.width() as u64).max(1) as u32;
        // Box-like average for big reductions, Catmull-Rom otherwise:
        // sharp without the shimmer of nearest/bilinear minification.
        let filter = if rgba.width() >= max_w * 2 {
            image::imageops::FilterType::Triangle
        } else {
            image::imageops::FilterType::CatmullRom
        };
        image::imageops::resize(&rgba, max_w, nh, filter)
    } else {
        rgba
    };
    let size = [rgba.width() as usize, rgba.height() as usize];
    ColorImage::from_rgba_unmultiplied(size, rgba.as_raw())
}

/// Convert a preview frame to an egui image no larger than `max_w` pixels
/// wide (0 = keep). Runs off the UI thread.
pub fn frame_to_image(frame: &PreviewFrame, max_w: u32) -> Option<ColorImage> {
    let (w, h) = (frame.width, frame.height);
    let rgba: image::RgbaImage = if w > 0 && h > 0 && frame.rgba.len() == (w as usize * h as usize * 4) {
        image::RgbaImage::from_raw(w, h, frame.rgba.to_vec())?
    } else if let Some(jpeg) = &frame.jpeg {
        image::load_from_memory(jpeg).ok()?.to_rgba8()
    } else {
        return None;
    };
    Some(rgba_to_image(rgba, max_w))
}

/// Decode an encoded image (JPEG, PNG or WebP). Runs off the UI thread.
pub fn bytes_to_image(bytes: &[u8], max_w: u32) -> Option<ColorImage> {
    let img = image::load_from_memory(bytes).ok()?;
    if img.width() == 0 || img.height() == 0 {
        return None;
    }
    Some(rgba_to_image(img.to_rgba8(), max_w))
}

/// JPEG bytes of a frame, for the disk cache.
pub fn frame_to_jpeg(frame: &PreviewFrame) -> Option<Vec<u8>> {
    if let Some(j) = &frame.jpeg {
        if !j.is_empty() {
            return Some(j.to_vec());
        }
    }
    let (w, h) = (frame.width, frame.height);
    if w == 0 || h == 0 || frame.rgba.len() != (w as usize * h as usize * 4) {
        return None;
    }
    let rgb: Vec<u8> = frame.rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
    let mut out = Vec::with_capacity(rgb.len() / 8);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 82)
        .encode(&rgb, w, h, image::ExtendedColorType::Rgb8)
        .ok()?;
    Some(out)
}

// ── Disk cache ──────────────────────────────────────────────────────────

/// File holding the last known picture of a bot. The name is derived from
/// the bot id and stable across runs.
pub fn cache_file(dir: &Path, bot_id: &str) -> PathBuf {
    let safe: String = bot_id
        .chars()
        .take(80)
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    // FNV-1a keeps ids that sanitize to the same text apart.
    let hash = bot_id.bytes().fold(0x811c9dc5u32, |h, b| (h ^ b as u32).wrapping_mul(0x01000193));
    dir.join(format!("{safe}-{hash:08x}.img"))
}

fn write_cache(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Unique temp name: two jobs may write the same bot at once.
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let tmp = path.with_extension(format!("tmp{}", SEQ.fetch_add(1, Ordering::Relaxed)));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

fn file_age(path: &Path) -> Option<Duration> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.elapsed().unwrap_or(Duration::ZERO))
}

fn read_cache(path: Option<&PathBuf>, max_w: u32) -> Option<ColorImage> {
    bytes_to_image(&std::fs::read(path?).ok()?, max_w)
}

// ── Thumbnails ──────────────────────────────────────────────────────────

/// Where a tile's picture should come from.
pub enum Want<'a> {
    /// Recording: `Control::preview` at this `preview_version`.
    Frames(u64),
    /// Live but not recording: the site's preview image at this URL.
    Remote(&'a str),
    /// Offline: whatever was last cached for the bot.
    Cached,
}

/// What the uploaded texture shows.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Key {
    None,
    Frame(u64),
    /// Site preview; the time it was downloaded.
    Remote(Instant),
    Disk,
}

struct Entry {
    tex: Option<TextureHandle>,
    key: Key,
    /// Pixel width the uploaded image was scaled for.
    scaled_for: u32,
    inflight: bool,
    last_used: Instant,
    next_try: Instant,
}

struct Done {
    id: String,
    /// `None` keeps the entry's key (nothing new was loaded).
    key: Option<Key>,
    scaled_for: u32,
    image: Option<ColorImage>,
    retry_in: Duration,
    remote: bool,
}

pub struct Thumbs {
    entries: HashMap<String, Entry>,
    tx: mpsc::Sender<Done>,
    rx: mpsc::Receiver<Done>,
    inflight: usize,
    inflight_remote: usize,
    last_evict: Instant,
    fetcher: Arc<dyn ImageFetcher>,
    cache_dir: Option<PathBuf>,
    refresh: Duration,
    /// When each recording bot's frame was last written to the cache.
    saved_at: HashMap<String, Instant>,
}

pub struct Thumb {
    pub id: egui::TextureId,
    pub size: egui::Vec2,
}

impl Thumbs {
    /// `cache_dir = None` disables the disk cache (nothing is written).
    pub fn new(fetcher: Arc<dyn ImageFetcher>, cache_dir: Option<PathBuf>, refresh: Duration) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            entries: HashMap::new(),
            tx,
            rx,
            inflight: 0,
            inflight_remote: 0,
            last_evict: Instant::now(),
            fetcher,
            cache_dir,
            refresh: refresh.max(Duration::from_secs(1)),
            saved_at: HashMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.entries.values().filter(|e| e.tex.is_some()).count()
    }

    /// Number of textures showing (recording frames, site previews, cached pictures).
    pub fn kinds(&self) -> (usize, usize, usize) {
        let mut k = (0, 0, 0);
        for e in self.entries.values().filter(|e| e.tex.is_some()) {
            match e.key {
                Key::Frame(_) => k.0 += 1,
                Key::Remote(_) => k.1 += 1,
                Key::Disk => k.2 += 1,
                Key::None => {}
            }
        }
        k
    }

    /// "frame", "remote" or "disk" for a bot that has a texture.
    pub fn kind_of(&self, bot_id: &str) -> Option<&'static str> {
        let e = self.entries.get(bot_id).filter(|e| e.tex.is_some())?;
        Some(match e.key {
            Key::Frame(_) => "frame",
            Key::Remote(_) => "remote",
            Key::Disk => "disk",
            Key::None => "none",
        })
    }

    pub fn cache_path(&self, bot_id: &str) -> Option<PathBuf> {
        self.cache_dir.as_ref().map(|d| cache_file(d, bot_id))
    }

    /// Refresh interval of one bot: spread over +0..33 % so tiles that
    /// appeared together do not all come due in the same second.
    fn refresh_for(&self, bot_id: &str) -> Duration {
        let h = bot_id.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32)) % 1000;
        self.refresh + self.refresh.mul_f32(h as f32 / 3000.0)
    }

    /// Upload finished conversions and drop unused textures. Call once per
    /// frame before drawing.
    pub fn pump(&mut self, ctx: &egui::Context) {
        let mut uploads = 0;
        let now = Instant::now();
        while uploads < MAX_UPLOADS_PER_FRAME {
            let Ok(done) = self.rx.try_recv() else { break };
            if done.remote {
                self.inflight_remote = self.inflight_remote.saturating_sub(1);
            } else {
                self.inflight = self.inflight.saturating_sub(1);
            }
            let Some(e) = self.entries.get_mut(&done.id) else { continue };
            e.inflight = false;
            e.next_try = now + done.retry_in;
            if let Some(img) = done.image {
                match &mut e.tex {
                    Some(t) => t.set(img, tex_options()),
                    None => e.tex = Some(ctx.load_texture(format!("thumb:{}", done.id), img, tex_options())),
                }
                if let Some(k) = done.key {
                    e.key = k;
                }
                e.scaled_for = done.scaled_for;
                uploads += 1;
            }
        }
        if uploads == MAX_UPLOADS_PER_FRAME {
            ctx.request_repaint();
        }
        if self.last_evict.elapsed() > Duration::from_secs(2) {
            self.last_evict = now;
            self.entries.retain(|_, e| {
                let ttl = if matches!(e.key, Key::Frame(_)) { EVICT_FRAMES_AFTER } else { EVICT_STILLS_AFTER };
                e.inflight || e.last_used.elapsed() < ttl
            });
            if self.entries.len() > MAX_TEXTURES {
                let mut used: Vec<Instant> = self.entries.values().map(|e| e.last_used).collect();
                used.sort_unstable_by(|a, b| b.cmp(a));
                let cutoff = used[MAX_TEXTURES - 1];
                self.entries.retain(|_, e| e.inflight || e.last_used >= cutoff);
            }
        }
    }

    /// Texture for a visible tile, starting a background load when the
    /// wanted picture is newer than the one shown. `want_px` is the tile
    /// width in physical pixels.
    pub fn get(&mut self, bridge: &Arc<Bridge>, bot_id: &str, want: Want<'_>, want_px: u32) -> Option<Thumb> {
        let now = Instant::now();
        if !self.entries.contains_key(bot_id) {
            self.entries.insert(
                bot_id.to_owned(),
                Entry { tex: None, key: Key::None, scaled_for: 0, inflight: false, last_used: now, next_try: now },
            );
        }
        let refresh = self.refresh_for(bot_id);
        let e = self.entries.get_mut(bot_id)?;
        e.last_used = now;

        // Round up so dragging the size slider does not reload every pixel.
        let want_px = want_px.div_ceil(96) * 96;
        let grow = want_px > e.scaled_for;
        let stale = match &want {
            Want::Frames(v) => *v != 0 && (e.key != Key::Frame(*v) || grow),
            Want::Remote(_) => match e.key {
                Key::Remote(at) => grow || now.saturating_duration_since(at) >= refresh,
                _ => true,
            },
            Want::Cached => e.tex.is_none() || grow,
        };
        let remote = matches!(want, Want::Remote(_));
        let room = if remote { self.inflight_remote < MAX_REMOTE_INFLIGHT } else { self.inflight < MAX_INFLIGHT };
        let thumb = e.tex.as_ref().map(|t| Thumb { id: t.id(), size: t.size_vec2() });
        if !stale || e.inflight {
            return thumb;
        }
        if now < e.next_try || !room {
            // Could not start now (throttle or queue full): come back soon.
            bridge.ctx.request_repaint_after(Duration::from_millis(200));
            return thumb;
        }

        e.inflight = true;
        if remote {
            self.inflight_remote += 1;
        } else {
            self.inflight += 1;
        }
        let has_tex = e.tex.is_some();
        let tx = self.tx.clone();
        let bridge = Arc::clone(bridge);
        let id = bot_id.to_owned();
        let path = self.cache_dir.as_ref().map(|d| cache_file(d, bot_id));
        let ctx = bridge.ctx.clone();
        let finish = move |done: Done| {
            let _ = tx.send(done);
            ctx.request_repaint();
        };
        match want {
            Want::Frames(version) => {
                let since = match e.key {
                    Key::Frame(v) if !grow => v,
                    _ => 0,
                };
                bridge.clone().rt.spawn_blocking(move || {
                    let retry_in = TILE_MIN_INTERVAL;
                    let done = match bridge.ctl.preview(&id, since) {
                        Some(f) => {
                            let image = frame_to_image(&f, want_px);
                            let key = image.is_some().then_some(Key::Frame(f.version.max(version)));
                            Done { id, key, scaled_for: want_px, image, retry_in, remote: false }
                        }
                        // No frame yet: show the last known picture meanwhile.
                        None if !has_tex => {
                            let image = read_cache(path.as_ref(), want_px);
                            Done { id, key: Some(Key::Disk), scaled_for: want_px, image, retry_in, remote: false }
                        }
                        None => Done { id, key: None, scaled_for: want_px, image: None, retry_in, remote: false },
                    };
                    finish(done);
                });
            }
            Want::Remote(url) => {
                let url = crate::fetch::normalize_url(url);
                let fetcher = Arc::clone(&self.fetcher);
                bridge.rt.spawn_blocking(move || {
                    let done = |key, image, retry_in| Done { id: id.clone(), key, scaled_for: want_px, image, retry_in, remote: true };
                    // A recent download (this run or an earlier one) is reused.
                    if let Some(age) = path.as_deref().and_then(file_age).filter(|a| *a < refresh) {
                        if let Some(img) = read_cache(path.as_ref(), want_px) {
                            let at = Instant::now().checked_sub(age).unwrap_or_else(Instant::now);
                            return finish(done(Some(Key::Remote(at)), Some(img), Duration::ZERO));
                        }
                    }
                    let fetched = url.and_then(|u| fetcher.fetch(&u).ok());
                    if let Some(bytes) = fetched {
                        // Only pictures are cached, never an error page.
                        if let Some(img) = bytes_to_image(&bytes, want_px) {
                            if let Some(p) = &path {
                                let _ = write_cache(p, &bytes);
                            }
                            return finish(done(Some(Key::Remote(Instant::now())), Some(img), Duration::ZERO));
                        }
                    }
                    // Download failed: fall back to an older picture and retry later.
                    let image = if has_tex { None } else { read_cache(path.as_ref(), want_px) };
                    let key = image.is_some().then_some(Key::Disk);
                    finish(done(key, image, REMOTE_RETRY));
                });
            }
            Want::Cached => {
                bridge.rt.spawn_blocking(move || {
                    let image = read_cache(path.as_ref(), want_px);
                    let retry_in = if image.is_some() { Duration::ZERO } else { DISK_RETRY };
                    finish(Done { id, key: Some(Key::Disk), scaled_for: want_px, image, retry_in, remote: false });
                });
            }
        }
        thumb
    }

    /// Write a bot's newest frame to the disk cache (off-thread), so it can
    /// be shown after the recording ended and after a restart.
    pub fn save_frame(&mut self, bridge: &Arc<Bridge>, bot_id: &str) {
        let Some(path) = self.cache_path(bot_id) else { return };
        self.saved_at.insert(bot_id.to_owned(), Instant::now());
        let bridge = Arc::clone(bridge);
        let id = bot_id.to_owned();
        bridge.clone().rt.spawn_blocking(move || {
            if let Some(jpeg) = bridge.ctl.preview(&id, 0).as_ref().and_then(frame_to_jpeg) {
                let _ = write_cache(&path, &jpeg);
            }
        });
    }

    /// Called about once a second with the ids of the recording bots:
    /// saves a few frames per call so every recording bot is written to the
    /// cache about every `SAVE_INTERVAL`, visible or not.
    pub fn sweep<'a>(&mut self, bridge: &Arc<Bridge>, recording: impl Iterator<Item = &'a str>) {
        if self.cache_dir.is_none() {
            return;
        }
        let mut due = Vec::new();
        let mut count = 0usize;
        for id in recording {
            count += 1;
            if due.len() < SAVES_PER_SWEEP && self.saved_at.get(id).is_none_or(|t| t.elapsed() >= SAVE_INTERVAL) {
                due.push(id.to_owned());
            }
        }
        for id in due {
            self.save_frame(bridge, &id);
        }
        if self.saved_at.len() > count * 2 + 64 {
            self.saved_at.retain(|_, t| t.elapsed() < SAVE_INTERVAL);
        }
    }

    /// Drop every texture (incognito). The disk cache is kept.
    pub fn clear(&mut self) {
        // Results of loads still in flight find no entry and are dropped.
        self.entries.clear();
    }
}

/// Frames with a timestamp are shown this long after they arrived: the
/// room that evens out decoding and delivery times.
const LIVE_BUFFER_MS: i64 = 60;
/// A frame due later than this after its arrival means the clock is off.
const LIVE_EARLY_MS: i64 = 300;

/// Playout clock of the live view: frames are shown by their media
/// timestamps, not at the moment they happen to arrive.
#[derive(Default)]
pub struct Playout {
    /// (wall clock, media time) of one frame, both in milliseconds.
    anchor: Option<(i64, i64)>,
}

impl Playout {
    /// When to show a frame that arrived at `arrived` (ms).
    pub fn due(&mut self, arrived: i64, pts_ms: Option<i64>) -> i64 {
        let Some(pts) = pts_ms else {
            // No timestamp (tile frames): as it comes.
            self.anchor = None;
            return arrived;
        };
        if let Some((wall, media)) = self.anchor {
            let due = wall + (pts - media);
            if due >= arrived && due <= arrived + LIVE_EARLY_MS {
                return due;
            }
        }
        // First frame, or the stream paused, jumped or ran late.
        let due = arrived + LIVE_BUFFER_MS;
        self.anchor = Some((due, pts));
        due
    }
}

struct QueuedFrame {
    img: ColorImage,
    version: u64,
    due: Instant,
}

/// Follows one bot's picture for the detail panel and the large preview
/// window. With `smooth` it holds a `Control::live_view` guard, which
/// makes the recorder deliver every frame instead of the tile preview.
pub struct LiveView {
    pub bot_id: String,
    pub smooth: bool,
    queue: Arc<Mutex<std::collections::VecDeque<QueuedFrame>>>,
    stop: Arc<AtomicBool>,
    _view: Option<sm_core::recorder::LiveViewGuard>,
    pub tex: Option<TextureHandle>,
    pub version: u64,
    pub last_frame: Option<Instant>,
    /// Frames shown per second (smoothed).
    pub fps: f32,
    /// Smoothed frame interval and how much single intervals stray from
    /// it, in milliseconds.
    interval_ms: f32,
    pub jitter_ms: f32,
}

impl LiveView {
    pub fn start(bridge: &Arc<Bridge>, bot_id: &str, smooth: bool) -> Self {
        let queue = Arc::new(Mutex::new(std::collections::VecDeque::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (b, q, st, id) = (Arc::clone(bridge), Arc::clone(&queue), Arc::clone(&stop), bot_id.to_owned());
        bridge.rt.spawn(async move {
            let epoch = Instant::now();
            let mut playout = Playout::default();
            let mut ver = 0u64;
            while !st.load(Ordering::Relaxed) {
                let Some(frame) = b.ctl.wait_live_frame(&id, ver, 1000).await else {
                    // Implementations may return at once; do not spin.
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    continue;
                };
                if frame.version <= ver && ver != 0 {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    continue;
                }
                ver = frame.version;
                let arrived = epoch.elapsed().as_millis() as i64;
                let pts = frame.pts_ms;
                let img = tokio::task::spawn_blocking(move || frame_to_image(&frame, 0)).await.ok().flatten();
                if let Some(img) = img {
                    let due = epoch + Duration::from_millis(playout.due(arrived, pts).max(0) as u64);
                    let mut g = q.lock();
                    g.push_back(QueuedFrame { img, version: ver, due });
                    // Nobody is painting (hidden window): keep the newest.
                    while g.len() > 8 {
                        g.pop_front();
                    }
                    drop(g);
                    b.ctx.request_repaint();
                }
            }
        });
        Self {
            bot_id: bot_id.to_owned(),
            smooth,
            queue,
            stop,
            _view: smooth.then(|| bridge.ctl.live_view(bot_id)),
            tex: None,
            version: 0,
            last_frame: None,
            fps: 0.0,
            interval_ms: 0.0,
            jitter_ms: 0.0,
        }
    }

    /// Upload the frame whose time has come, if any. UI thread.
    pub fn pump(&mut self, ctx: &egui::Context) {
        let now = Instant::now();
        let mut shown = None;
        {
            let mut q = self.queue.lock();
            while let Some(front) = q.front() {
                if front.due > now {
                    ctx.request_repaint_after(front.due - now);
                    break;
                }
                shown = q.pop_front();
            }
        }
        let Some(QueuedFrame { img, version, .. }) = shown else { return };
        match &mut self.tex {
            Some(t) => t.set(img, tex_options()),
            None => self.tex = Some(ctx.load_texture(format!("live:{}", self.bot_id), img, tex_options())),
        }
        if let Some(prev) = self.last_frame {
            let dt = (now - prev).as_secs_f32().max(0.001);
            self.fps = if self.fps == 0.0 { 1.0 / dt } else { self.fps * 0.85 + (1.0 / dt) * 0.15 };
            let ms = dt * 1000.0;
            if self.interval_ms == 0.0 {
                self.interval_ms = ms;
            } else {
                self.jitter_ms = self.jitter_ms * 0.9 + (ms - self.interval_ms).abs() * 0.1;
                self.interval_ms = self.interval_ms * 0.9 + ms * 0.1;
            }
        }
        self.last_frame = Some(now);
        self.version = version;
    }
}

impl Drop for LiveView {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Largest rect with the image's aspect that fits inside `outer`.
pub fn fit_rect(outer: egui::Rect, img: egui::Vec2) -> egui::Rect {
    if img.x <= 0.0 || img.y <= 0.0 {
        return outer;
    }
    let scale = (outer.width() / img.x).min(outer.height() / img.y);
    egui::Rect::from_center_size(outer.center(), img * scale)
}

/// UV rect that center-crops the image to cover `outer`'s aspect.
pub fn cover_uv(outer: egui::Rect, img: egui::Vec2) -> egui::Rect {
    let full = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0));
    if img.x <= 0.0 || img.y <= 0.0 || outer.height() <= 0.0 {
        return full;
    }
    let ra = outer.width() / outer.height();
    let ia = img.x / img.y;
    if ia > ra {
        let w = ra / ia;
        egui::Rect::from_min_max(egui::pos2(0.5 - w / 2.0, 0.0), egui::pos2(0.5 + w / 2.0, 1.0))
    } else {
        let h = ia / ra;
        egui::Rect::from_min_max(egui::pos2(0.0, 0.5 - h / 2.0), egui::pos2(1.0, 0.5 + h / 2.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(w: u32, h: u32) -> PreviewFrame {
        let rgba: Vec<u8> = (0..w * h).flat_map(|i| [(i % 251) as u8, (i % 13) as u8, 7, 255]).collect();
        PreviewFrame { rgba: rgba.into(), width: w, height: h, version: 3, jpeg: None, pts_ms: None }
    }

    #[test]
    fn rgba_frames_pass_through_and_downscale_keeps_aspect() {
        let f = frame(480, 270);
        let img = frame_to_image(&f, 0).unwrap();
        assert_eq!(img.size, [480, 270]);
        assert_eq!(img.pixels[1].to_array(), [1, 1, 7, 255]);
        assert_eq!(frame_to_image(&f, 1000).unwrap().size, [480, 270], "never upscaled on the CPU");
        assert_eq!(frame_to_image(&f, 240).unwrap().size, [240, 135]);
        assert_eq!(frame_to_image(&frame(270, 480), 96).unwrap().size, [96, 170], "portrait");
    }

    #[test]
    fn jpeg_only_frames_are_decoded_and_bad_frames_rejected() {
        let src = image::RgbImage::from_fn(64, 36, |x, y| image::Rgb([(x * 4) as u8, (y * 7) as u8, 90]));
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgb8(src).write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg).unwrap();
        let f = PreviewFrame { rgba: bytes::Bytes::new(), width: 0, height: 0, version: 1, jpeg: Some(jpeg.clone().into()), pts_ms: None };
        assert_eq!(frame_to_image(&f, 0).unwrap().size, [64, 36]);
        assert_eq!(frame_to_jpeg(&f).unwrap(), jpeg, "an existing JPEG is cached as is");

        // Declared size does not match the buffer and there is no JPEG.
        let bad = PreviewFrame { rgba: vec![0u8; 10].into(), width: 100, height: 100, version: 1, jpeg: None, pts_ms: None };
        assert!(frame_to_image(&bad, 0).is_none());
        assert!(frame_to_jpeg(&bad).is_none());
        let garbage = PreviewFrame { rgba: bytes::Bytes::new(), width: 0, height: 0, version: 1, jpeg: Some(vec![1u8, 2, 3].into()), pts_ms: None };

        // The live view shows frames by their timestamps.
        let mut p = Playout::default();
        assert_eq!(p.due(1000, Some(5000)), 1000 + LIVE_BUFFER_MS);
        // Arrived 20 ms late and 15 ms early: still on the media clock.
        assert_eq!(p.due(1053, Some(5033)), 1000 + LIVE_BUFFER_MS + 33);
        assert_eq!(p.due(1051, Some(5066)), 1000 + LIVE_BUFFER_MS + 66);
        // Too late for its slot: the clock starts again from this frame.
        assert_eq!(p.due(1400, Some(5100)), 1400 + LIVE_BUFFER_MS);
        // Tile frames have no timestamp and are shown as they come.
        assert_eq!(p.due(2000, None), 2000);
        assert!(frame_to_image(&garbage, 0).is_none());
    }

    #[test]
    fn encoded_images_decode_and_frames_round_trip_through_the_cache_format() {
        let f = frame(160, 90);
        let jpeg = frame_to_jpeg(&f).unwrap();
        assert_eq!(bytes_to_image(&jpeg, 0).unwrap().size, [160, 90]);
        assert_eq!(bytes_to_image(&jpeg, 96).unwrap().size, [96, 54]);

        let mut png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(30, 50, image::Rgba([9, 8, 7, 255])))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let img = bytes_to_image(&png, 0).unwrap();
        assert_eq!((img.size, img.pixels[0].to_array()), ([30, 50], [9, 8, 7, 255]));

        assert!(bytes_to_image(b"<html>403 Forbidden</html>", 0).is_none(), "an error page is not a picture");
        assert!(bytes_to_image(&[], 0).is_none());
    }

    #[test]
    fn cache_files_are_safe_distinct_and_atomic() {
        let dir = std::env::temp_dir().join(format!("sm-gui-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let a = cache_file(&dir, "..\\..\\evil/../name:SC");
        let name = a.file_name().unwrap().to_str().unwrap().to_owned();
        assert_eq!(a.parent(), Some(dir.as_path()), "ids cannot escape the cache directory");
        assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)), "{name}");
        assert_ne!(cache_file(&dir, "a/b"), cache_file(&dir, "a_b"), "ids that sanitize alike stay apart");
        assert_eq!(cache_file(&dir, "user [SC]"), cache_file(&dir, "user [SC]"), "stable");

        assert!(file_age(&a).is_none());
        assert!(read_cache(Some(&a), 0).is_none());
        write_cache(&a, &frame_to_jpeg(&frame(32, 18)).unwrap()).unwrap();
        write_cache(&a, &frame_to_jpeg(&frame(64, 36)).unwrap()).unwrap();
        assert_eq!(read_cache(Some(&a), 0).unwrap().size, [64, 36], "overwritten");
        assert!(file_age(&a).unwrap() < Duration::from_secs(30));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temp files left behind");
        assert!(read_cache(None, 0).is_none(), "no cache directory");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fit_and_cover_geometry() {
        let outer = egui::Rect::from_min_size(egui::pos2(10.0, 10.0), egui::vec2(160.0, 90.0));
        assert_eq!(fit_rect(outer, egui::vec2(320.0, 180.0)), outer, "same aspect fills");
        let p = fit_rect(outer, egui::vec2(90.0, 160.0));
        assert!((p.height() - 90.0).abs() < 0.01 && p.width() < 60.0 && (p.center() - outer.center()).length() < 0.01);
        let uv = cover_uv(outer, egui::vec2(90.0, 160.0));
        assert_eq!((uv.left(), uv.right()), (0.0, 1.0));
        assert!(uv.top() > 0.3 && uv.bottom() < 0.7, "portrait image is cropped vertically: {uv:?}");
        assert_eq!(fit_rect(outer, egui::vec2(0.0, 0.0)), outer, "degenerate sizes do not divide by zero");
    }
}
