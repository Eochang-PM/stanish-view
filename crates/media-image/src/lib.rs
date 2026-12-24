#![forbid(unsafe_code)]

//! `media-image` — Layer 1 still-image decoding for Studio Media Viewer.
//!
//! Decodes PNG / JPEG / WebP / GIF / BMP / TGA / TIFF into validated
//! RGBA8 [`PixelBuffer`]s, applies embedded ICC profiles to sRGB via
//! `moxcms`, indexes same-folder neighbours in natural sort order, and
//! loads images asynchronously on a bounded `rayon` pool guarded by
//! monotonic [`SessionId`] generations (AGENTS.md invariants 1, 5, 7).
//!
//! Dependency direction: this crate depends only on `viewer-core`
//! (Layer 0) plus pure decoding crates.

pub mod color_pipeline;
pub mod decoder;
pub mod directory;
pub mod loader;

pub use color_pipeline::{apply_icc_to_srgb, cmyk_to_rgb8};
pub use decoder::{decode_bytes, decode_file, DecodedImage, StandardImageDecoder};
pub use directory::FolderIndex;
pub use loader::{AsyncImageLoader, LoadResult};
