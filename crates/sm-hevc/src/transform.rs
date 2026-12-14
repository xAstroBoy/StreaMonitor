//! Inverse transforms, transform-skip dequant, RDPCM and residual add.
//!
//! Ported from FFmpeg libavcodec/hevc/dsp_template.c and dsp.c
//! (LGPL-2.1-or-later).

#[rustfmt::skip]
pub static TRANSFORM: [[i8; 32]; 32] = [
[64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64,64],
[90,90,88,85,82,78,73,67,61,54,46,38,31,22,13,4,-4,-13,-22,-31,-38,-46,-54,-61,-67,-73,-78,-82,-85,-88,-90,-90],
[90,87,80,70,57,43,25,9,-9,-25,-43,-57,-70,-80,-87,-90,-90,-87,-80,-70,-57,-43,-25,-9,9,25,43,57,70,80,87,90],
[90,82,67,46,22,-4,-31,-54,-73,-85,-90,-88,-78,-61,-38,-13,13,38,61,78,88,90,85,73,54,31,4,-22,-46,-67,-82,-90],
[89,75,50,18,-18,-50,-75,-89,-89,-75,-50,-18,18,50,75,89,89,75,50,18,-18,-50,-75,-89,-89,-75,-50,-18,18,50,75,89],
[88,67,31,-13,-54,-82,-90,-78,-46,-4,38,73,90,85,61,22,-22,-61,-85,-90,-73,-38,4,46,78,90,82,54,13,-31,-67,-88],
[87,57,9,-43,-80,-90,-70,-25,25,70,90,80,43,-9,-57,-87,-87,-57,-9,43,80,90,70,25,-25,-70,-90,-80,-43,9,57,87],
[85,46,-13,-67,-90,-73,-22,38,82,88,54,-4,-61,-90,-78,-31,31,78,90,61,4,-54,-88,-82,-38,22,73,90,67,13,-46,-85],
[83,36,-36,-83,-83,-36,36,83,83,36,-36,-83,-83,-36,36,83,83,36,-36,-83,-83,-36,36,83,83,36,-36,-83,-83,-36,36,83],
[82,22,-54,-90,-61,13,78,85,31,-46,-90,-67,4,73,88,38,-38,-88,-73,-4,67,90,46,-31,-85,-78,-13,61,90,54,-22,-82],
[80,9,-70,-87,-25,57,90,43,-43,-90,-57,25,87,70,-9,-80,-80,-9,70,87,25,-57,-90,-43,43,90,57,-25,-87,-70,9,80],
[78,-4,-82,-73,13,85,67,-22,-88,-61,31,90,54,-38,-90,-46,46,90,38,-54,-90,-31,61,88,22,-67,-85,-13,73,82,4,-78],
[75,-18,-89,-50,50,89,18,-75,-75,18,89,50,-50,-89,-18,75,75,-18,-89,-50,50,89,18,-75,-75,18,89,50,-50,-89,-18,75],
[73,-31,-90,-22,78,67,-38,-90,-13,82,61,-46,-88,-4,85,54,-54,-85,4,88,46,-61,-82,13,90,38,-67,-78,22,90,31,-73],
[70,-43,-87,9,90,25,-80,-57,57,80,-25,-90,-9,87,43,-70,-70,43,87,-9,-90,-25,80,57,-57,-80,25,90,9,-87,-43,70],
[67,-54,-78,38,85,-22,-90,4,90,13,-88,-31,82,46,-73,-61,61,73,-46,-82,31,88,-13,-90,-4,90,22,-85,-38,78,54,-67],
[64,-64,-64,64,64,-64,-64,64,64,-64,-64,64,64,-64,-64,64,64,-64,-64,64,64,-64,-64,64,64,-64,-64,64,64,-64,-64,64],
[61,-73,-46,82,31,-88,-13,90,-4,-90,22,85,-38,-78,54,67,-67,-54,78,38,-85,-22,90,4,-90,13,88,-31,-82,46,73,-61],
[57,-80,-25,90,-9,-87,43,70,-70,-43,87,9,-90,25,80,-57,-57,80,25,-90,9,87,-43,-70,70,43,-87,-9,90,-25,-80,57],
[54,-85,-4,88,-46,-61,82,13,-90,38,67,-78,-22,90,-31,-73,73,31,-90,22,78,-67,-38,90,-13,-82,61,46,-88,4,85,-54],
[50,-89,18,75,-75,-18,89,-50,-50,89,-18,-75,75,18,-89,50,50,-89,18,75,-75,-18,89,-50,-50,89,-18,-75,75,18,-89,50],
[46,-90,38,54,-90,31,61,-88,22,67,-85,13,73,-82,4,78,-78,-4,82,-73,-13,85,-67,-22,88,-61,-31,90,-54,-38,90,-46],
[43,-90,57,25,-87,70,9,-80,80,-9,-70,87,-25,-57,90,-43,-43,90,-57,-25,87,-70,-9,80,-80,9,70,-87,25,57,-90,43],
[38,-88,73,-4,-67,90,-46,-31,85,-78,13,61,-90,54,22,-82,82,-22,-54,90,-61,-13,78,-85,31,46,-90,67,4,-73,88,-38],
[36,-83,83,-36,-36,83,-83,36,36,-83,83,-36,-36,83,-83,36,36,-83,83,-36,-36,83,-83,36,36,-83,83,-36,-36,83,-83,36],
[31,-78,90,-61,4,54,-88,82,-38,-22,73,-90,67,-13,-46,85,-85,46,13,-67,90,-73,22,38,-82,88,-54,-4,61,-90,78,-31],
[25,-70,90,-80,43,9,-57,87,-87,57,-9,-43,80,-90,70,-25,-25,70,-90,80,-43,-9,57,-87,87,-57,9,43,-80,90,-70,25],
[22,-61,85,-90,73,-38,-4,46,-78,90,-82,54,-13,-31,67,-88,88,-67,31,13,-54,82,-90,78,-46,4,38,-73,90,-85,61,-22],
[18,-50,75,-89,89,-75,50,-18,-18,50,-75,89,-89,75,-50,18,18,-50,75,-89,89,-75,50,-18,-18,50,-75,89,-89,75,-50,18],
[13,-38,61,-78,88,-90,85,-73,54,-31,4,22,-46,67,-82,90,-90,82,-67,46,-22,-4,31,-54,73,-85,90,-88,78,-61,38,-13],
[9,-25,43,-57,70,-80,87,-90,90,-87,80,-70,57,-43,25,-9,-9,25,-43,57,-70,80,-87,90,-90,87,-80,70,-57,43,-25,9],
[4,-13,22,-31,38,-46,54,-61,67,-73,78,-82,85,-88,90,-90,90,-90,88,-85,82,-78,73,-67,61,-54,46,-38,31,-22,13,-4],
];

#[inline(always)]
fn clip16(v: i32) -> i16 {
    v.clamp(-32768, 32767) as i16
}

/// One 1-D inverse transform of size `n` (4, 8, 16, 32) using the
/// even/odd decomposition. `src[j * s]` are the inputs; `end` bounds the
/// odd sums (inputs at or beyond `end` are zero).
#[cfg(test)]
fn tr(n: usize, src: &[i16], base: usize, s: usize, out: &mut [i32; 32]) {
    if n == 4 {
        let x0 = src[base] as i32;
        let x1 = src[base + s] as i32;
        let x2 = src[base + 2 * s] as i32;
        let x3 = src[base + 3 * s] as i32;
        let e0 = 64 * x0 + 64 * x2;
        let e1 = 64 * x0 - 64 * x2;
        let o0 = 83 * x1 + 36 * x3;
        let o1 = 36 * x1 - 83 * x3;
        out[0] = e0 + o0;
        out[1] = e1 + o1;
        out[2] = e1 - o1;
        out[3] = e0 - o0;
        return;
    }
    let half = n / 2;
    let step = 32 / n; // row stride into TRANSFORM for odd rows
    let mut o = [0i32; 16];
    for j in (1..n).step_by(2) {
        let v = src[base + j * s] as i32;
        if v != 0 {
            let row = &TRANSFORM[j * step];
            for i in 0..half {
                o[i] += row[i] as i32 * v;
            }
        }
    }
    let mut e = [0i32; 32];
    tr(half, src, base, 2 * s, &mut e);
    for i in 0..half {
        out[i] = e[i] + o[i];
        out[n - 1 - i] = e[i] - o[i];
    }
}

/// Reference inverse DCT (one 1-D transform per column, then per row),
/// kept for the tests.
#[cfg(test)]
fn idct_ref(coeffs: &mut [i16], log2: u32, bit_depth: u32) {
    let n = 1usize << log2;
    let mut out = [0i32; 32];
    let shift = 7;
    let add = 1 << (shift - 1);
    for i in 0..n {
        tr(n, coeffs, i, n, &mut out);
        for k in 0..n {
            coeffs[i + k * n] = clip16((out[k] + add) >> shift);
        }
    }
    let shift = 20 - bit_depth as i32;
    let add = 1 << (shift - 1);
    for r in 0..n {
        tr(n, coeffs, r * n, 1, &mut out);
        for k in 0..n {
            coeffs[r * n + k] = clip16((out[k] + add) >> shift);
        }
    }
}

/// One 1-D inverse transform applied to every column of an `N`x`N` block at
/// once: `out[k][c] = clip16((sum_j T[j][k] * inp[j][c] + add) >> shift)`,
/// computed with one even/odd split (`out[N-1-k] = E_k - O_k`). Rows
/// `j >= lim` of `inp` are zero and skipped. The inner loops run over the
/// columns, so they vectorize. Integer sums are exact, so the result equals
/// the recursive butterfly of `tr`.
#[inline(always)]
fn idct_cols<const N: usize>(inp: &[i16], lim: usize, shift: i32, out: &mut [i16]) {
    let step = 32 / N;
    let add = 1i32 << (shift - 1);
    let inp = &inp[..N * N];
    let out = &mut out[..N * N];
    for k in 0..N / 2 {
        let mut e = [0i32; N];
        let mut o = [0i32; N];
        let mut j = 0;
        while j < lim {
            let t = TRANSFORM[j * step][k] as i32;
            let r: &[i16; N] = inp[j * N..j * N + N].try_into().unwrap();
            for c in 0..N {
                e[c] += t * r[c] as i32;
            }
            j += 2;
        }
        let mut j = 1;
        while j < lim {
            let t = TRANSFORM[j * step][k] as i32;
            let r: &[i16; N] = inp[j * N..j * N + N].try_into().unwrap();
            for c in 0..N {
                o[c] += t * r[c] as i32;
            }
            j += 2;
        }
        let (lo, hi) = out.split_at_mut((N - 1 - k) * N);
        let a: &mut [i16; N] = (&mut lo[k * N..k * N + N]).try_into().unwrap();
        let b: &mut [i16; N] = (&mut hi[..N]).try_into().unwrap();
        for c in 0..N {
            a[c] = clip16((e[c] + o[c] + add) >> shift);
            b[c] = clip16((e[c] - o[c] + add) >> shift);
        }
    }
}

#[inline(always)]
fn transpose<const N: usize>(src: &[i16], dst: &mut [i16]) {
    let src = &src[..N * N];
    let dst = &mut dst[..N * N];
    for r in 0..N {
        for c in 0..N {
            dst[c * N + r] = src[r * N + c];
        }
    }
}

#[inline(always)]
fn idct_n<const N: usize>(coeffs: &mut [i16], bit_depth: u32, a: &mut [i16], b: &mut [i16]) {
    let coeffs = &mut coeffs[..N * N];
    // last non-zero row / column + 1
    let mut rows = 0;
    let mut cols_mask = [0i16; N];
    for r in 0..N {
        let row: &[i16; N] = coeffs[r * N..r * N + N].try_into().unwrap();
        let mut any = 0i16;
        for c in 0..N {
            any |= row[c];
            cols_mask[c] |= row[c];
        }
        if any != 0 {
            rows = r + 1;
        }
    }
    let cols = cols_mask.iter().rposition(|&v| v != 0).map_or(0, |c| c + 1);
    // column transforms (vertical), then the row transforms done as column
    // transforms of the transposed block
    idct_cols::<N>(coeffs, rows, 7, a);
    transpose::<N>(a, b);
    idct_cols::<N>(b, cols, 20 - bit_depth as i32, a);
    transpose::<N>(a, coeffs);
}

#[inline(always)]
fn idct_sized(coeffs: &mut [i16], log2: u32, bit_depth: u32) {
    match log2 {
        2 => idct_n::<4>(coeffs, bit_depth, &mut [0; 16], &mut [0; 16]),
        3 => idct_n::<8>(coeffs, bit_depth, &mut [0; 64], &mut [0; 64]),
        4 => idct_n::<16>(coeffs, bit_depth, &mut [0; 256], &mut [0; 256]),
        _ => idct_n::<32>(coeffs, bit_depth, &mut [0; 1024], &mut [0; 1024]),
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(unsafe_code)]
unsafe fn idct_avx2(coeffs: &mut [i16], log2: u32, bit_depth: u32) {
    idct_sized(coeffs, log2, bit_depth)
}

/// Inverse DCT of a `n`x`n` block in place (8.6.4.2).
#[allow(unsafe_code)]
pub fn idct(coeffs: &mut [i16], log2: u32, bit_depth: u32) {
    #[cfg(target_arch = "x86_64")]
    if crate::simd::has_avx2() {
        // SAFETY: AVX2 is available; the function body is safe code.
        unsafe { idct_avx2(coeffs, log2, bit_depth) };
        return;
    }
    idct_sized(coeffs, log2, bit_depth)
}

pub fn idct_dc(coeffs: &mut [i16], log2: u32, bit_depth: u32) {
    let n = 1usize << log2;
    let shift = 14 - bit_depth as i32;
    let add = 1 << (shift - 1);
    let c = ((((coeffs[0] as i32) + 1) >> 1) + add) >> shift;
    for v in coeffs[..n * n].iter_mut() {
        *v = c as i16;
    }
}

/// 4x4 inverse DST for intra luma (8.6.4.2, trType 1).
pub fn transform_4x4_luma(coeffs: &mut [i16], bit_depth: u32) {
    fn tr4(c: &mut [i16], b: usize, s: usize, shift: i32) {
        let add = 1 << (shift - 1);
        let s0 = c[b] as i32;
        let s1 = c[b + s] as i32;
        let s2 = c[b + 2 * s] as i32;
        let s3 = c[b + 3 * s] as i32;
        let c0 = s0 + s2;
        let c1 = s2 + s3;
        let c2 = s0 - s3;
        let c3 = 74 * s1;
        let d2 = 74 * (s0 - s2 + s3);
        let d0 = 29 * c0 + 55 * c1 + c3;
        let d1 = 55 * c2 - 29 * c1 + c3;
        let d3 = 55 * c0 + 29 * c2 - c3;
        c[b] = clip16((d0 + add) >> shift);
        c[b + s] = clip16((d1 + add) >> shift);
        c[b + 2 * s] = clip16((d2 + add) >> shift);
        c[b + 3 * s] = clip16((d3 + add) >> shift);
    }
    for i in 0..4 {
        tr4(coeffs, i, 4, 7);
    }
    let shift = 20 - bit_depth as i32;
    for i in 0..4 {
        tr4(coeffs, i * 4, 1, shift);
    }
}

/// Transform-skip scaling (FFmpeg `dequant`).
pub fn dequant(coeffs: &mut [i16], log2: u32, bit_depth: u32) {
    let shift = 15 - bit_depth as i32 - log2 as i32;
    let n = 1usize << log2;
    if bit_depth <= 9 || shift > 0 {
        let off = 1i32 << (shift - 1);
        for v in coeffs[..n * n].iter_mut() {
            *v = ((*v as i32 + off) >> shift) as i16;
        }
    } else if bit_depth > 10 && shift < 0 {
        for v in coeffs[..n * n].iter_mut() {
            *v = ((*v as u16 as i32) << -shift) as i16;
        }
    }
}

pub fn transform_rdpcm(coeffs: &mut [i16], log2: u32, vertical: bool) {
    let n = 1usize << log2;
    if vertical {
        for y in 1..n {
            for x in 0..n {
                coeffs[y * n + x] = coeffs[y * n + x].wrapping_add(coeffs[(y - 1) * n + x]);
            }
        }
    } else {
        for y in 0..n {
            for x in 1..n {
                coeffs[y * n + x] = coeffs[y * n + x].wrapping_add(coeffs[y * n + x - 1]);
            }
        }
    }
}

#[inline]
#[allow(unsafe_code)]
pub fn add_residual(dst: &mut [u16], off: usize, stride: usize, res: &[i16], n: usize, max: i32) {
    #[cfg(target_arch = "x86_64")]
    if n >= 4 && crate::simd::has_avx2() {
        assert!(off + (n - 1) * stride + n <= dst.len() && res.len() >= n * n);
        // SAFETY: AVX2 is available and the assert bounds every access.
        unsafe { crate::simd::x86::add_residual(dst.as_mut_ptr().add(off), stride as isize, res.as_ptr(), n, max) };
        return;
    }
    for y in 0..n {
        let row = &mut dst[off + y * stride..off + y * stride + n];
        let r = &res[y * n..y * n + n];
        for x in 0..n {
            row[x] = (row[x] as i32 + r[x] as i32).clamp(0, max) as u16;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dc_only_idct_matches_dc_path() {
        for log2 in 2..=5 {
            let n = 1 << log2;
            for dc in [-300i16, -1, 1, 64, 1000] {
                let mut a = vec![0i16; n * n];
                a[0] = dc;
                let mut b = a.clone();
                idct(&mut a, log2, 8);
                idct_dc(&mut b, log2, 8);
                assert_eq!(a, b, "log2 {log2} dc {dc}");
            }
        }
    }

    #[test]
    fn idct_matches_reference() {
        let mut seed = 0x1234_5678u32;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for log2 in 2..=5u32 {
            let n = 1usize << log2;
            for iter in 0..400 {
                let mut a = vec![0i16; n * n];
                // sparse low-frequency blocks, dense blocks and extremes
                let lim = 1 + (rnd() as usize % n);
                for y in 0..lim {
                    for x in 0..lim {
                        if iter % 3 == 0 || rnd() % 3 == 0 {
                            a[y * n + x] = match iter % 5 {
                                0 => (rnd() as i16),
                                1 => if rnd() & 1 == 0 { 32767 } else { -32768 },
                                _ => ((rnd() % 2001) as i32 - 1000) as i16,
                            };
                        }
                    }
                }
                for bd in [8, 10] {
                    let mut b = a.clone();
                    let mut c = a.clone();
                    idct(&mut b, log2, bd);
                    idct_ref(&mut c, log2, bd);
                    assert_eq!(b, c, "log2 {log2} iter {iter} bd {bd}");
                }
            }
        }
    }
}
