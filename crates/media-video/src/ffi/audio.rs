//! In-process FFmpeg LGPL direct FFI audio backends:
//! - [`stream_spdif_ffi`] / [`FfmpegFfiSpdifFeeder`]: zero-subprocess IEC 61937
//!   `spdif` bitstream muxing into a caller-supplied byte sink (e.g. WASAPI
//!   Exclusive `BitstreamByteQueue`).
//! - [`FfmpegFfiAudioDecoder`]: zero-subprocess 1.0x PCM audio decoder using
//!   `libavcodec` + `libswresample` outputting interleaved `f32` samples.
//!
//! ABI discipline: `AVCodecContext`, `SwrContext`, and `AVIOContext` are
//! treated as 100% opaque — configured exclusively via official FFmpeg APIs
//! (`avcodec_parameters_to_context`, `AVDictionary`, `swr_config_frame`,
//! `av_opt_get_*`, `swr_alloc_set_opts2`, `avio_alloc_context`).

use std::ffi::CString;
use std::os::raw::{c_int, c_void};
use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use viewer_core::error::{MediaError, Result};

use super::decoder::{ts_to_ns, AvDictGuard, FormatContextGuard};
use super::sys::{
    AvChannelLayout, AvCodecContext, AvCodecParametersPrefix, AvFormatContext,
    AvFormatContextPrefix, AvFrame, AvPacket, AvPacketPrefix, AvRational, AvStreamPrefix,
    AvioContext, FfmpegFfiApi, SwrContext, AVERROR_EAGAIN, AVERROR_EOF, AVMEDIA_TYPE_AUDIO,
    AV_NOPTS_VALUE, AV_SAMPLE_FMT_FLT,
};

const NS_PER_SECOND: u64 = 1_000_000_000;
/// 200 ms pre-roll for TrueHD/MLP IEC 61937 seeks (covers 2-3 Major Sync
/// frames while avoiding large Cluster overshoots).
const TRUEHD_SEEK_PREROLL_NS: u64 = 200_000_000;
/// 50 ms pre-roll for DTS-HD HBR seeks so a full DTS-HD frame is available
/// immediately at target PTS.
const DTSHD_SEEK_PREROLL_NS: u64 = 50_000_000;
/// Window before target PTS in which a TrueHD Major Sync packet can start
/// muxing immediately so the AVR locks on the very first Dolby MAT burst.
const TRUEHD_MAJOR_SYNC_WINDOW_NS: u64 = 80_000_000;
/// Custom AVIO write buffer size (32 KiB) matching proven HBR burst delivery.
const SPDIF_AVIO_BUF_SIZE: usize = 32 * 1024;

fn audio_err(message: impl Into<String>) -> MediaError {
    MediaError::Decoder(message.into())
}

/// Returns `true` when `payload` begins with a Dolby TrueHD (`0xF8726FBA`) or
/// MLP (`0xF8726FBB`) Major Sync header at byte offset 4.
pub(crate) fn is_truehd_major_sync(payload: &[u8]) -> bool {
    payload.len() >= 8
        && payload[4] == 0xF8
        && payload[5] == 0x72
        && payload[6] == 0x6F
        && (payload[7] == 0xBA || payload[7] == 0xBB)
}

/// Converts a raw packet/frame timestamp to 0-based nanoseconds relative to
/// `container_start_ns`.
fn relative_pts_ns(raw_ts: i64, time_base: AvRational, container_start_ns: u64) -> Option<u64> {
    let abs_ns = ts_to_ns(raw_ts, time_base)?;
    Some(abs_ns.saturating_sub(container_start_ns))
}

/// Opens `video_path` with proven audio probe settings (large enough to probe
/// TrueHD/DTS-HD inside 4K Blu-ray remux MKVs) and falls back to relaxed probe
/// limits if the container needs more header data.
fn open_audio_format(api: &Arc<FfmpegFfiApi>, video_path: &Path) -> Result<FormatContextGuard> {
    FormatContextGuard::open_with_probe(Arc::clone(api), video_path, "262144", "500000")
        .or_else(|_| FormatContextGuard::open(Arc::clone(api), video_path, true))
}

// ============================================================================
// 1. In-process IEC 61937 `spdif` bitstream feeder
// ============================================================================

struct SpdifCallbackState<'a, F: FnMut(&[u8]) -> bool> {
    stop: &'a AtomicBool,
    on_bytes: F,
    aborted: bool,
}

/// C callback registered with `avio_alloc_context` for receiving IEC 61937
/// bytes produced by FFmpeg's `spdif` muxer.
///
/// # Safety
/// `opaque` must be a valid pointer to `SpdifCallbackState<'_, F>` alive for
/// the full lifetime of the `AVIOContext`, and `buf` must point to `buf_size`
/// readable bytes when `buf_size > 0`.
unsafe extern "C" fn spdif_write_packet<F: FnMut(&[u8]) -> bool>(
    opaque: *mut c_void,
    buf: *const u8,
    buf_size: c_int,
) -> c_int {
    if buf_size <= 0 {
        return 0;
    }
    if opaque.is_null() || buf.is_null() {
        return AVERROR_EOF;
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: `opaque` was created from `Box::into_raw` of `SpdifCallbackState<F>`
        // and is accessed exclusively by the single thread running `stream_spdif_ffi`.
        let state = unsafe { &mut *(opaque as *mut SpdifCallbackState<'_, F>) };
        if state.aborted || state.stop.load(Ordering::Acquire) {
            state.aborted = true;
            return AVERROR_EOF;
        }
        // SAFETY: FFmpeg passes a valid buffer of `buf_size > 0` bytes.
        let slice = unsafe { std::slice::from_raw_parts(buf, buf_size as usize) };
        if (state.on_bytes)(slice) && !state.stop.load(Ordering::Acquire) {
            buf_size
        } else {
            state.aborted = true;
            AVERROR_EOF
        }
    }));
    result.unwrap_or(AVERROR_EOF)
}

/// RAII cleanup guard for the output `spdif` `AVFormatContext`, custom
/// `AVIOContext`, `av_malloc`'d IO buffer, and `AVPacket`.
struct SpdifMuxerGuard<'a> {
    api: &'a FfmpegFfiApi,
    out_fmt: *mut AvFormatContext,
    avio_ctx: *mut AvioContext,
    io_buf: *mut u8,
    packet: *mut AvPacket,
    header_written: bool,
}

impl Drop for SpdifMuxerGuard<'_> {
    fn drop(&mut self) {
        if !self.packet.is_null() {
            // SAFETY: `self.packet` was allocated by `av_packet_alloc`.
            unsafe { (self.api.syms.av_packet_free)(&mut self.packet) };
        }
        if !self.out_fmt.is_null() {
            // Detach custom `AVIOContext` before freeing the format context.
            // SAFETY: `self.out_fmt` is a live `AVFormatContext*` with verified prefix layout.
            unsafe {
                (*(self.out_fmt as *mut AvFormatContextPrefix)).pb = null_mut();
            }
            if let Some(free_ctx) = self.api.syms.avformat_free_context {
                // SAFETY: `self.out_fmt` was allocated by `avformat_alloc_output_context2`.
                unsafe { free_ctx(self.out_fmt) };
            }
            self.out_fmt = null_mut();
        }
        if !self.avio_ctx.is_null() {
            if let Some(free_avio) = self.api.syms.avio_context_free {
                // SAFETY: `self.avio_ctx` was allocated by `avio_alloc_context`.
                // `avio_context_free` only frees the `AVIOContext` shell itself.
                unsafe { free_avio(&mut self.avio_ctx) };
            }
        }
        if !self.io_buf.is_null() {
            if let Some(av_free) = self.api.syms.av_free {
                // SAFETY: `self.io_buf` was allocated by `av_malloc` for write-only
                // streaming (`spdif` muxer never reallocates the AVIO buffer) and
                // `avio_ctx` has already been freed above.
                unsafe { av_free(self.io_buf as *mut c_void) };
            }
            self.io_buf = null_mut();
        }
    }
}

/// Convenience wrapper for launching an in-process IEC 61937 `spdif` feeder.
pub struct FfmpegFfiSpdifFeeder;

impl FfmpegFfiSpdifFeeder {
    /// Streams IEC 61937 encapsulated audio bytes from `video_path` stream
    /// `stream_index` starting at `pts_ns` directly into `on_bytes` until EOF,
    /// `stop` becomes `true`, or `on_bytes` returns `false`.
    pub fn stream<F>(
        api: &Arc<FfmpegFfiApi>,
        video_path: &Path,
        stream_index: usize,
        pts_ns: u64,
        is_dtshd: bool,
        stop: &AtomicBool,
        on_bytes: F,
    ) -> Result<()>
    where
        F: FnMut(&[u8]) -> bool,
    {
        stream_spdif_ffi(
            api,
            video_path,
            stream_index,
            pts_ns,
            is_dtshd,
            stop,
            on_bytes,
        )
    }
}

/// Persistent in-process IEC 61937 `spdif` demuxing session that keeps the
/// input `AVFormatContext` (and parsed container Cues/seek index) open across
/// seeks so repeated [`Self::stream_from`] calls only perform a single
/// `av_seek_frame` without re-opening or re-probing the file.
pub struct FfmpegFfiSpdifSession {
    api: Arc<FfmpegFfiApi>,
    in_fmt: FormatContextGuard,
    stream_index: usize,
    stream_idx_c: c_int,
    in_time_base: AvRational,
    container_start_ns: u64,
    is_truehd: bool,
    has_read: bool,
}

// SAFETY: `FfmpegFfiSpdifSession` owns its `AVFormatContext` exclusively and
// is moved to a single persistent audio feeder thread.
unsafe impl Send for FfmpegFfiSpdifSession {}

impl FfmpegFfiSpdifSession {
    /// Opens `video_path` once with proven probe limits, validates that
    /// `stream_index` is an audio track, and marks all other streams
    /// `AVDISCARD_ALL` before any demuxing/seeking occurs.
    pub fn open(api: Arc<FfmpegFfiApi>, video_path: &Path, stream_index: usize) -> Result<Self> {
        if !api.supports_spdif_muxing() {
            return Err(audio_err(
                "FFmpeg FFI spdif muxing symbols are not available",
            ));
        }
        let in_fmt = open_audio_format(&api, video_path)?;
        let in_stream_ptr = in_fmt.stream_ptr(stream_index)?;
        // SAFETY: `in_stream_ptr` was bounds-checked and is non-NULL.
        let in_stream = unsafe { &*(in_stream_ptr as *const AvStreamPrefix) };
        if in_stream.codecpar.is_null() {
            return Err(audio_err("audio stream codecpar is NULL"));
        }
        // SAFETY: `in_stream.codecpar` is a live `AVCodecParameters*`.
        let in_par = unsafe { &*(in_stream.codecpar as *const AvCodecParametersPrefix) };
        if in_par.codec_type != AVMEDIA_TYPE_AUDIO {
            return Err(audio_err(format!(
                "stream {stream_index} is not an audio stream"
            )));
        }
        let in_time_base = in_stream.time_base;
        let codec_name = api
            .codec_name(in_par.codec_id)
            .unwrap_or_default()
            .to_ascii_lowercase();
        let is_truehd = matches!(codec_name.as_str(), "truehd" | "mlp");
        let container_start_ns = in_fmt.container_start_ns();

        // Discard 4K video and unused tracks inside the demuxer after probing.
        in_fmt.discard_all_except(stream_index);

        let stream_idx_c =
            c_int::try_from(stream_index).map_err(|_| audio_err("stream index overflows c_int"))?;

        Ok(Self {
            api,
            in_fmt,
            stream_index,
            stream_idx_c,
            in_time_base,
            container_start_ns,
            is_truehd,
            has_read: false,
        })
    }

    /// Seeks the open `AVFormatContext` to `pts_ns` and muxes IEC 61937 bytes
    /// through a fresh in-memory `spdif` muxer into `on_bytes` until EOF,
    /// `stop` becomes `true`, or `on_bytes` returns `false`.
    pub fn stream_from<F>(
        &mut self,
        pts_ns: u64,
        is_dtshd: bool,
        stop: &AtomicBool,
        on_bytes: F,
    ) -> Result<()>
    where
        F: FnMut(&[u8]) -> bool,
    {
        let syms = &self.api.syms;
        let alloc_out_ctx = syms.avformat_alloc_output_context2.unwrap();
        let new_stream = syms.avformat_new_stream.unwrap();
        let write_header = syms.avformat_write_header.unwrap();
        let write_trailer = syms.av_write_trailer.unwrap();
        let avio_alloc = syms.avio_alloc_context.unwrap();
        let avio_flush = syms.avio_flush.unwrap();
        let av_malloc = syms.av_malloc.unwrap();
        let copy_codecpar = syms.avcodec_parameters_copy.unwrap();

        let in_stream_ptr = self.in_fmt.stream_ptr(self.stream_index)?;
        // SAFETY: `in_stream_ptr` was bounds-checked and is non-NULL.
        let in_stream = unsafe { &*(in_stream_ptr as *const AvStreamPrefix) };
        if in_stream.codecpar.is_null() {
            return Err(audio_err("audio stream codecpar is NULL"));
        }

        if pts_ns > 0 || self.has_read {
            let preroll_ns = if self.is_truehd {
                TRUEHD_SEEK_PREROLL_NS
            } else if is_dtshd {
                DTSHD_SEEK_PREROLL_NS
            } else {
                0
            };
            let seek_target_ns = pts_ns.saturating_sub(preroll_ns);
            let _ =
                self.in_fmt
                    .seek_ns(self.stream_idx_c, self.in_time_base, seek_target_ns, false);
        }
        self.has_read = true;

        // Allocate a fresh in-memory `spdif` muxer context so no partial
        // TrueHD/DTS-HD MAT burst state leaks across seeks.
        let spdif_name = CString::new("spdif").unwrap();
        let mut out_fmt: *mut AvFormatContext = null_mut();
        // SAFETY: `out_fmt` starts NULL; `spdif_name` is a valid NUL-terminated format name.
        let alloc_rc = unsafe { alloc_out_ctx(&mut out_fmt, null(), spdif_name.as_ptr(), null()) };
        if alloc_rc < 0 || out_fmt.is_null() {
            return Err(audio_err(format!(
                "avformat_alloc_output_context2(spdif) failed: {}",
                self.api.format_av_error(alloc_rc)
            )));
        }

        // SAFETY: allocates an empty `AVPacket`.
        let packet = unsafe { (syms.av_packet_alloc)() };
        // SAFETY: allocates an 8 KiB FFmpeg-owned buffer for `avio_alloc_context`.
        let io_buf = unsafe { av_malloc(SPDIF_AVIO_BUF_SIZE) as *mut u8 };

        let mut mux = SpdifMuxerGuard {
            api: &self.api,
            out_fmt,
            avio_ctx: null_mut(),
            io_buf,
            packet,
            header_written: false,
        };

        if mux.packet.is_null() || mux.io_buf.is_null() {
            return Err(audio_err("failed to allocate AVPacket or AVIO buffer"));
        }

        // SAFETY: `mux.out_fmt` is a live output `AVFormatContext*`.
        let out_stream_ptr = unsafe { new_stream(mux.out_fmt, null()) };
        if out_stream_ptr.is_null() {
            return Err(audio_err("avformat_new_stream returned NULL"));
        }
        // SAFETY: `out_stream_ptr` is a live `AVStream*` with verified prefix layout.
        let out_stream_ref = unsafe { &*(out_stream_ptr as *const AvStreamPrefix) };
        if out_stream_ref.codecpar.is_null() {
            return Err(audio_err("output stream codecpar is NULL"));
        }
        // SAFETY: both `out_stream_ref.codecpar` and `in_stream.codecpar` are valid.
        let copy_rc = unsafe { copy_codecpar(out_stream_ref.codecpar, in_stream.codecpar) };
        if copy_rc < 0 {
            return Err(audio_err(format!(
                "avcodec_parameters_copy failed: {}",
                self.api.format_av_error(copy_rc)
            )));
        }
        // Reset codec_tag so the `spdif` muxer selects its native tag.
        // SAFETY: `codec_tag` is in the verified `AvCodecParametersPrefix`.
        unsafe {
            (*(out_stream_ref.codecpar as *mut AvCodecParametersPrefix)).codec_tag = 0;
        }

        let state_ptr = Box::into_raw(Box::new(SpdifCallbackState {
            stop,
            on_bytes,
            aborted: false,
        }));

        // SAFETY: `mux.io_buf` was allocated with `av_malloc(SPDIF_AVIO_BUF_SIZE)`,
        // `state_ptr` lives until after `mux` is dropped at the end of this function,
        // and `spdif_write_packet::<F>` matches `AvioWritePacketFn`.
        let avio_ctx = unsafe {
            avio_alloc(
                mux.io_buf,
                SPDIF_AVIO_BUF_SIZE as c_int,
                1, // write_flag = 1 (output stream)
                state_ptr as *mut c_void,
                None,
                Some(spdif_write_packet::<F>),
                None,
            )
        };
        if avio_ctx.is_null() {
            // SAFETY: `avio_ctx` was never created so `state_ptr` is unreferenced.
            let _ = unsafe { Box::from_raw(state_ptr) };
            return Err(audio_err("avio_alloc_context returned NULL"));
        }
        mux.avio_ctx = avio_ctx;

        // Attach custom `AVIOContext` to `out_fmt->pb`.
        // SAFETY: `pb` is in the verified `AvFormatContextPrefix`.
        unsafe {
            (*(mux.out_fmt as *mut AvFormatContextPrefix)).pb = mux.avio_ctx as *mut c_void;
        }

        let mut mux_opts = AvDictGuard::new(&self.api);
        if is_dtshd {
            mux_opts.set("dtshd_rate", "768000");
        }

        let in_time_base = self.in_time_base;
        let container_start_ns = self.container_start_ns;
        let stream_idx_c = self.stream_idx_c;
        let is_truehd = self.is_truehd;

        // Run muxing inside a closure so `mux` is guaranteed to drop BEFORE we
        // reclaim `Box::from_raw(state_ptr)`.
        let run_result = (|| -> Result<()> {
            // SAFETY: `mux.out_fmt` has an attached `AVIOContext` and stream 0.
            let hdr_rc = unsafe { write_header(mux.out_fmt, &mut mux_opts.ptr) };
            drop(mux_opts);
            if hdr_rc < 0 {
                return Err(audio_err(format!(
                    "avformat_write_header(spdif) failed: {}",
                    self.api.format_av_error(hdr_rc)
                )));
            }
            mux.header_written = true;

            // Read the muxer's finalized output time_base after `avformat_write_header`.
            // SAFETY: `out_stream_ptr` is owned by `mux.out_fmt` and still live.
            let out_time_base = unsafe { (*(out_stream_ptr as *const AvStreamPrefix)).time_base };

            let mut reached_target = pts_ns == 0;
            let truehd_window_start = pts_ns.saturating_sub(TRUEHD_MAJOR_SYNC_WINDOW_NS);
            let mut written_packets: u32 = 0;

            while !stop.load(Ordering::Acquire) {
                // SAFETY: `self.in_fmt.ptr` and `mux.packet` are live.
                let read_rc = unsafe { (syms.av_read_frame)(self.in_fmt.ptr, mux.packet) };
                if read_rc < 0 {
                    if read_rc == AVERROR_EOF {
                        break;
                    }
                    return Err(audio_err(format!(
                        "av_read_frame failed during spdif feed: {}",
                        self.api.format_av_error(read_rc)
                    )));
                }

                // SAFETY: `mux.packet` was populated by `av_read_frame`.
                let pkt_info = unsafe {
                    let p = &*(mux.packet as *const AvPacketPrefix);
                    (p.stream_index, p.pts, p.dts, p.data, p.size)
                };
                if pkt_info.0 != stream_idx_c {
                    // SAFETY: discard non-target stream packets immediately.
                    unsafe { (syms.av_packet_unref)(mux.packet) };
                    continue;
                }

                if !reached_target {
                    let raw_ts = if pkt_info.1 != AV_NOPTS_VALUE {
                        pkt_info.1
                    } else {
                        pkt_info.2
                    };
                    if let Some(pkt_ns) = relative_pts_ns(raw_ts, in_time_base, container_start_ns)
                    {
                        if pkt_ns < pts_ns {
                            let start_on_major_sync = is_truehd
                                && pkt_ns >= truehd_window_start
                                && !pkt_info.3.is_null()
                                && pkt_info.4 >= 8
                                && {
                                    // SAFETY: `pkt_info.3` points to `pkt_info.4 >= 8` readable bytes.
                                    let hdr = unsafe { std::slice::from_raw_parts(pkt_info.3, 8) };
                                    is_truehd_major_sync(hdr)
                                };
                            if !start_on_major_sync {
                                // SAFETY: skip pre-roll packet before target PTS.
                                unsafe { (syms.av_packet_unref)(mux.packet) };
                                continue;
                            }
                        }
                        reached_target = true;
                    } else {
                        // Packet has no timestamp: start once we see data after seek.
                        reached_target = true;
                    }
                }

                // Remap packet to output stream 0 and rescale timestamps.
                // SAFETY: `stream_index` and `pos` are in verified `AvPacketPrefix`.
                unsafe {
                    let p = &mut *(mux.packet as *mut AvPacketPrefix);
                    p.stream_index = 0;
                    p.pos = -1;
                }
                if let Some(rescale) = syms.av_packet_rescale_ts {
                    // SAFETY: `mux.packet` is a valid `AVPacket*`.
                    unsafe { rescale(mux.packet, in_time_base, out_time_base) };
                }

                let write_rc = if let Some(write_frame) = syms.av_write_frame {
                    // SAFETY: `mux.out_fmt` and `mux.packet` are live.
                    let rc = unsafe { write_frame(mux.out_fmt, mux.packet) };
                    // SAFETY: `av_write_frame` does not unref `mux.packet`.
                    unsafe { (syms.av_packet_unref)(mux.packet) };
                    rc
                } else {
                    let write_interleaved = syms.av_interleaved_write_frame.unwrap();
                    // SAFETY: `mux.out_fmt` and `mux.packet` are live.
                    let rc = unsafe { write_interleaved(mux.out_fmt, mux.packet) };
                    // SAFETY: `av_packet_unref` is idempotent if already unref'd.
                    unsafe { (syms.av_packet_unref)(mux.packet) };
                    rc
                };

                if write_rc < 0 {
                    // SAFETY: `state_ptr` is alive and only accessed on this thread.
                    let aborted = unsafe { (*state_ptr).aborted };
                    if aborted || stop.load(Ordering::Acquire) {
                        return Ok(());
                    }
                    return Err(audio_err(format!(
                        "spdif av_write_frame failed: {}",
                        self.api.format_av_error(write_rc)
                    )));
                }

                // Flush the first few bursts immediately for low-bitrate
                // non-HBR codecs (AC-3 / DTS / E-AC-3) so they do not sit
                // inside the 32 KiB AVIO buffer after a seek. HBR codecs
                // (TrueHD 61,440B / DTS-HD 32,768B) already exceed the buffer
                // per burst and must preserve untouched AVIO framing.
                written_packets = written_packets.saturating_add(1);
                if !is_truehd && !is_dtshd && written_packets <= 2 && !stop.load(Ordering::Acquire)
                {
                    // SAFETY: `mux.avio_ctx` is live.
                    unsafe { avio_flush(mux.avio_ctx) };
                }
            }

            // Flush final buffered IEC 61937 bytes on clean EOF.
            // SAFETY: `state_ptr` is alive and only accessed on this thread.
            let aborted = unsafe { (*state_ptr).aborted };
            if mux.header_written && !aborted && !stop.load(Ordering::Acquire) {
                // SAFETY: `mux.out_fmt` and `mux.avio_ctx` are live.
                unsafe {
                    let _ = write_trailer(mux.out_fmt);
                    avio_flush(mux.avio_ctx);
                }
            }
            Ok(())
        })();

        // Drop `mux` BEFORE freeing `state_ptr` so no AVIO callback can ever fire
        // after `state_ptr` is reclaimed.
        drop(mux);
        // SAFETY: `mux` (including `avio_ctx`) has been freed; `state_ptr` is now
        // exclusively owned and can be safely reclaimed.
        let _ = unsafe { Box::from_raw(state_ptr) };

        run_result
    }
}

/// Demuxes `stream_index` from `video_path` and muxes it in-process through
/// FFmpeg's `spdif` muxer + custom `AVIOContext`, invoking `on_bytes` with
/// IEC 61937 chunks. Returns `Ok(())` on EOF or clean cancellation.
pub fn stream_spdif_ffi<F>(
    api: &Arc<FfmpegFfiApi>,
    video_path: &Path,
    stream_index: usize,
    pts_ns: u64,
    is_dtshd: bool,
    stop: &AtomicBool,
    on_bytes: F,
) -> Result<()>
where
    F: FnMut(&[u8]) -> bool,
{
    let mut session = FfmpegFfiSpdifSession::open(Arc::clone(api), video_path, stream_index)?;
    session.stream_from(pts_ns, is_dtshd, stop, on_bytes)
}

// ============================================================================
// 2. In-process 1.0x PCM audio decoder (`libavcodec` + `libswresample`)
// ============================================================================

/// RAII guard for a stack-allocated `AvChannelLayout` that always runs
/// `av_channel_layout_uninit` on drop.
struct ChLayoutGuard<'a> {
    api: &'a FfmpegFfiApi,
    layout: AvChannelLayout,
}

impl<'a> ChLayoutGuard<'a> {
    fn zeroed(api: &'a FfmpegFfiApi) -> Self {
        Self {
            api,
            layout: AvChannelLayout::zeroed(),
        }
    }

    fn default_channels(api: &'a FfmpegFfiApi, nb_channels: c_int) -> Result<Self> {
        let f = api
            .syms
            .av_channel_layout_default
            .ok_or_else(|| audio_err("av_channel_layout_default unavailable"))?;
        let mut guard = Self::zeroed(api);
        // SAFETY: `guard.layout` is zero-initialized and has defensive trailing padding.
        unsafe { f(&mut guard.layout, nb_channels) };
        Ok(guard)
    }

    fn into_raw(mut self) -> AvChannelLayout {
        // Swap with a zeroed layout so Drop does not uninit the moved layout.
        std::mem::replace(&mut self.layout, AvChannelLayout::zeroed())
    }
}

impl Drop for ChLayoutGuard<'_> {
    fn drop(&mut self) {
        if self.layout.nb_channels > 0 || self.layout.order != 0 {
            if let Some(uninit) = self.api.syms.av_channel_layout_uninit {
                // SAFETY: `self.layout` was initialized by FFmpeg's channel layout API.
                unsafe { uninit(&mut self.layout) };
            }
        }
    }
}

/// Independent in-process 1.0x PCM audio decoder backed by `libavcodec` and
/// `libswresample`, producing interleaved `f32` samples at the requested device
/// sample rate and channel count.
pub struct FfmpegFfiAudioDecoder {
    api: Arc<FfmpegFfiApi>,
    fmt: FormatContextGuard,
    codec_ctx: *mut AvCodecContext,
    packet: *mut AvPacket,
    frame: *mut AvFrame,
    /// Uninitialized probe `SwrContext` used solely with `swr_config_frame` +
    /// `av_opt_get_*` to inspect each decoded `AVFrame`'s sample rate and
    /// channel layout without relying on any deep `AVFrame` struct offsets.
    probe_swr: *mut SwrContext,
    swr: *mut SwrContext,
    swr_in_rate: c_int,
    swr_in_fmt: c_int,
    swr_in_ch_layout: AvChannelLayout,
    swr_configured: bool,
    stream_index: c_int,
    time_base: AvRational,
    container_start_ns: u64,
    out_sample_rate: u32,
    out_channels: u16,
    out_sample_fmt: c_int,
    target_pts_ns: u64,
    reached_target: bool,
    flushing: bool,
    drained_swr: bool,
}

// SAFETY: `FfmpegFfiAudioDecoder` owns all FFmpeg contexts exclusively and is
// moved to a single audio feeder thread (never shared concurrently).
unsafe impl Send for FfmpegFfiAudioDecoder {}

impl Drop for FfmpegFfiAudioDecoder {
    fn drop(&mut self) {
        if self.swr_configured {
            if let Some(uninit) = self.api.syms.av_channel_layout_uninit {
                // SAFETY: `self.swr_in_ch_layout` was populated by `av_opt_get_chlayout`
                // or `av_channel_layout_default`.
                unsafe { uninit(&mut self.swr_in_ch_layout) };
            }
            self.swr_configured = false;
        }
        if let Some(swr_free) = self.api.syms.swr_free {
            if !self.swr.is_null() {
                // SAFETY: `self.swr` was allocated by `swr_alloc_set_opts2`.
                unsafe { swr_free(&mut self.swr) };
            }
            if !self.probe_swr.is_null() {
                // SAFETY: `self.probe_swr` was allocated by `swr_alloc`.
                unsafe { swr_free(&mut self.probe_swr) };
            }
        }
        if !self.frame.is_null() {
            // SAFETY: `self.frame` was allocated by `av_frame_alloc`.
            unsafe { (self.api.syms.av_frame_free)(&mut self.frame) };
        }
        if !self.packet.is_null() {
            // SAFETY: `self.packet` was allocated by `av_packet_alloc`.
            unsafe { (self.api.syms.av_packet_free)(&mut self.packet) };
        }
        if !self.codec_ctx.is_null() {
            // SAFETY: `self.codec_ctx` was allocated by `avcodec_alloc_context3`.
            unsafe { (self.api.syms.avcodec_free_context)(&mut self.codec_ctx) };
        }
    }
}

impl FfmpegFfiAudioDecoder {
    /// Opens audio `stream_index` in `video_path` with `threads = "1"`, seeks
    /// to `pts_ns`, and prepares `swresample` output at `out_sample_rate` Hz
    /// and `out_channels` interleaved `f32` channels.
    pub fn open(
        api: Arc<FfmpegFfiApi>,
        video_path: &Path,
        stream_index: usize,
        pts_ns: u64,
        out_sample_rate: u32,
        out_channels: u16,
    ) -> Result<Self> {
        if !api.supports_audio_decode() {
            return Err(audio_err(
                "FFmpeg FFI audio decode / swresample symbols are not available",
            ));
        }
        if out_sample_rate == 0 || out_channels == 0 {
            return Err(audio_err(
                "invalid output audio sample rate or channel count",
            ));
        }

        let out_sample_fmt = api.sample_fmt_by_name("flt").unwrap_or(AV_SAMPLE_FMT_FLT);
        let find_decoder = api.syms.avcodec_find_decoder.unwrap();
        let swr_alloc = api.syms.swr_alloc.unwrap();

        let fmt = open_audio_format(&api, video_path)?;
        let stream_ptr = fmt.stream_ptr(stream_index)?;
        // SAFETY: `stream_ptr` was bounds-checked and is non-NULL.
        let stream = unsafe { &*(stream_ptr as *const AvStreamPrefix) };
        if stream.codecpar.is_null() {
            return Err(audio_err("audio stream codecpar is NULL"));
        }
        // SAFETY: `stream.codecpar` is a live `AVCodecParameters*`.
        let par = unsafe { &*(stream.codecpar as *const AvCodecParametersPrefix) };
        if par.codec_type != AVMEDIA_TYPE_AUDIO {
            return Err(audio_err(format!(
                "stream {stream_index} is not an audio stream"
            )));
        }
        let time_base = stream.time_base;
        let container_start_ns = fmt.container_start_ns();

        // Discard video and unused tracks inside the demuxer.
        fmt.discard_all_except(stream_index);

        // SAFETY: `par.codec_id` is a valid `AVCodecID` from `stream.codecpar`.
        let codec = unsafe { find_decoder(par.codec_id) };
        if codec.is_null() {
            return Err(audio_err(format!(
                "no FFmpeg decoder available for audio codec_id {}",
                par.codec_id
            )));
        }

        // SAFETY: `codec` is a non-NULL static `AVCodec*`.
        let codec_ctx = unsafe { (api.syms.avcodec_alloc_context3)(codec) };
        if codec_ctx.is_null() {
            return Err(audio_err("avcodec_alloc_context3 returned NULL"));
        }

        // SAFETY: `codec_ctx` and `stream.codecpar` are valid.
        let copy_rc =
            unsafe { (api.syms.avcodec_parameters_to_context)(codec_ctx, stream.codecpar) };
        if copy_rc < 0 {
            let mut c = codec_ctx;
            // SAFETY: `c` was allocated by `avcodec_alloc_context3`.
            unsafe { (api.syms.avcodec_free_context)(&mut c) };
            return Err(audio_err(format!(
                "avcodec_parameters_to_context failed: {}",
                api.format_av_error(copy_rc)
            )));
        }

        let mut codec_opts = AvDictGuard::new(&api);
        codec_opts.set("threads", "1");
        // SAFETY: `codec_ctx`, `codec`, and `codec_opts.ptr` are valid.
        let open_rc = unsafe { (api.syms.avcodec_open2)(codec_ctx, codec, &mut codec_opts.ptr) };
        drop(codec_opts);
        if open_rc < 0 {
            let mut c = codec_ctx;
            // SAFETY: `c` was allocated by `avcodec_alloc_context3`.
            unsafe { (api.syms.avcodec_free_context)(&mut c) };
            return Err(audio_err(format!(
                "avcodec_open2 failed for audio stream: {}",
                api.format_av_error(open_rc)
            )));
        }

        // SAFETY: allocate empty `AVPacket`, `AVFrame`, and probe `SwrContext`.
        let packet = unsafe { (api.syms.av_packet_alloc)() };
        // SAFETY: allocates an empty `AVFrame`.
        let frame = unsafe { (api.syms.av_frame_alloc)() };
        // SAFETY: allocates an empty `SwrContext` for ABI-safe frame inspection.
        let probe_swr = unsafe { swr_alloc() };

        let stream_idx_c =
            c_int::try_from(stream_index).map_err(|_| audio_err("stream index overflows c_int"))?;

        let decoder = Self {
            api,
            fmt,
            codec_ctx,
            packet,
            frame,
            probe_swr,
            swr: null_mut(),
            swr_in_rate: 0,
            swr_in_fmt: -1,
            swr_in_ch_layout: AvChannelLayout::zeroed(),
            swr_configured: false,
            stream_index: stream_idx_c,
            time_base,
            container_start_ns,
            out_sample_rate,
            out_channels,
            out_sample_fmt,
            target_pts_ns: pts_ns,
            reached_target: pts_ns == 0,
            flushing: false,
            drained_swr: false,
        };

        if decoder.packet.is_null() || decoder.frame.is_null() || decoder.probe_swr.is_null() {
            return Err(audio_err("failed to allocate audio packet/frame/swr"));
        }

        if pts_ns > 0 {
            let _ = decoder
                .fmt
                .seek_ns(decoder.stream_index, decoder.time_base, pts_ns, false);
            // SAFETY: `decoder.codec_ctx` is live.
            unsafe { (decoder.api.syms.avcodec_flush_buffers)(decoder.codec_ctx) };
        }

        Ok(decoder)
    }

    /// Decodes and resamples the next audio chunk into `out` (interleaved `f32`
    /// at `out_sample_rate` / `out_channels`). Returns `Ok(true)` with samples
    /// written to `out`, or `Ok(false)` at clean EOF.
    pub fn decode_next_samples_into(&mut self, out: &mut Vec<f32>) -> Result<bool> {
        out.clear();
        let swr_get_out_samples = self.api.syms.swr_get_out_samples.unwrap();
        let swr_convert = self.api.syms.swr_convert.unwrap();
        let out_ch = usize::from(self.out_channels);

        loop {
            if !self.receive_raw_frame()? {
                // Flush any samples buffered inside `swresample` at EOF.
                if !self.drained_swr && !self.swr.is_null() {
                    self.drained_swr = true;
                    // SAFETY: `self.swr` is initialized and live.
                    let pending = unsafe { swr_get_out_samples(self.swr, 0) };
                    if pending > 0 {
                        let cap_frames = pending as usize;
                        out.resize(cap_frames * out_ch, 0.0);
                        let mut out_plane = out.as_mut_ptr() as *mut u8;
                        // SAFETY: `out` has capacity for `pending * out_channels` f32s;
                        // NULL input flushes the resampler.
                        let converted =
                            unsafe { swr_convert(self.swr, &mut out_plane, pending, null(), 0) };
                        if converted > 0 {
                            out.truncate((converted as usize) * out_ch);
                            return Ok(true);
                        }
                        out.clear();
                    }
                }
                return Ok(false);
            }

            // SAFETY: `self.frame` was populated by `avcodec_receive_frame`.
            let inspected = unsafe { self.api.inspect_frame(self.frame) };
            if inspected.nb_samples <= 0 {
                // SAFETY: release empty audio frame.
                unsafe { (self.api.syms.av_frame_unref)(self.frame) };
                continue;
            }

            let in_rate = match self.ensure_swr_for_current_frame(inspected.format) {
                Ok(rate) => rate,
                Err(err) => {
                    // SAFETY: always release frame on error.
                    unsafe { (self.api.syms.av_frame_unref)(self.frame) };
                    return Err(err);
                }
            };

            // Trim pre-roll audio decoded before `target_pts_ns` after backward seek.
            let mut trim_out_frames = 0usize;
            if !self.reached_target {
                if let Some(frame_start_ns) =
                    relative_pts_ns(inspected.pts, self.time_base, self.container_start_ns)
                {
                    let frame_dur_ns = ((u128::from(inspected.nb_samples as u32)
                        * u128::from(NS_PER_SECOND))
                        / u128::from(in_rate)) as u64;
                    let frame_end_ns = frame_start_ns.saturating_add(frame_dur_ns);
                    if frame_end_ns <= self.target_pts_ns {
                        // SAFETY: discard pre-roll frame completely before resampling.
                        unsafe { (self.api.syms.av_frame_unref)(self.frame) };
                        continue;
                    }
                    if frame_start_ns < self.target_pts_ns {
                        let skip_ns = self.target_pts_ns - frame_start_ns;
                        trim_out_frames = ((u128::from(skip_ns) * u128::from(self.out_sample_rate))
                            / u128::from(NS_PER_SECOND))
                            as usize;
                    }
                    self.reached_target = true;
                } else {
                    self.reached_target = true;
                }
            }

            // SAFETY: `self.swr` was just verified/initialized by `ensure_swr_for_current_frame`.
            let max_out = unsafe { swr_get_out_samples(self.swr, inspected.nb_samples) };
            if max_out < 0 {
                // SAFETY: release frame on error.
                unsafe { (self.api.syms.av_frame_unref)(self.frame) };
                return Err(audio_err(format!(
                    "swr_get_out_samples failed: {}",
                    self.api.format_av_error(max_out)
                )));
            }
            if max_out == 0 {
                // SAFETY: resampler needs more input before producing output.
                unsafe { (self.api.syms.av_frame_unref)(self.frame) };
                continue;
            }

            let out_cap_frames = (max_out as usize).saturating_add(32);
            out.resize(out_cap_frames * out_ch, 0.0);
            let mut out_plane = out.as_mut_ptr() as *mut u8;
            let in_planes = if !inspected.extended_data.is_null() {
                inspected.extended_data as *const *const u8
            } else {
                inspected.data.as_ptr() as *const *const u8
            };

            // SAFETY: `self.swr` is initialized, `out_plane` holds `out_cap_frames * out_ch`
            // f32 samples (interleaved `AV_SAMPLE_FMT_FLT`), and `in_planes` points to the
            // valid sample planes of `self.frame`.
            let converted = unsafe {
                swr_convert(
                    self.swr,
                    &mut out_plane,
                    out_cap_frames as c_int,
                    in_planes,
                    inspected.nb_samples,
                )
            };
            // SAFETY: release decoded frame immediately after resampling.
            unsafe { (self.api.syms.av_frame_unref)(self.frame) };

            if converted < 0 {
                out.clear();
                return Err(audio_err(format!(
                    "swr_convert failed: {}",
                    self.api.format_av_error(converted)
                )));
            }
            if converted == 0 {
                out.clear();
                continue;
            }

            out.truncate((converted as usize) * out_ch);
            if trim_out_frames > 0 {
                let trim_samples = (trim_out_frames * out_ch).min(out.len());
                out.drain(..trim_samples);
            }
            if !out.is_empty() {
                return Ok(true);
            }
        }
    }

    /// Inspects `self.frame`'s input sample rate, sample format, and channel
    /// layout purely via `swr_config_frame` + `av_opt_get_*` (zero struct
    /// offset dependencies) and initializes or reconfigures `self.swr` when
    /// needed. Returns the frame's input sample rate in Hz.
    fn ensure_swr_for_current_frame(&mut self, frame_fmt: c_int) -> Result<u32> {
        let syms = &self.api.syms;
        let swr_config_frame = syms.swr_config_frame.unwrap();
        let av_opt_get_int = syms.av_opt_get_int.unwrap();
        let av_opt_get_chlayout = syms.av_opt_get_chlayout.unwrap();
        let ch_compare = syms.av_channel_layout_compare.unwrap();
        let swr_alloc_set_opts2 = syms.swr_alloc_set_opts2.unwrap();
        let swr_init = syms.swr_init.unwrap();

        // SAFETY: `self.probe_swr` is a valid `SwrContext*` and `self.frame` is a
        // freshly decoded audio `AVFrame*`. Passing `out = NULL` copies only the
        // input frame's rate, format, and channel layout using the DLL's own ABI.
        let cfg_rc = unsafe { swr_config_frame(self.probe_swr, null(), self.frame) };
        if cfg_rc < 0 {
            return Err(audio_err(format!(
                "swr_config_frame failed: {}",
                self.api.format_av_error(cfg_rc)
            )));
        }

        let mut in_rate_i64: i64 = 0;
        let mut in_fmt_i64: i64 = i64::from(frame_fmt);
        let mut in_ch_guard = ChLayoutGuard::zeroed(&self.api);

        let key_isr = c"isr";
        let key_isf = c"isf";
        let key_ichl = c"ichl";
        // SAFETY: `self.probe_swr` is an `AVClass`-backed `SwrContext*`.
        let rate_rc = unsafe {
            av_opt_get_int(
                self.probe_swr as *mut c_void,
                key_isr.as_ptr(),
                0,
                &mut in_rate_i64,
            )
        };
        // SAFETY: `self.probe_swr` is an `AVClass`-backed `SwrContext*`.
        let _ = unsafe {
            av_opt_get_int(
                self.probe_swr as *mut c_void,
                key_isf.as_ptr(),
                0,
                &mut in_fmt_i64,
            )
        };
        // SAFETY: `in_ch_guard.layout` is zero-initialized with trailing padding.
        let ch_rc = unsafe {
            av_opt_get_chlayout(
                self.probe_swr as *mut c_void,
                key_ichl.as_ptr(),
                0,
                &mut in_ch_guard.layout,
            )
        };

        let in_rate = c_int::try_from(in_rate_i64).unwrap_or(0);
        if rate_rc < 0 || in_rate <= 0 {
            return Err(audio_err(format!(
                "invalid audio frame sample rate ({in_rate})"
            )));
        }
        let in_fmt = c_int::try_from(in_fmt_i64).unwrap_or(frame_fmt);
        if ch_rc < 0 || in_ch_guard.layout.nb_channels <= 0 {
            in_ch_guard = ChLayoutGuard::default_channels(&self.api, 2)?;
        }

        // Fast path: input audio geometry unchanged since previous frame.
        if self.swr_configured
            && !self.swr.is_null()
            && self.swr_in_rate == in_rate
            && self.swr_in_fmt == in_fmt
            && {
                // SAFETY: both channel layouts were initialized by FFmpeg.
                unsafe { ch_compare(&self.swr_in_ch_layout, &in_ch_guard.layout) == 0 }
            }
        {
            return Ok(in_rate as u32);
        }

        // Reconfigure `self.swr` via `swr_alloc_set_opts2` + `swr_init`.
        let out_ch_guard =
            ChLayoutGuard::default_channels(&self.api, c_int::from(self.out_channels))?;
        // SAFETY: `out_ch_guard` and `in_ch_guard` are valid `AVChannelLayout`s;
        // `swr_alloc_set_opts2` reuses or allocates `self.swr`.
        let opts_rc = unsafe {
            swr_alloc_set_opts2(
                &mut self.swr,
                &out_ch_guard.layout,
                self.out_sample_fmt,
                self.out_sample_rate as c_int,
                &in_ch_guard.layout,
                in_fmt,
                in_rate,
                0,
                null_mut(),
            )
        };
        drop(out_ch_guard);
        if opts_rc < 0 || self.swr.is_null() {
            return Err(audio_err(format!(
                "swr_alloc_set_opts2 failed: {}",
                self.api.format_av_error(opts_rc)
            )));
        }

        // SAFETY: `self.swr` was just configured by `swr_alloc_set_opts2`.
        let init_rc = unsafe { swr_init(self.swr) };
        if init_rc < 0 {
            return Err(audio_err(format!(
                "swr_init failed: {}",
                self.api.format_av_error(init_rc)
            )));
        }

        if self.swr_configured {
            if let Some(uninit) = syms.av_channel_layout_uninit {
                // SAFETY: release previously stored input channel layout.
                unsafe { uninit(&mut self.swr_in_ch_layout) };
            }
        }
        self.swr_in_rate = in_rate;
        self.swr_in_fmt = in_fmt;
        self.swr_in_ch_layout = in_ch_guard.into_raw();
        self.swr_configured = true;
        Ok(in_rate as u32)
    }

    /// Pumps demuxed packets into the audio decoder until one `AVFrame` is
    /// ready in `self.frame`, or returns `Ok(false)` at clean EOF.
    fn receive_raw_frame(&mut self) -> Result<bool> {
        let syms = &self.api.syms;
        loop {
            // SAFETY: `self.codec_ctx` and `self.frame` are live.
            let recv_rc = unsafe { (syms.avcodec_receive_frame)(self.codec_ctx, self.frame) };
            if recv_rc == 0 {
                return Ok(true);
            }
            if recv_rc == AVERROR_EOF {
                return Ok(false);
            }
            if recv_rc != AVERROR_EAGAIN {
                return Err(audio_err(format!(
                    "audio avcodec_receive_frame failed: {}",
                    self.api.format_av_error(recv_rc)
                )));
            }
            if self.flushing {
                return Ok(false);
            }

            loop {
                // SAFETY: `self.fmt.ptr` and `self.packet` are live.
                let read_rc = unsafe { (syms.av_read_frame)(self.fmt.ptr, self.packet) };
                if read_rc < 0 {
                    if read_rc == AVERROR_EOF {
                        self.flushing = true;
                        // SAFETY: NULL packet initiates decoder drain.
                        let _ = unsafe { (syms.avcodec_send_packet)(self.codec_ctx, null()) };
                        break;
                    }
                    return Err(audio_err(format!(
                        "audio av_read_frame failed: {}",
                        self.api.format_av_error(read_rc)
                    )));
                }

                // SAFETY: `self.packet` was populated by `av_read_frame`.
                let pkt_stream = unsafe { (*(self.packet as *const AvPacketPrefix)).stream_index };
                if pkt_stream != self.stream_index {
                    // SAFETY: discard non-target packets immediately.
                    unsafe { (syms.av_packet_unref)(self.packet) };
                    continue;
                }

                // SAFETY: `self.codec_ctx` and `self.packet` are live.
                let send_rc = unsafe { (syms.avcodec_send_packet)(self.codec_ctx, self.packet) };
                // SAFETY: always release packet after `avcodec_send_packet`.
                unsafe { (syms.av_packet_unref)(self.packet) };
                if send_rc < 0 && send_rc != AVERROR_EAGAIN {
                    continue;
                }
                break;
            }
        }
    }
}
