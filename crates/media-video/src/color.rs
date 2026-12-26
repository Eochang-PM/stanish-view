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

/// Mastering display primaries and white point in CIE 1931 0.00002 units
/// (`coord * 50_000`): `(Red, Green, Blue, White)`.
pub type HdrPrimaries50000 = ([u16; 2], [u16; 2], [u16; 2], [u16; 2]);

/// Static HDR10 mastering display (SMPTE ST 2086) and content light level
/// (CTA-861.3) metadata extracted from the video stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct HdrMetadata {
    /// Maximum Content Light Level (MaxCLL) in nits.
    pub max_cll_nits: Option<u32>,
    /// Maximum Frame-Average Light Level (MaxFALL) in nits.
    pub max_fall_nits: Option<u32>,
    /// Mastering display maximum luminance in nits (e.g. 1000, 1400, 4000).
    pub max_mastering_nits: Option<u32>,
    /// Mastering display minimum luminance in 0.0001 nit units (e.g. 50 = 0.005 nits).
    pub min_mastering_ten_thousandths: Option<u32>,
    /// Mastering display primaries and white point in 0.00002 units (`coord * 50_000`):
    /// `(Red, Green, Blue, White)`.
    pub primaries_50000: Option<HdrPrimaries50000>,
}

impl HdrMetadata {
    /// Returns `true` when no HDR10 mastering or light-level fields are populated.
    pub fn is_empty(&self) -> bool {
        self.max_cll_nits.is_none()
            && self.max_fall_nits.is_none()
            && self.max_mastering_nits.is_none()
            && self.min_mastering_ten_thousandths.is_none()
            && self.primaries_50000.is_none()
    }

    /// Best available source peak luminance in nits for SDR tone mapping.
    /// Prefers `max_cll_nits` when present and non-zero, otherwise falls back
    /// to `max_mastering_nits`.
    pub fn effective_peak_nits(&self) -> Option<f32> {
        self.max_cll_nits
            .filter(|&v| v > 0)
            .or_else(|| self.max_mastering_nits.filter(|&v| v > 0))
            .map(|v| v as f32)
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
    pub hdr: Option<HdrMetadata>,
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
            hdr: None,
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
            hdr: None,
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

/// Converts any [`DecodedVideoFrame`] (`Rgba8`, `Nv12`, or `P010`) into an
/// RGBA8 [`PixelBuffer`] using `color` (including HDR->SDR tone mapping when
/// `color.transfer` is PQ or HLG).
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
        VideoFrameFormat::P010 => {
            let (y_bytes, uv_bytes) = frame
                .p010_planes()
                .ok_or_else(|| decoder_error("invalid P010 frame plane layout"))?;
            let y_u16: Vec<u16> = y_bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes(*b))
                .collect();
            let uv_u16: Vec<u16> = uv_bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|b| u16::from_le_bytes(*b))
                .collect();
            p010_to_rgba8(
                &y_u16,
                &uv_u16,
                frame.width,
                frame.height,
                frame.width as usize,
                frame.width as usize,
                color,
            )
        }
    }
}

fn pq_eotf_nits(e: f32) -> f32 {
    const M1: f32 = 2610.0 / 16384.0;
    const M2: f32 = 2523.0 / 4096.0 * 128.0;
    const C1: f32 = 3424.0 / 4096.0;
    const C2: f32 = 2413.0 / 4096.0 * 32.0;
    const C3: f32 = 2392.0 / 4096.0 * 32.0;
    let ep = e.clamp(0.0, 1.0).powf(1.0 / M2);
    let num = (ep - C1).max(0.0);
    let den = (C2 - C3 * ep).max(1e-6);
    (num / den).powf(1.0 / M1) * 10_000.0
}

fn hlg_inverse_oetf(e: f32) -> f32 {
    const A: f32 = 0.178_832_77;
    const B: f32 = 1.0 - 4.0 * A;
    const C: f32 = 0.559_910_7;
    let x = e.clamp(0.0, 1.0);
    if x <= 0.5 {
        (x * x) / 3.0
    } else {
        (((x - C) / A).exp() + B) / 12.0
    }
}

fn linear_to_srgb_channel(c: f32) -> f32 {
    let x = c.clamp(0.0, 1.0);
    if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    }
}

/// CPU HDR->SDR tone mapper (PQ / HLG -> linear BT.2020 -> BT.709 + BT.2390
/// luminance roll-off -> sRGB8) used for screenshots/exports of HDR frames.
fn hdr_rgb_to_srgb8(rgb: [f32; 3], color: &VideoColorInfo) -> [u8; 3] {
    let mut lin = match color.transfer {
        TransferFunc::Pq => [
            pq_eotf_nits(rgb[0]),
            pq_eotf_nits(rgb[1]),
            pq_eotf_nits(rgb[2]),
        ],
        TransferFunc::Hlg => {
            let s = [
                hlg_inverse_oetf(rgb[0]),
                hlg_inverse_oetf(rgb[1]),
                hlg_inverse_oetf(rgb[2]),
            ];
            let ys = (0.2627 * s[0] + 0.6780 * s[1] + 0.0593 * s[2]).max(1e-6);
            let gain = 1000.0 * ys.powf(0.2);
            [s[0] * gain, s[1] * gain, s[2] * gain]
        }
        TransferFunc::Linear => [rgb[0] * 203.0, rgb[1] * 203.0, rgb[2] * 203.0],
        TransferFunc::Srgb => {
            return [
                (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8,
                (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8,
                (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8,
            ];
        }
    };

    // Scale relative to ITU-R BT.2408 SDR reference white (203 nits).
    const SDR_WHITE: f32 = 203.0;
    let src_peak = color
        .hdr
        .and_then(|h| h.effective_peak_nits())
        .unwrap_or(1000.0)
        .max(SDR_WHITE);
    let peak_ratio = src_peak / SDR_WHITE;
    lin = [lin[0] / SDR_WHITE, lin[1] / SDR_WHITE, lin[2] / SDR_WHITE];

    // BT.2020 -> BT.709 linear gamut conversion when BT.2020 matrix is used.
    if color.matrix == ColorMatrix::Bt2020 {
        let r = 1.660_491 * lin[0] - 0.587_641 * lin[1] - 0.072_850 * lin[2];
        let g = -0.124_550 * lin[0] + 1.132_9 * lin[1] - 0.008_349 * lin[2];
        let b = -0.018_151 * lin[0] - 0.100_579 * lin[1] + 1.118_73 * lin[2];
        lin = [r.max(0.0), g.max(0.0), b.max(0.0)];
    }

    // Smooth luminance-preserving Reinhard/BT.2390-style highlight roll-off.
    let peak = lin[0].max(lin[1]).max(lin[2]);
    let mapped = if peak > 1e-6 {
        let knee = 0.75;
        let out_peak = if peak <= knee {
            peak
        } else {
            let t = (peak - knee) / (peak_ratio - knee).max(0.25);
            knee + (1.0 - knee) * (t / (1.0 + t))
        };
        let scale = out_peak / peak;
        [lin[0] * scale, lin[1] * scale, lin[2] * scale]
    } else {
        [0.0, 0.0, 0.0]
    };

    [
        (linear_to_srgb_channel(mapped[0]) * 255.0).round() as u8,
        (linear_to_srgb_channel(mapped[1]) * 255.0).round() as u8,
        (linear_to_srgb_channel(mapped[2]) * 255.0).round() as u8,
    ]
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
    let is_hdr = matches!(color.transfer, TransferFunc::Pq | TransferFunc::Hlg);
    for y in 0..height {
        for x in 0..width {
            let y_offset = y as usize * y_stride + x as usize;
            let uv_offset = (y as usize / 2) * uv_stride + (x as usize / 2) * 2;
            let y10 = y_plane[y_offset] >> 6;
            let u10 = uv_plane[uv_offset] >> 6;
            let v10 = uv_plane[uv_offset + 1] >> 6;
            let rgb = if is_hdr {
                let raw = yuv_to_rgb(
                    y10 as f32 / 1023.0,
                    u10 as f32 / 1023.0,
                    v10 as f32 / 1023.0,
                    color.matrix,
                    color.range,
                );
                hdr_rgb_to_srgb8(
                    [
                        raw[0] as f32 / 255.0,
                        raw[1] as f32 / 255.0,
                        raw[2] as f32 / 255.0,
                    ],
                    color,
                )
            } else {
                yuv_to_rgb(
                    y10 as f32 / 1023.0,
                    u10 as f32 / 1023.0,
                    v10 as f32 / 1023.0,
                    color.matrix,
                    color.range,
                )
            };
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
