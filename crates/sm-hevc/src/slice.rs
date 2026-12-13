//! Slice segment header.
//!
//! Ported from FFmpeg libavcodec/hevc/hevcdec.c (hls_slice_header,
//! pred_weight_table, decode_lt_rps) (LGPL-2.1-or-later).

use crate::bits::BitReader;
use crate::error::{invalid, Result};
use crate::ps::{compute_poc, decode_short_term_rps, Pps, ShortTermRps, Sps};
use crate::tables::*;
use std::sync::Arc;

pub const SLICE_B: u32 = 0;
pub const SLICE_P: u32 = 1;
pub const SLICE_I: u32 = 2;

#[derive(Clone, Default, Debug)]
pub struct LongTermRps {
    pub poc: [i32; 32],
    pub poc_msb_present: [bool; 32],
    pub used: [bool; 32],
    pub nb_refs: u32,
}

#[derive(Clone, Default, Debug)]
pub struct PredWeight {
    pub luma_log2_weight_denom: u32,
    pub chroma_log2_weight_denom: u32,
    pub luma_weight: [[i32; 16]; 2],
    pub luma_offset: [[i32; 16]; 2],
    pub chroma_weight: [[[i32; 2]; 16]; 2],
    pub chroma_offset: [[[i32; 2]; 16]; 2],
}

#[derive(Clone, Default, Debug)]
pub struct SliceHeader {
    pub pps_id: u32,
    pub slice_segment_addr: u32,
    pub slice_addr: u32,
    pub slice_type: u32,
    pub pic_order_cnt_lsb: i32,
    pub poc: i32,
    pub first_slice_in_pic_flag: bool,
    pub dependent_slice_segment_flag: bool,
    pub pic_output_flag: bool,
    pub colour_plane_id: u32,
    pub short_term_ref_pic_set_sps_flag: bool,
    pub short_term_ref_pic_set_size: usize,
    /// The active short-term RPS (copied from the SPS or parsed).
    pub short_term_rps: Option<ShortTermRps>,
    pub long_term_ref_pic_set_size: usize,
    pub long_term_rps: LongTermRps,
    pub list_entry_lx: [[u32; 32]; 2],
    pub rpl_modification_flag: [bool; 2],
    pub no_output_of_prior_pics_flag: bool,
    pub slice_temporal_mvp_enabled_flag: bool,
    pub nb_refs: [u32; 2],
    pub slice_sample_adaptive_offset_flag: [bool; 3],
    pub mvd_l1_zero_flag: bool,
    pub cabac_init_flag: bool,
    pub disable_deblocking_filter_flag: bool,
    pub slice_loop_filter_across_slices_enabled_flag: bool,
    pub collocated_list: usize,
    pub collocated_ref_idx: u32,
    pub slice_qp_delta: i32,
    pub slice_cb_qp_offset: i32,
    pub slice_cr_qp_offset: i32,
    pub cu_chroma_qp_offset_enabled_flag: bool,
    pub beta_offset: i32,
    pub tc_offset: i32,
    pub max_num_merge_cand: u32,
    pub entry_point_offset: Vec<u32>,
    pub slice_qp: i32,
    pub pw: PredWeight,
    pub slice_ctb_addr_rs: u32,
    /// Byte offset of slice data within the (escaped-removed) NAL.
    pub data_offset: usize,
}

impl SliceHeader {
    pub fn is_intra(&self) -> bool {
        self.slice_type == SLICE_I
    }
}

pub struct HeaderCtx<'a> {
    pub nal_unit_type: u8,
    pub pps_list: &'a [Option<Arc<Pps>>],
    pub cur_pps: Option<&'a Arc<Pps>>,
    pub poc_tid0: i32,
    pub last_eos: bool,
    pub slice_initialized: bool,
}

fn ceil_log2(v: u32) -> u32 {
    if v <= 1 {
        0
    } else {
        32 - (v - 1).leading_zeros()
    }
}

fn pred_weight_table(sh: &mut SliceHeader, sps: &Sps, r: &mut BitReader) -> Result<()> {
    let lwd = r.ue();
    if lwd > 7 {
        return invalid("luma_log2_weight_denom");
    }
    sh.pw.luma_log2_weight_denom = lwd;
    if sps.chroma_format_idc != 0 {
        let c = lwd as i64 + r.se() as i64;
        if !(0..=7).contains(&c) {
            return invalid("chroma_log2_weight_denom");
        }
        sh.pw.chroma_log2_weight_denom = c as u32;
    }
    let lists = if sh.slice_type == SLICE_B { 2 } else { 1 };
    for l in 0..lists {
        let n = sh.nb_refs[l];
        let luma_flags = r.u(n);
        let chroma_flags = if sps.chroma_format_idc != 0 { r.u(n) } else { 0 };
        let cd = sh.pw.chroma_log2_weight_denom;
        for i in 0..n as usize {
            let bit = 1u32 << (n as usize - 1 - i);
            if luma_flags & bit != 0 {
                let d = r.se();
                if d as i8 as i32 != d {
                    return invalid("delta_luma_weight");
                }
                sh.pw.luma_weight[l][i] = (1 << lwd) + d;
                sh.pw.luma_offset[l][i] = r.se();
            } else {
                sh.pw.luma_weight[l][i] = 1 << lwd;
                sh.pw.luma_offset[l][i] = 0;
            }
            if chroma_flags & bit != 0 {
                for j in 0..2 {
                    let dw = r.se();
                    let doff = r.se();
                    if dw as i8 as i32 != dw || !(-(1 << 17)..=(1 << 17)).contains(&doff) {
                        return invalid("delta_chroma_weight");
                    }
                    let w = (1 << cd) + dw;
                    sh.pw.chroma_weight[l][i][j] = w;
                    sh.pw.chroma_offset[l][i][j] = (doff - ((128 * w) >> cd) + 128).clamp(-128, 127);
                }
            } else {
                sh.pw.chroma_weight[l][i] = [1 << cd; 2];
                sh.pw.chroma_offset[l][i] = [0; 2];
            }
        }
    }
    Ok(())
}

fn decode_lt_rps(sps: &Sps, rps: &mut LongTermRps, r: &mut BitReader, cur_poc: i32, poc_lsb: i32) -> Result<()> {
    let max_poc_lsb = 1i64 << sps.log2_max_poc_lsb;
    let mut prev_delta_msb = 0i64;
    rps.nb_refs = 0;
    if !sps.long_term_ref_pics_present {
        return Ok(());
    }
    let mut nb_sps = 0;
    if sps.num_long_term_ref_pics_sps > 0 {
        nb_sps = r.ue();
    }
    let nb_sh = r.ue();
    if nb_sps > sps.num_long_term_ref_pics_sps || nb_sh as u64 + nb_sps as u64 > 32 {
        return invalid("long term ref count");
    }
    rps.nb_refs = nb_sh + nb_sps;
    for i in 0..rps.nb_refs as usize {
        if (i as u32) < nb_sps {
            let mut idx = 0;
            if sps.num_long_term_ref_pics_sps > 1 {
                idx = r.u(ceil_log2(sps.num_long_term_ref_pics_sps)) as usize;
            }
            let idx = idx.min(31);
            rps.poc[i] = sps.lt_ref_pic_poc_lsb_sps[idx] as i32;
            rps.used[i] = sps.used_by_curr_pic_lt & (1 << idx) != 0;
        } else {
            rps.poc[i] = r.u(sps.log2_max_poc_lsb) as i32;
            rps.used[i] = r.flag();
        }
        rps.poc_msb_present[i] = r.flag();
        if rps.poc_msb_present[i] {
            let mut delta = r.ue() as i64;
            if i != 0 && i as u32 != nb_sps {
                delta += prev_delta_msb;
            }
            let poc = rps.poc[i] as i64 + cur_poc as i64 - delta * max_poc_lsb - poc_lsb as i64;
            if poc != poc as i32 as i64 {
                return invalid("lt poc");
            }
            rps.poc[i] = poc as i32;
            prev_delta_msb = delta;
        }
    }
    Ok(())
}

pub fn frame_nb_refs(sh: &SliceHeader) -> u32 {
    let mut ret = 0;
    if let Some(rps) = &sh.short_term_rps {
        for i in 0..rps.num_delta_pocs {
            ret += (rps.used >> i) & 1;
        }
    }
    for i in 0..sh.long_term_rps.nb_refs as usize {
        ret += sh.long_term_rps.used[i] as u32;
    }
    ret
}

pub fn parse_slice_header(sh: &mut SliceHeader, cx: &HeaderCtx, r: &mut BitReader) -> Result<()> {
    let nut = cx.nal_unit_type;
    sh.first_slice_in_pic_flag = r.flag();
    sh.no_output_of_prior_pics_flag = false;
    if is_irap(nut) {
        sh.no_output_of_prior_pics_flag = r.flag();
    }
    let pps_id = r.ue();
    if pps_id as usize >= MAX_PPS {
        return invalid("slice pps_id");
    }
    let Some(pps) = cx.pps_list[pps_id as usize].as_ref() else {
        return invalid("slice refers to missing pps");
    };
    if !sh.first_slice_in_pic_flag && cx.cur_pps.map(|p| !Arc::ptr_eq(p, pps)).unwrap_or(true) {
        return invalid("pps changed between slices");
    }
    sh.pps_id = pps_id;
    let sps = &pps.sps;
    if nut == NAL_CRA_NUT && cx.last_eos {
        sh.no_output_of_prior_pics_flag = true;
    }
    sh.dependent_slice_segment_flag = false;
    if !sh.first_slice_in_pic_flag {
        if pps.dependent_slice_segments_enabled_flag {
            sh.dependent_slice_segment_flag = r.flag();
        }
        if sh.dependent_slice_segment_flag && !cx.slice_initialized {
            return invalid("dependent slice without independent one");
        }
        let len = ceil_log2(sps.ctb_width * sps.ctb_height);
        sh.slice_segment_addr = r.u(len);
        if sh.slice_segment_addr >= sps.ctb_width * sps.ctb_height {
            return invalid("slice_segment_addr");
        }
        if !sh.dependent_slice_segment_flag {
            sh.slice_addr = sh.slice_segment_addr;
        }
    } else {
        sh.slice_segment_addr = 0;
        sh.slice_addr = 0;
    }
    if !sh.dependent_slice_segment_flag {
        r.skip(pps.num_extra_slice_header_bits as usize);
        sh.slice_type = r.ue();
        if sh.slice_type > 2 {
            return invalid("slice_type");
        }
        if is_irap(nut) && sh.slice_type != SLICE_I {
            return invalid("inter slice in IRAP");
        }
        sh.pic_output_flag = true;
        if pps.output_flag_present_flag {
            sh.pic_output_flag = r.flag();
        }
        if sps.separate_colour_plane {
            sh.colour_plane_id = r.u(2);
        }
        if !is_idr(nut) {
            sh.pic_order_cnt_lsb = r.u(sps.log2_max_poc_lsb) as i32;
            let mut poc = compute_poc(sps.log2_max_poc_lsb, cx.poc_tid0, sh.pic_order_cnt_lsb, nut);
            if !sh.first_slice_in_pic_flag && poc != sh.poc {
                poc = sh.poc;
            }
            sh.poc = poc;
            sh.short_term_ref_pic_set_sps_flag = r.flag();
            let pos = r.bit_pos();
            if !sh.short_term_ref_pic_set_sps_flag {
                let rps = decode_short_term_rps(r, &sps.st_rps, sps.st_rps.len(), true)?;
                sh.short_term_rps = Some(rps);
            } else {
                if sps.st_rps.is_empty() {
                    return invalid("no sps st rps");
                }
                let nb = ceil_log2(sps.st_rps.len() as u32);
                let idx = if nb > 0 { r.u(nb) as usize } else { 0 };
                let Some(rps) = sps.st_rps.get(idx) else {
                    return invalid("st rps idx");
                };
                sh.short_term_rps = Some(*rps);
            }
            sh.short_term_ref_pic_set_size = r.bit_pos() - pos;
            let pos = r.bit_pos();
            if decode_lt_rps(sps, &mut sh.long_term_rps, r, sh.poc, sh.pic_order_cnt_lsb).is_err() {
                // FFmpeg continues without explode; keep what was parsed.
            }
            sh.long_term_ref_pic_set_size = r.bit_pos() - pos;
            sh.slice_temporal_mvp_enabled_flag = sps.temporal_mvp_enabled && r.flag();
        } else {
            sh.poc = 0;
            sh.pic_order_cnt_lsb = 0;
            sh.short_term_ref_pic_set_sps_flag = false;
            sh.short_term_ref_pic_set_size = 0;
            sh.short_term_rps = None;
            sh.long_term_ref_pic_set_size = 0;
            sh.long_term_rps.nb_refs = 0;
            sh.slice_temporal_mvp_enabled_flag = false;
        }
        if sps.sao_enabled {
            sh.slice_sample_adaptive_offset_flag[0] = r.flag();
            if sps.chroma_format_idc != 0 {
                let f = r.flag();
                sh.slice_sample_adaptive_offset_flag[1] = f;
                sh.slice_sample_adaptive_offset_flag[2] = f;
            }
        } else {
            sh.slice_sample_adaptive_offset_flag = [false; 3];
        }
        sh.nb_refs = [0, 0];
        if sh.slice_type == SLICE_P || sh.slice_type == SLICE_B {
            sh.nb_refs[0] = pps.num_ref_idx_l0_default_active;
            if sh.slice_type == SLICE_B {
                sh.nb_refs[1] = pps.num_ref_idx_l1_default_active;
            }
            if r.flag() {
                sh.nb_refs[0] = r.ue().saturating_add(1);
                if sh.slice_type == SLICE_B {
                    sh.nb_refs[1] = r.ue().saturating_add(1);
                }
            }
            if sh.nb_refs[0] as usize >= MAX_REFS || sh.nb_refs[1] as usize >= MAX_REFS {
                return invalid("too many refs");
            }
            sh.rpl_modification_flag = [false; 2];
            let nb_refs = frame_nb_refs(sh);
            if nb_refs == 0 {
                return invalid("zero refs for P/B slice");
            }
            if pps.lists_modification_present_flag && nb_refs > 1 {
                let bits = ceil_log2(nb_refs);
                sh.rpl_modification_flag[0] = r.flag();
                if sh.rpl_modification_flag[0] {
                    for i in 0..sh.nb_refs[0] as usize {
                        sh.list_entry_lx[0][i] = r.u(bits);
                    }
                }
                if sh.slice_type == SLICE_B {
                    sh.rpl_modification_flag[1] = r.flag();
                    if sh.rpl_modification_flag[1] {
                        for i in 0..sh.nb_refs[1] as usize {
                            sh.list_entry_lx[1][i] = r.u(bits);
                        }
                    }
                }
            }
            if sh.slice_type == SLICE_B {
                sh.mvd_l1_zero_flag = r.flag();
            }
            sh.cabac_init_flag = pps.cabac_init_present_flag && r.flag();
            sh.collocated_ref_idx = 0;
            if sh.slice_temporal_mvp_enabled_flag {
                sh.collocated_list = 0;
                if sh.slice_type == SLICE_B {
                    sh.collocated_list = (!r.flag()) as usize;
                }
                if sh.nb_refs[sh.collocated_list] > 1 {
                    sh.collocated_ref_idx = r.ue();
                    if sh.collocated_ref_idx >= sh.nb_refs[sh.collocated_list] {
                        return invalid("collocated_ref_idx");
                    }
                }
            }
            if (pps.weighted_pred_flag && sh.slice_type == SLICE_P) || (pps.weighted_bipred_flag && sh.slice_type == SLICE_B) {
                pred_weight_table(sh, sps, r)?;
            }
            let m = r.ue();
            if m > 4 {
                return invalid("five_minus_max_num_merge_cand");
            }
            sh.max_num_merge_cand = 5 - m;
        }
        sh.slice_qp_delta = r.se();
        if pps.pic_slice_level_chroma_qp_offsets_present_flag {
            sh.slice_cb_qp_offset = r.se();
            sh.slice_cr_qp_offset = r.se();
            if !(-12..=12).contains(&sh.slice_cb_qp_offset) || !(-12..=12).contains(&sh.slice_cr_qp_offset) {
                return invalid("slice chroma qp offset");
            }
        } else {
            sh.slice_cb_qp_offset = 0;
            sh.slice_cr_qp_offset = 0;
        }
        sh.cu_chroma_qp_offset_enabled_flag = pps.chroma_qp_offset_list_enabled_flag && r.flag();
        if pps.deblocking_filter_control_present_flag {
            let override_flag = pps.deblocking_filter_override_enabled_flag && r.flag();
            if override_flag {
                sh.disable_deblocking_filter_flag = r.flag();
                if !sh.disable_deblocking_filter_flag {
                    let b = r.se();
                    let t = r.se();
                    if !(-6..=6).contains(&b) || !(-6..=6).contains(&t) {
                        return invalid("slice deblocking offsets");
                    }
                    sh.beta_offset = b * 2;
                    sh.tc_offset = t * 2;
                }
            } else {
                sh.disable_deblocking_filter_flag = pps.disable_dbf;
                sh.beta_offset = pps.beta_offset;
                sh.tc_offset = pps.tc_offset;
            }
        } else {
            sh.disable_deblocking_filter_flag = false;
            sh.beta_offset = 0;
            sh.tc_offset = 0;
        }
        if pps.seq_loop_filter_across_slices_enabled_flag && (sh.slice_sample_adaptive_offset_flag[0] || sh.slice_sample_adaptive_offset_flag[1] || !sh.disable_deblocking_filter_flag) {
            sh.slice_loop_filter_across_slices_enabled_flag = r.flag();
        } else {
            sh.slice_loop_filter_across_slices_enabled_flag = pps.seq_loop_filter_across_slices_enabled_flag;
        }
    }
    sh.entry_point_offset.clear();
    if pps.tiles_enabled_flag || pps.entropy_coding_sync_enabled_flag {
        let n = r.ue();
        if n as isize > r.bits_left() || n > u16::MAX as u32 {
            return invalid("num_entry_point_offsets");
        }
        if n > 0 {
            let len = r.ue().saturating_add(1);
            if !(1..=32).contains(&len) {
                return invalid("offset_len");
            }
            for _ in 0..n {
                let v = r.u(len);
                sh.entry_point_offset.push(v.wrapping_add(1));
            }
        }
    }
    if pps.slice_header_extension_present_flag {
        let len = r.ue() as isize;
        if len * 8 > r.bits_left() {
            return invalid("slice header extension");
        }
        r.skip(len as usize * 8);
    }
    let one = r.u1();
    if one == 0 && r.bits_left() >= 0 {
        return invalid("slice header alignment bit");
    }
    r.byte_align();
    sh.data_offset = r.bit_pos() / 8;
    if r.bits_left() < 0 {
        return invalid("slice header overread");
    }
    sh.slice_qp = 26 + pps.pic_init_qp_minus26 + sh.slice_qp_delta;
    if sh.slice_qp > 51 || sh.slice_qp < -sps.qp_bd_offset {
        return invalid("slice_qp");
    }
    sh.slice_ctb_addr_rs = sh.slice_segment_addr;
    if sh.dependent_slice_segment_flag && (sh.slice_ctb_addr_rs == 0 || pps.ctb_addr_rs_to_ts[sh.slice_ctb_addr_rs as usize] == 0) {
        return invalid("dependent slice at picture start");
    }
    Ok(())
}
