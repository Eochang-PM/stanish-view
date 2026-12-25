//! Windows file-association registration (docs/07), `HKCU` only.
//!
//! Registers, per supported extension, a ProgID with an `open`
//! command, `Capabilities\FileAssociations`, and a
//! `RegisteredApplications` entry, then broadcasts
//! `SHChangeNotify(SHCNE_ASSOCCHANGED)`. Unregister removes only
//! entries belonging to this application and notifies again.
//!
//! All `unsafe` code lives in this file, each block preceded by a
//! `// SAFETY:` comment. The supported-extension list and ProgID
//! derivation are pure and unit tested on every platform.

use viewer_core::error::{MediaError, Result};
use viewer_core::traits::OsAssociationBridge;

/// Extensions this application registers as a default handler for.
/// Exactly the set required by the Batch 1 spec.
pub const SUPPORTED_EXTENSIONS: &[&str] = &[
    ".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp", ".tga", ".tif", ".tiff", ".psd", ".clip",
    ".mp4", ".mov", ".mkv", ".webm", ".avi",
];

/// Application identifier used for ProgIDs and registry entries.
pub const APP_ID: &str = "StAnishView";

/// Friendly application name stored in registry values.
pub const APP_DISPLAY_NAME: &str = "StAnish View";

/// Settings URI opened by [`OsAssociationBridge::open_settings`].
pub const SETTINGS_URI: &str = "ms-settings:defaultapps?registeredAppUser=StAnishView";

/// Derives the per-extension ProgID, e.g. `.png` →
/// `StAnishView.png`. Input may carry a leading dot and any
/// casing; the result is normalized to lowercase.
pub fn prog_id(extension: &str) -> String {
    format!(
        "{APP_ID}.{}",
        extension.trim().trim_start_matches('.').to_lowercase()
    )
}

/// Returns the embedded Windows icon resource ID in `stanish-view.exe`
/// for `extension` (matching `crates/viewer-app/assets/icons/icons.rc` and
/// `installer/StAnishView.iss`). Unknown extensions fall back to `1`.
pub fn icon_resource_id(extension: &str) -> u16 {
    match extension
        .trim()
        .trim_start_matches('.')
        .to_ascii_lowercase()
        .as_str()
    {
        "png" => 101,
        "jpg" | "jpeg" => 102,
        "webp" => 103,
        "gif" => 104,
        "bmp" => 105,
        "tga" => 106,
        "tif" | "tiff" => 107,
        "psd" => 108,
        "mp4" => 109,
        "mov" => 110,
        "mkv" => 111,
        "webm" => 112,
        "avi" => 113,
        "clip" => 114,
        _ => 1,
    }
}

/// Formats the Windows `DefaultIcon` registry value (`"<exe>",-<res_id>`).
pub fn default_icon_value(exe_path: &std::path::Path, extension: &str) -> String {
    format!(
        "\"{}\",-{}",
        exe_path.to_string_lossy(),
        icon_resource_id(extension)
    )
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::c_void;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HWND, WIN32_ERROR};
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteKeyW, RegDeleteValueW, RegOpenKeyExW,
        RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_ALL_ACCESS, KEY_READ,
        KEY_WRITE, REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    use windows::Win32::UI::Shell::{
        SHChangeNotify, ShellExecuteW, SHCNE_ASSOCCHANGED, SHCNF_DWORD,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn check(result: WIN32_ERROR, operation: &str) -> Result<()> {
        if result == ERROR_SUCCESS {
            Ok(())
        } else {
            Err(MediaError::External(format!(
                "{operation} failed with Windows error {}",
                result.0
            )))
        }
    }

    fn close_key(key: HKEY) -> Result<()> {
        // SAFETY: `key` was returned by a successful create/open in
        // this module and is closed exactly once by the caller.
        check(unsafe { RegCloseKey(key) }, "RegCloseKey")
    }

    /// Runs `operation` with an open registry key and closes the key on
    /// every return path, including errors produced by `operation`.
    fn with_key<T>(key: HKEY, operation: impl FnOnce(HKEY) -> Result<T>) -> Result<T> {
        let result = operation(key);
        let close_result = close_key(key);
        result.and_then(|value| close_result.map(|()| value))
    }

    /// Creates (or opens) `subkey_path` under `HKCU` and returns the
    /// open handle; the caller must close it with [`close_key`].
    fn create_key(subkey_path: &str) -> Result<HKEY> {
        let wide = wide_null(subkey_path);
        let mut result_key = HKEY(std::ptr::null_mut());
        // SAFETY: `wide` is NUL-terminated and alive for the call;
        // `result_key` is a valid out-pointer for the handle.
        let status = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(wide.as_ptr()),
                0,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_ALL_ACCESS,
                None,
                &mut result_key,
                None,
            )
        };
        check(status, &format!("RegCreateKeyExW({subkey_path})"))?;
        Ok(result_key)
    }

    /// Opens `subkey_path` under `HKCU` for reading.
    fn open_key_read(subkey_path: &str) -> Result<HKEY> {
        open_key(subkey_path, KEY_READ)
    }

    fn open_key(
        subkey_path: &str,
        access: windows::Win32::System::Registry::REG_SAM_FLAGS,
    ) -> Result<HKEY> {
        let wide = wide_null(subkey_path);
        let mut result_key = HKEY(std::ptr::null_mut());
        // SAFETY: `wide` is NUL-terminated and alive for the call;
        // `result_key` is a valid out-pointer for the handle.
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(wide.as_ptr()),
                0,
                access,
                &mut result_key,
            )
        };
        check(status, &format!("RegOpenKeyExW({subkey_path})"))?;
        Ok(result_key)
    }

    /// Sets a `REG_SZ` value (UTF-16LE, NUL-terminated) under a key
    /// path relative to `HKCU`, creating the key if needed.
    fn set_sz_value(subkey_path: &str, value_name: &str, value: &str) -> Result<()> {
        let key = create_key(subkey_path)?;
        let result = set_sz_on_key(key, value_name, value);
        let close_result = close_key(key);
        result?;
        close_result
    }

    fn set_sz_on_key(key: HKEY, value_name: &str, value: &str) -> Result<()> {
        let wide_name = wide_null(value_name);
        let mut data = Vec::with_capacity(value.len().saturating_mul(2) + 2);
        for unit in value.encode_utf16() {
            data.extend_from_slice(&unit.to_le_bytes());
        }
        data.extend_from_slice(&0u16.to_le_bytes());
        // SAFETY: `wide_name` is NUL-terminated and alive for the
        // call; `data` is a byte slice the API copies from.
        let status =
            unsafe { RegSetValueExW(key, PCWSTR(wide_name.as_ptr()), 0, REG_SZ, Some(&data)) };
        check(status, "RegSetValueExW")
    }

    /// Sets the `(default)` value of a key path under `HKCU`.
    fn set_default_sz(subkey_path: &str, value: &str) -> Result<()> {
        set_sz_value(subkey_path, "", value)
    }

    /// Reads a `REG_SZ` value; returns `Ok(None)` when the key or
    /// value does not exist.
    fn query_sz_value(subkey_path: &str, value_name: &str) -> Result<Option<String>> {
        let key = match open_key_read(subkey_path) {
            Ok(key) => key,
            Err(_) => return Ok(None),
        };
        with_key(key, |key| {
            let wide_name = wide_null(value_name);
            let mut size: u32 = 0;
            // SAFETY: `wide_name` is NUL-terminated and alive for the
            // call; `size` is a valid out-pointer for the byte count.
            let status = unsafe {
                RegQueryValueExW(
                    key,
                    PCWSTR(wide_name.as_ptr()),
                    None,
                    None,
                    None,
                    Some(&mut size),
                )
            };
            if status == ERROR_FILE_NOT_FOUND {
                return Ok(None);
            }
            check(status, "RegQueryValueExW (size probe)")?;
            if size == 0 {
                return Ok(None);
            }
            let mut buffer = vec![0u8; size as usize];
            // SAFETY: `buffer` has `size` bytes of capacity and
            // `wide_name` is alive for the call; the API writes at most
            // `size` bytes.
            let status = unsafe {
                RegQueryValueExW(
                    key,
                    PCWSTR(wide_name.as_ptr()),
                    None,
                    None,
                    Some(buffer.as_mut_ptr()),
                    Some(&mut size),
                )
            };
            check(status, "RegQueryValueExW")?;
            let units: Vec<u16> = buffer
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .take_while(|unit| *unit != 0)
                .collect();
            let text = String::from_utf16_lossy(&units);
            Ok(Some(text))
        })
    }

    /// Deletes a value if its key exists; a missing key or value is
    /// not an error (unregister is idempotent).
    fn delete_value_if_exists(subkey_path: &str, value_name: &str) -> Result<()> {
        let Ok(key) = open_key(subkey_path, KEY_WRITE) else {
            return Ok(());
        };
        let wide_name = wide_null(value_name);
        // SAFETY: `wide_name` is NUL-terminated and alive for the
        // call; `key` is open for write access.
        let status = unsafe { RegDeleteValueW(key, PCWSTR(wide_name.as_ptr())) };
        let close_result = close_key(key);
        if status != ERROR_SUCCESS && status != ERROR_FILE_NOT_FOUND {
            return Err(MediaError::External(format!(
                "RegDeleteValueW({subkey_path}\\{value_name}) failed with Windows error {}",
                status.0
            )));
        }
        close_result
    }

    /// Deletes a key under `HKCU` if present. The key must already
    /// have no subkeys; callers delete children leaf-first.
    fn delete_key_if_exists(subkey_path: &str) -> Result<()> {
        let wide = wide_null(subkey_path);
        // SAFETY: `wide` is NUL-terminated and alive for the call.
        let status = unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(wide.as_ptr())) };
        if status == ERROR_SUCCESS || status == ERROR_FILE_NOT_FOUND {
            Ok(())
        } else {
            Err(MediaError::External(format!(
                "RegDeleteKeyW({subkey_path}) failed with Windows error {}",
                status.0
            )))
        }
    }

    /// Best-effort parent-key cleanup after children were removed:
    /// a non-empty key means other data remains and must be kept, so
    /// only the not-found case is distinguished from success.
    fn try_delete_parent_key(subkey_path: &str) {
        let _ = delete_key_if_exists(subkey_path);
    }

    fn notify_assoc_changed() {
        // SAFETY: SHCNF_DWORD takes no path pointers; both item
        // arguments are null by definition of this flag combination.
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED,
                SHCNF_DWORD,
                None::<*const c_void>,
                None::<*const c_void>,
            )
        };
    }

    /// Windows `HKCU` file-association bridge.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct WindowsOsAssociationBridge;

    impl WindowsOsAssociationBridge {
        pub fn new() -> Self {
            Self
        }
    }

    impl OsAssociationBridge for WindowsOsAssociationBridge {
        fn register(&self) -> Result<()> {
            self.register_extensions(SUPPORTED_EXTENSIONS)
        }

        fn register_extensions(&self, extensions: &[&str]) -> Result<()> {
            let exe = std::env::current_exe().map_err(|error| {
                MediaError::External(format!("failed to locate current executable: {error}"))
            })?;
            if exe.as_os_str().is_empty() {
                return Err(MediaError::External(
                    "current executable path is empty; cannot register associations".into(),
                ));
            }
            let selected: Vec<&str> = SUPPORTED_EXTENSIONS
                .iter()
                .copied()
                .filter(|supported| {
                    extensions.iter().any(|candidate| {
                        let norm = candidate.trim().trim_start_matches('.');
                        supported.trim_start_matches('.').eq_ignore_ascii_case(norm)
                    })
                })
                .collect();
            if selected.is_empty() {
                return self.unregister();
            }
            let command = format!("\"{}\" \"%1\"", exe.to_string_lossy());
            for extension in &selected {
                let id = prog_id(extension);
                set_default_sz(&format!(r"Software\Classes\{id}"), APP_DISPLAY_NAME)?;
                set_default_sz(
                    &format!(r"Software\Classes\{id}\DefaultIcon"),
                    &default_icon_value(&exe, extension),
                )?;
                set_default_sz(
                    &format!(r"Software\Classes\{id}\shell\open\command"),
                    &command,
                )?;
                // Add an OpenWith hint without replacing the extension default association.
                set_sz_value(
                    &format!(r"Software\Classes\{extension}\OpenWithProgids"),
                    &id,
                    "",
                )?;
            }
            let capabilities = format!(r"Software\{APP_ID}\Capabilities");
            set_sz_value(&capabilities, "ApplicationName", APP_DISPLAY_NAME)?;
            set_sz_value(
                &capabilities,
                "ApplicationDescription",
                "StAnish View - image and video viewer",
            )?;
            let file_associations = format!(r"{capabilities}\FileAssociations");
            for extension in &selected {
                set_sz_value(&file_associations, extension, &prog_id(extension))?;
            }
            set_sz_value(
                r"Software\RegisteredApplications",
                APP_ID,
                &format!(r"Software\{APP_ID}\Capabilities"),
            )?;
            notify_assoc_changed();
            Ok(())
        }

        fn unregister(&self) -> Result<()> {
            // Remove only values that still point at our ProgIDs.
            for extension in SUPPORTED_EXTENSIONS {
                let id = prog_id(extension);
                let open_with_progids = format!(r"Software\Classes\{extension}\OpenWithProgids");
                delete_value_if_exists(&open_with_progids, &id)?;
                try_delete_parent_key(&open_with_progids);
                let file_associations = format!(r"Software\{APP_ID}\Capabilities\FileAssociations");
                if query_sz_value(&file_associations, extension)?.as_deref() == Some(id.as_str()) {
                    delete_value_if_exists(&file_associations, extension)?;
                }
                // Delete ProgID subtrees leaf-first.
                delete_key_if_exists(&format!(r"Software\Classes\{id}\DefaultIcon"))?;
                delete_key_if_exists(&format!(r"Software\Classes\{id}\shell\open\command"))?;
                delete_key_if_exists(&format!(r"Software\Classes\{id}\shell\open"))?;
                delete_key_if_exists(&format!(r"Software\Classes\{id}\shell"))?;
                delete_key_if_exists(&format!(r"Software\Classes\{id}"))?;
            }
            try_delete_parent_key(&format!(r"Software\{APP_ID}\Capabilities\FileAssociations"));
            try_delete_parent_key(&format!(r"Software\{APP_ID}\Capabilities"));
            try_delete_parent_key(&format!(r"Software\{APP_ID}"));
            delete_value_if_exists(r"Software\RegisteredApplications", APP_ID)?;
            notify_assoc_changed();
            Ok(())
        }

        fn open_settings(&self) -> Result<()> {
            let operation = wide_null("open");
            let uri = wide_null(SETTINGS_URI);
            // SAFETY: both wide strings are NUL-terminated and alive
            // for the call; a null owner window and empty parameter /
            // directory arguments are valid for ShellExecuteW.
            let result = unsafe {
                ShellExecuteW(
                    HWND::default(),
                    PCWSTR(operation.as_ptr()),
                    PCWSTR(uri.as_ptr()),
                    PCWSTR::null(),
                    PCWSTR::null(),
                    SW_SHOWNORMAL,
                )
            };
            if (result.0 as isize) <= 32 {
                return Err(MediaError::External(format!(
                    "failed to open {SETTINGS_URI} (ShellExecuteW returned {})",
                    result.0 as isize
                )));
            }
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use windows_impl::WindowsOsAssociationBridge;

/// Non-Windows fallback: every operation reports that OS file
/// association registration is unsupported on this platform.
#[cfg(not(windows))]
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedOsAssociationBridge;

#[cfg(not(windows))]
impl UnsupportedOsAssociationBridge {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(not(windows))]
impl OsAssociationBridge for UnsupportedOsAssociationBridge {
    fn register(&self) -> Result<()> {
        Err(MediaError::External(
            "file association registration is unsupported on non-Windows platforms".into(),
        ))
    }

    fn unregister(&self) -> Result<()> {
        Err(MediaError::External(
            "file association registration is unsupported on non-Windows platforms".into(),
        ))
    }

    fn open_settings(&self) -> Result<()> {
        Err(MediaError::External(
            "opening default-app settings is unsupported on non-Windows platforms".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_extensions_match_spec_exactly() {
        assert_eq!(
            SUPPORTED_EXTENSIONS,
            &[
                ".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp", ".tga", ".tif", ".tiff", ".psd",
                ".clip", ".mp4", ".mov", ".mkv", ".webm", ".avi"
            ]
        );
    }

    #[test]
    fn prog_id_derivation_is_normalized() {
        assert_eq!(prog_id(".png"), "StAnishView.png");
        assert_eq!(prog_id("png"), "StAnishView.png");
        assert_eq!(prog_id(".MP4"), "StAnishView.mp4");
        assert_eq!(prog_id("  .Jpeg "), "StAnishView.jpeg");
    }

    #[test]
    fn icon_resource_id_covers_all_supported_extensions() {
        for ext in SUPPORTED_EXTENSIONS {
            assert!(
                icon_resource_id(ext) >= 101,
                "expected dedicated icon resource ID for {ext}"
            );
        }
        assert_eq!(icon_resource_id(".jpg"), icon_resource_id(".jpeg"));
        assert_eq!(icon_resource_id(".tif"), icon_resource_id(".tiff"));
        assert_eq!(icon_resource_id(".psd"), 108);
        assert_eq!(icon_resource_id(".clip"), 114);
        assert_eq!(icon_resource_id(".mp4"), 109);
        assert_eq!(icon_resource_id(".unknown"), 1);
        assert_eq!(
            default_icon_value(std::path::Path::new(r"C:\Apps\stanish-view.exe"), ".psd"),
            r#""C:\Apps\stanish-view.exe",-108"#
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_fallback_reports_unsupported() {
        let bridge = UnsupportedOsAssociationBridge::new();
        assert!(bridge.register().is_err());
        assert!(bridge.unregister().is_err());
        assert!(bridge.open_settings().is_err());
    }
}
