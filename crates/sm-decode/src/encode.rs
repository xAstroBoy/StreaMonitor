//! Image encoding (pure Rust, through the `image` crate).

use crate::error::{Error, Result};
use image::ImageEncoder;

fn err(e: image::ImageError) -> Error {
    Error::invalid(format!("encode: {e}"))
}

pub fn jpeg_rgb(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(rgb.len() / 8);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality.clamp(1, 100)).write_image(rgb, width, height, image::ExtendedColorType::Rgb8).map_err(err)?;
    Ok(out)
}

pub fn jpeg_rgba(rgba: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    fast_jpeg(rgba, width, height, quality, jpeg_encoder::ColorType::Rgba)
}

/// SIMD JPEG encoder (several times faster than `jpeg_rgb`): live frames.
pub fn fast_jpeg_rgb(rgb: &[u8], width: u32, height: u32, quality: u8) -> Result<Vec<u8>> {
    fast_jpeg(rgb, width, height, quality, jpeg_encoder::ColorType::Rgb)
}

fn fast_jpeg(px: &[u8], width: u32, height: u32, quality: u8, color: jpeg_encoder::ColorType) -> Result<Vec<u8>> {
    if width == 0 || height == 0 || width > u16::MAX as u32 || height > u16::MAX as u32 {
        return Err(Error::invalid("bad JPEG size"));
    }
    let mut out = Vec::with_capacity(px.len() / 10);
    let enc = jpeg_encoder::Encoder::new(&mut out, quality.clamp(1, 100));
    enc.encode(px, width as u16, height as u16, color).map_err(|e| Error::invalid(format!("jpeg: {e}")))?;
    Ok(out)
}

/// Lossless WebP (the pure-Rust encoder has no lossy mode).
pub fn webp_rgb(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    image::codecs::webp::WebPEncoder::new_lossless(&mut out).write_image(rgb, width, height, image::ExtendedColorType::Rgb8).map_err(err)?;
    Ok(out)
}

pub fn png_rgb(rgb: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out).write_image(rgb, width, height, image::ExtendedColorType::Rgb8).map_err(err)?;
    Ok(out)
}

/// ffmpeg's mjpeg `-q:v` (2 best .. 31 worst) as a JPEG quality.
pub fn quality_from_qscale(q: u32) -> u8 {
    (100i32 - (q.clamp(2, 31) as i32 - 2) * 3).clamp(10, 95) as u8
}
