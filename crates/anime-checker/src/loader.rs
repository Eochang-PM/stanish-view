//! `SessionId`-guarded async LRU image/PSD loader with playback-direction prefetching.
//!
//! Uses `media_image::decode_file` for PNG/JPG/TGA and `media_psd::read_psd_composite_with_size`
//! for fast Stage-1 PSD composite preview decoding. Both release OS file handles immediately
//! after reading into memory (AGENTS.md invariant 5).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};

use rayon::{ThreadPool, ThreadPoolBuilder};
use viewer_core::config::HardwareTuning;
use viewer_core::media::{PixelBuffer, SessionId};

use crate::error::{CheckerError, Result};

/// Synchronously decodes a checker material image (PNG/JPG/TGA) or PSD composite preview.
///
/// OS file handles are closed before decoding finishes.
pub fn decode_checker_image(path: &Path) -> Result<Arc<PixelBuffer>> {
    let is_psd = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("psd"));

    if is_psd {
        let (buf, _file_size) = media_psd::read_psd_composite_with_size(path)?;
        Ok(Arc::new(buf))
    } else {
        let decoded = media_image::decode_file(path)?;
        Ok(decoded.buffer)
    }
}

struct CacheEntry {
    buffer: Arc<PixelBuffer>,
    byte_size: usize,
    last_touch: u64,
}

/// Byte-budgeted LRU cache for decoded checker images.
pub struct CheckerImageCache {
    entries: HashMap<PathBuf, CacheEntry>,
    total_bytes: usize,
    max_bytes: usize,
    tick: u64,
}

impl CheckerImageCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
            max_bytes,
            tick: 0,
        }
    }

    pub fn from_hardware_tuning(tuning: HardwareTuning) -> Self {
        Self::new(tuning.image_cache_budget_mb.saturating_mul(1024 * 1024))
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
    }

    pub fn get(&mut self, path: &Path) -> Option<Arc<PixelBuffer>> {
        self.tick = self.tick.wrapping_add(1);
        let entry = self.entries.get_mut(path)?;
        entry.last_touch = self.tick;
        Some(Arc::clone(&entry.buffer))
    }

    pub fn insert(&mut self, path: PathBuf, buffer: Arc<PixelBuffer>) {
        let byte_size = buffer.rgba8.len();
        if let Some(prev) = self.entries.remove(&path) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.byte_size);
        }
        if byte_size > self.max_bytes {
            return;
        }
        self.tick = self.tick.wrapping_add(1);
        self.entries.insert(
            path,
            CacheEntry {
                buffer,
                byte_size,
                last_touch: self.tick,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(byte_size);

        while self.total_bytes > self.max_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_touch)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
            }
        }
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.total_bytes = 0;
    }
}

/// Completed background decode event delivered to the UI thread.
#[derive(Debug)]
pub struct CheckerLoadEvent {
    pub session_id: SessionId,
    pub path: PathBuf,
    pub result: Result<Arc<PixelBuffer>>,
}

#[derive(Debug, Clone, Copy)]
struct InFlightEntry {
    session_id: SessionId,
    emit_event: bool,
}

/// Non-blocking, `SessionId`-guarded background loader with LRU caching and prefetching.
pub struct AsyncCheckerLoader {
    pool: ThreadPool,
    cache: Arc<Mutex<CheckerImageCache>>,
    in_flight: Arc<Mutex<HashMap<PathBuf, InFlightEntry>>>,
    active_session: Arc<AtomicU64>,
    tx: Sender<CheckerLoadEvent>,
    rx: Mutex<Receiver<CheckerLoadEvent>>,
}

impl AsyncCheckerLoader {
    pub fn new(max_bytes: usize, max_threads: usize) -> Result<Self> {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        let num_threads = cores.clamp(1, max_threads.max(1));
        let pool = ThreadPoolBuilder::new()
            .num_threads(num_threads)
            .thread_name(|i| format!("anime-checker-loader-{i}"))
            .build()
            .map_err(|err| {
                CheckerError::InvalidFolder(format!("failed to create loader thread pool: {err}"))
            })?;
        let (tx, rx) = mpsc::channel();
        Ok(Self {
            pool,
            cache: Arc::new(Mutex::new(CheckerImageCache::new(max_bytes))),
            in_flight: Arc::new(Mutex::new(HashMap::new())),
            active_session: Arc::new(AtomicU64::new(0)),
            tx,
            rx: Mutex::new(rx),
        })
    }

    pub fn from_hardware_tuning(tuning: HardwareTuning) -> Result<Self> {
        let max_bytes = tuning.image_cache_budget_mb.saturating_mul(1024 * 1024);
        Self::new(max_bytes, tuning.image_loader_max_threads)
    }

    /// Advances the active generation guard so in-flight work from older sessions is discarded.
    pub fn begin_session(&self, session_id: SessionId) {
        self.active_session
            .store(session_id.get(), Ordering::SeqCst);
    }

    /// Non-blocking cache lookup (updates LRU recency on hit).
    pub fn get_cached(&self, path: &Path) -> Option<Arc<PixelBuffer>> {
        lock_unpoison(&self.cache).get(path)
    }

    /// Returns true while at least one background decode for the active session is still running.
    pub fn has_in_flight(&self) -> bool {
        let active = self.active_session.load(Ordering::SeqCst);
        lock_unpoison(&self.in_flight)
            .values()
            .any(|entry| entry.session_id.get() == active)
    }

    /// Submits background decode jobs for the current frame and lookahead frames.
    ///
    /// Current-frame items emit [`CheckerLoadEvent`]s on completion; lookahead items
    /// populate the LRU cache silently (and discard themselves if `session_id` becomes stale).
    /// If a path is already being decoded as a silent lookahead and is re-requested in
    /// `paths_current`, its in-flight flag is promoted so the UI receives its completion event.
    pub fn request_frame_and_prefetch(
        &self,
        session_id: SessionId,
        paths_current: &[PathBuf],
        paths_ahead: &[PathBuf],
    ) {
        self.begin_session(session_id);

        for path in paths_current {
            if let Some(buf) = self.get_cached(path) {
                let _ = self.tx.send(CheckerLoadEvent {
                    session_id,
                    path: path.clone(),
                    result: Ok(buf),
                });
                continue;
            }
            self.spawn_decode(session_id, path.clone(), true);
        }

        for path in paths_ahead {
            if lock_unpoison(&self.cache).contains(path) {
                continue;
            }
            self.spawn_decode(session_id, path.clone(), false);
        }
    }

    fn register_or_promote_in_flight(
        in_flight: &Mutex<HashMap<PathBuf, InFlightEntry>>,
        path: &Path,
        session_id: SessionId,
        emit_event: bool,
    ) -> bool {
        let mut map = lock_unpoison(in_flight);
        if let Some(existing) = map.get_mut(path) {
            existing.session_id = session_id;
            if emit_event {
                existing.emit_event = true;
            }
            return false;
        }
        map.insert(
            path.to_path_buf(),
            InFlightEntry {
                session_id,
                emit_event,
            },
        );
        true
    }

    fn spawn_decode(&self, session_id: SessionId, path: PathBuf, emit_event: bool) {
        if !Self::register_or_promote_in_flight(&self.in_flight, &path, session_id, emit_event) {
            return;
        }

        let cache = Arc::clone(&self.cache);
        let in_flight = Arc::clone(&self.in_flight);
        let active_session = Arc::clone(&self.active_session);
        let tx = self.tx.clone();

        self.pool.spawn(move || {
            let _guard = InFlightGuard {
                in_flight: Arc::clone(&in_flight),
                path: path.clone(),
            };

            let current_entry = lock_unpoison(&in_flight).get(&path).copied();
            let Some(start_entry) = current_entry else {
                return;
            };
            if active_session.load(Ordering::SeqCst) != start_entry.session_id.get() {
                return;
            }

            let decoded = decode_checker_image(&path);

            // Insert into cache BEFORE removing from in_flight so concurrent callers
            // either hit the cache or observe the in_flight entry to promote it.
            if let Ok(ref buf) = decoded {
                let latest_session = lock_unpoison(&in_flight)
                    .get(&path)
                    .map_or(start_entry.session_id, |e| e.session_id);
                if active_session.load(Ordering::SeqCst) == latest_session.get() {
                    lock_unpoison(&cache).insert(path.clone(), Arc::clone(buf));
                }
            }

            let final_entry = lock_unpoison(&in_flight)
                .remove(&path)
                .unwrap_or(start_entry);

            if active_session.load(Ordering::SeqCst) != final_entry.session_id.get() {
                return;
            }

            if final_entry.emit_event {
                let _ = tx.send(CheckerLoadEvent {
                    session_id: final_entry.session_id,
                    path,
                    result: decoded,
                });
            }
        });
    }

    /// Non-blocking drain of ready load events, filtering out any stale `SessionId`.
    pub fn poll_ready(&self, expected_session: SessionId) -> Vec<CheckerLoadEvent> {
        let rx = lock_unpoison(&self.rx);
        let mut ready = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if event.session_id == expected_session {
                ready.push(event);
            }
        }
        ready
    }

    pub fn clear_cache(&self) {
        lock_unpoison(&self.cache).clear();
    }
}

struct InFlightGuard {
    in_flight: Arc<Mutex<HashMap<PathBuf, InFlightEntry>>>,
    path: PathBuf,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        lock_unpoison(&self.in_flight).remove(&self.path);
    }
}

fn lock_unpoison<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn in_flight_prefetch_promoted_to_current_emits_event() {
        // Deterministic unit test for the promotion state machine.
        let in_flight = Mutex::new(HashMap::new());
        let path = PathBuf::from("AL_1.png");

        // 1. Silent prefetch registers emit_event = false.
        assert!(AsyncCheckerLoader::register_or_promote_in_flight(
            &in_flight,
            &path,
            SessionId::new(1),
            false,
        ));
        assert!(!lock_unpoison(&in_flight).get(&path).unwrap().emit_event);

        // 2. Concurrent current-frame request promotes emit_event to true without duplicating decode.
        assert!(!AsyncCheckerLoader::register_or_promote_in_flight(
            &in_flight,
            &path,
            SessionId::new(2),
            true,
        ));
        let promoted = *lock_unpoison(&in_flight).get(&path).unwrap();
        assert!(promoted.emit_event);
        assert_eq!(promoted.session_id, SessionId::new(2));

        // 3. Subsequent silent prefetch never demotes emit_event back to false.
        assert!(!AsyncCheckerLoader::register_or_promote_in_flight(
            &in_flight,
            &path,
            SessionId::new(2),
            false,
        ));
        assert!(lock_unpoison(&in_flight).get(&path).unwrap().emit_event);
    }

    #[test]
    fn async_loader_delivers_event_when_prefetch_immediately_promoted_to_current() {
        let tmp = tempfile::TempDir::new().unwrap();
        let psd_path = tmp.path().join("promoted_ts1.psd");
        let buf = PixelBuffer::new(4, 4, vec![180u8; 4 * 4 * 4]).unwrap();
        let bytes = media_psd::write_two_layer_psd_bytes(&buf, &buf, "Base", "Overlay").unwrap();
        std::fs::write(&psd_path, bytes).unwrap();

        let loader = AsyncCheckerLoader::new(1024 * 1024, 1).unwrap();
        let session = SessionId::new(7);

        // Enqueue as lookahead first, then immediately promote as current frame.
        loader.request_frame_and_prefetch(session, &[], std::slice::from_ref(&psd_path));
        loader.request_frame_and_prefetch(session, std::slice::from_ref(&psd_path), &[]);

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut received = Vec::new();
        while Instant::now() < deadline {
            received.extend(loader.poll_ready(session));
            if !received.is_empty() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        assert_eq!(received.len(), 1);
        assert_eq!(received[0].path, psd_path);
        assert!(received[0].result.is_ok());
    }
}
