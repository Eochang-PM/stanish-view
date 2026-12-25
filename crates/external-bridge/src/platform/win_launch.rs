//! Windows-native external application launching via `ShellExecuteW`.
//!
//! Many Windows creative applications (such as CLIP STUDIO PAINT, SAI, Live2D,
//! After Effects, and MFC/Qt tools) silently open an empty window when passed:
//! - a verbatim `\\?\` path prefix produced by `std::fs::canonicalize`,
//! - forward slashes `/` instead of backslashes `\`,
//! - an unquoted path argument (Rust `Command::arg` omits quotes when a path
//!   has no spaces, whereas Windows Explorer always passes `"%1"`),
//! - double-escaped quotes from a `"{path}"` template,
//! - a launcher hub executable (`CLIPStudio.exe`) instead of the sibling editor
//!   (`CLIPStudioPaint.exe`), or
//! - a `.lnk` shortcut passed to `CreateProcessW`.
//!
//! Normalizing the path, resolving known launcher-hub siblings, and invoking
//! `ShellExecuteW("open", exe, params, exe_dir, SW_SHOWNORMAL)` mirrors Windows
//! Explorer's own "Open with" behavior so virtually all Windows apps load the
//! target file reliably and activate their window in the foreground.

use std::path::{Path, PathBuf};

/// Strips `\\?\` / `\\?\UNC\` verbatim prefixes, normalizes `/` to `\`, and
/// resolves relative paths against the current working directory.
pub fn normalize_windows_path(path: &Path) -> String {
    let raw = if path.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    normalize_windows_path_str(&raw.to_string_lossy())
}

/// Pure string helper for [`normalize_windows_path`] (testable on every OS).
pub fn normalize_windows_path_str(raw: &str) -> String {
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    stripped.replace('/', r"\")
}

/// Resolves known launcher-hub executables to their actual editor binary when
/// the sibling editor exists on disk (e.g. `CLIPStudio.exe` ->
/// `..\CLIP STUDIO PAINT\CLIPStudioPaint.exe`).
pub fn resolve_windows_executable(exe: &Path) -> PathBuf {
    let clean = PathBuf::from(normalize_windows_path_str(&exe.to_string_lossy()));
    let is_clip_studio_hub = clean
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("CLIPStudio.exe"));
    if is_clip_studio_hub {
        if let Some(dir) = clean.parent() {
            let same_dir = dir.join("CLIPStudioPaint.exe");
            if same_dir.is_file() {
                return same_dir;
            }
            if let Some(parent) = dir.parent() {
                let sibling = parent.join("CLIP STUDIO PAINT").join("CLIPStudioPaint.exe");
                if sibling.is_file() {
                    return sibling;
                }
            }
        }
    }
    clean
}

/// Formats the `lpParameters` string for `ShellExecuteW`, always quoting the
/// expanded file path cleanly (matching Explorer's `"%1"` convention) without
/// introducing double-escaped quotes when a template already wrote `"{path}"`.
pub fn format_windows_shell_params(arguments: &[String], clean_path: &str) -> String {
    if arguments.is_empty() {
        return format!("\"{clean_path}\"");
    }
    let mut parts = Vec::with_capacity(arguments.len());
    for arg in arguments {
        let trimmed = arg.trim();
        if trimmed == "{path}" || trimmed == "\"{path}\"" || trimmed == "'{path}'" {
            parts.push(format!("\"{clean_path}\""));
            continue;
        }
        let expanded = arg.replace("{path}", clean_path);
        let already_quoted =
            expanded.len() >= 2 && expanded.starts_with('"') && expanded.ends_with('"');
        if already_quoted {
            parts.push(expanded);
        } else if expanded.contains([' ', '\t']) {
            parts.push(format!("\"{expanded}\""));
        } else {
            parts.push(expanded);
        }
    }
    parts.join(" ")
}

#[cfg(windows)]
pub fn launch_windows(
    preset_id: &str,
    executable: &str,
    arguments: &[String],
    path: &Path,
) -> viewer_core::error::Result<()> {
    use viewer_core::error::MediaError;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    let resolved_exe = resolve_windows_executable(Path::new(executable));
    let exe_str = resolved_exe.to_string_lossy();
    let clean_path = normalize_windows_path(path);
    let params = format_windows_shell_params(arguments, &clean_path);

    let verb_w = wide_null("open");
    let exe_w = wide_null(&exe_str);
    let params_w = wide_null(&params);
    let work_dir_w = resolved_exe
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .map(|dir| wide_null(&dir.to_string_lossy()));
    let work_dir_ptr = work_dir_w
        .as_ref()
        .map_or(PCWSTR::null(), |buf| PCWSTR(buf.as_ptr()));

    // SAFETY: All wide strings are NUL-terminated and live across the call.
    // `ShellExecuteW` returns an `HINSTANCE` whose integer value `> 32`
    // indicates success per Microsoft Win32 documentation.
    let result = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(verb_w.as_ptr()),
            PCWSTR(exe_w.as_ptr()),
            PCWSTR(params_w.as_ptr()),
            work_dir_ptr,
            SW_SHOWNORMAL,
        )
    };
    let code = result.0 as isize;
    if code <= 32 {
        return Err(MediaError::External(format!(
            "failed to launch external app '{preset_id}' ({exe_str}): ShellExecuteW error code {code}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_windows_path_strips_verbatim_prefixes_and_slashes() {
        assert_eq!(
            normalize_windows_path_str(r"\\?\D:\art/work\sample.clip"),
            r"D:\art\work\sample.clip"
        );
        assert_eq!(
            normalize_windows_path_str(r"\\?\UNC\nas\share/illust.psd"),
            r"\\nas\share\illust.psd"
        );
        assert_eq!(
            normalize_windows_path_str(r"C:/Users/demo/image 01.png"),
            r"C:\Users\demo\image 01.png"
        );
    }

    #[test]
    fn format_windows_shell_params_always_quotes_path_without_double_quoting() {
        let p = r"D:\art\test.clip";
        assert_eq!(format_windows_shell_params(&[], p), r#""D:\art\test.clip""#);
        assert_eq!(
            format_windows_shell_params(&["{path}".to_owned()], p),
            r#""D:\art\test.clip""#
        );
        assert_eq!(
            format_windows_shell_params(&["\"{path}\"".to_owned()], p),
            r#""D:\art\test.clip""#
        );
        assert_eq!(
            format_windows_shell_params(&["--open".to_owned(), "{path}".to_owned()], p),
            r#"--open "D:\art\test.clip""#
        );
    }

    #[cfg(windows)]
    #[test]
    fn resolve_windows_executable_maps_clip_studio_hub_to_sibling_paint_when_present() {
        let temp = tempfile::tempdir().expect("tempdir");
        let hub_dir = temp.path().join("CLIP STUDIO");
        let paint_dir = temp.path().join("CLIP STUDIO PAINT");
        std::fs::create_dir_all(&hub_dir).expect("hub dir");
        std::fs::create_dir_all(&paint_dir).expect("paint dir");
        let hub_exe = hub_dir.join("CLIPStudio.exe");
        let paint_exe = paint_dir.join("CLIPStudioPaint.exe");
        std::fs::write(&hub_exe, b"").expect("hub exe");
        std::fs::write(&paint_exe, b"").expect("paint exe");

        assert_eq!(resolve_windows_executable(&hub_exe), paint_exe);
    }
}
