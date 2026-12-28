//! Core data model for anime checker cel sets, `zLO` items, Z-order, and transforms.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{CheckerError, Result};

/// Stable identifier for a cel or `zLO` timeline track.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct TrackId(pub u32);

/// Stable identifier for a `zLO` / background / guide item.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
pub struct ZloId(pub u32);

/// Natural-order cel number consisting of a numeric main index and an optional branch suffix
/// (e.g., `1`, `1a`, `1b`, `2`, `10`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CelNumber {
    pub main: u32,
    pub branch: Option<String>,
}

impl CelNumber {
    /// Creates a new `CelNumber`, normalizing any non-empty branch suffix to lowercase.
    pub fn new(main: u32, branch: Option<impl Into<String>>) -> Self {
        let normalized = branch.and_then(|raw| {
            let trimmed = raw.into().trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        Self {
            main,
            branch: normalized,
        }
    }

    /// Convenience constructor for a cel number with no branch suffix.
    pub fn plain(main: u32) -> Self {
        Self { main, branch: None }
    }
}

impl Ord for CelNumber {
    fn cmp(&self, other: &Self) -> Ordering {
        match self.main.cmp(&other.main) {
            Ordering::Equal => match (&self.branch, &other.branch) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Less,
                (Some(_), None) => Ordering::Greater,
                (Some(a), Some(b)) => a
                    .to_ascii_lowercase()
                    .cmp(&b.to_ascii_lowercase())
                    .then_with(|| a.cmp(b)),
            },
            ord => ord,
        }
    }
}

impl PartialOrd for CelNumber {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for CelNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.main)?;
        if let Some(branch) = &self.branch {
            write!(f, "{branch}")?;
        }
        Ok(())
    }
}

impl FromStr for CelNumber {
    type Err = CheckerError;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(CheckerError::InvalidCelNumber(
                "cel number string is empty".into(),
            ));
        }
        let digit_end = trimmed
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(trimmed.len());
        if digit_end == 0 {
            return Err(CheckerError::InvalidCelNumber(format!(
                "cel number must start with digits: '{trimmed}'"
            )));
        }
        let main: u32 = trimmed[..digit_end].parse().map_err(|_| {
            CheckerError::InvalidCelNumber(format!("invalid numeric prefix in '{trimmed}'"))
        })?;
        let rest = &trimmed[digit_end..];
        if !rest.is_empty() && !rest.chars().all(|c| c.is_ascii_alphabetic()) {
            return Err(CheckerError::InvalidCelNumber(format!(
                "invalid branch suffix in '{trimmed}'"
            )));
        }
        let branch = if rest.is_empty() {
            None
        } else {
            Some(rest.to_ascii_lowercase())
        };
        Ok(Self { main, branch })
    }
}

/// Compositing blend mode for a layer or track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlendMode {
    /// Standard alpha compositing (default for TP / paint).
    #[default]
    Alpha,
    /// Multiply blending (default for LO / Genga paper scans).
    Multiply,
    /// White-paper removal (luma key).
    LumaKeyWhite,
    /// Exact pure-white RGB(255, 255, 255) knockout transparency (TP / paint knockout white).
    PureWhiteKey,
}

/// Alignment anchor on the virtual canvas when mixing paper sizes (e.g., standard + A-size BG).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnchorMode {
    Center,
    #[default]
    TopCenter,
    TopLeft,
}

/// Fallback behavior when a placed cel has only correction layers and all correction roles are turned off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MissingBaseFallback {
    /// Render transparent/empty.
    #[default]
    Empty,
    /// Hold the base drawing of the previous cel in the track so motion stays continuous.
    HoldPreviousBase,
}

/// One physical image file belonging to a [`CelSet`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CelLayerEntry {
    pub path: PathBuf,
    /// Normalized lowercase correction role codes (empty for base / 素上がり).
    pub roles: Vec<String>,
    /// True when `roles` is empty (base drawing).
    pub is_base: bool,
    /// True when filename parsing relied on a branch-vs-role conflict heuristic.
    pub ambiguous: bool,
}

impl CelLayerEntry {
    pub fn new(path: PathBuf, roles: Vec<String>, ambiguous: bool) -> Self {
        let normalized: Vec<String> = roles
            .into_iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| !r.is_empty())
            .collect();
        let is_base = normalized.is_empty();
        Self {
            path,
            roles: normalized,
            is_base,
            ambiguous,
        }
    }
}

/// Union layer stack for one `(cel_name, CelNumber)` key.
///
/// Built from the union of all discovered files so correction-only cels (e.g. `AL_1be.png`
/// with no base `AL_1b.png`) remain first-class cel sets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CelSet {
    pub cel_name: String,
    pub number: CelNumber,
    pub layers: Vec<CelLayerEntry>,
}

impl CelSet {
    pub fn new(cel_name: impl Into<String>, number: CelNumber) -> Self {
        Self {
            cel_name: cel_name.into(),
            number,
            layers: Vec::new(),
        }
    }

    pub fn add_layer(&mut self, entry: CelLayerEntry) {
        self.layers.push(entry);
    }

    pub fn has_base(&self) -> bool {
        self.layers.iter().any(|layer| layer.is_base)
    }

    pub fn has_corrections(&self) -> bool {
        self.layers.iter().any(|layer| !layer.is_base)
    }

    pub fn is_correction_only(&self) -> bool {
        !self.has_base() && self.has_corrections()
    }

    /// Returns all layers sorted bottom-to-top: base drawings first, then corrections
    /// ordered by the preset's `role_order`.
    pub fn ordered_layers<'a>(&'a self, role_order: &[String]) -> Vec<&'a CelLayerEntry> {
        let mut refs: Vec<&'a CelLayerEntry> = self.layers.iter().collect();
        refs.sort_by(|a, b| {
            let key_a = layer_sort_key(a, role_order);
            let key_b = layer_sort_key(b, role_order);
            key_a.cmp(&key_b).then_with(|| a.path.cmp(&b.path))
        });
        refs
    }

    /// Resolves visible layers in bottom-to-top compositing order for the active role toggles.
    pub fn resolve_visible_layers<'a>(
        &'a self,
        enabled_roles: &[String],
        show_base: bool,
        role_order: &[String],
    ) -> Vec<&'a CelLayerEntry> {
        self.ordered_layers(role_order)
            .into_iter()
            .filter(|layer| {
                if layer.is_base {
                    show_base
                } else {
                    layer.roles.iter().any(|role| {
                        enabled_roles
                            .iter()
                            .any(|enabled| enabled.eq_ignore_ascii_case(role))
                    })
                }
            })
            .collect()
    }
}

fn layer_sort_key(entry: &CelLayerEntry, role_order: &[String]) -> (u8, usize) {
    if entry.is_base {
        return (0, 0);
    }
    let rank = entry
        .roles
        .iter()
        .filter_map(|role| role_order.iter().position(|r| r.eq_ignore_ascii_case(role)))
        .max()
        .unwrap_or(usize::MAX);
    (1, rank)
}

/// All discovered cel sets for a single cel track (e.g., `A`, `B`, `C (R1)`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CelTrackData {
    pub track_id: TrackId,
    pub cel_name: String,
    pub retake: Option<u32>,
    pub cel_sets: BTreeMap<CelNumber, CelSet>,
    pub default_blend: BlendMode,
    pub is_zlo: bool,
}

impl CelTrackData {
    pub fn new(
        track_id: TrackId,
        cel_name: impl Into<String>,
        retake: Option<u32>,
        default_blend: BlendMode,
    ) -> Self {
        Self {
            track_id,
            cel_name: cel_name.into(),
            retake,
            cel_sets: BTreeMap::new(),
            default_blend,
            is_zlo: false,
        }
    }

    /// Column header label including TP retake badge when present (e.g., `"C (R1)"`).
    pub fn display_label(&self) -> String {
        match self.retake {
            Some(r) => format!("{} (R{r})", self.cel_name),
            None => self.cel_name.clone(),
        }
    }

    /// Returns all cel numbers in natural sort order (`1`, `1a`, `1b`, `2`, `10`).
    pub fn sorted_numbers(&self) -> Vec<CelNumber> {
        self.cel_sets.keys().cloned().collect()
    }

    /// Inserts a layer entry into the union [`CelSet`] for `number`.
    pub fn insert_layer(&mut self, number: CelNumber, entry: CelLayerEntry) {
        let cel_name = self.cel_name.clone();
        self.cel_sets
            .entry(number.clone())
            .or_insert_with(|| CelSet::new(cel_name, number))
            .add_layer(entry);
    }

    /// Resolves visible layers for `number`, applying [`MissingBaseFallback`] when a
    /// correction-only cel resolves to zero visible layers.
    pub fn resolve_frame_layers<'a>(
        &'a self,
        number: &CelNumber,
        enabled_roles: &[String],
        show_base: bool,
        role_order: &[String],
        fallback: MissingBaseFallback,
        previous_number: Option<&CelNumber>,
    ) -> Vec<&'a CelLayerEntry> {
        let Some(cel_set) = self.cel_sets.get(number) else {
            return Vec::new();
        };
        let resolved = cel_set.resolve_visible_layers(enabled_roles, show_base, role_order);
        if !resolved.is_empty() {
            return resolved;
        }
        if fallback == MissingBaseFallback::HoldPreviousBase && show_base {
            if let Some(prev_num) = previous_number {
                if let Some(prev_set) = self.cel_sets.get(prev_num) {
                    return prev_set.resolve_visible_layers(&[], true, role_order);
                }
            }
        }
        Vec::new()
    }
}

/// Placement mode for a `zLO` / guide / BG / BOOK item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ZloPlacement {
    /// Pinned across the entire cut duration (e.g., camera frame / layout guide).
    PinnedFullLength,
    /// Expanded into a dedicated timeline track for switching / blanking.
    TimelineTrack(TrackId),
}

/// Individual `zLO` / background / BOOK / camera guide layer item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ZloItem {
    pub id: ZloId,
    pub name: String,
    pub cel_set: CelSet,
    pub placement: ZloPlacement,
    pub visible: bool,
    pub opacity: f32,
    pub blend_mode: BlendMode,
}

impl ZloItem {
    pub fn new(id: ZloId, name: impl Into<String>, cel_set: CelSet, blend_mode: BlendMode) -> Self {
        Self {
            id,
            name: name.into(),
            cel_set,
            placement: ZloPlacement::PinnedFullLength,
            visible: true,
            opacity: 1.0,
            blend_mode,
        }
    }
}

/// Unified Z-order entry covering cel tracks, pinned `zLO` items, and timeline-expanded `zLO` tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ZLayerId {
    CelTrack(TrackId),
    ZloPinned(ZloId),
    ZloTrack(ZloId, TrackId),
}

/// Quick Z-order placement presets for `zLO` items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZQuickPlacement {
    /// Top-most layer (camera frame, layout instructions).
    TopGuide,
    /// Between cel tracks (BOOK / foreground overlay).
    BetweenCels,
    /// Bottom-most layer (BG).
    BottomBg,
}

/// Ordered compositing stack (index `0` is bottom-most / furthest back, last is top-most).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LayerZOrder {
    layers: Vec<ZLayerId>,
}

impl LayerZOrder {
    pub fn new(layers: Vec<ZLayerId>) -> Self {
        Self { layers }
    }

    pub fn layers(&self) -> &[ZLayerId] {
        &self.layers
    }

    pub fn push_top(&mut self, id: ZLayerId) {
        if !self.layers.contains(&id) {
            self.layers.push(id);
        }
    }

    pub fn push_bottom(&mut self, id: ZLayerId) {
        if !self.layers.contains(&id) {
            self.layers.insert(0, id);
        }
    }

    /// Reorders a layer via drag-and-drop index move. Returns `false` if indices are out of bounds.
    pub fn move_layer(&mut self, from: usize, to: usize) -> bool {
        if from >= self.layers.len() || to >= self.layers.len() {
            return false;
        }
        if from == to {
            return true;
        }
        let item = self.layers.remove(from);
        self.layers.insert(to, item);
        true
    }

    /// Moves (or inserts) `id` using a quick placement preset.
    pub fn place_zlo_quick(&mut self, id: ZLayerId, placement: ZQuickPlacement) {
        if let Some(pos) = self.layers.iter().position(|existing| *existing == id) {
            self.layers.remove(pos);
        }
        match placement {
            ZQuickPlacement::TopGuide => self.layers.push(id),
            ZQuickPlacement::BottomBg => self.layers.insert(0, id),
            ZQuickPlacement::BetweenCels => {
                let cel_positions: Vec<usize> = self
                    .layers
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, layer)| {
                        matches!(layer, ZLayerId::CelTrack(_)).then_some(idx)
                    })
                    .collect();
                let insert_at = if cel_positions.is_empty() {
                    self.layers.len()
                } else {
                    let mid = cel_positions.len() / 2;
                    cel_positions[mid] + 1
                };
                self.layers.insert(insert_at.min(self.layers.len()), id);
            }
        }
    }

    /// Moves (or inserts) `id` directly above `below_track` in bottom-to-top compositing order.
    pub fn place_above_track(&mut self, id: ZLayerId, below_track: TrackId) {
        if let Some(pos) = self.layers.iter().position(|existing| *existing == id) {
            self.layers.remove(pos);
        }
        if let Some(track_pos) = self
            .layers
            .iter()
            .position(|existing| *existing == ZLayerId::CelTrack(below_track))
        {
            self.layers.insert(track_pos + 1, id);
        } else {
            self.layers.push(id);
        }
    }
}

/// Non-destructive per-track or per-cel 2D transform on the virtual canvas.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayerTransform {
    pub offset_px: [f32; 2],
    pub scale: [f32; 2],
    pub rotation_rad: f32,
}

impl Default for LayerTransform {
    fn default() -> Self {
        Self {
            offset_px: [0.0, 0.0],
            scale: [1.0, 1.0],
            rotation_rad: 0.0,
        }
    }
}

impl LayerTransform {
    /// Computes the row-major 2D affine matrix `[a, b, tx, c, d, ty]` mapping layer-local
    /// pixel coordinates `(x, y)` onto the virtual canvas while preserving aspect ratio
    /// and pixel scale (non-stretching) around the selected [`AnchorMode`].
    pub fn affine_2d(
        &self,
        canvas_size: [f32; 2],
        layer_size: [f32; 2],
        anchor: AnchorMode,
    ) -> [f32; 6] {
        let [cw, ch] = canvas_size;
        let [lw, lh] = layer_size;
        let [sx, sy] = self.scale;
        let scaled_w = lw * sx;
        let scaled_h = lh * sy;

        let (anchor_x, anchor_y) = match anchor {
            AnchorMode::Center => ((cw - scaled_w) * 0.5, (ch - scaled_h) * 0.5),
            AnchorMode::TopCenter => ((cw - scaled_w) * 0.5, 0.0),
            AnchorMode::TopLeft => (0.0, 0.0),
        };

        let cos = self.rotation_rad.cos();
        let sin = self.rotation_rad.sin();
        let tx = anchor_x + self.offset_px[0];
        let ty = anchor_y + self.offset_px[1];

        [cos * sx, -sin * sy, tx, sin * sx, cos * sy, ty]
    }
}
