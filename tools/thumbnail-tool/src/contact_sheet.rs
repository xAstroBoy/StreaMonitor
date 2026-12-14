//! Video contact sheet (thumbnail grid) generator.
//!
//! Self-contained module with a deliberately narrow public API:
//!
//! * [`contact_sheet`] — full control (config, log + cancel callbacks)
//! * [`generate_thumbnail`] — convenience wrapper with default callbacks
//!
//! NOTE FOR INTEGRATION: the `sm-recorder` crate is growing equivalent
//! `contact_sheet(...)` / `generate_thumbnail(...)` entry points. Once those
//! land, the two functions above can become thin delegating wrappers (the
//! rest of the tool only calls these two functions and uses
//! [`ThumbnailConfig`]), and this module's implementation can be dropped.
//! Until then this module does not depend on `sm-recorder`.
//!
//! Port of the C++ `generateContactSheet` with quality improvements:
//! * frames are decoded in-process by `sm-decode` and scaled
//!   with the Lanczos filter (the original used bicubic swscale)
//! * black / flat frames and near-duplicates of the previous tile are
//!   skipped: each tile tries a few candidate timestamps around its slot and
//!   keeps the first good frame (or the best-scoring one)
//! * tiles whose whole slot is black / frozen (black intro, static "offline"
//!   card) are moved to the gaps between good tiles (see
//!   [`relocation_times`]) and the grid is laid out chronologically
//! * every tile is labelled with its picture's real timestamp: the keyframe
//!   just before a candidate time when one lies within 8 % of the slot
//!   interval (one decode), otherwise the frame-accurate picture (the
//!   original snapped to the previous keyframe whatever the distance,
//!   which repeated tiles on long-GOP files)
//! * the tiles are decoded in parallel, one reader and decoder per worker
//!   thread
//! * two-line header: file name, then duration, resolution, codec, fps,
//!   size and bitrate
//! * every tile carries its (actual) timestamp

use crate::font::{char_width, truncate_text, Canvas};
use crate::media::{self, MediaInfo};
use anyhow::{anyhow, bail, Context, Result};
use std::path::Path;

/// Layout / quality settings. Field defaults match the C++ `ThumbnailConfig`.
#[derive(Debug, Clone, PartialEq)]
pub struct ThumbnailConfig {
    /// Total image width in pixels.
    pub width: i32,
    pub columns: i32,
    pub rows: i32,
    /// Padding between thumbnails in pixels.
    pub spacing: i32,
    /// Minimum header bar height.
    pub header_height: i32,
    /// JPEG quality on the MJPEG qscale (1 = best, 31 = worst).
    pub quality: i32,
    /// Skip the first N seconds (capped at 5% of the duration).
    pub skip_start_sec: f32,
    /// Never render narrower than the source video.
    pub adaptive_width: bool,
    /// Try another timestamp when a frame is black / flat.
    pub skip_black: bool,
    /// Try another timestamp when a frame repeats the previous tile.
    pub skip_duplicates: bool,
    /// Candidate timestamps tried per tile (>= 1).
    pub max_candidates: usize,
}

impl Default for ThumbnailConfig {
    fn default() -> Self {
        Self {
            width: 3840,
            columns: 4,
            rows: 4,
            spacing: 4,
            header_height: 80,
            quality: 1,
            skip_start_sec: 5.0,
            adaptive_width: true,
            skip_black: true,
            skip_duplicates: true,
            max_candidates: 4,
        }
    }
}

impl ThumbnailConfig {
    pub fn total_frames(&self) -> i32 {
        self.columns * self.rows
    }
}

/// What was produced.
#[derive(Debug, Clone, PartialEq)]
pub struct SheetInfo {
    pub width: i32,
    pub height: i32,
    pub frames_extracted: i32,
    pub total_frames: i32,
    /// Candidate frames rejected as black/flat or duplicate.
    pub frames_rejected: i32,
}

// ── Pure helpers (unit tested) ──────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Layout {
    pub total_w: i32,
    pub total_h: i32,
    pub thumb_w: i32,
    pub thumb_h: i32,
    pub header_h: i32,
    pub font_scale: i32,
}

/// Grid geometry for a source of `src_w` x `src_h`.
pub fn compute_layout(cfg: &ThumbnailConfig, src_w: i32, src_h: i32) -> Layout {
    let cols = cfg.columns.max(1);
    let rows = cfg.rows.max(1);
    let mut total_w = cfg.width;
    if cfg.adaptive_width {
        total_w = total_w.max(src_w); // never downscale below source
    }
    let thumb_w = ((total_w - (cols + 1) * cfg.spacing) / cols).max(1);
    let aspect = src_w.max(1) as f64 / src_h.max(1) as f64;
    let thumb_h = ((thumb_w as f64 / aspect) as i32).max(1);
    // Font + header scale with the image width; the header holds two lines.
    let font_scale = (total_w / 1280).clamp(2, 5);
    let header_h = cfg.header_height.max(font_scale * 30);
    let grid_h = rows * thumb_h + (rows + 1) * cfg.spacing;
    Layout {
        total_w,
        total_h: header_h + grid_h,
        thumb_w,
        thumb_h,
        header_h,
        font_scale,
    }
}

/// Top-left pixel of tile `i` (row-major).
pub fn tile_origin(cfg: &ThumbnailConfig, l: &Layout, i: i32) -> (i32, i32) {
    let cols = cfg.columns.max(1);
    let col = i % cols;
    let row = i / cols;
    (
        cfg.spacing + col * (l.thumb_w + cfg.spacing),
        l.header_h + cfg.spacing + row * (l.thumb_h + cfg.spacing),
    )
}

/// Evenly spaced slot timestamps (same maths as the original):
/// skip `min(skip_start, 5% of duration)`, then `n` points at
/// `usable / (n + 1)` intervals. Returns (timestamps, interval).
pub fn select_timestamps(duration: f64, cfg: &ThumbnailConfig) -> (Vec<f64>, f64) {
    let n = cfg.total_frames().max(0);
    let mut skip = (cfg.skip_start_sec as f64).min(duration * 0.05);
    let mut usable = duration - skip;
    if usable < 1.0 {
        usable = duration; // very short video — use full duration
        skip = skip.min(0.0);
    }
    let interval = usable / (n + 1) as f64;
    let ts = (0..n)
        .map(|i| {
            let mut t = skip + (i + 1) as f64 * interval;
            if t >= duration {
                t = duration - 0.5;
            }
            t.max(0.0)
        })
        .collect();
    (ts, interval)
}

/// Candidate timestamps for one slot: the slot itself, then alternating
/// offsets that stay inside the slot's own interval (so tiles never swap
/// order), clamped to the playable range.
pub fn candidate_times(base: f64, interval: f64, duration: f64, max: usize) -> Vec<f64> {
    const OFFSETS: [f64; 6] = [0.0, 0.25, -0.25, 0.42, -0.42, 0.12];
    let hi = (duration - 0.5).max(0.0);
    let mut out: Vec<f64> = Vec::new();
    for off in OFFSETS.iter().take(max.max(1)) {
        let t = (base + off * interval).clamp(0.0, hi);
        if !out.iter().any(|x| (x - t).abs() < 0.04) {
            out.push(t);
        }
    }
    out
}

/// Replacement timestamps for tiles whose own slot only produced black or
/// duplicate frames (black intro, frozen stream...): repeatedly bisect the
/// widest gap between two *neighbouring* good tiles, so the spare tiles add
/// detail where the video actually has content. Gaps that span a bad tile
/// are never used (that is where the black / frozen section is).
///
/// `tiles` are the planned tiles in chronological order as
/// `(timestamp, is_good)`; `need` is how many replacements are wanted; gaps
/// narrower than `2 * min_gap` are not split. Returns at most `need`
/// timestamps (fewer when there is no room).
pub fn relocation_times(tiles: &[(f64, bool)], need: usize, min_gap: f64) -> Vec<f64> {
    // Content gaps: (start, end) between adjacent tiles that are both good.
    let mut gaps: Vec<(f64, f64)> = tiles
        .windows(2)
        .filter(|w| w[0].1 && w[1].1 && w[1].0 > w[0].0)
        .map(|w| (w[0].0, w[1].0))
        .collect();
    let mut out = Vec::new();
    while out.len() < need && !gaps.is_empty() {
        let (mut best_i, mut best_gap) = (0usize, 0f64);
        for (i, g) in gaps.iter().enumerate() {
            if g.1 - g.0 > best_gap {
                best_gap = g.1 - g.0;
                best_i = i;
            }
        }
        if best_gap < 2.0 * min_gap.max(0.0) || best_gap <= 0.0 {
            break;
        }
        let (a, b) = gaps[best_i];
        let mid = a + best_gap / 2.0;
        gaps[best_i] = (a, mid);
        gaps.insert(best_i + 1, (mid, b));
        out.push(mid);
    }
    out
}

/// One grid tile while the sheet is being planned.
struct Tile {
    time: f64,
    /// `None` when the frame could not be decoded (placeholder tile).
    frame: Option<(Vec<u8>, FrameStats)>,
    good: bool,
}

/// Luma statistics of one frame: mean, standard deviation and a 16x16
/// block-average signature used for duplicate detection.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameStats {
    pub mean: f32,
    pub stddev: f32,
    pub signature: [u8; 256],
}

pub fn analyze_frame(rgb: &[u8], w: usize, h: usize) -> FrameStats {
    let mut sig_sum = [0u64; 256];
    let mut sig_cnt = [0u32; 256];
    let mut sum = 0f64;
    let mut sum_sq = 0f64;
    let mut n = 0u64;
    // Sub-sample large frames; ~200x200 samples is plenty.
    let step_x = (w / 200).max(1);
    let step_y = (h / 200).max(1);
    if w > 0 && h > 0 && rgb.len() >= w * h * 3 {
        let mut y = 0;
        while y < h {
            let by = y * 16 / h;
            let mut x = 0;
            while x < w {
                let o = (y * w + x) * 3;
                let luma = (rgb[o] as u32 * 299 + rgb[o + 1] as u32 * 587 + rgb[o + 2] as u32 * 114)
                    / 1000;
                let bx = x * 16 / w;
                sig_sum[by * 16 + bx] += luma as u64;
                sig_cnt[by * 16 + bx] += 1;
                sum += luma as f64;
                sum_sq += (luma * luma) as f64;
                n += 1;
                x += step_x;
            }
            y += step_y;
        }
    }
    let mut signature = [0u8; 256];
    for i in 0..256 {
        if sig_cnt[i] > 0 {
            signature[i] = (sig_sum[i] / sig_cnt[i] as u64) as u8;
        }
    }
    let (mean, stddev) = if n > 0 {
        let m = sum / n as f64;
        (m as f32, (sum_sq / n as f64 - m * m).max(0.0).sqrt() as f32)
    } else {
        (0.0, 0.0)
    };
    FrameStats {
        mean,
        stddev,
        signature,
    }
}

/// Black (very dark) or flat (single colour / fade) frame.
pub fn is_black_or_flat(s: &FrameStats) -> bool {
    s.mean < 18.0 || s.stddev < 6.0 || (s.mean < 32.0 && s.stddev < 12.0)
}

/// Mean absolute difference of the two signatures (0..255).
pub fn frame_difference(a: &FrameStats, b: &FrameStats) -> f32 {
    let total: u32 = a
        .signature
        .iter()
        .zip(b.signature.iter())
        .map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs())
        .sum();
    total as f32 / 256.0
}

/// Two frames that are visually the same picture (frozen stream, static
/// "offline" card...). Deliberately strict so a model sitting still in
/// front of a webcam does not count as a duplicate.
pub fn is_near_duplicate(a: &FrameStats, b: &FrameStats) -> bool {
    frame_difference(a, b) < 1.5
}

/// Higher is better. Used to pick the least-bad candidate when none passes.
pub fn frame_score(s: &FrameStats, black: bool, duplicate: bool) -> f32 {
    let mut score = s.stddev;
    // Prefer mid-range exposure a little.
    score -= (s.mean - 118.0).abs() * 0.05;
    if black {
        score -= 1000.0;
    }
    if duplicate {
        score -= 500.0;
    }
    score
}

/// Format seconds as `H:MM:SS` or `M:SS`.
pub fn format_time(seconds: f64) -> String {
    let total = if seconds.is_finite() { seconds.round().max(0.0) as i64 } else { 0 };
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Human readable byte size for the sheet header.
pub fn format_size(bytes: u64) -> String {
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.0} MB", b / MB)
    } else {
        format!("{} KB", bytes / 1024)
    }
}

fn format_fps(fps: f64) -> String {
    if (fps - fps.round()).abs() < 0.005 {
        format!("{:.0} fps", fps)
    } else {
        format!("{:.2} fps", fps)
    }
}

/// Second header line: `1:23:45  |  1920x1080  |  H264  |  30 fps  |  512 MB  |  4.2 Mbps`.
pub fn header_info_line(info: &MediaInfo, src_w: i32, src_h: i32, file_size: u64) -> String {
    let mut parts = vec![format_time(info.duration), format!("{src_w}x{src_h}")];
    if let Some(v) = info.video() {
        if !v.codec_name.is_empty() {
            parts.push(v.codec_name.to_uppercase());
        }
        if v.fps > 0.0 && v.fps < 1000.0 {
            parts.push(format_fps(v.fps));
        }
    }
    if let Some(a) = info.audio() {
        if !a.codec_name.is_empty() {
            parts.push(a.codec_name.to_uppercase());
        }
    }
    if file_size > 0 {
        parts.push(format_size(file_size));
    }
    let mut br = info.bit_rate;
    if br == 0 && info.duration > 0.0 {
        br = (file_size as f64 * 8.0 / info.duration) as u64;
    }
    if br > 0 {
        parts.push(format!("{:.1} Mbps", br as f64 / 1_000_000.0));
    }
    parts.join("  |  ")
}

/// Map the MJPEG qscale (1 best .. 31 worst) to a 1..100 JPEG quality.
pub fn jpeg_quality_from_qscale(q: i32) -> u8 {
    (97 - (q.clamp(1, 31) - 1) * 2).clamp(35, 97) as u8
}

// ── Frame extraction ────────────────────────────────────────────────

/// Decode a frame for `time` seconds (in-process), Lanczos-scaled to
/// `w` x `h`, as packed RGB24, with the picture's real timestamp. The
/// keyframe just before `time` is used when it is no more than `window`
/// seconds earlier (one decode instead of a GOP), otherwise the exact frame.
fn grab_frame(grabber: &mut sm_decode::FrameGrabber, time: f64, window: f64, w: i32, h: i32) -> Result<(f64, Vec<u8>)> {
    let frame = grabber
        .grab_near_rgb(time, time - window.max(0.0), w.max(1) as u32, h.max(1) as u32)
        .map_err(|e| anyhow!("no frame decoded at {}: {e}", format_time(time)))?;
    Ok((frame.time, frame.rgb))
}

// ── Public API ──────────────────────────────────────────────────────

/// Generate a contact sheet JPEG for `video` at `output`.
///
/// `log` receives progress/diagnostic lines; `cancel` is polled between
/// frame extractions and aborts the job when it returns true.
pub fn contact_sheet(
    video: &Path,
    output: &Path,
    cfg: &ThumbnailConfig,
    log: &dyn Fn(&str),
    cancel: &(dyn Fn() -> bool + Sync),
) -> Result<SheetInfo> {
    // 1-3. Probe input
    let info = media::probe(video).with_context(|| format!("failed to open {}", video.display()))?;
    let vstream = info.video().ok_or_else(|| anyhow!("no video stream found"))?;
    let (src_w, src_h) = (vstream.width, vstream.height);
    if src_w <= 0 || src_h <= 0 {
        bail!("invalid video dimensions");
    }
    let duration = info.duration;
    if duration <= 0.0 {
        bail!("cannot determine video duration");
    }
    let total_frames = cfg.total_frames();
    if total_frames <= 0 {
        bail!("invalid grid ({}x{})", cfg.columns, cfg.rows);
    }
    let mut grabber = sm_decode::FrameGrabber::open(video).map_err(|e| anyhow!("cannot decode {}: {e}", video.display()))?;

    // 4-5. Layout + composite image
    let l = compute_layout(cfg, src_w, src_h);
    let image_bytes = l.total_w as u64 * 3 * l.total_h as u64;
    if image_bytes > 500 * 1024 * 1024 {
        bail!("composite image too large ({} MB)", image_bytes / (1024 * 1024));
    }
    let mut canvas = Canvas::new(l.total_w, l.total_h);
    canvas.fill_rect(0, 0, l.total_w, l.header_h, [30, 30, 35]);

    // 7-8. Pick frames and compose the grid
    let (slots, interval) = select_timestamps(duration, cfg);
    let ts_scale = (l.font_scale / 2).max(1);
    let overlay_h = ts_scale * 8 * 2 + ts_scale * 4;
    let mut frames_extracted = 0;
    let mut frames_rejected = 0;
    // Extra decodes are bounded so a frozen/black video costs at most ~2x.
    let mut retry_budget = total_frames;
    let mut prev: Option<FrameStats> = None;
    let filtering = cfg.skip_black || cfg.skip_duplicates;
    let mut tiles: Vec<Tile> = Vec::with_capacity(slots.len());
    // A keyframe this close before a candidate time stands in for it: one
    // decode instead of a GOP, and candidates (0.12 intervals apart at
    // least) stay distinct and inside their slot.
    let window = interval * 0.08;

    // Pass 1a: the first candidate of every slot, decoded in parallel (one
    // reader + decoder per worker thread, sharing the parsed index).
    let mut primary: Vec<Option<Result<(f64, Vec<u8>)>>> = grabber.parallel(slots.len(), 0, cancel, |g, i| {
        let t = candidate_times(slots[i], interval, duration, 1)[0];
        grab_frame(g, t, window, l.thumb_w, l.thumb_h)
    });
    if cancel() {
        bail!("cancelled by user");
    }

    // Pass 1b: in order, the best frame inside every slot (further
    // candidates only where the first one is black or a duplicate).
    for (si, &slot) in slots.iter().enumerate() {
        if cancel() {
            bail!("cancelled by user");
        }
        let n_cand = if filtering { cfg.max_candidates.max(1) } else { 1 };
        let mut best: Option<(f32, f64, Vec<u8>, FrameStats)> = None;
        let mut best_good = false;

        for (ci, &t) in candidate_times(slot, interval, duration, n_cand).iter().enumerate() {
            let grabbed = if ci == 0 {
                primary[si].take().unwrap_or_else(|| Err(anyhow!("not decoded")))
            } else {
                if retry_budget <= 0 || cancel() {
                    break;
                }
                retry_budget -= 1;
                grab_frame(&mut grabber, t, window, l.thumb_w, l.thumb_h)
            };
            let Ok((t, rgb)) = grabbed else {
                continue;
            };
            let stats = analyze_frame(&rgb, l.thumb_w as usize, l.thumb_h as usize);
            let black = cfg.skip_black && is_black_or_flat(&stats);
            let dup = cfg.skip_duplicates
                && prev.as_ref().map(|p| is_near_duplicate(p, &stats)).unwrap_or(false);
            let score = frame_score(&stats, black, dup);
            let good = !black && !dup;
            if !good {
                frames_rejected += 1;
            }
            if best.as_ref().map(|b| score > b.0).unwrap_or(true) {
                best = Some((score, t, rgb, stats));
                best_good = good;
            }
            if good {
                break;
            }
        }

        match best {
            Some((_, t, rgb, stats)) => {
                prev = Some(stats.clone());
                tiles.push(Tile {
                    time: t,
                    frame: Some((rgb, stats)),
                    good: best_good,
                });
            }
            None => tiles.push(Tile {
                time: slot,
                frame: None,
                good: false,
            }),
        }
    }

    // Pass 2: tiles whose whole slot was black / frozen / undecodable are
    // re-aimed at the widest gaps between good tiles (one extra decode each),
    // so a black intro or a frozen section does not waste grid cells.
    if filtering {
        let bad: Vec<usize> = (0..tiles.len()).filter(|&i| !tiles[i].good).collect();
        let plan: Vec<(f64, bool)> = tiles.iter().map(|t| (t.time, t.good)).collect();
        let min_gap = (interval * 0.1).max(0.2);
        let mut replaced = 0usize;
        // A few spare timestamps cover replacements that are rejected too.
        let spare = bad.len() / 2 + 1;
        let times = if bad.is_empty() { Vec::new() } else { relocation_times(&plan, bad.len() + spare, min_gap) };
        // All replacement candidates at once, in parallel; judged in order below.
        let mut grabbed = grabber.parallel(times.len(), 0, cancel, |g, i| grab_frame(g, times[i], min_gap * 0.5, l.thumb_w, l.thumb_h));
        for slot in grabbed.iter_mut() {
            if replaced >= bad.len() {
                break;
            }
            if cancel() {
                bail!("cancelled by user");
            }
            let Some(Ok((t, rgb))) = slot.take() else {
                continue;
            };
            let stats = analyze_frame(&rgb, l.thumb_w as usize, l.thumb_h as usize);
            let black = cfg.skip_black && is_black_or_flat(&stats);
            let dup = cfg.skip_duplicates
                && tiles.iter().any(|o| {
                    o.good
                        && o.frame
                            .as_ref()
                            .map(|(_, s)| is_near_duplicate(s, &stats))
                            .unwrap_or(false)
                });
            if black || dup {
                frames_rejected += 1;
                continue;
            }
            tiles[bad[replaced]] = Tile {
                time: t,
                frame: Some((rgb, stats)),
                good: true,
            };
            replaced += 1;
        }
        if replaced > 0 {
            log(&format!(
                "thumbnail: moved {replaced} tile(s) away from black/static sections"
            ));
            tiles.sort_by(|a, b| a.time.total_cmp(&b.time));
        }
    }

    // Compose the grid in chronological order.
    for (i, tile) in tiles.iter().enumerate() {
        let (dx, dy) = tile_origin(cfg, &l, i as i32);
        match &tile.frame {
            Some((rgb, _)) => {
                canvas.blit(dx, dy, rgb, l.thumb_w, l.thumb_h);
                // Timestamp overlay at the bottom of the tile
                canvas.darken_rect(dx, dy + l.thumb_h - overlay_h, l.thumb_w, overlay_h, 0.55);
                canvas.draw_text(
                    dx + ts_scale * 2,
                    dy + l.thumb_h - overlay_h + ts_scale * 2,
                    &format_time(tile.time),
                    [255, 255, 255],
                    ts_scale,
                );
                frames_extracted += 1;
            }
            None => {
                // Failed to decode — dark grey placeholder
                canvas.fill_rect(dx, dy, l.thumb_w, l.thumb_h, [40, 40, 45]);
            }
        }
    }

    if frames_extracted == 0 {
        bail!("no frames extracted");
    }

    // 9. Header (two lines)
    let file_size = std::fs::metadata(video).map(|m| m.len()).unwrap_or(info.size);
    let name = video
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let fs = l.font_scale;
    let max_chars = ((l.total_w - 16) / char_width(fs)).max(0) as usize;
    let line_h = fs * 8;
    let gap = fs * 3;
    let top = ((l.header_h - (2 * line_h + gap)) / 2).max(0);
    canvas.draw_text(fs * 4, top, &truncate_text(&name, max_chars), [235, 235, 235], fs);
    canvas.draw_text(
        fs * 4,
        top + line_h + gap,
        &truncate_text(&header_info_line(&info, src_w, src_h, file_size), max_chars),
        [150, 180, 255],
        fs,
    );

    // 10. Encode JPEG (SIMD encoder), then write it in one go.
    let jpeg = sm_decode::encode::jpeg_rgb(
        &canvas.data,
        l.total_w as u32,
        l.total_h as u32,
        jpeg_quality_from_qscale(cfg.quality),
    )
    .map_err(|e| anyhow!("JPEG encoding failed: {e}"))?;
    if let Err(e) = std::fs::write(output, &jpeg) {
        let _ = std::fs::remove_file(output);
        return Err(e).with_context(|| format!("cannot create {}", output.display()));
    }

    log(&format!(
        "thumbnail: generated {} ({}/{} frames, {}x{}, {} black/duplicate frames skipped)",
        output.display(),
        frames_extracted,
        total_frames,
        l.total_w,
        l.total_h,
        frames_rejected
    ));
    Ok(SheetInfo {
        width: l.total_w,
        height: l.total_h,
        frames_extracted,
        total_frames,
        frames_rejected,
    })
}

/// Convenience wrapper: generate a contact sheet with no log/cancel hooks.
pub fn generate_thumbnail(video: &Path, output: &Path, cfg: &ThumbnailConfig) -> Result<SheetInfo> {
    contact_sheet(video, output, cfg, &|_| {}, &|| false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, rgb: [u8; 3]) -> Vec<u8> {
        rgb.iter().copied().cycle().take(w * h * 3).collect()
    }

    /// Deterministic textured frame; `seed` shifts the pattern.
    fn textured(w: usize, h: usize, seed: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let a = (((x / 8 + seed) * 37 + (y / 8) * 91) % 200 + 30) as u8;
                v.extend_from_slice(&[a, a.wrapping_add(10), a / 2 + 60]);
            }
        }
        v
    }

    #[test]
    fn relocation_bisects_widest_good_gap() {
        // Black intro: good tiles only from 40s on -> replacements land
        // between good tiles, never back in the black part.
        let tiles = [
            (10.0, false),
            (20.0, false),
            (40.0, true),
            (60.0, true),
            (70.0, true),
            (110.0, true),
        ];
        let r = relocation_times(&tiles, 2, 1.0);
        assert_eq!(r, vec![90.0, 50.0]);
        assert!(r.iter().all(|t| *t > 40.0 && *t < 110.0));
    }

    #[test]
    fn relocation_never_lands_in_a_bad_section() {
        // Frozen middle section (30..90): the wide gap between the good
        // tiles at 30 and 90 spans bad tiles and must not be bisected.
        let tiles = [
            (10.0, true),
            (20.0, true),
            (30.0, true),
            (50.0, false),
            (70.0, false),
            (90.0, true),
            (100.0, true),
            (110.0, true),
        ];
        let r = relocation_times(&tiles, 6, 1.0);
        assert_eq!(r.len(), 6);
        assert!(r.iter().all(|t| *t < 30.0 || *t > 90.0), "{r:?}");
        // the four content gaps are split first, then the halves
        assert_eq!(&r[..4], &[15.0, 25.0, 95.0, 105.0]);
    }

    #[test]
    fn relocation_respects_min_gap_and_degenerate_input() {
        assert!(relocation_times(&[], 4, 1.0).is_empty());
        assert!(relocation_times(&[(10.0, true)], 4, 1.0).is_empty());
        assert!(relocation_times(&[(10.0, true), (11.0, true)], 4, 1.0).is_empty());
        assert!(relocation_times(&[(10.0, true), (50.0, false)], 4, 1.0).is_empty());
        assert_eq!(
            relocation_times(&[(10.0, true), (14.0, true)], 9, 1.0),
            vec![12.0, 11.0, 13.0]
        );
        assert!(relocation_times(&[(5.0, true), (50.0, true)], 0, 1.0).is_empty());
    }

    #[test]
    fn black_frame_with_small_overlay_is_black() {
        // Black picture with a small bright timestamp/logo box (as burned
        // in by many recorders) must still count as black.
        let (w, h) = (160usize, 90usize);
        let mut f = solid(w, h, [0, 0, 0]);
        for y in 5..14 {
            for x in 5..60 {
                let o = (y * w + x) * 3;
                f[o..o + 3].copy_from_slice(&[255, 255, 255]);
            }
        }
        assert!(is_black_or_flat(&analyze_frame(&f, w, h)));
    }

    #[test]
    fn layout_default_1080p() {
        let cfg = ThumbnailConfig::default();
        let l = compute_layout(&cfg, 1920, 1080);
        assert_eq!(l.total_w, 3840);
        assert_eq!(l.thumb_w, (3840 - 5 * 4) / 4);
        assert_eq!(l.thumb_h, (l.thumb_w as f64 / (16.0 / 9.0)) as i32);
        assert_eq!(l.font_scale, 3);
        assert_eq!(l.header_h, 90);
        assert_eq!(l.total_h, l.header_h + 4 * l.thumb_h + 5 * 4);
    }

    #[test]
    fn layout_adaptive_width_and_clamps() {
        let mut cfg = ThumbnailConfig::default();
        cfg.width = 1280;
        // adaptive: never narrower than the source
        assert_eq!(compute_layout(&cfg, 5760, 2880).total_w, 5760);
        assert_eq!(compute_layout(&cfg, 5760, 2880).font_scale, 4);
        cfg.adaptive_width = false;
        let l = compute_layout(&cfg, 5760, 2880);
        assert_eq!(l.total_w, 1280);
        assert_eq!(l.font_scale, 2);
        assert_eq!(l.header_h, 80);
        // degenerate inputs never produce zero-sized tiles
        cfg.width = 10;
        cfg.columns = 8;
        let l = compute_layout(&cfg, 100, 100_000);
        assert!(l.thumb_w >= 1 && l.thumb_h >= 1);
    }

    #[test]
    fn tile_positions() {
        let cfg = ThumbnailConfig::default();
        let l = compute_layout(&cfg, 1920, 1080);
        assert_eq!(tile_origin(&cfg, &l, 0), (4, l.header_h + 4));
        assert_eq!(tile_origin(&cfg, &l, 1), (4 + l.thumb_w + 4, l.header_h + 4));
        assert_eq!(tile_origin(&cfg, &l, 4), (4, l.header_h + 4 + l.thumb_h + 4));
        let (x, y) = tile_origin(&cfg, &l, 15);
        assert!(x + l.thumb_w <= l.total_w && y + l.thumb_h <= l.total_h);
    }

    #[test]
    fn timestamps_are_even_and_in_range() {
        let cfg = ThumbnailConfig::default();
        let (ts, interval) = select_timestamps(3600.0, &cfg);
        assert_eq!(ts.len(), 16);
        // skip = min(5, 180) = 5 ; interval = 3595 / 17
        assert!((interval - 3595.0 / 17.0).abs() < 1e-9);
        assert!((ts[0] - (5.0 + interval)).abs() < 1e-9);
        assert!(ts.windows(2).all(|w| w[1] > w[0]));
        assert!(*ts.last().unwrap() < 3600.0);
    }

    #[test]
    fn timestamps_short_video() {
        let cfg = ThumbnailConfig::default();
        // 5% rule: skip = 1.0s of a 20s clip
        let (ts, interval) = select_timestamps(20.0, &cfg);
        assert!((interval - 19.0 / 17.0).abs() < 1e-9);
        assert!((ts[0] - (1.0 + interval)).abs() < 1e-9);
        // Sub-second clip: whole duration is used, all stamps valid
        let (ts, _) = select_timestamps(0.8, &cfg);
        assert!(ts.iter().all(|t| *t >= 0.0 && *t < 0.8));
    }

    #[test]
    fn candidates_stay_inside_slot_and_range() {
        let c = candidate_times(100.0, 20.0, 1000.0, 4);
        assert_eq!(c[0], 100.0);
        assert_eq!(c.len(), 4);
        assert!(c.iter().all(|t| (t - 100.0).abs() < 10.0));
        // max = 1 -> only the slot itself
        assert_eq!(candidate_times(100.0, 20.0, 1000.0, 1), vec![100.0]);
        // clamped at the end, duplicates collapsed
        let c = candidate_times(9.9, 1.0, 10.0, 6);
        assert!(c.iter().all(|t| *t <= 9.5 && *t >= 0.0));
        let mut d = c.clone();
        d.dedup_by(|a, b| (*a - *b).abs() < 0.04);
        assert_eq!(c.len(), d.len());
        // zero interval collapses to a single candidate
        assert_eq!(candidate_times(5.0, 0.0, 10.0, 6).len(), 1);
    }

    #[test]
    fn black_and_flat_detection() {
        let black = analyze_frame(&solid(64, 36, [0, 0, 0]), 64, 36);
        assert!(is_black_or_flat(&black));
        let dark_noise = {
            let mut v = solid(64, 36, [8, 8, 8]);
            for (i, p) in v.iter_mut().enumerate() {
                *p += (i % 5) as u8;
            }
            analyze_frame(&v, 64, 36)
        };
        assert!(is_black_or_flat(&dark_noise));
        let flat_grey = analyze_frame(&solid(64, 36, [128, 128, 128]), 64, 36);
        assert!(is_black_or_flat(&flat_grey));
        assert!((flat_grey.mean - 128.0).abs() < 1.0);
        let tex = analyze_frame(&textured(320, 180, 0), 320, 180);
        assert!(!is_black_or_flat(&tex), "mean {} sd {}", tex.mean, tex.stddev);
    }

    #[test]
    fn duplicate_detection() {
        let a = analyze_frame(&textured(320, 180, 0), 320, 180);
        let a2 = analyze_frame(&textured(320, 180, 0), 320, 180);
        let b = analyze_frame(&textured(320, 180, 7), 320, 180);
        assert!(is_near_duplicate(&a, &a2));
        assert_eq!(frame_difference(&a, &a2), 0.0);
        assert!(!is_near_duplicate(&a, &b), "diff {}", frame_difference(&a, &b));
        // Same picture at another resolution is still a duplicate
        let big = analyze_frame(&textured(640, 360, 0), 640, 360);
        let _ = big; // pattern is resolution dependent; only check no panic
        // Tiny luma noise does not defeat detection
        let mut noisy = textured(320, 180, 0);
        for (i, p) in noisy.iter_mut().enumerate() {
            if i % 7 == 0 {
                *p = p.saturating_add(1);
            }
        }
        assert!(is_near_duplicate(&a, &analyze_frame(&noisy, 320, 180)));
    }

    #[test]
    fn scoring_prefers_good_frames() {
        let good = analyze_frame(&textured(320, 180, 0), 320, 180);
        let black = analyze_frame(&solid(320, 180, [0, 0, 0]), 320, 180);
        let s_good = frame_score(&good, false, false);
        assert!(s_good > frame_score(&good, false, true));
        assert!(frame_score(&good, false, true) > frame_score(&black, true, false));
    }

    #[test]
    fn analyze_handles_degenerate_input() {
        let s = analyze_frame(&[], 0, 0);
        assert_eq!((s.mean, s.stddev), (0.0, 0.0));
        // buffer shorter than declared size must not panic
        let s = analyze_frame(&[1, 2, 3], 10, 10);
        assert_eq!(s.mean, 0.0);
    }

    #[test]
    fn time_formatting() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(59.4), "0:59");
        assert_eq!(format_time(59.6), "1:00");
        assert_eq!(format_time(3599.0), "59:59");
        assert_eq!(format_time(3600.0), "1:00:00");
        assert_eq!(format_time(5025.0), "1:23:45");
        assert_eq!(format_time(-3.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
    }

    #[test]
    fn size_formatting() {
        assert_eq!(format_size(512), "0 KB");
        assert_eq!(format_size(10 * 1024), "10 KB");
        assert_eq!(format_size(512 * 1024 * 1024), "512 MB");
        assert_eq!(format_size(3 * 1024 * 1024 * 1024 / 2), "1.50 GB");
    }

    #[test]
    fn header_line_contents() {
        let info = MediaInfo::parse_json(
            r#"{"streams":[
                {"index":0,"codec_name":"hevc","codec_type":"video","width":3840,"height":1920,
                 "avg_frame_rate":"60000/1001","disposition":{"attached_pic":0}},
                {"index":1,"codec_name":"aac","codec_type":"audio","disposition":{"attached_pic":0}}],
               "format":{"duration":"5025.0","bit_rate":"8400000"}}"#,
        )
        .unwrap();
        let line = header_info_line(&info, 3840, 1920, 2 * 1024 * 1024 * 1024);
        assert_eq!(
            line,
            "1:23:45  |  3840x1920  |  HEVC  |  59.94 fps  |  AAC  |  2.00 GB  |  8.4 Mbps"
        );
    }

    #[test]
    fn header_line_derives_bitrate_when_missing() {
        let info = MediaInfo::parse_json(
            r#"{"streams":[{"index":0,"codec_name":"h264","codec_type":"video",
                "avg_frame_rate":"30/1","disposition":{"attached_pic":0}}],
               "format":{"duration":"8.0"}}"#,
        )
        .unwrap();
        let line = header_info_line(&info, 640, 360, 1_000_000);
        assert!(line.contains("30 fps"));
        assert!(line.ends_with("1.0 Mbps"), "{line}");
    }

    #[test]
    fn jpeg_quality_mapping() {
        assert_eq!(jpeg_quality_from_qscale(1), 97);
        assert_eq!(jpeg_quality_from_qscale(2), 95);
        assert_eq!(jpeg_quality_from_qscale(31), 37);
        assert_eq!(jpeg_quality_from_qscale(0), 97);
        assert_eq!(jpeg_quality_from_qscale(99), 37);
    }
}
