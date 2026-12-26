#![forbid(unsafe_code)]
//! Subtitle parsing and embedded-track extraction (SRT, WebVTT, ASS/SSA).
//!
//! Cues are stored in ascending `start_ns` order so per-frame lookup is
//! allocation-free (returning slices of active cue text).

use std::path::Path;
use std::process::Command;

use viewer_core::error::{MediaError, Result};

use crate::ffmpeg::{configure_hidden_command, FfmpegToolchain};

const NS_PER_MS: u64 = 1_000_000;
const NS_PER_SEC: u64 = 1_000_000_000;

/// One timed subtitle entry in nanosecond PTS coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleCue {
    pub start_ns: u64,
    pub end_ns: u64,
    pub text: String,
}

/// Parsed, time-sorted subtitle track ready for per-frame lookup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtitleTrackData {
    pub cues: Vec<SubtitleCue>,
}

/// Unified loaded subtitle track (either text cues or Blu-ray PGS bitmaps).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadedSubtitleTrack {
    Text(SubtitleTrackData),
    Bitmap(crate::pgs::BitmapSubtitleTrack),
}

impl SubtitleTrackData {
    /// Builds a sorted `SubtitleTrackData`, dropping empty cues.
    pub fn from_cues(mut cues: Vec<SubtitleCue>) -> Self {
        cues.retain(|c| !c.text.trim().is_empty() && c.end_ns > c.start_ns);
        cues.sort_by_key(|c| (c.start_ns, c.end_ns));
        Self { cues }
    }

    /// Returns all cues active at `pts_ns` (`start_ns <= pts_ns < end_ns`).
    pub fn active_cues_at(&self, pts_ns: u64) -> Vec<&str> {
        if self.cues.is_empty() {
            return Vec::new();
        }
        // Binary search to the first cue with start_ns > pts_ns, then scan
        // backwards through overlapping cues (typically 1–3 cues at most).
        let upper = self.cues.partition_point(|c| c.start_ns <= pts_ns);
        let mut active: Vec<&str> = Vec::new();
        // Scan a bounded window or all preceding cues whose end_ns > pts_ns.
        // Subtitle tracks typically have < 2000 cues, and stopping early once
        // start_ns is more than 60s before pts_ns keeps lookup O(1) in practice.
        const MAX_CUE_SPAN_NS: u64 = 60 * NS_PER_SEC;
        let floor_ns = pts_ns.saturating_sub(MAX_CUE_SPAN_NS);
        for cue in self.cues[..upper].iter().rev() {
            if cue.end_ns > pts_ns {
                active.push(cue.text.as_str());
            }
            if cue.start_ns < floor_ns {
                break;
            }
        }
        active.reverse();
        active
    }
}

/// Parses an SRT subtitle document into [`SubtitleTrackData`].
pub fn parse_srt(input: &str) -> SubtitleTrackData {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut cues = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        if line.contains("-->") {
            if let Some((start_ns, end_ns)) = parse_timestamp_range(line) {
                i += 1;
                let mut body_lines: Vec<String> = Vec::new();
                while i < lines.len() && !lines[i].trim().is_empty() {
                    let cleaned = clean_subtitle_markup(lines[i]);
                    if !cleaned.is_empty() {
                        body_lines.push(cleaned);
                    }
                    i += 1;
                }
                if !body_lines.is_empty() {
                    cues.push(SubtitleCue {
                        start_ns,
                        end_ns,
                        text: body_lines.join("\n"),
                    });
                }
                continue;
            }
        }
        i += 1;
    }
    SubtitleTrackData::from_cues(cues)
}

/// Parses a WebVTT subtitle document into [`SubtitleTrackData`].
pub fn parse_vtt(input: &str) -> SubtitleTrackData {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut cues = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i].trim();
        if line.starts_with("NOTE") || line.starts_with("STYLE") || line.starts_with("REGION") {
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }
        if line.contains("-->") {
            if let Some((start_ns, end_ns)) = parse_timestamp_range(line) {
                i += 1;
                let mut body_lines: Vec<String> = Vec::new();
                while i < lines.len() && !lines[i].trim().is_empty() {
                    let cleaned = clean_subtitle_markup(lines[i]);
                    if !cleaned.is_empty() {
                        body_lines.push(cleaned);
                    }
                    i += 1;
                }
                if !body_lines.is_empty() {
                    cues.push(SubtitleCue {
                        start_ns,
                        end_ns,
                        text: body_lines.join("\n"),
                    });
                }
                continue;
            }
        }
        i += 1;
    }
    SubtitleTrackData::from_cues(cues)
}

/// Parses an ASS / SSA subtitle document into [`SubtitleTrackData`].
pub fn parse_ass(input: &str) -> SubtitleTrackData {
    let text = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut in_events = false;
    let mut start_col: Option<usize> = None;
    let mut end_col: Option<usize> = None;
    let mut text_col: Option<usize> = None;
    let mut cues = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_events = line.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(line, "Format:") {
            let cols: Vec<&str> = rest.split(',').map(str::trim).collect();
            start_col = cols.iter().position(|c| c.eq_ignore_ascii_case("Start"));
            end_col = cols.iter().position(|c| c.eq_ignore_ascii_case("End"));
            text_col = cols.iter().position(|c| c.eq_ignore_ascii_case("Text"));
            continue;
        }
        if let Some(rest) = strip_prefix_ignore_ascii_case(line, "Dialogue:") {
            let s_idx = start_col.unwrap_or(1);
            let e_idx = end_col.unwrap_or(2);
            let t_idx = text_col.unwrap_or(9);
            let fields: Vec<&str> = rest.splitn(t_idx + 1, ',').collect();
            if fields.len() <= t_idx {
                continue;
            }
            let Some(start_ns) = parse_ass_timestamp(fields[s_idx].trim()) else {
                continue;
            };
            let Some(end_ns) = parse_ass_timestamp(fields[e_idx].trim()) else {
                continue;
            };
            let cleaned = clean_ass_text(fields[t_idx]);
            if !cleaned.is_empty() {
                cues.push(SubtitleCue {
                    start_ns,
                    end_ns,
                    text: cleaned,
                });
            }
        }
    }
    SubtitleTrackData::from_cues(cues)
}

/// Loads and parses an external `.srt`, `.vtt`, `.ass`, or `.ssa` file.
pub fn load_external_subtitle(path: &Path) -> Result<SubtitleTrackData> {
    let bytes = std::fs::read(path).map_err(|err| {
        MediaError::External(format!("failed to read subtitle {}: {err}", path.display()))
    })?;
    let content = decode_text_lossy(&bytes);
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let data = match ext.as_str() {
        "ass" | "ssa" => parse_ass(&content),
        "vtt" => parse_vtt(&content),
        _ => parse_srt(&content),
    };
    Ok(data)
}

/// Extracts an embedded text subtitle stream from `video_path` using `ffmpeg`
/// into SRT on stdout and parses it into [`SubtitleTrackData`].
pub fn extract_embedded_subtitle(
    toolchain: &FfmpegToolchain,
    video_path: &Path,
    stream_index: usize,
) -> Result<SubtitleTrackData> {
    let mut cmd = Command::new(&toolchain.ffmpeg);
    configure_hidden_command(&mut cmd);
    cmd.args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(video_path)
        .args([
            "-map",
            &format!("0:{stream_index}"),
            "-vn",
            "-an",
            "-f",
            "srt",
            "pipe:1",
        ]);
    let output = cmd.output().map_err(|err| {
        MediaError::External(format!(
            "failed to run ffmpeg for subtitle extraction: {err}"
        ))
    })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MediaError::External(format!(
            "ffmpeg subtitle extraction failed: {}",
            stderr.trim()
        )));
    }
    let content = decode_text_lossy(&output.stdout);
    Ok(parse_srt(&content))
}

fn decode_text_lossy(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    if bytes.starts_with(&[0xFE, 0xFF]) && bytes.len() >= 2 {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_be_bytes(c))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn parse_timestamp_range(line: &str) -> Option<(u64, u64)> {
    let (lhs, rhs_full) = line.split_once("-->")?;
    let rhs = rhs_full.split_whitespace().next()?;
    let start = parse_srt_vtt_timestamp(lhs.trim())?;
    let end = parse_srt_vtt_timestamp(rhs.trim())?;
    Some((start, end))
}

fn parse_srt_vtt_timestamp(raw: &str) -> Option<u64> {
    let normalized = raw.replace(',', ".");
    let parts: Vec<&str> = normalized.split(':').collect();
    let (h, m, s_frac) = match parts.as_slice() {
        [h, m, s] => (h.parse::<u64>().ok()?, m.parse::<u64>().ok()?, *s),
        [m, s] => (0u64, m.parse::<u64>().ok()?, *s),
        _ => return None,
    };
    let (sec_str, ms_str) = match s_frac.split_once('.') {
        Some((s, frac)) => (s, frac),
        None => (s_frac, "0"),
    };
    let sec = sec_str.parse::<u64>().ok()?;
    let ms = parse_fractional_ms(ms_str)?;
    Some((h * 3600 + m * 60 + sec) * NS_PER_SEC + ms * NS_PER_MS)
}

fn parse_ass_timestamp(raw: &str) -> Option<u64> {
    // Format: H:MM:SS.cc (centiseconds)
    let parts: Vec<&str> = raw.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h = parts[0].parse::<u64>().ok()?;
    let m = parts[1].parse::<u64>().ok()?;
    let (sec_str, cs_str) = match parts[2].split_once('.') {
        Some((s, c)) => (s, c),
        None => (parts[2], "0"),
    };
    let sec = sec_str.parse::<u64>().ok()?;
    let ms = parse_fractional_ms(cs_str)?;
    Some((h * 3600 + m * 60 + sec) * NS_PER_SEC + ms * NS_PER_MS)
}

fn parse_fractional_ms(frac: &str) -> Option<u64> {
    let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return Some(0);
    }
    let ms = match digits.len() {
        1 => digits.parse::<u64>().ok()? * 100,
        2 => digits.parse::<u64>().ok()? * 10,
        _ => digits[..3].parse::<u64>().ok()?,
    };
    Some(ms)
}

fn clean_subtitle_markup(line: &str) -> String {
    let no_braces = strip_delimited(line, '{', '}');
    let no_tags = strip_delimited(&no_braces, '<', '>');
    no_tags.trim().to_owned()
}

fn clean_ass_text(raw: &str) -> String {
    let no_overrides = strip_delimited(raw, '{', '}');
    let replaced = no_overrides
        .replace("\\N", "\n")
        .replace("\\n", "\n")
        .replace("\\h", " ");
    let lines: Vec<&str> = replaced
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    lines.join("\n")
}

/// Decodes the raw `AVPacket.data` bytes of an embedded text subtitle stream
/// (`subrip`, `srt`, `ass`, `ssa`, `webvtt`, `vtt`, `mov_text`, `tx3g`,
/// `text`, `utf8`) into cleaned display text.
///
/// Returns `Some("")` for an explicit clear-screen packet (e.g. empty `tx3g`
/// sample) and `None` when the packet cannot be decoded.
pub(crate) fn parse_embedded_text_packet(codec: &str, data: &[u8]) -> Option<String> {
    if data.is_empty() {
        return Some(String::new());
    }
    let lower = codec.to_ascii_lowercase();
    match lower.as_str() {
        "mov_text" | "tx3g" => {
            if data.len() < 2 {
                return None;
            }
            let text_len = usize::from(u16::from_be_bytes([data[0], data[1]]));
            if text_len == 0 {
                return Some(String::new());
            }
            let end = (2 + text_len).min(data.len());
            let raw = String::from_utf8_lossy(&data[2..end]);
            let lines: Vec<String> = raw
                .lines()
                .map(clean_subtitle_markup)
                .filter(|l| !l.is_empty())
                .collect();
            Some(lines.join("\n"))
        }
        "ass" | "ssa" => {
            let trimmed_len = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            let raw = String::from_utf8_lossy(&data[..trimmed_len]);
            let line = raw.trim();
            if line.is_empty() {
                return Some(String::new());
            }
            if let Some(rest) = strip_prefix_ignore_ascii_case(line, "Dialogue:") {
                let fields: Vec<&str> = rest.splitn(10, ',').collect();
                let text_part = fields.get(9).copied().unwrap_or(rest);
                return Some(clean_ass_text(text_part));
            }
            // Matroska `S_TEXT/ASS` / `S_TEXT/SSA` packets store:
            // `ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text`
            let fields: Vec<&str> = line.splitn(9, ',').collect();
            let text_part = if fields.len() == 9 { fields[8] } else { line };
            Some(clean_ass_text(text_part))
        }
        "subrip" | "srt" | "webvtt" | "vtt" | "text" | "utf8" => {
            let trimmed_len = data.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
            let raw = String::from_utf8_lossy(&data[..trimmed_len]);
            let lines: Vec<String> = raw
                .lines()
                .map(clean_subtitle_markup)
                .filter(|l| !l.is_empty())
                .collect();
            Some(lines.join("\n"))
        }
        _ => None,
    }
}

fn strip_delimited(input: &str, open: char, close: char) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    for ch in input.chars() {
        if ch == open {
            depth += 1;
        } else if ch == close && depth > 0 {
            depth -= 1;
        } else if depth == 0 {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_srt_and_lookup_active_cues() {
        let srt = "\u{feff}1\n00:00:01,500 --> 00:00:04,000\n<i>こんにちは</i>\n{\\an8}世界\n\n2\n00:00:05,000 --> 00:00:07,250\nSecond line\n";
        let data = parse_srt(srt);
        assert_eq!(data.cues.len(), 2);
        assert_eq!(data.cues[0].text, "こんにちは\n世界");
        assert!(data.active_cues_at(1_000_000_000).is_empty());
        assert_eq!(data.active_cues_at(2_000_000_000), vec!["こんにちは\n世界"]);
        assert!(data.active_cues_at(4_000_000_000).is_empty());
        assert_eq!(data.active_cues_at(6_000_000_000), vec!["Second line"]);
    }

    #[test]
    fn parse_vtt_skips_header_and_notes() {
        let vtt = "WEBVTT\n\nNOTE ignore this\n\n00:01.200 --> 00:03.500 align:center\nHello <b>VTT</b>\n";
        let data = parse_vtt(vtt);
        assert_eq!(data.cues.len(), 1);
        assert_eq!(data.cues[0].start_ns, 1_200_000_000);
        assert_eq!(data.cues[0].end_ns, 3_500_000_000);
        assert_eq!(data.cues[0].text, "Hello VTT");
    }

    #[test]
    fn parse_ass_strips_override_tags_and_converts_newlines() {
        let ass = "[Script Info]\nTitle: Test\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:02.50,0:00:05.00,Default,,0,0,0,,{\\pos(100,200)}一行目\\N二行目, カンマあり\n";
        let data = parse_ass(ass);
        assert_eq!(data.cues.len(), 1);
        assert_eq!(data.cues[0].start_ns, 2_500_000_000);
        assert_eq!(data.cues[0].end_ns, 5_000_000_000);
        assert_eq!(data.cues[0].text, "一行目\n二行目, カンマあり");
    }

    #[test]
    fn parse_embedded_text_packet_handles_mkv_ass_srt_vtt_and_mov_text() {
        // Matroska ASS packet: ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text
        let mkv_ass = b"12,0,Default,Speaker,0,0,0,,{\\an8\\pos(960,80)}Hello\\NWorld, friend!\0";
        assert_eq!(
            parse_embedded_text_packet("ass", mkv_ass).as_deref(),
            Some("Hello\nWorld, friend!")
        );

        // Dialogue-prefixed ASS packet
        let dlg_ass = b"Dialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,{\\i1}Italic\\hText";
        assert_eq!(
            parse_embedded_text_packet("ssa", dlg_ass).as_deref(),
            Some("Italic Text")
        );

        // SRT / WebVTT packet with markup
        let srt_pkt = b"<i>Line 1</i>\r\n{\\an2}Line 2\0";
        assert_eq!(
            parse_embedded_text_packet("subrip", srt_pkt).as_deref(),
            Some("Line 1\nLine 2")
        );
        assert_eq!(
            parse_embedded_text_packet("webvtt", b"<b>VTT</b> cue").as_deref(),
            Some("VTT cue")
        );

        // MP4 mov_text (tx3g): 2-byte BE length + UTF-8 text + trailing `styl` atom
        let mut mov_text = Vec::new();
        let body = b"MP4 subtitle";
        mov_text.extend_from_slice(&(body.len() as u16).to_be_bytes());
        mov_text.extend_from_slice(body);
        mov_text.extend_from_slice(b"\x00\x00\x00\x0Cstyl\x00\x00\x00\x00");
        assert_eq!(
            parse_embedded_text_packet("mov_text", &mov_text).as_deref(),
            Some("MP4 subtitle")
        );

        // Empty mov_text clear packet
        assert_eq!(
            parse_embedded_text_packet("mov_text", &[0x00, 0x00]).as_deref(),
            Some("")
        );

        // Unsupported codec returns None so caller falls back
        assert_eq!(parse_embedded_text_packet("dvd_subtitle", b"raw"), None);
    }
}
