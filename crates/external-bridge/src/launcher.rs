//! External application launching and file-manager reveal.
//!
//! Spawns presets asynchronously with [`std::process::Command::spawn`]
//! (never waits) and expands the `{path}` placeholder in argument
//! templates by literal substitution. Because arguments are passed via
//! `Command::arg` — never through a shell — spaces and non-ASCII
//! (e.g. Japanese) paths stay a single argument, and quoting in a
//! template is preserved verbatim as part of that argument.
//!
//! This module contains no `unsafe` code.

use std::path::Path;
use std::process::Command;

use viewer_core::config::ExternalAppPreset;
use viewer_core::error::{MediaError, Result};

/// Placeholder replaced by the target path in argument templates.
pub const PATH_PLACEHOLDER: &str = "{path}";

/// Launches external applications described by [`ExternalAppPreset`].
#[derive(Debug, Default, Clone, Copy)]
pub struct ExternalAppLauncher;

impl ExternalAppLauncher {
    pub fn new() -> Self {
        Self
    }

    /// Expands every `{path}` occurrence in `arguments` with `path`.
    ///
    /// Substitution is literal and per-argument: arguments are never
    /// split on whitespace, so spaces and Japanese characters in the
    /// path survive, and surrounding quotes in a template (e.g.
    /// `"\"{path}\""`) are kept exactly as written. Arguments without
    /// the placeholder pass through unchanged.
    pub fn expand_arguments(arguments: &[String], path: &Path) -> Vec<String> {
        let rendered = path.to_string_lossy();
        arguments
            .iter()
            .map(|argument| argument.replace(PATH_PLACEHOLDER, &rendered))
            .collect()
    }

    /// Instance convenience wrapper around [`Self::expand_arguments`].
    pub fn expand(&self, arguments: &[String], path: &Path) -> Vec<String> {
        Self::expand_arguments(arguments, path)
    }

    /// Resolves the arguments passed to `Command`: when a preset omits
    /// explicit `arguments`, defaults to passing `path` as the sole argument.
    pub fn resolve_launch_arguments(arguments: &[String], path: &Path) -> Vec<String> {
        if arguments.is_empty() {
            vec![path.to_string_lossy().into_owned()]
        } else {
            Self::expand_arguments(arguments, path)
        }
    }

    /// Spawns `preset` for `path` and returns immediately without
    /// waiting for the child process to exit.
    ///
    /// Rejects invalid presets (via [`ExternalAppPreset::validate`])
    /// and disabled presets. Spawn failures surface as
    /// [`MediaError::External`] carrying the OS error message.
    pub fn launch_preset(&self, preset: &ExternalAppPreset, path: &Path) -> Result<()> {
        preset.validate()?;
        if !preset.enabled {
            return Err(MediaError::External(format!(
                "external app '{}' is disabled",
                preset.id
            )));
        }
        if path.as_os_str().is_empty() {
            return Err(MediaError::External(
                "launch_preset: target path must not be empty".into(),
            ));
        }
        #[cfg(windows)]
        {
            crate::platform::win_launch::launch_windows(
                &preset.id,
                &preset.executable,
                &preset.arguments,
                path,
            )
        }
        #[cfg(target_os = "macos")]
        {
            let is_app_bundle = preset.executable.to_ascii_lowercase().ends_with(".app")
                || Path::new(&preset.executable).is_dir();
            let mut command = if is_app_bundle {
                let mut cmd = Command::new("/usr/bin/open");
                cmd.arg("-a").arg(&preset.executable);
                let simple_path_only = preset.arguments.is_empty()
                    || (preset.arguments.len() == 1
                        && matches!(
                            preset.arguments[0].trim(),
                            "{path}" | "\"{path}\"" | "'{path}'"
                        ));
                if simple_path_only {
                    cmd.arg(path);
                } else {
                    let args = Self::expand_arguments(&preset.arguments, path);
                    cmd.arg("--args").args(&args);
                }
                cmd
            } else {
                let mut cmd = Command::new(&preset.executable);
                if preset.arguments.is_empty() {
                    cmd.arg(path);
                } else {
                    let args = Self::expand_arguments(&preset.arguments, path);
                    cmd.args(&args);
                }
                cmd
            };
            command.spawn().map_err(|error| {
                MediaError::External(format!(
                    "failed to launch external app '{}' ({}): {error}",
                    preset.id, preset.executable
                ))
            })?;
            Ok(())
        }
        #[cfg(all(not(windows), not(target_os = "macos")))]
        {
            let mut command = Command::new(&preset.executable);
            if preset.arguments.is_empty() {
                command.arg(path);
            } else {
                let args = Self::expand_arguments(&preset.arguments, path);
                command.args(&args);
            }
            command.spawn().map_err(|error| {
                MediaError::External(format!(
                    "failed to launch external app '{}' ({}): {error}",
                    preset.id, preset.executable
                ))
            })?;
            // The `Child` handle is intentionally dropped without waiting:
            // the process keeps running detached from the caller.
            Ok(())
        }
    }

    /// Alias for [`Self::launch_preset`].
    pub fn launch(&self, preset: &ExternalAppPreset, path: &Path) -> Result<()> {
        self.launch_preset(preset, path)
    }

    /// Reveals `path` in the OS file manager.
    ///
    /// On Windows this runs `explorer.exe /select,"<path>"` (a single
    /// argument, per docs/04). On macOS it runs `open -R <path>` and
    /// on other Unix systems `xdg-open` on the containing directory.
    pub fn reveal_in_file_manager(&self, path: &Path) -> Result<()> {
        reveal_in_file_manager(path)
    }
}

/// Free-function form of [`ExternalAppLauncher::reveal_in_file_manager`].
pub fn reveal_in_file_manager(path: &Path) -> Result<()> {
    if path.as_os_str().is_empty() {
        return Err(MediaError::External(
            "reveal_in_file_manager: path must not be empty".into(),
        ));
    }
    #[cfg(windows)]
    {
        let rendered = path.to_string_lossy();
        Command::new("explorer.exe")
            .arg(format!("/select,\"{rendered}\""))
            .spawn()
            .map_err(|error| {
                MediaError::External(format!(
                    "failed to launch explorer.exe for {}: {error}",
                    path.display()
                ))
            })?;
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        Command::new("/usr/bin/open")
            .arg("-R")
            .arg(path)
            .spawn()
            .map_err(|error| {
                MediaError::External(format!(
                    "failed to run 'open -R' for {}: {error}",
                    path.display()
                ))
            })?;
        Ok(())
    }
    #[cfg(all(not(windows), not(target_os = "macos")))]
    {
        let target = if path.is_dir() {
            path.to_path_buf()
        } else {
            path.parent()
                .map_or_else(|| path.to_path_buf(), Path::to_path_buf)
        };
        Command::new("xdg-open")
            .arg(&target)
            .spawn()
            .map_err(|error| {
                MediaError::External(format!(
                    "failed to run xdg-open for {}: {error}",
                    target.display()
                ))
            })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preset(arguments: Vec<&str>) -> ExternalAppPreset {
        ExternalAppPreset {
            id: "test-app".into(),
            name: "Test App".into(),
            executable: "test-app.exe".into(),
            arguments: arguments.into_iter().map(str::to_string).collect(),
            enabled: true,
            file_extensions: vec![],
            schema_version: 1,
            extensions: Default::default(),
        }
    }

    #[test]
    fn expand_replaces_placeholder_preserving_spaces_and_japanese() {
        let path = Path::new(r"C:\メディア フォルダ\画像 01.png");
        let expanded = ExternalAppLauncher::expand_arguments(
            &[
                "{path}".to_string(),
                "--input={path}".to_string(),
                "--title".to_string(),
                "plain".to_string(),
            ],
            path,
        );
        assert_eq!(
            expanded,
            vec![
                r"C:\メディア フォルダ\画像 01.png".to_string(),
                "--input=C:\\メディア フォルダ\\画像 01.png".to_string(),
                "--title".to_string(),
                "plain".to_string(),
            ]
        );
    }

    #[test]
    fn expand_keeps_quoted_argument_as_single_template() {
        let path = Path::new("/home/user/日本語 ディレクトリ/ファイル 名.mp4");
        let expanded = ExternalAppLauncher::expand_arguments(
            &["\"{path}\"".to_string(), "'{path}'".to_string()],
            path,
        );
        assert_eq!(
            expanded,
            vec![
                "\"/home/user/日本語 ディレクトリ/ファイル 名.mp4\"".to_string(),
                "'/home/user/日本語 ディレクトリ/ファイル 名.mp4'".to_string(),
            ]
        );
    }

    #[test]
    fn expand_replaces_every_occurrence() {
        let expanded = ExternalAppLauncher::expand_arguments(
            &["{path} -> {path}".to_string()],
            Path::new("a b.txt"),
        );
        assert_eq!(expanded, vec!["a b.txt -> a b.txt".to_string()]);
    }

    #[test]
    fn expand_without_placeholder_is_identity() {
        let expanded = ExternalAppLauncher::expand_arguments(
            &["--fullscreen".to_string(), "two words".to_string()],
            Path::new("ignored.png"),
        );
        assert_eq!(expanded, vec!["--fullscreen", "two words"]);
    }

    #[test]
    fn resolve_launch_arguments_defaults_to_target_path_when_empty() {
        let path = Path::new(r"C:\画像 フォルダ\test.psd");
        assert_eq!(
            ExternalAppLauncher::resolve_launch_arguments(&[], path),
            vec![r"C:\画像 フォルダ\test.psd".to_string()]
        );
    }

    #[test]
    fn launch_rejects_invalid_and_disabled_presets() {
        let launcher = ExternalAppLauncher::new();
        let mut invalid = preset(vec!["{path}"]);
        invalid.executable = String::new();
        assert!(launcher
            .launch_preset(&invalid, Path::new("x.png"))
            .is_err());

        let mut disabled = preset(vec!["{path}"]);
        disabled.enabled = false;
        assert!(launcher
            .launch_preset(&disabled, Path::new("x.png"))
            .is_err());

        let ok = preset(vec!["{path}"]);
        assert!(launcher.launch_preset(&ok, Path::new("")).is_err());
    }

    #[test]
    fn reveal_rejects_empty_path() {
        assert!(reveal_in_file_manager(Path::new("")).is_err());
    }
}
