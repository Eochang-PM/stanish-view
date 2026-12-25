//! Same-folder image index with Explorer-style natural sort order.
//!
//! [`FolderIndex`] lists the supported images in one directory,
//! sorted so numeric chunks compare numerically (`img2.png` before
//! `img10.png`), and tracks the current entry for next/prev
//! navigation. Scanning is a directory read; callers on the UI thread
//! must run it on a background thread.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

use viewer_core::error::Result;

use crate::decoder::SUPPORTED_EXTENSIONS;

/// Compares two file names in natural order: digit runs compare by
/// numeric value, other runs case-insensitively, with the original
/// strings as a final deterministic tie-break. Zero heap allocations.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut a_iter = a.chars().peekable();
    let mut b_iter = b.chars().peekable();
    loop {
        match (a_iter.peek().copied(), b_iter.peek().copied()) {
            (Some(ac), Some(bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                // Skip leading zeros in each digit run, then compare length
                // and first differing digit without allocating.
                while a_iter.peek() == Some(&'0') {
                    a_iter.next();
                }
                while b_iter.peek() == Some(&'0') {
                    b_iter.next();
                }
                let mut a_len = 0usize;
                let mut b_len = 0usize;
                let mut first_diff = Ordering::Equal;
                loop {
                    let ad = a_iter.peek().copied().filter(char::is_ascii_digit);
                    let bd = b_iter.peek().copied().filter(char::is_ascii_digit);
                    match (ad, bd) {
                        (Some(x), Some(y)) => {
                            if first_diff == Ordering::Equal && x != y {
                                first_diff = x.cmp(&y);
                            }
                            a_iter.next();
                            b_iter.next();
                            a_len += 1;
                            b_len += 1;
                        }
                        (Some(_), None) => {
                            a_iter.next();
                            a_len += 1;
                        }
                        (None, Some(_)) => {
                            b_iter.next();
                            b_len += 1;
                        }
                        (None, None) => break,
                    }
                }
                match a_len.cmp(&b_len).then(first_diff) {
                    Ordering::Equal => {}
                    other => return other,
                }
            }
            (Some(ac), Some(bc)) => match ac.to_ascii_lowercase().cmp(&bc.to_ascii_lowercase()) {
                Ordering::Equal => {
                    a_iter.next();
                    b_iter.next();
                }
                other => return other,
            },
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (None, None) => return a.cmp(b),
        }
    }
}

fn has_supported_image_extension(name: &std::ffi::OsStr) -> bool {
    Path::new(name).extension().is_some_and(|extension| {
        SUPPORTED_EXTENSIONS
            .iter()
            .any(|supported| extension.eq_ignore_ascii_case(supported))
    })
}

fn file_name_cow(path: &Path) -> std::borrow::Cow<'_, str> {
    match path.file_name() {
        Some(name) => name.to_string_lossy(),
        None => path.to_string_lossy(),
    }
}

/// Ordered list of supported images in one folder plus the current
/// selection.
#[derive(Debug, Clone, Default)]
pub struct FolderIndex {
    paths: Vec<PathBuf>,
    current: Option<usize>,
}

impl FolderIndex {
    /// Builds an index from an explicit path list (natural-sorted).
    pub fn new(mut paths: Vec<PathBuf>) -> Self {
        paths.sort_by(|a, b| natural_cmp(&file_name_cow(a), &file_name_cow(b)));
        Self {
            paths,
            current: None,
        }
    }

    /// Scans `dir` for supported image files (non-recursive).
    ///
    /// Filters by extension on `DirEntry::file_name()` and checks
    /// `DirEntry::file_type()` (cached from directory enumeration on Windows)
    /// so network shares (SMB/NAS) never incur per-file `stat` RPCs.
    pub fn scan(dir: &Path) -> Result<Self> {
        if dir.as_os_str().is_empty() {
            return Err(viewer_core::error::MediaError::Decoder(
                "FolderIndex::scan: empty directory path".into(),
            ));
        }
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let file_name = entry.file_name();
            if !has_supported_image_extension(&file_name) {
                continue;
            }
            if !entry.file_type()?.is_file() {
                continue;
            }
            paths.push(entry.path());
        }
        Ok(Self::new(paths))
    }

    /// Scans the folder containing `path` and selects `path` itself.
    pub fn from_path(path: &Path) -> Result<Self> {
        let parent = path.parent().ok_or_else(|| {
            viewer_core::error::MediaError::Decoder(format!(
                "FolderIndex::from_path: '{}' has no parent directory",
                path.display()
            ))
        })?;
        let mut index = Self::scan(parent)?;
        index.select(path);
        Ok(index)
    }

    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    pub fn current_path(&self) -> Option<&Path> {
        self.current
            .and_then(|index| self.paths.get(index))
            .map(PathBuf::as_path)
    }

    /// Selects `path` when it is part of the index (exact match, or
    /// same file name in the same parent directory). Returns whether
    /// the selection changed.
    pub fn select(&mut self, path: &Path) -> bool {
        if let Some(position) = self.paths.iter().position(|candidate| candidate == path) {
            self.current = Some(position);
            return true;
        }
        if let (Some(name), Some(parent)) = (path.file_name(), path.parent()) {
            if let Some(position) = self.paths.iter().position(|candidate| {
                candidate.file_name() == Some(name) && candidate.parent() == Some(parent)
            }) {
                self.current = Some(position);
                return true;
            }
        }
        false
    }

    /// Moves to the next image (wrapping at the end) and returns it.
    pub fn next_path(&mut self) -> Option<PathBuf> {
        if self.paths.is_empty() {
            return None;
        }
        let next = match self.current {
            Some(index) => (index + 1) % self.paths.len(),
            None => 0,
        };
        self.current = Some(next);
        self.paths.get(next).cloned()
    }

    /// Moves to the previous image (wrapping at the start).
    pub fn prev_path(&mut self) -> Option<PathBuf> {
        if self.paths.is_empty() {
            return None;
        }
        let previous = match self.current {
            Some(0) | None => self.paths.len() - 1,
            Some(index) => index - 1,
        };
        self.current = Some(previous);
        self.paths.get(previous).cloned()
    }

    /// Jumps to `index` when in range.
    pub fn jump_to(&mut self, index: usize) -> Option<PathBuf> {
        match self.paths.get(index) {
            Some(path) => {
                self.current = Some(index);
                Some(path.clone())
            }
            None => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(index: &FolderIndex) -> Vec<String> {
        index
            .paths()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn natural_sort_orders_numeric_chunks() {
        let index = FolderIndex::new(vec![
            PathBuf::from("img10.png"),
            PathBuf::from("img2.png"),
            PathBuf::from("img1.png"),
            PathBuf::from("img20.png"),
            PathBuf::from("img3.png"),
        ]);
        assert_eq!(
            names(&index),
            ["img1.png", "img2.png", "img3.png", "img10.png", "img20.png"]
        );
        assert!(natural_cmp("img2.png", "img10.png") == Ordering::Less);
        assert!(
            natural_cmp("a02", "a2") == Ordering::Equal
                || natural_cmp("a02", "a2") != Ordering::Greater
        );
        assert_eq!(natural_cmp("same", "same"), Ordering::Equal);
    }

    #[test]
    fn next_and_prev_wrap_around() {
        let mut index = FolderIndex::new(vec![
            PathBuf::from("img1.png"),
            PathBuf::from("img2.png"),
            PathBuf::from("img10.png"),
        ]);
        assert!(index.select(Path::new("img2.png")));
        assert_eq!(index.current_index(), Some(1));
        assert_eq!(index.next_path().as_deref(), Some(Path::new("img10.png")));
        assert_eq!(index.next_path().as_deref(), Some(Path::new("img1.png")));
        assert_eq!(index.prev_path().as_deref(), Some(Path::new("img10.png")));
        assert_eq!(index.prev_path().as_deref(), Some(Path::new("img2.png")));
        assert_eq!(index.current_path(), Some(Path::new("img2.png")));
        assert_eq!(index.len(), 3);
        assert!(!index.is_empty());
        assert!(!index.select(Path::new("missing.png")));
    }

    #[test]
    fn scan_filters_supported_extensions_only() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["img2.png", "img10.JPG", "notes.txt", "photo.psd"] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let index = FolderIndex::scan(dir.path()).unwrap();
        assert_eq!(names(&index), ["img2.png", "img10.JPG"]);
        let mut from_path = FolderIndex::from_path(&dir.path().join("img10.JPG")).unwrap();
        assert_eq!(from_path.current_index(), Some(1));
        assert_eq!(from_path.prev_path().unwrap(), dir.path().join("img2.png"));
        assert_eq!(from_path.jump_to(1).unwrap(), dir.path().join("img10.JPG"));
        assert!(from_path.jump_to(9).is_none());
    }

    #[test]
    fn empty_index_navigation_is_safe() {
        let mut index = FolderIndex::new(Vec::new());
        assert!(index.is_empty());
        assert_eq!(index.next_path(), None);
        assert_eq!(index.prev_path(), None);
        assert_eq!(index.current_path(), None);
    }
}
