//! Video decoders behind one interface: OpenH264 for H.264 (Cisco's C
//! decoder compiled into the binary), nanocodec for HEVC (pure Rust).
//!
//! [`VideoDecoder`] takes Annex B [`Packet`]s in decode order and returns
//! pictures in presentation order with their timestamps. Every decoder call
//! runs under [`crate::error::guard`]; after a panic or a fatal error the
//! decoder is rebuilt and waits for the next keyframe.

use crate::error::{guard, Error, Result};
use crate::frame::YuvFrame;
use crate::params::{self, CodecConfig, ColorInfo};
use sm_media::{Codec, Packet, TrackInfo};
use std::collections::{BTreeMap, HashMap};

/// Which packets to decode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DecodeMode {
    /// Every packet: needed for exact seeking and smooth live video.
    #[default]
    All,
    /// Keyframes only: almost free, one picture per GOP.
    KeyframesOnly,
}

/// Static configuration of a decoder, from the track.
#[derive(Debug, Clone)]
pub struct StreamParams {
    pub codec: Codec,
    pub timescale: u32,
    pub config: Option<CodecConfig>,
    /// Colour signalled by the container (used when the bitstream is silent).
    pub container_color: Option<ColorInfo>,
    /// Pictures wider than this may come out already scaled down (the GPU
    /// decoder scales for free). `None`: full size.
    pub max_width: Option<u32>,
}

impl StreamParams {
    pub fn from_track(track: &TrackInfo) -> Self {
        let config = track.codec_private.as_deref().and_then(|cp| match track.codec {
            Codec::H264 => params::parse_avcc(cp),
            Codec::Hevc => params::parse_hvcc(cp),
            _ => None,
        });
        Self { codec: track.codec, timescale: track.timescale.max(1), config, container_color: None, max_width: None }
    }
}

/// True when this build decodes `codec` natively.
pub fn supports(codec: Codec) -> bool {
    match codec {
        Codec::H264 => true,
        Codec::Hevc => cfg!(any(feature = "hevc", feature = "sm-hevc")) || crate::nvdec::available(),
        _ => false,
    }
}

/// The `decoder` setting: where video is decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DecoderPreference {
    /// GPU (NVDEC) for full-rate decoding (open live views) when present,
    /// CPU for keyframe-only work (tiles, thumbnails).
    Auto,
    /// GPU whenever present, also for keyframes.
    Gpu,
    /// Never the GPU (the default).
    #[default]
    Cpu,
}

impl DecoderPreference {
    /// "auto" | "gpu" | "cpu"; empty or unknown values mean the CPU.
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "gpu" | "nvdec" | "hw" => Self::Gpu,
            "auto" => Self::Auto,
            _ => Self::Cpu,
        }
    }
}

/// Starts as [`DecoderPreference::Cpu`] (discriminant 2): tools that never
/// set a preference decode on the CPU.
static PREFERENCE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(DecoderPreference::Cpu as u8);

/// Process-wide decoder preference (from the app's settings).
pub fn set_decoder_preference(p: DecoderPreference) {
    PREFERENCE.store(p as u8, std::sync::atomic::Ordering::Relaxed);
}

pub fn decoder_preference() -> DecoderPreference {
    match PREFERENCE.load(std::sync::atomic::Ordering::Relaxed) {
        0 => DecoderPreference::Auto,
        1 => DecoderPreference::Gpu,
        _ => DecoderPreference::Cpu,
    }
}

pub(crate) trait Backend: Send {
    /// Decode one access unit (Annex B). `tag` comes back with the
    /// picture it produced (H.264, NVDEC) or is ignored (HEVC CPU, display order).
    fn decode(&mut self, data: &[u8], tag: u64) -> Result<Vec<(Option<u64>, YuvFrame)>>;
    fn flush(&mut self) -> Result<Vec<(Option<u64>, YuvFrame)>>;
    fn name(&self) -> &'static str;
    /// `false`: the caller discards the pictures the next calls return, so
    /// a backend may skip copying their pixels (size and tag are still
    /// needed) and return frames with empty planes.
    fn set_keep_pixels(&mut self, _keep: bool) {}
}

fn new_backend(codec: Codec, gpu: bool, max_width: Option<u32>) -> Result<Box<dyn Backend>> {
    if gpu {
        match crate::nvdec::NvDec::new(codec, max_width) {
            Ok(d) => return Ok(Box::new(d)),
            Err(e) => tracing::debug!(target: "sm_decode", "GPU decoder unavailable, using the CPU: {e}"),
        }
    }
    match codec {
        Codec::H264 => Ok(Box::new(h264::OpenH264::new()?)),
        #[cfg(feature = "sm-hevc")]
        Codec::Hevc => Ok(Box::new(smhevc::SmHevc::new())),
        #[cfg(all(feature = "hevc", not(feature = "sm-hevc")))]
        Codec::Hevc => Ok(Box::new(hevc::Nanocodec::new())),
        other => Err(Error::unsupported(format!("no decoder for {other:?}"))),
    }
}

/// A contained, self-healing video decoder.
pub struct VideoDecoder {
    params: StreamParams,
    backend: Option<Box<dyn Backend>>,
    mode: DecodeMode,
    /// Skip until the next keyframe (start, after a reset or an error).
    need_key: bool,
    headers_sent: bool,
    next_tag: u64,
    /// tag -> (pts, keyframe) for pictures still inside the decoder.
    pending: HashMap<u64, (i64, bool)>,
    /// pts -> (tag, keyframe), the same set in presentation order.
    pending_by_pts: BTreeMap<(i64, u64), bool>,
    start_pts: Option<i64>,
    color: Option<ColorInfo>,
    /// Consecutive failures; the decoder is rebuilt after a few.
    failures: u32,
    /// The GPU decoder failed on this stream: stay on the CPU.
    gpu_failed: bool,
    /// Frames from the current backend (a GPU decoder that never produced
    /// one and errors is abandoned).
    backend_frames: u64,
    /// Under [`DecoderPreference::Auto`], use the GPU (continuous playback:
    /// the open live view). Off for seeks and thumbnails, where opening a
    /// GPU session per grab costs more than it saves.
    auto_gpu: bool,
    /// pts of the keyframe decoding (re)started at, until the next keyframe.
    lead_cutoff: Option<i64>,
    /// Pictures before this pts are not wanted (a seek): while every packet
    /// fed so far is earlier, the backend may skip copying pixels.
    discard_before: Option<i64>,
    max_fed_pts: Option<i64>,
    pub stats: DecodeStats,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeStats {
    pub packets_in: u64,
    pub packets_decoded: u64,
    pub frames_out: u64,
    pub errors: u64,
    pub panics: u64,
    pub resets: u64,
}

impl VideoDecoder {
    pub fn new(params: StreamParams, mode: DecodeMode) -> Result<Self> {
        if !supports(params.codec) {
            return Err(Error::unsupported(format!("no native decoder for {:?}", params.codec)));
        }
        let color = params.config.as_ref().and_then(|c| sps_color(params.codec, c));
        Ok(Self {
            params,
            backend: None,
            mode,
            need_key: true,
            headers_sent: false,
            next_tag: 0,
            pending: HashMap::new(),
            pending_by_pts: BTreeMap::new(),
            start_pts: None,
            color,
            failures: 0,
            gpu_failed: false,
            backend_frames: 0,
            auto_gpu: false,
            lead_cutoff: None,
            discard_before: None,
            max_fed_pts: None,
            stats: DecodeStats::default(),
        })
    }

    /// Pictures with a pts below `pts` will be thrown away by the caller
    /// (seeking to a later frame). Until a packet at or past it is fed,
    /// they come out with the right size and timestamps but empty planes
    /// (`y.is_empty()`), which saves copying and converting them.
    pub fn set_discard_before(&mut self, pts: Option<i64>) {
        self.discard_before = pts;
    }

    /// Let [`DecoderPreference::Auto`] pick the GPU for this decoder (set by
    /// the live view). Takes effect with the next backend.
    pub fn set_auto_gpu(&mut self, on: bool) {
        self.auto_gpu = on;
    }

    /// Whether the GPU should be used for the next backend.
    fn want_gpu(&self) -> bool {
        if self.gpu_failed {
            return false;
        }
        match decoder_preference() {
            DecoderPreference::Cpu => false,
            DecoderPreference::Gpu => crate::nvdec::available(),
            DecoderPreference::Auto => self.auto_gpu && self.mode == DecodeMode::All && crate::nvdec::available(),
        }
    }

    /// "gpu", "openh264", "hevc-rust", or "" before the first packet.
    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            Some(b) => b.name(),
            None if self.want_gpu() => "gpu",
            None => match self.params.codec {
                Codec::H264 => "openh264",
                _ => "hevc-rust",
            },
        }
    }

    /// Scale-on-decode hint for the GPU backend.
    pub fn set_max_width(&mut self, w: Option<u32>) {
        self.params.max_width = w;
    }

    pub fn for_track(track: &TrackInfo, mode: DecodeMode) -> Result<Self> {
        Self::new(StreamParams::from_track(track), mode)
    }

    pub fn mode(&self) -> DecodeMode {
        self.mode
    }

    /// Switch modes; takes effect at the next keyframe.
    pub fn set_mode(&mut self, mode: DecodeMode) {
        if mode != self.mode {
            self.mode = mode;
            // A new backend: the GPU / CPU choice depends on the mode, and
            // decoding restarts at the next keyframe either way.
            self.reset();
        }
    }

    /// Timestamps of output frames are relative to this pts (default: the
    /// first packet seen).
    pub fn set_start_pts(&mut self, pts: i64) {
        self.start_pts = Some(pts);
    }

    pub fn set_container_color(&mut self, color: Option<ColorInfo>) {
        self.params.container_color = color;
    }

    /// Drop all state; decoding resumes at the next keyframe.
    pub fn reset(&mut self) {
        self.backend = None;
        self.need_key = true;
        self.headers_sent = false;
        self.pending.clear();
        self.pending_by_pts.clear();
        self.backend_frames = 0;
        self.stats.resets += 1;
    }

    /// Decode one packet. Returns the pictures it completed (often none or
    /// one; several when a reordering stream releases a group). Bad data
    /// is not an error: the packet is skipped and decoding resyncs.
    pub fn decode(&mut self, pkt: &Packet) -> Vec<YuvFrame> {
        self.stats.packets_in += 1;
        if self.start_pts.is_none() {
            self.start_pts = Some(pkt.pts);
        }
        // Learn colour / new parameter sets carried in-band.
        if pkt.keyframe {
            if let Some(c) = inband_color(self.params.codec, &pkt.data) {
                self.color = Some(c);
            }
        }
        if self.need_key {
            if !pkt.keyframe {
                return Vec::new();
            }
            self.need_key = false;
            self.lead_cutoff = Some(pkt.pts);
        } else if pkt.keyframe {
            // From the second keyframe on, leading pictures have their references.
            self.lead_cutoff = None;
        }
        // Leading pictures of the keyframe decoding started at (open GOP:
        // HEVC RASL, H.264 B-frames before a recovery point) reference the
        // previous GOP. Decoders drop or garble them, and an unanswered pts
        // would shift every later label, so they are not decoded at all.
        if !pkt.keyframe && self.lead_cutoff.is_some_and(|k| pkt.pts < k) {
            return Vec::new();
        }
        if self.mode == DecodeMode::KeyframesOnly && !pkt.keyframe {
            return Vec::new();
        }
        if pkt.data.is_empty() {
            return Vec::new();
        }
        let mut data_owned;
        let mut data: &[u8] = &pkt.data;
        if !self.headers_sent {
            if let Some(cfg) = &self.params.config {
                data_owned = cfg.annexb();
                data_owned.extend_from_slice(&pkt.data);
                data = &data_owned;
            }
        }
        if self.mode == DecodeMode::KeyframesOnly && self.params.codec == Codec::Hevc && self.headers_sent {
            // Each keyframe stands alone: an end-of-sequence NAL in front
            // makes a CRA behave like the first picture of a stream.
            data_owned = vec![0, 0, 0, 1, 36 << 1, 1];
            data_owned.extend_from_slice(&pkt.data);
            data = &data_owned;
        }
        let tag = self.next_tag;
        self.next_tag += 1;
        self.pending.insert(tag, (pkt.pts, pkt.keyframe));
        self.pending_by_pts.insert((pkt.pts, tag), pkt.keyframe);

        let codec = self.params.codec;
        let (gpu, max_width) = (self.want_gpu(), self.params.max_width);
        // Pictures out of this call are no later than the latest packet in.
        let max_fed = self.max_fed_pts.map_or(pkt.pts, |m| m.max(pkt.pts));
        self.max_fed_pts = Some(max_fed);
        let keep = self.discard_before.is_none_or(|d| max_fed >= d);
        let backend = &mut self.backend;
        let result = guard(|| {
            if backend.is_none() {
                *backend = Some(new_backend(codec, gpu, max_width)?);
            }
            let b = backend.as_mut().expect("created above");
            b.set_keep_pixels(keep);
            b.decode(data, tag)
        });
        self.headers_sent = true;
        match result {
            Ok(frames) => {
                self.stats.packets_decoded += 1;
                self.failures = 0;
                self.backend_frames += frames.len() as u64;
                self.finish(frames)
            }
            Err(e) => {
                self.stats.errors += 1;
                if matches!(e, Error::Panic(_)) {
                    self.stats.panics += 1;
                }
                self.forget(tag);
                self.failures += 1;
                tracing::debug!(target: "sm_decode", "decode error ({} in a row): {e}", self.failures);
                let on_gpu = self.backend.as_ref().is_some_and(|b| b.name() == "gpu");
                if on_gpu && self.backend_frames == 0 {
                    // This stream does not work on the GPU (caps, profile): CPU from now on.
                    tracing::info!(target: "sm_decode", "GPU decode failed ({e}); continuing on the CPU");
                    self.gpu_failed = true;
                    self.reset();
                } else if matches!(e, Error::Panic(_) | Error::Unsupported(_)) || self.failures >= 3 {
                    self.reset();
                }
                Vec::new()
            }
        }
    }

    /// End of stream: return every picture still held for reordering.
    pub fn flush(&mut self) -> Vec<YuvFrame> {
        let Some(backend) = self.backend.as_mut() else { return Vec::new() };
        backend.set_keep_pixels(true);
        match guard(|| backend.flush()) {
            Ok(frames) => {
                let out = self.finish(frames);
                self.pending.clear();
                self.pending_by_pts.clear();
                out
            }
            Err(_) => {
                self.reset();
                Vec::new()
            }
        }
    }

    fn forget(&mut self, tag: u64) {
        if let Some((pts, _)) = self.pending.remove(&tag) {
            self.pending_by_pts.remove(&(pts, tag));
        }
    }

    fn finish(&mut self, frames: Vec<(Option<u64>, YuvFrame)>) -> Vec<YuvFrame> {
        let mut out = Vec::with_capacity(frames.len());
        for (tag, mut frame) in frames {
            // Tagged pictures (H.264) carry their own packet; untagged ones
            // (HEVC) come in presentation order and take the lowest pending pts.
            let entry = match tag.and_then(|t| self.pending.get(&t).map(|&(p, k)| (t, p, k))) {
                Some(e) => Some(e),
                None => self.pending_by_pts.iter().next().map(|(&(p, t), &k)| (t, p, k)),
            };
            if let Some((t, pts, key)) = entry {
                self.forget(t);
                frame.pts = pts;
                frame.keyframe = key;
            }
            let ts = self.params.timescale as f64;
            frame.time = (frame.pts - self.start_pts.unwrap_or(0)) as f64 / ts;
            if let Some(c) = self.color.or(self.params.container_color) {
                frame.color = c;
            }
            self.stats.frames_out += 1;
            out.push(frame);
        }
        // Bound the bookkeeping if a decoder silently drops pictures.
        while self.pending.len() > 64 {
            let Some((&(p, t), _)) = self.pending_by_pts.iter().next() else { break };
            self.pending_by_pts.remove(&(p, t));
            self.pending.remove(&t);
        }
        out
    }
}

fn sps_color(codec: Codec, cfg: &CodecConfig) -> Option<ColorInfo> {
    if codec != Codec::H264 {
        return None;
    }
    cfg.parameter_sets.iter().find_map(|ps| params::parse_h264_sps(ps).and_then(|s| s.color))
}

fn inband_color(codec: Codec, data: &[u8]) -> Option<ColorInfo> {
    if codec != Codec::H264 {
        return None;
    }
    params::annexb_nals(data).into_iter().filter(|n| !n.is_empty() && n[0] & 0x1f == 7).find_map(|n| params::parse_h264_sps(n).and_then(|s| s.color))
}

mod h264 {
    use super::*;
    use openh264_sys2 as sys;
    use std::ptr::null_mut;

    pub struct OpenH264 {
        dec: openh264::decoder::Decoder,
        keep: bool,
    }

    // SAFETY: the decoder instance is owned by this struct and only used
    // through `&mut self`; OpenH264 decoder instances have no thread
    // affinity.
    unsafe impl Send for OpenH264 {}

    impl OpenH264 {
        pub fn new() -> Result<Self> {
            let mut dec = openh264::decoder::Decoder::new().map_err(|e| Error::invalid(format!("openh264 init: {e}")))?;
            // Conceal damaged slices from the previous picture, as ffmpeg and
            // NVDEC do. Off (the crate default), one bad byte in a keyframe
            // drops the whole GOP: a corrupted recording showed 3 pictures
            // in 20 s.
            let mut con: i32 = sys::ERROR_CON_SLICE_MV_COPY_CROSS_IDR;
            // SAFETY: the option pointer is valid for the duration of the call.
            unsafe { dec.raw_api().set_option(sys::DECODER_OPTION_ERROR_CON_IDC, (&raw mut con).cast()) };
            Ok(Self { dec, keep: true })
        }

        /// Copy the picture OpenH264 returned in `dst` / `info` (only its
        /// size when `keep` is false).
        fn take(dst: &[*mut u8; 3], info: &sys::SBufferInfo, keep: bool) -> Option<(Option<u64>, YuvFrame)> {
            if info.iBufferStatus != 1 || dst.iter().any(|p| p.is_null()) {
                return None;
            }
            // SAFETY: iBufferStatus == 1 means `UsrData.sSystemBuffer` is the
            // active union member and describes the three planes in `dst`,
            // which stay valid until the next decoder call.
            unsafe {
                let b = info.UsrData.sSystemBuffer;
                let (w, h) = (b.iWidth, b.iHeight);
                let (ys, cs) = (b.iStride[0], b.iStride[1]);
                if w <= 0 || h <= 0 || ys < w || cs < (w + 1) / 2 || w > 16384 || h > 16384 {
                    return None;
                }
                if !keep {
                    return Some((None, YuvFrame::empty(w as u32, h as u32)));
                }
                let ch = (h as usize).div_ceil(2);
                let y = std::slice::from_raw_parts(dst[0], ys as usize * h as usize);
                let u = std::slice::from_raw_parts(dst[1], cs as usize * ch);
                let v = std::slice::from_raw_parts(dst[2], cs as usize * ch);
                let frame = YuvFrame::from_planes(w as u32, h as u32, y, ys as usize, u, cs as usize, v, cs as usize)?;
                // OpenH264 releases pictures in display order, but with
                // B-frames `uiOutYuvTimeStamp` names the latest input rather
                // than the picture (measured: labels two frames late). The
                // caller takes the lowest pending pts instead.
                Some((None, frame))
            }
        }
    }

    impl Backend for OpenH264 {
        fn name(&self) -> &'static str {
            "openh264"
        }

        fn set_keep_pixels(&mut self, keep: bool) {
            self.keep = keep;
        }

        fn decode(&mut self, data: &[u8], tag: u64) -> Result<Vec<(Option<u64>, YuvFrame)>> {
            if data.len() > i32::MAX as usize {
                return Err(Error::invalid("packet too large"));
            }
            let mut dst = [null_mut::<u8>(); 3];
            let mut info = sys::SBufferInfo { uiInBsTimeStamp: tag, ..Default::default() };
            // SAFETY: `data` outlives the call; `dst` and `info` are valid
            // out-parameters of the sizes OpenH264 expects.
            let state = unsafe { self.dec.raw_api().decode_frame_no_delay(data.as_ptr(), data.len() as i32, dst.as_mut_ptr(), &mut info) };
            let mut out = Vec::new();
            if let Some(f) = Self::take(&dst, &info, self.keep) {
                out.push(f);
            }
            // Errors that still produced a picture (concealed) are fine;
            // without one, report them.
            if out.is_empty() && state != sys::dsErrorFree as i32 && state & sys::dsFramePending as i32 == 0 {
                return Err(Error::invalid(format!("openh264 state {state:#x}")));
            }
            Ok(out)
        }

        fn flush(&mut self) -> Result<Vec<(Option<u64>, YuvFrame)>> {
            let mut out = Vec::new();
            let mut eos: i32 = 1;
            // SAFETY: option pointers are valid for the duration of each call.
            unsafe {
                let api = self.dec.raw_api();
                api.set_option(sys::DECODER_OPTION_END_OF_STREAM, (&raw mut eos).cast());
                for _ in 0..32 {
                    let mut remaining: i32 = 0;
                    api.get_option(sys::DECODER_OPTION_NUM_OF_FRAMES_REMAINING_IN_BUFFER, (&raw mut remaining).cast());
                    if remaining <= 0 {
                        break;
                    }
                    let mut dst = [null_mut::<u8>(); 3];
                    let mut info = sys::SBufferInfo::default();
                    api.flush_frame(dst.as_mut_ptr(), &mut info);
                    match Self::take(&dst, &info, true) {
                        Some(f) => out.push(f),
                        None => break,
                    }
                }
            }
            Ok(out)
        }
    }
}

/// sm-hevc: FFmpeg's HEVC decoder ported to safe Rust (LGPL-2.1-or-later).
/// Pictures come out in display order, tagged with their access unit.
#[cfg(feature = "sm-hevc")]
mod smhevc {
    use super::*;

    pub struct SmHevc {
        dec: sm_hevc::Decoder,
        keep: bool,
    }

    impl SmHevc {
        pub fn new() -> Self {
            Self { dec: sm_hevc::Decoder::new(), keep: true }
        }

        fn convert(f: sm_hevc::DecodedFrame, keep: bool) -> (Option<u64>, YuvFrame) {
            let shift = f.bit_depth.saturating_sub(8);
            let to8 = |p: &[u16]| -> Vec<u8> {
                if !keep {
                    return Vec::new();
                }
                if shift == 0 {
                    // 8-bit: a plain narrowing copy (vectorizes).
                    p.iter().map(|&v| v as u8).collect()
                } else {
                    p.iter().map(|&v| (v >> shift).min(255) as u8).collect()
                }
            };
            let c = &f.colour;
            let color = ColorInfo::from_h273(if c.described { c.matrix } else { 2 }, c.full_range);
            let frame = YuvFrame {
                width: f.width as u32,
                height: f.height as u32,
                y: to8(&f.y),
                u: to8(&f.u),
                v: to8(&f.v),
                color,
                pts: 0,
                time: 0.0,
                keyframe: f.keyframe,
            };
            (f.tag, frame)
        }
    }

    impl Backend for SmHevc {
        fn name(&self) -> &'static str {
            "hevc-rust"
        }

        fn decode(&mut self, data: &[u8], tag: u64) -> Result<Vec<(Option<u64>, YuvFrame)>> {
            let keep = self.keep;
            Ok(self.dec.decode(data, Some(tag)).into_iter().map(|f| Self::convert(f, keep)).collect())
        }

        fn flush(&mut self) -> Result<Vec<(Option<u64>, YuvFrame)>> {
            Ok(self.dec.flush().into_iter().map(|f| Self::convert(f, true)).collect())
        }

        fn set_keep_pixels(&mut self, keep: bool) {
            self.keep = keep;
        }
    }
}

#[cfg(all(feature = "hevc", not(feature = "sm-hevc")))]
mod hevc {
    use super::*;
    use nc_common::{PlaneIndex, Sample, ShownPicture};

    pub struct Nanocodec {
        dec: nc_hevc::Decoder,
    }

    // SAFETY: nc_hevc::Decoder is !Send only because it keeps parameter
    // sets and slice headers in `Rc`s. Every one of those `Rc`s is owned by
    // the decoder itself: its public API returns borrows, copies or `Arc`s,
    // never an `Rc`, and it uses no thread-locals. Moving the decoder as a
    // whole to another thread therefore never shares a non-atomic reference
    // count between threads. It is only ever used through `&mut self`.
    unsafe impl Send for Nanocodec {}

    impl Nanocodec {
        pub fn new() -> Self {
            Self { dec: nc_hevc::Decoder::new() }
        }

        fn color(&self) -> ColorInfo {
            match self.dec.colour() {
                Some(c) => ColorInfo::from_h273(c.description.map(|d| d.matrix).unwrap_or(2), c.full_range),
                None => ColorInfo::default(),
            }
        }

        fn copy<T: Sample + Copy + Into<u32>>(pic: &ShownPicture<'_, T>, shift: u32, color: ColorInfo) -> Option<YuvFrame> {
            let (w, h) = (pic.width(), pic.height());
            let (cw, ch) = crate::frame::chroma_dims(w as u32, h as u32);
            let mut planes: [Vec<u8>; 3] = Default::default();
            for (i, idx) in [PlaneIndex::Y, PlaneIndex::U, PlaneIndex::V].into_iter().enumerate() {
                let (pw, ph) = if i == 0 { (w, h) } else { (cw as usize, ch as usize) };
                let view = pic.plane(idx);
                let mut out = Vec::with_capacity(pw * ph);
                if view.width() == 0 || view.height() == 0 {
                    out.resize(pw * ph, 128); // monochrome
                } else {
                    // 4:2:2 / 4:4:4 chroma is resampled to 4:2:0 by picking rows/cols.
                    let (sx, sy) = (view.width().max(1) as f64 / pw as f64, view.height().max(1) as f64 / ph as f64);
                    for row in 0..ph {
                        let src = view.row(((row as f64 * sy) as usize).min(view.height() - 1));
                        for col in 0..pw {
                            let v: u32 = src[((col as f64 * sx) as usize).min(src.len() - 1)].into();
                            out.push((v >> shift).min(255) as u8);
                        }
                    }
                }
                planes[i] = out;
            }
            let [y, u, v] = planes;
            Some(YuvFrame { width: w as u32, height: h as u32, y, u, v, color, pts: 0, time: 0.0, keyframe: false })
        }

        fn collect(&mut self, out: &mut Vec<(Option<u64>, YuvFrame)>) {
            let color = self.color();
            loop {
                let frame = if let Some(p) = self.dec.shown() {
                    Self::copy(&p, 0, color)
                } else if let Some((p, depths)) = self.dec.shown_high() {
                    Self::copy(&p, depths.luma.bits().saturating_sub(8), color)
                } else {
                    None
                };
                if let Some(f) = frame {
                    out.push((None, f));
                }
                if !self.dec.next_shown() {
                    break;
                }
            }
        }
    }

    impl Backend for Nanocodec {
        fn name(&self) -> &'static str {
            "hevc-rust"
        }

        fn decode(&mut self, data: &[u8], _tag: u64) -> Result<Vec<(Option<u64>, YuvFrame)>> {
            let mut out = Vec::new();
            match self.dec.decode_shown_any_depth(data) {
                Ok(()) => self.collect(&mut out),
                Err(e) => return Err(Error::invalid(format!("hevc: {e}"))),
            }
            Ok(out)
        }

        fn flush(&mut self) -> Result<Vec<(Option<u64>, YuvFrame)>> {
            self.dec.flush().map_err(|e| Error::invalid(format!("hevc flush: {e}")))?;
            let color = self.color();
            let mut out = Vec::new();
            while let Some(p) = self.dec.next_output() {
                let f = match &p {
                    nc_common::DecodedPicture::Eight(o) => Self::copy(&o.view(), 0, color),
                    nc_common::DecodedPicture::High(o) => Self::copy(&o.view(), o.depths.luma.bits().saturating_sub(8), color),
                };
                if let Some(f) = f {
                    out.push((None, f));
                }
            }
            Ok(out)
        }
    }
}
