//! Independent, multi-instance-safe FFmpeg LGPL direct FFI video decoder
//! and [`VideoDecodeBackend`] implementation.
//!
//! Every [`FfmpegFfiDecoder`] owns its own `AVFormatContext`, `AVCodecContext`,
//! `AVPacket`, `AVFrame`, and optional `SwsContext` with strict RAII cleanup.
//! Zero global mutable state is used, so multiple video instances (such as
//! side-by-side AB comparison) can decode concurrently and safely.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::raw::c_int;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use viewer_core::color::{AlphaMode, ColorMatrix, ColorRange, TransferFunc};
use viewer_core::error::{MediaError, Result};
use viewer_core::media::{
    nv12_byte_len, p010_byte_len, DecodedVideoFrame, RationalFps, SessionId, VideoFrameFormat,
    VideoStreamInfo,
};

use crate::backend::{is_video_magic, GopRange, VideoDecodeBackend};
use crate::color::{HdrMetadata, VideoColorInfo, VideoRotation};
use crate::ffmpeg::{total_frames_from_duration, IndexedVideoStream};

use super::sys::{
    AvCodec, AvCodecContext, AvCodecParameters, AvCodecParametersPrefix, AvContentLightMetadata,
    AvDictionary, AvFormatContext, AvFormatContextPrefix, AvFrame, AvMasteringDisplayMetadata,
    AvPacket, AvPacketPrefix, AvRational, AvStream, AvStreamPrefix, FfmpegFfiApi, InspectedFrame,
    SwsContext, AVCOL_RANGE_JPEG, AVCOL_RANGE_MPEG, AVCOL_SPC_BT2020_CL, AVCOL_SPC_BT2020_NCL,
    AVCOL_SPC_BT470BG, AVCOL_SPC_BT709, AVCOL_SPC_SMPTE170M, AVCOL_TRC_ARIB_STD_B67,
    AVCOL_TRC_LINEAR, AVCOL_TRC_SMPTE2084, AVDISCARD_ALL, AVERROR_EAGAIN, AVERROR_EOF,
    AVMEDIA_TYPE_VIDEO, AVSEEK_FLAG_BACKWARD, AV_NOPTS_VALUE, AV_PKT_DATA_DISPLAYMATRIX,
    AV_PKT_FLAG_KEY, AV_TIME_BASE, SWS_BILINEAR, SWS_CS_BT2020, SWS_CS_ITU601, SWS_CS_ITU709,
};

const NS_PER_SECOND: i128 = 1_000_000_000;
/// Maximum number of frames decoded in a single `decode_frame_range` call.
const MAX_FFI_RANGE_FRAMES: u64 = 32;
/// Safety cap on frames discarded during an accurate seek so a corrupted
/// container timestamp can never loop forever.
const MAX_ACCURATE_SEEK_DISCARD_FRAMES: usize = 600;

fn decoder_err(message: impl Into<String>) -> MediaError {
    MediaError::Decoder(message.into())
}

fn path_to_cstring(path: &Path) -> Result<CString> {
    let text = path.to_str().ok_or_else(|| {
        MediaError::External(format!(
            "FFmpeg FFI requires a UTF-8 path: {}",
            path.display()
        ))
    })?;
    CString::new(text).map_err(|_| {
        MediaError::External(format!(
            "path contains interior NUL byte: {}",
            path.display()
        ))
    })
}

/// Converts a timestamp in `time_base` units to nanoseconds using exact integer
/// arithmetic. Returns `None` for `AV_NOPTS_VALUE`, invalid `time_base`, or
/// negative values.
pub(crate) fn ts_to_ns(ts: i64, time_base: AvRational) -> Option<u64> {
    if ts == AV_NOPTS_VALUE || ts < 0 || time_base.num <= 0 || time_base.den <= 0 {
        return None;
    }
    let ns =
        (i128::from(ts) * i128::from(time_base.num) * NS_PER_SECOND) / i128::from(time_base.den);
    u64::try_from(ns).ok()
}

/// Converts a nanosecond offset from stream start to stream `time_base` units
/// using exact integer arithmetic.
pub(crate) fn ns_to_ts(offset_ns: u64, time_base: AvRational) -> Option<i64> {
    if time_base.num <= 0 || time_base.den <= 0 {
        return None;
    }
    let ts = (i128::from(offset_ns) * i128::from(time_base.den))
        / (NS_PER_SECOND * i128::from(time_base.num));
    i64::try_from(ts).ok()
}

fn map_av_color_space(space: c_int, width: u32, height: u32) -> ColorMatrix {
    match space {
        AVCOL_SPC_BT709 => ColorMatrix::Bt709,
        AVCOL_SPC_BT470BG | AVCOL_SPC_SMPTE170M => ColorMatrix::Bt601,
        AVCOL_SPC_BT2020_NCL | AVCOL_SPC_BT2020_CL => ColorMatrix::Bt2020,
        _ => ColorMatrix::resolve_default(width, height),
    }
}

fn map_av_color_range(range: c_int, pix_fmt_name: &str) -> ColorRange {
    match range {
        AVCOL_RANGE_JPEG => ColorRange::Pc,
        AVCOL_RANGE_MPEG => ColorRange::Tv,
        _ if pix_fmt_name.to_ascii_lowercase().starts_with("yuvj") => ColorRange::Pc,
        _ => ColorRange::Tv,
    }
}

fn map_av_transfer(trc: c_int) -> TransferFunc {
    match trc {
        AVCOL_TRC_SMPTE2084 => TransferFunc::Pq,
        AVCOL_TRC_ARIB_STD_B67 => TransferFunc::Hlg,
        AVCOL_TRC_LINEAR => TransferFunc::Linear,
        _ => TransferFunc::Srgb,
    }
}

fn sws_colorspace_for(matrix: ColorMatrix) -> c_int {
    match matrix {
        ColorMatrix::Bt709 => SWS_CS_ITU709,
        ColorMatrix::Bt601 => SWS_CS_ITU601,
        ColorMatrix::Bt2020 => SWS_CS_BT2020,
    }
}

fn rational_to_fps(r: AvRational) -> Option<RationalFps> {
    if r.num <= 0 || r.den <= 0 {
        return None;
    }
    RationalFps::new(r.num as u32, r.den as u32).ok()
}

/// RAII wrapper around `AVDictionary*`.
pub(crate) struct AvDictGuard<'a> {
    api: &'a FfmpegFfiApi,
    pub(crate) ptr: *mut AvDictionary,
}

impl<'a> AvDictGuard<'a> {
    pub(crate) fn new(api: &'a FfmpegFfiApi) -> Self {
        Self {
            api,
            ptr: null_mut(),
        }
    }

    pub(crate) fn set(&mut self, key: &str, value: &str) {
        let (Ok(k), Ok(v)) = (CString::new(key), CString::new(value)) else {
            return;
        };
        // SAFETY: `self.ptr` is a valid `AVDictionary*` pointer-to-pointer and
        // `k`/`v` are NUL-terminated strings.
        unsafe {
            let _ = (self.api.syms.av_dict_set)(&mut self.ptr, k.as_ptr(), v.as_ptr(), 0);
        }
    }
}

impl Drop for AvDictGuard<'_> {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was allocated by `av_dict_set`.
            unsafe { (self.api.syms.av_dict_free)(&mut self.ptr) };
        }
    }
}

/// RAII wrapper around an opened `AVFormatContext*`.
pub(crate) struct FormatContextGuard {
    api: Arc<FfmpegFfiApi>,
    pub(crate) ptr: *mut AvFormatContext,
}

impl FormatContextGuard {
    pub(crate) fn open(api: Arc<FfmpegFfiApi>, path: &Path, relaxed_probe: bool) -> Result<Self> {
        let (probesize, analyzeduration) = if relaxed_probe {
            ("5242880", "2000000")
        } else {
            ("1048576", "1000000")
        };
        Self::open_with_probe(api, path, probesize, analyzeduration)
    }

    pub(crate) fn open_with_probe(
        api: Arc<FfmpegFfiApi>,
        path: &Path,
        probesize: &str,
        analyzeduration: &str,
    ) -> Result<Self> {
        Self::open_internal(api, path, None, probesize, analyzeduration)
    }

    /// Opens `path` and marks every stream other than `keep_stream_index` as
    /// `AVDISCARD_ALL` *before* calling `avformat_find_stream_info` whenever
    /// the container header already populated `streams` (e.g. MKV/MP4/MOV).
    /// This avoids probing/buffering 4K video and unused tracks on audio and
    /// subtitle demuxers.
    pub(crate) fn open_single_stream(
        api: Arc<FfmpegFfiApi>,
        path: &Path,
        keep_stream_index: usize,
        probesize: &str,
        analyzeduration: &str,
    ) -> Result<Self> {
        Self::open_internal(
            api,
            path,
            Some(keep_stream_index),
            probesize,
            analyzeduration,
        )
    }

    fn open_internal(
        api: Arc<FfmpegFfiApi>,
        path: &Path,
        keep_stream_index: Option<usize>,
        probesize: &str,
        analyzeduration: &str,
    ) -> Result<Self> {
        let c_path = path_to_cstring(path)?;
        let mut opts = AvDictGuard::new(&api);
        opts.set("probesize", probesize);
        opts.set("analyzeduration", analyzeduration);
        let mut ptr: *mut AvFormatContext = null_mut();
        // SAFETY: `ptr` is initialized to NULL; `avformat_open_input` allocates
        // and populates `ptr` on success and leaves it NULL on failure.
        let open_rc = unsafe {
            (api.syms.avformat_open_input)(&mut ptr, c_path.as_ptr(), null(), &mut opts.ptr)
        };
        drop(opts);
        if open_rc < 0 || ptr.is_null() {
            return Err(decoder_err(format!(
                "avformat_open_input failed for {}: {}",
                path.display(),
                api.format_av_error(open_rc)
            )));
        }
        let guard = Self { api, ptr };
        if let Some(keep_idx) = keep_stream_index {
            // SAFETY: `guard.ptr` is a live `AVFormatContext*` with verified prefix layout.
            let nb = unsafe { (*(guard.ptr as *const AvFormatContextPrefix)).nb_streams as usize };
            if keep_idx < nb {
                guard.discard_all_except(keep_idx);
            }
        }
        // SAFETY: `guard.ptr` is a live `AVFormatContext*` from `avformat_open_input`.
        let info_rc = unsafe { (guard.api.syms.avformat_find_stream_info)(guard.ptr, null_mut()) };
        if info_rc < 0 {
            return Err(decoder_err(format!(
                "avformat_find_stream_info failed for {}: {}",
                path.display(),
                guard.api.format_av_error(info_rc)
            )));
        }
        if let Some(keep_idx) = keep_stream_index {
            guard.discard_all_except(keep_idx);
        }
        Ok(guard)
    }

    /// Returns the `AVStream*` for `stream_index` after bounds checking.
    pub(crate) fn stream_ptr(&self, stream_index: usize) -> Result<*mut AvStream> {
        // SAFETY: `self.ptr` is a live `AVFormatContext*` with verified prefix layout.
        let fmt = unsafe { &*(self.ptr as *const AvFormatContextPrefix) };
        if stream_index >= fmt.nb_streams as usize || fmt.streams.is_null() {
            return Err(decoder_err(format!(
                "stream index {stream_index} out of range (nb_streams = {})",
                fmt.nb_streams
            )));
        }
        // SAFETY: `stream_index < fmt.nb_streams` and `fmt.streams` is non-NULL.
        let stream_ptr = unsafe { *fmt.streams.add(stream_index) };
        if stream_ptr.is_null() {
            return Err(decoder_err(format!(
                "stream {stream_index} pointer is NULL"
            )));
        }
        Ok(stream_ptr)
    }

    /// Marks every stream except `keep_stream_index` as `AVDISCARD_ALL` so the
    /// demuxer avoids buffering unneeded 4K video or alternate track packets.
    pub(crate) fn discard_all_except(&self, keep_stream_index: usize) {
        // SAFETY: `self.ptr` is a live `AVFormatContext*` with verified prefix layout.
        let fmt = unsafe { &*(self.ptr as *const AvFormatContextPrefix) };
        if fmt.streams.is_null() {
            return;
        }
        let nb = fmt.nb_streams as usize;
        for idx in 0..nb {
            if idx == keep_stream_index {
                continue;
            }
            // SAFETY: `idx < nb` and `fmt.streams` is non-NULL.
            let stream_ptr = unsafe { *fmt.streams.add(idx) };
            if !stream_ptr.is_null() {
                // SAFETY: `stream_ptr` is a live `AVStream*` with verified prefix layout
                // where `discard` is writable.
                unsafe {
                    (*(stream_ptr as *mut AvStreamPrefix)).discard = AVDISCARD_ALL;
                }
            }
        }
    }

    /// Returns the container start time in nanoseconds (0 if absent or negative).
    pub(crate) fn container_start_ns(&self) -> u64 {
        // SAFETY: `self.ptr` is a live `AVFormatContext*` with verified prefix layout.
        let fmt = unsafe { &*(self.ptr as *const AvFormatContextPrefix) };
        if fmt.start_time != AV_NOPTS_VALUE && fmt.start_time > 0 {
            u64::try_from(i128::from(fmt.start_time) * (NS_PER_SECOND / i128::from(AV_TIME_BASE)))
                .unwrap_or(0)
        } else {
            0
        }
    }

    /// Seeks backward to `target_ns` (relative to `container_start_ns`).
    /// Prefers container-level `AV_TIME_BASE` seeking when `prefer_container_seek`
    /// is `true` (ideal for sparse subtitle tracks) and falls back cleanly.
    pub(crate) fn seek_ns(
        &self,
        stream_index: c_int,
        time_base: AvRational,
        target_ns: u64,
        prefer_container_seek: bool,
    ) -> Result<()> {
        let abs_ns = self.container_start_ns().saturating_add(target_ns);
        let container_us = i64::try_from(abs_ns / 1_000).unwrap_or(i64::MAX);
        let stream_ts = ns_to_ts(abs_ns, time_base);

        let try_container = || -> c_int {
            // SAFETY: `self.ptr` is a live `AVFormatContext*`; stream_index -1 uses `AV_TIME_BASE`.
            unsafe {
                (self.api.syms.av_seek_frame)(self.ptr, -1, container_us, AVSEEK_FLAG_BACKWARD)
            }
        };
        let try_stream = || -> c_int {
            let Some(ts) = stream_ts else {
                return -1;
            };
            // SAFETY: `self.ptr` is a live `AVFormatContext*` and `stream_index` is valid.
            unsafe {
                (self.api.syms.av_seek_frame)(self.ptr, stream_index, ts, AVSEEK_FLAG_BACKWARD)
            }
        };

        let first = if prefer_container_seek {
            try_container()
        } else {
            try_stream()
        };
        if first >= 0 {
            return Ok(());
        }
        let second = if prefer_container_seek {
            try_stream()
        } else {
            try_container()
        };
        if second >= 0 {
            return Ok(());
        }
        // Final fallback: seek to start of file.
        // SAFETY: `self.ptr` is a live `AVFormatContext*`.
        let fallback =
            unsafe { (self.api.syms.av_seek_frame)(self.ptr, -1, 0, AVSEEK_FLAG_BACKWARD) };
        if fallback >= 0 {
            Ok(())
        } else {
            Err(decoder_err(format!(
                "av_seek_frame failed for target {target_ns} ns: {}",
                self.api.format_av_error(first)
            )))
        }
    }

    fn find_best_video_stream(&self) -> Result<(c_int, *const AvCodec)> {
        let mut codec: *const AvCodec = null();
        // SAFETY: `self.ptr` is a live `AVFormatContext*`; `codec` receives the
        // matched decoder pointer (owned statically by libavcodec).
        let idx = unsafe {
            (self.api.syms.av_find_best_stream)(self.ptr, AVMEDIA_TYPE_VIDEO, -1, -1, &mut codec, 0)
        };
        if idx < 0 {
            return Err(decoder_err(format!(
                "no video stream found: {}",
                self.api.format_av_error(idx)
            )));
        }
        if codec.is_null() {
            return Err(decoder_err("no decoder available for video stream"));
        }
        Ok((idx, codec))
    }

    /// Reads stream metadata and color info for `stream_index`.
    fn inspect_stream(&self, stream_index: c_int) -> Result<ProbedStream> {
        // SAFETY: `self.ptr` is a live `AVFormatContext*` with verified prefix
        // layout (avformat 61/62/63).
        let fmt = unsafe { &*(self.ptr as *const AvFormatContextPrefix) };
        let idx = usize::try_from(stream_index)
            .map_err(|_| decoder_err("negative video stream index"))?;
        if idx >= fmt.nb_streams as usize || fmt.streams.is_null() {
            return Err(decoder_err("video stream index out of range"));
        }
        // SAFETY: `idx < fmt.nb_streams` and `fmt.streams` is non-NULL.
        let stream_ptr = unsafe { *fmt.streams.add(idx) };
        if stream_ptr.is_null() {
            return Err(decoder_err("video stream pointer is NULL"));
        }
        // SAFETY: `stream_ptr` is a live `AVStream*` with verified prefix layout.
        let stream = unsafe { &*(stream_ptr as *const AvStreamPrefix) };
        if stream.codecpar.is_null() {
            return Err(decoder_err("video stream codecpar is NULL"));
        }
        // SAFETY: `stream.codecpar` is a live `AVCodecParameters*` with verified prefix.
        let par = unsafe { &*(stream.codecpar as *const AvCodecParametersPrefix) };

        let width = u32::try_from(par.width)
            .ok()
            .filter(|&w| w > 0)
            .ok_or_else(|| decoder_err(format!("invalid video width {}", par.width)))?;
        let height = u32::try_from(par.height)
            .ok()
            .filter(|&h| h > 0)
            .ok_or_else(|| decoder_err(format!("invalid video height {}", par.height)))?;

        // SAFETY: `self.ptr` and `stream_ptr` are live; `frame` is allowed to be NULL.
        let guessed =
            unsafe { (self.api.syms.av_guess_frame_rate)(self.ptr, stream_ptr, null_mut()) };
        let fps = rational_to_fps(guessed)
            .or_else(|| rational_to_fps(stream.avg_frame_rate))
            .or_else(|| rational_to_fps(par.framerate))
            .ok_or_else(|| decoder_err("video stream has no valid frame rate"))?;

        let stream_duration_ns = ts_to_ns(stream.duration, stream.time_base);
        let format_duration_ns = if fmt.duration != AV_NOPTS_VALUE && fmt.duration > 0 {
            u64::try_from(i128::from(fmt.duration) * (NS_PER_SECOND / i128::from(AV_TIME_BASE)))
                .ok()
        } else {
            None
        };
        let duration_ns = stream_duration_ns.or(format_duration_ns);
        let total_frames = u64::try_from(stream.nb_frames)
            .ok()
            .filter(|&n| n > 0)
            .or_else(|| total_frames_from_duration(duration_ns, fps));

        let pixel_format = self.api.pix_fmt_name(par.format);
        let rotation = self.extract_rotation(par);
        let hdr = self.extract_hdr_metadata(par);
        let bit_depth = if pixel_format.contains("10") || pixel_format.contains("p010") {
            10
        } else if pixel_format.contains("12") {
            12
        } else {
            8
        };

        let info =
            VideoStreamInfo::new(width, height, fps, total_frames, duration_ns, pixel_format)?;
        let color = VideoColorInfo {
            matrix: map_av_color_space(par.color_space, width, height),
            range: map_av_color_range(par.color_range, &info.pixel_format),
            transfer: map_av_transfer(par.color_trc),
            alpha: AlphaMode::Straight,
            rotation,
            bit_depth,
            hdr,
        };

        let start_pts = if stream.start_time != AV_NOPTS_VALUE {
            Some(stream.start_time)
        } else {
            None
        };

        Ok(ProbedStream {
            info,
            color,
            time_base: stream.time_base,
            start_pts,
            codecpar: stream.codecpar,
        })
    }

    fn extract_rotation(&self, par: &AvCodecParametersPrefix) -> VideoRotation {
        let (Some(get_sd), Some(rot_fn)) = (
            self.api.syms.av_packet_side_data_get,
            self.api.syms.av_display_rotation_get,
        ) else {
            return VideoRotation::Deg0;
        };
        if par.coded_side_data.is_null() || par.nb_coded_side_data <= 0 {
            return VideoRotation::Deg0;
        }
        // SAFETY: `par.coded_side_data` points to `par.nb_coded_side_data` entries.
        let sd = unsafe {
            get_sd(
                par.coded_side_data,
                par.nb_coded_side_data,
                AV_PKT_DATA_DISPLAYMATRIX,
            )
        };
        if sd.is_null() {
            return VideoRotation::Deg0;
        }
        // SAFETY: `sd` is a valid `AVPacketSideData*`; display matrix is 9x i32 (36 bytes).
        let sd_ref = unsafe { &*sd };
        if sd_ref.data.is_null() || sd_ref.size < 9 * std::mem::size_of::<i32>() {
            return VideoRotation::Deg0;
        }
        // Copy into an aligned `[i32; 9]` buffer before calling `av_display_rotation_get`.
        let mut matrix = [0i32; 9];
        // SAFETY: `sd_ref.data` has at least 36 valid bytes.
        let bytes = unsafe { std::slice::from_raw_parts(sd_ref.data, 36) };
        let (chunks, _) = bytes.as_chunks::<4>();
        for (dst, chunk) in matrix.iter_mut().zip(chunks) {
            *dst = i32::from_ne_bytes(*chunk);
        }
        // SAFETY: `matrix` is a 9-element `i32` array.
        let deg = unsafe { -rot_fn(matrix.as_ptr()) };
        if deg.is_finite() {
            VideoRotation::from_degrees(deg.round() as i32)
        } else {
            VideoRotation::Deg0
        }
    }

    fn extract_hdr_metadata(&self, par: &AvCodecParametersPrefix) -> Option<HdrMetadata> {
        let name_fn = self.api.syms.av_packet_side_data_name?;
        if par.coded_side_data.is_null() || par.nb_coded_side_data <= 0 {
            return None;
        }
        let count = usize::try_from(par.nb_coded_side_data).ok()?;
        // SAFETY: `par.coded_side_data` points to `count` valid `AvPacketSideData` entries.
        let entries = unsafe { std::slice::from_raw_parts(par.coded_side_data, count) };
        let rational_to_f64 = |r: AvRational| -> Option<f64> {
            if r.den > 0 {
                Some(f64::from(r.num) / f64::from(r.den))
            } else {
                None
            }
        };
        let mut meta = HdrMetadata::default();
        for sd in entries {
            if sd.data.is_null() || sd.size == 0 {
                continue;
            }
            // SAFETY: `av_packet_side_data_name` returns a static NUL-terminated string or NULL.
            let name_ptr = unsafe { name_fn(sd.side_data_type) };
            if name_ptr.is_null() {
                continue;
            }
            // SAFETY: `name_ptr` is a valid static C string from libavcodec.
            let Ok(name) = unsafe { std::ffi::CStr::from_ptr(name_ptr) }.to_str() else {
                continue;
            };
            if name == "Mastering display metadata"
                && sd.size >= std::mem::size_of::<AvMasteringDisplayMetadata>()
            {
                // SAFETY: `sd.data` has at least `size_of::<AvMasteringDisplayMetadata>()` bytes.
                let md = unsafe {
                    std::ptr::read_unaligned(sd.data as *const AvMasteringDisplayMetadata)
                };
                if md.has_luminance != 0 {
                    if let Some(max_nits) = rational_to_f64(md.max_luminance) {
                        if max_nits > 0.0 {
                            meta.max_mastering_nits =
                                Some(max_nits.round().clamp(1.0, 10_000.0) as u32);
                        }
                    }
                    if let Some(min_nits) = rational_to_f64(md.min_luminance) {
                        if min_nits >= 0.0 {
                            meta.min_mastering_ten_thousandths =
                                Some((min_nits * 10_000.0).round().clamp(0.0, 10_000_000.0) as u32);
                        }
                    }
                }
                if md.has_primaries != 0 {
                    let to_50k = |r: AvRational| -> Option<u16> {
                        let v = rational_to_f64(r)?;
                        if (0.0..=1.0).contains(&v) {
                            Some((v * 50_000.0).round().clamp(0.0, 50_000.0) as u16)
                        } else {
                            None
                        }
                    };
                    if let (
                        Some(rx),
                        Some(ry),
                        Some(gx),
                        Some(gy),
                        Some(bx),
                        Some(by),
                        Some(wx),
                        Some(wy),
                    ) = (
                        to_50k(md.display_primaries[0][0]),
                        to_50k(md.display_primaries[0][1]),
                        to_50k(md.display_primaries[1][0]),
                        to_50k(md.display_primaries[1][1]),
                        to_50k(md.display_primaries[2][0]),
                        to_50k(md.display_primaries[2][1]),
                        to_50k(md.white_point[0]),
                        to_50k(md.white_point[1]),
                    ) {
                        meta.primaries_50000 = Some(([rx, ry], [gx, gy], [bx, by], [wx, wy]));
                    }
                }
            } else if name == "Content light level metadata"
                && sd.size >= std::mem::size_of::<AvContentLightMetadata>()
            {
                // SAFETY: `sd.data` has at least `size_of::<AvContentLightMetadata>()` bytes.
                let cll =
                    unsafe { std::ptr::read_unaligned(sd.data as *const AvContentLightMetadata) };
                if cll.max_cll > 0 {
                    meta.max_cll_nits = Some(cll.max_cll);
                }
                if cll.max_fall > 0 {
                    meta.max_fall_nits = Some(cll.max_fall);
                }
            }
        }
        (!meta.is_empty()).then_some(meta)
    }
}

impl Drop for FormatContextGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: `self.ptr` was opened by `avformat_open_input`.
            unsafe { (self.api.syms.avformat_close_input)(&mut self.ptr) };
        }
    }
}

struct ProbedStream {
    info: VideoStreamInfo,
    color: VideoColorInfo,
    time_base: AvRational,
    start_pts: Option<i64>,
    codecpar: *const AvCodecParameters,
}

impl FfmpegFfiApi {
    /// Header-only fast stream probe via `libavformat`, returning stream and
    /// color metadata without spawning `ffprobe`.
    pub fn probe_stream_fast_with_color(
        self: &Arc<Self>,
        path: &Path,
    ) -> Result<(VideoStreamInfo, VideoColorInfo)> {
        let probe_once = |relaxed: bool| -> Result<(VideoStreamInfo, VideoColorInfo)> {
            let fmt = FormatContextGuard::open(Arc::clone(self), path, relaxed)?;
            let (stream_idx, _codec) = fmt.find_best_video_stream()?;
            let probed = fmt.inspect_stream(stream_idx)?;
            Ok((probed.info, probed.color))
        };
        match probe_once(false) {
            Ok(res) => Ok(res),
            Err(_) => probe_once(true),
        }
    }
}

/// Outcome of pulling the next decoded frame from [`FfmpegFfiDecoder`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FfiFrameOutcome {
    Frame {
        pts_ns: Option<u64>,
        /// Optional per-frame HDR10+ (SMPTE ST 2094-40) scene peak luminance in nits.
        hdr10_plus_peak_nits: Option<f32>,
    },
    Eof,
}

/// Independent in-process FFmpeg decoder bound to a single media file.
///
/// Owns all FFmpeg contexts exclusively (no global mutable state), so multiple
/// instances can decode separate files in parallel (e.g. dual-video AB compare).
pub struct FfmpegFfiDecoder {
    api: Arc<FfmpegFfiApi>,
    fmt: FormatContextGuard,
    codec_ctx: *mut AvCodecContext,
    packet: *mut AvPacket,
    frame: *mut AvFrame,
    sws_ctx: *mut SwsContext,
    sws_key: Option<(c_int, c_int, c_int, c_int, c_int, c_int)>,
    video_stream_index: c_int,
    time_base: AvRational,
    start_pts: Option<i64>,
    info: VideoStreamInfo,
    color: VideoColorInfo,
    output_format: VideoFrameFormat,
    frame_ns: u64,
    flushing: bool,
    /// When an accurate seek lands on the first frame >= target, that frame
    /// remains resident in `self.frame` so the very next `decode_next_frame_into`
    /// packs it without decoding it twice.
    has_pending_frame: bool,
    pix_fmt_nv12: c_int,
    pix_fmt_p010le: c_int,
    pix_fmt_rgba: c_int,
    pix_fmt_yuv420p: c_int,
    pix_fmt_yuvj420p: c_int,
    pix_fmt_yuv420p10le: c_int,
}

// SAFETY: `FfmpegFfiDecoder` owns its FFmpeg contexts exclusively (never shared
// across threads concurrently); moving ownership to a dedicated reader thread
// is safe.
unsafe impl Send for FfmpegFfiDecoder {}

impl Drop for FfmpegFfiDecoder {
    fn drop(&mut self) {
        if !self.sws_ctx.is_null() {
            // SAFETY: `self.sws_ctx` was returned by `sws_getCachedContext`.
            unsafe { (self.api.syms.sws_free_context)(self.sws_ctx) };
            self.sws_ctx = null_mut();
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
        // `self.fmt` drops automatically via `FormatContextGuard`.
    }
}

impl FfmpegFfiDecoder {
    /// Opens `path` with the requested pixel format (`Nv12` or `Rgba8`) and
    /// bounded decoder thread count.
    pub fn open(
        api: Arc<FfmpegFfiApi>,
        path: &Path,
        output_format: VideoFrameFormat,
        decode_threads: u32,
    ) -> Result<Self> {
        let pix_fmt_nv12 = api.pix_fmt_by_name("nv12");
        let pix_fmt_p010le = api.pix_fmt_by_name("p010le");
        let pix_fmt_rgba = api.pix_fmt_by_name("rgba");
        let pix_fmt_yuv420p = api.pix_fmt_by_name("yuv420p");
        let pix_fmt_yuvj420p = api.pix_fmt_by_name("yuvj420p");
        let pix_fmt_yuv420p10le = api.pix_fmt_by_name("yuv420p10le");
        if pix_fmt_nv12 < 0 || pix_fmt_rgba < 0 {
            return Err(decoder_err(
                "libavutil could not resolve nv12/rgba pixel formats",
            ));
        }

        let fmt = match FormatContextGuard::open(Arc::clone(&api), path, false) {
            Ok(fmt) => fmt,
            Err(_) => FormatContextGuard::open(Arc::clone(&api), path, true)?,
        };
        let (video_stream_index, codec) = fmt.find_best_video_stream()?;
        let probed = fmt.inspect_stream(video_stream_index)?;

        // SAFETY: `codec` is a non-NULL static `AVCodec*` from `av_find_best_stream`.
        let codec_ctx = unsafe { (api.syms.avcodec_alloc_context3)(codec) };
        if codec_ctx.is_null() {
            return Err(decoder_err("avcodec_alloc_context3 returned NULL"));
        }

        // SAFETY: `codec_ctx` and `probed.codecpar` are valid.
        let copy_rc =
            unsafe { (api.syms.avcodec_parameters_to_context)(codec_ctx, probed.codecpar) };
        if copy_rc < 0 {
            let mut ctx = codec_ctx;
            // SAFETY: `ctx` was allocated by `avcodec_alloc_context3`.
            unsafe { (api.syms.avcodec_free_context)(&mut ctx) };
            return Err(decoder_err(format!(
                "avcodec_parameters_to_context failed: {}",
                api.format_av_error(copy_rc)
            )));
        }

        let mut codec_opts = AvDictGuard::new(&api);
        codec_opts.set("threads", &decode_threads.max(1).to_string());
        // SAFETY: `codec_ctx`, `codec`, and `codec_opts.ptr` are valid.
        let open_rc = unsafe { (api.syms.avcodec_open2)(codec_ctx, codec, &mut codec_opts.ptr) };
        drop(codec_opts);
        if open_rc < 0 {
            let mut ctx = codec_ctx;
            // SAFETY: `ctx` was allocated by `avcodec_alloc_context3`.
            unsafe { (api.syms.avcodec_free_context)(&mut ctx) };
            return Err(decoder_err(format!(
                "avcodec_open2 failed: {}",
                api.format_av_error(open_rc)
            )));
        }

        // SAFETY: allocates an empty `AVPacket`.
        let packet = unsafe { (api.syms.av_packet_alloc)() };
        // SAFETY: allocates an empty `AVFrame`.
        let frame = unsafe { (api.syms.av_frame_alloc)() };
        if packet.is_null() || frame.is_null() {
            let mut p = packet;
            let mut f = frame;
            let mut c = codec_ctx;
            // SAFETY: `av_*_free` tolerates NULL pointers.
            unsafe {
                if !f.is_null() {
                    (api.syms.av_frame_free)(&mut f);
                }
                if !p.is_null() {
                    (api.syms.av_packet_free)(&mut p);
                }
                (api.syms.avcodec_free_context)(&mut c);
            }
            return Err(decoder_err("failed to allocate AVPacket/AVFrame"));
        }

        let frame_ns = u64::try_from(probed.info.fps.frame_duration_ns()).unwrap_or(u64::MAX);

        Ok(Self {
            api,
            fmt,
            codec_ctx,
            packet,
            frame,
            sws_ctx: null_mut(),
            sws_key: None,
            video_stream_index,
            time_base: probed.time_base,
            start_pts: probed.start_pts,
            info: probed.info,
            color: probed.color,
            output_format,
            frame_ns,
            flushing: false,
            has_pending_frame: false,
            pix_fmt_nv12,
            pix_fmt_p010le,
            pix_fmt_rgba,
            pix_fmt_yuv420p,
            pix_fmt_yuvj420p,
            pix_fmt_yuv420p10le,
        })
    }

    pub fn info(&self) -> &VideoStreamInfo {
        &self.info
    }

    pub fn color_info(&self) -> &VideoColorInfo {
        &self.color
    }

    pub fn output_format(&self) -> VideoFrameFormat {
        self.output_format
    }

    /// Seeks the stream to `target_frame` using exact integer timestamp math.
    ///
    /// - When `accurate` is `false` (keyframe scrub preview), stops at the
    ///   nearest preceding keyframe so the next decode returns immediately.
    /// - When `accurate` is `true`, decodes and discards pre-roll frames up to
    ///   `target_frame`, aborting promptly if `cancel` flips to `true`.
    pub fn seek_to_frame(
        &mut self,
        target_frame: u64,
        accurate: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<()> {
        if self.has_pending_frame {
            // SAFETY: `self.frame` is a live `AVFrame*`.
            unsafe { (self.api.syms.av_frame_unref)(self.frame) };
            self.has_pending_frame = false;
        }
        self.flushing = false;

        let offset_ns =
            u64::try_from(u128::from(target_frame) * u128::from(self.frame_ns)).unwrap_or(u64::MAX);
        let base_ts = self.start_pts.unwrap_or(0);
        let target_ts = if target_frame == 0 {
            base_ts
        } else {
            let rel_ts = ns_to_ts(offset_ns, self.time_base).unwrap_or(0);
            base_ts.saturating_add(rel_ts)
        };

        // SAFETY: `self.fmt.ptr` and `self.codec_ctx` are live.
        let seek_rc = unsafe {
            (self.api.syms.av_seek_frame)(
                self.fmt.ptr,
                self.video_stream_index,
                target_ts,
                AVSEEK_FLAG_BACKWARD,
            )
        };
        if seek_rc < 0 {
            // Some containers reject seeking to `base_ts`; retry at timestamp 0.
            // SAFETY: `self.fmt.ptr` is live.
            let fallback_rc = unsafe {
                (self.api.syms.av_seek_frame)(
                    self.fmt.ptr,
                    self.video_stream_index,
                    0,
                    AVSEEK_FLAG_BACKWARD,
                )
            };
            if fallback_rc < 0 {
                return Err(decoder_err(format!(
                    "av_seek_frame failed for frame {target_frame}: {}",
                    self.api.format_av_error(seek_rc)
                )));
            }
        }
        // SAFETY: `self.codec_ctx` is live; flush clears stale decoded buffers.
        unsafe { (self.api.syms.avcodec_flush_buffers)(self.codec_ctx) };

        if !accurate || target_frame == 0 {
            return Ok(());
        }

        // Tolerance of half a frame duration absorbs minor container rounding.
        let half_frame_ts = ns_to_ts(self.frame_ns / 2, self.time_base).unwrap_or(0);
        let threshold_ts = target_ts.saturating_sub(half_frame_ts);

        for _ in 0..MAX_ACCURATE_SEEK_DISCARD_FRAMES {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Ok(());
            }
            if !self.receive_raw_frame()? {
                // Reached EOF before `target_ts`.
                return Ok(());
            }
            // SAFETY: `self.frame` was just populated by `avcodec_receive_frame`.
            let inspected = unsafe { self.api.inspect_frame(self.frame) };
            if inspected.pts == AV_NOPTS_VALUE || inspected.pts >= threshold_ts {
                self.has_pending_frame = true;
                return Ok(());
            }
            // SAFETY: release unneeded pre-roll frame before reading next.
            unsafe { (self.api.syms.av_frame_unref)(self.frame) };
        }
        Ok(())
    }

    /// Decodes the next frame directly into `dst` (reusing its existing heap
    /// capacity) in `self.output_format` (`Nv12` or `Rgba8`).
    pub fn decode_next_frame_into(&mut self, dst: &mut Vec<u8>) -> Result<FfiFrameOutcome> {
        let got_frame = if self.has_pending_frame {
            self.has_pending_frame = false;
            true
        } else {
            self.receive_raw_frame()?
        };
        if !got_frame {
            return Ok(FfiFrameOutcome::Eof);
        }
        // SAFETY: `self.frame` was populated by `receive_raw_frame`.
        let inspected = unsafe { self.api.inspect_frame(self.frame) };
        // SAFETY: `self.frame` is a live decoded `AVFrame*` whose side data is valid until `av_frame_unref`.
        let hdr10_plus_peak_nits =
            unsafe { self.api.extract_frame_hdr10_plus_peak_nits(self.frame) };
        let pts_ns = self.frame_pts_ns(inspected.pts);
        let pack_result = self.pack_frame_into(
            &inspected,
            self.info.width,
            self.info.height,
            self.output_format,
            dst,
        );
        // SAFETY: always release frame references before returning.
        unsafe { (self.api.syms.av_frame_unref)(self.frame) };
        pack_result?;
        Ok(FfiFrameOutcome::Frame {
            pts_ns,
            hdr10_plus_peak_nits,
        })
    }

    /// Extracts a single scaled RGBA8 thumbnail at `target_frame` directly
    /// into `dst` using keyframe seeking (fast hover preview, zero child spawn).
    pub fn extract_thumbnail_rgba_into(
        &mut self,
        target_frame: u64,
        dst_width: u32,
        dst_height: u32,
        dst: &mut Vec<u8>,
        cancel: Option<&AtomicBool>,
    ) -> Result<bool> {
        self.seek_to_frame(target_frame, false, cancel)?;
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Ok(false);
        }
        if !self.receive_raw_frame()? {
            return Ok(false);
        }
        // SAFETY: `self.frame` was populated by `receive_raw_frame`.
        let inspected = unsafe { self.api.inspect_frame(self.frame) };
        let pack_result = self.pack_frame_into(
            &inspected,
            dst_width,
            dst_height,
            VideoFrameFormat::Rgba8,
            dst,
        );
        // SAFETY: release decoded frame immediately.
        unsafe { (self.api.syms.av_frame_unref)(self.frame) };
        pack_result?;
        Ok(true)
    }

    fn frame_pts_ns(&self, pts: i64) -> Option<u64> {
        if pts == AV_NOPTS_VALUE {
            return None;
        }
        let relative = match self.start_pts {
            Some(start) if pts >= start => pts - start,
            _ => pts,
        };
        ts_to_ns(relative, self.time_base)
    }

    /// Pumps demuxer packets into the decoder until one decoded `AVFrame` is
    /// ready in `self.frame`, or returns `Ok(false)` at clean EOF.
    fn receive_raw_frame(&mut self) -> Result<bool> {
        loop {
            // SAFETY: `self.codec_ctx` and `self.frame` are live.
            let recv_rc =
                unsafe { (self.api.syms.avcodec_receive_frame)(self.codec_ctx, self.frame) };
            if recv_rc == 0 {
                return Ok(true);
            }
            if recv_rc == AVERROR_EOF {
                return Ok(false);
            }
            if recv_rc != AVERROR_EAGAIN {
                return Err(decoder_err(format!(
                    "avcodec_receive_frame failed: {}",
                    self.api.format_av_error(recv_rc)
                )));
            }
            if self.flushing {
                return Ok(false);
            }

            // Pull packets until we feed one video packet (or hit EOF and flush).
            loop {
                // SAFETY: `self.fmt.ptr` and `self.packet` are live.
                let read_rc = unsafe { (self.api.syms.av_read_frame)(self.fmt.ptr, self.packet) };
                if read_rc < 0 {
                    if read_rc == AVERROR_EOF {
                        self.flushing = true;
                        // SAFETY: sending NULL packet enters FFmpeg drain mode.
                        let _ =
                            unsafe { (self.api.syms.avcodec_send_packet)(self.codec_ctx, null()) };
                        break;
                    }
                    return Err(decoder_err(format!(
                        "av_read_frame failed: {}",
                        self.api.format_av_error(read_rc)
                    )));
                }

                // SAFETY: `self.packet` was populated by `av_read_frame`.
                let stream_idx = unsafe { (*(self.packet as *const AvPacketPrefix)).stream_index };
                if stream_idx != self.video_stream_index {
                    // SAFETY: release non-video packet (audio/subtitle/data).
                    unsafe { (self.api.syms.av_packet_unref)(self.packet) };
                    continue;
                }

                // SAFETY: `self.codec_ctx` and `self.packet` are live.
                let send_rc =
                    unsafe { (self.api.syms.avcodec_send_packet)(self.codec_ctx, self.packet) };
                // SAFETY: always unref packet after `avcodec_send_packet`.
                unsafe { (self.api.syms.av_packet_unref)(self.packet) };
                if send_rc < 0 && send_rc != AVERROR_EAGAIN {
                    // Corrupt packet in the stream: keep draining rather than
                    // aborting immediately if frames can still be produced.
                    continue;
                }
                break;
            }
        }
    }

    /// Packs or converts `inspected` directly into `dst` (reusing capacity).
    fn pack_frame_into(
        &mut self,
        inspected: &InspectedFrame,
        dst_w: u32,
        dst_h: u32,
        target_format: VideoFrameFormat,
        dst: &mut Vec<u8>,
    ) -> Result<()> {
        if inspected.width <= 0 || inspected.height <= 0 {
            return Err(decoder_err("decoded frame has non-positive dimensions"));
        }
        let src_w = inspected.width as u32;
        let src_h = inspected.height as u32;

        // Zero-swscale fast paths when dimensions match and format is native NV12 / YUV420P / P010 / YUV420P10LE.
        if target_format == VideoFrameFormat::Nv12 && src_w == dst_w && src_h == dst_h {
            if inspected.format == self.pix_fmt_nv12 {
                return pack_nv12_direct(inspected, dst_w, dst_h, dst);
            }
            if inspected.format == self.pix_fmt_yuv420p || inspected.format == self.pix_fmt_yuvj420p
            {
                return pack_yuv420p_to_nv12_direct(inspected, dst_w, dst_h, dst);
            }
        }
        if target_format == VideoFrameFormat::P010 && src_w == dst_w && src_h == dst_h {
            if self.pix_fmt_p010le >= 0 && inspected.format == self.pix_fmt_p010le {
                return pack_p010_direct(inspected, dst_w, dst_h, dst);
            }
            if self.pix_fmt_yuv420p10le >= 0 && inspected.format == self.pix_fmt_yuv420p10le {
                return pack_yuv420p10le_to_p010_direct(inspected, dst_w, dst_h, dst);
            }
        }

        // General path via cached `SwsContext` (handles 10-bit, 4:2:2, 4:4:4,
        // alpha RGBA, scaling for thumbnails, and odd/exotic pixel formats).
        let dst_pix_fmt = match target_format {
            VideoFrameFormat::Nv12 => self.pix_fmt_nv12,
            VideoFrameFormat::P010 => {
                if self.pix_fmt_p010le < 0 {
                    return Err(decoder_err("libavutil does not support p010le"));
                }
                self.pix_fmt_p010le
            }
            VideoFrameFormat::Rgba8 => self.pix_fmt_rgba,
        };
        let key = (
            inspected.width,
            inspected.height,
            inspected.format,
            dst_w as c_int,
            dst_h as c_int,
            dst_pix_fmt,
        );
        if self.sws_key != Some(key) || self.sws_ctx.is_null() {
            // SAFETY: all dimensions are validated > 0 and formats are valid.
            let new_ctx = unsafe {
                (self.api.syms.sws_get_cached_context)(
                    self.sws_ctx,
                    inspected.width,
                    inspected.height,
                    inspected.format,
                    dst_w as c_int,
                    dst_h as c_int,
                    dst_pix_fmt,
                    SWS_BILINEAR,
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            if new_ctx.is_null() {
                return Err(decoder_err("sws_getCachedContext returned NULL"));
            }
            self.sws_ctx = new_ctx;
            self.sws_key = Some(key);

            // Apply explicit matrix & range (AGENTS.md invariant 4).
            let cs = sws_colorspace_for(self.color.matrix);
            let src_range = match self.color.range {
                ColorRange::Pc => 1,
                ColorRange::Tv => 0,
            };
            let dst_range = match target_format {
                VideoFrameFormat::Rgba8 => 1, // full-range RGBA output
                VideoFrameFormat::Nv12 | VideoFrameFormat::P010 => src_range,
            };
            // SAFETY: `self.sws_ctx` is non-NULL; `sws_getCoefficients` returns
            // a static 4-element `int` array for standard `SWS_CS_*` constants.
            unsafe {
                let coeffs = (self.api.syms.sws_get_coefficients)(cs);
                if !coeffs.is_null() {
                    let _ = (self.api.syms.sws_set_colorspace_details)(
                        self.sws_ctx,
                        coeffs,
                        src_range,
                        coeffs,
                        dst_range,
                        0,
                        1 << 16,
                        1 << 16,
                    );
                }
            }
        }

        let src_ptrs: [*const u8; 4] = [
            inspected.data[0] as *const u8,
            inspected.data[1] as *const u8,
            inspected.data[2] as *const u8,
            inspected.data[3] as *const u8,
        ];
        let src_strides: [c_int; 4] = [
            inspected.linesize[0],
            inspected.linesize[1],
            inspected.linesize[2],
            inspected.linesize[3],
        ];

        match target_format {
            VideoFrameFormat::Nv12 => {
                let total = nv12_byte_len(dst_w, dst_h)?;
                let y_bytes = (dst_w as usize) * (dst_h as usize);
                dst.resize(total, 0);
                let (y_dst, uv_dst) = dst.split_at_mut(y_bytes);
                let dst_ptrs: [*mut u8; 4] = [
                    y_dst.as_mut_ptr(),
                    uv_dst.as_mut_ptr(),
                    null_mut(),
                    null_mut(),
                ];
                let stride = dst_w as c_int;
                let dst_strides: [c_int; 4] = [stride, stride, 0, 0];
                // SAFETY: `dst` has exact NV12 size `y_bytes + w*(h/2)` and
                // `self.sws_ctx` was configured for `(dst_w, dst_h, NV12)`.
                let scaled_h = unsafe {
                    (self.api.syms.sws_scale)(
                        self.sws_ctx,
                        src_ptrs.as_ptr(),
                        src_strides.as_ptr(),
                        0,
                        inspected.height,
                        dst_ptrs.as_ptr(),
                        dst_strides.as_ptr(),
                    )
                };
                if scaled_h <= 0 {
                    return Err(decoder_err("sws_scale failed producing NV12 frame"));
                }
            }
            VideoFrameFormat::P010 => {
                let total = p010_byte_len(dst_w, dst_h)?;
                let y_bytes = (dst_w as usize) * (dst_h as usize) * 2;
                dst.resize(total, 0);
                let (y_dst, uv_dst) = dst.split_at_mut(y_bytes);
                let dst_ptrs: [*mut u8; 4] = [
                    y_dst.as_mut_ptr(),
                    uv_dst.as_mut_ptr(),
                    null_mut(),
                    null_mut(),
                ];
                let stride = (dst_w as c_int) * 2;
                let dst_strides: [c_int; 4] = [stride, stride, 0, 0];
                // SAFETY: `dst` has exact P010LE size `2*W*H + W*H` and
                // `self.sws_ctx` was configured for `(dst_w, dst_h, P010LE)`.
                let scaled_h = unsafe {
                    (self.api.syms.sws_scale)(
                        self.sws_ctx,
                        src_ptrs.as_ptr(),
                        src_strides.as_ptr(),
                        0,
                        inspected.height,
                        dst_ptrs.as_ptr(),
                        dst_strides.as_ptr(),
                    )
                };
                if scaled_h <= 0 {
                    return Err(decoder_err("sws_scale failed producing P010 frame"));
                }
            }
            VideoFrameFormat::Rgba8 => {
                let total = (dst_w as usize)
                    .checked_mul(dst_h as usize)
                    .and_then(|px| px.checked_mul(4))
                    .ok_or_else(|| decoder_err("RGBA buffer size overflow"))?;
                dst.resize(total, 0);
                let dst_ptrs: [*mut u8; 4] = [dst.as_mut_ptr(), null_mut(), null_mut(), null_mut()];
                let dst_strides: [c_int; 4] = [(dst_w as c_int) * 4, 0, 0, 0];
                // SAFETY: `dst` has exact RGBA8 size `dst_w * dst_h * 4` and
                // `self.sws_ctx` was configured for `(dst_w, dst_h, RGBA)`.
                let scaled_h = unsafe {
                    (self.api.syms.sws_scale)(
                        self.sws_ctx,
                        src_ptrs.as_ptr(),
                        src_strides.as_ptr(),
                        0,
                        inspected.height,
                        dst_ptrs.as_ptr(),
                        dst_strides.as_ptr(),
                    )
                };
                if scaled_h <= 0 {
                    return Err(decoder_err("sws_scale failed producing RGBA8 frame"));
                }
            }
        }
        Ok(())
    }
}

/// Copies a native `AV_PIX_FMT_NV12` frame directly into packed `dst` with
/// zero `SwsContext` allocation.
pub(crate) fn pack_nv12_direct(
    inspected: &InspectedFrame,
    width: u32,
    height: u32,
    dst: &mut Vec<u8>,
) -> Result<()> {
    let w = width as usize;
    let h = height as usize;
    let uv_h = h / 2;
    let total = nv12_byte_len(width, height)?;
    let y_stride = usize::try_from(inspected.linesize[0])
        .ok()
        .filter(|&s| s >= w)
        .ok_or_else(|| decoder_err("invalid NV12 Y stride"))?;
    let uv_stride = usize::try_from(inspected.linesize[1])
        .ok()
        .filter(|&s| s >= w)
        .ok_or_else(|| decoder_err("invalid NV12 UV stride"))?;
    if inspected.data[0].is_null() || inspected.data[1].is_null() {
        return Err(decoder_err("NULL NV12 plane pointer"));
    }

    dst.clear();
    dst.reserve(total.saturating_sub(dst.capacity()));

    // SAFETY: `inspected.data[0]` holds `h` rows of at least `y_stride` bytes.
    let y_src = unsafe { std::slice::from_raw_parts(inspected.data[0], y_stride * h) };
    if y_stride == w {
        dst.extend_from_slice(&y_src[..w * h]);
    } else {
        for row in 0..h {
            let start = row * y_stride;
            dst.extend_from_slice(&y_src[start..start + w]);
        }
    }

    // SAFETY: `inspected.data[1]` holds `uv_h` rows of at least `uv_stride` bytes.
    let uv_src = unsafe { std::slice::from_raw_parts(inspected.data[1], uv_stride * uv_h) };
    if uv_stride == w {
        dst.extend_from_slice(&uv_src[..w * uv_h]);
    } else {
        for row in 0..uv_h {
            let start = row * uv_stride;
            dst.extend_from_slice(&uv_src[start..start + w]);
        }
    }
    debug_assert_eq!(dst.len(), total);
    Ok(())
}

/// Packs planar `AV_PIX_FMT_YUV420P` / `YUVJ420P` directly into semi-planar
/// NV12 (`Y` + interleaved `UV`) without allocating a `SwsContext`.
pub(crate) fn pack_yuv420p_to_nv12_direct(
    inspected: &InspectedFrame,
    width: u32,
    height: u32,
    dst: &mut Vec<u8>,
) -> Result<()> {
    let w = width as usize;
    let h = height as usize;
    let uv_w = w / 2;
    let uv_h = h / 2;
    let total = nv12_byte_len(width, height)?;
    let y_stride = usize::try_from(inspected.linesize[0])
        .ok()
        .filter(|&s| s >= w)
        .ok_or_else(|| decoder_err("invalid YUV420P Y stride"))?;
    let u_stride = usize::try_from(inspected.linesize[1])
        .ok()
        .filter(|&s| s >= uv_w)
        .ok_or_else(|| decoder_err("invalid YUV420P U stride"))?;
    let v_stride = usize::try_from(inspected.linesize[2])
        .ok()
        .filter(|&s| s >= uv_w)
        .ok_or_else(|| decoder_err("invalid YUV420P V stride"))?;
    if inspected.data[0].is_null() || inspected.data[1].is_null() || inspected.data[2].is_null() {
        return Err(decoder_err("NULL YUV420P plane pointer"));
    }

    dst.clear();
    dst.reserve(total.saturating_sub(dst.capacity()));

    // SAFETY: `inspected.data[0]` holds `h` rows of `y_stride` bytes.
    let y_src = unsafe { std::slice::from_raw_parts(inspected.data[0], y_stride * h) };
    if y_stride == w {
        dst.extend_from_slice(&y_src[..w * h]);
    } else {
        for row in 0..h {
            let start = row * y_stride;
            dst.extend_from_slice(&y_src[start..start + w]);
        }
    }

    // SAFETY: `inspected.data[1]` and `[2]` hold `uv_h` rows of `u_stride`/`v_stride` bytes.
    let u_src = unsafe { std::slice::from_raw_parts(inspected.data[1], u_stride * uv_h) };
    let v_src = unsafe { std::slice::from_raw_parts(inspected.data[2], v_stride * uv_h) };
    let y_len = w * h;
    dst.resize(total, 0);
    let uv_dst = &mut dst[y_len..];
    for row in 0..uv_h {
        let u_row = &u_src[row * u_stride..row * u_stride + uv_w];
        let v_row = &v_src[row * v_stride..row * v_stride + uv_w];
        let out_row = &mut uv_dst[row * w..row * w + w];
        let (pairs, _) = out_row.as_chunks_mut::<2>();
        for (pair, (&u, &v)) in pairs.iter_mut().zip(u_row.iter().zip(v_row.iter())) {
            pair[0] = u;
            pair[1] = v;
        }
    }
    Ok(())
}

/// Copies a native `AV_PIX_FMT_P010LE` frame directly into packed `dst` with
/// zero `SwsContext` allocation.
pub(crate) fn pack_p010_direct(
    inspected: &InspectedFrame,
    width: u32,
    height: u32,
    dst: &mut Vec<u8>,
) -> Result<()> {
    let w_bytes = (width as usize) * 2;
    let h = height as usize;
    let uv_h = h / 2;
    let total = p010_byte_len(width, height)?;
    let y_stride = usize::try_from(inspected.linesize[0])
        .ok()
        .filter(|&s| s >= w_bytes)
        .ok_or_else(|| decoder_err("invalid P010 Y stride"))?;
    let uv_stride = usize::try_from(inspected.linesize[1])
        .ok()
        .filter(|&s| s >= w_bytes)
        .ok_or_else(|| decoder_err("invalid P010 UV stride"))?;
    if inspected.data[0].is_null() || inspected.data[1].is_null() {
        return Err(decoder_err("NULL P010 plane pointer"));
    }

    dst.clear();
    dst.reserve(total.saturating_sub(dst.capacity()));

    // SAFETY: `inspected.data[0]` holds `h` rows of at least `y_stride` bytes.
    let y_src = unsafe { std::slice::from_raw_parts(inspected.data[0], y_stride * h) };
    if y_stride == w_bytes {
        dst.extend_from_slice(&y_src[..w_bytes * h]);
    } else {
        for row in 0..h {
            let start = row * y_stride;
            dst.extend_from_slice(&y_src[start..start + w_bytes]);
        }
    }

    // SAFETY: `inspected.data[1]` holds `uv_h` rows of at least `uv_stride` bytes.
    let uv_src = unsafe { std::slice::from_raw_parts(inspected.data[1], uv_stride * uv_h) };
    if uv_stride == w_bytes {
        dst.extend_from_slice(&uv_src[..w_bytes * uv_h]);
    } else {
        for row in 0..uv_h {
            let start = row * uv_stride;
            dst.extend_from_slice(&uv_src[start..start + w_bytes]);
        }
    }
    debug_assert_eq!(dst.len(), total);
    Ok(())
}

/// Packs planar 10-bit `AV_PIX_FMT_YUV420P10LE` directly into semi-planar
/// `P010LE` (upper 10 bits: `sample << 6`, interleaved `UV`) without allocating
/// a `SwsContext`.
pub(crate) fn pack_yuv420p10le_to_p010_direct(
    inspected: &InspectedFrame,
    width: u32,
    height: u32,
    dst: &mut Vec<u8>,
) -> Result<()> {
    let w = width as usize;
    let h = height as usize;
    let w_bytes = w * 2;
    let uv_w = w / 2;
    let uv_w_bytes = uv_w * 2;
    let uv_h = h / 2;
    let total = p010_byte_len(width, height)?;
    let y_stride = usize::try_from(inspected.linesize[0])
        .ok()
        .filter(|&s| s >= w_bytes)
        .ok_or_else(|| decoder_err("invalid YUV420P10LE Y stride"))?;
    let u_stride = usize::try_from(inspected.linesize[1])
        .ok()
        .filter(|&s| s >= uv_w_bytes)
        .ok_or_else(|| decoder_err("invalid YUV420P10LE U stride"))?;
    let v_stride = usize::try_from(inspected.linesize[2])
        .ok()
        .filter(|&s| s >= uv_w_bytes)
        .ok_or_else(|| decoder_err("invalid YUV420P10LE V stride"))?;
    if inspected.data[0].is_null() || inspected.data[1].is_null() || inspected.data[2].is_null() {
        return Err(decoder_err("NULL YUV420P10LE plane pointer"));
    }

    dst.resize(total, 0);
    let y_len = w_bytes * h;
    let (y_dst, uv_dst) = dst.split_at_mut(y_len);

    // SAFETY: `inspected.data[0]` holds `h` rows of `y_stride` bytes.
    let y_src = unsafe { std::slice::from_raw_parts(inspected.data[0], y_stride * h) };
    for row in 0..h {
        let src_row = &y_src[row * y_stride..row * y_stride + w_bytes];
        let out_row = &mut y_dst[row * w_bytes..row * w_bytes + w_bytes];
        let (src_chunks, _) = src_row.as_chunks::<2>();
        let (dst_chunks, _) = out_row.as_chunks_mut::<2>();
        for (dst_px, src_px) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
            let shifted = u16::from_le_bytes(*src_px).wrapping_shl(6);
            *dst_px = shifted.to_le_bytes();
        }
    }

    // SAFETY: `inspected.data[1]` and `[2]` hold `uv_h` rows of `u_stride`/`v_stride` bytes.
    let u_src = unsafe { std::slice::from_raw_parts(inspected.data[1], u_stride * uv_h) };
    let v_src = unsafe { std::slice::from_raw_parts(inspected.data[2], v_stride * uv_h) };
    for row in 0..uv_h {
        let u_row = &u_src[row * u_stride..row * u_stride + uv_w_bytes];
        let v_row = &v_src[row * v_stride..row * v_stride + uv_w_bytes];
        let out_row = &mut uv_dst[row * w_bytes..row * w_bytes + w_bytes];
        let (u_chunks, _) = u_row.as_chunks::<2>();
        let (v_chunks, _) = v_row.as_chunks::<2>();
        let (dst_pairs, _) = out_row.as_chunks_mut::<4>();
        for (pair, (u_px, v_px)) in dst_pairs
            .iter_mut()
            .zip(u_chunks.iter().zip(v_chunks.iter()))
        {
            let u_shifted = u16::from_le_bytes(*u_px).wrapping_shl(6).to_le_bytes();
            let v_shifted = u16::from_le_bytes(*v_px).wrapping_shl(6).to_le_bytes();
            pair[0] = u_shifted[0];
            pair[1] = u_shifted[1];
            pair[2] = v_shifted[0];
            pair[3] = v_shifted[1];
        }
    }
    Ok(())
}

/// [`VideoDecodeBackend`] implementation powered directly by [`FfmpegFfiApi`]
/// (zero child processes, safe for concurrent independent decode calls).
pub struct FfmpegFfiBackend {
    api: Arc<FfmpegFfiApi>,
    index_cache: Mutex<HashMap<PathBuf, Arc<IndexedVideoStream>>>,
    extensions: Vec<String>,
}

impl FfmpegFfiBackend {
    pub fn new(api: Arc<FfmpegFfiApi>) -> Self {
        Self {
            api,
            index_cache: Mutex::new(HashMap::new()),
            extensions: crate::VIDEO_EXTENSIONS
                .iter()
                .map(|ext| (*ext).to_owned())
                .collect(),
        }
    }

    pub fn detect(explicit_dir: Option<&Path>) -> Result<Self> {
        Ok(Self::new(Arc::new(FfmpegFfiApi::detect(explicit_dir)?)))
    }

    pub fn api(&self) -> &Arc<FfmpegFfiApi> {
        &self.api
    }

    pub fn probe_stream_fast_with_color(
        &self,
        path: &Path,
    ) -> Result<(VideoStreamInfo, VideoColorInfo)> {
        self.api.probe_stream_fast_with_color(path)
    }

    fn lock_cache(&self) -> MutexGuard<'_, HashMap<PathBuf, Arc<IndexedVideoStream>>> {
        self.index_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn cache_key(path: &Path) -> PathBuf {
        std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
    }

    fn ensure_indexed(&self, path: &Path) -> Result<Arc<IndexedVideoStream>> {
        let key = Self::cache_key(path);
        let mut cache = self.lock_cache();
        if let Some(indexed) = cache.get(&key) {
            return Ok(Arc::clone(indexed));
        }
        let indexed = Arc::new(self.build_index(path)?);
        cache.insert(key, Arc::clone(&indexed));
        Ok(indexed)
    }

    fn build_index(&self, path: &Path) -> Result<IndexedVideoStream> {
        let fmt = FormatContextGuard::open(Arc::clone(&self.api), path, true)?;
        let (video_idx, _codec) = fmt.find_best_video_stream()?;
        let probed = fmt.inspect_stream(video_idx)?;

        // SAFETY: allocates a temporary `AVPacket` for packet-header scanning.
        let mut pkt = unsafe { (self.api.syms.av_packet_alloc)() };
        if pkt.is_null() {
            return Err(decoder_err("av_packet_alloc failed during indexing"));
        }

        let mut packets: Vec<(u64, bool)> = Vec::new();
        loop {
            // SAFETY: `fmt.ptr` and `pkt` are live.
            let rc = unsafe { (self.api.syms.av_read_frame)(fmt.ptr, pkt) };
            if rc < 0 {
                break;
            }
            // SAFETY: `pkt` was populated by `av_read_frame`.
            let prefix = unsafe { &*(pkt as *const AvPacketPrefix) };
            if prefix.stream_index == video_idx {
                let raw_ts = if prefix.pts != AV_NOPTS_VALUE {
                    prefix.pts
                } else {
                    prefix.dts
                };
                if raw_ts != AV_NOPTS_VALUE {
                    let rel = match probed.start_pts {
                        Some(start) if raw_ts >= start => raw_ts - start,
                        _ => raw_ts,
                    };
                    if let Some(ns) = ts_to_ns(rel, probed.time_base) {
                        let is_key = (prefix.flags & AV_PKT_FLAG_KEY) != 0;
                        packets.push((ns, is_key));
                    }
                }
            }
            // SAFETY: release packet buffer before next read.
            unsafe { (self.api.syms.av_packet_unref)(pkt) };
        }
        // SAFETY: `pkt` was allocated by `av_packet_alloc`.
        unsafe { (self.api.syms.av_packet_free)(&mut pkt) };

        packets.sort_by_key(|(pts, _)| *pts);
        let pts_ns: Vec<u64> = packets.iter().map(|(pts, _)| *pts).collect();
        let keyframe_indices: Vec<u64> = packets
            .iter()
            .enumerate()
            .filter_map(|(i, (_, is_key))| is_key.then_some(i as u64))
            .collect();

        let mut info = probed.info;
        if info.total_frames.is_none() && !pts_ns.is_empty() {
            info.total_frames = Some(pts_ns.len() as u64);
        }

        Ok(IndexedVideoStream {
            info,
            color: probed.color,
            pts_ns,
            keyframe_indices,
        })
    }
}

impl VideoDecodeBackend for FfmpegFfiBackend {
    fn backend_id(&self) -> &str {
        "ffmpeg-ffi"
    }

    fn supported_extensions(&self) -> &[String] {
        &self.extensions
    }

    fn can_handle_magic(&self, magic_bytes: &[u8]) -> bool {
        is_video_magic(magic_bytes)
    }

    fn probe(&self, path: &Path) -> Result<VideoStreamInfo> {
        Ok(self.ensure_indexed(path)?.info.clone())
    }

    fn frame_pts_table(&self, path: &Path) -> Result<Vec<u64>> {
        Ok(self.ensure_indexed(path)?.pts_ns.clone())
    }

    fn gop_range_for(&self, path: &Path, frame_index: u64) -> Result<GopRange> {
        self.ensure_indexed(path)?.gop_range_for(frame_index)
    }

    fn decode_frame_range(
        &self,
        session: SessionId,
        path: &Path,
        range: GopRange,
    ) -> Result<Vec<DecodedVideoFrame>> {
        if range.is_empty() {
            return Err(decoder_err("empty GOP range"));
        }
        if range.len() > MAX_FFI_RANGE_FRAMES {
            return Err(decoder_err(format!(
                "decode range {range:?} exceeds maximum of {MAX_FFI_RANGE_FRAMES} frames"
            )));
        }
        let indexed = self.ensure_indexed(path)?;
        if range.end_frame_exclusive > indexed.total_frames() {
            return Err(decoder_err(format!(
                "GOP range {range:?} exceeds total frames {}",
                indexed.total_frames()
            )));
        }

        let mut decoder =
            FfmpegFfiDecoder::open(Arc::clone(&self.api), path, VideoFrameFormat::Rgba8, 2)?;
        decoder.seek_to_frame(range.start_frame, true, None)?;

        let width = indexed.info.width;
        let height = indexed.info.height;
        let frame_bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| decoder_err("RGBA frame size overflow"))?;
        let count = usize::try_from(range.len())
            .map_err(|_| decoder_err("GOP range length does not fit usize"))?;
        let mut frames = Vec::with_capacity(count);

        for frame_index in range.start_frame..range.end_frame_exclusive {
            let mut buf = Vec::with_capacity(frame_bytes);
            match decoder.decode_next_frame_into(&mut buf)? {
                FfiFrameOutcome::Frame {
                    pts_ns,
                    hdr10_plus_peak_nits,
                } => {
                    let exact_pts = indexed
                        .pts_ns
                        .get(usize::try_from(frame_index).unwrap_or(usize::MAX))
                        .copied()
                        .or(pts_ns)
                        .unwrap_or(0);
                    frames.push(
                        DecodedVideoFrame::new(session, frame_index, exact_pts, width, height, buf)
                            .map_err(|error| decoder_err(error.to_string()))?
                            .with_hdr10_plus_peak_nits(hdr10_plus_peak_nits),
                    );
                }
                FfiFrameOutcome::Eof => break,
            }
        }
        if frames.is_empty() {
            return Err(decoder_err("FFmpeg FFI produced zero frames for range"));
        }
        Ok(frames)
    }
}
