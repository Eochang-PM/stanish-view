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
pub mod audio_player;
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
pub mod pgs;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod ring_buffer;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod stream;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod subtitle;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod subtitle_stream;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod thumbnail;
#[allow(clippy::duplicated_attributes)]
#[forbid(unsafe_code)]
pub mod tracks;
// `ffi` is the sole unsafe boundary: override the crate-level deny for
// this module only (AGENTS.md invariant 6).
#[allow(unsafe_code)]
pub mod ffi;

pub use audio::{
    AudioClockTracker, AudioRingQueue, AudioSpec, CpalAudioOutput, DEFAULT_MAX_QUEUED_SAMPLES,
};
pub use audio_player::{
    build_atempo_filter, build_spdif_passthrough_args, spawn_spdif_passthrough_ffmpeg,
    VideoAudioPlayer,
};
pub use backend::{is_video_magic, GopRange, SyntheticVideoBackend, VideoDecodeBackend};
pub use clock::{select_frame_for_pts, ClockSource, PlaybackClock};
pub use color::{
    decoded_frame_to_pixel_buffer, nv12_to_rgba8, p010_to_rgba8, rotate_rgba8, unpremultiply_rgba8,
    yuv_to_rgb, HdrMetadata, VideoColorInfo, VideoRotation,
};
pub use engine::{FrameStepResult, StudioVideoEngine};
pub use ffi::{
    is_supported_abi, probe_ffmpeg_dlls, stream_spdif_ffi, EmbeddedTextEvent, FfiFrameOutcome,
    FfmpegDllReport, FfmpegFfiApi, FfmpegFfiAudioDecoder, FfmpegFfiBackend, FfmpegFfiDecoder,
    FfmpegFfiSpdifFeeder, FfmpegFfiSpdifSession, FfmpegFfiSubtitleReader, FfmpegLibraryVersion,
    SUPPORTED_SWRESAMPLE_MAJORS,
};
pub use ffmpeg::{
    install_ffmpeg_lgpl, managed_ffmpeg_dir, parse_ffprobe_packets_csv, parse_ffprobe_stream_json,
    parse_rational_fps, FfmpegProcessBackend, FfmpegToolchain, IndexedVideoStream,
    DEFAULT_FFMPEG_LGPL_ZIP_URL,
};
pub use pgs::{
    decode_pgs_rle, extract_embedded_pgs_subtitle, load_external_pgs_subtitle, parse_pgs_sup,
    BitmapSubtitleCue, BitmapSubtitleTrack, DecodedBitmapSubtitle, PgsObjectRect, PgsStreamParser,
};
pub use ring_buffer::{resolve_budget_bytes, GopRingBuffer, DEFAULT_PREFETCH_MARGIN_FRAMES};
pub use stream::{supports_nv12_stream_output, supports_p010_stream_output, StreamingVideoSession};
pub use subtitle::{
    extract_embedded_subtitle, load_external_subtitle, parse_ass, parse_srt, parse_vtt,
    LoadedSubtitleTrack, SubtitleCue, SubtitleTrackData,
};
pub use subtitle_stream::LiveSubtitleSession;
pub use thumbnail::{
    thumbnail_bucket, thumbnail_dimensions, DebounceDecision, HoverDebounce, ThumbnailCache,
    ThumbnailImage, ThumbnailWorker, THUMBNAIL_CACHE_CAPACITY, THUMBNAIL_CACHE_MAX_BYTES,
    THUMBNAIL_DEBOUNCE,
};
pub use tracks::{
    is_text_subtitle_codec, parse_ffprobe_tracks_json, probe_media_tracks, scan_external_subtitles,
    AudioTrackInfo, MediaTrackList, SubtitleSource, SubtitleTrackInfo, SUBTITLE_EXTENSIONS,
};

/// Container extensions understood by the video decoder contract.
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "m4v", "mkv", "webm", "avi"];
