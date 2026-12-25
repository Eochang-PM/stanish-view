//! Background image loading on a bounded `rayon` thread pool.
//!
//! Every visible request is stamped with a monotonically increasing
//! [`SessionId`]. Workers check the generation before decoding and before
//! publishing, and the UI checks it again when applying a result.
use crate::decoder::{decode_file, DecodedImage};
use rayon::{ThreadPool, ThreadPoolBuilder};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use viewer_core::config::AppConfig;
use viewer_core::error::{MediaError, Result};
use viewer_core::media::SessionId;

/// One finished visible load attempt, delivered through the loader channel.
#[derive(Debug)]
pub struct LoadResult {
    pub session_id: SessionId,
    pub path: PathBuf,
    pub result: Result<DecodedImage>,
}

struct CacheEntry {
    image: DecodedImage,
    byte_size: usize,
    last_used: Instant,
}

#[derive(Default)]
struct Cache {
    entries: std::collections::HashMap<PathBuf, CacheEntry>,
    total_bytes: usize,
    budget_bytes: usize,
}

impl Cache {
    fn new(budget_bytes: usize) -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            total_bytes: 0,
            budget_bytes,
        }
    }

    fn contains(&self, path: &Path) -> bool {
        self.entries.contains_key(path)
    }

    fn get(&mut self, path: &Path) -> Option<DecodedImage> {
        let entry = self.entries.get_mut(path)?;
        entry.last_used = Instant::now();
        Some(entry.image.clone())
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.entries.shrink_to_fit();
        self.total_bytes = 0;
    }

    fn remove(&mut self, path: &Path) {
        if let Some(entry) = self.entries.remove(path) {
            self.total_bytes = self.total_bytes.saturating_sub(entry.byte_size);
        }
    }

    fn retain_only(&mut self, keep: Option<&Path>) {
        match keep {
            Some(keep_path) => {
                self.entries.retain(|path, _| path.as_path() == keep_path);
                self.entries.shrink_to_fit();
                self.total_bytes = self.entries.values().map(|e| e.byte_size).sum();
            }
            None => self.clear(),
        }
    }

    fn insert(&mut self, path: PathBuf, image: DecodedImage) {
        let byte_size = image.buffer.rgba8.len();
        if let Some(previous) = self.entries.remove(&path) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.byte_size);
        }
        if byte_size > self.budget_bytes {
            return;
        }
        self.entries.insert(
            path,
            CacheEntry {
                image,
                byte_size,
                last_used: Instant::now(),
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(byte_size);
        while self.total_bytes > self.budget_bytes {
            let Some((victim, _)) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, entry)| (key.clone(), entry.byte_size))
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
            }
        }
    }
}

fn cache_budget_bytes(config: &AppConfig) -> usize {
    if let Some(megabytes) = config.ring_buffer_budget_mb {
        return megabytes.saturating_mul(1024 * 1024);
    }
    config.hardware_profile.tuning().image_cache_budget_mb * 1024 * 1024
}

fn thread_count(config: &AppConfig) -> usize {
    let max_threads = config.hardware_profile.tuning().image_loader_max_threads;
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    cores.clamp(1, max_threads.max(1))
}

fn lock_cache(cache: &Mutex<Cache>) -> MutexGuard<'_, Cache> {
    cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn lock_receiver(receiver: &Mutex<Receiver<LoadResult>>) -> MutexGuard<'_, Receiver<LoadResult>> {
    receiver
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// A bounded-pool asynchronous image loader with an LRU byte-budget cache.
pub struct AsyncImageLoader {
    pool: ThreadPool,
    next_session: Arc<AtomicU64>,
    cache: Arc<Mutex<Cache>>,
    sender: Sender<LoadResult>,
    receiver: Arc<Mutex<Receiver<LoadResult>>>,
    shutdown: Arc<AtomicBool>,
}

impl AsyncImageLoader {
    pub fn new(config: &AppConfig) -> Result<Self> {
        let pool = ThreadPoolBuilder::new()
            .num_threads(thread_count(config))
            .build()
            .map_err(|error| {
                MediaError::Decoder(format!("failed to build image loader pool: {error}"))
            })?;
        let (sender, receiver) = std::sync::mpsc::channel();
        Ok(Self {
            pool,
            next_session: Arc::new(AtomicU64::new(1)),
            cache: Arc::new(Mutex::new(Cache::new(cache_budget_bytes(config)))),
            sender,
            receiver: Arc::new(Mutex::new(receiver)),
            shutdown: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Allocates the next monotonic [`SessionId`].
    pub fn next_session_id(&self) -> SessionId {
        SessionId::new(self.next_session.fetch_add(1, Ordering::SeqCst))
    }

    /// Returns the most recently allocated generation, or zero initially.
    pub fn current_session_id(&self) -> SessionId {
        SessionId::new(self.next_session.load(Ordering::SeqCst).saturating_sub(1))
    }

    fn is_current(next_session: &AtomicU64, session_id: SessionId) -> bool {
        SessionId::new(next_session.load(Ordering::SeqCst).saturating_sub(1)) == session_id
    }

    /// Requests a decode under an explicitly allocated generation.
    pub fn request(&self, path: PathBuf, session_id: SessionId) {
        if self.is_shutdown() || !Self::is_current(&self.next_session, session_id) {
            return;
        }
        if path.as_os_str().is_empty() {
            let _ = self.sender.send(LoadResult {
                session_id,
                path,
                result: Err(MediaError::Decoder("AsyncImageLoader: empty path".into())),
            });
            return;
        }
        let next_session = Arc::clone(&self.next_session);
        let cache = Arc::clone(&self.cache);
        let sender = self.sender.clone();
        self.pool.spawn(move || {
            if !Self::is_current(&next_session, session_id) {
                return;
            }
            let cached = lock_cache(&cache).get(&path);
            let was_cached = cached.is_some();
            let result = match cached {
                Some(image) => Ok(image),
                None => decode_file(&path),
            };
            if !Self::is_current(&next_session, session_id) {
                return;
            }
            if !was_cached {
                if let Ok(image) = &result {
                    lock_cache(&cache).insert(path.clone(), image.clone());
                }
            }
            if !Self::is_current(&next_session, session_id) {
                return;
            }
            let _ = sender.send(LoadResult {
                session_id,
                path,
                result,
            });
        });
    }

    /// Allocates a fresh generation and requests `path`.
    pub fn request_load(&self, path: PathBuf) -> SessionId {
        let session_id = self.next_session_id();
        self.request(path, session_id);
        session_id
    }

    /// Backwards-compatible convenience alias for [`Self::request_load`].
    pub fn load(&self, path: PathBuf) -> SessionId {
        self.request_load(path)
    }

    /// Warms the cache for neighboring paths without emitting UI results.
    pub fn prefetch_neighbors(&self, paths: &[PathBuf]) {
        self.prefetch_neighbors_for_session(None, paths, false);
    }

    /// Session-guarded neighbor prefetch. When `session_id` is provided,
    /// tasks bail out before opening files if the user has already navigated
    /// away. When `sequential` is true (network/removable drives), neighbors
    /// are decoded one-by-one on a single worker task to avoid parallel random
    /// I/O thrashing over SMB/NAS or HDD.
    pub fn prefetch_neighbors_for_session(
        &self,
        session_id: Option<SessionId>,
        paths: &[PathBuf],
        sequential: bool,
    ) {
        if self.is_shutdown() || paths.is_empty() {
            return;
        }
        let filtered: Vec<PathBuf> = paths
            .iter()
            .filter(|path| !path.as_os_str().is_empty())
            .cloned()
            .collect();
        if filtered.is_empty() {
            return;
        }
        if sequential {
            let cache = Arc::clone(&self.cache);
            let shutdown = Arc::clone(&self.shutdown);
            let next_session = Arc::clone(&self.next_session);
            self.pool.spawn(move || {
                for path in filtered {
                    if shutdown.load(Ordering::SeqCst) {
                        return;
                    }
                    if session_id.is_some_and(|sid| !Self::is_current(&next_session, sid)) {
                        return;
                    }
                    if lock_cache(&cache).contains(&path) {
                        continue;
                    }
                    if let Ok(image) = decode_file(&path) {
                        if !shutdown.load(Ordering::SeqCst)
                            && session_id.is_none_or(|sid| Self::is_current(&next_session, sid))
                        {
                            lock_cache(&cache).insert(path, image);
                        }
                    }
                }
            });
            return;
        }
        for path in filtered {
            let cache = Arc::clone(&self.cache);
            let shutdown = Arc::clone(&self.shutdown);
            let next_session = Arc::clone(&self.next_session);
            self.pool.spawn(move || {
                if shutdown.load(Ordering::SeqCst) {
                    return;
                }
                if session_id.is_some_and(|sid| !Self::is_current(&next_session, sid)) {
                    return;
                }
                if lock_cache(&cache).contains(&path) {
                    return;
                }
                if let Ok(image) = decode_file(&path) {
                    if !shutdown.load(Ordering::SeqCst)
                        && session_id.is_none_or(|sid| Self::is_current(&next_session, sid))
                    {
                        lock_cache(&cache).insert(path, image);
                    }
                }
            });
        }
    }

    /// Non-blocking result drain for tests or a UI polling loop.
    pub fn try_recv(&self) -> Option<LoadResult> {
        let Ok(receiver) = self.receiver.try_lock() else {
            return None;
        };
        receiver.try_recv().ok()
    }

    /// Blocking receive for the dedicated result-forwarding thread.
    pub fn recv(&self) -> Option<LoadResult> {
        lock_receiver(&self.receiver).recv().ok()
    }

    /// Blocking receive with timeout for tests and controlled consumers.
    pub fn recv_timeout(&self, timeout: Duration) -> Option<LoadResult> {
        lock_receiver(&self.receiver).recv_timeout(timeout).ok()
    }

    pub fn cached(&self, path: &Path) -> Option<DecodedImage> {
        lock_cache(&self.cache).get(path)
    }

    /// Removes a cached image so the next request decodes the file again.
    pub fn invalidate(&self, path: &Path) {
        lock_cache(&self.cache).remove(path);
    }

    /// Drops all cached still images to reclaim RAM immediately (e.g. when
    /// switching to a heavy video or PSD session).
    pub fn clear_cache(&self) {
        lock_cache(&self.cache).clear();
    }

    /// Drops all cached still images except `keep` (the currently displayed
    /// image) to trim background RAM on window minimize or prolonged idle.
    pub fn retain_only(&self, keep: Option<&Path>) {
        lock_cache(&self.cache).retain_only(keep);
    }

    pub fn cache_len(&self) -> usize {
        lock_cache(&self.cache).entries.len()
    }

    pub fn cache_total_bytes(&self) -> usize {
        lock_cache(&self.cache).total_bytes
    }

    pub fn cache_budget_bytes(&self) -> usize {
        lock_cache(&self.cache).budget_bytes
    }

    /// Wakes a blocking receiver and prevents further visible requests.
    pub fn shutdown(&self) {
        if !self.shutdown.swap(true, Ordering::SeqCst) {
            let _ = self.sender.send(LoadResult {
                session_id: SessionId::new(0),
                path: PathBuf::new(),
                result: Err(MediaError::External("image loader shut down".into())),
            });
        }
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }
}

impl Drop for AsyncImageLoader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, Rgba};
    use viewer_core::config::HardwareProfilePref;

    fn write_png(path: &Path, width: u32, height: u32) {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_fn(width, height, |x, _| Rgba([x as u8, 10, 20, 255]));
        img.save_with_format(path, image::ImageFormat::Png).unwrap();
    }

    fn config_with(profile: HardwareProfilePref, ring: Option<usize>) -> AppConfig {
        AppConfig {
            hardware_profile: profile,
            ring_buffer_budget_mb: ring,
            ..AppConfig::default()
        }
    }

    #[test]
    fn cache_budget_by_hardware_profile_and_override() {
        let eco = AsyncImageLoader::new(&config_with(HardwareProfilePref::Eco, None)).unwrap();
        assert_eq!(eco.cache_budget_bytes(), 40 * 1024 * 1024);
        let auto = AsyncImageLoader::new(&config_with(HardwareProfilePref::Auto, None)).unwrap();
        assert_eq!(auto.cache_budget_bytes(), 64 * 1024 * 1024);
        let perf =
            AsyncImageLoader::new(&config_with(HardwareProfilePref::Performance, None)).unwrap();
        assert_eq!(perf.cache_budget_bytes(), 128 * 1024 * 1024);
        let safe = AsyncImageLoader::new(&config_with(HardwareProfilePref::Safe, None)).unwrap();
        assert_eq!(safe.cache_budget_bytes(), 24 * 1024 * 1024);
        let overridden =
            AsyncImageLoader::new(&config_with(HardwareProfilePref::Performance, Some(7))).unwrap();
        assert_eq!(overridden.cache_budget_bytes(), 7 * 1024 * 1024);
        assert_eq!(
            thread_count(&config_with(HardwareProfilePref::Safe, None)),
            1
        );
        assert!(thread_count(&config_with(HardwareProfilePref::Eco, None)) <= 2);
        assert!(thread_count(&config_with(HardwareProfilePref::Auto, None)) <= 4);
        assert!(thread_count(&config_with(HardwareProfilePref::Performance, None)) <= 8);
    }

    #[test]
    fn load_completion_delivers_decoded_image() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one.png");
        write_png(&path, 3, 2);
        let loader = AsyncImageLoader::new(&AppConfig::default()).unwrap();
        let session = loader.request_load(path.clone());
        let result = loader
            .recv_timeout(Duration::from_secs(10))
            .expect("load result");
        assert_eq!(result.session_id, session);
        let image = result.result.unwrap();
        assert_eq!((image.buffer.width, image.buffer.height), (3, 2));
        assert_eq!(image.source_format, "png");
        assert_eq!(loader.cache_len(), 1);
        assert!(loader.cached(&path).is_some());
    }

    #[test]
    fn invalidate_reloads_updated_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("updated.png");
        write_png(&path, 2, 2);
        let loader = AsyncImageLoader::new(&AppConfig::default()).unwrap();

        let first_session = loader.request_load(path.clone());
        let first = loader
            .recv_timeout(Duration::from_secs(10))
            .expect("first load result");
        assert_eq!(first.session_id, first_session);
        let first = first.result.unwrap();
        assert_eq!((first.buffer.width, first.buffer.height), (2, 2));
        assert!(loader.cached(&path).is_some());
        assert!(loader.cache_total_bytes() > 0);

        let updated: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(4, 3, Rgba([200, 100, 50, 255]));
        updated
            .save_with_format(&path, image::ImageFormat::Png)
            .unwrap();
        loader.invalidate(&path);
        assert!(loader.cached(&path).is_none());
        assert_eq!(loader.cache_len(), 0);
        assert_eq!(loader.cache_total_bytes(), 0);

        let second_session = loader.request_load(path.clone());
        let second = loader
            .recv_timeout(Duration::from_secs(10))
            .expect("second load result");
        assert_eq!(second.session_id, second_session);
        let second = second.result.unwrap();
        assert_eq!((second.buffer.width, second.buffer.height), (4, 3));
        assert_eq!(&second.buffer.rgba8[..4], &[200, 100, 50, 255]);
    }

    #[test]
    fn stale_request_is_discarded_before_decode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stale.png");
        write_png(&path, 2, 2);
        let loader = AsyncImageLoader::new(&AppConfig::default()).unwrap();
        let stale = loader.next_session_id();
        let _current = loader.next_session_id();
        loader.request(path.clone(), stale);
        std::thread::sleep(Duration::from_millis(300));
        assert!(loader.try_recv().is_none());
        let session = loader.request_load(path);
        let result = loader.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(result.session_id, session);
        assert!(result.result.is_ok());
    }

    #[test]
    fn cache_budget_clamps_oversized_entries() {
        let mut cache = Cache::new(3);
        let image = DecodedImage {
            buffer: Arc::new(
                viewer_core::media::PixelBuffer::new(1, 1, vec![1, 2, 3, 255]).unwrap(),
            ),
            color: viewer_core::color::ColorMetadata::default(),
            source_format: "png".into(),
            has_icc_profile: false,
            file_size_bytes: 4,
        };
        cache.insert(PathBuf::from("big.png"), image);
        assert_eq!(cache.entries.len(), 0);
        assert_eq!(cache.total_bytes, 0);
    }

    #[test]
    fn cache_enforces_lru_byte_budget() {
        let mut cache = Cache::new(4);
        for name in ["a.png", "b.png"] {
            let image = DecodedImage {
                buffer: Arc::new(
                    viewer_core::media::PixelBuffer::new(1, 1, vec![1, 2, 3, 255]).unwrap(),
                ),
                color: viewer_core::color::ColorMetadata::default(),
                source_format: "png".into(),
                has_icc_profile: false,
                file_size_bytes: 4,
            };
            cache.insert(PathBuf::from(name), image);
        }
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.total_bytes, 4);
    }

    #[test]
    fn prefetch_neighbors_warms_cache_without_results() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.png");
        let second = dir.path().join("b.png");
        write_png(&first, 2, 2);
        write_png(&second, 2, 2);
        let loader = AsyncImageLoader::new(&AppConfig::default()).unwrap();
        loader.prefetch_neighbors(&[first.clone(), second.clone()]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && loader.cache_len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(loader.cache_len(), 2);
        assert!(loader.try_recv().is_none());
        loader.clear_cache();
        assert_eq!(loader.cache_len(), 0);
        assert_eq!(loader.cache_total_bytes(), 0);
    }

    #[test]
    fn prefetch_neighbors_for_session_skips_stale_and_runs_sequential() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("a.png");
        let second = dir.path().join("b.png");
        write_png(&first, 2, 2);
        write_png(&second, 2, 2);
        let loader = AsyncImageLoader::new(&AppConfig::default()).unwrap();
        let stale = loader.next_session_id();
        let current = loader.next_session_id();
        // Stale session prefetch must not populate cache.
        loader.prefetch_neighbors_for_session(Some(stale), std::slice::from_ref(&first), true);
        std::thread::sleep(Duration::from_millis(120));
        assert_eq!(loader.cache_len(), 0);
        // Current session sequential prefetch warms both files cleanly.
        loader.prefetch_neighbors_for_session(
            Some(current),
            &[first.clone(), second.clone()],
            true,
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline && loader.cache_len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(loader.cache_len(), 2);
        assert!(loader.cached(&first).is_some());
        assert!(loader.cached(&second).is_some());
    }
}
