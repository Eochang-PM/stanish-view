//! In-process FFmpeg LGPL direct FFI embedded subtitle packet reader.
//!
//! Demuxes embedded Blu-ray PGS (`hdmv_pgs_subtitle`) and text subtitle tracks
//! (`subrip`, `ass`, `ssa`, `webvtt`, `mov_text`, `text`) directly via
//! `libavformat` without spawning an `ffmpeg.exe` child process. All other
//! streams (especially 4K HEVC video) are marked `AVDISCARD_ALL` before
//! seeking and reading.

use std::os::raw::c_int;
use std::path::Path;
use std::sync::Arc;

use viewer_core::error::{MediaError, Result};

use crate::subtitle::{parse_embedded_text_packet, SubtitleCue};

use super::decoder::{ts_to_ns, FormatContextGuard};
use super::sys::{
    AvCodecParametersPrefix, AvPacket, AvPacketPrefix, AvRational, AvStreamPrefix, FfmpegFfiApi,
    AVERROR_EOF, AVMEDIA_TYPE_SUBTITLE, AV_NOPTS_VALUE,
};

fn subtitle_err(message: impl Into<String>) -> MediaError {
    MediaError::Decoder(message.into())
}

/// Returns `true` when `codec_name` is handled directly in-process for text
/// subtitles (unsupported/exotic text codecs fall back to `ffmpeg.exe`).
pub(crate) fn is_direct_ffi_text_subtitle_codec(codec_name: &str) -> bool {
    matches!(
        codec_name.to_ascii_lowercase().as_str(),
        "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "vtt" | "mov_text" | "tx3g" | "text" | "utf8"
    )
}

/// Returns `true` when `codec_name` is a Blu-ray PGS bitmap subtitle stream.
pub(crate) fn is_direct_ffi_pgs_subtitle_codec(codec_name: &str) -> bool {
    matches!(
        codec_name.to_ascii_lowercase().as_str(),
        "hdmv_pgs_subtitle" | "pgssub"
    )
}

/// Event yielded by [`FfmpegFfiSubtitleReader::read_next_text_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddedTextEvent {
    /// A timed text cue (`end_ns == u64::MAX` when the container omitted packet duration).
    Cue(SubtitleCue),
    /// Explicit empty/clear-screen subtitle packet at `pts_ns` (e.g. MP4 `mov_text`).
    Clear { pts_ns: u64 },
}

/// Independent in-process embedded subtitle packet reader backed by `libavformat`.
pub struct FfmpegFfiSubtitleReader {
    api: Arc<FfmpegFfiApi>,
    fmt: FormatContextGuard,
    packet: *mut AvPacket,
    stream_index: c_int,
    time_base: AvRational,
    container_start_ns: u64,
    codec_name: String,
    is_pgs: bool,
}

// SAFETY: `FfmpegFfiSubtitleReader` owns its `AVFormatContext` and `AVPacket`
// exclusively and is moved to a single background subtitle thread.
unsafe impl Send for FfmpegFfiSubtitleReader {}

impl Drop for FfmpegFfiSubtitleReader {
    fn drop(&mut self) {
        if !self.packet.is_null() {
            // SAFETY: `self.packet` was allocated by `av_packet_alloc`.
            unsafe { (self.api.syms.av_packet_free)(&mut self.packet) };
        }
    }
}

impl FfmpegFfiSubtitleReader {
    /// Opens embedded subtitle `stream_index` in `video_path`, marks all other
    /// streams `AVDISCARD_ALL`, and seeks backward to `seek_ns`.
    ///
    /// Returns `Err` when the codec is unsupported for direct FFI packet
    /// parsing or when FFmpeg symbols are unavailable, allowing the caller to
    /// fall back cleanly to the `ffmpeg.exe` pipe path.
    pub fn open(
        api: Arc<FfmpegFfiApi>,
        video_path: &Path,
        stream_index: usize,
        is_pgs: bool,
        seek_ns: u64,
    ) -> Result<Self> {
        if !api.supports_subtitle_demux() {
            return Err(subtitle_err(
                "FFmpeg FFI subtitle demux symbols are not available",
            ));
        }

        let fmt = FormatContextGuard::open_single_stream(
            Arc::clone(&api),
            video_path,
            stream_index,
            "131072",
            "200000",
        )
        .or_else(|_| {
            FormatContextGuard::open_single_stream(
                Arc::clone(&api),
                video_path,
                stream_index,
                "1048576",
                "1000000",
            )
        })?;

        let stream_ptr = fmt.stream_ptr(stream_index)?;
        // SAFETY: `stream_ptr` was bounds-checked and is non-NULL.
        let stream = unsafe { &*(stream_ptr as *const AvStreamPrefix) };
        if stream.codecpar.is_null() {
            return Err(subtitle_err("subtitle stream codecpar is NULL"));
        }
        // SAFETY: `stream.codecpar` is a live `AVCodecParameters*`.
        let par = unsafe { &*(stream.codecpar as *const AvCodecParametersPrefix) };
        if par.codec_type != AVMEDIA_TYPE_SUBTITLE {
            return Err(subtitle_err(format!(
                "stream {stream_index} is not a subtitle stream"
            )));
        }

        let codec_name = api
            .codec_name(par.codec_id)
            .ok_or_else(|| subtitle_err(format!("unknown subtitle codec_id {}", par.codec_id)))?;
        let codec_supported = if is_pgs {
            is_direct_ffi_pgs_subtitle_codec(&codec_name)
        } else {
            is_direct_ffi_text_subtitle_codec(&codec_name)
        };
        if !codec_supported {
            return Err(subtitle_err(format!(
                "subtitle codec '{codec_name}' is not handled by direct FFI (falling back)"
            )));
        }

        let time_base = stream.time_base;
        let container_start_ns = fmt.container_start_ns();

        // Discard video and audio tracks so 4K video packets are skipped inside the demuxer.
        fmt.discard_all_except(stream_index);

        let stream_idx_c = c_int::try_from(stream_index)
            .map_err(|_| subtitle_err("subtitle stream index overflows c_int"))?;

        if seek_ns > 0 {
            // Prefer container-level AV_TIME_BASE seek because subtitle tracks are sparse.
            let _ = fmt.seek_ns(stream_idx_c, time_base, seek_ns, true);
        }

        // SAFETY: allocates an empty `AVPacket`.
        let packet = unsafe { (api.syms.av_packet_alloc)() };
        if packet.is_null() {
            return Err(subtitle_err("av_packet_alloc returned NULL"));
        }

        Ok(Self {
            api,
            fmt,
            packet,
            stream_index: stream_idx_c,
            time_base,
            container_start_ns,
            codec_name,
            is_pgs,
        })
    }

    pub fn codec_name(&self) -> &str {
        &self.codec_name
    }

    /// Reads the next raw PGS subtitle packet into `out_payload`, returning
    /// `Ok(Some(pts_ns))` on packet arrival or `Ok(None)` at clean EOF.
    pub fn read_next_pgs_packet(&mut self, out_payload: &mut Vec<u8>) -> Result<Option<u64>> {
        if !self.is_pgs {
            return Err(subtitle_err(
                "read_next_pgs_packet called on a text subtitle reader",
            ));
        }
        out_payload.clear();
        let syms = &self.api.syms;

        loop {
            // SAFETY: `self.fmt.ptr` and `self.packet` are live.
            let read_rc = unsafe { (syms.av_read_frame)(self.fmt.ptr, self.packet) };
            if read_rc < 0 {
                if read_rc == AVERROR_EOF {
                    return Ok(None);
                }
                return Err(subtitle_err(format!(
                    "subtitle av_read_frame failed: {}",
                    self.api.format_av_error(read_rc)
                )));
            }

            // SAFETY: `self.packet` was populated by `av_read_frame`.
            let (pkt_stream, raw_ts, data, size) = unsafe {
                let p = &*(self.packet as *const AvPacketPrefix);
                let ts = if p.pts != AV_NOPTS_VALUE {
                    p.pts
                } else {
                    p.dts
                };
                (p.stream_index, ts, p.data, p.size)
            };

            if pkt_stream != self.stream_index || data.is_null() || size <= 0 {
                // SAFETY: discard non-target or empty packet immediately.
                unsafe { (syms.av_packet_unref)(self.packet) };
                continue;
            }

            let pts_ns = ts_to_ns(raw_ts, self.time_base)
                .map(|abs| abs.saturating_sub(self.container_start_ns))
                .unwrap_or(0);

            // SAFETY: `data` is non-NULL and points to `size > 0` readable bytes.
            let bytes = unsafe { std::slice::from_raw_parts(data, size as usize) };
            out_payload.extend_from_slice(bytes);

            // SAFETY: release packet buffer before returning.
            unsafe { (syms.av_packet_unref)(self.packet) };
            return Ok(Some(pts_ns));
        }
    }

    /// Reads the next text subtitle event (`Cue` or `Clear`), returning
    /// `Ok(None)` at clean EOF.
    pub fn read_next_text_event(&mut self) -> Result<Option<EmbeddedTextEvent>> {
        if self.is_pgs {
            return Err(subtitle_err(
                "read_next_text_event called on a PGS subtitle reader",
            ));
        }
        let syms = &self.api.syms;

        loop {
            // SAFETY: `self.fmt.ptr` and `self.packet` are live.
            let read_rc = unsafe { (syms.av_read_frame)(self.fmt.ptr, self.packet) };
            if read_rc < 0 {
                if read_rc == AVERROR_EOF {
                    return Ok(None);
                }
                return Err(subtitle_err(format!(
                    "subtitle av_read_frame failed: {}",
                    self.api.format_av_error(read_rc)
                )));
            }

            // SAFETY: `self.packet` was populated by `av_read_frame`.
            let (pkt_stream, raw_ts, raw_dur, data, size) = unsafe {
                let p = &*(self.packet as *const AvPacketPrefix);
                let ts = if p.pts != AV_NOPTS_VALUE {
                    p.pts
                } else {
                    p.dts
                };
                (p.stream_index, ts, p.duration, p.data, p.size)
            };

            if pkt_stream != self.stream_index {
                // SAFETY: discard non-target packet immediately.
                unsafe { (syms.av_packet_unref)(self.packet) };
                continue;
            }

            let Some(abs_ns) = ts_to_ns(raw_ts, self.time_base) else {
                // SAFETY: discard packet without timestamp.
                unsafe { (syms.av_packet_unref)(self.packet) };
                continue;
            };
            let start_ns = abs_ns.saturating_sub(self.container_start_ns);
            let dur_ns = if raw_dur > 0 {
                ts_to_ns(raw_dur, self.time_base).unwrap_or(0)
            } else {
                0
            };

            let parsed = if !data.is_null() && size > 0 {
                // SAFETY: `data` is non-NULL and holds `size > 0` readable bytes.
                let bytes = unsafe { std::slice::from_raw_parts(data, size as usize) };
                parse_embedded_text_packet(&self.codec_name, bytes)
            } else {
                Some(String::new())
            };

            // SAFETY: always release packet before returning or continuing.
            unsafe { (syms.av_packet_unref)(self.packet) };

            let Some(text) = parsed else {
                continue;
            };
            if text.is_empty() {
                return Ok(Some(EmbeddedTextEvent::Clear { pts_ns: start_ns }));
            }
            let end_ns = if dur_ns > 0 {
                start_ns.saturating_add(dur_ns)
            } else {
                u64::MAX
            };
            return Ok(Some(EmbeddedTextEvent::Cue(SubtitleCue {
                start_ns,
                end_ns,
                text,
            })));
        }
    }
}
