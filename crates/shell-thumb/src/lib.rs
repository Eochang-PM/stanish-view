//! Windows Explorer thumbnail provider (`stanish_thumb.dll`) for StAnish View.
//!
//! Supplies fast, out-of-process-safe (`IInitializeWithStream` +
//! `IThumbnailProvider`) thumbnails for formats that Windows does not render
//! out of the box: `.clip`, `.psd`, `.tga`, and `.webp`.
//!
//! All image decoding, downscaling, and premultiplied BGRA conversion live in
//! the safe [`decode`] module (`#![forbid(unsafe_code)]`). Only the minimal
//! Windows COM FFI boundary in `com` uses `unsafe`.

pub mod decode;

#[cfg(windows)]
mod com;

#[cfg(windows)]
pub use com::{DllCanUnloadNow, DllGetClassObject, THUMBNAIL_PROVIDER_CLSID};
