#![forbid(unsafe_code)]

//! macOS clipboard bridge using built-in `pbcopy` and `osascript` tools.
//!
//! Zero `unsafe` code and zero external Objective-C crates required.

use std::path::PathBuf;

use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;
use viewer_core::traits::ClipboardBridge;
#[cfg(target_os = "macos")]
use viewer_core::traits::{validate_copy_files, validate_copy_text};

#[cfg(target_os = "macos")]
use crate::platform::win_clipboard::encode_rgba8_to_png;

/// Escapes a string for inclusion inside an AppleScript double-quoted literal.
pub fn escape_applescript_string(text: &str) -> String {
    text.replace('\\', "\\\\").replace('"', "\\\"")
}

/// macOS clipboard bridge (`pbcopy` for text, `osascript` for PNG images & files).
#[derive(Debug, Default, Clone, Copy)]
pub struct MacClipboardBridge;

impl MacClipboardBridge {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(target_os = "macos")]
impl ClipboardBridge for MacClipboardBridge {
    fn copy_png(&self, buffer: &PixelBuffer) -> Result<()> {
        let png_bytes = encode_rgba8_to_png(buffer.width, buffer.height, &buffer.rgba8)?;
        let temp_path =
            std::env::temp_dir().join(format!("stanish-view-clipboard-{}.png", std::process::id()));
        std::fs::write(&temp_path, &png_bytes).map_err(|error| {
            MediaError::External(format!("failed to stage clipboard PNG: {error}"))
        })?;
        let escaped = escape_applescript_string(&temp_path.to_string_lossy());
        let script =
            format!("set the clipboard to (read (POSIX file \"{escaped}\") as «class PNGf»)");
        let output = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output();
        let _ = std::fs::remove_file(&temp_path);
        let output = output.map_err(|error| {
            MediaError::External(format!("failed to run osascript for image copy: {error}"))
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(MediaError::External(format!(
                "osascript image copy failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn copy_files(&self, paths: &[PathBuf]) -> Result<()> {
        validate_copy_files(paths)?;
        let script = if paths.len() == 1 {
            let escaped = escape_applescript_string(&paths[0].to_string_lossy());
            format!("set the clipboard to (POSIX file \"{escaped}\")")
        } else {
            let items: Vec<String> = paths
                .iter()
                .map(|p| {
                    let escaped = escape_applescript_string(&p.to_string_lossy());
                    format!("(POSIX file \"{escaped}\")")
                })
                .collect();
            format!("set the clipboard to {{{}}}", items.join(", "))
        };
        let output = std::process::Command::new("osascript")
            .args(["-e", &script])
            .output()
            .map_err(|error| {
                MediaError::External(format!("failed to run osascript for file copy: {error}"))
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(MediaError::External(format!(
                "osascript file copy failed: {}",
                stderr.trim()
            )));
        }
        Ok(())
    }

    fn copy_text(&self, text: &str) -> Result<()> {
        use std::io::Write;
        use std::process::{Command, Stdio};

        validate_copy_text(text)?;
        let mut child = Command::new("pbcopy")
            .stdin(Stdio::piped())
            .spawn()
            .map_err(|error| MediaError::External(format!("failed to run pbcopy: {error}")))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes()).map_err(|error| {
                MediaError::External(format!("failed to write to pbcopy: {error}"))
            })?;
        }
        let status = child
            .wait()
            .map_err(|error| MediaError::External(format!("pbcopy wait failed: {error}")))?;
        if !status.success() {
            return Err(MediaError::External(format!("pbcopy exited with {status}")));
        }
        Ok(())
    }
}

#[cfg(not(target_os = "macos"))]
impl ClipboardBridge for MacClipboardBridge {
    fn copy_png(&self, _buffer: &PixelBuffer) -> Result<()> {
        Err(MediaError::External(
            "MacClipboardBridge is only supported on macOS".into(),
        ))
    }

    fn copy_files(&self, _paths: &[PathBuf]) -> Result<()> {
        Err(MediaError::External(
            "MacClipboardBridge is only supported on macOS".into(),
        ))
    }

    fn copy_text(&self, _text: &str) -> Result<()> {
        Err(MediaError::External(
            "MacClipboardBridge is only supported on macOS".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_applescript_string_escapes_quotes_and_backslashes() {
        assert_eq!(
            escape_applescript_string(r#"/Users/test/a"b\c.png"#),
            r#"/Users/test/a\"b\\c.png"#
        );
    }
}
