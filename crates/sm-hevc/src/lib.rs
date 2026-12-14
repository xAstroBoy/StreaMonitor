//! Pure-Rust HEVC (H.265) Main / Main 10 decoder.
//!
//! This crate is a port of FFmpeg's libavcodec HEVC decoder to safe Rust and
//! is licensed under the GNU Lesser General Public License, version 2.1 or
//! later (see LICENSE and NOTICE). Each module names the FFmpeg source file it
//! was ported from.
//!
//! `unsafe` is confined to the SIMD kernels (`simd`) and the few call sites
//! that hand them bounds-checked buffers; every other module is safe Rust.
#![deny(unsafe_code)]

pub mod bits;
pub mod cabac;
pub mod ctu;
pub mod decoder;
pub mod error;
pub mod filter;
pub mod frame;
pub mod inter;
pub mod intra;
pub mod ps;
#[allow(unsafe_code)]
pub(crate) mod simd;
pub mod slice;
pub mod tables;
pub mod transform;

pub use decoder::{DecodedFrame, Decoder, Stats};
pub use error::{Error, Result};
pub use ps::ColourInfo;
