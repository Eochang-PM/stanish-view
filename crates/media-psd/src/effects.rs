//! Layer effects for PSD layer styles.
//!
//! [`parse_layer_effects`] decodes the raw bytes of an Adobe `lfx2` Object
//! Descriptor block (with a safe legacy `lrFX` fallback for pre-CS2 files)
//! into [`LayerEffects`]. [`apply_layer_effects`] composites those effects
//! onto an RGBA8 [`PixelBuffer`] using straight-alpha source-over blending.
//!
//! The descriptor reader is deliberately defensive: every read is bounds
//! checked, declared counts never drive allocation, nesting is depth-capped,
//! and malformed or truncated input yields an empty or partial
//! [`LayerEffects`] instead of a panic.

use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;

/// Maximum descriptor nesting depth accepted while parsing (recursion cap).
const MAX_DESCRIPTOR_DEPTH: usize = 32;

/// Glow radius / stroke width are clamped to this many pixels when applied.
const MAX_EFFECT_DISTANCE: u32 = 64;

/// Solid-color stroke drawn around the layer content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StrokeEffect {
    pub color: [u8; 4],
    pub width_px: u32,
}

/// Flat color tint blended over every opaque pixel of the layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorOverlayEffect {
    pub color: [u8; 4],
    pub opacity: u8,
}

/// Shadow drawn behind the layer content, offset by angle/distance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DropShadowEffect {
    pub color: [u8; 4],
    pub offset_x: i32,
    pub offset_y: i32,
    pub opacity: u8,
}

/// Soft halo drawn outside the layer content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OuterGlowEffect {
    pub color: [u8; 4],
    pub radius_px: u32,
    pub opacity: u8,
}

/// The subset of PSD layer effects this crate understands.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LayerEffects {
    pub stroke: Option<StrokeEffect>,
    pub color_overlay: Option<ColorOverlayEffect>,
    pub drop_shadow: Option<DropShadowEffect>,
    pub outer_glow: Option<OuterGlowEffect>,
}

impl LayerEffects {
    /// `true` when no effect was parsed at all.
    pub fn is_empty(&self) -> bool {
        self.stroke.is_none()
            && self.color_overlay.is_none()
            && self.drop_shadow.is_none()
            && self.outer_glow.is_none()
    }
}

/// Parse the raw payload of a PSD `lfx2` (Object Descriptor) effects block.
///
/// Accepts the block body: `object_effects_version: u32`,
/// `descriptor_version: u32`, then the descriptor. Never panics: corrupt,
/// truncated or unknown bytes yield an empty or partial [`LayerEffects`].
/// Inputs that do not look like `lfx2` fall back to the legacy `lrFX`
/// layout; when neither yields anything the result is empty.
pub fn parse_layer_effects(raw_effects: &[u8]) -> LayerEffects {
    let mut effects = LayerEffects::default();
    if raw_effects.len() >= 8 {
        let mut reader = Reader::new(raw_effects);
        // object_effects_version (usually 0) and descriptor_version
        // (usually 16): read and ignored, Photoshop writes both.
        let _object_version = reader.u32();
        let _descriptor_version = reader.u32();
        if let Some(items) = parse_descriptor(&mut reader, 0) {
            extract_effects(&items, &mut effects);
        }
    }
    if effects.is_empty() {
        // The legacy PS5 `lrFX` block shares this field; its layout is
        // trivially distinct, so a best-effort pass is safe.
        let legacy = parse_legacy_lrfx(raw_effects);
        if !legacy.is_empty() {
            effects = legacy;
        }
    }
    effects
}

/// Composite [`effects`] onto `buffer` and return the result.
///
/// Validation order: nonzero dimensions and an RGBA byte length that matches
/// them (violations are [`MediaError::Decoder`]); an empty effect set returns
/// a clone untouched. Application order is drop shadow, outer glow, buffer
/// content, color overlay, stroke — every step is straight-alpha
/// source-over. Glow radius and stroke width are clamped to
/// [`MAX_EFFECT_DISTANCE`]; offsets and dimensions use checked/i64
/// arithmetic so huge or negative values cannot overflow or panic.
pub fn apply_layer_effects(buffer: &PixelBuffer, effects: &LayerEffects) -> Result<PixelBuffer> {
    if buffer.width == 0 || buffer.height == 0 {
        return Err(MediaError::Decoder(format!(
            "layer effects require nonzero buffer dimensions, got {}x{}",
            buffer.width, buffer.height
        )));
    }
    let expected = (buffer.width as usize)
        .checked_mul(buffer.height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            MediaError::Decoder(format!(
                "layer effects buffer dimensions {}x{} overflow the RGBA byte count",
                buffer.width, buffer.height
            ))
        })?;
    if buffer.rgba8.len() != expected {
        return Err(MediaError::Decoder(format!(
            "layer effects buffer payload has {} bytes, expected {} for {}x{} RGBA8",
            buffer.rgba8.len(),
            expected,
            buffer.width,
            buffer.height
        )));
    }
    if effects.is_empty() {
        return Ok(buffer.clone());
    }

    let width = buffer.width as usize;
    let height = buffer.height as usize;
    let mut out = PixelBuffer {
        width: buffer.width,
        height: buffer.height,
        rgba8: vec![0; expected],
    };
    if let Some(shadow) = &effects.drop_shadow {
        apply_drop_shadow(&buffer.rgba8, &mut out.rgba8, width, height, shadow);
    }
    if let Some(glow) = &effects.outer_glow {
        apply_outer_glow(&buffer.rgba8, &mut out.rgba8, width, height, glow);
    }
    if let Some(overlay) = &effects.color_overlay {
        let mut body = buffer.clone();
        apply_color_overlay(&buffer.rgba8, &mut body.rgba8, width, height, overlay);
        composite_buffer(&body.rgba8, &mut out.rgba8, width, height);
    } else {
        composite_buffer(&buffer.rgba8, &mut out.rgba8, width, height);
    }
    if let Some(stroke) = &effects.stroke {
        apply_stroke(&buffer.rgba8, &mut out.rgba8, width, height, stroke);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Mini descriptor reader
// ---------------------------------------------------------------------------

/// Bounds-checked big-endian cursor over descriptor bytes. Every accessor
/// returns `None` instead of panicking when the input ends early.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(count)?;
        let slice = self.data.get(self.pos..end)?;
        self.pos = end;
        Some(slice)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u16(&mut self) -> Option<u16> {
        self.take(2).map(|b| u16::from_be_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Option<u32> {
        self.take(4)
            .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self) -> Option<i32> {
        self.u32().map(|v| v as i32)
    }

    fn i64(&mut self) -> Option<i64> {
        self.take(8)
            .map(|b| i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    fn f64(&mut self) -> Option<f64> {
        self.take(8)
            .map(|b| f64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    /// Photoshop identifier: `u32` length + bytes; a stored length of 0 is
    /// followed by exactly four character bytes.
    fn id(&mut self) -> Option<Vec<u8>> {
        let len = self.u32()?;
        if len == 0 {
            self.take(4).map(<[u8]>::to_vec)
        } else {
            self.take(len as usize).map(<[u8]>::to_vec)
        }
    }

    /// Unicode string: `u32` UTF-16 unit count + two bytes per unit.
    fn unicode_string(&mut self) -> Option<()> {
        let units = self.u32()?;
        let bytes = (units as usize).checked_mul(2)?;
        self.take(bytes).map(|_| ())
    }
}

/// The subset of descriptor values the effect extractor needs. Container
/// values keep their parsed items; everything else is consumed and skipped
/// as [`Value::Opaque`].
enum Value {
    Bool(bool),
    Long(i32),
    Doub(f64),
    Unit(f64),
    Descriptor(Vec<(Vec<u8>, Value)>),
    Opaque,
}

/// Parse one descriptor. Declared item counts are honored only as loop
/// bounds; any read failure truncates the container, keeping the items
/// parsed so far (a partial result), and `None` is reserved for inputs too
/// short to even start one.
fn parse_descriptor(reader: &mut Reader<'_>, depth: usize) -> Option<Vec<(Vec<u8>, Value)>> {
    if depth > MAX_DESCRIPTOR_DEPTH {
        return None;
    }
    reader.unicode_string()?; // class display name (often empty)
    reader.id()?; // class id
    let count = reader.u32()?;
    let mut items: Vec<(Vec<u8>, Value)> = Vec::new();
    for _ in 0..count {
        let key = match reader.id() {
            Some(key) => key,
            None => break,
        };
        match parse_value(reader, depth) {
            Some(value) => items.push((key, value)),
            None => break,
        }
    }
    Some(items)
}

fn parse_value(reader: &mut Reader<'_>, depth: usize) -> Option<Value> {
    if depth > MAX_DESCRIPTOR_DEPTH {
        return None;
    }
    let tag = reader.take(4)?;
    match tag {
        b"Objc" | b"GlbO" => Some(Value::Descriptor(parse_descriptor(reader, depth + 1)?)),
        b"VlLs" => {
            let count = reader.u32()?;
            for _ in 0..count {
                match parse_value(reader, depth + 1) {
                    Some(_) => {}
                    None => break,
                }
            }
            Some(Value::Opaque)
        }
        b"doub" => Some(Value::Doub(reader.f64()?)),
        b"long" => Some(Value::Long(reader.i32()?)),
        b"comp" => {
            reader.i64()?;
            Some(Value::Opaque)
        }
        b"bool" => Some(Value::Bool(reader.u8()? != 0)),
        b"UntF" => {
            reader.take(4)?; // unit code, e.g. #Prc / #Ang / #Pxl
            Some(Value::Unit(reader.f64()?))
        }
        b"UnFl" => {
            reader.take(4)?; // unit code
            let count = reader.u32()? as usize;
            for _ in 0..count {
                reader.f64()?;
            }
            Some(Value::Opaque)
        }
        b"TEXT" => {
            reader.unicode_string()?;
            Some(Value::Opaque)
        }
        b"enum" => {
            reader.id()?;
            reader.id()?;
            Some(Value::Opaque)
        }
        b"type" | b"GlbC" => {
            reader.unicode_string()?; // class name
            reader.id()?; // class id
            Some(Value::Opaque)
        }
        b"alis" | b"Pth " | b"tdta" => {
            let len = reader.u32()? as usize;
            reader.take(len)?;
            Some(Value::Opaque)
        }
        b"ObAr" => {
            reader.u32()?; // observed prefix (element count / version)
            parse_descriptor(reader, depth + 1)?;
            Some(Value::Opaque)
        }
        b"obj " => {
            let count = reader.u32()?;
            for _ in 0..count {
                parse_reference_item(reader)?;
            }
            Some(Value::Opaque)
        }
        // Unknown OSType: the payload size cannot be known, so the container
        // is truncated here rather than guessed at.
        _ => None,
    }
}

fn parse_reference_item(reader: &mut Reader<'_>) -> Option<()> {
    let tag = reader.take(4)?;
    match tag {
        b"prop" => {
            reader.unicode_string()?;
            reader.id()?;
            reader.id()?;
        }
        b"Clss" => {
            reader.unicode_string()?;
            reader.id()?;
        }
        b"Enmr" => {
            reader.unicode_string()?;
            reader.id()?;
            reader.id()?;
            reader.id()?;
        }
        b"rele" => {
            reader.unicode_string()?;
            reader.id()?;
            reader.i32()?;
        }
        b"Idnt" | b"indx" => {
            reader.unicode_string()?;
            reader.id()?;
            reader.u32()?;
        }
        b"name" => {
            reader.unicode_string()?;
            reader.id()?;
            reader.unicode_string()?;
        }
        _ => return None,
    }
    Some(())
}

// ---------------------------------------------------------------------------
// Effect extraction
// ---------------------------------------------------------------------------

/// Compare descriptor keys ignoring Photoshop's trailing-space padding.
fn key_eq(key: &[u8], wanted: &[u8]) -> bool {
    fn trim(bytes: &[u8]) -> &[u8] {
        let mut end = bytes.len();
        while end > 0 && (bytes[end - 1] == b' ' || bytes[end - 1] == 0) {
            end -= 1;
        }
        &bytes[..end]
    }
    trim(key) == trim(wanted)
}

fn find<'a>(items: &'a [(Vec<u8>, Value)], key: &[u8]) -> Option<&'a Value> {
    items
        .iter()
        .find(|(candidate, _)| key_eq(candidate, key))
        .map(|(_, value)| value)
}

fn as_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Unit(v) | Value::Doub(v) => Some(*v),
        Value::Long(v) => Some(f64::from(*v)),
        _ => None,
    }
}

fn enabled(items: &[(Vec<u8>, Value)]) -> bool {
    matches!(find(items, b"enab"), Some(Value::Bool(true)))
}

fn channel_u8(value: &Value) -> Option<u8> {
    match value {
        Value::Long(v) => Some((*v).clamp(0, 255) as u8),
        Value::Doub(v) if v.is_finite() => Some(v.round().clamp(0.0, 255.0) as u8),
        _ => None,
    }
}

fn channel_float_u8(value: &Value) -> Option<u8> {
    match value {
        Value::Doub(v) if v.is_finite() => Some((v * 255.0).round().clamp(0.0, 255.0) as u8),
        _ => None,
    }
}

/// Extract an RGBA color from an effect sub-descriptor's `Clr` entry, which
/// Photoshop writes as a nested `RGBC` descriptor: either `Rd`/`Grn`/`Bl`
/// channels (0..255) or `redFloat`/`greenFloat`/`blueFloat` (0..1).
fn color_from(items: &[(Vec<u8>, Value)]) -> [u8; 4] {
    let direct = [
        find(items, b"Rd").and_then(channel_u8),
        find(items, b"Grn").and_then(channel_u8),
        find(items, b"Bl").and_then(channel_u8),
    ];
    if direct[0].is_some() && direct[1].is_some() && direct[2].is_some() {
        return [
            direct[0].unwrap_or(0),
            direct[1].unwrap_or(0),
            direct[2].unwrap_or(0),
            255,
        ];
    }
    let floats = [
        find(items, b"redFloat").and_then(channel_float_u8),
        find(items, b"greenFloat").and_then(channel_float_u8),
        find(items, b"blueFloat").and_then(channel_float_u8),
    ];
    if floats[0].is_some() && floats[1].is_some() && floats[2].is_some() {
        return [
            floats[0].unwrap_or(0),
            floats[1].unwrap_or(0),
            floats[2].unwrap_or(0),
            255,
        ];
    }
    [0, 0, 0, 255]
}

/// Opacity percentage (`Opct`, `UntF` #Prc 0..100) scaled to 0..=255.
fn opacity_u8(items: &[(Vec<u8>, Value)]) -> u8 {
    find(items, b"Opct")
        .and_then(as_f64)
        .filter(|pct| pct.is_finite())
        .map(|pct| (pct.clamp(0.0, 100.0) / 100.0 * 255.0).round() as u8)
        .unwrap_or(255)
}

/// Pixel count from an `UntF` value, saturating on absurd input.
fn pixel_count(value: Option<&Value>) -> u32 {
    value
        .and_then(as_f64)
        .filter(|px| px.is_finite() && *px > 0.0)
        .map(|px| px.round() as i64)
        .unwrap_or(0)
        .min(i64::from(u32::MAX)) as u32
}

/// Drop-shadow offsets from light angle (degrees) and distance (pixels).
/// The angle points at the light (counter-clockwise from 3 o'clock in a
/// y-up frame), so the shadow falls in the opposite screen direction:
/// `offset_x = -(dist * cos a)`, `offset_y = dist * sin a` (y down).
fn shadow_offsets(angle_deg: f64, distance: f64) -> (i32, i32) {
    let radians = angle_deg.to_radians();
    let distance = if distance.is_finite() {
        distance.max(0.0)
    } else {
        0.0
    };
    let offset_x = -(distance * radians.cos()).round();
    let offset_y = (distance * radians.sin()).round();
    (offset_x as i32, offset_y as i32)
}

fn extract_effects(items: &[(Vec<u8>, Value)], effects: &mut LayerEffects) {
    for (key, value) in items {
        let Value::Descriptor(sub) = value else {
            continue;
        };
        if !enabled(sub) {
            continue;
        }
        let color = match find(sub, b"Clr") {
            Some(Value::Descriptor(channels)) => color_from(channels),
            _ => [0, 0, 0, 255],
        };
        let opacity = opacity_u8(sub);
        if key_eq(key, b"FrFX") && effects.stroke.is_none() {
            // `Opct` is part of the stroke record but `StrokeEffect` carries
            // no opacity field; it is parsed for validation only.
            let _ = find(sub, b"Opct").and_then(as_f64);
            effects.stroke = Some(StrokeEffect {
                color,
                width_px: pixel_count(find(sub, b"Sz")),
            });
        } else if key_eq(key, b"SoFi") && effects.color_overlay.is_none() {
            effects.color_overlay = Some(ColorOverlayEffect { color, opacity });
        } else if key_eq(key, b"DrSh") && effects.drop_shadow.is_none() {
            let angle = find(sub, b"lagl")
                .and_then(as_f64)
                .filter(|v| v.is_finite());
            let distance = find(sub, b"Dstn").and_then(as_f64);
            let (offset_x, offset_y) =
                shadow_offsets(angle.unwrap_or(0.0), distance.unwrap_or(0.0));
            effects.drop_shadow = Some(DropShadowEffect {
                color,
                offset_x,
                offset_y,
                opacity,
            });
        } else if key_eq(key, b"OrGl") && effects.outer_glow.is_none() {
            let radius = find(sub, b"blur").or_else(|| find(sub, b"Sz"));
            effects.outer_glow = Some(OuterGlowEffect {
                color,
                radius_px: pixel_count(radius),
                opacity,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Legacy lrFX fallback (Photoshop 5 blocks)
// ---------------------------------------------------------------------------

fn legacy_color(payload: &[u8], at: usize) -> [u8; 4] {
    // 10 bytes: u16 color space + 4 × u16 components (0..=65535).
    let read_u16 = |offset: usize| {
        payload
            .get(offset..offset.checked_add(2)?)
            .map(|b| u16::from_be_bytes([b[0], b[1]]))
    };
    match (read_u16(at + 2), read_u16(at + 4), read_u16(at + 6)) {
        (Some(r), Some(g), Some(b)) => [
            (u32::from(r) * 255 / 65535) as u8,
            (u32::from(g) * 255 / 65535) as u8,
            (u32::from(b) * 255 / 65535) as u8,
            255,
        ],
        _ => [0, 0, 0, 255],
    }
}

fn legacy_fixed(value: i32) -> f64 {
    f64::from(value) / 65536.0
}

/// Best-effort parser for the pre-CS2 `lrFX` block. Every field is
/// bounds-checked; a malformed record simply stops the pass.
fn parse_legacy_lrfx(data: &[u8]) -> LayerEffects {
    let mut reader = Reader::new(data);
    let mut effects = LayerEffects::default();
    let version = match reader.u16() {
        Some(version) => version,
        None => return effects,
    };
    let count = match reader.u16() {
        Some(count) => count,
        None => return effects,
    };
    if version != 0 || count == 0 || count > 64 {
        return effects;
    }
    for _ in 0..count {
        if reader.take(4) != Some(&b"8BIM"[..]) {
            break;
        }
        let key = match reader.take(4) {
            Some(key) => key,
            None => break,
        };
        let size = match reader.u32() {
            Some(size) => size,
            None => break,
        };
        let payload = match reader.take(size as usize) {
            Some(payload) => payload,
            None => break,
        };
        match key {
            b"dsdw" => {
                if effects.drop_shadow.is_none() {
                    parse_legacy_drop_shadow(payload, &mut effects);
                }
            }
            b"oglw" => {
                if effects.outer_glow.is_none() {
                    parse_legacy_outer_glow(payload, &mut effects);
                }
            }
            b"sofi" if effects.color_overlay.is_none() => {
                parse_legacy_color_overlay(payload, &mut effects);
            }
            _ => {}
        }
    }
    effects
}

fn parse_legacy_drop_shadow(payload: &[u8], effects: &mut LayerEffects) -> bool {
    let mut reader = Reader::new(payload);
    // size, version, blur, intensity are skipped; angle/distance are 16.16.
    if reader.u32().is_none() || reader.u32().is_none() {
        return false;
    }
    let _blur = reader.i32();
    let _intensity = reader.i32();
    let angle = match reader.i32() {
        Some(angle) => angle,
        None => return false,
    };
    let distance = match reader.i32() {
        Some(distance) => distance,
        None => return false,
    };
    // After size/version/blur/intensity/angle/distance: color (10 bytes),
    // blend mode (8 bytes), then flags.
    let color = legacy_color(payload, 4 + 4 + 4 + 4 + 4 + 4);
    let tail = 4 + 4 + 4 + 4 + 4 + 4 + 10 + 8;
    let enabled_flag = match payload.get(tail) {
        Some(flag) => *flag,
        None => return false,
    };
    let opacity = match payload.get(tail + 2) {
        Some(value) => *value,
        None => return false,
    };
    if enabled_flag == 0 {
        return false;
    }
    let (offset_x, offset_y) = shadow_offsets(legacy_fixed(angle), legacy_fixed(distance));
    effects.drop_shadow = Some(DropShadowEffect {
        color,
        offset_x,
        offset_y,
        opacity,
    });
    true
}

fn parse_legacy_outer_glow(payload: &[u8], effects: &mut LayerEffects) {
    let mut reader = Reader::new(payload);
    let _size = reader.u32();
    let _version = reader.u32();
    let blur = match reader.i32() {
        Some(blur) => blur,
        None => return,
    };
    let _intensity = reader.i32();
    let color = legacy_color(payload, 4 + 4 + 4 + 4);
    let tail = 4 + 4 + 4 + 4 + 10 + 8;
    let enabled_flag = match payload.get(tail) {
        Some(flag) => *flag,
        None => return,
    };
    let opacity = match payload.get(tail + 1) {
        Some(value) => *value,
        None => return,
    };
    if enabled_flag == 0 {
        return;
    }
    let radius = legacy_fixed(blur).round().clamp(0.0, f64::from(u32::MAX)) as u32;
    effects.outer_glow = Some(OuterGlowEffect {
        color,
        radius_px: radius,
        opacity,
    });
}

fn parse_legacy_color_overlay(payload: &[u8], effects: &mut LayerEffects) {
    // size(4) version(4) blend key(4) color(10) opacity(1) enabled(1) ...
    if payload.len() < 24 {
        return;
    }
    let color = legacy_color(payload, 12);
    let opacity = payload[22];
    let enabled_flag = payload[23];
    if enabled_flag == 0 {
        return;
    }
    effects.color_overlay = Some(ColorOverlayEffect { color, opacity });
}

// ---------------------------------------------------------------------------
// Compositing
// ---------------------------------------------------------------------------

fn pixel_offset(index: usize, width: usize) -> usize {
    index * width * 4
}

/// Straight-alpha source-over of `color` at strength `src_alpha` (0..1)
/// onto one destination pixel, in f64 with round-to-nearest output.
fn composite_over(pixel: &mut [u8], color: [u8; 4], src_alpha: f64) {
    let src_alpha = src_alpha.clamp(0.0, 1.0);
    if src_alpha <= 0.0 {
        return;
    }
    let dst_alpha = f64::from(pixel[3]) / 255.0;
    let out_alpha = src_alpha + dst_alpha * (1.0 - src_alpha);
    if out_alpha <= 0.0 {
        return;
    }
    for channel in 0..3 {
        let src = f64::from(color[channel]);
        let dst = f64::from(pixel[channel]);
        let value = (src * src_alpha + dst * dst_alpha * (1.0 - src_alpha)) / out_alpha;
        pixel[channel] = value.round().clamp(0.0, 255.0) as u8;
    }
    pixel[3] = (out_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
}

/// Composite a complete Straight Alpha RGBA image over an existing image.
fn composite_buffer(source: &[u8], out: &mut [u8], width: usize, height: usize) {
    for index in 0..width * height {
        let base = index * 4;
        let alpha = source[base + 3];
        if alpha == 0 {
            continue;
        }
        let color = [source[base], source[base + 1], source[base + 2], alpha];
        composite_over(&mut out[base..base + 4], color, f64::from(alpha) / 255.0);
    }
}

/// Bounding box of pixels with `alpha > 0` in `source`, as `(min_x, min_y,
/// max_x, max_y)` inclusive; `None` when the source is fully transparent.
/// `index` is a pixel index (not a byte offset).
fn opaque_bounds(
    source: &[u8],
    width: usize,
    height: usize,
) -> Option<(usize, usize, usize, usize)> {
    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    for y in 0..height {
        for x in 0..width {
            if source[pixel_offset(y * width + x, 1) + 3] > 0 {
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }
    if min_x == usize::MAX {
        None
    } else {
        Some((min_x, min_y, max_x, max_y))
    }
}

/// True when the box `[x0, x1] × [y0, y1]` overlaps the opaque bounds.
fn box_overlaps_bounds(
    x0: i64,
    y0: i64,
    x1: i64,
    y1: i64,
    bounds: (usize, usize, usize, usize),
) -> bool {
    x1 >= i64::try_from(bounds.0).unwrap_or(i64::MAX)
        && x0 <= i64::try_from(bounds.2).unwrap_or(i64::MIN)
        && y1 >= i64::try_from(bounds.1).unwrap_or(i64::MAX)
        && y0 <= i64::try_from(bounds.3).unwrap_or(i64::MIN)
}

fn apply_drop_shadow(
    source: &[u8],
    out: &mut [u8],
    width: usize,
    height: usize,
    effect: &DropShadowEffect,
) {
    let offset_x = i64::from(effect.offset_x);
    let offset_y = i64::from(effect.offset_y);
    let width_i = i64::try_from(width).unwrap_or(i64::MAX);
    let height_i = i64::try_from(height).unwrap_or(i64::MAX);
    let strength = (f64::from(effect.opacity) / 255.0) * (f64::from(effect.color[3]) / 255.0);
    for y in 0..height {
        for x in 0..width {
            let alpha = f64::from(source[pixel_offset(y * width + x, 1)]);
            if alpha <= 0.0 {
                continue;
            }
            let dx = i64::try_from(x).unwrap_or(i64::MAX) + offset_x;
            let dy = i64::try_from(y).unwrap_or(i64::MAX) + offset_y;
            if dx < 0 || dy < 0 || dx >= width_i || dy >= height_i {
                continue;
            }
            let src_alpha = (alpha / 255.0) * strength;
            let index = (usize::try_from(dy).unwrap_or(usize::MAX) * width
                + usize::try_from(dx).unwrap_or(usize::MAX))
                * 4;
            composite_over(&mut out[index..index + 4], effect.color, src_alpha);
        }
    }
}

fn apply_outer_glow(
    source: &[u8],
    out: &mut [u8],
    width: usize,
    height: usize,
    effect: &OuterGlowEffect,
) {
    let radius = effect.radius_px.min(MAX_EFFECT_DISTANCE) as usize;
    if radius == 0 {
        return;
    }
    let Some(bounds) = opaque_bounds(source, width, height) else {
        return;
    };
    let strength = (f64::from(effect.opacity) / 255.0) * (f64::from(effect.color[3]) / 255.0);
    let radius_f = radius as f64;
    let width_i = width as i64;
    let height_i = height as i64;
    for y in 0..height {
        let y0 = (y as i64 - radius as i64).max(0);
        let y1 = (y as i64 + radius as i64 + 1).min(height_i);
        for x in 0..width {
            let index = pixel_offset(y * width + x, 1);
            if source[index + 3] > 0 {
                continue;
            }
            let x0 = (x as i64 - radius as i64).max(0);
            let x1 = (x as i64 + radius as i64 + 1).min(width_i);
            if !box_overlaps_bounds(x0, y0, x1 - 1, y1 - 1, bounds) {
                continue;
            }
            let mut min_sq: Option<f64> = None;
            for sy in y0..y1 {
                for sx in x0..x1 {
                    let sindex = pixel_offset(
                        usize::try_from(sy).unwrap_or(usize::MAX) * width
                            + usize::try_from(sx).unwrap_or(usize::MAX),
                        1,
                    );
                    if source[sindex + 3] > 0 {
                        let dx = (sx - x as i64) as f64;
                        let dy = (sy - y as i64) as f64;
                        let sq = dx * dx + dy * dy;
                        min_sq = Some(min_sq.map_or(sq, |best: f64| best.min(sq)));
                    }
                }
            }
            let Some(min_sq) = min_sq else {
                continue;
            };
            let distance = min_sq.sqrt();
            let factor = (1.0 - distance / radius_f).clamp(0.0, 1.0);
            if factor <= 0.0 {
                continue;
            }
            composite_over(&mut out[index..index + 4], effect.color, factor * strength);
        }
    }
}

fn apply_color_overlay(
    source: &[u8],
    out: &mut [u8],
    width: usize,
    height: usize,
    effect: &ColorOverlayEffect,
) {
    let tint = f64::from(effect.opacity) / 255.0;
    for index in 0..width * height {
        let base = index * 4;
        if source[base + 3] == 0 {
            continue;
        }
        for channel in 0..3 {
            let value = f64::from(source[base + channel]) * (1.0 - tint)
                + f64::from(effect.color[channel]) * tint;
            out[base + channel] = value.round().clamp(0.0, 255.0) as u8;
        }
        out[base + 3] = source[base + 3];
    }
}

fn apply_stroke(source: &[u8], out: &mut [u8], width: usize, height: usize, effect: &StrokeEffect) {
    let width_px = effect.width_px.min(MAX_EFFECT_DISTANCE) as usize;
    if width_px == 0 {
        return;
    }
    let Some(bounds) = opaque_bounds(source, width, height) else {
        return;
    };
    let reach_sq = (width_px.saturating_mul(width_px)) as f64;
    let width_i = width as i64;
    let height_i = height as i64;
    for y in 0..height {
        let y0 = (y as i64 - width_px as i64).max(0);
        let y1 = (y as i64 + width_px as i64 + 1).min(height_i);
        for x in 0..width {
            let index = pixel_offset(y * width + x, 1);
            if source[index + 3] > 0 {
                continue;
            }
            let x0 = (x as i64 - width_px as i64).max(0);
            let x1 = (x as i64 + width_px as i64 + 1).min(width_i);
            if !box_overlaps_bounds(x0, y0, x1 - 1, y1 - 1, bounds) {
                continue;
            }
            let mut hit = false;
            'outer: for sy in y0..y1 {
                for sx in x0..x1 {
                    let sindex = pixel_offset(
                        usize::try_from(sy).unwrap_or(usize::MAX) * width
                            + usize::try_from(sx).unwrap_or(usize::MAX),
                        1,
                    );
                    if source[sindex + 3] > 0 {
                        let dx = (sx - x as i64) as f64;
                        let dy = (sy - y as i64) as f64;
                        if dx * dx + dy * dy <= reach_sq {
                            hit = true;
                            break 'outer;
                        }
                    }
                }
            }
            if hit {
                composite_over(
                    &mut out[index..index + 4],
                    effect.color,
                    f64::from(effect.color[3]) / 255.0,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(width: u32, height: u32, fill: impl Fn(usize, usize) -> [u8; 4]) -> PixelBuffer {
        let mut rgba8 = Vec::with_capacity((width as usize) * (height as usize) * 4);
        for y in 0..height as usize {
            for x in 0..width as usize {
                rgba8.extend_from_slice(&fill(x, y));
            }
        }
        PixelBuffer {
            width,
            height,
            rgba8,
        }
    }

    // -- descriptor fixture builders ---------------------------------------

    /// Photoshop identifier form: exactly-4-byte codes use the `len=0` +
    /// 4-byte form; shorter keys (e.g. `Sz `, `Rd `) use explicit length,
    /// as ag-psd and Photoshop do.
    fn id(code: &[u8]) -> Vec<u8> {
        if code.len() == 4 {
            let mut bytes = vec![0, 0, 0, 0];
            bytes.extend_from_slice(code);
            bytes
        } else {
            let mut bytes = (code.len() as u32).to_be_bytes().to_vec();
            bytes.extend_from_slice(code);
            bytes
        }
    }

    fn ustr(text: &str) -> Vec<u8> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut bytes = (units.len() as u32).to_be_bytes().to_vec();
        for unit in units {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }
        bytes
    }

    fn v_bool(flag: bool) -> Vec<u8> {
        let mut bytes = b"bool".to_vec();
        bytes.push(u8::from(flag));
        bytes
    }

    fn v_long(value: i32) -> Vec<u8> {
        let mut bytes = b"long".to_vec();
        bytes.extend_from_slice(&value.to_be_bytes());
        bytes
    }

    fn v_doub(value: f64) -> Vec<u8> {
        let mut bytes = b"doub".to_vec();
        bytes.extend_from_slice(&value.to_be_bytes());
        bytes
    }

    fn v_untf(unit: &[u8; 4], value: f64) -> Vec<u8> {
        let mut bytes = b"UntF".to_vec();
        bytes.extend_from_slice(unit);
        bytes.extend_from_slice(&value.to_be_bytes());
        bytes
    }

    fn v_objc(items: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
        let mut bytes = b"Objc".to_vec();
        bytes.extend_from_slice(&descriptor(b"null", items));
        bytes
    }

    fn descriptor(class: &[u8; 4], items: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
        let mut bytes = ustr("");
        bytes.extend_from_slice(&id(class));
        bytes.extend_from_slice(&(items.len() as u32).to_be_bytes());
        for (key, value) in items {
            bytes.extend_from_slice(&id(&key));
            bytes.extend_from_slice(&value);
        }
        bytes
    }

    fn rgb_descriptor() -> Vec<u8> {
        v_objc(vec![
            (b"Rd ".to_vec(), v_doub(255.0)),
            (b"Grn ".to_vec(), v_doub(0.0)),
            (b"Bl ".to_vec(), v_doub(128.0)),
        ])
    }

    fn lfx2(items: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<u8> {
        let mut bytes = 0u32.to_be_bytes().to_vec();
        bytes.extend_from_slice(&16u32.to_be_bytes());
        bytes.extend_from_slice(&descriptor(b"null", items));
        bytes
    }

    fn sub_item(key: [u8; 4], enab: bool, extra: Vec<(Vec<u8>, Vec<u8>)>) -> (Vec<u8>, Vec<u8>) {
        let mut items = vec![(b"enab".to_vec(), v_bool(enab))];
        items.extend(extra);
        (key.to_vec(), v_objc(items))
    }

    // -- parse tests --------------------------------------------------------

    #[test]
    fn parse_extracts_all_four_effects() {
        let raw = lfx2(vec![
            sub_item(
                *b"FrFX",
                true,
                vec![
                    (b"Sz ".to_vec(), v_untf(b"#Pxl", 3.0)),
                    (b"Clr ".to_vec(), rgb_descriptor()),
                    (b"Opct".to_vec(), v_untf(b"#Prc", 100.0)),
                ],
            ),
            sub_item(
                *b"SoFi",
                true,
                vec![
                    (b"Clr ".to_vec(), rgb_descriptor()),
                    (b"Opct".to_vec(), v_untf(b"#Prc", 50.0)),
                ],
            ),
            sub_item(
                *b"DrSh",
                true,
                vec![
                    (b"Clr ".to_vec(), rgb_descriptor()),
                    (b"Opct".to_vec(), v_untf(b"#Prc", 100.0)),
                    (b"lagl".to_vec(), v_untf(b"#Ang", 45.0)),
                    (b"Dstn".to_vec(), v_untf(b"#Rlt", 10.0)),
                ],
            ),
            sub_item(
                *b"OrGl",
                true,
                vec![
                    (b"Clr ".to_vec(), rgb_descriptor()),
                    (b"Opct".to_vec(), v_untf(b"#Prc", 100.0)),
                    (b"blur".to_vec(), v_untf(b"#Pxl", 5.0)),
                ],
            ),
        ]);
        let effects = parse_layer_effects(&raw);
        assert_eq!(
            effects.stroke,
            Some(StrokeEffect {
                color: [255, 0, 128, 255],
                width_px: 3
            })
        );
        assert_eq!(
            effects.color_overlay,
            Some(ColorOverlayEffect {
                color: [255, 0, 128, 255],
                opacity: 128
            })
        );
        assert_eq!(
            effects.drop_shadow,
            Some(DropShadowEffect {
                color: [255, 0, 128, 255],
                offset_x: -7,
                offset_y: 7,
                opacity: 255
            })
        );
        assert_eq!(
            effects.outer_glow,
            Some(OuterGlowEffect {
                color: [255, 0, 128, 255],
                radius_px: 5,
                opacity: 255
            })
        );
        assert!(!effects.is_empty());
    }

    #[test]
    fn parse_accepts_float_color_channels() {
        let raw = lfx2(vec![sub_item(
            *b"SoFi",
            true,
            vec![
                (
                    b"Clr ".to_vec(),
                    v_objc(vec![
                        (b"redFloat".to_vec(), v_doub(1.0)),
                        (b"greenFloat".to_vec(), v_doub(0.5)),
                        (b"blueFloat".to_vec(), v_doub(0.0)),
                    ]),
                ),
                (b"Opct".to_vec(), v_untf(b"#Prc", 100.0)),
            ],
        )]);
        let effects = parse_layer_effects(&raw);
        assert_eq!(
            effects.color_overlay,
            Some(ColorOverlayEffect {
                color: [255, 128, 0, 255],
                opacity: 255
            })
        );
    }

    #[test]
    fn parse_accepts_long_channels_and_plain_keys() {
        let raw = lfx2(vec![sub_item(
            *b"DrSh",
            true,
            vec![
                (
                    b"Clr".to_vec(),
                    v_objc(vec![
                        (b"Rd".to_vec(), v_long(200)),
                        (b"Grn".to_vec(), v_long(100)),
                        (b"Bl".to_vec(), v_long(50)),
                    ]),
                ),
                (b"Opct".to_vec(), v_untf(b"#Prc", 25.0)),
                (b"lagl".to_vec(), v_untf(b"#Ang", 0.0)),
                (b"Dstn".to_vec(), v_untf(b"#Rlt", 4.0)),
            ],
        )]);
        let effects = parse_layer_effects(&raw);
        assert_eq!(
            effects.drop_shadow,
            Some(DropShadowEffect {
                color: [200, 100, 50, 255],
                offset_x: -4,
                offset_y: 0,
                opacity: 64
            })
        );
    }

    #[test]
    fn parse_uses_sz_fallback_for_glow_radius() {
        let raw = lfx2(vec![sub_item(
            *b"OrGl",
            true,
            vec![
                (b"Clr ".to_vec(), rgb_descriptor()),
                (b"Opct".to_vec(), v_untf(b"#Prc", 100.0)),
                (b"Sz ".to_vec(), v_untf(b"#Pxl", 7.0)),
            ],
        )]);
        assert_eq!(
            parse_layer_effects(&raw).outer_glow,
            Some(OuterGlowEffect {
                color: [255, 0, 128, 255],
                radius_px: 7,
                opacity: 255
            })
        );
    }

    #[test]
    fn parse_skips_disabled_effects() {
        let raw = lfx2(vec![
            sub_item(
                *b"FrFX",
                false,
                vec![
                    (b"Sz ".to_vec(), v_untf(b"#Pxl", 3.0)),
                    (b"Clr ".to_vec(), rgb_descriptor()),
                ],
            ),
            sub_item(*b"DrSh", false, vec![(b"Clr ".to_vec(), rgb_descriptor())]),
        ]);
        let effects = parse_layer_effects(&raw);
        assert!(effects.is_empty());
    }

    #[test]
    fn parse_handles_unknown_and_extra_types() {
        let raw = lfx2(vec![
            (b"Md ".to_vec(), {
                let mut bytes = b"enum".to_vec();
                bytes.extend_from_slice(&id(b"BlnM"));
                bytes.extend_from_slice(&id(b"Mltp"));
                bytes
            }),
            (b"Nm ".to_vec(), {
                let mut bytes = b"TEXT".to_vec();
                bytes.extend_from_slice(&ustr("Style\0"));
                bytes
            }),
            (b"list".to_vec(), {
                let mut bytes = b"VlLs".to_vec();
                bytes.extend_from_slice(&1u32.to_be_bytes());
                bytes.extend_from_slice(&v_long(42));
                bytes
            }),
            sub_item(
                *b"SoFi",
                true,
                vec![
                    (b"Clr ".to_vec(), rgb_descriptor()),
                    (b"Opct".to_vec(), v_untf(b"#Prc", 100.0)),
                ],
            ),
        ]);
        let effects = parse_layer_effects(&raw);
        assert_eq!(
            effects.color_overlay,
            Some(ColorOverlayEffect {
                color: [255, 0, 128, 255],
                opacity: 255
            })
        );
        assert!(effects.stroke.is_none());
    }

    #[test]
    fn parse_never_panics_on_garbage() {
        let garbage = [
            Vec::new(),
            vec![0u8; 64],
            vec![0xFF; 100],
            (0..256u32).map(|index| index as u8).collect::<Vec<u8>>(),
            b"LFX2DATA".to_vec(),
            lfx2(vec![sub_item(
                *b"FrFX",
                true,
                vec![(b"Clr ".to_vec(), rgb_descriptor())],
            )]),
        ];
        for data in garbage {
            let _ = parse_layer_effects(&data);
        }
        // Every truncation of a valid block must stay panic-free too.
        let valid = lfx2(vec![
            sub_item(
                *b"DrSh",
                true,
                vec![
                    (b"Clr ".to_vec(), rgb_descriptor()),
                    (b"Opct".to_vec(), v_untf(b"#Prc", 100.0)),
                    (b"lagl".to_vec(), v_untf(b"#Ang", 45.0)),
                    (b"Dstn".to_vec(), v_untf(b"#Rlt", 10.0)),
                ],
            ),
            sub_item(
                *b"OrGl",
                true,
                vec![
                    (b"Clr ".to_vec(), rgb_descriptor()),
                    (b"blur".to_vec(), v_untf(b"#Pxl", 5.0)),
                ],
            ),
        ]);
        for cut in 0..valid.len() {
            let _ = parse_layer_effects(&valid[..cut]);
        }
    }

    #[test]
    fn parse_legacy_lrfx_fallback() {
        // u16 version 0, u16 count 1, one enabled dsdw record:
        // '8BIM' + key + size(u32, bytes following) + payload.
        // Payload: inner size(4) version(4) blur(4) intensity(4) angle(4)
        // distance(4) color(10) blend(8) flags(3) native color(10) = 55.
        let mut payload = Vec::new();
        payload.extend_from_slice(&51u32.to_be_bytes()); // inner size
        payload.extend_from_slice(&0u32.to_be_bytes()); // version
        payload.extend_from_slice(&0i32.to_be_bytes()); // blur (16.16)
        payload.extend_from_slice(&50i32.to_be_bytes()); // intensity
        payload.extend_from_slice(&(135i32 * 65536).to_be_bytes()); // angle 135 deg
        payload.extend_from_slice(&(10i32 * 65536).to_be_bytes()); // distance 10 px
        payload.extend_from_slice(&[0, 0, 0xFF, 0xFF, 0x00, 0, 0, 0, 0, 0]); // color 10 bytes
        payload.extend_from_slice(b"8BIMDrSh"); // blend mode
        payload.push(1); // enabled
        payload.push(0); // use global angle
        payload.push(200); // opacity
        payload.extend_from_slice(&[0; 10]); // native color
        assert_eq!(payload.len(), 55);

        let mut raw = vec![0, 0, 0, 1];
        raw.extend_from_slice(b"8BIM");
        raw.extend_from_slice(b"dsdw");
        raw.extend_from_slice(&55u32.to_be_bytes()); // size: bytes following
        raw.extend_from_slice(&payload);
        let effects = parse_layer_effects(&raw);
        let shadow = effects.drop_shadow.expect("legacy drop shadow");
        assert_eq!(shadow.color, [255, 0, 0, 255]);
        assert_eq!(shadow.opacity, 200);
        // 135 deg light, 10 px: cos/sin = -0.707/+0.707 -> offsets (7, 7).
        assert_eq!((shadow.offset_x, shadow.offset_y), (7, 7));
    }

    // -- apply tests ---------------------------------------------------------

    #[test]
    fn apply_empty_effects_returns_clone() {
        let source = buffer(2, 2, |_, _| [10, 20, 30, 255]);
        let out = apply_layer_effects(&source, &LayerEffects::default()).expect("empty effects");
        assert_eq!(out, source);
    }

    #[test]
    fn apply_color_overlay_blends_and_keeps_alpha() {
        let source = buffer(2, 2, |_, _| [255, 255, 255, 255]);
        let effects = LayerEffects {
            color_overlay: Some(ColorOverlayEffect {
                color: [0, 0, 0, 255],
                opacity: 128,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("overlay");
        // 255 * (1 - 128/255) = 127 exactly; alpha preserved.
        for pixel in out.rgba8.as_chunks::<4>().0 {
            assert_eq!(pixel, &[127, 127, 127, 255]);
        }

        let translucent = buffer(1, 1, |_, _| [0, 0, 0, 100]);
        let effects = LayerEffects {
            color_overlay: Some(ColorOverlayEffect {
                color: [255, 255, 255, 255],
                opacity: 255,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&translucent, &effects).expect("overlay");
        assert_eq!(out.rgba8, vec![255, 255, 255, 100]);
    }

    #[test]
    fn apply_drop_shadow_offsets_and_scales_opacity() {
        let source = buffer(3, 3, |x, y| {
            if x == 1 && y == 1 {
                [255, 0, 0, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        let effects = LayerEffects {
            drop_shadow: Some(DropShadowEffect {
                color: [0, 0, 255, 255],
                offset_x: 1,
                offset_y: 1,
                opacity: 255,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("shadow");
        let at = |x: usize, y: usize| {
            [
                out.rgba8[(y * 3 + x) * 4],
                out.rgba8[(y * 3 + x) * 4 + 1],
                out.rgba8[(y * 3 + x) * 4 + 2],
                out.rgba8[(y * 3 + x) * 4 + 3],
            ]
        };
        assert_eq!(at(2, 2), [0, 0, 255, 255]);
        assert_eq!(at(1, 1), [255, 0, 0, 255]);
        assert_eq!(at(0, 0), [0, 0, 0, 0]);

        // Half opacity: shadow alpha scales with the source alpha.
        let effects = LayerEffects {
            drop_shadow: Some(DropShadowEffect {
                color: [0, 0, 255, 255],
                offset_x: 1,
                offset_y: 1,
                opacity: 128,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("shadow");
        assert_eq!(at_from(&out, 2, 2), [0, 0, 255, 128]);
    }

    fn at_from(out: &PixelBuffer, x: usize, y: usize) -> [u8; 4] {
        let base = (y * out.width as usize + x) * 4;
        [
            out.rgba8[base],
            out.rgba8[base + 1],
            out.rgba8[base + 2],
            out.rgba8[base + 3],
        ]
    }

    #[test]
    fn apply_drop_shadow_clips_out_of_bounds_and_huge_offsets() {
        let source = buffer(2, 2, |_, _| [255, 0, 0, 255]);
        let effects = LayerEffects {
            drop_shadow: Some(DropShadowEffect {
                color: [0, 255, 0, 255],
                offset_x: i32::MIN,
                offset_y: i32::MAX,
                opacity: 255,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("clipped shadow");
        assert_eq!(out, source);
    }

    #[test]
    fn apply_outer_glow_attenuates_with_distance() {
        let source = buffer(5, 5, |x, y| {
            if x == 2 && y == 2 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        let effects = LayerEffects {
            outer_glow: Some(OuterGlowEffect {
                color: [0, 255, 0, 255],
                radius_px: 2,
                opacity: 255,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("glow");
        // Distance 1 of radius 2: factor 0.5 -> alpha 128 (127.5 rounds up).
        assert_eq!(at_from(&out, 3, 2), [0, 255, 0, 128]);
        assert_eq!(at_from(&out, 2, 3), [0, 255, 0, 128]);
        // Diagonal distance sqrt(2): factor 1 - sqrt(2)/2 -> alpha 75.
        assert_eq!(at_from(&out, 3, 3), [0, 255, 0, 75]);
        // Distance exactly radius: factor 0, nothing drawn.
        assert_eq!(at_from(&out, 4, 2), [0, 0, 0, 0]);
        // The opaque source pixel is untouched.
        assert_eq!(at_from(&out, 2, 2), [255, 255, 255, 255]);
    }

    #[test]
    fn apply_outer_glow_clamps_radius_and_skips_zero() {
        let source = buffer(5, 5, |x, y| {
            if x == 2 && y == 2 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        // Radius 100 clamps to 64: distance 2 gives factor 1 - 2/64.
        let effects = LayerEffects {
            outer_glow: Some(OuterGlowEffect {
                color: [0, 255, 0, 255],
                radius_px: 100,
                opacity: 255,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("clamped glow");
        let alpha = out.rgba8[(2 * 5 + 4) * 4 + 3];
        assert_eq!(alpha, 247); // round(255 * 0.96875)

        let effects = LayerEffects {
            outer_glow: Some(OuterGlowEffect {
                color: [0, 255, 0, 255],
                radius_px: 0,
                opacity: 255,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("zero radius");
        assert_eq!(out, source);
    }

    #[test]
    fn apply_stroke_dilates_by_width() {
        let source = buffer(5, 5, |x, y| {
            if x == 2 && y == 2 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        let effects = LayerEffects {
            stroke: Some(StrokeEffect {
                color: [255, 0, 0, 255],
                width_px: 1,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("stroke");
        assert_eq!(at_from(&out, 1, 2), [255, 0, 0, 255]);
        assert_eq!(at_from(&out, 3, 2), [255, 0, 0, 255]);
        assert_eq!(at_from(&out, 2, 1), [255, 0, 0, 255]);
        assert_eq!(at_from(&out, 2, 3), [255, 0, 0, 255]);
        // Diagonals are sqrt(2) away: outside a width-1 stroke.
        assert_eq!(at_from(&out, 1, 1), [0, 0, 0, 0]);
        assert_eq!(at_from(&out, 4, 2), [0, 0, 0, 0]);
        assert_eq!(at_from(&out, 2, 2), [255, 255, 255, 255]);

        let effects = LayerEffects {
            stroke: Some(StrokeEffect {
                color: [255, 0, 0, 255],
                width_px: 0,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("zero width");
        assert_eq!(out, source);
    }

    #[test]
    fn apply_stroke_clamps_width() {
        let source = buffer(3, 3, |x, y| {
            if x == 1 && y == 1 {
                [255, 255, 255, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        let effects = LayerEffects {
            stroke: Some(StrokeEffect {
                color: [9, 9, 9, 255],
                width_px: u32::MAX, // clamped to 64, still covers the 3x3 canvas
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("clamped stroke");
        for (index, pixel) in out.rgba8.as_chunks::<4>().0.iter().enumerate() {
            let x = index % 3;
            let y = index / 3;
            if x == 1 && y == 1 {
                assert_eq!(pixel, &[255, 255, 255, 255]);
            } else {
                assert_eq!(pixel, &[9, 9, 9, 255]);
            }
        }
    }

    #[test]
    fn apply_rejects_invalid_buffers() {
        let effects = LayerEffects {
            color_overlay: Some(ColorOverlayEffect {
                color: [1, 2, 3, 255],
                opacity: 128,
            }),
            ..LayerEffects::default()
        };
        // Zero dimensions.
        let zero_width = PixelBuffer {
            width: 0,
            height: 1,
            rgba8: vec![0; 4],
        };
        assert!(matches!(
            apply_layer_effects(&zero_width, &effects),
            Err(MediaError::Decoder(_))
        ));
        let zero_height = PixelBuffer {
            width: 1,
            height: 0,
            rgba8: vec![],
        };
        assert!(matches!(
            apply_layer_effects(&zero_height, &effects),
            Err(MediaError::Decoder(_))
        ));
        // Payload length mismatch.
        let short = PixelBuffer {
            width: 2,
            height: 2,
            rgba8: vec![0; 15],
        };
        assert!(matches!(
            apply_layer_effects(&short, &effects),
            Err(MediaError::Decoder(_))
        ));
        // Dimension overflow must error, not panic.
        let huge = PixelBuffer {
            width: u32::MAX,
            height: u32::MAX,
            rgba8: vec![],
        };
        assert!(matches!(
            apply_layer_effects(&huge, &effects),
            Err(MediaError::Decoder(_))
        ));
        // Empty effects on an invalid buffer still validate first.
        let invalid = PixelBuffer {
            width: 0,
            height: 0,
            rgba8: vec![],
        };
        assert!(matches!(
            apply_layer_effects(&invalid, &LayerEffects::default()),
            Err(MediaError::Decoder(_))
        ));
    }

    #[test]
    fn apply_full_stack_order_is_stable() {
        // Every effect at once on a tiny canvas: no panic, deterministic output.
        let source = buffer(6, 6, |x, y| {
            if x == 3 && y == 3 {
                [200, 100, 50, 255]
            } else {
                [0, 0, 0, 0]
            }
        });
        let effects = LayerEffects {
            stroke: Some(StrokeEffect {
                color: [255, 0, 0, 255],
                width_px: 1,
            }),
            color_overlay: Some(ColorOverlayEffect {
                color: [0, 0, 255, 255],
                opacity: 64,
            }),
            drop_shadow: Some(DropShadowEffect {
                color: [0, 0, 0, 255],
                offset_x: 1,
                offset_y: 1,
                opacity: 128,
            }),
            outer_glow: Some(OuterGlowEffect {
                color: [0, 255, 0, 255],
                radius_px: 3,
                opacity: 128,
            }),
        };
        let out = apply_layer_effects(&source, &effects).expect("full stack");
        assert_eq!(out.width, 6);
        assert_eq!(out.height, 6);
        assert_eq!(out.rgba8.len(), 6 * 6 * 4);
        // Center pixel keeps its alpha and gets the blue tint.
        let center = at_from(&out, 3, 3);
        assert_eq!(center[3], 255);
        assert!(center[2] > 50);
    }

    #[test]
    fn apply_shadow_is_composited_behind_source_body() {
        let source = buffer(2, 1, |x, _| {
            if x == 0 {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            }
        });
        let effects = LayerEffects {
            drop_shadow: Some(DropShadowEffect {
                color: [0, 0, 255, 255],
                offset_x: 1,
                offset_y: 0,
                opacity: 255,
            }),
            ..LayerEffects::default()
        };
        let out = apply_layer_effects(&source, &effects).expect("shadow behind body");
        assert_eq!(at_from(&out, 1, 0), [0, 255, 0, 255]);
    }
}
