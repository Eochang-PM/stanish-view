//! Color conversion helpers: ICC -> sRGB via `moxcms` and CMYK -> RGB.
//!
//! [`apply_icc_to_srgb`] is strict: empty or malformed profiles surface
//! as [`MediaError::Decoder`]. Callers that want a safe fallback (the
//! decoder) catch that error and keep the unconverted pixels instead of
//! failing the whole load.

use moxcms::{ColorProfile, Layout, TransformOptions};
use viewer_core::error::{MediaError, Result};

/// Converts an RGBA8 buffer from the color space described by
/// `icc_profile` to sRGB, preserving every alpha byte.
///
/// The buffer length must be a multiple of four (RGBA quads); any other
/// length, an empty profile, or a profile `moxcms` cannot parse is a
/// [`MediaError::Decoder`] with the cause recorded.
pub fn apply_icc_to_srgb(rgba8: &mut [u8], icc_profile: &[u8]) -> Result<()> {
    if !rgba8.len().is_multiple_of(4) {
        return Err(MediaError::Decoder(format!(
            "apply_icc_to_srgb: RGBA8 buffer length {} is not a multiple of 4",
            rgba8.len()
        )));
    }
    if icc_profile.is_empty() {
        return Err(MediaError::Decoder(
            "apply_icc_to_srgb: ICC profile is empty".into(),
        ));
    }
    let source = ColorProfile::new_from_slice(icc_profile).map_err(|error| {
        MediaError::Decoder(format!("apply_icc_to_srgb: invalid ICC profile: {error}"))
    })?;
    let destination = ColorProfile::new_srgb();
    let transform = source
        .create_transform_8bit(
            Layout::Rgba,
            &destination,
            Layout::Rgba,
            TransformOptions::default(),
        )
        .map_err(|error| {
            MediaError::Decoder(format!(
                "apply_icc_to_srgb: cannot build ICC->sRGB transform: {error}"
            ))
        })?;
    // Process in L2-cache-friendly 64 KiB chunks (16,384 RGBA pixels) so
    // large images never allocate a second full-resolution RGBA buffer.
    const CHUNK_BYTES: usize = 64 * 1024;
    let mut scratch = vec![0u8; rgba8.len().min(CHUNK_BYTES)];
    for chunk in rgba8.chunks_mut(CHUNK_BYTES) {
        let dst = &mut scratch[..chunk.len()];
        transform.transform(chunk, dst).map_err(|error| {
            MediaError::Decoder(format!("apply_icc_to_srgb: transform failed: {error}"))
        })?;
        // The Rgba layout carries alpha through the transform unchanged.
        chunk.copy_from_slice(dst);
    }
    Ok(())
}

/// Converts one CMYK sample (0-255 per channel) to an 8-bit RGB triple.
///
/// Uses the standard subtractive model `rgb = 255 * (1 - c) * (1 - k)`
/// per channel, computed in `f32` and rounded to the nearest integer.
pub fn cmyk_to_rgb8(c: u8, m: u8, y: u8, k: u8) -> [u8; 3] {
    let scale = |channel: u8| -> f32 { 1.0 - f32::from(channel) / 255.0 };
    let black = scale(k);
    let to_u8 = |value: f32| -> u8 { (255.0 * value).round().clamp(0.0, 255.0) as u8 };
    [
        to_u8(scale(c) * black),
        to_u8(scale(m) * black),
        to_u8(scale(y) * black),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cmyk_basic_colors() {
        // Pure black ink only -> black; no ink -> white.
        assert_eq!(cmyk_to_rgb8(0, 0, 0, 255), [0, 0, 0]);
        assert_eq!(cmyk_to_rgb8(0, 0, 0, 0), [255, 255, 255]);
        // Full cyan ink -> green + blue only.
        assert_eq!(cmyk_to_rgb8(255, 0, 0, 0), [0, 255, 255]);
        // Full magenta ink -> red + blue only.
        assert_eq!(cmyk_to_rgb8(0, 255, 0, 0), [255, 0, 255]);
        // Full yellow ink -> red + green only.
        assert_eq!(cmyk_to_rgb8(0, 0, 255, 0), [255, 255, 0]);
        // Half black ink halves every channel.
        assert_eq!(cmyk_to_rgb8(0, 0, 0, 128), [127, 127, 127]);
    }

    #[test]
    fn apply_icc_rejects_empty_and_garbage_profiles() {
        let mut pixels = vec![10u8, 20, 30, 128];
        assert!(matches!(
            apply_icc_to_srgb(&mut pixels, &[]),
            Err(MediaError::Decoder(_))
        ));
        assert!(matches!(
            apply_icc_to_srgb(&mut pixels, b"not an icc profile"),
            Err(MediaError::Decoder(_))
        ));
        assert!(matches!(
            apply_icc_to_srgb(&mut pixels, &[0u8; 128]),
            Err(MediaError::Decoder(_))
        ));
    }

    #[test]
    fn apply_icc_rejects_misaligned_buffer() {
        let mut pixels = vec![1u8, 2, 3];
        assert!(matches!(
            apply_icc_to_srgb(&mut pixels, &[0u8; 16]),
            Err(MediaError::Decoder(_))
        ));
    }
}
