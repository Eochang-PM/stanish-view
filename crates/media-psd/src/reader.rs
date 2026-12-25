//! Safe two-stage PSD reader: Stage 1 skips layer data to decode the
//! merged composite preview quickly, while Stage 2 parses layer
//! metadata (`luni`, `lsct`/`lsdk`, clipping, layer masks, `lfx2`/`lrFX`)
//! and decodes layer channels in parallel with `rayon`.

use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use rayon::prelude::*;
use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;

use crate::codec::{packbits_decode_into, zip_decode, zip_predict_decode};
use crate::types::{PsdBlendMode, PsdDocument, PsdHeader, PsdLayer, PsdLayerMask, PsdLayerSection};

fn decoder_error(message: impl Into<String>) -> MediaError {
    MediaError::Decoder(message.into())
}

fn unsupported_error(message: impl Into<String>) -> MediaError {
    MediaError::UnsupportedFormat(message.into())
}

fn pixel_buffer(width: u32, height: u32, rgba8: Vec<u8>) -> Result<PixelBuffer> {
    PixelBuffer::new(width, height, rgba8)
        .map_err(|error| decoder_error(format!("invalid decoded pixel buffer: {error}")))
}

struct Cursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    fn remaining_slice(&self) -> &'a [u8] {
        self.bytes.get(self.pos..).unwrap_or(&[])
    }

    fn read_bytes(&mut self, len: usize, label: &str) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| decoder_error(format!("{label}: cursor overflow")))?;
        if end > self.bytes.len() {
            return Err(decoder_error(format!(
                "{label}: unexpected EOF (need {len} bytes, {} remaining)",
                self.remaining()
            )));
        }
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn skip(&mut self, len: usize, label: &str) -> Result<()> {
        let _ = self.read_bytes(len, label)?;
        Ok(())
    }

    fn read_u8(&mut self, label: &str) -> Result<u8> {
        Ok(self.read_bytes(1, label)?[0])
    }

    fn read_u16(&mut self, label: &str) -> Result<u16> {
        let raw = self.read_bytes(2, label)?;
        Ok(u16::from_be_bytes([raw[0], raw[1]]))
    }

    fn read_i16(&mut self, label: &str) -> Result<i16> {
        let raw = self.read_bytes(2, label)?;
        Ok(i16::from_be_bytes([raw[0], raw[1]]))
    }

    fn read_u32(&mut self, label: &str) -> Result<u32> {
        let raw = self.read_bytes(4, label)?;
        Ok(u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    fn read_i32(&mut self, label: &str) -> Result<i32> {
        let raw = self.read_bytes(4, label)?;
        Ok(i32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]))
    }

    fn read_4(&mut self, label: &str) -> Result<[u8; 4]> {
        let raw = self.read_bytes(4, label)?;
        Ok([raw[0], raw[1], raw[2], raw[3]])
    }
}

/// Parses and validates the 26-byte Adobe PSD v1 (`8BPS`) header.
pub fn read_psd_header(bytes: &[u8]) -> Result<PsdHeader> {
    let mut cursor = Cursor::new(bytes);
    parse_header(&mut cursor)
}

fn parse_header(cursor: &mut Cursor<'_>) -> Result<PsdHeader> {
    let sig = cursor.read_4("PSD signature")?;
    if &sig != b"8BPS" {
        return Err(decoder_error("invalid PSD signature (expected 8BPS)"));
    }
    let version = cursor.read_u16("PSD version")?;
    if version != 1 {
        return Err(unsupported_error(format!(
            "unsupported PSD version {version} (only v1 is supported)"
        )));
    }
    cursor.skip(6, "PSD reserved header bytes")?;
    let channels = cursor.read_u16("PSD channels")?;
    let height = cursor.read_u32("PSD height")?;
    let width = cursor.read_u32("PSD width")?;
    let depth = cursor.read_u16("PSD depth")?;
    let color_mode = cursor.read_u16("PSD color mode")?;
    let header = PsdHeader {
        width,
        height,
        channels,
        depth,
        color_mode,
    };
    header.validate()?;
    Ok(header)
}

fn parse_icc_profile(resources: &[u8]) -> Result<Option<Vec<u8>>> {
    let mut cursor = Cursor::new(resources);
    let mut icc_profile = None;
    while cursor.remaining() > 0 {
        let sig = cursor.read_4("image resource signature")?;
        if &sig != b"8BIM" {
            return Err(decoder_error("invalid image resource signature"));
        }
        let resource_id = cursor.read_u16("image resource id")?;
        let name_len = cursor.read_u8("image resource name len")? as usize;
        cursor.skip(name_len, "image resource name")?;
        if ((1 + name_len) & 1) == 1 {
            cursor.skip(1, "image resource name pad")?;
        }
        let data_len = cursor.read_u32("image resource data len")? as usize;
        let data = cursor.read_bytes(data_len, "image resource data")?;
        if (data_len & 1) == 1 {
            cursor.skip(1, "image resource data pad")?;
        }
        if resource_id == 1039 {
            icc_profile = Some(data.to_vec());
        }
    }
    Ok(icc_profile)
}

fn assemble_rgba(
    width: u32,
    height: u32,
    color_mode: u16,
    planes: &[Vec<u8>],
) -> Result<PixelBuffer> {
    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| decoder_error("image dimensions overflow pixel count"))?;
    let rgba_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| decoder_error("image dimensions overflow RGBA byte count"))?;
    let mut rgba8 = Vec::new();
    rgba8
        .try_reserve(rgba_len)
        .map_err(|error| decoder_error(format!("RGBA allocation failed: {error}")))?;
    for (index, plane) in planes.iter().enumerate() {
        if plane.len() != pixel_count {
            return Err(decoder_error(format!(
                "image channel {index} length mismatch: expected {pixel_count}, got {}",
                plane.len()
            )));
        }
    }
    match color_mode {
        3 => {
            if planes.len() < 3 {
                return Err(decoder_error("RGB image data has fewer than 3 channels"));
            }
            let r = &planes[0];
            let g = &planes[1];
            let b = &planes[2];
            let a = planes.get(3);
            for i in 0..pixel_count {
                rgba8.push(r[i]);
                rgba8.push(g[i]);
                rgba8.push(b[i]);
                rgba8.push(a.map_or(255, |alpha| alpha[i]));
            }
        }
        1 => {
            if planes.is_empty() {
                return Err(decoder_error("Grayscale image data has no channels"));
            }
            let gray = &planes[0];
            let a = planes.get(1);
            for i in 0..pixel_count {
                let v = gray[i];
                rgba8.push(v);
                rgba8.push(v);
                rgba8.push(v);
                rgba8.push(a.map_or(255, |alpha| alpha[i]));
            }
        }
        other => {
            return Err(unsupported_error(format!(
                "unsupported PSD color mode {other}"
            )));
        }
    }
    pixel_buffer(width, height, rgba8)
}

fn decode_image_data(data: &[u8], header: &PsdHeader) -> Result<PixelBuffer> {
    let mut cursor = Cursor::new(data);
    let compression = cursor.read_u16("image data compression")?;
    let width = header.width as usize;
    let height = header.height as usize;
    let channels = header.channels as usize;
    let pixel_count = width
        .checked_mul(height)
        .ok_or_else(|| decoder_error("image data pixel count overflow"))?;
    let total_bytes = pixel_count
        .checked_mul(channels)
        .ok_or_else(|| decoder_error("image data total byte count overflow"))?;

    let planes: Vec<Vec<u8>> = match compression {
        0 => {
            let mut out = Vec::with_capacity(channels);
            for _ in 0..channels {
                let raw = cursor.read_bytes(pixel_count, "raw image channel")?;
                out.push(raw.to_vec());
            }
            out
        }
        1 => {
            let total_rows = channels
                .checked_mul(height)
                .ok_or_else(|| decoder_error("PackBits row count overflow"))?;
            let mut row_lengths = Vec::new();
            row_lengths.try_reserve(total_rows).map_err(|error| {
                decoder_error(format!("PackBits row table allocation failed: {error}"))
            })?;
            for _ in 0..total_rows {
                row_lengths.push(cursor.read_u16("PackBits row length")? as usize);
            }
            let mut out = Vec::with_capacity(channels);
            for ch in 0..channels {
                let mut plane = Vec::new();
                plane
                    .try_reserve(pixel_count)
                    .map_err(|error| decoder_error(format!("plane allocation failed: {error}")))?;
                for row in 0..height {
                    let row_len = row_lengths[ch * height + row];
                    let encoded = cursor.read_bytes(row_len, "PackBits scanline")?;
                    packbits_decode_into(encoded, width, &mut plane)?;
                }
                out.push(plane);
            }
            out
        }
        2 => {
            let decoded = zip_decode(cursor.remaining_slice(), total_bytes)?;
            decoded
                .chunks_exact(pixel_count)
                .map(|chunk| chunk.to_vec())
                .collect()
        }
        3 => {
            let total_rows_u32 = header
                .height
                .checked_mul(u32::from(header.channels))
                .ok_or_else(|| decoder_error("ZIP prediction row count overflow"))?;
            let decoded =
                zip_predict_decode(cursor.remaining_slice(), header.width, total_rows_u32)?;
            decoded
                .chunks_exact(pixel_count)
                .map(|chunk| chunk.to_vec())
                .collect()
        }
        other => {
            return Err(unsupported_error(format!(
                "unsupported PSD compression mode {other}"
            )));
        }
    };
    if planes.len() != channels {
        return Err(decoder_error(format!(
            "image channel count mismatch: expected {channels}, got {}",
            planes.len()
        )));
    }
    assemble_rgba(header.width, header.height, header.color_mode, &planes)
}

/// Stage 1: skips Layer and Mask Information to decode the merged
/// composite preview directly from memory.
pub fn read_psd_composite_bytes(bytes: &[u8]) -> Result<PixelBuffer> {
    let mut cursor = Cursor::new(bytes);
    let header = parse_header(&mut cursor)?;
    let color_mode_len = cursor.read_u32("color mode data len")? as usize;
    cursor.skip(color_mode_len, "color mode data")?;
    let resources_len = cursor.read_u32("image resources len")? as usize;
    cursor.skip(resources_len, "image resources")?;
    let layer_mask_len = cursor.read_u32("layer and mask info len")? as usize;
    cursor.skip(layer_mask_len, "layer and mask info")?;
    decode_image_data(cursor.remaining_slice(), &header)
}

fn read_u32_be(reader: &mut impl Read, label: &str) -> Result<u32> {
    let mut raw = [0u8; 4];
    reader
        .read_exact(&mut raw)
        .map_err(|error| decoder_error(format!("{label}: {error}")))?;
    Ok(u32::from_be_bytes(raw))
}

fn seek_skip_u32(
    reader: &mut (impl Read + Seek),
    len: u32,
    file_size: u64,
    label: &str,
) -> Result<()> {
    let target = reader
        .stream_position()
        .map_err(|error| decoder_error(format!("{label}: {error}")))?
        .checked_add(u64::from(len))
        .ok_or_else(|| decoder_error(format!("{label}: offset overflow")))?;
    if target > file_size {
        return Err(decoder_error(format!(
            "{label}: unexpected EOF (need {len} bytes)"
        )));
    }
    reader
        .seek(SeekFrom::Start(target))
        .map_err(|error| decoder_error(format!("{label}: {error}")))?;
    Ok(())
}

/// Stage 1: opens `path`, seeks directly past Color Mode Data, Image
/// Resources, and Layer and Mask Information (skipping tens/hundreds of MB
/// Stage 1: reads a PSD from any seekable reader by seeking directly past
/// Layer and Mask Information, reading only the merged composite Image Data
/// section, and decoding the composite preview.
pub fn read_psd_composite_reader<R: Read + Seek>(
    mut reader: R,
    file_size: u64,
) -> Result<PixelBuffer> {
    let mut header_bytes = [0u8; 26];
    reader
        .read_exact(&mut header_bytes)
        .map_err(|error| decoder_error(format!("PSD header: unexpected EOF ({error})")))?;
    let header = read_psd_header(&header_bytes)?;
    let color_mode_len = read_u32_be(&mut reader, "color mode data len")?;
    seek_skip_u32(&mut reader, color_mode_len, file_size, "color mode data")?;
    let resources_len = read_u32_be(&mut reader, "image resources len")?;
    seek_skip_u32(&mut reader, resources_len, file_size, "image resources")?;
    let layer_mask_len = read_u32_be(&mut reader, "layer and mask info len")?;
    seek_skip_u32(
        &mut reader,
        layer_mask_len,
        file_size,
        "layer and mask info",
    )?;
    let pos = reader.stream_position()?;
    let remaining = usize::try_from(file_size.saturating_sub(pos))
        .map_err(|_| decoder_error("PSD image data size overflow"))?;
    let mut image_data = Vec::new();
    image_data
        .try_reserve_exact(remaining)
        .map_err(|error| decoder_error(format!("PSD image data allocation failed: {error}")))?;
    reader.read_to_end(&mut image_data)?;
    decode_image_data(&image_data, &header)
}

/// Stage 1: reads a PSD file from disk by seeking directly past Layer and
/// Mask Information (avoiding reading tens or hundreds of megabytes of layer
/// payloads on disk or SMB/NAS), reads only the merged composite Image Data
/// section, immediately closes the OS file handle, and decodes the composite
/// preview. Returns `(preview, file_size_bytes)`.
pub fn read_psd_composite_with_size(path: &Path) -> Result<(PixelBuffer, u64)> {
    let file = File::open(path)?;
    let file_size = file.metadata()?.len();
    let preview = read_psd_composite_reader(file, file_size)?;
    Ok((preview, file_size))
}

/// Stage 1: reads a PSD file from disk by seeking directly past Layer and
/// Mask Information, releases the OS file handle immediately, and decodes
/// the merged composite preview.
pub fn read_psd_composite(path: &Path) -> Result<PixelBuffer> {
    read_psd_composite_with_size(path).map(|(preview, _)| preview)
}

struct RawMaskHeader {
    top: i32,
    left: i32,
    bottom: i32,
    right: i32,
    default_color: u8,
    flags: u8,
}

struct RawLayerRecord<'a> {
    name: String,
    top: i32,
    left: i32,
    bottom: i32,
    right: i32,
    opacity: u8,
    clipping: bool,
    blend_mode: PsdBlendMode,
    visible: bool,
    section: PsdLayerSection,
    mask_header: Option<RawMaskHeader>,
    raw_effects: Option<Vec<u8>>,
    channels: Vec<(i16, &'a [u8])>,
}

fn is_ali_signature(slice: &[u8]) -> bool {
    slice.len() >= 4 && (&slice[0..4] == b"8BIM" || &slice[0..4] == b"8B64")
}

fn parse_luni(payload: &[u8]) -> Result<String> {
    if payload.len() < 4 {
        return Err(decoder_error(
            "luni payload is shorter than its length field",
        ));
    }
    let count = usize::try_from(u32::from_be_bytes([
        payload[0], payload[1], payload[2], payload[3],
    ]))
    .map_err(|_| decoder_error("luni name length does not fit usize"))?;
    let byte_len = count
        .checked_mul(2)
        .ok_or_else(|| decoder_error("luni name byte length overflow"))?;
    let end = 4usize
        .checked_add(byte_len)
        .ok_or_else(|| decoder_error("luni name end overflow"))?;
    if end > payload.len() {
        return Err(decoder_error("luni UTF-16 name is truncated"));
    }
    let units: Vec<u16> = payload[4..end]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_be_bytes(*pair))
        .collect();
    let decoded =
        String::from_utf16(&units).map_err(|_| decoder_error("luni contains invalid UTF-16"))?;
    Ok(decoded.trim_end_matches('\0').to_string())
}

/// Decodes a PSD Pascal-string layer name. Valid UTF-8 is returned
/// directly; legacy Shift-JIS encoded names are decoded with
/// `encoding_rs::SHIFT_JIS`. A `luni` block (parsed separately) always
/// overrides this name.
pub fn decode_pascal_layer_name(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_owned(),
        Err(_) => {
            let (decoded, _) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(bytes);
            decoded.into_owned()
        }
    }
}

fn consume_additional_info_padding(cursor: &mut Cursor<'_>, data_len: usize) -> Result<()> {
    let pad4 = (4 - (data_len % 4)) % 4;
    let pad2 = data_len % 2;
    let remaining = cursor.remaining_slice();
    for padding in [0usize, pad2, pad4] {
        if padding > remaining.len() {
            continue;
        }
        if !remaining[..padding].iter().all(|byte| *byte == 0) {
            continue;
        }
        let tail = &remaining[padding..];
        if tail.is_empty() || (tail.len() >= 4 && is_ali_signature(tail)) {
            cursor.skip(padding, "additional layer info padding")?;
            return Ok(());
        }
    }
    Err(decoder_error(
        "invalid additional layer info padding or trailing data",
    ))
}

fn parse_additional_layer_info(
    bytes: &[u8],
    name: &mut String,
    section: &mut PsdLayerSection,
    blend_mode: &mut PsdBlendMode,
    raw_effects: &mut Option<Vec<u8>>,
) -> Result<()> {
    let mut cursor = Cursor::new(bytes);
    while cursor.remaining() > 0 {
        if cursor.remaining() < 12 {
            return Err(decoder_error("additional layer info block is truncated"));
        }
        let sig = cursor.read_4("ALI signature")?;
        if &sig != b"8BIM" && &sig != b"8B64" {
            return Err(decoder_error("invalid additional layer info signature"));
        }
        let key = cursor.read_4("ALI key")?;
        let len = cursor.read_u32("ALI length")? as usize;
        let payload = cursor.read_bytes(len, "ALI payload")?;
        match &key {
            b"luni" => {
                *name = parse_luni(payload)?;
            }
            b"lsct" | b"lsdk" => {
                if payload.len() < 4 {
                    return Err(decoder_error("lsct/lsdk payload is truncated"));
                }
                let kind = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                *section = match kind {
                    1 => PsdLayerSection::OpenFolder,
                    2 => PsdLayerSection::ClosedFolder,
                    3 => PsdLayerSection::FolderDivider,
                    _ => PsdLayerSection::Content,
                };
                if payload.len() >= 12 && &payload[4..8] == b"8BIM" {
                    *blend_mode =
                        PsdBlendMode::from_key([payload[8], payload[9], payload[10], payload[11]]);
                }
            }
            b"lfx2" => {
                *raw_effects = Some(payload.to_vec());
            }
            b"lrFX" if raw_effects.is_none() => {
                *raw_effects = Some(payload.to_vec());
            }
            b"lrFX" => {}
            _ => {}
        }
        consume_additional_info_padding(&mut cursor, len)?;
    }
    Ok(())
}

fn decode_layer_channel(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    let width_usize = width as usize;
    let height_usize = height as usize;
    let pixel_count = width_usize
        .checked_mul(height_usize)
        .ok_or_else(|| decoder_error("layer channel dimensions overflow"))?;
    let mut cursor = Cursor::new(data);
    if pixel_count == 0 {
        if data.is_empty() {
            return Ok(Vec::new());
        }
        let compression = cursor.read_u16("layer channel compression")?;
        return match compression {
            0..=3 => Ok(Vec::new()),
            other => Err(unsupported_error(format!(
                "unsupported PSD layer compression mode {other}"
            ))),
        };
    }
    let compression = cursor.read_u16("layer channel compression")?;
    match compression {
        0 => {
            let raw = cursor.read_bytes(pixel_count, "raw layer channel")?;
            Ok(raw.to_vec())
        }
        1 => {
            let mut row_lengths = Vec::new();
            row_lengths.try_reserve(height_usize).map_err(|error| {
                decoder_error(format!("layer PackBits row table alloc failed: {error}"))
            })?;
            for _ in 0..height_usize {
                row_lengths.push(cursor.read_u16("layer PackBits row length")? as usize);
            }
            let mut out = Vec::new();
            out.try_reserve(pixel_count)
                .map_err(|error| decoder_error(format!("layer channel alloc failed: {error}")))?;
            for row_len in row_lengths {
                let encoded = cursor.read_bytes(row_len, "layer PackBits row")?;
                packbits_decode_into(encoded, width_usize, &mut out)?;
            }
            Ok(out)
        }
        2 => zip_decode(cursor.remaining_slice(), pixel_count),
        3 => zip_predict_decode(cursor.remaining_slice(), width, height),
        other => Err(unsupported_error(format!(
            "unsupported PSD layer compression mode {other}"
        ))),
    }
}

fn checked_rect_dimensions(
    top: i32,
    left: i32,
    bottom: i32,
    right: i32,
    label: &str,
) -> Result<(u32, u32)> {
    let width = right
        .checked_sub(left)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| decoder_error(format!("{label} has invalid horizontal bounds")))?;
    let height = bottom
        .checked_sub(top)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| decoder_error(format!("{label} has invalid vertical bounds")))?;
    Ok((width, height))
}

fn require_plane<'a>(
    plane: Option<&'a [u8]>,
    expected_len: usize,
    label: &str,
) -> Result<&'a [u8]> {
    let plane = plane.ok_or_else(|| decoder_error(format!("missing {label}")))?;
    if plane.len() != expected_len {
        return Err(decoder_error(format!(
            "{label} length mismatch: expected {expected_len}, got {}",
            plane.len()
        )));
    }
    Ok(plane)
}

fn decode_layer_record(record: &RawLayerRecord<'_>, color_mode: u16) -> Result<PsdLayer> {
    let (width, height) = checked_rect_dimensions(
        record.top,
        record.left,
        record.bottom,
        record.right,
        "layer rectangle",
    )?;
    let mask_dimensions = match &record.mask_header {
        Some(header) => Some(checked_rect_dimensions(
            header.top,
            header.left,
            header.bottom,
            header.right,
            "layer mask rectangle",
        )?),
        None => None,
    };

    let decoded_channels = record
        .channels
        .par_iter()
        .map(
            |&(channel_id, raw_data)| -> Result<Option<(i16, Vec<u8>)>> {
                if !matches!(channel_id, -2..=2) {
                    return Ok(None);
                }
                let (channel_width, channel_height) = if channel_id == -2 {
                    mask_dimensions
                        .ok_or_else(|| decoder_error("mask channel has no mask rectangle"))?
                } else {
                    (width, height)
                };
                decode_layer_channel(raw_data, channel_width, channel_height)
                    .map(|data| Some((channel_id, data)))
            },
        )
        .collect::<Result<Vec<Option<(i16, Vec<u8>)>>>>()?;

    let mut ch_r: Option<Vec<u8>> = None;
    let mut ch_g: Option<Vec<u8>> = None;
    let mut ch_b: Option<Vec<u8>> = None;
    let mut ch_a: Option<Vec<u8>> = None;
    let mut ch_mask: Option<Vec<u8>> = None;
    for (channel_id, data) in decoded_channels.into_iter().flatten() {
        match channel_id {
            0 => ch_r = Some(data),
            1 => ch_g = Some(data),
            2 => ch_b = Some(data),
            -1 => ch_a = Some(data),
            -2 => ch_mask = Some(data),
            _ => {}
        }
    }

    let pixels = if width > 0 && height > 0 {
        let pixel_count = (width as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| decoder_error("layer pixel count overflow"))?;
        let rgba_len = pixel_count
            .checked_mul(4)
            .ok_or_else(|| decoder_error("layer RGBA length overflow"))?;
        let (r, g, b) = match color_mode {
            1 => {
                let gray = require_plane(ch_r.as_deref(), pixel_count, "grayscale layer channel")?;
                (gray, gray, gray)
            }
            3 => (
                require_plane(ch_r.as_deref(), pixel_count, "red layer channel")?,
                require_plane(ch_g.as_deref(), pixel_count, "green layer channel")?,
                require_plane(ch_b.as_deref(), pixel_count, "blue layer channel")?,
            ),
            other => {
                return Err(unsupported_error(format!(
                    "unsupported PSD layer color mode {other}"
                )));
            }
        };
        let alpha = ch_a
            .as_deref()
            .map(|plane| require_plane(Some(plane), pixel_count, "alpha layer channel"))
            .transpose()?;
        let mut rgba8 = Vec::new();
        rgba8
            .try_reserve(rgba_len)
            .map_err(|error| decoder_error(format!("layer RGBA alloc failed: {error}")))?;
        for i in 0..pixel_count {
            rgba8.push(r[i]);
            rgba8.push(g[i]);
            rgba8.push(b[i]);
            rgba8.push(alpha.map_or(255, |plane| plane[i]));
        }
        Some(pixel_buffer(width, height, rgba8)?)
    } else {
        None
    };

    let mask = record.mask_header.as_ref().map(|hdr| PsdLayerMask {
        top: hdr.top,
        left: hdr.left,
        bottom: hdr.bottom,
        right: hdr.right,
        default_color: hdr.default_color,
        flags: hdr.flags,
        data: ch_mask.unwrap_or_default(),
    });

    Ok(PsdLayer {
        name: record.name.clone(),
        top: record.top,
        left: record.left,
        bottom: record.bottom,
        right: record.right,
        opacity: record.opacity,
        clipping: record.clipping,
        blend_mode: record.blend_mode,
        visible: record.visible,
        section: record.section,
        pixels,
        mask,
        raw_effects: record.raw_effects.clone(),
    })
}

fn parse_layers(layer_mask_section: &[u8], color_mode: u16) -> Result<Vec<PsdLayer>> {
    if layer_mask_section.is_empty() {
        return Ok(Vec::new());
    }
    let mut cursor = Cursor::new(layer_mask_section);
    let layer_info_len = cursor.read_u32("layer info len")? as usize;
    if layer_info_len == 0 {
        return Ok(Vec::new());
    }
    let layer_info_bytes = cursor.read_bytes(layer_info_len, "layer info section")?;
    let mut info = Cursor::new(layer_info_bytes);
    let raw_layer_count = info.read_i16("layer count")?;
    let layer_count = raw_layer_count.unsigned_abs() as usize;
    if layer_count == 0 {
        return Ok(Vec::new());
    }

    let mut records = Vec::with_capacity(layer_count);
    let mut channel_specs: Vec<Vec<(i16, usize)>> = Vec::with_capacity(layer_count);

    for _ in 0..layer_count {
        let top = info.read_i32("layer top")?;
        let left = info.read_i32("layer left")?;
        let bottom = info.read_i32("layer bottom")?;
        let right = info.read_i32("layer right")?;
        let channel_count = info.read_u16("layer channel count")? as usize;
        let mut specs = Vec::with_capacity(channel_count);
        for _ in 0..channel_count {
            let channel_id = info.read_i16("layer channel id")?;
            let data_len = info.read_u32("layer channel data len")? as usize;
            specs.push((channel_id, data_len));
        }
        let blend_sig = info.read_4("layer blend signature")?;
        if &blend_sig != b"8BIM" {
            return Err(decoder_error("invalid layer blend signature"));
        }
        let mut blend_mode = PsdBlendMode::from_key(info.read_4("layer blend key")?);
        let opacity = info.read_u8("layer opacity")?;
        let clipping = info.read_u8("layer clipping")? != 0;
        let flags = info.read_u8("layer flags")?;
        let visible = (flags & 0x02) == 0;
        info.skip(1, "layer filler byte")?;

        let extra_len = info.read_u32("layer extra data len")? as usize;
        let extra_bytes = info.read_bytes(extra_len, "layer extra data")?;
        let mut extra = Cursor::new(extra_bytes);

        let mask_len = extra.read_u32("layer mask data len")? as usize;
        let mask_bytes = extra.read_bytes(mask_len, "layer mask data")?;
        let mask_header = if mask_bytes.len() >= 20 {
            let mut mc = Cursor::new(mask_bytes);
            Some(RawMaskHeader {
                top: mc.read_i32("mask top")?,
                left: mc.read_i32("mask left")?,
                bottom: mc.read_i32("mask bottom")?,
                right: mc.read_i32("mask right")?,
                default_color: mc.read_u8("mask default color")?,
                flags: mc.read_u8("mask flags")?,
            })
        } else {
            None
        };

        let ranges_len = extra.read_u32("layer blending ranges len")? as usize;
        extra.skip(ranges_len, "layer blending ranges")?;

        let pascal_len = extra.read_u8("layer pascal name len")? as usize;
        let pascal_bytes = extra.read_bytes(pascal_len, "layer pascal name")?;
        let mut name = decode_pascal_layer_name(pascal_bytes);
        let total_pascal = 1 + pascal_len;
        let pad = (4 - (total_pascal % 4)) % 4;
        if pad > 0 {
            extra.skip(pad, "layer pascal name pad")?;
        }

        let mut section = PsdLayerSection::Content;
        let mut raw_effects = None;
        parse_additional_layer_info(
            extra.remaining_slice(),
            &mut name,
            &mut section,
            &mut blend_mode,
            &mut raw_effects,
        )?;

        records.push(RawLayerRecord {
            name,
            top,
            left,
            bottom,
            right,
            opacity,
            clipping,
            blend_mode,
            visible,
            section,
            mask_header,
            raw_effects,
            channels: Vec::with_capacity(channel_count),
        });
        channel_specs.push(specs);
    }

    for (record, specs) in records.iter_mut().zip(channel_specs) {
        for (channel_id, data_len) in specs {
            let slice = info.read_bytes(data_len, "layer channel pixel data")?;
            record.channels.push((channel_id, slice));
        }
    }

    records
        .par_iter()
        .map(|record| decode_layer_record(record, color_mode))
        .collect()
}

fn parse_psd_document_bytes(bytes: &[u8], include_composite: bool) -> Result<PsdDocument> {
    let mut cursor = Cursor::new(bytes);
    let header = parse_header(&mut cursor)?;

    let color_mode_len = cursor.read_u32("color mode data len")? as usize;
    cursor.skip(color_mode_len, "color mode data")?;

    let resources_len = cursor.read_u32("image resources len")? as usize;
    let resources_bytes = cursor.read_bytes(resources_len, "image resources")?;
    let icc_profile = parse_icc_profile(resources_bytes)?;

    let layer_mask_len = cursor.read_u32("layer and mask info len")? as usize;
    let layer_mask_bytes = cursor.read_bytes(layer_mask_len, "layer and mask info")?;
    let layers = parse_layers(layer_mask_bytes, header.color_mode)?;

    let composite_preview = if include_composite && cursor.remaining() > 0 {
        Some(decode_image_data(cursor.remaining_slice(), &header)?)
    } else {
        None
    };

    Ok(PsdDocument {
        header,
        layers,
        composite_preview,
        icc_profile,
    })
}

/// Stage 2: parses the full PSD document from memory, extracting ICC
/// profile (Image Resource `1039`), decoding all layers in parallel via
/// `rayon`, and decoding the trailing composite preview if present.
pub fn read_psd_document_bytes(bytes: &[u8]) -> Result<PsdDocument> {
    parse_psd_document_bytes(bytes, true)
}

/// Stage 2 (staged-load variant): parses header, ICC profile, and all layers
/// from memory while skipping the trailing merged composite preview (which
/// Stage 1 already decoded). Saves a full-canvas decode and RGBA allocation.
pub fn read_psd_document_layers_only_bytes(bytes: &[u8]) -> Result<PsdDocument> {
    parse_psd_document_bytes(bytes, false)
}

/// Stage 2: reads a PSD file from disk, releases the OS file handle
/// immediately, and parses the full document.
pub fn read_psd_document(path: &Path) -> Result<PsdDocument> {
    let bytes = fs::read(path)?;
    read_psd_document_bytes(&bytes)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use viewer_core::annotation::{AnnotationDoc, AnnotationItem, AnnotationKind};
    use viewer_core::traits::MediaExporter;

    use super::*;
    use crate::codec::packbits_encode;
    use crate::writer::{write_two_layer_psd_bytes, TwoLayerPsdExporter};

    fn solid_buffer(width: u32, height: u32, rgba: [u8; 4]) -> PixelBuffer {
        let mut rgba8 = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            rgba8.extend_from_slice(&rgba);
        }
        PixelBuffer::new(width, height, rgba8).unwrap()
    }

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn build_minimal_composite_psd(
        width: u32,
        height: u32,
        compression: u16,
        planes: &[Vec<u8>],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"8BPS");
        out.extend_from_slice(&1u16.to_be_bytes());
        out.extend_from_slice(&[0u8; 6]);
        out.extend_from_slice(&(planes.len() as u16).to_be_bytes());
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.extend_from_slice(&8u16.to_be_bytes());
        out.extend_from_slice(&3u16.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes()); // color mode
        out.extend_from_slice(&0u32.to_be_bytes()); // resources
        out.extend_from_slice(&0u32.to_be_bytes()); // layer/mask
        out.extend_from_slice(&compression.to_be_bytes());

        match compression {
            0 => {
                for plane in planes {
                    out.extend_from_slice(plane);
                }
            }
            1 => {
                let mut encoded_rows = Vec::new();
                let mut row_lens = Vec::new();
                for plane in planes {
                    for row in plane.chunks_exact(width as usize) {
                        let enc = packbits_encode(row);
                        row_lens.push(enc.len() as u16);
                        encoded_rows.push(enc);
                    }
                }
                for len in row_lens {
                    out.extend_from_slice(&len.to_be_bytes());
                }
                for row in encoded_rows {
                    out.extend_from_slice(&row);
                }
            }
            2 => {
                let mut joined = Vec::new();
                for plane in planes {
                    joined.extend_from_slice(plane);
                }
                out.extend_from_slice(&zlib_compress(&joined));
            }
            3 => {
                let mut predicted = Vec::new();
                for plane in planes {
                    for row in plane.chunks_exact(width as usize) {
                        predicted.push(row[0]);
                        for i in 1..row.len() {
                            predicted.push(row[i].wrapping_sub(row[i - 1]));
                        }
                    }
                }
                out.extend_from_slice(&zlib_compress(&predicted));
            }
            _ => unreachable!(),
        }
        out
    }

    #[test]
    fn pascal_layer_names_decode_shift_jis_and_utf8() {
        let (shift_jis, _, _) = encoding_rs::SHIFT_JIS.encode("線画");
        let decoded = decode_pascal_layer_name(&shift_jis);
        assert_eq!(decoded, "線画");
        assert!(!decoded.contains('\u{fffd}'));

        let (shift_jis, _, _) = encoding_rs::SHIFT_JIS.encode("背景");
        assert_eq!(decode_pascal_layer_name(&shift_jis), "背景");
        assert_eq!(decode_pascal_layer_name("背景".as_bytes()), "背景");
    }
    #[test]
    fn round_trip_japanese_layer_names_stage1_and_stage2() {
        let base = solid_buffer(4, 3, [20, 40, 60, 255]);
        let mut ann = solid_buffer(4, 3, [0, 0, 0, 0]);
        ann.rgba8[0..4].copy_from_slice(&[255, 0, 0, 255]);

        let bytes = write_two_layer_psd_bytes(&base, &ann, "ベース_原画", "注釈_赤入れ").unwrap();

        let stage1 = read_psd_composite_bytes(&bytes).unwrap();
        assert_eq!(stage1.width, 4);
        let layers_only = read_psd_document_layers_only_bytes(&bytes).unwrap();
        assert!(layers_only.composite_preview.is_none());
        assert_eq!(layers_only.layers.len(), 2);
        assert_eq!(stage1.height, 3);
        assert_eq!(&stage1.rgba8[0..4], &[255, 0, 0, 255]);
        assert_eq!(&stage1.rgba8[4..8], &[20, 40, 60, 255]);

        let doc = read_psd_document_bytes(&bytes).unwrap();
        assert_eq!(doc.header.width, 4);
        assert_eq!(doc.header.height, 3);
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[0].name, "ベース_原画");
        assert_eq!(doc.layers[1].name, "注釈_赤入れ");
        assert!(doc.layers[0].visible);
        assert!(doc.layers[1].visible);
        assert_eq!(doc.layers[0].pixels.as_ref().unwrap().rgba8, base.rgba8);
        assert_eq!(doc.layers[1].pixels.as_ref().unwrap().rgba8, ann.rgba8);
        assert_eq!(doc.composite_preview.as_ref().unwrap().rgba8, stage1.rgba8);
    }

    #[test]
    fn two_layer_exporter_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("annotated.psd");
        let base = solid_buffer(8, 8, [255, 255, 255, 255]);
        let mut ann_doc = AnnotationDoc::new();
        ann_doc
            .add_item(
                AnnotationItem::new(
                    AnnotationKind::Stroke {
                        points: vec![[0.5, 0.5]],
                    },
                    0,
                    0,
                )
                .unwrap(),
            )
            .unwrap();

        let exporter = TwoLayerPsdExporter::new();
        exporter.export(&ann_doc, 0, &base, &out_path).unwrap();

        let preview = read_psd_composite(&out_path).unwrap();
        assert_eq!(preview.width, 8);
        assert_eq!(preview.height, 8);

        let parsed = read_psd_document(&out_path).unwrap();
        assert_eq!(parsed.layers.len(), 2);
        assert_eq!(parsed.layers[0].name, "Base");
        assert_eq!(parsed.layers[1].name, "Annotation");
        let expected_annotation =
            media_annotate::render_annotation_layer(&ann_doc, 0, 8, 8).unwrap();
        let expected_preview = media_annotate::composite_over(&base, &expected_annotation).unwrap();
        assert_eq!(preview.rgba8, expected_preview.rgba8);
        assert_eq!(parsed.layers[0].pixels.as_ref().unwrap().rgba8, base.rgba8);
        assert_eq!(
            parsed.layers[1].pixels.as_ref().unwrap().rgba8,
            expected_annotation.rgba8
        );
        assert_eq!(
            parsed.composite_preview.as_ref().unwrap().rgba8,
            expected_preview.rgba8
        );
    }

    #[test]
    fn decode_packbits_zip_and_zip_predict_composites() {
        let r = vec![10, 20, 30, 40, 50, 60];
        let g = vec![1, 2, 3, 4, 5, 6];
        let b = vec![100, 110, 120, 130, 140, 150];
        let planes = vec![r.clone(), g.clone(), b.clone()];

        for compression in [0u16, 1, 2, 3] {
            let bytes = build_minimal_composite_psd(3, 2, compression, &planes);
            let decoded = read_psd_composite_bytes(&bytes).unwrap();
            assert_eq!(decoded.width, 3);
            assert_eq!(decoded.height, 2);
            for i in 0..6 {
                assert_eq!(
                    &decoded.rgba8[i * 4..i * 4 + 4],
                    &[r[i], g[i], b[i], 255],
                    "compression {compression} pixel {i}"
                );
            }
        }
    }

    #[test]
    fn parse_folder_clipping_mask_icc_and_lfx2_metadata() {
        let icc_payload = b"FAKE_ICC_PROFILE_BYTES";
        let mut resources = Vec::new();
        resources.extend_from_slice(b"8BIM");
        resources.extend_from_slice(&1039u16.to_be_bytes());
        resources.push(0); // empty Pascal name
        resources.push(0); // pad to 2 bytes
        resources.extend_from_slice(&(icc_payload.len() as u32).to_be_bytes());
        resources.extend_from_slice(icc_payload);

        let lfx2_payload = b"LFX2DATA";

        // Build one 1x1 layer with clipping=true, mask (1x1), lsct=OpenFolder+PassThrough, lfx2.
        let mut extra = Vec::new();
        // Mask data (20 bytes): top=0, left=0, bottom=1, right=1, default_color=255, flags=0x04
        extra.extend_from_slice(&20u32.to_be_bytes());
        extra.extend_from_slice(&0i32.to_be_bytes());
        extra.extend_from_slice(&0i32.to_be_bytes());
        extra.extend_from_slice(&1i32.to_be_bytes());
        extra.extend_from_slice(&1i32.to_be_bytes());
        extra.push(255);
        extra.push(0x04);
        extra.extend_from_slice(&[0u8; 2]);
        // Blending ranges (0)
        extra.extend_from_slice(&0u32.to_be_bytes());
        // Pascal name "F" (len=1, "F", 2 pad bytes -> 4 bytes)
        extra.push(1);
        extra.push(b'F');
        extra.extend_from_slice(&[0u8; 2]);
        // ALI: lsct (OpenFolder=1, 8BIM, pass) -> 12 bytes
        extra.extend_from_slice(b"8BIM");
        extra.extend_from_slice(b"lsct");
        extra.extend_from_slice(&12u32.to_be_bytes());
        extra.extend_from_slice(&1u32.to_be_bytes());
        extra.extend_from_slice(b"8BIM");
        extra.extend_from_slice(b"pass");
        // ALI: lfx2 -> 8 bytes
        extra.extend_from_slice(b"8BIM");
        extra.extend_from_slice(b"lfx2");
        extra.extend_from_slice(&(lfx2_payload.len() as u32).to_be_bytes());
        extra.extend_from_slice(lfx2_payload);

        let mut layer_info_body = Vec::new();
        layer_info_body.extend_from_slice(&1i16.to_be_bytes()); // 1 layer
        layer_info_body.extend_from_slice(&0i32.to_be_bytes()); // top
        layer_info_body.extend_from_slice(&0i32.to_be_bytes()); // left
        layer_info_body.extend_from_slice(&1i32.to_be_bytes()); // bottom
        layer_info_body.extend_from_slice(&1i32.to_be_bytes()); // right
        layer_info_body.extend_from_slice(&4u16.to_be_bytes()); // R, G, B, Mask(-2)
        for ch_id in [0i16, 1, 2, -2] {
            layer_info_body.extend_from_slice(&ch_id.to_be_bytes());
            layer_info_body.extend_from_slice(&3u32.to_be_bytes()); // 2 compression + 1 byte
        }
        layer_info_body.extend_from_slice(b"8BIM");
        layer_info_body.extend_from_slice(b"norm");
        layer_info_body.push(200); // opacity
        layer_info_body.push(1); // clipping = true
        layer_info_body.push(0); // visible
        layer_info_body.push(0); // filler
        layer_info_body.extend_from_slice(&(extra.len() as u32).to_be_bytes());
        layer_info_body.extend_from_slice(&extra);

        // Channel pixel data: R=10, G=20, B=30, Mask=128 (Raw)
        for val in [10u8, 20, 30, 128] {
            layer_info_body.extend_from_slice(&0u16.to_be_bytes());
            layer_info_body.push(val);
        }
        if layer_info_body.len() % 2 != 0 {
            layer_info_body.push(0);
        }

        let mut layer_mask_body = Vec::new();
        layer_mask_body.extend_from_slice(&(layer_info_body.len() as u32).to_be_bytes());
        layer_mask_body.extend_from_slice(&layer_info_body);
        layer_mask_body.extend_from_slice(&0u32.to_be_bytes()); // global mask

        let mut psd = Vec::new();
        psd.extend_from_slice(b"8BPS");
        psd.extend_from_slice(&1u16.to_be_bytes());
        psd.extend_from_slice(&[0u8; 6]);
        psd.extend_from_slice(&3u16.to_be_bytes());
        psd.extend_from_slice(&1u32.to_be_bytes());
        psd.extend_from_slice(&1u32.to_be_bytes());
        psd.extend_from_slice(&8u16.to_be_bytes());
        psd.extend_from_slice(&3u16.to_be_bytes());
        psd.extend_from_slice(&0u32.to_be_bytes()); // color mode
        psd.extend_from_slice(&(resources.len() as u32).to_be_bytes());
        psd.extend_from_slice(&resources);
        psd.extend_from_slice(&(layer_mask_body.len() as u32).to_be_bytes());
        psd.extend_from_slice(&layer_mask_body);

        let doc = read_psd_document_bytes(&psd).unwrap();
        assert_eq!(doc.icc_profile.as_deref(), Some(icc_payload.as_slice()));
        assert_eq!(doc.layers.len(), 1);
        let layer = &doc.layers[0];
        assert_eq!(layer.section, PsdLayerSection::OpenFolder);
        assert_eq!(layer.blend_mode, PsdBlendMode::PassThrough);
        assert!(layer.clipping);
        assert_eq!(layer.opacity, 200);
        assert_eq!(layer.raw_effects.as_deref(), Some(lfx2_payload.as_slice()));
        let mask = layer.mask.as_ref().expect("mask present");
        assert!(mask.is_inverted());
        assert!(!mask.is_disabled());
        assert_eq!(mask.default_color, 255);
        assert_eq!(mask.data, vec![128]);
    }

    #[test]
    fn reject_malformed_and_unsupported_psds() {
        assert!(matches!(read_psd_header(&[]), Err(MediaError::Decoder(_))));
        assert!(matches!(
            read_psd_header(b"NOT_A_PSD_HEADER_AT_ALL!!!"),
            Err(MediaError::Decoder(_))
        ));

        // PSB v2 header -> UnsupportedFormat
        let mut psb = vec![0u8; 26];
        psb[0..4].copy_from_slice(b"8BPS");
        psb[4..6].copy_from_slice(&2u16.to_be_bytes());
        assert!(matches!(
            read_psd_header(&psb),
            Err(MediaError::UnsupportedFormat(_))
        ));

        // Truncated section length -> Decoder error, no panic
        let mut truncated = Vec::new();
        truncated.extend_from_slice(b"8BPS");
        truncated.extend_from_slice(&1u16.to_be_bytes());
        truncated.extend_from_slice(&[0u8; 6]);
        truncated.extend_from_slice(&3u16.to_be_bytes());
        truncated.extend_from_slice(&1u32.to_be_bytes());
        truncated.extend_from_slice(&1u32.to_be_bytes());
        truncated.extend_from_slice(&8u16.to_be_bytes());
        truncated.extend_from_slice(&3u16.to_be_bytes());
        truncated.extend_from_slice(&9999u32.to_be_bytes()); // oversized color mode len
        assert!(matches!(
            read_psd_composite_bytes(&truncated),
            Err(MediaError::Decoder(_))
        ));
        assert!(matches!(
            read_psd_document_bytes(&truncated),
            Err(MediaError::Decoder(_))
        ));
    }

    #[test]
    fn read_psd_composite_with_size_seeks_past_layer_payload_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layered.psd");
        let mut psd = Vec::new();
        psd.extend_from_slice(b"8BPS");
        psd.extend_from_slice(&1u16.to_be_bytes());
        psd.extend_from_slice(&[0u8; 6]);
        psd.extend_from_slice(&3u16.to_be_bytes()); // RGB
        psd.extend_from_slice(&1u32.to_be_bytes()); // height
        psd.extend_from_slice(&2u32.to_be_bytes()); // width
        psd.extend_from_slice(&8u16.to_be_bytes()); // depth
        psd.extend_from_slice(&3u16.to_be_bytes()); // RGB mode
        psd.extend_from_slice(&0u32.to_be_bytes()); // color mode len
        psd.extend_from_slice(&0u32.to_be_bytes()); // image resources len
                                                    // Large opaque layer & mask section that Stage 1 must seek past.
        let fake_layers = vec![0xAAu8; 64 * 1024];
        psd.extend_from_slice(&(fake_layers.len() as u32).to_be_bytes());
        psd.extend_from_slice(&fake_layers);
        // Raw (compression 0) 2x1 RGB merged composite: (10,20,30), (40,50,60).
        psd.extend_from_slice(&0u16.to_be_bytes());
        psd.extend_from_slice(&[10, 40, 20, 50, 30, 60]);
        fs::write(&path, &psd).unwrap();

        let (streaming, size) = read_psd_composite_with_size(&path).unwrap();
        let from_bytes = read_psd_composite_bytes(&psd).unwrap();
        assert_eq!(size, psd.len() as u64);
        assert_eq!(streaming, from_bytes);
        assert_eq!(streaming.rgba8, vec![10, 20, 30, 255, 40, 50, 60, 255]);
    }
}
