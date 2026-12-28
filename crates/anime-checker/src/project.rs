#![forbid(unsafe_code)]

//! Lightweight JSON project save/load (`.stanish-sheet.json`) for Anime Checker Mode.
//!
//! Stores timeline marks, sheet columns (including reordered & margin columns),
//! Z-order by stable cel/`LO-BG-BOOK` name, per-track & per-`zLO` visibility/blend/
//! opacity/transform, hidden relative file paths, hidden correction roles, camera frame
//! overlay settings, and playback FPS/loop range — strictly with relative paths only
//! (never embedding images or machine-local absolute paths).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CheckerError, Result};
use crate::model::{AnchorMode, BlendMode, LayerTransform};
use crate::timeline::CellMark;

/// Current `.stanish-sheet.json` schema version.
pub const PROJECT_SCHEMA_VERSION: u32 = 1;

/// Standard filename suffix for saved Anime Checker project files.
pub const PROJECT_FILE_EXTENSION: &str = ".stanish-sheet.json";

fn default_true() -> bool {
    true
}

fn default_opacity_one() -> f32 {
    1.0
}

fn default_speed_one() -> f64 {
    1.0
}

fn default_frame_overlay_opacity() -> f32 {
    0.55
}

fn default_canvas_size() -> [f32; 2] {
    [1920.0, 1080.0]
}

/// Serialized timesheet column geometry and stable track binding by cel/`zLO` name.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedSheetColumn {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_cel_name: Option<String>,
    pub x0: f32,
    pub x1: f32,
    #[serde(default)]
    pub is_margin: bool,
}

/// Serialized per-cel-track timeline and visual state (keyed by `cel_name`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedTrackState {
    #[serde(default)]
    pub marks: BTreeMap<u32, CellMark>,
    #[serde(default)]
    pub blend_mode: BlendMode,
    #[serde(default = "default_opacity_one")]
    pub opacity: f32,
    #[serde(default)]
    pub transform: LayerTransform,
    #[serde(default)]
    pub hidden: bool,
}

/// Serialized `LO / BG / BOOK` (`zLO`) item state (keyed by `zlo.name`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedZloState {
    #[serde(default = "default_true")]
    pub visible: bool,
    #[serde(default)]
    pub blend_mode: BlendMode,
    #[serde(default = "default_opacity_one")]
    pub opacity: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_marks: Option<BTreeMap<u32, CellMark>>,
}

/// Stable name-based Z-order entry (resilient across re-parses and track ID shifts).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "name", rename_all = "snake_case")]
pub enum SavedZLayerKey {
    Cel(String),
    Zlo(String),
}

/// Lightweight portable `.stanish-sheet.json` project document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckerProjectFile {
    pub schema_version: u32,
    pub preset_name: String,
    #[serde(default)]
    pub anchor: AnchorMode,
    pub fps_num: u32,
    pub fps_den: u32,
    #[serde(default = "default_speed_one")]
    pub speed_multiplier: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_frames: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_in: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loop_out: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_frame_rect: Option<[f32; 4]>,
    #[serde(default = "default_true")]
    pub show_camera_guide: bool,
    #[serde(default = "default_frame_overlay_opacity")]
    pub frame_overlay_opacity: f32,
    #[serde(default = "default_canvas_size")]
    pub canvas_size: [f32; 2],
    #[serde(default)]
    pub columns: Vec<SavedSheetColumn>,
    #[serde(default)]
    pub tracks: BTreeMap<String, SavedTrackState>,
    #[serde(default)]
    pub zlo_items: BTreeMap<String, SavedZloState>,
    #[serde(default)]
    pub z_order: Vec<SavedZLayerKey>,
    #[serde(default)]
    pub hidden_relative_paths: Vec<String>,
    #[serde(default)]
    pub hidden_roles: Vec<String>,
}

impl CheckerProjectFile {
    /// Validates schema version, timing invariants, and strictly relative path hygiene.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version == 0 || self.schema_version > PROJECT_SCHEMA_VERSION {
            return Err(CheckerError::UnsupportedSchemaVersion {
                found: self.schema_version,
                max_supported: PROJECT_SCHEMA_VERSION,
            });
        }
        if self.fps_num == 0 || self.fps_den == 0 {
            return Err(CheckerError::InvalidPreset(
                "project fps_num and fps_den must be > 0".into(),
            ));
        }
        if !self.speed_multiplier.is_finite() || self.speed_multiplier <= 0.0 {
            return Err(CheckerError::InvalidPreset(
                "project speed_multiplier must be finite and > 0".into(),
            ));
        }
        if self.total_frames == Some(0) {
            return Err(CheckerError::InvalidPreset(
                "project total_frames must be > 0".into(),
            ));
        }
        if !self.frame_overlay_opacity.is_finite() {
            return Err(CheckerError::InvalidPreset(
                "project frame_overlay_opacity must be finite".into(),
            ));
        }
        if self.canvas_size.iter().any(|v| !v.is_finite() || *v <= 0.0) {
            return Err(CheckerError::InvalidPreset(
                "project canvas_size must be finite and > 0".into(),
            ));
        }
        if let Some(rect) = self.camera_frame_rect {
            if rect.iter().any(|v| !v.is_finite()) {
                return Err(CheckerError::InvalidPreset(
                    "project camera_frame_rect must contain finite coordinates".into(),
                ));
            }
        }
        for rel in &self.hidden_relative_paths {
            if !is_safe_relative_path(rel) {
                return Err(CheckerError::InvalidPreset(format!(
                    "hidden_relative_paths contains unsafe or absolute path: '{rel}'"
                )));
            }
        }
        Ok(())
    }

    /// Serializes this validated project to pretty-printed JSON.
    pub fn to_json_pretty(&self) -> Result<String> {
        self.validate()?;
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Parses and validates a project from a JSON string.
    pub fn from_json_str(json: &str) -> Result<Self> {
        let project: Self = serde_json::from_str(json)?;
        project.validate()?;
        Ok(project)
    }

    /// Writes this validated project to `path`, creating parent directories if needed.
    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        let json = self.to_json_pretty()?;
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(path, json)?;
        Ok(())
    }

    /// Reads, parses, and validates a project file from `path`.
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)?;
        Self::from_json_str(&raw)
    }
}

/// Returns `true` if `rel` is a safe forward/backslash-free relative path without root
/// prefixes, Windows drive prefixes, or `..` parent traversal segments.
pub fn is_safe_relative_path(rel: &str) -> bool {
    let trimmed = rel.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return false;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    if Path::new(trimmed).is_absolute() {
        return false;
    }
    for segment in trimmed.split(['/', '\\']) {
        if segment == ".." || segment.contains(':') {
            return false;
        }
    }
    true
}

/// Converts an absolute path inside `cut_root` into a normalized forward-slash relative path.
/// Returns `None` if `abs_path` is not strictly inside `cut_root`.
pub fn normalize_relative_path(cut_root: &Path, abs_path: &Path) -> Option<String> {
    let stripped = abs_path.strip_prefix(cut_root).ok()?;
    let mut parts = Vec::new();
    for comp in stripped.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().into_owned()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}

/// Resolves a validated relative path back onto `cut_root`. Returns `None` if unsafe.
pub fn resolve_relative_path(cut_root: &Path, rel: &str) -> Option<PathBuf> {
    if !is_safe_relative_path(rel) {
        return None;
    }
    let mut out = cut_root.to_path_buf();
    for seg in rel.split(['/', '\\']) {
        if !seg.is_empty() && seg != "." {
            out.push(seg);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CelNumber;
    use tempfile::TempDir;

    fn sample_project() -> CheckerProjectFile {
        let mut marks_a = BTreeMap::new();
        marks_a.insert(0, CellMark::Cel(CelNumber::plain(1)));
        marks_a.insert(4, CellMark::Cel(CelNumber::new(1, Some("a"))));
        marks_a.insert(8, CellMark::Blank);

        let mut tracks = BTreeMap::new();
        tracks.insert(
            "A".into(),
            SavedTrackState {
                marks: marks_a,
                blend_mode: BlendMode::Multiply,
                opacity: 0.85,
                transform: LayerTransform {
                    offset_px: [12.0, -4.0],
                    scale: [1.0, 1.0],
                    rotation_rad: 0.0,
                },
                hidden: false,
            },
        );

        let mut zlo_marks = BTreeMap::new();
        zlo_marks.insert(0, CellMark::Cel(CelNumber::plain(1)));
        let mut zlo_items = BTreeMap::new();
        zlo_items.insert(
            "zLO_1".into(),
            SavedZloState {
                visible: true,
                blend_mode: BlendMode::Multiply,
                opacity: 0.6,
                timeline_marks: Some(zlo_marks),
            },
        );

        CheckerProjectFile {
            schema_version: PROJECT_SCHEMA_VERSION,
            preset_name: "Default_LO_Genga_6sec".into(),
            anchor: AnchorMode::TopCenter,
            fps_num: 24,
            fps_den: 1,
            speed_multiplier: 1.0,
            total_frames: Some(72),
            loop_in: Some(0),
            loop_out: Some(23),
            camera_frame_rect: Some([100.0, 50.0, 1700.0, 950.0]),
            show_camera_guide: true,
            frame_overlay_opacity: 0.65,
            canvas_size: [1920.0, 1080.0],
            columns: vec![
                SavedSheetColumn {
                    label: "A下".into(),
                    bound_cel_name: Some("A".into()),
                    x0: -0.14,
                    x1: -0.02,
                    is_margin: true,
                },
                SavedSheetColumn {
                    label: "A".into(),
                    bound_cel_name: Some("A".into()),
                    x0: 0.0,
                    x1: 0.5,
                    is_margin: false,
                },
            ],
            tracks,
            zlo_items,
            z_order: vec![
                SavedZLayerKey::Zlo("zLO_1".into()),
                SavedZLayerKey::Cel("A".into()),
            ],
            hidden_relative_paths: vec!["A/AL_1e.png".into(), "AL_2s.png".into()],
            hidden_roles: vec!["e".into(), "s".into()],
        }
    }

    #[test]
    fn project_json_and_file_roundtrip_succeeds() {
        let proj = sample_project();
        let json = proj.to_json_pretty().expect("serialize");
        let parsed = CheckerProjectFile::from_json_str(&json).expect("deserialize");
        assert_eq!(parsed, proj);

        let dir = TempDir::new().unwrap();
        let path = dir.path().join(format!("cut042{PROJECT_FILE_EXTENSION}"));
        proj.save_to_file(&path).expect("save");
        let loaded = CheckerProjectFile::load_from_file(&path).expect("load");
        assert_eq!(loaded, proj);
    }

    #[test]
    fn project_validation_rejects_bad_schema_versions() {
        let mut zero = sample_project();
        zero.schema_version = 0;
        assert!(matches!(
            zero.validate(),
            Err(CheckerError::UnsupportedSchemaVersion { found: 0, .. })
        ));

        let mut future = sample_project();
        future.schema_version = PROJECT_SCHEMA_VERSION + 1;
        assert!(matches!(
            future.validate(),
            Err(CheckerError::UnsupportedSchemaVersion { found: 2, .. })
        ));
    }

    #[test]
    fn project_validation_rejects_absolute_paths_and_parent_traversal() {
        for bad in [
            r"C:\cuts\AL_1.png",
            "/Users/animator/AL_1.png",
            r"\\server\share\AL_1.png",
            "../secret.png",
            "sub/../../AL_1.png",
            r"sub\..\AL_1.png",
            "",
        ] {
            let mut proj = sample_project();
            proj.hidden_relative_paths = vec![bad.into()];
            assert!(
                proj.validate().is_err(),
                "expected validation error for unsafe path: '{bad}'"
            );
        }
    }

    #[test]
    fn normalize_and_resolve_relative_path_roundtrip() {
        let root = Path::new("cut_root");
        let child = root.join("A").join("AL_1e.png");
        let rel = normalize_relative_path(root, &child).expect("relative");
        assert_eq!(rel, "A/AL_1e.png");
        assert_eq!(resolve_relative_path(root, &rel), Some(child));
        assert!(resolve_relative_path(root, "../outside.png").is_none());
    }
}
