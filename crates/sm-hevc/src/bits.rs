//! NAL unit splitting, emulation prevention removal and an RBSP bit reader.

/// Split an Annex B byte stream into NAL unit payloads (start codes removed,
/// trailing zero bytes trimmed).
pub fn annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let n = data.len();
    let mut i = 0;
    let mut start: Option<usize> = None;
    while i + 2 < n {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                push_trim(&mut out, &data[s..i]);
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        push_trim(&mut out, &data[s..]);
    }
    out
}

fn push_trim<'a>(out: &mut Vec<&'a [u8]>, mut nal: &'a [u8]) {
    while let [rest @ .., 0] = nal {
        nal = rest;
    }
    if !nal.is_empty() {
        out.push(nal);
    }
}

/// Split length-prefixed NAL units (hvcC / MP4 sample form).
pub fn length_prefixed_nals(data: &[u8], len_size: usize) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut i = 0;
    if !(1..=4).contains(&len_size) {
        return out;
    }
    while i + len_size <= data.len() {
        let mut l = 0usize;
        for k in 0..len_size {
            l = (l << 8) | data[i + k] as usize;
        }
        i += len_size;
        if l == 0 || i + l > data.len() {
            break;
        }
        out.push(&data[i..i + l]);
        i += l;
    }
    out
}

/// Remove emulation prevention bytes (00 00 03 -> 00 00).
pub fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    out
}

/// MSB-first bit reader over an RBSP. Reads past the end return zeros and
/// set `overrun`, so callers never panic on truncated data.
pub struct BitReader<'a> {
    data: &'a [u8],
    pos: usize, // bit position
    pub overrun: bool,
}

impl<'a> BitReader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0, overrun: false }
    }
    #[inline]
    pub fn bit_pos(&self) -> usize {
        self.pos
    }
    pub fn seek(&mut self, bit_pos: usize) {
        self.pos = bit_pos;
        self.overrun = bit_pos > self.data.len() * 8;
    }
    pub fn bits_left(&self) -> isize {
        self.data.len() as isize * 8 - self.pos as isize
    }
    #[inline]
    pub fn u1(&mut self) -> u32 {
        let byte = self.pos >> 3;
        if byte >= self.data.len() {
            self.overrun = true;
            self.pos += 1;
            return 0;
        }
        let b = (self.data[byte] >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        b as u32
    }
    pub fn flag(&mut self) -> bool {
        self.u1() != 0
    }
    pub fn u(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n {
            v = (v << 1) | self.u1();
        }
        v
    }
    pub fn skip(&mut self, n: usize) {
        self.pos += n;
        if self.pos > self.data.len() * 8 {
            self.overrun = true;
        }
    }
    pub fn ue(&mut self) -> u32 {
        let mut lz = 0;
        while self.u1() == 0 {
            lz += 1;
            if lz >= 32 || self.overrun {
                self.overrun = true;
                return 0;
            }
        }
        if lz == 0 {
            return 0;
        }
        (((1u64 << lz) - 1) + self.u(lz) as u64).min(u32::MAX as u64) as u32
    }
    pub fn se(&mut self) -> i32 {
        let k = self.ue() as i64;
        if k & 1 == 1 {
            ((k + 1) / 2) as i32
        } else {
            (-(k / 2)) as i32
        }
    }
    pub fn byte_align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }
    pub fn byte_pos(&self) -> usize {
        self.pos.div_ceil(8)
    }
    pub fn more_rbsp_data(&self) -> bool {
        // True if there is data before the rbsp_stop_one_bit.
        let total = self.data.len() * 8;
        if self.pos >= total {
            return false;
        }
        // Find last 1 bit.
        let mut last = total;
        for (i, &b) in self.data.iter().enumerate().rev() {
            if b != 0 {
                last = i * 8 + 7 - b.trailing_zeros() as usize;
                break;
            }
        }
        if last == total {
            return false;
        }
        self.pos < last
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn eg() {
        // 1 | 010 | 011 | 010 -> ue 0, 1, 2, se +1
        let d = [0b1010_0110, 0b1000_0000];
        let mut r = BitReader::new(&d);
        assert_eq!(r.ue(), 0);
        assert_eq!(r.ue(), 1);
        assert_eq!(r.ue(), 2);
        assert_eq!(r.se(), 1);
    }
    #[test]
    fn split() {
        let d = [0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 0, 0, 3, 1, 0];
        let n = annexb_nals(&d);
        assert_eq!(n.len(), 2);
        assert_eq!(unescape(n[1]), vec![0x42, 0, 0, 1]);
    }
}
