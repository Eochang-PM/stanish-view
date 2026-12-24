//! FFmpeg shared-library probing via `libloading`.
//!
//! This is the only module in `media-video` permitted `unsafe` code
//! (AGENTS.md invariant 6). Only ABI-stable, layout-independent entry
//! points are called (`avutil_version`, `av_version_info`, `av_license`,
//! `avcodec_version`, `avformat_version`, `swscale_version`), so no
//! FFmpeg struct layout is ever assumed. Every `unsafe` block is
//! preceded by a `// SAFETY:` comment, NULL pointers returned by the
//! C API are checked before use, and every failure (missing directory,
//! missing `avutil`, unloadable file, missing symbol, NULL string)
//! becomes `MediaError::External` instead of a panic.

use std::ffi::CStr;
use std::os::raw::c_char;
use std::path::{Path, PathBuf};

use libloading::Library;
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
enum LibraryKind {
    Avutil,
    Avcodec,
    Avformat,
    Swscale,
}

/// Classifies a file name as one of the FFmpeg libraries, covering the
/// Windows `.dll`, Linux `.so*`, and macOS `.dylib` naming schemes.
/// Matching is case-insensitive on the name.
fn classify_library_name(file_name: &str) -> Option<LibraryKind> {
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
    } else {
        None
    }
}

fn external(message: impl Into<String>) -> MediaError {
    MediaError::External(message.into())
}

/// Loads one library and returns its `*_version()` value. The
/// `Library` is dropped before this function returns, so no symbol or
/// handle outlives the call.
fn load_version(path: &Path, symbol: &'static [u8]) -> Result<u32> {
    // SAFETY: `path` was found by `read_dir` in the probed directory and
    // is passed as an explicit path; loading it only runs the library's
    // own initializers, which is the intended probe behaviour. The
    // returned `Library` is dropped before this function returns.
    let library = unsafe { Library::new(path) }
        .map_err(|error| external(format!("failed to load {}: {error}", path.display())))?;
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
    // SAFETY: `path` was found by `read_dir` in the probed directory and
    // is passed as an explicit path; loading it only runs the library's
    // own initializers, which is the intended probe behaviour. The
    // returned `Library` is dropped before this function returns.
    let library = unsafe { Library::new(path) }
        .map_err(|error| external(format!("failed to load {}: {error}", path.display())))?;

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

    // SAFETY: `av_license` is an ABI-stable FFmpeg entry point with
    // signature `unsafe extern "C" fn() -> *const c_char`; the
    // `Library` is alive for the whole call.
    let license_fn: libloading::Symbol<unsafe extern "C" fn() -> *const c_char> = unsafe {
        library.get(b"av_license\0").map_err(|error| {
            external(format!("missing av_license in {}: {error}", path.display()))
        })?
    };
    // SAFETY: `license_fn` was just resolved from a live `Library` with
    // the documented signature; the returned pointer is NULL-checked
    // before any dereference.
    let license = c_string_from(unsafe { license_fn() }, "av_license")?;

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

    Ok(FfmpegDllReport {
        directory: dir.to_path_buf(),
        avutil,
        avcodec,
        avformat,
        swscale,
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
}
