// Inter prediction: prediction unit syntax, merge / AMVP / TMVP derivation and
// motion compensation (8-tap luma, 4-tap chroma, uni/bi, weighted prediction).
//
// Origin: port of FFmpeg libavcodec/hevc/hevcdec.c (hls_prediction_unit,
// hevc_luma_mv_mvp_mode, luma_mc_uni/bi, chroma_mc_uni/bi),
// libavcodec/hevc/mvs.c (merge, AMVP and temporal candidates),
// libavcodec/hevc/cabac.c (PU syntax elements) and
// libavcodec/hevc/dsp_template.c + h2656_inter_template.c (put_hevc_* filters).
// Copyright (C) 2012 - 2013 Guillaume Martres, Mickael Raulet, Olivier Deforges,
// Gildas Cocherel, Anand Meher Kotra, Wassim Hamidouche and the FFmpeg authors.
// LGPL-2.1-or-later. Modified: restructured into safe Rust; edge emulation is
// done by coordinate clamping; filters operate on a gathered sample window.

use crate::cabac::{
    ABS_MVD_GREATER0_FLAG, ABS_MVD_GREATER1_FLAG, INTER_PRED_IDC, MERGE_FLAG, MERGE_IDX, MVP_LX_FLAG, REF_IDX_L0,
};
use crate::ctu::{SliceDec, PART_2NXN, PART_2NXND, PART_2NXNU, PART_NLX2N, PART_NRX2N, PART_NX2N};
use crate::error::Result;
use crate::frame::{FrameData, Mv, MvField, Plane, RplInfo, PF_BI, PF_INTRA, PF_L0, PF_L1};
use crate::slice::{SLICE_B, SLICE_P};

const PRED_L0: u32 = 0;
const PRED_L1: u32 = 1;
const PRED_BI: u32 = 2;

const L0_L1_CAND_IDX: [[usize; 2]; 12] =
    [[0, 1], [1, 0], [0, 2], [2, 0], [1, 2], [2, 1], [0, 3], [3, 0], [1, 3], [3, 1], [2, 3], [3, 2]];

/// ff_hevc_qpel_filters[1..3]
const QPEL_FILTERS: [[i32; 8]; 3] =
    [[-1, 4, -10, 58, 17, -5, 1, 0], [-1, 4, -11, 40, 40, -11, 4, -1], [0, 1, -5, 17, 58, -10, 4, -1]];
/// ff_hevc_epel_filters[1..7]
const EPEL_FILTERS: [[i32; 4]; 7] = [
    [-2, 58, 10, -2],
    [-4, 54, 16, -2],
    [-6, 46, 28, -4],
    [-4, 36, 36, -4],
    [-4, 28, 46, -6],
    [-2, 16, 54, -4],
    [-2, 10, 58, -2],
];

const MAX_PB: usize = 64;
/// Largest gathered window: (64 + 7) x (64 + 7).
const WIN: usize = (MAX_PB + 7) * (MAX_PB + 7);

#[inline(always)]
fn clip_int8(v: i32) -> i32 {
    v.clamp(-128, 127)
}

#[inline(always)]
fn clip_int16(v: i32) -> i16 {
    v.clamp(-32768, 32767) as i16
}

/// mvs.c mv_scale
fn mv_scale(src: Mv, td: i32, tb: i32) -> Mv {
    let td = clip_int8(td);
    let tb = clip_int8(tb);
    if td == 0 {
        return src;
    }
    let tx = (0x4000 + (td / 2).abs()) / td;
    let scale = ((tb * tx + 32) >> 6).clamp(-4096, 4095);
    let s = |c: i16| {
        let p = scale * c as i32;
        clip_int16((p + 127 + (p < 0) as i32) >> 8)
    };
    Mv { x: s(src.x), y: s(src.y) }
}

/// mvs.c compare_mv_ref_idx
fn compare_mv_ref_idx(a: &MvField, b: &MvField) -> bool {
    if a.pred_flag != b.pred_flag {
        return false;
    }
    match a.pred_flag {
        PF_BI => a.ref_idx == b.ref_idx && a.mv == b.mv,
        PF_L0 => a.ref_idx[0] == b.ref_idx[0] && a.mv[0] == b.mv[0],
        PF_L1 => a.ref_idx[1] == b.ref_idx[1] && a.mv[1] == b.mv[1],
        _ => false,
    }
}

#[inline(always)]
fn ri(r: i8) -> usize {
    (r as usize) & 15
}

/// Gathers the reference window around (x_off, y_off) with edge replication
/// (the effect of FFmpeg's emulated_edge_mc) and applies the separable
/// interpolation filter, producing 14-bit intermediate samples (put_hevc_*).
#[allow(clippy::too_many_arguments)]
fn predict_block(
    src: &Plane,
    x_off: i32,
    y_off: i32,
    w: usize,
    h: usize,
    mx: usize,
    my: usize,
    luma: bool,
    bd: u32,
    out: &mut [i16],
) {
    let (before, taps) = if luma { (3usize, 8usize) } else { (1, 4) };
    let ww = w + taps - 1;
    let wh = h + taps - 1;
    let mut win = [0u16; WIN];
    let pw = src.width as i32;
    let ph = src.height as i32;
    if pw == 0 || ph == 0 || src.data.is_empty() {
        out[..w * h].fill(0);
        return;
    }
    let sx = x_off - before as i32;
    let sy = y_off - before as i32;
    let inside = sx >= 0 && sy >= 0 && sx + ww as i32 <= pw && sy + wh as i32 <= ph;
    for j in 0..wh {
        let yy = (sy + j as i32).clamp(0, ph - 1) as usize;
        let row = &src.data[yy * src.stride..];
        let dst = &mut win[j * ww..j * ww + ww];
        if inside {
            dst.copy_from_slice(&row[sx as usize..sx as usize + ww]);
        } else {
            for (i, d) in dst.iter_mut().enumerate() {
                *d = row[(sx + i as i32).clamp(0, pw - 1) as usize];
            }
        }
    }
    let s8 = bd - 8;
    let b = before;
    if mx == 0 && my == 0 {
        let sh = 14 - bd;
        for y in 0..h {
            let r = &win[(y + b) * ww + b..];
            let o = &mut out[y * w..y * w + w];
            for x in 0..w {
                o[x] = ((r[x] as i32) << sh) as i16;
            }
        }
        return;
    }
    if luma {
        if my == 0 {
            let f = &QPEL_FILTERS[mx - 1];
            for y in 0..h {
                let r = &win[(y + b) * ww..];
                let o = &mut out[y * w..y * w + w];
                for x in 0..w {
                    let s = &r[x..x + 8];
                    let mut acc = 0i32;
                    for k in 0..8 {
                        acc += f[k] * s[k] as i32;
                    }
                    o[x] = (acc >> s8) as i16;
                }
            }
        } else if mx == 0 {
            let f = &QPEL_FILTERS[my - 1];
            for y in 0..h {
                let o = &mut out[y * w..y * w + w];
                for x in 0..w {
                    let mut acc = 0i32;
                    for k in 0..8 {
                        acc += f[k] * win[(y + k) * ww + x + b] as i32;
                    }
                    o[x] = (acc >> s8) as i16;
                }
            }
        } else {
            let fh = &QPEL_FILTERS[mx - 1];
            let fv = &QPEL_FILTERS[my - 1];
            let mut tmp = [0i16; (MAX_PB + 7) * MAX_PB];
            for y in 0..wh {
                let r = &win[y * ww..];
                for x in 0..w {
                    let s = &r[x..x + 8];
                    let mut acc = 0i32;
                    for k in 0..8 {
                        acc += fh[k] * s[k] as i32;
                    }
                    tmp[y * w + x] = (acc >> s8) as i16;
                }
            }
            for y in 0..h {
                let o = &mut out[y * w..y * w + w];
                for x in 0..w {
                    let mut acc = 0i32;
                    for k in 0..8 {
                        acc += fv[k] * tmp[(y + k) * w + x] as i32;
                    }
                    o[x] = (acc >> 6) as i16;
                }
            }
        }
    } else if my == 0 {
        let f = &EPEL_FILTERS[mx - 1];
        for y in 0..h {
            let r = &win[(y + b) * ww..];
            let o = &mut out[y * w..y * w + w];
            for x in 0..w {
                let acc = f[0] * r[x] as i32 + f[1] * r[x + 1] as i32 + f[2] * r[x + 2] as i32 + f[3] * r[x + 3] as i32;
                o[x] = (acc >> s8) as i16;
            }
        }
    } else if mx == 0 {
        let f = &EPEL_FILTERS[my - 1];
        for y in 0..h {
            let o = &mut out[y * w..y * w + w];
            for x in 0..w {
                let c = x + b;
                let acc = f[0] * win[y * ww + c] as i32
                    + f[1] * win[(y + 1) * ww + c] as i32
                    + f[2] * win[(y + 2) * ww + c] as i32
                    + f[3] * win[(y + 3) * ww + c] as i32;
                o[x] = (acc >> s8) as i16;
            }
        }
    } else {
        let fh = &EPEL_FILTERS[mx - 1];
        let fv = &EPEL_FILTERS[my - 1];
        let mut tmp = [0i16; (MAX_PB + 3) * MAX_PB];
        for y in 0..wh {
            let r = &win[y * ww..];
            for x in 0..w {
                let acc =
                    fh[0] * r[x] as i32 + fh[1] * r[x + 1] as i32 + fh[2] * r[x + 2] as i32 + fh[3] * r[x + 3] as i32;
                tmp[y * w + x] = (acc >> s8) as i16;
            }
        }
        for y in 0..h {
            let o = &mut out[y * w..y * w + w];
            for x in 0..w {
                let acc = fv[0] * tmp[y * w + x] as i32
                    + fv[1] * tmp[(y + 1) * w + x] as i32
                    + fv[2] * tmp[(y + 2) * w + x] as i32
                    + fv[3] * tmp[(y + 3) * w + x] as i32;
                o[x] = (acc >> 6) as i16;
            }
        }
    }
}

/// How a prediction (or pair) is turned into pixels.
#[derive(Clone, Copy)]
enum Weight {
    None,
    /// uni_w: (denom, wx, ox)
    Uni(u32, i32, i32),
    /// bi_w: (denom, wx0, wx1, ox0 + ox1)
    Bi(u32, i32, i32, i32),
}

#[allow(clippy::too_many_arguments)]
fn store(dst: &mut Plane, x0: usize, y0: usize, w: usize, h: usize, p0: &[i16], p1: Option<&[i16]>, wt: Weight, bd: u32) {
    let max = (1i32 << bd) - 1;
    let w = w.min(dst.width.saturating_sub(x0));
    let h = h.min(dst.height.saturating_sub(y0));
    let stride = dst.stride;
    let s8 = bd - 8;
    for y in 0..h {
        let d = &mut dst.data[(y0 + y) * stride + x0..(y0 + y) * stride + x0 + w];
        let a = &p0[y * MAX_PB..y * MAX_PB + w];
        match (p1, wt) {
            (None, Weight::None) => {
                let shift = 14 - bd;
                let off = 1 << (shift - 1);
                for x in 0..w {
                    d[x] = ((a[x] as i32 + off) >> shift).clamp(0, max) as u16;
                }
            }
            (None, Weight::Uni(denom, wx, ox)) => {
                let shift = denom + 14 - bd;
                let off = 1 << (shift - 1);
                let ox = ox * (1 << s8);
                for x in 0..w {
                    d[x] = (((a[x] as i32 * wx + off) >> shift) + ox).clamp(0, max) as u16;
                }
            }
            (Some(b), Weight::Bi(denom, wx0, wx1, ox)) => {
                let b = &b[y * MAX_PB..y * MAX_PB + w];
                let shift = 14 + 1 - bd;
                let log2wd = denom + shift - 1;
                let ox = ox * (1 << s8) + 1;
                for x in 0..w {
                    // a = ref0 (tmp), b = ref1
                    d[x] = ((b[x] as i32 * wx1 + a[x] as i32 * wx0 + (ox << log2wd)) >> (log2wd + 1)).clamp(0, max)
                        as u16;
                }
            }
            (Some(b), _) => {
                let b = &b[y * MAX_PB..y * MAX_PB + w];
                let shift = 14 + 1 - bd;
                let off = 1 << (shift - 1);
                for x in 0..w {
                    d[x] = ((b[x] as i32 + a[x] as i32 + off) >> shift).clamp(0, max) as u16;
                }
            }
            (None, Weight::Bi(..)) => {}
        }
    }
}

/// predict_block writes with stride w; re-layout into MAX_PB stride buffers.
#[allow(clippy::too_many_arguments)]
fn predict_into(
    src: &Plane,
    x_off: i32,
    y_off: i32,
    w: usize,
    h: usize,
    mx: usize,
    my: usize,
    luma: bool,
    bd: u32,
    out: &mut [i16],
) {
    let mut tmp = [0i16; MAX_PB * MAX_PB];
    predict_block(src, x_off, y_off, w, h, mx, my, luma, bd, &mut tmp);
    for y in 0..h {
        out[y * MAX_PB..y * MAX_PB + w].copy_from_slice(&tmp[y * w..y * w + w]);
    }
}

impl SliceDec<'_> {
    // ------------------------------------------------------------ helpers
    #[inline(always)]
    fn mvf_at(&self, x: i32, y: i32) -> MvField {
        let s = self.sps.log2_min_pu_size;
        if x < 0 || y < 0 {
            return MvField::default();
        }
        let idx = (y >> s) as usize * self.f.min_pu_width + (x >> s) as usize;
        self.f.tab_mvf.get(idx).copied().unwrap_or_default()
    }

    #[inline(always)]
    fn available(&self, cand: bool, x: i32, y: i32) -> bool {
        cand && self.mvf_at(x, y).pred_flag != PF_INTRA
    }

    /// mvs.c z_scan_block_avail
    fn z_scan_block_avail(&self, x_curr: i32, y_curr: i32, x_n: i32, y_n: i32) -> bool {
        let sps = self.sps;
        let l = sps.log2_ctb_size;
        if (y_n >> l) < (y_curr >> l) || (x_n >> l) < (x_curr >> l) {
            return true;
        }
        let m = sps.tb_mask as i32;
        let lt = sps.log2_min_tb_size;
        let curr = self.pps.min_tb_addr_zs((x_curr >> lt) & m, (y_curr >> lt) & m);
        let n = self.pps.min_tb_addr_zs((x_n >> lt) & m, (y_n >> lt) & m);
        n <= curr
    }

    #[inline(always)]
    fn is_diff_mer(&self, xn: i32, yn: i32, xp: i32, yp: i32) -> bool {
        let p = self.pps.log2_parallel_merge_level;
        xn >> p == xp >> p && yn >> p == yp >> p
    }

    // ------------------------------------------------------------ TMVP
    #[allow(clippy::too_many_arguments)]
    fn check_mvset(
        &self,
        mv_col: Mv,
        col_poc: i32,
        x: usize,
        ref_idx_lx: usize,
        col_rpl: &[RplInfo; 2],
        list_col: usize,
        refidx_col: usize,
    ) -> Option<Mv> {
        let cur_lt = self.rpl[x].is_long_term[ref_idx_lx];
        let col_lt = col_rpl[list_col].is_long_term[refidx_col];
        if cur_lt != col_lt {
            return None;
        }
        let col_poc_diff = col_poc.wrapping_sub(col_rpl[list_col].poc[refidx_col]);
        let cur_poc_diff = self.f.poc.wrapping_sub(self.rpl[x].poc[ref_idx_lx]);
        if cur_lt || col_poc_diff == cur_poc_diff || col_poc_diff == 0 {
            Some(mv_col)
        } else {
            Some(mv_scale(mv_col, col_poc_diff, cur_poc_diff))
        }
    }

    fn derive_temporal_colocated_mvs(
        &self,
        temp_col: MvField,
        ref_idx_lx: usize,
        x: usize,
        col_poc: i32,
        col_rpl: &[RplInfo; 2],
    ) -> Option<Mv> {
        let set = |l: usize| self.check_mvset(temp_col.mv[l], col_poc, x, ref_idx_lx, col_rpl, l, ri(temp_col.ref_idx[l]));
        match temp_col.pred_flag {
            PF_INTRA => None,
            PF_L1 => set(1),
            PF_L0 => set(0),
            PF_BI => {
                let mut check_diffpicount = 0;
                for j in 0..2 {
                    let r = &self.rpl[j];
                    if r.poc[..r.nb_refs.min(16)].iter().any(|&p| p > self.f.poc) {
                        check_diffpicount += 1;
                    }
                }
                if check_diffpicount == 0 {
                    set(x)
                } else if self.sh.collocated_list == 1 {
                    set(0)
                } else {
                    set(1)
                }
            }
            _ => None,
        }
    }

    /// mvs.c temporal_luma_motion_vector
    #[allow(clippy::too_many_arguments)]
    fn temporal_luma_motion_vector(&self, x0: i32, y0: i32, w: i32, h: i32, ref_idx: usize, x: usize) -> Option<Mv> {
        let col: &FrameData = self.collocated?;
        let sps = self.sps;
        let lpu = sps.log2_min_pu_size;
        let fetch = |xx: i32, yy: i32| -> (MvField, &[RplInfo; 2]) {
            let idx = (yy >> lpu) as usize * col.min_pu_width + (xx >> lpu) as usize;
            let mvf = col.tab_mvf.get(idx).copied().unwrap_or_default();
            let l = sps.log2_ctb_size;
            let ctb = (yy >> l) as usize * sps.ctb_width as usize + (xx >> l) as usize;
            let si = col.rpl_tab.get(ctb).copied().unwrap_or(0) as usize;
            let rpl = col.slice_rpl.get(si).or_else(|| col.slice_rpl.first());
            (mvf, rpl.unwrap_or(&EMPTY_RPL))
        };
        if col.tab_mvf.is_empty() {
            return None;
        }
        let mut avail = None;
        // bottom right collocated motion vector
        let xb = x0 + w;
        let yb = y0 + h;
        if (y0 >> sps.log2_ctb_size) == (yb >> sps.log2_ctb_size) && yb < sps.height as i32 && xb < sps.width as i32 {
            let (xx, yy) = (xb & !15, yb & !15);
            let (tc, rpl) = fetch(xx, yy);
            avail = self.derive_temporal_colocated_mvs(tc, ref_idx, x, col.poc, rpl);
        }
        if avail.is_none() {
            let (xx, yy) = ((x0 + (w >> 1)) & !15, (y0 + (h >> 1)) & !15);
            let (tc, rpl) = fetch(xx, yy);
            avail = self.derive_temporal_colocated_mvs(tc, ref_idx, x, col.poc, rpl);
        }
        avail
    }

    // ------------------------------------------------------------ merge
    /// mvs.c derive_spatial_merge_candidates (+ temporal, combined, zero)
    #[allow(clippy::too_many_arguments)]
    fn derive_merge_candidates(
        &self,
        x0: i32,
        y0: i32,
        n_pb_w: i32,
        n_pb_h: i32,
        single_mcl: bool,
        part_idx: i32,
        merge_idx: usize,
    ) -> MvField {
        let sps = self.sps;
        let sh = self.sh;
        let na = self.na;
        let mut list = [MvField::default(); 5];
        let mut n = 0usize;
        macro_rules! push {
            ($c:expr) => {{
                list[n] = $c;
                if merge_idx == n {
                    return list[n];
                }
                n += 1;
            }};
        }
        let (xa1, ya1) = (x0 - 1, y0 + n_pb_h - 1);
        let (xb1, yb1) = (x0 + n_pb_w - 1, y0 - 1);
        let (xb0, yb0) = (x0 + n_pb_w, y0 - 1);
        let (xa0, ya0) = (x0 - 1, y0 + n_pb_h);
        let (xb2, yb2) = (x0 - 1, y0 - 1);
        let nb_refs = if sh.slice_type == SLICE_P { sh.nb_refs[0] } else { sh.nb_refs[0].min(sh.nb_refs[1]) } as i32;
        let pm = self.cu.part_mode;

        let a1_av = if (!single_mcl && part_idx == 1 && (pm == PART_NX2N || pm == PART_NLX2N || pm == PART_NRX2N))
            || self.is_diff_mer(xa1, ya1, x0, y0)
        {
            false
        } else {
            self.available(na.cand_left, xa1, ya1)
        };
        let a1 = if a1_av { self.mvf_at(xa1, ya1) } else { MvField::default() };
        if a1_av {
            push!(a1);
        }

        let b1_av = if (!single_mcl && part_idx == 1 && (pm == PART_2NXN || pm == PART_2NXNU || pm == PART_2NXND))
            || self.is_diff_mer(xb1, yb1, x0, y0)
        {
            false
        } else {
            self.available(na.cand_up, xb1, yb1)
        };
        let b1 = if b1_av { self.mvf_at(xb1, yb1) } else { MvField::default() };
        if b1_av && !(a1_av && compare_mv_ref_idx(&b1, &a1)) {
            push!(b1);
        }

        let b0_av = xb0 < sps.width as i32
            && self.available(na.cand_up_right_sap, xb0, yb0)
            && self.z_scan_block_avail(x0, y0, xb0, yb0)
            && !self.is_diff_mer(xb0, yb0, x0, y0);
        if b0_av {
            let b0 = self.mvf_at(xb0, yb0);
            if !(b1_av && compare_mv_ref_idx(&b0, &b1)) {
                push!(b0);
            }
        }

        let a0_av = self.available(na.cand_bottom_left, xa0, ya0)
            && ya0 < sps.height as i32
            && self.z_scan_block_avail(x0, y0, xa0, ya0)
            && !self.is_diff_mer(xa0, ya0, x0, y0);
        if a0_av {
            let a0 = self.mvf_at(xa0, ya0);
            if !(a1_av && compare_mv_ref_idx(&a0, &a1)) {
                push!(a0);
            }
        }

        let b2_av = self.available(na.cand_up_left, xb2, yb2) && !self.is_diff_mer(xb2, yb2, x0, y0);
        if b2_av {
            let b2 = self.mvf_at(xb2, yb2);
            if !(a1_av && compare_mv_ref_idx(&b2, &a1)) && !(b1_av && compare_mv_ref_idx(&b2, &b1)) && n != 4 {
                push!(b2);
            }
        }

        let max = (sh.max_num_merge_cand as usize).min(5);
        if sh.slice_temporal_mvp_enabled_flag && n < max {
            let l0 = self.temporal_luma_motion_vector(x0, y0, n_pb_w, n_pb_h, 0, 0);
            let l1 = if sh.slice_type == SLICE_B {
                self.temporal_luma_motion_vector(x0, y0, n_pb_w, n_pb_h, 0, 1)
            } else {
                None
            };
            if l0.is_some() || l1.is_some() {
                push!(MvField {
                    pred_flag: l0.is_some() as u8 + ((l1.is_some() as u8) << 1),
                    ref_idx: [0, 0],
                    mv: [l0.unwrap_or_default(), l1.unwrap_or_default()],
                });
            }
        }

        let nb_orig = n;
        if sh.slice_type == SLICE_B && nb_orig > 1 && nb_orig < max {
            let mut comb_idx = 0;
            while n < max && comb_idx < nb_orig * (nb_orig - 1) {
                let l0c = list[L0_L1_CAND_IDX[comb_idx][0]];
                let l1c = list[L0_L1_CAND_IDX[comb_idx][1]];
                if (l0c.pred_flag & PF_L0) != 0
                    && (l1c.pred_flag & PF_L1) != 0
                    && (self.rpl[0].poc[ri(l0c.ref_idx[0])] != self.rpl[1].poc[ri(l1c.ref_idx[1])]
                        || l0c.mv[0] != l1c.mv[1])
                {
                    push!(MvField {
                        ref_idx: [l0c.ref_idx[0], l1c.ref_idx[1]],
                        pred_flag: PF_BI,
                        mv: [l0c.mv[0], l1c.mv[1]],
                    });
                }
                comb_idx += 1;
            }
        }

        let mut zero_idx = 0i32;
        while n < max {
            let r = if zero_idx < nb_refs { zero_idx as i8 } else { 0 };
            push!(MvField {
                pred_flag: PF_L0 + (((sh.slice_type == SLICE_B) as u8) << 1),
                mv: [Mv::default(); 2],
                ref_idx: [r, r],
            });
            zero_idx += 1;
        }
        list[merge_idx.min(4)]
    }

    /// mvs.c ff_hevc_luma_mv_merge_mode
    #[allow(clippy::too_many_arguments)]
    fn luma_mv_merge_mode(
        &mut self,
        mut x0: i32,
        mut y0: i32,
        mut n_pb_w: i32,
        mut n_pb_h: i32,
        log2_cb_size: u32,
        mut part_idx: i32,
        merge_idx: usize,
    ) -> MvField {
        let ncs = 1i32 << log2_cb_size;
        let (w2, h2) = (n_pb_w, n_pb_h);
        let mut single = false;
        if self.pps.log2_parallel_merge_level > 2 && ncs == 8 {
            single = true;
            x0 = self.cu.x;
            y0 = self.cu.y;
            n_pb_w = ncs;
            n_pb_h = ncs;
            part_idx = 0;
        }
        self.set_neighbour_available(x0, y0, n_pb_w, n_pb_h);
        let mut mv = self.derive_merge_candidates(x0, y0, n_pb_w, n_pb_h, single, part_idx, merge_idx);
        if mv.pred_flag == PF_BI && w2 + h2 == 12 {
            mv.pred_flag = PF_L0;
        }
        mv
    }

    // ------------------------------------------------------------ AMVP
    fn mv_mp_mode_mx(&self, xx: i32, yy: i32, pfi: usize, lx: usize, ref_idx: usize) -> Option<Mv> {
        let t = self.mvf_at(xx, yy);
        if t.pred_flag & (1 << pfi) != 0 && self.rpl[pfi].poc[ri(t.ref_idx[pfi])] == self.rpl[lx].poc[ref_idx] {
            return Some(t.mv[pfi]);
        }
        None
    }

    fn mv_mp_mode_mx_lt(&self, xx: i32, yy: i32, pfi: usize, lx: usize, ref_idx: usize) -> Option<Mv> {
        let t = self.mvf_at(xx, yy);
        if t.pred_flag & (1 << pfi) != 0 {
            let cur_lt = self.rpl[lx].is_long_term[ref_idx];
            let col_lt = self.rpl[pfi].is_long_term[ri(t.ref_idx[pfi])];
            if col_lt == cur_lt {
                let mut mv = t.mv[pfi];
                if !cur_lt {
                    // dist_scale
                    let ref_pic_elist = self.rpl[pfi].poc[ri(t.ref_idx[pfi])];
                    let ref_pic_curr = self.rpl[lx].poc[ref_idx];
                    if ref_pic_elist != ref_pic_curr {
                        let mut poc_diff = self.f.poc.wrapping_sub(ref_pic_elist);
                        if poc_diff == 0 {
                            poc_diff = 1;
                        }
                        mv = mv_scale(mv, poc_diff, self.f.poc.wrapping_sub(ref_pic_curr));
                    }
                }
                return Some(mv);
            }
        }
        None
    }

    /// mvs.c ff_hevc_luma_mv_mvp_mode
    #[allow(clippy::too_many_arguments)]
    fn luma_mv_mvp_mode(&self, x0: i32, y0: i32, n_pb_w: i32, n_pb_h: i32, mv: &mut MvField, mvp_flag: usize, lx: usize) {
        let sps = self.sps;
        let na = self.na;
        let ref_idx = ri(mv.ref_idx[lx]);
        let (l0, l1) = (lx, 1 - lx);
        let (xa0, ya0) = (x0 - 1, y0 + n_pb_h);
        let a0 = self.available(na.cand_bottom_left, xa0, ya0)
            && ya0 < sps.height as i32
            && self.z_scan_block_avail(x0, y0, xa0, ya0);
        let (xa1, ya1) = (x0 - 1, y0 + n_pb_h - 1);
        let a1 = self.available(na.cand_left, xa1, ya1);
        let is_scaled = a0 || a1;
        let mp = |xx, yy, p| self.mv_mp_mode_mx(xx, yy, p, lx, ref_idx);
        let mplt = |xx, yy, p| self.mv_mp_mode_mx_lt(xx, yy, p, lx, ref_idx);

        let mut mxa = None;
        if a0 {
            mxa = mp(xa0, ya0, l0).or_else(|| mp(xa0, ya0, l1));
        }
        if mxa.is_none() && a1 {
            mxa = mp(xa1, ya1, l0).or_else(|| mp(xa1, ya1, l1));
        }
        if mxa.is_none() && a0 {
            mxa = mplt(xa0, ya0, l0).or_else(|| mplt(xa0, ya0, l1));
        }
        if mxa.is_none() && a1 {
            mxa = mplt(xa1, ya1, l0).or_else(|| mplt(xa1, ya1, l1));
        }

        let (xb0, yb0) = (x0 + n_pb_w, y0 - 1);
        let b0 = xb0 < sps.width as i32
            && self.available(na.cand_up_right_sap, xb0, yb0)
            && self.z_scan_block_avail(x0, y0, xb0, yb0);
        let (xb1, yb1) = (x0 + n_pb_w - 1, y0 - 1);
        let b1 = self.available(na.cand_up, xb1, yb1);
        let (xb2, yb2) = (x0 - 1, y0 - 1);
        let b2 = self.available(na.cand_up_left, xb2, yb2);

        let mut mxb = None;
        if b0 {
            mxb = mp(xb0, yb0, l0).or_else(|| mp(xb0, yb0, l1));
        }
        if mxb.is_none() && b1 {
            mxb = mp(xb1, yb1, l0).or_else(|| mp(xb1, yb1, l1));
        }
        if mxb.is_none() && b2 {
            mxb = mp(xb2, yb2, l0).or_else(|| mp(xb2, yb2, l1));
        }

        if !is_scaled {
            if mxb.is_some() {
                mxa = mxb;
            }
            mxb = None;
            if b0 {
                mxb = mplt(xb0, yb0, l0).or_else(|| mplt(xb0, yb0, l1));
            }
            if b1 && mxb.is_none() {
                mxb = mplt(xb1, yb1, l0).or_else(|| mplt(xb1, yb1, l1));
            }
            if b2 && mxb.is_none() {
                mxb = mplt(xb2, yb2, l0).or_else(|| mplt(xb2, yb2, l1));
            }
        }

        let mut cands = [Mv::default(); 2];
        let mut num = 0usize;
        if let Some(a) = mxa {
            cands[num] = a;
            num += 1;
        }
        if let Some(b) = mxb {
            if mxa.is_none() || mxa != Some(b) {
                cands[num] = b;
                num += 1;
            }
        }
        if num < 2 && self.sh.slice_temporal_mvp_enabled_flag && mvp_flag == num {
            if let Some(c) = self.temporal_luma_motion_vector(x0, y0, n_pb_w, n_pb_h, ref_idx, lx) {
                cands[num] = c;
            }
        }
        mv.mv[lx] = cands[mvp_flag & 1];
    }

    // ------------------------------------------------------------ syntax
    fn merge_idx_decode(&mut self) -> usize {
        let mut i = self.bin(MERGE_IDX) as usize;
        if i != 0 {
            let max = self.sh.max_num_merge_cand as usize;
            while i + 1 < max && self.byp() != 0 {
                i += 1;
            }
        }
        i
    }

    fn inter_pred_idc_decode(&mut self, w: i32, h: i32) -> u32 {
        if w + h == 12 {
            return self.bin(INTER_PRED_IDC + 4);
        }
        if self.bin(INTER_PRED_IDC + (self.ct_depth as usize).min(3)) != 0 {
            return PRED_BI;
        }
        self.bin(INTER_PRED_IDC + 4)
    }

    fn ref_idx_lx_decode(&mut self, num: u32) -> i8 {
        let max = num as i32 - 1;
        let max_ctx = max.min(2);
        let mut i = 0i32;
        while i < max_ctx && self.bin(REF_IDX_L0 + i as usize) != 0 {
            i += 1;
        }
        if i == 2 {
            while i < max && self.byp() != 0 {
                i += 1;
            }
        }
        i as i8
    }

    fn mvd_decode(&mut self) -> i16 {
        let mut ret: u32 = 2;
        let mut k = 1u32;
        while k < 31 && self.byp() != 0 {
            ret = ret.wrapping_add(1 << k);
            k += 1;
        }
        if k == 31 {
            return 0;
        }
        while k > 0 {
            k -= 1;
            ret = ret.wrapping_add(self.byp() << k);
        }
        let v = ret as i32;
        let v = if self.byp() != 0 { v.wrapping_neg() } else { v };
        v as i16
    }

    /// cabac.c ff_hevc_hls_mvd_coding
    fn mvd_coding(&mut self) {
        let mut x = self.bin(ABS_MVD_GREATER0_FLAG);
        let mut y = self.bin(ABS_MVD_GREATER0_FLAG);
        if x != 0 {
            x += self.bin(ABS_MVD_GREATER1_FLAG + 1);
        }
        if y != 0 {
            y += self.bin(ABS_MVD_GREATER1_FLAG + 1);
        }
        self.pu.mvd.x = match x {
            2 => self.mvd_decode(),
            1 => 1 - 2 * self.byp() as i16,
            _ => 0,
        };
        self.pu.mvd.y = match y {
            2 => self.mvd_decode(),
            1 => 1 - 2 * self.byp() as i16,
            _ => 0,
        };
    }

    /// hevcdec.c hevc_luma_mv_mvp_mode
    fn amvp(&mut self, x0: i32, y0: i32, w: i32, h: i32, mv: &mut MvField) {
        self.set_neighbour_available(x0, y0, w, h);
        mv.pred_flag = 0;
        let mut idc = PRED_L0;
        if self.sh.slice_type == SLICE_B {
            idc = self.inter_pred_idc_decode(w, h);
        }
        if idc != PRED_L1 {
            if self.sh.nb_refs[0] != 0 {
                mv.ref_idx[0] = self.ref_idx_lx_decode(self.sh.nb_refs[0]);
            }
            mv.pred_flag = PF_L0;
            self.mvd_coding();
            let f = self.bin(MVP_LX_FLAG) as usize;
            self.luma_mv_mvp_mode(x0, y0, w, h, mv, f, 0);
            mv.mv[0].x = mv.mv[0].x.wrapping_add(self.pu.mvd.x);
            mv.mv[0].y = mv.mv[0].y.wrapping_add(self.pu.mvd.y);
        }
        if idc != PRED_L0 {
            if self.sh.nb_refs[1] != 0 {
                mv.ref_idx[1] = self.ref_idx_lx_decode(self.sh.nb_refs[1]);
            }
            if self.sh.mvd_l1_zero_flag && idc == PRED_BI {
                self.pu.mvd = Mv::default();
            } else {
                self.mvd_coding();
            }
            mv.pred_flag += PF_L1;
            let f = self.bin(MVP_LX_FLAG) as usize;
            self.luma_mv_mvp_mode(x0, y0, w, h, mv, f, 1);
            mv.mv[1].x = mv.mv[1].x.wrapping_add(self.pu.mvd.x);
            mv.mv[1].y = mv.mv[1].y.wrapping_add(self.pu.mvd.y);
        }
    }

    /// hevcdec.c hls_prediction_unit
    #[allow(clippy::too_many_arguments)]
    pub fn prediction_unit(
        &mut self,
        x0: i32,
        y0: i32,
        n_pb_w: i32,
        n_pb_h: i32,
        log2_cb_size: u32,
        part_idx: i32,
        _idx: i32,
    ) -> Result<()> {
        let sps = self.sps;
        let lmin = sps.log2_min_cb_size;
        let mcw = sps.min_cb_width as usize;
        let skip = self.t.skip_flag[(y0 >> lmin) as usize * mcw + (x0 >> lmin) as usize] != 0;
        if !skip {
            self.pu.merge_flag = self.bin(MERGE_FLAG) != 0;
        }
        let mut mv = MvField::default();
        if skip || self.pu.merge_flag {
            let merge_idx = if self.sh.max_num_merge_cand > 1 { self.merge_idx_decode() } else { 0 };
            mv = self.luma_mv_merge_mode(x0, y0, n_pb_w, n_pb_h, log2_cb_size, part_idx, merge_idx);
        } else {
            self.amvp(x0, y0, n_pb_w, n_pb_h, &mut mv);
        }

        let lpu = sps.log2_min_pu_size;
        let (x_pu, y_pu) = ((x0 >> lpu) as usize, (y0 >> lpu) as usize);
        let mpw = self.f.min_pu_width;
        for j in 0..(n_pb_h >> lpu) as usize {
            for i in 0..(n_pb_w >> lpu) as usize {
                if let Some(m) = self.f.tab_mvf.get_mut((y_pu + j) * mpw + x_pu + i) {
                    *m = mv;
                }
            }
        }

        let refs = self.refs;
        let mut r0 = None;
        let mut r1 = None;
        if mv.pred_flag & PF_L0 != 0 {
            r0 = refs[0].get(ri(mv.ref_idx[0])).and_then(|r| r.as_ref());
            if r0.is_none() {
                return Ok(());
            }
        }
        if mv.pred_flag & PF_L1 != 0 {
            r1 = refs[1].get(ri(mv.ref_idx[1])).and_then(|r| r.as_ref());
            if r1.is_none() {
                return Ok(());
            }
        }
        if mv.pred_flag == PF_INTRA {
            return Ok(());
        }

        let st = self.sh.slice_type;
        let weight_flag =
            (st == SLICE_P && self.pps.weighted_pred_flag) || (st == SLICE_B && self.pps.weighted_bipred_flag);
        let sh = self.sh;
        let pw = &sh.pw;
        let bd = self.f.bit_depth;
        let (w, h) = (n_pb_w as usize, n_pb_h as usize);
        let (r0i, r1i) = (ri(mv.ref_idx[0]), ri(mv.ref_idx[1]));
        let [p0, p1] = &mut *self.mc_tmp;
        let (p0, p1): (&mut [i16], &mut [i16]) = (&mut p0[..], &mut p1[..]);

        for c in 0..3usize {
            let luma = c == 0;
            let (xs, ys) = if luma { (0, 0) } else { (sps.hshift[1], sps.vshift[1]) };
            let (bx, by, bw, bh) = ((x0 >> xs) as usize, (y0 >> ys) as usize, w >> xs, h >> ys);
            if bw == 0 || bh == 0 {
                continue;
            }
            let frac = |m: &Mv| -> (i32, i32, usize, usize) {
                if luma {
                    ((m.x >> 2) as i32, (m.y >> 2) as i32, (m.x & 3) as usize, (m.y & 3) as usize)
                } else {
                    let (hx, vy) = (2 + xs, 2 + ys);
                    let mx = (m.x as i32 & ((1 << hx) - 1)) << (1 - xs);
                    let my = (m.y as i32 & ((1 << vy) - 1)) << (1 - ys);
                    ((m.x as i32) >> hx, (m.y as i32) >> vy, mx as usize, my as usize)
                }
            };
            let (wd, wt0, wo0, wt1, wo1) = if luma {
                (
                    pw.luma_log2_weight_denom,
                    pw.luma_weight[0][r0i],
                    pw.luma_offset[0][r0i],
                    pw.luma_weight[1][r1i],
                    pw.luma_offset[1][r1i],
                )
            } else {
                (
                    pw.chroma_log2_weight_denom,
                    pw.chroma_weight[0][r0i][c - 1],
                    pw.chroma_offset[0][r0i][c - 1],
                    pw.chroma_weight[1][r1i][c - 1],
                    pw.chroma_offset[1][r1i][c - 1],
                )
            };
            match (r0, r1) {
                (Some(a), Some(b)) => {
                    let (dx0, dy0, mx0, my0) = frac(&mv.mv[0]);
                    let (dx1, dy1, mx1, my1) = frac(&mv.mv[1]);
                    predict_into(&a.planes[c], bx as i32 + dx0, by as i32 + dy0, bw, bh, mx0, my0, luma, bd, p0);
                    predict_into(&b.planes[c], bx as i32 + dx1, by as i32 + dy1, bw, bh, mx1, my1, luma, bd, p1);
                    let wt = if weight_flag { Weight::Bi(wd, wt0, wt1, wo0 + wo1) } else { Weight::None };
                    store(&mut self.f.planes[c], bx, by, bw, bh, &p0, Some(&p1), wt, bd);
                }
                (Some(r), None) | (None, Some(r)) => {
                    let l = if r0.is_some() { 0 } else { 1 };
                    let (dx, dy, mx, my) = frac(&mv.mv[l]);
                    predict_into(&r.planes[c], bx as i32 + dx, by as i32 + dy, bw, bh, mx, my, luma, bd, p0);
                    let wt = if weight_flag {
                        if l == 0 {
                            Weight::Uni(wd, wt0, wo0)
                        } else {
                            Weight::Uni(wd, wt1, wo1)
                        }
                    } else {
                        Weight::None
                    };
                    store(&mut self.f.planes[c], bx, by, bw, bh, &p0, None, wt, bd);
                }
                (None, None) => {}
            }
        }
        Ok(())
    }
}

static EMPTY_RPL: [RplInfo; 2] = [RplInfo { poc: [0; 16], is_long_term: [false; 16], nb_refs: 0 }; 2];
