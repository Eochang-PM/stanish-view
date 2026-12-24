//! PSD layer compositing engine.
//!
//! Renders a [`PsdDocument`] bottom-to-top onto a fully transparent canvas,
//! honouring blend modes (straight-alpha source-over, PDF/W3C style),
//! layer masks, folder hierarchy, clipping groups and layer effects.
//! [`LayerCompositeCache`] memoises the result keyed by a snapshot of the
//! inputs that affect compositing.

use rayon::prelude::*;

use crate::effects::{apply_layer_effects, parse_layer_effects};
use crate::types::{PsdBlendMode, PsdDocument, PsdLayer, PsdLayerMask, PsdLayerSection};
use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;

/// Maximum folder nesting depth handled by the recursive parser. Deeper
/// nesting is flattened (dividers / ends are ignored) instead of recursing
/// without bound on adversarial input.
const MAX_FOLDER_DEPTH: usize = 64;

fn sanitize_unit(value: f32) -> f32 {
    if !value.is_finite() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

fn to_u8(value: f32) -> u8 {
    if !value.is_finite() {
        0
    } else {
        (value.clamp(0.0, 1.0) * 255.0).round() as u8
    }
}

/// Channel blend function for `mode`, with inputs and output in `0.0..=1.0`.
/// Non-finite or out-of-range inputs are clamped (NaN becomes `0.0`).
pub fn blend_channel(mode: PsdBlendMode, dst: f32, src: f32) -> f32 {
    let dst = sanitize_unit(dst);
    let src = sanitize_unit(src);
    let result = match mode {
        PsdBlendMode::Normal | PsdBlendMode::PassThrough => src,
        PsdBlendMode::Multiply => dst * src,
        PsdBlendMode::Screen => 1.0 - (1.0 - dst) * (1.0 - src),
        PsdBlendMode::Overlay => {
            if dst < 0.5 {
                2.0 * dst * src
            } else {
                1.0 - 2.0 * (1.0 - dst) * (1.0 - src)
            }
        }
        PsdBlendMode::Darken => dst.min(src),
        PsdBlendMode::Lighten => dst.max(src),
        PsdBlendMode::ColorDodge => {
            if dst <= 0.0 {
                0.0
            } else if src >= 1.0 {
                1.0
            } else {
                (dst / (1.0 - src)).min(1.0)
            }
        }
        PsdBlendMode::ColorBurn => {
            if dst >= 1.0 {
                1.0
            } else if src <= 0.0 {
                0.0
            } else {
                (1.0 - (1.0 - dst) / src).max(0.0)
            }
        }
        PsdBlendMode::LinearDodge => (dst + src).min(1.0),
    };
    sanitize_unit(result)
}

/// Blend one straight-alpha source pixel over `dst` using `mode`.
/// `sa` is the already-effective source alpha (pixel alpha x opacity x
/// mask x clipping factor), in `0.0..=1.0`.
fn blend_pixel(dst: &mut [u8; 4], src: [u8; 4], sa: f32, mode: PsdBlendMode) {
    let sa = sanitize_unit(sa);
    if sa <= 0.0 {
        return;
    }
    let da = f32::from(dst[3]) / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 || !out_a.is_finite() {
        dst[0] = 0;
        dst[1] = 0;
        dst[2] = 0;
        dst[3] = 0;
        return;
    }
    for channel in 0..3 {
        let dst_c = f32::from(dst[channel]) / 255.0;
        let src_c = f32::from(src[channel]) / 255.0;
        let blended = blend_channel(mode, dst_c, src_c);
        let out_c = ((1.0 - da) * sa * src_c + (1.0 - sa) * da * dst_c + sa * da * blended) / out_a;
        dst[channel] = to_u8(out_c);
    }
    dst[3] = to_u8(out_a);
}

/// Effective mask factor (`0.0..=1.0`) at canvas coordinate `(canvas_x, canvas_y)`.
/// A disabled mask yields `1.0` (255); inside the mask rectangle the row-major
/// data value is used (falling back to `default_color` when the data is
/// short), outside the rectangle `default_color` is used; inverted masks
/// flip the value. All arithmetic is bounds-checked.
fn mask_factor(mask: Option<&PsdLayerMask>, canvas_x: i32, canvas_y: i32) -> f32 {
    let Some(mask) = mask else {
        return 1.0;
    };
    if mask.is_disabled() {
        return 1.0;
    }
    let value = if canvas_x >= mask.left
        && canvas_x < mask.right
        && canvas_y >= mask.top
        && canvas_y < mask.bottom
    {
        // i32 differences can overflow for adversarial mask rectangles. Use
        // i64 for the coordinate deltas and retain checked arithmetic for the
        // row/column product, which can also overflow i64.
        let row_width = i64::from(mask.right) - i64::from(mask.left);
        let index = if row_width > 0 {
            (i64::from(canvas_y) - i64::from(mask.top))
                .checked_mul(row_width)
                .and_then(|offset| offset.checked_add(i64::from(canvas_x) - i64::from(mask.left)))
                .filter(|index| *index >= 0)
                .and_then(|index| usize::try_from(index).ok())
        } else {
            None
        };
        match index.and_then(|index| mask.data.get(index).copied()) {
            Some(value) => value,
            None => mask.default_color,
        }
    } else {
        mask.default_color
    };
    let value = if mask.is_inverted() {
        255 - value
    } else {
        value
    };
    f32::from(value) / 255.0
}

fn expected_rgba_len(width: u32, height: u32) -> Result<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            MediaError::Decoder(format!(
                "buffer dimensions {width}x{height} overflow the RGBA byte count"
            ))
        })
}

fn validate_pixels(layer: &PsdLayer) -> Result<()> {
    let Some(pixels) = &layer.pixels else {
        return Ok(());
    };
    let (expected_width, expected_height) = layer.rect_size();
    if pixels.width != expected_width || pixels.height != expected_height {
        return Err(MediaError::Decoder(format!(
            "layer '{}' pixels are {}x{} but its rectangle is {}x{}",
            layer.name, pixels.width, pixels.height, expected_width, expected_height
        )));
    }
    let expected = expected_rgba_len(pixels.width, pixels.height)?;
    if pixels.rgba8.len() != expected {
        return Err(MediaError::Decoder(format!(
            "layer '{}' pixels have {} bytes, expected {} for {}x{} RGBA8",
            layer.name,
            pixels.rgba8.len(),
            expected,
            pixels.width,
            pixels.height
        )));
    }
    Ok(())
}

/// Validate a layer's pixels, then apply its raw effects (if any) and return
/// the buffer to draw. `None` when the layer carries no pixels.
enum LayerBuffer<'a> {
    Borrowed(&'a PixelBuffer),
    Owned(PixelBuffer),
}

impl AsRef<PixelBuffer> for LayerBuffer<'_> {
    fn as_ref(&self) -> &PixelBuffer {
        match self {
            LayerBuffer::Borrowed(buffer) => buffer,
            LayerBuffer::Owned(buffer) => buffer,
        }
    }
}

fn process_layer(layer: &PsdLayer) -> Result<Option<LayerBuffer<'_>>> {
    validate_pixels(layer)?;
    let Some(pixels) = &layer.pixels else {
        return Ok(None);
    };
    if let Some(raw_effects) = &layer.raw_effects {
        let effects = parse_layer_effects(raw_effects);
        Ok(Some(LayerBuffer::Owned(apply_layer_effects(
            pixels, &effects,
        )?)))
    } else {
        Ok(Some(LayerBuffer::Borrowed(pixels)))
    }
}

fn transparent_buffer(width: u32, height: u32) -> Result<PixelBuffer> {
    let len = expected_rgba_len(width, height)?;
    Ok(PixelBuffer {
        width,
        height,
        rgba8: vec![0; len],
    })
}

/// Draw `src` (placed at canvas origin `(origin_x, origin_y)`) into `dst`,
/// applying opacity / mask / blend from `props` and, when given, a per-canvas
/// pixel clipping factor map sized `dst.width * dst.height`.
fn draw_buffer(
    dst: &mut PixelBuffer,
    src: &PixelBuffer,
    origin_x: i32,
    origin_y: i32,
    props: &PsdLayer,
    opacity: u8,
    clip: Option<&[f32]>,
) -> Result<()> {
    if src.width == 0 || src.height == 0 {
        return Ok(());
    }
    let expected = expected_rgba_len(src.width, src.height)?;
    if src.rgba8.len() != expected {
        return Err(MediaError::Decoder(format!(
            "source buffer has {} bytes, expected {} for {}x{} RGBA8",
            src.rgba8.len(),
            expected,
            src.width,
            src.height
        )));
    }
    let dst_width = i64::from(dst.width);
    let dst_height = i64::from(dst.height);
    let overlap_x0 = i64::from(origin_x).max(0);
    let overlap_x1 = (i64::from(origin_x) + i64::from(src.width)).min(dst_width);
    let overlap_y0 = i64::from(origin_y).max(0);
    let overlap_y1 = (i64::from(origin_y) + i64::from(src.height)).min(dst_height);
    if overlap_x1 <= overlap_x0 || overlap_y1 <= overlap_y0 {
        return Ok(());
    }
    let overlap_rows = (overlap_y1 - overlap_y0) as usize;
    let overlap_pixels = overlap_rows * ((overlap_x1 - overlap_x0) as usize);
    if overlap_rows >= 64 && overlap_pixels >= 65_536 {
        let thread_count = std::thread::available_parallelism()
            .map(|n| n.get().min(8))
            .unwrap_or(4);
        if thread_count > 1 {
            return draw_buffer_parallel(dst, src, origin_x, origin_y, props, opacity, clip);
        }
    }
    // Batch I (P1-13): the horizontal overlap is hoisted out of the inner
    // loop, so each row blends one contiguous src/dst span with
    // `chunks_exact(4)` and no per-pixel bounds or range checks.
    let blend = RowBlend::new(props, opacity, clip, dst.width as usize);
    let span = RowSpan::new(src, dst.width, origin_x, overlap_x0, overlap_x1);
    let dst_row_bytes = dst.width as usize * 4;
    for canvas_y in overlap_y0..overlap_y1 {
        let sy = (canvas_y - i64::from(origin_y)) as usize;
        let dst_start = canvas_y as usize * dst_row_bytes + span.dst_offset;
        let dst_row = dst
            .rgba8
            .get_mut(dst_start..dst_start + span.bytes)
            .ok_or_else(short_destination)?;
        blend_row(
            dst_row,
            span.src_row(src, sy)?,
            overlap_x0,
            canvas_y,
            &blend,
        );
    }
    Ok(())
}

fn short_destination() -> MediaError {
    MediaError::Decoder("destination RGBA buffer is shorter than its dimensions".to_string())
}

/// Batch I (P1-13): horizontal overlap of one layer, in bytes.
struct RowSpan {
    /// Byte offset of the overlap inside a destination row.
    dst_offset: usize,
    /// Byte offset of the overlap inside a source row.
    src_offset: usize,
    /// Overlap width in bytes.
    bytes: usize,
    src_row_bytes: usize,
}

impl RowSpan {
    fn new(src: &PixelBuffer, _dst_width: u32, origin_x: i32, x0: i64, x1: i64) -> Self {
        Self {
            dst_offset: x0 as usize * 4,
            src_offset: (x0 - i64::from(origin_x)) as usize * 4,
            bytes: (x1 - x0) as usize * 4,
            src_row_bytes: src.width as usize * 4,
        }
    }

    fn src_row<'a>(&self, src: &'a PixelBuffer, sy: usize) -> Result<&'a [u8]> {
        let start = sy * self.src_row_bytes + self.src_offset;
        src.rgba8.get(start..start + self.bytes).ok_or_else(|| {
            MediaError::Decoder("source RGBA buffer is shorter than its dimensions".to_string())
        })
    }
}

/// Batch I (P1-13): per-layer blend inputs shared by every row.
struct RowBlend<'a> {
    props: &'a PsdLayer,
    opacity: u8,
    clip: Option<&'a [f32]>,
    dst_width: usize,
    /// Normal (or the numerically identical PassThrough) with no active
    /// mask and no clipping: eligible for the integer src-over path.
    fast_normal: bool,
}

impl<'a> RowBlend<'a> {
    fn new(props: &'a PsdLayer, opacity: u8, clip: Option<&'a [f32]>, dst_width: usize) -> Self {
        let mask_active = matches!(&props.mask, Some(mask) if !mask.is_disabled());
        let fast_normal = matches!(
            props.blend_mode,
            PsdBlendMode::Normal | PsdBlendMode::PassThrough
        ) && clip.is_none()
            && !mask_active;
        Self {
            props,
            opacity,
            clip,
            dst_width,
            fast_normal,
        }
    }
}

/// Blends one contiguous source span into the matching destination span.
/// `canvas_x0` / `canvas_y` locate the first pixel on the canvas (for the
/// mask and clip lookups). Pixel math is identical to the previous
/// per-pixel path (`draw_one_pixel`, kept as the test reference).
fn blend_row(dst_row: &mut [u8], src_row: &[u8], canvas_x0: i64, canvas_y: i64, blend: &RowBlend) {
    if blend.fast_normal {
        blend_row_normal(dst_row, src_row, blend.opacity);
        return;
    }
    let opacity = f32::from(blend.opacity) / 255.0;
    let mask = blend.props.mask.as_ref();
    let mode = blend.props.blend_mode;
    let mask_y = i32::try_from(canvas_y).unwrap_or(i32::MAX);
    let clip_row = blend.clip.map(|clip| {
        let start = canvas_y as usize * blend.dst_width + canvas_x0 as usize;
        clip.get(start..).unwrap_or(&[])
    });
    for (offset, (dst_px, src_px)) in dst_row
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src_row.as_chunks::<4>().0.iter())
        .enumerate()
    {
        if src_px[3] == 0 {
            continue;
        }
        let mut sa = (f32::from(src_px[3]) / 255.0) * opacity;
        if let Some(mask) = mask {
            let canvas_x = canvas_x0 + offset as i64;
            sa *= mask_factor(
                Some(mask),
                i32::try_from(canvas_x).unwrap_or(i32::MAX),
                mask_y,
            );
        }
        if let Some(clip_row) = clip_row {
            sa *= clip_row.get(offset).copied().unwrap_or(0.0);
        }
        if sa <= 0.0 {
            continue;
        }
        blend_pixel(dst_px, *src_px, sa, mode);
    }
}

/// Batch I (P1-13): Normal src-over row. The common cases are handled in
/// exact integer math (their rounding provably matches the float path:
/// `x / 255` and `x / 65025` never land on a .5 tie); every other case
/// falls back to [`blend_pixel`], so results stay bit-identical.
fn blend_row_normal(dst_row: &mut [u8], src_row: &[u8], opacity: u8) {
    let op = u32::from(opacity);
    let opacity_unit = f32::from(opacity) / 255.0;
    for (dst_px, src_px) in dst_row
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(src_row.as_chunks::<4>().0.iter())
    {
        let a = u32::from(src_px[3]);
        let coverage = a * op;
        if coverage == 0 {
            continue;
        }
        if coverage == 255 * 255 {
            // Fully opaque source: replaces the destination.
            *dst_px = *src_px;
            continue;
        }
        if dst_px[3] == 0 {
            // Over transparent: source colour, alpha = round(a*op/255).
            dst_px[..3].copy_from_slice(&src_px[..3]);
            dst_px[3] = ((coverage + 127) / 255) as u8;
            continue;
        }
        if op == 255 && dst_px[3] == 255 {
            // Over opaque at full layer opacity.
            let inv = 255 - a;
            for channel in 0..3 {
                let mixed = a * u32::from(src_px[channel]) + inv * u32::from(dst_px[channel]) + 127;
                dst_px[channel] = (mixed / 255) as u8;
            }
            continue;
        }
        let sa = (f32::from(src_px[3]) / 255.0) * opacity_unit;
        blend_pixel(dst_px, *src_px, sa, PsdBlendMode::Normal);
    }
}

/// Per-pixel blend inputs for [`draw_one_pixel`].
#[cfg(test)]
struct PixelDraw<'a> {
    src: &'a PixelBuffer,
    sx: usize,
    sy: usize,
    canvas_x: i64,
    canvas_y: i64,
    dst_width: usize,
    props: &'a PsdLayer,
    opacity: u8,
    clip: Option<&'a [f32]>,
}

/// Blend a single source pixel into a 4-byte destination pixel slice.
/// Batch I (P1-13): retained only as the bit-exact test reference for
/// [`blend_row`] / [`blend_row_normal`].
#[cfg(test)]
fn draw_one_pixel(dst_pixel: &mut [u8], draw: &PixelDraw) -> Result<()> {
    let src = draw.src;
    let sx = draw.sx;
    let sy = draw.sy;
    let canvas_x = draw.canvas_x;
    let canvas_y = draw.canvas_y;
    let dst_width = draw.dst_width;
    let props = draw.props;
    let opacity = draw.opacity;
    let clip = draw.clip;
    if dst_pixel.len() != 4 {
        return Err(MediaError::Decoder(
            "destination RGBA pixel slice is not 4 bytes".to_string(),
        ));
    }
    let src_index = (sy * src.width as usize + sx) * 4;
    let src_alpha = f32::from(src.rgba8[src_index + 3]) / 255.0;
    if src_alpha <= 0.0 {
        return Ok(());
    }
    let mut sa = src_alpha * (f32::from(opacity) / 255.0);
    if let Some(mask) = &props.mask {
        sa *= mask_factor(
            Some(mask),
            i32::try_from(canvas_x).unwrap_or(i32::MAX),
            i32::try_from(canvas_y).unwrap_or(i32::MAX),
        );
    }
    if let Some(clip) = clip {
        let clip_index = canvas_y as usize * dst_width + canvas_x as usize;
        sa *= clip.get(clip_index).copied().unwrap_or(0.0);
    }
    if sa <= 0.0 {
        return Ok(());
    }
    let src_pixel = [
        src.rgba8[src_index],
        src.rgba8[src_index + 1],
        src.rgba8[src_index + 2],
        src.rgba8[src_index + 3],
    ];
    let pixel: &mut [u8; 4] = dst_pixel.try_into().map_err(|_| {
        MediaError::Decoder("destination RGBA pixel slice is not 4 bytes".to_string())
    })?;
    blend_pixel(pixel, src_pixel, sa, props.blend_mode);
    Ok(())
}

/// Parallel horizontal-band version of draw_buffer. Splits only the
/// destination rows covered by the source overlap into disjoint bands with
/// chunks_mut and blends each band on its own scoped thread. Pixel math is
/// identical to the serial path; only the disjoint destination ranges differ.
fn draw_buffer_parallel(
    dst: &mut PixelBuffer,
    src: &PixelBuffer,
    origin_x: i32,
    origin_y: i32,
    props: &PsdLayer,
    opacity: u8,
    clip: Option<&[f32]>,
) -> Result<()> {
    let dst_width = i64::from(dst.width);
    let dst_height = i64::from(dst.height);
    let overlap_x0 = i64::from(origin_x).max(0);
    let overlap_x1 = (i64::from(origin_x) + i64::from(src.width)).min(dst_width);
    let overlap_y0 = i64::from(origin_y).max(0);
    let overlap_y1 = (i64::from(origin_y) + i64::from(src.height)).min(dst_height);
    let overlap_rows = (overlap_y1 - overlap_y0).max(0) as usize;
    let thread_count = std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(4)
        .min(overlap_rows.max(1));
    let band_rows = overlap_rows.div_ceil(thread_count).max(1);
    let row_bytes = dst.width as usize * 4;
    if overlap_rows == 0 || row_bytes == 0 || overlap_x1 <= overlap_x0 {
        return Ok(());
    }
    let band_bytes = band_rows * row_bytes;
    let overlap_start = overlap_y0 as usize * row_bytes;
    let overlap_end = overlap_y1 as usize * row_bytes;
    let blend = RowBlend::new(props, opacity, clip, dst.width as usize);
    let span = RowSpan::new(src, dst.width, origin_x, overlap_x0, overlap_x1);
    let dst_band = dst
        .rgba8
        .get_mut(overlap_start..overlap_end)
        .ok_or_else(short_destination)?;
    dst_band
        .par_chunks_mut(band_bytes)
        .enumerate()
        .try_for_each(|(chunk_index, chunk)| -> Result<()> {
            let chunk_start_y = overlap_y0 + (chunk_index * band_rows) as i64;
            for (local_row, dst_row) in chunk.chunks_exact_mut(row_bytes).enumerate() {
                let canvas_y = chunk_start_y + local_row as i64;
                let sy = (canvas_y - i64::from(origin_y)) as usize;
                let dst_span = &mut dst_row[span.dst_offset..span.dst_offset + span.bytes];
                blend_row(
                    dst_span,
                    span.src_row(src, sy)?,
                    overlap_x0,
                    canvas_y,
                    &blend,
                );
            }
            Ok(())
        })
}

/// Effective-alpha map of a processed layer buffer placed at the layer's
/// origin: pixel alpha x opacity x mask, sampled per canvas pixel.
/// Pixels outside the layer rectangle contribute `0.0`.
fn layer_alpha_map(
    canvas: &PixelBuffer,
    processed: &PixelBuffer,
    layer: &PsdLayer,
    opacity: u8,
) -> Vec<f32> {
    let mut map = vec![0.0f32; (canvas.width as usize) * (canvas.height as usize)];
    let opacity = f32::from(opacity) / 255.0;
    for sy in 0..processed.height {
        let canvas_y = i64::from(layer.top) + i64::from(sy);
        if canvas_y < 0 || canvas_y >= i64::from(canvas.height) {
            continue;
        }
        for sx in 0..processed.width {
            let canvas_x = i64::from(layer.left) + i64::from(sx);
            if canvas_x < 0 || canvas_x >= i64::from(canvas.width) {
                continue;
            }
            let src_index = ((sy as usize) * (processed.width as usize) + (sx as usize)) * 4;
            let mut factor = (f32::from(processed.rgba8[src_index + 3]) / 255.0) * opacity;
            if let Some(mask) = &layer.mask {
                factor *= mask_factor(
                    Some(mask),
                    i32::try_from(canvas_x).unwrap_or(i32::MAX),
                    i32::try_from(canvas_y).unwrap_or(i32::MAX),
                );
            }
            map[(canvas_y as usize) * (canvas.width as usize) + (canvas_x as usize)] = factor;
        }
    }
    map
}

/// Effective-alpha map of a whole-canvas folder buffer: buffer alpha x
/// folder opacity x folder mask, per canvas pixel.
fn buffer_alpha_map(
    canvas: &PixelBuffer,
    buffer: &PixelBuffer,
    folder: &PsdLayer,
    opacity: u8,
) -> Vec<f32> {
    let mut map = vec![0.0f32; (canvas.width as usize) * (canvas.height as usize)];
    let opacity = f32::from(opacity) / 255.0;
    for y in 0..buffer.height {
        if y >= canvas.height {
            break;
        }
        for x in 0..buffer.width {
            if x >= canvas.width {
                break;
            }
            let index = ((y as usize) * (buffer.width as usize) + (x as usize)) * 4;
            let mut factor = (f32::from(buffer.rgba8[index + 3]) / 255.0) * opacity;
            if let Some(mask) = &folder.mask {
                factor *= mask_factor(Some(mask), x as i32, y as i32);
            }
            map[(y as usize) * (canvas.width as usize) + (x as usize)] = factor;
        }
    }
    map
}

#[derive(Debug, Clone)]
enum Node<'a> {
    Layer {
        layer: &'a PsdLayer,
        index: usize,
    },
    Folder {
        children: Vec<Node<'a>>,
        end: &'a PsdLayer,
        end_index: usize,
    },
}

struct ParsedSequence<'a> {
    nodes: Vec<Node<'a>>,
    /// Set when parsing stopped at an OpenFolder / ClosedFolder end marker.
    end: Option<(&'a PsdLayer, usize)>,
}

fn parse_sequence<'a>(
    layers: &'a [PsdLayer],
    index: &mut usize,
    depth: usize,
) -> ParsedSequence<'a> {
    let mut nodes = Vec::new();
    while *index < layers.len() {
        let layer = &layers[*index];
        *index += 1;
        match layer.section {
            PsdLayerSection::FolderDivider => {
                if depth >= MAX_FOLDER_DEPTH {
                    // Too deep to recurse: treat the divider as a plain
                    // marker and parse the following layers flat.
                    continue;
                }
                let parsed = parse_sequence(layers, index, depth + 1);
                match parsed.end {
                    Some((end, end_index)) => nodes.push(Node::Folder {
                        children: parsed.nodes,
                        end,
                        end_index,
                    }),
                    None => {
                        // Broken pair: no end marker before EOF. Draw the
                        // children as ordinary top-level layers.
                        nodes.extend(parsed.nodes);
                    }
                }
            }
            PsdLayerSection::OpenFolder | PsdLayerSection::ClosedFolder => {
                if depth > 0 {
                    return ParsedSequence {
                        nodes,
                        end: Some((layer, *index - 1)),
                    };
                }
                // Stray end marker at top level: ignore it.
            }
            PsdLayerSection::Content => nodes.push(Node::Layer {
                layer,
                index: *index - 1,
            }),
        }
    }
    ParsedSequence { nodes, end: None }
}

fn is_clipping_layer(node: &Node<'_>) -> bool {
    matches!(node, Node::Layer { layer, .. } if layer.clipping)
}

/// Per-composite render inputs: the `(visible, opacity)` overrides plus an
/// optional per-layer cache of effect-applied buffers (see [`PreparedPsd`]).
/// Layer effects do not depend on visibility or opacity, so a cached buffer
/// is valid for every override set of the same document.
struct RenderCtx<'a> {
    overrides: &'a [(bool, u8)],
    effects: Option<&'a [Option<PixelBuffer>]>,
}

/// Like [`process_layer`], but serves the effect-applied buffer from the
/// [`PreparedPsd`] cache when one exists for `index` (Batch F: avoids
/// re-running `apply_layer_effects` on every opacity-drag tick).
fn process_layer_cached<'a>(
    layer: &'a PsdLayer,
    index: usize,
    ctx: &RenderCtx<'a>,
) -> Result<Option<LayerBuffer<'a>>> {
    if let Some(Some(buffer)) = ctx.effects.and_then(|effects| effects.get(index)) {
        return Ok(Some(LayerBuffer::Borrowed(buffer)));
    }
    process_layer(layer)
}

/// Effective visibility for `layer` at absolute `index` in `doc.layers`.
/// An override wins when present; otherwise the layer's own flag is used.
fn override_visible(layer: &PsdLayer, index: usize, overrides: &RenderCtx<'_>) -> bool {
    overrides
        .overrides
        .get(index)
        .map(|entry| entry.0)
        .unwrap_or(layer.visible)
}

/// Effective opacity for `layer` at absolute `index` in `doc.layers`.
fn override_opacity(layer: &PsdLayer, index: usize, overrides: &RenderCtx<'_>) -> u8 {
    overrides
        .overrides
        .get(index)
        .map(|entry| entry.1)
        .unwrap_or(layer.opacity)
}

fn count_leading_clipping(nodes: &[Node<'_>], from: usize) -> usize {
    let mut count = 0;
    while from + count < nodes.len() && is_clipping_layer(&nodes[from + count]) {
        count += 1;
    }
    count
}

fn render_layer<'a>(
    dst: &mut PixelBuffer,
    layer: &'a PsdLayer,
    layer_index: usize,
    overrides: &RenderCtx<'a>,
    clip: Option<&[f32]>,
) -> Result<()> {
    let Some(processed) = process_layer_cached(layer, layer_index, overrides)? else {
        return Ok(());
    };
    draw_buffer(
        dst,
        processed.as_ref(),
        layer.left,
        layer.top,
        layer,
        override_opacity(layer, layer_index, overrides),
        clip,
    )
}

fn folder_is_passthrough_direct(end: &PsdLayer, opacity: u8) -> bool {
    end.blend_mode == PsdBlendMode::PassThrough
        && opacity == 255
        && end.mask.is_none()
        && end.raw_effects.is_none()
}

/// Render a folder into `dst`. When `need_clip` is set, also return the
/// folder's effective-alpha map for clipping followers.
fn render_folder<'a>(
    children: &[Node<'a>],
    end: &PsdLayer,
    end_index: usize,
    overrides: &RenderCtx<'a>,
    dst: &mut PixelBuffer,
    need_clip: bool,
) -> Result<Option<Vec<f32>>> {
    let effective_opacity = override_opacity(end, end_index, overrides);
    if !override_visible(end, end_index, overrides) {
        return Ok(if need_clip {
            Some(vec![0.0; (dst.width as usize) * (dst.height as usize)])
        } else {
            None
        });
    }
    if folder_is_passthrough_direct(end, effective_opacity) && !need_clip {
        render_sequence(children, overrides, dst)?;
        return Ok(None);
    }
    if folder_is_passthrough_direct(end, effective_opacity) && need_clip {
        // Alpha is blend-mode independent (out_a does not involve the blend
        // function), so an isolated render yields the same alpha map as a
        // direct render over the parent. Use it only for clipping, then
        // draw the children directly so their blend modes still see the
        // parent canvas.
        let mut scratch = transparent_buffer(dst.width, dst.height)?;
        render_sequence(children, overrides, &mut scratch)?;
        let clip_map = buffer_alpha_map(dst, &scratch, end, effective_opacity);
        render_sequence(children, overrides, dst)?;
        return Ok(Some(clip_map));
    }
    // Independent folder: composite children into a private buffer, apply
    // the folder's own effects, then merge with the folder's mask /
    // opacity / blend mode.
    let mut temp = transparent_buffer(dst.width, dst.height)?;
    render_sequence(children, overrides, &mut temp)?;
    if let Some(raw_effects) = &end.raw_effects {
        let effects = parse_layer_effects(raw_effects);
        temp = apply_layer_effects(&temp, &effects)?;
    }
    let clip_map = if need_clip {
        Some(buffer_alpha_map(dst, &temp, end, effective_opacity))
    } else {
        None
    };
    draw_buffer(dst, &temp, 0, 0, end, effective_opacity, None)?;
    Ok(clip_map)
}

fn render_sequence<'a>(
    nodes: &[Node<'a>],
    overrides: &RenderCtx<'a>,
    dst: &mut PixelBuffer,
) -> Result<()> {
    let mut index = 0;
    while index < nodes.len() {
        match &nodes[index] {
            Node::Layer {
                layer,
                index: layer_index,
            } => {
                if layer.clipping {
                    // Orphan clipping layer (no base above it in this
                    // sequence): draw it unclipped.
                    if override_visible(layer, *layer_index, overrides) {
                        render_layer(dst, layer, *layer_index, overrides, None)?;
                    }
                    index += 1;
                    continue;
                }
                let clipping_count = count_leading_clipping(nodes, index + 1);
                if !override_visible(layer, *layer_index, overrides) {
                    // Invisible base: its clipping group is hidden too.
                    index += 1 + clipping_count;
                    continue;
                }
                if clipping_count == 0 {
                    render_layer(dst, layer, *layer_index, overrides, None)?;
                    index += 1;
                    continue;
                }
                // Base with a clipping group: draw the base, then draw each
                // clipping layer clipped by the base's effective alpha.
                let processed = process_layer_cached(layer, *layer_index, overrides)?;
                let effective_opacity = override_opacity(layer, *layer_index, overrides);
                let clip_map = match &processed {
                    Some(buffer) => layer_alpha_map(dst, buffer.as_ref(), layer, effective_opacity),
                    None => vec![0.0; (dst.width as usize) * (dst.height as usize)],
                };
                if let Some(buffer) = &processed {
                    draw_buffer(
                        dst,
                        buffer.as_ref(),
                        layer.left,
                        layer.top,
                        layer,
                        effective_opacity,
                        None,
                    )?;
                }
                for follower in &nodes[index + 1..index + 1 + clipping_count] {
                    if let Node::Layer {
                        layer: clipped,
                        index: clipped_index,
                    } = follower
                    {
                        if override_visible(clipped, *clipped_index, overrides) {
                            render_layer(dst, clipped, *clipped_index, overrides, Some(&clip_map))?;
                        }
                    }
                }
                index += 1 + clipping_count;
            }
            Node::Folder {
                children,
                end,
                end_index,
            } => {
                let clipping_count = count_leading_clipping(nodes, index + 1);
                if !override_visible(end, *end_index, overrides) {
                    // Invisible folder: children and any clipping group
                    // clipped to it are all hidden.
                    index += 1 + clipping_count;
                    continue;
                }
                let clip_map = render_folder(
                    children,
                    end,
                    *end_index,
                    overrides,
                    dst,
                    clipping_count > 0,
                )?;
                if let Some(clip_map) = clip_map {
                    for follower in &nodes[index + 1..index + 1 + clipping_count] {
                        if let Node::Layer {
                            layer: clipped,
                            index: clipped_index,
                        } = follower
                        {
                            if override_visible(clipped, *clipped_index, overrides) {
                                render_layer(
                                    dst,
                                    clipped,
                                    *clipped_index,
                                    overrides,
                                    Some(&clip_map),
                                )?;
                            }
                        }
                    }
                }
                index += 1 + clipping_count;
            }
        }
    }
    Ok(())
}

/// Composite all visible layers of `doc` bottom-to-top onto a fully
/// transparent `header.width` x `header.height` canvas and return it.
pub fn composite_visible(doc: &PsdDocument) -> Result<PixelBuffer> {
    composite_with_overrides(doc, &[])
}

/// Composite `doc` honouring per-layer `(visible, opacity)` overrides.
///
/// `overrides[i]` applies to `doc.layers[i]` when `i < overrides.len()`;
/// layers beyond the override list use their own flags. The document and
/// its layer pixel buffers are never cloned.
pub fn composite_visible_with_overrides(
    doc: &PsdDocument,
    overrides: &[(bool, u8)],
) -> Result<PixelBuffer> {
    composite_with_overrides(doc, overrides)
}

fn composite_with_overrides(doc: &PsdDocument, overrides: &[(bool, u8)]) -> Result<PixelBuffer> {
    composite_with_ctx(doc, overrides, None)
}

fn composite_with_ctx(
    doc: &PsdDocument,
    overrides: &[(bool, u8)],
    effects: Option<&[Option<PixelBuffer>]>,
) -> Result<PixelBuffer> {
    doc.header.validate()?;
    let mut canvas = transparent_buffer(doc.header.width, doc.header.height)?;
    let mut index = 0;
    let parsed = parse_sequence(&doc.layers, &mut index, 0);
    let ctx = RenderCtx { overrides, effects };
    render_sequence(&parsed.nodes, &ctx, &mut canvas)?;
    Ok(canvas)
}

/// A layered document plus its layer-effect buffers, computed once.
///
/// Batch F: `apply_layer_effects` (stroke / shadow / glow / overlay) used
/// to run for every effect layer on *every* recomposite, i.e. on every
/// opacity-drag tick, even though effects are independent of the
/// visibility / opacity overrides. Build this once off the UI thread (the
/// viewer does it on the Stage-2 load thread) and composite repeatedly
/// with [`composite_prepared_with_overrides`]. Output is pixel-identical
/// to [`composite_visible_with_overrides`].
///
/// Memory: one extra buffer per layer that carries effects. Layers whose
/// effects fail to process are not cached; the composite then recomputes
/// them and surfaces the same error as the uncached path.
#[derive(Debug)]
pub struct PreparedPsd {
    document: PsdDocument,
    effects: Vec<Option<PixelBuffer>>,
}

impl PreparedPsd {
    /// Precomputes effect buffers for every layer that has effects.
    pub fn new(document: PsdDocument) -> Self {
        let effects = document
            .layers
            .iter()
            .map(|layer| match process_layer(layer) {
                Ok(Some(LayerBuffer::Owned(buffer))) => Some(buffer),
                _ => None,
            })
            .collect();
        Self { document, effects }
    }

    /// The underlying document (with all pixel data).
    pub fn document(&self) -> &PsdDocument {
        &self.document
    }

    /// Number of layers whose effect buffer is cached.
    pub fn cached_effect_layers(&self) -> usize {
        self.effects.iter().filter(|entry| entry.is_some()).count()
    }
}

/// [`composite_visible_with_overrides`] against a [`PreparedPsd`]: identical
/// output, but effect layers reuse their precomputed buffers.
pub fn composite_prepared_with_overrides(
    prepared: &PreparedPsd,
    overrides: &[(bool, u8)],
) -> Result<PixelBuffer> {
    composite_with_ctx(&prepared.document, overrides, Some(&prepared.effects))
}

#[derive(Debug, Clone)]
struct CacheSnapshot {
    revision: u64,
    width: u32,
    height: u32,
    // Keep the visual inputs, not just the control flags. In particular,
    // changing pixels, coordinates, masks, or effects without changing the
    // caller's revision must not return a stale cached image.
    layers: Vec<PsdLayer>,
}

impl CacheSnapshot {
    fn capture(doc: &PsdDocument, revision: u64) -> Self {
        Self {
            revision,
            width: doc.header.width,
            height: doc.header.height,
            layers: doc.layers.clone(),
        }
    }

    fn matches(&self, doc: &PsdDocument, revision: u64) -> bool {
        self.revision == revision
            && self.width == doc.header.width
            && self.height == doc.header.height
            && self.layers.len() == doc.layers.len()
            && self
                .layers
                .iter()
                .zip(&doc.layers)
                .all(|(cached, current)| {
                    cached.visible == current.visible
                        && cached.opacity == current.opacity
                        && cached.blend_mode == current.blend_mode
                        && cached.clipping == current.clipping
                        && cached.section == current.section
                        && cached.top == current.top
                        && cached.left == current.left
                        && cached.bottom == current.bottom
                        && cached.right == current.right
                        && cached.pixels == current.pixels
                        && cached.mask == current.mask
                        && cached.raw_effects == current.raw_effects
                })
    }
}

#[derive(Debug)]
struct CacheEntry {
    snapshot: CacheSnapshot,
    buffer: PixelBuffer,
}

/// Memoising wrapper around [`composite_visible`].
///
/// A call whose revision, header size, and visual layer state match the
/// cached entry returns the cached buffer without recompositing and
/// increments [Self::hit_count]. The state includes control flags,
/// coordinates, pixels, masks, and raw effects. Any relevant change
/// recomposites and replaces the cache. [Self::invalidate] drops the cache
/// so the next call always recomputes.
#[derive(Debug, Default)]
pub struct LayerCompositeCache {
    cached: Option<CacheEntry>,
    hits: u64,
}

impl LayerCompositeCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn composite(&mut self, doc: &PsdDocument, revision: u64) -> Result<&PixelBuffer> {
        // Validate even on a hit: a changed header must never be hidden by a
        // previously cached valid document.
        doc.header.validate()?;
        let is_hit = self
            .cached
            .as_ref()
            .is_some_and(|entry| entry.snapshot.matches(doc, revision));
        if is_hit {
            self.hits = self.hits.saturating_add(1);
            // The hit check above proved an entry exists; fall through to
            // recompute only in the impossible case it does not.
            return match self.cached.as_ref() {
                Some(entry) => Ok(&entry.buffer),
                None => Err(MediaError::Decoder(
                    "layer composite cache entry missing on hit".to_string(),
                )),
            };
        }
        let buffer = composite_visible(doc)?;
        let snapshot = CacheSnapshot::capture(doc, revision);
        self.cached = Some(CacheEntry { snapshot, buffer });
        match self.cached.as_ref() {
            Some(entry) => Ok(&entry.buffer),
            None => Err(MediaError::Decoder(
                "layer composite cache entry missing after insertion".to_string(),
            )),
        }
    }

    pub fn invalidate(&mut self) {
        self.cached = None;
    }

    pub fn hit_count(&self) -> u64 {
        self.hits
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(width: u32, height: u32) -> crate::types::PsdHeader {
        crate::types::PsdHeader {
            width,
            height,
            channels: 4,
            depth: 8,
            color_mode: 3,
        }
    }

    fn solid(width: u32, height: u32, pixel: [u8; 4]) -> PixelBuffer {
        let mut rgba8 = Vec::new();
        for _ in 0..(width as usize * height as usize) {
            rgba8.extend_from_slice(&pixel);
        }
        PixelBuffer {
            width,
            height,
            rgba8,
        }
    }

    fn layer(
        name: &str,
        top: i32,
        left: i32,
        bottom: i32,
        right: i32,
        pixel: Option<[u8; 4]>,
    ) -> PsdLayer {
        let pixels = pixel.map(|pixel| {
            let width = (right - left).max(0) as u32;
            let height = (bottom - top).max(0) as u32;
            solid(width, height, pixel)
        });
        PsdLayer {
            name: name.to_string(),
            top,
            left,
            bottom,
            right,
            opacity: 255,
            clipping: false,
            blend_mode: PsdBlendMode::Normal,
            visible: true,
            section: PsdLayerSection::Content,
            pixels,
            mask: None,
            raw_effects: None,
        }
    }

    fn doc(width: u32, height: u32, layers: Vec<PsdLayer>) -> PsdDocument {
        PsdDocument {
            header: header(width, height),
            layers,
            composite_preview: None,
            icc_profile: None,
        }
    }

    fn at(buffer: &PixelBuffer, x: usize, y: usize) -> [u8; 4] {
        let base = (y * buffer.width as usize + x) * 4;
        [
            buffer.rgba8[base],
            buffer.rgba8[base + 1],
            buffer.rgba8[base + 2],
            buffer.rgba8[base + 3],
        ]
    }

    fn folder_end(name: &str, blend: PsdBlendMode, opacity: u8, visible: bool) -> PsdLayer {
        let mut end = layer(name, 0, 0, 0, 0, None);
        end.section = PsdLayerSection::OpenFolder;
        end.blend_mode = blend;
        end.opacity = opacity;
        end.visible = visible;
        end
    }

    fn divider(name: &str) -> PsdLayer {
        let mut divider = layer(name, 0, 0, 0, 0, None);
        divider.section = PsdLayerSection::FolderDivider;
        divider
    }

    #[test]
    fn blend_channel_all_modes() {
        let eps: f32 = 1e-6;
        let check = |mode: PsdBlendMode, dst: f32, src: f32, expected: f32| {
            let got = blend_channel(mode, dst, src);
            assert!(
                (got - expected).abs() < eps,
                "{mode:?}({dst}, {src}) = {got}, expected {expected}"
            );
        };
        check(PsdBlendMode::Normal, 0.2, 0.7, 0.7);
        check(PsdBlendMode::PassThrough, 0.2, 0.7, 0.7);
        check(PsdBlendMode::Multiply, 0.5, 0.5, 0.25);
        check(PsdBlendMode::Multiply, 0.8, 0.25, 0.2);
        check(PsdBlendMode::Screen, 0.5, 0.5, 0.75);
        check(PsdBlendMode::Screen, 0.0, 0.3, 0.3);
        check(PsdBlendMode::Overlay, 0.25, 0.5, 0.25);
        check(PsdBlendMode::Overlay, 0.75, 0.5, 0.75);
        check(PsdBlendMode::Overlay, 0.5, 0.5, 0.5);
        check(PsdBlendMode::Darken, 0.3, 0.8, 0.3);
        check(PsdBlendMode::Darken, 0.9, 0.4, 0.4);
        check(PsdBlendMode::Lighten, 0.3, 0.8, 0.8);
        check(PsdBlendMode::Lighten, 0.9, 0.4, 0.9);
        check(PsdBlendMode::ColorDodge, 0.5, 0.5, 1.0);
        check(PsdBlendMode::ColorDodge, 0.25, 0.5, 0.5);
        check(PsdBlendMode::ColorDodge, 0.0, 0.5, 0.0);
        check(PsdBlendMode::ColorDodge, 0.5, 1.0, 1.0);
        check(PsdBlendMode::ColorDodge, 0.9, 0.9, 1.0);
        check(PsdBlendMode::ColorBurn, 0.5, 0.5, 0.0);
        check(PsdBlendMode::ColorBurn, 0.75, 0.5, 0.5);
        check(PsdBlendMode::ColorBurn, 1.0, 0.5, 1.0);
        check(PsdBlendMode::ColorBurn, 0.5, 0.0, 0.0);
        check(PsdBlendMode::ColorBurn, 0.1, 0.9, 0.0);
        check(PsdBlendMode::LinearDodge, 0.2, 0.3, 0.5);
        check(PsdBlendMode::LinearDodge, 0.6, 0.6, 1.0);
        // NaN / out-of-range inputs stay finite and in range.
        assert!(blend_channel(PsdBlendMode::Multiply, f32::NAN, 0.5).is_finite());
        assert_eq!(blend_channel(PsdBlendMode::Multiply, 2.0, 2.0), 1.0);
        assert_eq!(blend_channel(PsdBlendMode::Normal, -1.0, -1.0), 0.0);
    }

    #[test]
    fn composite_single_opaque_layer() {
        let document = doc(1, 1, vec![layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255]))]);
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn invisible_layer_is_excluded() {
        let mut hidden = layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255]));
        hidden.visible = false;
        let document = doc(
            1,
            1,
            vec![layer("blue", 0, 0, 1, 1, Some([0, 0, 255, 255])), hidden],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn passthrough_folder_draws_children_directly() {
        // Child Multiply white over a grey base: direct rendering blends the
        // child against the parent canvas (grey stays grey), unlike an
        // isolated render which would blend against transparency.
        let mut child = layer("white", 0, 0, 1, 1, Some([255, 255, 255, 255]));
        child.blend_mode = PsdBlendMode::Multiply;
        let document = doc(
            1,
            1,
            vec![
                layer("grey", 0, 0, 1, 1, Some([128, 128, 128, 255])),
                divider("folder"),
                child,
                folder_end("folder-end", PsdBlendMode::PassThrough, 255, true),
            ],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [128, 128, 128, 255]);
    }

    #[test]
    fn independent_folder_opacity_and_multiply() {
        // opacity < 255 forces an isolated render: red at half opacity.
        let document = doc(
            1,
            1,
            vec![
                divider("folder"),
                layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255])),
                folder_end("folder-end", PsdBlendMode::Normal, 128, true),
            ],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 128]);

        // Multiply folder merges its isolated white buffer over grey.
        let document = doc(
            1,
            1,
            vec![
                layer("grey", 0, 0, 1, 1, Some([128, 128, 128, 255])),
                divider("folder"),
                layer("white", 0, 0, 1, 1, Some([255, 255, 255, 255])),
                folder_end("folder-end", PsdBlendMode::Multiply, 255, true),
            ],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [128, 128, 128, 255]);
    }

    #[test]
    fn invisible_folder_hides_children() {
        let document = doc(
            1,
            1,
            vec![
                layer("blue", 0, 0, 1, 1, Some([0, 0, 255, 255])),
                divider("folder"),
                layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255])),
                folder_end("folder-end", PsdBlendMode::PassThrough, 255, false),
            ],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [0, 0, 255, 255]);
    }

    #[test]
    fn nested_folder_is_supported() {
        let document = doc(
            1,
            1,
            vec![
                divider("outer"),
                divider("inner"),
                layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255])),
                folder_end("inner-end", PsdBlendMode::PassThrough, 255, true),
                folder_end("outer-end", PsdBlendMode::PassThrough, 255, true),
            ],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn clipping_layer_is_confined_to_base_alpha() {
        let mut base_pixels = solid(2, 1, [255, 0, 0, 255]);
        base_pixels.rgba8[4..8].copy_from_slice(&[0, 0, 0, 0]);
        let mut base = layer("base", 0, 0, 1, 2, None);
        base.pixels = Some(base_pixels);
        let mut clipped = layer("green", 0, 0, 1, 2, Some([0, 255, 0, 255]));
        clipped.clipping = true;
        let document = doc(2, 1, vec![base, clipped]);
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [0, 255, 0, 255]);
        assert_eq!(at(&out, 1, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn clipping_group_hidden_when_base_hidden() {
        let mut base = layer("base", 0, 0, 1, 1, Some([255, 0, 0, 255]));
        base.visible = false;
        let mut clipped = layer("green", 0, 0, 1, 1, Some([0, 255, 0, 255]));
        clipped.clipping = true;
        let document = doc(1, 1, vec![base, clipped]);
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn clipping_to_folder_base() {
        let mut clipped = layer("green", 0, 0, 1, 2, Some([0, 255, 0, 255]));
        clipped.clipping = true;
        // Folder child only covers the left pixel.
        let document = doc(
            2,
            1,
            vec![
                divider("folder"),
                layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255])),
                folder_end("folder-end", PsdBlendMode::PassThrough, 255, true),
                clipped,
            ],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [0, 255, 0, 255]);
        assert_eq!(at(&out, 1, 0), [0, 0, 0, 0]);
    }

    fn masked_layer(mask: PsdLayerMask) -> PsdLayer {
        let mut layer = layer("red", 0, 0, 1, 2, Some([255, 0, 0, 255]));
        layer.mask = Some(mask);
        layer
    }

    #[test]
    fn mask_inside_rect_and_default_color() {
        let mask = PsdLayerMask {
            top: 0,
            left: 0,
            bottom: 1,
            right: 2,
            default_color: 255,
            flags: 0,
            data: vec![255, 0],
        };
        let out = composite_visible(&doc(2, 1, vec![masked_layer(mask)])).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
        assert_eq!(at(&out, 1, 0), [0, 0, 0, 0]);

        // Mask covers only the first pixel; the second uses default_color 0.
        let mask = PsdLayerMask {
            top: 0,
            left: 0,
            bottom: 1,
            right: 1,
            default_color: 0,
            flags: 0,
            data: vec![255],
        };
        let out = composite_visible(&doc(2, 1, vec![masked_layer(mask)])).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
        assert_eq!(at(&out, 1, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn mask_inverted_and_disabled() {
        let mask = PsdLayerMask {
            top: 0,
            left: 0,
            bottom: 1,
            right: 2,
            default_color: 255,
            flags: 0x04,
            data: vec![0, 255],
        };
        let out = composite_visible(&doc(2, 1, vec![masked_layer(mask)])).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
        assert_eq!(at(&out, 1, 0), [0, 0, 0, 0]);

        let mask = PsdLayerMask {
            top: 0,
            left: 0,
            bottom: 1,
            right: 2,
            default_color: 0,
            flags: 0x02,
            data: vec![0, 0],
        };
        let out = composite_visible(&doc(2, 1, vec![masked_layer(mask)])).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
        assert_eq!(at(&out, 1, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn cache_hits_and_recomputes_on_change() {
        let mut cache = LayerCompositeCache::new();
        let document = doc(1, 1, vec![layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255]))]);
        assert_eq!(cache.hit_count(), 0);
        let first = cache.composite(&document, 1).expect("first");
        assert_eq!(at(first, 0, 0), [255, 0, 0, 255]);
        assert_eq!(cache.hit_count(), 0);
        let second = cache.composite(&document, 1).expect("second");
        assert_eq!(at(second, 0, 0), [255, 0, 0, 255]);
        assert_eq!(cache.hit_count(), 1);

        // Revision change recomputes.
        let _ = cache.composite(&document, 2).expect("revision change");
        assert_eq!(cache.hit_count(), 1);

        // Visibility change recomputes and reflects the change.
        let mut changed = document.clone();
        changed.layers[0].visible = false;
        let out = cache.composite(&changed, 2).expect("visibility change");
        assert_eq!(at(out, 0, 0), [0, 0, 0, 0]);
        assert_eq!(cache.hit_count(), 1);

        // invalidate() forces a recompute even with identical input.
        cache.invalidate();
        let _ = cache.composite(&changed, 2).expect("after invalidate");
        assert_eq!(cache.hit_count(), 1);
        let _ = cache.composite(&changed, 2).expect("hit again");
        assert_eq!(cache.hit_count(), 2);
    }

    #[test]
    fn cache_recomputes_when_visual_layer_data_changes() {
        let mut cache = LayerCompositeCache::new();
        let mut document = doc(1, 1, vec![layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255]))]);
        let _ = cache.composite(&document, 7).expect("first");
        let _ = cache.composite(&document, 7).expect("hit");
        assert_eq!(cache.hit_count(), 1);

        // Pixel edits have no revision or control-flag change, but must not
        // return the old red image.
        document.layers[0].pixels.as_mut().expect("pixels").rgba8 = vec![0, 255, 0, 255];
        let out = cache.composite(&document, 7).expect("pixel change");
        assert_eq!(at(out, 0, 0), [0, 255, 0, 255]);
        assert_eq!(cache.hit_count(), 1);

        // Moving the same pixels also invalidates the cached canvas.
        document.layers[0].left = 1;
        document.layers[0].right = 2;
        let out = cache.composite(&document, 7).expect("coordinate change");
        assert_eq!(at(out, 0, 0), [0, 0, 0, 0]);
        assert_eq!(cache.hit_count(), 1);
    }

    #[test]
    fn broken_folder_pair_does_not_panic() {
        // Divider without a matching end marker: children still render.
        let document = doc(
            1,
            1,
            vec![
                divider("orphan"),
                layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255])),
            ],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);

        // Stray end marker alone: nothing drawn, no panic.
        let document = doc(
            1,
            1,
            vec![folder_end("stray", PsdBlendMode::Normal, 255, true)],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [0, 0, 0, 0]);
    }

    #[test]
    fn extreme_mask_coordinates_do_not_panic() {
        let mut masked = layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255]));
        masked.mask = Some(PsdLayerMask {
            top: i32::MIN,
            left: 0,
            bottom: i32::MAX,
            right: 1,
            default_color: 255,
            flags: 0,
            data: vec![0],
        });
        let out = composite_visible(&doc(1, 1, vec![masked])).expect("extreme mask");
        // The row index is far outside the short mask payload, so the default
        // color is used rather than overflowing the coordinate subtraction.
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn negative_coordinates_are_clipped() {
        let document = doc(
            2,
            2,
            vec![layer("red", -1, -1, 1, 1, Some([255, 0, 0, 255]))],
        );
        let out = composite_visible(&document).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
        assert_eq!(at(&out, 1, 0), [0, 0, 0, 0]);
        assert_eq!(at(&out, 0, 1), [0, 0, 0, 0]);
    }

    #[test]
    fn invalid_pixels_are_decoder_errors() {
        let mut bad = layer("bad", 0, 0, 1, 1, Some([255, 0, 0, 255]));
        bad.pixels.as_mut().expect("pixels").rgba8.truncate(2);
        assert!(matches!(
            composite_visible(&doc(1, 1, vec![bad])),
            Err(MediaError::Decoder(_))
        ));

        let mut bad = layer("bad", 0, 0, 1, 1, Some([255, 0, 0, 255]));
        bad.pixels.as_mut().expect("pixels").width = 2;
        assert!(matches!(
            composite_visible(&doc(1, 1, vec![bad])),
            Err(MediaError::Decoder(_))
        ));

        // Zero-size header is rejected by header validation.
        let mut document = doc(1, 1, vec![]);
        document.header.width = 0;
        assert!(composite_visible(&document).is_err());
    }

    #[test]
    fn garbage_raw_effects_do_not_panic() {
        let mut layer = layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255]));
        layer.raw_effects = Some(vec![0xFF; 32]);
        let out = composite_visible(&doc(1, 1, vec![layer])).expect("composite");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn overrides_hide_and_dim_layers_without_mutating_doc() {
        let document = doc(
            1,
            1,
            vec![
                layer("blue", 0, 0, 1, 1, Some([0, 0, 255, 255])),
                layer("red", 0, 0, 1, 1, Some([255, 0, 0, 255])),
            ],
        );
        // Hide the top layer: only blue remains.
        let out = composite_visible_with_overrides(&document, &[(true, 255), (false, 255)])
            .expect("hidden override");
        assert_eq!(at(&out, 0, 0), [0, 0, 255, 255]);
        // Dim the top layer to half opacity over opaque blue.
        let out = composite_visible_with_overrides(&document, &[(true, 255), (true, 128)])
            .expect("dim override");
        assert_eq!(at(&out, 0, 0), [128, 0, 127, 255]);
        // Short override list: layers past the end use their own flags.
        let out = composite_visible_with_overrides(&document, &[(false, 255)]).expect("short");
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
        // The document itself was not mutated.
        assert!(document.layers[0].visible && document.layers[1].visible);
        assert_eq!(document.layers[1].opacity, 255);
    }

    #[test]
    fn large_layer_composites_bit_for_bit() {
        // 256x256 triggers the parallel band path (rows >= 64, pixels >= 65536).
        let document = doc(
            256,
            256,
            vec![layer("red", 0, 0, 256, 256, Some([255, 0, 0, 255]))],
        );
        let out = composite_visible_with_overrides(&document, &[]).expect("parallel composite");
        assert_eq!(out.width, 256);
        assert_eq!(out.height, 256);
        assert_eq!(at(&out, 0, 0), [255, 0, 0, 255]);
        assert_eq!(at(&out, 255, 255), [255, 0, 0, 255]);
        assert_eq!(at(&out, 128, 128), [255, 0, 0, 255]);
    }

    #[test]
    fn parallel_bands_match_serial_for_offset_clipped_layer() {
        let width = 512usize;
        let height = 256usize;
        let mut source = solid(width as u32, height as u32, [0, 0, 0, 0]);
        let mut clip = vec![0.0f32; width * height];
        for y in 0..height {
            for x in 0..width {
                let index = (y * width + x) * 4;
                source.rgba8[index] = (x % 256) as u8;
                source.rgba8[index + 1] = (y % 256) as u8;
                source.rgba8[index + 2] = ((x + y) % 256) as u8;
                source.rgba8[index + 3] = ((x * 3 + y * 5) % 256) as u8;
                clip[y * width + x] = ((x + y) % 17) as f32 / 16.0;
            }
        }
        let mut props = layer("offset", -32, -32, 480, 224, None);
        props.blend_mode = PsdBlendMode::Overlay;
        let initial = solid(width as u32, height as u32, [20, 40, 60, 255]);
        let mut actual = initial.clone();
        let mut expected = initial;
        draw_buffer_parallel(
            &mut actual,
            &source,
            -32,
            -32,
            &props,
            173,
            Some(clip.as_slice()),
        )
        .expect("parallel offset layer");

        // Reference the same per-pixel operation in serial row order. This
        // specifically catches band-origin and clipped-source indexing bugs.
        for sy in 0..source.height as usize {
            let canvas_y = -32_i64 + sy as i64;
            if canvas_y < 0 || canvas_y >= height as i64 {
                continue;
            }
            for sx in 0..source.width as usize {
                let canvas_x = -32_i64 + sx as i64;
                if canvas_x < 0 || canvas_x >= width as i64 {
                    continue;
                }
                let dst_index = (canvas_y as usize * width + canvas_x as usize) * 4;
                draw_one_pixel(
                    &mut expected.rgba8[dst_index..dst_index + 4],
                    &PixelDraw {
                        src: &source,
                        sx,
                        sy,
                        canvas_x,
                        canvas_y,
                        dst_width: width,
                        props: &props,
                        opacity: 173,
                        clip: Some(clip.as_slice()),
                    },
                )
                .expect("serial offset layer");
            }
        }
        assert_eq!(actual.width, expected.width);
        assert_eq!(actual.height, expected.height);
        assert_eq!(actual.rgba8, expected.rgba8);
    }

    #[test]
    fn prepared_composite_matches_uncached_for_every_override_set() {
        // Layer 1 carries (empty) raw effects, so it is processed into an
        // owned buffer and cached by PreparedPsd; layer 2 clips to it so the
        // cached path is exercised for both plain and clipping-base draws.
        let base = layer("base", 0, 0, 8, 8, Some([10, 20, 30, 255]));
        let mut fx = layer("fx", 1, 1, 7, 7, Some([200, 100, 50, 180]));
        fx.raw_effects = Some(vec![0; 8]);
        let mut clipped = layer("clipped", 0, 0, 8, 8, Some([0, 255, 0, 128]));
        clipped.clipping = true;
        let document = doc(8, 8, vec![base, fx, clipped]);
        let prepared = PreparedPsd::new(document.clone());
        assert_eq!(prepared.cached_effect_layers(), 1);
        for overrides in [
            vec![],
            vec![(true, 255), (true, 255), (true, 255)],
            vec![(true, 255), (true, 64), (true, 200)],
            vec![(true, 255), (false, 64), (true, 200)],
            vec![(false, 255), (true, 1), (true, 0)],
        ] {
            let expected = composite_visible_with_overrides(&document, &overrides).unwrap();
            let actual = composite_prepared_with_overrides(&prepared, &overrides).unwrap();
            assert_eq!(actual.rgba8, expected.rgba8, "overrides {overrides:?}");
        }
    }
}
