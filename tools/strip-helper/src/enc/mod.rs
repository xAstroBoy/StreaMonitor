//! Video encoders behind one interface, and the machine's capabilities.
//!
//! Backends, in the order the ladder prefers them:
//! * [`nvenc`]: NVIDIA NVENC through the Video Codec SDK API, loaded at run
//!   time (`nvEncodeAPI64.dll` / `libnvidia-encode.so.1`), fed from CUDA
//!   device memory. Paired with NVDEC ([`nvdec`]) the whole transcode
//!   stays on the GPU.
//! * [`mf`] (Windows): Media Foundation encoder MFTs: the hardware ones
//!   (Intel Quick Sync, AMD VCN, NVIDIA) and Microsoft's software H.264.
//! * [`oh264`]: Cisco OpenH264, software H.264 on every OS.
//!
//! Encoders take pictures in presentation order and return one Annex B
//! access unit per picture (B-frames are always off, so decode order is
//! presentation order).

pub mod cuda;
#[cfg(windows)]
pub mod mf;
pub mod nvdec;
pub mod nvenc;
pub mod oh264;

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VCodec {
    H264,
    Hevc,
}

impl VCodec {
    pub fn media(self) -> sm_media::Codec {
        match self {
            VCodec::H264 => sm_media::Codec::H264,
            VCodec::Hevc => sm_media::Codec::Hevc,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            VCodec::H264 => "h264",
            VCodec::Hevc => "hevc",
        }
    }
}

/// GPU vendor of a hardware encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Vendor {
    Nvidia,
    Intel,
    Amd,
    Other,
}

impl Vendor {
    pub fn from_pci(id: u32) -> Self {
        match id {
            0x10DE => Vendor::Nvidia,
            0x8086 => Vendor::Intel,
            0x1002 | 0x1022 => Vendor::Amd,
            _ => Vendor::Other,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Vendor::Nvidia => "nvidia",
            Vendor::Intel => "intel",
            Vendor::Amd => "amd",
            Vendor::Other => "hw",
        }
    }
}

/// Which implementation runs an encode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Nvenc,
    /// A hardware Media Foundation MFT; `index` into [`Caps::mf_hw`].
    MfHardware { vendor: Vendor, index: usize },
    /// Microsoft's software H.264 MFT.
    MfSoftware,
    OpenH264,
}

/// Rate control, in the terms of the original FFmpeg presets.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Rc {
    /// `-preset pN -rc vbr -cq Q -bf 0` (NVENC).
    NvencVbrCq { preset: u8, cq: u8 },
    /// Constant-quality target on the H.264/HEVC QP scale
    /// (`-global_quality`, `-crf`, AMF `-quality speed`).
    Quality(u8),
}

impl Rc {
    /// Quality on the 0-51 QP scale.
    pub fn qp(self) -> u8 {
        match self {
            Rc::NvencVbrCq { cq, .. } => cq,
            Rc::Quality(q) => q,
        }
    }
}

/// One rung of the encoder ladder.
#[derive(Debug, Clone, PartialEq)]
pub struct EncoderSpec {
    pub backend: Backend,
    pub codec: VCodec,
    pub rc: Rc,
    /// Log label, kept from the FFmpeg ladder (`hevc_nvenc_p5_cq19`, ...).
    pub label: String,
}

impl EncoderSpec {
    pub fn is_software(&self) -> bool {
        matches!(self.backend, Backend::MfSoftware | Backend::OpenH264)
    }
    pub fn is_nvenc(&self) -> bool {
        self.backend == Backend::Nvenc
    }
}

/// A hardware MFT found by enumeration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MfEncoderInfo {
    pub vendor: Vendor,
    pub codec: VCodec,
    pub name: String,
    pub av1: bool,
}

/// NVENC session capabilities.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NvencCaps {
    pub device: String,
    pub h264: bool,
    pub hevc: bool,
    pub av1: bool,
    pub hevc_10bit: bool,
    pub nvdec: bool,
}

/// What this machine can encode with.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Caps {
    pub nvenc: Option<NvencCaps>,
    /// Why NVENC is unavailable (driver missing, no device, ...).
    pub nvenc_error: Option<String>,
    pub mf_hw: Vec<MfEncoderInfo>,
    /// AV1 hardware MFTs seen (reported; Matroska output carries H.264/HEVC).
    pub mf_av1: Vec<String>,
    pub mf_sw_h264: bool,
    pub openh264: bool,
}

impl Caps {
    pub fn detect() -> Self {
        let mut c = Caps { openh264: true, ..Default::default() };
        match nvenc::probe() {
            Ok(n) => c.nvenc = Some(n),
            Err(e) => c.nvenc_error = Some(e),
        }
        #[cfg(windows)]
        {
            let (hw, av1, sw) = mf::enumerate();
            c.mf_hw = hw;
            c.mf_av1 = av1;
            c.mf_sw_h264 = sw;
        }
        c
    }

    /// One line per encoder for the log.
    pub fn describe(&self) -> Vec<String> {
        let mut out = Vec::new();
        match &self.nvenc {
            Some(n) => out.push(format!(
                "NVENC on {}: h264={} hevc={} hevc10={} av1={} nvdec={}",
                n.device, n.h264, n.hevc, n.hevc_10bit, n.av1, n.nvdec
            )),
            None => out.push(format!("NVENC unavailable: {}", self.nvenc_error.as_deref().unwrap_or("?"))),
        }
        for m in &self.mf_hw {
            out.push(format!("Media Foundation {} {}: {}", m.vendor.name(), m.codec.name(), m.name));
        }
        for a in &self.mf_av1 {
            out.push(format!("Media Foundation AV1 (not used: Matroska output is H.264/HEVC): {a}"));
        }
        if self.mf_sw_h264 {
            out.push("Media Foundation software H.264".into());
        }
        out.push("OpenH264 software H.264".into());
        out
    }

    fn mf_index(&self, vendor: Vendor, codec: VCodec) -> Option<usize> {
        self.mf_hw.iter().position(|m| m.vendor == vendor && m.codec == codec)
    }
}

fn spec(backend: Backend, codec: VCodec, rc: Rc, label: &str) -> EncoderSpec {
    EncoderSpec { backend, codec, rc, label: label.to_string() }
}

/// The encoder ladder. GPU mode: NVENC, then the Intel / AMD (and NVIDIA)
/// hardware MFTs, software last. CPU mode: software encoders only.
/// Mirrors the FFmpeg ladder of the original tool rung by rung.
pub fn ladder(caps: &Caps, gpu: bool) -> Vec<EncoderSpec> {
    let mut out = Vec::new();
    if gpu {
        if let Some(n) = &caps.nvenc {
            if n.hevc {
                out.push(spec(Backend::Nvenc, VCodec::Hevc, Rc::NvencVbrCq { preset: 5, cq: 19 }, "hevc_nvenc_p5_cq19"));
            }
            if n.h264 {
                out.push(spec(Backend::Nvenc, VCodec::H264, Rc::NvencVbrCq { preset: 5, cq: 19 }, "h264_nvenc_p5_cq19"));
            }
        }
        for (vendor, q, tag) in [(Vendor::Intel, 21u8, "qsv_gq21"), (Vendor::Amd, 22, "amf_speed"), (Vendor::Nvidia, 19, "mf_nvidia_q19"), (Vendor::Other, 21, "mf_hw_q21")] {
            for codec in [VCodec::Hevc, VCodec::H264] {
                if let Some(index) = caps.mf_index(vendor, codec) {
                    out.push(spec(Backend::MfHardware { vendor, index }, codec, Rc::Quality(q), &format!("{}_{tag}", codec.name())));
                }
            }
        }
    }
    if caps.mf_sw_h264 {
        out.push(spec(Backend::MfSoftware, VCodec::H264, Rc::Quality(20), "h264_mf_crf20"));
    }
    if caps.openh264 {
        out.push(spec(Backend::OpenH264, VCodec::H264, Rc::Quality(20), "openh264_crf20"));
    }
    out
}

/// `h264_nvenc -preset p4 -rc vbr -cq 22`, tried once before the CPU fallbacks.
pub fn nvenc_bare(caps: &Caps) -> Option<EncoderSpec> {
    caps.nvenc.as_ref().filter(|n| n.h264).map(|_| spec(Backend::Nvenc, VCodec::H264, Rc::NvencVbrCq { preset: 4, cq: 22 }, "h264_nvenc"))
}

/// The always-available last resort (`libx264 -preset ultrafast -crf 23`).
pub fn software_safe() -> EncoderSpec {
    spec(Backend::OpenH264, VCodec::H264, Rc::Quality(23), "openh264_safe")
}

// ── Pictures and output ─────────────────────────────────────────────────────

/// 8-bit 4:2:0 picture in system memory, tightly packed I420 planes.
#[derive(Clone, PartialEq)]
pub struct HostPic {
    pub width: u32,
    pub height: u32,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl fmt::Debug for HostPic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HostPic({}x{})", self.width, self.height)
    }
}

impl HostPic {
    /// A black (TV range) picture.
    pub fn black(width: u32, height: u32) -> Self {
        let (cw, ch) = (width.div_ceil(2) as usize, height.div_ceil(2) as usize);
        HostPic { width, height, y: vec![16; (width * height) as usize], u: vec![128; cw * ch], v: vec![128; cw * ch] }
    }
    pub fn chroma_dims(&self) -> (usize, usize) {
        (self.width.div_ceil(2) as usize, self.height.div_ceil(2) as usize)
    }
    /// NV12 (Y plane then interleaved UV), stride = width.
    pub fn to_nv12(&self) -> Vec<u8> {
        let (w, h) = (self.width as usize, self.height as usize);
        let (cw, ch) = self.chroma_dims();
        let mut out = Vec::with_capacity(w * h + w * h.div_ceil(2));
        out.extend_from_slice(&self.y);
        let row = w.div_ceil(2) * 2;
        for r in 0..ch {
            let start = out.len();
            out.resize(start + row, 128);
            crate::filters::interleave_uv(&self.u[r * cw..r * cw + cw], &self.v[r * cw..r * cw + cw], &mut out[start..]);
        }
        out
    }
}

/// A decoded picture in CUDA device memory (NV12, or P016 for 10-bit).
#[derive(Debug, Clone, Copy)]
pub struct GpuPic {
    pub ptr: u64,
    pub pitch: u32,
    pub width: u32,
    pub height: u32,
    /// Row offset of the chroma plane (rows of `pitch` bytes).
    pub chroma_rows: u32,
    pub ten_bit: bool,
}

pub enum Picture<'a> {
    Host(&'a HostPic),
    Gpu(&'a GpuPic),
}

/// One encoded access unit, Annex B.
#[derive(Debug, Clone, PartialEq)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

pub trait VideoEncoder: Send {
    /// Encode one picture; `None` repeats the previous picture (CFR
    /// duplication). Returns the access units that became ready.
    fn encode(&mut self, pic: Option<Picture>) -> Result<Vec<EncodedFrame>, String>;
    /// Encode a host picture the encoder may keep (for later duplicates)
    /// without copying it.
    fn encode_owned(&mut self, pic: HostPic) -> Result<Vec<EncodedFrame>, String> {
        self.encode(Some(Picture::Host(&pic)))
    }
    /// Put a picture into the encoder's input surface without encoding it;
    /// the next `encode(None)` encodes it (GPU encoders only).
    fn load(&mut self, _pic: Picture) -> Result<(), String> {
        Err("this encoder does not hold an input surface".into())
    }
    /// End of stream: return everything still queued.
    fn flush(&mut self) -> Result<Vec<EncodedFrame>, String>;
    fn codec(&self) -> VCodec;
}

/// Encoder parameters shared by every backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EncodeParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub ten_bit: bool,
}

/// Prepare a worker thread to drive an encoder created on another thread
/// (joins the COM multithreaded apartment the Media Foundation objects live in).
pub fn thread_init() {
    #[cfg(windows)]
    let _ = mf::startup();
}

/// Keyframe interval: FFmpeg's `-g 250` default for NVENC / x264.
pub const GOP: u32 = 250;

/// Create the encoder for one ladder rung. `cuda` is the context NVENC
/// shares with NVDEC (created when `None`).
pub fn create(
    spec: &EncoderSpec,
    caps: &Caps,
    p: EncodeParams,
    cuda: Option<std::sync::Arc<cuda::Context>>,
) -> Result<Box<dyn VideoEncoder>, String> {
    if p.width < 16 || p.height < 16 || p.width % 2 != 0 || p.height % 2 != 0 {
        return Err(format!("unsupported picture size {}x{}", p.width, p.height));
    }
    match &spec.backend {
        Backend::Nvenc => {
            let ctx = match cuda {
                Some(c) => c,
                None => std::sync::Arc::new(cuda::Context::new()?),
            };
            Ok(Box::new(nvenc::NvEncoder::new(ctx, spec, p)?))
        }
        #[cfg(windows)]
        Backend::MfHardware { index, .. } => {
            let info = caps.mf_hw.get(*index).ok_or("hardware encoder vanished")?;
            Ok(Box::new(mf::MfVideoEncoder::new(Some(info), spec, p)?))
        }
        #[cfg(windows)]
        Backend::MfSoftware => Ok(Box::new(mf::MfVideoEncoder::new(None, spec, p)?)),
        #[cfg(not(windows))]
        Backend::MfHardware { .. } | Backend::MfSoftware => {
            let _ = caps;
            Err("Media Foundation is Windows-only".into())
        }
        Backend::OpenH264 => Ok(Box::new(oh264::Oh264Encoder::new(spec, p)?)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps_all() -> Caps {
        Caps {
            nvenc: Some(NvencCaps { device: "x".into(), h264: true, hevc: true, ..Default::default() }),
            nvenc_error: None,
            mf_hw: vec![
                MfEncoderInfo { vendor: Vendor::Amd, codec: VCodec::H264, name: "a".into(), av1: false },
                MfEncoderInfo { vendor: Vendor::Intel, codec: VCodec::Hevc, name: "i".into(), av1: false },
            ],
            mf_av1: vec![],
            mf_sw_h264: true,
            openh264: true,
        }
    }

    #[test]
    fn cpu_ladder_is_software_only() {
        let l = ladder(&caps_all(), false);
        let labels: Vec<&str> = l.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, vec!["h264_mf_crf20", "openh264_crf20"]);
        assert!(l.iter().all(|e| e.is_software() && !e.is_nvenc()));
    }

    #[test]
    fn gpu_ladder_orders_nvenc_first() {
        let l = ladder(&caps_all(), true);
        let labels: Vec<&str> = l.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(
            labels,
            vec!["hevc_nvenc_p5_cq19", "h264_nvenc_p5_cq19", "hevc_qsv_gq21", "h264_amf_speed", "h264_mf_crf20", "openh264_crf20"]
        );
        assert_eq!(l[0].rc, Rc::NvencVbrCq { preset: 5, cq: 19 });
        assert!(l[0].is_nvenc() && !l[0].is_software());
        assert_eq!(l[2].backend, Backend::MfHardware { vendor: Vendor::Intel, index: 1 });
        let none = Caps::default();
        assert!(ladder(&none, true).is_empty());
        assert_eq!(nvenc_bare(&caps_all()).unwrap().rc, Rc::NvencVbrCq { preset: 4, cq: 22 });
        assert!(nvenc_bare(&none).is_none());
        assert_eq!(software_safe().rc.qp(), 23);
    }

    #[test]
    fn vendors_and_pictures() {
        assert_eq!(Vendor::from_pci(0x10DE), Vendor::Nvidia);
        assert_eq!(Vendor::from_pci(0x8086), Vendor::Intel);
        assert_eq!(Vendor::from_pci(0x1002), Vendor::Amd);
        let mut p = HostPic::black(4, 2);
        p.u = vec![1, 2];
        p.v = vec![3, 4];
        assert_eq!(p.to_nv12(), vec![16, 16, 16, 16, 16, 16, 16, 16, 1, 3, 2, 4]);
        assert!(create(&software_safe(), &Caps::default(), EncodeParams { width: 15, height: 16, fps: 30, ten_bit: false }, None).is_err());
    }
}
