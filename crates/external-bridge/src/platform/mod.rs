//! OS-specific bridges. All `unsafe` code in this crate is
//! confined to this directory (AGENTS.md invariant 6); the
//! platform-independent helpers in [`win_clipboard`] compile and
//! are tested on every platform.

pub mod win_assoc;
pub mod win_clipboard;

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
