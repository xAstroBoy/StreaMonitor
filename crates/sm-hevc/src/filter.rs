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

use crate::ctu::{PicTables, SAO_BAND, SAO_EDGE, SAO_NOT_APPLIED};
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
#[allow(clippy::too_many_arguments)]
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

pub fn deblock(sps: &Sps, pps: &Pps, t: &PicTables, planes: &mut [Plane; 3]) {
    let cx = Ctx { sps, pps, t };
    let width = sps.width as i32;
    let height = sps.height as i32;
    let bd = sps.bit_depth;
    let bsw = t.bs_width;
    let pcmf = (sps.pcm_enabled && sps.pcm_loop_filter_disabled) || pps.transquant_bypass_enable_flag;
    let vbs = |x: i32, y: i32| -> u8 {
        if y >= height {
            return 0;
        }
        t.vertical_bs[(x as usize + y as usize * bsw) >> 2]
    };
    let hbs = |x: i32, y: i32| -> u8 {
        if x >= width {
            return 0;
        }
        t.horizontal_bs[(x as usize + y as usize * bsw) >> 2]
    };
    let pcm2 = |a: (i32, i32), b: (i32, i32)| -> [bool; 2] {
        if pcmf {
            [cx.pcm(a.0, a.1), cx.pcm(b.0, b.1)]
        } else {
            [false; 2]
        }
    };

    // Luma, vertical edges then horizontal edges.
    {
        let p = &mut planes[0];
        let stride = p.stride as isize;
        let mut y = 0;
        while y < height {
            let mut x = 8;
            while x < width {
                let bs0 = vbs(x, y);
                let bs1 = vbs(x, y + 4);
                if bs0 != 0 || bs1 != 0 {
                    let db = t.deblock[cx.ctb_of(x, y)];
                    let qp = (cx.qpy(x - 1, y) + cx.qpy(x, y) + 1) >> 1;
                    let beta = BETATABLE[(qp + db.beta_offset).clamp(0, MAX_QP) as usize] as i32;
                    let tc = [
                        if bs0 != 0 { tc_calc(qp, bs0, db.tc_offset) } else { 0 },
                        if bs1 != 0 { tc_calc(qp, bs1, db.tc_offset) } else { 0 },
                    ];
                    let np = pcm2((x - 1, y), (x - 1, y + 4));
                    let nq = pcm2((x, y), (x, y + 4));
                    loop_filter_luma(&mut p.data, y as isize * stride + x as isize, 1, stride, beta, tc, np, nq, bd);
                }
                x += 8;
            }
            y += 8;
        }
        let mut y = 8;
        while y < height {
            let mut x = 0;
            while x < width {
                let bs0 = hbs(x, y);
                let bs1 = hbs(x + 4, y);
                if bs0 != 0 || bs1 != 0 {
                    let db = t.deblock[cx.ctb_of(x, y)];
                    let qp = (cx.qpy(x, y - 1) + cx.qpy(x, y) + 1) >> 1;
                    let beta = BETATABLE[(qp + db.beta_offset).clamp(0, MAX_QP) as usize] as i32;
                    let tc = [
                        if bs0 != 0 { tc_calc(qp, bs0, db.tc_offset) } else { 0 },
                        if bs1 != 0 { tc_calc(qp, bs1, db.tc_offset) } else { 0 },
                    ];
                    let np = pcm2((x, y - 1), (x + 4, y - 1));
                    let nq = pcm2((x, y), (x + 4, y));
                    loop_filter_luma(&mut p.data, y as isize * stride + x as isize, stride, 1, beta, tc, np, nq, bd);
                }
                x += 8;
            }
            y += 8;
        }
    }

    // Chroma (4:2:0): edges on a 16x16 luma grid, bs == 2 only.
    for c in 1..=2usize {
        let p = &mut planes[c];
        let stride = p.stride as isize;
        let mut y = 0;
        while y < height {
            let mut x = 16;
            while x < width {
                let bs0 = vbs(x, y);
                let bs1 = vbs(x, y + 8);
                if bs0 == 2 || bs1 == 2 {
                    let db = t.deblock[cx.ctb_of(x, y)];
                    let qp0 = (cx.qpy(x - 1, y) + cx.qpy(x, y) + 1) >> 1;
                    let qp1 = (cx.qpy(x - 1, y + 8) + cx.qpy(x, y + 8) + 1) >> 1;
                    let tc = [
                        if bs0 == 2 { cx.chroma_tc(qp0, c, db.tc_offset) } else { 0 },
                        if bs1 == 2 { cx.chroma_tc(qp1, c, db.tc_offset) } else { 0 },
                    ];
                    let np = pcm2((x - 1, y), (x - 1, y + 8));
                    let nq = pcm2((x, y), (x, y + 8));
                    let base = (y >> 1) as isize * stride + (x >> 1) as isize;
                    loop_filter_chroma(&mut p.data, base, 1, stride, tc, np, nq, bd);
                }
                x += 16;
            }
            y += 16;
        }
        let mut y = 16;
        while y < height {
            let mut x = 0;
            while x < width {
                let bs0 = hbs(x, y);
                let bs1 = hbs(x + 8, y);
                if bs0 == 2 || bs1 == 2 {
                    let db = t.deblock[cx.ctb_of(x, y)];
                    let qp0 = if bs0 == 2 { (cx.qpy(x, y - 1) + cx.qpy(x, y) + 1) >> 1 } else { 0 };
                    let qp1 = if bs1 == 2 { (cx.qpy(x + 8, y - 1) + cx.qpy(x + 8, y) + 1) >> 1 } else { 0 };
                    let tc = [
                        if bs0 == 2 { cx.chroma_tc(qp0, c, db.tc_offset) } else { 0 },
                        if bs1 == 2 { cx.chroma_tc(qp1, c, db.tc_offset) } else { 0 },
                    ];
                    let np = pcm2((x, y - 1), (x + 8, y - 1));
                    let nq = pcm2((x, y), (x + 8, y));
                    let base = (y >> 1) as isize * stride + (x >> 1) as isize;
                    loop_filter_chroma(&mut p.data, base, stride, 1, tc, np, nq, bd);
                }
                x += 16;
            }
            y += 16;
        }
    }
}

/// Sample adaptive offset over the whole (deblocked) picture.
pub fn sao(sps: &Sps, pps: &Pps, t: &PicTables, planes: &mut [Plane; 3]) {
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

    for c in 0..3usize {
        let src = planes[c].clone();
        let dst = &mut planes[c];
        let (hs, vs) = (sps.hshift[c], sps.vshift[c]);
        let pw = (sps.width >> hs) as i32;
        let ph = (sps.height >> vs) as i32;
        let ctb_w = (1i32 << sps.log2_ctb_size) >> hs;
        let ctb_h = (1i32 << sps.log2_ctb_size) >> vs;
        let stride = src.stride;
        for ry in 0..chh {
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
                let ov = sp.offset_val[c];
                let mut fb = [[false; 3]; 3];
                if ty == SAO_EDGE {
                    for (dy, row) in fb.iter_mut().enumerate() {
                        for (dx, v) in row.iter_mut().enumerate() {
                            *v = forbidden(rx, ry, dx as i32 - 1, dy as i32 - 1);
                        }
                    }
                }
                let mut table = [0i32; 32];
                if ty == SAO_BAND {
                    for k in 0..4 {
                        table[((k as i32 + sp.band_position[c]) & 31) as usize] = ov[k + 1];
                    }
                }
                let eo = (sp.eo_class[c] & 3) as usize;
                for y in y0..y0 + h {
                    for x in x0..x0 + w {
                        if tqb && cx.pcm(x << hs, y << vs) {
                            continue;
                        }
                        let i = y as usize * stride + x as usize;
                        let s = src.data[i] as i32;
                        let v = if ty == SAO_BAND {
                            s + table[((s >> (bd - 5)) & 31) as usize]
                        } else {
                            let (ax, ay) = (x + POS[eo][0].0, y + POS[eo][0].1);
                            let (bx, by) = (x + POS[eo][1].0, y + POS[eo][1].1);
                            let cell = |nx: i32, ny: i32| {
                                let dx = if nx < x0 { 0 } else if nx >= x0 + w { 2 } else { 1 };
                                let dy = if ny < y0 { 0 } else if ny >= y0 + h { 2 } else { 1 };
                                fb[dy][dx]
                            };
                            if ax < 0 || ay < 0 || ax >= pw || ay >= ph || bx < 0 || by < 0 || bx >= pw || by >= ph {
                                continue;
                            }
                            if cell(ax, ay) || cell(bx, by) {
                                continue;
                            }
                            let a = src.data[ay as usize * stride + ax as usize] as i32;
                            let b = src.data[by as usize * stride + bx as usize] as i32;
                            let d0 = (s > a) as i32 - (s < a) as i32;
                            let d1 = (s > b) as i32 - (s < b) as i32;
                            s + ov[EDGE_IDX[(2 + d0 + d1) as usize]]
                        };
                        dst.data[i] = v.clamp(0, maxv) as u16;
                    }
                }
            }
        }
    }
}
