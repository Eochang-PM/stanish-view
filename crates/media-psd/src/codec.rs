use std::io::Read;

use flate2::read::ZlibDecoder;
use viewer_core::error::{MediaError, Result};

fn decoder_error(message: impl Into<String>) -> MediaError {
    MediaError::Decoder(message.into())
}

/// Decodes PackBits-compressed bytes directly into `output`, appending
/// exactly `expected_len` bytes without allocating a temporary per-scanline
/// buffer.
pub fn packbits_decode_into(src: &[u8], expected_len: usize, output: &mut Vec<u8>) -> Result<()> {
    let start_len = output.len();
    let target_len = start_len
        .checked_add(expected_len)
        .ok_or_else(|| decoder_error("PackBits output length overflow"))?;
    output
        .try_reserve(expected_len)
        .map_err(|error| decoder_error(format!("PackBits output allocation failed: {error}")))?;
    let mut position = 0usize;
    while position < src.len() {
        if output.len() == target_len {
            return Err(decoder_error("PackBits data exceeds expected length"));
        }
        let control = src[position] as i8;
        position = position
            .checked_add(1)
            .ok_or_else(|| decoder_error("PackBits cursor overflow"))?;
        match control {
            0..=127 => {
                let count = control as usize + 1;
                let end = position
                    .checked_add(count)
                    .ok_or_else(|| decoder_error("PackBits literal length overflow"))?;
                if end > src.len() {
                    return Err(decoder_error("PackBits literal is truncated"));
                }
                let new_len = output
                    .len()
                    .checked_add(count)
                    .ok_or_else(|| decoder_error("PackBits output length overflow"))?;
                if new_len > target_len {
                    return Err(decoder_error("PackBits output exceeds expected length"));
                }
                output.extend_from_slice(&src[position..end]);
                position = end;
            }
            -127..=-1 => {
                let count = (1i16 - control as i16) as usize;
                if position >= src.len() {
                    return Err(decoder_error("PackBits repeat value is missing"));
                }
                let new_len = output
                    .len()
                    .checked_add(count)
                    .ok_or_else(|| decoder_error("PackBits output length overflow"))?;
                if new_len > target_len {
                    return Err(decoder_error("PackBits output exceeds expected length"));
                }
                output.resize(new_len, src[position]);
                position = position
                    .checked_add(1)
                    .ok_or_else(|| decoder_error("PackBits cursor overflow"))?;
            }
            -128 => {}
        }
    }
    let decoded = output.len() - start_len;
    if decoded != expected_len {
        return Err(decoder_error(format!(
            "PackBits length mismatch: expected {expected_len}, got {decoded}"
        )));
    }
    Ok(())
}

pub fn packbits_decode(src: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    packbits_decode_into(src, expected_len, &mut output)?;
    Ok(output)
}

pub fn packbits_encode(src: &[u8]) -> Vec<u8> {
    let mut output = Vec::new();
    let mut position = 0usize;
    while position < src.len() {
        let mut run_len = 1usize;
        while run_len < 128
            && position + run_len < src.len()
            && src[position + run_len] == src[position]
        {
            run_len += 1;
        }
        if run_len >= 3 {
            output.push((1i16 - run_len as i16) as i8 as u8);
            output.push(src[position]);
            position += run_len;
            continue;
        }
        let literal_start = position;
        position += run_len;
        while position < src.len() && position - literal_start < 128 {
            let mut next_run = 1usize;
            while next_run < 3
                && position + next_run < src.len()
                && src[position + next_run] == src[position]
            {
                next_run += 1;
            }
            if next_run >= 3 {
                break;
            }
            position += next_run;
        }
        let literal_len = position - literal_start;
        output.push((literal_len - 1) as u8);
        output.extend_from_slice(&src[literal_start..position]);
    }
    output
}

pub fn zip_decode(src: &[u8], expected_len: usize) -> Result<Vec<u8>> {
    let limit = expected_len
        .checked_add(1)
        .ok_or_else(|| decoder_error("ZIP expected length overflow"))?;
    let limit_u64 =
        u64::try_from(limit).map_err(|_| decoder_error("ZIP expected length does not fit u64"))?;
    let mut output = Vec::new();
    output
        .try_reserve(expected_len)
        .map_err(|error| decoder_error(format!("ZIP output allocation failed: {error}")))?;
    let decoder = ZlibDecoder::new(src);
    let mut limited = decoder.take(limit_u64);
    limited
        .read_to_end(&mut output)
        .map_err(|error| decoder_error(format!("ZIP decompression failed: {error}")))?;
    if output.len() > expected_len {
        return Err(decoder_error("ZIP output exceeds expected length"));
    }
    if output.len() != expected_len {
        return Err(decoder_error(format!(
            "ZIP length mismatch: expected {expected_len}, got {}",
            output.len()
        )));
    }
    Ok(output)
}

pub fn zip_predict_decode(src: &[u8], width: u32, height: u32) -> Result<Vec<u8>> {
    if width == 0 || height == 0 {
        return Err(decoder_error(
            "ZIP prediction dimensions must be greater than zero",
        ));
    }
    let width_usize = width as usize;
    let height_usize = height as usize;
    let expected_len = width_usize
        .checked_mul(height_usize)
        .ok_or_else(|| decoder_error("ZIP prediction dimensions overflow"))?;
    let mut output = zip_decode(src, expected_len)?;
    for y in 0..height_usize {
        let row_start = y
            .checked_mul(width_usize)
            .ok_or_else(|| decoder_error("ZIP prediction row offset overflow"))?;
        for x in 1..width_usize {
            let index = row_start + x;
            output[index] = output[index].wrapping_add(output[index - 1]);
        }
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::ZlibEncoder;
    use flate2::Compression;

    use super::*;

    fn zip_compress(data: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn packbits_round_trip_and_malformed_inputs() {
        let data = [vec![7u8; 300], vec![1, 2, 3, 4, 5], vec![9; 2]].concat();
        let encoded = packbits_encode(&data);
        assert_eq!(packbits_decode(&encoded, data.len()).unwrap(), data);
        assert!(matches!(
            packbits_decode(&[2, 1], 3),
            Err(MediaError::Decoder(_))
        ));
        assert!(matches!(
            packbits_decode(&[0, 1, 2], 1),
            Err(MediaError::Decoder(_))
        ));
        assert!(matches!(
            packbits_decode(&[0xfe], 3),
            Err(MediaError::Decoder(_))
        ));
    }

    #[test]
    fn zip_round_trip_and_overflow_guard() {
        let data = [1u8, 2, 3, 4, 5];
        let encoded = zip_compress(&data);
        assert_eq!(zip_decode(&encoded, data.len()).unwrap(), data);
        assert!(matches!(
            zip_decode(&encoded, 3),
            Err(MediaError::Decoder(_))
        ));
        assert!(matches!(
            zip_decode(&encoded, 6),
            Err(MediaError::Decoder(_))
        ));
    }

    #[test]
    fn zip_prediction_restores_horizontal_deltas() {
        let predicted = [1, 1, 1, 10, 10, 10];
        let encoded = zip_compress(&predicted);
        assert_eq!(
            zip_predict_decode(&encoded, 3, 2).unwrap(),
            [1, 2, 3, 10, 20, 30]
        );
        assert!(matches!(
            zip_predict_decode(&encoded, 4, 2),
            Err(MediaError::Decoder(_))
        ));
    }
}
