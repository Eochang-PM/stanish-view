#![forbid(unsafe_code)]
//! Session-guarded video engine with a background previous-GOP prefetcher.
//!
//! The synchronous [`StudioVideoEngine::step_to_frame`] path decodes whole
//! GOPs into a [`GopRingBuffer`] so forward/backward stepping inside a GOP
//! is an O(1) cache hit. When the requested frame sits near the left edge
//! of the cached window, one background job fetches the immediately
//! preceding GOP. Every publication rechecks the `AtomicU64` session
//! generation while holding the cache lock, so a result produced for an
//! old session can never enter a newer session's cache.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use viewer_core::config::HardwareProfilePref;
use viewer_core::error::{MediaError, Result};
use viewer_core::media::{DecodedVideoFrame, SessionId, VideoStreamInfo};
use viewer_core::traits::{MediaDecoder, VideoEngine};

use crate::backend::VideoDecodeBackend;
use crate::ring_buffer::{GopRingBuffer, DEFAULT_PREFETCH_MARGIN_FRAMES};

/// Result of one integer frame step.
#[derive(Debug)]
pub struct FrameStepResult {
    pub frame: Arc<DecodedVideoFrame>,
    pub cache_hit: bool,
    pub triggered_prev_gop_prefetch: bool,
}

#[derive(Debug)]
enum PrefetchCommand {
    Fetch {
        session: SessionId,
        path: PathBuf,
        target_frame: u64,
    },
    Shutdown,
}

struct IdleState {
    pending: Mutex<usize>,
    idle: Condvar,
    last_error: Mutex<Option<String>>,
}

/// Decrements the pending-job count on drop, so every accepted prefetch
/// job is accounted for exactly once even when it is skipped or errors.
/// It also clears the in-flight `(session, target_frame)` dedup slot for
/// its own job on drop, so a completed / skipped / failed job never
/// suppresses a later prefetch of the same target.
struct PendingGuard<'a> {
    state: &'a IdleState,
    in_flight: &'a Mutex<Option<(SessionId, u64)>>,
    session: SessionId,
    target_frame: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        decrement_pending(self.state);
        let mut in_flight = lock_recover(self.in_flight);
        if in_flight.as_ref().is_some_and(|&(session, target)| {
            session == self.session && target == self.target_frame
        }) {
            *in_flight = None;
        }
    }
}

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn wait_recover<'a, T>(condvar: &'a Condvar, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
    match condvar.wait(guard) {
        Ok(next) => next,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn wait_timeout_recover<'a, T>(
    condvar: &'a Condvar,
    guard: MutexGuard<'a, T>,
    timeout: Duration,
) -> MutexGuard<'a, T> {
    match condvar.wait_timeout(guard, timeout) {
        Ok((next, _)) => next,
        Err(poisoned) => poisoned.into_inner().0,
    }
}

fn increment_pending(state: &IdleState) {
    let mut pending = lock_recover(&state.pending);
    *pending = pending.saturating_add(1);
}

fn decrement_pending(state: &IdleState) {
    let should_notify = {
        let mut pending = lock_recover(&state.pending);
        *pending = pending.saturating_sub(1);
        *pending == 0
    };
    if should_notify {
        state.idle.notify_all();
    }
}

fn record_prefetch_error(state: &IdleState, error: MediaError) {
    *lock_recover(&state.last_error) = Some(error.to_string());
}

fn validate_decoded_session(session: SessionId, frames: &[DecodedVideoFrame]) -> Result<()> {
    if let Some(frame) = frames.iter().find(|frame| frame.session_id != session) {
        return Err(MediaError::Decoder(format!(
            "decoded frame {} belongs to session {} instead of requested session {}",
            frame.frame_index, frame.session_id, session
        )));
    }
    Ok(())
}

/// A session is usable while no session has been begun (`active == 0`)
/// or while it still matches the active generation.
fn is_active(active: &AtomicU64, session: SessionId) -> bool {
    let current = active.load(Ordering::SeqCst);
    current == 0 || current == session.get()
}

fn stale_error(session: SessionId, active: SessionId) -> MediaError {
    MediaError::Decoder(format!(
        "stale session id {session} (active session is {active})"
    ))
}

fn run_prefetch_worker(
    backend: Arc<dyn VideoDecodeBackend>,
    cache: Arc<Mutex<GopRingBuffer>>,
    active_session: Arc<AtomicU64>,
    idle: Arc<IdleState>,
    shutdown: Arc<AtomicBool>,
    in_flight: Arc<Mutex<Option<(SessionId, u64)>>>,
    receiver: mpsc::Receiver<PrefetchCommand>,
) {
    while let Ok(command) = receiver.recv() {
        match command {
            PrefetchCommand::Shutdown => break,
            PrefetchCommand::Fetch {
                session,
                path,
                target_frame,
            } => {
                // The guard accounts for this job and clears the
                // in-flight dedup slot on every exit path.
                let _pending = PendingGuard {
                    state: &idle,
                    in_flight: &in_flight,
                    session,
                    target_frame,
                };
                if shutdown.load(Ordering::SeqCst) {
                    continue;
                }
                if !is_active(&active_session, session) {
                    continue;
                }
                {
                    let cache_guard = lock_recover(&cache);
                    if cache_guard.contains(target_frame) || !is_active(&active_session, session) {
                        continue;
                    }
                }
                let range = match backend.gop_range_for(&path, target_frame) {
                    Ok(range) => range,
                    Err(error) => {
                        record_prefetch_error(&idle, error);
                        continue;
                    }
                };
                let decoded = match backend.decode_frame_range(session, &path, range) {
                    Ok(frames) => frames,
                    Err(error) => {
                        record_prefetch_error(&idle, error);
                        continue;
                    }
                };
                if let Err(error) = validate_decoded_session(session, &decoded) {
                    record_prefetch_error(&idle, error);
                    continue;
                }
                if !decoded
                    .iter()
                    .any(|frame| frame.frame_index == target_frame)
                {
                    record_prefetch_error(
                        &idle,
                        MediaError::Decoder(format!(
                            "prefetch GOP did not contain target frame {target_frame}"
                        )),
                    );
                    continue;
                }
                if shutdown.load(Ordering::SeqCst) || !is_active(&active_session, session) {
                    continue;
                }
                let mut cache_guard = lock_recover(&cache);
                if !is_active(&active_session, session) || cache_guard.contains(target_frame) {
                    continue;
                }
                for frame in decoded {
                    cache_guard.insert(Arc::new(frame), Some(target_frame));
                }
            }
        }
    }
}

/// Video engine backed by a [`VideoDecodeBackend`].
pub struct StudioVideoEngine {
    backend: Arc<dyn VideoDecodeBackend>,
    cache: Arc<Mutex<GopRingBuffer>>,
    next_session: AtomicU64,
    active_session: Arc<AtomicU64>,
    sender: Mutex<Option<mpsc::Sender<PrefetchCommand>>>,
    worker: Option<JoinHandle<()>>,
    idle: Arc<IdleState>,
    shutdown: Arc<AtomicBool>,
    in_flight_prefetch: Arc<Mutex<Option<(SessionId, u64)>>>,
}

impl StudioVideoEngine {
    pub fn new(
        backend: Arc<dyn VideoDecodeBackend>,
        profile: HardwareProfilePref,
        budget_mb: Option<usize>,
    ) -> Self {
        let (sender, receiver) = mpsc::channel::<PrefetchCommand>();
        let cache = Arc::new(Mutex::new(GopRingBuffer::from_config(profile, budget_mb)));
        let active_session = Arc::new(AtomicU64::new(0));
        let idle = Arc::new(IdleState {
            pending: Mutex::new(0),
            idle: Condvar::new(),
            last_error: Mutex::new(None),
        });
        let shutdown = Arc::new(AtomicBool::new(false));
        let in_flight_prefetch = Arc::new(Mutex::new(None));
        let worker = std::thread::Builder::new()
            .name("studio-video-prefetch".into())
            .spawn({
                let backend = Arc::clone(&backend);
                let cache = Arc::clone(&cache);
                let active_session = Arc::clone(&active_session);
                let idle = Arc::clone(&idle);
                let shutdown = Arc::clone(&shutdown);
                let in_flight_prefetch = Arc::clone(&in_flight_prefetch);
                move || {
                    run_prefetch_worker(
                        backend,
                        cache,
                        active_session,
                        idle,
                        shutdown,
                        in_flight_prefetch,
                        receiver,
                    )
                }
            })
            .ok();
        Self {
            backend,
            cache,
            next_session: AtomicU64::new(1),
            active_session,
            sender: Mutex::new(Some(sender)),
            worker,
            idle,
            shutdown,
            in_flight_prefetch,
        }
    }

    /// Allocates the next monotonic session id without changing the
    /// active session. The first allocation is `1`.
    pub fn next_session_id(&self) -> SessionId {
        SessionId::new(self.next_session.fetch_add(1, Ordering::SeqCst))
    }

    /// Begins a new session for `path`: allocates a generation, clears the
    /// cache, and publishes the generation while holding the cache lock.
    /// This makes cache clearing and generation publication one linearized
    /// operation with respect to cache readers and publishers.
    pub fn begin_session(&self, _path: &Path) -> SessionId {
        let mut cache_guard = lock_recover(&self.cache);
        let session = self.next_session_id();
        cache_guard.clear();
        // A new generation invalidates every outstanding prefetch guard.
        *lock_recover(&self.in_flight_prefetch) = None;
        self.active_session.store(session.get(), Ordering::SeqCst);
        session
    }

    pub fn active_session_id(&self) -> SessionId {
        SessionId::new(self.active_session.load(Ordering::SeqCst))
    }

    fn check_stale(&self, session: SessionId) -> Result<()> {
        let active = self.active_session_id();
        if active.get() != 0 && session != active {
            return Err(stale_error(session, active));
        }
        Ok(())
    }

    fn submit_prefetch(&self, session: SessionId, path: &Path, target_frame: u64) -> bool {
        increment_pending(&self.idle);
        let send_result = {
            let sender_guard = lock_recover(&self.sender);
            match sender_guard.as_ref() {
                Some(sender) => sender.send(PrefetchCommand::Fetch {
                    session,
                    path: path.to_path_buf(),
                    target_frame,
                }),
                None => Err(mpsc::SendError(PrefetchCommand::Shutdown)),
            }
        };
        match send_result {
            Ok(()) => true,
            Err(_) => {
                decrement_pending(&self.idle);
                false
            }
        }
    }

    /// Submits a previous-GOP prefetch for `first_cached - 1` when the
    /// requested frame sits inside the left-edge margin, suppressing a
    /// duplicate while the same `(session, target_frame)` job is still
    /// in flight. Returns whether a job was actually submitted.
    fn maybe_submit_prev_gop_prefetch(
        &self,
        session: SessionId,
        path: &Path,
        frame_index: u64,
        needs_prefetch: bool,
        first_cached: Option<u64>,
    ) -> bool {
        if !(needs_prefetch && frame_index != 0 && first_cached.is_some_and(|first| first > 0)) {
            return false;
        }
        let target_frame = first_cached.unwrap().saturating_sub(1);
        {
            let mut in_flight = lock_recover(&self.in_flight_prefetch);
            if in_flight
                .as_ref()
                .is_some_and(|&(flight_session, flight_target)| {
                    flight_session == session && flight_target == target_frame
                })
            {
                return false;
            }
            *in_flight = Some((session, target_frame));
        }
        if self.submit_prefetch(session, path, target_frame) {
            true
        } else {
            // Send failed: roll the dedup slot back so a later step can
            // retry the same target.
            let mut in_flight = lock_recover(&self.in_flight_prefetch);
            if in_flight
                .as_ref()
                .is_some_and(|&(flight_session, flight_target)| {
                    flight_session == session && flight_target == target_frame
                })
            {
                *in_flight = None;
            }
            false
        }
    }

    pub fn step_to_frame(
        &self,
        session: SessionId,
        path: &Path,
        frame_index: u64,
    ) -> Result<FrameStepResult> {
        self.check_stale(session)?;
        let cached_frame;
        let needs_prefetch;
        let first_cached;
        {
            let cache_guard = lock_recover(&self.cache);
            // Recheck under the lock: `begin_session` may have published
            // a new generation (and be about to clear) since the check.
            let active = self.active_session_id();
            if active.get() != 0 && session != active {
                return Err(stale_error(session, active));
            }
            match cache_guard.get(frame_index) {
                Some(frame) if frame.session_id == session => {
                    // A cache hit near the left edge of the cached window
                    // may also fire the previous-GOP prefetch (Batch 6B).
                    needs_prefetch = cache_guard
                        .needs_prev_gop_prefetch(frame_index, DEFAULT_PREFETCH_MARGIN_FRAMES);
                    first_cached = cache_guard.first_frame_index();
                    cached_frame = Some(frame);
                }
                Some(frame) => {
                    return Err(MediaError::Decoder(format!(
                        "cached frame {frame_index} belongs to session {} instead of requested session {session}",
                        frame.session_id
                    )));
                }
                None => {
                    cached_frame = None;
                    needs_prefetch = false;
                    first_cached = None;
                }
            }
        }
        if let Some(frame) = cached_frame {
            let triggered_prev_gop_prefetch = self.maybe_submit_prev_gop_prefetch(
                session,
                path,
                frame_index,
                needs_prefetch,
                first_cached,
            );
            return Ok(FrameStepResult {
                frame,
                cache_hit: true,
                triggered_prev_gop_prefetch,
            });
        }
        let range = self.backend.gop_range_for(path, frame_index)?;
        let decoded = self.backend.decode_frame_range(session, path, range)?;
        validate_decoded_session(session, &decoded)?;
        let mut arcs: Vec<Arc<DecodedVideoFrame>> = decoded.into_iter().map(Arc::new).collect();
        let Some(requested) = arcs
            .iter()
            .find(|frame| frame.frame_index == frame_index)
            .cloned()
        else {
            return Err(MediaError::Decoder(format!(
                "decoded GOP range did not contain requested frame {frame_index}"
            )));
        };
        let (needs_prefetch, first_cached) = {
            let mut cache_guard = lock_recover(&self.cache);
            let active = self.active_session_id();
            if active.get() != 0 && session != active {
                return Err(stale_error(session, active));
            }
            for frame in arcs.drain(..) {
                cache_guard.insert(frame, Some(frame_index));
            }
            (
                cache_guard.needs_prev_gop_prefetch(frame_index, DEFAULT_PREFETCH_MARGIN_FRAMES),
                cache_guard.first_frame_index(),
            )
        };
        let triggered_prev_gop_prefetch = self.maybe_submit_prev_gop_prefetch(
            session,
            path,
            frame_index,
            needs_prefetch,
            first_cached,
        );
        Ok(FrameStepResult {
            frame: requested,
            cache_hit: false,
            triggered_prev_gop_prefetch,
        })
    }

    /// Waits until no prefetch job is queued or running. Jobs queued but
    /// not yet received by the worker are counted, because the pending
    /// count is incremented before the message is sent.
    pub fn wait_for_prefetch_idle(&self, timeout: Duration) -> bool {
        let deadline = Instant::now().checked_add(timeout);
        let mut pending = lock_recover(&self.idle.pending);
        loop {
            if *pending == 0 {
                return true;
            }
            match deadline {
                None => {
                    pending = wait_recover(&self.idle.idle, pending);
                }
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return false;
                    }
                    pending = wait_timeout_recover(&self.idle.idle, pending, remaining);
                }
            }
        }
    }

    pub fn cache_stats(&self) -> (usize, usize, usize) {
        let cache_guard = lock_recover(&self.cache);
        (
            cache_guard.len(),
            cache_guard.bytes_used(),
            cache_guard.max_bytes(),
        )
    }

    /// Releases all cached GOP frames immediately to reclaim memory.
    pub fn clear_cache(&self) {
        lock_recover(&self.cache).clear();
    }

    /// Returns the most recent background prefetch error, if one occurred.
    pub fn last_prefetch_error(&self) -> Option<String> {
        lock_recover(&self.idle.last_error).clone()
    }
}

impl Drop for StudioVideoEngine {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        {
            let sender_guard = lock_recover(&self.sender);
            if let Some(sender) = sender_guard.as_ref() {
                let _ = sender.send(PrefetchCommand::Shutdown);
            }
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl VideoEngine for StudioVideoEngine {
    fn engine_id(&self) -> &str {
        "studio-video"
    }

    fn supported_extensions(&self) -> &[String] {
        self.backend.supported_extensions()
    }

    fn stream_info(&self, path: &Path) -> Result<VideoStreamInfo> {
        self.backend.probe(path)
    }

    fn decode_frame(
        &self,
        session: SessionId,
        path: &Path,
        frame_index: u64,
    ) -> Result<DecodedVideoFrame> {
        let result = self.step_to_frame(session, path, frame_index)?;
        Ok((*result.frame).clone())
    }
}

impl MediaDecoder for StudioVideoEngine {
    fn supported_extensions(&self) -> &[String] {
        self.backend.supported_extensions()
    }

    fn can_handle(&self, magic_bytes: &[u8]) -> bool {
        self.backend.can_handle_magic(magic_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use viewer_core::media::RationalFps;
    use viewer_core::traits::FormatRegistry;

    use crate::backend::SyntheticVideoBackend;

    fn fps() -> RationalFps {
        RationalFps { num: 24, den: 1 }
    }

    fn path() -> &'static Path {
        Path::new("synthetic.mp4")
    }

    fn make_engine(
        total_frames: u64,
        gop_size: u64,
        delay: Duration,
    ) -> (StudioVideoEngine, Arc<AtomicUsize>) {
        let backend = SyntheticVideoBackend::new(2, 2, fps(), total_frames, gop_size)
            .with_artificial_delay(delay);
        let calls = backend.decode_calls();
        let engine = StudioVideoEngine::new(Arc::new(backend), HardwareProfilePref::Auto, None);
        (engine, calls)
    }

    fn calls(calls: &Arc<AtomicUsize>) -> usize {
        calls.load(Ordering::SeqCst)
    }

    #[test]
    fn engine_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<StudioVideoEngine>();
    }

    #[test]
    fn registry_registration_and_both_traits() {
        let (engine, _) = make_engine(100, 10, Duration::ZERO);
        assert_eq!(VideoEngine::engine_id(&engine), "studio-video");
        assert!(VideoEngine::supported_extensions(&engine).contains(&"mp4".to_string()));
        assert!(MediaDecoder::supported_extensions(&engine).contains(&"mkv".to_string()));
        let info = VideoEngine::stream_info(&engine, path()).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(info.total_frames, Some(100));
        assert!(MediaDecoder::can_handle(
            &engine,
            b"\x00\x00\x00\x18ftypmp42"
        ));
        assert!(MediaDecoder::can_handle(
            &engine,
            &[0x1A, 0x45, 0xDF, 0xA3, 0x00]
        ));
        assert!(!MediaDecoder::can_handle(&engine, b"not a video"));

        let session = engine.begin_session(path());
        let frame = VideoEngine::decode_frame(&engine, session, path(), 5).unwrap();
        assert_eq!(frame.frame_index, 5);
        assert_eq!(frame.session_id, session);

        let mut registry = FormatRegistry::new();
        registry
            .register(Box::new(engine))
            .expect("engine must register");
        assert_eq!(registry.len(), 1);
        assert!(registry.find_by_extension("mp4").is_some());
        assert!(registry.find_by_extension(".MKV").is_some());
        assert!(registry.find_by_extension("avi").is_some());
        assert!(registry.find_by_extension("png").is_none());
        assert!(registry
            .find_by_magic(b"\x00\x00\x00\x18ftypmp42")
            .is_some());
        assert!(registry
            .find_by_magic(&[0x1A, 0x45, 0xDF, 0xA3, 0x00])
            .is_some());
        assert!(registry.find_by_magic(b"nope").is_none());
    }

    #[test]
    fn begin_session_allocates_monotonically_and_clears_cache() {
        let (engine, _) = make_engine(100, 10, Duration::ZERO);
        assert_eq!(engine.active_session_id(), SessionId::new(0));
        let first = engine.begin_session(path());
        assert_eq!(first, SessionId::new(1));
        assert_eq!(engine.active_session_id(), first);
        let stepped = engine.step_to_frame(first, path(), 5).unwrap();
        assert!(!stepped.cache_hit);
        assert_eq!(engine.cache_stats().0, 10);
        let second = engine.begin_session(path());
        assert!(second.get() > first.get());
        assert_eq!(engine.active_session_id(), second);
        assert_eq!(engine.cache_stats().0, 0);
        // Allocating without beginning must not move the active session.
        let allocated = engine.next_session_id();
        assert!(allocated.get() > second.get());
        assert_eq!(engine.active_session_id(), second);
    }

    #[test]
    fn gop_forward_and_backward_hits_do_not_redecode() {
        // GOP size 30 keeps the first step outside the 20-frame margin,
        // so no background prefetch interferes with the call count.
        let (engine, decode_calls) = make_engine(100, 30, Duration::ZERO);
        let session = engine.begin_session(path());
        let first = engine.step_to_frame(session, path(), 55).unwrap();
        assert!(!first.cache_hit);
        assert!(!first.triggered_prev_gop_prefetch);
        assert_eq!(calls(&decode_calls), 1);
        for frame_index in [56, 54, 59, 55] {
            let result = engine.step_to_frame(session, path(), frame_index).unwrap();
            assert!(result.cache_hit, "frame {frame_index} must hit");
            assert!(!result.triggered_prev_gop_prefetch);
            assert_eq!(result.frame.frame_index, frame_index);
            assert_eq!(result.frame.session_id, session);
        }
        assert_eq!(calls(&decode_calls), 1);
        // Frame 30 sits exactly at the left edge of the cached window:
        // Batch 6B fires the previous-GOP prefetch even on a cache hit.
        let edge = engine.step_to_frame(session, path(), 30).unwrap();
        assert!(edge.cache_hit);
        assert!(edge.triggered_prev_gop_prefetch);
        assert!(engine.wait_for_prefetch_idle(Duration::from_secs(2)));
        assert_eq!(calls(&decode_calls), 2);
        let next_gop = engine.step_to_frame(session, path(), 61).unwrap();
        assert!(!next_gop.cache_hit);
        assert_eq!(calls(&decode_calls), 3);
        assert!(engine.step_to_frame(session, path(), 60).unwrap().cache_hit);
        assert!(engine.step_to_frame(session, path(), 89).unwrap().cache_hit);
        assert_eq!(calls(&decode_calls), 3);
    }

    #[test]
    fn decode_frame_trait_uses_step_cache() {
        let (engine, decode_calls) = make_engine(100, 30, Duration::ZERO);
        let session = engine.begin_session(path());
        let frame = VideoEngine::decode_frame(&engine, session, path(), 55).unwrap();
        assert_eq!(frame.frame_index, 55);
        assert_eq!(calls(&decode_calls), 1);
        let again = VideoEngine::decode_frame(&engine, session, path(), 56).unwrap();
        assert_eq!(again.frame_index, 56);
        assert_eq!(calls(&decode_calls), 1);
    }

    #[test]
    fn previous_gop_prefetch_fires_near_left_edge_then_hits() {
        let (engine, decode_calls) = make_engine(100, 10, Duration::ZERO);
        let session = engine.begin_session(path());
        let result = engine.step_to_frame(session, path(), 12).unwrap();
        assert!(!result.cache_hit);
        assert!(result.triggered_prev_gop_prefetch);
        assert_eq!(calls(&decode_calls), 1);
        // A hit must not submit a duplicate prefetch.
        let hit = engine.step_to_frame(session, path(), 13).unwrap();
        assert!(hit.cache_hit);
        assert!(!hit.triggered_prev_gop_prefetch);
        assert!(engine.wait_for_prefetch_idle(Duration::from_secs(2)));
        assert_eq!(calls(&decode_calls), 2);
        for frame_index in [9, 5, 0] {
            let prefetched = engine.step_to_frame(session, path(), frame_index).unwrap();
            assert!(
                prefetched.cache_hit,
                "prefetched frame {frame_index} must hit"
            );
        }
        assert_eq!(calls(&decode_calls), 2);
    }

    #[test]
    fn cache_hit_near_left_edge_triggers_prev_gop_prefetch() {
        // GOP 30, 100 frames: reading frame 55 caches frames 30..59.
        // Frame 55 is 25 frames from the left edge (>= 20), so the first
        // step must NOT prefetch. Stepping back to frame 49 is a cache
        // hit only 19 frames from the left edge, which must fire the
        // previous-GOP prefetch (target frame 29); after it settles,
        // frame 29 is a cache hit.
        let (engine, decode_calls) = make_engine(100, 30, Duration::ZERO);
        let session = engine.begin_session(path());
        let first = engine.step_to_frame(session, path(), 55).unwrap();
        assert!(!first.cache_hit);
        assert!(!first.triggered_prev_gop_prefetch);
        assert_eq!(calls(&decode_calls), 1);
        let back = engine.step_to_frame(session, path(), 49).unwrap();
        assert!(back.cache_hit);
        assert!(back.triggered_prev_gop_prefetch);
        assert!(engine.wait_for_prefetch_idle(Duration::from_secs(2)));
        assert_eq!(calls(&decode_calls), 2);
        let prefetched = engine.step_to_frame(session, path(), 29).unwrap();
        assert!(prefetched.cache_hit);
        assert_eq!(prefetched.frame.frame_index, 29);
        assert_eq!(prefetched.frame.session_id, session);
        assert_eq!(calls(&decode_calls), 2);
    }

    #[test]
    fn duplicate_prev_gop_prefetch_near_left_edge_is_suppressed() {
        // A delayed worker keeps the (session, 29) prefetch in flight;
        // repeated cache hits near the left edge must not resubmit it.
        let (engine, decode_calls) = make_engine(100, 30, Duration::from_millis(200));
        let session = engine.begin_session(path());
        let first = engine.step_to_frame(session, path(), 55).unwrap();
        assert!(!first.triggered_prev_gop_prefetch);
        let hit = engine.step_to_frame(session, path(), 49).unwrap();
        assert!(hit.cache_hit);
        assert!(hit.triggered_prev_gop_prefetch);
        for frame_index in [48, 45, 40, 31] {
            let again = engine.step_to_frame(session, path(), frame_index).unwrap();
            assert!(again.cache_hit, "frame {frame_index} must hit");
            assert!(
                !again.triggered_prev_gop_prefetch,
                "frame {frame_index} must not duplicate the in-flight prefetch"
            );
        }
        assert!(engine.wait_for_prefetch_idle(Duration::from_secs(3)));
        // Exactly one background decode ran: no duplicates slipped in.
        assert_eq!(calls(&decode_calls), 2);
        // Once the job finished, the cached window starts at frame 0, so
        // further hits no longer request a previous GOP.
        let settled = engine.step_to_frame(session, path(), 49).unwrap();
        assert!(settled.cache_hit);
        assert!(!settled.triggered_prev_gop_prefetch);
        assert_eq!(calls(&decode_calls), 2);
    }

    #[test]
    fn no_prefetch_for_frame_zero_or_cache_starting_at_zero() {
        let (engine, decode_calls) = make_engine(100, 10, Duration::ZERO);
        let session = engine.begin_session(path());
        let zero = engine.step_to_frame(session, path(), 0).unwrap();
        assert!(!zero.triggered_prev_gop_prefetch);
        assert!(engine.wait_for_prefetch_idle(Duration::from_secs(2)));
        assert_eq!(calls(&decode_calls), 1);
        let five = engine.step_to_frame(session, path(), 5).unwrap();
        assert!(five.cache_hit);
        assert!(!five.triggered_prev_gop_prefetch);
        assert!(engine.wait_for_prefetch_idle(Duration::from_secs(2)));
        assert_eq!(calls(&decode_calls), 1);
    }

    #[test]
    fn stale_step_is_rejected_without_polluting_cache() {
        let (engine, _) = make_engine(100, 10, Duration::ZERO);
        let old = engine.begin_session(path());
        assert!(engine.step_to_frame(old, path(), 5).is_ok());
        let current = engine.begin_session(path());
        let error = engine
            .step_to_frame(old, path(), 5)
            .expect_err("stale session must be rejected");
        assert!(error.to_string().contains("stale session id"));
        assert!(engine
            .step_to_frame(SessionId::new(999), path(), 5)
            .is_err());
        assert_eq!(engine.cache_stats().0, 0);
        assert!(engine.step_to_frame(current, path(), 5).is_ok());
    }

    #[test]
    fn begin_session_during_delayed_prefetch_never_enters_new_cache() {
        let (engine, _) = make_engine(100, 10, Duration::from_millis(250));
        let old = engine.begin_session(path());
        let result = engine.step_to_frame(old, path(), 12).unwrap();
        assert!(result.triggered_prev_gop_prefetch);
        // Let the worker start the delayed old-session prefetch, then
        // advance the generation while it is still decoding.
        std::thread::sleep(Duration::from_millis(50));
        let current = engine.begin_session(path());
        assert!(engine.wait_for_prefetch_idle(Duration::from_secs(3)));
        assert_eq!(engine.cache_stats().0, 0);
        // The old prefetch must not have cached frame 5 for the new
        // session: this step is a miss, not a hit.
        let stepped = engine.step_to_frame(current, path(), 5).unwrap();
        assert!(!stepped.cache_hit);
        assert_eq!(stepped.frame.session_id, current);
        assert!(engine.step_to_frame(old, path(), 5).is_err());
    }

    #[test]
    fn wait_for_prefetch_idle_reports_timeout_then_success() {
        let (engine, decode_calls) = make_engine(100, 10, Duration::from_millis(300));
        let session = engine.begin_session(path());
        let result = engine.step_to_frame(session, path(), 12).unwrap();
        assert!(result.triggered_prev_gop_prefetch);
        assert!(!engine.wait_for_prefetch_idle(Duration::from_millis(10)));
        assert!(engine.wait_for_prefetch_idle(Duration::from_secs(3)));
        assert_eq!(calls(&decode_calls), 2);
        assert!(engine.step_to_frame(session, path(), 5).unwrap().cache_hit);
        // Already idle: returns immediately.
        assert!(engine.wait_for_prefetch_idle(Duration::ZERO));
    }

    #[test]
    fn out_of_range_step_errors_without_poisoning_cache() {
        let (engine, decode_calls) = make_engine(10, 4, Duration::ZERO);
        let session = engine.begin_session(path());
        assert!(engine.step_to_frame(session, path(), 10).is_err());
        assert_eq!(engine.cache_stats().0, 0);
        assert_eq!(calls(&decode_calls), 0);
        assert!(engine.step_to_frame(session, path(), 5).is_ok());
        assert_eq!(calls(&decode_calls), 1);
    }

    #[test]
    fn cache_stats_reflect_configured_budget() {
        let expected_budget = HardwareProfilePref::Safe.tuning().video_ring_budget_mb * 1024 * 1024;
        let backend = SyntheticVideoBackend::new(2, 2, fps(), 100, 10);
        let engine = StudioVideoEngine::new(Arc::new(backend), HardwareProfilePref::Safe, None);
        assert_eq!(engine.cache_stats(), (0, 0, expected_budget));
        let session = engine.begin_session(path());
        engine.step_to_frame(session, path(), 5).unwrap();
        let (len, bytes, max) = engine.cache_stats();
        assert_eq!(len, 10);
        assert_eq!(bytes, 10 * 16);
        assert_eq!(max, expected_budget);
    }

    #[test]
    fn drop_with_pending_prefetch_is_safe() {
        let (engine, _) = make_engine(100, 10, Duration::from_millis(100));
        let session = engine.begin_session(path());
        let result = engine.step_to_frame(session, path(), 12).unwrap();
        assert!(result.triggered_prev_gop_prefetch);
        drop(engine);
        // Reaching here proves Drop woke and joined the worker.
        let (engine, _) = make_engine(100, 10, Duration::ZERO);
        drop(engine);
    }

    struct FailingBackend;

    impl VideoDecodeBackend for FailingBackend {
        fn backend_id(&self) -> &str {
            "failing"
        }

        fn supported_extensions(&self) -> &[String] {
            &[]
        }

        fn can_handle_magic(&self, _magic_bytes: &[u8]) -> bool {
            false
        }

        fn probe(&self, _path: &Path) -> Result<VideoStreamInfo> {
            Err(MediaError::Decoder("failing backend probe".into()))
        }

        fn frame_pts_table(&self, _path: &Path) -> Result<Vec<u64>> {
            Err(MediaError::Decoder("failing backend pts".into()))
        }

        fn gop_range_for(
            &self,
            _path: &Path,
            _frame_index: u64,
        ) -> Result<crate::backend::GopRange> {
            Err(MediaError::Decoder("failing backend gop".into()))
        }

        fn decode_frame_range(
            &self,
            _session: SessionId,
            _path: &Path,
            _range: crate::backend::GopRange,
        ) -> Result<Vec<DecodedVideoFrame>> {
            Err(MediaError::Decoder("failing backend decode".into()))
        }
    }

    #[test]
    fn backend_errors_propagate_without_caching() {
        let engine =
            StudioVideoEngine::new(Arc::new(FailingBackend), HardwareProfilePref::Auto, None);
        let session = engine.begin_session(path());
        assert!(engine.step_to_frame(session, path(), 1).is_err());
        assert_eq!(engine.cache_stats().0, 0);
    }

    struct MissingFrameBackend;

    impl VideoDecodeBackend for MissingFrameBackend {
        fn backend_id(&self) -> &str {
            "missing-frame"
        }

        fn supported_extensions(&self) -> &[String] {
            &[]
        }

        fn can_handle_magic(&self, _magic_bytes: &[u8]) -> bool {
            false
        }

        fn probe(&self, _path: &Path) -> Result<VideoStreamInfo> {
            Err(MediaError::Decoder("missing-frame probe".into()))
        }

        fn frame_pts_table(&self, _path: &Path) -> Result<Vec<u64>> {
            Ok(vec![])
        }

        fn gop_range_for(
            &self,
            _path: &Path,
            _frame_index: u64,
        ) -> Result<crate::backend::GopRange> {
            Ok(crate::backend::GopRange {
                start_frame: 0,
                end_frame_exclusive: 10,
            })
        }

        fn decode_frame_range(
            &self,
            session: SessionId,
            _path: &Path,
            _range: crate::backend::GopRange,
        ) -> Result<Vec<DecodedVideoFrame>> {
            Ok(vec![DecodedVideoFrame::new(
                session,
                999,
                0,
                1,
                1,
                vec![0; 4],
            )
            .unwrap()])
        }
    }

    #[test]
    fn decoded_range_without_requested_frame_is_an_error() {
        let engine = StudioVideoEngine::new(
            Arc::new(MissingFrameBackend),
            HardwareProfilePref::Auto,
            None,
        );
        let session = engine.begin_session(path());
        assert!(engine.step_to_frame(session, path(), 5).is_err());
        assert_eq!(engine.cache_stats().0, 0);
    }
}
