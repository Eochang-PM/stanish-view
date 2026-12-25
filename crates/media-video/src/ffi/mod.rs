//! FFmpeg LGPL shared-library runtime loader (`libloading`) and direct FFI
//! video decoder backend.
//!
//! This is the only module in `media-video` permitted `unsafe` code
//! (AGENTS.md invariant 6). License compliance is enforced at runtime: only
//! LGPL-compatible shared libraries with verified ABI major versions are
//! accepted for direct FFI; missing libraries, GPL builds, or ABI mismatches
//! return `MediaError::External` so callers automatically fall back to
//! `FfmpegProcessBackend`.

mod decoder;
mod sys;

pub use decoder::{FfiFrameOutcome, FfmpegFfiBackend, FfmpegFfiDecoder};
pub use sys::{
    is_supported_abi, FfmpegFfiApi, SUPPORTED_AVCODEC_MAJORS, SUPPORTED_AVFORMAT_MAJORS,
    SUPPORTED_AVUTIL_MAJORS, SUPPORTED_SWSCALE_MAJORS,
};

use std::ffi::CStr;
use std::os::raw::c_char;
use std::path::{Path, PathBuf};

use viewer_core::error::{MediaError, Result};

/// One FFmpeg library version, unpacked from the packed `u32` returned
/// by `*_version()` functions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FfmpegLibraryVersion {
    pub major: u32,
    pub minor: u32,
    pub micro: u32,
}

impl FfmpegLibraryVersion {
    /// Unpacks FFmpeg's standard version packing: major in bits 16..24,
    /// minor in bits 8..16, micro in bits 0..8.
    pub fn from_packed(raw: u32) -> Self {
        Self {
            major: (raw >> 16) & 0xFF,
            minor: (raw >> 8) & 0xFF,
            micro: raw & 0xFF,
        }
    }
}

/// Result of probing a directory for FFmpeg shared libraries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegDllReport {
    pub directory: PathBuf,
    pub avutil: FfmpegLibraryVersion,
    pub avcodec: Option<FfmpegLibraryVersion>,
    pub avformat: Option<FfmpegLibraryVersion>,
    pub swscale: Option<FfmpegLibraryVersion>,
    pub swresample: Option<FfmpegLibraryVersion>,
    pub version_info: String,
    pub license: String,
}

impl FfmpegDllReport {
    /// True when the license string mentions LGPL (case-insensitively)
    /// and does not also carry a *standalone* `GPL version` notice.
    /// The `gpl` inside `lgpl` itself must not count as a standalone
    /// GPL notice, so a `gpl version` occurrence immediately preceded
    /// by `l` (i.e. part of `lgpl version`) is ignored.
    pub fn is_lgpl_compatible(&self) -> bool {
        let lower = self.license.to_ascii_lowercase();
        if !lower.contains("lgpl") {
            return false;
        }
        !contains_standalone_gpl_version(&lower)
    }
}

/// Detects a `gpl version` / `gpl-version` occurrence that is not part
/// of `lgpl version` / `lgpl-version`. Input must be lower-cased.
fn contains_standalone_gpl_version(lower: &str) -> bool {
    for needle in ["gpl version", "gpl-version"] {
        let mut start = 0;
        while let Some(offset) = lower[start..].find(needle) {
            let index = start + offset;
            let preceded_by_l = index > 0 && lower.as_bytes()[index - 1] == b'l';
            if !preceded_by_l {
                return true;
            }
            start = index + needle.len();
        }
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LibraryKind {
    Avutil,
    Avcodec,
    Avformat,
    Swscale,
    Swresample,
}

/// Classifies a file name as one of the FFmpeg libraries, covering the
/// Windows `.dll`, Linux `.so*`, and macOS `.dylib` naming schemes.
/// Matching is case-insensitive on the name.
pub(crate) fn classify_library_name(file_name: &str) -> Option<LibraryKind> {
    let name = file_name.to_ascii_lowercase();
    let dll = |prefix: &str| name.starts_with(prefix) && name.ends_with(".dll");
    let so = |prefix: &str| {
        name == prefix
            || name.starts_with(&format!("{prefix}."))
            || name.starts_with(&format!("{prefix}_"))
    };
    let dylib = |prefix: &str| name.starts_with(prefix) && name.ends_with(".dylib");
    if dll("avutil-") || so("libavutil.so") || dylib("libavutil") {
        Some(LibraryKind::Avutil)
    } else if dll("avcodec-") || so("libavcodec.so") || dylib("libavcodec") {
        Some(LibraryKind::Avcodec)
    } else if dll("avformat-") || so("libavformat.so") || dylib("libavformat") {
        Some(LibraryKind::Avformat)
    } else if dll("swscale-") || so("libswscale.so") || dylib("libswscale") {
        Some(LibraryKind::Swscale)
    } else if dll("swresample-") || so("libswresample.so") || dylib("libswresample") {
        Some(LibraryKind::Swresample)
    } else {
        None
    }
}

pub(crate) fn external(message: impl Into<String>) -> MediaError {
    MediaError::External(message.into())
}

/// Loads one library and returns its `*_version()` value. The
/// `Library` is dropped before this function returns, so no symbol or
/// handle outlives the call.
fn load_version(path: &Path, symbol: &'static [u8]) -> Result<u32> {
    let library = sys::load_shared_library(path)?;
    // SAFETY: `symbol` is a NUL-terminated FFmpeg ABI-stable version
    // function name (`avutil_version` etc.) with the exact signature
    // `unsafe extern "C" fn() -> u32`; the `Library` is alive for the
    // whole call.
    let version_fn: libloading::Symbol<unsafe extern "C" fn() -> u32> = unsafe {
        library
            .get(symbol)
            .map_err(|error| external(format!("missing symbol in {}: {error}", path.display())))?
    };
    // SAFETY: `version_fn` was just resolved from a live `Library` with
    // the documented signature and takes no arguments.
    let raw = unsafe { version_fn() };
    Ok(raw)
}

/// Loads `avutil` and reads its version, version-info string, and
/// license string. The `Library` is dropped before returning.
fn load_avutil(path: &Path) -> Result<(FfmpegLibraryVersion, String, String)> {
    let library = sys::load_shared_library(path)?;

    // SAFETY: `avutil_version` is an ABI-stable FFmpeg entry point with
    // signature `unsafe extern "C" fn() -> u32`; the `Library` is alive
    // for the whole call.
    let version_fn: libloading::Symbol<unsafe extern "C" fn() -> u32> = unsafe {
        library.get(b"avutil_version\0").map_err(|error| {
            external(format!(
                "missing avutil_version in {}: {error}",
                path.display()
            ))
        })?
    };
    // SAFETY: `version_fn` was just resolved from a live `Library` with
    // the documented signature and takes no arguments.
    let version = FfmpegLibraryVersion::from_packed(unsafe { version_fn() });

    // SAFETY: `av_version_info` is an ABI-stable FFmpeg entry point with
    // signature `unsafe extern "C" fn() -> *const c_char`; the `Library`
    // is alive for the whole call.
    let info_fn: libloading::Symbol<unsafe extern "C" fn() -> *const c_char> = unsafe {
        library.get(b"av_version_info\0").map_err(|error| {
            external(format!(
                "missing av_version_info in {}: {error}",
                path.display()
            ))
        })?
    };
    // SAFETY: `info_fn` was just resolved from a live `Library` with the
    // documented signature; the returned pointer is NULL-checked
    // before any dereference.
    let version_info = c_string_from(unsafe { info_fn() }, "av_version_info")?;

    // SAFETY: `avutil_license` is an ABI-stable FFmpeg entry point with
    // signature `unsafe extern "C" fn() -> *const c_char`; the
    // `Library` is alive for the whole call.
    let license_fn: libloading::Symbol<unsafe extern "C" fn() -> *const c_char> = unsafe {
        library.get(b"avutil_license\0").map_err(|error| {
            external(format!(
                "missing avutil_license in {}: {error}",
                path.display()
            ))
        })?
    };
    // SAFETY: `license_fn` was just resolved from a live `Library` with
    // the documented signature; the returned pointer is NULL-checked
    // before any dereference.
    let license = c_string_from(unsafe { license_fn() }, "avutil_license")?;

    Ok((version, version_info, license))
}

/// Converts a C string pointer to an owned `String`, rejecting NULL.
/// The caller must have obtained the pointer from a live library.
fn c_string_from(ptr: *const c_char, symbol: &str) -> Result<String> {
    if ptr.is_null() {
        return Err(external(format!("{symbol} returned a NULL pointer")));
    }
    // SAFETY: the caller NULL-checked `ptr` and obtained it from a
    // live FFmpeg library; FFmpeg documents these accessors as
    // returning NUL-terminated C strings that remain valid while the
    // library is loaded, and the caller copies the bytes before the
    // library is dropped.
    let c_str = unsafe { CStr::from_ptr(ptr) };
    Ok(c_str.to_string_lossy().into_owned())
}

/// Probes `dir` for FFmpeg shared libraries and reports their versions
/// and license. `avutil` is required; the others are optional. Missing
/// directories, empty directories, and unloadable files yield
/// `MediaError::External` rather than a panic.
pub fn probe_ffmpeg_dlls(dir: &Path) -> Result<FfmpegDllReport> {
    if !dir.is_dir() {
        return Err(external(format!(
            "FFmpeg DLL directory is not a directory: {}",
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
    let (avutil, version_info, license) = load_avutil(avutil_path)?;

    let optional =
        |kind: LibraryKind, symbol: &'static [u8]| -> Result<Option<FfmpegLibraryVersion>> {
            match pick(kind) {
                Some(path) => Ok(Some(FfmpegLibraryVersion::from_packed(load_version(
                    path, symbol,
                )?))),
                None => Ok(None),
            }
        };
    let avcodec = optional(LibraryKind::Avcodec, b"avcodec_version\0")?;
    let avformat = optional(LibraryKind::Avformat, b"avformat_version\0")?;
    let swscale = optional(LibraryKind::Swscale, b"swscale_version\0")?;
    let swresample = optional(LibraryKind::Swresample, b"swresample_version\0")?;

    Ok(FfmpegDllReport {
        directory: dir.to_path_buf(),
        avutil,
        avcodec,
        avformat,
        swscale,
        swresample,
        version_info,
        license,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_ID: AtomicU32 = AtomicU32::new(0);

    fn unique_temp_dir(label: &str) -> PathBuf {
        let id = NEXT_ID.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "media-video-ffi-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn report(license: &str) -> FfmpegDllReport {
        FfmpegDllReport {
            directory: PathBuf::from("unused"),
            avutil: FfmpegLibraryVersion::from_packed(0),
            avcodec: None,
            avformat: None,
            swscale: None,
            swresample: None,
            version_info: String::new(),
            license: license.to_string(),
        }
    }

    fn assert_external(result: Result<FfmpegDllReport>) {
        match result {
            Err(MediaError::External(_)) => {}
            other => panic!("expected MediaError::External, got {other:?}"),
        }
    }

    #[test]
    fn from_packed_unpacks_ffmpeg_version_bits() {
        let version = FfmpegLibraryVersion::from_packed((59u32 << 16) | (18u32 << 8) | 3);
        assert_eq!(
            version,
            FfmpegLibraryVersion {
                major: 59,
                minor: 18,
                micro: 3
            }
        );
    }

    #[test]
    fn from_packed_masks_bits_beyond_each_byte() {
        let version = FfmpegLibraryVersion::from_packed((0x1FFu32 << 16) | (0x1ABu32 << 8) | 0x1CD);
        assert_eq!(
            version,
            FfmpegLibraryVersion {
                major: 0xFF,
                minor: 0xAB,
                micro: 0xCD
            }
        );
        assert_eq!(
            FfmpegLibraryVersion::from_packed(0),
            FfmpegLibraryVersion {
                major: 0,
                minor: 0,
                micro: 0
            }
        );
    }

    #[test]
    fn lgpl_version_notice_is_compatible() {
        assert!(report("LGPL version 2.1 or greater").is_lgpl_compatible());
        assert!(report("LGPLv2.1+").is_lgpl_compatible());
    }

    #[test]
    fn lgpl_detection_is_case_insensitive() {
        assert!(report("lgpl version 2.1").is_lgpl_compatible());
        assert!(report("LgPl").is_lgpl_compatible());
    }

    #[test]
    fn gpl_only_license_is_not_compatible() {
        assert!(!report("GPL version 2 or greater").is_lgpl_compatible());
        assert!(!report("GPLv3").is_lgpl_compatible());
    }

    #[test]
    fn empty_license_is_not_compatible() {
        assert!(!report("").is_lgpl_compatible());
    }

    #[test]
    fn mixed_lgpl_and_standalone_gpl_is_not_compatible() {
        assert!(!report("LGPL version 2.1+ and GPL version 3").is_lgpl_compatible());
        assert!(!report("lgpl; also GPL version 2").is_lgpl_compatible());
    }

    #[test]
    fn lgpl_version_itself_is_not_misdetected_as_standalone_gpl() {
        // The `gpl` inside `lgpl version` must not trip the GPL check.
        assert!(report("LGPL version 2.1").is_lgpl_compatible());
        assert!(report("LGPL-version 2.1").is_lgpl_compatible());
    }

    #[test]
    fn probe_missing_directory_returns_external() {
        let dir = std::env::temp_dir().join(format!(
            "media-video-ffi-missing-{}-{}",
            std::process::id(),
            NEXT_ID.fetch_add(1, Ordering::SeqCst)
        ));
        assert!(!dir.exists());
        assert_external(probe_ffmpeg_dlls(&dir));
    }

    #[test]
    fn probe_empty_directory_returns_external() {
        let dir = unique_temp_dir("empty");
        assert_external(probe_ffmpeg_dlls(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn probe_invalid_avutil_file_returns_external_without_panic() {
        let dir = unique_temp_dir("invalid");
        fs::write(dir.join("avutil-999.dll"), b"not a shared library").unwrap();
        assert_external(probe_ffmpeg_dlls(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn probe_regular_file_as_directory_returns_external() {
        let dir = unique_temp_dir("file-as-dir");
        let file = dir.join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        assert_external(probe_ffmpeg_dlls(&file));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn probe_without_avutil_returns_external() {
        let dir = unique_temp_dir("no-avutil");
        fs::write(dir.join("avcodec-999.dll"), b"not a shared library").unwrap();
        assert_external(probe_ffmpeg_dlls(&dir));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn classify_library_name_detects_all_platforms_including_swresample() {
        assert_eq!(
            classify_library_name("avutil-60.dll"),
            Some(LibraryKind::Avutil)
        );
        assert_eq!(
            classify_library_name("avcodec-62.dll"),
            Some(LibraryKind::Avcodec)
        );
        assert_eq!(
            classify_library_name("avformat-62.dll"),
            Some(LibraryKind::Avformat)
        );
        assert_eq!(
            classify_library_name("swscale-9.dll"),
            Some(LibraryKind::Swscale)
        );
        assert_eq!(
            classify_library_name("swresample-6.dll"),
            Some(LibraryKind::Swresample)
        );
        assert_eq!(
            classify_library_name("libswresample.5.dylib"),
            Some(LibraryKind::Swresample)
        );
        assert_eq!(
            classify_library_name("libswresample.so.5"),
            Some(LibraryKind::Swresample)
        );
        assert_eq!(classify_library_name("random.dll"), None);
    }

    #[test]
    fn abi_gate_accepts_verified_lgpl_versions_and_rejects_gpl_or_mismatch() {
        let ver = |major| FfmpegLibraryVersion {
            major,
            minor: 0,
            micro: 100,
        };
        let mut ok = FfmpegDllReport {
            directory: PathBuf::from("unused"),
            avutil: ver(60),
            avcodec: Some(ver(62)),
            avformat: Some(ver(62)),
            swscale: Some(ver(9)),
            swresample: Some(ver(6)),
            version_info: "8.0".into(),
            license: "LGPL version 2.1 or later".into(),
        };
        assert!(is_supported_abi(&ok).is_ok());

        // FFmpeg 7.x and master majors are also accepted.
        ok.avutil = ver(59);
        ok.avcodec = Some(ver(61));
        ok.avformat = Some(ver(61));
        ok.swscale = Some(ver(8));
        assert!(is_supported_abi(&ok).is_ok());

        ok.avutil = ver(61);
        ok.avcodec = Some(ver(63));
        ok.avformat = Some(ver(63));
        ok.swscale = Some(ver(10));
        assert!(is_supported_abi(&ok).is_ok());

        // GPL license is strictly rejected.
        let mut gpl = ok.clone();
        gpl.license = "GPL version 3 or later".into();
        assert!(is_supported_abi(&gpl).is_err());

        // Unsupported ABI major triggers safe fallback error.
        let mut old = ok.clone();
        old.avcodec = Some(ver(58));
        assert!(is_supported_abi(&old).is_err());

        // Missing required library triggers safe fallback error.
        let mut missing = ok;
        missing.swscale = None;
        assert!(is_supported_abi(&missing).is_err());
    }

    #[test]
    fn ffi_api_load_from_missing_dir_fails_cleanly_for_fallback() {
        let dir = unique_temp_dir("ffi-empty");
        assert!(FfmpegFfiApi::load_from_dir(&dir).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn timestamp_integer_conversions_are_exact() {
        let tb = sys::AvRational {
            num: 1,
            den: 90_000,
        };
        assert_eq!(decoder::ts_to_ns(90_000, tb), Some(1_000_000_000));
        assert_eq!(decoder::ts_to_ns(3_750, tb), Some(41_666_666));
        assert_eq!(decoder::ts_to_ns(sys::AV_NOPTS_VALUE, tb), None);
        assert_eq!(decoder::ns_to_ts(1_000_000_000, tb), Some(90_000));
        assert_eq!(decoder::ns_to_ts(500_000_000, tb), Some(45_000));
    }

    #[test]
    fn direct_nv12_and_yuv420p_packers_handle_padded_strides() {
        // 4x2 NV12 with stride 6 (2 bytes padding per row).
        let mut y_plane = vec![
            10, 11, 12, 13, 99, 99, // row 0 + padding
            20, 21, 22, 23, 88, 88, // row 1 + padding
        ];
        let mut uv_plane = vec![100, 150, 110, 160, 77, 77];
        let inspected = sys::InspectedFrame {
            data: [
                y_plane.as_mut_ptr(),
                uv_plane.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ],
            linesize: [6, 6, 0, 0, 0, 0, 0, 0],
            width: 4,
            height: 2,
            format: 0,
            pts: 0,
        };
        let mut out = Vec::new();
        decoder::pack_nv12_direct(&inspected, 4, 2, &mut out).unwrap();
        assert_eq!(
            out,
            vec![10, 11, 12, 13, 20, 21, 22, 23, 100, 150, 110, 160]
        );

        // 4x2 YUV420P with padded U/V strides -> interleaved NV12.
        let mut u_plane = vec![100, 110, 55];
        let mut v_plane = vec![150, 160, 66];
        let inspected_420 = sys::InspectedFrame {
            data: [
                y_plane.as_mut_ptr(),
                u_plane.as_mut_ptr(),
                v_plane.as_mut_ptr(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ],
            linesize: [6, 3, 3, 0, 0, 0, 0, 0],
            width: 4,
            height: 2,
            format: 0,
            pts: 0,
        };
        decoder::pack_yuv420p_to_nv12_direct(&inspected_420, 4, 2, &mut out).unwrap();
        assert_eq!(
            out,
            vec![10, 11, 12, 13, 20, 21, 22, 23, 100, 150, 110, 160]
        );
    }

    /// Live end-to-end smoke test against real BtbN LGPL shared libraries.
    /// Run manually with:
    /// `SMV_TEST_FFMPEG_DLL_DIR=<dir> SMV_TEST_VIDEO=<mp4> cargo test -p media-video ffi::tests::live_lgpl_ffi_decode_seek_thumbnail_and_dual_instance -- --ignored --nocapture`
    #[test]
    #[ignore = "requires real LGPL FFmpeg DLLs via SMV_TEST_FFMPEG_DLL_DIR and SMV_TEST_VIDEO"]
    fn live_lgpl_ffi_decode_seek_thumbnail_and_dual_instance() {
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        use viewer_core::config::HardwareProfilePref;
        use viewer_core::media::{SessionId, VideoFrameFormat};

        let dll_dir = PathBuf::from(
            std::env::var("SMV_TEST_FFMPEG_DLL_DIR").expect("SMV_TEST_FFMPEG_DLL_DIR must be set"),
        );
        let video_path =
            PathBuf::from(std::env::var("SMV_TEST_VIDEO").expect("SMV_TEST_VIDEO must be set"));

        let api = Arc::new(FfmpegFfiApi::load_from_dir(&dll_dir).expect("FFI load_from_dir"));
        assert!(api.report().is_lgpl_compatible());

        let (info, _color) = api
            .probe_stream_fast_with_color(&video_path)
            .expect("FFI probe");
        assert!(info.width > 0 && info.height > 0);
        assert!(info.total_frames.unwrap_or(0) >= 10);

        // 1) Direct decoder: NV12 decode, accurate seek, keyframe seek, thumbnail.
        let mut dec_nv12 =
            FfmpegFfiDecoder::open(Arc::clone(&api), &video_path, VideoFrameFormat::Nv12, 2)
                .expect("open NV12 decoder");
        let mut buf = Vec::new();
        let first = dec_nv12
            .decode_next_frame_into(&mut buf)
            .expect("decode frame 0");
        assert!(matches!(first, FfiFrameOutcome::Frame { .. }));
        assert_eq!(
            buf.len(),
            (info.width as usize) * (info.height as usize) * 3 / 2
        );

        dec_nv12
            .seek_to_frame(12, true, None)
            .expect("accurate seek to frame 12");
        let after_seek = dec_nv12
            .decode_next_frame_into(&mut buf)
            .expect("decode frame 12");
        assert!(matches!(after_seek, FfiFrameOutcome::Frame { .. }));

        let mut thumb = Vec::new();
        let got_thumb = dec_nv12
            .extract_thumbnail_rgba_into(10, 160, 90, &mut thumb, None)
            .expect("thumbnail extract");
        assert!(got_thumb);
        assert_eq!(thumb.len(), 160 * 90 * 4);

        // 2) StreamingVideoSession over direct FFI: request frame 0, step, seek, finish scrub.
        let session = crate::stream::StreamingVideoSession::open_with_ffi(
            Arc::clone(&api),
            None,
            video_path.clone(),
            VideoFrameFormat::Nv12,
            HardwareProfilePref::Auto,
            SessionId::new(7),
            Arc::new(|| {}),
        )
        .expect("open FFI streaming session");
        assert!(session.is_ffi_backed());
        assert_eq!(session.backend_id(), "ffmpeg-ffi");
        assert_eq!(session.output_format(), VideoFrameFormat::Nv12);

        let deadline = Instant::now() + Duration::from_secs(5);
        let frame0 = loop {
            if let Some(f) = session.request_frame(0) {
                if f.frame_index == 0 {
                    break f;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for FFI frame 0"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(frame0.session_id, SessionId::new(7));
        assert_eq!(frame0.format, VideoFrameFormat::Nv12);

        // Seek forward to frame 20 and wait for exact hit.
        let deadline = Instant::now() + Duration::from_secs(5);
        let frame20 = loop {
            if let Some(f) = session.request_frame(20) {
                if f.frame_index == 20 {
                    break f;
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for FFI frame 20"
            );
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(frame20.frame_index, 20);
        drop(session);

        // 3) Concurrent dual-instance test (Stage 3 AB comparison readiness).
        let api_a = Arc::clone(&api);
        let api_b = Arc::clone(&api);
        let path_a = video_path.clone();
        let path_b = video_path;
        let t_a = std::thread::spawn(move || {
            let mut dec =
                FfmpegFfiDecoder::open(api_a, &path_a, VideoFrameFormat::Nv12, 2).unwrap();
            let mut b = Vec::new();
            for _ in 0..12 {
                assert!(matches!(
                    dec.decode_next_frame_into(&mut b).unwrap(),
                    FfiFrameOutcome::Frame { .. }
                ));
            }
        });
        let t_b = std::thread::spawn(move || {
            let mut dec =
                FfmpegFfiDecoder::open(api_b, &path_b, VideoFrameFormat::Rgba8, 2).unwrap();
            let mut b = Vec::new();
            for _ in 0..12 {
                assert!(matches!(
                    dec.decode_next_frame_into(&mut b).unwrap(),
                    FfiFrameOutcome::Frame { .. }
                ));
            }
        });
        t_a.join().expect("decoder A thread");
        t_b.join().expect("decoder B thread");
    }
}
