use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use viewer_core::annotation::AnnotationDoc;
use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;
use viewer_core::traits::MediaExporter;

fn decoder_error(message: impl Into<String>) -> MediaError {
    MediaError::Decoder(message.into())
}

fn push_u16(output: &mut Vec<u8>, value: u16) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn push_i16(output: &mut Vec<u8>, value: i16) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn push_u32(output: &mut Vec<u8>, value: u32) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn push_i32(output: &mut Vec<u8>, value: i32) {
    output.extend_from_slice(&value.to_be_bytes());
}

fn push_len(output: &mut Vec<u8>, value: usize, label: &str) -> Result<()> {
    let value = u32::try_from(value)
        .map_err(|_| decoder_error(format!("{label} exceeds PSD v1 length limit")))?;
    push_u32(output, value);
    Ok(())
}

fn validate_buffer(buffer: &PixelBuffer, label: &str) -> Result<usize> {
    if buffer.width == 0 || buffer.height == 0 {
        return Err(decoder_error(format!(
            "{label} dimensions must be greater than zero"
        )));
    }
    if buffer.width > i32::MAX as u32 || buffer.height > i32::MAX as u32 {
        return Err(decoder_error(format!(
            "{label} dimensions exceed PSD v1 layer rectangle limits"
        )));
    }
    let pixels = (buffer.width as usize)
        .checked_mul(buffer.height as usize)
        .ok_or_else(|| decoder_error(format!("{label} pixel count overflow")))?;
    let expected = pixels
        .checked_mul(4)
        .ok_or_else(|| decoder_error(format!("{label} RGBA byte length overflow")))?;
    if buffer.rgba8.len() != expected {
        return Err(decoder_error(format!(
            "{label} expected {expected} RGBA bytes, got {}",
            buffer.rgba8.len()
        )));
    }
    Ok(pixels)
}

fn raw_planes(buffer: &PixelBuffer, pixel_count: usize) -> Result<Vec<Vec<u8>>> {
    let mut planes = Vec::new();
    planes
        .try_reserve(4)
        .map_err(|error| decoder_error(format!("plane allocation failed: {error}")))?;
    for channel in 0..4usize {
        let mut plane = Vec::new();
        plane
            .try_reserve(pixel_count)
            .map_err(|error| decoder_error(format!("channel allocation failed: {error}")))?;
        for pixel in buffer.rgba8.as_chunks::<4>().0 {
            plane.push(pixel[channel]);
        }
        planes.push(plane);
    }
    Ok(planes)
}

fn append_pascal_name(output: &mut Vec<u8>, name: &str) {
    let pascal: Vec<u8> = name
        .chars()
        .map(|character| {
            if character.is_ascii() && !character.is_control() {
                character as u8
            } else {
                63
            }
        })
        .take(255)
        .collect();
    output.push(pascal.len() as u8);
    output.extend_from_slice(&pascal);
    let pascal_len = 1 + pascal.len();
    let padding = (4 - (pascal_len % 4)) % 4;
    output.resize(output.len() + padding, 0);
}

fn append_luni(output: &mut Vec<u8>, name: &str) -> Result<()> {
    let units: Vec<u16> = name.encode_utf16().collect();
    let count = u32::try_from(units.len())
        .map_err(|_| decoder_error("layer name has too many UTF-16 code units"))?;
    let payload_len = units
        .len()
        .checked_mul(2)
        .and_then(|length| length.checked_add(4))
        .ok_or_else(|| decoder_error("luni payload length overflow"))?;
    let payload_len_u32 = u32::try_from(payload_len)
        .map_err(|_| decoder_error("luni payload exceeds PSD v1 length limit"))?;
    output.extend_from_slice(b"8BIM");
    output.extend_from_slice(b"luni");
    push_u32(output, payload_len_u32);
    push_u32(output, count);
    for unit in units {
        output.extend_from_slice(&unit.to_be_bytes());
    }
    let padding = (4 - (payload_len % 4)) % 4;
    output.resize(output.len() + padding, 0);
    Ok(())
}

fn make_layer_record(name: &str, planes: &[Vec<u8>], width: u32, height: u32) -> Result<Vec<u8>> {
    let mut record = Vec::new();
    push_i32(&mut record, 0);
    push_i32(&mut record, 0);
    push_i32(&mut record, height as i32);
    push_i32(&mut record, width as i32);
    push_u16(&mut record, 4);
    let channel_ids = [0i16, 1, 2, -1];
    for (index, channel_id) in channel_ids.iter().enumerate() {
        push_i16(&mut record, *channel_id);
        let data_len = planes[index]
            .len()
            .checked_add(2)
            .ok_or_else(|| decoder_error("layer channel data length overflow"))?;
        push_len(&mut record, data_len, "layer channel data")?;
    }
    record.extend_from_slice(b"8BIM");
    record.extend_from_slice(b"norm");
    record.push(255);
    record.push(0);
    record.push(0);
    record.push(0);
    let mut extra = Vec::new();
    push_u32(&mut extra, 0);
    push_u32(&mut extra, 0);
    append_pascal_name(&mut extra, name);
    append_luni(&mut extra, name)?;
    push_len(&mut record, extra.len(), "layer extra data")?;
    record.extend_from_slice(&extra);
    Ok(record)
}

pub fn write_layered_psd_bytes(layers: &[(&str, &PixelBuffer)]) -> Result<Vec<u8>> {
    if layers.is_empty() {
        return Err(decoder_error("PSD requires at least one layer"));
    }
    let layer_count = i16::try_from(layers.len())
        .map_err(|_| decoder_error("PSD layer count exceeds i16::MAX"))?;
    let base = layers[0].1;
    let base_pixels = validate_buffer(base, "layer 0")?;
    let mut all_planes: Vec<Vec<Vec<u8>>> = Vec::with_capacity(layers.len());
    let mut records: Vec<Vec<u8>> = Vec::with_capacity(layers.len());
    let mut composite = base.clone();
    for (idx, (name, buf)) in layers.iter().enumerate() {
        let pixels = validate_buffer(buf, name)?;
        if buf.width != base.width || buf.height != base.height || pixels != base_pixels {
            return Err(decoder_error("PSD layer dimensions differ from base"));
        }
        let planes = raw_planes(buf, pixels)?;
        let record = make_layer_record(name, &planes, buf.width, buf.height)?;
        if idx > 0 {
            composite = media_annotate::composite_over(&composite, buf)?;
        }
        all_planes.push(planes);
        records.push(record);
    }
    let composite_planes = raw_planes(&composite, base_pixels)?;

    let mut layer_info_body = Vec::new();
    push_i16(&mut layer_info_body, -layer_count);
    for record in &records {
        layer_info_body.extend_from_slice(record);
    }
    for planes in &all_planes {
        for plane in planes {
            push_u16(&mut layer_info_body, 0);
            layer_info_body.extend_from_slice(plane);
        }
    }
    if layer_info_body.len() % 2 != 0 {
        layer_info_body.push(0);
    }
    let mut layer_info = Vec::new();
    push_len(&mut layer_info, layer_info_body.len(), "layer info")?;
    layer_info.extend_from_slice(&layer_info_body);
    let mut layer_mask_body = layer_info;
    push_u32(&mut layer_mask_body, 0);
    let mut layer_mask = Vec::new();
    push_len(
        &mut layer_mask,
        layer_mask_body.len(),
        "layer and mask information",
    )?;
    layer_mask.extend_from_slice(&layer_mask_body);

    let mut output = Vec::new();
    output.extend_from_slice(b"8BPS");
    push_u16(&mut output, 1);
    output.extend_from_slice(&[0; 6]);
    push_u16(&mut output, 4);
    push_u32(&mut output, base.height);
    push_u32(&mut output, base.width);
    push_u16(&mut output, 8);
    push_u16(&mut output, 3);
    push_u32(&mut output, 0);
    push_u32(&mut output, 0);
    output.extend_from_slice(&layer_mask);
    push_u16(&mut output, 0);
    for plane in composite_planes {
        output.extend_from_slice(&plane);
    }
    Ok(output)
}

pub fn write_layered_psd(out_path: &Path, layers: &[(&str, &PixelBuffer)]) -> Result<()> {
    let bytes = write_layered_psd_bytes(layers)?;
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = File::create(out_path)?;
    file.write_all(&bytes)?;
    file.flush()?;
    drop(file);
    Ok(())
}

pub fn write_two_layer_psd_bytes(
    base: &PixelBuffer,
    annotation: &PixelBuffer,
    base_name: &str,
    annotation_name: &str,
) -> Result<Vec<u8>> {
    write_layered_psd_bytes(&[(base_name, base), (annotation_name, annotation)])
}

pub fn write_two_layer_psd(
    out_path: &Path,
    base: &PixelBuffer,
    annotation: &PixelBuffer,
    base_name: &str,
    annotation_name: &str,
) -> Result<()> {
    write_layered_psd(
        out_path,
        &[(base_name, base), (annotation_name, annotation)],
    )
}

#[derive(Debug, Clone)]
pub struct TwoLayerPsdExporter {
    supported: Vec<String>,
}

impl Default for TwoLayerPsdExporter {
    fn default() -> Self {
        Self {
            supported: vec!["psd".to_string()],
        }
    }
}

impl TwoLayerPsdExporter {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MediaExporter for TwoLayerPsdExporter {
    fn exporter_id(&self) -> &str {
        "psd-two-layer"
    }

    fn display_name(&self) -> &str {
        "Two-Layer PSD"
    }

    fn supported_extensions(&self) -> &[String] {
        &self.supported
    }

    fn export(
        &self,
        doc: &AnnotationDoc,
        frame: u64,
        base: &PixelBuffer,
        out_path: &Path,
    ) -> Result<()> {
        let layer = media_annotate::render_annotation_layer(doc, frame, base.width, base.height)?;
        write_two_layer_psd(out_path, base, &layer, "Base", "Annotation")
    }
}

/// Exports a layered PSD separating Base, Pen strokes, and Text into distinct
/// layers so reviewers can toggle or edit each pass independently in Photoshop
/// or Clip Studio Paint.
#[derive(Debug, Clone)]
pub struct LayeredPsdExporter {
    supported: Vec<String>,
}

impl Default for LayeredPsdExporter {
    fn default() -> Self {
        Self {
            supported: vec!["psd".to_string()],
        }
    }
}

impl LayeredPsdExporter {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MediaExporter for LayeredPsdExporter {
    fn exporter_id(&self) -> &str {
        "psd-layered"
    }

    fn display_name(&self) -> &str {
        "Layered PSD (Base + Pen + Text)"
    }

    fn supported_extensions(&self) -> &[String] {
        &self.supported
    }

    fn export(
        &self,
        doc: &AnnotationDoc,
        frame: u64,
        base: &PixelBuffer,
        out_path: &Path,
    ) -> Result<()> {
        let pen_layer = media_annotate::render_stroke_layer(doc, frame, base.width, base.height)?;
        let text_layer = media_annotate::render_text_layer(doc, frame, base.width, base.height)?;
        write_layered_psd(
            out_path,
            &[("Base", base), ("Pen", &pen_layer), ("Text", &text_layer)],
        )
    }
}

fn read_be_u16(bytes: &[u8], offset: &mut usize, label: &str) -> Result<u16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| decoder_error(format!("{label}: offset overflow")))?;
    let slice = bytes
        .get(*offset..end)
        .ok_or_else(|| decoder_error(format!("{label}: unexpected EOF")))?;
    *offset = end;
    Ok(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_be_i16(bytes: &[u8], offset: &mut usize, label: &str) -> Result<i16> {
    let end = offset
        .checked_add(2)
        .ok_or_else(|| decoder_error(format!("{label}: offset overflow")))?;
    let slice = bytes
        .get(*offset..end)
        .ok_or_else(|| decoder_error(format!("{label}: unexpected EOF")))?;
    *offset = end;
    Ok(i16::from_be_bytes([slice[0], slice[1]]))
}

fn read_be_u32(bytes: &[u8], offset: &mut usize, label: &str) -> Result<u32> {
    let end = offset
        .checked_add(4)
        .ok_or_else(|| decoder_error(format!("{label}: offset overflow")))?;
    let slice = bytes
        .get(*offset..end)
        .ok_or_else(|| decoder_error(format!("{label}: unexpected EOF")))?;
    *offset = end;
    Ok(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

/// Non-destructively appends `extra_layers` on top of an existing PSD v1
/// (8-bit RGB) file while copying every untouched section — Color Mode Data,
/// Image Resources (ICC/guides/XMP), existing Layer Records (folders, effects,
/// masks, text, smart objects), existing Channel Image Data, and trailing
/// Additional Layer Information — bit-for-bit verbatim.
pub fn append_layers_to_psd_bytes(
    original_psd: &[u8],
    extra_layers: &[(&str, &PixelBuffer)],
    merged_composite: &PixelBuffer,
) -> Result<Vec<u8>> {
    if original_psd.len() < 26 || &original_psd[0..4] != b"8BPS" {
        return Err(decoder_error("source is not a PSD file"));
    }
    let mut off = 4usize;
    let version = read_be_u16(original_psd, &mut off, "PSD version")?;
    if version != 1 {
        return Err(decoder_error(format!(
            "non-destructive append requires PSD v1 (got version {version})"
        )));
    }
    off += 6; // reserved
    let channels = read_be_u16(original_psd, &mut off, "PSD channels")?;
    let height = read_be_u32(original_psd, &mut off, "PSD height")?;
    let width = read_be_u32(original_psd, &mut off, "PSD width")?;
    let depth = read_be_u16(original_psd, &mut off, "PSD depth")?;
    let color_mode = read_be_u16(original_psd, &mut off, "PSD color mode")?;
    if depth != 8 || color_mode != 3 || channels < 3 {
        return Err(decoder_error(format!(
            "non-destructive append requires 8-bit RGB PSD (depth={depth}, mode={color_mode}, ch={channels})"
        )));
    }
    let pixel_count = validate_buffer(merged_composite, "merged_composite")?;
    if merged_composite.width != width || merged_composite.height != height {
        return Err(decoder_error(
            "merged_composite dimensions differ from source PSD",
        ));
    }

    // Section 2: Color Mode Data (passthrough verbatim)
    let color_mode_len = read_be_u32(original_psd, &mut off, "color mode length")? as usize;
    off = off
        .checked_add(color_mode_len)
        .filter(|&end| end <= original_psd.len())
        .ok_or_else(|| decoder_error("color mode data truncated"))?;

    // Section 3: Image Resources (passthrough verbatim)
    let resources_len = read_be_u32(original_psd, &mut off, "image resources length")? as usize;
    off = off
        .checked_add(resources_len)
        .filter(|&end| end <= original_psd.len())
        .ok_or_else(|| decoder_error("image resources data truncated"))?;
    let prefix_end = off;

    // Section 4: Layer and Mask Information
    let layer_mask_len = read_be_u32(original_psd, &mut off, "layer mask length")? as usize;
    let layer_mask_end = off
        .checked_add(layer_mask_len)
        .filter(|&end| end <= original_psd.len())
        .ok_or_else(|| decoder_error("layer and mask section truncated"))?;
    if layer_mask_len < 4 {
        return Err(decoder_error("source PSD has no layer info section"));
    }
    let layer_info_len = read_be_u32(original_psd, &mut off, "layer info length")? as usize;
    if layer_info_len < 2 {
        return Err(decoder_error("source PSD has empty layer info"));
    }
    let layer_info_end = off
        .checked_add(layer_info_len)
        .filter(|&end| end <= layer_mask_end)
        .ok_or_else(|| decoder_error("layer info section truncated"))?;

    let raw_layer_count = read_be_i16(original_psd, &mut off, "layer count")?;
    let existing_count = raw_layer_count.unsigned_abs() as usize;
    let records_start = off;
    let mut existing_channel_bytes: usize = 0;

    for idx in 0..existing_count {
        // Bounds (top, left, bottom, right) = 16 bytes
        off = off
            .checked_add(16)
            .filter(|&end| end <= layer_info_end)
            .ok_or_else(|| decoder_error(format!("layer {idx} bounds truncated")))?;
        let ch_count = read_be_u16(original_psd, &mut off, "layer channel count")? as usize;
        for _ in 0..ch_count {
            let _ch_id = read_be_i16(original_psd, &mut off, "channel id")?;
            let ch_len = read_be_u32(original_psd, &mut off, "channel data len")? as usize;
            existing_channel_bytes = existing_channel_bytes
                .checked_add(ch_len)
                .ok_or_else(|| decoder_error("existing channel data length overflow"))?;
        }
        // Blend signature (4) + key (4) + opacity (1) + clipping (1) + flags (1) + filler (1) = 12 bytes
        off = off
            .checked_add(12)
            .filter(|&end| end <= layer_info_end)
            .ok_or_else(|| decoder_error(format!("layer {idx} blend header truncated")))?;
        let extra_len = read_be_u32(original_psd, &mut off, "layer extra data len")? as usize;
        off = off
            .checked_add(extra_len)
            .filter(|&end| end <= layer_info_end)
            .ok_or_else(|| decoder_error(format!("layer {idx} extra data truncated")))?;
    }
    let records_end = off;
    let channels_start = records_end;
    let channels_end = channels_start
        .checked_add(existing_channel_bytes)
        .filter(|&end| end <= layer_info_end)
        .ok_or_else(|| decoder_error("existing channel image data truncated"))?;

    let existing_records_raw = &original_psd[records_start..records_end];
    let existing_channels_raw = &original_psd[channels_start..channels_end];
    let trailing_layer_mask_raw = &original_psd[layer_info_end..layer_mask_end];

    let mut extra_planes: Vec<Vec<Vec<u8>>> = Vec::with_capacity(extra_layers.len());
    let mut extra_records: Vec<Vec<u8>> = Vec::with_capacity(extra_layers.len());
    for (name, buf) in extra_layers {
        let px = validate_buffer(buf, name)?;
        if buf.width != width || buf.height != height || px != pixel_count {
            return Err(decoder_error(format!(
                "extra layer '{name}' dimensions differ from source PSD"
            )));
        }
        let planes = raw_planes(buf, px)?;
        let record = make_layer_record(name, &planes, width, height)?;
        extra_planes.push(planes);
        extra_records.push(record);
    }

    let new_abs = existing_count
        .checked_add(extra_layers.len())
        .ok_or_else(|| decoder_error("PSD layer count overflow"))?;
    let new_abs_i16 =
        i16::try_from(new_abs).map_err(|_| decoder_error("PSD layer count exceeds i16::MAX"))?;
    let new_layer_count = if raw_layer_count < 0 {
        -new_abs_i16
    } else {
        new_abs_i16
    };

    let mut layer_info_body = Vec::new();
    push_i16(&mut layer_info_body, new_layer_count);
    layer_info_body.extend_from_slice(existing_records_raw);
    for record in &extra_records {
        layer_info_body.extend_from_slice(record);
    }
    layer_info_body.extend_from_slice(existing_channels_raw);
    for planes in &extra_planes {
        for plane in planes {
            push_u16(&mut layer_info_body, 0);
            layer_info_body.extend_from_slice(plane);
        }
    }
    if layer_info_body.len() % 2 != 0 {
        layer_info_body.push(0);
    }

    let mut layer_mask_body = Vec::new();
    push_len(&mut layer_mask_body, layer_info_body.len(), "layer info")?;
    layer_mask_body.extend_from_slice(&layer_info_body);
    layer_mask_body.extend_from_slice(trailing_layer_mask_raw);

    let composite_planes = raw_planes(merged_composite, pixel_count)?;

    let mut output = Vec::with_capacity(prefix_end + layer_mask_body.len() + pixel_count * 4 + 64);
    // Sections 1, 2, 3 copied bit-for-bit verbatim.
    output.extend_from_slice(&original_psd[..prefix_end]);
    // Section 4: updated Layer and Mask Information.
    push_len(
        &mut output,
        layer_mask_body.len(),
        "layer and mask information",
    )?;
    output.extend_from_slice(&layer_mask_body);
    // Section 5: Raw merged composite matching source PSD channel count.
    push_u16(&mut output, 0);
    for ch in 0..usize::from(channels) {
        if ch < composite_planes.len() {
            output.extend_from_slice(&composite_planes[ch]);
        } else {
            output.resize(output.len() + pixel_count, 255);
        }
    }
    Ok(output)
}

pub fn append_layers_to_psd(
    out_path: &Path,
    original_psd: &[u8],
    extra_layers: &[(&str, &PixelBuffer)],
    merged_composite: &PixelBuffer,
) -> Result<()> {
    let bytes = append_layers_to_psd_bytes(original_psd, extra_layers, merged_composite)?;
    if let Some(parent) = out_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let mut file = File::create(out_path)?;
    file.write_all(&bytes)?;
    file.flush()?;
    drop(file);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buffer(width: u32, height: u32, seed: u8) -> PixelBuffer {
        let mut rgba8 = Vec::new();
        for index in 0..(width as usize * height as usize) {
            rgba8.extend_from_slice(&[seed, index as u8, 255 - seed, 255]);
        }
        PixelBuffer::new(width, height, rgba8).unwrap()
    }

    #[test]
    fn writer_emits_v1_header_negative_layer_count_and_unicode_names() {
        let base = buffer(2, 2, 10);
        let annotation = buffer(2, 2, 20);
        let bytes =
            write_two_layer_psd_bytes(&base, &annotation, "ベース_原画", "注釈_赤入れ").unwrap();
        assert_eq!(&bytes[0..4], b"8BPS");
        assert_eq!(&bytes[4..6], &1u16.to_be_bytes());
        assert_eq!(&bytes[12..14], &4u16.to_be_bytes());
        assert_eq!(&bytes[26..30], &0u32.to_be_bytes());
        assert_eq!(&bytes[30..34], &0u32.to_be_bytes());
        assert_eq!(&bytes[42..44], &(-2i16).to_be_bytes());
        assert!(bytes.windows(4).any(|window| window == b"luni"));
        let unicode: Vec<u8> = "注釈_赤入れ"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        assert!(bytes.windows(unicode.len()).any(|window| window == unicode));
    }

    #[test]
    fn writer_rejects_mismatched_and_malformed_buffers() {
        let base = buffer(2, 1, 10);
        let other = buffer(1, 1, 20);
        assert!(matches!(
            write_two_layer_psd_bytes(&base, &other, "a", "b"),
            Err(MediaError::Decoder(_))
        ));
        let malformed = PixelBuffer {
            width: 2,
            height: 2,
            rgba8: vec![0; 15],
        };
        assert!(matches!(
            write_two_layer_psd_bytes(&malformed, &malformed, "a", "b"),
            Err(MediaError::Decoder(_))
        ));
    }

    #[test]
    fn exporter_contract_is_stable() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<TwoLayerPsdExporter>();
        let exporter = TwoLayerPsdExporter::new();
        assert_eq!(exporter.exporter_id(), "psd-two-layer");
        assert_eq!(exporter.display_name(), "Two-Layer PSD");
        assert_eq!(exporter.supported_extensions(), &["psd".to_string()]);
    }

    #[test]
    fn append_layers_preserves_original_layers_and_appends_pen_and_text_on_top() {
        let base = buffer(4, 3, 12);
        let shadow = buffer(4, 3, 44);
        let orig_psd = write_two_layer_psd_bytes(&base, &shadow, "原画", "影").unwrap();
        let pen = buffer(4, 3, 120);
        let text = buffer(4, 3, 210);
        let merged = buffer(4, 3, 99);

        let out = append_layers_to_psd_bytes(&orig_psd, &[("Pen", &pen), ("Text", &text)], &merged)
            .unwrap();

        // Header + Color Mode Data + Image Resources are bit-for-bit identical.
        assert_eq!(&out[0..34], &orig_psd[0..34]);
        // Layer count grew from -2 to -4.
        assert_eq!(&out[42..44], &(-4i16).to_be_bytes());
        // Readable back with all 4 layers in bottom-to-top order.
        let doc = crate::reader::read_psd_document_bytes(&out).unwrap();
        let names: Vec<&str> = doc.layers.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["原画", "影", "Pen", "Text"]);
        assert_eq!(doc.layers[0].pixels.as_ref().unwrap().rgba8, base.rgba8);
        assert_eq!(doc.layers[1].pixels.as_ref().unwrap().rgba8, shadow.rgba8);
        assert_eq!(doc.layers[2].pixels.as_ref().unwrap().rgba8, pen.rgba8);
        assert_eq!(doc.layers[3].pixels.as_ref().unwrap().rgba8, text.rgba8);
    }
}
