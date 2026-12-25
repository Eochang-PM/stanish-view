#![forbid(unsafe_code)]
//! Color-space conversion and pixel-layout helpers for decoded video.

use viewer_core::color::{AlphaMode, ColorMatrix, ColorRange, TransferFunc};
use viewer_core::error::{MediaError, Result};
use viewer_core::media::{DecodedVideoFrame, PixelBuffer, VideoFrameFormat};

/// Rotation applied to an RGBA frame before presentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoRotation {
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

impl VideoRotation {
    /// Maps right-angle rotations and treats every other angle as zero.
    pub fn from_degrees(deg: i32) -> Self {
        match deg.rem_euclid(360) {
            90 => Self::Deg90,
            180 => Self::Deg180,
            270 => Self::Deg270,
            _ => Self::Deg0,
        }
    }
}

/// Complete color and orientation metadata for a video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoColorInfo {
    pub matrix: ColorMatrix,
    pub range: ColorRange,
    pub transfer: TransferFunc,
    pub alpha: AlphaMode,
    pub rotation: VideoRotation,
    pub bit_depth: u8,
}

impl VideoColorInfo {
    pub fn resolve_for_dimensions(width: u32, height: u32) -> Self {
        Self {
            matrix: ColorMatrix::resolve_default(width, height),
            range: ColorRange::Tv,
            transfer: TransferFunc::Srgb,
            alpha: AlphaMode::Straight,
            rotation: VideoRotation::Deg0,
            bit_depth: 8,
        }
    }
}

impl Default for VideoColorInfo {
    fn default() -> Self {
        Self {
            matrix: ColorMatrix::default(),
            range: ColorRange::Tv,
            transfer: TransferFunc::Srgb,
            alpha: AlphaMode::Straight,
            rotation: VideoRotation::Deg0,
            bit_depth: 8,
        }
    }
}

fn finite_or_zero(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value
    }
}

fn channel_to_u8(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

/// Converts normalized YUV to RGB using the requested matrix and range.
pub fn yuv_to_rgb(y: f32, u: f32, v: f32, matrix: ColorMatrix, range: ColorRange) -> [u8; 3] {
    let y = finite_or_zero(y);
    let u = finite_or_zero(u);
    let v = finite_or_zero(v);
    let (yn, un, vn) = match range {
        ColorRange::Tv => (
            ((y - 16.0 / 255.0) * (255.0 / 219.0)).clamp(0.0, 1.0),
            ((u - 128.0 / 255.0) * (255.0 / 224.0)).clamp(-0.5, 0.5),
            ((v - 128.0 / 255.0) * (255.0 / 224.0)).clamp(-0.5, 0.5),
        ),
        ColorRange::Pc => (
            y.clamp(0.0, 1.0),
            (u - 128.0 / 255.0).clamp(-0.5, 0.5),
            (v - 128.0 / 255.0).clamp(-0.5, 0.5),
        ),
    };
    let (r, g, b) = match matrix {
        ColorMatrix::Bt601 => (
            yn + 1.402 * vn,
            yn - 0.344_136 * un - 0.714_136 * vn,
            yn + 1.772 * un,
        ),
        ColorMatrix::Bt709 => (
            yn + 1.5748 * vn,
            yn - 0.187_324 * un - 0.468_124 * vn,
            yn + 1.8556 * un,
        ),
        ColorMatrix::Bt2020 => (
            yn + 1.4746 * vn,
            yn - 0.164_553 * un - 0.571_353 * vn,
            yn + 1.8814 * un,
        ),
    };
    [channel_to_u8(r), channel_to_u8(g), channel_to_u8(b)]
}

fn decoder_error(message: impl Into<String>) -> MediaError {
    MediaError::Decoder(message.into())
}

fn make_pixel_buffer(width: u32, height: u32, rgba8: Vec<u8>) -> Result<PixelBuffer> {
    PixelBuffer::new(width, height, rgba8).map_err(|error| decoder_error(error.to_string()))
}

fn plane_dimensions(width: u32, height: u32) -> Result<(usize, usize, usize, usize)> {
    if width == 0 || height == 0 {
        return Err(decoder_error("video dimensions must be greater than zero"));
    }
    let w = width as usize;
    let h = height as usize;
    let uv_pairs = w
        .checked_add(1)
        .map(|value| value / 2)
        .ok_or_else(|| decoder_error("UV plane width overflow"))?;
    let uv_row_samples = uv_pairs
        .checked_mul(2)
        .ok_or_else(|| decoder_error("UV plane row overflow"))?;
    let uv_rows = h
        .checked_add(1)
        .map(|value| value / 2)
        .ok_or_else(|| decoder_error("UV plane height overflow"))?;
    Ok((w, h, uv_row_samples, uv_rows))
}

fn validate_plane_lengths(
    dimensions: (usize, usize, usize, usize),
    y_stride: usize,
    uv_stride: usize,
    y_len: usize,
    uv_len: usize,
) -> Result<()> {
    let (w, h, uv_row_samples, uv_rows) = dimensions;
    if y_stride < w || uv_stride < uv_row_samples {
        return Err(decoder_error("video plane stride is smaller than a row"));
    }
    let y_required = y_stride
        .checked_mul(h)
        .ok_or_else(|| decoder_error("Y plane length overflow"))?;
    let uv_required = uv_stride
        .checked_mul(uv_rows)
        .ok_or_else(|| decoder_error("UV plane length overflow"))?;
    if y_len < y_required || uv_len < uv_required {
        return Err(decoder_error(
            "video plane slice is too short for its stride",
        ));
    }
    Ok(())
}

/// Converts an NV12 4:2:0 plane pair into an RGBA8 buffer.
pub fn nv12_to_rgba8(
    y_plane: &[u8],
    uv_plane: &[u8],
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    color: &VideoColorInfo,
) -> Result<PixelBuffer> {
    let (w, h, uv_row_samples, uv_rows) = plane_dimensions(width, height)?;
    validate_plane_lengths(
        (w, h, uv_row_samples, uv_rows),
        y_stride,
        uv_stride,
        y_plane.len(),
        uv_plane.len(),
    )?;
    let rgba_len = w
        .checked_mul(h)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| decoder_error("RGBA buffer length overflow"))?;
    let mut rgba8 = vec![0u8; rgba_len];
    // Precompute linear matrix/range coefficients outside the pixel loop so
    // single-frame NV12->RGBA8 conversions (screenshots, clipboard, Glow
    // fallback) run several times faster than calling `yuv_to_rgb` per pixel.
    let (y_bias, y_scale, uv_scale) = match color.range {
        ColorRange::Tv => (16.0_f32 / 255.0, 255.0_f32 / 219.0, 255.0_f32 / 224.0),
        ColorRange::Pc => (0.0_f32, 1.0_f32, 1.0_f32),
    };
    let (cr_r, cb_g, cr_g, cb_b) = match color.matrix {
        ColorMatrix::Bt601 => (1.402_f32, -0.344_136_f32, -0.714_136_f32, 1.772_f32),
        ColorMatrix::Bt709 => (1.5748_f32, -0.187_324_f32, -0.468_124_f32, 1.8556_f32),
        ColorMatrix::Bt2020 => (1.4746_f32, -0.164_553_f32, -0.571_353_f32, 1.8814_f32),
    };
    let inv255 = 1.0_f32 / 255.0;
    let half_u8 = 128.0_f32 / 255.0;
    for y in 0..h {
        let y_row = &y_plane[y * y_stride..y * y_stride + w];
        let uv_row_base = (y / 2) * uv_stride;
        let out_row = &mut rgba8[y * w * 4..(y + 1) * w * 4];
        for (x, &y_sample) in y_row.iter().enumerate() {
            let uv_offset = uv_row_base + (x / 2) * 2;
            let yn = ((f32::from(y_sample) * inv255 - y_bias) * y_scale).clamp(0.0, 1.0);
            let un =
                ((f32::from(uv_plane[uv_offset]) * inv255 - half_u8) * uv_scale).clamp(-0.5, 0.5);
            let vn = ((f32::from(uv_plane[uv_offset + 1]) * inv255 - half_u8) * uv_scale)
                .clamp(-0.5, 0.5);
            let r = yn + cr_r * vn;
            let g = yn + cb_g * un + cr_g * vn;
            let b = yn + cb_b * un;
            let o = x * 4;
            out_row[o] = channel_to_u8(r);
            out_row[o + 1] = channel_to_u8(g);
            out_row[o + 2] = channel_to_u8(b);
            out_row[o + 3] = 255;
        }
    }
    make_pixel_buffer(width, height, rgba8)
}

/// Converts any [`DecodedVideoFrame`] (RGBA8 or NV12) into an RGBA8
/// [`PixelBuffer`] using `color` when NV12 YUV->RGB conversion is needed.
pub fn decoded_frame_to_pixel_buffer(
    frame: &DecodedVideoFrame,
    color: &VideoColorInfo,
) -> Result<PixelBuffer> {
    match frame.format {
        VideoFrameFormat::Rgba8 => PixelBuffer::new(frame.width, frame.height, frame.rgba8.clone())
            .map_err(|error| decoder_error(error.to_string())),
        VideoFrameFormat::Nv12 => {
            let (y_plane, uv_plane) = frame
                .nv12_planes()
                .ok_or_else(|| decoder_error("invalid NV12 frame plane layout"))?;
            nv12_to_rgba8(
                y_plane,
                uv_plane,
                frame.width,
                frame.height,
                frame.width as usize,
                frame.width as usize,
                color,
            )
        }
    }
}

/// Converts P010 (upper-ten-bit samples) planes into an RGBA8 buffer.
pub fn p010_to_rgba8(
    y_plane: &[u16],
    uv_plane: &[u16],
    width: u32,
    height: u32,
    y_stride: usize,
    uv_stride: usize,
    color: &VideoColorInfo,
) -> Result<PixelBuffer> {
    let (w, h, uv_row_samples, uv_rows) = plane_dimensions(width, height)?;
    validate_plane_lengths(
        (w, h, uv_row_samples, uv_rows),
        y_stride,
        uv_stride,
        y_plane.len(),
        uv_plane.len(),
    )?;
    let rgba_len = w
        .checked_mul(h)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| decoder_error("RGBA buffer length overflow"))?;
    let mut rgba8 = vec![0u8; rgba_len];
    for y in 0..height {
        for x in 0..width {
            let y_offset = y as usize * y_stride + x as usize;
            let uv_offset = (y as usize / 2) * uv_stride + (x as usize / 2) * 2;
            let y10 = y_plane[y_offset] >> 6;
            let u10 = uv_plane[uv_offset] >> 6;
            let v10 = uv_plane[uv_offset + 1] >> 6;
            let rgb = yuv_to_rgb(
                y10 as f32 / 1023.0,
                u10 as f32 / 1023.0,
                v10 as f32 / 1023.0,
                color.matrix,
                color.range,
            );
            let rgba_offset = (y as usize * w + x as usize) * 4;
            rgba8[rgba_offset] = rgb[0];
            rgba8[rgba_offset + 1] = rgb[1];
            rgba8[rgba_offset + 2] = rgb[2];
            rgba8[rgba_offset + 3] = 255;
        }
    }
    make_pixel_buffer(width, height, rgba8)
}

/// Rotates an RGBA8 buffer clockwise by a right-angle rotation.
pub fn rotate_rgba8(buffer: &PixelBuffer, rotation: VideoRotation) -> Result<PixelBuffer> {
    if rotation == VideoRotation::Deg0 {
        return Ok(buffer.clone());
    }
    let (out_width, out_height) = match rotation {
        VideoRotation::Deg90 | VideoRotation::Deg270 => (buffer.height, buffer.width),
        VideoRotation::Deg180 => (buffer.width, buffer.height),
        VideoRotation::Deg0 => unreachable!(),
    };
    let mut rgba8 = vec![0u8; buffer.byte_len()];
    for y in 0..buffer.height {
        for x in 0..buffer.width {
            let (out_x, out_y) = match rotation {
                VideoRotation::Deg90 => (buffer.height - 1 - y, x),
                VideoRotation::Deg180 => (buffer.width - 1 - x, buffer.height - 1 - y),
                VideoRotation::Deg270 => (y, buffer.width - 1 - x),
                VideoRotation::Deg0 => unreachable!(),
            };
            let source = (y as usize * buffer.width as usize + x as usize) * 4;
            let destination = (out_y as usize * out_width as usize + out_x as usize) * 4;
            rgba8[destination..destination + 4].copy_from_slice(&buffer.rgba8[source..source + 4]);
        }
    }
    make_pixel_buffer(out_width, out_height, rgba8)
}

/// Converts premultiplied RGBA pixels to straight alpha in place.
pub fn unpremultiply_rgba8(rgba: &mut [u8]) {
    let (pixels, _) = rgba.as_chunks_mut::<4>();
    for pixel in pixels {
        let alpha = pixel[3] as u32;
        if alpha == 0 {
            pixel[0] = 0;
            pixel[1] = 0;
            pixel[2] = 0;
        } else if alpha < 255 {
            for channel in &mut pixel[..3] {
                *channel = ((*channel as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(matrix: ColorMatrix, range: ColorRange) -> VideoColorInfo {
        VideoColorInfo {
            matrix,
            range,
            ..VideoColorInfo::default()
        }
    }

    #[test]
    fn rotation_from_degrees_uses_euclidean_mapping() {
        assert_eq!(VideoRotation::from_degrees(90), VideoRotation::Deg90);
        assert_eq!(VideoRotation::from_degrees(-90), VideoRotation::Deg270);
        assert_eq!(VideoRotation::from_degrees(450), VideoRotation::Deg90);
        assert_eq!(VideoRotation::from_degrees(45), VideoRotation::Deg0);
    }

    #[test]
    fn color_info_resolution_uses_core_defaults() {
        let hd = VideoColorInfo::resolve_for_dimensions(1920, 1080);
        assert_eq!(hd.matrix, ColorMatrix::Bt709);
        assert_eq!(hd.range, ColorRange::Tv);
        assert_eq!(hd.bit_depth, 8);
        assert_eq!(
            VideoColorInfo::resolve_for_dimensions(640, 480).matrix,
            ColorMatrix::Bt601
        );
    }

    #[test]
    fn yuv_tv_neutral_white_and_black() {
        let neutral = 128.0 / 255.0;
        assert_eq!(
            yuv_to_rgb(1.0, neutral, neutral, ColorMatrix::Bt709, ColorRange::Tv),
            [255; 3]
        );
        assert_eq!(
            yuv_to_rgb(
                16.0 / 255.0,
                neutral,
                neutral,
                ColorMatrix::Bt601,
                ColorRange::Tv
            ),
            [0; 3]
        );
    }

    #[test]
    fn yuv_pc_neutral_white_and_black() {
        let neutral = 128.0 / 255.0;
        assert_eq!(
            yuv_to_rgb(1.0, neutral, neutral, ColorMatrix::Bt2020, ColorRange::Pc),
            [255; 3]
        );
        assert_eq!(
            yuv_to_rgb(0.0, neutral, neutral, ColorMatrix::Bt2020, ColorRange::Pc),
            [0; 3]
        );
    }

    #[test]
    fn yuv_matrix_and_range_change_chroma() {
        let input = (0.45, 0.35, 0.75);
        let bt601 = yuv_to_rgb(
            input.0,
            input.1,
            input.2,
            ColorMatrix::Bt601,
            ColorRange::Pc,
        );
        let bt709 = yuv_to_rgb(
            input.0,
            input.1,
            input.2,
            ColorMatrix::Bt709,
            ColorRange::Pc,
        );
        let bt2020 = yuv_to_rgb(
            input.0,
            input.1,
            input.2,
            ColorMatrix::Bt2020,
            ColorRange::Pc,
        );
        assert_ne!(bt601, bt709);
        assert_ne!(bt709, bt2020);
        let tv = yuv_to_rgb(
            input.0,
            input.1,
            input.2,
            ColorMatrix::Bt709,
            ColorRange::Tv,
        );
        assert_ne!(bt709, tv);
    }

    #[test]
    fn yuv_nan_input_is_zero_and_channels_are_clamped() {
        let nan = yuv_to_rgb(
            f32::NAN,
            f32::NAN,
            f32::NAN,
            ColorMatrix::Bt709,
            ColorRange::Pc,
        );
        assert_eq!(
            nan,
            yuv_to_rgb(0.0, 0.0, 0.0, ColorMatrix::Bt709, ColorRange::Pc)
        );
        assert_eq!(nan, [0, 84, 0]);
        assert_eq!(
            yuv_to_rgb(2.0, 2.0, 2.0, ColorMatrix::Bt601, ColorRange::Pc),
            [255, 120, 255]
        );
    }

    #[test]
    fn nv12_converts_pixels_and_checks_layout() {
        let color = info(ColorMatrix::Bt709, ColorRange::Tv);
        let y = vec![16, 235, 16, 235];
        let uv = vec![128, 128];
        let converted = nv12_to_rgba8(&y, &uv, 2, 2, 2, 2, &color).unwrap();
        assert_eq!(converted.width, 2);
        assert_eq!(converted.height, 2);
        assert_eq!(converted.rgba8.len(), 16);
        assert!(nv12_to_rgba8(&y[..3], &uv, 2, 2, 2, 2, &color).is_err());
        assert!(nv12_to_rgba8(&y, &uv, 2, 2, 1, 2, &color).is_err());
        assert!(nv12_to_rgba8(&y, &uv, 0, 2, 2, 2, &color).is_err());
    }

    #[test]
    fn p010_uses_upper_ten_bits_and_validates_slices() {
        let color = info(ColorMatrix::Bt709, ColorRange::Pc);
        let y = vec![0, 1023 << 6, 0, 1023 << 6];
        // 514 is the nearest 10-bit encoding of the PC-range neutral value
        // 128 / 255; 512 is slightly below that neutral point.
        let uv = vec![514 << 6, 514 << 6];
        let converted = p010_to_rgba8(&y, &uv, 2, 2, 2, 2, &color).unwrap();
        assert_eq!(converted.rgba8[0..3], [0, 0, 0]);
        assert_eq!(converted.rgba8[4..7], [255, 255, 255]);
        assert!(p010_to_rgba8(&y[..3], &uv, 2, 2, 2, 2, &color).is_err());
        assert!(p010_to_rgba8(&y, &uv[..1], 2, 2, 2, 2, &color).is_err());
    }

    fn pixel_buffer() -> PixelBuffer {
        PixelBuffer::new(
            2,
            2,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16],
        )
        .unwrap()
    }

    #[test]
    fn rotation_zero_clones_and_ninety_swaps_dimensions() {
        let source = pixel_buffer();
        assert_eq!(rotate_rgba8(&source, VideoRotation::Deg0).unwrap(), source);
        let rotated = rotate_rgba8(&source, VideoRotation::Deg90).unwrap();
        assert_eq!((rotated.width, rotated.height), (2, 2));
        assert_eq!(&rotated.rgba8[0..4], &[9, 10, 11, 12]);
    }

    #[test]
    fn rotation_one_eighty_and_two_seventy_correspond() {
        let source = PixelBuffer::new(2, 1, vec![1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
        let half = rotate_rgba8(&source, VideoRotation::Deg180).unwrap();
        assert_eq!(&half.rgba8[..4], &[5, 6, 7, 8]);
        let three_quarter = rotate_rgba8(&source, VideoRotation::Deg270).unwrap();
        assert_eq!((three_quarter.width, three_quarter.height), (1, 2));
        assert_eq!(&three_quarter.rgba8[..4], &[5, 6, 7, 8]);
        assert_eq!(&three_quarter.rgba8[4..8], &[1, 2, 3, 4]);
    }

    #[test]
    fn unpremultiply_handles_zero_partial_and_opaque_alpha() {
        let mut rgba = vec![10, 20, 30, 0, 10, 20, 30, 128, 10, 20, 30, 255];
        unpremultiply_rgba8(&mut rgba);
        assert_eq!(&rgba[..4], &[0, 0, 0, 0]);
        assert_eq!(&rgba[4..8], &[20, 40, 60, 128]);
        assert_eq!(&rgba[8..12], &[10, 20, 30, 255]);
    }

    #[test]
    fn decoded_frame_to_pixel_buffer_converts_nv12_and_clones_rgba8() {
        use viewer_core::media::SessionId;

        let color = info(ColorMatrix::Bt709, ColorRange::Tv);
        // 2x2 NV12: Y = [16, 235, 16, 235], UV = [128, 128]
        let nv12 = DecodedVideoFrame::new_nv12(
            SessionId::new(3),
            0,
            0,
            2,
            2,
            vec![16, 235, 16, 235, 128, 128],
        )
        .unwrap();
        let converted = decoded_frame_to_pixel_buffer(&nv12, &color).unwrap();
        assert_eq!((converted.width, converted.height), (2, 2));
        assert_eq!(&converted.rgba8[0..4], &[0, 0, 0, 255]);
        assert_eq!(&converted.rgba8[4..8], &[255, 255, 255, 255]);

        let rgba =
            DecodedVideoFrame::new(SessionId::new(3), 1, 0, 1, 1, vec![12, 34, 56, 200]).unwrap();
        let copied = decoded_frame_to_pixel_buffer(&rgba, &color).unwrap();
        assert_eq!(copied.rgba8, vec![12, 34, 56, 200]);
    }
}
