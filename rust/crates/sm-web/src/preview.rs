//! Live preview images.
//!
//! `GET /api/preview/{username}/{site}[?w=<width>][&v=<version>]`
//!   JPEG of the latest frame. `ETag` is the frame version, so
//!   `If-None-Match` gives 304 without touching the pixels. With `v` equal
//!   to the current version the answer may be cached for good (the
//!   dashboard puts `previewVersion` there, so an unchanged tile costs no
//!   request at all). `w` asks for a smaller copy: tiles do not download
//!   the full frame, and `w=24` is the blur-up placeholder.
//!
//! `GET /api/stream/{username}/{site}[?fps=<n>][&w=<width>]`
//!   MJPEG (multipart/x-mixed-replace) for the large live view. While a
//!   client is connected the recorder runs its smooth live tier for that
//!   bot (`Control::live_view`): every frame, up to 30 fps, released by
//!   the media timestamps. `fps` (default 30) only thins that out.

use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use image::codecs::jpeg::JpegEncoder;
use image::RgbImage;
use parking_lot::Mutex;
use serde::Deserialize;
use sm_core::PreviewFrame;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Encoded copies of the latest frame per (bot, width).
#[derive(Default)]
pub struct ThumbCache {
    map: Mutex<HashMap<(String, u32), (u64, Bytes)>>,
}

impl ThumbCache {
    fn get(&self, id: &str, w: u32, version: u64) -> Option<Bytes> {
        let m = self.map.lock();
        m.get(&(id.to_string(), w)).filter(|(v, _)| *v == version).map(|(_, b)| b.clone())
    }
    fn put(&self, id: &str, w: u32, version: u64, data: Bytes) {
        let mut m = self.map.lock();
        if m.len() > 8192 {
            m.clear();
        }
        m.insert((id.to_string(), w), (version, data));
    }
}

fn to_rgb(frame: &PreviewFrame) -> Option<RgbImage> {
    let px = frame.width as usize * frame.height as usize;
    if px > 0 && frame.rgba.len() >= px * 4 {
        let mut rgb = Vec::with_capacity(px * 3);
        for p in frame.rgba[..px * 4].chunks_exact(4) {
            rgb.extend_from_slice(&p[..3]);
        }
        return RgbImage::from_raw(frame.width, frame.height, rgb);
    }
    let jpeg = frame.jpeg.as_ref()?;
    image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg).ok().map(|i| i.into_rgb8())
}

fn encode_jpeg(img: &RgbImage, quality: u8) -> Option<Bytes> {
    let mut out = Vec::with_capacity(img.as_raw().len() / 8 + 1024);
    JpegEncoder::new_with_quality(&mut out, quality).encode_image(img).ok()?;
    Some(Bytes::from(out))
}

/// JPEG of `frame`, `width` pixels wide (0 = as it is).
fn render(frame: &PreviewFrame, width: u32) -> Option<Bytes> {
    let src_w = if frame.width > 0 { frame.width } else { u32::MAX };
    if width == 0 || width >= src_w {
        if let Some(j) = &frame.jpeg {
            return Some(j.clone());
        }
        return encode_jpeg(&to_rgb(frame)?, 82);
    }
    let img = to_rgb(frame)?;
    if width >= img.width() {
        return frame.jpeg.clone().or_else(|| encode_jpeg(&img, 82));
    }
    let h = ((img.height() as u64 * width as u64) / img.width().max(1) as u64).max(1) as u32;
    let small = image::imageops::thumbnail(&img, width, h);
    encode_jpeg(&small, if width <= 64 { 50 } else { 80 })
}

async fn jpeg_for(st: &AppState, id: &str, frame: PreviewFrame, width: u32) -> Option<Bytes> {
    if width == 0 {
        if let Some(j) = &frame.jpeg {
            return Some(j.clone());
        }
    }
    if let Some(hit) = st.thumbs.get(id, width, frame.version) {
        return Some(hit);
    }
    let version = frame.version;
    let data = tokio::task::spawn_blocking(move || render(&frame, width)).await.ok()??;
    st.thumbs.put(id, width, version, data.clone());
    Some(data)
}

/// Widths are snapped to a few steps so the cache stays small.
fn snap_width(w: Option<u32>) -> u32 {
    match w {
        None | Some(0) => 0,
        Some(w) if w <= 32 => 24,
        Some(w) if w <= 200 => 160,
        Some(w) if w <= 360 => 320,
        Some(w) if w <= 520 => 480,
        Some(w) if w <= 800 => 720,
        Some(_) => 0,
    }
}

#[derive(Deserialize)]
pub struct PreviewQuery {
    w: Option<u32>,
    v: Option<u64>,
}

pub async fn preview(
    State(st): State<AppState>,
    Path((username, site)): Path<(String, String)>,
    Query(q): Query<PreviewQuery>,
    headers: HeaderMap,
) -> Response {
    let id = sm_core::bot_id(&username, &site);
    let Some(frame) = st.ctl.preview(&id, 0) else {
        return (StatusCode::NOT_FOUND, [(header::CACHE_CONTROL, "no-store")], "No preview available").into_response();
    };
    let width = snap_width(q.w);
    let etag = format!("\"{}-{}\"", frame.version, width);
    // A URL that names the version never changes its content.
    let cache = if q.v == Some(frame.version) { "private, max-age=31536000, immutable" } else { "private, no-cache" };
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.split(',').any(|t| t.trim().trim_start_matches("W/") == etag));
    if fresh {
        return (StatusCode::NOT_MODIFIED, [(header::ETAG, etag.as_str()), (header::CACHE_CONTROL, cache)]).into_response();
    }
    let version = frame.version;
    match jpeg_for(&st, &id, frame, width).await {
        Some(data) => (
            [
                (header::CONTENT_TYPE, "image/jpeg".to_string()),
                (header::ETAG, etag),
                (header::CACHE_CONTROL, cache.to_string()),
                (header::HeaderName::from_static("x-preview-version"), version.to_string()),
            ],
            data,
        )
            .into_response(),
        None => (StatusCode::INTERNAL_SERVER_ERROR, "Preview could not be encoded").into_response(),
    }
}

#[derive(Deserialize)]
pub struct StreamQuery {
    fps: Option<u32>,
    w: Option<u32>,
}

struct StreamState {
    st: AppState,
    id: String,
    width: u32,
    last: u64,
    last_frame: Instant,
    min_gap: Duration,
    opened: bool,
    /// Keeps the recorder's smooth live tier running while this client is
    /// connected.
    _view: sm_core::recorder::LiveViewGuard,
    /// Key of this stream's frames in the thumbnail cache (their versions
    /// are not those of the tile previews).
    cache_id: String,
}

pub async fn stream(State(st): State<AppState>, Path((username, site)): Path<(String, String)>, Query(q): Query<StreamQuery>) -> Response {
    const BOUNDARY: &str = "frame";
    let fps = q.fps.unwrap_or(30).clamp(1, 30);
    let id = sm_core::bot_id(&username, &site);
    let state = StreamState {
        _view: st.ctl.live_view(&id),
        cache_id: format!("live:{id}"),
        st,
        id,
        width: snap_width(q.w),
        last: 0,
        last_frame: Instant::now(),
        min_gap: Duration::from_millis(1000 / fps as u64),
        opened: false,
    };
    let body = futures::stream::unfold(state, |mut s| async move {
        loop {
            // ends when the server stops or no frame came for 20 s
            if s.last_frame.elapsed() > Duration::from_secs(20) {
                return None;
            }
            let frame = tokio::select! {
                _ = s.st.shutdown.cancelled() => return None,
                f = s.st.ctl.wait_live_frame(&s.id, s.last, 1000) => f,
            };
            let Some(frame) = frame else { continue };
            if frame.version == s.last {
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
            // Frames arrive already paced by their timestamps and are
            // sent as they come: waiting here would only add judder. A
            // client that asked for a lower rate gets frames left out.
            let early = s.last != 0 && s.last_frame.elapsed() < s.min_gap.mul_f32(0.8);
            s.last = frame.version;
            if early {
                continue;
            }
            s.last_frame = Instant::now();
            let Some(jpg) = jpeg_for(&s.st, &s.cache_id, frame, s.width).await else { continue };
            // A browser paints a frame only once the next part has begun
            // (boundary and headers), so with the usual layout the picture
            // lags one frame behind: seconds, at the rate previews are
            // captured. Each chunk therefore ends with the head of the
            // part that follows, which is why there is no Content-Length.
            const HEAD: &str = "Content-Type: image/jpeg\r\n\r\n";
            let mut part = Vec::with_capacity(jpg.len() + 128);
            if !s.opened {
                s.opened = true;
                part.extend_from_slice(format!("--{BOUNDARY}\r\n{HEAD}").as_bytes());
            }
            part.extend_from_slice(&jpg);
            part.extend_from_slice(format!("\r\n--{BOUNDARY}\r\n{HEAD}").as_bytes());
            return Some((Ok::<_, std::io::Error>(Bytes::from(part)), s));
        }
    });
    (
        [
            (header::CONTENT_TYPE, format!("multipart/x-mixed-replace; boundary={BOUNDARY}")),
            (header::CACHE_CONTROL, "no-cache, no-store, must-revalidate".to_string()),
        ],
        Body::from_stream(body),
    )
        .into_response()
}
