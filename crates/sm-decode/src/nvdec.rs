//! NVIDIA NVDEC hardware decoding (H.264, HEVC), loaded at run time.
//!
//! nvcuvid / nvcuda are opened with `libloading` the first time a GPU
//! decoder is asked for; nothing is linked at build time, and a machine
//! without an NVIDIA driver simply reports [`available`] = false and keeps
//! decoding on the CPU.
//!
//! Decoding goes through the CUVID parser: Annex B in, pictures in display
//! order out, each carrying the tag passed in as its timestamp. The decoder
//! scales on the GPU (`ulTargetWidth/Height`) when a smaller output is
//! wanted, so only preview-sized NV12 crosses the bus.

#![allow(non_snake_case, non_camel_case_types)]

use crate::error::{Error, Result};
use crate::frame::YuvFrame;
use sm_media::Codec;
use std::ffi::c_void;
use std::os::raw::{c_int, c_uint, c_ulong};
use std::sync::OnceLock;

type CUresult = c_int;
type CUdevice = c_int;
type CUcontext = *mut c_void;
type CUdeviceptr = u64;
type CUvideoparser = *mut c_void;
type CUvideodecoder = *mut c_void;

const CODEC_H264: c_int = 4;
const CODEC_HEVC: c_int = 8;
const CHROMA_420: c_int = 1;
const SURFACE_NV12: c_int = 0;
const SURFACE_P016: c_int = 1;
const CREATE_PREFER_CUVID: c_ulong = 4;
const PKT_ENDOFSTREAM: c_ulong = 1;
const PKT_TIMESTAMP: c_ulong = 2;
const PKT_DISCONTINUITY: c_ulong = 4;

#[repr(C)]
struct ParserParams {
    CodecType: c_int,
    ulMaxNumDecodeSurfaces: c_uint,
    ulClockRate: c_uint,
    ulErrorThreshold: c_uint,
    ulMaxDisplayDelay: c_uint,
    uReserved1: [c_uint; 5],
    pUserData: *mut c_void,
    pfnSequenceCallback: Option<unsafe extern "system" fn(*mut c_void, *mut VideoFormat) -> c_int>,
    pfnDecodePicture: Option<unsafe extern "system" fn(*mut c_void, *mut c_void) -> c_int>,
    pfnDisplayPicture: Option<unsafe extern "system" fn(*mut c_void, *mut DispInfo) -> c_int>,
    pvReserved2: [*mut c_void; 7],
    pExtVideoInfo: *mut c_void,
}

#[repr(C)]
struct SourcePacket {
    flags: c_ulong,
    payload_size: c_ulong,
    payload: *const u8,
    timestamp: i64,
}

#[repr(C)]
struct VideoFormat {
    codec: c_int,
    frame_rate: [c_uint; 2],
    progressive_sequence: u8,
    bit_depth_luma_minus8: u8,
    bit_depth_chroma_minus8: u8,
    min_num_decode_surfaces: u8,
    coded_width: c_uint,
    coded_height: c_uint,
    display_area: [c_int; 4], // left top right bottom
    chroma_format: c_int,
    bitrate: c_uint,
    display_aspect_ratio: [c_int; 2],
    video_signal: [u8; 4], // bits: format(3) full_range(1); primaries, transfer, matrix
    seqhdr_data_length: c_uint,
}

#[repr(C)]
struct DecodeCreateInfo {
    ulWidth: c_ulong,
    ulHeight: c_ulong,
    ulNumDecodeSurfaces: c_ulong,
    CodecType: c_int,
    ChromaFormat: c_int,
    ulCreationFlags: c_ulong,
    bitDepthMinus8: c_ulong,
    ulIntraDecodeOnly: c_ulong,
    ulMaxWidth: c_ulong,
    ulMaxHeight: c_ulong,
    Reserved1: c_ulong,
    display_area: [i16; 4],
    OutputFormat: c_int,
    DeinterlaceMode: c_int,
    ulTargetWidth: c_ulong,
    ulTargetHeight: c_ulong,
    ulNumOutputSurfaces: c_ulong,
    vidLock: *mut c_void,
    target_rect: [i16; 4],
    Reserved2: [c_ulong; 5],
}

#[repr(C)]
struct DispInfo {
    picture_index: c_int,
    progressive_frame: c_int,
    top_field_first: c_int,
    repeat_first_field: c_int,
    timestamp: i64,
}

#[repr(C)]
struct ProcParams {
    progressive_frame: c_int,
    second_field: c_int,
    top_field_first: c_int,
    unpaired_field: c_int,
    reserved_flags: c_uint,
    reserved_zero: c_uint,
    raw_input_dptr: u64,
    raw_input_pitch: c_uint,
    raw_input_format: c_uint,
    raw_output_dptr: u64,
    raw_output_pitch: c_uint,
    Reserved1: c_uint,
    output_stream: *mut c_void,
    // Larger than any SDK's tail; the driver only reads, zeros are valid.
    Reserved: [c_uint; 64],
    Reserved2: [*mut c_void; 8],
}

#[repr(C)]
struct Memcpy2D {
    srcXInBytes: usize,
    srcY: usize,
    srcMemoryType: c_int,
    srcHost: *const c_void,
    srcDevice: CUdeviceptr,
    srcArray: *mut c_void,
    srcPitch: usize,
    dstXInBytes: usize,
    dstY: usize,
    dstMemoryType: c_int,
    dstHost: *mut c_void,
    dstDevice: CUdeviceptr,
    dstArray: *mut c_void,
    dstPitch: usize,
    WidthInBytes: usize,
    Height: usize,
}

struct Api {
    _cuda: libloading::Library,
    _cuvid: libloading::Library,
    cuCtxPushCurrent: unsafe extern "system" fn(CUcontext) -> CUresult,
    cuCtxPopCurrent: unsafe extern "system" fn(*mut CUcontext) -> CUresult,
    cuMemcpy2D: unsafe extern "system" fn(*const Memcpy2D) -> CUresult,
    cuvidCreateVideoParser: unsafe extern "system" fn(*mut CUvideoparser, *mut ParserParams) -> CUresult,
    cuvidParseVideoData: unsafe extern "system" fn(CUvideoparser, *mut SourcePacket) -> CUresult,
    cuvidDestroyVideoParser: unsafe extern "system" fn(CUvideoparser) -> CUresult,
    cuvidCreateDecoder: unsafe extern "system" fn(*mut CUvideodecoder, *mut DecodeCreateInfo) -> CUresult,
    cuvidDestroyDecoder: unsafe extern "system" fn(CUvideodecoder) -> CUresult,
    cuvidDecodePicture: unsafe extern "system" fn(CUvideodecoder, *mut c_void) -> CUresult,
    cuvidMapVideoFrame64: unsafe extern "system" fn(CUvideodecoder, c_int, *mut u64, *mut c_uint, *mut ProcParams) -> CUresult,
    cuvidUnmapVideoFrame64: unsafe extern "system" fn(CUvideodecoder, u64) -> CUresult,
    /// The device's primary context, shared by every decoder.
    ctx: CUcontext,
}

// SAFETY: function pointers and the primary context handle are valid
// process-wide; CUDA contexts may be made current on any thread.
unsafe impl Send for Api {}
unsafe impl Sync for Api {}

#[cfg(windows)]
const LIBS: (&str, &str) = ("nvcuda.dll", "nvcuvid.dll");
#[cfg(not(windows))]
const LIBS: (&str, &str) = ("libcuda.so.1", "libnvcuvid.so.1");

fn load() -> std::result::Result<Api, String> {
    // SAFETY: loading the NVIDIA driver libraries runs their initialisers,
    // which is what every CUDA program does; symbols are looked up by
    // their documented names and signatures.
    unsafe {
        let cuda = libloading::Library::new(LIBS.0).map_err(|e| format!("{}: {e}", LIBS.0))?;
        let cuvid = libloading::Library::new(LIBS.1).map_err(|e| format!("{}: {e}", LIBS.1))?;
        macro_rules! sym {
            ($lib:expr, $name:literal) => {
                *$lib.get($name).map_err(|e| format!("{}: {e}", String::from_utf8_lossy($name)))?
            };
        }
        let cuInit: unsafe extern "system" fn(c_uint) -> CUresult = sym!(cuda, b"cuInit\0");
        let cuDeviceGetCount: unsafe extern "system" fn(*mut c_int) -> CUresult = sym!(cuda, b"cuDeviceGetCount\0");
        let cuDeviceGet: unsafe extern "system" fn(*mut CUdevice, c_int) -> CUresult = sym!(cuda, b"cuDeviceGet\0");
        let cuDevicePrimaryCtxRetain: unsafe extern "system" fn(*mut CUcontext, CUdevice) -> CUresult = sym!(cuda, b"cuDevicePrimaryCtxRetain\0");
        if cuInit(0) != 0 {
            return Err("cuInit failed".into());
        }
        let mut n = 0;
        if cuDeviceGetCount(&mut n) != 0 || n < 1 {
            return Err("no CUDA device".into());
        }
        let mut dev = 0;
        if cuDeviceGet(&mut dev, 0) != 0 {
            return Err("cuDeviceGet failed".into());
        }
        let mut ctx = std::ptr::null_mut();
        if cuDevicePrimaryCtxRetain(&mut ctx, dev) != 0 || ctx.is_null() {
            return Err("no CUDA context".into());
        }
        Ok(Api {
            cuCtxPushCurrent: sym!(cuda, b"cuCtxPushCurrent_v2\0"),
            cuCtxPopCurrent: sym!(cuda, b"cuCtxPopCurrent_v2\0"),
            cuMemcpy2D: sym!(cuda, b"cuMemcpy2D_v2\0"),
            cuvidCreateVideoParser: sym!(cuvid, b"cuvidCreateVideoParser\0"),
            cuvidParseVideoData: sym!(cuvid, b"cuvidParseVideoData\0"),
            cuvidDestroyVideoParser: sym!(cuvid, b"cuvidDestroyVideoParser\0"),
            cuvidCreateDecoder: sym!(cuvid, b"cuvidCreateDecoder\0"),
            cuvidDestroyDecoder: sym!(cuvid, b"cuvidDestroyDecoder\0"),
            cuvidDecodePicture: sym!(cuvid, b"cuvidDecodePicture\0"),
            cuvidMapVideoFrame64: sym!(cuvid, b"cuvidMapVideoFrame64\0"),
            cuvidUnmapVideoFrame64: sym!(cuvid, b"cuvidUnmapVideoFrame64\0"),
            ctx,
            _cuda: cuda,
            _cuvid: cuvid,
        })
    }
}

static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();

fn api() -> std::result::Result<&'static Api, &'static str> {
    match API.get_or_init(|| {
        let r = std::panic::catch_unwind(load).unwrap_or_else(|_| Err("panic while loading".into()));
        match &r {
            Ok(_) => tracing::info!(target: "sm_decode", "NVDEC available"),
            Err(e) => tracing::debug!(target: "sm_decode", "NVDEC unavailable: {e}"),
        }
        r
    }) {
        Ok(a) => Ok(a),
        Err(e) => Err(e.as_str()),
    }
}

/// True when the NVIDIA driver and a CUDA device are present.
pub fn available() -> bool {
    api().is_ok()
}

/// Why NVDEC is not available (`None` when it is).
pub fn unavailable_reason() -> Option<String> {
    api().err().map(str::to_string)
}

/// Pushes the shared context for the scope.
struct CtxGuard(&'static Api);
impl CtxGuard {
    fn new(api: &'static Api) -> Self {
        // SAFETY: the primary context lives for the process.
        unsafe { (api.cuCtxPushCurrent)(api.ctx) };
        Self(api)
    }
}
impl Drop for CtxGuard {
    fn drop(&mut self) {
        let mut c = std::ptr::null_mut();
        // SAFETY: pops what `new` pushed on this thread.
        unsafe { (self.0.cuCtxPopCurrent)(&mut c) };
    }
}

/// Parser callback state (boxed: the parser keeps a pointer to it).
struct State {
    api: &'static Api,
    codec: c_int,
    decoder: CUvideodecoder,
    /// (coded w, h, bit depth) of the current decoder.
    config: Option<(u32, u32, u8)>,
    /// Display size (cropped) and output size (GPU-scaled).
    display: (u32, u32),
    output: (u32, u32),
    max_width: Option<u32>,
    full_range: bool,
    matrix: u8,
    deep: bool,
    out: Vec<(Option<u64>, YuvFrame)>,
    error: Option<String>,
    host: Vec<u8>,
}

unsafe extern "system" fn on_sequence(user: *mut c_void, fmt: *mut VideoFormat) -> c_int {
    // SAFETY: `user` is the boxed State registered with the parser and
    // `fmt` is valid for the callback (CUVID contract).
    let (s, f) = unsafe { (&mut *(user as *mut State), &*fmt) };
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.sequence(f)));
    match r {
        Ok(Ok(n)) => n,
        Ok(Err(e)) => {
            s.error = Some(e);
            0
        }
        Err(_) => {
            s.error = Some("panic in sequence callback".into());
            0
        }
    }
}

unsafe extern "system" fn on_decode(user: *mut c_void, pic: *mut c_void) -> c_int {
    // SAFETY: as above.
    let s = unsafe { &mut *(user as *mut State) };
    if s.decoder.is_null() {
        return 0;
    }
    // SAFETY: the picture parameters come straight from the parser.
    let r = unsafe { (s.api.cuvidDecodePicture)(s.decoder, pic) };
    if r != 0 {
        s.error = Some(format!("cuvidDecodePicture {r}"));
        return 0;
    }
    1
}

unsafe extern "system" fn on_display(user: *mut c_void, info: *mut DispInfo) -> c_int {
    // SAFETY: as above.
    let (s, d) = unsafe { (&mut *(user as *mut State), &*info) };
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.display(d))) {
        Ok(Ok(())) => 1,
        Ok(Err(e)) => {
            s.error = Some(e);
            1 // keep the parser going; this picture is lost
        }
        Err(_) => 0,
    }
}

impl State {
    fn sequence(&mut self, f: &VideoFormat) -> std::result::Result<c_int, String> {
        if f.chroma_format != CHROMA_420 {
            return Err("NVDEC path handles 4:2:0 only".into());
        }
        let depth = f.bit_depth_luma_minus8;
        let surfaces = (f.min_num_decode_surfaces as c_ulong + 4).max(8);
        let (cw, ch) = (f.coded_width, f.coded_height);
        let [l, t, r, b] = f.display_area;
        let dw = (r - l).max(2) as u32;
        let dh = (b - t).max(2) as u32;
        self.full_range = f.video_signal[0] & 0x08 != 0;
        self.matrix = f.video_signal[3];
        if self.config == Some((cw, ch, depth)) && self.display == (dw, dh) {
            return Ok(surfaces as c_int);
        }
        if !self.decoder.is_null() {
            // SAFETY: decoder created by us, no frame mapped.
            unsafe { (self.api.cuvidDestroyDecoder)(self.decoder) };
            self.decoder = std::ptr::null_mut();
        }
        let (ow, oh) = match self.max_width {
            Some(mw) if mw < dw => crate::frame::fit_width(dw, dh, mw),
            _ => (dw & !1, dh & !1),
        };
        self.deep = depth > 0;
        let mut ci = DecodeCreateInfo {
            ulWidth: cw as c_ulong,
            ulHeight: ch as c_ulong,
            ulNumDecodeSurfaces: surfaces,
            CodecType: self.codec,
            ChromaFormat: CHROMA_420,
            ulCreationFlags: CREATE_PREFER_CUVID,
            bitDepthMinus8: depth as c_ulong,
            ulIntraDecodeOnly: 0,
            ulMaxWidth: cw as c_ulong,
            ulMaxHeight: ch as c_ulong,
            Reserved1: 0,
            display_area: [l as i16, t as i16, r as i16, b as i16],
            OutputFormat: if self.deep { SURFACE_P016 } else { SURFACE_NV12 },
            DeinterlaceMode: if f.progressive_sequence != 0 { 0 } else { 2 },
            ulTargetWidth: ow as c_ulong,
            ulTargetHeight: oh as c_ulong,
            ulNumOutputSurfaces: 2,
            vidLock: std::ptr::null_mut(),
            target_rect: [0; 4],
            Reserved2: [0; 5],
        };
        let mut dec = std::ptr::null_mut();
        // SAFETY: valid create info; the context is current (CtxGuard).
        let r = unsafe { (self.api.cuvidCreateDecoder)(&mut dec, &mut ci) };
        if r != 0 || dec.is_null() {
            return Err(format!("cuvidCreateDecoder {r} ({cw}x{ch}, {} bit)", depth + 8));
        }
        self.decoder = dec;
        self.config = Some((cw, ch, depth));
        self.display = (dw, dh);
        self.output = (ow, oh);
        Ok(surfaces as c_int)
    }

    fn display(&mut self, d: &DispInfo) -> std::result::Result<(), String> {
        if self.decoder.is_null() {
            return Err("no decoder".into());
        }
        let mut pp: ProcParams = unsafe { std::mem::zeroed() };
        pp.progressive_frame = d.progressive_frame;
        pp.top_field_first = d.top_field_first;
        let (mut dev, mut pitch) = (0u64, 0u32);
        // SAFETY: picture index from the parser, out-pointers valid.
        let r = unsafe { (self.api.cuvidMapVideoFrame64)(self.decoder, d.picture_index, &mut dev, &mut pitch, &mut pp) };
        if r != 0 {
            return Err(format!("cuvidMapVideoFrame {r}"));
        }
        let (w, h) = self.output;
        let bps = if self.deep { 2 } else { 1 };
        let row = w as usize * bps;
        let rows = h as usize + (h as usize).div_ceil(2);
        self.host.resize(row * rows, 0);
        // NV12: luma rows, then interleaved chroma rows at `pitch * h`
        // (the surface height rounds h up to even).
        let surface_h = (h as usize + 1) & !1;
        let mut ok = true;
        for (plane, (src_off, dst_off, nrows)) in [(0usize, 0usize, h as usize), (pitch as usize * surface_h, row * h as usize, (h as usize).div_ceil(2))].into_iter().enumerate() {
            let _ = plane;
            let c = Memcpy2D {
                srcXInBytes: 0,
                srcY: 0,
                srcMemoryType: 2,
                srcHost: std::ptr::null(),
                srcDevice: dev + src_off as u64,
                srcArray: std::ptr::null_mut(),
                srcPitch: pitch as usize,
                dstXInBytes: 0,
                dstY: 0,
                dstMemoryType: 1,
                dstHost: self.host[dst_off..].as_mut_ptr().cast(),
                dstDevice: 0,
                dstArray: std::ptr::null_mut(),
                dstPitch: row,
                WidthInBytes: row,
                Height: nrows,
            };
            // SAFETY: source is the mapped surface, destination our buffer
            // of `row * rows` bytes.
            ok &= unsafe { (self.api.cuMemcpy2D)(&c) } == 0;
        }
        // SAFETY: unmap what we mapped.
        unsafe { (self.api.cuvidUnmapVideoFrame64)(self.decoder, dev) };
        if !ok {
            return Err("cuMemcpy2D failed".into());
        }
        let (cw, ch) = crate::frame::chroma_dims(w, h);
        let px = |i: usize| -> u8 { if self.deep { self.host[i * 2 + 1] } else { self.host[i] } };
        let mut y = Vec::with_capacity((w * h) as usize);
        for r in 0..h as usize {
            for c in 0..w as usize {
                y.push(px(r * w as usize + c));
            }
        }
        let base = h as usize * w as usize;
        let (mut u, mut v) = (Vec::with_capacity((cw * ch) as usize), Vec::with_capacity((cw * ch) as usize));
        for r in 0..ch as usize {
            for c in 0..cw as usize {
                let i = base + r * w as usize + c * 2;
                u.push(px(i));
                v.push(px((i + 1).min(base + r * w as usize + w as usize - 1)));
            }
        }
        let mut f = YuvFrame { width: w, height: h, y, u, v, color: Default::default(), pts: 0, time: 0.0, keyframe: false };
        f.color = crate::params::ColorInfo::from_h273(self.matrix, self.full_range);
        // Pictures arrive in display order, but the parser hands back the
        // packet timestamps in decode order on B-frame streams (measured
        // on H.264 and HEVC): the caller assigns the lowest pending pts.
        let _ = d.timestamp;
        self.out.push((None, f));
        Ok(())
    }
}

/// One NVDEC session.
pub(crate) struct NvDec {
    api: &'static Api,
    parser: CUvideoparser,
    state: Box<State>,
}

// SAFETY: the parser/decoder handles are owned by this value and used only
// through `&mut self`, always with the shared context pushed on the calling
// thread; CUVID objects have no thread affinity.
unsafe impl Send for NvDec {}

impl NvDec {
    pub fn new(codec: Codec, max_width: Option<u32>) -> Result<Self> {
        let api = api().map_err(|e| Error::unsupported(format!("NVDEC: {e}")))?;
        let codec = match codec {
            Codec::H264 => CODEC_H264,
            Codec::Hevc => CODEC_HEVC,
            c => return Err(Error::unsupported(format!("NVDEC: {c:?}"))),
        };
        let _ctx = CtxGuard::new(api);
        let mut state = Box::new(State {
            api,
            codec,
            decoder: std::ptr::null_mut(),
            config: None,
            display: (0, 0),
            output: (0, 0),
            max_width,
            full_range: false,
            matrix: 2,
            deep: false,
            out: Vec::new(),
            error: None,
            host: Vec::new(),
        });
        let mut pp = ParserParams {
            CodecType: codec,
            ulMaxNumDecodeSurfaces: 1,
            ulClockRate: 0,
            ulErrorThreshold: 100,
            // 0 is "low latency": pictures are displayed as soon as they are
            // decoded, i.e. in decode order on B-frame streams (measured).
            // A small queue lets the parser reorder into display order.
            ulMaxDisplayDelay: 4,
            uReserved1: [0; 5],
            pUserData: (&mut *state as *mut State).cast(),
            pfnSequenceCallback: Some(on_sequence),
            pfnDecodePicture: Some(on_decode),
            pfnDisplayPicture: Some(on_display),
            pvReserved2: [std::ptr::null_mut(); 7],
            pExtVideoInfo: std::ptr::null_mut(),
        };
        let mut parser = std::ptr::null_mut();
        // SAFETY: valid parameters; `state` outlives the parser (dropped after it).
        let r = unsafe { (api.cuvidCreateVideoParser)(&mut parser, &mut pp) };
        if r != 0 || parser.is_null() {
            return Err(Error::unsupported(format!("cuvidCreateVideoParser {r}")));
        }
        Ok(Self { api, parser, state })
    }

    fn feed(&mut self, data: &[u8], flags: c_ulong, ts: i64) -> Result<Vec<(Option<u64>, YuvFrame)>> {
        let _ctx = CtxGuard::new(self.api);
        let mut pkt = SourcePacket { flags, payload_size: data.len() as c_ulong, payload: if data.is_empty() { std::ptr::null() } else { data.as_ptr() }, timestamp: ts };
        self.state.error = None;
        // SAFETY: the parser is ours; the payload outlives the call
        // (callbacks run synchronously inside it).
        let r = unsafe { (self.api.cuvidParseVideoData)(self.parser, &mut pkt) };
        let out = std::mem::take(&mut self.state.out);
        if let Some(e) = self.state.error.take() {
            if out.is_empty() {
                return Err(Error::invalid(format!("nvdec: {e}")));
            }
        }
        if r != 0 && out.is_empty() {
            return Err(Error::invalid(format!("cuvidParseVideoData {r}")));
        }
        Ok(out)
    }
}

impl crate::codec::Backend for NvDec {
    fn decode(&mut self, data: &[u8], tag: u64) -> Result<Vec<(Option<u64>, YuvFrame)>> {
        self.feed(data, PKT_TIMESTAMP, tag as i64)
    }
    fn flush(&mut self) -> Result<Vec<(Option<u64>, YuvFrame)>> {
        self.feed(&[], PKT_ENDOFSTREAM, 0)
    }
    fn name(&self) -> &'static str {
        "gpu"
    }
}

impl NvDec {
    #[allow(dead_code)]
    pub fn discontinuity(&mut self) {
        let _ = self.feed(&[], PKT_DISCONTINUITY, 0);
    }
}

impl Drop for NvDec {
    fn drop(&mut self) {
        let _ctx = CtxGuard::new(self.api);
        // SAFETY: destroy the parser first (it calls back into `state`), then the decoder.
        unsafe {
            (self.api.cuvidDestroyVideoParser)(self.parser);
            if !self.state.decoder.is_null() {
                (self.api.cuvidDestroyDecoder)(self.state.decoder);
            }
        }
    }
}
