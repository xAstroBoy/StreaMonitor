//! Decoded pictures: planar YUV 4:2:0, scaling and RGB conversion.

use crate::params::{ColorInfo, Matrix};
use fast_image_resize as fr;

/// One decoded picture, 8-bit YUV 4:2:0, tightly packed planes.
#[derive(Clone)]
pub struct YuvFrame {
    pub width: u32,
    pub height: u32,
    /// `width * height` luma samples.
    pub y: Vec<u8>,
    /// `chroma_width() * chroma_height()` samples each.
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub color: ColorInfo,
    /// Presentation timestamp in the track timescale.
    pub pts: i64,
    /// Presentation time in seconds, relative to the start of the stream.
    pub time: f64,
    /// Decoded from a keyframe (IDR / IRAP).
    pub keyframe: bool,
}

impl std::fmt::Debug for YuvFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YuvFrame").field("width", &self.width).field("height", &self.height).field("pts", &self.pts).field("time", &self.time).field("keyframe", &self.keyframe).finish()
    }
}

/// A packed RGB24 picture.
#[derive(Debug, Clone, PartialEq)]
pub struct RgbFrame {
    pub width: u32,
    pub height: u32,
    pub rgb: Vec<u8>,
    /// Presentation time in seconds of the decoded frame.
    pub time: f64,
}

impl RgbFrame {
    pub fn into_image(self) -> image::RgbImage {
        image::RgbImage::from_raw(self.width, self.height, self.rgb).expect("buffer size matches dimensions")
    }
}

pub(crate) fn chroma_dims(w: u32, h: u32) -> (u32, u32) {
    (w.div_ceil(2), h.div_ceil(2))
}

impl YuvFrame {
    pub fn chroma_width(&self) -> u32 {
        chroma_dims(self.width, self.height).0
    }
    pub fn chroma_height(&self) -> u32 {
        chroma_dims(self.width, self.height).1
    }

    /// A picture's size and timing without pixels (a decoded frame the
    /// caller does not want; see [`crate::VideoDecoder::set_discard_before`]).
    pub(crate) fn empty(width: u32, height: u32) -> Self {
        Self { width, height, y: Vec::new(), u: Vec::new(), v: Vec::new(), color: ColorInfo::default(), pts: 0, time: 0.0, keyframe: false }
    }

    /// False for a frame from [`Self::empty`].
    pub fn has_pixels(&self) -> bool {
        !self.y.is_empty()
    }

    /// Copy strided planes into a frame. `None` when a plane is too short.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_planes(width: u32, height: u32, y: &[u8], ys: usize, u: &[u8], us: usize, v: &[u8], vs: usize) -> Option<Self> {
        let (w, h) = (width as usize, height as usize);
        let (cw, ch) = chroma_dims(width, height);
        let (cw, ch) = (cw as usize, ch as usize);
        if w == 0 || h == 0 || ys < w || us < cw || vs < cw {
            return None;
        }
        let copy = |src: &[u8], stride: usize, pw: usize, ph: usize| -> Option<Vec<u8>> {
            if src.len() < stride * (ph - 1) + pw {
                return None;
            }
            let mut out = Vec::with_capacity(pw * ph);
            for row in 0..ph {
                out.extend_from_slice(&src[row * stride..row * stride + pw]);
            }
            Some(out)
        };
        Some(Self {
            width,
            height,
            y: copy(y, ys, w, h)?,
            u: copy(u, us, cw, ch)?,
            v: copy(v, vs, cw, ch)?,
            color: ColorInfo::default(),
            pts: 0,
            time: 0.0,
            keyframe: false,
        })
    }

    /// Average luma (0-255 sample values), like ffmpeg's signalstats YAVG.
    pub fn luma_mean(&self) -> f32 {
        if self.y.is_empty() {
            return 0.0;
        }
        // Sample every 4th row: plenty for a black-frame test.
        let w = self.width as usize;
        let mut sum = 0u64;
        let mut n = 0u64;
        for row in self.y.chunks_exact(w).step_by(4) {
            sum += row.iter().map(|&v| v as u64).sum::<u64>();
            n += w as u64;
        }
        sum as f32 / n.max(1) as f32
    }

    /// Black (or nearly so) by the luma average, accounting for the range.
    pub fn is_black(&self) -> bool {
        let floor = if self.color.full_range { 0.0 } else { 16.0 };
        self.luma_mean() < floor + 16.0
    }

    /// Scale to `w` x `h` (Lanczos3, chroma resampled straight to the
    /// output size) and convert to RGB24.
    pub fn to_rgb(&self, w: u32, h: u32) -> RgbFrame {
        self.to_rgb_with(w, h, Scaler::Lanczos)
    }

    pub fn to_rgb_with(&self, w: u32, h: u32, scaler: Scaler) -> RgbFrame {
        let mut rgb = vec![0u8; w as usize * h as usize * 3];
        self.convert_into(w, h, &mut rgb, 3, scaler);
        RgbFrame { width: w, height: h, rgb, time: self.time }
    }

    /// Like [`Self::to_rgb`], RGBA with opaque alpha.
    pub fn to_rgba(&self, w: u32, h: u32) -> Vec<u8> {
        self.to_rgba_with(w, h, Scaler::Lanczos)
    }

    pub fn to_rgba_with(&self, w: u32, h: u32, scaler: Scaler) -> Vec<u8> {
        let mut rgba = vec![255u8; w as usize * h as usize * 4];
        self.convert_into(w, h, &mut rgba, 4, scaler);
        rgba
    }

    fn convert_into(&self, w: u32, h: u32, out: &mut [u8], bpp: usize, scaler: Scaler) {
        let w = w.max(1);
        let h = h.max(1);
        let (cw, ch) = (self.chroma_width(), self.chroma_height());
        let complete = self.y.len() >= (self.width * self.height) as usize && self.u.len() >= (cw * ch) as usize && self.v.len() >= (cw * ch) as usize;
        if !complete {
            return; // no pixels (or a short plane): leave the output black
        }
        let y = resize_plane(&self.y, self.width, self.height, w, h, scaler);
        let u = resize_plane(&self.u, cw, ch, w, h, scaler);
        let v = resize_plane(&self.v, cw, ch, w, h, scaler);
        let m = Coeffs::new(self.color);
        let n = (w * h) as usize;
        let (y, u, v) = (&y[..n], &u[..n], &v[..n]);
        match bpp {
            3 => m.convert::<3>(y, u, v, out),
            _ => m.convert::<4>(y, u, v, out),
        }
    }
}

/// Resampling filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scaler {
    /// Lanczos3: thumbnails and contact sheets.
    #[default]
    Lanczos,
    /// Bilinear: live frames (cheaper; the picture is moving anyway).
    Bilinear,
}

/// Resample one 8-bit plane (or a plain copy at the same size).
fn resize_plane(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, scaler: Scaler) -> std::borrow::Cow<'_, [u8]> {
    if sw == dw && sh == dh {
        return std::borrow::Cow::Borrowed(src);
    }
    let fallback = || std::borrow::Cow::Owned(nearest(src, sw, sh, dw, dh));
    let Ok(src_img) = fr::images::ImageRef::new(sw, sh, src, fr::PixelType::U8) else { return fallback() };
    let mut dst = fr::images::Image::new(dw, dh, fr::PixelType::U8);
    let mut resizer = fr::Resizer::new();
    let filter = match scaler {
        Scaler::Lanczos => fr::FilterType::Lanczos3,
        Scaler::Bilinear => fr::FilterType::Bilinear,
    };
    let opts = fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(filter));
    match resizer.resize(&src_img, &mut dst, &opts) {
        Ok(()) => std::borrow::Cow::Owned(dst.into_vec()),
        Err(_) => fallback(),
    }
}

fn nearest(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((dw * dh) as usize);
    for y in 0..dh {
        let sy = ((y as u64 * sh as u64) / dh as u64) as usize;
        for x in 0..dw {
            let sx = ((x as u64 * sw as u64) / dw as u64) as usize;
            out.push(src.get(sy * sw as usize + sx).copied().unwrap_or(0));
        }
    }
    out
}

/// Fixed-point YUV -> RGB coefficients (16.16).
struct Coeffs {
    y_off: i32,
    y_mul: i32,
    rv: i32,
    gu: i32,
    gv: i32,
    bu: i32,
}

impl Coeffs {
    fn new(c: ColorInfo) -> Self {
        let (kr, kb) = match c.matrix {
            Matrix::Bt601 => (0.299, 0.114),
            Matrix::Bt709 => (0.2126, 0.0722),
            Matrix::Bt2020 => (0.2627, 0.0593),
        };
        let kg = 1.0 - kr - kb;
        let (ys, cs, y_off) = if c.full_range { (1.0, 1.0, 0) } else { (255.0 / 219.0, 255.0 / 224.0, 16) };
        let f = |v: f64| (v * 65536.0).round() as i32;
        Self {
            y_off,
            y_mul: f(ys),
            rv: f(cs * 2.0 * (1.0 - kr)),
            gu: f(cs * 2.0 * (1.0 - kb) * kb / kg),
            gv: f(cs * 2.0 * (1.0 - kr) * kr / kg),
            bu: f(cs * 2.0 * (1.0 - kb)),
        }
    }

    /// Convert co-sited planes into packed RGB (`BPP` 3) or RGBA (`BPP` 4,
    /// alpha left as is). Fixed-size pixel chunks and branch-free clamps let
    /// the compiler vectorize the loop.
    fn convert<const BPP: usize>(&self, y: &[u8], u: &[u8], v: &[u8], out: &mut [u8]) {
        let px = out.chunks_exact_mut(BPP);
        for (((px, &y), &u), &v) in px.zip(y).zip(u).zip(v) {
            let (r, g, b) = self.rgb(y, u, v);
            px[0] = r;
            px[1] = g;
            px[2] = b;
        }
    }

    #[inline(always)]
    fn rgb(&self, y: u8, u: u8, v: u8) -> (u8, u8, u8) {
        let y = (y as i32 - self.y_off) * self.y_mul + 32768;
        let u = u as i32 - 128;
        let v = v as i32 - 128;
        let clamp = |x: i32| (x >> 16).clamp(0, 255) as u8;
        (clamp(y + self.rv * v), clamp(y - self.gu * u - self.gv * v), clamp(y + self.bu * u))
    }
}

/// Output size for a frame scaled to `width` (never upscaled), height
/// rounded to even like ffmpeg's `scale=W:-2`.
pub fn fit_width(src_w: u32, src_h: u32, width: u32) -> (u32, u32) {
    if src_w == 0 || src_h == 0 {
        return (0, 0);
    }
    let w = width.min(src_w).max(2);
    let h = ((src_h as u64 * w as u64 + src_w as u64 / 2) / src_w as u64) as u32;
    let h = (h.max(2) + 1) & !1;
    (w & !1, h)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flat(w: u32, h: u32, y: u8, u: u8, v: u8, color: ColorInfo) -> YuvFrame {
        let (cw, ch) = chroma_dims(w, h);
        YuvFrame { width: w, height: h, y: vec![y; (w * h) as usize], u: vec![u; (cw * ch) as usize], v: vec![v; (cw * ch) as usize], color, pts: 0, time: 0.0, keyframe: true }
    }

    #[test]
    fn conversion_ranges() {
        let tv = ColorInfo::default();
        let pc = ColorInfo { full_range: true, ..tv };
        assert_eq!(flat(4, 4, 16, 128, 128, tv).to_rgb(4, 4).rgb[..3], [0, 0, 0]);
        assert_eq!(flat(4, 4, 235, 128, 128, tv).to_rgb(4, 4).rgb[..3], [255, 255, 255]);
        assert_eq!(flat(4, 4, 0, 128, 128, pc).to_rgb(4, 4).rgb[..3], [0, 0, 0]);
        assert_eq!(flat(4, 4, 255, 128, 128, pc).to_rgb(4, 4).rgb[..3], [255, 255, 255]);
        // BT.601 red: Y=81 U=90 V=240
        let red = flat(2, 2, 81, 90, 240, tv).to_rgb(2, 2);
        assert!(red.rgb[0] > 250 && red.rgb[1] < 5 && red.rgb[2] < 5, "{:?}", &red.rgb[..3]);
        assert!(flat(8, 8, 20, 128, 128, tv).is_black());
        assert!(!flat(8, 8, 120, 128, 128, tv).is_black());
    }

    #[test]
    fn odd_sizes_and_scaling() {
        let f = flat(7, 5, 100, 128, 128, ColorInfo::default());
        assert_eq!(f.chroma_width(), 4);
        let out = f.to_rgb(3, 3);
        assert_eq!(out.rgb.len(), 27);
        assert!(out.rgb.iter().all(|&c| (c as i32 - 98).abs() <= 2));
        assert_eq!(f.to_rgba(5, 2).len(), 40);
        assert_eq!(fit_width(1920, 1080, 600), (600, 338));
        assert_eq!(fit_width(320, 240, 600), (320, 240));
        assert_eq!(fit_width(0, 240, 600), (0, 0));
    }

    #[test]
    fn plane_copy_checks_lengths() {
        assert!(YuvFrame::from_planes(4, 4, &[0; 16], 4, &[0; 4], 2, &[0; 4], 2).is_some());
        assert!(YuvFrame::from_planes(4, 4, &[0; 15], 4, &[0; 4], 2, &[0; 4], 2).is_none());
        assert!(YuvFrame::from_planes(0, 4, &[], 4, &[], 2, &[], 2).is_none());
    }
}
