#![forbid(unsafe_code)]

//! Persistent single-process streaming decoder for the viewer playback
//! path (Route A / Phase A).
//!
//! One `ffmpeg.exe` child stays alive for the whole session on a dedicated
//! reader thread: rawvideo RGBA is piped through `pipe:1`, decoded frames
//! land in a bounded `BTreeMap` ring window, and the UI thread only ever
//! performs nonblocking lookups (`request_frame`). The reader parks on a
//! condvar once the prefetch watermark is reached, so a paused, idle
//! session costs ~0% CPU and RAM stays bounded by the hardware budget.
//!
//! Frame addressing is strictly integer: `frame_index` plus rational-FPS
//! `pts_ns` (AGENTS.md invariant 3). No floating-point frame stepping.
//! Backward / out-of-window / large seeks clean-kill the child and restart
//! it with a fast `-ss <seconds>` placed *before* `-i` (with the probe
//! caps `-probesize 5M -analyzeduration 2000000`); a backward restart
//! begins a few frames early so the keep-behind buffer refills in one
//! forward pass. Near-forward misses resolve from the buffered window
//! without a restart.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use viewer_core::color::{ColorMatrix, ColorRange};
use viewer_core::config::HardwareProfilePref;
use viewer_core::error::{MediaError, Result};
use viewer_core::media::{
    nv12_byte_len, p010_byte_len, DecodedVideoFrame, SessionId, VideoFrameFormat, VideoStreamInfo,
};

use crate::color::VideoColorInfo;
use crate::ffi::{FfiFrameOutcome, FfmpegFfiApi, FfmpegFfiDecoder};
use crate::ffmpeg::{configure_hidden_command, FfmpegToolchain};
use crate::ring_buffer::resolve_budget_bytes;

const NS_PER_SECOND: u64 = 1_000_000_000;
/// Hard lower bound of the decoded-frame window for HD (<= 1080p) streams;
/// upper bound scales per [`HardwareProfilePref::tuning`].
const MIN_WINDOW_FRAMES: usize = 8;
/// Minimum prefetch/keep-behind margin in frames for HD (<= 1080p) streams.
const MIN_WINDOW_MARGIN: usize = 4;
/// Leaner lower bound for UHD (> 1080p, e.g. 4K NV12/P010) streams so a
/// 25 MB/frame 4K 10-bit window stays around ~100 MB instead of ~200 MB
/// while retaining 2-frame lookahead and 2-frame keep-behind headroom.
const MIN_WINDOW_FRAMES_UHD: usize = 4;
const MIN_WINDOW_MARGIN_UHD: usize = 2;
/// Decoder thread count used for single-frame scrub keyframe previews.
const SCRUB_DECODE_THREADS: u32 = 2;
/// Maximum delta (in frames) for a backward move to count as consecutive
/// frame-by-frame stepping rather than a general backward jump/seek.
const BACKWARD_STEP_THRESHOLD: u64 = 4;
/// Upper bound on lead-in frames decoded on a backward step miss for HD
/// (<= 1080p) streams. Prevents crossing multiple GOPs on a single miss.
const MAX_BACKWARD_LEAD_IN_HD: usize = 16;
/// Upper bound on lead-in frames for >1080p (e.g. 4K) streams to keep
/// pipe transfer latency and RAM spikes low.
const MAX_BACKWARD_LEAD_IN_UHD: usize = 8;
/// Byte size of one 1920x1080 RGBA8 frame (~8.3 MB).
const HD_FRAME_BYTES: usize = 1920 * 1080 * 4;
/// During active scrubber dragging, let an already-running keyframe preview
/// finish before preempting it so Windows `ffmpeg.exe` startup (~80-150ms)
/// never enters a spawn-kill storm; preempt only if a preview stalls past this
/// threshold. `ScrubEnded` always preempts immediately.
const SCRUB_PREEMPT_DELAY: Duration = Duration::from_millis(400);
/// Reader thread name.
const READER_THREAD_NAME: &str = "studio-video-stream";
/// stderr drain thread name (one short-lived drain per `ffmpeg` spawn).
const STDERR_THREAD_NAME: &str = "studio-video-stderr";
/// Batch I (P0): only the last few KB of `ffmpeg` stderr are retained, so a
/// chatty decoder can never grow memory without bound.
const STDERR_TAIL_BYTES: usize = 4096;

/// Decoder spawn mode for the streaming child process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum DecodeMode {
    /// Continuous accurate-seek RGBA stream for normal playback and exact
    /// frame stepping.
    #[default]
    Playback,
    /// Single-frame fast keyframe preview used only while the scrubber is
    /// actively dragged (`preview_active == true`). Produces a fast visual
    /// preview without inter-frame GOP decoding and never enters the exact
    /// frame cache.
    ScrubKeyframe,
}

/// Probe cap profile for a decoder spawn. Normal seeks use lean probe caps
/// because the stream was already probed at open; a zero-frame failure can
/// retry once with wider caps for exotic containers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ProbeProfile {
    #[default]
    Fast,
    Relaxed,
}

/// Batch I (P0): whether a session starts with `-hwaccel auto`.
/// `Safe` never uses hardware decoding (laptop iGPU D3D11VA/DXVA2 paths can
/// fail with zero output frames); every other profile starts with it and
/// falls back to software once if the first spawn yields no frame.
pub(crate) fn initial_use_hwaccel(profile: HardwareProfilePref) -> bool {
    !matches!(profile, HardwareProfilePref::Safe)
}

/// True when `info` can be streamed as semi-planar NV12 (1.5 bytes/pixel,
/// 62.5% less RAM and pipe bandwidth than RGBA8) without losing alpha or
/// RGB chroma fidelity.
pub fn supports_nv12_stream_output(info: &VideoStreamInfo) -> bool {
    if info.width == 0
        || info.height == 0
        || !info.width.is_multiple_of(2)
        || !info.height.is_multiple_of(2)
    {
        return false;
    }
    let fmt = info.pixel_format.to_ascii_lowercase();
    if fmt.starts_with("yuva")
        || fmt.contains("rgba")
        || fmt.contains("bgra")
        || fmt.contains("argb")
        || fmt.contains("abgr")
        || fmt.starts_with("gbrap")
        || fmt.starts_with("ya")
        || fmt == "pal8"
    {
        return false;
    }
    fmt.starts_with("yuv")
        || fmt.starts_with("nv12")
        || fmt.starts_with("nv21")
        || fmt.starts_with("p010")
        || fmt.starts_with("p016")
        || fmt.starts_with("yuyv")
        || fmt.starts_with("uyvy")
}

/// Returns `true` when `info` is a 10-bit or higher non-alpha YUV stream with
/// even dimensions that benefits from direct 10-bit semi-planar `P010` GPU
/// rendering instead of 8-bit NV12 truncation.
pub fn supports_p010_stream_output(info: &VideoStreamInfo) -> bool {
    if !supports_nv12_stream_output(info) {
        return false;
    }
    let fmt = info.pixel_format.to_ascii_lowercase();
    fmt.starts_with("p010")
        || fmt.starts_with("p016")
        || fmt.contains("10le")
        || fmt.contains("10be")
        || fmt.contains("12le")
        || fmt.contains("12be")
        || fmt.contains("16le")
        || fmt.contains("16be")
}

fn resolve_stream_output_format(
    requested_format: VideoFrameFormat,
    info: &VideoStreamInfo,
) -> VideoFrameFormat {
    match requested_format {
        VideoFrameFormat::P010 if supports_p010_stream_output(info) => VideoFrameFormat::P010,
        VideoFrameFormat::P010 | VideoFrameFormat::Nv12 if supports_nv12_stream_output(info) => {
            VideoFrameFormat::Nv12
        }
        _ => VideoFrameFormat::Rgba8,
    }
}

/// Full argument list for one streaming `ffmpeg` spawn with explicit decode
/// mode, probe profile, output pixel format (`Rgba8` or `Nv12`), and bounded
/// decoder thread count (placed before `-i` so libavcodec never allocates
/// full-logical-core DPB/surface pools on high-core CPUs).
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_decode_args_for_format(
    mode: DecodeMode,
    use_hwaccel: bool,
    probe: ProbeProfile,
    output_format: VideoFrameFormat,
    decode_threads: u32,
    seek_seconds: &str,
    path: &Path,
    scale_filter: &str,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-loglevel", "error"]
        .iter()
        .map(OsString::from)
        .collect();
    // Skip hwaccel device setup for single-frame scrub previews: GPU context
    // initialization costs 80-200ms per spawn whereas software I-frame decode
    // finishes in ~15-30ms.
    if use_hwaccel && mode == DecodeMode::Playback {
        args.push("-hwaccel".into());
        args.push("auto".into());
    }
    let effective_threads = match mode {
        DecodeMode::Playback => decode_threads.max(1),
        DecodeMode::ScrubKeyframe => SCRUB_DECODE_THREADS,
    };
    args.push("-threads".into());
    args.push(effective_threads.to_string().into());
    let (probesize, analyzeduration) = match probe {
        ProbeProfile::Fast => ("512k", "500000"),
        ProbeProfile::Relaxed => ("5M", "2000000"),
    };
    args.extend(
        [
            "-noautorotate",
            "-fflags",
            "+fastseek",
            "-probesize",
            probesize,
            "-analyzeduration",
            analyzeduration,
            "-fpsprobesize",
            "0",
        ]
        .iter()
        .map(OsString::from),
    );
    if mode == DecodeMode::ScrubKeyframe {
        // `-noaccurate_seek` before `-i` with `-frames:v 1` already jumps to
        // the nearest keyframe and stops after one frame. Avoid `-skip_frame
        // nokey`, which can skip Open-GOP / HEVC CRA recovery keyframes and
        // force FFmpeg to scan forward across the file.
        args.push("-noaccurate_seek".into());
    }
    args.extend(["-ss", seek_seconds, "-i"].iter().map(OsString::from));
    args.push(path.as_os_str().to_owned());
    let (vf, pix_fmt) = match output_format {
        VideoFrameFormat::Rgba8 => (scale_filter, "rgba"),
        // NV12 / P010 keep native YUV samples (matrix, range, and 10-bit HDR
        // transfer preserved for the GPU fragment shader) and skip CPU swscale
        // YUV->RGB conversion.
        VideoFrameFormat::Nv12 => ("format=nv12", "nv12"),
        VideoFrameFormat::P010 => ("format=p010le", "p010le"),
    };
    args.extend(["-map", "0:v:0", "-vf", vf].iter().map(OsString::from));
    match mode {
        DecodeMode::Playback => {
            args.extend(["-fps_mode", "passthrough"].iter().map(OsString::from));
        }
        DecodeMode::ScrubKeyframe => {
            args.extend(["-frames:v", "1"].iter().map(OsString::from));
        }
    }
    args.extend(
        [
            "-an", "-sn", "-dn", "-f", "rawvideo", "-pix_fmt", pix_fmt, "pipe:1",
        ]
        .iter()
        .map(OsString::from),
    );
    args
}

/// Full argument list for one streaming `ffmpeg` RGBA8 spawn with explicit
/// decode mode and probe profile.
#[cfg(test)]
pub(crate) fn stream_decode_args_for_mode(
    mode: DecodeMode,
    use_hwaccel: bool,
    probe: ProbeProfile,
    seek_seconds: &str,
    path: &Path,
    scale_filter: &str,
) -> Vec<OsString> {
    stream_decode_args_for_format(
        mode,
        use_hwaccel,
        probe,
        VideoFrameFormat::Rgba8,
        HardwareProfilePref::Auto.tuning().ffmpeg_decode_threads,
        seek_seconds,
        path,
        scale_filter,
    )
}

/// Batch I (P0): full argument list for one streaming `ffmpeg` playback spawn.
/// `-hwaccel auto` is emitted only when `use_hwaccel` is set.
#[cfg(test)]
pub(crate) fn stream_decode_args(
    use_hwaccel: bool,
    seek_seconds: &str,
    path: &Path,
    scale_filter: &str,
) -> Vec<OsString> {
    stream_decode_args_for_mode(
        DecodeMode::Playback,
        use_hwaccel,
        ProbeProfile::Fast,
        seek_seconds,
        path,
        scale_filter,
    )
}

/// Reads `reader` to its end, retaining only the last `cap` bytes.
pub(crate) fn drain_tail(mut reader: impl Read, cap: usize) -> String {
    let mut tail: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 1024];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                tail.extend_from_slice(&chunk[..read]);
                if tail.len() > cap {
                    let excess = tail.len() - cap;
                    tail.drain(..excess);
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&tail).trim().to_owned()
}

/// Drains a child's stderr on a tiny thread so the pipe can never fill and
/// stall `ffmpeg`. If the thread cannot start, the pipe is dropped instead
/// (ffmpeg then just loses its diagnostics).
fn spawn_stderr_drain(stderr: ChildStderr) -> Option<JoinHandle<String>> {
    std::thread::Builder::new()
        .name(STDERR_THREAD_NAME.to_owned())
        .spawn(move || drain_tail(stderr, STDERR_TAIL_BYTES))
        .ok()
}

/// Joins a stderr drain (reader thread only) and returns the captured tail.
fn join_stderr(drain: &mut Option<JoinHandle<String>>) -> String {
    drain
        .take()
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

/// Batch I (P0): a spawn that produced zero frames is a decoder failure
/// (rather than a legitimate seek past the end) when ffmpeg exited
/// non-zero / was killed after a read failure, printed an error, or
/// failed at the very first frame of the file.
pub(crate) fn zero_frame_spawn_failed(
    exit_ok: bool,
    read_failed: bool,
    stderr_tail: &str,
    start_frame: u64,
) -> bool {
    !exit_ok || read_failed || !stderr_tail.is_empty() || start_frame == 0
}

/// Batch I (P0): decides whether a zero-frame spawn should be retried once
/// with software decoding.
pub(crate) fn should_fallback_to_software(
    use_hwaccel: bool,
    frames_from_this_spawn: u64,
    shutdown: bool,
    spawn_failed: bool,
) -> bool {
    use_hwaccel && frames_from_this_spawn == 0 && !shutdown && spawn_failed
}

fn with_stderr(message: String, stderr_tail: &str) -> String {
    if stderr_tail.is_empty() {
        message
    } else {
        format!("{message}: {stderr_tail}")
    }
}

/// Direction of the most recent requested playhead move.
/// Backward mode keeps a much larger lead-in window for repeated stepping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowMode {
    #[default]
    Forward,
    Backward,
}

fn window_margins(
    mode: WindowMode,
    max_frames: usize,
    forward_prefetch_ahead: usize,
    forward_keep_behind: usize,
) -> (usize, usize) {
    match mode {
        WindowMode::Forward => (forward_prefetch_ahead, forward_keep_behind),
        WindowMode::Backward => (1, max_frames.saturating_sub(2).max(1)),
    }
}

fn ahead_limit_for_mode(
    mode: WindowMode,
    max_frames: usize,
    forward_prefetch_ahead: usize,
    forward_keep_behind: usize,
) -> u64 {
    let (ahead, _) = window_margins(
        mode,
        max_frames,
        forward_prefetch_ahead,
        forward_keep_behind,
    );
    u64::try_from(ahead).unwrap_or(u64::MAX)
}

fn update_window_mode(shared: &mut Shared, target: u64) {
    if shared.preview_active {
        shared.window_mode = WindowMode::Forward;
        return;
    }
    if target < shared.playhead {
        let delta = shared.playhead - target;
        if delta <= BACKWARD_STEP_THRESHOLD {
            shared.window_mode = WindowMode::Backward;
        } else {
            // A general backward jump (seekbar click, -5s arrow, loop wrap)
            // should restart directly at `target` and immediately prefetch
            // forward instead of starving ahead_limit to 1.
            shared.window_mode = WindowMode::Forward;
        }
    } else if target > shared.playhead {
        shared.window_mode = WindowMode::Forward;
    }
}

/// Bounded lead-in used only when consecutive backward stepping misses the
/// left edge of the cached window. Keeps restart latency within a single GOP.
pub(crate) fn backward_restart_lead_in(keep_behind: usize, frame_bytes: usize) -> usize {
    let cap = if frame_bytes > HD_FRAME_BYTES {
        MAX_BACKWARD_LEAD_IN_UHD
    } else {
        MAX_BACKWARD_LEAD_IN_HD
    };
    keep_behind.min(cap)
}

/// Window size and margins derived from the hardware budget and profile cap.
pub(crate) fn compute_window(
    profile: HardwareProfilePref,
    frame_bytes: usize,
) -> Result<(usize, usize)> {
    if frame_bytes == 0 {
        return Err(MediaError::Config(
            "streaming window: frame byte size must be greater than 0".into(),
        ));
    }
    let tuning = profile.tuning();
    let budget = resolve_budget_bytes(profile, None);
    let budgeted = budget / frame_bytes;
    let (min_frames, min_margin) = if frame_bytes > HD_FRAME_BYTES {
        (MIN_WINDOW_FRAMES_UHD, MIN_WINDOW_MARGIN_UHD)
    } else {
        (MIN_WINDOW_FRAMES, MIN_WINDOW_MARGIN)
    };
    let upper = tuning.video_max_window_frames.max(min_frames);
    let max_frames = budgeted.clamp(min_frames, upper);
    let margin = (max_frames / 2).max(min_margin);
    Ok((max_frames, margin))
}

/// Integer `pts_ns` for `frame_index` at the stream's rational fps.
pub(crate) fn frame_pts_ns(frame_ns: u64, frame_index: u64) -> u64 {
    u64::try_from(u128::from(frame_index) * u128::from(frame_ns)).unwrap_or(u64::MAX)
}

/// `-ss` argument for a restart at `frame_index`, formatted with integer
/// arithmetic only (microsecond precision). Truncating to whole seconds
/// would decode from the preceding second boundary and mislabel the first
/// frame produced after the restart.
pub(crate) fn seek_time_arg(frame_ns: u64, frame_index: u64) -> String {
    let ns = frame_pts_ns(frame_ns, frame_index);
    format!("{}.{:06}", ns / NS_PER_SECOND, (ns % NS_PER_SECOND) / 1_000)
}

/// True when the reader may decode another frame: the next frame is still
/// inside the prefetch watermark ahead of the playhead and the bounded
/// window is not full.
pub(crate) fn reader_can_decode(
    next_frame: u64,
    playhead: u64,
    ahead_limit: u64,
    buffered_len: usize,
    max_frames: usize,
) -> bool {
    next_frame <= playhead.saturating_add(ahead_limit) && buffered_len < max_frames
}

/// True when the reader must park on the condvar instead of decoding:
/// exactly the complement of [`reader_can_decode`]. Parking (rather than
/// spinning) is what keeps a paused / idle session at ~0% CPU.
pub(crate) fn reader_should_park(
    next_frame: u64,
    playhead: u64,
    ahead_limit: u64,
    buffered_len: usize,
    max_frames: usize,
) -> bool {
    !reader_can_decode(next_frame, playhead, ahead_limit, buffered_len, max_frames)
}

/// Only the initial frame and the frame currently requested by the UI need
/// a repaint notification. Prefetching frames ahead must not flood the UI
/// while playback is paused and the reader is filling its window.
fn should_notify_frame(frame_index: u64, playhead: u64) -> bool {
    frame_index == 0 || frame_index == playhead
}

/// True when a miss for `target` cannot be satisfied by forward decoding
/// from `next_frame` and therefore needs a child restart: the target is
/// behind the decoder head, or it lies beyond the prefetch watermark.
pub(crate) fn needs_seek(target: u64, next_frame: u64, prefetch_ahead: usize) -> bool {
    if target < next_frame {
        return true;
    }
    let ahead = u64::try_from(prefetch_ahead).unwrap_or(u64::MAX);
    target.saturating_sub(next_frame) > ahead
}

/// Restart decode-start frame for a seek to `target` while the decoder
/// head is at `next_frame`.
/// - General seeks (`WindowMode::Forward`, including backward jumps such as
///   seekbar clicks or arrow-key rewinds) restart **directly at `target`**
///   (`lead_in = 0`) so FFmpeg decodes the minimum frames up to `target`
///   without crossing extra preceding GOPs.
/// - Consecutive backward stepping (`WindowMode::Backward`) restarts a
///   bounded number of frames early (capped by [`backward_restart_lead_in`])
///   so subsequent backward steps become O(1) cache hits without decoding
///   dozens of unnecessary frames.
///
/// Integer frame indexing only — no floating-point seek (AGENTS.md invariant 3).
#[cfg(test)]
pub(crate) fn restart_start_frame(
    target: u64,
    _next_frame: u64,
    keep_behind: usize,
    mode: WindowMode,
) -> u64 {
    restart_start_frame_for_budget(target, keep_behind, HD_FRAME_BYTES, mode)
}

pub(crate) fn restart_start_frame_for_budget(
    target: u64,
    keep_behind: usize,
    frame_bytes: usize,
    mode: WindowMode,
) -> u64 {
    match mode {
        WindowMode::Backward => {
            let lead_in = backward_restart_lead_in(keep_behind, frame_bytes);
            target.saturating_sub(u64::try_from(lead_in).unwrap_or(u64::MAX))
        }
        WindowMode::Forward => target,
    }
}

/// Evicts buffered frames that fell behind the keep-behind horizon, then
/// enforces the hard window cap by dropping the oldest frames. At least
/// one frame is kept against the horizon rule so a lone buffered frame is
/// never discarded while the playhead sits behind it.
pub(crate) fn evict_stale_frames(
    frames: &mut BTreeMap<u64, Arc<DecodedVideoFrame>>,
    playhead: u64,
    keep_behind: usize,
    max_frames: usize,
) -> Vec<Arc<DecodedVideoFrame>> {
    let mut evicted = Vec::new();
    let horizon = playhead.saturating_sub(u64::try_from(keep_behind).unwrap_or(u64::MAX));
    while frames.len() > 1 {
        let Some((&first, _)) = frames.iter().next() else {
            break;
        };
        if first >= horizon {
            break;
        }
        if let Some(frame) = frames.remove(&first) {
            evicted.push(frame);
        }
    }
    while frames.len() > max_frames {
        let Some((&first, _)) = frames.iter().next() else {
            break;
        };
        if let Some(frame) = frames.remove(&first) {
            evicted.push(frame);
        }
    }
    evicted
}

fn evict_stale_frames_in_mode(
    frames: &mut BTreeMap<u64, Arc<DecodedVideoFrame>>,
    playhead: u64,
    keep_behind: usize,
    max_frames: usize,
    mode: WindowMode,
) -> Vec<Arc<DecodedVideoFrame>> {
    if mode == WindowMode::Forward {
        return evict_stale_frames(frames, playhead, keep_behind, max_frames);
    }
    // Disable the forward cap pass first; backward mode needs to preserve
    // the keep-behind history and discard excess frames ahead instead.
    let mut evicted = evict_stale_frames(frames, playhead, keep_behind, usize::MAX);
    while frames.len() > max_frames {
        let evict_key = frames
            .keys()
            .next_back()
            .copied()
            .filter(|key| *key > playhead)
            .or_else(|| frames.keys().next().copied());
        let Some(key) = evict_key else {
            break;
        };
        if let Some(frame) = frames.remove(&key) {
            evicted.push(frame);
        }
    }
    evicted
}
fn pool_limit(live_frames: usize, max_frames: usize, max_free_buffers: usize) -> usize {
    let cap = max_free_buffers.max(1);
    let floor = cap.min(2);
    max_frames.saturating_sub(live_frames).clamp(floor, cap)
}

fn return_raw_buffer(
    mut buffer: Vec<u8>,
    free_buffers: &mut Vec<Vec<u8>>,
    live_frames: usize,
    max_frames: usize,
    max_free_buffers: usize,
    frame_bytes: usize,
) {
    buffer.clear();
    let limit = pool_limit(live_frames, max_frames, max_free_buffers);
    if free_buffers.len() < limit && buffer.capacity() >= frame_bytes {
        free_buffers.push(buffer);
    }
}

fn reclaim_frame(
    frame: Arc<DecodedVideoFrame>,
    free_buffers: &mut Vec<Vec<u8>>,
    live_frames: usize,
    max_frames: usize,
    max_free_buffers: usize,
    frame_bytes: usize,
) {
    let Ok(mut frame) = Arc::try_unwrap(frame) else {
        // The UI still displays this frame; its buffer cannot be reused yet.
        return;
    };
    let buffer = std::mem::take(&mut frame.rgba8);
    return_raw_buffer(
        buffer,
        free_buffers,
        live_frames,
        max_frames,
        max_free_buffers,
        frame_bytes,
    );
}

fn reclaim_frames(shared: &mut Shared, evicted: Vec<Arc<DecodedVideoFrame>>, max_frames: usize) {
    let frame_bytes = shared.frame_bytes;
    let max_free = shared.max_free_buffers;
    let live_frames = shared.frames.len();
    for frame in evicted {
        reclaim_frame(
            frame,
            &mut shared.free_buffers,
            live_frames,
            max_frames,
            max_free,
            frame_bytes,
        );
    }
}

fn clear_frames(shared: &mut Shared, max_frames: usize) {
    let evicted = std::mem::take(&mut shared.frames).into_values().collect();
    reclaim_frames(shared, evicted, max_frames);
}

fn clear_loop_head(shared: &mut Shared, max_frames: usize) {
    let evicted = std::mem::take(&mut shared.loop_head)
        .into_values()
        .collect();
    reclaim_frames(shared, evicted, max_frames);
}

fn install_preview_frame(
    shared: &mut Shared,
    generation: u64,
    frame: Arc<DecodedVideoFrame>,
    max_frames: usize,
) {
    let previous = shared.preview_frame.replace((generation, frame));
    if let Some((_, previous)) = previous {
        let frame_bytes = shared.frame_bytes;
        let max_free = shared.max_free_buffers;
        let live_frames = shared.frames.len();
        reclaim_frame(
            previous,
            &mut shared.free_buffers,
            live_frames,
            max_frames,
            max_free,
            frame_bytes,
        );
    }
}

fn clear_preview_frame(shared: &mut Shared, max_frames: usize) {
    let previous = shared.preview_frame.take();
    if let Some((_, frame)) = previous {
        let frame_bytes = shared.frame_bytes;
        let max_free = shared.max_free_buffers;
        let live_frames = shared.frames.len();
        reclaim_frame(
            frame,
            &mut shared.free_buffers,
            live_frames,
            max_frames,
            max_free,
            frame_bytes,
        );
    }
}

/// Whole-state shared between the UI thread and the reader thread.
struct Shared {
    frames: BTreeMap<u64, Arc<DecodedVideoFrame>>,
    /// Pre-decoded frames starting from frame 0, warmed in the background as
    /// soon as the forward decoder hits EOF so loop wrap-around is seamless
    /// with zero ffmpeg restart hitch.
    loop_head: BTreeMap<u64, Arc<DecodedVideoFrame>>,
    /// Whether seamless loop pre-warming is enabled for this session.
    loop_enabled: bool,
    /// True while the reader has reached EOF and is pre-decoding frames
    /// `0..prefetch_ahead` into `loop_head` ahead of the playhead wrapping.
    loop_prefetching: bool,
    /// Direction-aware window margins and reusable frame allocations.
    window_mode: WindowMode,
    free_buffers: Vec<Vec<u8>>,
    max_free_buffers: usize,
    frame_bytes: usize,
    /// Whether the UI is actively scrubbing and wants fast keyframe previews.
    preview_active: bool,
    /// Latest decoded frame retained for a live scrub preview. The
    /// generation lets a restarted decoder supersede an older preview.
    preview_frame: Option<(u64, Arc<DecodedVideoFrame>)>,
    /// Latest frame index the UI asked for.
    playhead: u64,
    /// Next frame index the decoder should produce.
    next_frame: u64,
    /// Incremented on every decoder restart (kill + `-ss` relaunch).
    generation: u64,
    shutdown: bool,
    error: Option<String>,
    pending_seek: Option<u64>,
    /// True once the UI thread preemptively killed `child` for a seek/scrub
    /// transition so the reader suppresses partial-read errors and skips
    /// false software fallback.
    killed_for_seek: bool,
    /// Mode and spawn timestamp of the currently running `child`, used to
    /// decide immediate vs briefly-coalesced preemption during scrubbing.
    active_decode_mode: DecodeMode,
    /// True only while a `DecodeMode::Playback` child is live and capable of
    /// producing exact frames into `frames`. When false, any cache miss in
    /// `request_frame` must schedule `pending_seek` so the reader can never
    /// remain parked while the UI waits.
    decoder_running: bool,
    child_spawned_at: Option<Instant>,
    /// The live `ffmpeg` child, when one has been spawned. Ownership
    /// lives here (not in the reader thread's locals) so `Drop` and
    /// `request_frame` can kill it nonblockingly even while the reader is
    /// blocked in `read_exact_frame`. Killing closes the pipe; the reader
    /// then takes ownership and performs the blocking wait off the UI thread.
    child: Option<Child>,
    /// Lock-free cancel flag checked by an in-process FFI decoder during
    /// accurate-seek pre-roll discards so rapid seeks preempt within 1 frame.
    ffi_cancel: Arc<AtomicBool>,
}

/// Decides whether a new seek should kill the currently running `ffmpeg` child
/// in place. Non-scrub seeks always preempt immediately; during scrubbing, a
/// running playback child is preempted immediately while a fast keyframe
/// preview gets a brief window (`SCRUB_PREEMPT_DELAY`) to complete unless it
/// is taking too long.
pub(crate) fn should_preempt_running_child(
    preview_active: bool,
    active_mode: DecodeMode,
    spawned_at: Option<Instant>,
    now: Instant,
) -> bool {
    if !preview_active {
        return true;
    }
    if active_mode != DecodeMode::ScrubKeyframe {
        return true;
    }
    spawned_at.is_none_or(|started| now.saturating_duration_since(started) >= SCRUB_PREEMPT_DELAY)
}

/// Nonblockingly kills `shared.child` in place if present and signals the FFI
/// seek-cancel flag so both process and FFI backends preempt promptly.
fn preempt_running_child(shared: &mut Shared) {
    shared.ffi_cancel.store(true, Ordering::Relaxed);
    if let Some(child) = shared.child.as_mut() {
        let _ = child.kill();
        shared.killed_for_seek = true;
    }
}

fn lock_shared(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Takes the live child out of `Shared`, if any. The caller owns the
/// returned child and is responsible for killing / waiting it. Taking
/// (rather than borrowing) makes concurrent takes safe: at most one
/// caller ever owns a given child.
fn take_child(shared: &Mutex<Shared>) -> Option<Child> {
    lock_shared(shared).child.take()
}

/// Kills `child` and waits for it on the calling thread. Used only
/// off the UI thread (the reader thread), where a blocking `wait` is acceptable.
/// Kill/wait errors are expected when
/// the child has already exited, so they are intentionally ignored;
/// the child is dead either way and no orphan can remain.
fn kill_and_wait(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Advances the playhead and evicts stale frames. Eviction runs on
/// every playhead move (not only on frame insertion) so a forward
/// jump immediately drops frames behind the keep-behind horizon.
fn advance_playhead(
    shared: &mut Shared,
    playhead: u64,
    forward_keep_behind: usize,
    max_frames: usize,
) {
    update_window_mode(shared, playhead);
    shared.playhead = playhead;
    let keep_behind = window_margins(
        shared.window_mode,
        max_frames,
        forward_keep_behind,
        forward_keep_behind,
    )
    .1;
    let mode = shared.window_mode;
    let evicted =
        evict_stale_frames_in_mode(&mut shared.frames, playhead, keep_behind, max_frames, mode);
    reclaim_frames(shared, evicted, max_frames);
}

/// Outcome of resolving a nonblocking frame request against the
/// buffered window.
enum RequestResolution {
    /// A buffered frame (exact hit, or the nearest earlier frame for
    /// a near-forward miss) may be returned immediately.
    Buffered(Arc<DecodedVideoFrame>),
    /// A seek is required: the caller must record `pending_seek`
    /// and return `None` so the UI holds / resyncs its clock.
    Seek,
    /// Near-forward miss with nothing usable buffered yet: wait for
    /// the reader to decode forward; no seek is scheduled.
    Wait,
}

/// Pure seek-vs-wait decision for `request_frame`, evaluated in
/// precedence order: exact buffered hit first; then a seek decision
/// (which must never fall back to a stale nearest-earlier frame);
/// only a near-forward miss may return the nearest earlier frame.
fn resolve_request(
    frames: &BTreeMap<u64, Arc<DecodedVideoFrame>>,
    target: u64,
    next_frame: u64,
    prefetch_ahead: usize,
) -> RequestResolution {
    if let Some(frame) = frames.get(&target) {
        return RequestResolution::Buffered(frame.clone());
    }
    if needs_seek(target, next_frame, prefetch_ahead) {
        return RequestResolution::Seek;
    }
    // Near-forward only (target >= next_frame and within the
    // prefetch watermark): the nearest earlier buffered frame is a
    // usable approximation and no child restart is needed.
    if let Some((&nearest, frame)) = frames.range(..target).next_back() {
        let ahead = u64::try_from(prefetch_ahead).unwrap_or(u64::MAX);
        if target - nearest <= ahead {
            return RequestResolution::Buffered(frame.clone());
        }
    }
    RequestResolution::Wait
}

/// Batch F (P0-3): explicit swscale conversion for the rawvideo RGBA pipe.
/// Without it, untagged HD/4K streams are converted with swscale's BT.601
/// default and TV/PC range is implicit (AGENTS.md invariant 4). Output is
/// always full-range RGBA.
pub(crate) fn rgba_scale_filter(color: &VideoColorInfo) -> String {
    let matrix = match color.matrix {
        ColorMatrix::Bt709 => "bt709",
        ColorMatrix::Bt601 => "bt601",
        ColorMatrix::Bt2020 => "bt2020",
    };
    let range = match color.range {
        ColorRange::Tv => "tv",
        ColorRange::Pc => "pc",
    };
    format!("scale=in_color_matrix={matrix}:in_range={range}:out_range=pc,format=rgba")
}

/// Result of reading exactly one frame from the child's stdout.
enum FrameRead {
    Complete,
    /// Clean end of the decoded stream (zero bytes at a frame boundary).
    Eof,
    Failed(String),
}

/// Reads exactly `frame_bytes` into `buf` (cleared first).
///
/// Batch F (P1-7): the buffer is filled through `Read::take` +
/// `read_to_end` into reserved capacity, so the 33 MB-per-4K-frame
/// `vec![0; n]` zero-fill is gone (safe Rust; std handles the
/// uninitialised spare capacity). `Interrupted` is retried by std.
fn read_exact_frame_into(
    reader: &mut impl Read,
    buf: &mut Vec<u8>,
    frame_bytes: usize,
) -> FrameRead {
    buf.clear();
    buf.reserve_exact(frame_bytes);
    let limit = u64::try_from(frame_bytes).unwrap_or(u64::MAX);
    match reader.take(limit).read_to_end(buf) {
        Ok(_) if buf.len() == frame_bytes => FrameRead::Complete,
        Ok(_) if buf.is_empty() => FrameRead::Eof,
        Ok(_) => FrameRead::Failed(format!(
            "ffmpeg stream ended mid-frame ({} of {frame_bytes} bytes)",
            buf.len()
        )),
        Err(error) => FrameRead::Failed(format!("failed to read video frame: {error}")),
    }
}

/// Takes a reusable allocation from the bounded pool before allocating a
/// new reserved buffer, then reads one complete frame without zero-fill.
fn read_exact_frame(
    reader: &mut impl Read,
    shared: &Mutex<Shared>,
    frame_bytes: usize,
) -> (FrameRead, Vec<u8>) {
    let mut buf = {
        let mut guard = lock_shared(shared);
        guard
            .free_buffers
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(frame_bytes))
    };
    let status = read_exact_frame_into(reader, &mut buf, frame_bytes);
    (status, buf)
}

/// A persistent streaming video session backed by either an in-process FFmpeg
/// LGPL FFI decoder (zero child process, zero pipe copy) or a fallback
/// long-lived `ffmpeg` child process.
pub struct StreamingVideoSession {
    info: VideoStreamInfo,
    color: VideoColorInfo,
    output_format: VideoFrameFormat,
    session_id: SessionId,
    /// Shared FFI runtime when this session runs via direct LGPL FFI.
    ffi_api: Option<Arc<FfmpegFfiApi>>,
    /// `ffmpeg` executable path when available (used by process fallback and
    /// external export tools).
    ffmpeg: PathBuf,
    media_path: PathBuf,
    max_frames: usize,
    prefetch_ahead: usize,
    keep_behind: usize,
    shared: Arc<Mutex<Shared>>,
    /// Kept outside the mutex so `Condvar::wait(guard)` can move the guard
    /// while borrowing the condvar.
    child_cond: Arc<Condvar>,
    reader: Option<JoinHandle<()>>,
}

impl StreamingVideoSession {
    /// Validates the inputs, computes the bounded window, and spawns the
    /// reader thread. `frame_ready` fires (from the reader thread) whenever
    /// frame 0 or the requested playhead enters the window, so the UI can
    /// pull it with [`Self::request_frame`] without polling. Prefetch-only
    /// frames do not cause repaint storms.
    ///
    /// Compatibility wrapper: delegates to [`Self::open_with_session`]
    /// with `SessionId::new(0)`.
    pub fn open(
        toolchain: FfmpegToolchain,
        path: PathBuf,
        info: VideoStreamInfo,
        profile: HardwareProfilePref,
        frame_ready: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        Self::open_with_session(
            toolchain,
            path,
            info,
            profile,
            SessionId::new(0),
            frame_ready,
        )
    }

    /// Like [`Self::open`], but every decoded frame is stamped with the
    /// caller-supplied `session_id` so stale generations can be
    /// discarded by the UI layer (AGENTS.md invariant 7).
    pub fn open_with_session(
        toolchain: FfmpegToolchain,
        path: PathBuf,
        info: VideoStreamInfo,
        profile: HardwareProfilePref,
        session_id: SessionId,
        frame_ready: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        let color = VideoColorInfo::resolve_for_dimensions(info.width, info.height);
        Self::open_with_session_and_color(
            toolchain,
            path,
            info,
            color,
            profile,
            session_id,
            frame_ready,
        )
    }

    /// Batch F (P0-3): like [`Self::open_with_session`], with the probed
    /// color metadata driving an explicit YUV->RGB matrix / range
    /// ([`rgba_scale_filter`]). `open_with_session` falls back to the
    /// resolution-based default.
    pub fn open_with_session_and_color(
        toolchain: FfmpegToolchain,
        path: PathBuf,
        info: VideoStreamInfo,
        color: VideoColorInfo,
        profile: HardwareProfilePref,
        session_id: SessionId,
        frame_ready: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        Self::open_with_session_color_and_format(
            toolchain,
            path,
            info,
            color,
            VideoFrameFormat::Rgba8,
            profile,
            session_id,
            frame_ready,
        )
    }

    /// Opens a streaming session with an explicit output pixel format
    /// (`VideoFrameFormat::Nv12` for low-RAM GPU shader rendering, or
    /// `VideoFrameFormat::Rgba8` for alpha / software fallback).
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_session_color_and_format(
        toolchain: FfmpegToolchain,
        path: PathBuf,
        info: VideoStreamInfo,
        color: VideoColorInfo,
        requested_format: VideoFrameFormat,
        profile: HardwareProfilePref,
        session_id: SessionId,
        frame_ready: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(MediaError::Config(
                "streaming session: file path must not be empty".into(),
            ));
        }
        let output_format = resolve_stream_output_format(requested_format, &info);
        let frame_bytes = match output_format {
            VideoFrameFormat::Nv12 => nv12_byte_len(info.width, info.height)?,
            VideoFrameFormat::P010 => p010_byte_len(info.width, info.height)?,
            VideoFrameFormat::Rgba8 => (info.width as usize)
                .checked_mul(info.height as usize)
                .and_then(|bytes| bytes.checked_mul(4))
                .ok_or_else(|| {
                    MediaError::Config(format!(
                        "streaming session: {}x{} overflows the RGBA8 frame size",
                        info.width, info.height
                    ))
                })?,
        };
        let tuning = profile.tuning();
        let (max_frames, margin) = compute_window(profile, frame_bytes)?;
        let use_hwaccel = initial_use_hwaccel(profile);
        let child_cond = Arc::new(Condvar::new());
        let shared = Arc::new(Mutex::new(Shared {
            frames: BTreeMap::new(),
            loop_head: BTreeMap::new(),
            loop_enabled: true,
            loop_prefetching: false,
            window_mode: WindowMode::Forward,
            free_buffers: Vec::new(),
            max_free_buffers: if frame_bytes > HD_FRAME_BYTES {
                tuning.video_max_free_buffers.min(1)
            } else {
                tuning.video_max_free_buffers
            },
            frame_bytes,
            preview_frame: None,
            preview_active: false,
            playhead: 0,
            next_frame: 0,
            generation: 0,
            shutdown: false,
            error: None,
            pending_seek: None,
            killed_for_seek: false,
            active_decode_mode: DecodeMode::Playback,
            decoder_running: false,
            child_spawned_at: None,
            child: None,
            ffi_cancel: Arc::new(AtomicBool::new(false)),
        }));
        let info_for_reader = info.clone();
        let color_for_session = color;
        let ffmpeg_for_session = toolchain.ffmpeg.clone();
        let media_path = path.clone();
        let reader = std::thread::Builder::new()
            .name(READER_THREAD_NAME.to_owned())
            .spawn({
                let shared = Arc::clone(&shared);
                let child_cond = Arc::clone(&child_cond);
                move || {
                    reader_loop(
                        shared,
                        child_cond,
                        ReaderConfig {
                            ffmpeg: toolchain.ffmpeg,
                            path,
                            info: info_for_reader,
                            color,
                            output_format,
                            session_id,
                            frame_bytes,
                            max_frames,
                            prefetch_ahead: margin,
                            keep_behind: margin,
                            max_loop_head_frames: tuning.video_max_loop_head_frames,
                            decode_threads: tuning.ffmpeg_decode_threads,
                            use_hwaccel,
                            frame_ready,
                        },
                    );
                }
            })
            .map_err(|error| {
                MediaError::External(format!(
                    "streaming session: failed to start the reader thread: {error}"
                ))
            })?;
        Ok(Self {
            info,
            color: color_for_session,
            output_format,
            session_id,
            ffi_api: None,
            ffmpeg: ffmpeg_for_session,
            media_path,
            max_frames,
            prefetch_ahead: margin,
            keep_behind: margin,
            shared,
            child_cond,
            reader: Some(reader),
        })
    }

    /// Opens an in-process streaming session directly over FFmpeg LGPL shared
    /// libraries (`avformat`/`avcodec`/`avutil`/`swscale`).
    ///
    /// Opens the decoder synchronously (intended to be called from the video
    /// worker thread) so any codec/format incompatibility returns `Err`
    /// immediately and lets [`Self::open_auto`] fall back to the CLI backend.
    /// Each session owns an independent [`FfmpegFfiDecoder`], so multiple
    /// sessions can run concurrently for side-by-side AB comparison.
    #[allow(clippy::too_many_arguments)]
    pub fn open_with_ffi(
        ffi_api: Arc<FfmpegFfiApi>,
        fallback_ffmpeg: Option<PathBuf>,
        path: PathBuf,
        requested_format: VideoFrameFormat,
        profile: HardwareProfilePref,
        session_id: SessionId,
        frame_ready: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(MediaError::Config(
                "streaming session: file path must not be empty".into(),
            ));
        }
        let (probed_info, probed_color) = ffi_api.probe_stream_fast_with_color(&path)?;
        let output_format = resolve_stream_output_format(requested_format, &probed_info);
        let tuning = profile.tuning();
        let decoder = FfmpegFfiDecoder::open(
            Arc::clone(&ffi_api),
            &path,
            output_format,
            tuning.ffmpeg_decode_threads,
        )?;
        let info = decoder.info().clone();
        let color = *decoder.color_info();
        // Keep the probed rotation/color fallback if decoder metadata matched.
        let _ = (probed_info, probed_color);
        let frame_bytes = match output_format {
            VideoFrameFormat::Nv12 => nv12_byte_len(info.width, info.height)?,
            VideoFrameFormat::P010 => p010_byte_len(info.width, info.height)?,
            VideoFrameFormat::Rgba8 => (info.width as usize)
                .checked_mul(info.height as usize)
                .and_then(|bytes| bytes.checked_mul(4))
                .ok_or_else(|| {
                    MediaError::Config(format!(
                        "streaming session: {}x{} overflows the RGBA8 frame size",
                        info.width, info.height
                    ))
                })?,
        };
        let (max_frames, margin) = compute_window(profile, frame_bytes)?;
        let child_cond = Arc::new(Condvar::new());
        let ffi_cancel = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(Shared {
            frames: BTreeMap::new(),
            loop_head: BTreeMap::new(),
            loop_enabled: true,
            loop_prefetching: false,
            window_mode: WindowMode::Forward,
            free_buffers: Vec::new(),
            max_free_buffers: if frame_bytes > HD_FRAME_BYTES {
                tuning.video_max_free_buffers.min(1)
            } else {
                tuning.video_max_free_buffers
            },
            frame_bytes,
            preview_frame: None,
            preview_active: false,
            playhead: 0,
            next_frame: 0,
            generation: 0,
            shutdown: false,
            error: None,
            pending_seek: None,
            killed_for_seek: false,
            active_decode_mode: DecodeMode::Playback,
            decoder_running: true,
            child_spawned_at: None,
            child: None,
            ffi_cancel: Arc::clone(&ffi_cancel),
        }));
        let info_for_reader = info.clone();
        let media_path = path.clone();
        let reader = std::thread::Builder::new()
            .name(READER_THREAD_NAME.to_owned())
            .spawn({
                let shared = Arc::clone(&shared);
                let child_cond = Arc::clone(&child_cond);
                move || {
                    ffi_reader_loop(
                        shared,
                        child_cond,
                        ffi_cancel,
                        decoder,
                        FfiReaderConfig {
                            info: info_for_reader,
                            output_format,
                            session_id,
                            frame_bytes,
                            max_frames,
                            prefetch_ahead: margin,
                            keep_behind: margin,
                            max_loop_head_frames: tuning.video_max_loop_head_frames,
                            frame_ready,
                        },
                    );
                }
            })
            .map_err(|error| {
                MediaError::External(format!(
                    "streaming session: failed to start FFI reader thread: {error}"
                ))
            })?;
        Ok(Self {
            info,
            color,
            output_format,
            session_id,
            ffi_api: Some(ffi_api),
            ffmpeg: fallback_ffmpeg.unwrap_or_default(),
            media_path,
            max_frames,
            prefetch_ahead: margin,
            keep_behind: margin,
            shared,
            child_cond,
            reader: Some(reader),
        })
    }

    /// True when this session decodes directly via FFmpeg LGPL shared libraries.
    pub fn is_ffi_backed(&self) -> bool {
        self.ffi_api.is_some()
    }

    /// Stable backend identifier (`"ffmpeg-ffi"` or `"ffmpeg-process"`).
    pub fn backend_id(&self) -> &'static str {
        if self.ffi_api.is_some() {
            "ffmpeg-ffi"
        } else {
            "ffmpeg-process"
        }
    }

    /// Loaded FFmpeg FFI runtime handle when this session uses direct FFI.
    pub fn ffi_api(&self) -> Option<&Arc<FfmpegFfiApi>> {
        self.ffi_api.as_ref()
    }

    /// Output pixel format produced by this streaming session (`Nv12` or `Rgba8`).
    pub fn output_format(&self) -> VideoFrameFormat {
        self.output_format
    }

    /// Releases pooled scratch buffers, idle `loop_head` frames, and distant
    /// buffered frames on window minimize or prolonged pause while preserving
    /// `[playhead - 2 ..= playhead + 2]` for instant +/-1 frame stepping.
    pub fn trim_idle_buffers(&self) {
        let mut guard = lock_shared(&self.shared);
        guard.free_buffers.clear();
        guard.free_buffers.shrink_to_fit();
        if !guard.loop_prefetching {
            guard.loop_head.clear();
        }
        if guard.frames.len() > 5 && guard.pending_seek.is_none() {
            let playhead = guard.playhead;
            let min_keep = playhead.saturating_sub(2);
            let max_keep = playhead.saturating_add(2);
            guard
                .frames
                .retain(|&idx, _| idx >= min_keep && idx <= max_keep);
            if let Some(&last_kept) = guard.frames.keys().next_back() {
                // Keep `next_frame` coherent if we trimmed ahead of the playhead.
                if guard.next_frame > last_kept.saturating_add(1) {
                    guard.next_frame = last_kept.saturating_add(1);
                    guard.decoder_running = false;
                }
            }
        }
    }

    /// Stream metadata the session was opened with.
    pub fn info(&self) -> &VideoStreamInfo {
        &self.info
    }

    /// Probed color metadata used for explicit YUV->RGB conversions.
    pub fn color_info(&self) -> &VideoColorInfo {
        &self.color
    }

    /// Session generation stamped onto every decoded frame.
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// `ffmpeg` executable this session decodes with.
    pub fn ffmpeg_path(&self) -> &Path {
        &self.ffmpeg
    }

    /// Media file this session decodes.
    pub fn media_path(&self) -> &Path {
        &self.media_path
    }

    /// Bounded window size in frames.
    pub fn max_frames(&self) -> usize {
        self.max_frames
    }

    /// Frames kept behind the playhead before eviction.
    pub fn keep_behind(&self) -> usize {
        self.keep_behind
    }

    /// Number of frames currently buffered.
    pub fn buffered_frames(&self) -> usize {
        lock_shared(&self.shared).frames.len()
    }

    /// Latest frame index requested through [`Self::request_frame`].
    pub fn playhead(&self) -> u64 {
        lock_shared(&self.shared).playhead
    }

    /// Restart generation of the underlying decoder child.
    pub fn generation(&self) -> u64 {
        lock_shared(&self.shared).generation
    }

    /// Most recent decode/spawn error recorded by the reader thread.
    pub fn latest_error(&self) -> Option<String> {
        lock_shared(&self.shared).error.clone()
    }

    /// Latest decoded frame, including the retained live-scrub preview.
    /// The UI uses this only while `scrubber_dragging` is active.
    pub fn latest_stream_frame(&self) -> Option<Arc<DecodedVideoFrame>> {
        let guard = lock_shared(&self.shared);
        guard
            .preview_frame
            .as_ref()
            .map(|(_, frame)| Arc::clone(frame))
            .or_else(|| guard.frames.values().next_back().cloned())
    }

    /// Enables or disables seamless loop pre-warming at EOF.
    pub fn set_loop_enabled(&self, enabled: bool) {
        {
            let mut guard = lock_shared(&self.shared);
            guard.loop_enabled = enabled;
            if !enabled && guard.loop_prefetching {
                clear_loop_head(&mut guard, self.max_frames);
                guard.loop_prefetching = false;
            }
        }
        self.child_cond.notify_all();
    }

    /// Enables live decoded-frame notifications for the duration of a scrub.
    pub fn begin_stream_preview(&self) {
        lock_shared(&self.shared).preview_active = true;
    }

    /// Drops the retained preview when scrubbing ends so exact-frame
    /// gating resumes without displaying an older decoder generation.
    /// Any in-flight keyframe preview child is preempted immediately so the
    /// final exact-seek playback stream starts without waiting.
    pub fn clear_stream_preview(&self) {
        {
            let mut guard = lock_shared(&self.shared);
            guard.preview_active = false;
            clear_preview_frame(&mut guard, self.max_frames);
            if guard.active_decode_mode == DecodeMode::ScrubKeyframe || guard.pending_seek.is_some()
            {
                preempt_running_child(&mut guard);
            }
        }
        self.child_cond.notify_all();
    }

    /// Atomically ends a scrubber drag and commits an exact playback seek to
    /// `frame_index` under a single lock.
    ///
    /// Returns an exact cached frame immediately only if a live `Playback`
    /// decoder already holds it with no restart pending; otherwise it
    /// unconditionally clears `preview_active`, preempts any in-flight scrub
    /// child, schedules `pending_seek = Some(frame_index)` in `Forward` mode,
    /// and wakes the reader so playback resumes without any race window.
    pub fn finish_scrub_seek(&self, frame_index: u64) -> Option<Arc<DecodedVideoFrame>> {
        let result = {
            let mut guard = lock_shared(&self.shared);
            guard.preview_active = false;
            guard.loop_prefetching = false;
            clear_loop_head(&mut guard, self.max_frames);
            clear_preview_frame(&mut guard, self.max_frames);
            guard.window_mode = WindowMode::Forward;
            guard.playhead = frame_index;
            let evicted = evict_stale_frames_in_mode(
                &mut guard.frames,
                frame_index,
                self.keep_behind,
                self.max_frames,
                WindowMode::Forward,
            );
            reclaim_frames(&mut guard, evicted, self.max_frames);
            if guard.decoder_running
                && guard.active_decode_mode == DecodeMode::Playback
                && guard.pending_seek.is_none()
            {
                if let Some(frame) = guard.frames.get(&frame_index) {
                    Some(Arc::clone(frame))
                } else {
                    guard.pending_seek = Some(frame_index);
                    preempt_running_child(&mut guard);
                    None
                }
            } else {
                guard.pending_seek = Some(frame_index);
                preempt_running_child(&mut guard);
                None
            }
        };
        self.child_cond.notify_all();
        result
    }

    /// Nonblocking frame request (UI thread).
    ///
    /// Updates the playhead, then:
    /// - buffered hit: returns the frame immediately;
    /// - near-forward miss (within `prefetch_ahead`): returns the nearest
    ///   buffered earlier frame, or `None`, without restarting the child;
    /// - backward / out-of-window / large seek: records a pending seek,
    ///   preempts the running child nonblockingly (subject to scrub
    ///   coalescing), and wakes the reader to relaunch immediately with a
    ///   fast `-ss` before `-i`. The frame arrives later through `frame_ready`.
    pub fn request_frame(&self, frame_index: u64) -> Option<Arc<DecodedVideoFrame>> {
        // Compute the result under the lock, then always notify: even a
        // buffered hit advances the playhead, which may un-park the reader
        // (its watermark is playhead-relative). Returning before the
        // notify would leave a parked reader asleep with nothing to do.
        let result = {
            let mut guard = lock_shared(&self.shared);
            // Seamless loop wrap: if the playhead wrapped back to the start
            // and the reader already pre-decoded head frames into `loop_head`,
            // promote them straight into `frames` with zero ffmpeg restart.
            if frame_index < guard.playhead
                && (guard.loop_head.contains_key(&frame_index)
                    || (frame_index == 0 && guard.loop_prefetching))
            {
                let promoted = std::mem::take(&mut guard.loop_head);
                clear_frames(&mut guard, self.max_frames);
                guard.frames = promoted;
                guard.loop_prefetching = false;
                guard.window_mode = WindowMode::Forward;
                guard.playhead = frame_index;
            } else {
                // Advance the playhead and evict stale frames on the move
                // itself, not only when the reader inserts a frame.
                advance_playhead(&mut guard, frame_index, self.keep_behind, self.max_frames);
            }
            let prefetch_ahead = window_margins(
                guard.window_mode,
                self.max_frames,
                self.prefetch_ahead,
                self.keep_behind,
            )
            .0;
            let now = Instant::now();
            if guard.pending_seek.is_some() {
                // A restart is already in flight. Do not serve a frame from
                // the old decoder generation while that restart is pending.
                if guard.pending_seek != Some(frame_index) {
                    guard.pending_seek = Some(frame_index);
                    if should_preempt_running_child(
                        guard.preview_active,
                        guard.active_decode_mode,
                        guard.child_spawned_at,
                        now,
                    ) {
                        preempt_running_child(&mut guard);
                    }
                }
                None
            } else {
                match resolve_request(&guard.frames, frame_index, guard.next_frame, prefetch_ahead)
                {
                    RequestResolution::Buffered(frame) => Some(frame),
                    RequestResolution::Seek => {
                        // Out-of-window / backward / large seek: clean
                        // restart at the target. Never return a stale
                        // nearest-earlier frame here; return None so the
                        // UI holds / resyncs its clock. Preempt the running
                        // child immediately so long-GOP decodes do not block
                        // the new seek.
                        if guard.pending_seek != Some(frame_index) {
                            guard.pending_seek = Some(frame_index);
                            if should_preempt_running_child(
                                guard.preview_active,
                                guard.active_decode_mode,
                                guard.child_spawned_at,
                                now,
                            ) {
                                preempt_running_child(&mut guard);
                            }
                        }
                        None
                    }
                    RequestResolution::Wait
                        if !guard.decoder_running
                            || guard.active_decode_mode != DecodeMode::Playback
                            || guard.killed_for_seek =>
                    {
                        // No live Playback decoder will produce `frame_index`
                        // (e.g. a ScrubKeyframe exited/parked at EOF, or a
                        // previous child was preempted or stopped). Schedule a
                        // seek restart so the reader wakes and decodes it.
                        guard.pending_seek = Some(frame_index);
                        if should_preempt_running_child(
                            guard.preview_active,
                            guard.active_decode_mode,
                            guard.child_spawned_at,
                            now,
                        ) {
                            preempt_running_child(&mut guard);
                        }
                        None
                    }
                    RequestResolution::Wait => None,
                }
            }
        };
        self.child_cond.notify_all();
        result
    }

    /// Non-mutating lookup of an already-cached frame (`frames` or
    /// `loop_head`). Used by Onion Skin (`t-1` / `t+1`) so adjacent frames
    /// overlay with zero extra seeks or decoder restarts.
    pub fn peek_cached_frame(&self, frame_index: u64) -> Option<Arc<DecodedVideoFrame>> {
        let guard = lock_shared(&self.shared);
        guard
            .frames
            .get(&frame_index)
            .or_else(|| guard.loop_head.get(&frame_index))
            .map(Arc::clone)
    }
}

impl Drop for StreamingVideoSession {
    fn drop(&mut self) {
        // Kill in place: `Child::kill` is nonblocking and closes the
        // stdout pipe, waking a reader stuck in `read_exact_frame`.
        // Also immediately release buffered RGBA frames and pooled Vecs so
        // switching media frees hundreds of MBs without waiting for child reap.
        {
            let mut guard = lock_shared(&self.shared);
            guard.shutdown = true;
            guard.pending_seek = None;
            guard.loop_prefetching = false;
            guard.ffi_cancel.store(true, Ordering::Relaxed);
            guard.frames.clear();
            guard.loop_head.clear();
            guard.free_buffers.clear();
            guard.free_buffers.shrink_to_fit();
            guard.preview_frame = None;
            if let Some(child) = guard.child.as_mut() {
                let _ = child.kill();
            }
        }
        self.child_cond.notify_all();
        // Detach, do not join, the reader. Its final cleanup takes and
        // waits the still-shared child off the UI thread. If the reader
        // was between spawn and publishing the child, its shutdown check
        // performs that same cleanup before it exits.
        let _ = self.reader.take();
    }
}

/// Immutable configuration handed to the reader thread.
struct ReaderConfig {
    ffmpeg: PathBuf,
    path: PathBuf,
    info: VideoStreamInfo,
    color: VideoColorInfo,
    output_format: VideoFrameFormat,
    session_id: SessionId,
    frame_bytes: usize,
    max_frames: usize,
    prefetch_ahead: usize,
    keep_behind: usize,
    max_loop_head_frames: usize,
    decode_threads: u32,
    /// Batch I (P0): initial hardware-decode flag (see [`initial_use_hwaccel`]).
    use_hwaccel: bool,
    frame_ready: Arc<dyn Fn() + Send + Sync>,
}

/// The dedicated reader thread loop. The live child is owned by
/// `Shared` (see [`take_child`]); this thread owns only the taken
/// `ChildStdout` pipe it reads from, so `Drop` can kill the child
/// even while this thread is blocked in `read_exact_frame`.
/// `child_cond` wakes parked readers.
fn reader_loop(shared: Arc<Mutex<Shared>>, child_cond: Arc<Condvar>, config: ReaderConfig) {
    let ReaderConfig {
        ffmpeg,
        path,
        info,
        color,
        output_format,
        session_id,
        frame_bytes,
        max_frames,
        prefetch_ahead,
        keep_behind,
        max_loop_head_frames,
        decode_threads,
        mut use_hwaccel,
        frame_ready,
    } = config;
    let loop_head_target = prefetch_ahead.clamp(1, max_loop_head_frames.max(1));
    let scale_filter = rgba_scale_filter(&color);
    let frame_ns = u64::try_from(info.fps.frame_duration_ns()).unwrap_or(u64::MAX);
    let mut stdout: Option<ChildStdout> = None;
    let mut stderr_drain: Option<JoinHandle<String>> = None;
    let mut next_frame: u64 = 0;
    let mut eof = false;
    let mut dead = false;
    let mut probe_profile = ProbeProfile::Fast;
    let mut current_mode = DecodeMode::Playback;
    // Batch I (P0): per-spawn bookkeeping for the one-shot software / probe fallback.
    let mut frames_from_this_spawn: u64 = 0;
    let mut spawn_start_frame: u64 = 0;
    let mut deferred_failure: Option<String> = None;
    loop {
        // 1) Control sync: shutdown and pending seeks.
        let restart = {
            let mut guard = lock_shared(&shared);
            if guard.shutdown {
                break;
            }
            guard.pending_seek.take()
        };
        if let Some(target) = restart {
            // Seek restart, off the UI thread: take the shared child,
            // kill and wait it (blocking wait is fine here), then
            // drop our pipe so no read can race the new child.
            if let Some(running) = take_child(&shared) {
                kill_and_wait(running);
            }
            stdout = None;
            let _ = join_stderr(&mut stderr_drain);
            deferred_failure = None;
            let mut guard = lock_shared(&shared);
            guard.loop_prefetching = false;
            clear_loop_head(&mut guard, max_frames);
            clear_frames(&mut guard, max_frames);
            // A frame_ready notification is asynchronous. Keep the retained
            // preview while scrubbing so the UI can still display the frame
            // that prompted this restart; ScrubEnded explicitly clears it.
            if !guard.preview_active {
                clear_preview_frame(&mut guard, max_frames);
            }
            guard.error = None;
            guard.killed_for_seek = false;
            guard.decoder_running = false;
            guard.child_spawned_at = None;
            guard.generation = guard.generation.wrapping_add(1);
            // Backward frame-steps restart a bounded number of frames early;
            // general seeks and scrub previews restart directly at `target`.
            let mode = if guard.preview_active {
                WindowMode::Forward
            } else {
                guard.window_mode
            };
            let (_, restart_keep_behind) =
                window_margins(mode, max_frames, prefetch_ahead, keep_behind);
            guard.next_frame =
                restart_start_frame_for_budget(target, restart_keep_behind, frame_bytes, mode);
            next_frame = guard.next_frame;
            eof = false;
            dead = false;
        }
        // 2) Spawn (or respawn after a restart) when idle.
        let spawn_params = {
            let mut guard = lock_shared(&shared);
            if !guard.shutdown && stdout.is_none() && !eof && !dead && guard.child.is_none() {
                let mode = if guard.preview_active {
                    DecodeMode::ScrubKeyframe
                } else {
                    DecodeMode::Playback
                };
                // Publish intended mode BEFORE dropping the lock for
                // Command::spawn() so concurrent UI calls never mistake a
                // spawning ScrubKeyframe for a live Playback stream.
                guard.active_decode_mode = mode;
                guard.decoder_running = false;
                Some((guard.next_frame, mode))
            } else {
                None
            }
        };
        if let Some((start_frame, mode)) = spawn_params {
            next_frame = start_frame;
            current_mode = mode;
            let seek_seconds = seek_time_arg(frame_ns, next_frame);
            let mut command = Command::new(&ffmpeg);
            configure_hidden_command(&mut command);
            command
                .args(stream_decode_args_for_format(
                    mode,
                    use_hwaccel,
                    probe_profile,
                    output_format,
                    decode_threads,
                    &seek_seconds,
                    &path,
                    &scale_filter,
                ))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            frames_from_this_spawn = 0;
            spawn_start_frame = next_frame;
            deferred_failure = None;
            match command.spawn() {
                Ok(mut spawned) => {
                    stderr_drain = spawned.stderr.take().and_then(spawn_stderr_drain);
                    let Some(taken_stdout) = spawned.stdout.take() else {
                        let mut guard = lock_shared(&shared);
                        if guard.error.is_none() {
                            guard.error = Some("ffmpeg stdout disappeared".to_owned());
                        }
                        drop(guard);
                        kill_and_wait(spawned);
                        dead = true;
                        frame_ready();
                        continue;
                    };
                    // Publish child, mode, and timestamp under one lock, then
                    // immediately check whether shutdown, a superseding seek,
                    // or scrub termination arrived while Command::spawn() ran.
                    let aborted_child = {
                        let mut guard = lock_shared(&shared);
                        let scrub_ended_during_spawn =
                            mode == DecodeMode::ScrubKeyframe && !guard.preview_active;
                        if guard.shutdown
                            || guard.pending_seek.is_some()
                            || scrub_ended_during_spawn
                        {
                            guard.decoder_running = false;
                            Some(spawned)
                        } else {
                            guard.killed_for_seek = false;
                            guard.active_decode_mode = mode;
                            guard.decoder_running = mode == DecodeMode::Playback;
                            guard.child_spawned_at = Some(Instant::now());
                            guard.child = Some(spawned);
                            None
                        }
                    };
                    if let Some(aborted) = aborted_child {
                        drop(taken_stdout);
                        kill_and_wait(aborted);
                        let _ = join_stderr(&mut stderr_drain);
                        if lock_shared(&shared).shutdown {
                            break;
                        }
                        continue;
                    }
                    stdout = Some(taken_stdout);
                }
                Err(error) => {
                    let message = format!("failed to spawn ffmpeg: {error}");
                    let mut guard = lock_shared(&shared);
                    if guard.error.is_none() {
                        guard.error = Some(message);
                    }
                    dead = true;
                    drop(guard);
                    frame_ready();
                }
            }
        }
        // 3) Decode while below the prefetch watermark and the window cap.
        'read: while stdout.is_some() {
            let should_decode = if current_mode == DecodeMode::ScrubKeyframe {
                let guard = lock_shared(&shared);
                !guard.shutdown && !eof && frames_from_this_spawn == 0
            } else {
                let guard = lock_shared(&shared);
                if guard.shutdown || eof || guard.pending_seek.is_some() {
                    break 'read;
                }
                if guard.loop_prefetching {
                    let limit = u64::try_from(loop_head_target).unwrap_or(u64::MAX);
                    guard.loop_head.len() < loop_head_target && next_frame < limit
                } else {
                    reader_can_decode(
                        next_frame,
                        guard.playhead,
                        ahead_limit_for_mode(
                            guard.window_mode,
                            max_frames,
                            prefetch_ahead,
                            keep_behind,
                        ),
                        guard.frames.len(),
                        max_frames,
                    )
                }
            };
            if !should_decode {
                if current_mode == DecodeMode::ScrubKeyframe {
                    eof = true;
                    break 'read;
                }
                // Park while decoding is not allowed (past the prefetch
                // watermark or window full) until the playhead moves, a
                // seek arrives, or the session shuts down: paused idle
                // CPU stays ~0%. The wait predicate is the park condition
                // itself; waiting while decoding *is* allowed would spin.
                let mut guard = lock_shared(&shared);
                while !guard.shutdown
                    && guard.pending_seek.is_none()
                    && !eof
                    && if guard.loop_prefetching {
                        let limit = u64::try_from(loop_head_target).unwrap_or(u64::MAX);
                        guard.loop_head.len() >= loop_head_target || next_frame >= limit
                    } else {
                        reader_should_park(
                            next_frame,
                            guard.playhead,
                            ahead_limit_for_mode(
                                guard.window_mode,
                                max_frames,
                                prefetch_ahead,
                                keep_behind,
                            ),
                            guard.frames.len(),
                            max_frames,
                        )
                    }
                {
                    guard = child_cond
                        .wait(guard)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                if guard.shutdown || guard.pending_seek.is_some() {
                    break 'read;
                }
                continue 'read;
            }
            let Some(stream) = stdout.as_mut() else {
                break;
            };
            // Batch F (P1-7): reserved, not zero-filled; the Arc'd frame is
            // the only long-lived copy. On EOF/Failed, return `buf` to the
            // free pool instead of dropping a multi-MB allocation.
            let (read_status, buf) = read_exact_frame(stream, &shared, frame_bytes);
            match read_status {
                FrameRead::Complete => {}
                FrameRead::Eof => {
                    {
                        let mut guard = lock_shared(&shared);
                        let live = guard.frames.len();
                        let max_free = guard.max_free_buffers;
                        return_raw_buffer(
                            buf,
                            &mut guard.free_buffers,
                            live,
                            max_frames,
                            max_free,
                            frame_bytes,
                        );
                    }
                    eof = true;
                    break;
                }
                FrameRead::Failed(message) => {
                    let (interrupted, notify) = {
                        let mut guard = lock_shared(&shared);
                        let live = guard.frames.len();
                        let max_free = guard.max_free_buffers;
                        return_raw_buffer(
                            buf,
                            &mut guard.free_buffers,
                            live,
                            max_frames,
                            max_free,
                            frame_bytes,
                        );
                        let interrupted =
                            guard.shutdown || guard.pending_seek.is_some() || guard.killed_for_seek;
                        if interrupted {
                            (true, false)
                        } else if frames_from_this_spawn == 0 {
                            (false, false)
                        } else {
                            if guard.error.is_none() {
                                guard.error = Some(message.clone());
                            }
                            (false, true)
                        }
                    };
                    if interrupted {
                        eof = true;
                        dead = true;
                        break;
                    }
                    if frames_from_this_spawn == 0 {
                        // Batch I (P0): decide after reaping the child
                        // whether this is a hwaccel/probe failure worth one
                        // retry, or a final error (with stderr).
                        deferred_failure = Some(message);
                        eof = true;
                        dead = true;
                        break;
                    }
                    eof = true;
                    dead = true;
                    if notify {
                        frame_ready();
                    }
                    break;
                }
            }
            let pts_ns = frame_pts_ns(frame_ns, next_frame);
            let frame_result = match output_format {
                VideoFrameFormat::Nv12 => DecodedVideoFrame::new_nv12(
                    session_id,
                    next_frame,
                    pts_ns,
                    info.width,
                    info.height,
                    buf,
                ),
                VideoFrameFormat::P010 => DecodedVideoFrame::new_p010(
                    session_id,
                    next_frame,
                    pts_ns,
                    info.width,
                    info.height,
                    buf,
                ),
                VideoFrameFormat::Rgba8 => DecodedVideoFrame::new(
                    session_id,
                    next_frame,
                    pts_ns,
                    info.width,
                    info.height,
                    buf,
                ),
            };
            match frame_result {
                Ok(frame) => {
                    let frame = Arc::new(frame);
                    if current_mode == DecodeMode::ScrubKeyframe {
                        // Fast keyframe scrub previews NEVER enter `guard.frames`
                        // (which is strictly exact-frame indexed); they only
                        // update `preview_frame` for live drag feedback.
                        let notify = {
                            let mut guard = lock_shared(&shared);
                            if guard.shutdown {
                                break 'read;
                            }
                            let generation = guard.generation;
                            frames_from_this_spawn = frames_from_this_spawn.saturating_add(1);
                            if guard.preview_active {
                                install_preview_frame(&mut guard, generation, frame, max_frames);
                                true
                            } else {
                                let live = guard.frames.len();
                                let max_free = guard.max_free_buffers;
                                reclaim_frame(
                                    frame,
                                    &mut guard.free_buffers,
                                    live,
                                    max_frames,
                                    max_free,
                                    frame_bytes,
                                );
                                false
                            }
                        };
                        if notify {
                            frame_ready();
                        }
                        eof = true;
                        break 'read;
                    }
                    let (notify, restart) = {
                        let mut guard = lock_shared(&shared);
                        if guard.shutdown {
                            break 'read;
                        }
                        let pending_seek = guard.pending_seek.is_some();
                        let generation = guard.generation;
                        let frame_index = next_frame;
                        let playhead = guard.playhead;
                        let preview_active = guard.preview_active;
                        if guard.loop_prefetching && !pending_seek && !preview_active {
                            // Keep total buffered frames (`frames` + `loop_head`)
                            // within `max_frames` by shedding distant history behind
                            // the playhead before inserting into `loop_head`.
                            while guard.frames.len() + guard.loop_head.len() >= max_frames
                                && guard.frames.len() > 2
                            {
                                let Some((&oldest, _)) = guard.frames.iter().next() else {
                                    break;
                                };
                                if oldest >= playhead.saturating_sub(1) {
                                    break;
                                }
                                if let Some(evicted) = guard.frames.remove(&oldest) {
                                    let frame_bytes = guard.frame_bytes;
                                    let max_free = guard.max_free_buffers;
                                    let live = guard.frames.len() + guard.loop_head.len();
                                    reclaim_frame(
                                        evicted,
                                        &mut guard.free_buffers,
                                        live,
                                        max_frames,
                                        max_free,
                                        frame_bytes,
                                    );
                                }
                            }
                            if let Some(replaced) = guard.loop_head.insert(frame_index, frame) {
                                let frame_bytes = guard.frame_bytes;
                                let max_free = guard.max_free_buffers;
                                let live = guard.frames.len() + guard.loop_head.len();
                                reclaim_frame(
                                    replaced,
                                    &mut guard.free_buffers,
                                    live,
                                    max_frames,
                                    max_free,
                                    frame_bytes,
                                );
                            }
                            frames_from_this_spawn = frames_from_this_spawn.saturating_add(1);
                            next_frame = next_frame.wrapping_add(1);
                            guard.next_frame = next_frame;
                            (false, false)
                        } else {
                            let needs_preview = pending_seek || preview_active;
                            // Move the ring owned Arc into the map before eviction.
                            // A separate local clone would prevent Arc::try_unwrap
                            // from reclaiming a frame that is immediately evicted.
                            let preview = if needs_preview {
                                Some(Arc::clone(&frame))
                            } else {
                                None
                            };
                            if let Some(replaced) = guard.frames.insert(frame_index, frame) {
                                let frame_bytes = guard.frame_bytes;
                                let max_free = guard.max_free_buffers;
                                let live = guard.frames.len();
                                reclaim_frame(
                                    replaced,
                                    &mut guard.free_buffers,
                                    live,
                                    max_frames,
                                    max_free,
                                    frame_bytes,
                                );
                            }
                            let (_, keep) = window_margins(
                                guard.window_mode,
                                max_frames,
                                prefetch_ahead,
                                keep_behind,
                            );
                            let mode = guard.window_mode;
                            let evicted = evict_stale_frames_in_mode(
                                &mut guard.frames,
                                playhead,
                                keep,
                                max_frames,
                                mode,
                            );
                            reclaim_frames(&mut guard, evicted, max_frames);
                            frames_from_this_spawn = frames_from_this_spawn.saturating_add(1);
                            next_frame = next_frame.wrapping_add(1);
                            guard.next_frame = next_frame;
                            if let Some(preview) = preview {
                                install_preview_frame(&mut guard, generation, preview, max_frames);
                            }
                            (
                                pending_seek
                                    || preview_active
                                    || should_notify_frame(frame_index, playhead),
                                pending_seek,
                            )
                        }
                    };
                    if notify {
                        frame_ready();
                    }
                    if restart {
                        // The decoded frame is buffered and announced as a
                        // live preview before restarting for the newer seek.
                        break 'read;
                    }
                }
                Err(error) => {
                    let mut guard = lock_shared(&shared);
                    if guard.error.is_none() {
                        guard.error = Some(error.to_string());
                    }
                    let notify = !guard.shutdown && guard.pending_seek.is_none();
                    eof = true;
                    dead = true;
                    drop(guard);
                    if notify {
                        frame_ready();
                    }
                    break;
                }
            }
        }
        // 4) Reap a finished child, then park while idle (eof/dead) so the
        //    outer loop never spins. The shared mutex is not held
        //    during the blocking wait.
        if eof {
            // Drop our pipe first, then take the Shared child. Drop only
            // kills in place, so this thread normally owns the wait.
            stdout = None;
            let mut exit_status: Option<ExitStatus> = None;
            if let Some(mut running) = take_child(&shared) {
                if dead {
                    kill_and_wait(running);
                } else {
                    exit_status = running.wait().ok();
                }
            }
            let stderr_tail = join_stderr(&mut stderr_drain);
            if frames_from_this_spawn == 0 {
                // Batch I (P0): zero-frame spawn. Retry once with relaxed
                // probe / software decode when applicable; otherwise surface
                // the failure with the captured stderr tail.
                let read_failure = deferred_failure.take();
                let exit_ok = exit_status.is_some_and(|status| status.success()) || dead;
                let spawn_failed = zero_frame_spawn_failed(
                    exit_ok,
                    read_failure.is_some(),
                    &stderr_tail,
                    spawn_start_frame,
                );
                let mut guard = lock_shared(&shared);
                let interrupted =
                    guard.shutdown || guard.pending_seek.is_some() || guard.killed_for_seek;
                guard.killed_for_seek = false;
                guard.decoder_running = false;
                guard.child_spawned_at = None;
                let can_retry_probe = current_mode == DecodeMode::Playback
                    && probe_profile == ProbeProfile::Fast
                    && !interrupted
                    && spawn_failed;
                if should_fallback_to_software(
                    use_hwaccel && current_mode == DecodeMode::Playback,
                    frames_from_this_spawn,
                    interrupted,
                    spawn_failed,
                ) || can_retry_probe
                {
                    if use_hwaccel && current_mode == DecodeMode::Playback {
                        use_hwaccel = false;
                    }
                    probe_profile = ProbeProfile::Relaxed;
                    eof = false;
                    dead = false;
                    guard.next_frame = spawn_start_frame;
                    drop(guard);
                    continue;
                }
                if spawn_failed && !interrupted && current_mode == DecodeMode::Playback {
                    if guard.error.is_none() {
                        let message = read_failure.unwrap_or_else(|| {
                            "ffmpeg produced no video frames (software decode)".to_owned()
                        });
                        guard.error = Some(with_stderr(message, &stderr_tail));
                    }
                    drop(guard);
                    frame_ready();
                }
            } else {
                let mut guard = lock_shared(&shared);
                let should_prefetch_loop = current_mode == DecodeMode::Playback
                    && guard.loop_enabled
                    && !dead
                    && !guard.shutdown
                    && !guard.preview_active
                    && guard.pending_seek.is_none()
                    && !guard.killed_for_seek
                    && !guard.loop_prefetching
                    && !guard.frames.contains_key(&0);
                guard.killed_for_seek = false;
                guard.decoder_running = false;
                guard.child_spawned_at = None;
                if should_prefetch_loop {
                    clear_loop_head(&mut guard, max_frames);
                    guard.loop_prefetching = true;
                    guard.next_frame = 0;
                    next_frame = 0;
                    eof = false;
                    dead = false;
                    drop(guard);
                    continue;
                }
            }
        }
        if stdout.is_none() && lock_shared(&shared).child.is_none() {
            let mut guard = lock_shared(&shared);
            while !guard.shutdown && guard.pending_seek.is_none() {
                guard = child_cond
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            if guard.shutdown {
                break;
            }
        }
    }
    // Final teardown: never leave an orphan child behind. Drop kills
    // the shared child in place; this thread takes and waits it here,
    // off the UI thread.
    // The local stdout pipe is dropped as this function returns.
    if let Some(running) = take_child(&shared) {
        kill_and_wait(running);
    }
    drop(stdout);
    let _ = join_stderr(&mut stderr_drain);
}

/// Immutable configuration for the direct FFmpeg LGPL FFI reader thread.
struct FfiReaderConfig {
    info: VideoStreamInfo,
    output_format: VideoFrameFormat,
    session_id: SessionId,
    frame_bytes: usize,
    max_frames: usize,
    prefetch_ahead: usize,
    keep_behind: usize,
    max_loop_head_frames: usize,
    frame_ready: Arc<dyn Fn() + Send + Sync>,
}

/// Dedicated reader loop backed directly by an in-process [`FfmpegFfiDecoder`].
///
/// Reuses one decoder instance across the whole session (zero process spawns on
/// seek, scrub, or loop wrap-around), decodes straight into recycled buffers
/// from `Shared::free_buffers`, and parks on `child_cond` whenever the prefetch
/// watermark is satisfied so paused/idle CPU stays ~0%.
fn ffi_reader_loop(
    shared: Arc<Mutex<Shared>>,
    child_cond: Arc<Condvar>,
    ffi_cancel: Arc<AtomicBool>,
    mut decoder: FfmpegFfiDecoder,
    config: FfiReaderConfig,
) {
    let FfiReaderConfig {
        info,
        output_format,
        session_id,
        frame_bytes,
        max_frames,
        prefetch_ahead,
        keep_behind,
        max_loop_head_frames,
        frame_ready,
    } = config;
    let loop_head_target = prefetch_ahead.clamp(1, max_loop_head_frames.max(1));
    let frame_ns = u64::try_from(info.fps.frame_duration_ns()).unwrap_or(u64::MAX);
    let mut next_frame: u64 = 0;
    let mut eof = false;
    let mut current_mode = DecodeMode::Playback;
    let mut scrub_frame_emitted = false;

    loop {
        // 1) Process shutdown or pending seeks in-place (zero process respawn).
        let seek_req = {
            let mut guard = lock_shared(&shared);
            if guard.shutdown {
                break;
            }
            if let Some(target) = guard.pending_seek.take() {
                let preview = guard.preview_active;
                let mode = if preview {
                    DecodeMode::ScrubKeyframe
                } else {
                    DecodeMode::Playback
                };
                let win_mode = if preview {
                    WindowMode::Forward
                } else {
                    guard.window_mode
                };
                guard.loop_prefetching = false;
                clear_loop_head(&mut guard, max_frames);
                if !preview {
                    clear_frames(&mut guard, max_frames);
                    clear_preview_frame(&mut guard, max_frames);
                }
                guard.error = None;
                guard.killed_for_seek = false;
                guard.active_decode_mode = mode;
                guard.decoder_running = mode == DecodeMode::Playback;
                guard.child_spawned_at = Some(Instant::now());
                guard.generation = guard.generation.wrapping_add(1);
                let (_, restart_keep_behind) =
                    window_margins(win_mode, max_frames, prefetch_ahead, keep_behind);
                let start_frame = if preview {
                    target
                } else {
                    restart_start_frame_for_budget(
                        target,
                        restart_keep_behind,
                        frame_bytes,
                        win_mode,
                    )
                };
                guard.next_frame = start_frame;
                ffi_cancel.store(false, Ordering::Relaxed);
                Some((start_frame, mode))
            } else {
                None
            }
        };

        if let Some((start_frame, mode)) = seek_req {
            current_mode = mode;
            next_frame = start_frame;
            eof = false;
            scrub_frame_emitted = false;
            let accurate = mode == DecodeMode::Playback;
            if let Err(err) = decoder.seek_to_frame(start_frame, accurate, Some(&ffi_cancel)) {
                let mut guard = lock_shared(&shared);
                if !guard.shutdown && guard.pending_seek.is_none() {
                    guard.error = Some(err.to_string());
                    guard.decoder_running = false;
                    drop(guard);
                    frame_ready();
                }
                eof = true;
                continue;
            }
            // If another seek arrived during pre-roll discard, immediately
            // loop back to handle the newer target.
            if lock_shared(&shared).pending_seek.is_some() {
                continue;
            }
        }

        // 2) Park on condvar when idle (EOF, scrub finished, or prefetch full).
        let can_decode = {
            let mut guard = lock_shared(&shared);
            while !guard.shutdown && guard.pending_seek.is_none() {
                let allowed = if eof {
                    false
                } else if current_mode == DecodeMode::ScrubKeyframe {
                    !scrub_frame_emitted && guard.preview_active
                } else if guard.loop_prefetching {
                    let limit = u64::try_from(loop_head_target).unwrap_or(u64::MAX);
                    guard.loop_head.len() < loop_head_target && next_frame < limit
                } else {
                    reader_can_decode(
                        next_frame,
                        guard.playhead,
                        ahead_limit_for_mode(
                            guard.window_mode,
                            max_frames,
                            prefetch_ahead,
                            keep_behind,
                        ),
                        guard.frames.len(),
                        max_frames,
                    )
                };
                if allowed {
                    break;
                }
                guard = child_cond
                    .wait(guard)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
            !guard.shutdown && guard.pending_seek.is_none() && !eof
        };
        if !can_decode {
            continue;
        }

        // 3) Pop a reusable buffer from the pool and decode one frame directly.
        let mut buf = {
            let mut guard = lock_shared(&shared);
            guard
                .free_buffers
                .pop()
                .unwrap_or_else(|| Vec::with_capacity(frame_bytes))
        };
        let decode_result = decoder.decode_next_frame_into(&mut buf);
        match decode_result {
            Ok(FfiFrameOutcome::Frame {
                pts_ns,
                hdr10_plus_peak_nits,
            }) => {
                let resolved_pts = pts_ns.unwrap_or_else(|| frame_pts_ns(frame_ns, next_frame));
                let built = match output_format {
                    VideoFrameFormat::Nv12 => DecodedVideoFrame::new_nv12(
                        session_id,
                        next_frame,
                        resolved_pts,
                        info.width,
                        info.height,
                        buf,
                    ),
                    VideoFrameFormat::P010 => DecodedVideoFrame::new_p010(
                        session_id,
                        next_frame,
                        resolved_pts,
                        info.width,
                        info.height,
                        buf,
                    ),
                    VideoFrameFormat::Rgba8 => DecodedVideoFrame::new(
                        session_id,
                        next_frame,
                        resolved_pts,
                        info.width,
                        info.height,
                        buf,
                    ),
                }
                .map(|frame| frame.with_hdr10_plus_peak_nits(hdr10_plus_peak_nits));
                match built {
                    Ok(frame) => {
                        let frame = Arc::new(frame);
                        if current_mode == DecodeMode::ScrubKeyframe {
                            scrub_frame_emitted = true;
                            let notify = {
                                let mut guard = lock_shared(&shared);
                                if guard.shutdown {
                                    break;
                                }
                                let generation = guard.generation;
                                if guard.preview_active {
                                    install_preview_frame(
                                        &mut guard, generation, frame, max_frames,
                                    );
                                    true
                                } else {
                                    let live = guard.frames.len();
                                    let max_free = guard.max_free_buffers;
                                    reclaim_frame(
                                        frame,
                                        &mut guard.free_buffers,
                                        live,
                                        max_frames,
                                        max_free,
                                        frame_bytes,
                                    );
                                    false
                                }
                            };
                            if notify {
                                frame_ready();
                            }
                            continue;
                        }

                        let notify = {
                            let mut guard = lock_shared(&shared);
                            if guard.shutdown {
                                break;
                            }
                            let pending_seek = guard.pending_seek.is_some();
                            let generation = guard.generation;
                            let frame_index = next_frame;
                            let playhead = guard.playhead;
                            let preview_active = guard.preview_active;
                            if guard.loop_prefetching && !pending_seek && !preview_active {
                                while guard.frames.len() + guard.loop_head.len() >= max_frames
                                    && guard.frames.len() > 2
                                {
                                    let Some((&oldest, _)) = guard.frames.iter().next() else {
                                        break;
                                    };
                                    if oldest >= playhead.saturating_sub(1) {
                                        break;
                                    }
                                    if let Some(evicted) = guard.frames.remove(&oldest) {
                                        let frame_bytes = guard.frame_bytes;
                                        let max_free = guard.max_free_buffers;
                                        let live = guard.frames.len() + guard.loop_head.len();
                                        reclaim_frame(
                                            evicted,
                                            &mut guard.free_buffers,
                                            live,
                                            max_frames,
                                            max_free,
                                            frame_bytes,
                                        );
                                    }
                                }
                                if let Some(replaced) = guard.loop_head.insert(frame_index, frame) {
                                    let frame_bytes = guard.frame_bytes;
                                    let max_free = guard.max_free_buffers;
                                    let live = guard.frames.len() + guard.loop_head.len();
                                    reclaim_frame(
                                        replaced,
                                        &mut guard.free_buffers,
                                        live,
                                        max_frames,
                                        max_free,
                                        frame_bytes,
                                    );
                                }
                                next_frame = next_frame.wrapping_add(1);
                                guard.next_frame = next_frame;
                                false
                            } else {
                                let preview = if pending_seek || preview_active {
                                    Some(Arc::clone(&frame))
                                } else {
                                    None
                                };
                                if let Some(replaced) = guard.frames.insert(frame_index, frame) {
                                    let frame_bytes = guard.frame_bytes;
                                    let max_free = guard.max_free_buffers;
                                    let live = guard.frames.len();
                                    reclaim_frame(
                                        replaced,
                                        &mut guard.free_buffers,
                                        live,
                                        max_frames,
                                        max_free,
                                        frame_bytes,
                                    );
                                }
                                let (_, keep) = window_margins(
                                    guard.window_mode,
                                    max_frames,
                                    prefetch_ahead,
                                    keep_behind,
                                );
                                let mode = guard.window_mode;
                                let evicted = evict_stale_frames_in_mode(
                                    &mut guard.frames,
                                    playhead,
                                    keep,
                                    max_frames,
                                    mode,
                                );
                                reclaim_frames(&mut guard, evicted, max_frames);
                                next_frame = next_frame.wrapping_add(1);
                                guard.next_frame = next_frame;
                                if let Some(preview) = preview {
                                    install_preview_frame(
                                        &mut guard, generation, preview, max_frames,
                                    );
                                }
                                pending_seek
                                    || preview_active
                                    || should_notify_frame(frame_index, playhead)
                            }
                        };
                        if notify {
                            frame_ready();
                        }
                    }
                    Err(err) => {
                        let mut guard = lock_shared(&shared);
                        if guard.error.is_none() {
                            guard.error = Some(err.to_string());
                        }
                        guard.decoder_running = false;
                        eof = true;
                        let notify = !guard.shutdown && guard.pending_seek.is_none();
                        drop(guard);
                        if notify {
                            frame_ready();
                        }
                    }
                }
            }
            Ok(FfiFrameOutcome::Eof) => {
                let start_loop_prefetch = {
                    let mut guard = lock_shared(&shared);
                    let live = guard.frames.len();
                    let max_free = guard.max_free_buffers;
                    return_raw_buffer(
                        buf,
                        &mut guard.free_buffers,
                        live,
                        max_frames,
                        max_free,
                        frame_bytes,
                    );
                    let should_prefetch_loop = current_mode == DecodeMode::Playback
                        && guard.loop_enabled
                        && !guard.shutdown
                        && !guard.preview_active
                        && guard.pending_seek.is_none()
                        && !guard.loop_prefetching
                        && !guard.frames.contains_key(&0);
                    if should_prefetch_loop {
                        clear_loop_head(&mut guard, max_frames);
                        guard.loop_prefetching = true;
                        guard.next_frame = 0;
                        true
                    } else {
                        guard.decoder_running = false;
                        false
                    }
                };
                if start_loop_prefetch {
                    next_frame = 0;
                    ffi_cancel.store(false, Ordering::Relaxed);
                    if decoder.seek_to_frame(0, true, Some(&ffi_cancel)).is_ok() {
                        eof = false;
                    } else {
                        let mut guard = lock_shared(&shared);
                        guard.loop_prefetching = false;
                        guard.decoder_running = false;
                        eof = true;
                    }
                } else {
                    eof = true;
                }
            }
            Err(err) => {
                let notify = {
                    let mut guard = lock_shared(&shared);
                    let live = guard.frames.len();
                    let max_free = guard.max_free_buffers;
                    return_raw_buffer(
                        buf,
                        &mut guard.free_buffers,
                        live,
                        max_frames,
                        max_free,
                        frame_bytes,
                    );
                    guard.decoder_running = false;
                    let interrupted = guard.shutdown || guard.pending_seek.is_some();
                    if !interrupted && guard.error.is_none() {
                        guard.error = Some(err.to_string());
                        true
                    } else {
                        false
                    }
                };
                eof = true;
                if notify {
                    frame_ready();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use viewer_core::media::RationalFps;

    #[test]
    fn safe_profile_disables_hwaccel_and_others_enable_it() {
        assert!(!initial_use_hwaccel(HardwareProfilePref::Safe));
        assert!(initial_use_hwaccel(HardwareProfilePref::Auto));
        assert!(initial_use_hwaccel(HardwareProfilePref::Eco));
        assert!(initial_use_hwaccel(HardwareProfilePref::Performance));
    }

    #[test]
    fn stream_decode_args_emit_hwaccel_only_when_enabled() {
        let path = Path::new("clip.mp4");
        let with_hw = stream_decode_args(true, "1.5", path, "scale=x");
        let without_hw = stream_decode_args(false, "1.5", path, "scale=x");
        let hw_pos = with_hw.iter().position(|arg| arg == "-hwaccel").unwrap();
        assert_eq!(with_hw[hw_pos + 1], "auto");
        assert!(!without_hw.iter().any(|arg| arg == "-hwaccel"));
        assert_eq!(with_hw.len(), without_hw.len() + 2);
        for args in [&with_hw, &without_hw] {
            let ss = args.iter().position(|arg| arg == "-ss").unwrap();
            let input = args.iter().position(|arg| arg == "-i").unwrap();
            assert!(ss < input, "fast seek must precede -i");
            assert_eq!(args[ss + 1], "1.5");
            assert_eq!(args[input + 1], "clip.mp4");
            let vf = args.iter().position(|arg| arg == "-vf").unwrap();
            assert_eq!(args[vf + 1], "scale=x");
            assert_eq!(args.last().unwrap(), "pipe:1");
        }
    }

    #[test]
    fn software_fallback_is_one_shot_and_only_on_zero_frame_failures() {
        assert!(should_fallback_to_software(true, 0, false, true));
        // Already software: no second retry (no infinite loop).
        assert!(!should_fallback_to_software(false, 0, false, true));
        // Frames were produced: a later EOF is a normal end.
        assert!(!should_fallback_to_software(true, 3, false, true));
        // Shutdown / superseding seek: never retry.
        assert!(!should_fallback_to_software(true, 0, true, true));
        // Clean zero-frame EOF past the end is not a failure.
        assert!(!should_fallback_to_software(true, 0, false, false));
    }

    #[test]
    fn zero_frame_failure_signals() {
        assert!(!zero_frame_spawn_failed(true, false, "", 120));
        assert!(zero_frame_spawn_failed(false, false, "", 120));
        assert!(zero_frame_spawn_failed(true, true, "", 120));
        assert!(zero_frame_spawn_failed(
            true,
            false,
            "d3d11va init failed",
            120
        ));
        assert!(zero_frame_spawn_failed(true, false, "", 0));
    }

    #[test]
    fn drain_tail_keeps_only_the_last_bytes() {
        let data = format!("{}END", "x".repeat(10_000));
        let tail = drain_tail(data.as_bytes(), 16);
        assert_eq!(tail.len(), 16);
        assert!(tail.ends_with("END"));
        assert_eq!(drain_tail("  short \n".as_bytes(), 64), "short");
    }

    fn info_16x16(total: Option<u64>) -> VideoStreamInfo {
        VideoStreamInfo {
            width: 16,
            height: 16,
            fps: RationalFps { num: 24, den: 1 },
            total_frames: total,
            duration_ns: None,
            pixel_format: "rgba8".into(),
        }
    }

    #[test]
    fn compute_window_scales_with_profile_and_clamps() {
        // 16x16 RGBA = 1024 bytes per frame.
        let frame_bytes = 16 * 16 * 4;
        // Safe = 24 MiB budget -> clamped to Safe cap (12).
        let (max, margin) = compute_window(HardwareProfilePref::Safe, frame_bytes).unwrap();
        assert_eq!(
            max,
            HardwareProfilePref::Safe.tuning().video_max_window_frames
        );
        assert_eq!(margin, max / 2);
        // Eco = 36 MiB -> clamped to Eco cap (16).
        let (max, margin) = compute_window(HardwareProfilePref::Eco, frame_bytes).unwrap();
        assert_eq!(
            max,
            HardwareProfilePref::Eco.tuning().video_max_window_frames
        );
        assert_eq!(margin, max / 2);
        // A huge (UHD+) frame size drives the budget down to the UHD floor.
        let (max, margin) = compute_window(HardwareProfilePref::Safe, 1 << 30).unwrap();
        assert_eq!(max, MIN_WINDOW_FRAMES_UHD);
        assert_eq!(margin, MIN_WINDOW_MARGIN_UHD);
        // 4K 10-bit P010 (~24.9 MB/frame) stays at the lean UHD floor (4 frames).
        let p010_4k = 3840 * 2160 * 3;
        let (max_4k, margin_4k) = compute_window(HardwareProfilePref::Auto, p010_4k).unwrap();
        assert_eq!(max_4k, MIN_WINDOW_FRAMES_UHD);
        assert_eq!(margin_4k, MIN_WINDOW_MARGIN_UHD);
        // Zero-size frames are rejected at the boundary.
        assert!(compute_window(HardwareProfilePref::Safe, 0).is_err());
    }

    #[test]
    fn window_margin_scales_for_nv12_and_rgba_hd_streams() {
        // 1920x1080 NV12 (3,110,400 bytes): Auto budget 48 MiB -> 16 frames (~48 MiB).
        let nv12_hd = 1920 * 1080 * 3 / 2;
        let (max_nv12, margin_nv12) = compute_window(HardwareProfilePref::Auto, nv12_hd).unwrap();
        assert_eq!(max_nv12, 16);
        assert_eq!(margin_nv12, 8);
        // Safe budget 24 MiB with 1080p RGBA8 (8.3 MB) -> floors at MIN_WINDOW_FRAMES (8).
        let (max_safe, margin_safe) =
            compute_window(HardwareProfilePref::Safe, 1920 * 1080 * 4).unwrap();
        assert_eq!(max_safe, MIN_WINDOW_FRAMES);
        assert_eq!(margin_safe, MIN_WINDOW_MARGIN);
        // Performance budget 96 MiB with 1080p NV12 -> 32 frames (matches Performance cap).
        let (max_perf, margin_perf) =
            compute_window(HardwareProfilePref::Performance, nv12_hd).unwrap();
        assert_eq!(
            max_perf,
            HardwareProfilePref::Performance
                .tuning()
                .video_max_window_frames
        );
        assert_eq!(margin_perf, max_perf / 2);
    }

    #[test]
    fn supports_nv12_stream_output_filters_alpha_rgb_and_odd_sizes() {
        let mk = |w, h, fmt: &str| VideoStreamInfo {
            width: w,
            height: h,
            fps: RationalFps { num: 24, den: 1 },
            total_frames: Some(10),
            duration_ns: None,
            pixel_format: fmt.to_owned(),
        };
        assert!(supports_nv12_stream_output(&mk(1920, 1080, "yuv420p")));
        assert!(supports_nv12_stream_output(&mk(1920, 1080, "yuvj420p")));
        assert!(supports_nv12_stream_output(&mk(1920, 1080, "nv12")));
        assert!(supports_nv12_stream_output(&mk(1920, 1080, "yuv420p10le")));
        assert!(!supports_nv12_stream_output(&mk(1920, 1080, "yuva420p")));
        assert!(!supports_nv12_stream_output(&mk(1920, 1080, "rgba")));
        assert!(!supports_nv12_stream_output(&mk(1920, 1080, "rgb24")));
        assert!(!supports_nv12_stream_output(&mk(1921, 1080, "yuv420p")));
        assert!(!supports_nv12_stream_output(&mk(1920, 1081, "yuv420p")));
    }

    #[test]
    fn stream_decode_args_for_nv12_uses_format_nv12_and_input_threads() {
        let path = Path::new("clip.mp4");
        let args = stream_decode_args_for_format(
            DecodeMode::Playback,
            true,
            ProbeProfile::Fast,
            VideoFrameFormat::Nv12,
            4,
            "1.500000",
            path,
            "scale=ignored",
        );
        let threads_pos = args.iter().position(|arg| arg == "-threads").unwrap();
        let input_pos = args.iter().position(|arg| arg == "-i").unwrap();
        assert!(
            threads_pos < input_pos,
            "-threads must precede -i to bound decoder thread/DPB allocation"
        );
        assert_eq!(args[threads_pos + 1], "4");
        assert!(args.iter().any(|arg| arg == "-nostdin"));
        let vf = args.iter().position(|arg| arg == "-vf").unwrap();
        assert_eq!(args[vf + 1], "format=nv12");
        let pix_fmt = args.iter().position(|arg| arg == "-pix_fmt").unwrap();
        assert_eq!(args[pix_fmt + 1], "nv12");

        // Scrub previews always cap threads at SCRUB_DECODE_THREADS (2).
        let scrub = stream_decode_args_for_format(
            DecodeMode::ScrubKeyframe,
            true,
            ProbeProfile::Fast,
            VideoFrameFormat::Nv12,
            6,
            "3.000000",
            path,
            "scale=ignored",
        );
        let scrub_threads = scrub.iter().position(|arg| arg == "-threads").unwrap();
        assert_eq!(scrub[scrub_threads + 1], "2");
    }

    #[test]
    fn frame_pts_uses_rational_integer_math() {
        let frame_ns = u64::try_from(RationalFps { num: 24, den: 1 }.frame_duration_ns()).unwrap();
        assert_eq!(frame_pts_ns(frame_ns, 0), 0);
        assert_eq!(frame_pts_ns(frame_ns, 1), 41_666_666);
        assert_eq!(frame_pts_ns(frame_ns, 100), 4_166_666_600);
        // 23.976 fps: exact rational duration, never floating point.
        let ntsc = u64::try_from(
            RationalFps {
                num: 24000,
                den: 1001,
            }
            .frame_duration_ns(),
        )
        .unwrap();
        assert_eq!(frame_pts_ns(ntsc, 2), 83_416_666);
    }

    fn make_frame(index: u64) -> Arc<DecodedVideoFrame> {
        Arc::new(
            DecodedVideoFrame::new(
                SessionId::new(1),
                index,
                index * 41_666_666,
                1,
                1,
                vec![0, 0, 0, 255],
            )
            .unwrap(),
        )
    }

    #[test]
    fn rgba_scale_filter_is_explicit_about_matrix_and_range() {
        // Batch F (P0-3): untagged 4K resolves to BT.709 / TV, never the
        // implicit swscale BT.601 default.
        let hd = VideoColorInfo::resolve_for_dimensions(3840, 2160);
        assert_eq!(
            rgba_scale_filter(&hd),
            "scale=in_color_matrix=bt709:in_range=tv:out_range=pc,format=rgba"
        );
        let sd_full = VideoColorInfo {
            range: ColorRange::Pc,
            ..VideoColorInfo::resolve_for_dimensions(640, 480)
        };
        assert_eq!(
            rgba_scale_filter(&sd_full),
            "scale=in_color_matrix=bt601:in_range=pc:out_range=pc,format=rgba"
        );
        let uhd = VideoColorInfo {
            matrix: ColorMatrix::Bt2020,
            ..hd
        };
        assert!(rgba_scale_filter(&uhd).contains("in_color_matrix=bt2020"));
    }

    #[test]
    fn read_exact_frame_reports_complete_eof_and_short_reads() {
        let mut buf = Vec::new();
        let mut full: &[u8] = &[1, 2, 3, 4, 5, 6, 7, 8];
        assert!(matches!(
            read_exact_frame_into(&mut full, &mut buf, 4),
            FrameRead::Complete
        ));
        assert_eq!(buf, vec![1, 2, 3, 4]);
        // The next frame reuses the same Vec and starts from the next byte.
        assert!(matches!(
            read_exact_frame_into(&mut full, &mut buf, 4),
            FrameRead::Complete
        ));
        assert_eq!(buf, vec![5, 6, 7, 8]);
        assert!(matches!(
            read_exact_frame_into(&mut full, &mut buf, 4),
            FrameRead::Eof
        ));
        let mut short: &[u8] = &[9, 9];
        assert!(matches!(
            read_exact_frame_into(&mut short, &mut buf, 4),
            FrameRead::Failed(_)
        ));
    }

    #[test]
    fn seek_time_arg_keeps_subsecond_precision() {
        let fps24 = u64::try_from(RationalFps { num: 24, den: 1 }.frame_duration_ns()).unwrap();
        assert_eq!(seek_time_arg(fps24, 0), "0.000000");
        assert_eq!(seek_time_arg(fps24, 1), "0.041666");
        // 24 * 41_666_666 ns truncates to 0.999999 s (exact integer math).
        assert_eq!(seek_time_arg(fps24, 24), "0.999999");
        let ntsc = u64::try_from(
            RationalFps {
                num: 24000,
                den: 1001,
            }
            .frame_duration_ns(),
        )
        .unwrap();
        assert_eq!(seek_time_arg(ntsc, 2), "0.083416");
    }

    #[test]
    fn park_predicate_is_complement_of_decode_predicate() {
        // Inside the watermark and below the cap: decode, do not park.
        assert!(reader_can_decode(10, 10, 8, 3, 16));
        assert!(!reader_should_park(10, 10, 8, 3, 16));
        // Boundary: next_frame == playhead + ahead is still decodable.
        assert!(reader_can_decode(18, 10, 8, 3, 16));
        assert!(!reader_should_park(18, 10, 8, 3, 16));
        // Past the watermark: park (the old inverted predicate spun here).
        assert!(!reader_can_decode(19, 10, 8, 3, 16));
        assert!(reader_should_park(19, 10, 8, 3, 16));
        // Window full: park even inside the watermark.
        assert!(!reader_can_decode(10, 10, 8, 16, 16));
        assert!(reader_should_park(10, 10, 8, 16, 16));
    }

    #[test]
    fn needs_seek_only_for_backward_or_beyond_watermark() {
        assert!(!needs_seek(10, 10, 8));
        assert!(!needs_seek(18, 10, 8));
        assert!(needs_seek(19, 10, 8));
        assert!(needs_seek(9, 10, 8));
        assert!(!needs_seek(0, 0, 8));
    }

    #[test]
    fn restart_start_frame_leads_in_backward_steps_with_bounded_cap() {
        // Forward mode (including general backward jumps) restarts directly at
        // `target` so FFmpeg never crosses extra preceding GOPs.
        assert_eq!(restart_start_frame(100, 200, 48, WindowMode::Forward), 100);
        assert_eq!(restart_start_frame(100, 200, 8, WindowMode::Forward), 100);
        assert_eq!(restart_start_frame(100, 200, 0, WindowMode::Forward), 100);
        assert_eq!(restart_start_frame(2, 10, 48, WindowMode::Forward), 2);
        assert_eq!(restart_start_frame(0, 5, 48, WindowMode::Forward), 0);
        assert_eq!(restart_start_frame(210, 200, 48, WindowMode::Forward), 210);
        assert_eq!(restart_start_frame(200, 200, 48, WindowMode::Forward), 200);
        // Backward mode caps lead-in at MAX_BACKWARD_LEAD_IN_HD (16) for HD
        // and MAX_BACKWARD_LEAD_IN_UHD (8) for >1080p streams.
        assert_eq!(
            restart_start_frame(100, 200, 48, WindowMode::Backward),
            100 - MAX_BACKWARD_LEAD_IN_HD as u64
        );
        assert_eq!(
            restart_start_frame_for_budget(100, 48, 3840 * 2160 * 4, WindowMode::Backward),
            100 - MAX_BACKWARD_LEAD_IN_UHD as u64
        );
        assert_eq!(restart_start_frame(100, 200, 6, WindowMode::Backward), 94);
        assert_eq!(restart_start_frame(2, 10, 48, WindowMode::Backward), 0);
        assert_eq!(window_margins(WindowMode::Backward, 16, 8, 8), (1, 14));
    }

    #[test]
    fn stream_decode_args_scrub_mode_uses_fast_single_keyframe_and_skips_hwaccel() {
        let path = Path::new("clip.mp4");
        let args = stream_decode_args_for_mode(
            DecodeMode::ScrubKeyframe,
            true,
            ProbeProfile::Fast,
            "12.500000",
            path,
            "scale=in_color_matrix=bt709:in_range=tv:out_range=pc,format=rgba",
        );
        assert!(
            !args.iter().any(|arg| arg == "-hwaccel"),
            "scrub preview must skip hwaccel context setup overhead"
        );
        assert!(args.iter().any(|arg| arg == "-noaccurate_seek"));
        assert!(
            !args.iter().any(|arg| arg == "-skip_frame"),
            "avoid -skip_frame nokey so Open-GOP/HEVC CRA keyframes are never skipped"
        );
        let frames = args.iter().position(|arg| arg == "-frames:v").unwrap();
        assert_eq!(args[frames + 1], "1");
        let probe = args.iter().position(|arg| arg == "-probesize").unwrap();
        assert_eq!(args[probe + 1], "512k");
        let fps_probe = args.iter().position(|arg| arg == "-fpsprobesize").unwrap();
        assert_eq!(args[fps_probe + 1], "0");
    }

    #[test]
    fn stream_decode_args_playback_uses_lean_probe_and_supports_relaxed_fallback() {
        let path = Path::new("clip.mkv");
        let fast = stream_decode_args_for_mode(
            DecodeMode::Playback,
            true,
            ProbeProfile::Fast,
            "5.000000",
            path,
            "scale=x",
        );
        let probe_fast = fast.iter().position(|arg| arg == "-probesize").unwrap();
        assert_eq!(fast[probe_fast + 1], "512k");
        assert!(fast.iter().any(|arg| arg == "+fastseek"));
        let relaxed = stream_decode_args_for_mode(
            DecodeMode::Playback,
            false,
            ProbeProfile::Relaxed,
            "5.000000",
            path,
            "scale=x",
        );
        let probe_relaxed = relaxed.iter().position(|arg| arg == "-probesize").unwrap();
        assert_eq!(relaxed[probe_relaxed + 1], "5M");
        assert!(!relaxed.iter().any(|arg| arg == "-hwaccel"));
    }

    #[test]
    fn should_preempt_running_child_preempts_non_scrub_and_slow_scrub() {
        let t0 = Instant::now();
        // Normal playback/seek: always preempt immediately.
        assert!(should_preempt_running_child(
            false,
            DecodeMode::Playback,
            Some(t0),
            t0
        ));
        assert!(should_preempt_running_child(
            false,
            DecodeMode::ScrubKeyframe,
            Some(t0),
            t0
        ));
        // Entering scrub while a playback child is running: preempt immediately.
        assert!(should_preempt_running_child(
            true,
            DecodeMode::Playback,
            Some(t0),
            t0
        ));
        // Fresh fast keyframe preview gets a brief window to finish.
        assert!(!should_preempt_running_child(
            true,
            DecodeMode::ScrubKeyframe,
            Some(t0),
            t0 + Duration::from_millis(20)
        ));
        // Slow keyframe preview is preempted once it exceeds SCRUB_PREEMPT_DELAY.
        assert!(should_preempt_running_child(
            true,
            DecodeMode::ScrubKeyframe,
            Some(t0),
            t0 + SCRUB_PREEMPT_DELAY
        ));
    }

    #[test]
    fn evict_stale_frames_drops_behind_horizon_then_enforces_cap() {
        let mut frames: BTreeMap<u64, Arc<DecodedVideoFrame>> =
            (0..10).map(|index| (index, make_frame(index))).collect();
        let _ = evict_stale_frames(&mut frames, 5, 2, 16);
        assert_eq!(
            frames.keys().copied().collect::<Vec<_>>(),
            vec![3, 4, 5, 6, 7, 8, 9]
        );
        // Cap enforcement drops the oldest even inside the horizon.
        let mut frames: BTreeMap<u64, Arc<DecodedVideoFrame>> =
            (0..6).map(|index| (index, make_frame(index))).collect();
        let _ = evict_stale_frames(&mut frames, 5, 8, 3);
        assert_eq!(frames.keys().copied().collect::<Vec<_>>(), vec![3, 4, 5]);
        // A lone frame is kept against the horizon rule.
        let mut frames: BTreeMap<u64, Arc<DecodedVideoFrame>> =
            vec![(0, make_frame(0))].into_iter().collect();
        let _ = evict_stale_frames(&mut frames, 100, 2, 16);
        assert!(frames.contains_key(&0));
    }

    #[test]
    fn backward_window_distinguishes_frame_step_from_general_backward_jump() {
        let mut shared = Shared {
            frames: frames_range(70, 100),
            loop_head: BTreeMap::new(),
            loop_enabled: true,
            loop_prefetching: false,
            window_mode: WindowMode::Forward,
            free_buffers: Vec::new(),
            max_free_buffers: 4,
            frame_bytes: 4,
            preview_frame: None,
            preview_active: false,
            playhead: 100,
            next_frame: 100,
            generation: 0,
            shutdown: false,
            error: None,
            pending_seek: None,
            killed_for_seek: false,
            active_decode_mode: DecodeMode::Playback,
            decoder_running: true,
            child_spawned_at: None,
            child: None,
            ffi_cancel: Arc::new(AtomicBool::new(false)),
        };
        // Small backward step (<= BACKWARD_STEP_THRESHOLD) enters Backward mode.
        advance_playhead(&mut shared, 99, 8, 16);
        assert_eq!(shared.window_mode, WindowMode::Backward);
        assert_eq!(window_margins(shared.window_mode, 16, 8, 8), (1, 14));
        assert_eq!(
            shared.frames.keys().copied().collect::<Vec<_>>(),
            (85..100).collect::<Vec<_>>()
        );
        // Large backward jump (> BACKWARD_STEP_THRESHOLD) stays in Forward mode
        // so restart_start_frame seeks directly to the target without lead-in.
        advance_playhead(&mut shared, 20, 8, 16);
        assert_eq!(shared.window_mode, WindowMode::Forward);
    }

    #[test]
    fn evicted_buffers_are_reclaimed_and_reused_within_cap() {
        let shared = Mutex::new(Shared {
            frames: frames_range(0, 4),
            loop_head: BTreeMap::new(),
            loop_enabled: true,
            loop_prefetching: false,
            window_mode: WindowMode::Forward,
            free_buffers: Vec::new(),
            max_free_buffers: 4,
            frame_bytes: 4,
            preview_frame: None,
            preview_active: false,
            playhead: 0,
            next_frame: 4,
            generation: 0,
            shutdown: false,
            error: None,
            pending_seek: None,
            killed_for_seek: false,
            active_decode_mode: DecodeMode::Playback,
            decoder_running: true,
            child_spawned_at: None,
            child: None,
            ffi_cancel: Arc::new(AtomicBool::new(false)),
        });
        let expected_ptr = {
            let mut guard = shared.lock().unwrap();
            let evicted = evict_stale_frames(&mut guard.frames, 3, 0, 2);
            reclaim_frames(&mut guard, evicted, 2);
            assert_eq!(guard.free_buffers.len(), 2);
            let live = guard.frames.len();
            let max_free = guard.max_free_buffers;
            reclaim_frame(make_frame(4), &mut guard.free_buffers, live, 2, max_free, 4);
            assert_eq!(guard.free_buffers.len(), 2);
            guard.free_buffers.last().unwrap().as_ptr()
        };
        let mut input: &[u8] = &[1, 2, 3, 4];
        let (status, buf) = read_exact_frame(&mut input, &shared, 4);
        assert!(matches!(status, FrameRead::Complete));
        assert_eq!(buf, vec![1, 2, 3, 4]);
        assert_eq!(buf.as_ptr(), expected_ptr);
        assert_eq!(shared.lock().unwrap().free_buffers.len(), 1);
    }

    fn frames_range(start: u64, end_exclusive: u64) -> BTreeMap<u64, Arc<DecodedVideoFrame>> {
        (start..end_exclusive)
            .map(|index| (index, make_frame(index)))
            .collect()
    }

    fn buffered_index(resolution: RequestResolution) -> u64 {
        match resolution {
            RequestResolution::Buffered(frame) => frame.frame_index,
            _ => panic!("expected Buffered resolution"),
        }
    }

    #[test]
    fn resolve_request_exact_hit_wins_over_seek_decision() {
        let frames = frames_range(0, 10);
        // Target is behind next_frame, but it is buffered exactly.
        assert_eq!(buffered_index(resolve_request(&frames, 5, 10, 8)), 5);
    }

    #[test]
    fn resolve_request_backward_never_returns_stale_nearest() {
        // Sparse window: 8 is not buffered, yet nearest earlier (0)
        // is within prefetch distance. A backward target must seek,
        // never return the stale frame.
        let mut frames = BTreeMap::new();
        frames.insert(0, make_frame(0));
        frames.insert(9, make_frame(9));
        assert!(matches!(
            resolve_request(&frames, 8, 10, 8),
            RequestResolution::Seek
        ));
    }

    #[test]
    fn resolve_request_large_forward_is_seek_not_stale() {
        let frames = frames_range(0, 10);
        assert!(matches!(
            resolve_request(&frames, 100, 10, 8),
            RequestResolution::Seek
        ));
        // Just beyond the watermark is also a seek.
        assert!(matches!(
            resolve_request(&frames, 19, 10, 8),
            RequestResolution::Seek
        ));
    }

    #[test]
    fn resolve_request_near_forward_returns_nearest_earlier() {
        let frames = frames_range(0, 10);
        // 12 is within prefetch of next_frame (10) and of nearest (9).
        assert_eq!(buffered_index(resolve_request(&frames, 12, 10, 8)), 9);
        // Boundary: nearest is exactly prefetch_ahead behind target.
        assert_eq!(buffered_index(resolve_request(&frames, 17, 10, 8)), 9);
    }

    #[test]
    fn resolve_request_near_forward_without_earlier_waits() {
        let frames: BTreeMap<u64, Arc<DecodedVideoFrame>> = BTreeMap::new();
        assert!(matches!(
            resolve_request(&frames, 12, 10, 8),
            RequestResolution::Wait
        ));
    }

    #[test]
    fn resolve_request_near_forward_nearest_too_far_waits() {
        let mut frames = BTreeMap::new();
        frames.insert(0, make_frame(0));
        // 18 is within prefetch of next_frame (10), but the only
        // earlier frame (0) is too far behind to be a substitute.
        assert!(matches!(
            resolve_request(&frames, 18, 10, 8),
            RequestResolution::Wait
        ));
    }

    #[test]
    fn advance_playhead_evicts_stale_frames_on_move() {
        let mut shared = Shared {
            frames: frames_range(0, 10),
            loop_head: BTreeMap::new(),
            loop_enabled: true,
            loop_prefetching: false,
            window_mode: WindowMode::Forward,
            free_buffers: Vec::new(),
            max_free_buffers: 4,
            frame_bytes: 4,
            preview_frame: None,
            preview_active: false,
            playhead: 0,
            next_frame: 10,
            generation: 0,
            shutdown: false,
            error: None,
            pending_seek: None,
            killed_for_seek: false,
            active_decode_mode: DecodeMode::Playback,
            decoder_running: true,
            child_spawned_at: None,
            child: None,
            ffi_cancel: Arc::new(AtomicBool::new(false)),
        };
        advance_playhead(&mut shared, 9, 2, 16);
        assert_eq!(shared.playhead, 9);
        assert_eq!(
            shared.frames.keys().copied().collect::<Vec<_>>(),
            vec![7, 8, 9]
        );
        // Moving backward does not evict frames ahead of the horizon.
        advance_playhead(&mut shared, 5, 2, 16);
        assert_eq!(shared.playhead, 5);
        assert_eq!(
            shared.frames.keys().copied().collect::<Vec<_>>(),
            vec![7, 8, 9]
        );
    }

    #[test]
    fn open_with_session_stores_session_id_and_open_defaults_to_zero() {
        let ready: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let session = StreamingVideoSession::open_with_session(
            FfmpegToolchain {
                ffmpeg: PathBuf::from("definitely-not-ffmpeg.exe"),
                ffprobe: PathBuf::from("definitely-not-ffprobe.exe"),
            },
            PathBuf::from("nonexistent-clip.mp4"),
            info_16x16(Some(60)),
            HardwareProfilePref::Auto,
            SessionId::new(42),
            ready.clone(),
        )
        .unwrap();
        assert_eq!(session.session_id(), SessionId::new(42));
        drop(session);
        let session = StreamingVideoSession::open(
            FfmpegToolchain {
                ffmpeg: PathBuf::from("definitely-not-ffmpeg.exe"),
                ffprobe: PathBuf::from("definitely-not-ffprobe.exe"),
            },
            PathBuf::from("nonexistent-clip.mp4"),
            info_16x16(Some(60)),
            HardwareProfilePref::Auto,
            ready,
        )
        .unwrap();
        assert_eq!(session.session_id(), SessionId::new(0));
    }

    #[test]
    fn open_with_missing_toolchain_reports_and_drops_cleanly() {
        // No ffmpeg binary exists at these paths: the reader records the
        // spawn failure and parks. Drop wakes and detaches it without hanging.
        let toolchain = FfmpegToolchain {
            ffmpeg: PathBuf::from("definitely-not-ffmpeg.exe"),
            ffprobe: PathBuf::from("definitely-not-ffprobe.exe"),
        };
        let ready: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let session = StreamingVideoSession::open(
            toolchain,
            PathBuf::from("nonexistent-clip.mp4"),
            info_16x16(Some(60)),
            HardwareProfilePref::Auto,
            ready,
        )
        .unwrap();
        assert_eq!(session.buffered_frames(), 0);
        // Nothing is buffered, so no frame can be returned; a far target
        // records a pending seek instead of blocking.
        assert!(session.request_frame(0).is_none());
        assert!(session.request_frame(120).is_none());
        assert_eq!(session.playhead(), 120);
        // Drop must terminate the reader thread promptly (no orphan child).
        drop(session);
    }

    #[test]
    fn notifications_only_cover_initial_and_requested_frames() {
        assert!(should_notify_frame(0, 12));
        assert!(should_notify_frame(12, 12));
        assert!(!should_notify_frame(13, 12));
        assert!(!should_notify_frame(11, 12));
    }

    #[test]
    fn return_raw_buffer_respects_total_live_plus_pool_ceiling() {
        let mut free_buffers = Vec::new();
        // With max_frames=4, max_free=4, live_frames=3 -> pool_limit = 2.
        for _ in 0..5 {
            return_raw_buffer(Vec::with_capacity(16), &mut free_buffers, 3, 4, 4, 16);
        }
        assert_eq!(free_buffers.len(), 2);
        // Even with a large max_frames and 0 live frames, pool never exceeds max_free_buffers.
        free_buffers.clear();
        for _ in 0..16 {
            return_raw_buffer(Vec::with_capacity(16), &mut free_buffers, 0, 32, 3, 16);
        }
        assert_eq!(free_buffers.len(), 3);
        // Undersized buffers are never pooled.
        free_buffers.clear();
        return_raw_buffer(Vec::with_capacity(8), &mut free_buffers, 0, 4, 4, 16);
        assert!(free_buffers.is_empty());
    }

    #[test]
    fn finish_scrub_seek_forces_pending_seek_even_when_next_frame_matches_target() {
        let ready: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let session = StreamingVideoSession::open(
            FfmpegToolchain {
                ffmpeg: PathBuf::from("definitely-not-ffmpeg.exe"),
                ffprobe: PathBuf::from("definitely-not-ffprobe.exe"),
            },
            PathBuf::from("nonexistent-clip.mp4"),
            info_16x16(Some(600)),
            HardwareProfilePref::Auto,
            ready,
        )
        .unwrap();
        {
            // Simulate a drag that landed at frame 500 while the reader is
            // parked or mid-spawn with empty `frames` and `next_frame == 500`.
            let mut guard = lock_shared(&session.shared);
            guard.preview_active = true;
            guard.preview_frame = Some((1, make_frame(500)));
            guard.frames.clear();
            guard.next_frame = 500;
            guard.playhead = 500;
            guard.pending_seek = None;
            guard.active_decode_mode = DecodeMode::Playback;
            guard.decoder_running = false;
        }
        assert!(session.finish_scrub_seek(500).is_none());
        let guard = lock_shared(&session.shared);
        assert!(!guard.preview_active);
        assert!(guard.preview_frame.is_none());
        assert_eq!(guard.window_mode, WindowMode::Forward);
        assert_eq!(guard.pending_seek, Some(500));
    }

    #[test]
    fn request_frame_wakes_parked_reader_when_decoder_is_not_running() {
        let ready: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let session = StreamingVideoSession::open(
            FfmpegToolchain {
                ffmpeg: PathBuf::from("definitely-not-ffmpeg.exe"),
                ffprobe: PathBuf::from("definitely-not-ffprobe.exe"),
            },
            PathBuf::from("nonexistent-clip.mp4"),
            info_16x16(Some(600)),
            HardwareProfilePref::Auto,
            ready,
        )
        .unwrap();
        {
            let mut guard = lock_shared(&session.shared);
            guard.frames.clear();
            guard.next_frame = 500;
            guard.playhead = 500;
            guard.pending_seek = None;
            guard.active_decode_mode = DecodeMode::Playback;
            guard.decoder_running = false;
        }
        assert!(session.request_frame(500).is_none());
        assert_eq!(lock_shared(&session.shared).pending_seek, Some(500));
    }

    #[test]
    fn drop_immediately_releases_frames_and_free_buffers() {
        let ready: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let session = StreamingVideoSession::open(
            FfmpegToolchain {
                ffmpeg: PathBuf::from("definitely-not-ffmpeg.exe"),
                ffprobe: PathBuf::from("definitely-not-ffprobe.exe"),
            },
            PathBuf::from("nonexistent-clip.mp4"),
            info_16x16(Some(60)),
            HardwareProfilePref::Auto,
            ready,
        )
        .unwrap();
        let shared_ref = Arc::clone(&session.shared);
        {
            let mut guard = lock_shared(&shared_ref);
            guard.frames.insert(0, make_frame(0));
            guard.frames.insert(1, make_frame(1));
            guard.free_buffers.push(Vec::with_capacity(64));
            guard.preview_frame = Some((1, make_frame(2)));
        }
        drop(session);
        let guard = lock_shared(&shared_ref);
        assert!(guard.shutdown);
        assert!(guard.frames.is_empty());
        assert!(guard.free_buffers.is_empty());
        assert!(guard.preview_frame.is_none());
    }

    #[test]
    fn open_rejects_empty_path() {
        let toolchain = FfmpegToolchain {
            ffmpeg: PathBuf::from("ffmpeg.exe"),
            ffprobe: PathBuf::from("ffprobe.exe"),
        };
        let ready: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let error = StreamingVideoSession::open(
            toolchain,
            PathBuf::new(),
            info_16x16(None),
            HardwareProfilePref::Auto,
            ready,
        )
        .err()
        .expect("empty path must be rejected");
        assert!(error.to_string().contains("file path must not be empty"));
    }

    #[test]
    fn trim_idle_buffers_keeps_immediate_step_neighborhood_and_drops_distant_frames() {
        let ready: Arc<dyn Fn() + Send + Sync> = Arc::new(|| {});
        let session = StreamingVideoSession::open(
            FfmpegToolchain {
                ffmpeg: PathBuf::from("definitely-not-ffmpeg.exe"),
                ffprobe: PathBuf::from("definitely-not-ffprobe.exe"),
            },
            PathBuf::from("nonexistent-clip.mp4"),
            info_16x16(Some(60)),
            HardwareProfilePref::Auto,
            ready,
        )
        .unwrap();
        assert!(!session.is_ffi_backed());
        assert_eq!(session.backend_id(), "ffmpeg-process");
        {
            let mut guard = lock_shared(&session.shared);
            guard.playhead = 10;
            guard.next_frame = 20;
            guard.decoder_running = true;
            for idx in 0..20 {
                guard.frames.insert(idx, make_frame(idx));
            }
            guard.loop_head.insert(0, make_frame(0));
            guard.free_buffers.push(Vec::with_capacity(64));
        }
        session.trim_idle_buffers();
        let guard = lock_shared(&session.shared);
        assert!(guard.free_buffers.is_empty());
        assert!(guard.loop_head.is_empty());
        assert_eq!(guard.frames.len(), 5);
        for idx in 8..=12 {
            assert!(guard.frames.contains_key(&idx), "frame {idx} must be kept");
        }
        assert_eq!(guard.next_frame, 13);
        assert!(!guard.decoder_running);
    }
}
