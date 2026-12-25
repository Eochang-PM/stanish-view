#![forbid(unsafe_code)]

//! Pure-Rust thumbnail decoding, aspect-preserving box downscaling, and
//! premultiplied BGRA8 conversion for `stanish_thumb.dll`.

use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

use viewer_core::media::PixelBuffer;

/// Maximum in-memory stream read size for non-seekable image formats (`.tga`,
/// `.webp`, etc.) so malformed files cannot exhaust `dllhost.exe` RAM.
pub const MAX_GENERIC_STREAM_BYTES: u64 = 64 * 1024 * 1024;

/// Supported container sniffed from leading magic bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailFormat {
    Clip,
    Psd,
    GenericImage,
}

/// Sniffs the container kind from the leading bytes of a stream.
pub fn sniff_format(header: &[u8]) -> ThumbnailFormat {
    if header.starts_with(b"CSFCHUNK") {
        ThumbnailFormat::Clip
    } else if header.starts_with(b"8BPS") {
        ThumbnailFormat::Psd
    } else {
        ThumbnailFormat::GenericImage
    }
}

/// Decodes a preview [`PixelBuffer`] from any seekable stream without reading
/// full layer payloads for `.clip` or `.psd` files.
pub fn decode_thumbnail_from_reader<R: Read + Seek>(
    mut reader: R,
    total_size: u64,
) -> Option<PixelBuffer> {
    if total_size == 0 {
        return None;
    }
    let mut magic = [0u8; 16];
    let n = reader.read(&mut magic).ok()?;
    reader.seek(SeekFrom::Start(0)).ok()?;

    match sniff_format(&magic[..n]) {
        ThumbnailFormat::Clip => media_psd::read_clip_preview_reader(reader).ok(),
        ThumbnailFormat::Psd => media_psd::read_psd_composite_reader(reader, total_size).ok(),
        ThumbnailFormat::GenericImage => {
            if total_size > MAX_GENERIC_STREAM_BYTES {
                return None;
            }
            let cap = usize::try_from(total_size).ok()?;
            let mut bytes = Vec::new();
            bytes.try_reserve_exact(cap).ok()?;
            reader
                .take(MAX_GENERIC_STREAM_BYTES)
                .read_to_end(&mut bytes)
                .ok()?;
            let decoded = media_image::decode_bytes(&bytes).ok()?;
            Some(Arc::unwrap_or_clone(decoded.buffer))
        }
    }
}

/// Computes target thumbnail dimensions fitting inside `max_edge × max_edge`
/// while preserving aspect ratio and never upscaling small images.
pub fn fit_thumbnail_dimensions(src_w: u32, src_h: u32, max_edge: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_edge == 0 {
        return None;
    }
    if src_w <= max_edge && src_h <= max_edge {
        return Some((src_w, src_h));
    }
    let (dst_w, dst_h) = if src_w >= src_h {
        let h = ((u64::from(src_h) * u64::from(max_edge) + u64::from(src_w) / 2) / u64::from(src_w))
            .max(1) as u32;
        (max_edge, h)
    } else {
        let w = ((u64::from(src_w) * u64::from(max_edge) + u64::from(src_h) / 2) / u64::from(src_h))
            .max(1) as u32;
        (w, max_edge)
    };
    Some((dst_w, dst_h))
}

#[inline]
fn premultiply_channel(c: u32, a: u32) -> u8 {
    ((c * a + 127) / 255).min(255) as u8
}

/// Downscales an RGBA8 [`PixelBuffer`] to fit inside `max_edge × max_edge`
/// using area-box averaging and converts it to top-down premultiplied BGRA8
/// suitable for a 32-bit Windows `HBITMAP` (`WTSAT_ARGB`).
pub fn downscale_to_premultiplied_bgra(
    src: &PixelBuffer,
    max_edge: u32,
) -> Option<(u32, u32, Vec<u8>)> {
    let (dst_w, dst_h) = fit_thumbnail_dimensions(src.width, src.height, max_edge)?;
    let expected_src = (src.width as usize)
        .checked_mul(src.height as usize)?
        .checked_mul(4)?;
    if src.rgba8.len() < expected_src {
        return None;
    }

    let dst_len = (dst_w as usize)
        .checked_mul(dst_h as usize)?
        .checked_mul(4)?;
    let mut out = vec![0u8; dst_len];

    let sw = src.width as usize;
    let sh = src.height as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;

    if sw == dw && sh == dh {
        let (src_pixels, _) = src.rgba8[..expected_src].as_chunks::<4>();
        let (dst_pixels, _) = out.as_chunks_mut::<4>();
        for (src_px, dst_px) in src_pixels.iter().zip(dst_pixels.iter_mut()) {
            let a = u32::from(src_px[3]);
            dst_px[0] = premultiply_channel(u32::from(src_px[2]), a);
            dst_px[1] = premultiply_channel(u32::from(src_px[1]), a);
            dst_px[2] = premultiply_channel(u32::from(src_px[0]), a);
            dst_px[3] = src_px[3];
        }
        return Some((dst_w, dst_h, out));
    }

    // Area-box averaging over each destination cell; caps sample stride on
    // ultra-large canvases (e.g. 9000x10000 PSD) so thumbnail generation stays
    // sub-10ms even in dllhost.exe.
    for dy in 0..dh {
        let y0 = dy * sh / dh;
        let y1 = ((dy + 1) * sh / dh).max(y0 + 1).min(sh);
        let y_step = ((y1 - y0) / 4).max(1);
        for dx in 0..dw {
            let x0 = dx * sw / dw;
            let x1 = ((dx + 1) * sw / dw).max(x0 + 1).min(sw);
            let x_step = ((x1 - x0) / 4).max(1);

            let mut sum_r: u64 = 0;
            let mut sum_g: u64 = 0;
            let mut sum_b: u64 = 0;
            let mut sum_a: u64 = 0;
            let mut count: u64 = 0;

            let mut sy = y0;
            while sy < y1 {
                let row = sy * sw * 4;
                let mut sx = x0;
                while sx < x1 {
                    let off = row + sx * 4;
                    let a = u64::from(src.rgba8[off + 3]);
                    // Accumulate premultiplied RGB to avoid dark/white fringe
                    // bleeding along transparent edges.
                    sum_r += u64::from(src.rgba8[off]) * a;
                    sum_g += u64::from(src.rgba8[off + 1]) * a;
                    sum_b += u64::from(src.rgba8[off + 2]) * a;
                    sum_a += a;
                    count += 1;
                    sx += x_step;
                }
                sy += y_step;
            }

            let dst_off = (dy * dw + dx) * 4;
            if let Some(avg_a) = (sum_a + count / 2).checked_div(count) {
                let denom = count * 255;
                let pm_r = (sum_r + denom / 2).checked_div(denom).unwrap_or(0).min(255) as u8;
                let pm_g = (sum_g + denom / 2).checked_div(denom).unwrap_or(0).min(255) as u8;
                let pm_b = (sum_b + denom / 2).checked_div(denom).unwrap_or(0).min(255) as u8;
                out[dst_off] = pm_b;
                out[dst_off + 1] = pm_g;
                out[dst_off + 2] = pm_r;
                out[dst_off + 3] = avg_a.min(255) as u8;
            }
        }
    }

    Some((dst_w, dst_h, out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_format_detects_clip_psd_and_generic() {
        assert_eq!(
            sniff_format(b"CSFCHUNK\x00\x00\x00\x00"),
            ThumbnailFormat::Clip
        );
        assert_eq!(sniff_format(b"8BPS\x00\x01\x00\x00"), ThumbnailFormat::Psd);
        assert_eq!(
            sniff_format(b"RIFF\x00\x00\x00\x00WEBP"),
            ThumbnailFormat::GenericImage
        );
        assert_eq!(sniff_format(&[0u8; 4]), ThumbnailFormat::GenericImage);
    }

    #[test]
    fn fit_thumbnail_dimensions_preserves_aspect_and_does_not_upscale() {
        assert_eq!(fit_thumbnail_dimensions(100, 50, 256), Some((100, 50)));
        assert_eq!(fit_thumbnail_dimensions(1000, 500, 256), Some((256, 128)));
        assert_eq!(fit_thumbnail_dimensions(500, 1000, 256), Some((128, 256)));
        assert_eq!(fit_thumbnail_dimensions(4000, 1, 256), Some((256, 1)));
        assert_eq!(fit_thumbnail_dimensions(0, 100, 256), None);
    }

    #[test]
    fn downscale_converts_rgba_to_premultiplied_bgra() {
        // 2x2 solid semi-transparent red (R=200, G=100, B=50, A=128)
        let buf = PixelBuffer::new(
            2,
            2,
            vec![
                200, 100, 50, 128, 200, 100, 50, 128, 200, 100, 50, 128, 200, 100, 50, 128,
            ],
        )
        .expect("valid pixel buffer");
        let (w, h, bgra) = downscale_to_premultiplied_bgra(&buf, 1).expect("downscale");
        assert_eq!((w, h), (1, 1));
        // Expected premultiplied BGRA: B=25, G=50, R=100, A=128
        assert_eq!(bgra, vec![25, 50, 100, 128]);
    }
}
