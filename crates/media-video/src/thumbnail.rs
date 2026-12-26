#![forbid(unsafe_code)]

//! Batch I (P1): ultra-light seek-bar hover thumbnails.
//!
//! Memory and CPU are bounded by construction:
//! - thumbnails fit a `192 x 144` box (16:9 -> `192 x 108` RGBA, ~83 KB);
//! - [`ThumbnailCache`] is an LRU capped at [`THUMBNAIL_CACHE_CAPACITY`]
//!   entries **and** [`THUMBNAIL_CACHE_MAX_BYTES`] (< 2 MB);
//! - [`ThumbnailWorker`] is a single parked thread with a one-slot
//!   coalescing request (newer hovers overwrite older ones), so a fast
//!   pointer sweep never builds a backlog and a non-hovering UI costs 0% CPU;
//! - every extraction is one short-lived software `ffmpeg` (no `-hwaccel`,
//!   keyframe `-ss` before `-i`, `-frames:v 1`) that is always `wait`ed;
//! - every result is stamped with the owning [`SessionId`] (AGENTS.md
//!   invariant 7) so a thumbnail can never leak into another video.
//!
//! Frame addressing stays integer (`frame_index` + rational fps, AGENTS.md
//! invariant 3); the seek argument is derived with integer math only.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use viewer_core::error::{MediaError, Result};
use viewer_core::media::{RationalFps, SessionId, VideoFrameFormat, VideoStreamInfo};

use crate::color::VideoColorInfo;
use crate::ffi::{FfmpegFfiApi, FfmpegFfiDecoder};
use crate::ffmpeg::configure_hidden_command;
use crate::stream::seek_time_arg;

/// Maximum thumbnail width in pixels.
pub const THUMBNAIL_MAX_WIDTH: u32 = 192;
/// Maximum thumbnail height in pixels (bounds portrait / square sources).
pub const THUMBNAIL_MAX_HEIGHT: u32 = 144;
/// LRU entry cap.
pub const THUMBNAIL_CACHE_CAPACITY: usize = 16;
/// Hard byte cap of the cached RGBA pixels (strictly below 2 MB).
pub const THUMBNAIL_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024 - 1;
/// Hover settle time before an extraction is requested. Short enough for
/// snappy hover tracking while still coalescing rapid sweeps across the bar.
pub const THUMBNAIL_DEBOUNCE: Duration = Duration::from_millis(60);
/// Upper bound on hover buckets per video (coarser for long videos).
const MAX_BUCKETS: u64 = 200;
const WORKER_THREAD_NAME: &str = "studio-video-thumb";
/// Release the idle FFI thumbnail decoder after this duration without hover
/// activity so background thumbnail memory drops to 0 bytes.
const FFI_THUMB_IDLE_RELEASE: Duration = Duration::from_secs(5);

/// One decoded RGBA8 thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbnailImage {
    pub session_id: SessionId,
    /// Bucket frame index the thumbnail was extracted for.
    pub frame_index: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl ThumbnailImage {
    /// RGBA byte size.
    pub fn byte_len(&self) -> usize {
        self.rgba.len()
    }
}

/// Thumbnail size fitting the `192 x 144` box, aspect preserved, even
/// dimensions (chroma-friendly), never upscaled, never below 2 px.
pub fn thumbnail_dimensions(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        return (2, 2);
    }
    let (w, h) = (u64::from(width), u64::from(height));
    let max_w = u64::from(THUMBNAIL_MAX_WIDTH.min(width));
    let max_h = u64::from(THUMBNAIL_MAX_HEIGHT.min(height));
    // Fit by width first; if too tall, fit by height (integer rounding).
    let (mut tw, mut th) = (max_w, (h * max_w + w / 2) / w);
    if th > max_h {
        th = max_h;
        tw = (w * max_h + h / 2) / h;
    }
    let even = |value: u64| -> u32 { u32::try_from((value & !1).max(2)).unwrap_or(2) };
    (even(tw), even(th))
}

/// Hover quantisation step in frames: at least one second of video, and
/// coarse enough that a video never has more than ~200 buckets.
pub fn thumbnail_bucket_step(total_frames: u64, fps: RationalFps) -> u64 {
    let one_second = if fps.den == 0 {
        1
    } else {
        (u64::from(fps.num) / u64::from(fps.den)).max(1)
    };
    one_second.max(total_frames / MAX_BUCKETS).max(1)
}

/// Bucket (start frame) for a hovered frame.
pub fn thumbnail_bucket(frame_index: u64, total_frames: u64, fps: RationalFps) -> u64 {
    let step = thumbnail_bucket_step(total_frames, fps);
    frame_index / step * step
}

/// Bounded LRU of thumbnails for exactly one video session.
#[derive(Debug, Default)]
pub struct ThumbnailCache {
    /// Least recently used first.
    entries: VecDeque<Arc<ThumbnailImage>>,
    bytes: usize,
}

impl ThumbnailCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Looks up a bucket and marks it most recently used.
    pub fn get(&mut self, frame_index: u64) -> Option<Arc<ThumbnailImage>> {
        let position = self
            .entries
            .iter()
            .position(|entry| entry.frame_index == frame_index)?;
        let entry = self.entries.remove(position)?;
        self.entries.push_back(Arc::clone(&entry));
        Some(entry)
    }

    /// Whether a bucket is cached (does not touch LRU order).
    pub fn contains(&self, frame_index: u64) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.frame_index == frame_index)
    }

    /// Inserts (or refreshes) a thumbnail, evicting least recently used
    /// entries until both the entry and byte caps hold. Oversized images
    /// (larger than the whole byte cap) are rejected.
    pub fn insert(&mut self, image: Arc<ThumbnailImage>) {
        if image.byte_len() > THUMBNAIL_CACHE_MAX_BYTES {
            return;
        }
        if let Some(position) = self
            .entries
            .iter()
            .position(|entry| entry.frame_index == image.frame_index)
        {
            if let Some(old) = self.entries.remove(position) {
                self.bytes -= old.byte_len();
            }
        }
        self.bytes += image.byte_len();
        self.entries.push_back(image);
        while self.entries.len() > THUMBNAIL_CACHE_CAPACITY
            || self.bytes > THUMBNAIL_CACHE_MAX_BYTES
        {
            match self.entries.pop_front() {
                Some(evicted) => self.bytes -= evicted.byte_len(),
                None => break,
            }
        }
    }

    /// Drops every entry (video switch).
    pub fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Cached RGBA bytes.
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Outcome of feeding the current hover bucket to [`HoverDebounce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DebounceDecision {
    /// Nothing to do (no hover, or this bucket was already requested).
    Idle,
    /// Re-check after this delay (schedule one repaint, no polling loop).
    Wait(Duration),
    /// Request this bucket now.
    Fire(u64),
}

/// ~120 ms hover debounce; requests each settled bucket at most once.
#[derive(Debug, Default, Clone)]
pub struct HoverDebounce {
    bucket: Option<u64>,
    since: Option<Instant>,
    requested: Option<u64>,
}

impl HoverDebounce {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds the hovered bucket (`None` when the pointer left the bar).
    pub fn observe(&mut self, bucket: Option<u64>, now: Instant) -> DebounceDecision {
        let Some(bucket) = bucket else {
            self.reset();
            return DebounceDecision::Idle;
        };
        if self.bucket != Some(bucket) {
            self.bucket = Some(bucket);
            self.since = Some(now);
        }
        if self.requested == Some(bucket) {
            return DebounceDecision::Idle;
        }
        let since = *self.since.get_or_insert(now);
        let elapsed = now.saturating_duration_since(since);
        if elapsed >= THUMBNAIL_DEBOUNCE {
            self.requested = Some(bucket);
            DebounceDecision::Fire(bucket)
        } else {
            DebounceDecision::Wait(THUMBNAIL_DEBOUNCE - elapsed)
        }
    }

    /// Currently hovered bucket, if any.
    pub fn bucket(&self) -> Option<u64> {
        self.bucket
    }

    /// Marks a bucket as satisfied (cache hit) so it is never requested.
    pub fn satisfy(&mut self, bucket: u64) {
        self.bucket = Some(bucket);
        self.requested = Some(bucket);
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

/// `ffmpeg` arguments for one ultra-fast software keyframe-seek thumbnail
/// extraction. Uses lean probe caps, `-noaccurate_seek`, `-fflags +fastseek`,
/// and 2 decoder threads so 4K/long-GOP videos never stall hover tracking.
/// Avoids `-skip_frame nokey` so Open-GOP / HEVC CRA recovery keyframes are
/// never skipped.
pub(crate) fn thumbnail_args(seek_seconds: &str, path: &Path, filter: &str) -> Vec<OsString> {
    let mut args: Vec<OsString> = [
        "-hide_banner",
        "-loglevel",
        "error",
        "-noautorotate",
        "-threads",
        "2",
        "-fflags",
        "+fastseek",
        "-probesize",
        "512k",
        "-analyzeduration",
        "500000",
        "-fpsprobesize",
        "0",
        "-noaccurate_seek",
        "-ss",
        seek_seconds,
        "-i",
    ]
    .iter()
    .map(OsString::from)
    .collect();
    args.push(path.as_os_str().to_owned());
    args.extend(
        [
            "-map",
            "0:v:0",
            "-frames:v",
            "1",
            "-an",
            "-sn",
            "-dn",
            "-vf",
            filter,
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ]
        .iter()
        .map(OsString::from),
    );
    args
}

/// Explicit-matrix scale filter to the thumbnail size (AGENTS.md invariant 4).
pub(crate) fn thumbnail_filter(color: &VideoColorInfo, width: u32, height: u32) -> String {
    let base = crate::stream::rgba_scale_filter(color);
    // `scale=in_color_matrix=...` -> `scale=W:H:in_color_matrix=...`
    base.replacen("scale=", &format!("scale={width}:{height}:"), 1)
}

struct ThumbJob {
    frame_index: u64,
}

#[derive(Default)]
struct Slot {
    pending: Option<ThumbJob>,
    /// Bucket currently being extracted by `active_child`, if any.
    active_frame: Option<u64>,
    /// Live `ffmpeg` process owned here so `request`, `cancel`, and `Drop`
    /// can nonblockingly kill a slow extraction from the UI thread while the
    /// worker thread reaps it off-thread.
    active_child: Option<Child>,
    /// True once the currently running extraction has been superseded or
    /// cancelled.
    cancelled: bool,
    shutdown: bool,
}

impl Slot {
    /// Nonblockingly kills any in-flight `ffmpeg` extraction so the worker
    /// immediately unblocks from stdout and switches to the latest bucket.
    fn kill_active_child(&mut self) {
        self.cancelled = true;
        if let Some(child) = self.active_child.as_mut() {
            let _ = child.kill();
        }
    }
}

struct WorkerShared {
    slot: Mutex<Slot>,
    cond: Condvar,
    /// Lock-free cancel flag checked by in-process FFI thumbnail extraction.
    ffi_cancel: AtomicBool,
}

fn lock_slot(shared: &WorkerShared) -> MutexGuard<'_, Slot> {
    shared
        .slot
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct WorkerConfig {
    ffi: Option<Arc<FfmpegFfiApi>>,
    ffmpeg: Option<PathBuf>,
    path: PathBuf,
    session_id: SessionId,
    frame_ns: u64,
    width: u32,
    height: u32,
    filter: String,
    deliver: Arc<dyn Fn(ThumbnailImage) + Send + Sync>,
}

/// Single parked thumbnail thread bound to one video session.
pub struct ThumbnailWorker {
    session_id: SessionId,
    shared: Arc<WorkerShared>,
    handle: Option<JoinHandle<()>>,
}

impl ThumbnailWorker {
    /// Spawns the parked worker using resolution-derived color metadata.
    /// `deliver` runs on the worker thread for every successful extraction
    /// (the UI forwards it over its channel).
    pub fn spawn(
        ffmpeg: PathBuf,
        path: PathBuf,
        info: &VideoStreamInfo,
        session_id: SessionId,
        deliver: Arc<dyn Fn(ThumbnailImage) + Send + Sync>,
    ) -> Result<Self> {
        let color = VideoColorInfo::resolve_for_dimensions(info.width, info.height);
        Self::spawn_with_color(ffmpeg, path, info, &color, session_id, deliver)
    }

    /// Like [`Self::spawn`], using the probed [`VideoColorInfo`] so thumbnail
    /// matrix/range conversion matches the main playback pipeline exactly.
    pub fn spawn_with_color(
        ffmpeg: PathBuf,
        path: PathBuf,
        info: &VideoStreamInfo,
        color: &VideoColorInfo,
        session_id: SessionId,
        deliver: Arc<dyn Fn(ThumbnailImage) + Send + Sync>,
    ) -> Result<Self> {
        Self::spawn_internal(None, Some(ffmpeg), path, info, color, session_id, deliver)
    }

    /// Spawns a parked thumbnail worker preferring direct in-process FFmpeg
    /// LGPL FFI extraction (zero subprocess spawns, ~5–15 ms latency, automatic
    /// idle decoder release), with optional CLI `ffmpeg` fallback.
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_ffi(
        ffi: Arc<FfmpegFfiApi>,
        fallback_ffmpeg: Option<PathBuf>,
        path: PathBuf,
        info: &VideoStreamInfo,
        color: &VideoColorInfo,
        session_id: SessionId,
        deliver: Arc<dyn Fn(ThumbnailImage) + Send + Sync>,
    ) -> Result<Self> {
        Self::spawn_internal(
            Some(ffi),
            fallback_ffmpeg,
            path,
            info,
            color,
            session_id,
            deliver,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_internal(
        ffi: Option<Arc<FfmpegFfiApi>>,
        ffmpeg: Option<PathBuf>,
        path: PathBuf,
        info: &VideoStreamInfo,
        color: &VideoColorInfo,
        session_id: SessionId,
        deliver: Arc<dyn Fn(ThumbnailImage) + Send + Sync>,
    ) -> Result<Self> {
        if path.as_os_str().is_empty() {
            return Err(MediaError::Config(
                "thumbnail worker: file path must not be empty".into(),
            ));
        }
        let (width, height) = thumbnail_dimensions(info.width, info.height);
        let config = WorkerConfig {
            ffi,
            ffmpeg,
            path,
            session_id,
            frame_ns: u64::try_from(info.fps.frame_duration_ns()).unwrap_or(u64::MAX),
            width,
            height,
            filter: thumbnail_filter(color, width, height),
            deliver,
        };
        let shared = Arc::new(WorkerShared {
            slot: Mutex::new(Slot::default()),
            cond: Condvar::new(),
            ffi_cancel: AtomicBool::new(false),
        });
        let handle = std::thread::Builder::new()
            .name(WORKER_THREAD_NAME.to_owned())
            .spawn({
                let shared = Arc::clone(&shared);
                move || worker_loop(&shared, &config)
            })
            .map_err(|error| {
                MediaError::External(format!(
                    "thumbnail worker: failed to start the thread: {error}"
                ))
            })?;
        Ok(Self {
            session_id,
            shared,
            handle: Some(handle),
        })
    }

    /// Session this worker extracts for.
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    /// Nonblocking: replaces any pending request and immediately kills an
    /// in-flight extraction for a different bucket so hover tracking never
    /// freezes behind a heavy frame.
    pub fn request(&self, frame_index: u64) {
        {
            let mut slot = lock_slot(&self.shared);
            if slot.shutdown {
                return;
            }
            // Already extracting this exact bucket and not cancelled: keep it
            // running and clear any stale pending target.
            if slot.active_frame == Some(frame_index) && !slot.cancelled {
                slot.pending = None;
                return;
            }
            slot.pending = Some(ThumbJob { frame_index });
            self.shared.ffi_cancel.store(true, Ordering::Relaxed);
            slot.kill_active_child();
        }
        self.shared.cond.notify_one();
    }

    /// Nonblocking: cancels any pending or in-flight thumbnail extraction
    /// (called when the pointer leaves the seekbar or scrubbing begins).
    pub fn cancel(&self) {
        let mut slot = lock_slot(&self.shared);
        slot.pending = None;
        self.shared.ffi_cancel.store(true, Ordering::Relaxed);
        slot.kill_active_child();
    }
}

impl Drop for ThumbnailWorker {
    fn drop(&mut self) {
        {
            let mut slot = lock_slot(&self.shared);
            slot.shutdown = true;
            slot.pending = None;
            self.shared.ffi_cancel.store(true, Ordering::Relaxed);
            slot.kill_active_child();
        }
        self.shared.cond.notify_all();
        // Detach: the killed child is reaped (waited) on the worker thread,
        // never on the UI thread; any partial output is discarded.
        let _ = self.handle.take();
    }
}

fn worker_loop(shared: &WorkerShared, config: &WorkerConfig) {
    let expected = (config.width as usize) * (config.height as usize) * 4;
    let mut scratch = Vec::with_capacity(expected);
    let mut ffi_decoder: Option<FfmpegFfiDecoder> = None;
    let mut ffi_disabled = config.ffi.is_none();
    loop {
        let job = {
            let mut slot = lock_slot(shared);
            while !slot.shutdown && slot.pending.is_none() {
                if ffi_decoder.is_some() {
                    let (next_slot, wait_res) = shared
                        .cond
                        .wait_timeout(slot, FFI_THUMB_IDLE_RELEASE)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    slot = next_slot;
                    if wait_res.timed_out() && slot.pending.is_none() {
                        // Release idle FFI thumbnail decoder to drop RAM to 0
                        // while not hovering; the outer loop then parks
                        // indefinitely at 0% CPU until the next hover.
                        drop(slot);
                        ffi_decoder = None;
                        slot = lock_slot(shared);
                    }
                } else {
                    slot = shared
                        .cond
                        .wait(slot)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
            }
            if slot.shutdown {
                return;
            }
            if let Some(job) = slot.pending.take() {
                shared.ffi_cancel.store(false, Ordering::Relaxed);
                Some(job)
            } else {
                None
            }
        };
        let Some(job) = job else {
            continue;
        };

        let mut extracted = false;
        if !ffi_disabled {
            if let Some(ffi) = config.ffi.as_ref() {
                {
                    let mut slot = lock_slot(shared);
                    slot.active_frame = Some(job.frame_index);
                    slot.cancelled = false;
                }
                if ffi_decoder.is_none() {
                    match FfmpegFfiDecoder::open(
                        Arc::clone(ffi),
                        &config.path,
                        VideoFrameFormat::Rgba8,
                        1,
                    ) {
                        Ok(dec) => ffi_decoder = Some(dec),
                        Err(_) => ffi_disabled = true,
                    }
                }
                if let Some(dec) = ffi_decoder.as_mut() {
                    match dec.extract_thumbnail_rgba_into(
                        job.frame_index,
                        config.width,
                        config.height,
                        &mut scratch,
                        Some(&shared.ffi_cancel),
                    ) {
                        Ok(true) if scratch.len() == expected => {
                            extracted = !shared.ffi_cancel.load(Ordering::Relaxed);
                        }
                        Ok(_) => {}
                        Err(_) => {
                            ffi_decoder = None;
                            ffi_disabled = true;
                        }
                    }
                }
                lock_slot(shared).active_frame = None;
            }
        }

        if !extracted && !shared.ffi_cancel.load(Ordering::Relaxed) {
            if let Some(ffmpeg) = config.ffmpeg.as_deref() {
                let seek = seek_time_arg(config.frame_ns, job.frame_index);
                extracted = extract_rgba_cancellable(
                    shared,
                    ffmpeg,
                    config,
                    job.frame_index,
                    &seek,
                    &mut scratch,
                )
                .is_ok();
            }
        }

        if lock_slot(shared).shutdown {
            return;
        }
        if extracted {
            let rgba = std::mem::replace(&mut scratch, Vec::with_capacity(expected));
            (config.deliver)(ThumbnailImage {
                session_id: config.session_id,
                frame_index: job.frame_index,
                width: config.width,
                height: config.height,
                rgba,
            });
        }
    }
}

/// Runs one cancellable `ffmpeg` extraction into `scratch` and always reaps
/// the child off the UI thread.
fn extract_rgba_cancellable(
    shared: &WorkerShared,
    ffmpeg: &Path,
    config: &WorkerConfig,
    frame_index: u64,
    seek: &str,
    scratch: &mut Vec<u8>,
) -> std::result::Result<(), String> {
    let expected = (config.width as usize) * (config.height as usize) * 4;
    scratch.clear();
    scratch.reserve(expected.saturating_sub(scratch.capacity()));
    let mut command = Command::new(ffmpeg);
    configure_hidden_command(&mut command);
    command
        .args(thumbnail_args(seek, &config.path, &config.filter))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to spawn ffmpeg: {error}"))?;
    let stdout = child.stdout.take();
    // Publish child so `request`/`cancel`/`Drop` can kill it in place, unless
    // a superseding request or shutdown already arrived during spawn().
    let aborted_child = {
        let mut slot = lock_slot(shared);
        if slot.shutdown || slot.pending.is_some() {
            Some(child)
        } else {
            slot.active_frame = Some(frame_index);
            slot.cancelled = false;
            slot.active_child = Some(child);
            None
        }
    };
    if let Some(mut aborted) = aborted_child {
        drop(stdout);
        let _ = aborted.kill();
        let _ = aborted.wait();
        return Err("thumbnail extraction superseded before read".to_owned());
    }
    let read = match stdout {
        Some(stdout) => stdout
            .take(u64::try_from(expected).unwrap_or(u64::MAX))
            .read_to_end(scratch)
            .map_err(|error| error.to_string()),
        None => Err("ffmpeg stdout disappeared".to_owned()),
    };
    // Pipe is dropped above; take ownership of the child and always reap it.
    let active_child = {
        let mut slot = lock_slot(shared);
        slot.active_frame = None;
        slot.active_child.take()
    };
    if let Some(mut child) = active_child {
        if read.is_err() || scratch.len() != expected {
            let _ = child.kill();
        }
        let _ = child.wait();
    }
    read?;
    if scratch.len() == expected {
        Ok(())
    } else {
        Err(format!(
            "thumbnail: expected {expected} bytes, got {}",
            scratch.len()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(frame_index: u64, width: u32, height: u32) -> Arc<ThumbnailImage> {
        Arc::new(ThumbnailImage {
            session_id: SessionId::new(1),
            frame_index,
            width,
            height,
            rgba: vec![0; (width * height * 4) as usize],
        })
    }

    #[test]
    fn dimensions_fit_box_keep_aspect_and_stay_even() {
        assert_eq!(thumbnail_dimensions(1920, 1080), (192, 108));
        assert_eq!(thumbnail_dimensions(3840, 2160), (192, 108));
        assert_eq!(thumbnail_dimensions(1080, 1920), (80, 144));
        assert_eq!(thumbnail_dimensions(1000, 1000), (144, 144));
        assert_eq!(thumbnail_dimensions(100, 50), (100, 50));
        assert_eq!(thumbnail_dimensions(0, 10), (2, 2));
        let (w, h) = thumbnail_dimensions(1440, 1080);
        assert_eq!((w, h), (192, 144));
    }

    #[test]
    fn worst_case_cache_stays_below_two_megabytes() {
        let worst = (THUMBNAIL_MAX_WIDTH * THUMBNAIL_MAX_HEIGHT * 4) as usize;
        assert!(worst * THUMBNAIL_CACHE_CAPACITY < 2 * 1024 * 1024);
        let mut cache = ThumbnailCache::new();
        for frame in 0..64 {
            cache.insert(image(frame, 192, 144));
            assert!(cache.len() <= THUMBNAIL_CACHE_CAPACITY);
            assert!(cache.bytes() < 2 * 1024 * 1024);
        }
        assert_eq!(cache.len(), THUMBNAIL_CACHE_CAPACITY);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn cache_evicts_least_recently_used() {
        let mut cache = ThumbnailCache::new();
        for frame in 0..THUMBNAIL_CACHE_CAPACITY as u64 {
            cache.insert(image(frame, 4, 2));
        }
        // Touch frame 0 so frame 1 becomes the LRU victim.
        assert!(cache.get(0).is_some());
        cache.insert(image(100, 4, 2));
        assert!(cache.contains(0));
        assert!(!cache.contains(1));
        assert!(cache.contains(100));
        // Re-inserting an existing bucket does not double count bytes.
        let before = cache.bytes();
        cache.insert(image(100, 4, 2));
        assert_eq!(cache.bytes(), before);
    }

    #[test]
    fn buckets_are_at_least_one_second_and_bounded_in_count() {
        let fps = RationalFps { num: 24, den: 1 };
        assert_eq!(thumbnail_bucket_step(240, fps), 24);
        assert_eq!(thumbnail_bucket(30, 240, fps), 24);
        // Two hours at 24 fps -> at most ~200 buckets.
        let total = 2 * 3600 * 24;
        let step = thumbnail_bucket_step(total, fps);
        assert!(total / step <= MAX_BUCKETS);
        let ntsc = RationalFps {
            num: 30000,
            den: 1001,
        };
        assert_eq!(thumbnail_bucket_step(100, ntsc), 29);
    }

    #[test]
    fn debounce_waits_then_fires_once_per_bucket() {
        let start = Instant::now();
        let half = THUMBNAIL_DEBOUNCE / 2;
        let past = THUMBNAIL_DEBOUNCE + Duration::from_millis(10);
        let mut debounce = HoverDebounce::new();
        assert!(matches!(
            debounce.observe(Some(24), start),
            DebounceDecision::Wait(_)
        ));
        assert!(matches!(
            debounce.observe(Some(24), start + half),
            DebounceDecision::Wait(_)
        ));
        assert_eq!(
            debounce.observe(Some(24), start + past),
            DebounceDecision::Fire(24)
        );
        assert_eq!(
            debounce.observe(Some(24), start + Duration::from_millis(400)),
            DebounceDecision::Idle
        );
        // Moving restarts the timer.
        assert!(matches!(
            debounce.observe(Some(48), start + Duration::from_millis(410)),
            DebounceDecision::Wait(_)
        ));
        // Leaving the bar resets everything.
        assert_eq!(
            debounce.observe(None, start + Duration::from_millis(420)),
            DebounceDecision::Idle
        );
        debounce.satisfy(72);
        assert_eq!(
            debounce.observe(Some(72), start + Duration::from_millis(900)),
            DebounceDecision::Idle
        );
    }

    #[test]
    fn thumbnail_args_are_software_keyframe_single_frame() {
        let args = thumbnail_args("3.5", Path::new("clip.mp4"), "scale=192:108");
        assert!(!args.iter().any(|arg| arg == "-hwaccel"));
        let ss = args.iter().position(|arg| arg == "-ss").unwrap();
        let input = args.iter().position(|arg| arg == "-i").unwrap();
        assert!(ss < input);
        assert_eq!(args[ss + 1], "3.5");
        assert!(args.iter().any(|arg| arg == "-noaccurate_seek"));
        assert!(!args.iter().any(|arg| arg == "-skip_frame"));
        assert!(args.iter().any(|arg| arg == "+fastseek"));
        let probe = args.iter().position(|arg| arg == "-probesize").unwrap();
        assert_eq!(args[probe + 1], "512k");
        let fps_probe = args.iter().position(|arg| arg == "-fpsprobesize").unwrap();
        assert_eq!(args[fps_probe + 1], "0");
        let frames = args.iter().position(|arg| arg == "-frames:v").unwrap();
        assert_eq!(args[frames + 1], "1");
        assert_eq!(args.last().unwrap(), "pipe:1");
    }

    #[test]
    fn slot_request_dedups_active_bucket_and_cancels_on_new_bucket_or_cancel() {
        let info = VideoStreamInfo {
            width: 64,
            height: 36,
            fps: RationalFps { num: 24, den: 1 },
            total_frames: Some(48),
            duration_ns: None,
            pixel_format: "rgba8".into(),
        };
        let worker = ThumbnailWorker::spawn(
            PathBuf::from("Z:/definitely/missing/ffmpeg.exe"),
            PathBuf::from("clip.mp4"),
            &info,
            SessionId::new(11),
            Arc::new(|_| {}),
        )
        .unwrap();
        {
            let mut slot = lock_slot(&worker.shared);
            slot.active_frame = Some(24);
            slot.cancelled = false;
            slot.pending = Some(ThumbJob { frame_index: 48 });
        }
        // Requesting the exact active bucket keeps it running without cancelling.
        worker.request(24);
        {
            let slot = lock_slot(&worker.shared);
            assert!(!slot.cancelled);
            assert!(slot.pending.is_none());
        }
        // Requesting a different bucket marks cancelled and queues the new target.
        worker.request(72);
        {
            let slot = lock_slot(&worker.shared);
            assert!(slot.cancelled);
            assert_eq!(slot.pending.as_ref().map(|j| j.frame_index), Some(72));
        }
        // Cancel clears pending and marks cancelled.
        worker.cancel();
        {
            let slot = lock_slot(&worker.shared);
            assert!(slot.cancelled);
            assert!(slot.pending.is_none());
        }
        drop(worker);
    }

    #[test]
    fn thumbnail_filter_scales_with_explicit_matrix() {
        let color = VideoColorInfo::resolve_for_dimensions(1920, 1080);
        let filter = thumbnail_filter(&color, 192, 108);
        assert!(filter.starts_with("scale=192:108:in_color_matrix="));
        assert!(filter.ends_with("format=rgba"));
    }

    #[test]
    fn worker_with_missing_ffmpeg_delivers_nothing_and_drops_cleanly() {
        let info = VideoStreamInfo {
            width: 64,
            height: 36,
            fps: RationalFps { num: 24, den: 1 },
            total_frames: Some(48),
            duration_ns: None,
            pixel_format: "rgba8".into(),
        };
        let delivered = Arc::new(Mutex::new(0_u32));
        let counter = Arc::clone(&delivered);
        let worker = ThumbnailWorker::spawn(
            PathBuf::from("Z:/definitely/missing/ffmpeg.exe"),
            PathBuf::from("clip.mp4"),
            &info,
            SessionId::new(9),
            Arc::new(move |_| *counter.lock().unwrap() += 1),
        )
        .unwrap();
        assert_eq!(worker.session_id(), SessionId::new(9));
        worker.request(0);
        worker.request(24);
        drop(worker);
        assert_eq!(*delivered.lock().unwrap(), 0);
        assert!(ThumbnailWorker::spawn(
            PathBuf::from("ffmpeg"),
            PathBuf::new(),
            &info,
            SessionId::new(9),
            Arc::new(|_| {}),
        )
        .is_err());
    }
}
