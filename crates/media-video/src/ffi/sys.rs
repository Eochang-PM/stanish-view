//! Raw C ABI bindings and runtime symbol loader for FFmpeg LGPL shared
//! libraries (`avutil`, `avcodec`, `avformat`, `swscale`, and optional
//! `swresample`).
//!
//! Safety & ABI discipline:
//! - Every `unsafe` block carries a `// SAFETY:` justification.
//! - Major ABI versions are strictly gated (`avutil` 59/60/61, `avcodec`
//!   61/62/63, `avformat` 61/62/63, `swscale` 8/9/10 — covering FFmpeg 7.x,
//!   8.0, and current master BtbN LGPL shared builds). Any unsupported major
//!   version fails cleanly so callers fall back to `FfmpegProcessBackend`.
//! - `AVCodecContext` is treated as 100% opaque (configured solely via
//!   `avcodec_parameters_to_context` and `AVDictionary` passed to
//!   `avcodec_open2`), eliminating any dependency on `AVCodecContext` field
//!   offsets.
//! - Only verified, ABI-stable leading struct prefixes are read from
//!   `AVFormatContext`, `AVStream`, `AVCodecParameters`, `AVPacket`, and
//!   `AVFrame` (with `avutil` 59 vs 60+ `AVFrame` layout selected explicitly
//!   at runtime from `avutil_version()`).
//! - No global mutable state: every loaded [`FfmpegFfiApi`] is immutable and
//!   `Arc`-shareable across multiple independent decoder instances.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::path::{Path, PathBuf};

use libloading::Library;
use viewer_core::error::{MediaError, Result};

use super::{classify_library_name, external, FfmpegDllReport, FfmpegLibraryVersion, LibraryKind};

/// Minimum and maximum supported major ABI versions for each required FFmpeg
/// library (FFmpeg 7.x, 8.0, and current master).
pub const SUPPORTED_AVUTIL_MAJORS: &[u32] = &[59, 60, 61];
pub const SUPPORTED_AVCODEC_MAJORS: &[u32] = &[61, 62, 63];
pub const SUPPORTED_AVFORMAT_MAJORS: &[u32] = &[61, 62, 63];
pub const SUPPORTED_SWSCALE_MAJORS: &[u32] = &[8, 9, 10];
pub const SUPPORTED_SWRESAMPLE_MAJORS: &[u32] = &[5, 6, 7];

pub const AV_NUM_DATA_POINTERS: usize = 8;
pub const AVMEDIA_TYPE_VIDEO: c_int = 0;
pub const AVMEDIA_TYPE_AUDIO: c_int = 1;
pub const AVMEDIA_TYPE_SUBTITLE: c_int = 3;
pub const AVDISCARD_ALL: c_int = 48;
pub const AV_SAMPLE_FMT_FLT: c_int = 3;
pub const AV_NOPTS_VALUE: i64 = i64::MIN;
pub const AV_TIME_BASE: i64 = 1_000_000;
pub const AVSEEK_FLAG_BACKWARD: c_int = 1;
pub const AV_PKT_FLAG_KEY: c_int = 0x0001;
pub const AV_PKT_DATA_DISPLAYMATRIX: c_int = 5;
pub const AV_LOG_QUIET: c_int = -8;

pub const AVCOL_RANGE_MPEG: c_int = 1;
pub const AVCOL_RANGE_JPEG: c_int = 2;

pub const AVCOL_SPC_BT709: c_int = 1;
pub const AVCOL_SPC_BT470BG: c_int = 5;
pub const AVCOL_SPC_SMPTE170M: c_int = 6;
pub const AVCOL_SPC_BT2020_NCL: c_int = 9;
pub const AVCOL_SPC_BT2020_CL: c_int = 10;

pub const AVCOL_TRC_LINEAR: c_int = 8;
pub const AVCOL_TRC_SMPTE2084: c_int = 16;
pub const AVCOL_TRC_ARIB_STD_B67: c_int = 18;

pub const SWS_BILINEAR: c_int = 2;
pub const SWS_CS_ITU709: c_int = 1;
pub const SWS_CS_ITU601: c_int = 5;
pub const SWS_CS_BT2020: c_int = 9;

/// `FFERRTAG('E', 'O', 'F', ' ')` = `-(int)MKTAG('E', 'O', 'F', ' ')`.
pub const AVERROR_EOF: c_int =
    -((b'E' as c_int) | ((b'O' as c_int) << 8) | ((b'F' as c_int) << 16) | ((b' ' as c_int) << 24));

/// Platform-specific `AVERROR(EAGAIN)` (`-EAGAIN`).
#[cfg(target_os = "macos")]
pub const AVERROR_EAGAIN: c_int = -35;
#[cfg(not(target_os = "macos"))]
pub const AVERROR_EAGAIN: c_int = -11;

/// Opaque C handles.
#[repr(C)]
pub struct AvFormatContext {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct AvStream {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct AvCodec {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct AvCodecContext {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct AvCodecParameters {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct AvPacket {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct AvFrame {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct AvDictionary {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct SwsContext {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct SwrContext {
    _opaque: [u8; 0],
}
#[repr(C)]
pub struct AvioContext {
    _opaque: [u8; 0],
}

/// Custom AVIO callback function pointer types.
pub type AvioReadPacketFn = unsafe extern "C" fn(*mut c_void, *mut u8, c_int) -> c_int;
pub type AvioWritePacketFn = unsafe extern "C" fn(*mut c_void, *const u8, c_int) -> c_int;
pub type AvioSeekFn = unsafe extern "C" fn(*mut c_void, i64, c_int) -> i64;
pub type AvioAllocContextFn = unsafe extern "C" fn(
    *mut u8,
    c_int,
    c_int,
    *mut c_void,
    Option<AvioReadPacketFn>,
    Option<AvioWritePacketFn>,
    Option<AvioSeekFn>,
) -> *mut AvioContext;

/// C ABI representation of FFmpeg 7/8 `AVChannelLayout` with defensive zeroed
/// trailing padding so official API calls (`av_channel_layout_default`,
/// `av_opt_get_chlayout`, `av_channel_layout_uninit`) never overrun the buffer.
#[repr(C)]
pub struct AvChannelLayout {
    pub order: c_int,
    pub nb_channels: c_int,
    pub mask_or_map: u64,
    pub opaque: *mut c_void,
    _pad: [u64; 4],
}

impl AvChannelLayout {
    pub fn zeroed() -> Self {
        Self {
            order: 0,
            nb_channels: 0,
            mask_or_map: 0,
            opaque: std::ptr::null_mut(),
            _pad: [0; 4],
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AvRational {
    pub num: c_int,
    pub den: c_int,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AvPacketSideData {
    pub data: *mut u8,
    pub size: usize,
    pub side_data_type: c_int,
}

/// SMPTE ST 2086 mastering display metadata (`libavutil/mastering_display_metadata.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AvMasteringDisplayMetadata {
    pub display_primaries: [[AvRational; 2]; 3],
    pub white_point: [AvRational; 2],
    pub min_luminance: AvRational,
    pub max_luminance: AvRational,
    pub has_primaries: c_int,
    pub has_luminance: c_int,
}

/// CTA-861.3 content light level metadata (`libavutil/mastering_display_metadata.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AvContentLightMetadata {
    pub max_cll: u32,
    pub max_fall: u32,
}

/// Leading ABI-stable prefix of `AVFrameSideData` (`libavutil/frame.h`).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AvFrameSideDataPrefix {
    pub side_data_type: c_int,
    pub data: *mut u8,
    pub size: usize,
}

/// Single percentile entry inside `AVHDRPlusColorTransformParams`.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AvHdrPlusPercentile {
    pub percentage: u8,
    pub percentile: AvRational,
}

/// Processing window parameters inside `AVDynamicHDRPlus`
/// (`libavutil/hdr_dynamic_metadata.h`, SMPTE ST 2094-40).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AvHdrPlusColorTransformParams {
    pub window_upper_left_corner_x: AvRational,
    pub window_upper_left_corner_y: AvRational,
    pub window_lower_right_corner_x: AvRational,
    pub window_lower_right_corner_y: AvRational,
    pub center_of_ellipse_x: u16,
    pub center_of_ellipse_y: u16,
    pub rotation_angle: u8,
    pub semimajor_axis_internal_ellipse: u16,
    pub semimajor_axis_external_ellipse: u16,
    pub semiminor_axis_external_ellipse: u16,
    pub overlap_process_option: c_int,
    pub maxscl: [AvRational; 3],
    pub average_maxrgb: AvRational,
    pub num_distribution_maxrgb_percentiles: u8,
    pub distribution_maxrgb: [AvHdrPlusPercentile; 15],
    pub fraction_bright_pixels: AvRational,
    pub tone_mapping_flag: u8,
    pub knee_point_x: AvRational,
    pub knee_point_y: AvRational,
    pub num_bezier_curve_anchors: u8,
    pub bezier_curve_anchors: [AvRational; 15],
    pub color_saturation_mapping_flag: u8,
    pub color_saturation_weight: AvRational,
}

/// Leading prefix of `AVDynamicHDRPlus` covering the full-frame window 0
/// (`libavutil/hdr_dynamic_metadata.h`, SMPTE ST 2094-40).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct AvDynamicHdrPlusPrefix {
    pub itu_t_t35_country_code: u8,
    pub application_version: u8,
    pub num_windows: u8,
    pub window0: AvHdrPlusColorTransformParams,
}

/// Verified leading prefix of `AVPacket` (identical across avcodec 61/62/63).
#[repr(C)]
pub struct AvPacketPrefix {
    pub buf: *mut c_void,
    pub pts: i64,
    pub dts: i64,
    pub data: *mut u8,
    pub size: c_int,
    pub stream_index: c_int,
    pub flags: c_int,
    pub side_data: *mut AvPacketSideData,
    pub side_data_elems: c_int,
    pub duration: i64,
    pub pos: i64,
}

/// Verified leading prefix of `AVFrame` for `avutil` major 59 (FFmpeg 7.x),
/// where deprecated `int key_frame` is still present before `pict_type`.
#[repr(C)]
pub struct AvFramePrefixV59 {
    pub data: [*mut u8; AV_NUM_DATA_POINTERS],
    pub linesize: [c_int; AV_NUM_DATA_POINTERS],
    pub extended_data: *mut *mut u8,
    pub width: c_int,
    pub height: c_int,
    pub nb_samples: c_int,
    pub format: c_int,
    pub key_frame: c_int,
    pub pict_type: c_int,
    pub sample_aspect_ratio: AvRational,
    pub pts: i64,
    pub pkt_dts: i64,
}

/// Verified leading prefix of `AVFrame` for `avutil` major 60/61 (FFmpeg 8.0 /
/// master), where `int key_frame` has been removed.
#[repr(C)]
pub struct AvFramePrefixV60Plus {
    pub data: [*mut u8; AV_NUM_DATA_POINTERS],
    pub linesize: [c_int; AV_NUM_DATA_POINTERS],
    pub extended_data: *mut *mut u8,
    pub width: c_int,
    pub height: c_int,
    pub nb_samples: c_int,
    pub format: c_int,
    pub pict_type: c_int,
    pub sample_aspect_ratio: AvRational,
    pub pts: i64,
    pub pkt_dts: i64,
}

/// Verified leading prefix of `AVCodecParameters` (identical across avcodec
/// 61/62/63: FFmpeg 7.x, 8.0, and master).
#[repr(C)]
pub struct AvCodecParametersPrefix {
    pub codec_type: c_int,
    pub codec_id: c_int,
    pub codec_tag: u32,
    pub extradata: *mut u8,
    pub extradata_size: c_int,
    pub coded_side_data: *mut AvPacketSideData,
    pub nb_coded_side_data: c_int,
    pub format: c_int,
    pub bit_rate: i64,
    pub bits_per_coded_sample: c_int,
    pub bits_per_raw_sample: c_int,
    pub profile: c_int,
    pub level: c_int,
    pub width: c_int,
    pub height: c_int,
    pub sample_aspect_ratio: AvRational,
    pub framerate: AvRational,
    pub field_order: c_int,
    pub color_range: c_int,
    pub color_primaries: c_int,
    pub color_trc: c_int,
    pub color_space: c_int,
}

/// Verified leading prefix of `AVStream` (identical across avformat 61/62/63).
#[repr(C)]
pub struct AvStreamPrefix {
    pub av_class: *const c_void,
    pub index: c_int,
    pub id: c_int,
    pub codecpar: *mut AvCodecParameters,
    pub priv_data: *mut c_void,
    pub time_base: AvRational,
    pub start_time: i64,
    pub duration: i64,
    pub nb_frames: i64,
    pub disposition: c_int,
    pub discard: c_int,
    pub sample_aspect_ratio: AvRational,
    pub metadata: *mut AvDictionary,
    pub avg_frame_rate: AvRational,
}

/// Verified leading prefix of `AVFormatContext` (identical across avformat
/// 61/62/63: FFmpeg 7.x, 8.0, and master).
#[repr(C)]
pub struct AvFormatContextPrefix {
    pub av_class: *const c_void,
    pub iformat: *const c_void,
    pub oformat: *const c_void,
    pub priv_data: *mut c_void,
    pub pb: *mut c_void,
    pub ctx_flags: c_int,
    pub nb_streams: c_uint,
    pub streams: *mut *mut AvStream,
    pub nb_stream_groups: c_uint,
    pub stream_groups: *mut *mut c_void,
    pub nb_chapters: c_uint,
    pub chapters: *mut *mut c_void,
    pub url: *mut c_char,
    pub start_time: i64,
    pub duration: i64,
}

/// Resolved C function pointers valid for the lifetime of [`FfmpegFfiApi`].
pub(crate) struct FfmpegSymbols {
    // libavutil
    pub av_frame_alloc: unsafe extern "C" fn() -> *mut AvFrame,
    pub av_frame_free: unsafe extern "C" fn(*mut *mut AvFrame),
    pub av_frame_unref: unsafe extern "C" fn(*mut AvFrame),
    pub av_dict_set:
        unsafe extern "C" fn(*mut *mut AvDictionary, *const c_char, *const c_char, c_int) -> c_int,
    pub av_dict_free: unsafe extern "C" fn(*mut *mut AvDictionary),
    pub av_get_pix_fmt: unsafe extern "C" fn(*const c_char) -> c_int,
    pub av_get_pix_fmt_name: unsafe extern "C" fn(c_int) -> *const c_char,
    pub av_strerror: unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int,
    pub av_log_set_level: Option<unsafe extern "C" fn(c_int)>,
    pub av_display_rotation_get: Option<unsafe extern "C" fn(*const i32) -> f64>,
    pub av_malloc: Option<unsafe extern "C" fn(usize) -> *mut c_void>,
    pub av_free: Option<unsafe extern "C" fn(*mut c_void)>,
    pub av_channel_layout_default: Option<unsafe extern "C" fn(*mut AvChannelLayout, c_int)>,
    pub av_channel_layout_uninit: Option<unsafe extern "C" fn(*mut AvChannelLayout)>,
    pub av_channel_layout_compare:
        Option<unsafe extern "C" fn(*const AvChannelLayout, *const AvChannelLayout) -> c_int>,
    pub av_get_sample_fmt: Option<unsafe extern "C" fn(*const c_char) -> c_int>,
    pub av_opt_get_int:
        Option<unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut i64) -> c_int>,
    pub av_opt_get_chlayout: Option<
        unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut AvChannelLayout) -> c_int,
    >,
    pub av_frame_get_side_data:
        Option<unsafe extern "C" fn(*const AvFrame, c_int) -> *const AvFrameSideDataPrefix>,
    pub av_frame_side_data_name: Option<unsafe extern "C" fn(c_int) -> *const c_char>,

    // libavcodec
    pub avcodec_alloc_context3: unsafe extern "C" fn(*const AvCodec) -> *mut AvCodecContext,
    pub avcodec_free_context: unsafe extern "C" fn(*mut *mut AvCodecContext),
    pub avcodec_find_decoder: Option<unsafe extern "C" fn(c_int) -> *const AvCodec>,
    pub avcodec_parameters_to_context:
        unsafe extern "C" fn(*mut AvCodecContext, *const AvCodecParameters) -> c_int,
    pub avcodec_parameters_copy:
        Option<unsafe extern "C" fn(*mut AvCodecParameters, *const AvCodecParameters) -> c_int>,
    pub avcodec_get_name: Option<unsafe extern "C" fn(c_int) -> *const c_char>,
    pub avcodec_open2:
        unsafe extern "C" fn(*mut AvCodecContext, *const AvCodec, *mut *mut AvDictionary) -> c_int,
    pub avcodec_send_packet: unsafe extern "C" fn(*mut AvCodecContext, *const AvPacket) -> c_int,
    pub avcodec_receive_frame: unsafe extern "C" fn(*mut AvCodecContext, *mut AvFrame) -> c_int,
    pub avcodec_flush_buffers: unsafe extern "C" fn(*mut AvCodecContext),
    pub av_packet_alloc: unsafe extern "C" fn() -> *mut AvPacket,
    pub av_packet_free: unsafe extern "C" fn(*mut *mut AvPacket),
    pub av_packet_unref: unsafe extern "C" fn(*mut AvPacket),
    pub av_packet_rescale_ts: Option<unsafe extern "C" fn(*mut AvPacket, AvRational, AvRational)>,
    pub av_packet_side_data_get: Option<
        unsafe extern "C" fn(*const AvPacketSideData, c_int, c_int) -> *const AvPacketSideData,
    >,
    pub av_packet_side_data_name: Option<unsafe extern "C" fn(c_int) -> *const c_char>,

    // libavformat
    pub avformat_open_input: unsafe extern "C" fn(
        *mut *mut AvFormatContext,
        *const c_char,
        *const c_void,
        *mut *mut AvDictionary,
    ) -> c_int,
    pub avformat_close_input: unsafe extern "C" fn(*mut *mut AvFormatContext),
    pub avformat_find_stream_info:
        unsafe extern "C" fn(*mut AvFormatContext, *mut *mut AvDictionary) -> c_int,
    pub av_find_best_stream: unsafe extern "C" fn(
        *mut AvFormatContext,
        c_int,
        c_int,
        c_int,
        *mut *const AvCodec,
        c_int,
    ) -> c_int,
    pub av_read_frame: unsafe extern "C" fn(*mut AvFormatContext, *mut AvPacket) -> c_int,
    pub av_seek_frame: unsafe extern "C" fn(*mut AvFormatContext, c_int, i64, c_int) -> c_int,
    pub av_guess_frame_rate:
        unsafe extern "C" fn(*mut AvFormatContext, *mut AvStream, *mut AvFrame) -> AvRational,
    pub avformat_alloc_output_context2: Option<
        unsafe extern "C" fn(
            *mut *mut AvFormatContext,
            *const c_void,
            *const c_char,
            *const c_char,
        ) -> c_int,
    >,
    pub avformat_new_stream:
        Option<unsafe extern "C" fn(*mut AvFormatContext, *const AvCodec) -> *mut AvStream>,
    pub avformat_write_header:
        Option<unsafe extern "C" fn(*mut AvFormatContext, *mut *mut AvDictionary) -> c_int>,
    pub av_write_frame: Option<unsafe extern "C" fn(*mut AvFormatContext, *mut AvPacket) -> c_int>,
    pub av_interleaved_write_frame:
        Option<unsafe extern "C" fn(*mut AvFormatContext, *mut AvPacket) -> c_int>,
    pub av_write_trailer: Option<unsafe extern "C" fn(*mut AvFormatContext) -> c_int>,
    pub avformat_free_context: Option<unsafe extern "C" fn(*mut AvFormatContext)>,
    pub avio_alloc_context: Option<AvioAllocContextFn>,
    pub avio_context_free: Option<unsafe extern "C" fn(*mut *mut AvioContext)>,
    pub avio_flush: Option<unsafe extern "C" fn(*mut AvioContext)>,

    // libswscale
    pub sws_get_cached_context: unsafe extern "C" fn(
        *mut SwsContext,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        c_int,
        *mut c_void,
        *mut c_void,
        *const f64,
    ) -> *mut SwsContext,
    pub sws_free_context: unsafe extern "C" fn(*mut SwsContext),
    pub sws_scale: unsafe extern "C" fn(
        *mut SwsContext,
        *const *const u8,
        *const c_int,
        c_int,
        c_int,
        *const *mut u8,
        *const c_int,
    ) -> c_int,
    pub sws_get_coefficients: unsafe extern "C" fn(c_int) -> *const c_int,
    pub sws_set_colorspace_details: unsafe extern "C" fn(
        *mut SwsContext,
        *const c_int,
        c_int,
        *const c_int,
        c_int,
        c_int,
        c_int,
        c_int,
    ) -> c_int,

    // libswresample (optional; populated when swresample ABI major is supported)
    pub swr_alloc: Option<unsafe extern "C" fn() -> *mut SwrContext>,
    pub swr_alloc_set_opts2: Option<
        unsafe extern "C" fn(
            *mut *mut SwrContext,
            *const AvChannelLayout,
            c_int,
            c_int,
            *const AvChannelLayout,
            c_int,
            c_int,
            c_int,
            *mut c_void,
        ) -> c_int,
    >,
    pub swr_config_frame:
        Option<unsafe extern "C" fn(*mut SwrContext, *const AvFrame, *const AvFrame) -> c_int>,
    pub swr_init: Option<unsafe extern "C" fn(*mut SwrContext) -> c_int>,
    pub swr_convert: Option<
        unsafe extern "C" fn(
            *mut SwrContext,
            *mut *mut u8,
            c_int,
            *const *const u8,
            c_int,
        ) -> c_int,
    >,
    pub swr_free: Option<unsafe extern "C" fn(*mut *mut SwrContext)>,
    pub swr_get_out_samples: Option<unsafe extern "C" fn(*mut SwrContext, c_int) -> c_int>,
}

/// Runtime-loaded, LGPL-verified FFmpeg shared library bundle.
///
/// Immutable after construction and safe to share via `Arc<FfmpegFfiApi>`
/// across multiple independent decoder instances (including concurrent dual-video
/// playback). Drop order intentionally releases higher-level libraries
/// (`avformat`, `avcodec`, `swscale`, `swresample`) before `avutil`.
pub struct FfmpegFfiApi {
    pub(crate) syms: FfmpegSymbols,
    pub(crate) report: FfmpegDllReport,
    /// Dynamically resolved `AV_FRAME_DATA_DYNAMIC_HDR_PLUS` enum value (via
    /// `av_frame_side_data_name`), immune to FFmpeg major-version enum shifts.
    pub(crate) hdr10_plus_side_data_type: Option<c_int>,
    // Keep loaded libraries alive for the lifetime of `syms`.
    // Rust drops struct fields in declaration order, so dependents unload before `avutil`.
    _avformat: Library,
    _avcodec: Library,
    _swscale: Library,
    _swresample: Option<Library>,
    _avutil: Library,
}

// SAFETY: `FfmpegFfiApi` holds only immutable function pointers and OS dynamic
// library handles; all mutable FFmpeg state lives inside per-session decoders.
unsafe impl Send for FfmpegFfiApi {}
// SAFETY: Sharing immutable C function pointers across threads is safe; modern
// FFmpeg (4.0+) supports concurrent independent decoder contexts.
unsafe impl Sync for FfmpegFfiApi {}

impl std::fmt::Debug for FfmpegFfiApi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfmpegFfiApi")
            .field("directory", &self.report.directory)
            .field("version_info", &self.report.version_info)
            .field("avutil", &self.report.avutil)
            .field("avcodec", &self.report.avcodec)
            .field("avformat", &self.report.avformat)
            .field("swscale", &self.report.swscale)
            .field("swresample", &self.report.swresample)
            .finish()
    }
}

/// Checks whether a probed library set satisfies the verified ABI major
/// versions and LGPL license requirement.
pub fn is_supported_abi(report: &FfmpegDllReport) -> Result<()> {
    if !report.is_lgpl_compatible() {
        return Err(external(format!(
            "FFmpeg shared libraries are not LGPL-compatible (license: {:?}); refusing direct FFI",
            report.license
        )));
    }
    if !SUPPORTED_AVUTIL_MAJORS.contains(&report.avutil.major) {
        return Err(external(format!(
            "unsupported libavutil ABI major {} (supported: {:?})",
            report.avutil.major, SUPPORTED_AVUTIL_MAJORS
        )));
    }
    let avcodec = report
        .avcodec
        .ok_or_else(|| external("libavcodec shared library missing"))?;
    if !SUPPORTED_AVCODEC_MAJORS.contains(&avcodec.major) {
        return Err(external(format!(
            "unsupported libavcodec ABI major {} (supported: {:?})",
            avcodec.major, SUPPORTED_AVCODEC_MAJORS
        )));
    }
    let avformat = report
        .avformat
        .ok_or_else(|| external("libavformat shared library missing"))?;
    if !SUPPORTED_AVFORMAT_MAJORS.contains(&avformat.major) {
        return Err(external(format!(
            "unsupported libavformat ABI major {} (supported: {:?})",
            avformat.major, SUPPORTED_AVFORMAT_MAJORS
        )));
    }
    let swscale = report
        .swscale
        .ok_or_else(|| external("libswscale shared library missing"))?;
    if !SUPPORTED_SWSCALE_MAJORS.contains(&swscale.major) {
        return Err(external(format!(
            "unsupported libswscale ABI major {} (supported: {:?})",
            swscale.major, SUPPORTED_SWSCALE_MAJORS
        )));
    }
    Ok(())
}

/// Loads one shared library from `path`. On Windows, uses
/// `LOAD_WITH_ALTERED_SEARCH_PATH` so sibling DLLs (`avutil`, `swresample`,
/// etc.) placed inside `managed_ffmpeg_dir` resolve cleanly even when that
/// directory is not in `PATH`.
pub(crate) fn load_shared_library(path: &Path) -> Result<Library> {
    #[cfg(windows)]
    {
        const LOAD_WITH_ALTERED_SEARCH_PATH: u32 = 0x0000_0008;
        // SAFETY: `path` is an explicit file path discovered inside a probed
        // directory; `LOAD_WITH_ALTERED_SEARCH_PATH` scopes sibling DLL lookup
        // to that directory without mutating process-wide search paths.
        let win_lib = unsafe {
            libloading::os::windows::Library::load_with_flags(path, LOAD_WITH_ALTERED_SEARCH_PATH)
        }
        .map_err(|error| external(format!("failed to load {}: {error}", path.display())))?;
        Ok(win_lib.into())
    }
    #[cfg(not(windows))]
    {
        // SAFETY: `path` is an explicit shared-library file path discovered
        // inside a probed directory.
        unsafe { Library::new(path) }
            .map_err(|error| external(format!("failed to load {}: {error}", path.display())))
    }
}

/// Resolves a required symbol from `lib` and copies the function pointer value.
///
/// # Safety
/// The caller must ensure `T` matches the exact C ABI signature of `symbol`
/// and that `lib` outlives every invocation of the returned pointer.
unsafe fn get_required<T: Copy>(lib: &Library, path: &Path, symbol: &'static [u8]) -> Result<T> {
    // SAFETY: forwarded from caller contract; symbol name is NUL-terminated.
    let sym = unsafe { lib.get::<T>(symbol) }.map_err(|error| {
        let name = String::from_utf8_lossy(symbol)
            .trim_end_matches('\0')
            .to_owned();
        external(format!(
            "missing symbol {name} in {}: {error}",
            path.display()
        ))
    })?;
    Ok(*sym)
}

/// Resolves an optional symbol from `lib`.
///
/// # Safety
/// Same as [`get_required`].
unsafe fn get_optional<T: Copy>(lib: &Library, symbol: &'static [u8]) -> Option<T> {
    // SAFETY: forwarded from caller contract; symbol name is NUL-terminated.
    unsafe { lib.get::<T>(symbol) }.ok().map(|sym| *sym)
}

fn c_string_from_ptr(ptr: *const c_char, symbol: &str) -> Result<String> {
    if ptr.is_null() {
        return Err(external(format!("{symbol} returned NULL")));
    }
    // SAFETY: `ptr` is non-NULL and points to a static NUL-terminated string
    // owned by a loaded FFmpeg library.
    Ok(unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned())
}

fn scan_directory_libraries(dir: &Path) -> Result<Vec<(LibraryKind, PathBuf)>> {
    if !dir.is_dir() {
        return Err(external(format!(
            "FFmpeg shared-library directory does not exist: {}",
            dir.display()
        )));
    }
    let mut found: Vec<(LibraryKind, PathBuf)> = Vec::new();
    let entries = std::fs::read_dir(dir)
        .map_err(|error| external(format!("failed to read {}: {error}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            external(format!(
                "failed to read entry in {}: {error}",
                dir.display()
            ))
        })?;
        let path = entry.path();
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if let Some(kind) = classify_library_name(name) {
            found.push((kind, path));
        }
    }
    found.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(found)
}

impl FfmpegFfiApi {
    /// Loads FFmpeg LGPL shared libraries from `dir`, verifying LGPL licensing,
    /// ABI major versions, and every required symbol before returning.
    pub fn load_from_dir(dir: &Path) -> Result<Self> {
        let found = scan_directory_libraries(dir)?;
        let pick = |kind: LibraryKind| -> Option<&Path> {
            found
                .iter()
                .find(|(candidate, _)| *candidate == kind)
                .map(|(_, path)| path.as_path())
        };

        let avutil_path = pick(LibraryKind::Avutil).ok_or_else(|| {
            external(format!(
                "avutil shared library not found in {}",
                dir.display()
            ))
        })?;
        let avcodec_path = pick(LibraryKind::Avcodec).ok_or_else(|| {
            external(format!(
                "avcodec shared library not found in {}",
                dir.display()
            ))
        })?;
        let avformat_path = pick(LibraryKind::Avformat).ok_or_else(|| {
            external(format!(
                "avformat shared library not found in {}",
                dir.display()
            ))
        })?;
        let swscale_path = pick(LibraryKind::Swscale).ok_or_else(|| {
            external(format!(
                "swscale shared library not found in {}",
                dir.display()
            ))
        })?;
        let swresample_path = pick(LibraryKind::Swresample);

        // Load in strict dependency order so sibling DLLs resolve from `dir`.
        let avutil_lib = load_shared_library(avutil_path)?;
        let (avutil_ver, version_info, license) = {
            // SAFETY: ABI-stable FFmpeg version/license query functions.
            let ver_fn: unsafe extern "C" fn() -> c_uint =
                unsafe { get_required(&avutil_lib, avutil_path, b"avutil_version\0")? };
            // SAFETY: ABI-stable FFmpeg version info query.
            let info_fn: unsafe extern "C" fn() -> *const c_char =
                unsafe { get_required(&avutil_lib, avutil_path, b"av_version_info\0")? };
            // SAFETY: ABI-stable FFmpeg license string query (`avutil_license`).
            let lic_fn: unsafe extern "C" fn() -> *const c_char =
                unsafe { get_required(&avutil_lib, avutil_path, b"avutil_license\0")? };
            // SAFETY: resolved from live `avutil_lib`.
            let ver = FfmpegLibraryVersion::from_packed(unsafe { ver_fn() });
            // SAFETY: resolved from live `avutil_lib`; NULL checked inside helper.
            let info = c_string_from_ptr(unsafe { info_fn() }, "av_version_info")?;
            // SAFETY: resolved from live `avutil_lib`; NULL checked inside helper.
            let lic = c_string_from_ptr(unsafe { lic_fn() }, "avutil_license")?;
            (ver, info, lic)
        };

        let swresample_lib = match swresample_path {
            Some(path) => load_shared_library(path).ok(),
            None => None,
        };
        let swresample_ver = match (&swresample_lib, swresample_path) {
            (Some(lib), Some(path)) => {
                // SAFETY: ABI-stable version function.
                let ver_fn: Option<unsafe extern "C" fn() -> c_uint> =
                    unsafe { get_optional(lib, b"swresample_version\0") };
                let _ = path;
                // SAFETY: resolved from live `swresample_lib`.
                ver_fn.map(|f| FfmpegLibraryVersion::from_packed(unsafe { f() }))
            }
            _ => None,
        };

        let swscale_lib = load_shared_library(swscale_path)?;
        // SAFETY: ABI-stable version function.
        let swscale_ver = FfmpegLibraryVersion::from_packed(unsafe {
            let f: unsafe extern "C" fn() -> c_uint =
                get_required(&swscale_lib, swscale_path, b"swscale_version\0")?;
            f()
        });

        let avcodec_lib = load_shared_library(avcodec_path)?;
        // SAFETY: ABI-stable version function.
        let avcodec_ver = FfmpegLibraryVersion::from_packed(unsafe {
            let f: unsafe extern "C" fn() -> c_uint =
                get_required(&avcodec_lib, avcodec_path, b"avcodec_version\0")?;
            f()
        });

        let avformat_lib = load_shared_library(avformat_path)?;
        // SAFETY: ABI-stable version function.
        let avformat_ver = FfmpegLibraryVersion::from_packed(unsafe {
            let f: unsafe extern "C" fn() -> c_uint =
                get_required(&avformat_lib, avformat_path, b"avformat_version\0")?;
            f()
        });

        let report = FfmpegDllReport {
            directory: dir.to_path_buf(),
            avutil: avutil_ver,
            avcodec: Some(avcodec_ver),
            avformat: Some(avformat_ver),
            swscale: Some(swscale_ver),
            swresample: swresample_ver,
            version_info,
            license,
        };
        is_supported_abi(&report)?;

        let swr_lib_supported = swresample_lib.as_ref().filter(|_| {
            swresample_ver.is_some_and(|v| SUPPORTED_SWRESAMPLE_MAJORS.contains(&v.major))
        });

        // SAFETY: Every symbol name and signature matches FFmpeg 7.x / 8.0 /
        // master C headers, and the loaded `Library` handles are moved into the
        // returned `FfmpegFfiApi` so they outlive every call through `syms`.
        let syms = unsafe {
            FfmpegSymbols {
                av_frame_alloc: get_required(&avutil_lib, avutil_path, b"av_frame_alloc\0")?,
                av_frame_free: get_required(&avutil_lib, avutil_path, b"av_frame_free\0")?,
                av_frame_unref: get_required(&avutil_lib, avutil_path, b"av_frame_unref\0")?,
                av_dict_set: get_required(&avutil_lib, avutil_path, b"av_dict_set\0")?,
                av_dict_free: get_required(&avutil_lib, avutil_path, b"av_dict_free\0")?,
                av_get_pix_fmt: get_required(&avutil_lib, avutil_path, b"av_get_pix_fmt\0")?,
                av_get_pix_fmt_name: get_required(
                    &avutil_lib,
                    avutil_path,
                    b"av_get_pix_fmt_name\0",
                )?,
                av_strerror: get_required(&avutil_lib, avutil_path, b"av_strerror\0")?,
                av_log_set_level: get_optional(&avutil_lib, b"av_log_set_level\0"),
                av_display_rotation_get: get_optional(&avutil_lib, b"av_display_rotation_get\0"),
                av_malloc: get_optional(&avutil_lib, b"av_malloc\0"),
                av_free: get_optional(&avutil_lib, b"av_free\0"),
                av_channel_layout_default: get_optional(
                    &avutil_lib,
                    b"av_channel_layout_default\0",
                ),
                av_channel_layout_uninit: get_optional(&avutil_lib, b"av_channel_layout_uninit\0"),
                av_channel_layout_compare: get_optional(
                    &avutil_lib,
                    b"av_channel_layout_compare\0",
                ),
                av_get_sample_fmt: get_optional(&avutil_lib, b"av_get_sample_fmt\0"),
                av_opt_get_int: get_optional(&avutil_lib, b"av_opt_get_int\0"),
                av_opt_get_chlayout: get_optional(&avutil_lib, b"av_opt_get_chlayout\0"),
                av_frame_get_side_data: get_optional(&avutil_lib, b"av_frame_get_side_data\0"),
                av_frame_side_data_name: get_optional(&avutil_lib, b"av_frame_side_data_name\0"),

                avcodec_alloc_context3: get_required(
                    &avcodec_lib,
                    avcodec_path,
                    b"avcodec_alloc_context3\0",
                )?,
                avcodec_free_context: get_required(
                    &avcodec_lib,
                    avcodec_path,
                    b"avcodec_free_context\0",
                )?,
                avcodec_find_decoder: get_optional(&avcodec_lib, b"avcodec_find_decoder\0"),
                avcodec_parameters_to_context: get_required(
                    &avcodec_lib,
                    avcodec_path,
                    b"avcodec_parameters_to_context\0",
                )?,
                avcodec_parameters_copy: get_optional(&avcodec_lib, b"avcodec_parameters_copy\0"),
                avcodec_get_name: get_optional(&avcodec_lib, b"avcodec_get_name\0"),
                avcodec_open2: get_required(&avcodec_lib, avcodec_path, b"avcodec_open2\0")?,
                avcodec_send_packet: get_required(
                    &avcodec_lib,
                    avcodec_path,
                    b"avcodec_send_packet\0",
                )?,
                avcodec_receive_frame: get_required(
                    &avcodec_lib,
                    avcodec_path,
                    b"avcodec_receive_frame\0",
                )?,
                avcodec_flush_buffers: get_required(
                    &avcodec_lib,
                    avcodec_path,
                    b"avcodec_flush_buffers\0",
                )?,
                av_packet_alloc: get_required(&avcodec_lib, avcodec_path, b"av_packet_alloc\0")?,
                av_packet_free: get_required(&avcodec_lib, avcodec_path, b"av_packet_free\0")?,
                av_packet_unref: get_required(&avcodec_lib, avcodec_path, b"av_packet_unref\0")?,
                av_packet_rescale_ts: get_optional(&avcodec_lib, b"av_packet_rescale_ts\0"),
                av_packet_side_data_get: get_optional(&avcodec_lib, b"av_packet_side_data_get\0"),
                av_packet_side_data_name: get_optional(&avcodec_lib, b"av_packet_side_data_name\0"),

                avformat_open_input: get_required(
                    &avformat_lib,
                    avformat_path,
                    b"avformat_open_input\0",
                )?,
                avformat_close_input: get_required(
                    &avformat_lib,
                    avformat_path,
                    b"avformat_close_input\0",
                )?,
                avformat_find_stream_info: get_required(
                    &avformat_lib,
                    avformat_path,
                    b"avformat_find_stream_info\0",
                )?,
                av_find_best_stream: get_required(
                    &avformat_lib,
                    avformat_path,
                    b"av_find_best_stream\0",
                )?,
                av_read_frame: get_required(&avformat_lib, avformat_path, b"av_read_frame\0")?,
                av_seek_frame: get_required(&avformat_lib, avformat_path, b"av_seek_frame\0")?,
                av_guess_frame_rate: get_required(
                    &avformat_lib,
                    avformat_path,
                    b"av_guess_frame_rate\0",
                )?,
                avformat_alloc_output_context2: get_optional(
                    &avformat_lib,
                    b"avformat_alloc_output_context2\0",
                ),
                avformat_new_stream: get_optional(&avformat_lib, b"avformat_new_stream\0"),
                avformat_write_header: get_optional(&avformat_lib, b"avformat_write_header\0"),
                av_write_frame: get_optional(&avformat_lib, b"av_write_frame\0"),
                av_interleaved_write_frame: get_optional(
                    &avformat_lib,
                    b"av_interleaved_write_frame\0",
                ),
                av_write_trailer: get_optional(&avformat_lib, b"av_write_trailer\0"),
                avformat_free_context: get_optional(&avformat_lib, b"avformat_free_context\0"),
                avio_alloc_context: get_optional(&avformat_lib, b"avio_alloc_context\0"),
                avio_context_free: get_optional(&avformat_lib, b"avio_context_free\0"),
                avio_flush: get_optional(&avformat_lib, b"avio_flush\0"),

                sws_get_cached_context: get_required(
                    &swscale_lib,
                    swscale_path,
                    b"sws_getCachedContext\0",
                )?,
                sws_free_context: get_required(&swscale_lib, swscale_path, b"sws_freeContext\0")?,
                sws_scale: get_required(&swscale_lib, swscale_path, b"sws_scale\0")?,
                sws_get_coefficients: get_required(
                    &swscale_lib,
                    swscale_path,
                    b"sws_getCoefficients\0",
                )?,
                sws_set_colorspace_details: get_required(
                    &swscale_lib,
                    swscale_path,
                    b"sws_setColorspaceDetails\0",
                )?,

                swr_alloc: swr_lib_supported.and_then(|lib| get_optional(lib, b"swr_alloc\0")),
                swr_alloc_set_opts2: swr_lib_supported
                    .and_then(|lib| get_optional(lib, b"swr_alloc_set_opts2\0")),
                swr_config_frame: swr_lib_supported
                    .and_then(|lib| get_optional(lib, b"swr_config_frame\0")),
                swr_init: swr_lib_supported.and_then(|lib| get_optional(lib, b"swr_init\0")),
                swr_convert: swr_lib_supported.and_then(|lib| get_optional(lib, b"swr_convert\0")),
                swr_free: swr_lib_supported.and_then(|lib| get_optional(lib, b"swr_free\0")),
                swr_get_out_samples: swr_lib_supported
                    .and_then(|lib| get_optional(lib, b"swr_get_out_samples\0")),
            }
        };

        if let Some(set_level) = syms.av_log_set_level {
            // SAFETY: idempotent C call setting FFmpeg's log verbosity to quiet
            // so benign seek/probe warnings never flood stderr.
            unsafe { set_level(AV_LOG_QUIET) };
        }

        let hdr10_plus_side_data_type = syms.av_frame_side_data_name.and_then(|name_fn| {
            (0..64).find(|&sd_type| {
                // SAFETY: `av_frame_side_data_name` returns a static C string or NULL for any enum int.
                let ptr = unsafe { name_fn(sd_type) };
                if ptr.is_null() {
                    return false;
                }
                // SAFETY: non-NULL static C string owned by loaded `libavutil`.
                let name = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
                name.contains("SMPTE2094-40") || name.contains("HDR10+")
            })
        });

        Ok(Self {
            syms,
            report,
            hdr10_plus_side_data_type,
            _avformat: avformat_lib,
            _avcodec: avcodec_lib,
            _swscale: swscale_lib,
            _swresample: swresample_lib,
            _avutil: avutil_lib,
        })
    }

    /// Searches candidate directories in priority order:
    /// 1. `explicit_dir` (e.g. `managed_ffmpeg_dir`),
    /// 2. executable directory and `<exe dir>/ffmpeg`,
    /// 3. `PATH` entries (and standard macOS Homebrew lib dirs, which still
    ///    undergo strict LGPL license verification).
    pub fn detect(explicit_dir: Option<&Path>) -> Result<Self> {
        let mut dirs: Vec<PathBuf> = Vec::new();
        let mut push_unique = |path: PathBuf| {
            if path.is_dir() && !dirs.contains(&path) {
                dirs.push(path);
            }
        };
        if let Some(dir) = explicit_dir {
            push_unique(dir.to_path_buf());
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                push_unique(parent.to_path_buf());
                push_unique(parent.join("ffmpeg"));
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for path in std::env::split_paths(&paths) {
                push_unique(path);
            }
        }
        #[cfg(target_os = "macos")]
        {
            for extra in ["/opt/homebrew/lib", "/usr/local/lib"] {
                push_unique(PathBuf::from(extra));
            }
        }

        let mut last_error: Option<MediaError> = None;
        for dir in dirs {
            match Self::load_from_dir(&dir) {
                Ok(api) => return Ok(api),
                Err(err) => last_error = Some(err),
            }
        }
        Err(last_error.unwrap_or_else(|| {
            external("no LGPL-compatible FFmpeg shared libraries found for direct FFI")
        }))
    }

    /// Version and license report for the loaded shared libraries.
    pub fn report(&self) -> &FfmpegDllReport {
        &self.report
    }

    /// True when all `avformat` output, custom `AVIO`, and `codecpar` copy
    /// symbols required for in-process IEC 61937 `spdif` muxing are resolved.
    pub fn supports_spdif_muxing(&self) -> bool {
        let s = &self.syms;
        s.avformat_alloc_output_context2.is_some()
            && s.avformat_new_stream.is_some()
            && s.avformat_write_header.is_some()
            && (s.av_write_frame.is_some() || s.av_interleaved_write_frame.is_some())
            && s.av_write_trailer.is_some()
            && s.avformat_free_context.is_some()
            && s.avio_alloc_context.is_some()
            && s.avio_context_free.is_some()
            && s.avio_flush.is_some()
            && s.av_malloc.is_some()
            && s.av_free.is_some()
            && s.avcodec_parameters_copy.is_some()
    }

    /// True when `libavcodec` + `libswresample` + `libavutil` channel-layout
    /// symbols required for in-process 1.0x PCM decoding are resolved.
    pub fn supports_audio_decode(&self) -> bool {
        let s = &self.syms;
        s.avcodec_find_decoder.is_some()
            && s.av_channel_layout_default.is_some()
            && s.av_channel_layout_uninit.is_some()
            && s.av_channel_layout_compare.is_some()
            && s.av_opt_get_int.is_some()
            && s.av_opt_get_chlayout.is_some()
            && s.swr_alloc.is_some()
            && s.swr_alloc_set_opts2.is_some()
            && s.swr_config_frame.is_some()
            && s.swr_init.is_some()
            && s.swr_convert.is_some()
            && s.swr_free.is_some()
            && s.swr_get_out_samples.is_some()
    }

    /// True when `libavcodec` codec-name lookup required for in-process
    /// embedded subtitle demuxing is resolved.
    pub fn supports_subtitle_demux(&self) -> bool {
        self.syms.avcodec_get_name.is_some()
    }

    /// Looks up a canonical codec name via `avcodec_get_name`.
    pub(crate) fn codec_name(&self, codec_id: c_int) -> Option<String> {
        let f = self.syms.avcodec_get_name?;
        // SAFETY: `avcodec_get_name` returns a static NUL-terminated string (or NULL).
        let ptr = unsafe { f(codec_id) };
        if ptr.is_null() {
            return None;
        }
        // SAFETY: `ptr` is non-NULL and owned statically by loaded `libavcodec`.
        Some(
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned(),
        )
    }

    /// Resolves a sample format integer by name via `av_get_sample_fmt`.
    pub(crate) fn sample_fmt_by_name(&self, name: &str) -> Option<c_int> {
        let f = self.syms.av_get_sample_fmt?;
        let c_name = CString::new(name).ok()?;
        // SAFETY: `c_name` is a valid NUL-terminated C string.
        let fmt = unsafe { f(c_name.as_ptr()) };
        (fmt >= 0).then_some(fmt)
    }

    /// Formats an FFmpeg negative error code via `av_strerror`.
    pub(crate) fn format_av_error(&self, code: c_int) -> String {
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is a writable 256-byte buffer owned by this stack frame.
        let rc =
            unsafe { (self.syms.av_strerror)(code, buf.as_mut_ptr() as *mut c_char, buf.len()) };
        if rc == 0 {
            let nul = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            String::from_utf8_lossy(&buf[..nul]).into_owned()
        } else {
            format!("FFmpeg error {code}")
        }
    }

    /// Looks up a pixel format integer by name via `av_get_pix_fmt`.
    pub(crate) fn pix_fmt_by_name(&self, name: &str) -> c_int {
        let Ok(c_name) = CString::new(name) else {
            return -1;
        };
        // SAFETY: `c_name` is a valid NUL-terminated string.
        unsafe { (self.syms.av_get_pix_fmt)(c_name.as_ptr()) }
    }

    /// Resolves a pixel format integer to its canonical FFmpeg name.
    pub(crate) fn pix_fmt_name(&self, pix_fmt: c_int) -> String {
        // SAFETY: `av_get_pix_fmt_name` returns NULL or a static C string.
        let ptr = unsafe { (self.syms.av_get_pix_fmt_name)(pix_fmt) };
        if ptr.is_null() {
            "unknown".to_owned()
        } else {
            // SAFETY: non-NULL static C string owned by loaded `avutil`.
            unsafe { CStr::from_ptr(ptr) }
                .to_string_lossy()
                .into_owned()
        }
    }

    /// Reads `(width, height, nb_samples, format, pts, data, linesize, extended_data)`
    /// from `frame` using the exact prefix layout matching the loaded `avutil`
    /// major version.
    ///
    /// # Safety
    /// `frame` must be a valid, non-NULL `AVFrame*` allocated by `av_frame_alloc`.
    pub(crate) unsafe fn inspect_frame(&self, frame: *const AvFrame) -> InspectedFrame {
        if self.report.avutil.major <= 59 {
            // SAFETY: `avutil` major 59 layout verified against FFmpeg 7.1 `frame.h`.
            let f = unsafe { &*(frame as *const AvFramePrefixV59) };
            InspectedFrame {
                data: f.data,
                linesize: f.linesize,
                extended_data: f.extended_data,
                width: f.width,
                height: f.height,
                nb_samples: f.nb_samples,
                format: f.format,
                pts: f.pts,
            }
        } else {
            // SAFETY: `avutil` major 60/61 layout verified against FFmpeg 8.0/master `frame.h`.
            let f = unsafe { &*(frame as *const AvFramePrefixV60Plus) };
            InspectedFrame {
                data: f.data,
                linesize: f.linesize,
                extended_data: f.extended_data,
                width: f.width,
                height: f.height,
                nb_samples: f.nb_samples,
                format: f.format,
                pts: f.pts,
            }
        }
    }

    /// Extracts the per-frame HDR10+ (SMPTE ST 2094-40) scene peak luminance
    /// in nits from `frame`'s `AV_FRAME_DATA_DYNAMIC_HDR_PLUS` side data, if
    /// present.
    ///
    /// # Safety
    /// `frame` must be a valid, non-NULL decoded `AVFrame*` whose side data
    /// has not yet been unreferenced.
    pub(crate) unsafe fn extract_frame_hdr10_plus_peak_nits(
        &self,
        frame: *const AvFrame,
    ) -> Option<f32> {
        let sd_type = self.hdr10_plus_side_data_type?;
        let get_sd = self.syms.av_frame_get_side_data?;
        if frame.is_null() {
            return None;
        }
        // SAFETY: `frame` is a live `AVFrame*`; `sd_type` was resolved from
        // `av_frame_side_data_name` on the same loaded `libavutil`.
        let sd_ptr = unsafe { get_sd(frame, sd_type) };
        if sd_ptr.is_null() {
            return None;
        }
        // SAFETY: `sd_ptr` is non-NULL and follows the ABI-stable `AVFrameSideData` prefix.
        let sd = unsafe { &*sd_ptr };
        if sd.data.is_null() || sd.size < std::mem::size_of::<AvDynamicHdrPlusPrefix>() {
            return None;
        }
        // SAFETY: `sd.data` is valid for at least `size_of::<AvDynamicHdrPlusPrefix>()` bytes.
        let hdr_plus =
            unsafe { std::ptr::read_unaligned(sd.data as *const AvDynamicHdrPlusPrefix) };
        if hdr_plus.num_windows == 0 || hdr_plus.num_windows > 3 {
            return None;
        }

        let rational_to_nits = |r: AvRational| -> Option<f32> {
            if r.den <= 0 || r.num <= 0 {
                return None;
            }
            let nits = (f64::from(r.num) / f64::from(r.den)) * 10_000.0;
            if nits.is_finite() && (100.0..=10_000.0).contains(&nits) {
                Some(nits as f32)
            } else {
                None
            }
        };

        let w0 = &hdr_plus.window0;
        let maxscl_peak = w0
            .maxscl
            .iter()
            .filter_map(|&r| rational_to_nits(r))
            .reduce(f32::max);
        if maxscl_peak.is_some() {
            return maxscl_peak;
        }

        let pct_count = usize::from(w0.num_distribution_maxrgb_percentiles).min(15);
        w0.distribution_maxrgb[..pct_count]
            .iter()
            .filter_map(|entry| rational_to_nits(entry.percentile))
            .reduce(f32::max)
    }
}

/// Safe Rust snapshot of the fields read from a decoded `AVFrame`.
pub(crate) struct InspectedFrame {
    pub data: [*mut u8; AV_NUM_DATA_POINTERS],
    pub linesize: [c_int; AV_NUM_DATA_POINTERS],
    pub extended_data: *mut *mut u8,
    pub width: c_int,
    pub height: c_int,
    pub nb_samples: c_int,
    pub format: c_int,
    pub pts: i64,
}
