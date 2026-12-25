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

pub const AV_NUM_DATA_POINTERS: usize = 8;
pub const AVMEDIA_TYPE_VIDEO: c_int = 0;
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

    // libavcodec
    pub avcodec_alloc_context3: unsafe extern "C" fn(*const AvCodec) -> *mut AvCodecContext,
    pub avcodec_free_context: unsafe extern "C" fn(*mut *mut AvCodecContext),
    pub avcodec_parameters_to_context:
        unsafe extern "C" fn(*mut AvCodecContext, *const AvCodecParameters) -> c_int,
    pub avcodec_open2:
        unsafe extern "C" fn(*mut AvCodecContext, *const AvCodec, *mut *mut AvDictionary) -> c_int,
    pub avcodec_send_packet: unsafe extern "C" fn(*mut AvCodecContext, *const AvPacket) -> c_int,
    pub avcodec_receive_frame: unsafe extern "C" fn(*mut AvCodecContext, *mut AvFrame) -> c_int,
    pub avcodec_flush_buffers: unsafe extern "C" fn(*mut AvCodecContext),
    pub av_packet_alloc: unsafe extern "C" fn() -> *mut AvPacket,
    pub av_packet_free: unsafe extern "C" fn(*mut *mut AvPacket),
    pub av_packet_unref: unsafe extern "C" fn(*mut AvPacket),
    pub av_packet_side_data_get: Option<
        unsafe extern "C" fn(*const AvPacketSideData, c_int, c_int) -> *const AvPacketSideData,
    >,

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
                avcodec_parameters_to_context: get_required(
                    &avcodec_lib,
                    avcodec_path,
                    b"avcodec_parameters_to_context\0",
                )?,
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
                av_packet_side_data_get: get_optional(&avcodec_lib, b"av_packet_side_data_get\0"),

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
            }
        };

        if let Some(set_level) = syms.av_log_set_level {
            // SAFETY: idempotent C call setting FFmpeg's log verbosity to quiet
            // so benign seek/probe warnings never flood stderr.
            unsafe { set_level(AV_LOG_QUIET) };
        }

        Ok(Self {
            syms,
            report,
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

    /// Reads `(width, height, format, pts, data, linesize)` from `frame` using
    /// the exact prefix layout matching the loaded `avutil` major version.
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
                width: f.width,
                height: f.height,
                format: f.format,
                pts: f.pts,
            }
        } else {
            // SAFETY: `avutil` major 60/61 layout verified against FFmpeg 8.0/master `frame.h`.
            let f = unsafe { &*(frame as *const AvFramePrefixV60Plus) };
            InspectedFrame {
                data: f.data,
                linesize: f.linesize,
                width: f.width,
                height: f.height,
                format: f.format,
                pts: f.pts,
            }
        }
    }
}

/// Safe Rust snapshot of the fields read from a decoded `AVFrame`.
pub(crate) struct InspectedFrame {
    pub data: [*mut u8; AV_NUM_DATA_POINTERS],
    pub linesize: [c_int; AV_NUM_DATA_POINTERS],
    pub width: c_int,
    pub height: c_int,
    pub format: c_int,
    pub pts: i64,
}
