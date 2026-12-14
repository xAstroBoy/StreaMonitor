//! Software H.264 through Cisco OpenH264 (built from source, BSD-2).
//! Constant-QP encode: the `-crf N` rungs of the original ladder map to a
//! fixed QP of N. OpenH264 has no B-frames, so output is in picture order.
//!
//! The encoder is driven through the raw `openh264-sys2` API rather than the
//! `openh264` wrapper: the wrapper forces one slice per picture, and
//! OpenH264 only spreads work over its threads slice by slice, so with one
//! slice `iMultipleThreadIdc` does nothing. Here the picture is cut into a
//! fixed number of slices, one per worker thread.

use super::{EncodeParams, EncodedFrame, EncoderSpec, HostPic, Picture, VCodec, VideoEncoder, GOP};
use openh264_sys2 as sys;
use std::os::raw::{c_int, c_void};

/// OpenH264's own limit (`MAX_THREADS_NUM`).
const MAX_THREADS: usize = 16;

/// Worker threads (= slices) for a picture of `height` luma rows: at most
/// one slice per 4 macroblock rows, so small pictures stay one slice and a
/// 1080p picture (68 rows) gets up to 16.
fn threads_for(height: u32) -> usize {
    let cores = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2);
    if let Some(n) = std::env::var("STRIPHELPER_OH264_THREADS").ok().and_then(|v| v.parse::<usize>().ok()) {
        return n.clamp(1, MAX_THREADS);
    }
    let mb_rows = (height as usize).div_ceil(16);
    cores.min(MAX_THREADS).min((mb_rows / 4).max(1))
}

/// `iComplexityMode`: LOW unless overridden (`STRIPHELPER_OH264_COMPLEXITY=0|1|2`).
fn complexity() -> sys::ECOMPLEXITY_MODE {
    match std::env::var("STRIPHELPER_OH264_COMPLEXITY").ok().and_then(|v| v.parse::<i32>().ok()) {
        Some(1) => sys::MEDIUM_COMPLEXITY,
        Some(2) => sys::HIGH_COMPLEXITY,
        _ => sys::LOW_COMPLEXITY,
    }
}

/// H.264 level for the picture size and rate (smallest that fits, by
/// macroblocks per second; Table A-1).
fn level_for(w: u32, h: u32, fps: u32) -> sys::ELevelIdc {
    let mbs = (w.div_ceil(16) * h.div_ceil(16)) as u64;
    let rate = mbs * fps.max(1) as u64;
    let table: [(u64, u64, sys::ELevelIdc); 8] = [
        (1620, 40_500, sys::LEVEL_3_0),
        (3600, 108_000, sys::LEVEL_3_1),
        (5120, 216_000, sys::LEVEL_3_2),
        (8192, 245_760, sys::LEVEL_4_1),
        (8704, 522_240, sys::LEVEL_4_2),
        (22_080, 589_824, sys::LEVEL_5_0),
        (36_864, 983_040, sys::LEVEL_5_1),
        (36_864, 2_073_600, sys::LEVEL_5_2),
    ];
    table.iter().find(|(f, r, _)| mbs <= *f && rate <= *r).map(|t| t.2).unwrap_or(sys::LEVEL_5_2)
}

struct Raw {
    enc: *mut sys::ISVCEncoder,
}

impl Raw {
    fn vtbl(&self) -> &sys::ISVCEncoderVtbl {
        // SAFETY: `enc` is a live encoder created by WelsCreateSVCEncoder.
        unsafe { &**self.enc }
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        // SAFETY: uninitialise and destroy the encoder we created.
        unsafe {
            if let Some(f) = self.vtbl().Uninitialize {
                f(self.enc);
            }
            sys::source::APILoader::WelsDestroySVCEncoder(self.enc);
        }
    }
}

pub struct Oh264Encoder {
    raw: Raw,
    info: Box<sys::SFrameBSInfo>,
    last: Option<HostPic>,
    p: EncodeParams,
    frame: i64,
}

// SAFETY: the encoder handle is used only through `&mut self`.
unsafe impl Send for Oh264Encoder {}

impl Oh264Encoder {
    pub fn new(spec: &EncoderSpec, p: EncodeParams) -> Result<Self, String> {
        if spec.codec != VCodec::H264 {
            return Err("OpenH264 encodes H.264 only".into());
        }
        if p.ten_bit {
            return Err("OpenH264 is 8-bit only".into());
        }
        if p.width.max(p.height) > 3840 || p.width.min(p.height) > 2160 {
            return Err("OpenH264 encodes up to 3840x2160".into());
        }
        // A constant QP equal to the CRF value is far larger than x264's CRF
        // output (x264 codes P pictures ~3 QP above the CRF value); +3 lands
        // near `libx264 -crf N` in size. (The `openh264` wrapper used before
        // never set iDLayerQp, so every rung really ran at OpenH264's
        // default QP 26.) `STRIPHELPER_OH264_QP` overrides.
        let q = std::env::var("STRIPHELPER_OH264_QP").ok().and_then(|v| v.parse::<u8>().ok()).unwrap_or(spec.rc.qp().saturating_add(3)).clamp(10, 51) as c_int;
        let threads = threads_for(p.height);
        let mut enc: *mut sys::ISVCEncoder = std::ptr::null_mut();
        // SAFETY: plain C API; every pointer passed lives for the call.
        unsafe {
            if sys::source::APILoader::WelsCreateSVCEncoder(&mut enc) != 0 || enc.is_null() {
                return Err("OpenH264: cannot create encoder".into());
            }
            let raw = Raw { enc };
            let v = *raw.vtbl();
            let mut prm: sys::SEncParamExt = std::mem::zeroed();
            (v.GetDefaultParams.ok_or("OpenH264: no GetDefaultParams")?)(enc, &mut prm);
            // InitializeExt accepts only the two real-time usage types.
            prm.iUsageType = sys::CAMERA_VIDEO_REAL_TIME;
            prm.iPicWidth = p.width as c_int;
            prm.iPicHeight = p.height as c_int;
            prm.iRCMode = sys::RC_OFF_MODE;
            prm.iTargetBitrate = 0;
            prm.fMaxFrameRate = p.fps.max(1) as f32;
            prm.iTemporalLayerNum = 1;
            prm.iSpatialLayerNum = 1;
            prm.iComplexityMode = complexity();
            prm.uiIntraPeriod = GOP;
            prm.iNumRefFrame = 1;
            prm.eSpsPpsIdStrategy = sys::CONSTANT_ID;
            prm.bEnableFrameSkip = false;
            prm.bEnableSceneChangeDetect = false;
            prm.bEnableBackgroundDetection = false;
            prm.bEnableAdaptiveQuant = false;
            prm.bEnableDenoise = false;
            prm.bEnableLongTermReference = false;
            prm.iMinQp = q;
            prm.iMaxQp = q;
            prm.iMultipleThreadIdc = threads as u16;
            prm.bUseLoadBalancing = true;
            prm.iLoopFilterDisableIdc = 0;
            prm.iEntropyCodingModeFlag = 0;
            let l = &mut prm.sSpatialLayers[0];
            l.iVideoWidth = p.width as c_int;
            l.iVideoHeight = p.height as c_int;
            l.fFrameRate = p.fps.max(1) as f32;
            l.iSpatialBitrate = 0;
            l.iMaxSpatialBitrate = 0;
            l.uiProfileIdc = sys::PRO_MAIN;
            l.uiLevelIdc = level_for(p.width, p.height, p.fps);
            l.iDLayerQp = q;
            if threads > 1 {
                l.sSliceArgument.uiSliceMode = sys::SM_FIXEDSLCNUM_SLICE;
                l.sSliceArgument.uiSliceNum = threads as u32;
            } else {
                l.sSliceArgument.uiSliceMode = sys::SM_SINGLE_SLICE;
                l.sSliceArgument.uiSliceNum = 1;
            }
            let r = (v.InitializeExt.ok_or("OpenH264: no InitializeExt")?)(enc, &prm);
            if r != 0 {
                return Err(format!("OpenH264 init failed ({r})"));
            }
            let mut quiet: c_int = sys::WELS_LOG_QUIET as c_int;
            if let Some(f) = v.SetOption {
                f(enc, sys::ENCODER_OPTION_TRACE_LEVEL, &mut quiet as *mut c_int as *mut c_void);
                let mut fmt: c_int = sys::videoFormatI420 as c_int;
                f(enc, sys::ENCODER_OPTION_DATAFORMAT, &mut fmt as *mut c_int as *mut c_void);
            }
            // SFrameBSInfo is large (128 layers): keep it boxed.
            let info: Box<sys::SFrameBSInfo> = Box::new(std::mem::zeroed());
            Ok(Oh264Encoder { raw, info, last: None, p, frame: 0 })
        }
    }

    fn encode_pic(&mut self, pic: &HostPic) -> Result<Vec<EncodedFrame>, String> {
        let cw = pic.width.div_ceil(2) as c_int;
        let ms = self.frame * 1000 / self.p.fps.max(1) as i64;
        self.frame += 1;
        let src = sys::SSourcePicture {
            iColorFormat: sys::videoFormatI420 as c_int,
            iStride: [pic.width as c_int, cw, cw, 0],
            pData: [pic.y.as_ptr() as *mut u8, pic.u.as_ptr() as *mut u8, pic.v.as_ptr() as *mut u8, std::ptr::null_mut()],
            iPicWidth: pic.width as c_int,
            iPicHeight: pic.height as c_int,
            uiTimeStamp: ms,
            bPsnrY: false,
            bPsnrU: false,
            bPsnrV: false,
        };
        let v = *self.raw.vtbl();
        let encode = v.EncodeFrame.ok_or("OpenH264: no EncodeFrame")?;
        // SAFETY: the planes outlive the call and match the declared strides;
        // the encoder reads them and writes into `info`.
        let r = unsafe { encode(self.raw.enc, &src, &mut *self.info) };
        if r != 0 {
            return Err(format!("OpenH264 encode failed ({r})"));
        }
        let info = &*self.info;
        if info.eFrameType == sys::videoFrameTypeSkip || info.eFrameType == sys::videoFrameTypeInvalid {
            return Ok(Vec::new());
        }
        let key = matches!(info.eFrameType, sys::videoFrameTypeIDR | sys::videoFrameTypeI);
        let mut data = Vec::with_capacity(info.iFrameSizeInBytes.max(0) as usize);
        for layer in &info.sLayerInfo[..info.iLayerNum.clamp(0, 128) as usize] {
            let mut len = 0usize;
            for i in 0..layer.iNalCount.max(0) as usize {
                // SAFETY: OpenH264 fills iNalCount lengths for this layer.
                len += unsafe { *layer.pNalLengthInByte.add(i) }.max(0) as usize;
            }
            if len > 0 && !layer.pBsBuf.is_null() {
                // SAFETY: the layer's NALs lie back to back in pBsBuf.
                data.extend_from_slice(unsafe { std::slice::from_raw_parts(layer.pBsBuf, len) });
            }
        }
        if data.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![EncodedFrame { data, keyframe: key }])
    }

    fn check(&self, h: &HostPic) -> Result<(), String> {
        if h.width != self.p.width || h.height != self.p.height {
            return Err(format!("picture {}x{} does not match encoder {}x{}", h.width, h.height, self.p.width, self.p.height));
        }
        Ok(())
    }
}

impl VideoEncoder for Oh264Encoder {
    fn encode(&mut self, pic: Option<Picture>) -> Result<Vec<EncodedFrame>, String> {
        match pic {
            Some(Picture::Host(h)) => {
                self.check(h)?;
                let out = self.encode_pic(h)?;
                self.last = Some(h.clone());
                Ok(out)
            }
            Some(Picture::Gpu(_)) => Err("OpenH264 takes system-memory pictures".into()),
            None => {
                let last = self.last.take().unwrap_or_else(|| HostPic::black(self.p.width, self.p.height));
                let out = self.encode_pic(&last);
                self.last = Some(last);
                out
            }
        }
    }
    fn encode_owned(&mut self, pic: HostPic) -> Result<Vec<EncodedFrame>, String> {
        self.check(&pic)?;
        let out = self.encode_pic(&pic)?;
        self.last = Some(pic);
        Ok(out)
    }
    fn flush(&mut self) -> Result<Vec<EncodedFrame>, String> {
        Ok(Vec::new())
    }
    fn codec(&self) -> VCodec {
        VCodec::H264
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_and_threads() {
        assert_eq!(level_for(1920, 1080, 30), sys::LEVEL_4_1);
        assert_eq!(level_for(1280, 720, 30), sys::LEVEL_3_1);
        assert_eq!(level_for(1920, 1080, 60), sys::LEVEL_4_2);
        assert_eq!(threads_for(64), 1);
        assert!(threads_for(1080) <= MAX_THREADS);
    }
}
