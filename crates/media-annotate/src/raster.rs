//! Software rasterization of annotation documents into RGBA8 layers
//! plus straight-alpha source-over compositing.
//!
//! Text uses a pure-Rust embedded 5x7 bitmap font (no OS font
//! dependency): each glyph is 5 columns wide and 7 rows tall, one bit
//! per pixel, stored in [`GLYPHS`] indexed by `byte - 0x20` for every
//! ASCII byte `0x20..=0x7E`. Any other character uses a rectangular
//! outline fallback glyph.
//!
//! Text metrics (deterministic): the character advance is
//! `6 * scale` pixels (5 glyph columns + 1 spacing column) and the
//! line advance is `8 * scale` pixels (7 glyph rows + 1 spacing row).
//! `scale` is the integer pixel scale derived from the requested pixel
//! height (see [`draw_text`]).

use viewer_core::annotation::{AnnotationDoc, AnnotationItem, AnnotationKind};
use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;

use crate::tools::AnnotationStyle;

/// 5x7 bitmap glyphs for ASCII `0x20..=0x7E`, in byte order.
/// Each entry is 7 rows, top first; bit `4 - column` (value `1 << (4 - column)`)
/// is set when the pixel at that column is filled.
const GLYPHS: [[u8; 7]; 95] = [
    // 0x20 space
    [0, 0, 0, 0, 0, 0, 0],
    // 0x21 !
    [4, 4, 4, 4, 4, 0, 4],
    // 0x22 "
    [9, 9, 9, 0, 0, 0, 0],
    // 0x23 #
    [10, 10, 31, 10, 31, 10, 10],
    // 0x24 $
    [4, 15, 20, 14, 5, 30, 4],
    // 0x25 %
    [25, 26, 2, 4, 8, 11, 19],
    // 0x26 &
    [14, 17, 16, 8, 21, 18, 13],
    // 0x27 '
    [4, 4, 8, 0, 0, 0, 0],
    // 0x28 (
    [2, 4, 8, 8, 8, 4, 2],
    // 0x29 )
    [8, 4, 2, 2, 2, 4, 8],
    // 0x2A *
    [0, 4, 21, 14, 21, 4, 0],
    // 0x2B +
    [0, 4, 4, 14, 4, 4, 0],
    // 0x2C ,
    [0, 0, 0, 0, 4, 4, 8],
    // 0x2D -
    [0, 0, 0, 14, 0, 0, 0],
    // 0x2E .
    [0, 0, 0, 0, 0, 4, 4],
    // 0x2F /
    [1, 2, 4, 8, 16, 16, 16],
    // 0x30 0
    [14, 17, 19, 21, 25, 17, 14],
    // 0x31 1
    [4, 12, 4, 4, 4, 4, 14],
    // 0x32 2
    [14, 17, 1, 2, 4, 8, 31],
    // 0x33 3
    [31, 2, 4, 2, 1, 17, 14],
    // 0x34 4
    [2, 6, 10, 18, 31, 2, 2],
    // 0x35 5
    [31, 16, 30, 1, 1, 17, 14],
    // 0x36 6
    [6, 8, 16, 30, 17, 17, 14],
    // 0x37 7
    [31, 1, 2, 4, 8, 8, 8],
    // 0x38 8
    [14, 17, 17, 14, 17, 17, 14],
    // 0x39 9
    [14, 17, 17, 15, 1, 2, 12],
    // 0x3A :
    [0, 4, 4, 0, 4, 4, 0],
    // 0x3B ;
    [0, 4, 4, 0, 4, 4, 8],
    // 0x3C <
    [2, 4, 8, 16, 8, 4, 2],
    // 0x3D =
    [0, 0, 14, 0, 14, 0, 0],
    // 0x3E >
    [8, 4, 2, 1, 2, 4, 8],
    // 0x3F ?
    [14, 17, 1, 6, 4, 0, 4],
    // 0x40 @
    [14, 17, 23, 20, 14, 16, 14],
    // 0x41 A
    [14, 17, 17, 31, 17, 17, 17],
    // 0x42 B
    [30, 17, 17, 30, 17, 17, 30],
    // 0x43 C
    [14, 17, 16, 16, 16, 17, 14],
    // 0x44 D
    [28, 18, 17, 17, 17, 18, 28],
    // 0x45 E
    [31, 16, 16, 30, 16, 16, 31],
    // 0x46 F
    [31, 16, 16, 30, 16, 16, 16],
    // 0x47 G
    [14, 17, 16, 23, 17, 17, 15],
    // 0x48 H
    [17, 17, 17, 31, 17, 17, 17],
    // 0x49 I
    [14, 4, 4, 4, 4, 4, 14],
    // 0x4A J
    [6, 2, 2, 2, 2, 18, 12],
    // 0x4B K
    [17, 18, 20, 24, 20, 18, 17],
    // 0x4C L
    [16, 16, 16, 16, 16, 16, 31],
    // 0x4D M
    [17, 27, 21, 21, 17, 17, 17],
    // 0x4E N
    [17, 25, 21, 19, 17, 17, 17],
    // 0x4F O
    [14, 17, 17, 17, 17, 17, 14],
    // 0x50 P
    [30, 17, 17, 30, 16, 16, 16],
    // 0x51 Q
    [14, 17, 17, 17, 21, 18, 13],
    // 0x52 R
    [30, 17, 17, 30, 20, 18, 17],
    // 0x53 S
    [15, 16, 16, 14, 1, 1, 30],
    // 0x54 T
    [31, 4, 4, 4, 4, 4, 4],
    // 0x55 U
    [17, 17, 17, 17, 17, 17, 14],
    // 0x56 V
    [17, 17, 17, 17, 17, 10, 4],
    // 0x57 W
    [17, 17, 17, 21, 21, 21, 10],
    // 0x58 X
    [17, 10, 4, 4, 4, 10, 17],
    // 0x59 Y
    [17, 17, 10, 4, 4, 4, 4],
    // 0x5A Z
    [31, 1, 2, 4, 8, 16, 31],
    // 0x5B [
    [6, 4, 4, 4, 4, 4, 6],
    // 0x5C backslash
    [16, 16, 8, 4, 2, 1, 1],
    // 0x5D ]
    [12, 4, 4, 4, 4, 4, 12],
    // 0x5E ^
    [4, 10, 17, 0, 0, 0, 0],
    // 0x5F _
    [0, 0, 0, 0, 0, 0, 31],
    // 0x60 `
    [4, 4, 8, 0, 0, 0, 0],
    // 0x61 a
    [0, 0, 14, 1, 15, 17, 15],
    // 0x62 b
    [16, 16, 30, 17, 17, 17, 30],
    // 0x63 c
    [0, 0, 14, 17, 16, 17, 14],
    // 0x64 d
    [1, 1, 15, 17, 17, 17, 15],
    // 0x65 e
    [0, 0, 14, 17, 31, 16, 14],
    // 0x66 f
    [4, 4, 14, 4, 4, 4, 4],
    // 0x67 g
    [0, 15, 17, 17, 15, 1, 14],
    // 0x68 h
    [16, 16, 30, 17, 17, 17, 17],
    // 0x69 i
    [4, 0, 12, 4, 4, 4, 14],
    // 0x6A j
    [2, 0, 6, 2, 2, 2, 12],
    // 0x6B k
    [16, 16, 18, 20, 24, 20, 18],
    // 0x6C l
    [12, 4, 4, 4, 4, 4, 14],
    // 0x6D m
    [0, 0, 26, 21, 21, 21, 21],
    // 0x6E n
    [0, 0, 30, 17, 17, 17, 17],
    // 0x6F o
    [0, 0, 14, 17, 17, 17, 14],
    // 0x70 p
    [0, 0, 30, 17, 17, 30, 16],
    // 0x71 q
    [0, 0, 15, 17, 17, 15, 1],
    // 0x72 r
    [0, 0, 22, 25, 16, 16, 16],
    // 0x73 s
    [0, 0, 15, 16, 14, 1, 30],
    // 0x74 t
    [4, 4, 14, 4, 4, 4, 10],
    // 0x75 u
    [0, 0, 17, 17, 17, 19, 13],
    // 0x76 v
    [0, 0, 17, 17, 17, 10, 4],
    // 0x77 w
    [0, 0, 17, 17, 21, 21, 10],
    // 0x78 x
    [0, 0, 17, 10, 4, 10, 17],
    // 0x79 y
    [0, 0, 17, 17, 15, 1, 14],
    // 0x7A z
    [0, 0, 31, 2, 4, 8, 31],
    // 0x7B {
    [4, 4, 4, 8, 4, 4, 4],
    // 0x7C |
    [4, 4, 4, 4, 4, 4, 4],
    // 0x7D }
    [4, 4, 4, 2, 4, 4, 4],
    // 0x7E ~
    [0, 0, 9, 2, 0, 0, 0],
];

/// Rectangular outline used for every character outside ASCII
/// `0x20..=0x7E` (including non-ASCII characters and control codes).
const FALLBACK_GLYPH: [u8; 7] = [31, 17, 17, 17, 17, 17, 31];

fn annotation_error(message: impl Into<String>) -> MediaError {
    MediaError::Annotation(message.into())
}

fn expected_rgba_len(width: u32, height: u32) -> Result<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            annotation_error(format!(
                "pixel dimensions {width}x{height} overflow the RGBA8 buffer size calculation"
            ))
        })
}

fn validate_pixel_buffer(buffer: &PixelBuffer, label: &str) -> Result<usize> {
    if buffer.width == 0 || buffer.height == 0 {
        return Err(annotation_error(format!(
            "{label}: pixel dimensions must be greater than 0 (got {}x{})",
            buffer.width, buffer.height
        )));
    }
    let expected = expected_rgba_len(buffer.width, buffer.height)?;
    if buffer.rgba8.len() != expected {
        return Err(annotation_error(format!(
            "{label}: expected {expected} bytes for {}x{} RGBA8, got {}",
            buffer.width,
            buffer.height,
            buffer.rgba8.len()
        )));
    }
    Ok(expected)
}

fn round_clamp_u8(value: f32) -> u8 {
    value.round().clamp(0.0, 255.0) as u8
}

/// Straight-alpha source-over blend of `src` over `dst`, in place.
fn source_over(dst: &mut [u8; 4], src: [u8; 4]) {
    let sa = f32::from(src[3]) / 255.0;
    let da = f32::from(dst[3]) / 255.0;
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 0.0 {
        *dst = [0, 0, 0, 0];
        return;
    }
    for channel in 0..3 {
        let blended =
            (f32::from(src[channel]) * sa + f32::from(dst[channel]) * da * (1.0 - sa)) / out_a;
        dst[channel] = round_clamp_u8(blended);
    }
    dst[3] = round_clamp_u8(out_a * 255.0);
}

fn blend_pixel(buffer: &mut PixelBuffer, x: u32, y: u32, src: [u8; 4]) {
    let index = (y as usize * buffer.width as usize + x as usize) * 4;
    if index + 4 > buffer.rgba8.len() {
        return;
    }
    let mut pixel = [
        buffer.rgba8[index],
        buffer.rgba8[index + 1],
        buffer.rgba8[index + 2],
        buffer.rgba8[index + 3],
    ];
    source_over(&mut pixel, src);
    buffer.rgba8[index..index + 4].copy_from_slice(&pixel);
}

/// Inclusive, buffer-clipped axis range for a floored/ceiled float span.
fn axis_range(lo: f32, hi: f32, dimension: u32) -> Option<(u32, u32)> {
    if dimension == 0 || hi < 0.0 || lo >= dimension as f32 {
        return None;
    }
    let last = (dimension - 1) as f32;
    let start = lo.clamp(0.0, last) as u32;
    let end = hi.clamp(0.0, last) as u32;
    if start > end {
        None
    } else {
        Some((start, end))
    }
}

fn draw_circle(buffer: &mut PixelBuffer, center: (f32, f32), radius: f32, color: [u8; 4]) {
    if !radius.is_finite() || radius < 0.0 {
        return;
    }
    let Some((x_start, x_end)) = axis_range(center.0 - radius, center.0 + radius, buffer.width)
    else {
        return;
    };
    let Some((y_start, y_end)) = axis_range(center.1 - radius, center.1 + radius, buffer.height)
    else {
        return;
    };
    let radius_sq = radius * radius;
    let aa_width = if radius > 0.85 { 0.85_f32 } else { 0.0_f32 };
    let inner = (radius - aa_width).max(0.0);
    for y in y_start..=y_end {
        for x in x_start..=x_end {
            let dx = x as f32 - center.0;
            let dy = y as f32 - center.1;
            let dist_sq = dx * dx + dy * dy;
            if dist_sq <= radius_sq {
                let coverage = if aa_width <= 0.0 {
                    1.0
                } else {
                    let dist = dist_sq.sqrt();
                    if dist <= inner {
                        1.0
                    } else {
                        ((radius - dist) / aa_width).clamp(0.0, 1.0)
                    }
                };
                if coverage > 0.0 {
                    let mut src = color;
                    src[3] = round_clamp_u8(f32::from(color[3]) * coverage);
                    blend_pixel(buffer, x, y, src);
                }
            }
        }
    }
}

fn draw_capsule_segment(
    buffer: &mut PixelBuffer,
    from: (f32, f32),
    to: (f32, f32),
    radius: f32,
    color: [u8; 4],
) {
    if !radius.is_finite() || radius < 0.0 {
        return;
    }
    let min_x = from.0.min(to.0) - radius;
    let max_x = from.0.max(to.0) + radius;
    let min_y = from.1.min(to.1) - radius;
    let max_y = from.1.max(to.1) + radius;
    let Some((x_start, x_end)) = axis_range(min_x.floor(), max_x.ceil(), buffer.width) else {
        return;
    };
    let Some((y_start, y_end)) = axis_range(min_y.floor(), max_y.ceil(), buffer.height) else {
        return;
    };
    let dx = to.0 - from.0;
    let dy = to.1 - from.1;
    let length_sq = dx * dx + dy * dy;
    let radius_sq = radius * radius;
    let aa_width = if radius > 0.85 { 0.85_f32 } else { 0.0_f32 };
    let inner = (radius - aa_width).max(0.0);
    for y in y_start..=y_end {
        for x in x_start..=x_end {
            let (closest_x, closest_y) = if length_sq <= 0.0 {
                from
            } else {
                let t = (((x as f32 - from.0) * dx + (y as f32 - from.1) * dy) / length_sq)
                    .clamp(0.0, 1.0);
                (from.0 + t * dx, from.1 + t * dy)
            };
            let offset_x = x as f32 - closest_x;
            let offset_y = y as f32 - closest_y;
            let dist_sq = offset_x * offset_x + offset_y * offset_y;
            if dist_sq <= radius_sq {
                let coverage = if aa_width <= 0.0 {
                    1.0
                } else {
                    let dist = dist_sq.sqrt();
                    if dist <= inner {
                        1.0
                    } else {
                        ((radius - dist) / aa_width).clamp(0.0, 1.0)
                    }
                };
                if coverage > 0.0 {
                    let mut src = color;
                    src[3] = round_clamp_u8(f32::from(color[3]) * coverage);
                    blend_pixel(buffer, x, y, src);
                }
            }
        }
    }
}

fn sanitize(value: f32) -> f32 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

fn map_normalized(value: f32, dimension: u32) -> f32 {
    sanitize(value) * dimension.saturating_sub(1) as f32
}

/// Centripetal Catmull-Rom spline subdivision (alpha = 0.5) so exported strokes
/// match smooth on-screen curves without overshoot or corner-cutting.
fn catmull_rom_subdivide(pts: &[(f32, f32)]) -> Vec<(f32, f32)> {
    if pts.len() < 3 {
        return pts.to_vec();
    }
    let mut out = Vec::with_capacity(pts.len() * 4);
    out.push(pts[0]);
    for i in 0..pts.len() - 1 {
        let p0 = if i == 0 {
            (2.0 * pts[0].0 - pts[1].0, 2.0 * pts[0].1 - pts[1].1)
        } else {
            pts[i - 1]
        };
        let p1 = pts[i];
        let p2 = pts[i + 1];
        let p3 = if i + 2 >= pts.len() {
            (
                2.0 * pts[pts.len() - 1].0 - pts[pts.len() - 2].0,
                2.0 * pts[pts.len() - 1].1 - pts[pts.len() - 2].1,
            )
        } else {
            pts[i + 2]
        };
        let chord = ((p2.0 - p1.0).hypot(p2.1 - p1.1)).max(0.001);
        let steps = ((chord / 3.0).ceil() as usize).clamp(2, 8);
        let dt = |a: (f32, f32), b: (f32, f32)| -> f32 {
            let d = (b.0 - a.0).hypot(b.1 - a.1);
            d.sqrt().max(1e-4)
        };
        let t0 = 0.0_f32;
        let t1 = t0 + dt(p0, p1);
        let t2 = t1 + dt(p1, p2);
        let t3 = t2 + dt(p2, p3);
        let lerp_pt = |a: (f32, f32), b: (f32, f32), ta: f32, tb: f32, t: f32| -> (f32, f32) {
            let denom = (tb - ta).max(1e-5);
            let w1 = (tb - t) / denom;
            let w2 = (t - ta) / denom;
            (w1 * a.0 + w2 * b.0, w1 * a.1 + w2 * b.1)
        };
        for step in 1..=steps {
            let t = t1 + (t2 - t1) * (step as f32 / steps as f32);
            let a1 = lerp_pt(p0, p1, t0, t1, t);
            let a2 = lerp_pt(p1, p2, t1, t2, t);
            let a3 = lerp_pt(p2, p3, t2, t3, t);
            let b1 = lerp_pt(a1, a2, t0, t2, t);
            let b2 = lerp_pt(a2, a3, t1, t3, t);
            out.push(lerp_pt(b1, b2, t1, t2, t));
        }
    }
    out
}

fn draw_stroke(buffer: &mut PixelBuffer, item: &AnnotationItem, points: &[[f32; 2]]) {
    let style = AnnotationStyle::from_item(item);
    let max_dimension = buffer.width.max(buffer.height).max(1) as f32;
    let mut scaled = style.stroke_width * (buffer.height as f32 / 1080.0);
    if !scaled.is_finite() {
        scaled = max_dimension;
    }
    scaled = scaled.max(1.0).min(max_dimension);
    let radius = scaled * 0.5;
    let mapped: Vec<(f32, f32)> = points
        .iter()
        .map(|point| {
            (
                map_normalized(point[0], buffer.width),
                map_normalized(point[1], buffer.height),
            )
        })
        .collect();
    let smooth = catmull_rom_subdivide(&mapped);
    let paint = |buf: &mut PixelBuffer, r: f32, col: [u8; 4]| match smooth.len() {
        0 => {}
        1 => draw_circle(buf, smooth[0], r, col),
        _ => {
            for pair in smooth.windows(2) {
                draw_capsule_segment(buf, pair[0], pair[1], r, col);
            }
        }
    };
    if style.outline {
        let outline_pad = (scaled * 0.35).clamp(1.25, 3.5);
        paint(buffer, radius + outline_pad, style.outline_color());
    }
    paint(buffer, radius, style.color);
}

fn glyph_for(character: char) -> [u8; 7] {
    let code = character as u32;
    if (0x20..=0x7E).contains(&code) {
        GLYPHS[(code - 0x20) as usize]
    } else {
        FALLBACK_GLYPH
    }
}

fn fill_rect(buffer: &mut PixelBuffer, x: i64, y: i64, width: i64, height: i64, color: [u8; 4]) {
    if width <= 0 || height <= 0 {
        return;
    }
    let x_start = x.max(0);
    let y_start = y.max(0);
    let x_end = x.saturating_add(width).min(buffer.width as i64);
    let y_end = y.saturating_add(height).min(buffer.height as i64);
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    for yy in y_start..y_end {
        for xx in x_start..x_end {
            blend_pixel(buffer, xx as u32, yy as u32, color);
        }
    }
}

fn draw_text(
    buffer: &mut PixelBuffer,
    item: &AnnotationItem,
    position: [f32; 2],
    text: &str,
    font_size: Option<f32>,
) {
    let style = AnnotationStyle::from_item(item);
    let px_height = match font_size {
        Some(size) if size.is_finite() && size > 0.0 => size,
        _ => (buffer.height as f32 * 0.03).clamp(14.0, 48.0),
    };
    // Integer scale from the pixel height; clamped to the larger buffer
    // dimension so an extreme font size cannot cause unbounded work.
    let raw_scale = ((px_height / 7.0).round() as u32).max(1);
    let scale = raw_scale.min(buffer.width.max(buffer.height).max(1));
    let scale_i64 = scale as i64;
    // Character advance: 5 glyph columns + 1 spacing column.
    let char_advance = 6 * scale_i64;
    // Line advance: 7 glyph rows + 1 spacing row (at least 7 * scale).
    let line_advance = 8 * scale_i64;
    let origin_x = map_normalized(position[0], buffer.width) as i64;
    let origin_y = map_normalized(position[1], buffer.height) as i64;

    let paint_pass = |buf: &mut PixelBuffer, ox: i64, oy: i64, col: [u8; 4]| {
        for (line_index, line) in text.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            let mut cursor_x = origin_x.saturating_add(ox);
            let cursor_y = origin_y
                .saturating_add(oy)
                .saturating_add(line_index as i64 * line_advance);
            for character in line.chars() {
                let glyph = glyph_for(character);
                for (row, bits) in glyph.iter().enumerate() {
                    for column in 0..5 {
                        if bits & (1 << (4 - column)) != 0 {
                            fill_rect(
                                buf,
                                cursor_x.saturating_add(column as i64 * scale_i64),
                                cursor_y.saturating_add(row as i64 * scale_i64),
                                scale_i64,
                                scale_i64,
                                col,
                            );
                        }
                    }
                }
                cursor_x = cursor_x.saturating_add(char_advance);
            }
        }
    };
    if style.outline {
        let d = (scale_i64 / 2).max(1);
        let outline_col = style.outline_color();
        for (dx, dy) in [
            (-d, 0),
            (d, 0),
            (0, -d),
            (0, d),
            (-d, -d),
            (d, -d),
            (-d, d),
            (d, d),
        ] {
            paint_pass(buffer, dx, dy, outline_col);
        }
    }
    paint_pass(buffer, 0, 0, style.color);
}

/// Renders every item whose inclusive frame range contains `frame`, in
/// document order, onto a fully transparent RGBA8 layer of exactly
/// `width * height * 4` bytes.
///
/// Normalized coordinates map to `x = nx * (width - 1)` and
/// `y = ny * (height - 1)` (with the `width - 1` / `height - 1`
/// terms saturated at zero). Zero dimensions and overflowing sizes are
/// reported as [`MediaError::Annotation`], as is an invalid document.
pub fn render_annotation_layer(
    doc: &AnnotationDoc,
    frame: u64,
    width: u32,
    height: u32,
) -> Result<PixelBuffer> {
    if width == 0 || height == 0 {
        return Err(annotation_error(format!(
            "render_annotation_layer: dimensions must be greater than 0 (got {width}x{height})"
        )));
    }
    doc.validate()?;
    let byte_len = expected_rgba_len(width, height)?;
    let mut buffer = PixelBuffer {
        width,
        height,
        rgba8: vec![0; byte_len],
    };
    for item in doc.items_for_frame(frame) {
        match &item.kind {
            AnnotationKind::Stroke { points } => draw_stroke(&mut buffer, item, points),
            AnnotationKind::Text {
                position,
                text,
                font_size,
            } => draw_text(&mut buffer, item, *position, text, *font_size),
        }
    }
    Ok(buffer)
}

/// Renders only pen-stroke items for `frame` onto a transparent RGBA8 layer.
pub fn render_stroke_layer(
    doc: &AnnotationDoc,
    frame: u64,
    width: u32,
    height: u32,
) -> Result<PixelBuffer> {
    if width == 0 || height == 0 {
        return Err(annotation_error(format!(
            "render_stroke_layer: dimensions must be greater than 0 (got {width}x{height})"
        )));
    }
    doc.validate()?;
    let byte_len = expected_rgba_len(width, height)?;
    let mut buffer = PixelBuffer {
        width,
        height,
        rgba8: vec![0; byte_len],
    };
    for item in doc.items_for_frame(frame) {
        if let AnnotationKind::Stroke { points } = &item.kind {
            draw_stroke(&mut buffer, item, points);
        }
    }
    Ok(buffer)
}

/// Renders only text items for `frame` onto a transparent RGBA8 layer.
pub fn render_text_layer(
    doc: &AnnotationDoc,
    frame: u64,
    width: u32,
    height: u32,
) -> Result<PixelBuffer> {
    if width == 0 || height == 0 {
        return Err(annotation_error(format!(
            "render_text_layer: dimensions must be greater than 0 (got {width}x{height})"
        )));
    }
    doc.validate()?;
    let byte_len = expected_rgba_len(width, height)?;
    let mut buffer = PixelBuffer {
        width,
        height,
        rgba8: vec![0; byte_len],
    };
    for item in doc.items_for_frame(frame) {
        if let AnnotationKind::Text {
            position,
            text,
            font_size,
        } = &item.kind
        {
            draw_text(&mut buffer, item, *position, text, *font_size);
        }
    }
    Ok(buffer)
}

/// Composites `overlay` over `base` with straight-alpha source-over
/// blending, returning a new buffer and leaving both inputs unchanged.
///
/// Both buffers must have nonzero dimensions, exact RGBA payload
/// lengths, and matching dimensions; violations are reported as
/// [`MediaError::Annotation`].
pub fn composite_over(base: &PixelBuffer, overlay: &PixelBuffer) -> Result<PixelBuffer> {
    validate_pixel_buffer(base, "composite_over base")?;
    validate_pixel_buffer(overlay, "composite_over overlay")?;
    if base.width != overlay.width || base.height != overlay.height {
        return Err(annotation_error(format!(
            "composite_over: dimension mismatch: base {}x{} vs overlay {}x{}",
            base.width, base.height, overlay.width, overlay.height
        )));
    }
    let mut rgba8 = Vec::with_capacity(base.rgba8.len());
    for (dst, src) in base
        .rgba8
        .as_chunks::<4>()
        .0
        .iter()
        .zip(overlay.rgba8.as_chunks::<4>().0.iter())
    {
        let mut pixel = [dst[0], dst[1], dst[2], dst[3]];
        source_over(&mut pixel, [src[0], src[1], src[2], src[3]]);
        rgba8.extend_from_slice(&pixel);
    }
    Ok(PixelBuffer {
        width: base.width,
        height: base.height,
        rgba8,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{PenTool, TextTool};
    use viewer_core::annotation::AnnotationItem;

    fn red_style() -> AnnotationStyle {
        AnnotationStyle {
            color: [255, 0, 0, 255],
            stroke_width: 3.0,
            ..AnnotationStyle::default()
        }
    }

    fn pixel(buffer: &PixelBuffer, x: u32, y: u32) -> [u8; 4] {
        let index = (y as usize * buffer.width as usize + x as usize) * 4;
        [
            buffer.rgba8[index],
            buffer.rgba8[index + 1],
            buffer.rgba8[index + 2],
            buffer.rgba8[index + 3],
        ]
    }

    fn doc_with_stroke(points: Vec<[f32; 2]>, start: u64, end: u64) -> AnnotationDoc {
        let mut doc = AnnotationDoc::new();
        doc.add_item(
            PenTool
                .build_stroke(points, start, end, &red_style())
                .unwrap(),
        )
        .unwrap();
        doc
    }

    fn doc_with_text(
        text: &str,
        position: [f32; 2],
        font_size: Option<f32>,
        start: u64,
        end: u64,
    ) -> AnnotationDoc {
        let mut doc = AnnotationDoc::new();
        doc.add_item(
            TextTool
                .build_text(position, text, font_size, start, end, &red_style())
                .unwrap(),
        )
        .unwrap();
        doc
    }

    #[test]
    fn empty_doc_renders_transparent_layer() {
        let layer = render_annotation_layer(&AnnotationDoc::new(), 0, 4, 3).unwrap();
        assert_eq!(layer.width, 4);
        assert_eq!(layer.height, 3);
        assert_eq!(layer.rgba8.len(), 4 * 3 * 4);
        assert!(layer.rgba8.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn zero_dimensions_are_annotation_errors() {
        let doc = AnnotationDoc::new();
        for (width, height) in [(0, 10), (10, 0), (0, 0)] {
            let error = render_annotation_layer(&doc, 0, width, height).unwrap_err();
            assert!(
                matches!(error, MediaError::Annotation(_)),
                "got {error:?} for {width}x{height}"
            );
        }
    }

    #[test]
    fn invalid_doc_is_rejected() {
        let mut doc = AnnotationDoc::new();
        doc.items.push(AnnotationItem {
            kind: AnnotationKind::Stroke {
                points: vec![[1.5, 0.0]],
            },
            start: 0,
            end: 0,
            schema_version: 1,
            extensions: Default::default(),
        });
        let error = render_annotation_layer(&doc, 0, 8, 8).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
    }

    #[test]
    fn only_requested_frame_renders() {
        let mut doc = doc_with_stroke(vec![[0.5, 0.5]], 0, 0);
        doc.add_item(
            TextTool
                .build_text([0.0, 0.0], "X", Some(14.0), 1, 1, &red_style())
                .unwrap(),
        )
        .unwrap();

        let frame0 = render_annotation_layer(&doc, 0, 21, 21).unwrap();
        assert_eq!(pixel(&frame0, 10, 10), [255, 0, 0, 255]);
        assert_eq!(pixel(&frame0, 0, 0), [0, 0, 0, 0], "text is frame 1 only");

        let frame1 = render_annotation_layer(&doc, 1, 21, 21).unwrap();
        assert_eq!(
            pixel(&frame1, 10, 10),
            [0, 0, 0, 0],
            "stroke is frame 0 only"
        );
        assert!(
            frame1.rgba8.iter().any(|byte| *byte != 0),
            "text should draw on frame 1"
        );

        let frame2 = render_annotation_layer(&doc, 2, 21, 21).unwrap();
        assert!(frame2.rgba8.iter().all(|byte| *byte == 0));
    }

    #[test]
    fn single_point_is_a_circle() {
        let doc = doc_with_stroke(vec![[0.5, 0.5]], 0, 0);
        let layer = render_annotation_layer(&doc, 0, 21, 21).unwrap();
        // Scaled width is max(1.0) here, so radius 0.5 covers only the
        // exact centre pixel.
        assert_eq!(pixel(&layer, 10, 10), [255, 0, 0, 255]);
        assert_eq!(pixel(&layer, 11, 10), [0, 0, 0, 0]);
        assert_eq!(pixel(&layer, 10, 11), [0, 0, 0, 0]);
    }

    #[test]
    fn capsule_segment_draws_across() {
        let doc = doc_with_stroke(vec![[0.0, 0.5], [1.0, 0.5]], 0, 0);
        let layer = render_annotation_layer(&doc, 0, 21, 11).unwrap();
        for x in 0..21 {
            assert_eq!(pixel(&layer, x, 5), [255, 0, 0, 255], "centre row x={x}");
        }
        assert_eq!(pixel(&layer, 10, 0), [0, 0, 0, 0]);
        assert_eq!(pixel(&layer, 10, 10), [0, 0, 0, 0]);
    }

    #[test]
    fn diagonal_and_corner_strokes_clip_safely() {
        let doc = doc_with_stroke(vec![[0.0, 0.0], [1.0, 1.0]], 0, 0);
        let layer = render_annotation_layer(&doc, 0, 21, 21).unwrap();
        assert_eq!(pixel(&layer, 0, 0), [255, 0, 0, 255]);
        assert_eq!(pixel(&layer, 20, 20), [255, 0, 0, 255]);
        // A corner-only stroke must not panic or wrap.
        let corner = doc_with_stroke(vec![[0.0, 0.0]], 0, 0);
        let layer = render_annotation_layer(&corner, 0, 5, 5).unwrap();
        assert_eq!(pixel(&layer, 0, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn overlapping_translucent_strokes_composite() {
        let translucent = AnnotationStyle {
            color: [255, 0, 0, 128],
            stroke_width: 3.0,
            ..AnnotationStyle::default()
        };
        let mut doc = AnnotationDoc::new();
        doc.add_item(
            PenTool
                .build_stroke(vec![[0.5, 0.5]], 0, 0, &translucent)
                .unwrap(),
        )
        .unwrap();
        doc.add_item(
            PenTool
                .build_stroke(vec![[0.5, 0.5]], 0, 0, &translucent)
                .unwrap(),
        )
        .unwrap();
        let layer = render_annotation_layer(&doc, 0, 21, 21).unwrap();
        // Two half-alpha reds over transparent: alpha 128 + 128*(127/255)
        // rounds to 192, colour stays pure red.
        assert_eq!(pixel(&layer, 10, 10), [255, 0, 0, 192]);
    }

    #[test]
    fn every_ascii_glyph_is_available() {
        assert_eq!(GLYPHS.len(), 95);
        for byte in 0x20u8..=0x7E {
            let glyph = glyph_for(char::from(byte));
            if byte == 0x20 {
                assert!(glyph.iter().all(|row| *row == 0), "space must be blank");
            } else {
                assert!(
                    glyph.iter().any(|row| *row != 0),
                    "glyph for {byte:#04x} must have pixels"
                );
            }
        }
    }

    #[test]
    fn non_ascii_uses_rectangular_fallback() {
        for character in ['é', '日', '\u{1}', '\t'] {
            let glyph = glyph_for(character);
            assert_eq!(glyph, FALLBACK_GLYPH, "fallback for {character:?}");
            assert_ne!(glyph[0], 0);
            assert_ne!(glyph[6], 0);
            // Outline only: interior rows have edge pixels, not a full row.
            assert_eq!(glyph[3], 0b10001);
        }
        let doc = doc_with_text("é日", [0.0, 0.0], Some(14.0), 0, 0);
        let layer = render_annotation_layer(&doc, 0, 40, 20).unwrap();
        assert!(layer.rgba8.iter().any(|byte| *byte != 0));
    }

    #[test]
    fn text_newlines_advance_by_line() {
        let doc = doc_with_text("A\nA", [0.0, 0.0], Some(14.0), 0, 0);
        let layer = render_annotation_layer(&doc, 0, 40, 40).unwrap();
        // scale = round(14/7) = 2; 'A' top row 01110 sets column 1 at x=2.
        assert_eq!(pixel(&layer, 2, 0), [255, 0, 0, 255]);
        // Line advance is 8*scale = 16.
        assert_eq!(pixel(&layer, 2, 16), [255, 0, 0, 255]);
        assert_eq!(pixel(&layer, 2, 8), [0, 0, 0, 0], "gap row stays clear");
    }

    #[test]
    fn text_at_far_corner_clips_without_panic() {
        let doc = doc_with_text("HELLO WORLD", [1.0, 1.0], Some(14.0), 0, 0);
        let layer = render_annotation_layer(&doc, 0, 30, 20).unwrap();
        assert_eq!(layer.rgba8.len(), 30 * 20 * 4);
    }

    #[test]
    fn text_default_font_size_renders() {
        let doc = doc_with_text("Hi", [0.0, 0.0], None, 0, 0);
        let layer = render_annotation_layer(&doc, 0, 100, 100).unwrap();
        assert!(layer.rgba8.iter().any(|byte| *byte != 0));
    }

    fn buffer(width: u32, height: u32, pixels: &[[u8; 4]]) -> PixelBuffer {
        let mut rgba8 = Vec::new();
        for pixel in pixels {
            rgba8.extend_from_slice(pixel);
        }
        // Pad with transparent pixels if the caller supplied fewer.
        while rgba8.len() < (width as usize * height as usize * 4) {
            rgba8.extend_from_slice(&[0, 0, 0, 0]);
        }
        PixelBuffer::new(width, height, rgba8).unwrap()
    }

    #[test]
    fn composite_half_red_over_white() {
        let base = buffer(1, 1, &[[255, 255, 255, 255]]);
        let overlay = buffer(1, 1, &[[255, 0, 0, 128]]);
        let out = composite_over(&base, &overlay).unwrap();
        assert_eq!(pixel(&out, 0, 0), [255, 127, 127, 255]);
        // Inputs are not mutated.
        assert_eq!(pixel(&base, 0, 0), [255, 255, 255, 255]);
        assert_eq!(pixel(&overlay, 0, 0), [255, 0, 0, 128]);
    }

    #[test]
    fn composite_transparent_and_opaque_edges() {
        let base = buffer(1, 1, &[[10, 20, 30, 40]]);
        let transparent = buffer(1, 1, &[[200, 100, 50, 0]]);
        assert_eq!(
            pixel(&composite_over(&base, &transparent).unwrap(), 0, 0),
            [10, 20, 30, 40]
        );

        let opaque = buffer(1, 1, &[[1, 2, 3, 255]]);
        assert_eq!(
            pixel(&composite_over(&base, &opaque).unwrap(), 0, 0),
            [1, 2, 3, 255]
        );

        let clear = buffer(1, 1, &[[0, 0, 0, 0]]);
        assert_eq!(
            pixel(&composite_over(&clear, &clear).unwrap(), 0, 0),
            [0, 0, 0, 0]
        );
    }

    #[test]
    fn composite_semi_over_semi() {
        let base = buffer(1, 1, &[[0, 0, 255, 128]]);
        let overlay = buffer(1, 1, &[[255, 0, 0, 128]]);
        assert_eq!(
            pixel(&composite_over(&base, &overlay).unwrap(), 0, 0),
            [170, 0, 85, 192]
        );
    }

    #[test]
    fn composite_rejects_mismatch_and_malformed() {
        let base = buffer(2, 1, &[[0, 0, 0, 255], [0, 0, 0, 255]]);
        let other = buffer(1, 1, &[[0, 0, 0, 255]]);
        let error = composite_over(&base, &other).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");

        let malformed = PixelBuffer {
            width: 2,
            height: 2,
            rgba8: vec![0; 15],
        };
        let error = composite_over(&malformed, &malformed).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");

        let zero = PixelBuffer {
            width: 0,
            height: 2,
            rgba8: Vec::new(),
        };
        let error = composite_over(&zero, &zero).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
    }
}
