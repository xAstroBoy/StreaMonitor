//! Software H.264 through Cisco OpenH264 (built from source, BSD-2).
//! Constant-QP encode: the `-crf N` rungs of the original ladder map to a
//! fixed QP of N. OpenH264 has no B-frames, so output is in picture order.

use super::{EncodeParams, EncodedFrame, EncoderSpec, HostPic, Picture, VCodec, VideoEncoder, GOP};
use openh264::encoder::{Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile, QpRange, RateControlMode, SpsPpsStrategy, UsageType};
use openh264::formats::YUVSource;
use openh264::OpenH264API;

struct Src<'a>(&'a HostPic);

impl YUVSource for Src<'_> {
    fn dimensions(&self) -> (usize, usize) {
        (self.0.width as usize, self.0.height as usize)
    }
    fn strides(&self) -> (usize, usize, usize) {
        let cw = self.0.width.div_ceil(2) as usize;
        (self.0.width as usize, cw, cw)
    }
    fn y(&self) -> &[u8] {
        &self.0.y
    }
    fn u(&self) -> &[u8] {
        &self.0.u
    }
    fn v(&self) -> &[u8] {
        &self.0.v
    }
}

pub struct Oh264Encoder {
    enc: Encoder,
    last: Option<HostPic>,
    p: EncodeParams,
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
        let q = spec.rc.qp().clamp(10, 51);
        let threads = std::thread::available_parallelism().map(|n| n.get().min(8) as u16).unwrap_or(2);
        let cfg = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .rate_control_mode(RateControlMode::Off)
            .qp(QpRange::new(q, q))
            .profile(Profile::Main)
            .complexity(Complexity::High)
            .max_frame_rate(FrameRate::from_hz(p.fps.max(1) as f32))
            .intra_frame_period(IntraFramePeriod::from_num_frames(GOP))
            .sps_pps_strategy(SpsPpsStrategy::ConstantId)
            .skip_frames(false)
            .scene_change_detect(false)
            .num_threads(threads);
        let enc = Encoder::with_api_config(OpenH264API::from_source(), cfg).map_err(|e| format!("OpenH264 init: {e}"))?;
        Ok(Oh264Encoder { enc, last: None, p })
    }

    fn encode_pic(&mut self, pic: &HostPic) -> Result<Vec<EncodedFrame>, String> {
        let bs = self.enc.encode(&Src(pic)).map_err(|e| format!("OpenH264 encode: {e}"))?;
        let key = matches!(bs.frame_type(), FrameType::IDR | FrameType::I);
        let data = bs.to_vec();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![EncodedFrame { data, keyframe: key }])
    }
}

impl VideoEncoder for Oh264Encoder {
    fn encode(&mut self, pic: Option<Picture>) -> Result<Vec<EncodedFrame>, String> {
        match pic {
            Some(Picture::Host(h)) => {
                if h.width != self.p.width || h.height != self.p.height {
                    return Err(format!("picture {}x{} does not match encoder {}x{}", h.width, h.height, self.p.width, self.p.height));
                }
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
    fn flush(&mut self) -> Result<Vec<EncodedFrame>, String> {
        Ok(Vec::new())
    }
    fn codec(&self) -> VCodec {
        VCodec::H264
    }
}
