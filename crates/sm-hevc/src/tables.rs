//! Constant tables. Scan orders are generated per ITU-T H.265 6.5.3-6.5.5;
//! the remaining values are the normative tables (also found in FFmpeg's
//! libavcodec/hevc/data.c, cabac.c and filter.c).

pub const MAX_REFS: usize = 16;
pub const MAX_DPB_SIZE: usize = 16;
pub const MAX_SPS: usize = 16;
pub const MAX_PPS: usize = 64;
pub const MAX_SUB_LAYERS: usize = 7;
pub const MAX_ST_RPS: usize = 64;
pub const MAX_LT_REFS: usize = 32;
pub const MAX_LOG2_CTB: u32 = 6;
pub const MAX_ENTRY_POINTS: usize = 2700;

pub const NAL_TRAIL_N: u8 = 0;
pub const NAL_TRAIL_R: u8 = 1;
pub const NAL_TSA_N: u8 = 2;
pub const NAL_TSA_R: u8 = 3;
pub const NAL_STSA_N: u8 = 4;
pub const NAL_STSA_R: u8 = 5;
pub const NAL_RADL_N: u8 = 6;
pub const NAL_RADL_R: u8 = 7;
pub const NAL_RASL_N: u8 = 8;
pub const NAL_RASL_R: u8 = 9;
pub const NAL_BLA_W_LP: u8 = 16;
pub const NAL_BLA_W_RADL: u8 = 17;
pub const NAL_BLA_N_LP: u8 = 18;
pub const NAL_IDR_W_RADL: u8 = 19;
pub const NAL_IDR_N_LP: u8 = 20;
pub const NAL_CRA_NUT: u8 = 21;
pub const NAL_VPS: u8 = 32;
pub const NAL_SPS: u8 = 33;
pub const NAL_PPS: u8 = 34;
pub const NAL_AUD: u8 = 35;
pub const NAL_EOS: u8 = 36;
pub const NAL_EOB: u8 = 37;
pub const NAL_FD: u8 = 38;
pub const NAL_SEI_PREFIX: u8 = 39;
pub const NAL_SEI_SUFFIX: u8 = 40;

#[inline]
pub fn is_irap(t: u8) -> bool {
    (16..=23).contains(&t)
}
#[inline]
pub fn is_idr(t: u8) -> bool {
    t == NAL_IDR_W_RADL || t == NAL_IDR_N_LP
}
#[inline]
pub fn is_bla(t: u8) -> bool {
    (NAL_BLA_W_LP..=NAL_BLA_N_LP).contains(&t)
}

pub const DEFAULT_SCALING_INTRA: [u8; 64] = [
    16, 16, 16, 16, 17, 18, 21, 24, 16, 16, 16, 16, 17, 19, 22, 25, 16, 16, 17, 18, 20, 22, 25, 29, 16, 16, 18, 21, 24, 27, 31, 36, 17, 17, 20, 24, 30, 35, 41, 47, 18, 19, 22, 27, 35, 44, 54, 65, 21, 22,
    25, 31, 41, 54, 70, 88, 24, 25, 29, 36, 47, 65, 88, 115,
];
pub const DEFAULT_SCALING_INTER: [u8; 64] = [
    16, 16, 16, 16, 17, 18, 20, 24, 16, 16, 16, 17, 18, 20, 24, 25, 16, 16, 17, 18, 20, 24, 25, 28, 16, 17, 18, 20, 24, 25, 28, 33, 17, 18, 20, 24, 25, 28, 33, 41, 18, 20, 24, 25, 28, 33, 41, 54, 20, 24,
    25, 28, 33, 41, 54, 71, 24, 25, 28, 33, 41, 54, 71, 91,
];

/// Up-right diagonal scan of a `n`x`n` block (6.5.3): (x, y) pairs.
const fn diag<const N: usize, const NN: usize>() -> [(u8, u8); NN] {
    let mut out = [(0u8, 0u8); NN];
    let mut i = 0;
    let mut x: i32 = 0;
    let mut y: i32 = 0;
    let mut stop = false;
    while !stop {
        while y >= 0 {
            if x < N as i32 && y < N as i32 {
                out[i] = (x as u8, y as u8);
                i += 1;
            }
            y -= 1;
            x += 1;
        }
        y = x;
        x = 0;
        if i >= NN {
            stop = true;
        }
    }
    out
}

pub const DIAG4: [(u8, u8); 16] = diag::<4, 16>();
pub const DIAG8: [(u8, u8); 64] = diag::<8, 64>();
pub const DIAG2: [(u8, u8); 4] = diag::<2, 4>();

/// Horizontal and vertical 4x4 scans (6.5.4 / 6.5.5).
pub const HORIZ4: [(u8, u8); 16] = {
    let mut o = [(0u8, 0u8); 16];
    let mut i = 0;
    while i < 16 {
        o[i] = ((i % 4) as u8, (i / 4) as u8);
        i += 1;
    }
    o
};
pub const VERT4: [(u8, u8); 16] = {
    let mut o = [(0u8, 0u8); 16];
    let mut i = 0;
    while i < 16 {
        o[i] = ((i / 4) as u8, (i % 4) as u8);
        i += 1;
    }
    o
};
pub const HORIZ8: [(u8, u8); 64] = {
    // Horizontal scan of an 8x8 block in 4x4 sub-blocks is only used via
    // sub-block positions: a 2x2 horizontal sub-block scan.
    let mut o = [(0u8, 0u8); 64];
    let mut i = 0;
    while i < 64 {
        o[i] = ((i % 8) as u8, (i / 8) as u8);
        i += 1;
    }
    o
};
pub const HORIZ2: [(u8, u8); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];
pub const VERT2: [(u8, u8); 4] = [(0, 0), (0, 1), (1, 0), (1, 1)];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn diag_matches_spec() {
        let x4 = [0, 0, 1, 0, 1, 2, 0, 1, 2, 3, 1, 2, 3, 2, 3, 3];
        let y4 = [0, 1, 0, 2, 1, 0, 3, 2, 1, 0, 3, 2, 1, 3, 2, 3];
        for i in 0..16 {
            assert_eq!(DIAG4[i], (x4[i], y4[i]));
        }
        assert_eq!(DIAG8[63], (7, 7));
        assert_eq!(DIAG8[10], (0, 4));
    }
}
