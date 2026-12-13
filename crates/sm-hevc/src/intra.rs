// Intra sample prediction (8.4.4.2): reference sample substitution,
// filtering and planar / DC / angular prediction.
// Origin: port of FFmpeg libavcodec/hevc/pred_template.c, LGPL-2.1-or-later.

use crate::frame::{MvField, Plane, PF_INTRA};
use crate::ps::{Pps, Sps};

#[derive(Clone, Copy, Default)]
pub struct Neighbours {
    pub cand_bottom_left: bool,
    pub cand_left: bool,
    pub cand_up_left: bool,
    pub cand_up: bool,
    pub cand_up_right: bool,
    pub cand_up_right_sap: bool,
}

const INTRA_PLANAR: u32 = 0;
const INTRA_DC: u32 = 1;

// Index -1 of a reference array lives at offset 0.
const O: isize = 1;
const ARR: usize = 2 * 64 + 1 + 4;

struct Ctx<'a> {
    sps: &'a Sps,
    tab_mvf: &'a [MvField],
    x0: i32,
    y0: i32,
    hshift: u32,
    vshift: u32,
}

impl Ctx<'_> {
    #[inline]
    fn is_intra(&self, x: i32, y: i32) -> bool {
        let s = self.sps.log2_min_pu_size;
        let px = (self.x0 + x * (1 << self.hshift)) >> s;
        let py = (self.y0 + y * (1 << self.vshift)) >> s;
        if px < 0 || py < 0 || px >= self.sps.min_pu_width as i32 || py >= self.sps.min_pu_height as i32 {
            return false;
        }
        self.tab_mvf[(py * self.sps.min_pu_width as i32 + px) as usize].pred_flag == PF_INTRA
    }
    #[inline]
    fn mvf_intra(&self, px: i32, py: i32) -> bool {
        if px < 0 || py < 0 || px >= self.sps.min_pu_width as i32 || py >= self.sps.min_pu_height as i32 {
            return false;
        }
        self.tab_mvf[(py * self.sps.min_pu_width as i32 + px) as usize].pred_flag == PF_INTRA
    }
}

#[inline(always)]
fn g(a: &[u16; ARR], i: isize) -> u16 {
    a[(i + O) as usize]
}
#[inline(always)]
fn s(a: &mut [u16; ARR], i: isize, v: u16) {
    a[(i + O) as usize] = v;
}
/// EXTEND: writes `len` rounded up to a multiple of 4, like AV_WN4P.
#[inline]
fn extend(a: &mut [u16; ARR], start: isize, val: u16, len: isize) {
    let mut i = 0;
    while i < len {
        for k in 0..4 {
            let idx = start + i + k;
            if idx + O >= 0 && ((idx + O) as usize) < ARR {
                a[(idx + O) as usize] = val;
            }
        }
        i += 4;
    }
}

#[allow(clippy::too_many_arguments)]
pub fn intra_pred(
    sps: &Sps,
    pps: &Pps,
    plane: &mut Plane,
    tab_mvf: &[MvField],
    na: &Neighbours,
    x0: i32,
    y0: i32,
    log2_size: u32,
    c_idx: usize,
    mode: u32,
) {
    let bit_depth = sps.bit_depth;
    let hshift = sps.hshift[c_idx];
    let vshift = sps.vshift[c_idx];
    let size = 1i32 << log2_size;
    let size_in_luma_h = size << hshift;
    let size_in_tbs_h = size_in_luma_h >> sps.log2_min_tb_size;
    let size_in_luma_v = size << vshift;
    let size_in_tbs_v = size_in_luma_v >> sps.log2_min_tb_size;
    let x = (x0 >> hshift) as usize;
    let y = (y0 >> vshift) as usize;
    let tb_mask = sps.tb_mask as i32;
    let x_tb = (x0 >> sps.log2_min_tb_size) & tb_mask;
    let y_tb = (y0 >> sps.log2_min_tb_size) & tb_mask;
    let spin = c_idx != 0 && size_in_tbs_v == 0 && ((2 * y0) & (1 << sps.log2_min_tb_size)) != 0;
    let cur_tb_addr = pps.min_tb_addr_zs(x_tb, y_tb);
    let stride = plane.stride;
    let cx = Ctx { sps, tab_mvf, x0, y0, hshift, vshift };

    let mut left = [0u16; ARR];
    let mut top = [0u16; ARR];
    let mut fleft = [0u16; ARR];
    let mut ftop = [0u16; ARR];

    let mut cand_bottom_left = na.cand_bottom_left
        && cur_tb_addr > pps.min_tb_addr_zs(x_tb - 1, (y_tb + size_in_tbs_v + spin as i32) & tb_mask);
    let mut cand_left = na.cand_left;
    let mut cand_up_left = na.cand_up_left;
    let mut cand_up = na.cand_up;
    let mut cand_up_right = na.cand_up_right
        && !spin
        && cur_tb_addr > pps.min_tb_addr_zs((x_tb + size_in_tbs_h) & tb_mask, y_tb - 1);

    let width = sps.width as i32;
    let height = sps.height as i32;
    let bottom_left_size = ((y0 + 2 * size_in_luma_v).min(height) - (y0 + size_in_luma_v)) >> vshift;
    let top_right_size = ((x0 + 2 * size_in_luma_h).min(width) - (x0 + size_in_luma_h)) >> hshift;

    let pos = |plane: &Plane, dx: i32, dy: i32| -> u16 {
        let px = x as i32 + dx;
        let py = y as i32 + dy;
        if px < 0 || py < 0 || px as usize >= plane.width || py as usize >= plane.height {
            return 0;
        }
        plane.data[py as usize * stride + px as usize]
    };

    let size_i = size as isize;
    if pps.constrained_intra_pred_flag {
        let lpu = sps.log2_min_pu_size;
        let size_in_luma_pu_v = size_in_luma_v >> lpu;
        let mut size_in_luma_pu_h = size_in_luma_h >> lpu;
        let on_pu_edge_x = (x0 & ((1 << lpu) - 1)) == 0;
        let on_pu_edge_y = (y0 & ((1 << lpu) - 1)) == 0;
        if size_in_luma_pu_h == 0 {
            size_in_luma_pu_h += 1;
        }
        let mpw = sps.min_pu_width as i32;
        let mph = sps.min_pu_height as i32;
        if cand_bottom_left && on_pu_edge_x {
            let x_left_pu = (x0 - 1) >> lpu;
            let y_bottom_pu = (y0 + size_in_luma_v) >> lpu;
            let max = size_in_luma_pu_v.min(mph - y_bottom_pu);
            cand_bottom_left = false;
            let mut i = 0;
            while i < max {
                cand_bottom_left |= cx.mvf_intra(x_left_pu, y_bottom_pu + i);
                i += 2;
            }
        }
        if cand_left && on_pu_edge_x {
            let x_left_pu = (x0 - 1) >> lpu;
            let y_left_pu = y0 >> lpu;
            let max = size_in_luma_pu_v.min(mph - y_left_pu);
            cand_left = false;
            let mut i = 0;
            while i < max {
                cand_left |= cx.mvf_intra(x_left_pu, y_left_pu + i);
                i += 2;
            }
        }
        if cand_up_left {
            cand_up_left = cx.mvf_intra((x0 - 1) >> lpu, (y0 - 1) >> lpu);
        }
        if cand_up && on_pu_edge_y {
            let x_top_pu = x0 >> lpu;
            let y_top_pu = (y0 - 1) >> lpu;
            let max = size_in_luma_pu_h.min(mpw - x_top_pu);
            cand_up = false;
            let mut i = 0;
            while i < max {
                cand_up |= cx.mvf_intra(x_top_pu + i, y_top_pu);
                i += 2;
            }
        }
        if cand_up_right && on_pu_edge_y {
            let y_top_pu = (y0 - 1) >> lpu;
            let x_right_pu = (x0 + size_in_luma_h) >> lpu;
            let max = size_in_luma_pu_h.min(mpw - x_right_pu);
            cand_up_right = false;
            let mut i = 0;
            while i < max {
                cand_up_right |= cx.mvf_intra(x_right_pu + i, y_top_pu);
                i += 2;
            }
        }
        // memset(.., 128, 2*MAX_TB_SIZE*sizeof(pixel)) writes 0x8080 for 16-bit pixels.
        let fill = if bit_depth > 8 { 0x8080 } else { 128 };
        for i in 0..64 {
            s(&mut left, i, fill);
            s(&mut top, i, fill);
        }
        s(&mut top, -1, 128);
    }

    if cand_up_left {
        let v = pos(plane, -1, -1);
        s(&mut left, -1, v);
        s(&mut top, -1, v);
    }
    if cand_up {
        for i in 0..size {
            s(&mut top, i as isize, pos(plane, i, -1));
        }
    }
    if cand_up_right {
        for i in size..2 * size {
            s(&mut top, i as isize, pos(plane, i, -1));
        }
        let v = pos(plane, size + top_right_size - 1, -1);
        extend(&mut top, (size + top_right_size) as isize, v, (size - top_right_size) as isize);
    }
    if cand_left {
        for i in 0..size {
            s(&mut left, i as isize, pos(plane, -1, i));
        }
    }
    if cand_bottom_left {
        for i in size..size + bottom_left_size {
            s(&mut left, i as isize, pos(plane, -1, i));
        }
        let v = pos(plane, -1, size + bottom_left_size - 1);
        extend(&mut left, (size + bottom_left_size) as isize, v, (size - bottom_left_size) as isize);
    }

    if pps.constrained_intra_pred_flag
        && (cand_bottom_left || cand_left || cand_up_left || cand_up || cand_up_right)
    {
        let mut size_max_x = if x0 + ((2 * size) << hshift) < width { 2 * size } else { (width - x0) >> hshift };
        let mut size_max_y = if y0 + ((2 * size) << vshift) < height { 2 * size } else { (height - y0) >> vshift };
        let mut j: i32 = size + if cand_bottom_left { bottom_left_size } else { 0 } - 1;
        if !cand_up_right {
            size_max_x = if x0 + (size << hshift) < width { size } else { (width - x0) >> hshift };
        }
        if !cand_bottom_left {
            size_max_y = if y0 + (size << vshift) < height { size } else { (height - y0) >> vshift };
        }
        if cand_bottom_left || cand_left || cand_up_left {
            while j > -1 && !cx.is_intra(-1, j) {
                j -= 1;
            }
            if !cx.is_intra(-1, j) {
                j = 0;
                while j < size_max_x && !cx.is_intra(j, -1) {
                    j += 1;
                }
                // EXTEND_LEFT_CIP(top, j, j + 1)
                let mut i = j;
                while i > j - (j + 1) {
                    if !cx.is_intra(i - 1, -1) {
                        let v = g(&top, i as isize);
                        s(&mut top, (i - 1) as isize, v);
                    }
                    i -= 1;
                }
                let v = g(&top, -1);
                s(&mut left, -1, v);
            }
        } else {
            j = 0;
            while j < size_max_x && !cx.is_intra(j, -1) {
                j += 1;
            }
            if j > 0 {
                // EXTEND_LEFT_CIP(top, j, j)
                let mut i = j;
                while i > 0 {
                    if !cx.is_intra(i - 1, -1) {
                        let v = g(&top, i as isize);
                        s(&mut top, (i - 1) as isize, v);
                    }
                    i -= 1;
                }
                let v = g(&top, 0);
                s(&mut top, -1, v);
            }
            let v = g(&top, -1);
            s(&mut left, -1, v);
        }
        let v = g(&top, -1);
        s(&mut left, -1, v);
        if cand_bottom_left || cand_left {
            // EXTEND_DOWN_CIP(left, 0, size_max_y)
            let mut a = g(&left, -1);
            let mut i = 0;
            while i < size_max_y {
                if !cx.is_intra(-1, i) {
                    for k in 0..4 {
                        s(&mut left, (i + k) as isize, a);
                    }
                } else {
                    a = g(&left, (i + 3) as isize);
                }
                i += 4;
            }
        }
        if !cand_left {
            let v = g(&left, -1);
            extend(&mut left, 0, v, size_i);
        }
        if !cand_bottom_left {
            let v = g(&left, size_i - 1);
            extend(&mut left, size_i, v, size_i);
        }
        if x0 != 0 && y0 != 0 {
            extend_up_cip(&cx, &mut left, size_max_y);
            if !cx.is_intra(-1, -1) {
                let v = g(&left, 0);
                s(&mut left, -1, v);
            }
        } else if x0 == 0 {
            extend(&mut left, 0, 0, size_max_y as isize);
        } else {
            extend_up_cip(&cx, &mut left, size_max_y);
        }
        let v = g(&left, -1);
        s(&mut top, -1, v);
        if y0 != 0 {
            // EXTEND_RIGHT_CIP(top, 0, size_max_x)
            let mut a = g(&left, -1);
            let mut i = 0;
            while i < size_max_x {
                if !cx.is_intra(i, -1) {
                    for k in 0..4 {
                        s(&mut top, (i + k) as isize, a);
                    }
                } else {
                    a = g(&top, (i + 3) as isize);
                }
                i += 4;
            }
        }
        if cand_bottom_left && bottom_left_size < size {
            let v = g(&left, (size + bottom_left_size - 1) as isize);
            extend(&mut left, (size + bottom_left_size) as isize, v, (size - bottom_left_size) as isize);
        }
        if cand_up_right && top_right_size < size {
            let v = g(&top, (size + top_right_size - 1) as isize);
            extend(&mut top, (size + top_right_size) as isize, v, (size - top_right_size) as isize);
        }
    }

    // Infer the unavailable samples
    if !cand_bottom_left {
        if cand_left {
            let v = g(&left, size_i - 1);
            extend(&mut left, size_i, v, size_i);
        } else if cand_up_left {
            let v = g(&left, -1);
            extend(&mut left, 0, v, 2 * size_i);
            cand_left = true;
        } else if cand_up {
            let v = g(&top, 0);
            s(&mut left, -1, v);
            extend(&mut left, 0, v, 2 * size_i);
            cand_up_left = true;
            cand_left = true;
        } else if cand_up_right {
            let v = g(&top, size_i);
            extend(&mut top, 0, v, size_i);
            s(&mut left, -1, v);
            extend(&mut left, 0, v, 2 * size_i);
            cand_up = true;
            cand_up_left = true;
            cand_left = true;
        } else {
            let v = 1u16 << (bit_depth - 1);
            s(&mut left, -1, v);
            extend(&mut top, 0, v, 2 * size_i);
            extend(&mut left, 0, v, 2 * size_i);
        }
    }
    if !cand_left {
        let v = g(&left, size_i);
        extend(&mut left, 0, v, size_i);
    }
    if !cand_up_left {
        let v = g(&left, 0);
        s(&mut left, -1, v);
    }
    if !cand_up {
        let v = g(&left, -1);
        extend(&mut top, 0, v, size_i);
    }
    if !cand_up_right {
        let v = g(&top, size_i - 1);
        extend(&mut top, size_i, v, size_i);
    }
    let v = g(&left, -1);
    s(&mut top, -1, v);

    // Filtering process
    let mut use_fl = false;
    let mut use_ft = false;
    if !sps.intra_smoothing_disabled && (c_idx == 0 || sps.chroma_format_idc == 3) && mode != INTRA_DC && size != 4 {
        let thresh = [7, 1, 0][(log2_size - 3) as usize];
        let min_dist = (mode as i32 - 26).abs().min((mode as i32 - 10).abs());
        if min_dist > thresh {
            let threshold = 1i32 << (bit_depth - 5);
            if sps.strong_intra_smoothing_enabled
                && c_idx == 0
                && log2_size == 5
                && (g(&top, -1) as i32 + g(&top, 63) as i32 - 2 * g(&top, 31) as i32).abs() < threshold
                && (g(&left, -1) as i32 + g(&left, 63) as i32 - 2 * g(&left, 31) as i32).abs() < threshold
            {
                // ref_filter_strong: filtered top, left in place
                let t_m1 = g(&top, -1) as i32;
                let t_63 = g(&top, 63) as i32;
                s(&mut ftop, -1, t_m1 as u16);
                s(&mut ftop, 63, t_63 as u16);
                for i in 0..63 {
                    s(&mut ftop, i, (((64 - (i as i32 + 1)) * t_m1 + (i as i32 + 1) * t_63 + 32) >> 6) as u16);
                }
                let l_m1 = g(&left, -1) as i32;
                let l_63 = g(&left, 63) as i32;
                for i in 0..63 {
                    s(&mut left, i, (((64 - (i as i32 + 1)) * l_m1 + (i as i32 + 1) * l_63 + 32) >> 6) as u16);
                }
                use_ft = true;
            } else {
                // ref_filter_3tap
                let n = 2 * size_i;
                s(&mut fleft, n - 1, g(&left, n - 1));
                s(&mut ftop, n - 1, g(&top, n - 1));
                let mut i = n - 2;
                while i >= 0 {
                    let v = (g(&left, i + 1) as u32 + 2 * g(&left, i) as u32 + g(&left, i - 1) as u32 + 2) >> 2;
                    s(&mut fleft, i, v as u16);
                    i -= 1;
                }
                let c = (g(&left, 0) as u32 + 2 * g(&left, -1) as u32 + g(&top, 0) as u32 + 2) >> 2;
                s(&mut ftop, -1, c as u16);
                s(&mut fleft, -1, c as u16);
                let mut i = n - 2;
                while i >= 0 {
                    let v = (g(&top, i + 1) as u32 + 2 * g(&top, i) as u32 + g(&top, i - 1) as u32 + 2) >> 2;
                    s(&mut ftop, i, v as u16);
                    i -= 1;
                }
                use_fl = true;
                use_ft = true;
            }
        }
    }
    let top_r: &[u16; ARR] = if use_ft { &ftop } else { &top };
    let left_r: &[u16; ARR] = if use_fl { &fleft } else { &left };

    let base = y * stride + x;
    let n = size as usize;
    let dst = &mut plane.data;
    match mode {
        INTRA_PLANAR => pred_planar(dst, base, stride, top_r, left_r, log2_size),
        INTRA_DC => pred_dc(dst, base, stride, top_r, left_r, log2_size, c_idx),
        _ => pred_angular(dst, base, stride, top_r, left_r, n, c_idx, mode, bit_depth),
    }
}

fn extend_up_cip(cx: &Ctx, left: &mut [u16; ARR], size_max_y: i32) {
    // EXTEND_UP_CIP(left, size_max_y - 1, size_max_y)
    let start = size_max_y - 1;
    let mut a = g(left, start as isize);
    let mut i = start;
    while i > start - size_max_y {
        if !cx.is_intra(-1, i - 3) {
            for k in 0..4 {
                s(left, (i - 3 + k) as isize, a);
            }
        } else {
            a = g(left, (i - 3) as isize);
        }
        i -= 4;
    }
}

fn pred_planar(dst: &mut [u16], base: usize, stride: usize, top: &[u16; ARR], left: &[u16; ARR], log2: u32) {
    let size = 1i32 << log2;
    let tr = g(top, size as isize) as i32;
    let bl = g(left, size as isize) as i32;
    for yy in 0..size {
        let row = base + yy as usize * stride;
        let l = g(left, yy as isize) as i32;
        for xx in 0..size {
            let t = g(top, xx as isize) as i32;
            let v = ((size - 1 - xx) * l + (xx + 1) * tr + (size - 1 - yy) * t + (yy + 1) * bl + size) >> (log2 + 1);
            dst[row + xx as usize] = v as u16;
        }
    }
}

fn pred_dc(dst: &mut [u16], base: usize, stride: usize, top: &[u16; ARR], left: &[u16; ARR], log2: u32, c_idx: usize) {
    let size = 1usize << log2;
    let mut dc = size as u32;
    for i in 0..size {
        dc += g(left, i as isize) as u32 + g(top, i as isize) as u32;
    }
    dc >>= log2 + 1;
    for yy in 0..size {
        let row = base + yy * stride;
        dst[row..row + size].fill(dc as u16);
    }
    if c_idx == 0 && size < 32 {
        dst[base] = ((g(left, 0) as u32 + 2 * dc + g(top, 0) as u32 + 2) >> 2) as u16;
        for xx in 1..size {
            dst[base + xx] = ((g(top, xx as isize) as u32 + 3 * dc + 2) >> 2) as u16;
        }
        for yy in 1..size {
            dst[base + yy * stride] = ((g(left, yy as isize) as u32 + 3 * dc + 2) >> 2) as u16;
        }
    }
}

const INTRA_PRED_ANGLE: [i32; 33] = [
    32, 26, 21, 17, 13, 9, 5, 2, 0, -2, -5, -9, -13, -17, -21, -26, -32, -26, -21, -17, -13, -9, -5, -2, 0, 2, 5, 9,
    13, 17, 21, 26, 32,
];
const INV_ANGLE: [i32; 15] = [-4096, -1638, -910, -630, -482, -390, -315, -256, -315, -390, -482, -630, -910, -1638, -4096];

#[allow(clippy::too_many_arguments)]
fn pred_angular(
    dst: &mut [u16],
    base: usize,
    stride: usize,
    top: &[u16; ARR],
    left: &[u16; ARR],
    size: usize,
    c_idx: usize,
    mode: u32,
    bit_depth: u32,
) {
    let angle = INTRA_PRED_ANGLE[(mode - 2) as usize];
    let isz = size as i32;
    let last = (isz * angle) >> 5;
    // ref_array[3*MAX_TB_SIZE+4], ref_tmp = ref_array + size; ref index r maps to buf[r + off]
    let mut buf = [0u16; 3 * 32 + 4 + 2];
    let maxv = (1i32 << bit_depth) - 1;
    let (main, side): (&[u16; ARR], &[u16; ARR]) = if mode >= 18 { (top, left) } else { (left, top) };
    // ref = main - 1 by default
    let use_tmp = angle < 0 && last < -1;
    let off: isize = size as isize + 1;
    if use_tmp {
        // ref_tmp[x] for x in 0..=size = main[x-1]  (written in groups of 4)
        let mut xx = 0;
        while xx <= isz {
            for k in 0..4 {
                let v = g(main, (xx + k - 1) as isize);
                buf[(xx + k) as usize + off as usize] = v;
            }
            xx += 4;
        }
        for xx in last..=-1 {
            let v = g(side, (-1 + ((xx * INV_ANGLE[(mode - 11) as usize] + 128) >> 8)) as isize);
            buf[(xx as isize + off) as usize] = v;
        }
    }
    let rf = |i: i32| -> i32 {
        if use_tmp {
            buf[(i as isize + off) as usize] as i32
        } else {
            g(main, (i - 1) as isize) as i32
        }
    };
    if mode >= 18 {
        for yy in 0..isz {
            let idx = ((yy + 1) * angle) >> 5;
            let fact = ((yy + 1) * angle) & 31;
            let row = base + yy as usize * stride;
            if fact != 0 {
                for xx in 0..isz {
                    let v = ((32 - fact) * rf(xx + idx + 1) + fact * rf(xx + idx + 2) + 16) >> 5;
                    dst[row + xx as usize] = v as u16;
                }
            } else {
                for xx in 0..isz {
                    dst[row + xx as usize] = rf(xx + idx + 1) as u16;
                }
            }
        }
        if mode == 26 && c_idx == 0 && size < 32 {
            for yy in 0..size {
                let v = g(top, 0) as i32 + ((g(left, yy as isize) as i32 - g(left, -1) as i32) >> 1);
                dst[base + yy * stride] = v.clamp(0, maxv) as u16;
            }
        }
    } else {
        for xx in 0..isz {
            let idx = ((xx + 1) * angle) >> 5;
            let fact = ((xx + 1) * angle) & 31;
            if fact != 0 {
                for yy in 0..isz {
                    let v = ((32 - fact) * rf(yy + idx + 1) + fact * rf(yy + idx + 2) + 16) >> 5;
                    dst[base + yy as usize * stride + xx as usize] = v as u16;
                }
            } else {
                for yy in 0..isz {
                    dst[base + yy as usize * stride + xx as usize] = rf(yy + idx + 1) as u16;
                }
            }
        }
        if mode == 10 && c_idx == 0 && size < 32 {
            for xx in 0..size {
                let v = g(left, 0) as i32 + ((g(top, xx as isize) as i32 - g(top, -1) as i32) >> 1);
                dst[base + xx] = v.clamp(0, maxv) as u16;
            }
        }
    }
}
