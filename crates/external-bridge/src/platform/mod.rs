//! OS-specific bridges. All `unsafe` code in this crate is
//! confined to this directory (AGENTS.md invariant 6); the
//! platform-independent helpers in [`win_clipboard`] compile and
//! are tested on every platform.

pub mod win_assoc;
pub mod win_clipboard;
pub mod win_storage;

pub use win_storage::{classify_storage_locality, is_unc_path, StorageLocality};

#[cfg(not(windows))]
pub use win_assoc::UnsupportedOsAssociationBridge;
#[cfg(windows)]
pub use win_assoc::WindowsOsAssociationBridge;
#[cfg(not(windows))]
pub use win_clipboard::UnsupportedClipboardBridge;
#[cfg(windows)]
pub use win_clipboard::WindowsClipboardBridge;

use viewer_core::traits::{ClipboardBridge, OsAssociationBridge};

/// Returns the clipboard bridge for the current platform: the real
/// Win32 implementation on Windows, an unsupported-error fallback
/// elsewhere.
pub fn clipboard_bridge() -> Box<dyn ClipboardBridge> {
    #[cfg(windows)]
    {
        Box::new(WindowsClipboardBridge::new())
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedClipboardBridge::new())
    }
}

/// Returns the file-association bridge for the current platform:
/// the real `HKCU` implementation on Windows, an unsupported-error
/// fallback elsewhere.
pub fn association_bridge() -> Box<dyn OsAssociationBridge> {
    #[cfg(windows)]
    {
        Box::new(WindowsOsAssociationBridge::new())
    }
    #[cfg(not(windows))]
    {
        Box::new(UnsupportedOsAssociationBridge::new())
    }
}

/// Returns the total physical RAM of the host machine in MiB, or `None` when
/// unavailable on the current platform.
pub fn system_memory_mb() -> Option<u64> {
    #[cfg(windows)]
    {
        use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
        let mut status = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        // SAFETY: `status` is properly initialized with `dwLength` set to its
        // exact struct size as required by Win32 `GlobalMemoryStatusEx`.
        let ok = unsafe { GlobalMemoryStatusEx(&mut status) }.is_ok();
        if ok && status.ullTotalPhys > 0 {
            Some(status.ullTotalPhys / (1024 * 1024))
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}
