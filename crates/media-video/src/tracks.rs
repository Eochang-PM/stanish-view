#![forbid(unsafe_code)]
//! Multi-track audio and subtitle discovery for video containers.
//!
//! Probes embedded audio and subtitle streams via `ffprobe -show_streams -of json`
//! and discovers matching external sidecar subtitle files (`.srt`, `.ass`, `.ssa`,
//! `.vtt`) next to the video file. Pure parsing helpers are kept independent of
//! subprocess execution for deterministic unit testing.

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;
use viewer_core::error::{MediaError, Result};

use crate::ffmpeg::{configure_hidden_command, FfmpegToolchain};

/// External sidecar subtitle extensions discovered next to a video file.
pub const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "ass", "ssa", "vtt", "sup"];

/// Metadata for a single embedded audio stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioTrackInfo {
    /// Global FFmpeg stream index (`0:<stream_index>`).
    pub stream_index: usize,
    /// Codec name reported by ffprobe (e.g. `"aac"`, `"eac3"`, `"truehd"`, `"dts"`).
    pub codec: String,
    /// Optional codec profile reported by ffprobe (e.g. `"DTS-HD MA"`, `"Dolby TrueHD + Dolby Atmos"`).
    pub profile: Option<String>,
    /// Channel count (e.g. 2, 6, 8).
    pub channels: u16,
    /// Channel layout label (e.g. `"stereo"`, `"5.1(side)"`, `"7.1"`).
    pub channel_layout: String,
    /// Sample rate in Hz (e.g. 48000).
    pub sample_rate: u32,
    /// Optional ISO-639 language tag (e.g. `"jpn"`, `"eng"`).
    pub language: Option<String>,
    /// Optional stream title tag (e.g. `"Japanese 5.1"`).
    pub title: Option<String>,
    /// True if container disposition marks this track as default.
    pub is_default: bool,
}

impl AudioTrackInfo {
    /// Exact discrete channel label (e.g. `"2.0ch"`, `"5.1ch"`, `"6.1ch"`, `"7.1ch"`).
    pub fn channel_label(&self) -> String {
        format_channel_label(self.channels, &self.channel_layout)
    }

    /// Human-friendly audio standard / format name (e.g. `"Dolby TrueHD Atmos"`,
    /// `"DTS-HD MA"`, `"DTS:X"`, `"Dolby Digital (AC-3)"`).
    pub fn format_badge(&self) -> String {
        format_audio_standard(&self.codec, self.profile.as_deref(), self.title.as_deref())
    }

    /// Human-readable label for compact track-selector menus.
    pub fn display_label(&self, index: usize) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(lang) = &self.language {
            if !lang.is_empty() && !lang.eq_ignore_ascii_case("und") {
                parts.push(lang.to_ascii_uppercase());
            }
        }
        if parts.is_empty() {
            parts.push(format!("#{}", index + 1));
        }
        let ch_label = self.channel_label();
        if !ch_label.is_empty() {
            parts.push(ch_label);
        }
        let badge = self.format_badge();
        if !badge.is_empty() {
            parts.push(badge);
        }
        let mut out = parts.join(" · ");
        if let Some(title) = &self.title {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                out.push_str(" — ");
                out.push_str(trimmed);
            }
        }
        out
    }
}

/// Source of a subtitle track: embedded stream or external sidecar file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtitleSource {
    Embedded { stream_index: usize },
    External(PathBuf),
}

/// Metadata for a single subtitle track (embedded or external sidecar).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrackInfo {
    pub source: SubtitleSource,
    /// Codec or format identifier (`"subrip"`, `"ass"`, `"webvtt"`, `"hdmv_pgs_subtitle"`, etc.).
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    /// True when the track can be decoded and rendered as text cues in Step 1.
    /// Bitmap formats (PGS / VobSub / DVB) are listed so the user sees them,
    /// with `is_text_based = false`.
    pub is_text_based: bool,
}

impl SubtitleTrackInfo {
    /// True when this track is a Blu-ray PGS bitmap subtitle (`hdmv_pgs_subtitle` / `.sup`).
    pub fn is_pgs_bitmap(&self) -> bool {
        matches!(
            self.codec.to_ascii_lowercase().as_str(),
            "hdmv_pgs_subtitle" | "pgssub" | "sup"
        )
    }

    /// True when our built-in renderer can decode and display this track
    /// (text subtitles + Blu-ray PGS bitmap subtitles).
    pub fn is_supported(&self) -> bool {
        self.is_text_based || self.is_pgs_bitmap()
    }

    /// Human-readable label for compact subtitle-selector menus.
    pub fn display_label(&self, index: usize) -> String {
        let mut parts: Vec<String> = Vec::new();
        if matches!(self.source, SubtitleSource::External(_)) {
            parts.push("[Ext]".to_owned());
        }
        if let Some(lang) = &self.language {
            if !lang.is_empty() && !lang.eq_ignore_ascii_case("und") {
                parts.push(lang.to_ascii_uppercase());
            }
        }
        if parts.is_empty()
            || (parts.len() == 1 && matches!(self.source, SubtitleSource::External(_)))
        {
            parts.push(format!("#{}", index + 1));
        }
        if !self.codec.is_empty() {
            parts.push(friendly_subtitle_codec(&self.codec).to_owned());
        }
        let mut out = parts.join(" · ");
        if let Some(title) = &self.title {
            let trimmed = title.trim();
            if !trimmed.is_empty() {
                out.push_str(" — ");
                out.push_str(trimmed);
            }
        }
        if !self.is_supported() {
            out.push_str(" [unsupported]");
        }
        out
    }
}

/// Complete list of discovered audio and subtitle tracks for a video file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaTrackList {
    pub audio_tracks: Vec<AudioTrackInfo>,
    pub subtitle_tracks: Vec<SubtitleTrackInfo>,
}

impl MediaTrackList {
    /// Returns the index into `audio_tracks` of the preferred default track.
    pub fn default_audio_index(&self) -> Option<usize> {
        if self.audio_tracks.is_empty() {
            return None;
        }
        self.audio_tracks
            .iter()
            .position(|track| track.is_default)
            .or(Some(0))
    }

    /// Returns the index into `subtitle_tracks` of a supported track that is
    /// explicitly marked default or discovered as an external sidecar file.
    pub fn default_subtitle_index(&self) -> Option<usize> {
        // Prefer an external sidecar file if the user placed one right next to the video,
        // otherwise an embedded default supported track (text or PGS).
        self.subtitle_tracks
            .iter()
            .position(|track| {
                track.is_supported() && matches!(track.source, SubtitleSource::External(_))
            })
            .or_else(|| {
                self.subtitle_tracks
                    .iter()
                    .position(|track| track.is_supported() && track.is_default)
            })
    }
}

fn format_channel_label(channels: u16, layout: &str) -> String {
    let lower = layout.to_ascii_lowercase();
    if lower.starts_with("7.1") {
        return "7.1ch".to_owned();
    }
    if lower.starts_with("6.1") {
        return "6.1ch".to_owned();
    }
    if lower.starts_with("5.1") {
        return "5.1ch".to_owned();
    }
    if lower.starts_with("5.0") {
        return "5.0ch".to_owned();
    }
    if lower.starts_with("4.1") {
        return "4.1ch".to_owned();
    }
    if lower.starts_with("4.0") || lower == "quad" {
        return "4.0ch".to_owned();
    }
    if lower.starts_with("3.1") {
        return "3.1ch".to_owned();
    }
    if lower.starts_with("2.1") {
        return "2.1ch".to_owned();
    }
    if lower == "stereo" || channels == 2 {
        return "2.0ch".to_owned();
    }
    if lower == "mono" || channels == 1 {
        return "1.0ch".to_owned();
    }
    match channels {
        0 => String::new(),
        6 => "5.1ch".to_owned(),
        7 => "6.1ch".to_owned(),
        8 => "7.1ch".to_owned(),
        n => format!("{n}ch"),
    }
}

fn format_audio_standard(codec: &str, profile: Option<&str>, title: Option<&str>) -> String {
    let lower = codec.to_ascii_lowercase();
    let prof_upper = profile.unwrap_or_default().to_ascii_uppercase();
    let title_upper = title.unwrap_or_default().to_ascii_uppercase();
    let has_atmos = prof_upper.contains("ATMOS") || title_upper.contains("ATMOS");
    let has_dtsx = prof_upper.contains("DTS:X")
        || prof_upper.contains("DTS-X")
        || title_upper.contains("DTS:X")
        || title_upper.contains("DTS-X");

    match lower.as_str() {
        "truehd" | "mlp" => {
            if has_atmos {
                "Dolby TrueHD Atmos".to_owned()
            } else {
                "Dolby TrueHD".to_owned()
            }
        }
        "eac3" => {
            if has_atmos {
                "Dolby Digital+ Atmos".to_owned()
            } else {
                "Dolby Digital+".to_owned()
            }
        }
        "ac3" => "Dolby Digital (AC-3)".to_owned(),
        "dts" | "dca" => {
            if has_dtsx {
                "DTS:X".to_owned()
            } else if prof_upper.contains("MA") {
                "DTS-HD MA".to_owned()
            } else if prof_upper.contains("HRA") {
                "DTS-HD HRA".to_owned()
            } else if prof_upper.contains("DTS-HD") {
                "DTS-HD".to_owned()
            } else if prof_upper.contains("ES") {
                "DTS-ES".to_owned()
            } else {
                "DTS".to_owned()
            }
        }
        "flac" => "FLAC".to_owned(),
        "aac" => "AAC".to_owned(),
        "opus" => "Opus".to_owned(),
        "alac" => "ALAC".to_owned(),
        "mp3" => "MP3".to_owned(),
        s if s.starts_with("pcm_") => "LPCM".to_owned(),
        _ => codec.to_ascii_uppercase(),
    }
}

fn friendly_subtitle_codec(codec: &str) -> &str {
    match codec.to_ascii_lowercase().as_str() {
        "subrip" | "srt" => "SRT",
        "ass" => "ASS",
        "ssa" => "SSA",
        "webvtt" | "vtt" => "VTT",
        "mov_text" | "tx3g" => "MP4-Text",
        "hdmv_pgs_subtitle" | "pgssub" | "sup" => "PGS",
        "dvd_subtitle" => "VobSub",
        "dvb_subtitle" => "DVB",
        _ => codec,
    }
}

/// True when `codec` is a text subtitle format that FFmpeg can export to SRT
/// and our renderer can draw directly as text.
pub fn is_text_subtitle_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_lowercase().as_str(),
        "subrip"
            | "srt"
            | "ass"
            | "ssa"
            | "webvtt"
            | "vtt"
            | "mov_text"
            | "tx3g"
            | "text"
            | "utf8"
            | "microdvd"
            | "sami"
            | "realtext"
            | "subviewer"
            | "subviewer1"
    )
}

fn read_tag(tags: Option<&serde_json::Map<String, Value>>, keys: &[&str]) -> Option<String> {
    let tags = tags?;
    for key in keys {
        if let Some(val) = tags.get(*key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    // Case-insensitive fallback (e.g. `LANGUAGE`, `Title`).
    for (k, v) in tags {
        if keys.iter().any(|want| k.eq_ignore_ascii_case(want)) {
            if let Some(val) = v.as_str() {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(trimmed.to_owned());
                }
            }
        }
    }
    None
}

/// Parses `ffprobe -show_streams -of json` output into a [`MediaTrackList`].
pub fn parse_ffprobe_tracks_json(json_str: &str) -> Result<MediaTrackList> {
    let root: Value = serde_json::from_str(json_str)
        .map_err(|err| MediaError::External(format!("ffprobe tracks JSON parse failed: {err}")))?;
    let streams = root
        .get("streams")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut list = MediaTrackList::default();
    for stream in streams {
        let codec_type = stream
            .get("codec_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let Some(stream_index) = stream
            .get("index")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
        else {
            continue;
        };
        let codec = stream
            .get("codec_name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let tags = stream.get("tags").and_then(Value::as_object);
        let language = read_tag(tags, &["language", "lang"]);
        let title = read_tag(tags, &["title", "handler_name"]);
        let is_default = stream
            .get("disposition")
            .and_then(|d| d.get("default"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
            != 0;

        match codec_type {
            "audio" => {
                let channels = stream
                    .get("channels")
                    .and_then(Value::as_u64)
                    .unwrap_or(2)
                    .min(u64::from(u16::MAX)) as u16;
                let channel_layout = stream
                    .get("channel_layout")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let sample_rate = stream
                    .get("sample_rate")
                    .and_then(|v| {
                        v.as_str()
                            .and_then(|s| s.parse::<u32>().ok())
                            .or_else(|| v.as_u64().map(|n| n as u32))
                    })
                    .unwrap_or(48_000);
                let profile = stream
                    .get("profile")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("unknown"))
                    .map(str::to_owned);
                list.audio_tracks.push(AudioTrackInfo {
                    stream_index,
                    codec,
                    profile,
                    channels,
                    channel_layout,
                    sample_rate,
                    language,
                    title,
                    is_default,
                });
            }
            "subtitle" => {
                let text_based = is_text_subtitle_codec(&codec);
                list.subtitle_tracks.push(SubtitleTrackInfo {
                    source: SubtitleSource::Embedded { stream_index },
                    codec,
                    language,
                    title,
                    is_default,
                    is_text_based: text_based,
                });
            }
            _ => {}
        }
    }
    Ok(list)
}

/// Discovers external sidecar subtitle files matching `video_path` in the same
/// directory (e.g. `movie.srt`, `movie.ja.srt`, `movie.en.ass`).
pub fn scan_external_subtitles(video_path: &Path) -> Vec<SubtitleTrackInfo> {
    let Some(parent) = video_path.parent() else {
        return Vec::new();
    };
    let Some(video_stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let video_stem_lower = video_stem.to_ascii_lowercase();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };

    let mut found: Vec<(String, SubtitleTrackInfo)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        if !SUBTITLE_EXTENSIONS
            .iter()
            .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let stem_lower = stem.to_ascii_lowercase();
        let suffix = if stem_lower == video_stem_lower {
            None
        } else if let Some(rest) = stem_lower.strip_prefix(&video_stem_lower) {
            if let Some(after_dot) = rest.strip_prefix('.') {
                let tag = after_dot.trim();
                if tag.is_empty() {
                    None
                } else {
                    Some(tag.to_owned())
                }
            } else {
                continue;
            }
        } else {
            continue;
        };

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_owned();
        let (language, title) = match suffix {
            Some(tag) if tag.len() <= 5 && tag.chars().all(|c| c.is_ascii_alphabetic()) => {
                (Some(tag), None)
            }
            Some(tag) => (None, Some(tag)),
            None => (None, None),
        };
        let codec = ext.to_ascii_lowercase();
        let is_text = !codec.eq_ignore_ascii_case("sup");
        found.push((
            file_name,
            SubtitleTrackInfo {
                source: SubtitleSource::External(path),
                codec,
                language,
                title,
                is_default: false,
                is_text_based: is_text,
            },
        ));
    }

    found.sort_by_key(|a| a.0.to_ascii_lowercase());
    found.into_iter().map(|(_, info)| info).collect()
}

/// Probes embedded audio/subtitle tracks via `ffprobe` and appends any
/// matching external sidecar subtitle files next to `video_path`.
pub fn probe_media_tracks(
    toolchain: &FfmpegToolchain,
    video_path: &Path,
) -> Result<MediaTrackList> {
    let mut cmd = Command::new(&toolchain.ffprobe);
    configure_hidden_command(&mut cmd);
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-show_streams",
        "-of",
        "json",
    ])
    .arg(video_path);

    let output = cmd
        .output()
        .map_err(|err| MediaError::External(format!("failed to run ffprobe for tracks: {err}")))?;

    let mut tracks = if output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_ffprobe_tracks_json(&stdout)?
    } else {
        MediaTrackList::default()
    };

    let external = scan_external_subtitles(video_path);
    tracks.subtitle_tracks.extend(external);
    Ok(tracks)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ffprobe_tracks_extracts_audio_and_subtitles() {
        let sample = r#"{
            "streams": [
                {"index": 0, "codec_type": "video", "codec_name": "hevc"},
                {
                    "index": 1,
                    "codec_type": "audio",
                    "codec_name": "truehd",
                    "channels": 8,
                    "channel_layout": "7.1",
                    "sample_rate": "48000",
                    "disposition": {"default": 1},
                    "tags": {"language": "jpn", "title": "Atmos Master"}
                },
                {
                    "index": 2,
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "channels": 2,
                    "channel_layout": "stereo",
                    "sample_rate": "48000",
                    "disposition": {"default": 0},
                    "tags": {"language": "eng"}
                },
                {
                    "index": 3,
                    "codec_type": "subtitle",
                    "codec_name": "ass",
                    "disposition": {"default": 1},
                    "tags": {"language": "jpn", "title": "日本語"}
                },
                {
                    "index": 4,
                    "codec_type": "subtitle",
                    "codec_name": "hdmv_pgs_subtitle",
                    "disposition": {"default": 0},
                    "tags": {"language": "eng"}
                }
            ]
        }"#;

        let tracks = parse_ffprobe_tracks_json(sample).expect("parse should succeed");
        assert_eq!(tracks.audio_tracks.len(), 2);
        assert_eq!(tracks.audio_tracks[0].stream_index, 1);
        assert_eq!(tracks.audio_tracks[0].channels, 8);
        assert!(tracks.audio_tracks[0].is_default);
        assert_eq!(
            tracks.audio_tracks[0].display_label(0),
            "JPN · 7.1ch · Dolby TrueHD Atmos — Atmos Master"
        );
        assert_eq!(format_channel_label(7, "6.1(back)"), "6.1ch");
        assert_eq!(
            format_audio_standard("dts", Some("DTS-HD MA + DTS:X"), None),
            "DTS:X"
        );
        assert_eq!(
            format_audio_standard("dts", Some("DTS-HD MA"), None),
            "DTS-HD MA"
        );
        assert_eq!(tracks.audio_tracks[1].display_label(1), "ENG · 2.0ch · AAC");
        assert_eq!(tracks.default_audio_index(), Some(0));

        assert_eq!(tracks.subtitle_tracks.len(), 2);
        assert!(tracks.subtitle_tracks[0].is_text_based);
        assert_eq!(
            tracks.subtitle_tracks[0].display_label(0),
            "JPN · ASS — 日本語"
        );
        assert!(!tracks.subtitle_tracks[1].is_text_based);
        assert!(tracks.subtitle_tracks[1].is_pgs_bitmap());
        assert!(tracks.subtitle_tracks[1].is_supported());
        assert!(tracks.subtitle_tracks[1].display_label(1).contains("PGS"));
        assert_eq!(tracks.default_subtitle_index(), Some(0));
    }

    #[test]
    fn scan_external_subtitles_matches_stem_and_language_suffix() {
        let dir =
            std::env::temp_dir().join(format!("stanish_sub_scan_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let video = dir.join("episode01.mkv");
        let _ = std::fs::write(&video, b"");
        let _ = std::fs::write(dir.join("episode01.srt"), b"");
        let _ = std::fs::write(dir.join("episode01.ja.ass"), b"");
        let _ = std::fs::write(dir.join("episode02.srt"), b"");

        let found = scan_external_subtitles(&video);
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(found.len(), 2);
        assert!(found
            .iter()
            .any(|s| s.codec == "ass" && s.language.as_deref() == Some("ja")));
        assert!(found
            .iter()
            .any(|s| s.codec == "srt" && s.language.is_none()));
    }
}
