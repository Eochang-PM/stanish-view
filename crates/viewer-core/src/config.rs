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
    Smooth,
    Nearest,
    /// Zoom-adaptive interpolation: smooth/mipmapped when zoomed out,
    /// progressively transitioning to crisp nearest-neighbor when zoomed in.
    #[default]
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

/// Optional real-time GPU upscaling / sharpening mode for video playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoUpscalerMode {
    /// Standard 9-tap Catmull-Rom (no extra sharpening or super-resolution).
    #[default]
    Off,
    /// AMD FidelityFX CAS (Contrast Adaptive Sharpening) — subtle, zero-ringing detail boost.
    Cas,
    /// AMD FidelityFX FSR 1.0-inspired edge-adaptive directional upscaling + mild RCAS.
    Fsr,
    /// Anime4K-inspired gradient-guided line-art thinning & restoration for cel animation.
    Anime4k,
    /// Windows NVIDIA RTX Video Super Resolution via D3D11 Video Processor
    /// (automatically falls back to FSR on non-RTX GPUs or non-Windows).
    RtxVsr,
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

/// Unified resource-tuning parameters derived from [`HardwareProfilePref`].
///
/// Keeps high-spec (`Auto` / `Performance`) machines snappy while cutting
/// redundant thread pools, decoder frame buffers, and resident CPU image
/// duplicates, and constrains low-spec (`Safe` / `Eco`) machines to lean RAM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HardwareTuning {
    /// Video ring-buffer budget in MiB (when no explicit override is set).
    pub video_ring_budget_mb: usize,
    /// Hard upper bound on decoded frames retained in the streaming window.
    pub video_max_window_frames: usize,
    /// Maximum recycled raw frame buffers kept in the streaming free pool.
    pub video_max_free_buffers: usize,
    /// Maximum pre-warmed frames retained in `loop_head` for seamless looping.
    pub video_max_loop_head_frames: usize,
    /// Decoder thread count passed via FFmpeg input `-threads` for playback.
    pub ffmpeg_decode_threads: u32,
    /// Still-image LRU cache budget in MiB (when no explicit override is set).
    pub image_cache_budget_mb: usize,
    /// Upper cap on `AsyncImageLoader` Rayon worker threads.
    pub image_loader_max_threads: usize,
    /// Byte threshold above which a still image / PSD Stage-1 CPU pixel buffer
    /// is evicted after GPU upload and reloaded on demand for copy/export.
    pub cpu_image_evict_threshold_bytes: usize,
    /// Maximum GPU mip levels (including base level 0) generated for still images.
    pub still_gpu_max_mip_levels: u32,
    /// Maximum long-edge resolution for Tier-1 (fit/zoomed-out) GPU textures
    /// of oversized still images / PSDs before zooming triggers a seamless
    /// full-resolution Tier-2 upgrade.
    pub still_tier1_max_dim: u32,
    /// Number of neighboring still images prefetched on local fast storage.
    pub prefetch_neighbor_count: usize,
}

impl HardwareProfilePref {
    /// Returns the unified resource-tuning table for this effective profile.
    pub const fn tuning(self) -> HardwareTuning {
        const MIB: usize = 1024 * 1024;
        match self {
            Self::Safe => HardwareTuning {
                video_ring_budget_mb: 24,
                video_max_window_frames: 12,
                video_max_free_buffers: 2,
                video_max_loop_head_frames: 4,
                ffmpeg_decode_threads: 2,
                image_cache_budget_mb: 24,
                image_loader_max_threads: 1,
                cpu_image_evict_threshold_bytes: 16 * MIB,
                still_gpu_max_mip_levels: 5,
                still_tier1_max_dim: 2048,
                prefetch_neighbor_count: 1,
            },
            Self::Eco => HardwareTuning {
                video_ring_budget_mb: 36,
                video_max_window_frames: 16,
                video_max_free_buffers: 2,
                video_max_loop_head_frames: 6,
                ffmpeg_decode_threads: 3,
                image_cache_budget_mb: 40,
                image_loader_max_threads: 2,
                cpu_image_evict_threshold_bytes: 32 * MIB,
                still_gpu_max_mip_levels: 6,
                still_tier1_max_dim: 3072,
                prefetch_neighbor_count: 1,
            },
            Self::Auto => HardwareTuning {
                video_ring_budget_mb: 48,
                video_max_window_frames: 20,
                video_max_free_buffers: 3,
                video_max_loop_head_frames: 6,
                ffmpeg_decode_threads: 4,
                image_cache_budget_mb: 64,
                image_loader_max_threads: 4,
                cpu_image_evict_threshold_bytes: 64 * MIB,
                still_gpu_max_mip_levels: 6,
                still_tier1_max_dim: 4096,
                prefetch_neighbor_count: 2,
            },
            Self::Performance => HardwareTuning {
                video_ring_budget_mb: 96,
                video_max_window_frames: 32,
                video_max_free_buffers: 4,
                video_max_loop_head_frames: 8,
                ffmpeg_decode_threads: 6,
                image_cache_budget_mb: 128,
                image_loader_max_threads: 8,
                cpu_image_evict_threshold_bytes: 160 * MIB,
                still_gpu_max_mip_levels: 7,
                still_tier1_max_dim: 4096,
                prefetch_neighbor_count: 2,
            },
        }
    }
}

/// Resolves `HardwareProfilePref::Auto` against host physical RAM and logical
/// CPU core count so low-spec machines automatically use tighter cache and
/// thread budgets without slowing down mid/high-spec PCs. Explicit user
/// selections (`Eco`, `Performance`, `Safe`) are returned unchanged.
pub fn resolve_effective_hardware_profile(
    pref: HardwareProfilePref,
    total_ram_mb: Option<u64>,
    logical_cores: usize,
) -> HardwareProfilePref {
    if pref != HardwareProfilePref::Auto {
        return pref;
    }
    if total_ram_mb.is_some_and(|mb| mb <= 4_608) || logical_cores <= 2 {
        HardwareProfilePref::Safe
    } else if total_ram_mb.is_some_and(|mb| mb <= 8_704) || logical_cores <= 4 {
        HardwareProfilePref::Eco
    } else {
        HardwareProfilePref::Auto
    }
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

/// Persisted configuration for native HDR10 / HLG Dynamic Tone Mapping (DTM).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Hdr10DtmSettings {
    pub enabled: bool,
    pub strength: f32,
    pub midtone_lift: f32,
    pub shadow_tighten: f32,
    pub display_max_override_nits: f32,
    pub respect_hdr10_plus: bool,
}

impl Default for Hdr10DtmSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            strength: 0.70,
            midtone_lift: 0.0,
            shadow_tighten: 0.0,
            display_max_override_nits: 0.0,
            respect_hdr10_plus: true,
        }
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
    pub default_stroke_width: f32,
    pub video_seek_seconds: u32,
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
    /// Opt-in advanced video player mode (multi-track subtitles & audio,
    /// surround output, and future HDR / upscaling features). Default `false`
    /// keeps the lean studio UI and minimal resource footprint untouched.
    pub advanced_video_player: bool,
    /// When `true` in advanced video player mode, downmix surround audio to
    /// 2.0ch stereo even on multi-channel speaker setups.
    pub audio_stereo_downmix: bool,
    /// When `true` on Windows in advanced video player mode, attempt WASAPI
    /// Exclusive IEC61937 bitstream passthrough (Dolby Atmos / TrueHD / E-AC3 /
    /// AC3 / DTS-HD MA / DTS:X) with automatic fallback to PCM.
    pub audio_bitstream_passthrough: bool,
    /// Optional GPU upscaling / sharpening mode for video playback (default `Off`).
    pub video_upscaler: VideoUpscalerMode,
    /// Persisted UI quick-toggle: forces HDR videos to BT.2390 SDR tone-mapping.
    pub hdr_force_sdr: bool,
    /// Persisted UI quick-toggle: enables NVIDIA RTX Video HDR on SDR videos.
    pub rtx_hdr_enabled: bool,
    /// Persisted UI quick-toggle: bypasses the configured GPU upscaler (`補正なし`).
    pub upscaler_bypass: bool,
    /// Native HDR10 / HLG Dynamic Tone Mapping (DTM) settings.
    pub hdr10_dtm: Hdr10DtmSettings,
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
            scale_filter: ScaleFilterMode::AutoNearestAbove200,
            wheel_action: WheelAction::Navigate,
            default_stroke_width: 3.0,
            video_seek_seconds: 5,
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
            advanced_video_player: false,
            audio_stereo_downmix: false,
            audio_bitstream_passthrough: false,
            video_upscaler: VideoUpscalerMode::Off,
            hdr_force_sdr: false,
            rtx_hdr_enabled: false,
            upscaler_bypass: false,
            hdr10_dtm: Hdr10DtmSettings::default(),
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
        if !self.default_stroke_width.is_finite()
            || !(0.4..=24.0).contains(&self.default_stroke_width)
        {
            return Err(MediaError::Config(
                "AppConfig: default_stroke_width must be between 0.4 and 24.0".into(),
            ));
        }
        if !(1..=120).contains(&self.video_seek_seconds) {
            return Err(MediaError::Config(
                "AppConfig: video_seek_seconds must be between 1 and 120".into(),
            ));
        }
        if let Some(mb) = self.ring_buffer_budget_mb {
            if mb == 0 {
                return Err(MediaError::Config(
                    "AppConfig: ring_buffer_budget_mb must be greater than 0 when set".into(),
                ));
            }
        }
        if !self.hdr10_dtm.strength.is_finite()
            || !(0.0..=1.0).contains(&self.hdr10_dtm.strength)
            || !self.hdr10_dtm.midtone_lift.is_finite()
            || !(0.0..=1.0).contains(&self.hdr10_dtm.midtone_lift)
            || !self.hdr10_dtm.shadow_tighten.is_finite()
            || !(0.0..=1.0).contains(&self.hdr10_dtm.shadow_tighten)
            || !self.hdr10_dtm.display_max_override_nits.is_finite()
            || !(0.0..=10_000.0).contains(&self.hdr10_dtm.display_max_override_nits)
        {
            return Err(MediaError::Config(
                "AppConfig: hdr10_dtm values out of range".into(),
            ));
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
        assert_eq!(cfg.scale_filter, ScaleFilterMode::AutoNearestAbove200);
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
        let cfg = AppConfig {
            hdr10_dtm: Hdr10DtmSettings {
                strength: 1.5,
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
        let mut cfg = AppConfig::default();
        cfg.external_apps.push(ExternalAppPreset::default());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn hdr10_dtm_settings_toml_round_trip_and_defaults() {
        let default_cfg: AppConfig = toml::from_str("").unwrap();
        assert!(!default_cfg.hdr10_dtm.enabled);
        assert!((default_cfg.hdr10_dtm.strength - 0.70).abs() < 1e-6);
        assert!((default_cfg.hdr10_dtm.midtone_lift - 0.0).abs() < 1e-6);
        assert!((default_cfg.hdr10_dtm.shadow_tighten - 0.0).abs() < 1e-6);
        assert!((default_cfg.hdr10_dtm.display_max_override_nits - 0.0).abs() < 1e-6);
        assert!(default_cfg.hdr10_dtm.respect_hdr10_plus);
        assert!(!default_cfg.hdr_force_sdr);
        assert!(!default_cfg.rtx_hdr_enabled);
        assert!(!default_cfg.upscaler_bypass);

        let custom = AppConfig {
            hdr10_dtm: Hdr10DtmSettings {
                enabled: true,
                strength: 0.8,
                midtone_lift: 0.4,
                shadow_tighten: 0.2,
                display_max_override_nits: 1400.0,
                respect_hdr10_plus: false,
            },
            ..Default::default()
        };
        custom.validate().unwrap();
        let serialized = toml::to_string(&custom).unwrap();
        let back: AppConfig = toml::from_str(&serialized).unwrap();
        assert_eq!(back.hdr10_dtm, custom.hdr10_dtm);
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

    #[test]
    fn hardware_tuning_scales_monotonically_across_profiles() {
        let safe = HardwareProfilePref::Safe.tuning();
        let eco = HardwareProfilePref::Eco.tuning();
        let auto = HardwareProfilePref::Auto.tuning();
        let perf = HardwareProfilePref::Performance.tuning();

        assert!(safe.video_ring_budget_mb < eco.video_ring_budget_mb);
        assert!(eco.video_ring_budget_mb < auto.video_ring_budget_mb);
        assert!(auto.video_ring_budget_mb < perf.video_ring_budget_mb);

        assert!(safe.ffmpeg_decode_threads < eco.ffmpeg_decode_threads);
        assert!(eco.ffmpeg_decode_threads < auto.ffmpeg_decode_threads);
        assert!(auto.ffmpeg_decode_threads < perf.ffmpeg_decode_threads);

        assert!(safe.cpu_image_evict_threshold_bytes < eco.cpu_image_evict_threshold_bytes);
        assert!(eco.cpu_image_evict_threshold_bytes < auto.cpu_image_evict_threshold_bytes);
        assert!(auto.cpu_image_evict_threshold_bytes < perf.cpu_image_evict_threshold_bytes);

        assert!(safe.image_loader_max_threads <= eco.image_loader_max_threads);
        assert!(eco.image_loader_max_threads <= auto.image_loader_max_threads);
        assert!(auto.image_loader_max_threads <= perf.image_loader_max_threads);

        assert!(safe.still_tier1_max_dim <= eco.still_tier1_max_dim);
        assert!(eco.still_tier1_max_dim <= auto.still_tier1_max_dim);
        assert!(auto.still_tier1_max_dim <= perf.still_tier1_max_dim);
    }
}
