//! OS-specific bridges. All `unsafe` code in this crate is
//! confined to this directory (AGENTS.md invariant 6); the
//! platform-independent helpers in [`win_clipboard`] compile and
//! are tested on every platform.

#[cfg(all(windows, feature = "experimental-dynamic-hdr"))]
pub mod exp_ai_hdr;
pub mod hdr_d3d11;
pub mod mac_clipboard;
pub mod mac_open_file;
pub mod wasapi_passthrough;
pub mod win_assoc;
pub mod win_clipboard;
pub mod win_launch;
pub mod win_storage;

#[cfg(feature = "experimental-dynamic-hdr")]
pub use hdr_d3d11::{ExpAiHdrStatus, ExpDynamicHdrConfig, ExpDynamicHdrStats};
pub use hdr_d3d11::{
    Hdr10DtmConfig, Hdr10DtmStats, Hdr10StaticMetadata, HdrColorMatrix, HdrColorRange,
    HdrDisplayInfo, HdrFrameFormat, HdrOverlayContent, HdrOverlayTooltip, HdrPgsBitmap,
    HdrPresentParams, HdrTransfer, HdrUpscalerMode, RtxVsrStatus, WindowsHdrPresenter,
};
pub use mac_open_file::{
    install_macos_open_file_handler, set_macos_open_file_wakeup, take_pending_open_files,
};
pub use wasapi_passthrough::{BitstreamByteQueue, BitstreamCodec, BitstreamOutputStream};
pub use win_storage::{classify_storage_locality, is_unc_path, StorageLocality};

#[cfg(target_os = "macos")]
pub use mac_clipboard::MacClipboardBridge;
#[cfg(not(windows))]
pub use win_assoc::UnsupportedOsAssociationBridge;
#[cfg(windows)]
pub use win_assoc::WindowsOsAssociationBridge;
#[cfg(all(not(windows), not(target_os = "macos")))]
pub use win_clipboard::UnsupportedClipboardBridge;
#[cfg(windows)]
pub use win_clipboard::WindowsClipboardBridge;

use viewer_core::traits::{ClipboardBridge, OsAssociationBridge};

/// Returns the clipboard bridge for the current platform: Win32 on
/// Windows, `pbcopy`/`osascript` on macOS, and an unsupported-error
/// fallback elsewhere.
pub fn clipboard_bridge() -> Box<dyn ClipboardBridge> {
    #[cfg(windows)]
    {
        Box::new(WindowsClipboardBridge::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(MacClipboardBridge::new())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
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
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let bytes: u64 = String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .ok()?;
        let mib = bytes / (1024 * 1024);
        (mib > 0).then_some(mib)
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        None
    }
}

/// Returns the live physical screen cursor coordinates `(x, y)` on Windows
/// (useful during OLE file drag-and-drop when `WM_MOUSEMOVE` is not delivered),
/// or `None` on other platforms where the windowing toolkit updates pointer
/// coordinates directly.
pub fn cursor_screen_pos() -> Option<(i32, i32)> {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct WinPoint {
            x: i32,
            y: i32,
        }
        #[link(name = "user32")]
        extern "system" {
            fn GetCursorPos(lp_point: *mut WinPoint) -> i32;
        }
        let mut pt = WinPoint { x: 0, y: 0 };
        // SAFETY: `pt` is a valid, aligned out-parameter for Win32 `GetCursorPos`.
        if unsafe { GetCursorPos(&mut pt) } != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
    #[cfg(not(windows))]
    {
        None
    }
}
