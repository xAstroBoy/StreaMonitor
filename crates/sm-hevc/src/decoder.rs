// Decoder front end: NAL dispatch, parameter set storage, picture start /
// end, reference picture sets, DPB management, bumping and output order.
// Origin: port of FFmpeg libavcodec/hevc/hevcdec.c (decode_nal_units,
// decode_nal_unit, decode_slice, decode_slice_data, hevc_frame_start),
// libavcodec/hevc/refs.c and libavcodec/hevc/parse.c (hvcC), LGPL-2.1-or-later.

use std::sync::Arc;

use crate::bits::{annexb_nals, length_prefixed_nals, unescape, BitReader};
use crate::ctu::{LocalState, PicTables, SliceDec};
use crate::error::{invalid, Error, Result};
use crate::filter;
use crate::frame::{FrameData, FrameRef, RplInfo};
use crate::ps::{parse_pps, parse_sps, ColourInfo, Pps, Sps};
use crate::slice::{frame_nb_refs, parse_slice_header, HeaderCtx, SliceHeader, SLICE_B, SLICE_I};
use crate::tables::*;

const FLAG_OUTPUT: u8 = 1;
const FLAG_SHORT_REF: u8 = 2;
const FLAG_LONG_REF: u8 = 4;
const FLAG_UNAVAILABLE: u8 = 8;
const FLAG_CORRUPT: u8 = 16;
const DPB_SLOTS: usize = 32;

const ST_CURR_BEF: usize = 0;
const ST_CURR_AFT: usize = 1;
const ST_FOLL: usize = 2;
const LT_CURR: usize = 3;
const LT_FOLL: usize = 4;

/// A decoded, cropped output picture. Samples are u16 for every bit depth.
#[derive(Clone)]
pub struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    pub bit_depth: u32,
    pub y: Vec<u16>,
    pub u: Vec<u16>,
    pub v: Vec<u16>,
    pub poc: i32,
    pub keyframe: bool,
    /// Tag of the access unit that carried this picture.
    pub tag: Option<u64>,
    pub colour: ColourInfo,
    /// Some CTBs were concealed or references were missing.
    pub corrupt: bool,
}

impl DecodedFrame {
    pub fn chroma_width(&self) -> usize {
        self.width.div_ceil(2)
    }
    pub fn chroma_height(&self) -> usize {
        self.height.div_ceil(2)
    }
}

struct DpbEntry {
    id: u64,
    poc: i32,
    flags: u8,
    data: Option<FrameRef>,
    sps: Arc<Sps>,
    tag: Option<u64>,
    keyframe: bool,
    corrupt: bool,
}

#[derive(Default, Clone)]
struct RefList {
    poc: Vec<i32>,
    frames: Vec<FrameRef>,
}

struct CurPic {
    id: u64,
    data: FrameData,
    pps: Arc<Pps>,
    first_nal_type: u8,
    slice_idx: usize,
    cur_rpl: [RplInfo; 2],
    refs: [Vec<Option<FrameRef>>; 2],
    collocated: Option<FrameRef>,
}

enum Pending {
    Ready(DecodedFrame),
    Current(u64),
}

/// Decoder statistics.
#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub frames_decoded: u64,
    pub frames_output: u64,
    /// NAL units or slices that failed to decode.
    pub errors: u64,
    /// Pictures that were output with concealed regions.
    pub concealed: u64,
}

pub struct Decoder {
    sps_list: Vec<Option<Arc<Sps>>>,
    pps_list: Vec<Option<Arc<Pps>>>,
    active_sps: Option<Arc<Sps>>,
    tables: Option<PicTables>,
    st: LocalState,
    sh: SliceHeader,
    slice_initialized: bool,
    dpb: Vec<DpbEntry>,
    cur: Option<CurPic>,
    rps: [RefList; 5],
    poc_tid0: i32,
    eos: bool,
    last_eos: bool,
    no_rasl_output_flag: bool,
    skipping_frame: bool,
    nal_length_size: usize,
    next_id: u64,
    pending: Vec<Pending>,
    cur_tag: Option<u64>,
    last_output: Option<FrameRef>,
    /// Every decoded picture; one nobody else references any more is reused
    /// for the next picture instead of allocating (and faulting in) a new one.
    pool: Vec<FrameRef>,
    /// Unfiltered plane copy used by SAO.
    sao_buf: Vec<u16>,
    /// Worker threads for the in-loop filters of large pictures
    /// (0 = one per CPU core, at most 8; 1 = filter on the calling thread).
    pub threads: usize,
    auto_threads: usize,
    /// Output pictures that reference missing or corrupt pictures instead of
    /// dropping them (FFmpeg AV_CODEC_FLAG_OUTPUT_CORRUPT).
    pub output_corrupt: bool,
    pub stats: Stats,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

#[inline]
fn nal_header(nal: &[u8]) -> Option<(u8, u8, i32)> {
    if nal.len() < 2 {
        return None;
    }
    let t = (nal[0] >> 1) & 0x3f;
    let layer = ((nal[0] & 1) << 5) | (nal[1] >> 3);
    let tid = (nal[1] & 7) as i32 - 1;
    if tid < 0 {
        return None;
    }
    Some((t, layer, tid))
}

impl Decoder {
    pub fn new() -> Self {
        Decoder {
            sps_list: vec![None; MAX_SPS],
            pps_list: vec![None; MAX_PPS],
            active_sps: None,
            tables: None,
            st: LocalState::default(),
            sh: SliceHeader::default(),
            slice_initialized: false,
            dpb: Vec::new(),
            cur: None,
            rps: Default::default(),
            poc_tid0: 0,
            eos: true,
            last_eos: false,
            no_rasl_output_flag: false,
            skipping_frame: false,
            nal_length_size: 0,
            next_id: 1,
            pending: Vec::new(),
            cur_tag: None,
            last_output: None,
            pool: Vec::new(),
            sao_buf: Vec::new(),
            threads: 0,
            auto_threads: std::thread::available_parallelism().map_or(1, |n| n.get()).min(8),
            output_corrupt: false,
            stats: Stats::default(),
        }
    }

    /// Configure from codec private data: an hvcC record (switching the
    /// decoder to length-prefixed NAL units) or Annex B parameter sets.
    pub fn set_extradata(&mut self, buf: &[u8]) -> Result<()> {
        if buf.len() > 3 && (buf[0] != 0 || buf[1] != 0 || buf[2] > 1) {
            if buf.len() < 23 {
                return invalid("hvcC too short");
            }
            let nal_len_size = (buf[21] & 3) as usize + 1;
            let num_arrays = buf[22] as usize;
            let mut p = 23usize;
            for _ in 0..num_arrays {
                if p + 3 > buf.len() {
                    return invalid("hvcC truncated");
                }
                let cnt = u16::from_be_bytes([buf[p + 1], buf[p + 2]]) as usize;
                p += 3;
                for _ in 0..cnt {
                    if p + 2 > buf.len() {
                        return invalid("hvcC truncated");
                    }
                    let len = u16::from_be_bytes([buf[p], buf[p + 1]]) as usize;
                    p += 2;
                    if p + len > buf.len() {
                        return invalid("hvcC truncated");
                    }
                    let nal = buf[p..p + len].to_vec();
                    p += len;
                    let _ = self.decode_nal(&nal);
                }
            }
            self.nal_length_size = nal_len_size;
        } else {
            for nal in annexb_nals(buf) {
                let _ = self.decode_nal(nal);
            }
        }
        Ok(())
    }

    /// Decode one access unit (Annex B, or length-prefixed after an hvcC was
    /// given). Returns the pictures that became ready for output, in
    /// display order.
    ///
    /// Corrupt input never propagates a panic: should an internal invariant
    /// fail anyway, the decoder state is reset, the error is counted and
    /// decoding resumes at the next IRAP picture.
    pub fn decode(&mut self, data: &[u8], tag: Option<u64>) -> Vec<DecodedFrame> {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.decode_inner(data, tag))) {
            Ok(v) => v,
            Err(_) => {
                self.stats.errors += 1;
                self.reset();
                Vec::new()
            }
        }
    }

    fn decode_inner(&mut self, data: &[u8], tag: Option<u64>) -> Vec<DecodedFrame> {
        let nals: Vec<&[u8]> = if self.nal_length_size > 0 {
            length_prefixed_nals(data, self.nal_length_size)
        } else {
            annexb_nals(data)
        };
        self.last_eos = self.eos;
        self.eos = false;
        self.slice_initialized = false;
        self.cur_tag = tag;
        let mut eos_at_start = true;
        for n in &nals {
            match nal_header(n) {
                Some((t, _, _)) if t == NAL_EOS || t == NAL_EOB => {
                    if eos_at_start {
                        self.last_eos = true;
                    } else {
                        self.eos = true;
                    }
                }
                _ => eos_at_start = false,
            }
        }
        for n in nals {
            if let Err(e) = self.decode_nal(n) {
                if matches!(e, Error::Invalid(_) | Error::Unsupported(_)) {
                    self.stats.errors += 1;
                }
            }
        }
        self.end_picture();
        self.take_output()
    }

    /// Output every remaining picture (end of stream).
    pub fn flush(&mut self) -> Vec<DecodedFrame> {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.end_picture();
            self.output_frames(0, 0, false);
            self.eos = true;
            self.take_output()
        }));
        r.unwrap_or_else(|_| {
            self.stats.errors += 1;
            self.reset();
            Vec::new()
        })
    }

    /// Drop all state except parameter sets (seek).
    pub fn reset(&mut self) {
        self.cur = None;
        self.dpb.clear();
        self.pending.clear();
        self.eos = true;
        self.skipping_frame = false;
        self.slice_initialized = false;
    }

    fn take_output(&mut self) -> Vec<DecodedFrame> {
        let mut out = Vec::new();
        let mut keep = Vec::new();
        for p in self.pending.drain(..) {
            match p {
                Pending::Ready(f) => out.push(f),
                Pending::Current(id) => {
                    if let Some(e) = self.dpb.iter().find(|e| e.id == id && e.data.is_some()) {
                        out.push(Self::make_output(e));
                    } else if self.cur.as_ref().map(|c| c.id == id).unwrap_or(false) {
                        keep.push(Pending::Current(id));
                    }
                }
            }
        }
        self.pending = keep;
        self.stats.frames_output += out.len() as u64;
        out
    }

    fn make_output(e: &DpbEntry) -> DecodedFrame {
        let f = e.data.as_ref().unwrap();
        let sps = &e.sps;
        let w = &sps.output_window;
        let left = w.left as usize;
        let top = w.top as usize;
        let width = sps.width as usize - left - w.right as usize;
        let height = sps.height as usize - top - w.bottom as usize;
        let crop = |p: &crate::frame::Plane, x0: usize, y0: usize, cw: usize, ch: usize| {
            let mut v = Vec::with_capacity(cw * ch);
            for y in 0..ch {
                let o = (y0 + y) * p.stride + x0;
                v.extend_from_slice(&p.data[o..o + cw]);
            }
            v
        };
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        DecodedFrame {
            width,
            height,
            bit_depth: f.bit_depth,
            y: crop(&f.planes[0], left, top, width, height),
            u: crop(&f.planes[1], left / 2, top / 2, cw, ch),
            v: crop(&f.planes[2], left / 2, top / 2, cw, ch),
            poc: e.poc,
            keyframe: e.keyframe,
            tag: e.tag,
            colour: sps.colour.clone(),
            corrupt: e.corrupt,
        }
    }

    // ------------------------------------------------------------- NALs
    fn decode_nal(&mut self, nal: &[u8]) -> Result<()> {
        let Some((t, layer, tid)) = nal_header(nal) else {
            return Ok(());
        };
        if layer > 0 {
            return Ok(());
        }
        match t {
            NAL_SPS => {
                let rbsp = unescape(nal);
                let (id, sps) = parse_sps(&rbsp)?;
                let id = id as usize;
                if let Some(old) = &self.sps_list[id] {
                    if old.raw == sps.raw {
                        return Ok(());
                    }
                    // remove_sps: drop the PPSs that use it
                    for p in self.pps_list.iter_mut() {
                        if p.as_ref().map(|p| p.sps_id as usize == id).unwrap_or(false) {
                            *p = None;
                        }
                    }
                }
                self.sps_list[id] = Some(Arc::new(sps));
            }
            NAL_PPS => {
                let rbsp = unescape(nal);
                let (id, pps) = parse_pps(&rbsp, &self.sps_list)?;
                self.pps_list[id as usize] = Some(Arc::new(pps));
            }
            NAL_TRAIL_N..=NAL_RASL_R | NAL_BLA_W_LP..=NAL_CRA_NUT => {
                return self.decode_slice(nal, t, tid);
            }
            NAL_AUD | NAL_EOS | NAL_EOB => {}
            _ => {}
        }
        Ok(())
    }

    fn is_prev_tid0_pic(t: u8, tid: i32) -> bool {
        tid == 0
            && !matches!(
                t,
                NAL_TRAIL_N | NAL_TSA_N | NAL_STSA_N | NAL_RADL_N | NAL_RADL_R | NAL_RASL_N | NAL_RASL_R
            )
    }

    fn decode_slice(&mut self, nal: &[u8], t: u8, tid: i32) -> Result<()> {
        // the first slice of this picture was skipped: drop the rest unparsed
        if self.skipping_frame && nal.len() > 2 && nal[2] & 0x80 == 0 {
            return Ok(());
        }
        let rbsp = unescape(nal);
        let mut r = BitReader::new(&rbsp);
        r.skip(16);
        let cur_pps = self.cur.as_ref().map(|c| c.pps.clone());
        let res = {
            let cx = HeaderCtx {
                nal_unit_type: t,
                pps_list: &self.pps_list,
                cur_pps: cur_pps.as_ref(),
                poc_tid0: self.poc_tid0,
                last_eos: self.last_eos,
                slice_initialized: self.slice_initialized,
            };
            parse_slice_header(&mut self.sh, &cx, &mut r)
        };
        self.slice_initialized = false;
        res?;
        let is_rasl = t == NAL_RASL_N || t == NAL_RASL_R;
        if is_rasl && self.no_rasl_output_flag {
            if self.sh.first_slice_in_pic_flag {
                self.end_picture();
                self.skipping_frame = true;
                if Self::is_prev_tid0_pic(t, tid) {
                    self.poc_tid0 = self.sh.poc;
                }
            }
            return Ok(());
        }
        if self.sh.first_slice_in_pic_flag {
            self.skipping_frame = false;
            self.end_picture();
            self.frame_start(t, tid)?;
        } else if self.cur.is_none() {
            return invalid("slice without picture start");
        }
        let cur = self.cur.as_ref().unwrap();
        if t != cur.first_nal_type {
            return invalid("non-matching NAL types in picture");
        }
        self.decode_slice_data(&rbsp)
    }

    fn decode_slice_data(&mut self, rbsp: &[u8]) -> Result<()> {
        {
            let cur = self.cur.as_mut().unwrap();
            if !self.sh.first_slice_in_pic_flag {
                cur.slice_idx += !self.sh.dependent_slice_segment_flag as usize;
            }
        }
        if !self.sh.dependent_slice_segment_flag && self.sh.slice_type != SLICE_I {
            self.slice_rpl()?;
        }
        self.slice_initialized = true;
        let pps = self.cur.as_ref().unwrap().pps.clone();
        let sps = pps.sps.clone();
        let tables = self.tables.as_mut().unwrap();
        if self.sh.dependent_slice_segment_flag {
            let ts = pps.ctb_addr_rs_to_ts[self.sh.slice_ctb_addr_rs as usize] as usize;
            if ts == 0 {
                return invalid("dependent slice at picture start");
            }
            let prev_rs = pps.ctb_addr_ts_to_rs[ts - 1] as usize;
            if tables.tab_slice_address[prev_rs] != self.sh.slice_addr as i32 {
                return invalid("previous slice segment missing");
            }
        }
        self.st.first_qp_group = !self.sh.dependent_slice_segment_flag;
        if !self.sh.dependent_slice_segment_flag {
            self.st.qpy_pred = self.sh.slice_qp;
        }
        if !pps.cu_qp_delta_enabled_flag {
            self.st.qp_y = self.sh.slice_qp;
        }
        self.st.cu_qp_offset_cb = 0;
        self.st.cu_qp_offset_cr = 0;
        if self.sh.data_offset > rbsp.len() {
            return invalid("slice data offset");
        }
        let cur = self.cur.as_mut().unwrap();
        let mut sd = SliceDec {
            sps: &sps,
            pps: &pps,
            sh: &self.sh,
            t: tables,
            f: &mut cur.data,
            st: &mut self.st,
            cc: crate::cabac::Cabac::new(&rbsp[self.sh.data_offset..]),
            opened: false,
            refs: &cur.refs,
            rpl: cur.cur_rpl,
            collocated: cur.collocated.as_ref(),
            ctb_left_flag: false,
            ctb_up_flag: false,
            ctb_up_right_flag: false,
            ctb_up_left_flag: false,
            boundary_flags: 0,
            na: Default::default(),
            cu: Default::default(),
            pu: Default::default(),
            tu: Default::default(),
            ct_depth: 0,
            coeffs: Box::new([0; 32 * 32]),
            mc_tmp: Box::new([[0; 80 * 80]; 2]),
            mc_scratch: crate::inter::McScratch::new(),
        };
        sd.decode_entry()?;
        Ok(())
    }

    // ----------------------------------------------------------- pictures
    fn frame_start(&mut self, t: u8, tid: i32) -> Result<()> {
        let pps = self.pps_list[self.sh.pps_id as usize].clone().ok_or(Error::Invalid("pps"))?;
        let sps = pps.sps.clone();
        if sps.chroma_format_idc != 1 {
            return Err(Error::Unsupported("only 4:2:0 is supported"));
        }
        if sps.bit_depth > 12 || sps.extended_precision_processing || sps.scc_extension {
            return Err(Error::Unsupported("profile"));
        }
        let mut new_sequence = is_idr(t) || is_bla(t) || self.last_eos;
        let sps_changed = self.active_sps.as_ref().map(|a| !Arc::ptr_eq(a, &sps)).unwrap_or(true);
        if sps_changed {
            self.clear_refs();
            self.tables = Some(PicTables::new(&sps));
            self.active_sps = Some(sps.clone());
            new_sequence = true;
        }
        self.tables.as_mut().unwrap().reset();
        if is_idr(t) {
            self.clear_refs();
        }
        let poc = self.sh.poc;
        if is_irap(t) {
            self.no_rasl_output_flag = is_idr(t) || is_bla(t) || (t == NAL_CRA_NUT && self.last_eos);
        }
        if Self::is_prev_tid0_pic(t, tid) {
            self.poc_tid0 = poc;
        }
        if pps.tiles_enabled_flag {
            self.st.end_of_tiles_x = (pps.column_width[0] << sps.log2_ctb_size) as i32;
        }
        if new_sequence {
            let discard = self.sh.no_output_of_prior_pics_flag;
            self.output_frames(0, 0, discard);
        }

        // ff_hevc_set_new_ref
        if self.dpb.iter().any(|e| e.poc == poc) {
            return invalid("duplicate POC");
        }
        if self.dpb.len() >= DPB_SLOTS {
            return invalid("DPB full");
        }
        let id = self.next_id;
        self.next_id += 1;
        let flags = if self.sh.pic_output_flag { FLAG_OUTPUT | FLAG_SHORT_REF } else { FLAG_SHORT_REF };
        self.dpb.push(DpbEntry {
            id,
            poc,
            flags,
            data: None,
            sps: sps.clone(),
            tag: self.cur_tag,
            keyframe: is_irap(t),
            corrupt: false,
        });
        let mut data = self.alloc_frame(&sps);
        data.poc = poc;
        self.cur = Some(CurPic {
            id,
            data,
            pps: pps.clone(),
            first_nal_type: t,
            slice_idx: 0,
            cur_rpl: Default::default(),
            refs: Default::default(),
            collocated: None,
        });

        if let Err(e) = self.frame_rps(t) {
            self.dpb.retain(|e| e.id != id);
            self.cur = None;
            return Err(e);
        }
        let reorder = sps.temporal_layer[sps.max_sub_layers as usize - 1].num_reorder_pics;
        let max_dpb = sps.temporal_layer[sps.max_sub_layers as usize - 1].max_dec_pic_buffering;
        self.output_frames(reorder, max_dpb, false);
        Ok(())
    }

    /// A blank picture for `sps`: a recycled one when a pooled picture is no
    /// longer referenced. Its sample planes keep old content: decoding
    /// writes every sample of every decoded CTB (blocks that cannot be
    /// predicted are set to grey explicitly) and undecoded CTBs are
    /// concealed, so the result equals that of a freshly allocated picture.
    fn alloc_frame(&mut self, sps: &Sps) -> FrameData {
        let ctbs = (sps.ctb_width * sps.ctb_height) as usize;
        let (w, h) = (sps.width as usize, sps.height as usize);
        let (mpw, mph) = (sps.min_pu_width as usize, sps.min_pu_height as usize);
        let fits = |f: &FrameData| {
            f.planes[0].width == w
                && f.planes[0].height == h
                && f.bit_depth == sps.bit_depth
                && f.min_pu_width == mpw
                && f.tab_mvf.len() == mpw * mph
                && f.rpl_tab.len() == ctbs
        };
        // drop free pictures of another geometry
        self.pool.retain(|f| Arc::strong_count(f) > 1 || fits(f));
        if let Some(i) = self.pool.iter().position(|f| Arc::strong_count(f) == 1 && Arc::weak_count(f) == 0) {
            if let Ok(mut d) = Arc::try_unwrap(self.pool.swap_remove(i)) {
                d.tab_mvf.fill(Default::default());
                d.rpl_tab.fill(0);
                d.slice_rpl.clear();
                d.slice_rpl.push([RplInfo::default(); 2]);
                d.poc = 0;
                return d;
            }
        }
        FrameData::new(w, h, sps.bit_depth, mpw, mph, ctbs)
    }

    fn clear_refs(&mut self) {
        for e in self.dpb.iter_mut() {
            Self::unref_flags(e, FLAG_SHORT_REF | FLAG_LONG_REF);
        }
        self.dpb.retain(|e| e.flags != 0 || e.data.is_none());
    }

    fn unref_flags(e: &mut DpbEntry, f: u8) {
        e.flags &= !f;
        if e.flags & !FLAG_CORRUPT == 0 {
            e.flags = 0;
        }
    }

    /// ff_hevc_output_frames
    fn output_frames(&mut self, max_output: u32, max_dpb: u32, discard: bool) {
        loop {
            let mut nb_output = 0u32;
            let mut nb_dpb = 0u32;
            let mut min: Option<usize> = None;
            for (i, e) in self.dpb.iter().enumerate() {
                if e.flags & FLAG_OUTPUT != 0 {
                    nb_output += 1;
                    if min.map(|m| e.poc < self.dpb[m].poc).unwrap_or(true) {
                        min = Some(i);
                    }
                }
                nb_dpb += (e.flags != 0) as u32;
            }
            if nb_output > max_output || (nb_output > 0 && nb_dpb > max_dpb) {
                let i = min.unwrap();
                let e = &mut self.dpb[i];
                if !discard {
                    if e.data.is_some() {
                        self.pending.push(Pending::Ready(Self::make_output(e)));
                    } else {
                        self.pending.push(Pending::Current(e.id));
                    }
                }
                Self::unref_flags(e, FLAG_OUTPUT);
                if e.flags == 0 && e.data.is_some() {
                    self.dpb.remove(i);
                }
                continue;
            }
            return;
        }
    }

    fn find_ref(&self, poc: i32, use_msb: bool, cur_poc: i32) -> Option<usize> {
        let sps = self.active_sps.as_ref().unwrap();
        let mask = if use_msb { !0 } else { (1i32 << sps.log2_max_poc_lsb) - 1 };
        self.dpb.iter().position(|e| (e.poc & mask) == poc && (use_msb || e.poc != cur_poc))
    }

    fn add_candidate_ref(&mut self, t: u8, list: usize, poc: i32, flag: u8, use_msb: bool) -> Result<()> {
        let cur_id = self.cur.as_ref().unwrap().id;
        let cur_poc = self.cur.as_ref().unwrap().data.poc;
        let found = self.find_ref(poc, use_msb, cur_poc);
        if let Some(i) = found {
            if self.dpb[i].id == cur_id {
                return invalid("current picture in its own RPS");
            }
        }
        if self.rps[list].poc.len() >= MAX_REFS {
            return invalid("too many refs");
        }
        if !is_irap(t) && list != ST_FOLL && list != LT_FOLL {
            let corrupt = match found {
                None => true,
                Some(i) => self.dpb[i].flags & (FLAG_CORRUPT | FLAG_UNAVAILABLE) != 0 || self.dpb[i].corrupt,
            };
            if corrupt {
                if !self.output_corrupt {
                    return invalid("missing reference");
                }
                if let Some(e) = self.dpb.iter_mut().find(|e| e.id == cur_id) {
                    e.flags |= FLAG_CORRUPT;
                    e.corrupt = true;
                }
            }
        }
        let i = match found {
            Some(i) => i,
            None => {
                // generate_missing_ref
                if self.dpb.len() >= DPB_SLOTS {
                    return invalid("DPB full");
                }
                let sps = self.active_sps.clone().unwrap();
                let ctbs = (sps.ctb_width * sps.ctb_height) as usize;
                let mut d = FrameData::new(
                    sps.width as usize,
                    sps.height as usize,
                    sps.bit_depth,
                    sps.min_pu_width as usize,
                    sps.min_pu_height as usize,
                    ctbs,
                );
                d.poc = poc;
                let id = self.next_id;
                self.next_id += 1;
                self.dpb.push(DpbEntry {
                    id,
                    poc,
                    flags: FLAG_UNAVAILABLE,
                    data: Some(Arc::new(d)),
                    sps,
                    tag: None,
                    keyframe: false,
                    corrupt: true,
                });
                self.dpb.len() - 1
            }
        };
        let e = &mut self.dpb[i];
        self.rps[list].poc.push(e.poc);
        self.rps[list].frames.push(e.data.clone().unwrap());
        e.flags &= !(FLAG_LONG_REF | FLAG_SHORT_REF);
        e.flags |= flag;
        Ok(())
    }

    /// ff_hevc_frame_rps
    fn frame_rps(&mut self, t: u8) -> Result<()> {
        let cur_id = self.cur.as_ref().unwrap().id;
        let cur_poc = self.cur.as_ref().unwrap().data.poc;
        // unref_missing_refs
        self.dpb.retain(|e| e.flags & FLAG_UNAVAILABLE == 0);
        for e in self.dpb.iter_mut() {
            if e.id != cur_id {
                e.flags &= !(FLAG_LONG_REF | FLAG_SHORT_REF);
            }
        }
        for l in self.rps.iter_mut() {
            l.poc.clear();
            l.frames.clear();
        }
        let mut ret = Ok(());
        if let Some(srps) = self.sh.short_term_rps {
            for i in 0..srps.num_delta_pocs as usize {
                let poc = cur_poc + srps.delta_poc[i];
                let list = if srps.used & (1 << i) == 0 {
                    ST_FOLL
                } else if i < srps.num_negative_pics as usize {
                    ST_CURR_BEF
                } else {
                    ST_CURR_AFT
                };
                ret = self.add_candidate_ref(t, list, poc, FLAG_SHORT_REF, true);
                if ret.is_err() {
                    break;
                }
            }
        }
        if ret.is_ok() {
            let lt = self.sh.long_term_rps.clone();
            for i in 0..(lt.nb_refs as usize).min(32) {
                let list = if lt.used[i] { LT_CURR } else { LT_FOLL };
                ret = self.add_candidate_ref(t, list, lt.poc[i], FLAG_LONG_REF, lt.poc_msb_present[i]);
                if ret.is_err() {
                    break;
                }
            }
        }
        // release frames that are now unused (keep the current one)
        self.dpb.retain(|e| e.flags != 0 || e.id == cur_id);
        ret
    }

    /// ff_hevc_slice_rpl
    fn slice_rpl(&mut self) -> Result<()> {
        let pps = self.cur.as_ref().unwrap().pps.clone();
        let sh = &self.sh;
        let cur = self.cur.as_mut().unwrap();
        let slice_idx = cur.slice_idx;
        if slice_idx >= 4096 {
            return invalid("too many slices");
        }
        if cur.data.slice_rpl.len() <= slice_idx {
            cur.data.slice_rpl.resize(slice_idx + 1, Default::default());
        }
        let ts0 = pps.ctb_addr_rs_to_ts[sh.slice_segment_addr as usize] as usize;
        for ts in ts0..cur.data.rpl_tab.len() {
            let rs = pps.ctb_addr_ts_to_rs[ts] as usize;
            cur.data.rpl_tab[rs] = slice_idx as u16;
        }
        if self.rps[ST_CURR_BEF].poc.len() + self.rps[ST_CURR_AFT].poc.len() + self.rps[LT_CURR].poc.len() == 0 {
            return invalid("zero refs in the frame RPS");
        }
        let nb_list = if sh.slice_type == SLICE_B { 2 } else { 1 };
        let mut info = [RplInfo::default(); 2];
        let mut refs: [Vec<Option<FrameRef>>; 2] = Default::default();
        cur.collocated = None;
        for list_idx in 0..nb_list {
            let cand = if list_idx == 1 { [ST_CURR_AFT, ST_CURR_BEF, LT_CURR] } else { [ST_CURR_BEF, ST_CURR_AFT, LT_CURR] };
            let mut tmp_poc = Vec::new();
            let mut tmp_ref: Vec<FrameRef> = Vec::new();
            let mut tmp_lt = Vec::new();
            while tmp_poc.len() < sh.nb_refs[list_idx] as usize {
                for &c in &cand {
                    let l = &self.rps[c];
                    for j in 0..l.poc.len() {
                        if tmp_poc.len() >= MAX_REFS {
                            break;
                        }
                        tmp_poc.push(l.poc[j]);
                        tmp_ref.push(l.frames[j].clone());
                        tmp_lt.push(c == LT_CURR);
                    }
                }
            }
            let r = &mut info[list_idx];
            let rf = &mut refs[list_idx];
            if sh.rpl_modification_flag[list_idx] {
                for i in 0..(sh.nb_refs[list_idx] as usize).min(MAX_REFS) {
                    let idx = sh.list_entry_lx[list_idx][i] as usize;
                    if idx >= tmp_poc.len() {
                        return invalid("invalid reference index");
                    }
                    r.poc[i] = tmp_poc[idx];
                    r.is_long_term[i] = tmp_lt[idx];
                    rf.push(Some(tmp_ref[idx].clone()));
                    r.nb_refs += 1;
                }
            } else {
                let n = tmp_poc.len().min(sh.nb_refs[list_idx] as usize).min(MAX_REFS);
                for i in 0..n {
                    r.poc[i] = tmp_poc[i];
                    r.is_long_term[i] = tmp_lt[i];
                    rf.push(Some(tmp_ref[i].clone()));
                }
                r.nb_refs = n;
            }
            if sh.collocated_list == list_idx && (sh.collocated_ref_idx as usize) < r.nb_refs {
                cur.collocated = rf[sh.collocated_ref_idx as usize].clone();
            }
        }
        cur.data.slice_rpl[slice_idx] = info;
        cur.cur_rpl = info;
        cur.refs = refs;
        let _ = frame_nb_refs;
        Ok(())
    }

    /// Finish the current picture: conceal undecoded CTBs, run the in-loop
    /// filters and hand the picture to the DPB.
    fn end_picture(&mut self) {
        let Some(mut cur) = self.cur.take() else {
            return;
        };
        let pps = cur.pps.clone();
        let sps = pps.sps.clone();
        let t = self.tables.as_ref().unwrap();
        let missing = t.ctb_done.iter().filter(|d| !**d).count();
        if missing > 0 {
            self.stats.concealed += 1;
            self.conceal(&mut cur, &sps);
        }
        let t = self.tables.as_ref().unwrap();
        // threads pay off only once a picture has a few bands of CTB rows
        let threads = if self.threads != 0 {
            self.threads
        } else if (sps.width as usize) * (sps.height as usize) < 640 * 360 {
            1
        } else {
            self.auto_threads
        };
        filter::deblock(&sps, &pps, t, &mut cur.data.planes, threads);
        filter::sao(&sps, &pps, t, &mut cur.data.planes, &mut self.sao_buf, threads);
        let data = Arc::new(cur.data);
        self.last_output = Some(data.clone());
        if self.pool.len() < 2 * DPB_SLOTS {
            self.pool.push(data.clone());
        }
        if let Some(e) = self.dpb.iter_mut().find(|e| e.id == cur.id) {
            e.data = Some(data);
            if missing > 0 {
                e.corrupt = true;
            }
        }
        self.stats.frames_decoded += 1;
        // frames that were only waiting for output may have been unref'd
        self.dpb.retain(|e| e.flags != 0);
    }

    /// Copy undecoded CTBs from the previous picture (or leave them grey).
    fn conceal(&self, cur: &mut CurPic, sps: &Sps) {
        let t = self.tables.as_ref().unwrap();
        let prev = self
            .last_output
            .as_ref()
            .filter(|p| p.planes[0].width == cur.data.planes[0].width && p.planes[0].height == cur.data.planes[0].height);
        let ctb = 1usize << sps.log2_ctb_size;
        let cw = sps.ctb_width as usize;
        for (i, done) in t.ctb_done.iter().enumerate() {
            if *done {
                continue;
            }
            let x0 = (i % cw) * ctb;
            let y0 = (i / cw) * ctb;
            for c in 0..3 {
                let (s, sub) = if c == 0 { (ctb, 0) } else { (ctb / 2, 1) };
                let p = &mut cur.data.planes[c];
                let (px, py) = (x0 >> sub, y0 >> sub);
                let w = s.min(p.width.saturating_sub(px));
                let h = s.min(p.height.saturating_sub(py));
                for y in 0..h {
                    let o = (py + y) * p.stride + px;
                    match prev {
                        Some(pr) => p.data[o..o + w].copy_from_slice(&pr.planes[c].data[o..o + w]),
                        None => p.data[o..o + w].fill(1 << (sps.bit_depth - 1)),
                    }
                }
            }
        }
    }
}
