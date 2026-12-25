#![deny(unsafe_code)]

//! Pure-Rust video playback core primitives, a deterministic backend, and
//! the `cpal`-based audio master clock. The FFmpeg DLL loading (`ffi`) is
//! the only module allowed `unsafe` (Batch 6B Phase B); the process
//! backend (`ffmpeg`) is `#![forbid(unsafe_code)]`.

// Each module also carries an inner `#![forbid(unsafe_code)]`; the
// duplication is intentional (belt and braces) and silenced here.
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod audio;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod backend;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod clock;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod color;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod engine;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod ffmpeg;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod ring_buffer;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod stream;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod thumbnail;
// `ffi` is the sole unsafe boundary: override the crate-level deny for
// this module only (AGENTS.md invariant 6).
#[allow(unsafe_code)]
pub mod ffi;

pub use audio::{
    AudioClockTracker, AudioRingQueue, AudioSpec, CpalAudioOutput, DEFAULT_MAX_QUEUED_SAMPLES,
};
pub use backend::{is_video_magic, GopRange, SyntheticVideoBackend, VideoDecodeBackend};
pub use clock::{select_frame_for_pts, ClockSource, PlaybackClock};
pub use color::{
    decoded_frame_to_pixel_buffer, nv12_to_rgba8, p010_to_rgba8, rotate_rgba8, unpremultiply_rgba8,
    yuv_to_rgb, VideoColorInfo, VideoRotation,
};
pub use engine::{FrameStepResult, StudioVideoEngine};
pub use ffi::{
    is_supported_abi, probe_ffmpeg_dlls, FfiFrameOutcome, FfmpegDllReport, FfmpegFfiApi,
    FfmpegFfiBackend, FfmpegFfiDecoder, FfmpegLibraryVersion,
};
pub use ffmpeg::{
    install_ffmpeg_lgpl, managed_ffmpeg_dir, parse_ffprobe_packets_csv, parse_ffprobe_stream_json,
    parse_rational_fps, FfmpegProcessBackend, FfmpegToolchain, IndexedVideoStream,
    DEFAULT_FFMPEG_LGPL_ZIP_URL,
};
pub use ring_buffer::{resolve_budget_bytes, GopRingBuffer, DEFAULT_PREFETCH_MARGIN_FRAMES};
pub use stream::{supports_nv12_stream_output, StreamingVideoSession};
pub use thumbnail::{
    thumbnail_bucket, thumbnail_dimensions, DebounceDecision, HoverDebounce, ThumbnailCache,
    ThumbnailImage, ThumbnailWorker, THUMBNAIL_CACHE_CAPACITY, THUMBNAIL_CACHE_MAX_BYTES,
    THUMBNAIL_DEBOUNCE,
};

/// Container extensions understood by the video decoder contract.
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "mkv", "webm", "avi"];
