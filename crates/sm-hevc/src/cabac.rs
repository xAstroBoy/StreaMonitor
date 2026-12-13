//! CABAC arithmetic decoder (ITU-T H.265 9.3.4.3), context tables and
//! the simple syntax-element binarisations.
//!
//! Context layout and initialisation values ported from FFmpeg
//! libavcodec/hevc/cabac.c (LGPL-2.1-or-later). The engine is a
//! byte-wise implementation of the spec's arithmetic decoder, bit-exact
//! with FFmpeg's.

pub const SAO_MERGE_FLAG: usize = 0;
pub const SAO_TYPE_IDX: usize = 1;
pub const SPLIT_CODING_UNIT_FLAG: usize = 2;
pub const CU_TRANSQUANT_BYPASS_FLAG: usize = 5;
pub const SKIP_FLAG: usize = 6;
pub const CU_QP_DELTA: usize = 9;
pub const PRED_MODE_FLAG: usize = 12;
pub const PART_MODE: usize = 13;
pub const PREV_INTRA_LUMA_PRED_FLAG: usize = 17;
pub const INTRA_CHROMA_PRED_MODE: usize = 18;
pub const MERGE_FLAG: usize = 20;
pub const MERGE_IDX: usize = 21;
pub const INTER_PRED_IDC: usize = 22;
pub const REF_IDX_L0: usize = 27;
pub const ABS_MVD_GREATER0_FLAG: usize = 31;
pub const ABS_MVD_GREATER1_FLAG: usize = 33;
pub const MVP_LX_FLAG: usize = 35;
pub const NO_RESIDUAL_DATA_FLAG: usize = 36;
pub const SPLIT_TRANSFORM_FLAG: usize = 37;
pub const CBF_LUMA: usize = 40;
pub const CBF_CB_CR: usize = 42;
pub const TRANSFORM_SKIP_FLAG: usize = 47;
pub const EXPLICIT_RDPCM_FLAG: usize = 49;
pub const EXPLICIT_RDPCM_DIR_FLAG: usize = 51;
pub const LAST_X_PREFIX: usize = 53;
pub const LAST_Y_PREFIX: usize = 71;
pub const SIG_CG_FLAG: usize = 89;
pub const SIG_COEFF_FLAG: usize = 93;
pub const GT1_FLAG: usize = 137;
pub const GT2_FLAG: usize = 161;
pub const LOG2_RES_SCALE_ABS: usize = 167;
pub const RES_SCALE_SIGN_FLAG: usize = 175;
pub const CU_CHROMA_QP_OFFSET_FLAG: usize = 177;
pub const CU_CHROMA_QP_OFFSET_IDX: usize = 178;
pub const NUM_CTX: usize = 179;

const CNU: u8 = 154;

#[rustfmt::skip]
static INIT_VALUES: [[u8; NUM_CTX]; 3] = [
    [153, 200, 139, 141, 157, 154, CNU, CNU, CNU, 154, 154, 154, CNU, 184, CNU, CNU, CNU, 184, 63, 139, CNU, CNU,
     CNU, CNU, CNU, CNU, CNU, CNU, CNU, CNU, CNU, CNU, CNU, CNU, CNU, CNU, CNU, 153, 138, 138, 111, 141,
     94, 138, 182, 154, 154, 139, 139, 139, 139, 139, 139,
     110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63,
     110, 110, 124, 125, 140, 153, 125, 127, 140, 109, 111, 143, 127, 111, 79, 108, 123, 63,
     91, 171, 134, 141,
     111, 111, 125, 110, 110, 94, 124, 108, 124, 107, 125, 141, 179, 153, 125, 107, 125, 141, 179, 153, 125, 107, 125, 141, 179, 153, 125, 140,
     139, 182, 182, 152, 136, 152, 136, 153, 136, 139, 111, 136, 139, 111, 141, 111,
     140, 92, 137, 138, 140, 152, 138, 139, 153, 74, 149, 92, 139, 107, 122, 152, 140, 179, 166, 182, 140, 227, 122, 197,
     138, 153, 136, 167, 152, 152,
     154, 154, 154, 154, 154, 154, 154, 154, 154, 154, 154, 154],
    [153, 185, 107, 139, 126, 154, 197, 185, 201, 154, 154, 154, 149, 154, 139, 154, 154, 154, 152, 139, 110, 122,
     95, 79, 63, 31, 31, 153, 153, 153, 153, 140, 198, 140, 198, 168, 79, 124, 138, 94, 153, 111,
     149, 107, 167, 154, 154, 139, 139, 139, 139, 139, 139,
     125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108,
     125, 110, 94, 110, 95, 79, 125, 111, 110, 78, 110, 111, 111, 95, 94, 108, 123, 108,
     121, 140, 61, 154,
     155, 154, 139, 153, 139, 123, 123, 63, 153, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 170,
     153, 123, 123, 107, 121, 107, 121, 167, 151, 183, 140, 151, 183, 140, 140, 140,
     154, 196, 196, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 137, 169, 194, 166, 167, 154, 167, 137, 182,
     107, 167, 91, 122, 107, 167,
     154, 154, 154, 154, 154, 154, 154, 154, 154, 154, 154, 154],
    [153, 160, 107, 139, 126, 154, 197, 185, 201, 154, 154, 154, 134, 154, 139, 154, 154, 183, 152, 139, 154, 137,
     95, 79, 63, 31, 31, 153, 153, 153, 153, 169, 198, 169, 198, 168, 79, 224, 167, 122, 153, 111,
     149, 92, 167, 154, 154, 139, 139, 139, 139, 139, 139,
     125, 110, 124, 110, 95, 94, 125, 111, 111, 79, 125, 126, 111, 111, 79, 108, 123, 93,
     125, 110, 124, 110, 95, 94, 125, 111, 111, 79, 125, 126, 111, 111, 79, 108, 123, 93,
     121, 140, 61, 154,
     170, 154, 139, 153, 139, 123, 123, 63, 124, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 166, 183, 140, 136, 153, 154, 170,
     153, 138, 138, 122, 121, 122, 121, 167, 151, 183, 140, 151, 183, 140, 140, 140,
     154, 196, 167, 167, 154, 152, 167, 182, 182, 134, 149, 136, 153, 121, 136, 122, 169, 208, 166, 167, 154, 152, 167, 182,
     107, 167, 91, 107, 107, 167,
     154, 154, 154, 154, 154, 154, 154, 154, 154, 154, 154, 154],
];

#[rustfmt::skip]
static LPS_TABLE: [[u8; 4]; 64] = [[128,176,208,240],[128,167,197,227],[128,158,187,216],[123,150,178,205],[116,142,169,195],[111,135,160,185],[105,128,152,175],[100,122,144,166],[95,116,137,158],[90,110,130,150],[85,104,123,142],[81,99,117,135],[77,94,111,128],[73,89,105,122],[69,85,100,116],[66,80,95,110],[62,76,90,104],[59,72,86,99],[56,69,81,94],[53,65,77,89],[51,62,73,85],[48,59,69,80],[46,56,66,76],[43,53,63,72],[41,50,59,69],[39,48,56,65],[37,45,54,62],[35,43,51,59],[33,41,48,56],[32,39,46,53],[30,37,43,50],[29,35,41,48],[27,33,39,45],[26,31,37,43],[24,30,35,41],[23,28,33,39],[22,27,32,37],[21,26,30,35],[20,24,29,33],[19,23,27,31],[18,22,26,30],[17,21,25,28],[16,20,23,27],[15,19,22,25],[14,18,21,24],[14,17,20,23],[13,16,19,22],[12,15,18,21],[12,14,17,20],[11,14,16,19],[11,13,15,18],[10,12,15,17],[10,12,14,16],[9,11,13,15],[9,11,12,14],[8,10,12,14],[8,9,11,13],[7,9,11,12],[7,9,10,12],[7,8,10,11],[6,8,9,11],[6,7,9,10],[6,7,8,9],[2,2,2,2]];

#[rustfmt::skip]
static TRANS_LPS: [u8; 64] = [0,0,1,2,2,4,4,5,6,7,8,9,9,11,11,12,13,13,15,15,16,16,18,18,19,19,21,21,22,22,23,24,24,25,26,26,27,27,28,29,29,30,30,30,31,32,32,33,33,33,34,34,35,35,35,36,36,36,37,37,37,38,38,63];

#[rustfmt::skip]
static TRANS_MPS: [u8; 64] = [1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16,17,18,19,20,21,22,23,24,25,26,27,28,29,30,31,32,33,34,35,36,37,38,39,40,41,42,43,44,45,46,47,48,49,50,51,52,53,54,55,56,57,58,59,60,61,62,62,63];

/// Context model: pStateIdx in bits 1..6, valMps in bit 0.
pub type Ctx = u8;

#[derive(Clone)]
pub struct Contexts {
    pub s: [Ctx; NUM_CTX],
    pub stat_coeff: [u8; 4],
}

impl Default for Contexts {
    fn default() -> Self {
        Self { s: [0; NUM_CTX], stat_coeff: [0; 4] }
    }
}

impl Contexts {
    /// 9.3.2.2 initialisation for `init_type` (0 = I, 1, 2) and SliceQpY.
    pub fn init(&mut self, init_type: usize, qp: i32) {
        let qp = qp.clamp(0, 51);
        for (i, &v) in INIT_VALUES[init_type].iter().enumerate() {
            let m = (v as i32 >> 4) * 5 - 45;
            let n = ((v as i32 & 15) << 3) - 16;
            let pre = (((m * qp) >> 4) + n).clamp(1, 126);
            let mps = (pre > 63) as u8;
            let st = if mps == 1 { pre - 64 } else { 63 - pre } as u8;
            self.s[i] = (st << 1) | mps;
        }
        self.stat_coeff = [0; 4];
    }
}

/// Arithmetic decoding engine over one substream.
pub struct Cabac<'a> {
    data: &'a [u8],
    pos: usize,
    range: u32,
    value: u32,
    bits_needed: i32,
}

impl<'a> Cabac<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        let mut c = Cabac { data, pos: 0, range: 510, value: 0, bits_needed: 8 };
        c.start(0);
        c
    }

    #[inline]
    fn byte(&mut self) -> u32 {
        let b = self.data.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        b as u32
    }

    fn start(&mut self, pos: usize) {
        self.pos = pos;
        self.range = 510;
        self.bits_needed = 8;
        self.value = 0;
        if self.pos < self.data.len() {
            self.value = self.byte() << 8;
            self.bits_needed -= 8;
        }
        if self.pos < self.data.len() {
            self.value |= self.byte();
            self.bits_needed -= 8;
        }
    }

    /// Byte position of the next unread byte after a terminate bin of 1
    /// (start of PCM samples or of the next substream).
    pub fn byte_pos(&self) -> usize {
        self.pos
    }

    /// Re-initialise the engine at byte `pos`.
    pub fn reinit_at(&mut self, pos: usize) {
        self.start(pos);
    }

    pub fn data(&self) -> &'a [u8] {
        self.data
    }

    /// True when reading has gone more than a few bytes past the end.
    pub fn overrun(&self) -> bool {
        self.pos > self.data.len() + 2
    }

    #[inline(always)]
    pub fn decode_bin(&mut self, ctx: &mut Ctx) -> u32 {
        let st = (*ctx >> 1) as usize;
        let mps = (*ctx & 1) as u32;
        let lps = LPS_TABLE[st][((self.range >> 6) & 3) as usize] as u32;
        self.range -= lps;
        let scaled = self.range << 7;
        if self.value < scaled {
            // MPS
            *ctx = (TRANS_MPS[st] << 1) | mps as u8;
            if scaled < (256 << 7) {
                self.range = scaled >> 6;
                self.value <<= 1;
                self.bits_needed += 1;
                if self.bits_needed == 0 {
                    self.bits_needed = -8;
                    self.value |= self.byte();
                }
            }
            mps
        } else {
            self.value -= scaled;
            let nb = lps.leading_zeros() as i32 - 23;
            self.value <<= nb;
            self.range = lps << nb;
            let bit = 1 - mps;
            let new_mps = if st == 0 { 1 - mps } else { mps };
            *ctx = (TRANS_LPS[st] << 1) | new_mps as u8;
            self.bits_needed += nb;
            if self.bits_needed >= 0 {
                self.value |= self.byte() << self.bits_needed;
                self.bits_needed -= 8;
            }
            bit
        }
    }

    #[inline(always)]
    pub fn bypass(&mut self) -> u32 {
        self.value <<= 1;
        self.bits_needed += 1;
        if self.bits_needed >= 0 {
            self.bits_needed = -8;
            self.value |= self.byte();
        }
        let scaled = self.range << 7;
        if self.value >= scaled {
            self.value -= scaled;
            1
        } else {
            0
        }
    }

    #[inline]
    pub fn bypass_bits(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bypass();
        }
        v
    }

    pub fn terminate(&mut self) -> u32 {
        self.range -= 2;
        let scaled = self.range << 7;
        if self.value >= scaled {
            1
        } else {
            if scaled < (256 << 7) {
                self.range = scaled >> 6;
                self.value <<= 1;
                self.bits_needed += 1;
                if self.bits_needed == 0 {
                    self.bits_needed = -8;
                    self.value |= self.byte();
                }
            }
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn init_matches_ffmpeg_formula() {
        // FFmpeg's combined state: pre = 2*(((m*qp)>>4)+n) - 127, folded.
        for t in 0..3 {
            for qp in [0, 22, 37, 51] {
                let mut c = Contexts::default();
                c.init(t, qp);
                for (i, &v) in INIT_VALUES[t].iter().enumerate() {
                    let m = (v as i32 >> 4) * 5 - 45;
                    let n = ((v as i32 & 15) << 3) - 16;
                    let mut pre = 2 * (((m * qp) >> 4) + n) - 127;
                    pre ^= pre >> 31;
                    if pre > 124 {
                        pre = 124 + (pre & 1);
                    }
                    assert_eq!(c.s[i] as i32, pre, "ctx {i} type {t} qp {qp}");
                }
            }
        }
    }
}
