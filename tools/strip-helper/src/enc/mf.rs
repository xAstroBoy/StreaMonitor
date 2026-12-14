//! Windows Media Foundation encoders: hardware video MFTs (Intel Quick
//! Sync, AMD VCN, NVIDIA), Microsoft's software H.264 MFT, and the
//! Microsoft AAC encoder MFT. Both synchronous and asynchronous (hardware)
//! transform models are driven here.

use super::{EncodeParams, EncodedFrame, EncoderSpec, HostPic, MfEncoderInfo, Picture, VCodec, Vendor, VideoEncoder, GOP};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::core::{Interface, GUID, PWSTR};
use windows::Win32::Foundation::{HMODULE, LUID};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::{D3D11CreateDevice, ID3D11Device, ID3D11Multithread, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::{VARIANT, VARENUM, VT_BOOL, VT_UI4, VT_UI8};

type WResult<T> = windows::core::Result<T>;

fn err(what: &str, e: windows::core::Error) -> String {
    format!("{what}: {} (0x{:08X})", e.message(), e.code().0 as u32)
}

/// Start COM (MTA) on this thread and Media Foundation once per process.
pub(crate) fn startup() -> Result<(), String> {
    // SAFETY: plain COM / MF initialisation calls.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    static MF: OnceLock<Result<(), String>> = OnceLock::new();
    MF.get_or_init(|| unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|e| err("MFStartup", e)) }).clone()
}

fn enum_mfts(category: GUID, flags: MFT_ENUM_FLAG, input: Option<(GUID, GUID)>, output: Option<(GUID, GUID)>) -> Vec<IMFActivate> {
    let inp = input.map(|(m, s)| MFT_REGISTER_TYPE_INFO { guidMajorType: m, guidSubtype: s });
    let out = output.map(|(m, s)| MFT_REGISTER_TYPE_INFO { guidMajorType: m, guidSubtype: s });
    let mut pp: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    let mut v = Vec::new();
    // SAFETY: MFTEnumEx returns a CoTaskMem array of `n` activates we own.
    unsafe {
        if MFTEnumEx(category, flags, inp.as_ref().map(|i| i as *const _), out.as_ref().map(|o| o as *const _), &mut pp, &mut n).is_err() || pp.is_null() {
            return v;
        }
        for i in 0..n as usize {
            if let Some(a) = (*pp.add(i)).take() {
                v.push(a);
            }
        }
        CoTaskMemFree(Some(pp as *const c_void));
    }
    v
}

fn get_string(a: &IMFAttributes, key: &GUID) -> Option<String> {
    let mut p = PWSTR::null();
    let mut len = 0u32;
    // SAFETY: the string is CoTaskMem-allocated and freed here.
    unsafe {
        a.GetAllocatedString(key, &mut p, &mut len).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

fn vendor_of(a: &IMFAttributes) -> Vendor {
    get_string(a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute)
        .and_then(|s| {
            let up = s.to_ascii_uppercase();
            let hex = up.split("VEN_").nth(1)?.get(..4)?.to_string();
            u32::from_str_radix(&hex, 16).ok()
        })
        .map(Vendor::from_pci)
        .unwrap_or(Vendor::Other)
}

fn video_subtype(c: VCodec) -> GUID {
    match c {
        VCodec::H264 => MFVideoFormat_H264,
        VCodec::Hevc => MFVideoFormat_HEVC,
    }
}

const HW_FLAGS: MFT_ENUM_FLAG = MFT_ENUM_FLAG(MFT_ENUM_FLAG_HARDWARE.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);
const SW_FLAGS: MFT_ENUM_FLAG = MFT_ENUM_FLAG(MFT_ENUM_FLAG_SYNCMFT.0 | MFT_ENUM_FLAG_SORTANDFILTER.0);

/// Hardware video encoders, AV1 hardware encoder names, and whether the
/// software H.264 encoder exists.
pub fn enumerate() -> (Vec<MfEncoderInfo>, Vec<String>, bool) {
    if startup().is_err() {
        return (Vec::new(), Vec::new(), false);
    }
    let mut hw = Vec::new();
    for codec in [VCodec::Hevc, VCodec::H264] {
        for a in enum_mfts(MFT_CATEGORY_VIDEO_ENCODER, HW_FLAGS, None, Some((MFMediaType_Video, video_subtype(codec)))) {
            let name = get_string(&a, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "hardware encoder".into());
            hw.push(MfEncoderInfo { vendor: vendor_of(&a), codec, name, av1: false });
        }
    }
    let av1 = enum_mfts(MFT_CATEGORY_VIDEO_ENCODER, HW_FLAGS, None, Some((MFMediaType_Video, MFVideoFormat_AV1)))
        .iter()
        .map(|a| get_string(a, &MFT_FRIENDLY_NAME_Attribute).unwrap_or_else(|| "AV1 encoder".into()))
        .collect();
    let sw = !enum_mfts(MFT_CATEGORY_VIDEO_ENCODER, SW_FLAGS, None, Some((MFMediaType_Video, MFVideoFormat_H264))).is_empty();
    (hw, av1, sw)
}

fn pack(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

fn variant(vt: VARENUM, v: u64) -> VARIANT {
    let mut var = VARIANT::default();
    // SAFETY: writing a plain integer variant.
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = vt;
        inner.Anonymous.ullVal = v;
    }
    var
}

fn set_codec_api(api: &ICodecAPI, key: &GUID, vt: VARENUM, v: u64) -> bool {
    let var = variant(vt, v);
    // SAFETY: key and value outlive the call.
    unsafe { api.SetValue(key, &var).is_ok() }
}

fn make_buffer_sample(data: &[u8], time: i64, dur: i64) -> WResult<IMFSample> {
    // SAFETY: we write at most `data.len()` bytes into a buffer of that size.
    unsafe {
        let buf = MFCreateMemoryBuffer(data.len().max(1) as u32)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        buf.Unlock()?;
        buf.SetCurrentLength(data.len() as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        s.SetSampleTime(time)?;
        s.SetSampleDuration(dur)?;
        Ok(s)
    }
}

fn sample_bytes(s: &IMFSample) -> WResult<Vec<u8>> {
    // SAFETY: read-only access to a locked contiguous buffer.
    unsafe {
        let buf = s.ConvertToContiguousBuffer()?;
        let mut p = std::ptr::null_mut();
        let mut len = 0u32;
        buf.Lock(&mut p, None, Some(&mut len))?;
        let v = std::slice::from_raw_parts(p, len as usize).to_vec();
        buf.Unlock()?;
        Ok(v)
    }
}

/// Write `pic` as NV12 at `dst`: `pitch` bytes per row, the interleaved
/// chroma plane `uv_offset` bytes after the start.
///
/// # Safety
/// `dst` must be writable for `uv_offset + pitch * ceil(h/2)` bytes, and
/// `pitch >= width`, `uv_offset >= pitch * height`.
unsafe fn write_nv12(pic: &HostPic, dst: *mut u8, pitch: usize, uv_offset: usize) {
    let (w, h) = (pic.width as usize, pic.height as usize);
    let (cw, ch) = pic.chroma_dims();
    for r in 0..h {
        // SAFETY: row r lies inside the buffer (caller contract).
        let row = unsafe { std::slice::from_raw_parts_mut(dst.add(r * pitch), w) };
        row.copy_from_slice(&pic.y[r * w..r * w + w]);
    }
    for r in 0..ch {
        // SAFETY: chroma row r lies inside the buffer (caller contract).
        let row = unsafe { std::slice::from_raw_parts_mut(dst.add(uv_offset + r * pitch), cw * 2) };
        crate::filters::interleave_uv(&pic.u[r * cw..r * cw + cw], &pic.v[r * cw..r * cw + cw], row);
    }
}

/// An NV12 sample in system memory (stride = width).
fn nv12_memory_sample(pic: &HostPic) -> WResult<IMFSample> {
    let (w, h) = (pic.width as usize, pic.height as usize);
    let len = w * h + w.div_ceil(2) * 2 * h.div_ceil(2);
    // SAFETY: the buffer is `len` bytes, exactly what write_nv12 fills.
    unsafe {
        let buf = MFCreateMemoryBuffer(len as u32)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        write_nv12(pic, p, w, w * h);
        buf.Unlock()?;
        buf.SetCurrentLength(len as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        Ok(s)
    }
}

/// Direct3D 11 device shared with a hardware encoder MFT: input pictures
/// are uploaded into pooled NV12 textures (a sample allocator recycles
/// them once the encoder releases a sample), so the MFT reads GPU memory
/// and does no copy of its own.
struct D3d {
    _device: ID3D11Device,
    manager: IMFDXGIDeviceManager,
    alloc: Option<IMFVideoSampleAllocatorEx>,
}

impl D3d {
    /// A device on the MFT's adapter (`MFT_ENUM_ADAPTER_LUID`), or the
    /// default hardware adapter.
    fn new(luid: Option<u64>) -> Result<D3d, String> {
        // SAFETY: plain DXGI / D3D11 / MF creation calls.
        unsafe {
            let adapter: Option<IDXGIAdapter> = luid.and_then(|l| {
                let f: IDXGIFactory4 = CreateDXGIFactory1().ok()?;
                f.EnumAdapterByLuid(LUID { LowPart: l as u32, HighPart: (l >> 32) as i32 }).ok()
            });
            let driver = if adapter.is_some() { D3D_DRIVER_TYPE_UNKNOWN } else { D3D_DRIVER_TYPE_HARDWARE };
            let mut dev: Option<ID3D11Device> = None;
            D3D11CreateDevice(
                adapter.as_ref(),
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                None,
                None,
            )
            .map_err(|e| err("D3D11CreateDevice", e))?;
            let dev = dev.ok_or("no D3D11 device")?;
            if let Ok(mt) = dev.cast::<ID3D11Multithread>() {
                let _ = mt.SetMultithreadProtected(true);
            }
            let mut token = 0u32;
            let mut mgr: Option<IMFDXGIDeviceManager> = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr).map_err(|e| err("MFCreateDXGIDeviceManager", e))?;
            let mgr = mgr.ok_or("no DXGI device manager")?;
            mgr.ResetDevice(&dev, token).map_err(|e| err("ResetDevice", e))?;
            Ok(D3d { _device: dev, manager: mgr, alloc: None })
        }
    }

    /// Pool of input textures of the negotiated input type.
    fn init_allocator(&mut self, input: &IMFMediaType) -> Result<(), String> {
        // SAFETY: COM creation and configuration of the allocator.
        unsafe {
            let mut raw = std::ptr::null_mut();
            MFCreateVideoSampleAllocatorEx(&IMFVideoSampleAllocatorEx::IID, &mut raw).map_err(|e| err("sample allocator", e))?;
            let alloc = IMFVideoSampleAllocatorEx::from_raw(raw);
            alloc.SetDirectXManager(&self.manager).map_err(|e| err("sample allocator device", e))?;
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1).map_err(|e| err("attributes", e))?;
            alloc.InitializeSampleAllocatorEx(4, 32, attrs.as_ref(), input).map_err(|e| err("sample allocator init", e))?;
            self.alloc = Some(alloc);
        }
        Ok(())
    }

    /// Upload `pic` into a pooled texture. `None`: the pool is empty (the
    /// encoder still holds every texture) or the upload failed.
    fn sample(&self, pic: &HostPic) -> Option<IMFSample> {
        let alloc = self.alloc.as_ref()?;
        // SAFETY: lock the texture's 2D buffer and fill it within its pitch.
        unsafe {
            let s = alloc.AllocateSample().ok()?;
            let b2: IMF2DBuffer2 = s.GetBufferByIndex(0).ok()?.cast().ok()?;
            let (mut p, mut start) = (std::ptr::null_mut(), std::ptr::null_mut());
            let (mut pitch, mut len) = (0i32, 0u32);
            b2.Lock2DSize(MF2DBuffer_LockFlags_Write, &mut p, &mut pitch, &mut start, &mut len).ok()?;
            // The texture may be taller than the picture (alignment): the
            // chroma plane starts after the texture's own luma rows, i.e.
            // two thirds of the locked rows.
            let (w, h) = (pic.width as usize, pic.height as usize);
            let pitch = pitch.max(0) as usize;
            let rows = if pitch > 0 { len as usize / pitch } else { 0 };
            let tex_h = (rows * 2 / 3).max(h);
            let ok = pitch >= w && !p.is_null() && p == start && pitch * tex_h + pitch * h.div_ceil(2) <= len as usize;
            if ok {
                write_nv12(pic, p, pitch, pitch * tex_h);
            }
            let _ = b2.Unlock2D();
            ok.then_some(s)
        }
    }
}

/// One transform, synchronous or asynchronous, with output collection.
struct Mft {
    t: IMFTransform,
    events: Option<IMFMediaEventGenerator>,
    need_input: u32,
    drained: bool,
    provides: bool,
    out_size: u32,
}

const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

impl Mft {
    fn new(a: &IMFActivate) -> Result<Mft, String> {
        // SAFETY: COM calls on objects we own.
        unsafe {
            let t: IMFTransform = a.ActivateObject().map_err(|e| err("activate encoder", e))?;
            let mut events = None;
            if let Ok(attrs) = t.GetAttributes() {
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1).map_err(|e| err("unlock async encoder", e))?;
                    events = Some(t.cast::<IMFMediaEventGenerator>().map_err(|e| err("encoder events", e))?);
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 0);
            }
            Ok(Mft { t, events, need_input: 0, drained: false, provides: false, out_size: 0 })
        }
    }

    fn refresh_stream_info(&mut self) {
        // SAFETY: plain query.
        if let Ok(info) = unsafe { self.t.GetOutputStreamInfo(0) } {
            self.provides = info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0 as u32) != 0;
            self.out_size = info.cbSize;
        }
    }

    fn start(&mut self) -> Result<(), String> {
        self.refresh_stream_info();
        // SAFETY: standard streaming notifications.
        unsafe {
            self.t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0).map_err(|e| err("begin streaming", e))?;
            self.t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0).map_err(|e| err("start of stream", e))?;
        }
        Ok(())
    }

    /// One ProcessOutput call. `Ok(None)`: the transform needs more input.
    fn pull(&mut self) -> Result<Option<IMFSample>, String> {
        for _ in 0..4 {
            let own = if self.provides {
                None
            } else {
                // SAFETY: an empty sample with one buffer for the MFT to fill.
                unsafe {
                    let s = MFCreateSample().map_err(|e| err("output sample", e))?;
                    let b = MFCreateMemoryBuffer(self.out_size.max(4 << 20)).map_err(|e| err("output buffer", e))?;
                    s.AddBuffer(&b).map_err(|e| err("output buffer", e))?;
                    Some(s)
                }
            };
            let mut bufs = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(own), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            let mut status = 0u32;
            // SAFETY: one output buffer; we take back ownership of its fields.
            let r = unsafe { self.t.ProcessOutput(0, &mut bufs, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut bufs[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut bufs[0].pEvents) });
            match r {
                Ok(()) => return Ok(sample),
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // SAFETY: renegotiate the output type the MFT proposes.
                    unsafe {
                        let ty = self.t.GetOutputAvailableType(0, 0).map_err(|e| err("stream change", e))?;
                        self.t.SetOutputType(0, &ty, 0).map_err(|e| err("stream change", e))?;
                    }
                    self.refresh_stream_info();
                }
                Err(e) => return Err(err("ProcessOutput", e)),
            }
        }
        Err("encoder keeps changing its output format".into())
    }

    fn next_event(&mut self, wait: bool) -> Result<Option<(u32, ())>, String> {
        let Some(ev) = &self.events else { return Ok(None) };
        let start = Instant::now();
        let mut spins = 0u32;
        loop {
            // SAFETY: non-blocking event query.
            match unsafe { ev.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(e) => {
                    let ty = unsafe { e.GetType() }.map_err(|e| err("event type", e))?;
                    let status = unsafe { e.GetStatus() }.map_err(|e| err("event status", e))?;
                    if status.is_err() {
                        return Err(format!("encoder reported error 0x{:08X}", status.0 as u32));
                    }
                    return Ok(Some((ty, ())));
                }
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if !wait {
                        return Ok(None);
                    }
                    if start.elapsed() > EVENT_TIMEOUT {
                        return Err("hardware encoder stopped responding".into());
                    }
                    spins += 1;
                    if spins < 200 {
                        std::thread::yield_now();
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                Err(e) => return Err(err("GetEvent", e)),
            }
        }
    }

    /// Handle async events. `until_input`: wait until an input slot opens.
    /// `until_drained`: wait for DrainComplete.
    fn pump(&mut self, out: &mut Vec<IMFSample>, until_input: bool, until_drained: bool) -> Result<(), String> {
        loop {
            let waiting = (until_input && self.need_input == 0) || (until_drained && !self.drained);
            let Some((ty, ())) = self.next_event(waiting)? else { return Ok(()) };
            match ty as i32 {
                t if t == METransformNeedInput.0 => self.need_input += 1,
                t if t == METransformHaveOutput.0 => {
                    if let Some(s) = self.pull()? {
                        out.push(s);
                    }
                }
                t if t == METransformDrainComplete.0 => self.drained = true,
                _ => {}
            }
        }
    }

    fn push(&mut self, s: &IMFSample, out: &mut Vec<IMFSample>) -> Result<(), String> {
        if self.events.is_some() {
            self.pump(out, true, false)?;
            // SAFETY: an input slot is open.
            unsafe { self.t.ProcessInput(0, s, 0) }.map_err(|e| err("ProcessInput", e))?;
            self.need_input -= 1;
            return self.pump(out, false, false);
        }
        for _ in 0..64 {
            // SAFETY: synchronous input.
            match unsafe { self.t.ProcessInput(0, s, 0) } {
                Ok(()) => {
                    while let Some(o) = self.pull()? {
                        out.push(o);
                    }
                    return Ok(());
                }
                Err(e) if e.code() == MF_E_NOTACCEPTING => {
                    while let Some(o) = self.pull()? {
                        out.push(o);
                    }
                }
                Err(e) => return Err(err("ProcessInput", e)),
            }
        }
        Err("encoder refuses input".into())
    }

    fn drain(&mut self, out: &mut Vec<IMFSample>) -> Result<(), String> {
        // SAFETY: end-of-stream notifications.
        unsafe {
            let _ = self.t.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            self.t.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0).map_err(|e| err("drain", e))?;
        }
        if self.events.is_some() {
            self.drained = false;
            return self.pump(out, false, true);
        }
        while let Some(o) = self.pull()? {
            out.push(o);
        }
        Ok(())
    }
}

impl Drop for Mft {
    fn drop(&mut self) {
        // SAFETY: shut down an async MFT so its worker threads exit.
        unsafe {
            if self.events.is_some() {
                if let Ok(s) = self.t.cast::<IMFShutdown>() {
                    let _ = s.Shutdown();
                }
            }
        }
    }
}

/// Map a QP (0-51) to Media Foundation's 0-100 quality scale.
fn quality_from_qp(qp: u8) -> u32 {
    (100 - (qp.min(51) as u32 * 100 + 25) / 51).clamp(1, 100)
}

pub struct MfVideoEncoder {
    mft: Mft,
    codec: VCodec,
    p: EncodeParams,
    frame: i64,
    last: Option<HostPic>,
    seq_header: Vec<u8>,
    sent_header: bool,
    // Dropped after `mft` (field order): the MFT releases its samples first.
    d3d: Option<D3d>,
}

// SAFETY: COM objects live in the MTA and are used through `&mut self`.
unsafe impl Send for MfVideoEncoder {}

impl MfVideoEncoder {
    /// `info`: the hardware MFT to use; `None` = Microsoft software H.264.
    pub fn new(info: Option<&MfEncoderInfo>, spec: &EncoderSpec, p: EncodeParams) -> Result<Self, String> {
        startup()?;
        if p.ten_bit {
            return Err("Media Foundation path encodes 8-bit only".into());
        }
        let codec = spec.codec;
        let activates = match info {
            Some(_) => enum_mfts(MFT_CATEGORY_VIDEO_ENCODER, HW_FLAGS, None, Some((MFMediaType_Video, video_subtype(codec)))),
            None => enum_mfts(MFT_CATEGORY_VIDEO_ENCODER, SW_FLAGS, None, Some((MFMediaType_Video, video_subtype(codec)))),
        };
        let pick = match info {
            Some(i) => activates
                .iter()
                .find(|a| get_string(a, &MFT_FRIENDLY_NAME_Attribute).as_deref() == Some(i.name.as_str()))
                .or_else(|| activates.iter().find(|a| vendor_of(a) == i.vendor)),
            None => activates.first(),
        }
        .ok_or("Media Foundation encoder not found")?;
        let mut mft = Mft::new(pick)?;
        let qp = spec.rc.qp() as u64;
        let fps = p.fps.max(1);
        let hardware = info.is_some();
        // Hardware MFTs that are D3D11-aware get our device before any media
        // type is set (the order the MFT documentation requires).
        let mut d3d = None;
        if hardware && std::env::var("STRIPHELPER_MF_D3D").as_deref() != Ok("0") {
            // SAFETY: attribute queries and one message to the MFT we own.
            unsafe {
                let aware = mft.t.GetAttributes().ok().map(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0).unwrap_or(false);
                if aware {
                    let luid = pick.GetUINT64(&MFT_ENUM_ADAPTER_LUID).ok();
                    if let Ok(d) = D3d::new(luid) {
                        if mft.t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, d.manager.as_raw() as usize).is_ok() {
                            d3d = Some(d);
                        }
                    }
                }
            }
        }
        // QualityVsSpeed (0 = fastest preset, 100 = best); the QP / quality
        // target still sets the picture quality. Measured on NVIDIA's H.264
        // MFT (1080p30): 0 → 190 fps, 33 → 139 fps, 66 → 106 fps, for +3 %
        // size and -0.0005 SSIM at 0. Microsoft's software MFT ignores it.
        let speed = std::env::var("STRIPHELPER_MF_SPEED").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(0).min(100);
        // SAFETY: COM configuration of the transform we own.
        unsafe {
            if let Ok(api) = mft.t.cast::<ICodecAPI>() {
                set_codec_api(&api, &CODECAPI_AVEncCommonRateControlMode, VT_UI4, eAVEncCommonRateControlMode_Quality.0 as u64);
                set_codec_api(&api, &CODECAPI_AVEncCommonQuality, VT_UI4, quality_from_qp(qp as u8) as u64);
                set_codec_api(&api, &CODECAPI_AVEncVideoEncodeQP, VT_UI8, qp | (qp << 16) | (qp << 32));
                set_codec_api(&api, &CODECAPI_AVEncMPVGOPSize, VT_UI4, GOP as u64);
                set_codec_api(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, VT_UI4, 0);
                set_codec_api(&api, &CODECAPI_AVEncCommonQualityVsSpeed, VT_UI4, speed as u64);
                // Throughput, not latency: let the encoder queue and pipeline.
                set_codec_api(&api, &CODECAPI_AVLowLatencyMode, VT_BOOL, 0);
                if !hardware {
                    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(64);
                    set_codec_api(&api, &CODECAPI_AVEncNumWorkerThreads, VT_UI4, cores as u64);
                }
            }
            let out = MFCreateMediaType().map_err(|e| err("media type", e))?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            out.SetGUID(&MF_MT_SUBTYPE, &video_subtype(codec)).ok();
            out.SetUINT32(&MF_MT_AVG_BITRATE, 12_000_000).ok();
            out.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.width, p.height)).ok();
            out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).ok();
            out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).ok();
            out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).ok();
            let profile = match codec {
                VCodec::H264 => eAVEncH264VProfile_Main.0 as u32,
                VCodec::Hevc => eAVEncH265VProfile_Main_420_8.0 as u32,
            };
            out.SetUINT32(&MF_MT_MPEG2_PROFILE, profile).ok();
            mft.t.SetOutputType(0, &out, 0).map_err(|e| err("set encoder output type", e))?;

            let inp = MFCreateMediaType().map_err(|e| err("media type", e))?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok();
            inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12).ok();
            inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.width, p.height)).ok();
            inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).ok();
            inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1)).ok();
            inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32).ok();
            inp.SetUINT32(&MF_MT_DEFAULT_STRIDE, p.width).ok();
            if mft.t.SetInputType(0, &inp, 0).is_err() {
                // Take the encoder's own NV12 proposal and fill in the geometry.
                let mut done = false;
                for i in 0..64 {
                    let Ok(ty) = mft.t.GetInputAvailableType(0, i) else { break };
                    if ty.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                        ty.SetUINT64(&MF_MT_FRAME_SIZE, pack(p.width, p.height)).ok();
                        ty.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1)).ok();
                        if mft.t.SetInputType(0, &ty, 0).is_ok() {
                            done = true;
                            break;
                        }
                    }
                }
                if !done {
                    return Err("encoder does not take NV12 input at this size".into());
                }
            }
            if let Ok(api) = mft.t.cast::<ICodecAPI>() {
                set_codec_api(&api, &CODECAPI_AVEncMPVDefaultBPictureCount, VT_UI4, 0);
            }
            if let Some(d) = d3d.as_mut() {
                if let Ok(t) = mft.t.GetInputCurrentType(0) {
                    // Without a texture pool, frames go in system memory
                    // (the MFT keeps the device and uploads them itself).
                    let _ = d.init_allocator(&t);
                }
            }
        }
        let seq_header = unsafe { mft.t.GetOutputCurrentType(0) }.ok().map(|t| blob(&t, &MF_MT_MPEG_SEQUENCE_HEADER)).unwrap_or_default();
        mft.start()?;
        let e = MfVideoEncoder { mft, codec, p, frame: 0, last: None, seq_header, sent_header: false, d3d };
        if std::env::var_os("STRIPHELPER_MF_DEBUG").is_some() {
            eprintln!("mf encoder: hardware={hardware} async={} input={} speed={speed}", e.mft.events.is_some(), e.input_path());
        }
        Ok(e)
    }

    /// "d3d11 textures" / "system memory": how input reaches the MFT (log).
    pub fn input_path(&self) -> &'static str {
        if self.d3d.as_ref().is_some_and(|d| d.alloc.is_some()) {
            "d3d11 textures"
        } else {
            "system memory"
        }
    }

    fn convert(&mut self, samples: Vec<IMFSample>) -> Result<Vec<EncodedFrame>, String> {
        let mut out = Vec::with_capacity(samples.len());
        for s in samples {
            let mut data = sample_bytes(&s).map_err(|e| err("read encoded sample", e))?;
            if data.is_empty() {
                continue;
            }
            let clean = unsafe { s.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0) != 0;
            let key = clean || sm_media::codec::is_keyframe(self.codec.media(), &data);
            if key && !self.sent_header && !super::nvenc::has_parameter_sets(self.codec, &data) {
                if self.seq_header.is_empty() {
                    self.seq_header = unsafe { self.mft.t.GetOutputCurrentType(0) }.ok().map(|t| blob(&t, &MF_MT_MPEG_SEQUENCE_HEADER)).unwrap_or_default();
                }
                let mut d = self.seq_header.clone();
                d.extend_from_slice(&data);
                data = d;
            }
            if key {
                self.sent_header = true;
            }
            out.push(EncodedFrame { data, keyframe: key });
        }
        Ok(out)
    }

    fn encode_host(&mut self, pic: &HostPic) -> Result<Vec<EncodedFrame>, String> {
        let fps = self.p.fps.max(1) as i64;
        let time = self.frame * 10_000_000 / fps;
        let dur = (self.frame + 1) * 10_000_000 / fps - time;
        self.frame += 1;
        let s = match self.d3d.as_ref().and_then(|d| d.sample(pic)) {
            Some(s) => s,
            None => nv12_memory_sample(pic).map_err(|e| err("input sample", e))?,
        };
        // SAFETY: timestamps on the sample we own.
        unsafe {
            s.SetSampleTime(time).map_err(|e| err("input sample", e))?;
            s.SetSampleDuration(dur).map_err(|e| err("input sample", e))?;
        }
        let mut got = Vec::new();
        self.mft.push(&s, &mut got)?;
        self.convert(got)
    }
}

fn blob(t: &IMFMediaType, key: &GUID) -> Vec<u8> {
    // SAFETY: size query then copy into a buffer of that size.
    unsafe {
        let Ok(n) = t.GetBlobSize(key) else { return Vec::new() };
        let mut v = vec![0u8; n as usize];
        if t.GetBlob(key, &mut v, None).is_err() {
            return Vec::new();
        }
        v
    }
}

impl VideoEncoder for MfVideoEncoder {
    fn encode(&mut self, pic: Option<Picture>) -> Result<Vec<EncodedFrame>, String> {
        match pic {
            Some(Picture::Host(h)) => {
                if h.width != self.p.width || h.height != self.p.height {
                    return Err(format!("picture {}x{} does not match encoder {}x{}", h.width, h.height, self.p.width, self.p.height));
                }
                let out = self.encode_host(h)?;
                self.last = Some(h.clone());
                Ok(out)
            }
            Some(Picture::Gpu(_)) => Err("Media Foundation path takes system-memory pictures".into()),
            None => {
                let last = self.last.take().unwrap_or_else(|| HostPic::black(self.p.width, self.p.height));
                let out = self.encode_host(&last);
                self.last = Some(last);
                out
            }
        }
    }
    fn encode_owned(&mut self, pic: HostPic) -> Result<Vec<EncodedFrame>, String> {
        if pic.width != self.p.width || pic.height != self.p.height {
            return Err(format!("picture {}x{} does not match encoder {}x{}", pic.width, pic.height, self.p.width, self.p.height));
        }
        let out = self.encode_host(&pic)?;
        self.last = Some(pic);
        Ok(out)
    }
    fn flush(&mut self) -> Result<Vec<EncodedFrame>, String> {
        let mut got = Vec::new();
        self.mft.drain(&mut got)?;
        self.convert(got)
    }
    fn codec(&self) -> VCodec {
        self.codec
    }
}

// ── AAC ─────────────────────────────────────────────────────────────────────

/// Microsoft AAC-LC encoder MFT. Accepts 44.1 / 48 kHz, 1, 2 or 6 channels,
/// 96 / 128 / 160 / 192 kbit/s; output is raw AAC, one frame per sample.
pub struct MfAacEncoder {
    mft: Mft,
    asc: Vec<u8>,
    channels: u32,
    rate: u32,
    pending: Vec<i16>,
    sent: i64,
}

// SAFETY: see MfVideoEncoder.
unsafe impl Send for MfAacEncoder {}

impl MfAacEncoder {
    pub fn new(rate: u32, channels: u32, bitrate: u32) -> Result<Self, String> {
        startup()?;
        if !matches!(rate, 44_100 | 48_000) || !matches!(channels, 1 | 2 | 6) {
            return Err(format!("MF AAC encoder does not take {rate} Hz / {channels} ch"));
        }
        let bytes_per_sec = match bitrate {
            0..=112_000 => 12_000,
            112_001..=144_000 => 16_000,
            144_001..=176_000 => 20_000,
            _ => 24_000,
        };
        let a = enum_mfts(MFT_CATEGORY_AUDIO_ENCODER, SW_FLAGS, Some((MFMediaType_Audio, MFAudioFormat_PCM)), Some((MFMediaType_Audio, MFAudioFormat_AAC)));
        let a = a.first().ok_or("Media Foundation AAC encoder not found")?;
        let mut mft = Mft::new(a)?;
        // SAFETY: COM configuration of the transform we own.
        unsafe {
            let out = MFCreateMediaType().map_err(|e| err("media type", e))?;
            out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).ok();
            out.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).ok();
            out.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).ok();
            out.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate).ok();
            out.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels).ok();
            out.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_sec).ok();
            out.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).ok();
            out.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0x29).ok();
            let inp = MFCreateMediaType().map_err(|e| err("media type", e))?;
            inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio).ok();
            inp.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM).ok();
            inp.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16).ok();
            inp.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate).ok();
            inp.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, channels).ok();
            inp.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, channels * 2).ok();
            inp.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, rate * channels * 2).ok();
            mft.t.SetOutputType(0, &out, 0).map_err(|e| err("set AAC output type", e))?;
            mft.t.SetInputType(0, &inp, 0).map_err(|e| err("set AAC input type", e))?;
        }
        let ud = unsafe { mft.t.GetOutputCurrentType(0) }.ok().map(|t| blob(&t, &MF_MT_USER_DATA)).unwrap_or_default();
        // MF_MT_USER_DATA = HEAACWAVEINFO tail (12 bytes) + AudioSpecificConfig.
        let asc = if ud.len() > 12 { ud[12..].to_vec() } else { crate::audio::default_asc(rate, channels) };
        mft.start()?;
        Ok(MfAacEncoder { mft, asc, channels, rate, pending: Vec::new(), sent: 0 })
    }

    fn feed(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, String> {
        let bytes: Vec<u8> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let frames = (pcm.len() / self.channels as usize) as i64;
        let t = self.sent * 10_000_000 / self.rate as i64;
        self.sent += frames;
        let d = self.sent * 10_000_000 / self.rate as i64 - t;
        let s = make_buffer_sample(&bytes, t, d).map_err(|e| err("PCM sample", e))?;
        let mut got = Vec::new();
        self.mft.push(&s, &mut got)?;
        got.iter().map(|s| sample_bytes(s).map_err(|e| err("AAC sample", e))).filter(|r| !matches!(r, Ok(v) if v.is_empty())).collect()
    }
}

impl crate::audio::AacEncode for MfAacEncoder {
    fn asc(&self) -> Vec<u8> {
        self.asc.clone()
    }
    fn push(&mut self, pcm: &[i16]) -> Result<Vec<Vec<u8>>, String> {
        self.pending.extend_from_slice(pcm);
        let chunk = 1024 * self.channels as usize * 8;
        let mut out = Vec::new();
        while self.pending.len() >= chunk {
            let rest = self.pending.split_off(chunk);
            let block = std::mem::replace(&mut self.pending, rest);
            out.extend(self.feed(&block)?);
        }
        Ok(out)
    }
    fn flush(&mut self) -> Result<Vec<Vec<u8>>, String> {
        let mut out = Vec::new();
        if !self.pending.is_empty() {
            let block = std::mem::take(&mut self.pending);
            out.extend(self.feed(&block)?);
        }
        let mut got = Vec::new();
        self.mft.drain(&mut got)?;
        for s in got {
            let v = sample_bytes(&s).map_err(|e| err("AAC sample", e))?;
            if !v.is_empty() {
                out.push(v);
            }
        }
        Ok(out)
    }
    fn name(&self) -> &'static str {
        "Media Foundation AAC"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quality_scale_is_monotonic() {
        assert_eq!(quality_from_qp(0), 100);
        assert!(quality_from_qp(19) > quality_from_qp(23));
        assert_eq!(quality_from_qp(51), 1);
    }

    #[test]
    fn enumeration_does_not_panic() {
        let (hw, _av1, _sw) = enumerate();
        for h in hw {
            assert!(!h.name.is_empty());
        }
    }
}
