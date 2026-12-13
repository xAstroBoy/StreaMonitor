//! NVIDIA NVDEC hardware decode through `nvcuvid` (loaded at run time:
//! `nvcuvid.dll` / `libnvcuvid.so.1`). The CUVID parser takes Annex B
//! packets, the decoder writes NV12 (P016 for 10-bit) surfaces in device
//! memory, optionally scaled by the hardware to a target size. Pictures
//! are handed to NVENC without leaving the GPU.
//!
//! Layouts follow `dynlink_cuviddec.h` / `dynlink_nvcuvid.h`; offsets were
//! checked with `offsetof` (Windows, LLP64). `unsigned long` fields are 8
//! bytes on Linux (LP64), so those structures have per-OS offsets.

use super::cuda::{self, Context};
use super::GpuPic;
use libloading::Library;
use sm_media::{Codec, Packet, TrackInfo};
use std::collections::VecDeque;
use std::ffi::{c_int, c_void};
use std::sync::{Arc, OnceLock};

type CuResult = c_int;

#[allow(non_snake_case)]
struct Api {
    _lib: Library,
    cuvidGetDecoderCaps: unsafe extern "system" fn(*mut c_void) -> CuResult,
    cuvidCreateDecoder: unsafe extern "system" fn(*mut *mut c_void, *mut c_void) -> CuResult,
    cuvidDestroyDecoder: unsafe extern "system" fn(*mut c_void) -> CuResult,
    cuvidDecodePicture: unsafe extern "system" fn(*mut c_void, *mut c_void) -> CuResult,
    cuvidMapVideoFrame64: unsafe extern "system" fn(*mut c_void, c_int, *mut u64, *mut u32, *mut c_void) -> CuResult,
    cuvidUnmapVideoFrame64: unsafe extern "system" fn(*mut c_void, u64) -> CuResult,
    cuvidCreateVideoParser: unsafe extern "system" fn(*mut *mut c_void, *mut c_void) -> CuResult,
    cuvidParseVideoData: unsafe extern "system" fn(*mut c_void, *mut c_void) -> CuResult,
    cuvidDestroyVideoParser: unsafe extern "system" fn(*mut c_void) -> CuResult,
}

#[cfg(windows)]
const LIB: &str = "nvcuvid.dll";
#[cfg(not(windows))]
const LIB: &str = "libnvcuvid.so.1";

macro_rules! sym {
    ($lib:expr, $name:literal) => {
        *$lib.get($name).map_err(|e| format!("{}: {e}", String::from_utf8_lossy(&$name[..$name.len() - 1])))?
    };
}

fn api() -> Result<&'static Api, String> {
    static A: OnceLock<Result<Api, String>> = OnceLock::new();
    A.get_or_init(|| unsafe {
        // SAFETY: NVIDIA's decoder library; signatures per the SDK headers.
        let lib = Library::new(LIB).map_err(|e| format!("NVDEC library not found ({LIB}): {e}"))?;
        Ok(Api {
            cuvidGetDecoderCaps: sym!(lib, b"cuvidGetDecoderCaps\0"),
            cuvidCreateDecoder: sym!(lib, b"cuvidCreateDecoder\0"),
            cuvidDestroyDecoder: sym!(lib, b"cuvidDestroyDecoder\0"),
            cuvidDecodePicture: sym!(lib, b"cuvidDecodePicture\0"),
            cuvidMapVideoFrame64: sym!(lib, b"cuvidMapVideoFrame64\0"),
            cuvidUnmapVideoFrame64: sym!(lib, b"cuvidUnmapVideoFrame64\0"),
            cuvidCreateVideoParser: sym!(lib, b"cuvidCreateVideoParser\0"),
            cuvidParseVideoData: sym!(lib, b"cuvidParseVideoData\0"),
            cuvidDestroyVideoParser: sym!(lib, b"cuvidDestroyVideoParser\0"),
            _lib: lib,
        })
    })
    .as_ref()
    .map_err(|e| e.clone())
}

const CODEC_H264: u32 = 4;
const CODEC_HEVC: u32 = 8;
const CHROMA_420: u32 = 1;
const SURFACE_NV12: u32 = 0;
const SURFACE_P016: u32 = 1;
const DEINTERLACE_WEAVE: u32 = 0;
const DEINTERLACE_ADAPTIVE: u32 = 2;
const CREATE_PREFER_CUVID: u32 = 4;
const PKT_ENDOFSTREAM: u32 = 1;
const PKT_TIMESTAMP: u32 = 2;

/// Size of C `unsigned long`.
#[cfg(windows)]
const UL: usize = 4;
#[cfg(not(windows))]
const UL: usize = 8;

/// `CUVIDDECODECREATEINFO` offsets for this OS.
mod ci {
    use super::UL;
    pub const WIDTH: usize = 0;
    pub const HEIGHT: usize = UL;
    pub const NUM_DECODE_SURFACES: usize = 2 * UL;
    pub const CODEC: usize = 3 * UL;
    pub const CHROMA: usize = 3 * UL + 4;
    pub const CREATION_FLAGS: usize = 3 * UL + 8;
    pub const BIT_DEPTH_MINUS8: usize = 4 * UL + 8;
    pub const MAX_WIDTH: usize = 6 * UL + 8;
    pub const MAX_HEIGHT: usize = 7 * UL + 8;
    pub const DISPLAY_AREA: usize = 9 * UL + 8;
    pub const OUTPUT_FORMAT: usize = 9 * UL + 16;
    pub const DEINTERLACE: usize = 9 * UL + 20;
    pub const TARGET_WIDTH: usize = 9 * UL + 24;
    pub const TARGET_HEIGHT: usize = 10 * UL + 24;
    pub const NUM_OUTPUT_SURFACES: usize = 11 * UL + 24;
    pub const SIZE: usize = 256;
    #[cfg(windows)]
    const _: () = assert!(DISPLAY_AREA == 44 && OUTPUT_FORMAT == 52 && TARGET_WIDTH == 60 && NUM_OUTPUT_SURFACES == 68);
    #[cfg(not(windows))]
    const _: () = assert!(DISPLAY_AREA == 80 && OUTPUT_FORMAT == 88 && TARGET_WIDTH == 96 && NUM_OUTPUT_SURFACES == 112);
}

/// `CUVIDSOURCEDATAPACKET` offsets.
mod pk {
    use super::UL;
    pub const FLAGS: usize = 0;
    pub const PAYLOAD_SIZE: usize = UL;
    pub const PAYLOAD: usize = 2 * UL;
    pub const TIMESTAMP: usize = 2 * UL + 8;
    pub const SIZE: usize = 2 * UL + 16;
}

fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_ne_bytes());
}
fn put_ul(b: &mut [u8], off: usize, v: u64) {
    b[off..off + UL].copy_from_slice(&v.to_ne_bytes()[..UL]);
}
fn put64(b: &mut [u8], off: usize, v: u64) {
    b[off..off + 8].copy_from_slice(&v.to_ne_bytes());
}
fn get32(b: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

fn cuvid_codec(c: Codec) -> Option<u32> {
    match c {
        Codec::H264 => Some(CODEC_H264),
        Codec::Hevc => Some(CODEC_HEVC),
        _ => None,
    }
}

/// Is NVDEC usable (H.264 4:2:0 8-bit decode supported)?
pub fn available(ctx: &Context) -> bool {
    let Ok(a) = api() else { return false };
    let mut caps = [0u8; 88];
    put32(&mut caps, 0, CODEC_H264);
    put32(&mut caps, 4, CHROMA_420);
    ctx.with(|_| unsafe { (a.cuvidGetDecoderCaps)(caps.as_mut_ptr() as *mut c_void) == 0 && caps[24] != 0 }).unwrap_or(false)
}

struct State {
    api: &'static Api,
    decoder: *mut c_void,
    codec: u32,
    target: Option<(u32, u32)>,
    /// Output (target) size and bit depth once the sequence is known.
    out: Option<(u32, u32, bool)>,
    seq_key: Option<[u32; 6]>,
    ready: VecDeque<(c_int, i64)>,
    error: Option<String>,
}

extern "system" fn on_sequence(user: *mut c_void, fmt: *mut c_void) -> c_int {
    // SAFETY: `user` is our boxed State; `fmt` a CUVIDEOFORMAT (64 bytes).
    let st = unsafe { &mut *(user as *mut State) };
    let f = unsafe { std::slice::from_raw_parts(fmt as *const u8, 64) };
    let codec = get32(f, 0);
    let progressive = f[12] != 0;
    let bit_depth_m8 = f[13] as u32;
    let min_surfaces = f[15] as u32;
    let (cw, ch) = (get32(f, 16), get32(f, 20));
    let rd = |o| i32::from_ne_bytes([f[o], f[o + 1], f[o + 2], f[o + 3]]);
    let (l, t, r, b) = (rd(24), rd(28), rd(32), rd(36));
    let chroma = get32(f, 40);
    if chroma != CHROMA_420 || bit_depth_m8 > 2 {
        st.error = Some(format!("NVDEC: unsupported format (chroma {chroma}, {}-bit)", bit_depth_m8 + 8));
        return 0;
    }
    let disp_w = (r - l).max(2) as u32 & !1;
    let disp_h = (b - t).max(2) as u32 & !1;
    let (tw, th) = st.target.unwrap_or((disp_w, disp_h));
    let surfaces = (min_surfaces + 4).clamp(8, 32);
    let key = [codec, cw, ch, bit_depth_m8, tw, th];
    if st.seq_key == Some(key) && !st.decoder.is_null() {
        return surfaces as c_int;
    }
    if !st.decoder.is_null() {
        // SAFETY: our decoder; a new sequence replaces it.
        unsafe { (st.api.cuvidDestroyDecoder)(st.decoder) };
        st.decoder = std::ptr::null_mut();
    }
    let mut c = vec![0u8; ci::SIZE];
    put_ul(&mut c, ci::WIDTH, cw as u64);
    put_ul(&mut c, ci::HEIGHT, ch as u64);
    put_ul(&mut c, ci::NUM_DECODE_SURFACES, surfaces as u64);
    put32(&mut c, ci::CODEC, codec);
    put32(&mut c, ci::CHROMA, CHROMA_420);
    put_ul(&mut c, ci::CREATION_FLAGS, CREATE_PREFER_CUVID as u64);
    put_ul(&mut c, ci::BIT_DEPTH_MINUS8, bit_depth_m8 as u64);
    put_ul(&mut c, ci::MAX_WIDTH, cw as u64);
    put_ul(&mut c, ci::MAX_HEIGHT, ch as u64);
    for (i, v) in [l, t, r, b].iter().enumerate() {
        c[ci::DISPLAY_AREA + i * 2..ci::DISPLAY_AREA + i * 2 + 2].copy_from_slice(&(*v as i16).to_ne_bytes());
    }
    put32(&mut c, ci::OUTPUT_FORMAT, if bit_depth_m8 > 0 { SURFACE_P016 } else { SURFACE_NV12 });
    put32(&mut c, ci::DEINTERLACE, if progressive { DEINTERLACE_WEAVE } else { DEINTERLACE_ADAPTIVE });
    put_ul(&mut c, ci::TARGET_WIDTH, tw as u64);
    put_ul(&mut c, ci::TARGET_HEIGHT, th as u64);
    put_ul(&mut c, ci::NUM_OUTPUT_SURFACES, 2);
    let mut dec = std::ptr::null_mut();
    // SAFETY: valid create info; the CUDA context is current (we are inside ParseVideoData).
    let r = unsafe { (st.api.cuvidCreateDecoder)(&mut dec, c.as_mut_ptr() as *mut c_void) };
    if r != 0 || dec.is_null() {
        st.error = Some(format!("cuvidCreateDecoder failed ({r}) for {cw}x{ch}"));
        return 0;
    }
    st.decoder = dec;
    st.codec = codec;
    st.seq_key = Some(key);
    st.out = Some((tw, th, bit_depth_m8 > 0));
    surfaces as c_int
}

extern "system" fn on_decode(user: *mut c_void, pic: *mut c_void) -> c_int {
    // SAFETY: `user` is our State; `pic` a CUVIDPICPARAMS from the parser.
    let st = unsafe { &mut *(user as *mut State) };
    if st.decoder.is_null() {
        return 0;
    }
    let r = unsafe { (st.api.cuvidDecodePicture)(st.decoder, pic) };
    if r != 0 {
        st.error = Some(format!("cuvidDecodePicture failed ({r})"));
        return 0;
    }
    1
}

extern "system" fn on_display(user: *mut c_void, disp: *mut c_void) -> c_int {
    // SAFETY: `user` is our State; `disp` a CUVIDPARSERDISPINFO or null at EOS.
    let st = unsafe { &mut *(user as *mut State) };
    if disp.is_null() {
        return 1;
    }
    let d = unsafe { std::slice::from_raw_parts(disp as *const u8, 24) };
    let idx = i32::from_ne_bytes([d[0], d[1], d[2], d[3]]);
    let mut ts = [0u8; 8];
    ts.copy_from_slice(&d[16..24]);
    st.ready.push_back((idx, i64::from_ne_bytes(ts)));
    1
}

/// One hardware video decoder (parser + decoder) for a track.
pub struct NvDecoder {
    ctx: Arc<Context>,
    api: &'static Api,
    parser: *mut c_void,
    state: Box<State>,
    header: Option<Vec<u8>>,
    pub errors: u64,
}

// SAFETY: handles are used through `&mut self` with the context pushed.
unsafe impl Send for NvDecoder {}

impl NvDecoder {
    /// `target`: scale the output to this size in hardware (even dims).
    pub fn new(ctx: Arc<Context>, track: &TrackInfo, target: Option<(u32, u32)>) -> Result<NvDecoder, String> {
        let api = api()?;
        let codec = cuvid_codec(track.codec).ok_or("NVDEC: codec not supported")?;
        let mut state = Box::new(State { api, decoder: std::ptr::null_mut(), codec, target, out: None, seq_key: None, ready: VecDeque::new(), error: None });
        let mut pp = vec![0u8; 136];
        put32(&mut pp, 0, codec);
        put32(&mut pp, 4, 1); // ulMaxNumDecodeSurfaces: updated by the sequence callback
        put32(&mut pp, 8, track.timescale.max(1)); // ulClockRate
        put32(&mut pp, 12, 100); // ulErrorThreshold: output pictures with any corruption
        put32(&mut pp, 16, 1); // ulMaxDisplayDelay
        put64(&mut pp, 40, &mut *state as *mut State as u64);
        put64(&mut pp, 48, on_sequence as *const () as u64);
        put64(&mut pp, 56, on_decode as *const () as u64);
        put64(&mut pp, 64, on_display as *const () as u64);
        let mut parser = std::ptr::null_mut();
        let r = ctx.with(|_| unsafe { (api.cuvidCreateVideoParser)(&mut parser, pp.as_mut_ptr() as *mut c_void) })?;
        if r != 0 || parser.is_null() {
            return Err(format!("cuvidCreateVideoParser failed ({r})"));
        }
        let header = track.codec_private.as_deref().map(|rec| sm_media::codec::record_to_annexb(track.codec, rec)).filter(|h| !h.is_empty());
        Ok(NvDecoder { ctx, api, parser, state, header, errors: 0 })
    }

    fn parse(&mut self, data: &[u8], ts: Option<i64>, eos: bool) -> Result<(), String> {
        let mut p = vec![0u8; pk::SIZE];
        let mut flags = 0u32;
        if eos {
            flags |= PKT_ENDOFSTREAM;
        }
        if ts.is_some() {
            flags |= PKT_TIMESTAMP;
        }
        put_ul(&mut p, pk::FLAGS, flags as u64);
        put_ul(&mut p, pk::PAYLOAD_SIZE, data.len() as u64);
        put64(&mut p, pk::PAYLOAD, if data.is_empty() { 0 } else { data.as_ptr() as u64 });
        put64(&mut p, pk::TIMESTAMP, ts.unwrap_or(0) as u64);
        let (api, parser) = (self.api, self.parser);
        let r = self.ctx.with(|_| unsafe { (api.cuvidParseVideoData)(parser, p.as_mut_ptr() as *mut c_void) })?;
        if let Some(e) = self.state.error.take() {
            self.errors += 1;
            if self.state.decoder.is_null() {
                return Err(e);
            }
        }
        if r != 0 {
            self.errors += 1;
        }
        Ok(())
    }

    /// Feed one Annex B packet (decode order).
    pub fn push(&mut self, pkt: &Packet) -> Result<(), String> {
        if pkt.data.is_empty() {
            return Ok(());
        }
        match self.header.take() {
            Some(mut h) => {
                h.extend_from_slice(&pkt.data);
                self.parse(&h, Some(pkt.pts), false)
            }
            None => self.parse(&pkt.data, Some(pkt.pts), false),
        }
    }

    /// End of stream: every remaining picture becomes ready.
    pub fn finish(&mut self) -> Result<(), String> {
        self.parse(&[], None, true)
    }

    pub fn has_ready(&self) -> bool {
        !self.state.ready.is_empty()
    }

    /// Map the next ready picture, run `f` on it and its timestamp (with
    /// the CUDA context current) and unmap it.
    pub fn with_next<T>(&mut self, f: impl FnOnce(&GpuPic, i64) -> T) -> Option<Result<T, String>> {
        let (idx, ts) = self.state.ready.pop_front()?;
        let Some((w, h, ten_bit)) = self.state.out else { return Some(Err("NVDEC: no sequence".into())) };
        let dec = self.state.decoder;
        let api = self.api;
        let r = self.ctx.with(|_| unsafe {
            let mut proc_params = [0u8; 264];
            put32(&mut proc_params, 0, 1); // progressive_frame
            let (mut ptr, mut pitch) = (0u64, 0u32);
            let r = (api.cuvidMapVideoFrame64)(dec, idx, &mut ptr, &mut pitch, proc_params.as_mut_ptr() as *mut c_void);
            if r != 0 {
                return Err(format!("cuvidMapVideoFrame failed ({r})"));
            }
            let pic = GpuPic { ptr, pitch, width: w, height: h, chroma_rows: (h + 1) & !1, ten_bit };
            let out = f(&pic, ts);
            (api.cuvidUnmapVideoFrame64)(dec, ptr);
            Ok(out)
        });
        Some(match r {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) | Err(e) => Err(e),
        })
    }

    /// Copy a mapped picture to system memory as I420 8-bit (P016 is
    /// reduced to 8 bits). Context must be current (inside `with_next`).
    pub fn download(pic: &GpuPic) -> Result<super::HostPic, String> {
        let api = cuda::api()?;
        let (w, h) = (pic.width as usize, pic.height as usize);
        let bpp = if pic.ten_bit { 2 } else { 1 };
        let row = w * bpp;
        let mut y = vec![0u8; row * h];
        let ch = h.div_ceil(2);
        let mut uv = vec![0u8; row.div_ceil(2 * bpp) * 2 * bpp * ch];
        let uv_row = uv.len() / ch.max(1);
        cuda::copy_2d(api, (true, pic.ptr, pic.pitch as usize), (false, y.as_mut_ptr() as u64, row), row, h)?;
        cuda::copy_2d(api, (true, pic.ptr + pic.pitch as u64 * pic.chroma_rows as u64, pic.pitch as usize), (false, uv.as_mut_ptr() as u64, uv_row), uv_row.min(pic.pitch as usize), ch)?;
        let cw = w.div_ceil(2);
        let (mut u, mut v) = (vec![0u8; cw * ch], vec![0u8; cw * ch]);
        let y8: Vec<u8> = if pic.ten_bit { y.chunks_exact(2).map(|s| u16::from_ne_bytes([s[0], s[1]]).wrapping_shr(8) as u8).collect() } else { y };
        for r in 0..ch {
            for c in 0..cw {
                let o = r * uv_row + c * 2 * bpp;
                if pic.ten_bit {
                    u[r * cw + c] = uv[o + 1];
                    v[r * cw + c] = uv[o + 3];
                } else {
                    u[r * cw + c] = uv[o];
                    v[r * cw + c] = uv[o + 1];
                }
            }
        }
        Ok(super::HostPic { width: pic.width, height: pic.height, y: y8, u, v })
    }
}

impl Drop for NvDecoder {
    fn drop(&mut self) {
        let (api, parser, dec) = (self.api, self.parser, self.state.decoder);
        let _ = self.ctx.with(|_| unsafe {
            (api.cuvidDestroyVideoParser)(parser);
            if !dec.is_null() {
                (api.cuvidDestroyDecoder)(dec);
            }
        });
    }
}
