//! File-system change watching with a real 300 ms debounce.
//!
//! [`FileChangeWatcher`] wraps a `notify` [`RecommendedWatcher`] and
//! coalesces bursts of events arriving inside the debounce window into
//! a single batch. Receiving is blocking with a caller-supplied
//! timeout; `notify` errors are surfaced as [`MediaError::External`]
//! with the underlying cause preserved.
//!
//! This module contains no `unsafe` code.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Duration;

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher as _};
use viewer_core::error::{MediaError, Result};

/// Default debounce window: bursts arriving within this interval are
/// reported as one batch.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(300);

/// Result of one `notify` callback delivery.
type NotifyDelivery = std::result::Result<Event, notify::Error>;

/// Watches files and directories, returning debounced change batches.
pub struct FileChangeWatcher {
    watcher: RecommendedWatcher,
    receiver: Receiver<NotifyDelivery>,
    debounce: Duration,
    watched: Vec<PathBuf>,
}

impl FileChangeWatcher {
    /// Creates a watcher with the default 300 ms debounce.
    pub fn new() -> Result<Self> {
        Self::new_with_debounce(DEFAULT_DEBOUNCE)
    }

    /// Creates a watcher with a custom debounce window. A zero
    /// debounce disables coalescing (each event is its own batch).
    pub fn new_with_debounce(debounce: Duration) -> Result<Self> {
        let (sender, receiver) = mpsc::channel::<NotifyDelivery>();
        let watcher = notify::recommended_watcher(move |result| {
            // A failed send only means the watcher was dropped; the
            // callback itself must not panic.
            let _ = sender.send(result);
        })
        .map_err(|error| MediaError::External(format!("failed to create file watcher: {error}")))?;
        Ok(Self {
            watcher,
            receiver,
            debounce,
            watched: Vec::new(),
        })
    }

    /// The debounce window in effect for this watcher.
    pub fn debounce(&self) -> Duration {
        self.debounce
    }

    /// Paths currently watched (in registration order).
    pub fn watched_paths(&self) -> &[PathBuf] {
        &self.watched
    }

    /// Watches `path`: directories recursively, files non-recursively.
    pub fn watch(&mut self, path: &Path) -> Result<()> {
        let mode = if path.is_dir() {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        self.watch_with_mode(path, mode)
    }

    /// Watches `path` non-recursively (only direct entries inside a directory).
    /// Avoids expensive OS subtree watches (`bWatchSubtree = TRUE`) when only
    /// files in the immediate folder matter.
    pub fn watch_non_recursive(&mut self, path: &Path) -> Result<()> {
        self.watch_with_mode(path, RecursiveMode::NonRecursive)
    }

    /// Watches `path` with an explicit [`RecursiveMode`].
    pub fn watch_with_mode(&mut self, path: &Path, mode: RecursiveMode) -> Result<()> {
        if path.as_os_str().is_empty() {
            return Err(MediaError::External(
                "FileChangeWatcher::watch: path must not be empty".into(),
            ));
        }
        self.watcher.watch(path, mode).map_err(|error| {
            MediaError::External(format!("failed to watch {}: {error}", path.display()))
        })?;
        if !self.watched.contains(&path.to_path_buf()) {
            self.watched.push(path.to_path_buf());
        }
        Ok(())
    }

    /// Blocks up to `timeout` for the next debounced batch of changed
    /// paths. Returns `Ok(None)` when no event arrives in time,
    /// otherwise the deduplicated paths from all events coalesced
    /// within the debounce window.
    pub fn receive(&mut self, timeout: Duration) -> Result<Option<Vec<PathBuf>>> {
        let Some(events) = self.collect_batch(timeout)? else {
            return Ok(None);
        };
        let mut seen = HashSet::new();
        let mut paths = Vec::new();
        for event in &events {
            for path in &event.paths {
                if seen.insert(path.clone()) {
                    paths.push(path.clone());
                }
            }
        }
        Ok(Some(paths))
    }

    /// Blocks up to `timeout` for the next debounced batch of raw
    /// `notify` events. Returns `Ok(None)` when no event arrives in
    /// time.
    pub fn receive_events(&mut self, timeout: Duration) -> Result<Option<Vec<Event>>> {
        self.collect_batch(timeout)
    }

    /// Waits for the first event, then drains everything arriving
    /// within one debounce window into a single batch.
    fn collect_batch(&mut self, timeout: Duration) -> Result<Option<Vec<Event>>> {
        let first = match self.receiver.recv_timeout(timeout) {
            Ok(delivery) => delivery,
            Err(RecvTimeoutError::Timeout) => return Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                return Err(MediaError::External(
                    "file watcher event channel disconnected".into(),
                ));
            }
        };
        let mut batch = vec![first.map_err(notify_error)?];
        if self.debounce.is_zero() {
            return Ok(Some(batch));
        }
        loop {
            match self.receiver.recv_timeout(self.debounce) {
                Ok(Ok(event)) => batch.push(event),
                Ok(Err(error)) => return Err(notify_error(error)),
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(MediaError::External(
                        "file watcher event channel disconnected while debouncing".into(),
                    ));
                }
            }
        }
        Ok(Some(batch))
    }
}

fn notify_error(error: notify::Error) -> MediaError {
    MediaError::External(format!("file watcher error: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn detects_temporary_file_update() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("sample.txt");
        fs::write(&file, "initial").expect("initial write");

        let mut watcher = FileChangeWatcher::new().expect("watcher");
        assert_eq!(watcher.debounce(), Duration::from_millis(300));
        watcher.watch(&file).expect("watch file");

        fs::write(&file, "updated").expect("update write");
        let batch = watcher
            .receive(Duration::from_secs(5))
            .expect("receive")
            .expect("a batch should arrive");
        assert!(
            batch
                .iter()
                .any(|path| path == &file || path.ends_with("sample.txt")),
            "expected changed path for {file:?}, got {batch:?}"
        );
    }

    #[test]
    fn detects_change_inside_watched_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut watcher =
            FileChangeWatcher::new_with_debounce(Duration::from_millis(200)).expect("watcher");
        watcher.watch(dir.path()).expect("watch dir");

        let file = dir.path().join("created.txt");
        fs::write(&file, "hello").expect("create file");
        let batch = watcher
            .receive(Duration::from_secs(5))
            .expect("receive")
            .expect("a batch should arrive");
        assert!(
            batch.iter().any(|path| path.ends_with("created.txt")),
            "expected created.txt in {batch:?}"
        );
    }

    #[test]
    fn bursts_within_debounce_produce_one_event() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("burst.txt");
        fs::write(&file, "0").expect("initial write");

        let mut watcher =
            FileChangeWatcher::new_with_debounce(Duration::from_millis(300)).expect("watcher");
        watcher.watch(&file).expect("watch file");

        // Three rapid writes, all inside one debounce window.
        for value in ["1", "2", "3"] {
            fs::write(&file, value).expect("burst write");
        }
        let first = watcher
            .receive(Duration::from_secs(5))
            .expect("receive")
            .expect("first batch");
        assert!(
            first.iter().any(|path| path.ends_with("burst.txt")),
            "first batch should mention burst.txt: {first:?}"
        );
        // The burst must have been coalesced: no second batch follows
        // promptly.
        let second = watcher
            .receive(Duration::from_millis(600))
            .expect("second receive");
        assert!(second.is_none(), "burst leaked a second batch: {second:?}");
    }

    #[test]
    fn receive_times_out_without_changes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("quiet.txt");
        fs::write(&file, "quiet").expect("write");
        let mut watcher =
            FileChangeWatcher::new_with_debounce(Duration::from_millis(100)).expect("watcher");
        watcher.watch(&file).expect("watch");
        // On macOS, FSEvents may retroactively report the initial file creation
        // that occurred just before `watch()`. Drain any startup event first,
        // then verify that subsequent idle periods time out cleanly.
        #[cfg(target_os = "macos")]
        {
            let _ = watcher.receive(Duration::from_millis(300));
        }
        assert!(watcher
            .receive(Duration::from_millis(300))
            .expect("receive")
            .is_none());
    }

    #[test]
    fn watch_rejects_empty_and_missing_paths() {
        let mut watcher = FileChangeWatcher::new().expect("watcher");
        assert!(watcher.watch(Path::new("")).is_err());
        assert!(watcher
            .watch(Path::new("/definitely/not/a/real/path-xyz.txt"))
            .is_err());
    }

    #[test]
    fn receive_events_returns_raw_events() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("raw.txt");
        fs::write(&file, "a").expect("write");
        let mut watcher =
            FileChangeWatcher::new_with_debounce(Duration::from_millis(150)).expect("watcher");
        watcher.watch(&file).expect("watch");
        thread::sleep(Duration::from_millis(50));
        fs::write(&file, "b").expect("update");
        let events = watcher
            .receive_events(Duration::from_secs(5))
            .expect("receive_events")
            .expect("events");
        assert!(!events.is_empty());
        assert!(events
            .iter()
            .any(|event| event.paths.iter().any(|path| path.ends_with("raw.txt"))));
    }
}
