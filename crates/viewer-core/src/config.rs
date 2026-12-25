//! Application configuration (TOML) with schema-versioned extensions
//! and portable-mode config path resolution.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{MediaError, Result};

/// UI display language; Japanese is the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum UiLanguage {
    #[default]
    Ja,
    En,
}

/// UI theme selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ThemeMode {
    #[default]
    System,
    Dark,
    Light,
}

/// Transparent-background checkerboard / solid fill mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TransparentBgMode {
    #[default]
    Checker,
    White,
    Black,
    Gray,
}

/// Image scaling filter selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ScaleFilterMode {
    #[default]
    Smooth,
    Nearest,
    /// Nearest above 200 % zoom, smooth otherwise.
    AutoNearestAbove200,
}

/// Plain mouse-wheel behavior on the canvas (Alt+Wheel performs the other action).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum WheelAction {
    /// Plain wheel steps through folder items; Alt+Wheel zooms.
    #[default]
    Navigate,
    /// Plain wheel zooms around pointer; Alt+Wheel steps through folder items.
    Zoom,
}

/// Hardware profile preference (AGENTS.md invariant 5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum HardwareProfilePref {
    #[default]
    Auto,
    Eco,
    Performance,
    Safe,
}

/// One registered external application preset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExternalAppPreset {
    pub id: String,
    pub name: String,
    pub executable: String,
    pub arguments: Vec<String>,
    pub enabled: bool,
    pub file_extensions: Vec<String>,
    pub schema_version: u32,
    pub extensions: BTreeMap<String, serde_json::Value>,
}

impl Default for ExternalAppPreset {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            executable: String::new(),
            arguments: Vec::new(),
            enabled: true,
            file_extensions: Vec::new(),
            schema_version: 1,
            extensions: BTreeMap::new(),
        }
    }
}

impl ExternalAppPreset {
    /// Rejects empty identifiers, names, and executable paths.
    pub fn validate(&self) -> Result<()> {
        if self.id.trim().is_empty() {
            return Err(MediaError::Config(
                "ExternalAppPreset: id must not be empty".into(),
            ));
        }
        if self.name.trim().is_empty() {
            return Err(MediaError::Config(format!(
                "ExternalAppPreset '{}': name must not be empty",
                self.id
            )));
        }
        if self.executable.trim().is_empty() {
            return Err(MediaError::Config(format!(
                "ExternalAppPreset '{}': executable must not be empty",
                self.id
            )));
        }
        if self.schema_version == 0 {
            return Err(MediaError::Config(format!(
                "ExternalAppPreset '{}': schema_version must be >= 1",
                self.id
            )));
        }
        Ok(())
    }
}

/// Root application configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub schema_version: u32,
    pub language: UiLanguage,
    pub theme: ThemeMode,
    pub transparent_bg: TransparentBgMode,
    pub scale_filter: ScaleFilterMode,
    pub wheel_action: WheelAction,
    pub ui_idle_hide_ms: u64,
    pub single_instance: bool,
    pub hardware_profile: HardwareProfilePref,
    pub ring_buffer_budget_mb: Option<usize>,
    pub auto_check_updates: bool,
    pub skipped_update_version: Option<String>,
    pub last_update_notified_date: Option<String>,
    pub update_repo: Option<String>,
    pub show_full_filename: bool,
    pub screenshot_dir: Option<String>,
    pub external_apps: Vec<ExternalAppPreset>,
    pub shortcuts: BTreeMap<String, String>,
    pub extensions: BTreeMap<String, serde_json::Value>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: 1,
            language: UiLanguage::Ja,
            theme: ThemeMode::System,
            transparent_bg: TransparentBgMode::Checker,
            scale_filter: ScaleFilterMode::Smooth,
            wheel_action: WheelAction::Navigate,
            ui_idle_hide_ms: 2200,
            single_instance: true,
            hardware_profile: HardwareProfilePref::Auto,
            ring_buffer_budget_mb: None,
            auto_check_updates: true,
            skipped_update_version: None,
            last_update_notified_date: None,
            update_repo: None,
            show_full_filename: false,
            screenshot_dir: None,
            external_apps: Vec::new(),
            shortcuts: BTreeMap::new(),
            extensions: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    /// Validates cross-field invariants; called before persisting or
    /// applying the configuration.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version == 0 {
            return Err(MediaError::Config(
                "AppConfig: schema_version must be >= 1".into(),
            ));
        }
        if let Some(mb) = self.ring_buffer_budget_mb {
            if mb == 0 {
                return Err(MediaError::Config(
                    "AppConfig: ring_buffer_budget_mb must be greater than 0 when set".into(),
                ));
            }
        }
        for app in &self.external_apps {
            app.validate()?;
        }
        Ok(())
    }
}

/// Resolves the effective `config.toml` location.
///
/// Portable mode wins when `portable.flag` or a `config.toml` already
/// exists next to the executable; otherwise the config lives under the
/// per-user application-data directory (`APPDATA` on Windows, with an
/// XDG/`HOME` fallback on other platforms).
pub fn resolve_config_path(exe_dir: &Path) -> PathBuf {
    resolve_config_path_with(exe_dir, detect_appdata_base())
}

fn detect_appdata_base() -> Option<PathBuf> {
    non_empty_env("APPDATA")
        .or_else(|| non_empty_env("XDG_CONFIG_HOME"))
        .or_else(|| non_empty_env("HOME").map(|home| home.join(".config")))
        .or_else(|| non_empty_env("USERPROFILE"))
}

/// Returns the user's OS Pictures directory (`%USERPROFILE%\Pictures` on
/// Windows, `$HOME/Pictures` on Unix), falling back to the temp directory.
pub fn default_pictures_dir() -> PathBuf {
    non_empty_env("USERPROFILE")
        .or_else(|| non_empty_env("HOME"))
        .map(|home| home.join("Pictures"))
        .unwrap_or_else(std::env::temp_dir)
}

/// Resolves the quick-screenshot destination directory, defaulting to
/// [`default_pictures_dir`] when `config.screenshot_dir` is unset or blank.
pub fn resolve_screenshot_dir(config: &AppConfig) -> PathBuf {
    config
        .screenshot_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(default_pictures_dir)
}

fn non_empty_env(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn resolve_config_path_with(exe_dir: &Path, appdata_base: Option<PathBuf>) -> PathBuf {
    let portable_flag = exe_dir.join("portable.flag");
    let portable_config = exe_dir.join("config.toml");
    if portable_flag.exists() || portable_config.exists() {
        return portable_config;
    }
    let base = appdata_base.unwrap_or_else(std::env::temp_dir);
    base.join("StAnishView").join("config.toml")
}

/// Loads and validates an application configuration from TOML.
pub fn load_config(path: &Path) -> Result<AppConfig> {
    let text = std::fs::read_to_string(path)?;
    let config: AppConfig = toml::from_str(&text).map_err(|error| {
        MediaError::Config(format!("invalid TOML in {}: {error}", path.display()))
    })?;
    config.validate()?;
    Ok(config)
}

/// Validates and writes an application configuration as TOML.
pub fn save_config(path: &Path, config: &AppConfig) -> Result<()> {
    config.validate()?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let text = toml::to_string(config)
        .map_err(|error| MediaError::Config(format!("cannot serialize configuration: {error}")))?;
    std::fs::write(path, text)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "smv_viewer_core_cfg_{}_{}_{tag}",
            std::process::id(),
            seq
        ));
        std::fs::create_dir_all(&path).expect("temp dir creation must succeed");
        path
    }

    #[test]
    fn app_config_toml_round_trip() {
        let mut cfg = AppConfig {
            schema_version: 3,
            theme: ThemeMode::Dark,
            transparent_bg: TransparentBgMode::Black,
            scale_filter: ScaleFilterMode::AutoNearestAbove200,
            ui_idle_hide_ms: 5000,
            single_instance: false,
            hardware_profile: HardwareProfilePref::Performance,
            ring_buffer_budget_mb: Some(512),
            ..Default::default()
        };
        cfg.external_apps.push(ExternalAppPreset {
            id: "mpc-be".into(),
            name: "MPC-BE".into(),
            executable: "mpc-be64.exe".into(),
            arguments: vec!["/forceend".into()],
            enabled: true,
            file_extensions: vec![".mkv".into(), ".mp4".into()],
            schema_version: 1,
            extensions: BTreeMap::new(),
        });
        cfg.shortcuts.insert("play_pause".into(), "Space".into());
        cfg.extensions
            .insert("beta_feature".into(), serde_json::json!(true));
        cfg.validate().unwrap();

        let serialized = toml::to_string(&cfg).unwrap();
        let back: AppConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(back, cfg);
    }

    #[test]
    fn app_config_partial_toml_uses_defaults() {
        let cfg: AppConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.schema_version, 1);
        assert_eq!(cfg.language, UiLanguage::Ja);
        assert_eq!(cfg.theme, ThemeMode::System);
        assert_eq!(cfg.transparent_bg, TransparentBgMode::Checker);
        assert_eq!(cfg.scale_filter, ScaleFilterMode::Smooth);
        assert_eq!(cfg.ui_idle_hide_ms, 2200);
        assert!(cfg.single_instance);
        assert_eq!(cfg.hardware_profile, HardwareProfilePref::Auto);
        assert_eq!(cfg.ring_buffer_budget_mb, None);
        assert!(cfg.external_apps.is_empty());
        assert!(cfg.shortcuts.is_empty());
        assert!(cfg.extensions.is_empty());

        let preset: ExternalAppPreset = toml::from_str("id = \"x\"\n").unwrap();
        assert_eq!(preset.schema_version, 1);
        assert!(preset.enabled);
        assert!(preset.arguments.is_empty());
        assert!(preset.extensions.is_empty());
    }

    #[test]
    fn ui_language_default_is_ja() {
        assert_eq!(UiLanguage::default(), UiLanguage::Ja);
        assert_eq!(AppConfig::default().language, UiLanguage::Ja);
    }

    #[test]
    fn ui_language_toml_round_trip_ja_and_en() {
        // A bare unit-variant enum is not a valid TOML document root, so
        // round-trip through AppConfig, the only persisted representation.
        for language in [UiLanguage::Ja, UiLanguage::En] {
            let cfg = AppConfig {
                language,
                ..Default::default()
            };
            let serialized = toml::to_string(&cfg).unwrap();
            assert!(serialized.contains(&format!("language = \"{language:?}\"")));
            let back: AppConfig = toml::from_str(&serialized).unwrap();
            assert_eq!(back.language, language);
            assert_eq!(back, cfg);
        }
    }

    #[test]
    fn app_config_without_language_key_defaults_to_ja() {
        // Other keys present, but no `language` key at all.
        let cfg: AppConfig = toml::from_str("schema_version = 1\ntheme = \"Dark\"\n").unwrap();
        assert_eq!(cfg.language, UiLanguage::Ja);
        assert_eq!(cfg.theme, ThemeMode::Dark);
    }

    #[test]
    fn app_config_validation_rejects_bad_values() {
        let cfg = AppConfig {
            schema_version: 0,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        let cfg = AppConfig {
            ring_buffer_budget_mb: Some(0),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        let mut cfg = AppConfig::default();
        cfg.external_apps.push(ExternalAppPreset::default());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn resolve_config_path_prefers_portable_flag() {
        let dir = temp_dir("portable_flag");
        std::fs::write(dir.join("portable.flag"), b"").unwrap();
        let resolved = resolve_config_path_with(&dir, None);
        assert_eq!(resolved, dir.join("config.toml"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_config_path_prefers_existing_portable_config() {
        let dir = temp_dir("portable_config");
        std::fs::write(dir.join("config.toml"), b"").unwrap();
        let resolved = resolve_config_path_with(&dir, Some(PathBuf::from("C:/ignored")));
        assert_eq!(resolved, dir.join("config.toml"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn resolve_config_path_falls_back_to_appdata_base() {
        let dir = temp_dir("no_portable");
        let base = temp_dir("appdata_base");
        let resolved = resolve_config_path_with(&dir, Some(base.clone()));
        assert_eq!(resolved, base.join("StAnishView").join("config.toml"));
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn resolve_config_path_without_base_uses_temp_fallback() {
        let dir = temp_dir("no_base");
        let resolved = resolve_config_path_with(&dir, None);
        assert_eq!(
            resolved,
            std::env::temp_dir().join("StAnishView").join("config.toml")
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn public_resolve_config_path_smoke() {
        let dir = temp_dir("public_smoke");
        let resolved = resolve_config_path(&dir);
        assert!(resolved.ends_with("config.toml"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
