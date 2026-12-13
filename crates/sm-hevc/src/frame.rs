// Picture storage and per-picture motion data.
// Origin: data layout follows FFmpeg libavcodec/hevc/hevcdec.h (HEVCFrame,
// MvField, RefPicList), LGPL-2.1-or-later.

use std::sync::Arc;

pub const PF_INTRA: u8 = 0;
pub const PF_L0: u8 = 1;
pub const PF_L1: u8 = 2;
pub const PF_BI: u8 = 3;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Mv {
    pub x: i16,
    pub y: i16,
}

#[derive(Clone, Copy, Default, Debug)]
pub struct MvField {
    pub mv: [Mv; 2],
    pub ref_idx: [i8; 2],
    pub pred_flag: u8,
}

/// One sample plane. Samples are stored as u16 for every bit depth.
#[derive(Clone)]
pub struct Plane {
    pub width: usize,
    pub height: usize,
    pub stride: usize,
    pub data: Vec<u16>,
}

impl Plane {
    pub fn new(width: usize, height: usize, fill: u16) -> Self {
        Plane { width, height, stride: width, data: vec![fill; width * height] }
    }
    #[inline(always)]
    pub fn at(&self, x: usize, y: usize) -> u16 {
        self.data[y * self.stride + x]
    }
}

/// Reference picture list as seen by one slice (POCs only, used for TMVP and
/// deblocking decisions on a picture after it was decoded).
#[derive(Clone, Copy, Default)]
pub struct RplInfo {
    pub poc: [i32; 16],
    pub is_long_term: [bool; 16],
    pub nb_refs: usize,
}

/// Decoded picture data. Immutable once decoding of the picture finished
/// (shared through `Arc` as a reference picture).
pub struct FrameData {
    pub planes: [Plane; 3],
    pub bit_depth: u32,
    pub tab_mvf: Vec<MvField>,
    pub min_pu_width: usize,
    /// Slice index (into `slice_rpl`) per CTB, raster order.
    pub rpl_tab: Vec<u16>,
    pub slice_rpl: Vec<[RplInfo; 2]>,
    pub poc: i32,
}

pub type FrameRef = Arc<FrameData>;

impl FrameData {
    pub fn new(width: usize, height: usize, bit_depth: u32, min_pu_w: usize, min_pu_h: usize, ctbs: usize) -> Self {
        let grey = 1u16 << (bit_depth - 1);
        let cw = width.div_ceil(2);
        let ch = height.div_ceil(2);
        FrameData {
            planes: [Plane::new(width, height, grey), Plane::new(cw, ch, grey), Plane::new(cw, ch, grey)],
            bit_depth,
            tab_mvf: vec![MvField::default(); min_pu_w * min_pu_h],
            min_pu_width: min_pu_w,
            rpl_tab: vec![0; ctbs],
            slice_rpl: vec![[RplInfo::default(); 2]],
            poc: 0,
        }
    }
}
