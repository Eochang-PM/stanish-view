//! Still-image decoding: [`StandardImageDecoder`] (the
//! `viewer_core::traits::MediaDecoder` contract), [`DecodedImage`],
//! and the [`decode_file`] / [`decode_bytes`] entry points.
//!
//! [`decode_file`] reads the whole file with `std::fs::read` so the OS
//! handle is released before any decoding happens; all parsing works
//! on the in-memory byte slice.

use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use viewer_core::color::{AlphaMode, ColorMetadata, ColorRange, TransferFunc};
use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;
use viewer_core::traits::MediaDecoder;

use crate::color_pipeline::apply_icc_to_srgb;

/// Extensions claimed by [`StandardImageDecoder`], normalized lowercase
/// without a leading dot.
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tga", "tif", "tiff",
];

/// One decoded still image plus the provenance the UI needs for its
/// details drawer.
#[derive(Debug, Clone, PartialEq)]
pub struct DecodedImage {
    /// Validated RGBA8 pixel data (sRGB when an ICC profile was applied).
    /// Shared via [`Arc`] so LRU cache hits and the active viewport share one
    /// allocation without duplicating multi-megabyte RGBA buffers.
    pub buffer: Arc<PixelBuffer>,
    /// Color metadata describing the decoded pixels.
    pub color: ColorMetadata,
    /// Normalized source format name, e.g. `"png"` or `"jpeg"`.
    pub source_format: String,
    /// True when the source carried an embedded ICC profile.
    pub has_icc_profile: bool,
    /// Size of the source file / byte slice in bytes.
    pub file_size_bytes: u64,
}

impl DecodedImage {
    /// True while full RGBA8 pixel bytes remain resident in CPU RAM.
    pub fn has_cpu_pixels(&self) -> bool {
        !self.buffer.rgba8.is_empty()
    }

    /// Resident CPU pixel payload size in bytes (`0` once evicted to GPU).
    pub fn cpu_pixel_bytes(&self) -> usize {
        self.buffer.rgba8.len()
    }

    /// Returns a metadata-preserving clone whose CPU pixel buffer has been
    /// emptied (`width` / `height` remain intact for layout, zoom, and details).
    pub fn without_cpu_pixels(&self) -> Self {
        Self {
            buffer: Arc::new(PixelBuffer {
                width: self.buffer.width,
                height: self.buffer.height,
                rgba8: Vec::new(),
            }),
            color: self.color.clone(),
            source_format: self.source_format.clone(),
            has_icc_profile: self.has_icc_profile,
            file_size_bytes: self.file_size_bytes,
        }
    }
}

/// Decodes PNG / JPEG / WebP / GIF / BMP / TGA / TIFF via the `image`
/// crate. Stateless, therefore `Send + Sync` and freely shareable.
#[derive(Debug)]
pub struct StandardImageDecoder {
    extensions: Vec<String>,
}

impl Default for StandardImageDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl StandardImageDecoder {
    pub fn new() -> Self {
        Self {
            extensions: SUPPORTED_EXTENSIONS
                .iter()
                .map(|extension| (*extension).to_owned())
                .collect(),
        }
    }
}

impl MediaDecoder for StandardImageDecoder {
    fn supported_extensions(&self) -> &[String] {
        &self.extensions
    }

    fn can_handle(&self, magic_bytes: &[u8]) -> bool {
        detect_format(magic_bytes).is_some()
    }
}

/// Sniffs a container format from its leading bytes. Returns `None`
/// for unknown or truncated input (TGA has no magic signature and is
/// therefore extension-only).
pub fn detect_format(magic_bytes: &[u8]) -> Option<&'static str> {
    if magic_bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("png");
    }
    if magic_bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("jpeg");
    }
    if magic_bytes.len() >= 12 && &magic_bytes[0..4] == b"RIFF" && &magic_bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    if magic_bytes.starts_with(b"GIF87a") || magic_bytes.starts_with(b"GIF89a") {
        return Some("gif");
    }
    if magic_bytes.starts_with(b"BM") {
        return Some("bmp");
    }
    if magic_bytes.starts_with(&[0x49, 0x49, 0x2A, 0x00])
        || magic_bytes.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        return Some("tiff");
    }
    None
}

/// Reads `path` fully into memory (releasing the file handle
/// immediately) and decodes it from the byte slice, dropping the raw
/// compressed file bytes before RGBA conversion and ICC transforms so peak
/// RAM stays lower for large images.
pub fn decode_file(path: &Path) -> Result<DecodedImage> {
    if path.as_os_str().is_empty() {
        return Err(MediaError::Decoder("decode_file: empty path".into()));
    }
    let bytes = std::fs::read(path)?;
    decode_owned_bytes(bytes)
}

fn decode_owned_bytes(bytes: Vec<u8>) -> Result<DecodedImage> {
    if bytes.is_empty() {
        return Err(MediaError::Decoder("decode_bytes: empty input".into()));
    }
    let file_size_bytes = bytes.len() as u64;
    let (dynamic, format, icc_profile) = {
        let reader = ImageReader::new(Cursor::new(bytes.as_slice()))
            .with_guessed_format()
            .map_err(|error| MediaError::Decoder(format!("cannot sniff image format: {error}")))?;
        let (reader, format) = match reader.format() {
            Some(format) => (reader, format),
            None => (
                ImageReader::with_format(Cursor::new(bytes.as_slice()), ImageFormat::Tga),
                ImageFormat::Tga,
            ),
        };
        let mut decoder = reader
            .into_decoder()
            .map_err(|error| MediaError::Decoder(format!("cannot open image decoder: {error}")))?;
        let icc_profile = decoder.icc_profile().unwrap_or_default();
        let dynamic = DynamicImage::from_decoder(decoder)
            .map_err(|error| MediaError::Decoder(format!("image decode failed: {error}")))?;
        (dynamic, format, icc_profile)
    };
    // Release compressed file bytes before RGBA8 conversion and ICC processing.
    drop(bytes);
    finalize_decoded_image(dynamic, format, icc_profile, file_size_bytes)
}

/// Decodes an image from an in-memory byte slice.
///
/// When the container carries an ICC profile it is applied to sRGB
/// through `moxcms`; an unusable profile falls back safely to the
/// unconverted pixels (the explicit [`MediaError::Decoder`] from
/// `apply_icc_to_srgb` is swallowed only here, at the decode boundary,
/// where keeping the image is the documented behavior).
pub fn decode_bytes(bytes: &[u8]) -> Result<DecodedImage> {
    if bytes.is_empty() {
        return Err(MediaError::Decoder("decode_bytes: empty input".into()));
    }
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|error| MediaError::Decoder(format!("cannot sniff image format: {error}")))?;
    // TGA has no magic signature, so fall back to its explicit decoder
    // when container sniffing cannot identify a format.
    let (reader, format) = match reader.format() {
        Some(format) => (reader, format),
        None => (
            ImageReader::with_format(Cursor::new(bytes), ImageFormat::Tga),
            ImageFormat::Tga,
        ),
    };
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| MediaError::Decoder(format!("cannot open image decoder: {error}")))?;
    let icc_profile = decoder.icc_profile().unwrap_or_default();
    let dynamic = DynamicImage::from_decoder(decoder)
        .map_err(|error| MediaError::Decoder(format!("image decode failed: {error}")))?;
    finalize_decoded_image(dynamic, format, icc_profile, bytes.len() as u64)
}

fn finalize_decoded_image(
    dynamic: DynamicImage,
    format: ImageFormat,
    icc_profile: Option<Vec<u8>>,
    file_size_bytes: u64,
) -> Result<DecodedImage> {
    let has_icc_profile = icc_profile
        .as_ref()
        .is_some_and(|profile| !profile.is_empty());
    // Consume `dynamic` in-place so already-RGBA8 sources avoid a full-buffer clone.
    let rgba = dynamic.into_rgba8();
    let (width, height) = rgba.dimensions();
    let mut raw = rgba.into_raw();
    if has_icc_profile {
        if let Some(profile) = icc_profile.as_ref() {
            // Safe fallback: keep unconverted pixels on bad profiles.
            let _ = apply_icc_to_srgb(&mut raw, profile);
        }
    }
    let buffer = PixelBuffer::new(width, height, raw)
        .map_err(|error| MediaError::Decoder(format!("invalid decoded buffer: {error}")))?;
    let mut color = ColorMetadata::default();
    color.matrix = viewer_core::color::ColorMatrix::resolve_default(width, height);
    color.range = ColorRange::Pc;
    color.transfer = TransferFunc::Srgb;
    color.alpha = AlphaMode::Straight;
    Ok(DecodedImage {
        buffer: Arc::new(buffer),
        color,
        source_format: format_name(format).to_owned(),
        has_icc_profile,
        file_size_bytes,
    })
}

fn format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpeg",
        ImageFormat::WebP => "webp",
        ImageFormat::Gif => "gif",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Tga => "tga",
        ImageFormat::Tiff => "tiff",
        _ => "unknown",
    }
}

/// Converts a [`PixelBuffer`] between [`AlphaMode::Straight`] and
/// [`AlphaMode::Premultiplied`].
///
/// Fully transparent pixels (`a == 0`) un-premultiply to transparent
/// black instead of dividing by zero; converting back from
/// premultiplied zeroes their color channels the same way.
pub fn convert_alpha_mode(buffer: &PixelBuffer, from: AlphaMode, to: AlphaMode) -> PixelBuffer {
    if from == to {
        return buffer.clone();
    }
    let converted: Vec<u8> = buffer
        .rgba8
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|pixel| {
            let [r, g, b, a] = [pixel[0], pixel[1], pixel[2], pixel[3]];
            match (from, to) {
                (AlphaMode::Straight, AlphaMode::Premultiplied) => {
                    let scale = |channel: u8| -> u8 {
                        ((u32::from(channel) * u32::from(a) + 127) / 255) as u8
                    };
                    [scale(r), scale(g), scale(b), a]
                }
                (AlphaMode::Premultiplied, AlphaMode::Straight) => {
                    if a == 0 {
                        [0, 0, 0, 0]
                    } else {
                        let unscale = |channel: u8| -> u8 {
                            ((u32::from(channel) * 255 + u32::from(a) / 2) / u32::from(a)).min(255)
                                as u8
                        };
                        [unscale(r), unscale(g), unscale(b), a]
                    }
                }
                _ => [r, g, b, a],
            }
            .into_iter()
        })
        .collect();
    PixelBuffer::new(buffer.width, buffer.height, converted).unwrap_or_else(|_| buffer.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use viewer_core::traits::FormatRegistry;

    #[test]
    fn decoder_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<StandardImageDecoder>();
        assert_send_sync::<FormatRegistry>();
    }

    #[test]
    fn magic_byte_detection() {
        let decoder = StandardImageDecoder::new();
        assert!(decoder.can_handle(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
        assert!(decoder.can_handle(&[0xFF, 0xD8, 0xFF, 0xE0]));
        assert!(decoder.can_handle(b"RIFF\x24\x00\x00\x00WEBPVP8 "));
        assert!(decoder.can_handle(b"GIF87a"));
        assert!(decoder.can_handle(b"GIF89a"));
        assert!(decoder.can_handle(b"BMxxxx"));
        assert!(decoder.can_handle(&[0x49, 0x49, 0x2A, 0x00]));
        assert!(decoder.can_handle(&[0x4D, 0x4D, 0x00, 0x2A]));
        assert!(!decoder.can_handle(b""));
        assert!(!decoder.can_handle(b"\x89PNG"));
        assert!(!decoder.can_handle(b"RIFF\x24\x00\x00\x00AVI "));
        assert!(!decoder.can_handle(b"not an image"));
    }

    #[test]
    fn format_registry_registration_and_lookup() {
        let mut registry = FormatRegistry::new();
        assert!(registry.is_empty());
        registry
            .register(Box::new(StandardImageDecoder::new()))
            .unwrap();
        assert_eq!(registry.len(), 1);
        assert!(registry.find_by_extension("png").is_some());
        assert!(registry.find_by_extension(".JPEG").is_some());
        assert!(registry.find_by_extension("tiff").is_some());
        assert!(registry.find_by_extension("psd").is_none());
        assert!(registry.find_by_extension("").is_none());
        assert!(registry
            .find_by_magic(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A])
            .is_some());
        assert!(registry.find_by_magic(&[0xFF, 0xD8, 0xFF]).is_some());
        assert!(registry.find_by_magic(b"junk").is_none());
    }

    #[test]
    fn supported_extensions_cover_batch_2_formats() {
        let decoder = StandardImageDecoder::new();
        for expected in SUPPORTED_EXTENSIONS {
            assert!(
                decoder.supported_extensions().iter().any(|e| e == expected),
                "missing extension {expected}"
            );
        }
    }

    #[test]
    fn decode_bytes_rejects_empty_input() {
        assert!(matches!(decode_bytes(&[]), Err(MediaError::Decoder(_))));
    }

    #[test]
    fn decoded_image_without_cpu_pixels_preserves_metadata_and_frees_bytes() {
        let full = DecodedImage {
            buffer: Arc::new(PixelBuffer::new(4, 2, vec![128; 32]).unwrap()),
            color: ColorMetadata::default(),
            source_format: "psd".to_owned(),
            has_icc_profile: true,
            file_size_bytes: 999,
        };
        assert!(full.has_cpu_pixels());
        assert_eq!(full.cpu_pixel_bytes(), 32);

        let evicted = full.without_cpu_pixels();
        assert!(!evicted.has_cpu_pixels());
        assert_eq!(evicted.cpu_pixel_bytes(), 0);
        assert_eq!((evicted.buffer.width, evicted.buffer.height), (4, 2));
        assert_eq!(evicted.source_format, "psd");
        assert!(evicted.has_icc_profile);
        assert_eq!(evicted.file_size_bytes, 999);
    }

    #[test]
    fn alpha_conversion_round_trip_and_zero_alpha_safety() {
        // Semi-transparent red (128) and a fully transparent pixel.
        let buffer = PixelBuffer::new(2, 1, vec![200, 100, 50, 128, 9, 8, 7, 0]).unwrap();
        let premultiplied =
            convert_alpha_mode(&buffer, AlphaMode::Straight, AlphaMode::Premultiplied);
        assert_eq!(premultiplied.rgba8[0], 100); // 200*128/255 ~= 100
        assert_eq!(premultiplied.rgba8[3], 128);
        assert_eq!(&premultiplied.rgba8[4..], &[0, 0, 0, 0]);
        let restored = convert_alpha_mode(
            &premultiplied,
            AlphaMode::Premultiplied,
            AlphaMode::Straight,
        );
        assert_eq!(restored.rgba8[3], 128);
        assert!((restored.rgba8[0] as i32 - 200).abs() <= 1);
        // Un-premultiplying a zero-alpha pixel must not divide by zero.
        assert_eq!(&restored.rgba8[4..], &[0, 0, 0, 0]);
        // Same-mode conversion is a no-op clone.
        assert_eq!(
            convert_alpha_mode(&buffer, AlphaMode::Straight, AlphaMode::Straight),
            buffer
        );
    }
}

#[cfg(test)]
mod decode_tests {
    use super::*;
    use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};

    fn write_image(path: &Path, format: ImageFormat) {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_fn(3, 2, |x, y| Rgba([x as u8 * 40, y as u8 * 80, 7, 255]));
        if format == ImageFormat::Jpeg {
            DynamicImage::ImageRgba8(img)
                .to_rgb8()
                .save_with_format(path, format)
                .unwrap();
        } else {
            img.save_with_format(path, format).unwrap();
        }
    }

    #[test]
    fn decode_file_and_bytes_png_with_alpha() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("alpha.png");
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> = ImageBuffer::from_fn(2, 1, |x, _| {
            Rgba([200, 100, 50, if x == 0 { 128 } else { 0 }])
        });
        img.save_with_format(&path, ImageFormat::Png).unwrap();
        let decoded = decode_file(&path).unwrap();
        assert_eq!((decoded.buffer.width, decoded.buffer.height), (2, 1));
        assert_eq!(decoded.source_format, "png");
        assert_eq!(decoded.buffer.rgba8[3], 128);
        assert_eq!(decoded.buffer.rgba8[7], 0);
        assert_eq!(
            decoded.file_size_bytes,
            std::fs::metadata(&path).unwrap().len()
        );
        let bytes = std::fs::read(&path).unwrap();
        let from_bytes = decode_bytes(&bytes).unwrap();
        assert_eq!(from_bytes.buffer, decoded.buffer);
    }

    #[test]
    fn decode_file_and_bytes_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.jpg");
        write_image(&path, ImageFormat::Jpeg);
        let decoded = decode_file(&path).unwrap();
        assert_eq!(decoded.source_format, "jpeg");
        assert_eq!((decoded.buffer.width, decoded.buffer.height), (3, 2));
        assert!(!decoded.has_icc_profile);
        let from_bytes = decode_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(from_bytes.source_format, "jpeg");
    }

    #[test]
    fn decode_file_and_bytes_bmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bitmap.bmp");
        write_image(&path, ImageFormat::Bmp);
        let decoded = decode_file(&path).unwrap();
        assert_eq!(decoded.source_format, "bmp");
        assert_eq!(decoded.buffer.rgba8.len(), 3 * 2 * 4);
        let from_bytes = decode_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(from_bytes.source_format, "bmp");
    }

    #[test]
    fn decode_file_and_bytes_tga() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sprite.tga");
        write_image(&path, ImageFormat::Tga);
        let decoded = decode_file(&path).unwrap();
        assert_eq!(decoded.source_format, "tga");
        assert_eq!((decoded.buffer.width, decoded.buffer.height), (3, 2));
        let from_bytes = decode_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(from_bytes.source_format, "tga");
    }

    #[test]
    fn decode_file_and_bytes_tiff() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("scan.tiff");
        write_image(&path, ImageFormat::Tiff);
        let decoded = decode_file(&path).unwrap();
        assert_eq!(decoded.source_format, "tiff");
        assert_eq!((decoded.buffer.width, decoded.buffer.height), (3, 2));
        let from_bytes = decode_bytes(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(from_bytes.source_format, "tiff");
    }

    #[test]
    fn decode_bytes_rejects_garbage() {
        assert!(matches!(
            decode_bytes(b"this is not an image at all"),
            Err(MediaError::UnsupportedFormat(_)) | Err(MediaError::Decoder(_))
        ));
    }
}
