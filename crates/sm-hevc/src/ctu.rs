// Slice segment data decoding: CTU / CU / PU / TU syntax, residual coding,
// QP derivation and deblocking boundary strengths.
// Origin: port of FFmpeg libavcodec/hevc/hevcdec.c (hls_* functions),
// libavcodec/hevc/cabac.c (syntax element decoding, residual coding),
// libavcodec/hevc/filter.c (QP prediction, boundary strengths) and
// libavcodec/hevc/mvs.c (ff_hevc_set_neighbour_available), LGPL-2.1-or-later.

use crate::bits::BitReader;
use crate::cabac::*;
use crate::error::{invalid, Result};
use crate::frame::{FrameData, FrameRef, Mv, MvField, RplInfo, PF_BI, PF_INTRA};
use crate::intra::{intra_pred, Neighbours};
use crate::ps::{Pps, Sps};
use crate::slice::{SliceHeader, SLICE_I};
use crate::tables::{DIAG2, DIAG4, DIAG8, HORIZ2, HORIZ4};
use crate::transform;

pub const MODE_INTER: u8 = 0;
pub const MODE_INTRA: u8 = 1;
pub const MODE_SKIP: u8 = 2;

pub const PART_2NX2N: u8 = 0;
pub const PART_2NXN: u8 = 1;
pub const PART_NX2N: u8 = 2;
pub const PART_NXN: u8 = 3;
pub const PART_2NXNU: u8 = 4;
pub const PART_2NXND: u8 = 5;
pub const PART_NLX2N: u8 = 6;
pub const PART_NRX2N: u8 = 7;

pub const SAO_NOT_APPLIED: u8 = 0;
pub const SAO_BAND: u8 = 1;
pub const SAO_EDGE: u8 = 2;

pub const BOUNDARY_LEFT_SLICE: u8 = 1;
pub const BOUNDARY_LEFT_TILE: u8 = 2;
pub const BOUNDARY_UPPER_SLICE: u8 = 4;
pub const BOUNDARY_UPPER_TILE: u8 = 8;

const SCAN_DIAG: u8 = 0;
const SCAN_HORIZ: u8 = 1;
const SCAN_VERT: u8 = 2;

#[derive(Clone, Copy, Default)]
pub struct SaoParams {
    pub offset_abs: [[i32; 4]; 3],
    pub offset_sign: [[i32; 4]; 3],
    pub band_position: [i32; 3],
    pub eo_class: [i32; 3],
    pub type_idx: [u8; 3],
    pub offset_val: [[i32; 5]; 3],
}

#[derive(Clone, Copy, Default)]
pub struct DbParams {
    pub beta_offset: i32,
    pub tc_offset: i32,
}

/// Per-picture side tables (FFmpeg HEVCLayerContext arrays).
pub struct PicTables {
    pub sao: Vec<SaoParams>,
    pub deblock: Vec<DbParams>,
    pub filter_slice_edges: Vec<bool>,
    pub tab_slice_address: Vec<i32>,
    pub skip_flag: Vec<u8>,
    pub tab_ct_depth: Vec<u8>,
    pub tab_ipm: Vec<u8>,
    pub cbf_luma: Vec<u8>,
    pub is_pcm: Vec<u8>,
    pub qp_y_tab: Vec<i8>,
    pub horizontal_bs: Vec<u8>,
    pub vertical_bs: Vec<u8>,
    pub bs_width: usize,
    pub bs_height: usize,
    /// CTB decoded without error (raster order).
    pub ctb_done: Vec<bool>,
}

impl PicTables {
    pub fn new(sps: &Sps) -> Self {
        let ctbs = (sps.ctb_width * sps.ctb_height) as usize;
        let min_cb = (sps.min_cb_width * sps.min_cb_height) as usize;
        let min_pu = (sps.min_pu_width * sps.min_pu_height) as usize;
        let min_tb = (sps.min_tb_width * sps.min_tb_height) as usize;
        let bs_width = (sps.width as usize >> 2) + 1;
        let bs_height = (sps.height as usize >> 2) + 1;
        PicTables {
            sao: vec![SaoParams::default(); ctbs],
            deblock: vec![DbParams::default(); ctbs],
            filter_slice_edges: vec![false; ctbs],
            tab_slice_address: vec![-1; ctbs],
            skip_flag: vec![0; min_cb],
            tab_ct_depth: vec![0; min_cb],
            tab_ipm: vec![1; min_pu],
            cbf_luma: vec![0; min_tb],
            is_pcm: vec![0; (sps.min_pu_width as usize + 1) * (sps.min_pu_height as usize + 1)],
            qp_y_tab: vec![0; min_cb],
            horizontal_bs: vec![0; bs_width * bs_height],
            vertical_bs: vec![0; bs_width * bs_height],
            bs_width,
            bs_height,
            ctb_done: vec![false; ctbs],
        }
    }

    /// Per-picture reset done by FFmpeg's hevc_frame_start.
    pub fn reset(&mut self) {
        self.horizontal_bs.fill(0);
        self.vertical_bs.fill(0);
        self.cbf_luma.fill(0);
        self.is_pcm.fill(0);
        self.tab_slice_address.fill(-1);
        self.ctb_done.fill(false);
        for s in self.sao.iter_mut() {
            s.type_idx = [SAO_NOT_APPLIED; 3];
        }
    }
}

/// Entropy / QP state that persists across slice segments of a picture
/// (FFmpeg HEVCLocalContext.sub and common_cabac_state).
#[derive(Clone, Default)]
pub struct LocalState {
    pub ctx: Contexts,
    pub wpp_ctx: Contexts,
    pub qp_y: i32,
    pub qpy_pred: i32,
    pub first_qp_group: bool,
    pub cu_qp_offset_cb: i32,
    pub cu_qp_offset_cr: i32,
    pub end_of_tiles_x: i32,
    pub end_of_tiles_y: i32,
}

#[derive(Clone, Copy, Default)]
pub struct CuState {
    pub x: i32,
    pub y: i32,
    pub pred_mode: u8,
    pub part_mode: u8,
    pub intra_split_flag: bool,
    pub max_trafo_depth: u32,
    pub cu_transquant_bypass_flag: bool,
}

#[derive(Clone, Copy, Default)]
pub struct PuState {
    pub mpm_idx: u32,
    pub rem_intra_luma_pred_mode: u32,
    pub intra_pred_mode: [u8; 4],
    pub intra_pred_mode_c: [u8; 4],
    pub chroma_mode_c: [u8; 4],
    pub merge_flag: bool,
    pub mvd: Mv,
}

#[derive(Clone, Copy, Default)]
pub struct TuState {
    pub cu_qp_delta: i32,
    pub is_cu_qp_delta_coded: bool,
    pub is_cu_chroma_qp_offset_coded: bool,
    pub intra_pred_mode: u8,
    pub intra_pred_mode_c: u8,
    pub chroma_mode_c: u8,
}

/// Decoder of one slice segment's data.
pub struct SliceDec<'a> {
    pub sps: &'a Sps,
    pub pps: &'a Pps,
    pub sh: &'a SliceHeader,
    pub t: &'a mut PicTables,
    pub f: &'a mut FrameData,
    pub st: &'a mut LocalState,
    pub cc: Cabac<'a>,
    pub opened: bool,
    /// Reference pictures of the slice, per list.
    pub refs: &'a [Vec<Option<FrameRef>>; 2],
    pub rpl: [RplInfo; 2],
    pub collocated: Option<&'a FrameRef>,

    pub ctb_left_flag: bool,
    pub ctb_up_flag: bool,
    pub ctb_up_right_flag: bool,
    pub ctb_up_left_flag: bool,
    pub boundary_flags: u8,
    pub na: Neighbours,
    pub cu: CuState,
    pub pu: PuState,
    pub tu: TuState,
    pub ct_depth: u32,
    pub coeffs: Box<[i16; 32 * 32]>,
    pub mc_tmp: Box<[[i16; 80 * 80]; 2]>,
    pub mc_scratch: Box<crate::inter::McScratch>,
}

#[inline(always)]
fn zext(v: i32, bits: u32) -> i32 {
    v & ((1 << bits) - 1)
}

impl<'a> SliceDec<'a> {
    // ---------------------------------------------------------------- CABAC
    #[inline(always)]
    pub fn bin(&mut self, ctx: usize) -> u32 {
        self.cc.decode_bin(&mut self.st.ctx.s[ctx])
    }
    #[inline(always)]
    pub fn byp(&mut self) -> u32 {
        self.cc.bypass()
    }

    fn cabac_init_state(&mut self) {
        let mut init_type = 2 - self.sh.slice_type as usize;
        if self.sh.cabac_init_flag && self.sh.slice_type != SLICE_I {
            init_type ^= 3;
        }
        self.st.ctx.init(init_type, self.sh.slice_qp);
    }

    fn load_states(&mut self) {
        self.st.ctx.s = self.st.wpp_ctx.s;
        if self.sps.persistent_rice_adaptation_enabled {
            self.st.ctx.stat_coeff = self.st.wpp_ctx.stat_coeff;
        }
    }

    fn save_states(&mut self, ctb_addr_ts: u32) {
        let w = self.sps.ctb_width;
        if self.pps.entropy_coding_sync_enabled_flag && (ctb_addr_ts % w == 2 || (w == 2 && ctb_addr_ts % w == 0)) {
            self.st.wpp_ctx.s = self.st.ctx.s;
            if self.sps.persistent_rice_adaptation_enabled {
                self.st.wpp_ctx.stat_coeff = self.st.ctx.stat_coeff;
            }
        }
    }

    fn substream_continue(&mut self) -> Result<()> {
        if self.opened {
            let pos = self.cc.byte_pos();
            if pos > self.cc.data().len() {
                return invalid("substream past end");
            }
            self.cc.reinit_at(pos);
            return Ok(());
        }
        self.cc.reinit_at(0);
        self.opened = true;
        Ok(())
    }

    fn cabac_init(&mut self, ctb_addr_ts: u32) -> Result<()> {
        let pps = self.pps;
        let w = self.sps.ctb_width;
        let tile_change = |ts: u32| ts > 0 && pps.tile_id[ts as usize] != pps.tile_id[ts as usize - 1];
        if ctb_addr_ts == pps.ctb_addr_rs_to_ts[self.sh.slice_ctb_addr_rs as usize] {
            self.cc.reinit_at(0);
            self.opened = true;
            if !self.sh.dependent_slice_segment_flag || (pps.tiles_enabled_flag && tile_change(ctb_addr_ts)) {
                self.cabac_init_state();
            }
            if !self.sh.first_slice_in_pic_flag && pps.entropy_coding_sync_enabled_flag && ctb_addr_ts % w == 0 {
                if w == 1 {
                    self.cabac_init_state();
                } else if self.sh.dependent_slice_segment_flag {
                    self.load_states();
                }
            }
        } else {
            if pps.tiles_enabled_flag && tile_change(ctb_addr_ts) {
                self.substream_continue()?;
                self.cabac_init_state();
            }
            if pps.entropy_coding_sync_enabled_flag && ctb_addr_ts % w == 0 {
                if self.opened {
                    self.cc.terminate();
                }
                self.substream_continue()?;
                if w == 1 {
                    self.cabac_init_state();
                } else {
                    self.load_states();
                }
            }
        }
        Ok(())
    }

    // ------------------------------------------------------- neighbour info
    fn decode_neighbour(&mut self, x_ctb: i32, y_ctb: i32, ctb_addr_ts: u32) {
        let sps = self.sps;
        let pps = self.pps;
        let ctb_size = 1i32 << sps.log2_ctb_size;
        let ctb_addr_rs = pps.ctb_addr_ts_to_rs[ctb_addr_ts as usize] as i32;
        let ctb_addr_in_slice = ctb_addr_rs - self.sh.slice_addr as i32;
        let cw = sps.ctb_width as i32;
        self.t.tab_slice_address[ctb_addr_rs as usize] = self.sh.slice_addr as i32;

        if pps.entropy_coding_sync_enabled_flag {
            if x_ctb == 0 && (y_ctb & (ctb_size - 1)) == 0 {
                self.st.first_qp_group = true;
            }
            self.st.end_of_tiles_x = sps.width as i32;
        } else if pps.tiles_enabled_flag {
            if ctb_addr_ts > 0 && pps.tile_id[ctb_addr_ts as usize] != pps.tile_id[ctb_addr_ts as usize - 1] {
                let idx_x = pps.col_idx_x[(x_ctb >> sps.log2_ctb_size) as usize] as usize;
                self.st.end_of_tiles_x = x_ctb + ((pps.column_width[idx_x] as i32) << sps.log2_ctb_size);
                self.st.first_qp_group = true;
            }
        } else {
            self.st.end_of_tiles_x = sps.width as i32;
        }
        self.st.end_of_tiles_y = (y_ctb + ctb_size).min(sps.height as i32);

        let tid = |rs: i32| pps.tile_id[pps.ctb_addr_rs_to_ts[rs as usize] as usize];
        let cur_tile = pps.tile_id[ctb_addr_ts as usize];
        let mut bf = 0u8;
        if pps.tiles_enabled_flag {
            let tsa = &self.t.tab_slice_address;
            if x_ctb > 0 && cur_tile != tid(ctb_addr_rs - 1) {
                bf |= BOUNDARY_LEFT_TILE;
            }
            if x_ctb > 0 && tsa[ctb_addr_rs as usize] != tsa[ctb_addr_rs as usize - 1] {
                bf |= BOUNDARY_LEFT_SLICE;
            }
            if y_ctb > 0 && cur_tile != tid(ctb_addr_rs - cw) {
                bf |= BOUNDARY_UPPER_TILE;
            }
            if y_ctb > 0 && tsa[ctb_addr_rs as usize] != tsa[(ctb_addr_rs - cw) as usize] {
                bf |= BOUNDARY_UPPER_SLICE;
            }
        } else {
            if ctb_addr_in_slice <= 0 {
                bf |= BOUNDARY_LEFT_SLICE;
            }
            if ctb_addr_in_slice < cw {
                bf |= BOUNDARY_UPPER_SLICE;
            }
        }
        self.boundary_flags = bf;
        self.ctb_left_flag = x_ctb > 0 && ctb_addr_in_slice > 0 && bf & BOUNDARY_LEFT_TILE == 0;
        self.ctb_up_flag = y_ctb > 0 && ctb_addr_in_slice >= cw && bf & BOUNDARY_UPPER_TILE == 0;
        self.ctb_up_right_flag =
            y_ctb > 0 && ctb_addr_in_slice + 1 >= cw && cur_tile == tid(ctb_addr_rs + 1 - cw);
        self.ctb_up_left_flag =
            x_ctb > 0 && y_ctb > 0 && ctb_addr_in_slice - 1 >= cw && cur_tile == tid(ctb_addr_rs - 1 - cw);
    }

    pub fn set_neighbour_available(&mut self, x0: i32, y0: i32, n_pb_w: i32, n_pb_h: i32) {
        let l2 = self.sps.log2_ctb_size;
        let x0b = zext(x0, l2);
        let y0b = zext(y0, l2);
        let na = &mut self.na;
        na.cand_up = self.ctb_up_flag || y0b != 0;
        na.cand_left = self.ctb_left_flag || x0b != 0;
        na.cand_up_left = if x0b != 0 || y0b != 0 { na.cand_left && na.cand_up } else { self.ctb_up_left_flag };
        na.cand_up_right_sap =
            if x0b + n_pb_w == 1 << l2 { self.ctb_up_right_flag && y0b == 0 } else { na.cand_up };
        na.cand_up_right = na.cand_up_right_sap && (x0 + n_pb_w) < self.st.end_of_tiles_x;
        na.cand_bottom_left = if (y0 + n_pb_h) >= self.st.end_of_tiles_y { false } else { na.cand_left };
    }

    // ------------------------------------------------------------- slices
    /// hls_decode_entry: decode CTBs until end_of_slice_segment_flag.
    /// Returns the ctb_addr_ts after the last decoded CTB.
    pub fn decode_entry(&mut self) -> Result<u32> {
        let sps = self.sps;
        let pps = self.pps;
        let mut ctb_addr_ts = pps.ctb_addr_rs_to_ts[self.sh.slice_ctb_addr_rs as usize];
        let total = sps.ctb_width * sps.ctb_height;
        self.opened = false;
        let mut more_data = true;
        while more_data && ctb_addr_ts < total {
            let ctb_addr_rs = pps.ctb_addr_ts_to_rs[ctb_addr_ts as usize];
            let x_ctb = ((ctb_addr_rs % sps.ctb_width) << sps.log2_ctb_size) as i32;
            let y_ctb = ((ctb_addr_rs / sps.ctb_width) << sps.log2_ctb_size) as i32;
            match self.decode_ctb(ctb_addr_rs, ctb_addr_ts, x_ctb, y_ctb) {
                Ok(m) => more_data = m,
                Err(e) => {
                    self.t.tab_slice_address[ctb_addr_rs as usize] = -1;
                    return Err(e);
                }
            }
            if self.cc.overrun() {
                self.t.tab_slice_address[ctb_addr_rs as usize] = -1;
                return invalid("slice data overrun");
            }
            self.t.ctb_done[ctb_addr_rs as usize] = true;
            ctb_addr_ts += 1;
        }
        Ok(ctb_addr_ts)
    }

    fn decode_ctb(&mut self, ctb_addr_rs: u32, ctb_addr_ts: u32, x_ctb: i32, y_ctb: i32) -> Result<bool> {
        self.decode_neighbour(x_ctb, y_ctb, ctb_addr_ts);
        self.cabac_init(ctb_addr_ts)?;
        let cw = self.sps.ctb_width;
        self.sao_param((ctb_addr_rs % cw) as i32, (ctb_addr_rs / cw) as i32);
        self.t.deblock[ctb_addr_rs as usize] =
            DbParams { beta_offset: self.sh.beta_offset, tc_offset: self.sh.tc_offset };
        self.t.filter_slice_edges[ctb_addr_rs as usize] = self.sh.slice_loop_filter_across_slices_enabled_flag;
        let more = self.coding_quadtree(x_ctb, y_ctb, self.sps.log2_ctb_size, 0)?;
        self.save_states(ctb_addr_ts + 1);
        Ok(more)
    }

    // ---------------------------------------------------------------- SAO
    fn sao_param(&mut self, rx: i32, ry: i32) {
        let sps = self.sps;
        let pps = self.pps;
        let cw = sps.ctb_width as i32;
        let idx = (ry * cw + rx) as usize;
        let mut merge_left = false;
        let mut merge_up = false;
        let flags = self.sh.slice_sample_adaptive_offset_flag;
        if flags[0] || flags[1] {
            if rx > 0 && self.ctb_left_flag {
                merge_left = self.bin(SAO_MERGE_FLAG) != 0;
            }
            if ry > 0 && !merge_left && self.ctb_up_flag {
                merge_up = self.bin(SAO_MERGE_FLAG) != 0;
            }
        }
        let src_idx = if merge_up {
            Some(idx - cw as usize)
        } else if merge_left {
            Some(idx - 1)
        } else {
            None
        };
        let mut sao = self.t.sao[idx];
        let merged = src_idx.map(|i| self.t.sao[i]);
        let ncomp = if sps.chroma_format_idc != 0 { 3 } else { 1 };
        for c in 0..ncomp {
            let log2_scale = if c == 0 { pps.log2_sao_offset_scale_luma } else { pps.log2_sao_offset_scale_chroma };
            if !flags[c] {
                sao.type_idx[c] = SAO_NOT_APPLIED;
                continue;
            }
            if c == 2 {
                sao.type_idx[2] = sao.type_idx[1];
                sao.eo_class[2] = sao.eo_class[1];
            } else if let Some(m) = &merged {
                sao.type_idx[c] = m.type_idx[c];
            } else {
                sao.type_idx[c] = if self.bin(SAO_TYPE_IDX) == 0 {
                    SAO_NOT_APPLIED
                } else if self.byp() == 0 {
                    SAO_BAND
                } else {
                    SAO_EDGE
                };
            }
            if sao.type_idx[c] == SAO_NOT_APPLIED {
                continue;
            }
            for i in 0..4 {
                if let Some(m) = &merged {
                    sao.offset_abs[c][i] = m.offset_abs[c][i];
                } else {
                    let len = (1 << (sps.bit_depth.min(10) - 5)) - 1;
                    let mut v = 0;
                    while v < len && self.byp() != 0 {
                        v += 1;
                    }
                    sao.offset_abs[c][i] = v;
                }
            }
            if sao.type_idx[c] == SAO_BAND {
                for i in 0..4 {
                    if sao.offset_abs[c][i] != 0 {
                        if let Some(m) = &merged {
                            sao.offset_sign[c][i] = m.offset_sign[c][i];
                        } else {
                            sao.offset_sign[c][i] = self.byp() as i32;
                        }
                    } else {
                        sao.offset_sign[c][i] = 0;
                    }
                }
                if let Some(m) = &merged {
                    sao.band_position[c] = m.band_position[c];
                } else {
                    sao.band_position[c] = self.cc.bypass_bits(5) as i32;
                }
            } else if c != 2 {
                if let Some(m) = &merged {
                    sao.eo_class[c] = m.eo_class[c];
                } else {
                    sao.eo_class[c] = self.cc.bypass_bits(2) as i32;
                }
            }
            sao.offset_val[c][0] = 0;
            for i in 0..4 {
                let mut v = sao.offset_abs[c][i];
                if sao.type_idx[c] == SAO_EDGE {
                    if i > 1 {
                        v = -v;
                    }
                } else if sao.offset_sign[c][i] != 0 {
                    v = -v;
                }
                sao.offset_val[c][i + 1] = v * (1 << log2_scale);
            }
        }
        self.t.sao[idx] = sao;
    }

    // ------------------------------------------------------------ quadtree
    fn split_cu_flag(&mut self, ct_depth: u32, x0: i32, y0: i32) -> bool {
        let sps = self.sps;
        let x0b = zext(x0, sps.log2_ctb_size);
        let y0b = zext(y0, sps.log2_ctb_size);
        let x_cb = (x0 >> sps.log2_min_cb_size) as usize;
        let y_cb = (y0 >> sps.log2_min_cb_size) as usize;
        let w = sps.min_cb_width as usize;
        let mut inc = 0;
        if self.ctb_left_flag || x0b != 0 {
            inc += (self.t.tab_ct_depth[y_cb * w + x_cb - 1] as u32 > ct_depth) as usize;
        }
        if self.ctb_up_flag || y0b != 0 {
            inc += (self.t.tab_ct_depth[(y_cb - 1) * w + x_cb] as u32 > ct_depth) as usize;
        }
        self.bin(SPLIT_CODING_UNIT_FLAG + inc) != 0
    }

    fn coding_quadtree(&mut self, x0: i32, y0: i32, log2_cb_size: u32, cb_depth: u32) -> Result<bool> {
        let sps = self.sps;
        let pps = self.pps;
        let cb_size = 1i32 << log2_cb_size;
        let w = sps.width as i32;
        let h = sps.height as i32;
        self.ct_depth = cb_depth;
        let split_cu = if x0 + cb_size <= w && y0 + cb_size <= h && log2_cb_size > sps.log2_min_cb_size {
            self.split_cu_flag(cb_depth, x0, y0)
        } else {
            log2_cb_size > sps.log2_min_cb_size
        };
        if pps.cu_qp_delta_enabled_flag && log2_cb_size >= sps.log2_ctb_size - pps.diff_cu_qp_delta_depth {
            self.tu.is_cu_qp_delta_coded = false;
            self.tu.cu_qp_delta = 0;
        }
        if self.sh.cu_chroma_qp_offset_enabled_flag
            && log2_cb_size >= sps.log2_ctb_size.saturating_sub(pps.diff_cu_chroma_qp_offset_depth)
        {
            self.tu.is_cu_chroma_qp_offset_coded = false;
        }
        if split_cu {
            let qp_block_mask = (1i32 << (sps.log2_ctb_size - pps.diff_cu_qp_delta_depth)) - 1;
            let half = cb_size >> 1;
            let x1 = x0 + half;
            let y1 = y0 + half;
            let mut more = self.coding_quadtree(x0, y0, log2_cb_size - 1, cb_depth + 1)?;
            if more && x1 < w {
                more = self.coding_quadtree(x1, y0, log2_cb_size - 1, cb_depth + 1)?;
            }
            if more && y1 < h {
                more = self.coding_quadtree(x0, y1, log2_cb_size - 1, cb_depth + 1)?;
            }
            if more && x1 < w && y1 < h {
                more = self.coding_quadtree(x1, y1, log2_cb_size - 1, cb_depth + 1)?;
            }
            if ((x0 + cb_size) & qp_block_mask) == 0 && ((y0 + cb_size) & qp_block_mask) == 0 {
                self.st.qpy_pred = self.st.qp_y;
            }
            if more {
                Ok((x1 + half) < w || (y1 + half) < h)
            } else {
                Ok(false)
            }
        } else {
            self.coding_unit(x0, y0, log2_cb_size)?;
            let ctb = 1i32 << sps.log2_ctb_size;
            if ((x0 + cb_size) % ctb == 0 || x0 + cb_size >= w) && ((y0 + cb_size) % ctb == 0 || y0 + cb_size >= h) {
                let end_of_slice = self.cc.terminate();
                Ok(end_of_slice == 0)
            } else {
                Ok(true)
            }
        }
    }

    fn set_deblocking_bypass(&mut self, x0: i32, y0: i32, log2_cb_size: u32) {
        let sps = self.sps;
        let cb = 1i32 << log2_cb_size;
        let l = sps.log2_min_pu_size;
        let mpw = sps.min_pu_width as usize;
        let x_end = (x0 + cb).min(sps.width as i32);
        let y_end = (y0 + cb).min(sps.height as i32);
        for j in (y0 >> l)..(y_end >> l) {
            for i in (x0 >> l)..(x_end >> l) {
                self.t.is_pcm[i as usize + j as usize * mpw] = 2;
            }
        }
    }

    fn fill_cb_tab(tab: &mut [u8], w: usize, x_cb: usize, y_cb: usize, len: usize, v: u8) {
        for y in 0..len {
            let o = (y_cb + y) * w + x_cb;
            if o + len <= tab.len() {
                tab[o..o + len].fill(v);
            }
        }
    }

    fn coding_unit(&mut self, x0: i32, y0: i32, log2_cb_size: u32) -> Result<()> {
        let sps = self.sps;
        let pps = self.pps;
        let cb_size = 1i32 << log2_cb_size;
        let lmin = sps.log2_min_cb_size;
        let length = (cb_size >> lmin) as usize;
        let mcw = sps.min_cb_width as usize;
        let x_cb = (x0 >> lmin) as usize;
        let y_cb = (y0 >> lmin) as usize;
        let idx = log2_cb_size as i32 - 2;
        let qp_block_mask = (1i32 << (sps.log2_ctb_size - pps.diff_cu_qp_delta_depth)) - 1;

        self.cu.x = x0;
        self.cu.y = y0;
        self.cu.pred_mode = MODE_INTRA;
        self.cu.part_mode = PART_2NX2N;
        self.cu.intra_split_flag = false;
        self.t.skip_flag[y_cb * mcw + x_cb] = 0;
        self.pu.intra_pred_mode = [1; 4];

        if pps.transquant_bypass_enable_flag {
            self.cu.cu_transquant_bypass_flag = self.bin(CU_TRANSQUANT_BYPASS_FLAG) != 0;
            if self.cu.cu_transquant_bypass_flag {
                self.set_deblocking_bypass(x0, y0, log2_cb_size);
            }
        } else {
            self.cu.cu_transquant_bypass_flag = false;
        }

        if self.sh.slice_type != SLICE_I {
            let x0b = zext(x0, sps.log2_ctb_size);
            let y0b = zext(y0, sps.log2_ctb_size);
            let mut inc = 0;
            if self.ctb_left_flag || x0b != 0 {
                inc += (self.t.skip_flag[y_cb * mcw + x_cb - 1] != 0) as usize;
            }
            if self.ctb_up_flag || y0b != 0 {
                inc += (self.t.skip_flag[(y_cb - 1) * mcw + x_cb] != 0) as usize;
            }
            let skip = self.bin(SKIP_FLAG + inc) as u8;
            Self::fill_cb_tab(&mut self.t.skip_flag, mcw, x_cb, y_cb, length, skip);
            self.cu.pred_mode = if skip != 0 { MODE_SKIP } else { MODE_INTER };
        } else {
            Self::fill_cb_tab(&mut self.t.skip_flag, mcw, x_cb, y_cb, length, 0);
        }

        if self.t.skip_flag[y_cb * mcw + x_cb] != 0 {
            self.prediction_unit(x0, y0, cb_size, cb_size, log2_cb_size, 0, idx)?;
            self.intra_prediction_unit_default_value(x0, y0, log2_cb_size);
            if !self.sh.disable_deblocking_filter_flag {
                self.deblocking_boundary_strengths(x0, y0, log2_cb_size);
            }
        } else {
            let mut pcm_flag = false;
            if self.sh.slice_type != SLICE_I {
                self.cu.pred_mode = self.bin(PRED_MODE_FLAG) as u8;
            }
            if self.cu.pred_mode != MODE_INTRA || log2_cb_size == sps.log2_min_cb_size {
                self.cu.part_mode = self.part_mode(log2_cb_size);
                self.cu.intra_split_flag = self.cu.part_mode == PART_NXN && self.cu.pred_mode == MODE_INTRA;
            }
            if self.cu.pred_mode == MODE_INTRA {
                if self.cu.part_mode == PART_2NX2N
                    && sps.pcm_enabled
                    && log2_cb_size >= sps.pcm_log2_min_cb
                    && log2_cb_size <= sps.pcm_log2_max_cb
                {
                    pcm_flag = self.cc.terminate() != 0;
                }
                if pcm_flag {
                    self.intra_prediction_unit_default_value(x0, y0, log2_cb_size);
                    let r = self.pcm_sample(x0, y0, log2_cb_size);
                    if sps.pcm_loop_filter_disabled {
                        self.set_deblocking_bypass(x0, y0, log2_cb_size);
                    }
                    r?;
                } else {
                    self.intra_prediction_unit(x0, y0, log2_cb_size);
                }
            } else {
                self.intra_prediction_unit_default_value(x0, y0, log2_cb_size);
                let c = cb_size;
                match self.cu.part_mode {
                    PART_2NX2N => self.prediction_unit(x0, y0, c, c, log2_cb_size, 0, idx)?,
                    PART_2NXN => {
                        self.prediction_unit(x0, y0, c, c / 2, log2_cb_size, 0, idx)?;
                        self.prediction_unit(x0, y0 + c / 2, c, c / 2, log2_cb_size, 1, idx)?;
                    }
                    PART_NX2N => {
                        self.prediction_unit(x0, y0, c / 2, c, log2_cb_size, 0, idx - 1)?;
                        self.prediction_unit(x0 + c / 2, y0, c / 2, c, log2_cb_size, 1, idx - 1)?;
                    }
                    PART_2NXNU => {
                        self.prediction_unit(x0, y0, c, c / 4, log2_cb_size, 0, idx)?;
                        self.prediction_unit(x0, y0 + c / 4, c, c * 3 / 4, log2_cb_size, 1, idx)?;
                    }
                    PART_2NXND => {
                        self.prediction_unit(x0, y0, c, c * 3 / 4, log2_cb_size, 0, idx)?;
                        self.prediction_unit(x0, y0 + c * 3 / 4, c, c / 4, log2_cb_size, 1, idx)?;
                    }
                    PART_NLX2N => {
                        self.prediction_unit(x0, y0, c / 4, c, log2_cb_size, 0, idx - 2)?;
                        self.prediction_unit(x0 + c / 4, y0, c * 3 / 4, c, log2_cb_size, 1, idx - 2)?;
                    }
                    PART_NRX2N => {
                        self.prediction_unit(x0, y0, c * 3 / 4, c, log2_cb_size, 0, idx - 2)?;
                        self.prediction_unit(x0 + c * 3 / 4, y0, c / 4, c, log2_cb_size, 1, idx - 2)?;
                    }
                    _ => {
                        self.prediction_unit(x0, y0, c / 2, c / 2, log2_cb_size, 0, idx - 1)?;
                        self.prediction_unit(x0 + c / 2, y0, c / 2, c / 2, log2_cb_size, 1, idx - 1)?;
                        self.prediction_unit(x0, y0 + c / 2, c / 2, c / 2, log2_cb_size, 2, idx - 1)?;
                        self.prediction_unit(x0 + c / 2, y0 + c / 2, c / 2, c / 2, log2_cb_size, 3, idx - 1)?;
                    }
                }
            }
            if !pcm_flag {
                let mut rqt_root_cbf = true;
                if self.cu.pred_mode != MODE_INTRA && !(self.cu.part_mode == PART_2NX2N && self.pu.merge_flag) {
                    rqt_root_cbf = self.bin(NO_RESIDUAL_DATA_FLAG) != 0;
                }
                if rqt_root_cbf {
                    self.cu.max_trafo_depth = if self.cu.pred_mode == MODE_INTRA {
                        sps.max_transform_hierarchy_depth_intra + self.cu.intra_split_flag as u32
                    } else {
                        sps.max_transform_hierarchy_depth_inter
                    };
                    self.transform_tree(x0, y0, x0, y0, x0, y0, log2_cb_size, log2_cb_size, 0, 0, [false; 2], [false; 2])?;
                } else if !self.sh.disable_deblocking_filter_flag {
                    self.deblocking_boundary_strengths(x0, y0, log2_cb_size);
                }
            }
        }

        if pps.cu_qp_delta_enabled_flag && !self.tu.is_cu_qp_delta_coded {
            self.set_qpy(x0, y0, log2_cb_size);
        }
        let qp = self.st.qp_y as i8;
        for y in 0..length {
            let o = (y_cb + y) * mcw + x_cb;
            if o + length <= self.t.qp_y_tab.len() {
                self.t.qp_y_tab[o..o + length].fill(qp);
            }
        }
        if ((x0 + cb_size) & qp_block_mask) == 0 && ((y0 + cb_size) & qp_block_mask) == 0 {
            self.st.qpy_pred = self.st.qp_y;
        }
        Self::fill_cb_tab(&mut self.t.tab_ct_depth, mcw, x_cb, y_cb, length, self.ct_depth as u8);
        Ok(())
    }

    fn part_mode(&mut self, log2_cb_size: u32) -> u8 {
        if self.bin(PART_MODE) != 0 {
            return PART_2NX2N;
        }
        if log2_cb_size == self.sps.log2_min_cb_size {
            if self.cu.pred_mode == MODE_INTRA {
                return PART_NXN;
            }
            if self.bin(PART_MODE + 1) != 0 {
                return PART_2NXN;
            }
            if log2_cb_size == 3 {
                return PART_NX2N;
            }
            if self.bin(PART_MODE + 2) != 0 {
                return PART_NX2N;
            }
            return PART_NXN;
        }
        if !self.sps.amp_enabled {
            if self.bin(PART_MODE + 1) != 0 {
                return PART_2NXN;
            }
            return PART_NX2N;
        }
        if self.bin(PART_MODE + 1) != 0 {
            if self.bin(PART_MODE + 3) != 0 {
                return PART_2NXN;
            }
            if self.byp() != 0 {
                return PART_2NXND;
            }
            return PART_2NXNU;
        }
        if self.bin(PART_MODE + 3) != 0 {
            return PART_NX2N;
        }
        if self.byp() != 0 {
            return PART_NRX2N;
        }
        PART_NLX2N
    }

    fn pcm_sample(&mut self, x0: i32, y0: i32, log2_cb_size: u32) -> Result<()> {
        let sps = self.sps;
        let cb = 1usize << log2_cb_size;
        let length = cb * cb * sps.pcm_bit_depth as usize
            + 2 * ((cb >> 1) * (cb >> 1)) * sps.pcm_bit_depth_chroma as usize;
        let pos = self.cc.byte_pos();
        let data = self.cc.data();
        let nbytes = length.div_ceil(8);
        if pos + nbytes > data.len() {
            return invalid("pcm past end");
        }
        self.cc.reinit_at(pos + nbytes);
        if !self.sh.disable_deblocking_filter_flag {
            self.deblocking_boundary_strengths(x0, y0, log2_cb_size);
        }
        let mut r = BitReader::new(&data[pos..pos + nbytes]);
        let bd = sps.bit_depth;
        let put = |plane: &mut crate::frame::Plane, x: usize, y: usize, w: usize, h: usize, pbd: u32, r: &mut BitReader| {
            for yy in 0..h {
                for xx in 0..w {
                    let v = r.u(pbd) << (bd - pbd);
                    let s = plane.stride;
                    plane.data[(y + yy) * s + x + xx] = v as u16;
                }
            }
        };
        put(&mut self.f.planes[0], x0 as usize, y0 as usize, cb, cb, sps.pcm_bit_depth, &mut r);
        put(&mut self.f.planes[1], x0 as usize >> 1, y0 as usize >> 1, cb >> 1, cb >> 1, sps.pcm_bit_depth_chroma, &mut r);
        put(&mut self.f.planes[2], x0 as usize >> 1, y0 as usize >> 1, cb >> 1, cb >> 1, sps.pcm_bit_depth_chroma, &mut r);
        Ok(())
    }

    // ------------------------------------------------------------- intra
    fn luma_intra_pred_mode(&mut self, x0: i32, y0: i32, pu_size: i32, prev_flag: bool) -> u8 {
        let sps = self.sps;
        let lpu = sps.log2_min_pu_size;
        let x_pu = (x0 >> lpu) as usize;
        let y_pu = (y0 >> lpu) as usize;
        let mpw = sps.min_pu_width as usize;
        let mut size_in_pus = (pu_size >> lpu) as usize;
        let x0b = zext(x0, sps.log2_ctb_size);
        let y0b = zext(y0, sps.log2_ctb_size);
        let mut cand_up =
            if self.ctb_up_flag || y0b != 0 { self.t.tab_ipm[(y_pu - 1) * mpw + x_pu] as i32 } else { 1 };
        let cand_left =
            if self.ctb_left_flag || x0b != 0 { self.t.tab_ipm[y_pu * mpw + x_pu - 1] as i32 } else { 1 };
        let y_ctb = (y0 >> sps.log2_ctb_size) << sps.log2_ctb_size;
        if y0 - 1 < y_ctb {
            cand_up = 1;
        }
        let mut cand = [0i32; 3];
        if cand_left == cand_up {
            if cand_left < 2 {
                cand = [0, 1, 26];
            } else {
                cand[0] = cand_left;
                cand[1] = 2 + ((cand_left - 2 - 1 + 32) & 31);
                cand[2] = 2 + ((cand_left - 2 + 1) & 31);
            }
        } else {
            cand[0] = cand_left;
            cand[1] = cand_up;
            cand[2] = if cand[0] != 0 && cand[1] != 0 {
                0
            } else if cand[0] != 1 && cand[1] != 1 {
                1
            } else {
                26
            };
        }
        let mode = if prev_flag {
            cand[self.pu.mpm_idx as usize]
        } else {
            if cand[0] > cand[1] {
                cand.swap(0, 1);
            }
            if cand[0] > cand[2] {
                cand.swap(0, 2);
            }
            if cand[1] > cand[2] {
                cand.swap(1, 2);
            }
            let mut m = self.pu.rem_intra_luma_pred_mode as i32;
            for c in cand {
                if m >= c {
                    m += 1;
                }
            }
            m
        };
        if size_in_pus == 0 {
            size_in_pus = 1;
        }
        for i in 0..size_in_pus {
            let o = (y_pu + i) * mpw + x_pu;
            if o + size_in_pus <= self.t.tab_ipm.len() {
                self.t.tab_ipm[o..o + size_in_pus].fill(mode as u8);
            }
            for j in 0..size_in_pus {
                let o = (y_pu + j) * mpw + x_pu + i;
                if let Some(m) = self.f.tab_mvf.get_mut(o) {
                    m.pred_flag = PF_INTRA;
                }
            }
        }
        mode as u8
    }

    fn intra_prediction_unit(&mut self, x0: i32, y0: i32, log2_cb_size: u32) {
        const INTRA_CHROMA_TABLE: [u8; 4] = [0, 26, 10, 1];
        let split = self.cu.part_mode == PART_NXN;
        let pb_size = (1i32 << log2_cb_size) >> split as u32;
        let side = split as usize + 1;
        let mut prev = [false; 4];
        for i in 0..side {
            for j in 0..side {
                prev[2 * i + j] = self.bin(PREV_INTRA_LUMA_PRED_FLAG) != 0;
            }
        }
        for i in 0..side {
            for j in 0..side {
                if prev[2 * i + j] {
                    let mut v = 0;
                    while v < 2 && self.byp() != 0 {
                        v += 1;
                    }
                    self.pu.mpm_idx = v;
                } else {
                    self.pu.rem_intra_luma_pred_mode = self.cc.bypass_bits(5);
                }
                self.pu.intra_pred_mode[2 * i + j] = self.luma_intra_pred_mode(
                    x0 + pb_size * j as i32,
                    y0 + pb_size * i as i32,
                    pb_size,
                    prev[2 * i + j],
                );
            }
        }
        // 4:2:0
        let chroma_mode = if self.bin(INTRA_CHROMA_PRED_MODE) == 0 {
            4
        } else {
            (self.byp() << 1 | self.byp()) as u8
        };
        self.pu.chroma_mode_c[0] = chroma_mode;
        self.pu.intra_pred_mode_c[0] = if chroma_mode != 4 {
            if self.pu.intra_pred_mode[0] == INTRA_CHROMA_TABLE[chroma_mode as usize] {
                34
            } else {
                INTRA_CHROMA_TABLE[chroma_mode as usize]
            }
        } else {
            self.pu.intra_pred_mode[0]
        };
    }

    fn intra_prediction_unit_default_value(&mut self, x0: i32, y0: i32, log2_cb_size: u32) {
        let sps = self.sps;
        let lpu = sps.log2_min_pu_size;
        let mut size_in_pus = ((1i32 << log2_cb_size) >> lpu) as usize;
        let mpw = sps.min_pu_width as usize;
        let x_pu = (x0 >> lpu) as usize;
        let y_pu = (y0 >> lpu) as usize;
        if size_in_pus == 0 {
            size_in_pus = 1;
        }
        for j in 0..size_in_pus {
            let o = (y_pu + j) * mpw + x_pu;
            if o + size_in_pus <= self.t.tab_ipm.len() {
                self.t.tab_ipm[o..o + size_in_pus].fill(1);
            }
        }
        if self.cu.pred_mode == MODE_INTRA {
            for j in 0..size_in_pus {
                for k in 0..size_in_pus {
                    if let Some(m) = self.f.tab_mvf.get_mut((y_pu + j) * mpw + x_pu + k) {
                        m.pred_flag = PF_INTRA;
                    }
                }
            }
        }
    }

    fn do_intra_pred(&mut self, x0: i32, y0: i32, log2: u32, c_idx: usize) {
        let mode = if c_idx == 0 { self.tu.intra_pred_mode } else { self.tu.intra_pred_mode_c } as u32;
        let (planes, mvf) = (&mut self.f.planes, &self.f.tab_mvf);
        intra_pred(self.sps, self.pps, &mut planes[c_idx], mvf, &self.na, x0, y0, log2, c_idx, mode);
    }

    // ------------------------------------------------------------ transform
    #[allow(clippy::too_many_arguments)]
    fn transform_tree(
        &mut self,
        x0: i32,
        y0: i32,
        x_base: i32,
        y_base: i32,
        cb_x_base: i32,
        cb_y_base: i32,
        log2_cb_size: u32,
        log2_trafo_size: u32,
        trafo_depth: u32,
        blk_idx: usize,
        base_cbf_cb: [bool; 2],
        base_cbf_cr: [bool; 2],
    ) -> Result<()> {
        let sps = self.sps;
        let mut cbf_cb = base_cbf_cb;
        let mut cbf_cr = base_cbf_cr;
        if self.cu.intra_split_flag {
            if trafo_depth == 1 {
                self.tu.intra_pred_mode = self.pu.intra_pred_mode[blk_idx];
                self.tu.intra_pred_mode_c = self.pu.intra_pred_mode_c[0];
                self.tu.chroma_mode_c = self.pu.chroma_mode_c[0];
            }
        } else {
            self.tu.intra_pred_mode = self.pu.intra_pred_mode[0];
            self.tu.intra_pred_mode_c = self.pu.intra_pred_mode_c[0];
            self.tu.chroma_mode_c = self.pu.chroma_mode_c[0];
        }
        let split_transform_flag = if log2_trafo_size <= sps.log2_max_trafo_size
            && log2_trafo_size > sps.log2_min_tb_size
            && trafo_depth < self.cu.max_trafo_depth
            && !(self.cu.intra_split_flag && trafo_depth == 0)
        {
            self.bin(SPLIT_TRANSFORM_FLAG + 5 - log2_trafo_size as usize) != 0
        } else {
            let inter_split = sps.max_transform_hierarchy_depth_inter == 0
                && self.cu.pred_mode == MODE_INTER
                && self.cu.part_mode != PART_2NX2N
                && trafo_depth == 0;
            log2_trafo_size > sps.log2_max_trafo_size || (self.cu.intra_split_flag && trafo_depth == 0) || inter_split
        };
        if log2_trafo_size > 2 {
            if trafo_depth == 0 || cbf_cb[0] {
                cbf_cb[0] = self.bin(CBF_CB_CR + trafo_depth as usize) != 0;
            }
            if trafo_depth == 0 || cbf_cr[0] {
                cbf_cr[0] = self.bin(CBF_CB_CR + trafo_depth as usize) != 0;
            }
        }
        if split_transform_flag {
            let s = 1i32 << (log2_trafo_size - 1);
            let x1 = x0 + s;
            let y1 = y0 + s;
            let l = log2_trafo_size - 1;
            let d = trafo_depth + 1;
            self.transform_tree(x0, y0, x0, y0, cb_x_base, cb_y_base, log2_cb_size, l, d, 0, cbf_cb, cbf_cr)?;
            self.transform_tree(x1, y0, x0, y0, cb_x_base, cb_y_base, log2_cb_size, l, d, 1, cbf_cb, cbf_cr)?;
            self.transform_tree(x0, y1, x0, y0, cb_x_base, cb_y_base, log2_cb_size, l, d, 2, cbf_cb, cbf_cr)?;
            self.transform_tree(x1, y1, x0, y0, cb_x_base, cb_y_base, log2_cb_size, l, d, 3, cbf_cb, cbf_cr)?;
        } else {
            let min_tu = 1i32 << sps.log2_min_tb_size;
            let mtw = sps.min_tb_width as usize;
            let mut cbf_luma = true;
            if self.cu.pred_mode == MODE_INTRA || trafo_depth != 0 || cbf_cb[0] || cbf_cr[0] {
                cbf_luma = self.bin(CBF_LUMA + (trafo_depth == 0) as usize) != 0;
            }
            self.transform_unit(
                x0, y0, x_base, y_base, cb_x_base, cb_y_base, log2_cb_size, log2_trafo_size, blk_idx, cbf_luma, cbf_cb,
                cbf_cr,
            )?;
            if cbf_luma {
                let n = 1i32 << log2_trafo_size;
                let mut i = 0;
                while i < n {
                    let mut j = 0;
                    while j < n {
                        let x_tu = ((x0 + j) >> sps.log2_min_tb_size) as usize;
                        let y_tu = ((y0 + i) >> sps.log2_min_tb_size) as usize;
                        if let Some(c) = self.t.cbf_luma.get_mut(y_tu * mtw + x_tu) {
                            *c = 1;
                        }
                        j += min_tu;
                    }
                    i += min_tu;
                }
            }
            if !self.sh.disable_deblocking_filter_flag {
                self.deblocking_boundary_strengths(x0, y0, log2_trafo_size);
                if self.pps.transquant_bypass_enable_flag && self.cu.cu_transquant_bypass_flag {
                    self.set_deblocking_bypass(x0, y0, log2_trafo_size);
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn transform_unit(
        &mut self,
        x0: i32,
        y0: i32,
        x_base: i32,
        y_base: i32,
        cb_x_base: i32,
        cb_y_base: i32,
        log2_cb_size: u32,
        log2_trafo_size: u32,
        blk_idx: usize,
        cbf_luma: bool,
        cbf_cb: [bool; 2],
        cbf_cr: [bool; 2],
    ) -> Result<()> {
        let sps = self.sps;
        let pps = self.pps;
        let log2_trafo_size_c = log2_trafo_size - 1;
        let intra = self.cu.pred_mode == MODE_INTRA;
        if intra {
            let ts = 1i32 << log2_trafo_size;
            self.set_neighbour_available(x0, y0, ts, ts);
            self.do_intra_pred(x0, y0, log2_trafo_size, 0);
        }
        if cbf_luma || cbf_cb[0] || cbf_cr[0] {
            let mut scan_idx = SCAN_DIAG;
            let mut scan_idx_c = SCAN_DIAG;
            let cbf_chroma = cbf_cb[0] || cbf_cr[0];
            if pps.cu_qp_delta_enabled_flag && !self.tu.is_cu_qp_delta_coded {
                let mut d = self.cu_qp_delta_abs()?;
                if d != 0 && self.byp() == 1 {
                    d = -d;
                }
                self.tu.cu_qp_delta = d;
                self.tu.is_cu_qp_delta_coded = true;
                let off = sps.qp_bd_offset;
                if d < -(26 + off / 2) || d > (25 + off / 2) {
                    return invalid("cu_qp_delta out of range");
                }
                self.set_qpy(cb_x_base, cb_y_base, log2_cb_size);
            }
            if self.sh.cu_chroma_qp_offset_enabled_flag
                && cbf_chroma
                && !self.cu.cu_transquant_bypass_flag
                && !self.tu.is_cu_chroma_qp_offset_coded
            {
                let flag = self.bin(CU_CHROMA_QP_OFFSET_FLAG) != 0;
                if flag {
                    let mut idx = 0usize;
                    if pps.chroma_qp_offset_list_len_minus1 > 0 {
                        let c_max = 5.max(pps.chroma_qp_offset_list_len_minus1 as usize);
                        while idx < c_max && self.bin(CU_CHROMA_QP_OFFSET_IDX) != 0 {
                            idx += 1;
                        }
                    }
                    let idx = idx.min(5);
                    self.st.cu_qp_offset_cb = pps.cb_qp_offset_list[idx];
                    self.st.cu_qp_offset_cr = pps.cr_qp_offset_list[idx];
                } else {
                    self.st.cu_qp_offset_cb = 0;
                    self.st.cu_qp_offset_cr = 0;
                }
                self.tu.is_cu_chroma_qp_offset_coded = true;
            }
            if intra && log2_trafo_size < 4 {
                let m = self.tu.intra_pred_mode;
                if (6..=14).contains(&m) {
                    scan_idx = SCAN_VERT;
                } else if (22..=30).contains(&m) {
                    scan_idx = SCAN_HORIZ;
                }
                let m = self.tu.intra_pred_mode_c;
                if (6..=14).contains(&m) {
                    scan_idx_c = SCAN_VERT;
                } else if (22..=30).contains(&m) {
                    scan_idx_c = SCAN_HORIZ;
                }
            }
            if cbf_luma {
                self.residual_coding(x0, y0, log2_trafo_size, scan_idx, 0);
            }
            if log2_trafo_size > 2 {
                let tsz = 1i32 << (log2_trafo_size_c + 1);
                if intra {
                    self.set_neighbour_available(x0, y0, tsz, tsz);
                    self.do_intra_pred(x0, y0, log2_trafo_size_c, 1);
                }
                if cbf_cb[0] {
                    self.residual_coding(x0, y0, log2_trafo_size_c, scan_idx_c, 1);
                }
                if intra {
                    self.set_neighbour_available(x0, y0, tsz, tsz);
                    self.do_intra_pred(x0, y0, log2_trafo_size_c, 2);
                }
                if cbf_cr[0] {
                    self.residual_coding(x0, y0, log2_trafo_size_c, scan_idx_c, 2);
                }
            } else if blk_idx == 3 {
                let tsz = 1i32 << (log2_trafo_size + 1);
                if intra {
                    self.set_neighbour_available(x_base, y_base, tsz, tsz);
                    self.do_intra_pred(x_base, y_base, log2_trafo_size, 1);
                }
                if cbf_cb[0] {
                    self.residual_coding(x_base, y_base, log2_trafo_size, scan_idx_c, 1);
                }
                if intra {
                    self.set_neighbour_available(x_base, y_base, tsz, tsz);
                    self.do_intra_pred(x_base, y_base, log2_trafo_size, 2);
                }
                if cbf_cr[0] {
                    self.residual_coding(x_base, y_base, log2_trafo_size, scan_idx_c, 2);
                }
            }
        } else if intra {
            if log2_trafo_size > 2 {
                let tsz = 1i32 << (log2_trafo_size_c + 1);
                self.set_neighbour_available(x0, y0, tsz, tsz);
                self.do_intra_pred(x0, y0, log2_trafo_size_c, 1);
                self.do_intra_pred(x0, y0, log2_trafo_size_c, 2);
            } else if blk_idx == 3 {
                let tsz = 1i32 << (log2_trafo_size + 1);
                self.set_neighbour_available(x_base, y_base, tsz, tsz);
                self.do_intra_pred(x_base, y_base, log2_trafo_size, 1);
                self.do_intra_pred(x_base, y_base, log2_trafo_size, 2);
            }
        }
        Ok(())
    }

    fn cu_qp_delta_abs(&mut self) -> Result<i32> {
        let mut prefix = 0;
        let mut inc = 0;
        while prefix < 5 && self.bin(CU_QP_DELTA + inc) != 0 {
            prefix += 1;
            inc = 1;
        }
        let mut suffix = 0i32;
        if prefix >= 5 {
            let mut k = 0;
            while k < 7 && self.byp() != 0 {
                suffix += 1 << k;
                k += 1;
            }
            if k == 7 {
                return invalid("cu_qp_delta suffix");
            }
            while k > 0 {
                k -= 1;
                suffix += (self.byp() as i32) << k;
            }
        }
        Ok(prefix + suffix)
    }

    // ------------------------------------------------------------------ QP
    fn get_qpy_pred(&mut self, x_base: i32, y_base: i32) -> i32 {
        let sps = self.sps;
        let pps = self.pps;
        let ctb_mask = (1i32 << sps.log2_ctb_size) - 1;
        let qg_mask = (1i32 << (sps.log2_ctb_size - pps.diff_cu_qp_delta_depth)) - 1;
        let xqg = x_base - (x_base & qg_mask);
        let yqg = y_base - (y_base & qg_mask);
        let mcw = sps.min_cb_width as i32;
        let x_cb = xqg >> sps.log2_min_cb_size;
        let y_cb = yqg >> sps.log2_min_cb_size;
        let avail_a = (x_base & ctb_mask) != 0 && (xqg & ctb_mask) != 0;
        let avail_b = (y_base & ctb_mask) != 0 && (yqg & ctb_mask) != 0;
        let qpy_pred = if self.st.first_qp_group || (xqg == 0 && yqg == 0) {
            self.st.first_qp_group = !self.tu.is_cu_qp_delta_coded;
            self.sh.slice_qp
        } else {
            self.st.qpy_pred
        };
        let qa = if avail_a { self.t.qp_y_tab[((x_cb - 1) + y_cb * mcw) as usize] as i32 } else { qpy_pred };
        let qb = if avail_b { self.t.qp_y_tab[(x_cb + (y_cb - 1) * mcw) as usize] as i32 } else { qpy_pred };
        (qa + qb + 1) >> 1
    }

    fn set_qpy(&mut self, x_base: i32, y_base: i32, _log2_cb_size: u32) {
        let qp_y = self.get_qpy_pred(x_base, y_base);
        if self.tu.cu_qp_delta != 0 {
            let off = self.sps.qp_bd_offset;
            self.st.qp_y = (qp_y + self.tu.cu_qp_delta + 52 + 2 * off).rem_euclid(52 + off) - off;
        } else {
            self.st.qp_y = qp_y;
        }
    }

    // ------------------------------------------------------------ residual
    fn residual_coding(&mut self, x0: i32, y0: i32, log2_trafo_size: u32, scan_idx: u8, c_idx: usize) {
        static LEVEL_SCALE: [i32; 6] = [40, 45, 51, 57, 64, 72];
        static QP_C: [i32; 14] = [29, 30, 31, 32, 33, 33, 34, 34, 35, 35, 36, 36, 37, 37];
        static DIAG4_INV: [[u8; 4]; 4] = inv4();
        static DIAG2_INV: [[u8; 2]; 2] = [[0, 2], [1, 3]];
        static DIAG8_INV: [[u8; 8]; 8] = inv8();
        static HORIZ8_INV: [[u8; 8]; 8] = horiz8_inv();
        #[rustfmt::skip]
        static CTX_IDX_MAP: [[u8; 80]; 3] = [
            [0, 2, 1, 6, 3, 4, 7, 6, 4, 5, 7, 8, 5, 8, 8, 8,
             1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
             2, 1, 2, 0, 1, 2, 0, 0, 1, 2, 0, 0, 1, 0, 0, 0,
             2, 2, 1, 2, 1, 0, 2, 1, 0, 0, 1, 0, 0, 0, 0, 0,
             2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
            [0, 1, 4, 5, 2, 3, 4, 5, 6, 6, 8, 8, 7, 7, 8, 8,
             1, 1, 1, 0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
             2, 2, 2, 2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0,
             2, 1, 0, 0, 2, 1, 0, 0, 2, 1, 0, 0, 2, 1, 0, 0,
             2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
            [0, 2, 6, 7, 1, 3, 6, 7, 4, 4, 8, 8, 5, 5, 8, 8,
             1, 1, 1, 0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0,
             2, 1, 0, 0, 2, 1, 0, 0, 2, 1, 0, 0, 2, 1, 0, 0,
             2, 2, 2, 2, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0,
             2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2],
        ];

        let sps = self.sps;
        let pps = self.pps;
        let bypass = self.cu.cu_transquant_bypass_flag;
        let intra = self.cu.pred_mode == MODE_INTRA;
        let trafo_size = 1usize << log2_trafo_size;
        let pred_mode_intra = if c_idx == 0 { self.tu.intra_pred_mode } else { self.tu.intra_pred_mode_c };
        let mut transform_skip_flag = false;
        let (mut shift, mut add, mut scale) = (0i32, 0i64, 0i64);
        let mut scale_m: i64 = 16;
        let mut dc_scale: i64 = 16;
        let mut scale_matrix: Option<&[u8; 64]> = None;
        let use_sl;
        if !bypass {
            let qp_y = self.st.qp_y;
            if pps.transform_skip_enabled_flag && log2_trafo_size <= pps.log2_max_transform_skip_block_size {
                transform_skip_flag = self.bin(TRANSFORM_SKIP_FLAG + (c_idx != 0) as usize) != 0;
            }
            let qp = if c_idx == 0 {
                qp_y + sps.qp_bd_offset
            } else {
                let offset = if c_idx == 1 {
                    pps.cb_qp_offset + self.sh.slice_cb_qp_offset + self.st.cu_qp_offset_cb
                } else {
                    pps.cr_qp_offset + self.sh.slice_cr_qp_offset + self.st.cu_qp_offset_cr
                };
                let qp_i = (qp_y + offset).clamp(-sps.qp_bd_offset, 57);
                let q = if qp_i < 30 {
                    qp_i
                } else if qp_i > 43 {
                    qp_i - 6
                } else {
                    QP_C[(qp_i - 30) as usize]
                };
                q + sps.qp_bd_offset
            };
            let qp = qp.clamp(0, 51 + 4 * 6) as usize;
            shift = sps.bit_depth as i32 + log2_trafo_size as i32 - 5;
            add = 1i64 << (shift - 1);
            scale = (LEVEL_SCALE[qp % 6] as i64) << (qp / 6);
            use_sl = sps.scaling_list_enabled && !(transform_skip_flag && log2_trafo_size > 2);
            if use_sl {
                let sl = if pps.scaling_list_data_present_flag { &pps.scaling_list } else { &sps.scaling_list };
                let matrix_id = 3 * (self.cu.pred_mode != MODE_INTRA) as usize + c_idx;
                scale_matrix = Some(&sl.sl[(log2_trafo_size - 2) as usize][matrix_id]);
                if log2_trafo_size >= 4 {
                    dc_scale = sl.sl_dc[(log2_trafo_size - 4) as usize][matrix_id] as i64;
                }
            }
        } else {
            use_sl = false;
            dc_scale = 0;
        }

        let mut explicit_rdpcm_flag = false;
        let mut explicit_rdpcm_dir_flag = false;
        if self.cu.pred_mode == MODE_INTER && sps.explicit_rdpcm_enabled && (transform_skip_flag || bypass) {
            explicit_rdpcm_flag = self.bin(EXPLICIT_RDPCM_FLAG + (c_idx != 0) as usize) != 0;
            if explicit_rdpcm_flag {
                explicit_rdpcm_dir_flag = self.bin(EXPLICIT_RDPCM_DIR_FLAG + (c_idx != 0) as usize) != 0;
            }
        }

        // last_significant_coeff_xy_prefix
        let max = (log2_trafo_size << 1) as i32 - 1;
        let (ctx_offset, ctx_shift) = if c_idx == 0 {
            (3 * (log2_trafo_size as i32 - 2) + ((log2_trafo_size as i32 - 1) >> 2), (log2_trafo_size + 1) >> 2)
        } else {
            (15, log2_trafo_size - 2)
        };
        let mut lx = 0i32;
        while lx < max && self.bin(LAST_X_PREFIX + ((lx >> ctx_shift) + ctx_offset) as usize) != 0 {
            lx += 1;
        }
        let mut ly = 0i32;
        while ly < max && self.bin(LAST_Y_PREFIX + ((ly >> ctx_shift) + ctx_offset) as usize) != 0 {
            ly += 1;
        }
        if lx > 3 {
            let len = (lx >> 1) - 1;
            let suffix = self.cc.bypass_bits(len as u32) as i32;
            lx = (1 << ((lx >> 1) - 1)) * (2 + (lx & 1)) + suffix;
        }
        if ly > 3 {
            let len = (ly >> 1) - 1;
            let suffix = self.cc.bypass_bits(len as u32) as i32;
            ly = (1 << ((ly >> 1) - 1)) * (2 + (ly & 1)) + suffix;
        }
        if scan_idx == SCAN_VERT {
            std::mem::swap(&mut lx, &mut ly);
        }
        let lx = lx.clamp(0, trafo_size as i32 - 1);
        let ly = ly.clamp(0, trafo_size as i32 - 1);
        let x_cg_last_sig = lx >> 2;
        let y_cg_last_sig = ly >> 2;

        // scan tables: (x,y) per index for CGs and in-CG offsets
        let cg_scan: &[(u8, u8)];
        let off_scan: &[(u8, u8)];
        let mut num_coeff: i32;
        static SCAN1: [(u8, u8); 1] = [(0, 0)];
        static VERT_OFF: [(u8, u8); 16] = swap16(HORIZ4);
        static HORIZ2_SWAP: [(u8, u8); 4] = [(0, 0), (0, 1), (1, 0), (1, 1)];
        match scan_idx {
            SCAN_DIAG => {
                off_scan = &DIAG4;
                num_coeff = DIAG4_INV[(ly & 3) as usize][(lx & 3) as usize] as i32;
                match trafo_size {
                    4 => cg_scan = &SCAN1,
                    8 => {
                        num_coeff += (DIAG2_INV[y_cg_last_sig as usize][x_cg_last_sig as usize] as i32) << 4;
                        cg_scan = &DIAG2;
                    }
                    16 => {
                        num_coeff += (DIAG4_INV[y_cg_last_sig as usize][x_cg_last_sig as usize] as i32) << 4;
                        cg_scan = &DIAG4;
                    }
                    _ => {
                        num_coeff += (DIAG8_INV[y_cg_last_sig as usize][x_cg_last_sig as usize] as i32) << 4;
                        cg_scan = &DIAG8;
                    }
                }
            }
            SCAN_HORIZ => {
                cg_scan = &HORIZ2;
                off_scan = &HORIZ4;
                num_coeff = HORIZ8_INV[(ly & 7) as usize][(lx & 7) as usize] as i32;
            }
            _ => {
                cg_scan = &HORIZ2_SWAP;
                off_scan = &VERT_OFF;
                num_coeff = HORIZ8_INV[(lx & 7) as usize][(ly & 7) as usize] as i32;
            }
        }
        num_coeff += 1;
        let num_last_subset = (num_coeff - 1) >> 4;
        let max_xy = lx.max(ly);
        if num_last_subset as usize >= cg_scan.len() {
            return;
        }

        let n2 = trafo_size * trafo_size;
        self.coeffs[..n2].fill(0);
        let mut sig_cg = [[0u8; 8]; 8];
        let mut greater1_ctx = 1i32;
        let persistent = sps.persistent_rice_adaptation_enabled;
        let ts_ctx = sps.transform_skip_context_enabled && (transform_skip_flag || bypass);

        for i in (0..=num_last_subset).rev() {
            let (x_cg, y_cg) = cg_scan[i as usize];
            let (x_cg, y_cg) = (x_cg as usize, y_cg as usize);
            let mut implicit_non_zero_coeff = false;
            let offset = i << 4;
            let mut rice_init = false;
            let mut sig_idx = [0u8; 16];
            let mut nb_sig: usize = 0;
            let last_cg = (1usize << (log2_trafo_size - 2)) - 1;
            if i < num_last_subset && i > 0 {
                let mut ctx_cg = 0;
                if x_cg < last_cg {
                    ctx_cg += sig_cg[x_cg + 1][y_cg] as usize;
                }
                if y_cg < last_cg {
                    ctx_cg += sig_cg[x_cg][y_cg + 1] as usize;
                }
                let inc = ctx_cg.min(1) + if c_idx > 0 { 2 } else { 0 };
                sig_cg[x_cg][y_cg] = self.bin(SIG_CG_FLAG + inc) as u8;
                implicit_non_zero_coeff = true;
            } else {
                sig_cg[x_cg][y_cg] = ((x_cg as i32 == x_cg_last_sig && y_cg as i32 == y_cg_last_sig)
                    || (x_cg == 0 && y_cg == 0)) as u8;
            }
            let last_scan_pos = num_coeff - offset - 1;
            let n_end;
            if i == num_last_subset {
                n_end = last_scan_pos - 1;
                sig_idx[0] = last_scan_pos as u8;
                nb_sig = 1;
            } else {
                n_end = 15;
            }
            let mut prev_sig = 0usize;
            if x_cg < (trafo_size - 1) >> 2 {
                prev_sig = (sig_cg[x_cg + 1][y_cg] != 0) as usize;
            }
            if y_cg < (trafo_size - 1) >> 2 {
                prev_sig += ((sig_cg[x_cg][y_cg + 1] != 0) as usize) << 1;
            }
            if sig_cg[x_cg][y_cg] != 0 && n_end >= 0 {
                let map: &[u8];
                let mut scf_offset: usize = 0;
                if ts_ctx {
                    map = &CTX_IDX_MAP[scan_idx as usize][64..80];
                    scf_offset = if c_idx == 0 { 40 } else { 14 + 27 };
                } else {
                    if c_idx != 0 {
                        scf_offset = 27;
                    }
                    if log2_trafo_size == 2 {
                        map = &CTX_IDX_MAP[scan_idx as usize][0..16];
                    } else {
                        let b = (prev_sig + 1) << 4;
                        map = &CTX_IDX_MAP[scan_idx as usize][b..b + 16];
                        if c_idx == 0 {
                            if x_cg > 0 || y_cg > 0 {
                                scf_offset += 3;
                            }
                            if log2_trafo_size == 3 {
                                scf_offset += if scan_idx == SCAN_DIAG { 9 } else { 15 };
                            } else {
                                scf_offset += 21;
                            }
                        } else if log2_trafo_size == 3 {
                            scf_offset += 9;
                        } else {
                            scf_offset += 12;
                        }
                    }
                }
                let nb0 = nb_sig;
                let mut n = n_end;
                while n > 0 {
                    let sig = self.bin(SIG_COEFF_FLAG + map[n as usize] as usize + scf_offset);
                    sig_idx[nb_sig] = n as u8;
                    nb_sig += sig as usize;
                    n -= 1;
                }
                if nb_sig != nb0 {
                    implicit_non_zero_coeff = false;
                }
                if !implicit_non_zero_coeff {
                    if ts_ctx {
                        scf_offset = if c_idx == 0 { 42 } else { 16 + 27 };
                    } else if i == 0 {
                        scf_offset = if c_idx == 0 { 0 } else { 27 };
                    } else {
                        scf_offset += 2;
                    }
                    sig_idx[nb_sig] = 0;
                    nb_sig += self.bin(SIG_COEFF_FLAG + scf_offset) as usize;
                } else {
                    sig_idx[nb_sig] = 0;
                    nb_sig += 1;
                }
            }

            let n_end = nb_sig;
            if n_end == 0 {
                continue;
            }
            let mut c_rice_param: u32 = 0;
            let mut first_greater1_coeff_idx: i32 = -1;
            let mut gt1 = [0u8; 8];
            let mut sum_abs: i64 = 0;
            let mut gt1_mask = 0u32;
            let mut ctx_set = if i > 0 && c_idx == 0 { 2 } else { 0 };
            let mut sb_type = 0usize;
            if persistent {
                sb_type = if !transform_skip_flag && !bypass {
                    2 * (c_idx == 0) as usize
                } else {
                    2 * (c_idx == 0) as usize + 1
                };
                c_rice_param = self.st.ctx.stat_coeff[sb_type] as u32 / 4;
            }
            if i != num_last_subset && greater1_ctx == 0 {
                ctx_set += 1;
            }
            greater1_ctx = 1;
            let last_nz_pos_in_cg = sig_idx[0] as i32;
            for m in 0..n_end.min(8) {
                let mut inc = ((ctx_set << 2) + greater1_ctx) as usize;
                if c_idx > 0 {
                    inc += 16;
                }
                let flag = self.bin(GT1_FLAG + inc);
                gt1[m] = flag as u8;
                gt1_mask |= flag << m;
                greater1_ctx = if flag != 0 {
                    0
                } else if greater1_ctx > 0 && greater1_ctx < 3 {
                    greater1_ctx + 1
                } else {
                    greater1_ctx
                };
            }
            if gt1_mask != 0 {
                first_greater1_coeff_idx = gt1_mask.trailing_zeros() as i32;
            }
            let first_nz_pos_in_cg = sig_idx[n_end - 1] as i32;
            let sign_hidden = if bypass
                || (intra
                    && sps.implicit_rdpcm_enabled
                    && transform_skip_flag
                    && (pred_mode_intra == 10 || pred_mode_intra == 26))
                || explicit_rdpcm_flag
            {
                false
            } else {
                last_nz_pos_in_cg - first_nz_pos_in_cg >= 4
            };
            if first_greater1_coeff_idx != -1 {
                let mut inc = ctx_set as usize;
                if c_idx > 0 {
                    inc += 4;
                }
                gt1[first_greater1_coeff_idx as usize] += self.bin(GT2_FLAG + inc) as u8;
            }
            let hide = pps.sign_data_hiding_flag && sign_hidden;
            let nsign = if hide { nb_sig - 1 } else { nb_sig };
            let mut coeff_sign_flag: u32 = (self.cc.bypass_bits(nsign as u32) << (16 - nsign)) & 0xffff;

            for m in 0..n_end {
                let n = sig_idx[m] as usize;
                let (ox, oy) = off_scan[n];
                let x_c = (x_cg << 2) + ox as usize;
                let y_c = (y_cg << 2) + oy as usize;
                let mut level: i64;
                if m < 8 {
                    level = 1 + gt1[m] as i64;
                    if level == if m as i32 == first_greater1_coeff_idx { 3 } else { 2 } {
                        let rem = self.coeff_abs_level_remaining(c_rice_param);
                        level += rem as i64;
                        if level > (3i64 << c_rice_param) {
                            c_rice_param = (c_rice_param + 1).min(if persistent { 16 + 6 } else { 4 });
                        }
                        if persistent && !rice_init {
                            let c_rice_p_init = self.st.ctx.stat_coeff[sb_type] as u32 / 4;
                            if rem as i64 >= (3i64 << c_rice_p_init) {
                                self.st.ctx.stat_coeff[sb_type] += 1;
                            } else if 2 * (rem as i64) < (1i64 << c_rice_p_init) && self.st.ctx.stat_coeff[sb_type] > 0 {
                                self.st.ctx.stat_coeff[sb_type] -= 1;
                            }
                            rice_init = true;
                        }
                    }
                } else {
                    let rem = self.coeff_abs_level_remaining(c_rice_param);
                    level = 1 + rem as i64;
                    if level > (3i64 << c_rice_param) {
                        c_rice_param = (c_rice_param + 1).min(if persistent { 16 + 6 } else { 4 });
                    }
                    if persistent && !rice_init {
                        let c_rice_p_init = self.st.ctx.stat_coeff[sb_type] as u32 / 4;
                        if rem as i64 >= (3i64 << c_rice_p_init) {
                            self.st.ctx.stat_coeff[sb_type] += 1;
                        } else if 2 * (rem as i64) < (1i64 << c_rice_p_init) && self.st.ctx.stat_coeff[sb_type] > 0 {
                            self.st.ctx.stat_coeff[sb_type] -= 1;
                        }
                        rice_init = true;
                    }
                }
                if hide {
                    sum_abs += level;
                    if n as i32 == first_nz_pos_in_cg && (sum_abs & 1) != 0 {
                        level = -level;
                    }
                }
                if coeff_sign_flag >> 15 != 0 {
                    level = -level;
                }
                coeff_sign_flag = (coeff_sign_flag << 1) & 0xffff;
                if !bypass {
                    if use_sl {
                        let sm = scale_matrix.unwrap();
                        if y_c != 0 || x_c != 0 || log2_trafo_size < 4 {
                            let pos = match log2_trafo_size {
                                3 => (y_c << 3) + x_c,
                                4 => ((y_c >> 1) << 3) + (x_c >> 1),
                                5 => ((y_c >> 2) << 3) + (x_c >> 2),
                                _ => (y_c << 2) + x_c,
                            };
                            scale_m = sm[pos] as i64;
                        } else {
                            scale_m = dc_scale;
                        }
                    }
                    level = (level.wrapping_mul(scale).wrapping_mul(scale_m) + add) >> shift;
                    level = level.clamp(-32768, 32767);
                }
                self.coeffs[y_c * trafo_size + x_c] = level as i16;
            }
        }

        let bd = sps.bit_depth;
        let coeffs = &mut self.coeffs[..n2];
        if bypass {
            if explicit_rdpcm_flag || (sps.implicit_rdpcm_enabled && (pred_mode_intra == 10 || pred_mode_intra == 26)) {
                let mode = if sps.implicit_rdpcm_enabled { pred_mode_intra == 26 } else { explicit_rdpcm_dir_flag };
                transform::transform_rdpcm(coeffs, log2_trafo_size, mode);
            }
        } else if transform_skip_flag {
            let rot = sps.transform_skip_rotation_enabled && log2_trafo_size == 2 && intra;
            if rot {
                for k in 0..8 {
                    coeffs.swap(k, 16 - k - 1);
                }
            }
            transform::dequant(coeffs, log2_trafo_size, bd);
            if explicit_rdpcm_flag
                || (sps.implicit_rdpcm_enabled && intra && (pred_mode_intra == 10 || pred_mode_intra == 26))
            {
                let mode = if explicit_rdpcm_flag { explicit_rdpcm_dir_flag } else { pred_mode_intra == 26 };
                transform::transform_rdpcm(coeffs, log2_trafo_size, mode);
            }
        } else if intra && c_idx == 0 && log2_trafo_size == 2 {
            transform::transform_4x4_luma(coeffs, bd);
        } else if max_xy == 0 {
            transform::idct_dc(coeffs, log2_trafo_size, bd);
        } else {
            transform::idct(coeffs, log2_trafo_size, bd);
        }
        let hs = sps.hshift[c_idx];
        let vs = sps.vshift[c_idx];
        let plane = &mut self.f.planes[c_idx];
        let off = (y0 as usize >> vs) * plane.stride + (x0 as usize >> hs);
        let stride = plane.stride;
        transform::add_residual(&mut plane.data, off, stride, coeffs, trafo_size, (1 << bd) - 1);
    }

    fn coeff_abs_level_remaining(&mut self, rc_rice_param: u32) -> u32 {
        let mut prefix = 0u32;
        while prefix < 31 && self.byp() != 0 {
            prefix += 1;
        }
        if prefix < 3 {
            let suffix = self.cc.bypass_bits(rc_rice_param);
            (prefix << rc_rice_param) + suffix
        } else {
            let prefix_minus3 = prefix - 3;
            if prefix == 31 || prefix_minus3 + rc_rice_param > 16 + 6 {
                return 0;
            }
            let k = prefix_minus3 + rc_rice_param;
            let suffix = self.cc.bypass_bits(k);
            ((((1u32 << prefix_minus3) + 3 - 1) << rc_rice_param).wrapping_add(suffix)) as u32
        }
    }

    // ------------------------------------------------------- deblocking BS
    fn ref_list_at(&self, x: i32, y: i32) -> &RplInfo2 {
        let sps = self.sps;
        let ctb = ((y >> sps.log2_ctb_size) as u32 * sps.ctb_width + (x >> sps.log2_ctb_size) as u32) as usize;
        let si = self.f.rpl_tab.get(ctb).copied().unwrap_or(0) as usize;
        self.f.slice_rpl.get(si).unwrap_or(&self.f.slice_rpl[0])
    }

    pub fn deblocking_boundary_strengths(&mut self, x0: i32, y0: i32, log2_trafo_size: u32) {
        let sps = self.sps;
        let pps = self.pps;
        let lpu = sps.log2_min_pu_size;
        let ltu = sps.log2_min_tb_size;
        let mpw = sps.min_pu_width as usize;
        let mtw = sps.min_tb_width as usize;
        let bsw = self.t.bs_width;
        let ctb_size = 1i32 << sps.log2_ctb_size;
        let tab = &self.f.tab_mvf;
        let mvf = |x: i32, y: i32| -> MvField { tab.get((y >> lpu) as usize * mpw + (x >> lpu) as usize).copied().unwrap_or_default() };
        let cbf = |t: &PicTables, x: i32, y: i32| -> u8 {
            t.cbf_luma.get((y >> ltu) as usize * mtw + (x >> ltu) as usize).copied().unwrap_or(0)
        };
        let is_intra = mvf(x0, y0).pred_flag == PF_INTRA;
        let n = 1i32 << log2_trafo_size;
        let cur_rpl = self.rpl;

        let mut boundary_upper = y0 > 0 && (y0 & 7) == 0;
        if boundary_upper
            && ((!self.sh.slice_loop_filter_across_slices_enabled_flag
                && self.boundary_flags & BOUNDARY_UPPER_SLICE != 0
                && y0 % ctb_size == 0)
                || (!pps.loop_filter_across_tiles_enabled_flag
                    && self.boundary_flags & BOUNDARY_UPPER_TILE != 0
                    && y0 % ctb_size == 0))
        {
            boundary_upper = false;
        }
        if boundary_upper {
            let rpl_top = if self.boundary_flags & BOUNDARY_UPPER_SLICE != 0 { *self.ref_list_at(x0, y0 - 1) } else { cur_rpl };
            let mut i = 0;
            while i < n {
                let top = mvf(x0 + i, y0 - 1);
                let curr = mvf(x0 + i, y0);
                let bs = if curr.pred_flag == PF_INTRA || top.pred_flag == PF_INTRA {
                    2
                } else if cbf(self.t, x0 + i, y0) != 0 || cbf(self.t, x0 + i, y0 - 1) != 0 {
                    1
                } else {
                    boundary_strength(&cur_rpl, &curr, &top, &rpl_top)
                };
                if let Some(b) = self.t.horizontal_bs.get_mut(((x0 + i) as usize + y0 as usize * bsw) >> 2) {
                    *b = bs;
                }
                i += 4;
            }
        }

        let mut boundary_left = x0 > 0 && (x0 & 7) == 0;
        if boundary_left
            && ((!self.sh.slice_loop_filter_across_slices_enabled_flag
                && self.boundary_flags & BOUNDARY_LEFT_SLICE != 0
                && x0 % ctb_size == 0)
                || (!pps.loop_filter_across_tiles_enabled_flag
                    && self.boundary_flags & BOUNDARY_LEFT_TILE != 0
                    && x0 % ctb_size == 0))
        {
            boundary_left = false;
        }
        if boundary_left {
            let rpl_left = if self.boundary_flags & BOUNDARY_LEFT_SLICE != 0 { *self.ref_list_at(x0 - 1, y0) } else { cur_rpl };
            let mut i = 0;
            while i < n {
                let left = mvf(x0 - 1, y0 + i);
                let curr = mvf(x0, y0 + i);
                let bs = if curr.pred_flag == PF_INTRA || left.pred_flag == PF_INTRA {
                    2
                } else if cbf(self.t, x0, y0 + i) != 0 || cbf(self.t, x0 - 1, y0 + i) != 0 {
                    1
                } else {
                    boundary_strength(&cur_rpl, &curr, &left, &rpl_left)
                };
                if let Some(b) = self.t.vertical_bs.get_mut((x0 as usize + (y0 + i) as usize * bsw) >> 2) {
                    *b = bs;
                }
                i += 4;
            }
        }

        if log2_trafo_size > lpu && !is_intra {
            let mut j = 8;
            while j < n {
                let mut i = 0;
                while i < n {
                    let top = mvf(x0 + i, y0 + j - 1);
                    let curr = mvf(x0 + i, y0 + j);
                    let bs = boundary_strength(&cur_rpl, &curr, &top, &cur_rpl);
                    if let Some(b) = self.t.horizontal_bs.get_mut(((x0 + i) as usize + (y0 + j) as usize * bsw) >> 2) {
                        *b = bs;
                    }
                    i += 4;
                }
                j += 8;
            }
            let mut j = 0;
            while j < n {
                let mut i = 8;
                while i < n {
                    let left = mvf(x0 + i - 1, y0 + j);
                    let curr = mvf(x0 + i, y0 + j);
                    let bs = boundary_strength(&cur_rpl, &curr, &left, &cur_rpl);
                    if let Some(b) = self.t.vertical_bs.get_mut(((x0 + i) as usize + (y0 + j) as usize * bsw) >> 2) {
                        *b = bs;
                    }
                    i += 8;
                }
                j += 4;
            }
        }
    }
}

type RplInfo2 = [RplInfo; 2];

#[inline]
fn rpoc(r: &RplInfo, idx: i8) -> i32 {
    if idx < 0 {
        i32::MIN
    } else {
        r.poc[(idx as usize) & 15]
    }
}

#[inline]
fn far(a: Mv, b: Mv) -> bool {
    (a.x as i32 - b.x as i32).abs() >= 4 || (a.y as i32 - b.y as i32).abs() >= 4
}

/// filter.c boundary_strength: `rpl` belongs to `curr`, `nrpl` to `neigh`.
pub fn boundary_strength(rpl: &RplInfo2, curr: &MvField, neigh: &MvField, nrpl: &RplInfo2) -> u8 {
    if curr.pred_flag == PF_BI && neigh.pred_flag == PF_BI {
        let c0 = rpoc(&rpl[0], curr.ref_idx[0]);
        let c1 = rpoc(&rpl[1], curr.ref_idx[1]);
        let n0 = rpoc(&nrpl[0], neigh.ref_idx[0]);
        let n1 = rpoc(&nrpl[1], neigh.ref_idx[1]);
        if c0 == n0 && c0 == c1 && n0 == n1 {
            if (far(neigh.mv[0], curr.mv[0]) || far(neigh.mv[1], curr.mv[1]))
                && (far(neigh.mv[1], curr.mv[0]) || far(neigh.mv[0], curr.mv[1]))
            {
                1
            } else {
                0
            }
        } else if n0 == c0 && n1 == c1 {
            (far(neigh.mv[0], curr.mv[0]) || far(neigh.mv[1], curr.mv[1])) as u8
        } else if n1 == c0 && n0 == c1 {
            (far(neigh.mv[1], curr.mv[0]) || far(neigh.mv[0], curr.mv[1])) as u8
        } else {
            1
        }
    } else if curr.pred_flag != PF_BI && neigh.pred_flag != PF_BI {
        let (a, ref_a) = if curr.pred_flag & 1 != 0 {
            (curr.mv[0], rpoc(&rpl[0], curr.ref_idx[0]))
        } else {
            (curr.mv[1], rpoc(&rpl[1], curr.ref_idx[1]))
        };
        let (b, ref_b) = if neigh.pred_flag & 1 != 0 {
            (neigh.mv[0], rpoc(&nrpl[0], neigh.ref_idx[0]))
        } else {
            (neigh.mv[1], rpoc(&nrpl[1], neigh.ref_idx[1]))
        };
        if ref_a == ref_b {
            far(a, b) as u8
        } else {
            1
        }
    } else {
        1
    }
}

const fn inv4() -> [[u8; 4]; 4] {
    let mut r = [[0u8; 4]; 4];
    let mut i = 0;
    while i < 16 {
        let (x, y) = DIAG4[i];
        r[y as usize][x as usize] = i as u8;
        i += 1;
    }
    r
}
const fn inv8() -> [[u8; 8]; 8] {
    let mut r = [[0u8; 8]; 8];
    let mut i = 0;
    while i < 64 {
        let (x, y) = DIAG8[i];
        r[y as usize][x as usize] = i as u8;
        i += 1;
    }
    r
}
/// horiz_scan8x8_inv[y][x]: position in the horizontal 8x8 scan made of
/// 4x4 sub-blocks scanned horizontally (FFmpeg cabac.c table).
const fn horiz8_inv() -> [[u8; 8]; 8] {
    let mut r = [[0u8; 8]; 8];
    let mut y = 0;
    while y < 8 {
        let mut x = 0;
        while x < 8 {
            let cg = (y / 4) * 2 + (x / 4);
            r[y][x] = (cg * 16 + (y % 4) * 4 + (x % 4)) as u8;
            x += 1;
        }
        y += 1;
    }
    r
}
const fn swap16(a: [(u8, u8); 16]) -> [(u8, u8); 16] {
    let mut r = [(0u8, 0u8); 16];
    let mut i = 0;
    while i < 16 {
        r[i] = (a[i].1, a[i].0);
        i += 1;
    }
    r
}
