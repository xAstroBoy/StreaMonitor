//! Post-merge steps run on the final `0.mkv`: contact-sheet thumbnail,
//! cover-art embedding, VR stereo metadata and the `THUMBNAILED=done` tag.
//!
//! Frames are grabbed and scaled by `sm-decode`, the sheet (header bar,
//! grid, per-tile timestamps) is composed in process with the original's
//! layout and bitmap font, and the JPEG is encoded by `sm-decode`. Cover,
//! VR stereo/projection metadata and the tag are applied by one Matroska
//! rewrite in [`crate::mkv_patch`], which copies every cluster verbatim.

use crate::config::{file_name, file_size};
use crate::font::{char_width, truncate_text, Canvas};
use crate::media::{Ctx, PResult};
use sm_decode::{Accuracy, FrameGrabber};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct ThumbnailConfig {
    pub width: i32,
    pub columns: i32,
    pub rows: i32,
    pub spacing: i32,
    /// Minimum header bar height in pixels.
    pub header_height: i32,
    /// MJPEG qscale (1 = best).
    pub quality: i32,
    pub skip_start_sec: f64,
    /// Never make the sheet narrower than the source video.
    pub adaptive_width: bool,
}

impl Default for ThumbnailConfig {
    fn default() -> Self {
        ThumbnailConfig {
            width: 1280,
            columns: 4,
            rows: 4,
            spacing: 4,
            header_height: 80,
            quality: 1,
            skip_start_sec: 5.0,
            adaptive_width: true,
        }
    }
}

impl ThumbnailConfig {
    pub fn total_frames(&self) -> usize {
        (self.columns.max(1) * self.rows.max(1)) as usize
    }
}

/// Pixel geometry of a contact sheet (same arithmetic as the C++ generator).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SheetLayout {
    pub total_w: i32,
    pub total_h: i32,
    pub thumb_w: i32,
    pub thumb_h: i32,
    pub header_h: i32,
    pub font_scale: i32,
}

impl SheetLayout {
    /// Top-left corner of tile `i`.
    pub fn tile_origin(&self, cfg: &ThumbnailConfig, i: usize) -> (i32, i32) {
        let cols = cfg.columns.max(1);
        let (col, row) = (i as i32 % cols, i as i32 / cols);
        (
            cfg.spacing + col * (self.thumb_w + cfg.spacing),
            self.header_h + cfg.spacing + row * (self.thumb_h + cfg.spacing),
        )
    }
}

/// Lay the sheet out for a `src_w` x `src_h` video. None for unusable sizes.
pub fn sheet_layout(cfg: &ThumbnailConfig, src_w: i32, src_h: i32) -> Option<SheetLayout> {
    if src_w <= 0 || src_h <= 0 {
        return None;
    }
    let (cols, rows) = (cfg.columns.max(1), cfg.rows.max(1));
    let total_w = if cfg.adaptive_width { cfg.width.max(src_w) } else { cfg.width };
    let thumb_w = (total_w - (cols + 1) * cfg.spacing) / cols;
    if thumb_w <= 0 {
        return None;
    }
    let thumb_h = ((thumb_w as f64 / (src_w as f64 / src_h as f64)) as i32).max(1);
    let font_scale = (total_w / 1280).clamp(2, 5);
    let header_h = cfg.header_height.max(font_scale * 24);
    let total_h = header_h + rows * thumb_h + (rows + 1) * cfg.spacing;
    // 500 MB sanity limit on the RGB24 canvas, as in the original.
    if total_w as i64 * total_h as i64 * 3 > 500 * 1024 * 1024 {
        return None;
    }
    Some(SheetLayout { total_w, total_h, thumb_w, thumb_h, header_h, font_scale })
}

/// `M:SS` / `H:MM:SS`, rounded to the nearest second.
pub fn format_time(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as i64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Header line: `0.mkv  |  1:23:45  |  1920x1080  |  512 MB`.
pub fn header_text(filename: &str, duration: f64, w: i32, h: i32, size: i64) -> String {
    const MIB: i64 = 1024 * 1024;
    let size_str = if size > 1024 * MIB {
        format!("{} GB", size / (1024 * MIB))
    } else if size > MIB {
        format!("{} MB", size / MIB)
    } else {
        format!("{} KB", size.max(0) / 1024)
    };
    format!("{filename}  |  {}  |  {w}x{h}  |  {size_str}", format_time(duration))
}

/// Does the path mark VR content? `[SCVR]`-style bracket tags ending in
/// "VR", or a standalone `/VR/` folder segment (but not `/NO VR/`).
pub fn is_vr_from_path(video_path: &str) -> bool {
    let lower = video_path.to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    let bytes = lower.as_bytes();

    let mut pos = 0;
    while let Some(off) = lower[pos..].find('[') {
        let start = pos + off;
        if let Some(rel) = lower[start..].find(']') {
            let end = start + rel;
            if end - start >= 3 && &bytes[end - 2..end] == b"vr" {
                return true;
            }
        }
        pos = start + 1;
    }

    let mut norm = lower.replace('\\', "/");
    if !norm.starts_with('/') {
        norm.insert(0, '/');
    }
    // A "/no vr/" folder never matches: its segment is "no vr", not "vr".
    norm.contains("/vr/")
}

/// Evenly spaced capture timestamps (the original's formula): skip
/// `min(skip_start, 5% of duration)` at the start, then place frame `i` at
/// `skip + (i + 1) * usable / (frames + 1)`, never at or past the end.
pub fn sheet_timestamps(duration: f64, frames: usize, skip_start: f64) -> Vec<f64> {
    if duration <= 0.0 || frames == 0 {
        return Vec::new();
    }
    let skip = skip_start.min(duration * 0.05);
    let mut usable = duration - skip;
    if usable < 1.0 {
        usable = duration; // very short video: use the full duration
    }
    let interval = usable / (frames as f64 + 1.0);
    (0..frames)
        .map(|i| {
            let t = skip + (i as f64 + 1.0) * interval;
            if t >= duration {
                (duration - 0.5).max(0.0)
            } else {
                t
            }
        })
        .collect()
}

/// The sheet's MJPEG qscale (1 = best) as a JPEG quality (1 and 2 both map
/// to the best setting).
pub fn jpeg_quality(qscale: i32) -> u8 {
    sm_decode::encode::quality_from_qscale(qscale.clamp(1, 31) as u32)
}

/// Blit one tile and draw its timestamp strip. `rgb` is None when the frame
/// could not be decoded (the tile becomes a dark placeholder).
pub fn draw_tile(canvas: &mut Canvas, lay: &SheetLayout, cfg: &ThumbnailConfig, i: usize, rgb: Option<&[u8]>, t: f64) {
    let (x, y) = lay.tile_origin(cfg, i);
    match rgb {
        Some(px) => canvas.blit(x, y, px, lay.thumb_w, lay.thumb_h),
        None => canvas.fill_rect(x, y, lay.thumb_w, lay.thumb_h, [40, 40, 45]),
    }
    let ts_scale = (lay.font_scale / 2).max(1);
    let overlay_h = ts_scale * 8 * 2 + ts_scale * 4;
    canvas.darken_rect(x, y + lay.thumb_h - overlay_h, lay.thumb_w, overlay_h, 0.55);
    canvas.draw_text(
        x + ts_scale * 2,
        y + lay.thumb_h - overlay_h + ts_scale * 2,
        &format_time(t),
        [255, 255, 255],
        ts_scale,
    );
}

/// Dark header bar with the (truncated) info line.
pub fn draw_header(canvas: &mut Canvas, lay: &SheetLayout, text: &str) {
    canvas.fill_rect(0, 0, lay.total_w, lay.header_h, [30, 30, 35]);
    let max_chars = ((lay.total_w - 16) / char_width(lay.font_scale)).max(0) as usize;
    let text = truncate_text(text, max_chars);
    canvas.draw_text(
        lay.font_scale * 4,
        (lay.header_h - lay.font_scale * 8) / 2,
        &text,
        [220, 220, 220],
        lay.font_scale,
    );
}

/// Build a contact sheet JPEG for `video`. Returns Ok(true) on success.
pub fn generate_contact_sheet(
    ctx: &Ctx,
    video: &Path,
    output: &Path,
    cfg: &ThumbnailConfig,
    log: &dyn Fn(&str),
) -> PResult<bool> {
    let folder = video.parent().unwrap_or(Path::new("."));
    let duration = ctx.best_duration(video, folder);
    ctx.check()?;
    let times = sheet_timestamps(duration, cfg.total_frames(), cfg.skip_start_sec);
    if times.is_empty() {
        log("no duration — skipping contact sheet");
        return Ok(false);
    }
    let sig = ctx.probe_signature(video, folder);
    let Some(lay) = sheet_layout(cfg, sig.v_w, sig.v_h) else {
        log("invalid video dimensions — skipping contact sheet");
        return Ok(false);
    };
    let mut grabber = match FrameGrabber::open(video) {
        Ok(g) => g,
        Err(e) => {
            log(&format!("contact sheet failed: {e}"));
            return Ok(false);
        }
    };
    let mut canvas = Canvas::new(lay.total_w, lay.total_h);
    let frame_bytes = lay.thumb_w as usize * lay.thumb_h as usize * 3;
    let mut grabbed = 0usize;
    for (i, t) in times.iter().enumerate() {
        ctx.check()?;
        let px = grabber
            .grab_rgb(*t, lay.thumb_w as u32, lay.thumb_h as u32, Accuracy::Exact)
            .ok()
            .map(|f| f.rgb)
            .filter(|b| b.len() >= frame_bytes);
        if px.is_some() {
            grabbed += 1;
        }
        draw_tile(&mut canvas, &lay, cfg, i, px.as_deref(), *t);
    }
    if grabbed == 0 {
        log("no frames could be extracted");
        return Ok(false);
    }
    draw_header(&mut canvas, &lay, &header_text(&file_name(video), duration, sig.v_w, sig.v_h, file_size(video)));
    let jpeg = match sm_decode::encode::jpeg_rgb(&canvas.data, lay.total_w as u32, lay.total_h as u32, jpeg_quality(cfg.quality)) {
        Ok(j) => j,
        Err(e) => {
            log(&format!("contact sheet failed: {e}"));
            return Ok(false);
        }
    };
    fs::write(output, &jpeg)?;
    log(&format!("contact sheet {}x{} ({grabbed} frames) -> {}", cfg.columns, cfg.rows, file_name(output)));
    Ok(file_size(output) > 0)
}

/// What the finalising remux should apply.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FinalizeOpts {
    /// JPEG (file name inside the folder) to attach as `cover.jpg`.
    pub cover: Option<String>,
    /// Mark the video track as side-by-side stereo (VR 180 SBS).
    pub vr: bool,
    /// Write the global `THUMBNAILED=done` tag.
    pub processed_tag: bool,
}

/// Apply [`FinalizeOpts`] to `folder/name` by rewriting it to a temp file
/// and swapping it in. The original is kept whenever anything looks wrong.
pub fn finalize_mkv(ctx: &Ctx, folder: &Path, name: &str, o: &FinalizeOpts, log: &dyn Fn(&str)) -> PResult<bool> {
    const STAGE: &str = ".stage.mkv";
    let src = folder.join(name);
    let stage = folder.join(STAGE);
    let _ = fs::remove_file(&stage);
    let src_size = file_size(&src);
    let cover = match &o.cover {
        Some(c) => match fs::read(folder.join(c)) {
            Ok(data) => Some(data),
            Err(e) => {
                log(&format!("cover {c} unreadable ({e}); file left as is"));
                return Ok(false);
            }
        },
        None => None,
    };
    let edit = crate::mkv_patch::Finalize {
        cover: cover.as_deref(),
        vr: o.vr,
        tag: o.processed_tag.then_some(("THUMBNAILED", "done")),
    };
    match crate::mkv_patch::rewrite(&src, &stage, &edit, ctx.stop_flag()) {
        Ok(()) => {}
        Err(e) => {
            let _ = fs::remove_file(&stage);
            ctx.check()?;
            log(&format!("metadata rewrite failed, file left as is: {e}"));
            return Ok(false);
        }
    }
    let out_size = file_size(&stage);
    if out_size <= 0 || (src_size > 0 && (out_size as f64) < src_size as f64 * 0.90) {
        let _ = fs::remove_file(&stage);
        log("metadata rewrite produced a short file — keeping original");
        return Ok(false);
    }
    let projection = o.vr;
    if let Err(e) = fs::rename(&stage, &src) {
        let _ = fs::remove_file(&stage);
        log(&format!("could not replace {name}: {e}"));
        return Ok(false);
    }
    let mut done = Vec::new();
    if o.cover.is_some() {
        done.push("cover art");
    }
    if o.vr {
        done.push(if projection { "VR 180 SBS (stereo mode + equirectangular projection)" } else { "VR SBS stereo mode" });
    }
    if o.processed_tag {
        done.push("THUMBNAILED=done");
    }
    log(&format!("embedded: {}", done.join(", ")));
    Ok(true)
}

/// Remove directories under `folder` that ended up empty (deepest first).
/// Returns the names removed.
pub fn remove_empty_subdirs(folder: &Path) -> Vec<String> {
    let mut dirs = Vec::new();
    let mut stack = vec![folder.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(rd) = fs::read_dir(&d) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    dirs.push(e.path());
                    stack.push(e.path());
                }
            }
        }
    }
    dirs.sort_by_key(|d| std::cmp::Reverse(d.as_os_str().len()));
    let mut removed = Vec::new();
    for d in dirs {
        let empty = fs::read_dir(&d).map(|mut r| r.next().is_none()).unwrap_or(false);
        if empty && fs::remove_dir(&d).is_ok() {
            removed.push(file_name(&d));
        }
    }
    removed
}

/// Delete stray `*.thumb.jpg` files left by per-segment recording.
pub fn clean_orphan_thumbs(folder: &Path) -> Vec<String> {
    let mut cleaned = Vec::new();
    if let Ok(rd) = fs::read_dir(folder) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if e.path().is_file() && name.len() > 10 && name.contains(".thumb.jpg") && fs::remove_file(e.path()).is_ok() {
                cleaned.push(name);
            }
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vr_detection() {
        assert!(is_vr_from_path(r"D:\rec\Model [SCVR]\0.mkv"));
        assert!(is_vr_from_path("D:/rec/Model [dcvr]/Mobile/0.mkv"));
        assert!(is_vr_from_path(r"F:\To Process\Model\VR\0.mkv"));
        assert!(is_vr_from_path("VR/x.mkv"));
        assert!(!is_vr_from_path(r"F:\To Process\Model\NO VR\0.mkv"));
        assert!(!is_vr_from_path(r"D:\rec\Model [SC]\0.mkv"));
        assert!(!is_vr_from_path(r"D:\rec\vrmodel [CB]\0.mkv"));
        assert!(!is_vr_from_path("[x]"));
        assert!(!is_vr_from_path(""));
    }

    #[test]
    fn timestamps_spread_and_skip() {
        // long video: skip 5 s, frame i at skip + (i+1) * usable / (n+1)
        let t = sheet_timestamps(1000.0, 4, 5.0);
        assert_eq!(t.len(), 4);
        assert!((t[0] - (5.0 + 995.0 / 5.0)).abs() < 1e-9);
        assert!((t[3] - (5.0 + 4.0 * 995.0 / 5.0)).abs() < 1e-9);
        assert!(t.windows(2).all(|w| w[1] > w[0]));
        assert!(*t.last().unwrap() < 1000.0);
        // short clip: skip is capped at 5% of the duration
        let t = sheet_timestamps(16.0, 16, 5.0);
        assert!((t[0] - (0.8 + 15.2 / 17.0)).abs() < 1e-9);
        assert!((t[15] - (0.8 + 16.0 * 15.2 / 17.0)).abs() < 1e-9);
        // sub-second clip: the whole duration is used
        let t = sheet_timestamps(0.9, 2, 5.0);
        assert!((t[0] - (0.045 + 0.3)).abs() < 1e-9);
        assert!(t.iter().all(|x| *x < 0.9));
        assert!(sheet_timestamps(0.0, 16, 5.0).is_empty());
        assert!(sheet_timestamps(10.0, 0, 5.0).is_empty());
    }

    #[test]
    fn sheet_geometry_matches_original() {
        let c = ThumbnailConfig::default();
        assert_eq!(c.total_frames(), 16);
        // 16:9 source no wider than the sheet: 1280 x 808 (80 px header)
        let l = sheet_layout(&c, 1280, 720).unwrap();
        assert_eq!((l.total_w, l.total_h, l.thumb_w, l.thumb_h, l.header_h, l.font_scale), (1280, 808, 315, 177, 80, 2));
        assert_eq!(sheet_layout(&c, 640, 360).unwrap(), l);
        assert_eq!(l.tile_origin(&c, 0), (4, 84));
        assert_eq!(l.tile_origin(&c, 5), (4 + 319, 84 + 181));
        // adaptive width: never narrower than the source; font and header scale
        let l = sheet_layout(&c, 3840, 1920).unwrap();
        assert_eq!((l.total_w, l.thumb_w, l.thumb_h, l.font_scale, l.header_h), (3840, 955, 477, 3, 80));
        let l = sheet_layout(&ThumbnailConfig { adaptive_width: false, ..c.clone() }, 3840, 1920).unwrap();
        assert_eq!(l.total_w, 1280);
        let l = sheet_layout(&ThumbnailConfig { width: 7680, ..c.clone() }, 1920, 1080).unwrap();
        assert_eq!((l.font_scale, l.header_h), (5, 120));
        assert!(sheet_layout(&c, 0, 720).is_none());
        assert!(sheet_layout(&ThumbnailConfig { width: 8, ..c }, 4, 4).is_none());
    }

    #[test]
    fn header_and_time_text() {
        assert_eq!(format_time(0.4), "0:00");
        assert_eq!(format_time(75.5), "1:16");
        assert_eq!(format_time(3725.0), "1:02:05");
        assert_eq!(format_time(-3.0), "0:00");
        assert_eq!(header_text("0.mkv", 16.04, 1280, 720, 7 * 1024 * 1024 + 5), "0.mkv  |  0:16  |  1280x720  |  7 MB");
        assert!(header_text("a.mkv", 1.0, 2, 2, 3 * 1024 * 1024 * 1024).ends_with("3 GB"));
        assert!(header_text("a.mkv", 1.0, 2, 2, 2048).ends_with("2 KB"));
    }

    #[test]
    fn tiles_and_header_are_drawn() {
        let c = ThumbnailConfig { width: 200, columns: 2, rows: 1, ..Default::default() };
        let l = sheet_layout(&c, 160, 90).unwrap();
        let mut canvas = Canvas::new(l.total_w, l.total_h);
        let px = vec![200u8; (l.thumb_w * l.thumb_h * 3) as usize];
        draw_tile(&mut canvas, &l, &c, 0, Some(&px), 5.0);
        draw_tile(&mut canvas, &l, &c, 1, None, 65.0);
        draw_header(&mut canvas, &l, "0.mkv  |  0:10");
        let at = |x: i32, y: i32| {
            let o = ((y * l.total_w + x) * 3) as usize;
            [canvas.data[o], canvas.data[o + 1], canvas.data[o + 2]]
        };
        let (x0, y0) = l.tile_origin(&c, 0);
        assert_eq!(at(x0 + l.thumb_w - 1, y0), [200, 200, 200]); // frame pixels
        assert_eq!(at(x0 + l.thumb_w - 1, y0 + l.thumb_h - 1), [90, 90, 90]); // darkened strip
        assert_eq!(at(x0 - 1, y0), [0, 0, 0]); // spacing stays black
        let (x1, y1) = l.tile_origin(&c, 1);
        assert_eq!(at(x1 + 1, y1 + 1), [40, 40, 45]); // placeholder tile
        assert_eq!(at(l.total_w - 1, 0), [30, 30, 35]); // header bar
        // header text and timestamp glyphs were drawn
        let header_px = canvas.data[..(l.header_h * l.total_w * 3) as usize].chunks(3).filter(|p| *p == [220, 220, 220]).count();
        assert!(header_px > 20);
        assert!(canvas.data.chunks(3).any(|p| p == [255, 255, 255]));
    }

    #[test]
    fn jpeg_quality_mapping() {
        assert_eq!(jpeg_quality(1), 95);
        assert_eq!(jpeg_quality(2), 95);
        assert!(jpeg_quality(10) < jpeg_quality(3));
        assert_eq!(jpeg_quality(99), jpeg_quality(31));
    }

    #[test]
    fn contact_sheet_and_finalize_natively() {
        let d = crate::testmedia::dir("post");
        let video = d.join("0.mkv");
        crate::testmedia::write_mkv(&video, 4.0, 25, true);
        let before = sm_decode::probe(&video).unwrap();
        let ctx = Ctx::new();
        let cfg = ThumbnailConfig { width: 200, columns: 2, rows: 2, ..Default::default() };
        let logs = std::sync::Mutex::new(Vec::<String>::new());
        let log = |m: &str| logs.lock().unwrap().push(m.to_string());
        let thumb = d.join("0.thumb.jpg");
        assert!(generate_contact_sheet(&ctx, &video, &thumb, &cfg, &log).unwrap());
        let jpg = fs::read(&thumb).unwrap();
        assert_eq!(&jpg[..2], &[0xFF, 0xD8]);

        let o = FinalizeOpts { cover: Some("0.thumb.jpg".into()), vr: true, processed_tag: true };
        assert!(finalize_mkv(&ctx, &d, "0.mkv", &o, &log).unwrap());
        let after = sm_decode::probe(&video).unwrap();
        assert!((after.duration.unwrap_or(0.0) - before.duration.unwrap_or(-1.0)).abs() < 0.05);
        assert!(after.tags.iter().any(|(k, v)| k == "THUMBNAILED" && v == "done"), "{:?}", after.tags);
        let v = after.streams.iter().find(|s| s.codec_type == "video" && !s.attached_pic).unwrap();
        assert!(v.stereo3d && v.spherical);
        assert!(after.streams.iter().any(|s| s.attached_pic));
        // Every packet survived the rewrite.
        let count = |p: &Path| {
            let mut r = crate::media::open_reader(p).unwrap();
            let mut n = 0;
            while crate::media::next_packet(r.as_mut()).is_some() {
                n += 1;
            }
            n
        };
        let copy = d.join("ref.mkv");
        crate::testmedia::write_mkv(&copy, 4.0, 25, true);
        assert_eq!(count(&video), count(&copy));

        // Finalising again replaces the cover instead of stacking a second.
        assert!(finalize_mkv(&ctx, &d, "0.mkv", &o, &log).unwrap());
        let bytes = fs::read(&video).unwrap();
        assert_eq!(bytes.windows(9).filter(|w| *w == b"cover.jpg").count(), 1);

        // A damaged file is left untouched.
        let bad = d.join("bad.mkv");
        fs::write(&bad, b"\x1A\x45\xDF\xA3garbage").unwrap();
        assert!(!finalize_mkv(&ctx, &d, "bad.mkv", &FinalizeOpts { processed_tag: true, ..Default::default() }, &log).unwrap());
        assert_eq!(fs::read(&bad).unwrap(), b"\x1A\x45\xDF\xA3garbage");
        assert!(!generate_contact_sheet(&ctx, &bad, &d.join("bad.jpg"), &cfg, &log).unwrap());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn empty_dirs_and_orphans_cleaned() {
        let base = std::env::temp_dir().join(format!("sh_post_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("Mobile").join("deep")).unwrap();
        fs::create_dir_all(base.join("keep")).unwrap();
        fs::write(base.join("keep").join("x.txt"), b"x").unwrap();
        fs::write(base.join("seg1.thumb.jpg"), b"x").unwrap();
        fs::write(base.join("0.mkv"), b"x").unwrap();

        let mut removed = remove_empty_subdirs(&base);
        removed.sort();
        assert_eq!(removed, vec!["Mobile", "deep"]);
        assert!(base.join("keep").exists());

        assert_eq!(clean_orphan_thumbs(&base), vec!["seg1.thumb.jpg"]);
        assert!(base.join("0.mkv").exists());
        let _ = fs::remove_dir_all(&base);
    }
}
