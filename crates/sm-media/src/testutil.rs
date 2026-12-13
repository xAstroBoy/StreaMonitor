//! Synthetic streams for tests: a tiny TS muxer and fMP4 builder producing
//! H.264-shaped video (real SPS/PPS, fake slices) and ADTS AAC audio.

use crate::ts::crc32_mpeg;

/// xorshift64*
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        let mut x = self.0 | 1;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
}

/// 1280x720 High profile SPS from x264.
pub const SPS: [u8; 26] = [0x67, 0x64, 0x00, 0x1f, 0xac, 0xd9, 0x40, 0x50, 0x05, 0xbb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03, 0xc0, 0xf1, 0x83, 0x19, 0x60];
pub const PPS: [u8; 4] = [0x68, 0xee, 0x3c, 0x80];

#[derive(Clone, Debug)]
pub struct Frame {
    pub pts: i64,
    pub dts: i64,
    pub key: bool,
    /// Annex B
    pub data: Vec<u8>,
}

#[derive(Clone, Debug, Default)]
pub struct SynthStream {
    pub video: Vec<Frame>,
    /// (pts, full ADTS frame)
    pub audio: Vec<(i64, Vec<u8>)>,
}

pub fn adts_frame(payload_len: usize, seed: u8) -> Vec<u8> {
    let len = payload_len + 7;
    // AAC-LC 48 kHz stereo
    let mut f = vec![0xff, 0xf1, 0x4c, 0x80 | ((len >> 11) & 3) as u8, (len >> 3) as u8, (((len & 7) << 5) | 0x1f) as u8, 0xfc];
    f.extend((0..payload_len).map(|i| seed.wrapping_add(i as u8) | 1));
    f
}

impl SynthStream {
    /// `n` video frames at 30 fps (GOP 30) and the matching 48 kHz audio,
    /// in 90 kHz ticks starting at 0.
    pub fn frames(mut self, n: usize) -> Self {
        self.video.clear();
        self.audio.clear();
        for i in 0..n {
            let key = i % 30 == 0;
            let mut data = vec![0, 0, 0, 1, 9, 0xf0];
            if key {
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(&SPS);
                data.extend_from_slice(&[0, 0, 0, 1]);
                data.extend_from_slice(&PPS);
                data.extend_from_slice(&[0, 0, 1, 0x65, 0x88, 0x80 | (i as u8 & 0x7f)]);
            } else {
                data.extend_from_slice(&[0, 0, 1, 0x41, 0x9a, 0x80 | (i as u8 & 0x7f)]);
            }
            data.extend((0..200 + (i * 13) % 300).map(|k| (k as u8).wrapping_mul(31) | 1));
            let t = i as i64 * 3000;
            self.video.push(Frame { pts: t, dts: t, key, data });
        }
        let dur = n as i64 * 3000;
        let mut t = 0i64;
        let mut k = 0u8;
        while t < dur {
            self.audio.push((t, adts_frame(100 + (k as usize % 50), k)));
            t += 1920;
            k = k.wrapping_add(1);
        }
        self
    }

    /// Reorder as IPBB...: PTS = DTS + 2 frames for P, B frames get earlier
    /// PTS (a real B-frame pattern with a fixed decode delay).
    pub fn with_bframes(mut self) -> Self {
        let n = self.video.len();
        for i in 0..n {
            let dts = i as i64 * 3000;
            // decode order: I0 P3 B1 B2 P6 B4 B5 ...
            let display = match i % 3 {
                _ if i == 0 => 0,
                1 => i + 2,
                _ => i - 1,
            };
            self.video[i].dts = dts;
            self.video[i].pts = display as i64 * 3000 + 6000;
        }
        self
    }

    /// Add `delta` ticks to every timestamp at and after `from` seconds.
    pub fn jump_at(mut self, from_ticks: i64, delta: i64) -> Self {
        for f in &mut self.video {
            if f.dts >= from_ticks {
                f.pts += delta;
                f.dts += delta;
            }
        }
        for (t, _) in &mut self.audio {
            if *t >= from_ticks {
                *t += delta;
            }
        }
        self
    }
}

/// Minimal TS muxer: PAT/PMT before every keyframe, one PES per frame.
pub struct TsWriter {
    cc: Vec<u8>,
    pub out: Vec<u8>,
}

impl Default for TsWriter {
    fn default() -> Self {
        TsWriter { cc: vec![0; 8192], out: Vec::new() }
    }
}

impl TsWriter {
    fn packets(&mut self, pid: u16, mut payload: &[u8], disc: bool) {
        let mut first = true;
        while !payload.is_empty() || first {
            let mut p = vec![0x47, ((pid >> 8) as u8 & 0x1f) | if first { 0x40 } else { 0 }, pid as u8];
            let cc = self.cc[pid as usize];
            self.cc[pid as usize] = (cc + 1) & 15;
            let room = 184;
            let flag_af = disc && first;
            if payload.len() >= room && !flag_af {
                p.push(0x10 | cc);
                p.extend_from_slice(&payload[..room]);
                payload = &payload[room..];
            } else {
                let take = payload.len().min(room - 2);
                let stuff = room - 2 - take; // adaptation field: length byte + flags byte + stuffing
                p.push(0x30 | cc);
                p.push((1 + stuff) as u8);
                p.push(if flag_af { 0x80 } else { 0 });
                p.extend(std::iter::repeat_n(0xff, stuff));
                p.extend_from_slice(&payload[..take]);
                payload = &payload[take..];
            }
            debug_assert_eq!(p.len(), 188);
            self.out.extend_from_slice(&p);
            first = false;
        }
    }

    fn psi(&mut self, pid: u16, table: &[u8]) {
        let mut s = table.to_vec();
        let crc = crc32_mpeg(&s);
        s.extend_from_slice(&crc.to_be_bytes());
        let mut payload = vec![0u8];
        payload.extend_from_slice(&s);
        self.packets(pid, &payload, false);
    }

    pub fn pat_pmt(&mut self, version: u8, with_audio: bool) {
        self.psi(0, &[0x00, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0x00]);
        let mut pmt = vec![0x02, 0xb0, 0, 0, 1, 0xc1 | (version << 1), 0, 0, 0xe1, 0x00, 0xf0, 0x00, 0x1b, 0xe1, 0x00, 0xf0, 0x00];
        if with_audio {
            pmt.extend_from_slice(&[0x0f, 0xe1, 0x01, 0xf0, 0x00]);
        }
        let len = pmt.len() - 3 + 4;
        pmt[1] = 0xb0 | (len >> 8) as u8;
        pmt[2] = len as u8;
        self.psi(0x1000, &pmt);
    }

    pub fn pes(&mut self, pid: u16, stream_id: u8, pts: i64, dts: Option<i64>, data: &[u8], bounded: bool, disc: bool) {
        let ts = |v: i64, marker: u8| {
            let v = (v as u64) & ((1 << 33) - 1);
            [(marker << 4) | (((v >> 30) as u8 & 7) << 1) | 1, (v >> 22) as u8, ((v >> 14) as u8) | 1, (v >> 7) as u8, ((v << 1) as u8) | 1]
        };
        let mut h = vec![0, 0, 1, stream_id, 0, 0, 0x80];
        match dts {
            Some(d) if d != pts => {
                h.push(0xc0);
                h.push(10);
                h.extend_from_slice(&ts(pts, 3));
                h.extend_from_slice(&ts(d, 1));
            }
            _ => {
                h.push(0x80);
                h.push(5);
                h.extend_from_slice(&ts(pts, 2));
            }
        }
        let total = h.len() - 6 + data.len();
        if bounded && total <= 0xffff {
            h[4] = (total >> 8) as u8;
            h[5] = total as u8;
        }
        h.extend_from_slice(data);
        self.packets(pid, &h, disc);
    }

    /// Mux `s` with all timestamps shifted by `offset` ticks (33-bit wrap).
    pub fn write(mut self, s: &SynthStream, offset: i64) -> Vec<u8> {
        let mut ai = 0usize;
        for f in &s.video {
            if f.key {
                self.pat_pmt(0, true);
            }
            while ai < s.audio.len() && s.audio[ai].0 <= f.dts {
                let (t, a) = &s.audio[ai];
                self.pes(0x101, 0xc0, t + offset, None, a, true, false);
                ai += 1;
            }
            self.pes(0x100, 0xe0, f.pts + offset, Some(f.dts + offset), &f.data, false, false);
        }
        while ai < s.audio.len() {
            let (t, a) = &s.audio[ai];
            self.pes(0x101, 0xc0, t + offset, None, a, true, false);
            ai += 1;
        }
        self.out
    }
}

// ── fMP4 ─────────────────────────────────────────────────────────────

pub fn mp4box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    v.extend_from_slice(kind);
    v.extend_from_slice(body);
    v
}

fn full(kind: &[u8; 4], version: u8, flags: u32, body: &[u8]) -> Vec<u8> {
    let mut b = vec![version, (flags >> 16) as u8, (flags >> 8) as u8, flags as u8];
    b.extend_from_slice(body);
    mp4box(kind, &b)
}

fn trak(id: u32, video: bool, timescale: u32) -> Vec<u8> {
    let mut tkhd = vec![0u8; 8];
    tkhd.extend_from_slice(&id.to_be_bytes());
    tkhd.extend_from_slice(&[0u8; 60]);
    tkhd.extend_from_slice(&(if video { 1280u32 << 16 } else { 0 }).to_be_bytes());
    tkhd.extend_from_slice(&(if video { 720u32 << 16 } else { 0 }).to_be_bytes());
    let mut mdhd = vec![0u8; 8];
    mdhd.extend_from_slice(&timescale.to_be_bytes());
    mdhd.extend_from_slice(&[0, 0, 0, 0, 0x55, 0xc4, 0, 0]);
    let mut hdlr = vec![0u8; 4];
    hdlr.extend_from_slice(if video { b"vide" } else { b"soun" });
    hdlr.extend_from_slice(&[0u8; 13]);
    let entry = if video {
        let mut avcc = vec![1, 0x64, 0, 0x1f, 0xff, 0xe1];
        avcc.extend_from_slice(&(SPS.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&SPS);
        avcc.push(1);
        avcc.extend_from_slice(&(PPS.len() as u16).to_be_bytes());
        avcc.extend_from_slice(&PPS);
        let mut e = vec![0u8; 6];
        e.extend_from_slice(&1u16.to_be_bytes());
        e.extend_from_slice(&[0u8; 16]);
        e.extend_from_slice(&1280u16.to_be_bytes());
        e.extend_from_slice(&720u16.to_be_bytes());
        e.extend_from_slice(&[0, 0x48, 0, 0, 0, 0x48, 0, 0, 0, 0, 0, 0, 0, 1]);
        e.extend_from_slice(&[0u8; 32]);
        e.extend_from_slice(&[0, 0x18, 0xff, 0xff]);
        e.extend_from_slice(&mp4box(b"avcC", &avcc));
        mp4box(b"avc1", &e)
    } else {
        let mut e = vec![0u8; 6];
        e.extend_from_slice(&1u16.to_be_bytes());
        e.extend_from_slice(&[0u8; 8]);
        e.extend_from_slice(&2u16.to_be_bytes());
        e.extend_from_slice(&16u16.to_be_bytes());
        e.extend_from_slice(&[0u8; 4]);
        e.extend_from_slice(&(48000u32 << 16).to_be_bytes());
        // esds: ES_Descriptor > DecoderConfigDescriptor > DecSpecificInfo
        let dsi = [0x05, 0x02, 0x11, 0x90];
        let mut dcd = vec![0x04, (13 + dsi.len()) as u8, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        dcd.extend_from_slice(&dsi);
        let mut es = vec![0x03, (3 + dcd.len() + 3) as u8, 0, 1, 0];
        es.extend_from_slice(&dcd);
        es.extend_from_slice(&[0x06, 0x01, 0x02]);
        e.extend_from_slice(&full(b"esds", 0, 0, &es));
        mp4box(b"mp4a", &e)
    };
    let mut stsd = vec![0, 0, 0, 1];
    stsd.extend_from_slice(&entry);
    let mut stbl = full(b"stsd", 0, 0, &stsd);
    for k in [b"stts", b"stsc", b"stsz", b"stco"] {
        stbl.extend_from_slice(&full(k, 0, 0, &vec![0u8; if matches!(k, b"stsz") { 8 } else { 4 }]));
    }
    let minf = mp4box(b"minf", &mp4box(b"stbl", &stbl));
    let mut mdia = full(b"mdhd", 0, 0, &mdhd);
    mdia.extend_from_slice(&full(b"hdlr", 0, 0, &hdlr));
    mdia.extend_from_slice(&minf);
    let mut t = full(b"tkhd", 0, 3, &tkhd);
    t.extend_from_slice(&mp4box(b"mdia", &mdia));
    mp4box(b"trak", &t)
}

/// Init segment with video track 1 (90 kHz) and audio track 2 (48 kHz).
pub fn fmp4_init(with_audio: bool) -> Vec<u8> {
    let mut moov = full(b"mvhd", 0, 0, &[0u8; 96]);
    moov.extend_from_slice(&trak(1, true, 90_000));
    let mut mvex = Vec::new();
    let trex = |id: u32| full(b"trex", 0, 0, &[&id.to_be_bytes()[..], &[0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]].concat());
    mvex.extend_from_slice(&trex(1));
    if with_audio {
        moov.extend_from_slice(&trak(2, false, 48_000));
        mvex.extend_from_slice(&trex(2));
    }
    moov.extend_from_slice(&mp4box(b"mvex", &mvex));
    let mut v = mp4box(b"ftyp", b"iso6\0\0\0\0iso6cmfc");
    v.extend_from_slice(&mp4box(b"moov", &moov));
    v
}

/// One fragment of a single track: `samples` = (duration, cto, sync, data).
pub fn fmp4_fragment(seq: u32, track: u32, base: u64, samples: &[(u32, i32, bool, Vec<u8>)]) -> Vec<u8> {
    let tfhd = full(b"tfhd", 0, 0x020000, &track.to_be_bytes());
    let tfdt = full(b"tfdt", 1, 0, &base.to_be_bytes());
    let mut trun_body = (samples.len() as u32).to_be_bytes().to_vec();
    trun_body.extend_from_slice(&0u32.to_be_bytes()); // data offset, patched
    for (d, cto, sync, data) in samples {
        trun_body.extend_from_slice(&d.to_be_bytes());
        trun_body.extend_from_slice(&(data.len() as u32).to_be_bytes());
        trun_body.extend_from_slice(&(if *sync { 0x0200_0000u32 } else { 0x0101_0000 }).to_be_bytes());
        trun_body.extend_from_slice(&cto.to_be_bytes());
    }
    let trun = full(b"trun", 1, 0x000f01, &trun_body);
    let mut traf = tfhd;
    traf.extend_from_slice(&tfdt);
    traf.extend_from_slice(&trun);
    let mut moof = full(b"mfhd", 0, 0, &seq.to_be_bytes());
    moof.extend_from_slice(&mp4box(b"traf", &traf));
    let mut moof = mp4box(b"moof", &moof);
    let data_offset = (moof.len() + 8) as u32;
    // patch: trun data offset sits after trun header(12) + count(4)
    let trun_pos = moof.len() - trun.len();
    moof[trun_pos + 16..trun_pos + 20].copy_from_slice(&data_offset.to_be_bytes());
    let payload: Vec<u8> = samples.iter().flat_map(|s| s.3.iter().copied()).collect();
    moof.extend_from_slice(&mp4box(b"mdat", &payload));
    moof
}

/// Length-prefixed sample from an Annex B frame.
pub fn avcc_sample(annexb: &[u8]) -> Vec<u8> {
    crate::codec::annexb_to_length_prefixed(crate::packet::Codec::H264, annexb)
}
