//! Runtime CPU feature detection and the x86_64 AVX2 kernels used by the
//! motion compensation, residual add and SAO code paths.
//!
//! Every kernel computes exactly what the scalar code next to its caller
//! computes (integer arithmetic only, same truncation and clamping), so the
//! decoded pictures are bit-identical with or without SIMD. Set the
//! environment variable `SM_HEVC_NOSIMD=1` to force the scalar paths.
//!
//! Algorithms follow FFmpeg libavcodec/x86/hevc_mc.asm, hevc_add_res.asm and
//! hevc_sao.asm (pmaddwd tap pairs, saturating 16-bit averaging, compare
//! based offset selection), LGPL-2.1-or-later.

use std::sync::atomic::{AtomicU8, Ordering};

static AVX2: AtomicU8 = AtomicU8::new(0);

/// True when the AVX2 kernels may be used (detected once, then cached).
#[inline(always)]
pub fn has_avx2() -> bool {
    match AVX2.load(Ordering::Relaxed) {
        2 => true,
        1 => false,
        _ => detect(),
    }
}

#[cold]
fn detect() -> bool {
    #[cfg(target_arch = "x86_64")]
    let v = std::is_x86_feature_detected!("avx2")
        && std::env::var_os("SM_HEVC_NOSIMD").map(|v| v.is_empty() || v == "0").unwrap_or(true);
    #[cfg(not(target_arch = "x86_64"))]
    let v = false;
    AVX2.store(if v { 2 } else { 1 }, Ordering::Relaxed);
    v
}

#[cfg(target_arch = "x86_64")]
pub mod x86 {
    use std::arch::x86_64::*;

    #[inline(always)]
    unsafe fn pack_trunc256(a: __m256i, b: __m256i) -> __m256i {
        // (v as i16) for every i32 lane, then pack without saturation effects
        let a = _mm256_srai_epi32(_mm256_slli_epi32(a, 16), 16);
        let b = _mm256_srai_epi32(_mm256_slli_epi32(b, 16), 16);
        _mm256_packs_epi32(a, b)
    }

    #[inline(always)]
    unsafe fn pack_trunc128(a: __m128i, b: __m128i) -> __m128i {
        let a = _mm_srai_epi32(_mm_slli_epi32(a, 16), 16);
        let b = _mm_srai_epi32(_mm_slli_epi32(b, 16), 16);
        _mm_packs_epi32(a, b)
    }

    #[inline(always)]
    fn tap_pair(f0: i32, f1: i32) -> i32 {
        (f1 << 16) | (f0 & 0xffff)
    }

    /// Iterates `x` over `0..w` in chunks of `n`, the last chunk moved back so
    /// it ends at `w` (it may overlap the previous one). Requires `w >= n`.
    macro_rules! chunks {
        ($w:expr, $n:expr, |$x:ident| $body:block) => {{
            let w = $w;
            let mut xi = 0usize;
            loop {
                let $x = if xi + $n > w { w - $n } else { xi };
                $body
                xi += $n;
                if xi >= w {
                    break;
                }
            }
        }};
    }

    /// Separable FIR pass with `2 * NP` taps:
    /// `dst[y*ds + x] = ((sum_k f[k] * src[y*ss + x + k*step]) >> shift) as i16`.
    /// `step` is 1 for a horizontal pass and the row stride for a vertical one.
    /// Samples are read as i16 (u16 picture samples are below 2^15).
    ///
    /// # Safety
    /// AVX2 must be available and every addressed element must be in bounds.
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn filter<const NP: usize>(
        src: *const i16,
        ss: isize,
        step: isize,
        dst: *mut i16,
        ds: isize,
        w: usize,
        h: usize,
        f: &[i32],
        shift: i32,
    ) {
        let sh = _mm_cvtsi32_si128(shift);
        let mut c = [_mm256_setzero_si256(); 4];
        for p in 0..NP {
            c[p] = _mm256_set1_epi32(tap_pair(f[2 * p], f[2 * p + 1]));
        }
        for y in 0..h as isize {
            let s = src.offset(y * ss);
            let d = dst.offset(y * ds);
            if w >= 16 {
                chunks!(w, 16, |x| {
                    let p = s.add(x);
                    let mut lo = _mm256_setzero_si256();
                    let mut hi = _mm256_setzero_si256();
                    for k in 0..NP {
                        let a = _mm256_loadu_si256(p.offset(2 * k as isize * step) as *const __m256i);
                        let b = _mm256_loadu_si256(p.offset((2 * k as isize + 1) * step) as *const __m256i);
                        lo = _mm256_add_epi32(lo, _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), c[k]));
                        hi = _mm256_add_epi32(hi, _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), c[k]));
                    }
                    let r = pack_trunc256(_mm256_sra_epi32(lo, sh), _mm256_sra_epi32(hi, sh));
                    _mm256_storeu_si256(d.add(x) as *mut __m256i, r);
                });
            } else if w >= 8 {
                chunks!(w, 8, |x| {
                    let p = s.add(x);
                    let mut lo = _mm_setzero_si128();
                    let mut hi = _mm_setzero_si128();
                    for k in 0..NP {
                        let a = _mm_loadu_si128(p.offset(2 * k as isize * step) as *const __m128i);
                        let b = _mm_loadu_si128(p.offset((2 * k as isize + 1) * step) as *const __m128i);
                        let ck = _mm256_castsi256_si128(c[k]);
                        lo = _mm_add_epi32(lo, _mm_madd_epi16(_mm_unpacklo_epi16(a, b), ck));
                        hi = _mm_add_epi32(hi, _mm_madd_epi16(_mm_unpackhi_epi16(a, b), ck));
                    }
                    let r = pack_trunc128(_mm_sra_epi32(lo, sh), _mm_sra_epi32(hi, sh));
                    _mm_storeu_si128(d.add(x) as *mut __m128i, r);
                });
            } else if w >= 4 {
                chunks!(w, 4, |x| {
                    let p = s.add(x);
                    let mut lo = _mm_setzero_si128();
                    for k in 0..NP {
                        let a = _mm_loadl_epi64(p.offset(2 * k as isize * step) as *const __m128i);
                        let b = _mm_loadl_epi64(p.offset((2 * k as isize + 1) * step) as *const __m128i);
                        let ck = _mm256_castsi256_si128(c[k]);
                        lo = _mm_add_epi32(lo, _mm_madd_epi16(_mm_unpacklo_epi16(a, b), ck));
                    }
                    let lo = _mm_sra_epi32(lo, sh);
                    _mm_storel_epi64(d.add(x) as *mut __m128i, pack_trunc128(lo, lo));
                });
            } else {
                for x in 0..w {
                    let p = s.add(x);
                    let mut acc = 0i32;
                    for k in 0..2 * NP {
                        acc += f[k] * *p.offset(k as isize * step) as i32;
                    }
                    *d.add(x) = (acc >> shift) as i16;
                }
            }
        }
    }

    /// `dst[y*ds + x] = (src[y*ss + x] << shift) as i16`
    ///
    /// # Safety
    /// AVX2 must be available and every addressed element must be in bounds.
    #[target_feature(enable = "avx2")]
    pub unsafe fn copy_shift(src: *const i16, ss: isize, dst: *mut i16, ds: isize, w: usize, h: usize, shift: i32) {
        let sh = _mm_cvtsi32_si128(shift);
        for y in 0..h as isize {
            let s = src.offset(y * ss);
            let d = dst.offset(y * ds);
            if w >= 16 {
                chunks!(w, 16, |x| {
                    let v = _mm256_loadu_si256(s.add(x) as *const __m256i);
                    _mm256_storeu_si256(d.add(x) as *mut __m256i, _mm256_sll_epi16(v, sh));
                });
            } else if w >= 8 {
                chunks!(w, 8, |x| {
                    let v = _mm_loadu_si128(s.add(x) as *const __m128i);
                    _mm_storeu_si128(d.add(x) as *mut __m128i, _mm_sll_epi16(v, sh));
                });
            } else if w >= 4 {
                chunks!(w, 4, |x| {
                    let v = _mm_loadl_epi64(s.add(x) as *const __m128i);
                    _mm_storel_epi64(d.add(x) as *mut __m128i, _mm_sll_epi16(v, sh));
                });
            } else {
                for x in 0..w {
                    *d.add(x) = ((*s.add(x) as i32) << shift) as i16;
                }
            }
        }
    }

    /// Uni (`b == None`) or unweighted bi prediction to pixels:
    /// `clamp((a [+ b] + (1 << (shift-1))) >> shift, 0, max)`.
    /// Saturating 16-bit adds give the same result as 32-bit arithmetic
    /// because a saturated sum always lies beyond `max << shift`.
    ///
    /// # Safety
    /// AVX2 must be available and every addressed element must be in bounds.
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn put_pixels(
        dst: *mut u16,
        ds: isize,
        a: *const i16,
        b: Option<*const i16>,
        ss: isize,
        w: usize,
        h: usize,
        shift: i32,
        max: i32,
    ) {
        let sh = _mm_cvtsi32_si128(shift);
        let off = 1i16 << (shift - 1);
        let off256 = _mm256_set1_epi16(off);
        let max256 = _mm256_set1_epi16(max as i16);
        let z256 = _mm256_setzero_si256();
        let off128 = _mm256_castsi256_si128(off256);
        let max128 = _mm256_castsi256_si128(max256);
        let z128 = _mm_setzero_si128();
        for y in 0..h as isize {
            let pa = a.offset(y * ss);
            let pb = b.map(|b| b.offset(y * ss));
            let d = dst.offset(y * ds);
            if w >= 16 {
                chunks!(w, 16, |x| {
                    let mut v = _mm256_loadu_si256(pa.add(x) as *const __m256i);
                    if let Some(pb) = pb {
                        v = _mm256_adds_epi16(v, _mm256_loadu_si256(pb.add(x) as *const __m256i));
                    }
                    v = _mm256_sra_epi16(_mm256_adds_epi16(v, off256), sh);
                    v = _mm256_min_epi16(_mm256_max_epi16(v, z256), max256);
                    _mm256_storeu_si256(d.add(x) as *mut __m256i, v);
                });
            } else if w >= 8 {
                chunks!(w, 8, |x| {
                    let mut v = _mm_loadu_si128(pa.add(x) as *const __m128i);
                    if let Some(pb) = pb {
                        v = _mm_adds_epi16(v, _mm_loadu_si128(pb.add(x) as *const __m128i));
                    }
                    v = _mm_sra_epi16(_mm_adds_epi16(v, off128), sh);
                    v = _mm_min_epi16(_mm_max_epi16(v, z128), max128);
                    _mm_storeu_si128(d.add(x) as *mut __m128i, v);
                });
            } else if w >= 4 {
                chunks!(w, 4, |x| {
                    let mut v = _mm_loadl_epi64(pa.add(x) as *const __m128i);
                    if let Some(pb) = pb {
                        v = _mm_adds_epi16(v, _mm_loadl_epi64(pb.add(x) as *const __m128i));
                    }
                    v = _mm_sra_epi16(_mm_adds_epi16(v, off128), sh);
                    v = _mm_min_epi16(_mm_max_epi16(v, z128), max128);
                    _mm_storel_epi64(d.add(x) as *mut __m128i, v);
                });
            } else {
                for x in 0..w {
                    let mut v = *pa.add(x) as i32;
                    if let Some(pb) = pb {
                        v += *pb.add(x) as i32;
                    }
                    *d.add(x) = ((v + off as i32) >> shift).clamp(0, max) as u16;
                }
            }
        }
    }

    /// `dst = clamp(dst + res, 0, max)` for an n x n block (n >= 4).
    ///
    /// # Safety
    /// AVX2 must be available and every addressed element must be in bounds.
    #[target_feature(enable = "avx2")]
    pub unsafe fn add_residual(dst: *mut u16, stride: isize, res: *const i16, n: usize, max: i32) {
        let max256 = _mm256_set1_epi16(max as i16);
        let z256 = _mm256_setzero_si256();
        let max128 = _mm256_castsi256_si128(max256);
        let z128 = _mm_setzero_si128();
        for y in 0..n {
            let d = dst.offset(y as isize * stride);
            let r = res.add(y * n);
            if n >= 16 {
                let mut x = 0;
                while x < n {
                    let v = _mm256_adds_epi16(
                        _mm256_loadu_si256(d.add(x) as *const __m256i),
                        _mm256_loadu_si256(r.add(x) as *const __m256i),
                    );
                    let v = _mm256_min_epi16(_mm256_max_epi16(v, z256), max256);
                    _mm256_storeu_si256(d.add(x) as *mut __m256i, v);
                    x += 16;
                }
            } else if n == 8 {
                let v = _mm_adds_epi16(_mm_loadu_si128(d as *const __m128i), _mm_loadu_si128(r as *const __m128i));
                let v = _mm_min_epi16(_mm_max_epi16(v, z128), max128);
                _mm_storeu_si128(d as *mut __m128i, v);
            } else {
                let v = _mm_adds_epi16(_mm_loadl_epi64(d as *const __m128i), _mm_loadl_epi64(r as *const __m128i));
                let v = _mm_min_epi16(_mm_max_epi16(v, z128), max128);
                _mm_storel_epi64(d as *mut __m128i, v);
            }
        }
    }

    /// In-register transpose of an 8x8 block of 16-bit samples.
    #[inline(always)]
    unsafe fn transpose8(r: &mut [__m128i; 8]) {
        let a0 = _mm_unpacklo_epi16(r[0], r[1]);
        let a1 = _mm_unpackhi_epi16(r[0], r[1]);
        let a2 = _mm_unpacklo_epi16(r[2], r[3]);
        let a3 = _mm_unpackhi_epi16(r[2], r[3]);
        let a4 = _mm_unpacklo_epi16(r[4], r[5]);
        let a5 = _mm_unpackhi_epi16(r[4], r[5]);
        let a6 = _mm_unpacklo_epi16(r[6], r[7]);
        let a7 = _mm_unpackhi_epi16(r[6], r[7]);
        let b0 = _mm_unpacklo_epi32(a0, a2);
        let b1 = _mm_unpackhi_epi32(a0, a2);
        let b2 = _mm_unpacklo_epi32(a1, a3);
        let b3 = _mm_unpackhi_epi32(a1, a3);
        let b4 = _mm_unpacklo_epi32(a4, a6);
        let b5 = _mm_unpackhi_epi32(a4, a6);
        let b6 = _mm_unpacklo_epi32(a5, a7);
        let b7 = _mm_unpackhi_epi32(a5, a7);
        r[0] = _mm_unpacklo_epi64(b0, b4);
        r[1] = _mm_unpackhi_epi64(b0, b4);
        r[2] = _mm_unpacklo_epi64(b1, b5);
        r[3] = _mm_unpackhi_epi64(b1, b5);
        r[4] = _mm_unpacklo_epi64(b2, b6);
        r[5] = _mm_unpackhi_epi64(b2, b6);
        r[6] = _mm_unpacklo_epi64(b3, b7);
        r[7] = _mm_unpackhi_epi64(b3, b7);
    }

    #[inline(always)]
    unsafe fn clip3(v: __m128i, lo: __m128i, hi: __m128i) -> __m128i {
        _mm_min_epi16(_mm_max_epi16(v, lo), hi)
    }

    /// hevc_loop_filter_luma for one 8-line edge segment pair (two groups of
    /// four lines with their own tc / no_p / no_q), the same arithmetic as
    /// filter.rs `loop_filter_luma` on eight lanes. Valid for bit depths up
    /// to 10 (all intermediates fit in 16 bits).
    ///
    /// # Safety
    /// AVX2 must be available and the 8x8 sample neighbourhood of the edge
    /// (four samples on each side) must be in bounds.
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn loop_filter_luma(
        pix: *mut u16,
        xs: isize,
        ys: isize,
        beta: i32,
        tc_in: [i32; 2],
        no_p: [bool; 2],
        no_q: [bool; 2],
        bd: u32,
    ) {
        let mut v = [_mm_setzero_si128(); 8];
        let vertical = xs == 1;
        if vertical {
            for (i, r) in v.iter_mut().enumerate() {
                *r = _mm_loadu_si128(pix.offset(i as isize * ys - 4) as *const __m128i);
            }
            transpose8(&mut v);
        } else {
            for (k, r) in v.iter_mut().enumerate() {
                *r = _mm_loadu_si128(pix.offset((k as isize - 4) * xs) as *const __m128i);
            }
        }
        let [p3, p2, p1, p0, q0, q1, q2, q3] = v;
        let beta = beta << (bd - 8);
        let dp = _mm_abs_epi16(_mm_add_epi16(_mm_sub_epi16(p2, _mm_slli_epi16(p1, 1)), p0));
        let dq = _mm_abs_epi16(_mm_add_epi16(_mm_sub_epi16(q2, _mm_slli_epi16(q1, 1)), q0));
        let s1 = _mm_add_epi16(_mm_abs_epi16(_mm_sub_epi16(p3, p0)), _mm_abs_epi16(_mm_sub_epi16(q3, q0)));
        let s2 = _mm_abs_epi16(_mm_sub_epi16(p0, q0));
        let mut a_dp = [0i16; 8];
        let mut a_dq = [0i16; 8];
        let mut a_s1 = [0i16; 8];
        let mut a_s2 = [0i16; 8];
        _mm_storeu_si128(a_dp.as_mut_ptr() as *mut __m128i, dp);
        _mm_storeu_si128(a_dq.as_mut_ptr() as *mut __m128i, dq);
        _mm_storeu_si128(a_s1.as_mut_ptr() as *mut __m128i, s1);
        _mm_storeu_si128(a_s2.as_mut_ptr() as *mut __m128i, s2);
        // per-lane controls
        let mut strong = [0i16; 8];
        let mut weak = [0i16; 8];
        let mut tcl = [0i16; 8];
        let mut mp = [0i16; 8]; // p side may be modified
        let mut mq = [0i16; 8];
        let mut mp1 = [0i16; 8]; // weak filter may modify p1
        let mut mq1 = [0i16; 8];
        let mut any = false;
        for j in 0..2 {
            let (l0, l3) = (4 * j, 4 * j + 3);
            let (dp0, dq0) = (a_dp[l0] as i32, a_dq[l0] as i32);
            let (dp3, dq3) = (a_dp[l3] as i32, a_dq[l3] as i32);
            let d0 = dp0 + dq0;
            let d3 = dp3 + dq3;
            if d0 + d3 >= beta {
                continue;
            }
            any = true;
            let tc = tc_in[j] << (bd - 8);
            let beta_3 = beta >> 3;
            let beta_2 = beta >> 2;
            let tc25 = (tc * 5 + 1) >> 1;
            let is_strong = (a_s1[l0] as i32) < beta_3
                && (a_s2[l0] as i32) < tc25
                && (a_s1[l3] as i32) < beta_3
                && (a_s2[l3] as i32) < tc25
                && (d0 << 1) < beta_2
                && (d3 << 1) < beta_2;
            let side = (beta + (beta >> 1)) >> 3;
            for l in l0..l0 + 4 {
                tcl[l] = tc as i16;
                mp[l] = if no_p[j] { 0 } else { -1 };
                mq[l] = if no_q[j] { 0 } else { -1 };
                if is_strong {
                    strong[l] = -1;
                } else {
                    weak[l] = -1;
                    mp1[l] = if dp0 + dp3 < side { -1 } else { 0 };
                    mq1[l] = if dq0 + dq3 < side { -1 } else { 0 };
                }
            }
        }
        if !any {
            return;
        }
        let ld = |a: &[i16; 8]| _mm_loadu_si128(a.as_ptr() as *const __m128i);
        let (strong, weak, tc) = (ld(&strong), ld(&weak), ld(&tcl));
        let (mp, mq) = (ld(&mp), ld(&mq));
        let (mp1, mq1) = (_mm_and_si128(ld(&mp1), mp), _mm_and_si128(ld(&mq1), mq));
        let zero = _mm_setzero_si128();
        let maxv = _mm_set1_epi16(((1i32 << bd) - 1) as i16);
        let add = |a: __m128i, b: __m128i| _mm_add_epi16(a, b);
        let sub = |a: __m128i, b: __m128i| _mm_sub_epi16(a, b);
        let x2 = |a: __m128i| _mm_slli_epi16(a, 1);

        // strong filter
        let tc2 = x2(tc);
        let ntc2 = sub(zero, tc2);
        let c4 = _mm_set1_epi16(4);
        let c2 = _mm_set1_epi16(2);
        let st = |x: __m128i, avg: __m128i| add(x, clip3(sub(avg, x), ntc2, tc2));
        let sp0 = st(p0, _mm_srai_epi16(add(add(add(p2, x2(p1)), add(x2(p0), x2(q0))), add(q1, c4)), 3));
        let sp1 = st(p1, _mm_srai_epi16(add(add(add(p2, p1), add(p0, q0)), c2), 2));
        let sp2 = st(p2, _mm_srai_epi16(add(add(add(x2(p3), add(x2(p2), p2)), add(p1, p0)), add(q0, c4)), 3));
        let sq0 = st(q0, _mm_srai_epi16(add(add(add(p1, x2(p0)), add(x2(q0), x2(q1))), add(q2, c4)), 3));
        let sq1 = st(q1, _mm_srai_epi16(add(add(add(p0, q0), add(q1, q2)), c2), 2));
        let sq2 = st(q2, _mm_srai_epi16(add(add(add(x2(q3), add(x2(q2), q2)), add(q1, q0)), add(p0, c4)), 3));

        // weak filter
        let dqp0 = sub(q0, p0);
        let dqp1 = sub(q1, p1);
        let delta0 = _mm_srai_epi16(
            add(sub(add(_mm_slli_epi16(dqp0, 3), dqp0), add(x2(dqp1), dqp1)), _mm_set1_epi16(8)),
            4,
        );
        let tc10 = _mm_mullo_epi16(tc, _mm_set1_epi16(10));
        let wcond = _mm_and_si128(weak, _mm_cmpgt_epi16(tc10, _mm_abs_epi16(delta0)));
        let ntc = sub(zero, tc);
        let d = clip3(delta0, ntc, tc);
        let wp0 = clip3(add(p0, d), zero, maxv);
        let wq0 = clip3(sub(q0, d), zero, maxv);
        let tc_2 = _mm_srai_epi16(tc, 1);
        let ntc_2 = sub(zero, tc_2);
        let one = _mm_set1_epi16(1);
        let dp1 = clip3(_mm_srai_epi16(add(sub(_mm_srai_epi16(add(add(p2, p0), one), 1), p1), d), 1), ntc_2, tc_2);
        let dq1 = clip3(_mm_srai_epi16(sub(sub(_mm_srai_epi16(add(add(q2, q0), one), 1), q1), d), 1), ntc_2, tc_2);
        let wp1 = clip3(add(p1, dp1), zero, maxv);
        let wq1 = clip3(add(q1, dq1), zero, maxv);

        let sel = |orig: __m128i, s: __m128i, smask: __m128i, w: __m128i, wmask: __m128i| {
            _mm_blendv_epi8(_mm_blendv_epi8(orig, w, wmask), s, smask)
        };
        let sp = _mm_and_si128(strong, mp);
        let sq = _mm_and_si128(strong, mq);
        let wp = _mm_and_si128(wcond, mp);
        let wq = _mm_and_si128(wcond, mq);
        let np0 = sel(p0, sp0, sp, wp0, wp);
        let np1 = sel(p1, sp1, sp, wp1, _mm_and_si128(wcond, mp1));
        let np2 = _mm_blendv_epi8(p2, sp2, sp);
        let nq0 = sel(q0, sq0, sq, wq0, wq);
        let nq1 = sel(q1, sq1, sq, wq1, _mm_and_si128(wcond, mq1));
        let nq2 = _mm_blendv_epi8(q2, sq2, sq);

        if vertical {
            let mut o = [p3, np2, np1, np0, nq0, nq1, nq2, q3];
            transpose8(&mut o);
            for (i, r) in o.iter().enumerate() {
                _mm_storeu_si128(pix.offset(i as isize * ys - 4) as *mut __m128i, *r);
            }
        } else {
            let o = [np2, np1, np0, nq0, nq1, nq2];
            for (k, r) in o.iter().enumerate() {
                _mm_storeu_si128(pix.offset((k as isize - 3) * xs) as *mut __m128i, *r);
            }
        }
    }

    /// SAO band offset over `n` samples of one row: `table` holds the
    /// offsets of the four bands starting at `band_pos`.
    ///
    /// # Safety
    /// AVX2 must be available, `src` and `dst` must not overlap and hold `n`
    /// samples.
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn sao_band(
        dst: *mut u16,
        src: *const u16,
        n: usize,
        band_pos: i32,
        offs: &[i32; 4],
        band_shift: i32,
        max: i32,
    ) {
        let sh = _mm_cvtsi32_si128(band_shift);
        let mut pos = [_mm256_setzero_si256(); 4];
        let mut off = [_mm256_setzero_si256(); 4];
        for k in 0..4 {
            pos[k] = _mm256_set1_epi16(((k as i32 + band_pos) & 31) as i16);
            off[k] = _mm256_set1_epi16(offs[k] as i16);
        }
        let max256 = _mm256_set1_epi16(max as i16);
        let z256 = _mm256_setzero_si256();
        if n >= 16 {
            chunks!(n, 16, |x| {
                let s = _mm256_loadu_si256(src.add(x) as *const __m256i);
                let band = _mm256_srl_epi16(s, sh);
                let mut o = _mm256_and_si256(_mm256_cmpeq_epi16(band, pos[0]), off[0]);
                for k in 1..4 {
                    o = _mm256_add_epi16(o, _mm256_and_si256(_mm256_cmpeq_epi16(band, pos[k]), off[k]));
                }
                let v = _mm256_min_epi16(_mm256_max_epi16(_mm256_add_epi16(s, o), z256), max256);
                _mm256_storeu_si256(dst.add(x) as *mut __m256i, v);
            });
        } else {
            for x in 0..n {
                let s = *src.add(x) as i32;
                let b = (s >> band_shift) & 31;
                let mut o = 0;
                for k in 0..4 {
                    if (k as i32 + band_pos) & 31 == b {
                        o = offs[k];
                    }
                }
                *dst.add(x) = (s + o).clamp(0, max) as u16;
            }
        }
    }

    /// SAO edge offset over `n` samples of one row; the two neighbours of
    /// sample `x` are at `x + oa` and `x + ob`. `t[e]` is the offset for
    /// edge index `e = 2 + sign(s - a) + sign(s - b)` (t[2] is 0).
    ///
    /// # Safety
    /// AVX2 must be available, `src` and `dst` must not overlap, and the
    /// samples and their neighbours must be in bounds.
    #[target_feature(enable = "avx2")]
    pub unsafe fn sao_edge(dst: *mut u16, src: *const u16, n: usize, oa: isize, ob: isize, t: &[i32; 5], max: i32) {
        let src = src as *const i16;
        let tv = [
            _mm256_set1_epi16(t[0] as i16),
            _mm256_set1_epi16(t[1] as i16),
            _mm256_set1_epi16(t[3] as i16),
            _mm256_set1_epi16(t[4] as i16),
        ];
        let e0 = _mm256_set1_epi16(-2);
        let e1 = _mm256_set1_epi16(-1);
        let e3 = _mm256_set1_epi16(1);
        let e4 = _mm256_set1_epi16(2);
        let max256 = _mm256_set1_epi16(max as i16);
        let z256 = _mm256_setzero_si256();
        if n >= 16 {
            chunks!(n, 16, |x| {
                let p = src.add(x);
                let s = _mm256_loadu_si256(p as *const __m256i);
                let a = _mm256_loadu_si256(p.offset(oa) as *const __m256i);
                let b = _mm256_loadu_si256(p.offset(ob) as *const __m256i);
                // sign(s - a) = (a > s) - (s > a) with compare masks of -1
                let sa = _mm256_sub_epi16(_mm256_cmpgt_epi16(a, s), _mm256_cmpgt_epi16(s, a));
                let sb = _mm256_sub_epi16(_mm256_cmpgt_epi16(b, s), _mm256_cmpgt_epi16(s, b));
                let e = _mm256_add_epi16(sa, sb); // edge index - 2
                let mut o = _mm256_and_si256(_mm256_cmpeq_epi16(e, e0), tv[0]);
                o = _mm256_add_epi16(o, _mm256_and_si256(_mm256_cmpeq_epi16(e, e1), tv[1]));
                o = _mm256_add_epi16(o, _mm256_and_si256(_mm256_cmpeq_epi16(e, e3), tv[2]));
                o = _mm256_add_epi16(o, _mm256_and_si256(_mm256_cmpeq_epi16(e, e4), tv[3]));
                let v = _mm256_min_epi16(_mm256_max_epi16(_mm256_add_epi16(s, o), z256), max256);
                _mm256_storeu_si256(dst.add(x) as *mut __m256i, v);
            });
        } else {
            for x in 0..n {
                let p = src.add(x);
                let s = *p as i32;
                let a = *p.offset(oa) as i32;
                let b = *p.offset(ob) as i32;
                let e = 2 + (s > a) as i32 - (s < a) as i32 + (s > b) as i32 - (s < b) as i32;
                *dst.add(x) = (s + t[e as usize]).clamp(0, max) as u16;
            }
        }
    }
}
