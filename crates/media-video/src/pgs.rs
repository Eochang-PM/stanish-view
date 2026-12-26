#![forbid(unsafe_code)]
//! Pure-Rust Blu-ray PGS (`hdmv_pgs_subtitle` / `.sup`) bitmap subtitle decoder.
//!
//! Demuxes embedded PGS tracks via `ffmpeg -c:s copy -f sup pipe:1` (stream copy,
//! no re-encoding) or loads external `.sup` files, parses PCS/PDS/ODS/END segments,
//! keeps cues compact in RLE form, and decodes only the currently displayed cue
//! into RGBA8 pixels on demand.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

use viewer_core::error::{MediaError, Result};

use crate::ffmpeg::{configure_hidden_command, FfmpegToolchain};

const PGS_MAGIC: [u8; 2] = *b"PG";
const SEG_PDS: u8 = 0x14;
const SEG_ODS: u8 = 0x15;
const SEG_PCS: u8 = 0x16;
const SEG_END: u8 = 0x80;

/// One RLE-compressed bitmap object placed on the Blu-ray video canvas.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgsObjectRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub crop: Option<(u16, u16, u16, u16)>,
    pub rle: Vec<u8>,
}

/// One timed PGS display set containing 1+ bitmap objects and their shared palette.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BitmapSubtitleCue {
    pub start_ns: u64,
    pub end_ns: u64,
    pub canvas_width: u16,
    pub canvas_height: u16,
    pub palette: Arc<[[u8; 4]; 256]>,
    pub objects: Vec<PgsObjectRect>,
}

/// A decoded RGBA8 bitmap ready to upload as a transient GPU texture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedBitmapSubtitle {
    pub canvas_width: u16,
    pub canvas_height: u16,
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    pub rgba: Vec<u8>,
}

/// Time-sorted collection of PGS bitmap subtitle cues.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BitmapSubtitleTrack {
    pub cues: Vec<BitmapSubtitleCue>,
}

impl BitmapSubtitleTrack {
    /// Returns the index of the active bitmap cue at `pts_ns`, if any.
    pub fn active_cue_index_at(&self, pts_ns: u64) -> Option<usize> {
        if self.cues.is_empty() {
            return None;
        }
        let upper = self.cues.partition_point(|c| c.start_ns <= pts_ns);
        if upper == 0 {
            return None;
        }
        let idx = upper - 1;
        let cue = &self.cues[idx];
        if pts_ns >= cue.start_ns && pts_ns < cue.end_ns {
            Some(idx)
        } else {
            None
        }
    }

    /// Decodes all bitmap objects in cue `index` into straight RGBA8 buffers.
    pub fn decode_cue(&self, index: usize) -> Vec<DecodedBitmapSubtitle> {
        let Some(cue) = self.cues.get(index) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(cue.objects.len());
        for obj in &cue.objects {
            if obj.width == 0 || obj.height == 0 {
                continue;
            }
            let indices = decode_pgs_rle(&obj.rle, usize::from(obj.width), usize::from(obj.height));
            let (src_x, src_y, dst_w, dst_h) = match obj.crop {
                Some((cx, cy, cw, ch))
                    if cw > 0
                        && ch > 0
                        && u32::from(cx) + u32::from(cw) <= u32::from(obj.width)
                        && u32::from(cy) + u32::from(ch) <= u32::from(obj.height) =>
                {
                    (
                        usize::from(cx),
                        usize::from(cy),
                        usize::from(cw),
                        usize::from(ch),
                    )
                }
                _ => (0, 0, usize::from(obj.width), usize::from(obj.height)),
            };
            let stride = usize::from(obj.width);
            let mut rgba = vec![0u8; dst_w * dst_h * 4];
            for row in 0..dst_h {
                let src_row = (src_y + row) * stride + src_x;
                let dst_row = row * dst_w * 4;
                for col in 0..dst_w {
                    let pal_idx = usize::from(indices[src_row + col]);
                    let px = cue.palette[pal_idx];
                    let off = dst_row + col * 4;
                    rgba[off..off + 4].copy_from_slice(&px);
                }
            }
            out.push(DecodedBitmapSubtitle {
                canvas_width: cue.canvas_width,
                canvas_height: cue.canvas_height,
                x: obj.x,
                y: obj.y,
                width: dst_w as u16,
                height: dst_h as u16,
                rgba,
            });
        }
        out
    }
}

#[derive(Clone)]
struct PendingCompObj {
    object_id: u16,
    x: u16,
    y: u16,
    crop: Option<(u16, u16, u16, u16)>,
}

struct PendingPcs {
    pts_ns: u64,
    video_width: u16,
    video_height: u16,
    palette_id: u8,
    objects: Vec<PendingCompObj>,
}

#[derive(Clone)]
struct StoredObject {
    width: u16,
    height: u16,
    rle: Vec<u8>,
}

fn pts_90khz_to_ns(pts: u32) -> u64 {
    ((u64::from(pts) as u128) * 100_000 / 9) as u64
}

fn ycbcra_to_rgba(y: u8, cr: u8, cb: u8, a: u8, hd_bt709: bool) -> [u8; 4] {
    if a == 0 {
        return [0, 0, 0, 0];
    }
    let yf = f32::from(y) - 16.0;
    let crf = f32::from(cr) - 128.0;
    let cbf = f32::from(cb) - 128.0;
    let (r, g, b) = if hd_bt709 {
        (
            1.164 * yf + 1.793 * crf,
            1.164 * yf - 0.213 * cbf - 0.533 * crf,
            1.164 * yf + 2.112 * cbf,
        )
    } else {
        (
            1.164 * yf + 1.596 * crf,
            1.164 * yf - 0.392 * cbf - 0.813 * crf,
            1.164 * yf + 2.017 * cbf,
        )
    };
    [
        r.round().clamp(0.0, 255.0) as u8,
        g.round().clamp(0.0, 255.0) as u8,
        b.round().clamp(0.0, 255.0) as u8,
        a,
    ]
}

/// Decodes PGS RLE bytes into `width * height` 8-bit palette indices.
pub fn decode_pgs_rle(rle: &[u8], width: usize, height: usize) -> Vec<u8> {
    let total = width.saturating_mul(height);
    let mut out = vec![0u8; total];
    if total == 0 {
        return out;
    }
    let mut x = 0usize;
    let mut y = 0usize;
    let mut i = 0usize;

    while i < rle.len() && y < height {
        let b1 = rle[i];
        i += 1;
        if b1 != 0 {
            if x < width {
                out[y * width + x] = b1;
                x += 1;
            }
            continue;
        }
        if i >= rle.len() {
            break;
        }
        let b2 = rle[i];
        i += 1;
        if b2 == 0 {
            // End of line.
            x = 0;
            y += 1;
            continue;
        }
        let (run_len, color) = match b2 & 0xC0 {
            0x00 => (usize::from(b2 & 0x3F), 0u8),
            0x40 => {
                if i >= rle.len() {
                    break;
                }
                let len = (usize::from(b2 & 0x3F) << 8) | usize::from(rle[i]);
                i += 1;
                (len, 0u8)
            }
            0x80 => {
                if i >= rle.len() {
                    break;
                }
                let c = rle[i];
                i += 1;
                (usize::from(b2 & 0x3F), c)
            }
            _ => {
                if i + 1 >= rle.len() {
                    break;
                }
                let len = (usize::from(b2 & 0x3F) << 8) | usize::from(rle[i]);
                let c = rle[i + 1];
                i += 2;
                (len, c)
            }
        };
        let row_base = y * width;
        let end_x = (x + run_len).min(width);
        if color != 0 && x < end_x {
            out[row_base + x..row_base + end_x].fill(color);
        }
        x = end_x;
    }
    out
}

/// Incremental streaming parser for Blu-ray `.sup` (PGS) byte streams.
///
/// Feeds arbitrarily chunked bytes from a live `ffmpeg -f sup pipe:1` pipe and
/// appends completed [`BitmapSubtitleCue`]s into `cues` immediately as each
/// `END` (`0x80`) segment arrives.
pub struct PgsStreamParser {
    pts_offset_ns: u64,
    buf: Vec<u8>,
    palettes: HashMap<u8, Arc<[[u8; 4]; 256]>>,
    objects: HashMap<u16, StoredObject>,
    pending_pcs: Option<PendingPcs>,
    last_hd_bt709: bool,
}

impl PgsStreamParser {
    pub fn new(pts_offset_ns: u64) -> Self {
        Self {
            pts_offset_ns,
            buf: Vec::new(),
            palettes: HashMap::new(),
            objects: HashMap::new(),
            pending_pcs: None,
            last_hd_bt709: true,
        }
    }

    /// Feeds more `.sup` bytes and updates `cues` in place. Returns `true` if
    /// any cue was added or closed.
    pub fn push_bytes(&mut self, chunk: &[u8], cues: &mut Vec<BitmapSubtitleCue>) -> bool {
        self.buf.extend_from_slice(chunk);
        let mut changed = false;
        let mut pos = 0usize;

        while pos + 13 <= self.buf.len() {
            if self.buf[pos..pos + 2] != PGS_MAGIC {
                pos += 1;
                continue;
            }
            let seg_len = usize::from(u16::from_be_bytes([self.buf[pos + 11], self.buf[pos + 12]]));
            let payload_start = pos + 13;
            let payload_end = payload_start.saturating_add(seg_len);
            if payload_end > self.buf.len() {
                // Wait for the rest of this segment in the next chunk.
                break;
            }
            let pts = u32::from_be_bytes([
                self.buf[pos + 2],
                self.buf[pos + 3],
                self.buf[pos + 4],
                self.buf[pos + 5],
            ]);
            let seg_type = self.buf[pos + 10];
            let pts_ns = self.pts_offset_ns.saturating_add(pts_90khz_to_ns(pts));
            // Copy slice bounds before borrowing `&mut self`.
            let payload_range = payload_start..payload_end;
            if self.process_segment_from_buf(pts_ns, seg_type, payload_range, cues) {
                changed = true;
            }
            pos = payload_end;
        }

        if pos > 0 {
            self.buf.drain(..pos);
        }
        changed
    }

    /// Feeds one raw demuxed PGS `AVPacket` payload (without the 10-byte `PG` +
    /// PTS/DTS `.sup` container header) stamped at `pts_90k` (90 kHz ticks).
    ///
    /// A single MKV/MPEG-TS PGS packet may contain multiple concatenated
    /// segments, each beginning with a 3-byte header (`seg_type: u8`,
    /// `seg_len: u16` big-endian). If a packet already carries `PG` `.sup`
    /// headers, it is forwarded transparently to [`Self::push_bytes`].
    pub fn push_packet(
        &mut self,
        pts_90k: u32,
        payload: &[u8],
        cues: &mut Vec<BitmapSubtitleCue>,
    ) -> bool {
        let pts_ns = self.pts_offset_ns.saturating_add(pts_90khz_to_ns(pts_90k));
        self.push_packet_ns(pts_ns, payload, cues)
    }

    /// Same as [`Self::push_packet`] but accepts a direct nanosecond timestamp
    /// (preserving full 64-bit precision without 90 kHz wraparound).
    pub fn push_packet_ns(
        &mut self,
        pts_ns: u64,
        payload: &[u8],
        cues: &mut Vec<BitmapSubtitleCue>,
    ) -> bool {
        if payload.len() >= 13 && payload[..2] == PGS_MAGIC {
            return self.push_bytes(payload, cues);
        }
        let mut changed = false;
        let mut pos = 0usize;
        while pos + 3 <= payload.len() {
            let seg_type = payload[pos];
            let seg_len = usize::from(u16::from_be_bytes([payload[pos + 1], payload[pos + 2]]));
            let seg_start = pos + 3;
            let seg_end = seg_start.saturating_add(seg_len);
            if seg_end > payload.len() {
                break;
            }
            if self.process_segment(pts_ns, seg_type, &payload[seg_start..seg_end], cues) {
                changed = true;
            }
            pos = seg_end;
        }
        changed
    }

    fn process_segment_from_buf(
        &mut self,
        pts_ns: u64,
        seg_type: u8,
        range: std::ops::Range<usize>,
        cues: &mut Vec<BitmapSubtitleCue>,
    ) -> bool {
        // Split borrow: temporarily take `buf` only when needed or clone tiny
        // non-ODS payloads? Even simpler: inspect `self.buf[range]` via a small
        // copy-free helper that takes all fields except `buf`.
        let payload = &self.buf[range];
        Self::process_segment_fields(
            &mut self.palettes,
            &mut self.objects,
            &mut self.pending_pcs,
            &mut self.last_hd_bt709,
            pts_ns,
            seg_type,
            payload,
            cues,
        )
    }

    fn process_segment(
        &mut self,
        pts_ns: u64,
        seg_type: u8,
        payload: &[u8],
        cues: &mut Vec<BitmapSubtitleCue>,
    ) -> bool {
        Self::process_segment_fields(
            &mut self.palettes,
            &mut self.objects,
            &mut self.pending_pcs,
            &mut self.last_hd_bt709,
            pts_ns,
            seg_type,
            payload,
            cues,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn process_segment_fields(
        palettes: &mut HashMap<u8, Arc<[[u8; 4]; 256]>>,
        objects: &mut HashMap<u16, StoredObject>,
        pending_pcs: &mut Option<PendingPcs>,
        last_hd_bt709: &mut bool,
        pts_ns: u64,
        seg_type: u8,
        payload: &[u8],
        cues: &mut Vec<BitmapSubtitleCue>,
    ) -> bool {
        let mut changed = false;
        match seg_type {
            SEG_PCS => {
                if payload.len() >= 11 {
                    let video_width = u16::from_be_bytes([payload[0], payload[1]]);
                    let video_height = u16::from_be_bytes([payload[2], payload[3]]);
                    *last_hd_bt709 = video_height >= 720;
                    let comp_state = payload[7];
                    if comp_state == 0x80 {
                        palettes.clear();
                        objects.clear();
                    }
                    let palette_id = payload[9];
                    let obj_count = usize::from(payload[10]);
                    let mut offset = 11usize;
                    let mut comp_objs = Vec::with_capacity(obj_count);
                    for _ in 0..obj_count {
                        if offset + 8 > payload.len() {
                            break;
                        }
                        let object_id = u16::from_be_bytes([payload[offset], payload[offset + 1]]);
                        let cropped = (payload[offset + 3] & 0x40) != 0;
                        let x = u16::from_be_bytes([payload[offset + 4], payload[offset + 5]]);
                        let y = u16::from_be_bytes([payload[offset + 6], payload[offset + 7]]);
                        offset += 8;
                        let crop = if cropped && offset + 8 <= payload.len() {
                            let cx = u16::from_be_bytes([payload[offset], payload[offset + 1]]);
                            let cy = u16::from_be_bytes([payload[offset + 2], payload[offset + 3]]);
                            let cw = u16::from_be_bytes([payload[offset + 4], payload[offset + 5]]);
                            let ch = u16::from_be_bytes([payload[offset + 6], payload[offset + 7]]);
                            offset += 8;
                            Some((cx, cy, cw, ch))
                        } else {
                            None
                        };
                        comp_objs.push(PendingCompObj {
                            object_id,
                            x,
                            y,
                            crop,
                        });
                    }
                    *pending_pcs = Some(PendingPcs {
                        pts_ns,
                        video_width: video_width.max(1),
                        video_height: video_height.max(1),
                        palette_id,
                        objects: comp_objs,
                    });
                }
            }
            SEG_PDS => {
                if payload.len() >= 2 {
                    let palette_id = payload[0];
                    let mut table = palettes
                        .get(&palette_id)
                        .map(|p| **p)
                        .unwrap_or([[0u8; 4]; 256]);
                    for &[entry_id, y, cr, cb, a] in payload[2..].as_chunks::<5>().0 {
                        table[usize::from(entry_id)] = ycbcra_to_rgba(y, cr, cb, a, *last_hd_bt709);
                    }
                    palettes.insert(palette_id, Arc::new(table));
                }
            }
            SEG_ODS => {
                if payload.len() >= 4 {
                    let object_id = u16::from_be_bytes([payload[0], payload[1]]);
                    let seq_flag = payload[3];
                    let is_first = (seq_flag & 0x80) != 0;
                    if is_first {
                        if payload.len() >= 11 {
                            let width = u16::from_be_bytes([payload[7], payload[8]]);
                            let height = u16::from_be_bytes([payload[9], payload[10]]);
                            objects.insert(
                                object_id,
                                StoredObject {
                                    width,
                                    height,
                                    rle: payload[11..].to_vec(),
                                },
                            );
                        }
                    } else if let Some(existing) = objects.get_mut(&object_id) {
                        existing.rle.extend_from_slice(&payload[4..]);
                    }
                }
            }
            SEG_END => {
                if let Some(pcs) = pending_pcs.take() {
                    if let Some(prev) = cues.last_mut() {
                        if prev.end_ns == u64::MAX && pcs.pts_ns > prev.start_ns {
                            prev.end_ns = pcs.pts_ns;
                            changed = true;
                        }
                    }
                    if !pcs.objects.is_empty() {
                        if let Some(palette) = palettes.get(&pcs.palette_id).cloned() {
                            let mut resolved_objs = Vec::with_capacity(pcs.objects.len());
                            for comp in pcs.objects {
                                if let Some(stored) = objects.get(&comp.object_id) {
                                    if stored.width > 0 && stored.height > 0 {
                                        resolved_objs.push(PgsObjectRect {
                                            x: comp.x,
                                            y: comp.y,
                                            width: stored.width,
                                            height: stored.height,
                                            crop: comp.crop,
                                            rle: stored.rle.clone(),
                                        });
                                    }
                                }
                            }
                            if !resolved_objs.is_empty() {
                                cues.push(BitmapSubtitleCue {
                                    start_ns: pcs.pts_ns,
                                    end_ns: u64::MAX,
                                    canvas_width: pcs.video_width,
                                    canvas_height: pcs.video_height,
                                    palette,
                                    objects: resolved_objs,
                                });
                                changed = true;
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        changed
    }

    /// Closes any trailing unclosed cue when the stream reaches EOF.
    pub fn finish(cues: &mut [BitmapSubtitleCue]) {
        if let Some(last) = cues.last_mut() {
            if last.end_ns == u64::MAX {
                last.end_ns = last.start_ns.saturating_add(10_000_000_000);
            }
        }
    }
}

/// Parses a complete Blu-ray `.sup` (PGS) byte stream into a [`BitmapSubtitleTrack`].
pub fn parse_pgs_sup(bytes: &[u8]) -> BitmapSubtitleTrack {
    let mut cues = Vec::new();
    let mut parser = PgsStreamParser::new(0);
    parser.push_bytes(bytes, &mut cues);
    PgsStreamParser::finish(&mut cues);
    cues.sort_by_key(|c| c.start_ns);
    BitmapSubtitleTrack { cues }
}

/// Loads an external `.sup` Blu-ray PGS file.
pub fn load_external_pgs_subtitle(path: &Path) -> Result<BitmapSubtitleTrack> {
    let bytes = std::fs::read(path).map_err(|err| {
        MediaError::External(format!(
            "failed to read PGS subtitle {}: {err}",
            path.display()
        ))
    })?;
    Ok(parse_pgs_sup(&bytes))
}

/// Demuxes an embedded `hdmv_pgs_subtitle` stream via `ffmpeg -c:s copy -f sup`
/// and parses it into a [`BitmapSubtitleTrack`].
pub fn extract_embedded_pgs_subtitle(
    toolchain: &FfmpegToolchain,
    video_path: &Path,
    stream_index: usize,
) -> Result<BitmapSubtitleTrack> {
    let mut cmd = Command::new(&toolchain.ffmpeg);
    configure_hidden_command(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video_path)
        .args([
            "-map",
            &format!("0:{stream_index}"),
            "-vn",
            "-an",
            "-c:s",
            "copy",
            "-f",
            "sup",
            "pipe:1",
        ]);
    let output = cmd.output().map_err(|err| {
        MediaError::External(format!("failed to run ffmpeg for PGS extraction: {err}"))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MediaError::External(format!(
            "ffmpeg PGS extraction failed: {}",
            stderr.trim()
        )));
    }
    Ok(parse_pgs_sup(&output.stdout))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_seg(buf: &mut Vec<u8>, pts_90k: u32, seg_type: u8, payload: &[u8]) {
        buf.extend_from_slice(&PGS_MAGIC);
        buf.extend_from_slice(&pts_90k.to_be_bytes());
        buf.extend_from_slice(&0u32.to_be_bytes());
        buf.push(seg_type);
        buf.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        buf.extend_from_slice(payload);
    }

    #[test]
    fn parse_pgs_sup_decodes_display_set_and_clear_cue() {
        let mut sup = Vec::new();
        // Display set 1 at t = 1.0s (90_000 ticks): 1920x1080 canvas, 1 object (id=0 at 100,900).
        let pcs_show: Vec<u8> = vec![
            0x07, 0x80, // 1920
            0x04, 0x38, // 1080
            0x10, // fps
            0x00, 0x01, // comp num
            0x80, // epoch start
            0x00, // palette update flag
            0x00, // palette id
            0x01, // 1 object
            0x00, 0x00, // object_id 0
            0x00, // window_id
            0x00, // not cropped
            0x00, 0x64, // x = 100
            0x03, 0x84, // y = 900
        ];
        push_seg(&mut sup, 90_000, SEG_PCS, &pcs_show);
        // Palette 0: entry 1 = bright white (Y=235, Cr=128, Cb=128, A=255)
        push_seg(&mut sup, 90_000, SEG_PDS, &[0, 0, 1, 235, 128, 128, 255]);
        // Object 0: 2x2 solid color 1 via RLE
        let ods: Vec<u8> = vec![
            0x00, 0x00, // object_id
            0x00, // version
            0xC0, // first + last
            0x00, 0x00, 0x0A, // len
            0x00, 0x02, // width = 2
            0x00, 0x02, // height = 2
            0x01, 0x01, 0x00, 0x00, // row 0: [1, 1], EOL
            0x01, 0x01, 0x00, 0x00, // row 1: [1, 1], EOL
        ];
        push_seg(&mut sup, 90_000, SEG_ODS, &ods);
        push_seg(&mut sup, 90_000, SEG_END, &[]);

        // Display set 2 at t = 3.0s (270_000 ticks): clear screen (0 objects).
        let pcs_clear: Vec<u8> = vec![
            0x07, 0x80, 0x04, 0x38, 0x10, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
        ];
        push_seg(&mut sup, 270_000, SEG_PCS, &pcs_clear);
        push_seg(&mut sup, 270_000, SEG_END, &[]);

        let track = parse_pgs_sup(&sup);
        assert_eq!(track.cues.len(), 1);
        assert_eq!(track.cues[0].start_ns, 1_000_000_000);
        assert_eq!(track.cues[0].end_ns, 3_000_000_000);
        assert_eq!(track.active_cue_index_at(500_000_000), None);
        assert_eq!(track.active_cue_index_at(1_500_000_000), Some(0));
        assert_eq!(track.active_cue_index_at(3_000_000_000), None);

        let decoded = track.decode_cue(0);
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].width, 2);
        assert_eq!(decoded[0].height, 2);
        assert_eq!(decoded[0].x, 100);
        assert_eq!(decoded[0].y, 900);
        assert_eq!(decoded[0].rgba[3], 255);
        assert!(decoded[0].rgba[0] >= 250);
    }

    #[test]
    fn push_packet_parses_raw_multi_segment_mkv_pgs_packets() {
        let mut raw_show = Vec::new();
        let append_raw_seg = |buf: &mut Vec<u8>, seg_type: u8, payload: &[u8]| {
            buf.push(seg_type);
            buf.extend_from_slice(&(payload.len() as u16).to_be_bytes());
            buf.extend_from_slice(payload);
        };
        let pcs_show: Vec<u8> = vec![
            0x07, 0x80, 0x04, 0x38, 0x10, 0x00, 0x01, 0x80, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x64, 0x03, 0x84,
        ];
        append_raw_seg(&mut raw_show, SEG_PCS, &pcs_show);
        append_raw_seg(&mut raw_show, SEG_PDS, &[0, 0, 1, 235, 128, 128, 255]);
        let ods: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x0A, 0x00, 0x02, 0x00, 0x02, 0x01, 0x01, 0x00,
            0x00, 0x01, 0x01, 0x00, 0x00,
        ];
        append_raw_seg(&mut raw_show, SEG_ODS, &ods);
        append_raw_seg(&mut raw_show, SEG_END, &[]);

        let mut raw_clear = Vec::new();
        let pcs_clear: Vec<u8> = vec![
            0x07, 0x80, 0x04, 0x38, 0x10, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00,
        ];
        append_raw_seg(&mut raw_clear, SEG_PCS, &pcs_clear);
        append_raw_seg(&mut raw_clear, SEG_END, &[]);

        let mut parser = PgsStreamParser::new(0);
        let mut cues = Vec::new();
        assert!(parser.push_packet(90_000, &raw_show, &mut cues));
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].start_ns, 1_000_000_000);
        assert_eq!(cues[0].end_ns, u64::MAX);

        assert!(parser.push_packet(270_000, &raw_clear, &mut cues));
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].end_ns, 3_000_000_000);
    }
}
