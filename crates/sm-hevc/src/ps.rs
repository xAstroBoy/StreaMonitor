//! Parameter sets: SPS, PPS (VPS is skipped; nothing in it is needed to
//! decode the base layer).
//!
//! Ported from FFmpeg libavcodec/hevc/ps.c (LGPL-2.1-or-later).

use crate::bits::BitReader;
use crate::error::{invalid, Error, Result};
use crate::tables::*;
use std::sync::Arc;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Window {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ShortTermRps {
    pub delta_poc: [i32; 32],
    pub used: u32,
    pub delta_idx: u32,
    pub num_negative_pics: u32,
    pub num_delta_pocs: u32,
    pub rps_idx_num_delta_pocs: u32,
}

impl Default for ShortTermRps {
    fn default() -> Self {
        Self { delta_poc: [0; 32], used: 0, delta_idx: 0, num_negative_pics: 0, num_delta_pocs: 0, rps_idx_num_delta_pocs: 0 }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ScalingList {
    pub sl: [[[u8; 64]; 6]; 4],
    pub sl_dc: [[u8; 6]; 2],
}

impl ScalingList {
    pub fn default_lists() -> Self {
        let mut s = ScalingList { sl: [[[16; 64]; 6]; 4], sl_dc: [[16; 6]; 2] };
        for size in 1..4 {
            for m in 0..6 {
                s.sl[size][m] = if m < 3 { DEFAULT_SCALING_INTRA } else { DEFAULT_SCALING_INTER };
            }
        }
        s
    }
}

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct TemporalLayer {
    pub max_dec_pic_buffering: u32,
    pub num_reorder_pics: u32,
    pub max_latency_increase: i32,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct ColourInfo {
    pub full_range: bool,
    pub described: bool,
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sps {
    pub raw: Vec<u8>,
    pub profile_idc: u32,
    pub vps_id: u32,
    pub chroma_format_idc: u32,
    pub separate_colour_plane: bool,
    pub width: u32,
    pub height: u32,
    pub output_window: Window,
    pub bit_depth: u32,
    pub bit_depth_chroma: u32,
    pub log2_max_poc_lsb: u32,
    pub max_sub_layers: u32,
    pub temporal_layer: [TemporalLayer; MAX_SUB_LAYERS],
    pub scaling_list_enabled: bool,
    pub scaling_list: ScalingList,
    pub amp_enabled: bool,
    pub sao_enabled: bool,
    pub pcm_enabled: bool,
    pub pcm_bit_depth: u32,
    pub pcm_bit_depth_chroma: u32,
    pub pcm_log2_min_cb: u32,
    pub pcm_log2_max_cb: u32,
    pub pcm_loop_filter_disabled: bool,
    pub st_rps: Vec<ShortTermRps>,
    pub long_term_ref_pics_present: bool,
    pub lt_ref_pic_poc_lsb_sps: [u32; MAX_LT_REFS],
    pub used_by_curr_pic_lt: u32,
    pub num_long_term_ref_pics_sps: u32,
    pub temporal_mvp_enabled: bool,
    pub strong_intra_smoothing_enabled: bool,
    pub colour: ColourInfo,
    // range extension (parsed; only the flags that matter for 4:2:0 8/10-bit)
    pub transform_skip_rotation_enabled: bool,
    pub transform_skip_context_enabled: bool,
    pub implicit_rdpcm_enabled: bool,
    pub explicit_rdpcm_enabled: bool,
    pub extended_precision_processing: bool,
    pub intra_smoothing_disabled: bool,
    pub high_precision_offsets_enabled: bool,
    pub persistent_rice_adaptation_enabled: bool,
    pub cabac_bypass_alignment_enabled: bool,
    pub scc_extension: bool,

    pub log2_min_cb_size: u32,
    pub log2_diff_max_min_cb_size: u32,
    pub log2_min_tb_size: u32,
    pub log2_max_trafo_size: u32,
    pub log2_ctb_size: u32,
    pub log2_min_pu_size: u32,
    pub max_transform_hierarchy_depth_inter: u32,
    pub max_transform_hierarchy_depth_intra: u32,
    pub ctb_width: u32,
    pub ctb_height: u32,
    pub ctb_size: u32,
    pub min_cb_width: u32,
    pub min_cb_height: u32,
    pub min_tb_width: u32,
    pub min_tb_height: u32,
    pub min_pu_width: u32,
    pub min_pu_height: u32,
    pub tb_mask: u32,
    pub hshift: [u32; 3],
    pub vshift: [u32; 3],
    pub qp_bd_offset: i32,
}

fn read_window(r: &mut BitReader, cf: u32, w: u32, h: u32) -> Option<Window> {
    let (sw, sh) = match cf {
        1 => (2u64, 2u64),
        2 => (2, 1),
        _ => (1, 1),
    };
    let left = r.ue() as u64 * sw;
    let right = r.ue() as u64 * sw;
    let top = r.ue() as u64 * sh;
    let bottom = r.ue() as u64 * sh;
    if w as u64 <= left + right || h as u64 <= top + bottom {
        return None;
    }
    Some(Window { left: left as u32, right: right as u32, top: top as u32, bottom: bottom as u32 })
}

/// st_ref_pic_set(). `idx` is the index being parsed in the SPS list
/// (`sps_rps.len()` when parsing from a slice header).
pub fn decode_short_term_rps(r: &mut BitReader, sps_rps: &[ShortTermRps], idx: usize, is_slice_header: bool) -> Result<ShortTermRps> {
    let mut rps = ShortTermRps::default();
    let nb = sps_rps.len();
    let predict = idx != 0 && nb != 0 && r.flag();
    if predict {
        let mut used = [0u8; 33];
        let ridx = if is_slice_header {
            rps.delta_idx = r.ue().saturating_add(1);
            if rps.delta_idx as usize > nb {
                return invalid("rps delta_idx");
            }
            let ri = &sps_rps[nb - rps.delta_idx as usize];
            rps.rps_idx_num_delta_pocs = ri.num_delta_pocs;
            *ri
        } else {
            sps_rps[idx - 1]
        };
        let sign = r.u1();
        let abs = r.ue().saturating_add(1);
        if abs > 32768 {
            return invalid("abs_delta_rps");
        }
        let delta_rps = (1 - 2 * sign as i32) * abs as i32;
        let mut k = 0usize;
        let mut k0 = 0u32;
        for i in 0..=ridx.num_delta_pocs as usize {
            let u = r.u1() as u8;
            let use_delta = if u == 0 { r.u1() } else { 1 };
            if u != 0 || use_delta != 0 {
                if k >= 32 {
                    return invalid("num_delta_pocs");
                }
                used[k] = u;
                let dp = if i < ridx.num_delta_pocs as usize { delta_rps + ridx.delta_poc[i] } else { delta_rps };
                rps.delta_poc[k] = dp;
                if dp < 0 {
                    k0 += 1;
                }
                k += 1;
            }
        }
        if k >= 32 {
            return invalid("num_delta_pocs");
        }
        rps.num_delta_pocs = k as u32;
        rps.num_negative_pics = k0;
        // sort ascending (insertion sort as in the spec)
        let n = k;
        for i in 1..n {
            let dp = rps.delta_poc[i];
            let u = used[i];
            let mut kk = i as isize - 1;
            while kk >= 0 {
                let tmp = rps.delta_poc[kk as usize];
                if dp < tmp {
                    rps.delta_poc[kk as usize + 1] = tmp;
                    used[kk as usize + 1] = used[kk as usize];
                    rps.delta_poc[kk as usize] = dp;
                    used[kk as usize] = u;
                }
                kk -= 1;
            }
        }
        if (rps.num_negative_pics >> 1) != 0 {
            let mut kk = rps.num_negative_pics as usize - 1;
            for i in 0..(rps.num_negative_pics >> 1) as usize {
                rps.delta_poc.swap(i, kk);
                used.swap(i, kk);
                kk -= 1;
            }
        }
        for (i, &u) in used.iter().take(32).enumerate() {
            rps.used |= (u as u32) << i;
        }
    } else {
        rps.num_negative_pics = r.ue();
        let pos = r.ue();
        if rps.num_negative_pics as usize >= MAX_REFS || pos as usize >= MAX_REFS {
            return invalid("too many refs in st rps");
        }
        rps.num_delta_pocs = rps.num_negative_pics + pos;
        let mut prev = 0i32;
        for i in 0..rps.num_negative_pics as usize {
            let d = r.ue().saturating_add(1);
            if d > 32768 {
                return invalid("delta_poc");
            }
            prev -= d as i32;
            rps.delta_poc[i] = prev;
            rps.used |= r.u1() << i;
        }
        prev = 0;
        for i in 0..pos as usize {
            let d = r.ue().saturating_add(1);
            if d > 32768 {
                return invalid("delta_poc");
            }
            prev += d as i32;
            let j = rps.num_negative_pics as usize + i;
            rps.delta_poc[j] = prev;
            rps.used |= r.u1() << j;
        }
    }
    Ok(rps)
}

/// profile_tier_level(): every profile layout is 88 bits; only the general
/// profile_idc is kept.
fn skip_ptl(r: &mut BitReader, max_sub_layers: u32) -> Result<u32> {
    r.skip(3);
    let mut profile_idc = r.u(5);
    for i in 0..32 {
        let f = r.u1();
        if profile_idc == 0 && i > 0 && f != 0 {
            profile_idc = i;
        }
    }
    r.skip(48);
    r.skip(8); // general_level_idc
    let mut prof = [false; 8];
    let mut lvl = [false; 8];
    for i in 0..(max_sub_layers as usize).saturating_sub(1) {
        prof[i] = r.flag();
        lvl[i] = r.flag();
    }
    if max_sub_layers > 1 {
        for _ in (max_sub_layers - 1)..8 {
            r.skip(2);
        }
    }
    for i in 0..(max_sub_layers as usize).saturating_sub(1) {
        if prof[i] {
            r.skip(88);
        }
        if lvl[i] {
            r.skip(8);
        }
    }
    if r.overrun {
        return invalid("ptl");
    }
    Ok(profile_idc)
}

fn skip_sublayer_hrd(r: &mut BitReader, nb_cpb: u32, subpic: bool) {
    for _ in 0..nb_cpb {
        r.ue();
        r.ue();
        if subpic {
            r.ue();
            r.ue();
        }
        r.u1();
    }
}

fn skip_hrd(r: &mut BitReader, common: bool, max_sub_layers: u32) -> Result<()> {
    let (mut nal, mut vcl, mut subpic) = (false, false, false);
    if common {
        nal = r.flag();
        vcl = r.flag();
        if nal || vcl {
            subpic = r.flag();
            if subpic {
                r.skip(8 + 5 + 1 + 5);
            }
            r.skip(8);
            if subpic {
                r.skip(4);
            }
            r.skip(15);
        }
    }
    for _ in 0..max_sub_layers {
        let fixed_general = r.flag();
        let mut fixed_cvs = false;
        let mut low_delay = false;
        if !fixed_general {
            fixed_cvs = r.flag();
        }
        if fixed_cvs || fixed_general {
            r.ue();
        } else {
            low_delay = r.flag();
        }
        let mut cpb_cnt = 0;
        if !low_delay {
            cpb_cnt = r.ue();
            if cpb_cnt > 31 {
                return invalid("cpb_cnt");
            }
        }
        if nal {
            skip_sublayer_hrd(r, cpb_cnt + 1, subpic);
        }
        if vcl {
            skip_sublayer_hrd(r, cpb_cnt + 1, subpic);
        }
    }
    Ok(())
}

/// vui_parameters(), including FFmpeg's detection of the alternate
/// (pre-standard) syntax that some old encoders wrote.
fn decode_vui(r: &mut BitReader, sps: &mut Sps) -> Result<()> {
    if r.flag() {
        let idc = r.u(8);
        if idc == 255 {
            r.skip(32);
        }
    }
    if r.flag() {
        r.u1();
    }
    if r.flag() {
        r.skip(3);
        sps.colour.full_range = r.flag();
        if r.flag() {
            sps.colour.described = true;
            sps.colour.primaries = r.u(8) as u8;
            sps.colour.transfer = r.u(8) as u8;
            sps.colour.matrix = r.u(8) as u8;
        }
    }
    if r.flag() {
        r.ue();
        r.ue();
    }
    r.u1(); // neutral_chroma_indication_flag
    r.u1(); // field_seq_flag
    r.u1(); // frame_field_info_present_flag
    let backup = (r.bit_pos(), r.overrun);
    let peek21 = {
        let save = (r.bit_pos(), r.overrun);
        let v = r.u(21);
        restore(r, save);
        v
    };
    let ddw = if r.bits_left() >= 68 && peek21 == 0x100000 { false } else { r.flag() };
    if ddw {
        // The default display window is not applied (FFmpeg's default too).
        let _ = read_window(r, sps.chroma_format_idc, sps.width, sps.height);
    }
    let mut alt = false;
    loop {
        // timing_info:
        let timing = r.flag();
        if timing {
            if r.bits_left() < 66 && !alt {
                restore(r, backup);
                alt = true;
                continue;
            }
            r.skip(64);
            if r.flag() {
                r.ue();
            }
            if r.flag() {
                skip_hrd(r, true, sps.max_sub_layers)?;
            }
        }
        if r.flag() {
            if r.bits_left() < 8 && !alt {
                restore(r, backup);
                alt = true;
                continue;
            }
            r.skip(3);
            for _ in 0..5 {
                r.ue();
            }
        }
        if r.bits_left() < 1 && !alt {
            restore(r, backup);
            alt = true;
            continue;
        }
        break;
    }
    Ok(())
}

fn restore(r: &mut BitReader, (pos, ov): (usize, bool)) {
    let cur = r.bit_pos();
    if cur >= pos {
        // BitReader only moves forward; rebuild by re-seeking.
        r.seek(pos);
    }
    r.overrun = ov;
}

pub fn scaling_list_data(r: &mut BitReader, sl: &mut ScalingList, chroma_format_idc: u32) -> Result<()> {
    for size_id in 0..4usize {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0usize;
        while matrix_id < 6 {
            let pred_mode = r.flag();
            if !pred_mode {
                let mut delta = r.ue() as usize;
                if delta != 0 {
                    delta *= step;
                    if matrix_id < delta {
                        return invalid("scaling list delta");
                    }
                    let n = if size_id > 0 { 64 } else { 16 };
                    let src = sl.sl[size_id][matrix_id - delta];
                    sl.sl[size_id][matrix_id][..n].copy_from_slice(&src[..n]);
                    if size_id > 1 {
                        sl.sl_dc[size_id - 2][matrix_id] = sl.sl_dc[size_id - 2][matrix_id - delta];
                    }
                }
            } else {
                let mut next: i32 = 8;
                let coef_num = 64.min(1 << (4 + (size_id << 1)));
                if size_id > 1 {
                    let c = r.se();
                    if !(-7..=247).contains(&c) {
                        return invalid("scaling_list_dc_coef");
                    }
                    next = c + 8;
                    sl.sl_dc[size_id - 2][matrix_id] = next as u8;
                }
                for i in 0..coef_num {
                    let pos = if size_id == 0 {
                        let (x, y) = DIAG4[i];
                        4 * y as usize + x as usize
                    } else {
                        let (x, y) = DIAG8[i];
                        8 * y as usize + x as usize
                    };
                    let d = r.se();
                    next = (next + 256 + d).rem_euclid(256);
                    sl.sl[size_id][matrix_id][pos] = next as u8;
                }
            }
            matrix_id += step;
        }
    }
    if chroma_format_idc == 3 {
        for m in [1usize, 2, 4, 5] {
            sl.sl[3][m] = sl.sl[2][m];
            sl.sl_dc[1][m] = sl.sl_dc[0][m];
        }
    }
    Ok(())
}

pub fn parse_sps(rbsp: &[u8]) -> Result<(u32, Sps)> {
    let mut r = BitReader::new(rbsp);
    r.skip(16); // NAL header
    let vps_id = r.u(4);
    let max_sub_layers = r.u(3) + 1;
    if max_sub_layers as usize > MAX_SUB_LAYERS {
        return invalid("sps_max_sub_layers");
    }
    r.u1(); // temporal_id_nesting
    let profile_idc = skip_ptl(&mut r, max_sub_layers)?;
    let sps_id = r.ue();
    if sps_id as usize >= MAX_SPS {
        return invalid("sps_id");
    }
    let mut chroma_format_idc = r.ue();
    if chroma_format_idc > 3 {
        return invalid("chroma_format_idc");
    }
    let mut separate_colour_plane = false;
    if chroma_format_idc == 3 {
        separate_colour_plane = r.flag();
    }
    if separate_colour_plane {
        chroma_format_idc = 0;
    }
    let width = r.ue();
    let height = r.ue();
    if width == 0 || height == 0 || width > 16888 || height > 16888 {
        return invalid("picture size");
    }
    let mut conf = Window::default();
    if r.flag() {
        conf = read_window(&mut r, chroma_format_idc, width, height).ok_or(Error::Invalid("conformance window"))?;
    }
    let bit_depth = r.ue() + 8;
    let bit_depth_chroma = r.ue() + 8;
    if bit_depth > 16 || bit_depth_chroma > 16 {
        return invalid("bit depth");
    }
    if chroma_format_idc != 0 && bit_depth_chroma != bit_depth {
        return Err(Error::Unsupported("different luma and chroma bit depths"));
    }
    let log2_max_poc_lsb = r.ue() + 4;
    if log2_max_poc_lsb > 16 {
        return invalid("log2_max_poc_lsb");
    }
    let mut tl = [TemporalLayer::default(); MAX_SUB_LAYERS];
    let sublayer_ordering_info = r.flag();
    let start = if sublayer_ordering_info { 0 } else { max_sub_layers as usize - 1 };
    for t in tl.iter_mut().take(max_sub_layers as usize).skip(start) {
        t.max_dec_pic_buffering = r.ue().saturating_add(1);
        t.num_reorder_pics = r.ue();
        t.max_latency_increase = r.ue() as i32 - 1;
        if t.max_dec_pic_buffering as usize > MAX_DPB_SIZE {
            return invalid("max_dec_pic_buffering");
        }
        if t.num_reorder_pics > t.max_dec_pic_buffering - 1 {
            if t.num_reorder_pics as usize > MAX_DPB_SIZE - 1 {
                return invalid("num_reorder_pics");
            }
            t.max_dec_pic_buffering = t.num_reorder_pics + 1;
        }
    }
    if !sublayer_ordering_info {
        for i in 0..start {
            tl[i] = tl[start];
        }
    }
    let log2_min_cb_size = r.ue().saturating_add(3);
    let log2_diff_max_min_cb_size = r.ue();
    let log2_min_tb_size = r.ue().saturating_add(2);
    let log2_diff_max_min_tb = r.ue();
    if !(3..=30).contains(&log2_min_cb_size) || log2_diff_max_min_cb_size > 30 {
        return invalid("cb size");
    }
    if log2_min_tb_size >= log2_min_cb_size || log2_diff_max_min_tb > 30 {
        return invalid("tb size");
    }
    let log2_max_trafo_size = log2_diff_max_min_tb + log2_min_tb_size;
    let max_th_inter = r.ue();
    let max_th_intra = r.ue();
    let scaling_list_enabled = r.flag();
    let mut scaling_list = ScalingList::default_lists();
    if scaling_list_enabled && r.flag() {
        scaling_list_data(&mut r, &mut scaling_list, chroma_format_idc)?;
    }
    let amp_enabled = r.flag();
    let sao_enabled = r.flag();
    let pcm_enabled = r.flag();
    let (mut pcm_bd, mut pcm_bdc, mut pcm_min, mut pcm_max, mut pcm_lf_dis) = (0, 0, 0, 0, false);
    if pcm_enabled {
        pcm_bd = r.u(4) + 1;
        pcm_bdc = r.u(4) + 1;
        pcm_min = r.ue().saturating_add(3);
        pcm_max = pcm_min.saturating_add(r.ue());
        if pcm_bd.max(pcm_bdc) > bit_depth {
            return invalid("pcm bit depth");
        }
        pcm_lf_dis = r.flag();
    }
    let nb_st_rps = r.ue() as usize;
    if nb_st_rps > MAX_ST_RPS {
        return invalid("num_short_term_ref_pic_sets");
    }
    let mut st_rps: Vec<ShortTermRps> = Vec::with_capacity(nb_st_rps);
    for i in 0..nb_st_rps {
        // During SPS parsing the list is complete (nb_st_rps) but only the
        // entries before `i` are valid; the predictor reads `i - 1`.
        let rps = {
            // inter_ref_pic_set_prediction_flag is present when idx != 0.
            let tmp: Vec<ShortTermRps> = st_rps.clone();
            decode_short_term_rps_sps(&mut r, &tmp, i, nb_st_rps)?
        };
        st_rps.push(rps);
    }
    let long_term_ref_pics_present = r.flag();
    let mut lt_lsb = [0u32; MAX_LT_REFS];
    let mut used_lt = 0u32;
    let mut num_lt_sps = 0;
    if long_term_ref_pics_present {
        num_lt_sps = r.ue();
        if num_lt_sps as usize > MAX_LT_REFS {
            return invalid("num_long_term_ref_pics_sps");
        }
        for i in 0..num_lt_sps as usize {
            lt_lsb[i] = r.u(log2_max_poc_lsb);
            used_lt |= r.u1() << i;
        }
    }
    let temporal_mvp_enabled = r.flag();
    let strong_intra_smoothing_enabled = r.flag();
    let mut sps = Sps {
        raw: rbsp.to_vec(),
        profile_idc,
        vps_id,
        chroma_format_idc,
        separate_colour_plane,
        width,
        height,
        output_window: conf,
        bit_depth,
        bit_depth_chroma,
        log2_max_poc_lsb,
        max_sub_layers,
        temporal_layer: tl,
        scaling_list_enabled,
        scaling_list,
        amp_enabled,
        sao_enabled,
        pcm_enabled,
        pcm_bit_depth: pcm_bd,
        pcm_bit_depth_chroma: pcm_bdc,
        pcm_log2_min_cb: pcm_min,
        pcm_log2_max_cb: pcm_max,
        pcm_loop_filter_disabled: pcm_lf_dis,
        st_rps,
        long_term_ref_pics_present,
        lt_ref_pic_poc_lsb_sps: lt_lsb,
        used_by_curr_pic_lt: used_lt,
        num_long_term_ref_pics_sps: num_lt_sps,
        temporal_mvp_enabled,
        strong_intra_smoothing_enabled,
        colour: ColourInfo::default(),
        transform_skip_rotation_enabled: false,
        transform_skip_context_enabled: false,
        implicit_rdpcm_enabled: false,
        explicit_rdpcm_enabled: false,
        extended_precision_processing: false,
        intra_smoothing_disabled: false,
        high_precision_offsets_enabled: false,
        persistent_rice_adaptation_enabled: false,
        cabac_bypass_alignment_enabled: false,
        scc_extension: false,
        log2_min_cb_size,
        log2_diff_max_min_cb_size,
        log2_min_tb_size,
        log2_max_trafo_size,
        log2_ctb_size: 0,
        log2_min_pu_size: 0,
        max_transform_hierarchy_depth_inter: max_th_inter,
        max_transform_hierarchy_depth_intra: max_th_intra,
        ctb_width: 0,
        ctb_height: 0,
        ctb_size: 0,
        min_cb_width: 0,
        min_cb_height: 0,
        min_tb_width: 0,
        min_tb_height: 0,
        min_pu_width: 0,
        min_pu_height: 0,
        tb_mask: 0,
        hshift: [0; 3],
        vshift: [0; 3],
        qp_bd_offset: 0,
    };
    if r.flag() {
        decode_vui(&mut r, &mut sps)?;
    }
    if r.flag() {
        let range = r.flag();
        let multilayer = r.flag();
        let ext3d = r.flag();
        let scc = r.flag();
        r.skip(4);
        if range {
            sps.transform_skip_rotation_enabled = r.flag();
            sps.transform_skip_context_enabled = r.flag();
            sps.implicit_rdpcm_enabled = r.flag();
            sps.explicit_rdpcm_enabled = r.flag();
            sps.extended_precision_processing = r.flag();
            sps.intra_smoothing_disabled = r.flag();
            sps.high_precision_offsets_enabled = r.flag();
            sps.persistent_rice_adaptation_enabled = r.flag();
            sps.cabac_bypass_alignment_enabled = r.flag();
        }
        if multilayer {
            r.u1();
        }
        if ext3d {
            for i in 0..2 {
                r.skip(2);
                if i == 0 {
                    r.ue();
                    r.skip(4);
                } else {
                    r.u1();
                    r.ue();
                    r.skip(5);
                }
            }
        }
        sps.scc_extension = scc;
    }
    let ow = sps.output_window;
    if ow.left + ow.right >= sps.width || ow.top + ow.bottom >= sps.height {
        sps.output_window = Window::default();
    }
    sps.log2_ctb_size = sps.log2_min_cb_size + sps.log2_diff_max_min_cb_size;
    sps.log2_min_pu_size = sps.log2_min_cb_size - 1;
    if sps.log2_ctb_size > MAX_LOG2_CTB || sps.log2_ctb_size < 4 {
        return invalid("ctb size");
    }
    let ctb = 1u32 << sps.log2_ctb_size;
    sps.ctb_width = sps.width.div_ceil(ctb);
    sps.ctb_height = sps.height.div_ceil(ctb);
    sps.ctb_size = sps.ctb_width * sps.ctb_height;
    sps.min_cb_width = sps.width >> sps.log2_min_cb_size;
    sps.min_cb_height = sps.height >> sps.log2_min_cb_size;
    sps.min_tb_width = sps.width >> sps.log2_min_tb_size;
    sps.min_tb_height = sps.height >> sps.log2_min_tb_size;
    sps.min_pu_width = sps.width >> sps.log2_min_pu_size;
    sps.min_pu_height = sps.height >> sps.log2_min_pu_size;
    sps.tb_mask = (1 << (sps.log2_ctb_size - sps.log2_min_tb_size)) - 1;
    sps.qp_bd_offset = 6 * (sps.bit_depth as i32 - 8);
    let (hs, vs) = match sps.chroma_format_idc {
        1 => (1, 1),
        2 => (1, 0),
        _ => (0, 0),
    };
    sps.hshift = [0, hs, hs];
    sps.vshift = [0, vs, vs];
    if sps.width & ((1 << sps.log2_min_cb_size) - 1) != 0 || sps.height & ((1 << sps.log2_min_cb_size) - 1) != 0 {
        return invalid("size not a multiple of min cb");
    }
    if sps.max_transform_hierarchy_depth_inter > sps.log2_ctb_size - sps.log2_min_tb_size || sps.max_transform_hierarchy_depth_intra > sps.log2_ctb_size - sps.log2_min_tb_size {
        return invalid("transform hierarchy depth");
    }
    if sps.log2_max_trafo_size > sps.log2_ctb_size.min(5) {
        return invalid("log2_max_trafo_size");
    }
    if r.bits_left() < 0 {
        return invalid("sps overread");
    }
    Ok((sps_id, sps))
}

/// SPS-context st_ref_pic_set(i): prediction allowed for i != 0.
fn decode_short_term_rps_sps(r: &mut BitReader, prev: &[ShortTermRps], idx: usize, _nb: usize) -> Result<ShortTermRps> {
    // For SPS parsing `rps != sps->st_rps && nb_st_rps` reduces to idx != 0.
    decode_short_term_rps(r, prev, idx, false)
}

#[derive(Clone, Debug)]
pub struct Pps {
    pub raw: Vec<u8>,
    pub pps_id: u32,
    pub sps_id: u32,
    pub sps: Arc<Sps>,
    pub sign_data_hiding_flag: bool,
    pub cabac_init_present_flag: bool,
    pub num_ref_idx_l0_default_active: u32,
    pub num_ref_idx_l1_default_active: u32,
    pub pic_init_qp_minus26: i32,
    pub constrained_intra_pred_flag: bool,
    pub transform_skip_enabled_flag: bool,
    pub cu_qp_delta_enabled_flag: bool,
    pub diff_cu_qp_delta_depth: u32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub pic_slice_level_chroma_qp_offsets_present_flag: bool,
    pub weighted_pred_flag: bool,
    pub weighted_bipred_flag: bool,
    pub output_flag_present_flag: bool,
    pub transquant_bypass_enable_flag: bool,
    pub dependent_slice_segments_enabled_flag: bool,
    pub tiles_enabled_flag: bool,
    pub entropy_coding_sync_enabled_flag: bool,
    pub num_tile_columns: u32,
    pub num_tile_rows: u32,
    pub uniform_spacing_flag: bool,
    pub loop_filter_across_tiles_enabled_flag: bool,
    pub seq_loop_filter_across_slices_enabled_flag: bool,
    pub deblocking_filter_control_present_flag: bool,
    pub deblocking_filter_override_enabled_flag: bool,
    pub disable_dbf: bool,
    pub beta_offset: i32,
    pub tc_offset: i32,
    pub scaling_list_data_present_flag: bool,
    pub scaling_list: ScalingList,
    pub lists_modification_present_flag: bool,
    pub log2_parallel_merge_level: u32,
    pub num_extra_slice_header_bits: u32,
    pub slice_header_extension_present_flag: bool,
    pub log2_max_transform_skip_block_size: u32,
    pub cross_component_prediction_enabled_flag: bool,
    pub chroma_qp_offset_list_enabled_flag: bool,
    pub diff_cu_chroma_qp_offset_depth: u32,
    pub chroma_qp_offset_list_len_minus1: u32,
    pub cb_qp_offset_list: [i32; 6],
    pub cr_qp_offset_list: [i32; 6],
    pub log2_sao_offset_scale_luma: u32,
    pub log2_sao_offset_scale_chroma: u32,

    pub column_width: Vec<u32>,
    pub row_height: Vec<u32>,
    pub col_bd: Vec<u32>,
    pub row_bd: Vec<u32>,
    pub col_idx_x: Vec<u32>,
    pub ctb_addr_rs_to_ts: Vec<u32>,
    pub ctb_addr_ts_to_rs: Vec<u32>,
    pub tile_id: Vec<u32>,
    pub tile_pos_rs: Vec<u32>,
    /// MinTbAddrZS with a one-entry border of -1 (stride tb_mask + 2).
    pub min_tb_addr_zs_tab: Vec<i32>,
}

impl Pps {
    /// MinTbAddrZS[x][y] for -1 <= x, y <= tb_mask (CTB-local min TB units).
    #[inline]
    pub fn min_tb_addr_zs(&self, x: i32, y: i32) -> i32 {
        let stride = self.sps.tb_mask as i32 + 2;
        self.min_tb_addr_zs_tab[((y + 1) * stride + x + 1) as usize]
    }
}

pub fn parse_pps(rbsp: &[u8], sps_list: &[Option<Arc<Sps>>]) -> Result<(u32, Pps)> {
    let mut r = BitReader::new(rbsp);
    r.skip(16);
    let pps_id = r.ue();
    if pps_id as usize >= MAX_PPS {
        return invalid("pps_id");
    }
    let sps_id = r.ue();
    if sps_id as usize >= MAX_SPS {
        return invalid("pps sps_id");
    }
    let sps = sps_list[sps_id as usize].clone().ok_or(Error::Invalid("pps refers to missing sps"))?;
    let mut p = Pps {
        raw: rbsp.to_vec(),
        pps_id,
        sps_id,
        sps: sps.clone(),
        sign_data_hiding_flag: false,
        cabac_init_present_flag: false,
        num_ref_idx_l0_default_active: 1,
        num_ref_idx_l1_default_active: 1,
        pic_init_qp_minus26: 0,
        constrained_intra_pred_flag: false,
        transform_skip_enabled_flag: false,
        cu_qp_delta_enabled_flag: false,
        diff_cu_qp_delta_depth: 0,
        cb_qp_offset: 0,
        cr_qp_offset: 0,
        pic_slice_level_chroma_qp_offsets_present_flag: false,
        weighted_pred_flag: false,
        weighted_bipred_flag: false,
        output_flag_present_flag: false,
        transquant_bypass_enable_flag: false,
        dependent_slice_segments_enabled_flag: false,
        tiles_enabled_flag: false,
        entropy_coding_sync_enabled_flag: false,
        num_tile_columns: 1,
        num_tile_rows: 1,
        uniform_spacing_flag: true,
        loop_filter_across_tiles_enabled_flag: true,
        seq_loop_filter_across_slices_enabled_flag: false,
        deblocking_filter_control_present_flag: false,
        deblocking_filter_override_enabled_flag: false,
        disable_dbf: false,
        beta_offset: 0,
        tc_offset: 0,
        scaling_list_data_present_flag: false,
        scaling_list: ScalingList::default_lists(),
        lists_modification_present_flag: false,
        log2_parallel_merge_level: 2,
        num_extra_slice_header_bits: 0,
        slice_header_extension_present_flag: false,
        log2_max_transform_skip_block_size: 2,
        cross_component_prediction_enabled_flag: false,
        chroma_qp_offset_list_enabled_flag: false,
        diff_cu_chroma_qp_offset_depth: 0,
        chroma_qp_offset_list_len_minus1: 0,
        cb_qp_offset_list: [0; 6],
        cr_qp_offset_list: [0; 6],
        log2_sao_offset_scale_luma: 0,
        log2_sao_offset_scale_chroma: 0,
        column_width: vec![],
        row_height: vec![],
        col_bd: vec![],
        row_bd: vec![],
        col_idx_x: vec![],
        ctb_addr_rs_to_ts: vec![],
        ctb_addr_ts_to_rs: vec![],
        tile_id: vec![],
        tile_pos_rs: vec![],
        min_tb_addr_zs_tab: vec![],
    };
    p.dependent_slice_segments_enabled_flag = r.flag();
    p.output_flag_present_flag = r.flag();
    p.num_extra_slice_header_bits = r.u(3);
    p.sign_data_hiding_flag = r.flag();
    p.cabac_init_present_flag = r.flag();
    p.num_ref_idx_l0_default_active = r.ue().saturating_add(1);
    p.num_ref_idx_l1_default_active = r.ue().saturating_add(1);
    if p.num_ref_idx_l0_default_active as usize >= MAX_REFS || p.num_ref_idx_l1_default_active as usize >= MAX_REFS {
        return invalid("num_ref_idx_default_active");
    }
    p.pic_init_qp_minus26 = r.se();
    p.constrained_intra_pred_flag = r.flag();
    p.transform_skip_enabled_flag = r.flag();
    p.cu_qp_delta_enabled_flag = r.flag();
    if p.cu_qp_delta_enabled_flag {
        p.diff_cu_qp_delta_depth = r.ue();
    }
    if p.diff_cu_qp_delta_depth > sps.log2_diff_max_min_cb_size {
        return invalid("diff_cu_qp_delta_depth");
    }
    p.cb_qp_offset = r.se();
    p.cr_qp_offset = r.se();
    if !(-12..=12).contains(&p.cb_qp_offset) || !(-12..=12).contains(&p.cr_qp_offset) {
        return invalid("chroma qp offset");
    }
    p.pic_slice_level_chroma_qp_offsets_present_flag = r.flag();
    p.weighted_pred_flag = r.flag();
    p.weighted_bipred_flag = r.flag();
    p.transquant_bypass_enable_flag = r.flag();
    p.tiles_enabled_flag = r.flag();
    p.entropy_coding_sync_enabled_flag = r.flag();
    if p.tiles_enabled_flag {
        let cols = r.ue();
        let rows = r.ue();
        if cols >= sps.ctb_width || rows >= sps.ctb_height {
            return invalid("tile count");
        }
        p.num_tile_columns = cols + 1;
        p.num_tile_rows = rows + 1;
        p.uniform_spacing_flag = r.flag();
        if !p.uniform_spacing_flag {
            let mut sum = 0u64;
            p.column_width = vec![0; p.num_tile_columns as usize];
            p.row_height = vec![0; p.num_tile_rows as usize];
            for i in 0..p.num_tile_columns as usize - 1 {
                p.column_width[i] = r.ue().saturating_add(1);
                sum += p.column_width[i] as u64;
            }
            if sum >= sps.ctb_width as u64 {
                return invalid("tile widths");
            }
            p.column_width[p.num_tile_columns as usize - 1] = sps.ctb_width - sum as u32;
            sum = 0;
            for i in 0..p.num_tile_rows as usize - 1 {
                p.row_height[i] = r.ue().saturating_add(1);
                sum += p.row_height[i] as u64;
            }
            if sum >= sps.ctb_height as u64 {
                return invalid("tile heights");
            }
            p.row_height[p.num_tile_rows as usize - 1] = sps.ctb_height - sum as u32;
        }
        p.loop_filter_across_tiles_enabled_flag = r.flag();
    }
    p.seq_loop_filter_across_slices_enabled_flag = r.flag();
    p.deblocking_filter_control_present_flag = r.flag();
    if p.deblocking_filter_control_present_flag {
        p.deblocking_filter_override_enabled_flag = r.flag();
        p.disable_dbf = r.flag();
        if !p.disable_dbf {
            let b = r.se();
            let t = r.se();
            if !(-6..=6).contains(&b) || !(-6..=6).contains(&t) {
                return invalid("deblocking offsets");
            }
            p.beta_offset = 2 * b;
            p.tc_offset = 2 * t;
        }
    }
    p.scaling_list_data_present_flag = r.flag();
    if p.scaling_list_data_present_flag {
        scaling_list_data(&mut r, &mut p.scaling_list, sps.chroma_format_idc)?;
    }
    p.lists_modification_present_flag = r.flag();
    let pml = r.ue();
    if pml > sps.log2_ctb_size {
        return invalid("log2_parallel_merge_level");
    }
    p.log2_parallel_merge_level = pml + 2;
    p.slice_header_extension_present_flag = r.flag();
    if r.flag() {
        let range = r.flag();
        let _ml = r.flag();
        let _e3d = r.flag();
        let _scc = r.flag();
        r.skip(4);
        // As FFmpeg: the range extension is only honoured for RExt profiles.
        if range && sps.profile_idc >= 4 {
            if p.transform_skip_enabled_flag {
                p.log2_max_transform_skip_block_size = r.ue().saturating_add(2);
            }
            p.cross_component_prediction_enabled_flag = r.flag();
            p.chroma_qp_offset_list_enabled_flag = r.flag();
            if p.chroma_qp_offset_list_enabled_flag {
                p.diff_cu_chroma_qp_offset_depth = r.ue();
                p.chroma_qp_offset_list_len_minus1 = r.ue();
                if p.chroma_qp_offset_list_len_minus1 > 5 {
                    return invalid("chroma_qp_offset_list_len");
                }
                for i in 0..=p.chroma_qp_offset_list_len_minus1 as usize {
                    p.cb_qp_offset_list[i] = r.se();
                    p.cr_qp_offset_list[i] = r.se();
                }
            }
            p.log2_sao_offset_scale_luma = r.ue();
            p.log2_sao_offset_scale_chroma = r.ue();
            if p.log2_sao_offset_scale_luma > (sps.bit_depth as i32 - 10).max(0) as u32 || p.log2_sao_offset_scale_chroma > (sps.bit_depth_chroma as i32 - 10).max(0) as u32 {
                return invalid("sao offset scale");
            }
        }
    }
    setup_pps(&mut p, &sps);
    Ok((pps_id, p))
}

fn setup_pps(p: &mut Pps, sps: &Sps) {
    let nc = p.num_tile_columns as usize;
    let nr = p.num_tile_rows as usize;
    if p.uniform_spacing_flag {
        p.column_width = (0..nc).map(|i| (((i + 1) as u32 * sps.ctb_width) / nc as u32) - ((i as u32 * sps.ctb_width) / nc as u32)).collect();
        p.row_height = (0..nr).map(|i| (((i + 1) as u32 * sps.ctb_height) / nr as u32) - ((i as u32 * sps.ctb_height) / nr as u32)).collect();
    }
    p.col_bd = vec![0; nc + 1];
    for i in 0..nc {
        p.col_bd[i + 1] = p.col_bd[i] + p.column_width[i];
    }
    p.row_bd = vec![0; nr + 1];
    for i in 0..nr {
        p.row_bd[i + 1] = p.row_bd[i] + p.row_height[i];
    }
    p.col_idx_x = vec![0; sps.ctb_width as usize];
    let mut j = 0;
    for i in 0..sps.ctb_width as usize {
        if i as u32 > p.col_bd[j] {
            j += 1;
        }
        p.col_idx_x[i] = j as u32;
    }
    let area = (sps.ctb_width * sps.ctb_height) as usize;
    p.ctb_addr_rs_to_ts = vec![0; area];
    p.ctb_addr_ts_to_rs = vec![0; area];
    p.tile_id = vec![0; area];
    for rs in 0..area {
        let tb_x = rs as u32 % sps.ctb_width;
        let tb_y = rs as u32 / sps.ctb_width;
        let tile_x = (0..nc).find(|&i| tb_x < p.col_bd[i + 1]).unwrap_or(0);
        let tile_y = (0..nr).find(|&i| tb_y < p.row_bd[i + 1]).unwrap_or(0);
        let mut val = 0u32;
        for i in 0..tile_x {
            val += p.row_height[tile_y] * p.column_width[i];
        }
        for i in 0..tile_y {
            val += sps.ctb_width * p.row_height[i];
        }
        val += (tb_y - p.row_bd[tile_y]) * p.column_width[tile_x] + tb_x - p.col_bd[tile_x];
        p.ctb_addr_rs_to_ts[rs] = val;
        p.ctb_addr_ts_to_rs[val as usize] = rs as u32;
    }
    let mut tile_id = 0;
    for j in 0..nr {
        for i in 0..nc {
            for y in p.row_bd[j]..p.row_bd[j + 1] {
                for x in p.col_bd[i]..p.col_bd[i + 1] {
                    let ts = p.ctb_addr_rs_to_ts[(y * sps.ctb_width + x) as usize];
                    p.tile_id[ts as usize] = tile_id;
                }
            }
            tile_id += 1;
        }
    }
    p.tile_pos_rs = vec![0; nr * nc];
    for j in 0..nr {
        for i in 0..nc {
            p.tile_pos_rs[j * nc + i] = p.row_bd[j] * sps.ctb_width + p.col_bd[i];
        }
    }
    let log2_diff = sps.log2_ctb_size - sps.log2_min_tb_size;
    let stride = sps.tb_mask as usize + 2;
    p.min_tb_addr_zs_tab = vec![-1; stride * stride];
    for y in 0..=sps.tb_mask {
        for x in 0..=sps.tb_mask {
            let tb_x = x >> log2_diff;
            let tb_y = y >> log2_diff;
            let rs = sps.ctb_width * tb_y + tb_x;
            let mut val = (p.ctb_addr_rs_to_ts.get(rs as usize).copied().unwrap_or(0) << (log2_diff * 2)) as i32;
            for i in 0..log2_diff {
                let m = 1u32 << i;
                val += (if m & x != 0 { m * m } else { 0 } + if m & y != 0 { 2 * m * m } else { 0 }) as i32;
            }
            p.min_tb_addr_zs_tab[(y as usize + 1) * stride + x as usize + 1] = val;
        }
    }
}

pub fn compute_poc(log2_max_poc_lsb: u32, poc_tid0: i32, poc_lsb: i32, nal_unit_type: u8) -> i32 {
    let max = 1i32 << log2_max_poc_lsb;
    let prev_lsb = poc_tid0.rem_euclid(max);
    // C '%' truncates toward zero; mirror it for negative POCs.
    let prev_lsb = if poc_tid0 < 0 { poc_tid0 % max } else { prev_lsb };
    let prev_msb = poc_tid0 - prev_lsb;
    let mut msb = if poc_lsb < prev_lsb && prev_lsb - poc_lsb >= max / 2 {
        prev_msb + max
    } else if poc_lsb > prev_lsb && poc_lsb - prev_lsb > max / 2 {
        prev_msb - max
    } else {
        prev_msb
    };
    if is_bla(nal_unit_type) {
        msb = 0;
    }
    msb + poc_lsb
}
