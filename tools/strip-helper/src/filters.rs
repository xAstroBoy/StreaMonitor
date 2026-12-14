//! Video filters of the re-encode paths, in Rust.
//!
//! * [`full_to_tv`]: `scale=in_range=full:out_range=tv` (the JPEG-range to
//!   MPEG-range conversion of FFmpeg `libswscale`, integer form).
//! * [`fit_pad`]: `scale=w=min(iw\,W):h=min(ih\,H):force_original_aspect_ratio=decrease:flags=bicubic,setsar=1,pad=W:H:(ow-iw)/2:(oh-ih)/2:color=black`
//!   (dimension rounding as in FFmpeg `libavfilter/scale_eval.c`, centring as
//!   in `libavfilter/vf_pad.c`); scaling itself uses fast_image_resize.
//! * [`Cfr`]: `-vsync cfr -r N` / the `fps` filter: frames are placed at
//!   `round(t * fps)` and duplicated or dropped to fill every slot (logic of
//!   FFmpeg `libavfilter/vf_fps.c`, rounding `near`).
//!
//! The ported logic is from FFmpeg, LGPL-2.1-or-later.

use crate::enc::HostPic;
use fast_image_resize as fr;

/// JPEG (full) range to MPEG (TV) range, in place:
/// `Y' = 16 + Y*219/255`, `C' = 128 + (C-128)*224/255` (rounded to nearest,
/// halves away from zero).
pub fn full_to_tv(p: &mut HostPic) {
    simd::range_luma(&mut p.y);
    simd::range_chroma(&mut p.u);
    simd::range_chroma(&mut p.v);
}

/// Interleave two chroma rows into NV12's UV order (`dst.len() >= 2 * u.len()`).
pub fn interleave_uv(u: &[u8], v: &[u8], dst: &mut [u8]) {
    simd::interleave(u, v, dst);
}

/// Scalar forms, also the reference for the vector ones.
pub(crate) mod scalar {
    pub fn luma(v: u8) -> u8 {
        (16 + (v as u32 * 219 + 127) / 255) as u8
    }
    pub fn chroma(v: u8) -> u8 {
        (128 + ((v as i32 - 128) * 224 + if v >= 128 { 127 } else { -127 }) / 255) as u8
    }
    pub fn range_luma(s: &mut [u8]) {
        let lut: [u8; 256] = std::array::from_fn(|v| luma(v as u8));
        s.iter_mut().for_each(|x| *x = lut[*x as usize]);
    }
    pub fn range_chroma(s: &mut [u8]) {
        let lut: [u8; 256] = std::array::from_fn(|v| chroma(v as u8));
        s.iter_mut().for_each(|x| *x = lut[*x as usize]);
    }
    pub fn interleave(u: &[u8], v: &[u8], dst: &mut [u8]) {
        for ((d, a), b) in dst.chunks_exact_mut(2).zip(u).zip(v) {
            d[0] = *a;
            d[1] = *b;
        }
    }
}

/// Vector kernels: SSE2 (always present on x86-64) and AVX2 (detected at
/// run time); scalar elsewhere and for the tails.
///
/// Range scaling is exact integer arithmetic: `x / 255` for `x < 65535` is
/// `(x + 1 + (x >> 8)) >> 8`, so `16 + (Y*219 + 127) / 255` and the chroma
/// form (on `|C - 128|`, sign restored afterwards) match the scalar tables.
mod simd {
    use super::scalar;

    pub fn range_luma(s: &mut [u8]) {
        #[cfg(target_arch = "x86_64")]
        {
            let n = s.len() & !15;
            // SAFETY: SSE2 is baseline on x86-64; `n` is a multiple of 16
            // within the slice.
            unsafe { x86::range(s.as_mut_ptr(), n, false) };
            scalar::range_luma(&mut s[n..]);
        }
        #[cfg(not(target_arch = "x86_64"))]
        scalar::range_luma(s);
    }

    pub fn range_chroma(s: &mut [u8]) {
        #[cfg(target_arch = "x86_64")]
        {
            let n = s.len() & !15;
            // SAFETY: as in range_luma.
            unsafe { x86::range(s.as_mut_ptr(), n, true) };
            scalar::range_chroma(&mut s[n..]);
        }
        #[cfg(not(target_arch = "x86_64"))]
        scalar::range_chroma(s);
    }

    pub fn interleave(u: &[u8], v: &[u8], dst: &mut [u8]) {
        let n = u.len().min(v.len()).min(dst.len() / 2);
        #[cfg(target_arch = "x86_64")]
        {
            let done = if std::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 detected; pointers cover `n` / `2n` bytes.
                unsafe { x86::interleave_avx2(u.as_ptr(), v.as_ptr(), dst.as_mut_ptr(), n) }
            } else {
                // SAFETY: SSE2 baseline; same bounds.
                unsafe { x86::interleave_sse2(u.as_ptr(), v.as_ptr(), dst.as_mut_ptr(), n) }
            };
            scalar::interleave(&u[done..n], &v[done..n], &mut dst[done * 2..n * 2]);
        }
        #[cfg(not(target_arch = "x86_64"))]
        scalar::interleave(&u[..n], &v[..n], &mut dst[..n * 2]);
    }

    #[cfg(target_arch = "x86_64")]
    mod x86 {
        use std::arch::x86_64::*;

        /// `x / 255` for 16-bit lanes `x < 65535`.
        #[inline(always)]
        unsafe fn div255(x: __m128i) -> __m128i {
            _mm_srli_epi16(_mm_add_epi16(_mm_add_epi16(x, _mm_set1_epi16(1)), _mm_srli_epi16(x, 8)), 8)
        }

        /// `(a * k + 127) / 255` for u8 lanes widened to u16.
        #[inline(always)]
        unsafe fn scale(a: __m128i, k: i16) -> __m128i {
            let z = _mm_setzero_si128();
            let lo = _mm_unpacklo_epi8(a, z);
            let hi = _mm_unpackhi_epi8(a, z);
            let kk = _mm_set1_epi16(k);
            let r = _mm_set1_epi16(127);
            let lo = div255(_mm_add_epi16(_mm_mullo_epi16(lo, kk), r));
            let hi = div255(_mm_add_epi16(_mm_mullo_epi16(hi, kk), r));
            _mm_packus_epi16(lo, hi)
        }

        /// In place over `n` bytes (multiple of 16). Luma: `16 + scale(Y, 219)`.
        /// Chroma: `128 + scale(C-128, 224)` above 128, `128 - scale(128-C, 224)` below.
        #[target_feature(enable = "sse2")]
        pub unsafe fn range(p: *mut u8, n: usize, chroma: bool) {
            let c128 = _mm_set1_epi8(-128);
            let c16 = _mm_set1_epi8(16);
            let mut i = 0;
            while i < n {
                let x = _mm_loadu_si128(p.add(i) as *const __m128i);
                let y = if chroma {
                    let up = _mm_subs_epu8(x, c128);
                    let dn = _mm_subs_epu8(c128, x);
                    let su = scale(up, 224);
                    let sd = scale(dn, 224);
                    _mm_subs_epu8(_mm_adds_epu8(c128, su), sd)
                } else {
                    _mm_adds_epu8(c16, scale(x, 219))
                };
                _mm_storeu_si128(p.add(i) as *mut __m128i, y);
                i += 16;
            }
        }

        /// Returns how many pairs were written (a multiple of 16).
        #[target_feature(enable = "sse2")]
        pub unsafe fn interleave_sse2(u: *const u8, v: *const u8, d: *mut u8, n: usize) -> usize {
            let m = n & !15;
            let mut i = 0;
            while i < m {
                let a = _mm_loadu_si128(u.add(i) as *const __m128i);
                let b = _mm_loadu_si128(v.add(i) as *const __m128i);
                _mm_storeu_si128(d.add(2 * i) as *mut __m128i, _mm_unpacklo_epi8(a, b));
                _mm_storeu_si128(d.add(2 * i + 16) as *mut __m128i, _mm_unpackhi_epi8(a, b));
                i += 16;
            }
            m
        }

        /// Returns how many pairs were written (a multiple of 32).
        #[target_feature(enable = "avx2")]
        pub unsafe fn interleave_avx2(u: *const u8, v: *const u8, d: *mut u8, n: usize) -> usize {
            let m = n & !31;
            let mut i = 0;
            while i < m {
                let a = _mm256_loadu_si256(u.add(i) as *const __m256i);
                let b = _mm256_loadu_si256(v.add(i) as *const __m256i);
                // unpack works per 128-bit lane: fix the lane order after.
                let lo = _mm256_unpacklo_epi8(a, b);
                let hi = _mm256_unpackhi_epi8(a, b);
                _mm256_storeu_si256(d.add(2 * i) as *mut __m256i, _mm256_permute2x128_si256(lo, hi, 0x20));
                _mm256_storeu_si256(d.add(2 * i + 32) as *mut __m256i, _mm256_permute2x128_si256(lo, hi, 0x31));
                i += 32;
            }
            m
        }
    }
}

/// From a decoded frame (tight I420 planes).
pub fn host_from_yuv(f: sm_decode::YuvFrame) -> HostPic {
    HostPic { width: f.width, height: f.height, y: f.y, u: f.u, v: f.v }
}

fn resize_plane(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32, r: &mut fr::Resizer) -> Vec<u8> {
    if sw == dw && sh == dh {
        return src.to_vec();
    }
    let Ok(s) = fr::images::ImageRef::new(sw, sh, src, fr::PixelType::U8) else {
        return vec![0; (dw * dh) as usize];
    };
    let mut d = fr::images::Image::new(dw, dh, fr::PixelType::U8);
    let opts = fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::CatmullRom));
    if r.resize(&s, &mut d, &opts).is_err() {
        return vec![0; (dw * dh) as usize];
    }
    d.into_vec()
}

/// Scale an I420 picture to `w` x `h` (bicubic).
pub fn scale(p: &HostPic, w: u32, h: u32, r: &mut fr::Resizer) -> HostPic {
    let (cw, ch) = p.chroma_dims();
    let (dcw, dch) = (w.div_ceil(2), h.div_ceil(2));
    HostPic {
        width: w,
        height: h,
        y: resize_plane(&p.y, p.width, p.height, w, h, r),
        u: resize_plane(&p.u, cw as u32, ch as u32, dcw, dch, r),
        v: resize_plane(&p.v, cw as u32, ch as u32, dcw, dch, r),
    }
}

/// Size after `scale=w=min(iw,W):h=min(ih,H):force_original_aspect_ratio=decrease`,
/// then rounded down to even (yuv420p needs even dimensions).
pub fn fit_size(iw: u32, ih: u32, tw: u32, th: u32) -> (u32, u32) {
    if iw == 0 || ih == 0 {
        return (tw & !1, th & !1);
    }
    let (mut w, mut h) = (iw.min(tw) as u64, ih.min(th) as u64);
    // force_original_aspect_ratio=decrease (scale_eval.c).
    let ow = h * iw as u64 / ih as u64;
    let oh = w * ih as u64 / iw as u64;
    if ow < w {
        w = ow;
    } else {
        h = oh;
    }
    ((w.max(2) as u32) & !1, (h.max(2) as u32) & !1)
}

/// Scale into `tw` x `th` keeping the aspect ratio (never up), and pad
/// centred with black.
pub fn fit_pad(p: &HostPic, tw: u32, th: u32, r: &mut fr::Resizer) -> HostPic {
    let (w, h) = fit_size(p.width, p.height, tw, th);
    let scaled = if (w, h) == (p.width, p.height) { p.clone() } else { scale(p, w, h, r) };
    if (w, h) == (tw, th) {
        return scaled;
    }
    pad(&scaled, tw, th)
}

fn resize_plane_into(src: &[u8], sw: u32, sh: u32, dst: &mut [u8], dw: u32, dh: u32, r: &mut fr::Resizer) {
    let ok = (|| {
        let s = fr::images::ImageRef::new(sw, sh, src, fr::PixelType::U8).ok()?;
        let mut d = fr::images::Image::from_slice_u8(dw, dh, dst, fr::PixelType::U8).ok()?;
        let opts = fr::ResizeOptions::new().resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::CatmullRom));
        r.resize(&s, &mut d, &opts).ok()
    })();
    if ok.is_none() {
        dst.fill(0);
    }
}

/// [`fit_pad`] for a running pipeline: when the picture is both scaled and
/// padded, the intermediate scaled picture lives in `scratch` and is reused
/// by every following frame instead of being allocated each time.
pub fn fit_pad_pooled(p: &HostPic, tw: u32, th: u32, r: &mut fr::Resizer, scratch: &mut Option<HostPic>) -> HostPic {
    let (w, h) = fit_size(p.width, p.height, tw, th);
    if (w, h) == (tw, th) || (w, h) == (p.width, p.height) {
        return fit_pad(p, tw, th, r);
    }
    let s = match scratch {
        Some(s) if s.width == w && s.height == h => s,
        _ => scratch.insert(HostPic::black(w, h)),
    };
    let (cw, ch) = p.chroma_dims();
    let (dcw, dch) = s.chroma_dims();
    resize_plane_into(&p.y, p.width, p.height, &mut s.y, w, h, r);
    resize_plane_into(&p.u, cw as u32, ch as u32, &mut s.u, dcw as u32, dch as u32, r);
    resize_plane_into(&p.v, cw as u32, ch as u32, &mut s.v, dcw as u32, dch as u32, r);
    pad(s, tw, th)
}

/// `pad=W:H:(ow-iw)/2:(oh-ih)/2:color=black`; x / y rounded down to even
/// as vf_pad does for subsampled chroma.
pub fn pad(p: &HostPic, tw: u32, th: u32) -> HostPic {
    let mut out = HostPic::black(tw, th);
    let x = (tw.saturating_sub(p.width) / 2) & !1;
    let y = (th.saturating_sub(p.height) / 2) & !1;
    let cw = p.width.min(tw) as usize;
    for r in 0..p.height.min(th) as usize {
        let d = (y as usize + r) * tw as usize + x as usize;
        let s = r * p.width as usize;
        out.y[d..d + cw].copy_from_slice(&p.y[s..s + cw]);
    }
    let (pcw, pch) = p.chroma_dims();
    let (ocw, och) = out.chroma_dims();
    let (cx, cy) = (x as usize / 2, y as usize / 2);
    let n = pcw.min(ocw - cx);
    for r in 0..pch.min(och - cy) {
        let d = (cy + r) * ocw + cx;
        let s = r * pcw;
        out.u[d..d + n].copy_from_slice(&p.u[s..s + n]);
        out.v[d..d + n].copy_from_slice(&p.v[s..s + n]);
    }
    out
}

/// One output slot of the CFR scheduler.
#[derive(Debug, PartialEq)]
pub enum Slot<T> {
    /// A new picture at output frame `index`.
    New(T),
    /// The previous picture again.
    Dup,
}

/// Constant-frame-rate scheduler (vf_fps). Input frames in presentation
/// order with times in seconds; output is one [`Slot`] per output frame
/// starting at frame 0.
pub struct Cfr<T> {
    fps: f64,
    /// Next output index to emit.
    next: i64,
    pending: Option<(i64, T)>,
    /// Duplicated / dropped counts, for the log.
    pub dups: u64,
    pub drops: u64,
    /// Most duplicates for one gap (FFmpeg has no limit; this bounds the
    /// work for a wildly broken timestamp to 30 minutes of pictures; the
    /// timeline then continues without the rest of the gap).
    max_fill: i64,
    origin: Option<f64>,
    /// Output slots cut out of capped gaps; later input times move back by
    /// this much so the timeline continues right after the cut.
    shift: i64,
}

impl<T> Cfr<T> {
    pub fn new(fps: u32) -> Self {
        let fps = fps.max(1) as f64;
        Cfr { fps, next: 0, pending: None, dups: 0, drops: 0, max_fill: (fps * 1800.0) as i64, origin: None, shift: 0 }
    }

    fn release(&mut self, upto: i64, out: &mut Vec<Slot<T>>) {
        if let Some((_, pic)) = self.pending.take() {
            out.push(Slot::New(pic));
            self.next += 1;
            let gap = (upto - self.next).max(0);
            let fill = gap.min(self.max_fill);
            for _ in 0..fill {
                out.push(Slot::Dup);
            }
            self.dups += fill as u64;
            self.next += fill;
            self.shift += gap - fill;
        }
    }

    /// Feed one frame at `t` seconds. The first frame defines time zero
    /// (`setpts=PTS-STARTPTS`).
    pub fn push(&mut self, pic: T, t: f64) -> Vec<Slot<T>> {
        let mut out = Vec::new();
        let t0 = *self.origin.get_or_insert(t);
        let raw = ((t - t0) * self.fps).round() as i64;
        let idx = raw - self.shift;
        match &self.pending {
            Some((pidx, _)) if idx <= *pidx => {
                // Same (or earlier) slot: the newer frame replaces it.
                self.drops += 1;
                let p = *pidx;
                self.pending = Some((p, pic));
            }
            Some(_) => {
                self.release(idx, &mut out);
                self.pending = Some(((raw - self.shift).max(self.next), pic));
            }
            None => self.pending = Some((idx.max(self.next), pic)),
        }
        out
    }

    /// End of stream: the last frame, then duplicates up to `end` seconds
    /// after time zero (if given).
    pub fn finish(&mut self, end: Option<f64>) -> Vec<Slot<T>> {
        let mut out = Vec::new();
        let last = self.pending.as_ref().map(|(i, _)| *i + 1).unwrap_or(self.next);
        let upto = end.map(|e| (e * self.fps).round() as i64 - self.shift).unwrap_or(last).max(last);
        self.release(upto, &mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pic(w: u32, h: u32, y: u8) -> HostPic {
        let mut p = HostPic::black(w, h);
        p.y.iter_mut().for_each(|s| *s = y);
        p
    }

    #[test]
    fn range_conversion_matches_swscale_endpoints() {
        let mut p = HostPic { width: 2, height: 2, y: vec![0, 255, 128, 64], u: vec![0], v: vec![255] };
        full_to_tv(&mut p);
        assert_eq!(p.y, vec![16, 235, 126, 71]);
        assert_eq!(p.u, vec![16]);
        assert_eq!(p.v, vec![240]);
    }

    #[test]
    fn vector_kernels_match_scalar() {
        // Every value, at lengths that exercise both the vector body and the tail.
        for len in [1usize, 15, 16, 31, 33, 64, 257, 1000] {
            let src: Vec<u8> = (0..len).map(|i| (i * 7 + len) as u8).collect();
            let all: Vec<u8> = (0..=255u8).cycle().take(len.max(256)).collect();
            for s in [&src, &all] {
                let (mut a, mut b) = (s.clone(), s.clone());
                simd::range_luma(&mut a);
                scalar::range_luma(&mut b);
                assert_eq!(a, b, "luma len {len}");
                let (mut a, mut b) = (s.clone(), s.clone());
                simd::range_chroma(&mut a);
                scalar::range_chroma(&mut b);
                assert_eq!(a, b, "chroma len {len}");
            }
            let v: Vec<u8> = src.iter().map(|x| x.wrapping_mul(3)).collect();
            let mut a = vec![0u8; len * 2 + 3];
            let mut b = a.clone();
            interleave_uv(&src, &v, &mut a);
            scalar::interleave(&src, &v, &mut b);
            assert_eq!(a, b, "interleave len {len}");
        }
    }

    #[test]
    fn fit_size_never_upscales_and_keeps_aspect() {
        assert_eq!(fit_size(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(fit_size(640, 360, 1280, 720), (640, 360));
        assert_eq!(fit_size(1080, 1920, 1920, 1080), (606, 1080));
        assert_eq!(fit_size(1280, 1024, 1280, 720), (900, 720));
    }

    #[test]
    fn pad_centres_picture() {
        let p = pic(4, 2, 200);
        let out = pad(&p, 8, 6);
        assert_eq!(out.width, 8);
        assert_eq!(out.y[2 * 8 + 2], 200);
        assert_eq!(out.y[0], 16);
        assert_eq!(out.y[2 * 8 + 6], 16);
    }

    #[test]
    fn fit_pad_scales_down_then_pads() {
        let mut r = fr::Resizer::new();
        let p = pic(64, 64, 100);
        let out = fit_pad(&p, 64, 32, &mut r);
        assert_eq!((out.width, out.height), (64, 32));
        assert_eq!(out.y[16 * 64 + 32], 100);
        assert_eq!(out.y[16 * 64 + 2], 16);
        // The pooled form gives the same picture, frame after frame.
        let wide = pic(128, 48, 90);
        let want = fit_pad(&wide, 64, 64, &mut r);
        let mut scratch = None;
        for _ in 0..3 {
            assert_eq!(fit_pad_pooled(&wide, 64, 64, &mut r, &mut scratch), want);
        }
        assert!(scratch.is_some());
    }

    fn run(times: &[f64], fps: u32, end: Option<f64>) -> (Vec<Option<usize>>, u64, u64) {
        let mut c = Cfr::new(fps);
        let mut out = Vec::new();
        for (i, t) in times.iter().enumerate() {
            out.extend(c.push(i, *t));
        }
        out.extend(c.finish(end));
        let v = out.into_iter().map(|s| match s { Slot::New(i) => Some(i), Slot::Dup => None }).collect();
        (v, c.dups, c.drops)
    }

    #[test]
    fn cfr_passes_regular_input() {
        let (v, d, x) = run(&[0.0, 0.1, 0.2, 0.3], 10, None);
        assert_eq!(v, vec![Some(0), Some(1), Some(2), Some(3)]);
        assert_eq!((d, x), (0, 0));
    }

    #[test]
    fn cfr_duplicates_gaps_and_drops_doubles() {
        let (v, d, x) = run(&[0.0, 0.3, 0.31, 0.4], 10, None);
        assert_eq!(v, vec![Some(0), None, None, Some(2), Some(3)]);
        assert_eq!((d, x), (2, 1));
    }

    #[test]
    fn cfr_first_frame_is_slot_zero_and_end_pads() {
        let (v, _, _) = run(&[0.5, 0.6], 10, Some(0.5));
        assert_eq!(v.len(), 5);
        assert_eq!(v[0], Some(0));
        assert_eq!(v[1], Some(1));
        assert!(v[2..].iter().all(|s| s.is_none()));
    }

    #[test]
    fn cfr_does_not_fill_huge_gaps() {
        let (v, d, _) = run(&[0.0, 3600.0], 1, None);
        assert_eq!(v.len() as u64, 2 + d);
        assert_eq!(d, 1800);
        // The timeline continues right after the cut: a frame 1 s later
        // is the next slot, not another 1799 duplicates.
        let (v, d, _) = run(&[0.0, 3600.0, 3601.0], 1, None);
        assert_eq!((v.len(), d), (1803, 1800));
        assert_eq!(&v[1801..], &[Some(1), Some(2)]);
    }
}
