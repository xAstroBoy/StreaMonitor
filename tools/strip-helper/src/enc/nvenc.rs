//! NVIDIA NVENC through the Video Codec SDK API (13.0), loaded at run time
//! from `nvEncodeAPI64.dll` / `libnvidia-encode.so.1`. Nothing is linked.
//!
//! The SDK structures are large and versioned; they are handled here as
//! zeroed byte blocks of the SDK's exact size with the few fields we set
//! written at their offsets. Sizes, offsets and version words were taken
//! from `nvEncodeAPI.h` 13.0 with `offsetof` / `sizeof` (see the constants
//! below), not guessed.
//!
//! Encoder setup and rate control follow FFmpeg's `libavcodec/nvenc.c`
//! (LGPL-2.1-or-later) for `-c:v {h264,hevc}_nvenc -preset pN -rc vbr -cq Q
//! -bf 0` with FFmpeg's NVENC defaults (`-b 2M -g 250`): the preset
//! configuration is fetched with the tuning info for `pN` (high quality),
//! then GOP = 250, `frameIntervalP` = B-frames + 1, IDR period = GOP,
//! VBR with `targetQuality` = cq, `averageBitRate` = 2 Mb/s (FFmpeg's
//! default), multipass off, picture timing driven by the encoder (PTD).
//!
//! Input is always CUDA device memory: NVDEC pictures are copied device to
//! device into the registered input surface, system-memory pictures are
//! uploaded once. With B-frames off and synchronous mode every picture
//! returns its access unit immediately.

use super::cuda::{self, Context, DeviceBuffer};
use super::{EncodeParams, EncodedFrame, EncoderSpec, NvencCaps, Picture, Rc, VCodec, VideoEncoder, GOP};
use libloading::Library;
use std::ffi::{c_char, c_void};
use std::sync::{Arc, OnceLock};

// ── SDK 13.0 constants (verified with offsetof/sizeof against the header) ──

const API_VERSION: u32 = 0x0000_000D; // 13.0
const fn struct_ver(v: u32) -> u32 {
    API_VERSION | (v << 16) | (0x7 << 28)
}
const FUNCTION_LIST_VER: u32 = 0x7002_000D;
const OPEN_SESSION_EX_VER: u32 = 0x7001_000D;
const PRESET_CONFIG_VER: u32 = 0xF005_000D;
const CONFIG_VER: u32 = 0xF009_000D;
const INITIALIZE_PARAMS_VER: u32 = 0xF007_000D;
const CREATE_BITSTREAM_VER: u32 = 0x7001_000D;
const REGISTER_RESOURCE_VER: u32 = 0x7005_000D;
const MAP_INPUT_VER: u32 = 0x7004_000D;
const PIC_PARAMS_VER: u32 = 0xF007_000D;
const LOCK_BITSTREAM_VER: u32 = 0xF002_000D;
const SEQ_PARAM_VER: u32 = 0x7001_000D;
const _: () = assert!(struct_ver(2) == FUNCTION_LIST_VER && struct_ver(1) == OPEN_SESSION_EX_VER);

const SZ_FUNCTION_LIST: usize = 2552;
const SZ_OPEN_SESSION_EX: usize = 1552;
const SZ_PRESET_CONFIG: usize = 5128;
const SZ_INITIALIZE: usize = 1800;
const SZ_CREATE_BITSTREAM: usize = 776;
const SZ_REGISTER: usize = 1536;
const SZ_MAP: usize = 1544;
const SZ_PIC_PARAMS: usize = 3360;
const SZ_LOCK: usize = 1544;
const SZ_SEQ_PARAM: usize = 1544;

// NV_ENCODE_API_FUNCTION_LIST offsets
const F_GET_GUID_COUNT: usize = 16;
const F_GET_GUIDS: usize = 40;
const F_INITIALIZE: usize = 96;
const F_CREATE_BITSTREAM: usize = 120;
const F_DESTROY_BITSTREAM: usize = 128;
const F_ENCODE_PICTURE: usize = 136;
const F_LOCK_BITSTREAM: usize = 144;
const F_UNLOCK_BITSTREAM: usize = 152;
const F_GET_SEQ_PARAMS: usize = 184;
const F_MAP_INPUT: usize = 208;
const F_UNMAP_INPUT: usize = 216;
const F_DESTROY_ENCODER: usize = 224;
const F_OPEN_SESSION_EX: usize = 240;
const F_REGISTER: usize = 248;
const F_UNREGISTER: usize = 256;
const F_LAST_ERROR: usize = 304;
const F_PRESET_CONFIG_EX: usize = 320;

// NV_ENC_CONFIG (inside NV_ENC_PRESET_CONFIG at +8)
const PRESET_CFG: usize = 8;
const C_PROFILE: usize = 4;
const C_GOP: usize = 20;
const C_FRAME_INTERVAL_P: usize = 24;
const C_RC: usize = 40;
const RC_MODE: usize = 4;
const RC_AVG_BITRATE: usize = 20;
const RC_TARGET_QUALITY: usize = 88;
const RC_TARGET_QUALITY_LSB: usize = 89;
const RC_MULTIPASS: usize = 100;
const C_CODEC: usize = 168;
const H264_IDR_PERIOD: usize = 8;
const H264_OUTPUT_BIT_DEPTH: usize = 212;
const H264_INPUT_BIT_DEPTH: usize = 216;
const HEVC_IDR_PERIOD: usize = 20;
const HEVC_OUTPUT_BIT_DEPTH: usize = 200;
const HEVC_INPUT_BIT_DEPTH: usize = 204;

const RC_VBR: u32 = 1;
const TUNING_HIGH_QUALITY: u32 = 1;
const FMT_NV12: u32 = 1;
const FMT_YUV420_10BIT: u32 = 0x10000;
const RESOURCE_CUDADEVICEPTR: u32 = 1;
const DEVICE_TYPE_CUDA: u32 = 1;
const PIC_STRUCT_FRAME: u32 = 1;
const PIC_FLAG_EOS: u32 = 8;
const PIC_TYPE_I: u32 = 2;
const PIC_TYPE_IDR: u32 = 3;
const ERR_NEED_MORE_INPUT: i32 = 0x11;
/// FFmpeg's NVENC default `-b` (2 Mb/s); see `nvenc.c` `defaults[]`.
const FFMPEG_DEFAULT_BITRATE: u32 = 2_000_000;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Guid(u32, u16, u16, [u8; 8]);

const CODEC_H264: Guid = Guid(0x6bc82762, 0x4e63, 0x4ca4, [0xaa, 0x85, 0x1e, 0x50, 0xf3, 0x21, 0xf6, 0xbf]);
const CODEC_HEVC: Guid = Guid(0x790cdc88, 0x4522, 0x4d7b, [0x94, 0x25, 0xbd, 0xa9, 0x97, 0x5f, 0x76, 0x03]);
const CODEC_AV1: Guid = Guid(0x0a352289, 0x0aa7, 0x4759, [0x86, 0x2d, 0x5d, 0x15, 0xcd, 0x16, 0xd2, 0x54]);
const PRESET_P4: Guid = Guid(0x90a7b826, 0xdf06, 0x4862, [0xb9, 0xd2, 0xcd, 0x6d, 0x73, 0xa0, 0x86, 0x81]);
const PRESET_P5: Guid = Guid(0x21c6e6b4, 0x297a, 0x4cba, [0x99, 0x8f, 0xb6, 0xcb, 0xde, 0x72, 0xad, 0xe3]);
const H264_PROFILE_MAIN: Guid = Guid(0x60b5c1d4, 0x67fe, 0x4790, [0x94, 0xd5, 0xc4, 0x72, 0x6d, 0x7b, 0x6e, 0x6d]);
const HEVC_PROFILE_MAIN: Guid = Guid(0xb514c39a, 0xb55b, 0x40fa, [0x87, 0x8f, 0xf1, 0x25, 0x3b, 0x4d, 0xfd, 0xec]);
const HEVC_PROFILE_MAIN10: Guid = Guid(0xfa4d2b6c, 0x3a5b, 0x411a, [0x80, 0x18, 0x0a, 0x3f, 0x5e, 0x3c, 0x9b, 0xe5]);

fn preset_guid(n: u8) -> Guid {
    match n {
        4 => PRESET_P4,
        _ => PRESET_P5,
    }
}

// ── Byte-block helpers ──────────────────────────────────────────────────────

/// A zeroed, 8-byte aligned block for one SDK structure.
struct Block(Vec<u64>);

impl Block {
    fn new(size: usize, version: u32) -> Block {
        let mut b = Block(vec![0u64; size.div_ceil(8)]);
        b.u32(0, version);
        b
    }
    fn ptr(&mut self) -> *mut c_void {
        self.0.as_mut_ptr() as *mut c_void
    }
    fn bytes(&mut self) -> &mut [u8] {
        let len = self.0.len() * 8;
        // SAFETY: u64 storage reinterpreted as bytes, same length.
        unsafe { std::slice::from_raw_parts_mut(self.0.as_mut_ptr() as *mut u8, len) }
    }
    fn u32(&mut self, off: usize, v: u32) {
        self.bytes()[off..off + 4].copy_from_slice(&v.to_ne_bytes());
    }
    fn u8(&mut self, off: usize, v: u8) {
        self.bytes()[off] = v;
    }
    fn u64(&mut self, off: usize, v: u64) {
        self.bytes()[off..off + 8].copy_from_slice(&v.to_ne_bytes());
    }
    fn guid(&mut self, off: usize, g: Guid) {
        // SAFETY: Guid is repr(C), 16 bytes.
        let raw: [u8; 16] = unsafe { std::mem::transmute(g) };
        self.bytes()[off..off + 16].copy_from_slice(&raw);
    }
    fn get_u32(&mut self, off: usize) -> u32 {
        let b = self.bytes();
        u32::from_ne_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
    }
    fn get_u64(&mut self, off: usize) -> u64 {
        let b = self.bytes();
        let mut a = [0u8; 8];
        a.copy_from_slice(&b[off..off + 8]);
        u64::from_ne_bytes(a)
    }
}

// ── Library ────────────────────────────────────────────────────────────────

type Status = i32;
type FnEnc1 = unsafe extern "system" fn(*mut c_void, *mut c_void) -> Status;

struct Lib {
    _lib: Library,
    list: Vec<u64>,
}

// SAFETY: the function table is immutable after creation.
unsafe impl Send for Lib {}
unsafe impl Sync for Lib {}

#[cfg(windows)]
const LIB: &str = "nvEncodeAPI64.dll";
#[cfg(not(windows))]
const LIB: &str = "libnvidia-encode.so.1";

impl Lib {
    fn load() -> Result<Lib, String> {
        // SAFETY: NVIDIA's encoder library; entry points per the SDK.
        unsafe {
            let lib = Library::new(LIB).map_err(|e| format!("NVENC driver library not found ({LIB}): {e}"))?;
            let max: libloading::Symbol<unsafe extern "system" fn(*mut u32) -> Status> =
                lib.get(b"NvEncodeAPIGetMaxSupportedVersion\0").map_err(|e| e.to_string())?;
            let mut v = 0u32;
            if max(&mut v) != 0 {
                return Err("NvEncodeAPIGetMaxSupportedVersion failed".into());
            }
            if v < (13 << 4) {
                return Err(format!("driver supports NVENC API {}.{}, 13.0 is required (update the NVIDIA driver)", v >> 4, v & 15));
            }
            let create: libloading::Symbol<unsafe extern "system" fn(*mut c_void) -> Status> =
                lib.get(b"NvEncodeAPICreateInstance\0").map_err(|e| e.to_string())?;
            let mut list = vec![0u64; SZ_FUNCTION_LIST / 8];
            (list.as_mut_ptr() as *mut u32).write(FUNCTION_LIST_VER);
            let r = create(list.as_mut_ptr() as *mut c_void);
            if r != 0 {
                return Err(format!("NvEncodeAPICreateInstance failed ({r})"));
            }
            drop(create);
            drop(max);
            Ok(Lib { _lib: lib, list })
        }
    }

    fn f(&self, off: usize) -> Result<usize, String> {
        let p = self.list[off / 8] as usize;
        if p == 0 {
            Err(format!("NVENC function at {off} missing"))
        } else {
            Ok(p)
        }
    }

    fn f1(&self, off: usize) -> Result<FnEnc1, String> {
        // SAFETY: entries at these offsets have the (encoder, struct*) shape.
        Ok(unsafe { std::mem::transmute::<usize, FnEnc1>(self.f(off)?) })
    }
}

fn lib() -> Result<&'static Lib, String> {
    static L: OnceLock<Result<Lib, String>> = OnceLock::new();
    L.get_or_init(Lib::load).as_ref().map_err(|e| e.clone())
}

/// An open NVENC session.
struct Session {
    lib: &'static Lib,
    enc: *mut c_void,
}

impl Session {
    fn open(ctx: &Context) -> Result<Session, String> {
        let lib = lib()?;
        let mut p = Block::new(SZ_OPEN_SESSION_EX, OPEN_SESSION_EX_VER);
        p.u32(4, DEVICE_TYPE_CUDA);
        p.u64(8, ctx.raw() as u64);
        p.u32(24, API_VERSION);
        let mut enc: *mut c_void = std::ptr::null_mut();
        let open: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Status =
            unsafe { std::mem::transmute(lib.f(F_OPEN_SESSION_EX)?) };
        let r = ctx.with(|_| unsafe { open(p.ptr(), &mut enc) })?;
        if r != 0 || enc.is_null() {
            return Err(format!("nvEncOpenEncodeSessionEx failed ({r}): no free NVENC session or unsupported GPU"));
        }
        Ok(Session { lib, enc })
    }

    fn last_error(&self) -> String {
        let Ok(f) = self.lib.f(F_LAST_ERROR) else { return String::new() };
        // SAFETY: returns a NUL-terminated string owned by the driver.
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> *const c_char = std::mem::transmute(f);
            let s = f(self.enc);
            if s.is_null() {
                String::new()
            } else {
                std::ffi::CStr::from_ptr(s).to_string_lossy().into_owned()
            }
        }
    }

    fn err(&self, what: &str, r: Status) -> String {
        let e = self.last_error();
        if e.is_empty() {
            format!("{what} failed (NVENC status {r})")
        } else {
            format!("{what} failed (NVENC status {r}: {e})")
        }
    }

    fn codec_guids(&self) -> Result<Vec<Guid>, String> {
        // SAFETY: SDK signatures.
        unsafe {
            let count: unsafe extern "system" fn(*mut c_void, *mut u32) -> Status = std::mem::transmute(self.lib.f(F_GET_GUID_COUNT)?);
            let guids: unsafe extern "system" fn(*mut c_void, *mut Guid, u32, *mut u32) -> Status = std::mem::transmute(self.lib.f(F_GET_GUIDS)?);
            let mut n = 0;
            let r = count(self.enc, &mut n);
            if r != 0 {
                return Err(self.err("nvEncGetEncodeGUIDCount", r));
            }
            let mut v = vec![Guid(0, 0, 0, [0; 8]); n as usize];
            let mut got = 0;
            let r = guids(self.enc, v.as_mut_ptr(), n, &mut got);
            if r != 0 {
                return Err(self.err("nvEncGetEncodeGUIDs", r));
            }
            v.truncate(got as usize);
            Ok(v)
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Ok(f) = self.lib.f(F_DESTROY_ENCODER) {
            // SAFETY: destroying our own session.
            unsafe {
                let f: unsafe extern "system" fn(*mut c_void) -> Status = std::mem::transmute(f);
                f(self.enc);
            }
        }
    }
}

/// What NVENC (and NVDEC) can do on this machine.
pub fn probe() -> Result<NvencCaps, String> {
    let ctx = Context::new()?;
    let s = Session::open(&ctx)?;
    let g = ctx.with(|_| s.codec_guids())??;
    let caps = NvencCaps {
        device: ctx.device_name.clone(),
        h264: g.contains(&CODEC_H264),
        hevc: g.contains(&CODEC_HEVC),
        av1: g.contains(&CODEC_AV1),
        hevc_10bit: g.contains(&CODEC_HEVC),
        nvdec: super::nvdec::available(&ctx),
    };
    drop(s);
    Ok(caps)
}

// ── Encoder ────────────────────────────────────────────────────────────────

pub struct NvEncoder {
    ctx: Arc<Context>,
    s: Session,
    codec: VCodec,
    p: EncodeParams,
    input: DeviceBuffer,
    registered: *mut c_void,
    bitstream: *mut c_void,
    fmt: u32,
    frame_idx: u32,
    have_input: bool,
    seq_header: Vec<u8>,
    sent_header: bool,
}

// SAFETY: all handles are used only through `&mut self` with the CUDA context pushed.
unsafe impl Send for NvEncoder {}

impl NvEncoder {
    pub fn new(ctx: Arc<Context>, spec: &EncoderSpec, p: EncodeParams) -> Result<NvEncoder, String> {
        let (preset, cq) = match spec.rc {
            Rc::NvencVbrCq { preset, cq } => (preset, cq),
            Rc::Quality(q) => (5, q),
        };
        if p.ten_bit && spec.codec == VCodec::H264 {
            return Err("10-bit H.264 is not supported by NVENC on this GPU generation".into());
        }
        let s = Session::open(&ctx)?;
        let codec_guid = if spec.codec == VCodec::Hevc { CODEC_HEVC } else { CODEC_H264 };
        let preset = preset_guid(preset);
        let fmt = if p.ten_bit { FMT_YUV420_10BIT } else { FMT_NV12 };

        // Preset configuration for this tuning (nvenc.c: nvenc_setup_encoder).
        let mut pc = Block::new(SZ_PRESET_CONFIG, PRESET_CONFIG_VER);
        pc.u32(PRESET_CFG, CONFIG_VER);
        let r = ctx.with(|_| unsafe {
            let f: unsafe extern "system" fn(*mut c_void, Guid, Guid, u32, *mut c_void) -> Status = std::mem::transmute(s.lib.f(F_PRESET_CONFIG_EX)?);
            Ok::<_, String>(f(s.enc, codec_guid, preset, TUNING_HIGH_QUALITY, pc.ptr()))
        })??;
        if r != 0 {
            return Err(s.err("nvEncGetEncodePresetConfigEx", r));
        }
        let c = PRESET_CFG;
        pc.u32(c, CONFIG_VER);
        // nvenc.c: profile (main by default for both codecs; main10 for 10-bit)
        pc.guid(
            c + C_PROFILE,
            match (spec.codec, p.ten_bit) {
                (VCodec::H264, _) => H264_PROFILE_MAIN,
                (VCodec::Hevc, false) => HEVC_PROFILE_MAIN,
                (VCodec::Hevc, true) => HEVC_PROFILE_MAIN10,
            },
        );
        // -g 250, -bf 0 -> frameIntervalP = 1
        pc.u32(c + C_GOP, GOP);
        pc.u32(c + C_FRAME_INTERVAL_P, 1);
        // nvenc_setup_rate_control: -rc vbr, -cq, -b (2M default), multipass disabled
        let rc = c + C_RC;
        pc.u32(rc + RC_MODE, RC_VBR);
        pc.u32(rc + RC_AVG_BITRATE, FFMPEG_DEFAULT_BITRATE);
        pc.u8(rc + RC_TARGET_QUALITY, cq);
        pc.u8(rc + RC_TARGET_QUALITY_LSB, 0);
        pc.u32(rc + RC_MULTIPASS, 0);
        let cc = c + C_CODEC;
        match spec.codec {
            VCodec::H264 => {
                pc.u32(cc + H264_IDR_PERIOD, GOP);
                pc.u32(cc + H264_INPUT_BIT_DEPTH, 8);
                pc.u32(cc + H264_OUTPUT_BIT_DEPTH, 8);
            }
            VCodec::Hevc => {
                pc.u32(cc + HEVC_IDR_PERIOD, GOP);
                let d = if p.ten_bit { 10 } else { 8 };
                pc.u32(cc + HEVC_INPUT_BIT_DEPTH, d);
                pc.u32(cc + HEVC_OUTPUT_BIT_DEPTH, d);
            }
        }

        let mut ip = Block::new(SZ_INITIALIZE, INITIALIZE_PARAMS_VER);
        ip.guid(4, codec_guid);
        ip.guid(20, preset);
        ip.u32(36, p.width);
        ip.u32(40, p.height);
        ip.u32(44, p.width);
        ip.u32(48, p.height);
        ip.u32(52, p.fps.max(1));
        ip.u32(56, 1);
        ip.u32(60, 0); // synchronous
        ip.u32(64, 1); // enablePTD
        // SAFETY: pointer into `pc`, alive for the call.
        let cfg_ptr = unsafe { (pc.ptr() as *mut u8).add(PRESET_CFG) } as u64;
        ip.u64(88, cfg_ptr);
        ip.u32(96, p.width);
        ip.u32(100, p.height);
        ip.u32(136, TUNING_HIGH_QUALITY);
        ip.u32(140, fmt);
        let init = s.lib.f1(F_INITIALIZE)?;
        let r = ctx.with(|_| unsafe { init(s.enc, ip.ptr()) })?;
        if r != 0 {
            return Err(s.err("nvEncInitializeEncoder", r));
        }

        // Input surface: one pitched NV12 / P010 picture in device memory.
        let bpp = if p.ten_bit { 2 } else { 1 };
        let input = DeviceBuffer::new(ctx.clone(), p.width as usize * bpp, p.height as usize * 3 / 2)?;
        let mut rr = Block::new(SZ_REGISTER, REGISTER_RESOURCE_VER);
        rr.u32(4, RESOURCE_CUDADEVICEPTR);
        rr.u32(8, p.width);
        rr.u32(12, p.height);
        rr.u32(16, input.pitch as u32);
        rr.u64(24, input.ptr);
        rr.u32(40, fmt);
        rr.u32(44, 0); // NV_ENC_INPUT_IMAGE
        let reg = s.lib.f1(F_REGISTER)?;
        let r = ctx.with(|_| unsafe { reg(s.enc, rr.ptr()) })?;
        if r != 0 {
            return Err(s.err("nvEncRegisterResource", r));
        }
        let registered = rr.get_u64(32) as *mut c_void;

        let mut bb = Block::new(SZ_CREATE_BITSTREAM, CREATE_BITSTREAM_VER);
        let cb = s.lib.f1(F_CREATE_BITSTREAM)?;
        let r = ctx.with(|_| unsafe { cb(s.enc, bb.ptr()) })?;
        if r != 0 {
            return Err(s.err("nvEncCreateBitstreamBuffer", r));
        }
        let bitstream = bb.get_u64(16) as *mut c_void;

        let mut me = NvEncoder {
            ctx,
            s,
            codec: spec.codec,
            p,
            input,
            registered,
            bitstream,
            fmt,
            frame_idx: 0,
            have_input: false,
            seq_header: Vec::new(),
            sent_header: false,
        };
        me.seq_header = me.sequence_params().unwrap_or_default();
        me.clear()?;
        Ok(me)
    }

    fn sequence_params(&mut self) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; 1024];
        let mut out_size = 0u32;
        let mut sp = Block::new(SZ_SEQ_PARAM, SEQ_PARAM_VER);
        sp.u32(4, buf.len() as u32);
        sp.u64(16, buf.as_mut_ptr() as u64);
        sp.u64(24, &mut out_size as *mut u32 as u64);
        let f = self.s.lib.f1(F_GET_SEQ_PARAMS)?;
        let enc = self.s.enc;
        let r = self.ctx.with(|_| unsafe { f(enc, sp.ptr()) })?;
        if r != 0 {
            return Err(self.s.err("nvEncGetSequenceParams", r));
        }
        buf.truncate(out_size as usize);
        Ok(buf)
    }

    /// Fill the input surface with black (TV range).
    fn clear(&mut self) -> Result<(), String> {
        let (w, h) = (self.p.width as usize, self.p.height as usize);
        let b = &self.input;
        self.ctx.with(|api| unsafe {
            if self.p.ten_bit {
                cuda::check((api.cuMemsetD2D16)(b.ptr, b.pitch, 16 << 8, w, h), "cuMemsetD2D16")?;
                cuda::check((api.cuMemsetD2D16)(b.ptr + (b.pitch * h) as u64, b.pitch, 128 << 8, w, h / 2), "cuMemsetD2D16")
            } else {
                cuda::check((api.cuMemsetD2D8)(b.ptr, b.pitch, 16, w, h), "cuMemsetD2D8")?;
                cuda::check((api.cuMemsetD2D8)(b.ptr + (b.pitch * h) as u64, b.pitch, 128, w, h / 2), "cuMemsetD2D8")
            }
        })?
    }

    /// Where a `pw` x `ph` picture lands (centred, even offsets).
    fn origin(&self, pw: u32, ph: u32) -> (usize, usize) {
        let x = ((self.p.width.saturating_sub(pw)) / 2) & !1;
        let y = ((self.p.height.saturating_sub(ph)) / 2) & !1;
        (x as usize, y as usize)
    }

    fn upload_host(&mut self, pic: &super::HostPic) -> Result<(), String> {
        if pic.width > self.p.width || pic.height > self.p.height {
            return Err("picture larger than the encoder".into());
        }
        if pic.width != self.p.width || pic.height != self.p.height {
            self.clear()?;
        }
        let (ox, oy) = self.origin(pic.width, pic.height);
        let h = self.p.height as usize;
        let (pw, ph) = (pic.width as usize, pic.height as usize & !1);
        let b = &self.input;
        if self.p.ten_bit {
            // 8-bit source into a P010 surface: samples in the high byte.
            let y16: Vec<u16> = pic.y.iter().map(|&v| (v as u16) << 8).collect();
            let nv = pic.to_nv12();
            let uv16: Vec<u16> = nv[pw * pic.height as usize..].iter().map(|&v| (v as u16) << 8).collect();
            let uv_w = pw.div_ceil(2) * 2;
            self.ctx.with(|api| {
                cuda::copy_2d(api, (false, y16.as_ptr() as u64, pw * 2), (true, b.ptr + (oy * b.pitch + ox * 2) as u64, b.pitch), pw * 2, ph)?;
                cuda::copy_2d(api, (false, uv16.as_ptr() as u64, uv_w * 2), (true, b.ptr + ((h + oy / 2) * b.pitch + ox * 2) as u64, b.pitch), uv_w * 2, ph / 2)
            })?
        } else {
            let nv = pic.to_nv12();
            let uv_w = pw.div_ceil(2) * 2;
            let uv_off = pw * pic.height as usize;
            self.ctx.with(|api| {
                cuda::copy_2d(api, (false, nv.as_ptr() as u64, pw), (true, b.ptr + (oy * b.pitch + ox) as u64, b.pitch), pw, ph)?;
                cuda::copy_2d(api, (false, nv[uv_off..].as_ptr() as u64, uv_w), (true, b.ptr + ((h + oy / 2) * b.pitch + ox) as u64, b.pitch), uv_w, ph / 2)
            })?
        }
    }

    fn copy_gpu(&mut self, g: &super::GpuPic) -> Result<(), String> {
        if g.ten_bit != self.p.ten_bit {
            return Err("bit depth of the decoded picture differs from the encoder".into());
        }
        if g.width > self.p.width || g.height > self.p.height {
            return Err("picture larger than the encoder".into());
        }
        if g.width != self.p.width || g.height != self.p.height {
            self.clear()?;
        }
        let (ox, oy) = self.origin(g.width, g.height);
        let bpp = if g.ten_bit { 2 } else { 1 };
        let h = self.p.height as usize;
        let (gw, gh) = (g.width as usize & !1, g.height as usize & !1);
        let b = &self.input;
        self.ctx.with(|api| {
            cuda::copy_2d(api, (true, g.ptr, g.pitch as usize), (true, b.ptr + (oy * b.pitch + ox * bpp) as u64, b.pitch), gw * bpp, gh)?;
            let src_uv = g.ptr + g.pitch as u64 * g.chroma_rows as u64;
            cuda::copy_2d(api, (true, src_uv, g.pitch as usize), (true, b.ptr + ((h + oy / 2) * b.pitch + ox * bpp) as u64, b.pitch), gw * bpp, gh / 2)
        })?
    }

    fn encode_current(&mut self, eos: bool) -> Result<Vec<EncodedFrame>, String> {
        let lib = self.s.lib;
        let enc = self.s.enc;
        let mut mapped: *mut c_void = std::ptr::null_mut();
        if !eos {
            let mut m = Block::new(SZ_MAP, MAP_INPUT_VER);
            m.u64(16, self.registered as u64);
            let f = lib.f1(F_MAP_INPUT)?;
            let r = self.ctx.with(|_| unsafe { f(enc, m.ptr()) })?;
            if r != 0 {
                return Err(self.s.err("nvEncMapInputResource", r));
            }
            mapped = m.get_u64(24) as *mut c_void;
        }
        let mut pp = Block::new(SZ_PIC_PARAMS, PIC_PARAMS_VER);
        if eos {
            pp.u32(16, PIC_FLAG_EOS);
        } else {
            pp.u32(4, self.p.width);
            pp.u32(8, self.p.height);
            pp.u32(12, self.input.pitch as u32);
            pp.u32(20, self.frame_idx);
            pp.u64(24, self.frame_idx as u64);
            pp.u64(40, mapped as u64);
            pp.u64(48, self.bitstream as u64);
            pp.u32(64, self.fmt);
            pp.u32(68, PIC_STRUCT_FRAME);
            self.frame_idx += 1;
        }
        let f = lib.f1(F_ENCODE_PICTURE)?;
        let r = self.ctx.with(|_| unsafe { f(enc, pp.ptr()) })?;
        let mut out = Vec::new();
        let result = if r == 0 && !eos {
            self.lock_output().map(|f| out.push(f))
        } else if r == 0 || r == ERR_NEED_MORE_INPUT {
            Ok(())
        } else {
            Err(self.s.err("nvEncEncodePicture", r))
        };
        if !mapped.is_null() {
            if let Ok(f) = lib.f1(F_UNMAP_INPUT) {
                let _ = self.ctx.with(|_| unsafe { f(enc, mapped) });
            }
        }
        result.map(|_| out)
    }

    fn lock_output(&mut self) -> Result<EncodedFrame, String> {
        let lib = self.s.lib;
        let enc = self.s.enc;
        let mut lb = Block::new(SZ_LOCK, LOCK_BITSTREAM_VER);
        lb.u64(8, self.bitstream as u64);
        let f = lib.f1(F_LOCK_BITSTREAM)?;
        let r = self.ctx.with(|_| unsafe { f(enc, lb.ptr()) })?;
        if r != 0 {
            return Err(self.s.err("nvEncLockBitstream", r));
        }
        let size = lb.get_u32(36) as usize;
        let ptr = lb.get_u64(56) as *const u8;
        let ty = lb.get_u32(64);
        // SAFETY: the driver guarantees `size` bytes at `ptr` while locked.
        let mut data = if ptr.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(ptr, size) }.to_vec() };
        let unlock = lib.f1(F_UNLOCK_BITSTREAM)?;
        let bs = self.bitstream;
        let _ = self.ctx.with(|_| unsafe { unlock(enc, bs) });
        let keyframe = ty == PIC_TYPE_IDR || ty == PIC_TYPE_I;
        if keyframe && !self.sent_header && !has_parameter_sets(self.codec, &data) && !self.seq_header.is_empty() {
            let mut d = self.seq_header.clone();
            d.extend_from_slice(&data);
            data = d;
        }
        if keyframe {
            self.sent_header = true;
        }
        Ok(EncodedFrame { data, keyframe })
    }
}

/// Does an Annex B access unit carry an SPS?
pub fn has_parameter_sets(codec: VCodec, au: &[u8]) -> bool {
    sm_media::codec::split_annexb(au).iter().any(|n| match codec {
        VCodec::H264 => n.first().is_some_and(|b| b & 0x1F == 7),
        VCodec::Hevc => n.first().is_some_and(|b| (b >> 1) & 0x3F == 33),
    })
}

impl VideoEncoder for NvEncoder {
    fn encode(&mut self, pic: Option<Picture>) -> Result<Vec<EncodedFrame>, String> {
        match pic {
            Some(Picture::Host(h)) => self.upload_host(h)?,
            Some(Picture::Gpu(g)) => self.copy_gpu(g)?,
            None if !self.have_input => return Err("nothing to repeat".into()),
            None => {}
        }
        self.have_input = true;
        self.encode_current(false)
    }

    fn load(&mut self, pic: Picture) -> Result<(), String> {
        match pic {
            Picture::Host(h) => self.upload_host(h)?,
            Picture::Gpu(g) => self.copy_gpu(g)?,
        }
        self.have_input = true;
        Ok(())
    }

    fn flush(&mut self) -> Result<Vec<EncodedFrame>, String> {
        self.encode_current(true)
    }

    fn codec(&self) -> VCodec {
        self.codec
    }
}

impl Drop for NvEncoder {
    fn drop(&mut self) {
        let lib = self.s.lib;
        let enc = self.s.enc;
        let (bs, reg) = (self.bitstream, self.registered);
        let _ = self.ctx.with(|_| unsafe {
            if let Ok(f) = lib.f(F_DESTROY_BITSTREAM) {
                let f: unsafe extern "system" fn(*mut c_void, *mut c_void) -> Status = std::mem::transmute(f);
                f(enc, bs);
            }
            if let Ok(f) = lib.f(F_UNREGISTER) {
                let f: unsafe extern "system" fn(*mut c_void, *mut c_void) -> Status = std::mem::transmute(f);
                f(enc, reg);
            }
        });
        // Session (destroy encoder) and the input buffer drop after this.
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_words_match_the_sdk() {
        assert_eq!(struct_ver(1), 0x7001_000D);
        assert_eq!(struct_ver(9) | (1 << 31), CONFIG_VER);
        assert_eq!(struct_ver(7) | (1 << 31), INITIALIZE_PARAMS_VER);
        assert_eq!(struct_ver(7) | (1 << 31), PIC_PARAMS_VER);
        assert_eq!(struct_ver(5) | (1 << 31), PRESET_CONFIG_VER);
        assert_eq!(std::mem::size_of::<Guid>(), 16);
    }

    #[test]
    fn block_writes_land_at_offsets() {
        let mut b = Block::new(64, 7);
        b.u32(8, 0xAABBCCDD);
        b.u8(13, 9);
        b.guid(16, CODEC_H264);
        assert_eq!(b.get_u32(0), 7);
        assert_eq!(b.get_u32(8), 0xAABBCCDD);
        assert_eq!(b.bytes()[13], 9);
        assert_eq!(&b.bytes()[16..20], &0x6bc82762u32.to_ne_bytes());
    }

    #[test]
    fn parameter_set_detection() {
        assert!(has_parameter_sets(VCodec::H264, &[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65, 2]));
        assert!(!has_parameter_sets(VCodec::H264, &[0, 0, 0, 1, 0x65, 2]));
        assert!(has_parameter_sets(VCodec::Hevc, &[0, 0, 1, 0x42, 1, 1]));
    }
}
