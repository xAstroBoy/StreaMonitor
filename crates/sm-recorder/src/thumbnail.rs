//! Contact sheet ("thumbnail") generator.
//!
//! Frames are taken evenly across the video, but a black, flat or
//! duplicate frame is replaced by a nearby one. sm-decode decodes every
//! frame in-process and scales it straight to its tile size
//! with Lanczos (one resampling step, no blur); the sheet is composed
//! here: header with file name, duration, resolution, codecs and size, and
//! a timestamp on every tile.
//!
//! Blocking API (plain threads), so tools without a Tokio runtime can call
//! it directly.

use crate::session::MediaInfo;
use ab_glyph::{Font, FontVec, PxScale, ScaleFont};
use anyhow::{bail, Context};
use image::{Rgb, RgbImage};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SheetFormat {
    /// High-quality JPEG (default).
    #[default]
    Jpeg,
    /// Lossless WebP (the pure-Rust encoder has no lossy mode).
    Webp,
    Png,
}

impl SheetFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Png => "png",
        }
    }
    /// Format for an output path, by extension.
    pub fn from_path(path: &Path) -> Self {
        match path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()).as_deref() {
            Some("webp") => Self::Webp,
            Some("png") => Self::Png,
            _ => Self::Jpeg,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SheetOptions {
    /// Total image width in pixels.
    pub width: u32,
    pub columns: u32,
    pub rows: u32,
    /// Gap between tiles; 0 = automatic (scales with the width).
    pub spacing: u32,
    /// Skip the first seconds (at most 5 % of the video).
    pub skip_start_sec: f64,
    pub format: SheetFormat,
    /// 1..=100, JPEG only.
    pub jpeg_quality: u8,
    pub header: bool,
    pub timestamps: bool,
    /// Parallel frame grabs (one decoder thread each); 0 = automatic (the
    /// CPUs, fewer for very large pictures).
    pub jobs: usize,
}

impl Default for SheetOptions {
    fn default() -> Self {
        Self { width: 1280, columns: 4, rows: 4, spacing: 0, skip_start_sec: 5.0, format: SheetFormat::Jpeg, jpeg_quality: 92, header: true, timestamps: true, jobs: 0 }
    }
}

impl SheetOptions {
    /// Layout from `AppConfig::thumbnail_*`.
    pub fn from_config(cfg: &sm_core::config::AppConfig) -> Self {
        Self { width: cfg.thumbnail_width, columns: cfg.thumbnail_columns, rows: cfg.thumbnail_rows, ..Self::default() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SheetInfo {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub tiles: usize,
    /// Timestamp (seconds) of every tile, in reading order.
    pub times: Vec<f64>,
    /// Tiles for which a replacement frame was used.
    pub replaced: usize,
}

// ── Frame picking (pure) ────────────────────────────────────────────

/// One time slot of the video: the tile shows a frame from inside it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Slot {
    pub start: f64,
    pub len: f64,
}

impl Slot {
    pub fn center(&self) -> f64 {
        self.start + self.len / 2.0
    }
    /// Times to try, best first: the centre, then points on either side.
    /// All stay inside the slot, so tiles keep their chronological order.
    pub fn candidates(&self) -> Vec<f64> {
        [0.0, 0.22, -0.22, 0.4, -0.4].iter().map(|f| self.center() + f * self.len).collect()
    }
}

/// Split the video into `n` equal slots after the skipped start.
pub fn slots(duration: f64, n: usize, skip_start: f64) -> Vec<Slot> {
    if n == 0 || duration <= 0.0 {
        return Vec::new();
    }
    let skip = skip_start.max(0.0).min(duration * 0.05);
    // stay clear of the very end: the last frames are often unreadable
    let end = (duration - (duration * 0.01).min(1.0)).max(skip);
    let len = (end - skip) / n as f64;
    (0..n).map(|i| Slot { start: skip + i as f64 * len, len }).collect()
}

/// Brightness statistics and an 8x8 luma signature of a frame.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameStats {
    pub mean: f32,
    pub stddev: f32,
    pub signature: [u8; 64],
}

impl FrameStats {
    pub fn from_rgb(rgb: &[u8], width: u32, height: u32) -> Self {
        let (w, h) = (width as usize, height as usize);
        let mut sum = 0f64;
        let mut sum_sq = 0f64;
        let mut cells = [0u64; 64];
        let mut counts = [0u64; 64];
        let pixels = (w * h).min(rgb.len() / 3);
        for i in 0..pixels {
            let p = &rgb[i * 3..i * 3 + 3];
            // integer BT.601 luma
            let y = (p[0] as u32 * 77 + p[1] as u32 * 150 + p[2] as u32 * 29) >> 8;
            sum += y as f64;
            sum_sq += (y * y) as f64;
            let cell = (i / w) * 8 / h.max(1) * 8 + (i % w) * 8 / w.max(1);
            cells[cell.min(63)] += y as u64;
            counts[cell.min(63)] += 1;
        }
        let n = pixels.max(1) as f64;
        let mean = sum / n;
        let mut signature = [0u8; 64];
        for i in 0..64 {
            signature[i] = (cells[i] / counts[i].max(1)) as u8;
        }
        Self { mean: mean as f32, stddev: (sum_sq / n - mean * mean).max(0.0).sqrt() as f32, signature }
    }

    /// Not black, not blown out, not a flat colour.
    pub fn usable(&self) -> bool {
        self.mean >= 16.0 && self.mean <= 245.0 && self.stddev >= 8.0
    }

    /// Mean absolute difference of the signatures (0 = same picture).
    pub fn distance(&self, other: &Self) -> f32 {
        self.signature.iter().zip(&other.signature).map(|(a, b)| (*a as i32 - *b as i32).unsigned_abs()).sum::<u32>() as f32 / 64.0
    }

    pub fn duplicate_of(&self, other: &Self) -> bool {
        self.distance(other) < 3.0
    }
}

/// Is `frame` good enough to stop looking at further candidates?
pub fn acceptable(frame: &FrameStats, previous: Option<&FrameStats>) -> bool {
    frame.usable() && !previous.is_some_and(|p| frame.duplicate_of(p))
}

/// Choose among the candidates of one slot: the first acceptable one,
/// otherwise the least bad (a usable duplicate beats a black frame, and
/// more detail beats less).
pub fn pick_frame(candidates: &[FrameStats], previous: Option<&FrameStats>) -> usize {
    if let Some(i) = candidates.iter().position(|c| acceptable(c, previous)) {
        return i;
    }
    let score = |c: &FrameStats| {
        let novelty = previous.map(|p| c.distance(p).min(40.0)).unwrap_or(40.0);
        (if c.usable() { 1000.0 } else { 0.0 }) + c.stddev + novelty
    };
    let mut best = 0;
    for i in 1..candidates.len() {
        if score(&candidates[i]) > score(&candidates[best]) {
            best = i;
        }
    }
    best
}

// ── Layout (pure) ───────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    pub tile_w: u32,
    pub tile_h: u32,
    pub spacing: u32,
    pub header_h: u32,
    pub font_px: u32,
}

impl Layout {
    pub fn tile_origin(&self, index: u32, columns: u32) -> (u32, u32) {
        let (col, row) = (index % columns, index / columns);
        (self.spacing + col * (self.tile_w + self.spacing), self.header_h + self.spacing + row * (self.tile_h + self.spacing))
    }
}

/// Compute the sheet geometry for a video of `video_w` x `video_h`
/// (display size). Tiles keep the aspect ratio and get even dimensions.
pub fn layout(opts: &SheetOptions, video_w: u32, video_h: u32) -> Layout {
    let columns = opts.columns.clamp(1, 16);
    let rows = opts.rows.clamp(1, 16);
    let width = opts.width.clamp(320, 16384);
    let spacing = if opts.spacing > 0 { opts.spacing.min(64) } else { (width / 320).clamp(2, 12) };
    let tile_w = ((width - spacing * (columns + 1)) / columns) & !1;
    let aspect = if video_w > 0 && video_h > 0 { video_h as f64 / video_w as f64 } else { 9.0 / 16.0 };
    let tile_h = ((tile_w as f64 * aspect).round() as u32).max(2) & !1;
    let font_px = (width / 64).clamp(13, 44);
    let header_h = if opts.header { font_px * 4 + font_px / 2 } else { 0 };
    // the real width follows from the even tile width
    let width = tile_w * columns + spacing * (columns + 1);
    let height = header_h + spacing + rows * (tile_h + spacing);
    Layout { width, height, tile_w, tile_h, spacing, header_h, font_px }
}

pub fn format_timestamp(seconds: f64) -> String {
    let s = seconds.max(0.0).round() as u64;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.2} {}", UNITS[unit])
    }
}

// ── Text ────────────────────────────────────────────────────────────

/// System TTF when one is found, otherwise a built-in 8x8 bitmap font.
enum Typeface {
    Ttf(FontVec),
    Bitmap,
}

impl Typeface {
    fn load() -> Self {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Some(windir) = std::env::var_os("WINDIR") {
            let fonts = Path::new(&windir).join("Fonts");
            candidates.extend(["segoeui.ttf", "arial.ttf", "tahoma.ttf", "verdana.ttf"].iter().map(|f| fonts.join(f)));
        }
        candidates.extend(
            [
                "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/TTF/DejaVuSans.ttf",
                "/usr/share/fonts/dejavu/DejaVuSans.ttf",
                "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
                "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
                "/usr/share/fonts/noto/NotoSans-Regular.ttf",
                "/System/Library/Fonts/Supplemental/Arial.ttf",
                "/Library/Fonts/Arial.ttf",
            ]
            .iter()
            .map(PathBuf::from),
        );
        for path in candidates {
            if let Ok(data) = std::fs::read(&path) {
                if let Ok(font) = FontVec::try_from_vec(data) {
                    return Self::Ttf(font);
                }
            }
        }
        Self::Bitmap
    }

    fn bitmap_scale(px: f32) -> u32 {
        ((px / 9.0).round() as u32).max(1)
    }

    fn text_width(&self, text: &str, px: f32) -> f32 {
        match self {
            Self::Ttf(font) => {
                let scaled = font.as_scaled(PxScale::from(px));
                let mut w = 0.0;
                let mut prev = None;
                for c in text.chars() {
                    let id = scaled.glyph_id(c);
                    if let Some(p) = prev {
                        w += scaled.kern(p, id);
                    }
                    w += scaled.h_advance(id);
                    prev = Some(id);
                }
                w
            }
            Self::Bitmap => (text.chars().count() as u32 * 8 * Self::bitmap_scale(px)) as f32,
        }
    }

    /// Draw `text` with its top-left corner at (x, y).
    fn draw(&self, img: &mut RgbImage, text: &str, x: f32, y: f32, px: f32, color: [u8; 3]) {
        let (iw, ih) = (img.width() as i32, img.height() as i32);
        let mut blend = |px_x: i32, px_y: i32, coverage: f32| {
            if px_x < 0 || px_y < 0 || px_x >= iw || px_y >= ih {
                return;
            }
            let a = coverage.clamp(0.0, 1.0);
            let p = img.get_pixel_mut(px_x as u32, px_y as u32);
            for i in 0..3 {
                p.0[i] = (p.0[i] as f32 * (1.0 - a) + color[i] as f32 * a).round() as u8;
            }
        };
        match self {
            Self::Ttf(font) => {
                let scaled = font.as_scaled(PxScale::from(px));
                let baseline = y + scaled.ascent();
                let mut cursor = x;
                let mut prev = None;
                for c in text.chars() {
                    let id = scaled.glyph_id(c);
                    if let Some(p) = prev {
                        cursor += scaled.kern(p, id);
                    }
                    let glyph = id.with_scale_and_position(PxScale::from(px), ab_glyph::point(cursor, baseline));
                    if let Some(outline) = font.outline_glyph(glyph) {
                        let bounds = outline.px_bounds();
                        outline.draw(|gx, gy, cov| blend(bounds.min.x as i32 + gx as i32, bounds.min.y as i32 + gy as i32, cov));
                    }
                    cursor += scaled.h_advance(id);
                    prev = Some(id);
                }
            }
            Self::Bitmap => {
                use font8x8::UnicodeFonts;
                let s = Self::bitmap_scale(px) as i32;
                let mut cursor = x as i32;
                for c in text.chars() {
                    let glyph = font8x8::BASIC_FONTS.get(c).or_else(|| font8x8::BASIC_FONTS.get('?')).unwrap_or([0; 8]);
                    for (row, bits) in glyph.iter().enumerate() {
                        for col in 0..8 {
                            if bits & (1 << col) != 0 {
                                for dy in 0..s {
                                    for dx in 0..s {
                                        blend(cursor + col * s + dx, y as i32 + row as i32 * s + dy, 1.0);
                                    }
                                }
                            }
                        }
                    }
                    cursor += 8 * s;
                }
            }
        }
    }

    fn line_height(&self, px: f32) -> f32 {
        match self {
            Self::Ttf(font) => {
                let s = font.as_scaled(PxScale::from(px));
                s.ascent() - s.descent()
            }
            Self::Bitmap => (8 * Self::bitmap_scale(px)) as f32,
        }
    }

    /// Shorten `text` in the middle until it fits `max_width`.
    fn fit(&self, text: &str, px: f32, max_width: f32) -> String {
        if self.text_width(text, px) <= max_width {
            return text.to_string();
        }
        let chars: Vec<char> = text.chars().collect();
        let mut keep = chars.len().saturating_sub(1);
        while keep > 4 {
            let head = keep * 2 / 3;
            let tail = keep - head;
            let candidate: String = chars[..head].iter().chain(['.', '.', '.'].iter()).chain(chars[chars.len() - tail..].iter()).collect();
            if self.text_width(&candidate, px) <= max_width {
                return candidate;
            }
            keep -= 1;
        }
        chars.iter().take(4).collect()
    }
}

fn fill_rect_alpha(img: &mut RgbImage, x: i32, y: i32, w: i32, h: i32, color: [u8; 3], alpha: f32) {
    for py in y.max(0)..(y + h).min(img.height() as i32) {
        for px in x.max(0)..(x + w).min(img.width() as i32) {
            let p = img.get_pixel_mut(px as u32, py as u32);
            for i in 0..3 {
                p.0[i] = (p.0[i] as f32 * (1.0 - alpha) + color[i] as f32 * alpha).round() as u8;
            }
        }
    }
}

// ── Frame extraction ────────────────────────────────────────────────

struct Frame {
    /// Timestamp of the decoded picture (what the tile label shows).
    time: f64,
    /// Index into the slot's [`Slot::candidates`].
    candidate: usize,
    rgb: Vec<u8>,
    stats: FrameStats,
}

/// A frame for candidate `candidate` of `slot`, scaled straight to the tile
/// size: the keyframe just before the candidate time when one is within 8 %
/// of the slot (one decode; tiles stay in order and distinct), otherwise
/// the exact frame. Either way `time` is the picture's real timestamp.
fn grab_frame(grabber: &mut sm_decode::FrameGrabber, slot: &Slot, candidate: usize, w: u32, h: u32) -> Option<Frame> {
    let time = *slot.candidates().get(candidate)?;
    let earliest = (time - slot.len * 0.08).max(slot.start);
    let f = grabber.grab_near_rgb(time, earliest, w, h).ok()?;
    let stats = FrameStats::from_rgb(&f.rgb, w, h);
    Some(Frame { time: f.time, candidate, rgb: f.rgb, stats })
}

/// Probe `video` in-process, in the shape the recorder uses.
pub fn media_info(video: &Path) -> anyhow::Result<MediaInfo> {
    let p = sm_decode::probe(video).map_err(|e| anyhow::anyhow!("cannot open {}: {e}", video.display()))?;
    Ok(media_info_from(&p))
}

pub fn media_info_from(p: &sm_decode::MediaProbe) -> MediaInfo {
    let v = p.video();
    let a = p.audio();
    MediaInfo {
        duration: p.duration,
        start_time: p.start_time,
        width: v.map_or(0, |v| v.width),
        height: v.map_or(0, |v| v.height),
        video_codec: v.map(|v| v.codec_name.clone()).unwrap_or_default(),
        audio_codec: a.map(|a| a.codec_name.clone()).unwrap_or_default(),
        fps: v.map_or(0.0, |v| v.fps as f32),
        has_video: v.is_some(),
        has_audio: a.is_some(),
        has_cover: p.cover().is_some(),
        rotation: v.map_or(0, |v| v.rotation),
        tags: p.tags.iter().map(|(k, v)| (k.to_uppercase(), v.clone())).collect(),
        format: p.format_name.clone(),
    }
}

fn header_lines(video: &Path, info: &MediaInfo, duration: f64) -> (String, String) {
    let name = video.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (w, h) = info.display_size();
    let mut parts = vec![format!("Duration {}", format_timestamp(duration)), format!("{w}x{h}")];
    if info.fps > 0.0 {
        parts.push(format!("{} fps", (info.fps * 100.0).round() / 100.0));
    }
    let codecs = [info.video_codec.as_str(), info.audio_codec.as_str()].iter().filter(|c| !c.is_empty()).map(|c| c.to_uppercase()).collect::<Vec<_>>().join(" / ");
    if !codecs.is_empty() {
        parts.push(codecs);
    }
    if let Ok(meta) = std::fs::metadata(video) {
        parts.push(format_size(meta.len()));
    }
    (name, parts.join("   |   "))
}

/// Build a contact sheet of `video` and write it to `output`.
///
/// `opts.format` decides the encoding; use [`SheetFormat::from_path`] to
/// follow the output extension. Reusable from any tool: everything runs
/// in-process, no external binary.
pub fn contact_sheet(video: &Path, output: &Path, opts: &SheetOptions) -> anyhow::Result<SheetInfo> {
    contact_sheet_with_cancel(video, output, opts, &|| false)
}

/// Like [`contact_sheet`], checking `cancelled` between frame grabs.
pub fn contact_sheet_with_cancel(video: &Path, output: &Path, opts: &SheetOptions, cancelled: &(dyn Fn() -> bool + Sync)) -> anyhow::Result<SheetInfo> {
    let probe = sm_decode::probe(video).map_err(|e| anyhow::anyhow!("{e}")).with_context(|| format!("probing {}", video.display()))?;
    let info = media_info_from(&probe);
    if !info.has_video {
        bail!("{} has no video track", video.display());
    }
    // A recording still being written has no duration in its header: use
    // the last timestamp in the file instead.
    let Some(duration) = probe.best_duration() else { bail!("{} has no duration (recording not finalized?)", video.display()) };
    // Fail early (unsupported codec) instead of once per tile. The workers
    // share this grabber's parsed index.
    let mut grabber = sm_decode::FrameGrabber::open(video).map_err(|e| anyhow::anyhow!("{}: {e}", video.display()))?;
    let (vw, vh) = info.display_size();
    let columns = opts.columns.clamp(1, 16);
    let rows = opts.rows.clamp(1, 16);
    let lay = layout(opts, vw, vh);
    let slots = slots(duration, (columns * rows) as usize, opts.skip_start_sec);

    // Pass 1: the centre frame of every slot, in parallel (one reader and
    // decoder per worker; 0 = as many as the CPU and memory allow).
    let jobs = if opts.jobs == 0 { 0 } else { opts.jobs.min(32) };
    let mut primary: Vec<Option<Frame>> = grabber.parallel(slots.len(), jobs, cancelled, |g, i| grab_frame(g, &slots[i], 0, lay.tile_w, lay.tile_h)).into_iter().map(Option::flatten).collect();
    if cancelled() {
        bail!("cancelled");
    }

    // Pass 2: in order, replace black / flat / duplicate frames with
    // another frame from the same slot.
    let mut chosen: Vec<Option<Frame>> = Vec::with_capacity(slots.len());
    let mut replaced = 0usize;
    for (i, slot) in slots.iter().enumerate() {
        let previous = chosen.iter().rev().flatten().next().map(|f: &Frame| f.stats.clone());
        let mut candidates: Vec<Frame> = primary[i].take().into_iter().collect();
        if !candidates.first().is_some_and(|f| acceptable(&f.stats, previous.as_ref())) {
            for candidate in 1..slot.candidates().len() {
                if cancelled() {
                    bail!("cancelled");
                }
                if let Some(f) = grab_frame(&mut grabber, slot, candidate, lay.tile_w, lay.tile_h) {
                    let good = acceptable(&f.stats, previous.as_ref());
                    candidates.push(f);
                    if good {
                        break;
                    }
                }
            }
        }
        if candidates.is_empty() {
            chosen.push(None);
            continue;
        }
        let stats: Vec<FrameStats> = candidates.iter().map(|f| f.stats.clone()).collect();
        let pick = pick_frame(&stats, previous.as_ref());
        let frame = candidates.swap_remove(pick);
        if frame.candidate != 0 {
            replaced += 1;
        }
        chosen.push(Some(frame));
    }
    let tiles = chosen.iter().flatten().count();
    if tiles == 0 {
        bail!("no frame could be decoded from {}", video.display());
    }

    // Compose.
    let face = Typeface::load();
    let mut img = RgbImage::from_pixel(lay.width, lay.height, Rgb([20, 22, 26]));
    if opts.header {
        fill_rect_alpha(&mut img, 0, 0, lay.width as i32, lay.header_h as i32, [30, 33, 39], 1.0);
        let (title, details) = header_lines(video, &info, duration);
        let pad = lay.font_px as f32 * 0.7;
        let title_px = lay.font_px as f32 * 1.45;
        let max_w = lay.width as f32 - pad * 2.0;
        face.draw(&mut img, &face.fit(&title, title_px, max_w), pad, pad * 0.8, title_px, [240, 240, 242]);
        let details_y = pad * 0.8 + face.line_height(title_px) + lay.font_px as f32 * 0.25;
        face.draw(&mut img, &face.fit(&details, lay.font_px as f32, max_w), pad, details_y, lay.font_px as f32, [160, 168, 178]);
    }
    let stamp_px = (lay.tile_h as f32 / 11.0).clamp(11.0, 30.0);
    let mut times = Vec::with_capacity(tiles);
    for (i, frame) in chosen.iter().enumerate() {
        let (x, y) = lay.tile_origin(i as u32, columns);
        let Some(frame) = frame else {
            fill_rect_alpha(&mut img, x as i32, y as i32, lay.tile_w as i32, lay.tile_h as i32, [38, 41, 48], 1.0);
            continue;
        };
        let (row_bytes, stride) = ((lay.tile_w * 3) as usize, (lay.width * 3) as usize);
        let canvas: &mut [u8] = &mut img;
        for (row, src) in frame.rgb.chunks_exact(row_bytes).take(lay.tile_h as usize).enumerate() {
            let at = (y as usize + row) * stride + x as usize * 3;
            canvas[at..at + row_bytes].copy_from_slice(src);
        }
        times.push(frame.time);
        if opts.timestamps {
            let label = format_timestamp(frame.time);
            let tw = face.text_width(&label, stamp_px);
            let th = face.line_height(stamp_px);
            let pad = stamp_px * 0.3;
            let (bw, bh) = ((tw + pad * 2.0).ceil() as i32, (th + pad).ceil() as i32);
            let bx = (x + lay.tile_w) as i32 - bw - (stamp_px * 0.35) as i32;
            let by = (y + lay.tile_h) as i32 - bh - (stamp_px * 0.35) as i32;
            fill_rect_alpha(&mut img, bx, by, bw, bh, [0, 0, 0], 0.62);
            face.draw(&mut img, &label, bx as f32 + pad, by as f32 + pad * 0.5, stamp_px, [255, 255, 255]);
        }
    }

    // Encode to a temp file first: a half-written sheet never appears.
    if let Some(dir) = output.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).ok();
    }
    let tmp = PathBuf::from(format!("{}.tmp", output.display()));
    {
        let file = std::fs::File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        match opts.format {
            // SIMD JPEG encoder (several times faster than image's).
            SheetFormat::Jpeg => {
                use std::io::Write;
                let jpeg = sm_decode::encode::jpeg_rgb(img.as_raw(), img.width(), img.height(), opts.jpeg_quality.clamp(1, 100)).map_err(|e| anyhow::anyhow!("{e}"))?;
                writer.write_all(&jpeg)?;
            }
            SheetFormat::Webp => img.write_with_encoder(image::codecs::webp::WebPEncoder::new_lossless(&mut writer))?,
            SheetFormat::Png => img.write_with_encoder(image::codecs::png::PngEncoder::new(&mut writer))?,
        }
        use std::io::Write;
        writer.flush()?;
    }
    let _ = std::fs::remove_file(output);
    std::fs::rename(&tmp, output).with_context(|| format!("writing {}", output.display()))?;
    Ok(SheetInfo { path: output.to_path_buf(), width: lay.width, height: lay.height, tiles, times, replaced })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(v: u8) -> FrameStats {
        FrameStats::from_rgb(&vec![v; 32 * 32 * 3], 32, 32)
    }

    /// Left half `a`, right half `b`.
    fn split(a: u8, b: u8) -> FrameStats {
        let mut rgb = Vec::new();
        for _ in 0..32 {
            for x in 0..32 {
                rgb.extend_from_slice(&[if x < 16 { a } else { b }; 3]);
            }
        }
        FrameStats::from_rgb(&rgb, 32, 32)
    }

    #[test]
    fn slots_are_even_and_inside_the_video() {
        let s = slots(1000.0, 16, 5.0);
        assert_eq!(s.len(), 16);
        assert!((s[0].start - 5.0).abs() < 1e-9);
        let end = s[15].start + s[15].len;
        assert!((end - 999.0).abs() < 1e-9);
        for w in s.windows(2) {
            assert!((w[1].start - (w[0].start + w[0].len)).abs() < 1e-9);
        }
        // candidates stay inside their slot, so tiles stay chronological
        for slot in &s {
            for c in slot.candidates() {
                assert!(c >= slot.start && c <= slot.start + slot.len);
            }
        }
        // a short clip: the skip is capped at 5 %
        assert!((slots(10.0, 4, 5.0)[0].start - 0.5).abs() < 1e-9);
        assert!(slots(0.0, 4, 5.0).is_empty());
        assert!(slots(10.0, 0, 5.0).is_empty());
    }

    #[test]
    fn frame_stats_classify_frames() {
        assert!(!flat(0).usable(), "black");
        assert!(!flat(255).usable(), "white");
        assert!(!flat(120).usable(), "flat grey");
        let pic = split(40, 200);
        assert!(pic.usable());
        assert!((pic.mean - 120.0).abs() < 1.5);
        assert!(pic.stddev > 70.0);
        assert!(pic.duplicate_of(&split(41, 201)));
        assert!(!pic.duplicate_of(&split(200, 40)));
        assert_eq!(pic.distance(&pic), 0.0);
    }

    #[test]
    fn picks_first_good_frame_and_skips_black_and_duplicates() {
        let good = split(40, 200);
        let other = split(200, 40);
        // black first: take the next usable one
        assert_eq!(pick_frame(&[flat(0), good.clone(), other.clone()], None), 1);
        // the first is fine: keep it
        assert_eq!(pick_frame(&[good.clone(), other.clone()], None), 0);
        // the first repeats the previous tile: take the different one
        assert_eq!(pick_frame(&[good.clone(), flat(0), other.clone()], Some(&good)), 2);
        // only duplicates and black: a usable duplicate beats black
        assert_eq!(pick_frame(&[flat(0), good.clone()], Some(&good)), 1);
        // nothing usable: the one with most detail
        assert_eq!(pick_frame(&[flat(0), split(2, 14), flat(1)], None), 1);
        assert!(acceptable(&good, Some(&other)));
        assert!(!acceptable(&good, Some(&good)));
        assert!(!acceptable(&flat(0), None));
    }

    #[test]
    fn layout_geometry() {
        let opts = SheetOptions::default();
        let l = layout(&opts, 1920, 1080);
        assert_eq!(l.tile_w % 2, 0);
        assert_eq!(l.tile_h % 2, 0);
        assert_eq!(l.width, l.tile_w * 4 + l.spacing * 5);
        assert!(l.width <= 1280 && l.width > 1270);
        assert_eq!(l.height, l.header_h + l.spacing + 4 * (l.tile_h + l.spacing));
        assert!((l.tile_h as f64 / l.tile_w as f64 - 9.0 / 16.0).abs() < 0.01);
        assert_eq!(l.tile_origin(0, 4), (l.spacing, l.header_h + l.spacing));
        assert_eq!(l.tile_origin(5, 4), (l.spacing * 2 + l.tile_w, l.header_h + l.spacing * 2 + l.tile_h));
        // portrait video keeps its shape
        let p = layout(&SheetOptions { header: false, ..opts }, 1080, 1920);
        assert!(p.tile_h > p.tile_w);
        assert_eq!(p.header_h, 0);
    }

    #[test]
    fn labels() {
        assert_eq!(format_timestamp(3725.4), "01:02:05");
        assert_eq!(format_timestamp(-1.0), "00:00:00");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.50 KB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024), "3.00 GB");
        assert_eq!(SheetFormat::from_path(Path::new("a.thumb.WEBP")), SheetFormat::Webp);
        assert_eq!(SheetFormat::from_path(Path::new("a.thumb.jpg")), SheetFormat::Jpeg);
    }

    #[test]
    fn bitmap_font_fallback_draws_and_fits() {
        let face = Typeface::Bitmap;
        let mut img = RgbImage::new(200, 40);
        face.draw(&mut img, "12:34", 2.0, 2.0, 18.0, [255, 255, 255]);
        assert!(img.pixels().any(|p| p.0 == [255, 255, 255]));
        assert_eq!(face.text_width("abcd", 18.0), 64.0);
        let fitted = face.fit("a_very_long_file_name_that_does_not_fit.mkv", 18.0, 200.0);
        assert!(face.text_width(&fitted, 18.0) <= 200.0);
        assert!(fitted.contains("...") && fitted.ends_with("mkv"));
    }
}
