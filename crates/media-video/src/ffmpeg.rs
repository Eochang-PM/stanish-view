#![forbid(unsafe_code)]
//! FFmpeg process backend: toolchain resolution, pure `ffprobe`
//! parsers, GOP indexing, and integer-frame-range decoding through the
//! `ffmpeg` CLI. No `unsafe` code lives here; all FFmpeg interaction is
//! via child processes, so no struct layout is ever assumed.
//!
//! Indexing policy: the first access for a path runs `ffprobe` twice
//! — once for lightweight stream JSON and once for a compact packet
//! CSV scan — and caches the resulting [`IndexedVideoStream`] in
//! memory; later accesses reuse the cache.
//! All frame addressing is by integer `frame_index` against the
//! PTS-sorted table — never by floating-point second seeks.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard};

use serde_json::Value;
use viewer_core::color::{ColorMatrix, ColorRange, TransferFunc};
use viewer_core::error::{MediaError, Result};
use viewer_core::media::{DecodedVideoFrame, RationalFps, SessionId, VideoStreamInfo};

use crate::backend::{is_video_magic, GopRange, VideoDecodeBackend};
use crate::color::{HdrMetadata, VideoColorInfo, VideoRotation};

const NS_PER_SECOND: u64 = 1_000_000_000;
/// Maximum number of frames in one decode range.
const MAX_DECODE_CHUNK_FRAMES: u64 = 32;
/// Maximum number of frames in the opening decode chunk (target 0).
const OPENING_DECODE_CHUNK_FRAMES: u64 = 16;

fn external(message: impl Into<String>) -> MediaError {
    MediaError::External(message.into())
}

fn decoder(message: impl Into<String>) -> MediaError {
    MediaError::Decoder(message.into())
}

/// Upstream FFmpeg LGPL shared-build archive (BtbN `latest` release).
pub const DEFAULT_FFMPEG_LGPL_ZIP_URL: &str =
    "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-lgpl-shared.zip";

/// Directory of the FFmpeg binaries the app manages next to the config
/// file: `<config parent>/ffmpeg`, or `./ffmpeg` when the config path
/// has no parent component.
pub fn managed_ffmpeg_dir(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("ffmpeg")
}

/// On Windows, child console tools (ffprobe/ffmpeg) would otherwise flash a
/// console window; CREATE_NO_WINDOW suppresses it. No-op elsewhere.
pub(crate) fn configure_hidden_command(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    {
        let _ = cmd;
    }
}

/// Formats a nanosecond timestamp as decimal seconds for FFmpeg's
/// input `-ss` option. This is only a seek timestamp for FFmpeg;
/// logical frame addressing stays integer `frame_index` based.
fn format_ns_as_seconds(ns: u64) -> String {
    format!("{}.{:09}", ns / NS_PER_SECOND, ns % NS_PER_SECOND)
}

/// Builds the `ffmpeg` argument vector for decoding `range`.
/// Fast input seeking: `-ss` (from the indexed PTS of
/// `range.start_frame`) and `-accurate_seek` appear before `-i`, and
/// `-frames:v` caps output at exactly `range.len()` frames instead
/// of decoding from frame 0 with a `select=between` filter.
fn decode_command_args(path: &Path, range: GopRange, seek_ns: u64) -> Vec<String> {
    let args: Vec<String> = vec![
        "-hide_banner".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-noautorotate".to_string(),
        "-ss".to_string(),
        format_ns_as_seconds(seek_ns),
        "-accurate_seek".to_string(),
        "-i".to_string(),
        path.display().to_string(),
        "-map".to_string(),
        "0:v:0".to_string(),
        "-fps_mode".to_string(),
        "passthrough".to_string(),
        "-an".to_string(),
        "-sn".to_string(),
        "-dn".to_string(),
        "-frames:v".to_string(),
        range.len().to_string(),
        "-f".to_string(),
        "rawvideo".to_string(),
        "-pix_fmt".to_string(),
        "rgba".to_string(),
        "pipe:1".to_string(),
    ];
    args
}

/// Narrows the GOP `[start, end)` to the chunk containing `target`.
/// Chunk size is [`MAX_DECODE_CHUNK_FRAMES`], except the opening
/// chunk for `target == 0`, which is at most
/// [`OPENING_DECODE_CHUNK_FRAMES`]. The result always contains
/// `target` (when `start <= target < end`) and never exceeds the
/// chunk size.
fn chunked_range(start: u64, end: u64, target: u64) -> GopRange {
    let chunk_size = if target == 0 {
        OPENING_DECODE_CHUNK_FRAMES
    } else {
        MAX_DECODE_CHUNK_FRAMES
    };
    let offset = ((target - start) / chunk_size) * chunk_size;
    let chunk_start = start + offset;
    let chunk_end = chunk_start.saturating_add(chunk_size).min(end);
    GopRange {
        start_frame: chunk_start,
        end_frame_exclusive: chunk_end,
    }
}

/// Parses a non-negative decimal seconds string into nanoseconds using
/// integer arithmetic only (no floating point). Fractional digits
/// beyond nanosecond resolution are truncated. Negative values, empty
/// strings, non-digit characters, and overflow are errors.
fn parse_decimal_seconds_to_ns(text: &str) -> Result<u64> {
    let text = text.trim();
    if text.is_empty() || text.starts_with('-') || text.starts_with('+') {
        return Err(external(format!("invalid decimal seconds value: {text:?}")));
    }
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (text, ""),
    };
    if whole.is_empty() || !whole.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(external(format!("invalid decimal seconds value: {text:?}")));
    }
    if !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(external(format!("invalid decimal seconds value: {text:?}")));
    }
    let whole_seconds: u64 = whole
        .parse()
        .map_err(|_| external(format!("decimal seconds overflow: {text:?}")))?;
    let mut fraction_ns: u64 = 0;
    for (index, byte) in fraction.bytes().take(9).enumerate() {
        fraction_ns += u64::from(byte - b'0') * 10u64.pow(8 - index as u32);
    }
    whole_seconds
        .checked_mul(NS_PER_SECOND)
        .and_then(|value| value.checked_add(fraction_ns))
        .ok_or_else(|| external(format!("decimal seconds overflow: {text:?}")))
}

/// Resolved `ffmpeg` / `ffprobe` executables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegToolchain {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

impl FfmpegToolchain {
    /// Searches, in order: `explicit_dir`, the directory containing the
    /// current executable, `<exe dir>/ffmpeg`, then `PATH` — deduplicated
    /// in that order. Both tools must be found (`.exe` variants are
    /// considered). A non-directory `explicit_dir` is rejected
    /// immediately; otherwise a missing tool yields `MediaError::External`.
    pub fn resolve(explicit_dir: Option<&Path>) -> Result<Self> {
        let mut directories: Vec<PathBuf> = Vec::new();
        if let Some(dir) = explicit_dir {
            if !dir.is_dir() {
                return Err(external(format!(
                    "explicit FFmpeg directory is not a directory: {}",
                    dir.display()
                )));
            }
            directories.push(dir.to_path_buf());
        }
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                let parent = parent.to_path_buf();
                if !directories.contains(&parent) {
                    directories.push(parent.clone());
                }
                let managed = parent.join("ffmpeg");
                if !directories.contains(&managed) {
                    directories.push(managed);
                }
            }
        }
        if let Some(paths) = std::env::var_os("PATH") {
            for path in std::env::split_paths(&paths) {
                if !directories.contains(&path) {
                    directories.push(path);
                }
            }
        }
        // GUI apps launched from Finder on macOS do not inherit shell PATH entries
        // such as Homebrew (/opt/homebrew/bin, /usr/local/bin) or MacPorts.
        #[cfg(target_os = "macos")]
        {
            for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/opt/local/bin"] {
                let path = PathBuf::from(extra);
                if !directories.contains(&path) {
                    directories.push(path);
                }
            }
        }
        let ffmpeg = find_tool("ffmpeg", &directories)
            .ok_or_else(|| external("ffmpeg executable not found"))?;
        let ffprobe = find_tool("ffprobe", &directories)
            .ok_or_else(|| external("ffprobe executable not found"))?;
        Ok(Self { ffmpeg, ffprobe })
    }
}

fn find_tool(name: &str, directories: &[PathBuf]) -> Option<PathBuf> {
    for directory in directories {
        for candidate in [name, &format!("{name}.exe")] {
            let path = directory.join(candidate);
            if path.is_file() {
                return Some(path);
            }
        }
    }
    None
}

/// DLL name prefixes required from the shared FFmpeg build, matched
/// case-insensitively.
const FFMPEG_DLL_PREFIXES: [&str; 4] = ["avcodec-", "avformat-", "avutil-", "swscale-"];

/// Smallest plausible size of the downloaded FFmpeg archive (1 MiB).
#[cfg(any(windows, target_os = "macos"))]
const MIN_INSTALL_ZIP_BYTES: u64 = 1024 * 1024;

fn bin_dir_has_tools(dir: &Path) -> bool {
    dir.join("ffmpeg.exe").is_file() && dir.join("ffprobe.exe").is_file()
}

/// Runs a child tool with output captured and a hidden console, mapping a
/// non-zero exit to `MediaError::External` with its status and stderr.
#[cfg(any(windows, target_os = "macos"))]
fn run_hidden_tool(tool: &str, command: &mut Command) -> Result<()> {
    let output = command
        .output()
        .map_err(|error| external(format!("failed to run {tool}: {error}")))?;
    if !output.status.success() {
        let code = output
            .status
            .code()
            .map_or_else(|| "no exit code".to_owned(), |code| code.to_string());
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(external(format!("{tool} failed ({code}): {stderr}")));
    }
    Ok(())
}

/// Creates a unique directory under `std::env::temp_dir()` for one
/// install operation. `AlreadyExists` collisions retry with a counter.
fn unique_temp_dir(prefix: &str) -> Result<PathBuf> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    for attempt in 0..1000u32 {
        let candidate =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{attempt}", std::process::id()));
        match std::fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(external(format!(
                    "cannot create temporary directory {}: {error}",
                    candidate.display()
                )));
            }
        }
    }
    Err(external(format!(
        "cannot create a unique temporary directory for {prefix:?}"
    )))
}

/// RAII guard removing its directory when the install scope ends, on
/// both success and error paths. Drop cannot propagate, so a failed
/// cleanup is intentionally ignored; nothing observable depends on it.
struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Renders `path` as a PowerShell single-quoted string literal. Inside
/// single quotes PowerShell treats a doubled quote (`''`) as one literal
/// quote, so embedded `'` characters in a path cannot terminate the
/// literal early.
#[cfg(windows)]
fn powershell_single_quoted(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "''"))
}

/// Extracts a zip archive with `tar.exe`, falling back to
/// `powershell.exe Expand-Archive` when tar fails. Both run hidden.
fn extract_zip_archive(zip_path: &Path, extract_dir: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        std::fs::create_dir_all(extract_dir).map_err(|error| {
            external(format!(
                "cannot create extraction directory {}: {error}",
                extract_dir.display()
            ))
        })?;
        let mut tar = Command::new("tar.exe");
        configure_hidden_command(&mut tar);
        tar.arg("-xf").arg(zip_path).arg("-C").arg(extract_dir);
        match run_hidden_tool("tar.exe", &mut tar) {
            Ok(()) => Ok(()),
            Err(_) => {
                let mut powershell = Command::new("powershell.exe");
                configure_hidden_command(&mut powershell);
                powershell.args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    &format!(
                        "Expand-Archive -LiteralPath {} -DestinationPath {} -Force",
                        powershell_single_quoted(zip_path),
                        powershell_single_quoted(extract_dir)
                    ),
                ]);
                run_hidden_tool("powershell.exe (Expand-Archive)", &mut powershell)
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (zip_path, extract_dir);
        Err(external(
            "in-app archive extraction is currently supported on Windows",
        ))
    }
}

/// Stages an extracted FFmpeg archive into `dest_dir`: finds
/// `<root>/bin` or `<root>/*/bin` containing `ffmpeg.exe` and
/// `ffprobe.exe`, copies both executables plus every `*.dll` file
/// (matched case-insensitively) from that bin directory — including
/// companion DLLs such as `avdevice-`, `avfilter-`, `swresample-`, and
/// `postproc-` — then verifies that at least one DLL with each
/// [`FFMPEG_DLL_PREFIXES`] prefix was staged and resolves the toolchain
/// from `dest_dir`.
pub fn stage_ffmpeg_bin_dir(extracted_root: &Path, dest_dir: &Path) -> Result<FfmpegToolchain> {
    let mut bin_dir: Option<PathBuf> = None;
    let direct = extracted_root.join("bin");
    if bin_dir_has_tools(&direct) {
        bin_dir = Some(direct);
    } else {
        let entries = std::fs::read_dir(extracted_root).map_err(|error| {
            external(format!(
                "cannot list extracted root {}: {error}",
                extracted_root.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                external(format!(
                    "cannot read entry under {}: {error}",
                    extracted_root.display()
                ))
            })?;
            let candidate = entry.path().join("bin");
            if bin_dir_has_tools(&candidate) {
                bin_dir = Some(candidate);
                break;
            }
        }
    }
    let Some(bin_dir) = bin_dir else {
        return Err(external(format!(
            "extracted archive has no bin directory with ffmpeg.exe and ffprobe.exe: {}",
            extracted_root.display()
        )));
    };
    std::fs::create_dir_all(dest_dir).map_err(|error| {
        external(format!(
            "cannot create destination {}: {error}",
            dest_dir.display()
        ))
    })?;
    for tool in ["ffmpeg.exe", "ffprobe.exe"] {
        let source = bin_dir.join(tool);
        std::fs::copy(&source, dest_dir.join(tool)).map_err(|error| {
            external(format!(
                "cannot copy {} to {}: {error}",
                source.display(),
                dest_dir.join(tool).display()
            ))
        })?;
    }
    let entries = std::fs::read_dir(&bin_dir)
        .map_err(|error| external(format!("cannot list {}: {error}", bin_dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|error| {
            external(format!(
                "cannot read entry under {}: {error}",
                bin_dir.display()
            ))
        })?;
        let source = entry.path();
        // Stage every DLL from the official bin directory, not only the
        // mandatory prefixes: shared builds load companion DLLs
        // (avdevice/avfilter/swresample/postproc/...) at runtime.
        // Mandatory-prefix verification below still rejects incomplete sets.
        if !source
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("dll"))
        {
            continue;
        }
        let Some(file_name) = source.file_name() else {
            return Err(external(format!(
                "cannot determine file name of {}",
                source.display()
            )));
        };
        std::fs::copy(&source, dest_dir.join(file_name)).map_err(|error| {
            external(format!(
                "cannot copy {} to {}: {error}",
                source.display(),
                dest_dir.join(file_name).display()
            ))
        })?;
    }
    for tool in ["ffmpeg.exe", "ffprobe.exe"] {
        if !dest_dir.join(tool).is_file() {
            return Err(external(format!(
                "staged destination is missing {tool}: {}",
                dest_dir.display()
            )));
        }
    }
    let staged_entries = std::fs::read_dir(dest_dir)
        .map_err(|error| external(format!("cannot list {}: {error}", dest_dir.display())))?;
    let mut staged: Vec<String> = Vec::new();
    for entry in staged_entries {
        let entry = entry.map_err(|error| {
            external(format!(
                "cannot read entry under {}: {error}",
                dest_dir.display()
            ))
        })?;
        // Lossy conversion keeps non-UTF-8 file names visible to the
        // mandatory-prefix check instead of silently dropping them.
        staged.push(entry.file_name().to_string_lossy().into_owned());
    }
    let mut missing: Vec<&str> = Vec::new();
    for prefix in FFMPEG_DLL_PREFIXES {
        let present = staged.iter().any(|name| {
            let lower = name.to_ascii_lowercase();
            lower.ends_with(".dll") && lower.starts_with(prefix)
        });
        if !present {
            missing.push(prefix);
        }
    }
    if !missing.is_empty() {
        return Err(external(format!(
            "staged FFmpeg is missing DLLs with prefixes [{}] in {}",
            missing.join(", "),
            dest_dir.display()
        )));
    }
    FfmpegToolchain::resolve(Some(dest_dir))
}

/// Pure local installation helper: extracts `zip_path` into a scratch
/// directory and stages the FFmpeg bin directory into `dest_dir`. No
/// network access; usable together with [`stage_ffmpeg_bin_dir`] in
/// offline tests.
pub fn install_ffmpeg_from_zip(zip_path: &Path, dest_dir: &Path) -> Result<FfmpegToolchain> {
    let metadata = std::fs::metadata(zip_path).map_err(|error| {
        external(format!(
            "zip archive not found at {}: {error}",
            zip_path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(external(format!(
            "zip path is not a file: {}",
            zip_path.display()
        )));
    }
    let temp_root = unique_temp_dir("smv-ffmpeg-zip")?;
    let _guard = RemoveDirOnDrop(temp_root.clone());
    let extract_dir = temp_root.join("extracted");
    extract_zip_archive(zip_path, &extract_dir)?;
    stage_ffmpeg_bin_dir(&extract_dir, dest_dir)
}

/// Downloads the FFmpeg LGPL shared build (BtbN `latest` release) into
/// `dest_dir`. Windows only: `curl.exe` fetches
/// [`DEFAULT_FFMPEG_LGPL_ZIP_URL`], `tar.exe` (with a PowerShell
/// `Expand-Archive` fallback) extracts, and [`stage_ffmpeg_bin_dir`]
/// stages and verifies the result. The caller owns scheduling; nothing
/// here touches the UI.
pub fn install_ffmpeg_lgpl(dest_dir: &Path) -> Result<FfmpegToolchain> {
    #[cfg(windows)]
    {
        let temp_root = unique_temp_dir("smv-ffmpeg-install")?;
        let _guard = RemoveDirOnDrop(temp_root.clone());
        let zip_path = temp_root.join("ffmpeg.zip");
        let mut curl = Command::new("curl.exe");
        configure_hidden_command(&mut curl);
        curl.args([
            "-fSL",
            "--retry",
            "2",
            "--connect-timeout",
            "20",
            "--max-time",
            "300",
            "-o",
        ])
        .arg(&zip_path)
        .arg(DEFAULT_FFMPEG_LGPL_ZIP_URL);
        run_hidden_tool("curl.exe", &mut curl)?;
        let metadata = std::fs::metadata(&zip_path).map_err(|error| {
            external(format!(
                "downloaded zip not found at {}: {error}",
                zip_path.display()
            ))
        })?;
        if metadata.len() < MIN_INSTALL_ZIP_BYTES {
            return Err(external(format!(
                "downloaded archive is too small ({} bytes, expected >= {MIN_INSTALL_ZIP_BYTES})",
                metadata.len()
            )));
        }
        let extract_dir = temp_root.join("extracted");
        extract_zip_archive(&zip_path, &extract_dir)?;
        stage_ffmpeg_bin_dir(&extract_dir, dest_dir)
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;

        const MACOS_FFMPEG_HOST: &str = "https://ffmpeg.martin-riedl.de";
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            "amd64"
        };

        let temp_root = unique_temp_dir("smv-ffmpeg-install")?;
        let _guard = RemoveDirOnDrop(temp_root.clone());
        std::fs::create_dir_all(dest_dir).map_err(|error| {
            external(format!(
                "cannot create destination {}: {error}",
                dest_dir.display()
            ))
        })?;

        for tool in ["ffmpeg", "ffprobe"] {
            let url =
                format!("{MACOS_FFMPEG_HOST}/redirect/latest/macos/{arch}/release/{tool}.zip");
            let zip_path = temp_root.join(format!("{tool}.zip"));
            let mut curl = Command::new("/usr/bin/curl");
            curl.args([
                "-fSL",
                "--retry",
                "2",
                "--connect-timeout",
                "20",
                "--max-time",
                "300",
                "-o",
            ])
            .arg(&zip_path)
            .arg(&url);
            run_hidden_tool("curl", &mut curl)?;

            let metadata = std::fs::metadata(&zip_path).map_err(|error| {
                external(format!(
                    "downloaded archive not found at {}: {error}",
                    zip_path.display()
                ))
            })?;
            if metadata.len() < MIN_INSTALL_ZIP_BYTES {
                return Err(external(format!(
                    "downloaded {tool} archive is too small ({} bytes, expected >= {MIN_INSTALL_ZIP_BYTES})",
                    metadata.len()
                )));
            }

            let extract_dir = temp_root.join(format!("extract-{tool}"));
            std::fs::create_dir_all(&extract_dir).map_err(|error| {
                external(format!(
                    "cannot create extraction directory {}: {error}",
                    extract_dir.display()
                ))
            })?;
            let mut unzip = Command::new("/usr/bin/unzip");
            unzip
                .args(["-oq"])
                .arg(&zip_path)
                .arg("-d")
                .arg(&extract_dir);
            run_hidden_tool("unzip", &mut unzip)?;

            let direct_bin = extract_dir.join(tool);
            let src_bin = if direct_bin.is_file() {
                direct_bin
            } else {
                std::fs::read_dir(&extract_dir)
                    .ok()
                    .and_then(|entries| {
                        entries
                            .flatten()
                            .map(|entry| entry.path().join(tool))
                            .find(|candidate| candidate.is_file())
                    })
                    .ok_or_else(|| {
                        external(format!(
                            "extracted archive did not contain {tool}: {}",
                            extract_dir.display()
                        ))
                    })?
            };
            let dst_bin = dest_dir.join(tool);
            let _ = std::fs::remove_file(&dst_bin);
            std::fs::copy(&src_bin, &dst_bin).map_err(|error| {
                external(format!(
                    "cannot copy {} to {}: {error}",
                    src_bin.display(),
                    dst_bin.display()
                ))
            })?;
            std::fs::set_permissions(&dst_bin, std::fs::Permissions::from_mode(0o755)).map_err(
                |error| {
                    external(format!(
                        "cannot set executable permissions on {}: {error}",
                        dst_bin.display()
                    ))
                },
            )?;
            // Best-effort clear quarantine flag so macOS Gatekeeper allows execution.
            let _ = Command::new("/usr/bin/xattr")
                .args(["-d", "com.apple.quarantine"])
                .arg(&dst_bin)
                .output();
        }

        FfmpegToolchain::resolve(Some(dest_dir))
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let _ = dest_dir;
        Err(external(
            "in-app FFmpeg download is currently supported on Windows and macOS; install ffmpeg/ffprobe via your system package manager",
        ))
    }
}

/// Parsed `ffprobe` rational frame rate: `"24000/1001"`, `"24/1"`, or
/// a bare integer like `"30"`. Zero numerator / denominator and
/// malformed input are errors.
pub fn parse_rational_fps(text: &str) -> Result<RationalFps> {
    let text = text.trim();
    if text.is_empty() {
        return Err(external("empty frame-rate string"));
    }
    let (num, den) = match text.split_once('/') {
        Some((num, den)) => {
            if den.contains('/') {
                return Err(external(format!("invalid frame-rate string: {text:?}")));
            }
            let num = num.trim();
            let den = den.trim();
            if num.is_empty() || den.is_empty() {
                return Err(external(format!("invalid frame-rate string: {text:?}")));
            }
            let num: u32 = num
                .parse()
                .map_err(|_| external(format!("invalid frame-rate numerator: {text:?}")))?;
            let den: u32 = den
                .parse()
                .map_err(|_| external(format!("invalid frame-rate denominator: {text:?}")))?;
            (num, den)
        }
        None => {
            let num: u32 = text
                .parse()
                .map_err(|_| external(format!("invalid frame-rate string: {text:?}")))?;
            (num, 1)
        }
    };
    RationalFps::new(num, den)
        .map_err(|error| external(format!("invalid frame rate {text:?}: {error}")))
}

/// One indexed video stream: stream metadata, color metadata, the
/// PTS-sorted integer timestamp table, and keyframe positions.
#[derive(Debug, Clone, PartialEq)]
pub struct IndexedVideoStream {
    pub info: VideoStreamInfo,
    pub color: VideoColorInfo,
    pub pts_ns: Vec<u64>,
    pub keyframe_indices: Vec<u64>,
}

impl IndexedVideoStream {
    /// Total frame count: `info.total_frames` when known, otherwise the
    /// length of the PTS table.
    pub fn total_frames(&self) -> u64 {
        self.info
            .total_frames
            .unwrap_or_else(|| u64::try_from(self.pts_ns.len()).unwrap_or(u64::MAX))
    }

    /// Returns a decode chunk containing `frame_index`, narrowed from
    /// the GOP containing it via binary search over
    /// `keyframe_indices` to at most [`MAX_DECODE_CHUNK_FRAMES`]
    /// frames (at most [`OPENING_DECODE_CHUNK_FRAMES`] for
    /// `frame_index == 0`). `frame_index >= total` is a
    /// `MediaError::Decoder`. With no keyframe data, the whole stream
    /// is treated as one GOP and chunked the same way.
    pub fn gop_range_for(&self, frame_index: u64) -> Result<GopRange> {
        let total = self.total_frames();
        if frame_index >= total {
            return Err(decoder(format!(
                "frame index {frame_index} is outside 0..{total}"
            )));
        }
        if self.keyframe_indices.is_empty() {
            return Ok(chunked_range(0, total, frame_index));
        }
        let position = self
            .keyframe_indices
            .partition_point(|&keyframe| keyframe <= frame_index);
        let (start_frame, end_frame_exclusive) = if position == 0 {
            // No keyframe at or before `frame_index` (unusual); the GOP
            // starts at 0 and ends at the first keyframe.
            let end = self
                .keyframe_indices
                .first()
                .copied()
                .unwrap_or(total)
                .min(total);
            (0, end)
        } else {
            let start = self.keyframe_indices[position - 1];
            let end = self
                .keyframe_indices
                .get(position)
                .copied()
                .unwrap_or(total)
                .min(total);
            (start, end)
        };
        let end_frame_exclusive = if end_frame_exclusive <= start_frame {
            start_frame.saturating_add(1).min(total)
        } else {
            end_frame_exclusive
        };
        Ok(chunked_range(start_frame, end_frame_exclusive, frame_index))
    }
}

fn field_as_string(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Number(number)) => Some(number.to_string()),
        _ => None,
    }
}

fn field_as_u32(value: Option<&Value>) -> Result<u32> {
    match field_as_string(value) {
        Some(text) => text
            .trim()
            .parse::<u32>()
            .map_err(|_| external(format!("invalid integer field: {text:?}"))),
        None => Err(external("missing or non-numeric integer field")),
    }
}

fn try_parse_fps(value: Option<&Value>) -> Option<RationalFps> {
    field_as_string(value).and_then(|text| parse_rational_fps(&text).ok())
}

fn parse_optional_u64(value: Option<&Value>, field: &str) -> Result<Option<u64>> {
    match field_as_string(value) {
        Some(text) if text.trim() == "N/A" || text.trim().is_empty() => Ok(None),
        Some(text) => text
            .trim()
            .parse::<u64>()
            .map(Some)
            .map_err(|_| external(format!("invalid {field} value: {text:?}"))),
        None => Ok(None),
    }
}

fn parse_optional_duration_ns(value: Option<&Value>) -> Result<Option<u64>> {
    match field_as_string(value) {
        Some(text) if text.trim() == "N/A" || text.trim().is_empty() => Ok(None),
        Some(text) => Ok(Some(parse_decimal_seconds_to_ns(&text)?)),
        None => Ok(None),
    }
}

fn rotation_from_value(value: &Value) -> Option<i32> {
    field_as_string(Some(value)).and_then(|text| text.trim().parse::<i32>().ok())
}

fn extract_rotation(stream: &Value) -> i32 {
    if let Some(rotation) = stream.get("rotation").and_then(rotation_from_value) {
        return rotation;
    }
    if let Some(Value::Array(entries)) = stream.get("side_data_list") {
        for entry in entries {
            if let Some(rotation) = entry.get("rotation").and_then(rotation_from_value) {
                return rotation;
            }
        }
    }
    if let Some(side_data) = stream.get("side_data") {
        match side_data {
            Value::Object(_) => {
                if let Some(rotation) = side_data.get("rotation").and_then(rotation_from_value) {
                    return rotation;
                }
            }
            Value::Array(entries) => {
                for entry in entries {
                    if let Some(rotation) = entry.get("rotation").and_then(rotation_from_value) {
                        return rotation;
                    }
                }
            }
            _ => {}
        }
    }
    0
}

fn map_color_space(value: Option<&Value>, width: u32, height: u32) -> ColorMatrix {
    match field_as_string(value).as_deref() {
        Some("bt709") => ColorMatrix::Bt709,
        Some("smpte170m") | Some("bt470bg") => ColorMatrix::Bt601,
        Some("bt2020nc") | Some("bt2020c") => ColorMatrix::Bt2020,
        _ => ColorMatrix::resolve_default(width, height),
    }
}

fn map_color_range(value: Option<&Value>, pixel_format: &str) -> ColorRange {
    match field_as_string(value).as_deref() {
        Some("pc") | Some("jpeg") => ColorRange::Pc,
        Some("tv") | Some("mpeg") => ColorRange::Tv,
        _ if pixel_format.to_ascii_lowercase().starts_with("yuvj") => ColorRange::Pc,
        _ => ColorRange::Tv,
    }
}

fn map_color_transfer(value: Option<&Value>) -> TransferFunc {
    match field_as_string(value).as_deref() {
        Some("smpte2084") => TransferFunc::Pq,
        Some("arib-std-b67") => TransferFunc::Hlg,
        Some("linear") => TransferFunc::Linear,
        _ => TransferFunc::Srgb,
    }
}

fn parse_rational_str_f64(value: Option<&Value>) -> Option<f64> {
    let text = field_as_string(value)?;
    let trimmed = text.trim();
    if let Some((num_s, den_s)) = trimmed.split_once('/') {
        let num: f64 = num_s.trim().parse().ok()?;
        let den: f64 = den_s.trim().parse().ok()?;
        if den > 0.0 && num.is_finite() {
            return Some(num / den);
        }
        return None;
    }
    trimmed.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn extract_hdr_metadata_json(stream: &Value) -> Option<HdrMetadata> {
    let entries = stream
        .get("side_data_list")
        .or_else(|| stream.get("side_data"))
        .and_then(Value::as_array)?;
    let mut meta = HdrMetadata::default();
    for entry in entries {
        let kind = entry
            .get("side_data_type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "Mastering display metadata" {
            if let Some(max_nits) = parse_rational_str_f64(entry.get("max_luminance")) {
                if max_nits > 0.0 {
                    meta.max_mastering_nits = Some(max_nits.round().clamp(1.0, 10_000.0) as u32);
                }
            }
            if let Some(min_nits) = parse_rational_str_f64(entry.get("min_luminance")) {
                if min_nits >= 0.0 {
                    meta.min_mastering_ten_thousandths =
                        Some((min_nits * 10_000.0).round().clamp(0.0, 10_000_000.0) as u32);
                }
            }
            let to_50k = |key: &str| -> Option<u16> {
                let v = parse_rational_str_f64(entry.get(key))?;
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
                to_50k("red_x"),
                to_50k("red_y"),
                to_50k("green_x"),
                to_50k("green_y"),
                to_50k("blue_x"),
                to_50k("blue_y"),
                to_50k("white_point_x"),
                to_50k("white_point_y"),
            ) {
                meta.primaries_50000 = Some(([rx, ry], [gx, gy], [bx, by], [wx, wy]));
            }
        } else if kind == "Content light level metadata" {
            if let Some(max_cll) = entry.get("max_content").and_then(Value::as_u64) {
                if max_cll > 0 {
                    meta.max_cll_nits = Some(max_cll.min(10_000) as u32);
                }
            }
            if let Some(max_fall) = entry.get("max_average").and_then(Value::as_u64) {
                if max_fall > 0 {
                    meta.max_fall_nits = Some(max_fall.min(10_000) as u32);
                }
            }
        }
    }
    (!meta.is_empty()).then_some(meta)
}

fn parse_stream_metadata(stream: &Value) -> Result<(VideoStreamInfo, VideoColorInfo)> {
    parse_stream_metadata_with_fallback(stream, None)
}

fn parse_stream_metadata_with_fallback(
    stream: &Value,
    fallback_duration_ns: Option<u64>,
) -> Result<(VideoStreamInfo, VideoColorInfo)> {
    let width = field_as_u32(stream.get("width"))?;
    let height = field_as_u32(stream.get("height"))?;
    let fps = try_parse_fps(stream.get("r_frame_rate"))
        .or_else(|| try_parse_fps(stream.get("avg_frame_rate")))
        .ok_or_else(|| external("ffprobe stream has no valid frame rate".to_string()))?;
    let total_frames = parse_optional_u64(stream.get("nb_frames"), "nb_frames")?;
    let duration_ns = parse_optional_duration_ns(stream.get("duration"))?.or(fallback_duration_ns);
    let pixel_format = field_as_string(stream.get("pix_fmt"))
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let info = VideoStreamInfo::new(width, height, fps, total_frames, duration_ns, pixel_format)?;
    let bit_depth = if info.pixel_format.contains("10") || info.pixel_format.contains("p010") {
        10
    } else if info.pixel_format.contains("12") {
        12
    } else {
        8
    };
    let color = VideoColorInfo {
        matrix: map_color_space(stream.get("color_space"), width, height),
        range: map_color_range(stream.get("color_range"), &info.pixel_format),
        transfer: map_color_transfer(stream.get("color_transfer")),
        alpha: viewer_core::color::AlphaMode::Straight,
        rotation: VideoRotation::from_degrees(extract_rotation(stream)),
        bit_depth,
        hdr: extract_hdr_metadata_json(stream),
    };
    Ok((info, color))
}

/// Parses `ffprobe -show_entries stream=...:stream_side_data=rotation
/// -of json` output into stream and color metadata. `r_frame_rate` is
/// preferred over `avg_frame_rate`; `"0/0"` falls back to the other.
/// Unspecified `color_space` uses
/// [`ColorMatrix::resolve_default`].
pub fn parse_ffprobe_stream_json(json: &str) -> Result<(VideoStreamInfo, VideoColorInfo)> {
    if json.trim().is_empty() {
        return Err(external("empty ffprobe stream JSON"));
    }
    let root: Value = serde_json::from_str(json)
        .map_err(|error| external(format!("invalid ffprobe stream JSON: {error}")))?;
    parse_stream_metadata(root_video_stream(&root)?)
}

/// Selects the video stream object from an ffprobe JSON root: the first
/// entry of `streams`, or the root itself when it carries `width`
/// (single-stream shorthand). Anything else is an error.
fn root_video_stream(root: &Value) -> Result<&Value> {
    match root.get("streams") {
        Some(Value::Array(streams)) => Ok(streams
            .first()
            .ok_or_else(|| external("ffprobe stream JSON contains no streams".to_string()))?),
        _ if root.get("width").is_some() => Ok(root),
        _ => Err(external(
            "ffprobe stream JSON has no streams array".to_string(),
        )),
    }
}

/// Parses the fast-probe JSON (`stream` + `stream_side_data=rotation` +
/// `format=duration` sections): like [`parse_ffprobe_stream_json`], but
/// `format.duration` serves as the duration fallback when the stream
/// level reports none — Matroska/MKV often carries the duration only in
/// the format section, with stream `duration` / `nb_frames` absent or
/// `N/A`. `total_frames` is derived from duration and fps when
/// `nb_frames` is missing; a degenerate (zero) fps or an overflow-safe
/// `u128` derivation leaves it `None`. Genuinely invalid input (missing
/// dimensions, no valid frame rate) still errors, as before.
fn parse_ffprobe_probe_json(json: &str) -> Result<(VideoStreamInfo, VideoColorInfo)> {
    if json.trim().is_empty() {
        return Err(external("empty ffprobe stream JSON"));
    }
    let root: Value = serde_json::from_str(json)
        .map_err(|error| external(format!("invalid ffprobe stream JSON: {error}")))?;
    let stream = root_video_stream(&root)?;
    let format_duration_ns =
        parse_optional_duration_ns(root.get("format").and_then(|format| format.get("duration")))?;
    let (mut info, color) = parse_stream_metadata_with_fallback(stream, format_duration_ns)?;
    if info.total_frames.is_none() {
        info.total_frames = total_frames_from_duration(info.duration_ns, info.fps);
    }
    Ok((info, color))
}

/// ffprobe arguments for the header-only fast probe: first video stream,
/// lean probe caps (`-probesize 1M -analyzeduration 1000000`) to avoid multi-MB
/// network reads on SMB/NAS, stream metadata plus `stream_side_data=rotation`
/// and `format=duration`, JSON output.
fn probe_stream_fast_args() -> Vec<&'static str> {
    probe_stream_fast_args_with_caps("1M", "1000000")
}

fn probe_stream_fast_args_with_caps(
    probesize: &'static str,
    analyzeduration: &'static str,
) -> Vec<&'static str> {
    vec![
        "-v",
        "error",
        "-probesize",
        probesize,
        "-analyzeduration",
        analyzeduration,
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height,r_frame_rate,avg_frame_rate,nb_frames,duration,pix_fmt,color_space,color_range,color_transfer:stream_side_data=rotation:format=duration",
        "-of",
        "json",
    ]
}

fn normalize_packet_index(mut packets: Vec<(u64, bool)>) -> Result<(Vec<u64>, Vec<u64>)> {
    packets.sort_by_key(|(pts_ns, _)| *pts_ns);
    let pts_ns: Vec<u64> = packets.iter().map(|(pts, _)| *pts).collect();
    let mut keyframe_indices = Vec::new();
    for (position, (_, is_keyframe)) in packets.iter().enumerate() {
        if *is_keyframe {
            keyframe_indices.push(
                u64::try_from(position).map_err(|_| external("ffprobe packet index overflow"))?,
            );
        }
    }
    Ok((pts_ns, keyframe_indices))
}

/// Parses `ffprobe -show_entries packet=pts_time,dts_time,flags -of
/// csv=p=0` output into `(pts_ns, keyframe_indices)`.
///
/// Rules: blank lines are ignored; rows whose `pts_time` is `N/A` are
/// skipped (they carry no presentation time); any other malformed row
/// (wrong field count, non-decimal `pts_time`, negative or overflowing
/// value) is an error. `pts_time` is converted with integer arithmetic
/// only, the result is sorted ascending by `pts_ns` (B-frames arrive
/// in DTS order, not PTS order), and keyframe indices are the
/// *sorted* positions whose flags contain `K`.
pub fn parse_ffprobe_packets_csv(csv: &str) -> Result<(Vec<u64>, Vec<u64>)> {
    let mut packets: Vec<(u64, bool)> = Vec::new();
    for line in csv.lines() {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(',').collect();
        if fields.len() != 3 {
            return Err(external(format!(
                "malformed ffprobe packet row (expected 3 fields): {line:?}"
            )));
        }
        let pts_text = fields[0].trim();
        if pts_text == "N/A" {
            continue;
        }
        let pts_ns = parse_decimal_seconds_to_ns(pts_text)?;
        let is_keyframe = fields[2].contains('K');
        packets.push((pts_ns, is_keyframe));
    }
    normalize_packet_index(packets)
}

/// Derives a frame count from a stream duration and rational fps using
/// integer arithmetic only (half-up rounding against the exact frame
/// duration). Returns `None` when the duration is missing or the fps is
/// degenerate.
pub(crate) fn total_frames_from_duration(
    duration_ns: Option<u64>,
    fps: RationalFps,
) -> Option<u64> {
    let duration_ns = duration_ns?;
    let frame_ns = fps.frame_duration_ns();
    if frame_ns == 0 {
        return None;
    }
    let frames = (u128::from(duration_ns) + frame_ns / 2) / frame_ns;
    u64::try_from(frames).ok()
}

/// `VideoDecodeBackend` implemented by shelling out to `ffprobe` /
/// `ffmpeg`. Indexes are cached per path so each file is probed once.
#[derive(Debug)]
pub struct FfmpegProcessBackend {
    toolchain: FfmpegToolchain,
    index_cache: Mutex<HashMap<PathBuf, Arc<IndexedVideoStream>>>,
    extensions: Vec<String>,
}

impl FfmpegProcessBackend {
    pub fn new(toolchain: FfmpegToolchain) -> Self {
        Self {
            toolchain,
            index_cache: Mutex::new(HashMap::new()),
            extensions: crate::VIDEO_EXTENSIONS
                .iter()
                .map(|extension| (*extension).to_string())
                .collect(),
        }
    }

    pub fn detect(explicit_dir: Option<&Path>) -> Result<Self> {
        Ok(Self::new(FfmpegToolchain::resolve(explicit_dir)?))
    }

    /// The resolved binary paths, shared with the streaming session.
    pub fn toolchain(&self) -> &FfmpegToolchain {
        &self.toolchain
    }

    /// Header-only stream probe for the streaming playback path: reads
    /// stream metadata (dimensions, rational fps, `nb_frames`, duration,
    /// pixel format, color fields, rotation) and nothing else — never a
    /// packet table and never a full-file scan. Probing is capped with
    /// `-probesize 5M -analyzeduration 2000000`. `total_frames` is
    /// derived from `nb_frames`, or from `duration * fps` when the
    /// container omits the frame count; Matroska/MKV duration is taken
    /// from `format.duration` when the stream level reports none (see
    /// [`parse_ffprobe_probe_json`]).
    pub fn probe_stream_fast(&self, path: &Path) -> Result<VideoStreamInfo> {
        self.probe_stream_fast_with_color(path)
            .map(|(info, _color)| info)
    }

    /// Batch F (P0-3): same header-only probe as [`Self::probe_stream_fast`],
    /// but also returns the color metadata (matrix / range, with the
    /// resolution-based default for untagged streams) so the streaming
    /// decoder can request an explicit YUV->RGB conversion instead of
    /// swscale's implicit BT.601 default (AGENTS.md invariant 4).
    pub fn probe_stream_fast_with_color(
        &self,
        path: &Path,
    ) -> Result<(VideoStreamInfo, VideoColorInfo)> {
        let fast_args = probe_stream_fast_args();
        match self
            .run_ffprobe(&fast_args, path)
            .and_then(|json| parse_ffprobe_probe_json(&json))
        {
            Ok(parsed) => Ok(parsed),
            Err(_) => {
                // Retry once with wider caps for exotic containers whose header
                // or stream parameters sit deeper in the file.
                let relaxed_args = probe_stream_fast_args_with_caps("5M", "2000000");
                let stream_json = self.run_ffprobe(&relaxed_args, path)?;
                parse_ffprobe_probe_json(&stream_json)
            }
        }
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
        // Keep the cache lock across the probe and insertion. Otherwise
        // concurrent first accesses can all pass the initial lookup and
        // run ffprobe more than once for the same file.
        let mut cache = self.lock_cache();
        if let Some(indexed) = cache.get(&key) {
            return Ok(Arc::clone(indexed));
        }
        let indexed = self.build_index(path)?;
        let indexed = Arc::new(indexed);
        cache.insert(key, Arc::clone(&indexed));
        Ok(indexed)
    }

    fn run_ffprobe(&self, args: &[&str], path: &Path) -> Result<String> {
        let mut command = Command::new(&self.toolchain.ffprobe);
        configure_hidden_command(&mut command);
        let output = command.args(args).arg(path).output().map_err(|error| {
            external(format!(
                "failed to run ffprobe {}: {error}",
                self.toolchain.ffprobe.display()
            ))
        })?;
        if !output.status.success() {
            return Err(external(format!(
                "ffprobe failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    fn build_index(&self, path: &Path) -> Result<IndexedVideoStream> {
        let stream_json = self.run_ffprobe(
            &[
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "stream=width,height,r_frame_rate,avg_frame_rate,nb_frames,duration,pix_fmt,color_space,color_range,color_transfer:stream_side_data=rotation",
                "-of",
                "json",
            ],
            path,
        )?;
        let (info, color) = parse_ffprobe_stream_json(&stream_json)?;
        let packets_csv = self.run_ffprobe(
            &[
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts_time,dts_time,flags",
                "-of",
                "csv=p=0",
            ],
            path,
        )?;
        let (pts_ns, keyframe_indices) = parse_ffprobe_packets_csv(&packets_csv)?;
        Ok(IndexedVideoStream {
            info,
            color,
            pts_ns,
            keyframe_indices,
        })
    }
}

impl VideoDecodeBackend for FfmpegProcessBackend {
    fn backend_id(&self) -> &str {
        "ffmpeg-process"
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
            return Err(decoder("empty GOP range"));
        }
        if range.len() > MAX_DECODE_CHUNK_FRAMES {
            return Err(decoder(format!(
                "decode range {range:?} exceeds maximum of {MAX_DECODE_CHUNK_FRAMES} frames"
            )));
        }
        let indexed = self.ensure_indexed(path)?;
        if range.end_frame_exclusive > indexed.total_frames() {
            return Err(decoder(format!(
                "GOP range {range:?} exceeds total frames {}",
                indexed.total_frames()
            )));
        }
        // Seek timestamp only: the integer `range.start_frame` selects
        // the indexed PTS; the logical frame index never uses floats.
        let seek_ns = indexed
            .pts_ns
            .get(
                usize::try_from(range.start_frame)
                    .map_err(|_| decoder("frame index does not fit usize"))?,
            )
            .copied()
            .ok_or_else(|| {
                decoder(format!(
                    "no PTS entry for frame index {}",
                    range.start_frame
                ))
            })?;
        let width = indexed.info.width;
        let height = indexed.info.height;
        let per_frame = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| decoder("RGBA frame size overflow"))?;
        let frame_count = usize::try_from(range.len())
            .map_err(|_| decoder("GOP range length does not fit usize"))?;
        let expected_bytes = per_frame
            .checked_mul(frame_count)
            .ok_or_else(|| decoder("RGBA byte count overflow"))?;
        let args = decode_command_args(path, range, seek_ns);
        let mut command = Command::new(&self.toolchain.ffmpeg);
        configure_hidden_command(&mut command);
        let output = command.args(&args).output().map_err(|error| {
            decoder(format!(
                "failed to run ffmpeg {}: {error}",
                self.toolchain.ffmpeg.display()
            ))
        })?;
        if !output.status.success() {
            return Err(decoder(format!(
                "ffmpeg failed for {}: {}",
                path.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        if output.stdout.len() != expected_bytes {
            return Err(decoder(format!(
                "ffmpeg produced {} bytes, expected {expected_bytes} for {} frames of {width}x{height}",
                output.stdout.len(),
                frame_count
            )));
        }
        let mut frames = Vec::with_capacity(frame_count);
        // `-accurate_seek` may back off to the preceding keyframe and
        // discard frames before the seek point, so decoded output is
        // mapped sequentially onto `range` indices and their exact
        // indexed PTS values, not onto FFmpeg-reported timestamps.
        for (offset, frame_index) in (range.start_frame..range.end_frame_exclusive).enumerate() {
            let pts_ns = indexed
                .pts_ns
                .get(
                    usize::try_from(frame_index)
                        .map_err(|_| decoder("frame index does not fit usize"))?,
                )
                .copied()
                .ok_or_else(|| decoder(format!("no PTS entry for frame index {frame_index}")))?;
            let start = offset
                .checked_mul(per_frame)
                .ok_or_else(|| decoder("frame offset overflow"))?;
            let rgba8 = output.stdout[start..start + per_frame].to_vec();
            frames.push(
                DecodedVideoFrame::new(session, frame_index, pts_ns, width, height, rgba8)
                    .map_err(|error| decoder(error.to_string()))?,
            );
        }
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn indexed(total: u64, keyframes: Vec<u64>) -> IndexedVideoStream {
        let info = VideoStreamInfo::new(
            2,
            2,
            RationalFps { num: 24, den: 1 },
            Some(total),
            None,
            "nv12",
        )
        .unwrap();
        IndexedVideoStream {
            info,
            color: VideoColorInfo::resolve_for_dimensions(2, 2),
            pts_ns: (0..total).map(|index| index * 41_666_666).collect(),
            keyframe_indices: keyframes,
        }
    }

    fn stream_json(body: &str) -> String {
        format!("{{\"streams\":[{}]}}", body)
    }

    #[test]
    fn parse_rational_fps_handles_fraction_and_integer_forms() {
        assert_eq!(
            parse_rational_fps("24000/1001").unwrap(),
            RationalFps {
                num: 24000,
                den: 1001
            }
        );
        assert_eq!(
            parse_rational_fps("24/1").unwrap(),
            RationalFps { num: 24, den: 1 }
        );
        assert_eq!(
            parse_rational_fps("30").unwrap(),
            RationalFps { num: 30, den: 1 }
        );
        assert_eq!(
            parse_rational_fps(" 30000/1001 ").unwrap(),
            RationalFps {
                num: 30000,
                den: 1001
            }
        );
    }

    #[test]
    fn parse_rational_fps_rejects_zero_and_malformed_input() {
        for bad in [
            "0/0", "24/0", "0/1", "", "abc", "1/2/3", "/1", "24/", "-24/1", "24.0",
        ] {
            assert!(
                parse_rational_fps(bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn total_frames_from_duration_uses_integer_half_up_rounding() {
        assert_eq!(
            total_frames_from_duration(Some(5_020_000_000), RationalFps { num: 24, den: 1 }),
            Some(120)
        );
        assert_eq!(
            total_frames_from_duration(Some(1_000_000_000), RationalFps { num: 24, den: 1 }),
            Some(24)
        );
        assert_eq!(
            total_frames_from_duration(None, RationalFps { num: 24, den: 1 }),
            None
        );
        assert_eq!(
            total_frames_from_duration(Some(1_000), RationalFps { num: 0, den: 0 }),
            None
        );
    }

    #[test]
    fn stream_json_maps_bt709_tv_pq_and_rotation_90() {
        let json = stream_json(
            r#"{"width":1920,"height":1080,"r_frame_rate":"24000/1001","avg_frame_rate":"24000/1001","nb_frames":"120","duration":"5.020000","pix_fmt":"yuv420p","color_space":"bt709","color_range":"tv","color_transfer":"smpte2084","side_data_list":[{"rotation":90}]}"#,
        );
        let (info, color) = parse_ffprobe_stream_json(&json).unwrap();
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(
            info.fps,
            RationalFps {
                num: 24000,
                den: 1001
            }
        );
        assert_eq!(info.total_frames, Some(120));
        assert_eq!(info.duration_ns, Some(5_020_000_000));
        assert_eq!(info.pixel_format, "yuv420p");
        assert_eq!(color.matrix, ColorMatrix::Bt709);
        assert_eq!(color.range, ColorRange::Tv);
        assert_eq!(color.transfer, TransferFunc::Pq);
        assert_eq!(color.rotation, VideoRotation::Deg90);
    }

    #[test]
    fn stream_json_maps_bt601_pc_hlg_and_rotation_minus_90() {
        let json = stream_json(
            r#"{"width":720,"height":480,"r_frame_rate":"30/1","avg_frame_rate":"30/1","nb_frames":"N/A","duration":"N/A","pix_fmt":"yuv420p","color_space":"smpte170m","color_range":"pc","color_transfer":"arib-std-b67","side_data_list":[{"rotation":-90}]}"#,
        );
        let (info, color) = parse_ffprobe_stream_json(&json).unwrap();
        assert_eq!(info.total_frames, None);
        assert_eq!(info.duration_ns, None);
        assert_eq!(color.matrix, ColorMatrix::Bt601);
        assert_eq!(color.range, ColorRange::Pc);
        assert_eq!(color.transfer, TransferFunc::Hlg);
        assert_eq!(color.rotation, VideoRotation::Deg270);
    }

    #[test]
    fn stream_json_maps_bt2020_and_rotation_180() {
        let json = stream_json(
            r#"{"width":3840,"height":2160,"r_frame_rate":"60/1","avg_frame_rate":"60/1","pix_fmt":"yuv420p10le","color_space":"bt2020nc","color_range":"pc","color_transfer":"linear","side_data_list":[{"rotation":180}]}"#,
        );
        let (_, color) = parse_ffprobe_stream_json(&json).unwrap();
        assert_eq!(color.matrix, ColorMatrix::Bt2020);
        assert_eq!(color.transfer, TransferFunc::Linear);
        assert_eq!(color.rotation, VideoRotation::Deg180);
    }

    #[test]
    fn stream_json_falls_back_to_resolution_default_matrix() {
        let hd =
            stream_json(r#"{"width":1920,"height":1080,"r_frame_rate":"24/1","pix_fmt":"nv12"}"#);
        assert_eq!(
            parse_ffprobe_stream_json(&hd).unwrap().1.matrix,
            ColorMatrix::Bt709
        );
        let sd =
            stream_json(r#"{"width":640,"height":480,"r_frame_rate":"24/1","pix_fmt":"nv12"}"#);
        let (_, color) = parse_ffprobe_stream_json(&sd).unwrap();
        assert_eq!(color.matrix, ColorMatrix::Bt601);
        assert_eq!(color.range, ColorRange::Tv);
        assert_eq!(color.transfer, TransferFunc::Srgb);
        assert_eq!(color.rotation, VideoRotation::Deg0);
    }

    #[test]
    fn stream_json_falls_back_to_avg_frame_rate_when_r_frame_rate_is_zero() {
        let json = stream_json(
            r#"{"width":1280,"height":720,"r_frame_rate":"0/0","avg_frame_rate":"30000/1001","pix_fmt":"yuv420p"}"#,
        );
        let (info, _) = parse_ffprobe_stream_json(&json).unwrap();
        assert_eq!(
            info.fps,
            RationalFps {
                num: 30000,
                den: 1001
            }
        );
    }

    #[test]
    fn probe_stream_fast_args_cap_probing_and_request_format_duration() {
        let args = probe_stream_fast_args();
        let probesize = args.iter().position(|arg| *arg == "-probesize").unwrap();
        let analyzed = args
            .iter()
            .position(|arg| *arg == "-analyzeduration")
            .unwrap();
        let select = args
            .iter()
            .position(|arg| *arg == "-select_streams")
            .unwrap();
        let show = args.iter().position(|arg| *arg == "-show_entries").unwrap();
        let of = args.iter().position(|arg| *arg == "-of").unwrap();
        assert!(probesize < select && analyzed < select && select < show && show < of);
        assert_eq!(args[probesize + 1], "1M");
        assert_eq!(args[analyzed + 1], "1000000");
        assert_eq!(args[select + 1], "v:0");
        assert_eq!(args[of + 1], "json");
        let entries = args[show + 1];
        assert!(entries.contains(
            "stream=width,height,r_frame_rate,avg_frame_rate,nb_frames,duration,pix_fmt,color_space,color_range,color_transfer"
        ));
        assert!(entries.contains("stream_side_data=rotation"));
        assert!(entries.contains("format=duration"));
    }

    #[test]
    fn probe_json_falls_back_to_format_duration_for_mkv_style_stream() {
        // Matroska/MKV: duration only in the format section; stream
        // duration and nb_frames are N/A.
        let json = r#"{"streams":[{"width":1280,"height":720,"r_frame_rate":"25/1","avg_frame_rate":"25/1","nb_frames":"N/A","duration":"N/A","pix_fmt":"yuv420p"}],"format":{"duration":"4.000000"}}"#;
        let (info, color) = parse_ffprobe_probe_json(json).unwrap();
        assert_eq!(info.duration_ns, Some(4_000_000_000));
        assert_eq!(info.total_frames, Some(100));
        assert_eq!(color.rotation, VideoRotation::Deg0);
        assert_eq!(color.range, ColorRange::Tv);
    }

    #[test]
    fn probe_json_infers_pc_range_for_yuvj_pixel_formats() {
        let json = r#"{"streams":[{"width":1920,"height":1080,"r_frame_rate":"30/1","avg_frame_rate":"30/1","nb_frames":"90","duration":"3.0","pix_fmt":"yuvj420p"}]}"#;
        let (_info, color) = parse_ffprobe_probe_json(json).unwrap();
        assert_eq!(color.range, ColorRange::Pc);
    }

    #[test]
    fn probe_json_prefers_stream_duration_over_format_duration() {
        let json = r#"{"streams":[{"width":64,"height":64,"r_frame_rate":"10/1","duration":"2.000000","pix_fmt":"yuv420p"}],"format":{"duration":"9.000000"}}"#;
        let (info, _) = parse_ffprobe_probe_json(json).unwrap();
        assert_eq!(info.duration_ns, Some(2_000_000_000));
        assert_eq!(info.total_frames, Some(20));
    }

    #[test]
    fn probe_json_total_frames_is_degenerate_fps_and_overflow_safe() {
        // fps whose per-frame ns truncates to 0: derivation yields None
        // instead of dividing by zero.
        let zero_frame_ns = r#"{"streams":[{"width":8,"height":8,"r_frame_rate":"2000000000/1","duration":"10.000000","pix_fmt":"yuv420p"}]}"#;
        let (info, _) = parse_ffprobe_probe_json(zero_frame_ns).unwrap();
        assert_eq!(info.duration_ns, Some(10_000_000_000));
        assert_eq!(info.total_frames, None);
        // u64::MAX duration with 1 ns frames: u128 intermediate keeps the
        // derivation overflow-safe (result saturates at the u64 count).
        let huge = r#"{"streams":[{"width":8,"height":8,"r_frame_rate":"1000000000/1","duration":"18446744073.709551615","pix_fmt":"yuv420p"}]}"#;
        let (info, _) = parse_ffprobe_probe_json(huge).unwrap();
        assert_eq!(info.duration_ns, Some(u64::MAX));
        assert_eq!(info.total_frames, Some(u64::MAX));
    }

    #[test]
    fn stream_json_rejects_invalid_json_and_missing_dimensions() {
        assert!(parse_ffprobe_stream_json("not json").is_err());
        assert!(parse_ffprobe_stream_json("{}").is_err());
        assert!(parse_ffprobe_stream_json(&stream_json(
            r#"{"height":1080,"r_frame_rate":"24/1","pix_fmt":"nv12"}"#
        ))
        .is_err());
        assert!(parse_ffprobe_stream_json(&stream_json(
            r#"{"width":0,"height":1080,"r_frame_rate":"24/1","pix_fmt":"nv12"}"#
        ))
        .is_err());
    }

    #[test]
    fn packets_csv_sorts_b_frame_pts_and_extracts_keyframes() {
        // DTS order (decode order): I, P, B, B, P — PTS order differs.
        let csv = "0.000000,N/A,K_\n0.083333,0.000000,___\n0.041667,0.041667,___\n0.125000,0.083333,___\n0.166667,0.125000,K_\n";
        let (pts_ns, keyframe_indices) = parse_ffprobe_packets_csv(csv).unwrap();
        assert_eq!(
            pts_ns,
            vec![0, 41_667_000, 83_333_000, 125_000_000, 166_667_000]
        );
        // After sorting, keyframes are the first and last frames.
        assert_eq!(keyframe_indices, vec![0, 4]);
    }

    #[test]
    fn packets_csv_skips_na_pts_and_blank_lines() {
        let csv = "\nN/A,N/A,___\n0.000000,N/A,K_\n\n0.041667,0.000000,___\n";
        let (pts_ns, keyframe_indices) = parse_ffprobe_packets_csv(csv).unwrap();
        assert_eq!(pts_ns, vec![0, 41_667_000]);
        assert_eq!(keyframe_indices, vec![0]);
    }

    #[test]
    fn packets_csv_rejects_malformed_rows() {
        assert!(parse_ffprobe_packets_csv("0.000000\n").is_err());
        assert!(parse_ffprobe_packets_csv("abc,0.000000,K_\n").is_err());
        assert!(parse_ffprobe_packets_csv("-1.000000,0.000000,K_\n").is_err());
        assert!(parse_ffprobe_packets_csv("0.000000,0.000000,K_,extra\n").is_err());
        assert!(parse_ffprobe_packets_csv("").is_ok());
    }

    #[test]
    fn split_stream_json_and_packets_csv_combine_into_index_parts() {
        // Mirrors build_index: stream JSON and packet CSV are probed
        // and parsed separately, then combined into one index.
        let json =
            stream_json(r#"{"width":640,"height":480,"r_frame_rate":"24/1","pix_fmt":"yuv420p"}"#);
        let (info, _) = parse_ffprobe_stream_json(&json).unwrap();
        let csv = "0.083333,0.000000,___\n0.000000,N/A,K_\n0.041667,0.041667,___\n";
        let (pts_ns, keyframe_indices) = parse_ffprobe_packets_csv(csv).unwrap();
        assert_eq!((info.width, info.height), (640, 480));
        assert_eq!(pts_ns, vec![0, 41_667_000, 83_333_000]);
        assert_eq!(keyframe_indices, vec![0]);
    }

    #[test]
    fn gop_range_covers_first_middle_and_last_gops() {
        let stream = indexed(100, vec![0, 30, 60, 90]);
        // Opening chunk for target 0 is capped at 16 frames.
        assert_eq!(
            stream.gop_range_for(0).unwrap(),
            GopRange {
                start_frame: 0,
                end_frame_exclusive: 16
            }
        );
        assert_eq!(
            stream.gop_range_for(45).unwrap(),
            GopRange {
                start_frame: 30,
                end_frame_exclusive: 60
            }
        );
        assert_eq!(
            stream.gop_range_for(99).unwrap(),
            GopRange {
                start_frame: 90,
                end_frame_exclusive: 100
            }
        );
    }

    #[test]
    fn gop_range_caps_large_gops_at_32_frames_and_contains_target() {
        let stream = indexed(200, vec![0, 150]);
        assert_eq!(
            stream.gop_range_for(31).unwrap(),
            GopRange {
                start_frame: 0,
                end_frame_exclusive: 32
            }
        );
        assert_eq!(
            stream.gop_range_for(32).unwrap(),
            GopRange {
                start_frame: 32,
                end_frame_exclusive: 64
            }
        );
        assert_eq!(
            stream.gop_range_for(100).unwrap(),
            GopRange {
                start_frame: 96,
                end_frame_exclusive: 128
            }
        );
        assert_eq!(
            stream.gop_range_for(149).unwrap(),
            GopRange {
                start_frame: 128,
                end_frame_exclusive: 150
            }
        );
        // Opening cap applies only to target 0; other targets use
        // 32-frame chunks aligned to the GOP start, so 16 is in 0..32.
        assert_eq!(
            stream.gop_range_for(16).unwrap(),
            GopRange {
                start_frame: 0,
                end_frame_exclusive: 32
            }
        );
        for target in 0..200u64 {
            let range = stream.gop_range_for(target).unwrap();
            assert!(range.contains(target), "range {range:?} misses {target}");
            assert!(range.len() <= MAX_DECODE_CHUNK_FRAMES);
            if target == 0 {
                assert!(range.len() <= OPENING_DECODE_CHUNK_FRAMES);
            }
        }
    }

    #[test]
    fn gop_range_rejects_out_of_range_frames() {
        let stream = indexed(100, vec![0, 30]);
        assert!(stream.gop_range_for(100).is_err());
        assert!(stream.gop_range_for(u64::MAX).is_err());
    }

    #[test]
    fn gop_range_without_keyframes_uses_capped_chunks() {
        let stream = indexed(130, vec![]);
        assert_eq!(
            stream.gop_range_for(0).unwrap(),
            GopRange {
                start_frame: 0,
                end_frame_exclusive: 16
            }
        );
        assert_eq!(
            stream.gop_range_for(65).unwrap(),
            GopRange {
                start_frame: 64,
                end_frame_exclusive: 96
            }
        );
        assert_eq!(
            stream.gop_range_for(129).unwrap(),
            GopRange {
                start_frame: 128,
                end_frame_exclusive: 130
            }
        );
        for target in 0..130u64 {
            let range = stream.gop_range_for(target).unwrap();
            assert!(range.contains(target), "range {range:?} misses {target}");
            assert!(range.len() <= MAX_DECODE_CHUNK_FRAMES);
        }
    }

    #[test]
    fn toolchain_resolve_rejects_nonexistent_explicit_directory() {
        let dir = PathBuf::from("definitely-not-a-real-ffmpeg-dir-6b");
        assert!(!dir.exists());
        assert!(FfmpegToolchain::resolve(Some(&dir)).is_err());
    }

    #[test]
    fn toolchain_resolve_rejects_file_as_explicit_directory() {
        let dir = std::env::temp_dir().join(format!(
            "media-video-ffmpeg-toolchain-file-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        assert!(FfmpegToolchain::resolve(Some(&file)).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn process_backend_reports_identity_without_running_ffmpeg() {
        let backend = FfmpegProcessBackend::new(FfmpegToolchain {
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
        });
        assert_eq!(backend.backend_id(), "ffmpeg-process");
        assert!(backend.supported_extensions().contains(&"mp4".to_string()));
        assert!(backend.supported_extensions().contains(&"webm".to_string()));
        assert!(backend.can_handle_magic(b"\x00\x00\x00\x18ftypmp42"));
        assert!(!backend.can_handle_magic(b"not a video"));
    }

    #[test]
    fn decode_frame_range_rejects_empty_range_without_running_ffmpeg() {
        let backend = FfmpegProcessBackend::new(FfmpegToolchain {
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
        });
        let result = backend.decode_frame_range(
            SessionId::new(1),
            Path::new("missing.mp4"),
            GopRange {
                start_frame: 2,
                end_frame_exclusive: 2,
            },
        );
        assert!(matches!(result, Err(MediaError::Decoder(_))));
    }

    #[test]
    fn decode_command_args_use_fast_input_seek_and_frame_cap() {
        let args = decode_command_args(
            Path::new("clip.mp4"),
            GopRange {
                start_frame: 32,
                end_frame_exclusive: 40,
            },
            1_500_000_000,
        );
        let ss_pos = args.iter().position(|arg| arg == "-ss").unwrap();
        let input_pos = args.iter().position(|arg| arg == "-i").unwrap();
        let accurate_pos = args.iter().position(|arg| arg == "-accurate_seek").unwrap();
        assert!(ss_pos < input_pos, "input -ss must precede -i: {args:?}");
        assert!(accurate_pos < input_pos, "-accurate_seek must precede -i");
        assert_eq!(args[ss_pos + 1], "1.500000000");
        assert_eq!(args[input_pos + 1], "clip.mp4");
        let frames_pos = args.iter().position(|arg| arg == "-frames:v").unwrap();
        assert_eq!(args[frames_pos + 1], "8");
        assert!(!args
            .iter()
            .any(|arg| arg == "-vf" || arg.contains("select")));
        assert!(!args.iter().any(|arg| arg.contains("between")));
    }

    #[test]
    fn format_ns_as_seconds_is_exact_decimal() {
        assert_eq!(format_ns_as_seconds(0), "0.000000000");
        assert_eq!(format_ns_as_seconds(41_666_666), "0.041666666");
        assert_eq!(format_ns_as_seconds(1_500_000_000), "1.500000000");
    }

    #[test]
    fn decode_frame_range_rejects_oversized_range_without_running_ffmpeg() {
        let backend = FfmpegProcessBackend::new(FfmpegToolchain {
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
        });
        let result = backend.decode_frame_range(
            SessionId::new(1),
            Path::new("missing.mp4"),
            GopRange {
                start_frame: 0,
                end_frame_exclusive: MAX_DECODE_CHUNK_FRAMES + 1,
            },
        );
        assert!(matches!(result, Err(MediaError::Decoder(_))));
    }

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            Self(unique_temp_dir("smv-ffmpeg-offline-test").unwrap())
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_fake_bin(bin: &Path, dll_names: &[&str]) {
        std::fs::create_dir_all(bin).unwrap();
        std::fs::write(bin.join("ffmpeg.exe"), b"ffmpeg").unwrap();
        std::fs::write(bin.join("ffprobe.exe"), b"ffprobe").unwrap();
        for &name in dll_names {
            std::fs::write(bin.join(name), b"dll").unwrap();
        }
    }

    fn staged_dll_names(dest: &Path) -> Vec<String> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(dest).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            if name.to_ascii_lowercase().ends_with(".dll") {
                names.push(name);
            }
        }
        names
    }

    #[test]
    fn managed_ffmpeg_dir_handles_nested_and_portable_config_paths() {
        let nested = Path::new("config").join("settings.toml");
        assert_eq!(
            managed_ffmpeg_dir(&nested),
            Path::new("config").join("ffmpeg")
        );

        let absolute = std::env::temp_dir().join("config").join("settings.toml");
        assert_eq!(
            managed_ffmpeg_dir(&absolute),
            absolute.parent().unwrap().join("ffmpeg")
        );

        for portable in [Path::new("settings.toml"), Path::new("")] {
            assert_eq!(managed_ffmpeg_dir(portable), Path::new(".").join("ffmpeg"));
        }
    }

    #[test]
    fn stage_ffmpeg_bin_dir_stages_required_and_companion_dlls() {
        let root = TestDir::new();
        let extracted = root.path().join("ffmpeg-master-latest-win64-lgpl-shared");
        let bin = extracted.join("bin");
        let dest = root.path().join("dest");
        write_fake_bin(
            &bin,
            &[
                "avcodec-61.dll",
                "AVFORMAT-61.DLL",
                "avutil-59.dll",
                "SwScAlE-8.DLL",
                "avfilter-10.dll",
                "swresample-5.dll",
            ],
        );

        let toolchain = stage_ffmpeg_bin_dir(&extracted, &dest).unwrap();
        assert_eq!(toolchain.ffmpeg, dest.join("ffmpeg.exe"));
        assert_eq!(toolchain.ffprobe, dest.join("ffprobe.exe"));
        let staged = staged_dll_names(&dest);
        for prefix in FFMPEG_DLL_PREFIXES {
            assert!(
                staged.iter().any(|name| {
                    let lower = name.to_ascii_lowercase();
                    lower.starts_with(prefix) && lower.ends_with(".dll")
                }),
                "missing staged DLL prefix {prefix}"
            );
        }
        assert!(staged
            .iter()
            .any(|name| name.eq_ignore_ascii_case("avfilter-10.dll")));
        assert!(staged
            .iter()
            .any(|name| name.eq_ignore_ascii_case("swresample-5.dll")));
    }

    #[test]
    fn stage_ffmpeg_bin_dir_accepts_direct_bin_directory() {
        let root = TestDir::new();
        let bin = root.path().join("bin");
        let dest = root.path().join("dest");
        write_fake_bin(
            &bin,
            &[
                "avcodec-61.dll",
                "avformat-61.dll",
                "avutil-59.dll",
                "swscale-8.dll",
            ],
        );

        stage_ffmpeg_bin_dir(root.path(), &dest).unwrap();
        assert!(dest.join("ffmpeg.exe").is_file());
        assert!(dest.join("ffprobe.exe").is_file());
    }

    #[test]
    fn stage_ffmpeg_bin_dir_rejects_each_missing_required_dll_prefix() {
        let all_dlls = [
            "avcodec-61.dll",
            "avformat-61.dll",
            "avutil-59.dll",
            "swscale-8.dll",
        ];
        for (index, missing_prefix) in FFMPEG_DLL_PREFIXES.iter().enumerate() {
            let root = TestDir::new();
            let extracted = root.path().join("archive");
            let bin = extracted.join("bin");
            let dest = root.path().join("dest");
            let mut dlls = all_dlls.to_vec();
            dlls.remove(index);
            write_fake_bin(&bin, &dlls);

            let error = stage_ffmpeg_bin_dir(&extracted, &dest).unwrap_err();
            assert!(
                error.to_string().contains(*missing_prefix),
                "error should name missing prefix {missing_prefix}: {error}"
            );
        }
    }
}
