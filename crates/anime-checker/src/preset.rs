//! Studio preset schema (`.stanish-preset.toml`), partial export/import, conflict resolution,
//! last-used tracking, and project-root auto-discovery.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CheckerError, Result};
use crate::model::AnchorMode;

/// Current `.stanish-preset.toml` schema version.
pub const PRESET_SCHEMA_VERSION: u32 = 1;

/// Standard filename suffix for exported studio presets.
pub const PRESET_FILE_EXTENSION: &str = ".stanish-preset.toml";

const STORE_STATE_FILENAME: &str = "preset_store_state.toml";

/// Input folder parsing mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresetMode {
    #[default]
    Auto,
    LoGenga,
    Tp,
}

/// Granularity for exporting or importing `.stanish-preset.toml` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PresetExportKind {
    /// Complete preset: `[preset]` + `[naming]` + `[sheet_layout]`.
    StudioPack,
    /// Sheet layout only: `[preset]` + `[sheet_layout]`.
    LayoutOnly,
    /// Naming rules only: `[preset]` + `[naming]`.
    NamingOnly,
}

/// Resolution policy when importing a preset whose name already exists in [`PresetStore`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetImportConflict {
    Overwrite,
    SaveAs(String),
}

/// `[preset]` metadata section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetMeta {
    pub name: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub mode: PresetMode,
    #[serde(default)]
    pub default_anchor: AnchorMode,
}

/// Result of matching a filename stem against a custom `{cel}`/`{num}` template pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CustomCelMatch {
    pub cel_name: String,
    pub main_num: u32,
    pub raw_suffix: String,
    pub explicit_role_suffix: Option<String>,
}

/// `[naming]` rules section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamingRules {
    /// Correction role codes ordered from bottom to top (e.g. `["e", "s", "y", "k", "f", "m"]`).
    pub roles: Vec<String>,
    /// Prefixes treated as `zLO` / background / guide items (e.g. `["zLO", "BG"]`).
    pub bg_prefixes: Vec<String>,
    /// Timesheet pattern such as `"_ts"` or `"_ts(?P<page>\\d+)"`.
    pub timesheet_pattern: String,
    /// Subdirectory name containing TP timesheets (e.g. `"ts"`).
    pub tp_timesheet_dir: String,
    /// Subdirectory names ignored in TP mode (e.g. `["pool", "tmp", "trash"]`).
    pub ignore_dirs: Vec<String>,
    /// Optional ordered custom cel filename templates for external studio formats
    /// (e.g. `["{*}_{cel}_{num}{role}", "{*}_{cel}{num}{branch}"]`).
    /// When empty, the built-in studio parser runs unchanged.
    #[serde(default)]
    pub cel_patterns: Vec<String>,
    /// Optional wildcard patterns (`*`, `?`) matching LO / BG / BOOK stems
    /// (e.g. `["*BG*", "*BOOK*", "*_LO*"]`).
    #[serde(default)]
    pub bg_patterns: Vec<String>,
    /// Optional wildcard + `{page}` timesheet patterns (e.g. `["*sheet*{page}*", "TS_{page}*"]`).
    #[serde(default)]
    pub timesheet_patterns: Vec<String>,
    /// Optional wildcard patterns (`*`, `?`) for ignoring files or folders
    /// (e.g. `["*_bak*", "*rough*"]`).
    #[serde(default)]
    pub ignore_patterns: Vec<String>,
}

impl Default for NamingRules {
    fn default() -> Self {
        Self {
            roles: Vec::new(),
            bg_prefixes: vec!["BG".into(), "BOOK".into(), "LO".into()],
            timesheet_pattern: r"_ts(?P<page>\d+)".into(),
            tp_timesheet_dir: "ts".into(),
            ignore_dirs: vec![
                "pool".into(),
                "old".into(),
                "bak".into(),
                "backup".into(),
                "tmp".into(),
                "trash".into(),
            ],
            cel_patterns: Vec::new(),
            bg_patterns: Vec::new(),
            timesheet_patterns: Vec::new(),
            ignore_patterns: Vec::new(),
        }
    }
}

impl NamingRules {
    /// Returns `true` if `ch` matches a configured single-character role code (case-insensitive).
    pub fn is_role_char(&self, ch: char) -> bool {
        if !ch.is_ascii_alphabetic() {
            return false;
        }
        let target = ch.to_ascii_lowercase();
        self.roles.iter().any(|r| {
            let mut chars = r.chars();
            match (chars.next(), chars.next()) {
                (Some(rc), None) => rc.to_ascii_lowercase() == target,
                _ => false,
            }
        })
    }

    /// Returns the bottom-to-top rank of `role` (case-insensitive), if registered.
    pub fn role_rank(&self, role: &str) -> Option<usize> {
        self.roles.iter().position(|r| r.eq_ignore_ascii_case(role))
    }

    /// Returns `true` if `name` matches any configured `bg_prefixes` (case-insensitive).
    pub fn is_bg_prefix(&self, name: &str) -> bool {
        self.bg_prefixes
            .iter()
            .any(|prefix| !prefix.is_empty() && name.eq_ignore_ascii_case(prefix))
    }

    /// Returns `true` if `dir_name` should be skipped during folder scanning.
    pub fn is_ignored_dir(&self, dir_name: &str) -> bool {
        self.ignore_dirs
            .iter()
            .any(|ignored| ignored.eq_ignore_ascii_case(dir_name))
            || self.matches_ignore_pattern(dir_name)
    }

    /// Returns `true` if a file stem or folder name matches any configured `ignore_patterns`.
    pub fn matches_ignore_pattern(&self, name: &str) -> bool {
        self.ignore_patterns
            .iter()
            .any(|pat| !pat.trim().is_empty() && glob_match_ci(pat.trim(), name))
    }

    /// Returns `true` if a file stem matches any configured `bg_patterns`.
    pub fn matches_bg_pattern(&self, stem: &str) -> bool {
        self.bg_patterns
            .iter()
            .any(|pat| !pat.trim().is_empty() && glob_match_ci(pat.trim(), stem))
    }

    /// Attempts to parse `stem` against configured `cel_patterns` in order.
    pub fn match_custom_cel(&self, stem: &str) -> Option<CustomCelMatch> {
        for pat in &self.cel_patterns {
            let trimmed = pat.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(m) = match_cel_template(trimmed, stem) {
                return Some(m);
            }
        }
        None
    }

    /// Returns `true` if `dir_name` matches the configured TP timesheet folder
    /// (`ts` by default, or any custom studio folder name such as `sheet`).
    pub fn is_tp_timesheet_dir(&self, dir_name: &str) -> bool {
        !self.tp_timesheet_dir.trim().is_empty()
            && dir_name.eq_ignore_ascii_case(self.tp_timesheet_dir.trim())
    }

    /// Extracts the 1-based timesheet page number from a file stem using optional
    /// `timesheet_patterns` first, then falling back to `timesheet_pattern`.
    pub fn extract_timesheet_page(&self, file_stem: &str) -> Option<u32> {
        for pat in &self.timesheet_patterns {
            let trimmed = pat.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(page) = extract_timesheet_page_from_template(trimmed, file_stem) {
                return Some(page);
            }
        }
        let prefix = extract_timesheet_prefix(&self.timesheet_pattern);
        if prefix.is_empty() {
            return None;
        }
        let stem_lower = file_stem.to_ascii_lowercase();
        let prefix_lower = prefix.to_ascii_lowercase();
        let mut search_from = 0usize;
        let mut found_page = None;
        while let Some(rel_idx) = stem_lower[search_from..].find(&prefix_lower) {
            let after_prefix = search_from + rel_idx + prefix_lower.len();
            let rest = &file_stem[after_prefix..];
            let digit_end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if digit_end > 0 {
                if let Ok(page) = rest[..digit_end].parse::<u32>() {
                    found_page = Some(page);
                }
            }
            search_from = after_prefix;
        }
        found_page
    }
}

/// Case-insensitive wildcard matcher supporting `*` (0+ chars) and `?` (1 char).
pub fn glob_match_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            pi += 1;
            star_ti = ti;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PatTok {
    Wildcard,
    AnyChar,
    Cel,
    Num,
    Branch,
    Role,
    Page,
    Literal(char),
}

fn tokenize_template(pattern: &str) -> Vec<PatTok> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut out = Vec::with_capacity(chars.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '{' {
            if let Some(end_rel) = chars[i + 1..].iter().position(|&c| c == '}') {
                let end = i + 1 + end_rel;
                let name: String = chars[i + 1..end].iter().collect();
                let tok = match name.trim().to_ascii_lowercase().as_str() {
                    "*" => Some(PatTok::Wildcard),
                    "cel" => Some(PatTok::Cel),
                    "num" => Some(PatTok::Num),
                    "branch" => Some(PatTok::Branch),
                    "role" => Some(PatTok::Role),
                    "page" => Some(PatTok::Page),
                    _ => None,
                };
                if let Some(t) = tok {
                    out.push(t);
                    i = end + 1;
                    continue;
                }
            }
        }
        match chars[i] {
            '*' => out.push(PatTok::Wildcard),
            '?' => out.push(PatTok::AnyChar),
            c => out.push(PatTok::Literal(c)),
        }
        i += 1;
    }
    out
}

#[derive(Default)]
struct TemplateCaptures {
    cel: Option<String>,
    num: Option<u32>,
    branch: Option<String>,
    role: Option<String>,
    page: Option<u32>,
}

fn match_template_rec(
    tokens: &[PatTok],
    chars: &[char],
    pos: usize,
    caps: &mut TemplateCaptures,
) -> bool {
    let Some((&first, rest)) = tokens.split_first() else {
        return pos == chars.len();
    };
    match first {
        PatTok::Literal(ch) => {
            pos < chars.len()
                && chars[pos].eq_ignore_ascii_case(&ch)
                && match_template_rec(rest, chars, pos + 1, caps)
        }
        PatTok::AnyChar => pos < chars.len() && match_template_rec(rest, chars, pos + 1, caps),
        PatTok::Wildcard => {
            for next in (pos..=chars.len()).rev() {
                if match_template_rec(rest, chars, next, caps) {
                    return true;
                }
            }
            false
        }
        PatTok::Cel => {
            let next_is_num = matches!(rest.first(), Some(PatTok::Num));
            let mut end = pos;
            while end < chars.len() {
                let c = chars[end];
                let allowed = if next_is_num {
                    c.is_ascii_alphabetic()
                } else {
                    c.is_ascii_alphanumeric()
                };
                if !allowed {
                    break;
                }
                end += 1;
            }
            for cand_end in (pos + 1..=end).rev() {
                let prev = caps.cel.clone();
                caps.cel = Some(chars[pos..cand_end].iter().collect());
                if match_template_rec(rest, chars, cand_end, caps) {
                    return true;
                }
                caps.cel = prev;
            }
            false
        }
        PatTok::Num | PatTok::Page => {
            let mut end = pos;
            while end < chars.len() && chars[end].is_ascii_digit() {
                end += 1;
            }
            for cand_end in (pos + 1..=end).rev() {
                let digits: String = chars[pos..cand_end].iter().collect();
                let Ok(val) = digits.parse::<u32>() else {
                    continue;
                };
                if first == PatTok::Num {
                    let prev = caps.num;
                    caps.num = Some(val);
                    if match_template_rec(rest, chars, cand_end, caps) {
                        return true;
                    }
                    caps.num = prev;
                } else {
                    let prev = caps.page;
                    caps.page = Some(val);
                    if match_template_rec(rest, chars, cand_end, caps) {
                        return true;
                    }
                    caps.page = prev;
                }
            }
            false
        }
        PatTok::Branch | PatTok::Role => {
            let mut end = pos;
            while end < chars.len() && chars[end].is_ascii_alphabetic() {
                end += 1;
            }
            for cand_end in (pos..=end).rev() {
                let val: String = chars[pos..cand_end].iter().collect();
                let slot = (!val.is_empty()).then_some(val);
                if first == PatTok::Branch {
                    let prev = caps.branch.clone();
                    caps.branch = slot;
                    if match_template_rec(rest, chars, cand_end, caps) {
                        return true;
                    }
                    caps.branch = prev;
                } else {
                    let prev = caps.role.clone();
                    caps.role = slot;
                    if match_template_rec(rest, chars, cand_end, caps) {
                        return true;
                    }
                    caps.role = prev;
                }
            }
            false
        }
    }
}

fn match_cel_template(pattern: &str, stem: &str) -> Option<CustomCelMatch> {
    let tokens = tokenize_template(pattern);
    let chars: Vec<char> = stem.chars().collect();
    let mut caps = TemplateCaptures::default();
    if !match_template_rec(&tokens, &chars, 0, &mut caps) {
        return None;
    }
    let cel_name = caps.cel?.trim_matches('_').to_string();
    if cel_name.is_empty() {
        return None;
    }
    let main_num = caps.num?;
    let raw_suffix = caps.branch.unwrap_or_default();
    let explicit_role_suffix = caps.role;
    Some(CustomCelMatch {
        cel_name,
        main_num,
        raw_suffix,
        explicit_role_suffix,
    })
}

fn extract_timesheet_page_from_template(pattern: &str, stem: &str) -> Option<u32> {
    let tokens = tokenize_template(pattern);
    let chars: Vec<char> = stem.chars().collect();
    let mut caps = TemplateCaptures::default();
    if !match_template_rec(&tokens, &chars, 0, &mut caps) {
        return None;
    }
    if let Some(page) = caps.page {
        return Some(page);
    }
    let mut end = chars.len();
    while end > 0 && !chars[end - 1].is_ascii_digit() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && chars[start - 1].is_ascii_digit() {
        start -= 1;
    }
    if start < end {
        let digits: String = chars[start..end].iter().collect();
        if let Ok(page) = digits.parse::<u32>() {
            return Some(page);
        }
    }
    Some(1)
}

fn extract_timesheet_prefix(pattern: &str) -> &str {
    let trimmed = pattern.trim();
    for marker in ["(?P<", "(", "\\d"] {
        if let Some(idx) = trimmed.find(marker) {
            return &trimmed[..idx];
        }
    }
    trimmed
}

/// Normalized rectangle (`0.0..=1.0`) representing one frame block on a timesheet image.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SheetBlockRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl SheetBlockRect {
    pub fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    /// Clamps coordinates into `0.0..=1.0`.
    pub fn clamped(self) -> Self {
        Self {
            x0: self.x0.clamp(0.0, 1.0),
            y0: self.y0.clamp(0.0, 1.0),
            x1: self.x1.clamp(0.0, 1.0),
            y1: self.y1.clamp(0.0, 1.0),
        }
    }

    /// Validates that coordinates are finite, within `0.0..=1.0`, and non-degenerate.
    pub fn validate(&self) -> Result<()> {
        let coords = [self.x0, self.y0, self.x1, self.y1];
        if coords.iter().any(|v| !v.is_finite()) {
            return Err(CheckerError::InvalidPreset(
                "sheet block contains non-finite coordinate".into(),
            ));
        }
        if coords.iter().any(|v| *v < 0.0 || *v > 1.0) {
            return Err(CheckerError::InvalidPreset(
                "sheet block coordinates must be normalized in 0.0..=1.0".into(),
            ));
        }
        if self.x0 >= self.x1 || self.y0 >= self.y1 {
            return Err(CheckerError::InvalidPreset(
                "sheet block must satisfy x0 < x1 and y0 < y1".into(),
            ));
        }
        Ok(())
    }
}

/// Default standard-paper camera 100% frame saved in a studio preset.
///
/// Stores both the pixel rectangle `[x0, y0, x1, y1]` and the reference paper
/// dimensions `[ref_width, ref_height]` so standard-size cuts apply the frame
/// automatically without re-selecting, while non-standard cuts stay anchor-aligned.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CameraFramePreset {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    pub ref_width: f32,
    pub ref_height: f32,
}

impl CameraFramePreset {
    pub fn new(rect: [f32; 4], ref_size: [f32; 2]) -> Self {
        Self {
            x0: rect[0].min(rect[2]),
            y0: rect[1].min(rect[3]),
            x1: rect[0].max(rect[2]),
            y1: rect[1].max(rect[3]),
            ref_width: ref_size[0],
            ref_height: ref_size[1],
        }
    }

    pub fn rect(&self) -> [f32; 4] {
        [self.x0, self.y0, self.x1, self.y1]
    }

    pub fn ref_size(&self) -> [f32; 2] {
        [self.ref_width, self.ref_height]
    }

    pub fn validate(&self) -> Result<()> {
        let vals = [
            self.x0,
            self.y0,
            self.x1,
            self.y1,
            self.ref_width,
            self.ref_height,
        ];
        if vals.iter().any(|v| !v.is_finite()) {
            return Err(CheckerError::InvalidPreset(
                "default_camera_frame contains non-finite value".into(),
            ));
        }
        if self.ref_width <= 0.0 || self.ref_height <= 0.0 {
            return Err(CheckerError::InvalidPreset(
                "default_camera_frame ref_width and ref_height must be > 0".into(),
            ));
        }
        if self.x0 >= self.x1 || self.y0 >= self.y1 {
            return Err(CheckerError::InvalidPreset(
                "default_camera_frame must satisfy x0 < x1 and y0 < y1".into(),
            ));
        }
        Ok(())
    }
}

/// `[sheet_layout]` section describing block geometry, default cel columns,
/// and optional standard-paper default camera frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SheetLayoutPreset {
    pub frames_per_block: u32,
    pub blocks: Vec<SheetBlockRect>,
    pub default_columns: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_camera_frame: Option<CameraFramePreset>,
}

impl SheetLayoutPreset {
    /// Standard 6-second sheet: 2 blocks × 72 frames (144 frames per page).
    pub fn six_sec() -> Self {
        Self {
            frames_per_block: 72,
            blocks: vec![
                SheetBlockRect::new(0.06, 0.12, 0.48, 0.94),
                SheetBlockRect::new(0.52, 0.12, 0.94, 0.94),
            ],
            default_columns: vec![
                "A".into(),
                "B".into(),
                "C".into(),
                "D".into(),
                "E".into(),
                "F".into(),
            ],
            default_camera_frame: None,
        }
    }

    /// Standard 3-second sheet: 1 block × 72 frames (72 frames per page).
    pub fn three_sec() -> Self {
        Self {
            frames_per_block: 72,
            blocks: vec![SheetBlockRect::new(0.08, 0.12, 0.92, 0.94)],
            default_columns: vec![
                "A".into(),
                "B".into(),
                "C".into(),
                "D".into(),
                "E".into(),
                "F".into(),
            ],
            default_camera_frame: None,
        }
    }
}

/// Complete, environment-independent studio preset.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CheckerPreset {
    pub schema_version: u32,
    pub preset: PresetMeta,
    pub naming: NamingRules,
    pub sheet_layout: SheetLayoutPreset,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PartialPresetFile {
    schema_version: u32,
    preset: PresetMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    naming: Option<NamingRules>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sheet_layout: Option<SheetLayoutPreset>,
}

impl CheckerPreset {
    /// Built-in 6-second LO/Genga preset (2 blocks × 72 frames).
    pub fn default_lo_genga_6sec() -> Self {
        Self {
            schema_version: PRESET_SCHEMA_VERSION,
            preset: PresetMeta {
                name: "Default_LO_Genga_6sec".into(),
                author: "StAnish View".into(),
                mode: PresetMode::Auto,
                default_anchor: AnchorMode::TopCenter,
            },
            naming: NamingRules::default(),
            sheet_layout: SheetLayoutPreset::six_sec(),
        }
    }

    /// Built-in 3-second LO/Genga preset (1 block × 72 frames).
    pub fn default_lo_genga_3sec() -> Self {
        Self {
            schema_version: PRESET_SCHEMA_VERSION,
            preset: PresetMeta {
                name: "Default_LO_Genga_3sec".into(),
                author: "StAnish View".into(),
                mode: PresetMode::Auto,
                default_anchor: AnchorMode::TopCenter,
            },
            naming: NamingRules::default(),
            sheet_layout: SheetLayoutPreset::three_sec(),
        }
    }

    /// Built-in 6-second TP preset.
    pub fn default_tp_6sec() -> Self {
        Self {
            schema_version: PRESET_SCHEMA_VERSION,
            preset: PresetMeta {
                name: "Default_TP_6sec".into(),
                author: "StAnish View".into(),
                mode: PresetMode::Tp,
                default_anchor: AnchorMode::TopCenter,
            },
            naming: NamingRules::default(),
            sheet_layout: SheetLayoutPreset::six_sec(),
        }
    }

    /// Returns all built-in presets in display order.
    pub fn builtins() -> Vec<Self> {
        vec![
            Self::default_lo_genga_6sec(),
            Self::default_lo_genga_3sec(),
            Self::default_tp_6sec(),
        ]
    }

    /// Returns `true` if `name` matches one of the built-in presets.
    pub fn is_builtin_name(name: &str) -> bool {
        Self::builtins().iter().any(|b| b.preset.name == name)
    }

    /// Validates schema version, normalized coordinates, and environment-independence.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version == 0 || self.schema_version > PRESET_SCHEMA_VERSION {
            return Err(CheckerError::UnsupportedSchemaVersion {
                found: self.schema_version,
                max_supported: PRESET_SCHEMA_VERSION,
            });
        }
        if self.preset.name.trim().is_empty() {
            return Err(CheckerError::InvalidPreset(
                "preset.name must not be empty".into(),
            ));
        }
        if self.sheet_layout.frames_per_block == 0 {
            return Err(CheckerError::InvalidPreset(
                "sheet_layout.frames_per_block must be > 0".into(),
            ));
        }
        if self.sheet_layout.blocks.is_empty() {
            return Err(CheckerError::InvalidPreset(
                "sheet_layout.blocks must not be empty".into(),
            ));
        }
        for block in &self.sheet_layout.blocks {
            block.validate()?;
        }
        if let Some(frame) = &self.sheet_layout.default_camera_frame {
            frame.validate()?;
        }
        if contains_absolute_path_hint(&self.naming.tp_timesheet_dir)
            || self
                .naming
                .ignore_dirs
                .iter()
                .any(|d| contains_absolute_path_hint(d))
        {
            return Err(CheckerError::InvalidPreset(
                "preset must not contain absolute paths".into(),
            ));
        }
        Ok(())
    }

    /// Exports this preset to TOML at the requested granularity.
    pub fn export_toml(&self, kind: PresetExportKind) -> Result<String> {
        self.validate()?;
        let partial = match kind {
            PresetExportKind::StudioPack => PartialPresetFile {
                schema_version: PRESET_SCHEMA_VERSION,
                preset: self.preset.clone(),
                naming: Some(self.naming.clone()),
                sheet_layout: Some(self.sheet_layout.clone()),
            },
            PresetExportKind::LayoutOnly => PartialPresetFile {
                schema_version: PRESET_SCHEMA_VERSION,
                preset: self.preset.clone(),
                naming: None,
                sheet_layout: Some(self.sheet_layout.clone()),
            },
            PresetExportKind::NamingOnly => PartialPresetFile {
                schema_version: PRESET_SCHEMA_VERSION,
                preset: self.preset.clone(),
                naming: Some(self.naming.clone()),
                sheet_layout: None,
            },
        };
        Ok(toml::to_string_pretty(&partial)?)
    }

    /// Imports a preset from TOML, merging missing sections from `base` (or default)
    /// when reading `LayoutOnly` or `NamingOnly` exports.
    pub fn import_toml(
        toml_str: &str,
        base: Option<&CheckerPreset>,
    ) -> Result<(Self, PresetExportKind)> {
        let mut partial: PartialPresetFile = toml::from_str(toml_str)?;
        if partial.schema_version == 0 || partial.schema_version > PRESET_SCHEMA_VERSION {
            return Err(CheckerError::UnsupportedSchemaVersion {
                found: partial.schema_version,
                max_supported: PRESET_SCHEMA_VERSION,
            });
        }
        migrate_partial_preset(&mut partial);

        let kind = match (&partial.naming, &partial.sheet_layout) {
            (Some(_), Some(_)) => PresetExportKind::StudioPack,
            (None, Some(_)) => PresetExportKind::LayoutOnly,
            (Some(_), None) => PresetExportKind::NamingOnly,
            (None, None) => {
                return Err(CheckerError::InvalidPreset(
                    "preset must contain at least [naming] or [sheet_layout]".into(),
                ));
            }
        };

        let fallback = base.cloned().unwrap_or_else(Self::default_lo_genga_6sec);
        let merged = Self {
            schema_version: PRESET_SCHEMA_VERSION,
            preset: partial.preset,
            naming: partial.naming.unwrap_or(fallback.naming),
            sheet_layout: partial.sheet_layout.unwrap_or(fallback.sheet_layout),
        };
        merged.validate()?;
        Ok((merged, kind))
    }

    /// Writes this preset to `path`.
    pub fn export_to_file(&self, path: &Path, kind: PresetExportKind) -> Result<()> {
        let content = self.export_toml(kind)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    /// Reads and imports a preset from `path`.
    pub fn import_from_file(
        path: &Path,
        base: Option<&CheckerPreset>,
    ) -> Result<(Self, PresetExportKind)> {
        let content = fs::read_to_string(path)?;
        Self::import_toml(&content, base)
    }
}

/// Forward-compatible schema migration hook for older `schema_version` files.
fn migrate_partial_preset(partial: &mut PartialPresetFile) {
    if partial.schema_version < PRESET_SCHEMA_VERSION {
        partial.schema_version = PRESET_SCHEMA_VERSION;
    }
}

fn contains_absolute_path_hint(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return true;
    }
    let bytes = trimmed.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct PresetStoreState {
    last_used_preset_name: Option<String>,
}

/// Directory-backed store for `.stanish-preset.toml` files and `last_used_preset_name`.
#[derive(Debug, Clone)]
pub struct PresetStore {
    root_dir: PathBuf,
}

impl PresetStore {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
        }
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Lists all available presets (built-ins merged with user presets on disk).
    pub fn list_presets(&self) -> Result<Vec<CheckerPreset>> {
        let mut by_name: BTreeMap<String, CheckerPreset> = BTreeMap::new();
        for builtin in CheckerPreset::builtins() {
            by_name.insert(builtin.preset.name.clone(), builtin);
        }
        if self.root_dir.exists() {
            let mut entries: Vec<PathBuf> = fs::read_dir(&self.root_dir)?
                .filter_map(|e| e.ok().map(|entry| entry.path()))
                .filter(|path| is_preset_file(path))
                .collect();
            entries.sort();
            for path in entries {
                if let Ok((preset, _)) = CheckerPreset::import_from_file(&path, None) {
                    by_name.insert(preset.preset.name.clone(), preset);
                }
            }
        }
        Ok(by_name.into_values().collect())
    }

    /// Loads a preset by name (checking disk first, then built-ins).
    pub fn load_preset(&self, name: &str) -> Result<CheckerPreset> {
        let presets = self.list_presets()?;
        presets
            .into_iter()
            .find(|p| p.preset.name == name)
            .ok_or_else(|| CheckerError::NotFound(format!("preset '{name}' not found")))
    }

    /// Saves a preset under `root_dir` as `<sanitized_name>.stanish-preset.toml`.
    pub fn save_preset(&self, preset: &CheckerPreset, kind: PresetExportKind) -> Result<PathBuf> {
        preset.validate()?;
        fs::create_dir_all(&self.root_dir)?;
        let path = self.preset_path_for_name(&preset.preset.name);
        preset.export_to_file(&path, kind)?;
        Ok(path)
    }

    /// Returns the set of preset names that have a user-saved `.stanish-preset.toml` file on disk.
    pub fn list_saved_preset_names(&self) -> std::collections::HashSet<String> {
        let mut names = std::collections::HashSet::new();
        let Ok(entries) = fs::read_dir(&self.root_dir) else {
            return names;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_preset_file(&path) {
                if let Ok((preset, _)) = CheckerPreset::import_from_file(&path, None) {
                    names.insert(preset.preset.name);
                }
            }
        }
        names
    }

    /// Deletes the user-saved `.stanish-preset.toml` file(s) matching `name`.
    ///
    /// Built-in presets cannot be permanently removed; if a built-in was overridden on disk,
    /// deleting its saved file restores the built-in default.
    /// Returns `Ok(true)` if at least one file was deleted.
    pub fn delete_preset(&self, name: &str) -> Result<bool> {
        let mut removed = false;
        let direct = self.preset_path_for_name(name);
        if direct.exists() {
            fs::remove_file(&direct)?;
            removed = true;
        }
        if self.root_dir.exists() {
            for entry in fs::read_dir(&self.root_dir)?.flatten() {
                let path = entry.path();
                if is_preset_file(&path) {
                    if let Ok((preset, _)) = CheckerPreset::import_from_file(&path, None) {
                        if preset.preset.name == name {
                            fs::remove_file(&path)?;
                            removed = true;
                        }
                    }
                }
            }
        }
        if removed
            && !CheckerPreset::is_builtin_name(name)
            && self.last_used_name().ok().flatten().as_deref() == Some(name)
        {
            let _ = self.set_last_used(&CheckerPreset::default_lo_genga_6sec().preset.name);
        }
        Ok(removed)
    }

    /// Imports a TOML preset into the store with explicit duplicate-name conflict handling.
    pub fn import_preset(
        &self,
        toml_str: &str,
        base: Option<&CheckerPreset>,
        conflict: Option<PresetImportConflict>,
    ) -> Result<CheckerPreset> {
        let (mut preset, _kind) = CheckerPreset::import_toml(toml_str, base)?;
        let existing_path = self.preset_path_for_name(&preset.preset.name);
        if existing_path.exists() {
            match conflict {
                None => {
                    return Err(CheckerError::PresetConflict(preset.preset.name));
                }
                Some(PresetImportConflict::Overwrite) => {}
                Some(PresetImportConflict::SaveAs(new_name)) => {
                    if new_name.trim().is_empty() {
                        return Err(CheckerError::InvalidPreset(
                            "SaveAs preset name must not be empty".into(),
                        ));
                    }
                    preset.preset.name = new_name;
                }
            }
        }
        self.save_preset(&preset, PresetExportKind::StudioPack)?;
        Ok(preset)
    }

    /// Returns the persisted last-used preset name, if any.
    pub fn last_used_name(&self) -> Result<Option<String>> {
        let state_path = self.root_dir.join(STORE_STATE_FILENAME);
        if !state_path.exists() {
            return Ok(None);
        }
        let raw = fs::read_to_string(state_path)?;
        let state: PresetStoreState = toml::from_str(&raw)?;
        Ok(state.last_used_preset_name)
    }

    /// Persists the last-used preset name.
    pub fn set_last_used(&self, name: &str) -> Result<()> {
        fs::create_dir_all(&self.root_dir)?;
        let state = PresetStoreState {
            last_used_preset_name: Some(name.to_string()),
        };
        let raw = toml::to_string_pretty(&state)?;
        fs::write(self.root_dir.join(STORE_STATE_FILENAME), raw)?;
        Ok(())
    }

    /// Resolves the last-used preset, falling back to [`CheckerPreset::default_lo_genga_6sec`].
    pub fn resolve_last_used(&self) -> CheckerPreset {
        if let Ok(Some(name)) = self.last_used_name() {
            if let Ok(preset) = self.load_preset(&name) {
                return preset;
            }
        }
        CheckerPreset::default_lo_genga_6sec()
    }

    /// Discovers a `.stanish-preset.toml` placed directly inside `cut_dir` (project/studio sharing).
    pub fn discover_project_preset(cut_dir: &Path) -> Result<Option<PathBuf>> {
        if !cut_dir.is_dir() {
            return Ok(None);
        }
        let mut matches: Vec<PathBuf> = fs::read_dir(cut_dir)?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|path| path.is_file() && is_preset_file(path))
            .collect();
        matches.sort();
        Ok(matches.into_iter().next())
    }

    fn preset_path_for_name(&self, name: &str) -> PathBuf {
        let sanitized: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        self.root_dir
            .join(format!("{sanitized}{PRESET_FILE_EXTENSION}"))
    }
}

fn is_preset_file(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(PRESET_FILE_EXTENSION))
}
