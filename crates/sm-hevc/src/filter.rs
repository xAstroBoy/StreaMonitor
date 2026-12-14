// In-loop filters: deblocking (8.7.2) and sample adaptive offset (8.7.3),
// run over the whole picture after all its slices were decoded.
// Origin: port of FFmpeg libavcodec/hevc/filter.c (deblocking_filter_CTB,
// sao_filter_CTB, chroma_tc, restore_tqb_pixels), the loop filters of
// libavcodec/hevc/dsp_template.c and libavcodec/h26x/h2656_deblock_template.c,
// and libavcodec/h26x/h2656_sao_template.c, LGPL-2.1-or-later.
//
// FFmpeg filters CTB by CTB with a one-CTB lag; filtering the complete
// picture with all vertical edges first and then all horizontal edges gives
// the same samples. SAO edge decisions use the restore rules of FFmpeg's
// sao_edge_restore_1 (the current CTB's slice_loop_filter_across_slices flag).

use crate::ctu::{PicTables, SAO_BAND, SAO_NOT_APPLIED};
use crate::frame::Plane;
use crate::ps::{Pps, Sps};

static TCTABLE: [u8; 54] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4,
    5, 5, 6, 6, 7, 8, 9, 10, 11, 13, 14, 16, 18, 20, 22, 24,
];
static BETATABLE: [u8; 52] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 20, 22, 24, 26, 28,
    30, 32, 34, 36, 38, 40, 42, 44, 46, 48, 50, 52, 54, 56, 58, 60, 62, 64,
];
const DEFAULT_INTRA_TC_OFFSET: i32 = 2;
const MAX_QP: i32 = 51;

struct Ctx<'a> {
    sps: &'a Sps,
    pps: &'a Pps,
    t: &'a PicTables,
}

impl Ctx<'_> {
    #[inline]
    fn qpy(&self, x: i32, y: i32) -> i32 {
        let s = self.sps.log2_min_cb_size;
        let idx = (y >> s) as usize * self.sps.min_cb_width as usize + (x >> s) as usize;
        self.t.qp_y_tab.get(idx).copied().unwrap_or(0) as i32
    }
    #[inline]
    fn pcm(&self, x: i32, y: i32) -> bool {
        let sps = self.sps;
        if x < 0 || y < 0 {
            return true;
        }
        let xp = x >> sps.log2_min_pu_size;
        let yp = y >> sps.log2_min_pu_size;
        if xp >= sps.min_pu_width as i32 || yp >= sps.min_pu_height as i32 {
            return true;
        }
        self.t.is_pcm[(yp * sps.min_pu_width as i32 + xp) as usize] != 0
    }
    #[inline]
    fn ctb_of(&self, x: i32, y: i32) -> usize {
        let l = self.sps.log2_ctb_size;
        (y >> l) as usize * self.sps.ctb_width as usize + (x >> l) as usize
    }
    fn chroma_tc(&self, qp_y: i32, c_idx: usize, tc_offset: i32) -> i32 {
        static QP_C: [i32; 14] = [29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37, 37];
        let offset = if c_idx == 1 { self.pps.cb_qp_offset } else { self.pps.cr_qp_offset };
        let qp_i = (qp_y + offset).clamp(0, 57);
        let qp = if qp_i < 30 {
            qp_i
        } else if qp_i > 43 {
            qp_i - 6
        } else {
            QP_C[(qp_i - 30) as usize]
        };
        let idxt = (qp + DEFAULT_INTRA_TC_OFFSET + tc_offset).clamp(0, 53);
        TCTABLE[idxt as usize] as i32
    }
}

#[inline]
fn tc_calc(qp: i32, bs: u8, tc_offset: i32) -> i32 {
    TCTABLE[(qp + DEFAULT_INTRA_TC_OFFSET * (bs as i32 - 1) + (tc_offset & -2)).clamp(0, MAX_QP + DEFAULT_INTRA_TC_OFFSET)
        as usize] as i32
}

/// hevc_loop_filter_luma for one 8-sample edge segment pair. `pix` is the
/// index of Q0 of the first line, `xs` steps across the edge, `ys` along it.
#[allow(clippy::too_many_arguments, unsafe_code)]
fn loop_filter_luma(
    d: &mut [u16],
    pix0: isize,
    xs: isize,
    ys: isize,
    beta: i32,
    tc_in: [i32; 2],
    no_p: [bool; 2],
    no_q: [bool; 2],
    bd: u32,
) {
    #[cfg(target_arch = "x86_64")]
    if bd <= 10 && crate::simd::has_avx2() {
        let lo = pix0 - 4 * xs;
        let hi = pix0 + 7 * ys + 3 * xs;
        assert!(lo >= 0 && (hi as usize) < d.len());
        // SAFETY: AVX2 is available and the assert bounds the 8x8
        // neighbourhood the kernel reads and writes.
        unsafe {
            crate::simd::x86::loop_filter_luma(d.as_mut_ptr().offset(pix0), xs, ys, beta, tc_in, no_p, no_q, bd)
        };
        return;
    }
    loop_filter_luma_c(d, pix0, xs, ys, beta, tc_in, no_p, no_q, bd)
}

#[allow(clippy::too_many_arguments)]
fn loop_filter_luma_c(
    d: &mut [u16],
    pix0: isize,
    xs: isize,
    ys: isize,
    beta: i32,
    tc_in: [i32; 2],
    no_p: [bool; 2],
    no_q: [bool; 2],
    bd: u32,
) {
    let maxv = (1i32 << bd) - 1;
    let beta = beta << (bd - 8);
    for j in 0..2 {
        let pix = pix0 + j as isize * 4 * ys;
        let at = |d: &[u16], line: isize, k: isize| d[(pix + line * ys + k * xs) as usize] as i32;
        let dp0 = (at(d, 0, -3) - 2 * at(d, 0, -2) + at(d, 0, -1)).abs();
        let dq0 = (at(d, 0, 2) - 2 * at(d, 0, 1) + at(d, 0, 0)).abs();
        let dp3 = (at(d, 3, -3) - 2 * at(d, 3, -2) + at(d, 3, -1)).abs();
        let dq3 = (at(d, 3, 2) - 2 * at(d, 3, 1) + at(d, 3, 0)).abs();
        let d0 = dp0 + dq0;
        let d3 = dp3 + dq3;
        let tc = tc_in[j] << (bd - 8);
        let (np, nq) = (no_p[j], no_q[j]);
        if d0 + d3 >= beta {
            continue;
        }
        let beta_3 = beta >> 3;
        let beta_2 = beta >> 2;
        let tc25 = (tc * 5 + 1) >> 1;
        if (at(d, 0, -4) - at(d, 0, -1)).abs() + (at(d, 0, 3) - at(d, 0, 0)).abs() < beta_3
            && (at(d, 0, -1) - at(d, 0, 0)).abs() < tc25
            && (at(d, 3, -4) - at(d, 3, -1)).abs() + (at(d, 3, 3) - at(d, 3, 0)).abs() < beta_3
            && (at(d, 3, -1) - at(d, 3, 0)).abs() < tc25
            && (d0 << 1) < beta_2
            && (d3 << 1) < beta_2
        {
            let tc2 = tc << 1;
            for line in 0..4isize {
                let b = pix + line * ys;
                let g = |d: &[u16], k: isize| d[(b + k * xs) as usize] as i32;
                let (p3, p2, p1, p0) = (g(d, -4), g(d, -3), g(d, -2), g(d, -1));
                let (q0, q1, q2, q3) = (g(d, 0), g(d, 1), g(d, 2), g(d, 3));
                let mut w = |k: isize, v: i32| d[(b + k * xs) as usize] = v as u16;
                if !np {
                    w(-1, p0 + (((p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3) - p0).clamp(-tc2, tc2));
                    w(-2, p1 + (((p2 + p1 + p0 + q0 + 2) >> 2) - p1).clamp(-tc2, tc2));
                    w(-3, p2 + (((2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3) - p2).clamp(-tc2, tc2));
                }
                if !nq {
                    w(0, q0 + (((p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3) - q0).clamp(-tc2, tc2));
                    w(1, q1 + (((p0 + q0 + q1 + q2 + 2) >> 2) - q1).clamp(-tc2, tc2));
                    w(2, q2 + (((2 * q3 + 3 * q2 + q1 + q0 + p0 + 4) >> 3) - q2).clamp(-tc2, tc2));
                }
            }
        } else {
            let side = (beta + (beta >> 1)) >> 3;
            let nd_p = if dp0 + dp3 < side { 2 } else { 1 };
            let nd_q = if dq0 + dq3 < side { 2 } else { 1 };
            let tc_2 = tc >> 1;
            for line in 0..4isize {
                let b = pix + line * ys;
                let g = |d: &[u16], k: isize| d[(b + k * xs) as usize] as i32;
                let (p2, p1, p0) = (g(d, -3), g(d, -2), g(d, -1));
                let (q0, q1, q2) = (g(d, 0), g(d, 1), g(d, 2));
                let mut delta0 = (9 * (q0 - p0) - 3 * (q1 - p1) + 8) >> 4;
                if delta0.abs() < 10 * tc {
                    delta0 = delta0.clamp(-tc, tc);
                    let mut w = |k: isize, v: i32| d[(b + k * xs) as usize] = v.clamp(0, maxv) as u16;
                    if !np {
                        w(-1, p0 + delta0);
                    }
                    if !nq {
                        w(0, q0 - delta0);
                    }
                    if !np && nd_p > 1 {
                        let dp1 = ((((p2 + p0 + 1) >> 1) - p1 + delta0) >> 1).clamp(-tc_2, tc_2);
                        w(-2, p1 + dp1);
                    }
                    if !nq && nd_q > 1 {
                        let dq1 = ((((q2 + q0 + 1) >> 1) - q1 - delta0) >> 1).clamp(-tc_2, tc_2);
                        w(1, q1 + dq1);
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn loop_filter_chroma(
    d: &mut [u16],
    pix0: isize,
    xs: isize,
    ys: isize,
    tc_in: [i32; 2],
    no_p: [bool; 2],
    no_q: [bool; 2],
    bd: u32,
) {
    let maxv = (1i32 << bd) - 1;
    for j in 0..2 {
        let tc = tc_in[j] << (bd - 8);
        if tc <= 0 {
            continue;
        }
        for line in 0..4isize {
            let b = pix0 + (j as isize * 4 + line) * ys;
            let g = |d: &[u16], k: isize| d[(b + k * xs) as usize] as i32;
            let (p1, p0, q0, q1) = (g(d, -2), g(d, -1), g(d, 0), g(d, 1));
            let delta0 = ((((q0 - p0) * 4) + p1 - q1 + 4) >> 3).clamp(-tc, tc);
            if !no_p[j] {
                d[(b - xs) as usize] = (p0 + delta0).clamp(0, maxv) as u16;
            }
            if !no_q[j] {
                d[b as usize] = (q0 - delta0).clamp(0, maxv) as u16;
            }
        }
    }
}

/// Runs `f` over `tasks` on up to `threads` threads (the caller's thread
/// included), handing out tasks in order from a shared queue.
pub(crate) fn run_tasks<T: Send>(tasks: Vec<T>, threads: usize, f: impl Fn(T) + Sync) {
    let n = threads.min(tasks.len());
    if n <= 1 {
        for t in tasks {
            f(t);
        }
        return;
    }
    let queue = std::sync::Mutex::new(tasks.into_iter());
    let work = || loop {
        let next = queue.lock().unwrap_or_else(|e| e.into_inner()).next();
        match next {
            Some(t) => f(t),
            None => break,
        }
    };
    std::thread::scope(|s| {
        for _ in 1..n {
            s.spawn(&work);
        }
        work();
    });
}

/// Deblocking of one picture; the edge functions take a plane slice that
/// starts at plane row `row0` (so bands of rows can be filtered in parallel).
struct Db<'a> {
    cx: Ctx<'a>,
    width: i32,
    height: i32,
    bd: u32,
    pcmf: bool,
}

impl Db<'_> {
    #[inline]
    fn vbs(&self, x: i32, y: i32) -> u8 {
        if y >= self.height {
            return 0;
        }
        let t = self.cx.t;
        t.vertical_bs[(x as usize + y as usize * t.bs_width) >> 2]
    }
    #[inline]
    fn hbs(&self, x: i32, y: i32) -> u8 {
        if x >= self.width {
            return 0;
        }
        let t = self.cx.t;
        t.horizontal_bs[(x as usize + y as usize * t.bs_width) >> 2]
    }
    #[inline]
    fn pcm2(&self, a: (i32, i32), b: (i32, i32)) -> [bool; 2] {
        if self.pcmf {
            [self.cx.pcm(a.0, a.1), self.cx.pcm(b.0, b.1)]
        } else {
            [false; 2]
        }
    }

    /// Luma vertical edges of lines y..y+8.
    fn luma_v(&self, d: &mut [u16], stride: isize, row0: i32, y: i32) {
        let (cx, t) = (&self.cx, self.cx.t);
        let mut x = 8;
        while x < self.width {
            let bs0 = self.vbs(x, y);
            let bs1 = self.vbs(x, y + 4);
            if bs0 != 0 || bs1 != 0 {
                let db = t.deblock[cx.ctb_of(x, y)];
                let qp = (cx.qpy(x - 1, y) + cx.qpy(x, y) + 1) >> 1;
                let beta = BETATABLE[(qp + db.beta_offset).clamp(0, MAX_QP) as usize] as i32;
                let tc = [
                    if bs0 != 0 { tc_calc(qp, bs0, db.tc_offset) } else { 0 },
                    if bs1 != 0 { tc_calc(qp, bs1, db.tc_offset) } else { 0 },
                ];
                let np = self.pcm2((x - 1, y), (x - 1, y + 4));
                let nq = self.pcm2((x, y), (x, y + 4));
                let pix = (y - row0) as isize * stride + x as isize;
                loop_filter_luma(d, pix, 1, stride, beta, tc, np, nq, self.bd);
            }
            x += 8;
        }
    }

    /// Luma horizontal edges at row y (reads rows y-4..y+4).
    fn luma_h(&self, d: &mut [u16], stride: isize, row0: i32, y: i32) {
        let (cx, t) = (&self.cx, self.cx.t);
        let mut x = 0;
        while x < self.width {
            let bs0 = self.hbs(x, y);
            let bs1 = self.hbs(x + 4, y);
            if bs0 != 0 || bs1 != 0 {
                let db = t.deblock[cx.ctb_of(x, y)];
                let qp = (cx.qpy(x, y - 1) + cx.qpy(x, y) + 1) >> 1;
                let beta = BETATABLE[(qp + db.beta_offset).clamp(0, MAX_QP) as usize] as i32;
                let tc = [
                    if bs0 != 0 { tc_calc(qp, bs0, db.tc_offset) } else { 0 },
                    if bs1 != 0 { tc_calc(qp, bs1, db.tc_offset) } else { 0 },
                ];
                let np = self.pcm2((x, y - 1), (x + 4, y - 1));
                let nq = self.pcm2((x, y), (x + 4, y));
                let pix = (y - row0) as isize * stride + x as isize;
                loop_filter_luma(d, pix, stride, 1, beta, tc, np, nq, self.bd);
            }
            x += 8;
        }
    }

    /// Chroma (4:2:0) vertical edges of luma lines y..y+16; `row0` is a
    /// chroma row.
    fn chroma_v(&self, c: usize, d: &mut [u16], stride: isize, row0: i32, y: i32) {
        let (cx, t) = (&self.cx, self.cx.t);
        let mut x = 16;
        while x < self.width {
            let bs0 = self.vbs(x, y);
            let bs1 = self.vbs(x, y + 8);
            if bs0 == 2 || bs1 == 2 {
                let db = t.deblock[cx.ctb_of(x, y)];
                let qp0 = (cx.qpy(x - 1, y) + cx.qpy(x, y) + 1) >> 1;
                let qp1 = (cx.qpy(x - 1, y + 8) + cx.qpy(x, y + 8) + 1) >> 1;
                let tc = [
                    if bs0 == 2 { cx.chroma_tc(qp0, c, db.tc_offset) } else { 0 },
                    if bs1 == 2 { cx.chroma_tc(qp1, c, db.tc_offset) } else { 0 },
                ];
                let np = self.pcm2((x - 1, y), (x - 1, y + 8));
                let nq = self.pcm2((x, y), (x, y + 8));
                let base = ((y >> 1) - row0) as isize * stride + (x >> 1) as isize;
                loop_filter_chroma(d, base, 1, stride, tc, np, nq, self.bd);
            }
            x += 16;
        }
    }

    /// Chroma horizontal edges at luma row y; `row0` is a chroma row.
    fn chroma_h(&self, c: usize, d: &mut [u16], stride: isize, row0: i32, y: i32) {
        let (cx, t) = (&self.cx, self.cx.t);
        let mut x = 0;
        while x < self.width {
            let bs0 = self.hbs(x, y);
            let bs1 = self.hbs(x + 8, y);
            if bs0 == 2 || bs1 == 2 {
                let db = t.deblock[cx.ctb_of(x, y)];
                let qp0 = if bs0 == 2 { (cx.qpy(x, y - 1) + cx.qpy(x, y) + 1) >> 1 } else { 0 };
                let qp1 = if bs1 == 2 { (cx.qpy(x + 8, y - 1) + cx.qpy(x + 8, y) + 1) >> 1 } else { 0 };
                let tc = [
                    if bs0 == 2 { cx.chroma_tc(qp0, c, db.tc_offset) } else { 0 },
                    if bs1 == 2 { cx.chroma_tc(qp1, c, db.tc_offset) } else { 0 },
                ];
                let np = self.pcm2((x, y - 1), (x + 8, y - 1));
                let nq = self.pcm2((x, y), (x + 8, y));
                let base = ((y >> 1) - row0) as isize * stride + (x >> 1) as isize;
                loop_filter_chroma(d, base, stride, 1, tc, np, nq, self.bd);
            }
            x += 16;
        }
    }
}

/// Deblocking of the whole picture: all vertical edges, then all horizontal
/// edges (the order does not change the result between edges of the same
/// direction, as their sample neighbourhoods do not overlap).
///
/// With `threads > 1` the picture is split into bands of rows (multiples of
/// 16 luma rows). Each band filters its vertical edges and then the
/// horizontal edges whose 8-row neighbourhood lies inside it; the
/// horizontal edges on band boundaries are filtered afterwards.
pub fn deblock(sps: &Sps, pps: &Pps, t: &PicTables, planes: &mut [Plane; 3], threads: usize) {
    let db = Db {
        cx: Ctx { sps, pps, t },
        width: sps.width as i32,
        height: sps.height as i32,
        bd: sps.bit_depth,
        pcmf: (sps.pcm_enabled && sps.pcm_loop_filter_disabled) || pps.transquant_bypass_enable_flag,
    };
    let height = db.height;
    let n = threads.max(1) as i32;
    let band = if n == 1 { (height + 15) & !15 } else { ((height / (2 * n) + 15) & !15).max(64) };
    let band = band.max(16);
    let strides = [planes[0].stride, planes[1].stride, planes[2].stride];

    let [pl, pcb, pcr] = &mut *planes;
    let mut tasks: Vec<(usize, i32, &mut [u16])> = Vec::new();
    for (bi, d) in pl.data.chunks_mut(band as usize * strides[0]).enumerate() {
        tasks.push((0, bi as i32 * band, d));
    }
    for (c, p) in [(1usize, pcb), (2, pcr)] {
        for (bi, d) in p.data.chunks_mut((band / 2) as usize * strides[c]).enumerate() {
            tasks.push((c, bi as i32 * band, d));
        }
    }
    run_tasks(tasks, threads, |(c, bs, d)| {
        let be = (bs + band).min(height);
        let stride = strides[c] as isize;
        if c == 0 {
            for y in (bs..be).step_by(8) {
                db.luma_v(d, stride, bs, y);
            }
            for y in (bs + 8..be).step_by(8) {
                db.luma_h(d, stride, bs, y);
            }
        } else {
            for y in (bs..be).step_by(16) {
                db.chroma_v(c, d, stride, bs >> 1, y);
            }
            for y in (bs + 16..be).step_by(16) {
                db.chroma_h(c, d, stride, bs >> 1, y);
            }
        }
    });
    // horizontal edges on the band boundaries
    for y in (band..height).step_by(band as usize) {
        db.luma_h(&mut planes[0].data, strides[0] as isize, 0, y);
        for c in 1..=2 {
            db.chroma_h(c, &mut planes[c].data, strides[c] as isize, 0, y);
        }
    }
}

/// Sample adaptive offset over the whole (deblocked) picture. `scratch`
/// holds the unfiltered copy of the planes (reused across pictures). Bands
/// of CTB rows are filtered on up to `threads` threads; every band reads
/// the unfiltered copy and writes only its own rows.
pub fn sao(sps: &Sps, pps: &Pps, t: &PicTables, planes: &mut [Plane; 3], scratch: &mut Vec<u16>, threads: usize) {
    if !t.sao.iter().any(|s| s.type_idx.iter().any(|&v| v != SAO_NOT_APPLIED)) {
        return;
    }
    let cx = Ctx { sps, pps, t };
    let cw = sps.ctb_width as i32;
    let chh = sps.ctb_height as i32;
    let no_tile_filter = pps.tiles_enabled_flag && !pps.loop_filter_across_tiles_enabled_flag;
    let tqb = pps.transquant_bypass_enable_flag || (sps.pcm_loop_filter_disabled && sps.pcm_enabled);
    let bd = sps.bit_depth;
    let maxv = (1i32 << bd) - 1;
    static EDGE_IDX: [usize; 5] = [1, 2, 0, 3, 4];
    static POS: [[(i32, i32); 2]; 4] = [[(-1, 0), (1, 0)], [(0, -1), (0, 1)], [(-1, -1), (1, 1)], [(1, -1), (-1, 1)]];

    // forbidden[k] for neighbour CTB offsets (dx,dy) in -1..=1 of a CTB
    let forbidden = |rx: i32, ry: i32, dx: i32, dy: i32| -> bool {
        let nx = rx + dx;
        let ny = ry + dy;
        if nx < 0 || ny < 0 || nx >= cw || ny >= chh {
            return true;
        }
        if dx == 0 && dy == 0 {
            return false;
        }
        let cur = (ry * cw + rx) as usize;
        let nb = (ny * cw + nx) as usize;
        let lfase = t.filter_slice_edges[cur];
        if !lfase && t.tab_slice_address[cur] != t.tab_slice_address[nb] {
            return true;
        }
        if no_tile_filter {
            let tid = |rs: usize| pps.tile_id[pps.ctb_addr_rs_to_ts[rs] as usize];
            // tile membership is a grid: diagonal neighbours differ if either axis does
            let a = tid(cur);
            if dx != 0 && tid((ry * cw + nx) as usize) != a {
                return true;
            }
            if dy != 0 && tid((ny * cw + rx) as usize) != a {
                return true;
            }
        }
        false
    };

    // unfiltered copies of the planes that use SAO
    let comp_on: [bool; 3] = std::array::from_fn(|c| t.sao.iter().any(|s| s.type_idx[c] != SAO_NOT_APPLIED));
    scratch.clear();
    let mut src_off = [0usize; 3];
    for c in 0..3 {
        if comp_on[c] {
            src_off[c] = scratch.len();
            scratch.extend_from_slice(&planes[c].data);
        }
    }
    let scratch: &[u16] = scratch;
    let strides = [planes[0].stride, planes[1].stride, planes[2].stride];
    let lens = [planes[0].data.len(), planes[1].data.len(), planes[2].data.len()];

    // One CTB row `ry` of component `c`; `dst` holds the plane from sample
    // index `doff` on.
    let ctb_row = |c: usize, ry: i32, dst: &mut [u16], doff: usize| {
        let stride = strides[c];
        let src = &scratch[src_off[c]..src_off[c] + lens[c]];
        let (hs, vs) = (sps.hshift[c], sps.vshift[c]);
        let pw = (sps.width >> hs) as i32;
        let ph = (sps.height >> vs) as i32;
        let ctb_w = (1i32 << sps.log2_ctb_size) >> hs;
        let ctb_h = (1i32 << sps.log2_ctb_size) >> vs;
        {
            for rx in 0..cw {
                let sp = &t.sao[(ry * cw + rx) as usize];
                let ty = sp.type_idx[c];
                if ty == SAO_NOT_APPLIED {
                    continue;
                }
                let x0 = rx * ctb_w;
                let y0 = ry * ctb_h;
                let w = ctb_w.min(pw - x0);
                let h = ctb_h.min(ph - y0);
                if w <= 0 || h <= 0 {
                    continue;
                }
                let ov = sp.offset_val[c];
                if ty == SAO_BAND {
                    let offs = [ov[1], ov[2], ov[3], ov[4]];
                    for y in y0..y0 + h {
                        let i = y as usize * stride + x0 as usize;
                        let d = &mut dst[i - doff..i - doff + w as usize];
                        sao_band_row(d, &src[i..i + w as usize], sp.band_position[c], &offs, bd, maxv);
                    }
                } else {
                    let mut fb = [[false; 3]; 3];
                    for (dy, row) in fb.iter_mut().enumerate() {
                        for (dx, v) in row.iter_mut().enumerate() {
                            *v = forbidden(rx, ry, dx as i32 - 1, dy as i32 - 1);
                        }
                    }
                    let eo = (sp.eo_class[c] & 3) as usize;
                    let tab: [i32; 5] = std::array::from_fn(|e| ov[EDGE_IDX[e]]);
                    let (pa, pb) = (POS[eo][0], POS[eo][1]);
                    let oa = pa.1 as isize * stride as isize + pa.0 as isize;
                    let ob = pb.1 as isize * stride as isize + pb.0 as isize;
                    // a sample is filtered when both neighbours are inside the
                    // picture and in a CTB whose samples may be used
                    let ok = |x: i32, y: i32| -> bool {
                        let (ax, ay) = (x + pa.0, y + pa.1);
                        let (bx, by) = (x + pb.0, y + pb.1);
                        if ax < 0 || ay < 0 || ax >= pw || ay >= ph || bx < 0 || by < 0 || bx >= pw || by >= ph {
                            return false;
                        }
                        let cell = |nx: i32, ny: i32| {
                            let dx = if nx < x0 { 0 } else if nx >= x0 + w { 2 } else { 1 };
                            let dy = if ny < y0 { 0 } else if ny >= y0 + h { 2 } else { 1 };
                            fb[dy][dx]
                        };
                        !cell(ax, ay) && !cell(bx, by)
                    };
                    let one = |dst: &mut [u16], x: i32, y: i32| {
                        let i = y as usize * stride + x as usize;
                        let s = src[i] as i32;
                        let a = src[(i as isize + oa) as usize] as i32;
                        let b = src[(i as isize + ob) as usize] as i32;
                        let d0 = (s > a) as i32 - (s < a) as i32;
                        let d1 = (s > b) as i32 - (s < b) as i32;
                        dst[i - doff] = (s + tab[(2 + d0 + d1) as usize]).clamp(0, maxv) as u16;
                    };
                    for y in y0..y0 + h {
                        if w >= 3 {
                            // all samples strictly inside the row share the
                            // neighbour classification of x0 + 1
                            if ok(x0 + 1, y) {
                                let i = y as usize * stride + x0 as usize + 1;
                                let n = w as usize - 2;
                                sao_edge_row(&mut dst[i - doff..i - doff + n], src, i, n, oa, ob, &tab, maxv);
                            }
                            for x in [x0, x0 + w - 1] {
                                if ok(x, y) {
                                    one(dst, x, y);
                                }
                            }
                        } else {
                            for x in x0..x0 + w {
                                if ok(x, y) {
                                    one(dst, x, y);
                                }
                            }
                        }
                    }
                }
                if tqb {
                    // lossless / PCM samples keep their deblocked value
                    for y in y0..y0 + h {
                        for x in x0..x0 + w {
                            if cx.pcm(x << hs, y << vs) {
                                let i = y as usize * stride + x as usize;
                                dst[i - doff] = src[i];
                            }
                        }
                    }
                }
            }
        }
    };

    // bands of CTB rows, one task each
    let n = threads.max(1) as i32;
    let band = if n == 1 { chh } else { (chh / (2 * n)).max(1) };
    let mut tasks: Vec<(usize, i32, &mut [u16])> = Vec::new();
    for (c, p) in planes.iter_mut().enumerate() {
        if !comp_on[c] {
            continue;
        }
        let ctb_h = ((1i32 << sps.log2_ctb_size) >> sps.vshift[c]) as usize;
        for (bi, d) in p.data.chunks_mut(band as usize * ctb_h * p.stride).enumerate() {
            tasks.push((c, bi as i32 * band, d));
        }
    }
    run_tasks(tasks, threads, |(c, ry0, d)| {
        let ctb_h = ((1i32 << sps.log2_ctb_size) >> sps.vshift[c]) as usize;
        let doff = ry0 as usize * ctb_h * strides[c];
        for ry in ry0..(ry0 + band).min(chh) {
            ctb_row(c, ry, d, doff);
        }
    });
}

#[allow(unsafe_code)]
fn sao_band_row(dst: &mut [u16], src: &[u16], band_pos: i32, offs: &[i32; 4], bd: u32, maxv: i32) {
    let n = dst.len().min(src.len());
    #[cfg(target_arch = "x86_64")]
    if crate::simd::has_avx2() {
        // SAFETY: AVX2 is available; both slices hold `n` samples.
        unsafe { crate::simd::x86::sao_band(dst.as_mut_ptr(), src.as_ptr(), n, band_pos, offs, bd as i32 - 5, maxv) };
        return;
    }
    let mut table = [0i32; 32];
    for k in 0..4 {
        table[((k as i32 + band_pos) & 31) as usize] = offs[k];
    }
    for (d, &s) in dst[..n].iter_mut().zip(&src[..n]) {
        let s = s as i32;
        *d = (s + table[((s >> (bd - 5)) & 31) as usize]).clamp(0, maxv) as u16;
    }
}

/// Edge offset of the `n` samples `src[i..i + n]` into `dst[..n]`
/// (neighbours at `+ oa` and `+ ob`, all inside `src`).
#[allow(unsafe_code, clippy::too_many_arguments)]
fn sao_edge_row(dst: &mut [u16], src: &[u16], i: usize, n: usize, oa: isize, ob: isize, tab: &[i32; 5], maxv: i32) {
    let lo = i as isize + oa.min(ob).min(0);
    let hi = (i + n) as isize + oa.max(ob).max(0);
    assert!(lo >= 0 && hi as usize <= src.len() && n <= dst.len());
    #[cfg(target_arch = "x86_64")]
    if crate::simd::has_avx2() {
        // SAFETY: AVX2 is available and the assert bounds every access.
        unsafe { crate::simd::x86::sao_edge(dst.as_mut_ptr(), src.as_ptr().add(i), n, oa, ob, tab, maxv) };
        return;
    }
    for (j, k) in (i..i + n).enumerate() {
        let s = src[k] as i32;
        let a = src[(k as isize + oa) as usize] as i32;
        let b = src[(k as isize + ob) as usize] as i32;
        let d0 = (s > a) as i32 - (s < a) as i32;
        let d1 = (s > b) as i32 - (s < b) as i32;
        dst[j] = (s + tab[(2 + d0 + d1) as usize]).clamp(0, maxv) as u16;
    }
}
