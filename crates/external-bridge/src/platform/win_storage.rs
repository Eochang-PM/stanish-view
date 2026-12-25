//! Storage locality classification (local fast vs removable vs network/SMB).
//!
//! Uses pure path inspection for UNC paths (`\\server\share`, `\\?\UNC\...`)
//! and Win32 `GetDriveTypeW` (cached with a short TTL) for Windows drive
//! letters. All `unsafe` Win32 calls live strictly inside `external-bridge/src/platform/`
//! (AGENTS.md invariant 6).

use std::path::Path;

/// Coarse I/O latency / locality class of a filesystem path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StorageLocality {
    /// Local fixed disk or RAM disk (NVMe / SATA SSD / local HDD).
    LocalFast,
    /// Removable USB / SD / optical media with higher seek or bus latency.
    Removable,
    /// Network share (UNC `\\server\share` or mapped `DRIVE_REMOTE` SMB/NAS).
    Network,
}

impl StorageLocality {
    /// True when the path resides on a network share (SMB/NAS).
    pub fn is_network(self) -> bool {
        matches!(self, Self::Network)
    }

    /// True when concurrent random I/O should be avoided in favor of
    /// sequential single-item prefetching.
    pub fn is_slow_or_remote(self) -> bool {
        matches!(self, Self::Network | Self::Removable)
    }
}

/// True when `path` is a Windows UNC network path (`\\server\share`,
/// `//server/share`, `\\?\UNC\...`, or `\\.\UNC\...`).
pub fn is_unc_path(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with(r"\\?\unc\") || lower.starts_with(r"\\.\unc\") {
        return true;
    }
    if lower.starts_with(r"\\?\") || lower.starts_with(r"\\.\") {
        return false;
    }
    raw.starts_with(r"\\") || raw.starts_with("//")
}

/// Extracts an ASCII Windows drive letter (`'A'..='Z'`) from `X:\...` or
/// verbatim `\\?\X:\...`.
pub fn drive_root_letter(path: &Path) -> Option<char> {
    let raw = path.to_string_lossy();
    let trimmed = raw
        .strip_prefix(r"\\?\")
        .or_else(|| raw.strip_prefix(r"\\.\"))
        .unwrap_or(&raw);
    let mut chars = trimmed.chars();
    let letter = chars.next()?;
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    if chars.next() != Some(':') {
        return None;
    }
    Some(letter.to_ascii_uppercase())
}

/// Classifies `path` as local, removable, or network storage.
pub fn classify_storage_locality(path: &Path) -> StorageLocality {
    if is_unc_path(path) {
        return StorageLocality::Network;
    }
    #[cfg(windows)]
    {
        if let Some(letter) = drive_root_letter(path) {
            return classify_windows_drive_cached(letter);
        }
    }
    StorageLocality::LocalFast
}

#[cfg(windows)]
fn classify_windows_drive_cached(letter: char) -> StorageLocality {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    const CACHE_TTL: Duration = Duration::from_secs(30);
    static CACHE: OnceLock<Mutex<HashMap<char, (StorageLocality, Instant)>>> = OnceLock::new();

    let now = Instant::now();
    let map = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock() {
        if let Some(&(locality, cached_at)) = guard.get(&letter) {
            if now.saturating_duration_since(cached_at) < CACHE_TTL {
                return locality;
            }
        }
    }
    let locality = query_windows_drive_type(letter);
    if let Ok(mut guard) = map.lock() {
        guard.insert(letter, (locality, now));
    }
    locality
}

#[cfg(windows)]
fn query_windows_drive_type(letter: char) -> StorageLocality {
    use windows::core::PCWSTR;
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;

    // Win32 DRIVE_* constants from WinBase.h.
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;

    let wide: [u16; 4] = [letter as u16, b':' as u16, b'\\' as u16, 0];
    // SAFETY: `wide` is a valid, NUL-terminated UTF-16 drive root path (`X:\`).
    let drive_type = unsafe { GetDriveTypeW(PCWSTR(wide.as_ptr())) };
    match drive_type {
        DRIVE_REMOTE => StorageLocality::Network,
        DRIVE_REMOVABLE | DRIVE_CDROM => StorageLocality::Removable,
        _ => StorageLocality::LocalFast,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unc_detection_handles_standard_and_extended_prefixes() {
        assert!(is_unc_path(Path::new(r"\\nas\studio\shot01.png")));
        assert!(is_unc_path(Path::new("//nas/studio/shot01.png")));
        assert!(is_unc_path(Path::new(r"\\?\UNC\nas\studio\shot01.png")));
        assert!(!is_unc_path(Path::new(r"\\?\C:\local\shot01.png")));
        assert!(!is_unc_path(Path::new(r"C:\local\shot01.png")));
        assert!(!is_unc_path(Path::new("relative/shot01.png")));
    }

    #[test]
    fn drive_root_letter_parses_standard_and_verbatim_paths() {
        assert_eq!(drive_root_letter(Path::new(r"c:\foo\bar.png")), Some('C'));
        assert_eq!(drive_root_letter(Path::new(r"Z:\nas\clip.mp4")), Some('Z'));
        assert_eq!(
            drive_root_letter(Path::new(r"\\?\d:\studio\art.psd")),
            Some('D')
        );
        assert_eq!(drive_root_letter(Path::new(r"\\nas\share\a.png")), None);
        assert_eq!(drive_root_letter(Path::new("a.png")), None);
    }

    #[test]
    fn classify_storage_locality_marks_unc_as_network() {
        assert_eq!(
            classify_storage_locality(Path::new(r"\\nas\share\image.png")),
            StorageLocality::Network
        );
        assert!(StorageLocality::Network.is_network());
        assert!(StorageLocality::Network.is_slow_or_remote());
        assert!(!StorageLocality::Removable.is_network());
        assert!(StorageLocality::Removable.is_slow_or_remote());
        assert!(!StorageLocality::LocalFast.is_slow_or_remote());
    }
}
