//! Automatic LO/Genga (flat folder) & TP (subfolder) cut-folder parser with
//! branch-vs-role conflict heuristics and manual interpretation override.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{CheckerError, Result};
use crate::model::{
    BlendMode, CelLayerEntry, CelNumber, CelSet, CelTrackData, LayerZOrder, TrackId, ZLayerId,
    ZloId, ZloItem,
};
use crate::preset::{CheckerPreset, NamingRules, PresetMode};

const LO_GENGA_IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg"];
const TIMESHEET_EXTS: &[&str] = &["psd", "png", "jpg", "jpeg", "tga"];
const TP_IMAGE_EXTS: &[&str] = &["tga", "png", "jpg", "jpeg"];

/// Detected production stage for a parsed cut folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkStage {
    Layout,
    Genga,
    Tp,
}

/// One discovered timesheet image page (1-based page number).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimesheetPage {
    pub page_number: u32,
    pub path: PathBuf,
}

/// Complete parsed representation of a cut directory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedCut {
    pub root_dir: PathBuf,
    pub stage: WorkStage,
    pub tracks: Vec<CelTrackData>,
    pub zlo_items: Vec<ZloItem>,
    pub timesheets: Vec<TimesheetPage>,
    pub z_order: LayerZOrder,
    pub skipped_files: Vec<PathBuf>,
}

impl ParsedCut {
    /// Looks up a cel track by its cel name (case-sensitive first, then case-insensitive).
    pub fn track_by_name(&self, name: &str) -> Option<&CelTrackData> {
        self.tracks.iter().find(|t| t.cel_name == name).or_else(|| {
            self.tracks
                .iter()
                .find(|t| t.cel_name.eq_ignore_ascii_case(name))
        })
    }

    /// Looks up a `zLO` item by its display name (e.g. `"zLO_1"`, `"zLO_2"`).
    pub fn zlo_by_name(&self, name: &str) -> Option<&ZloItem> {
        self.zlo_items
            .iter()
            .find(|z| z.name.eq_ignore_ascii_case(name))
    }

    /// Manually overrides the parsed `(CelNumber, roles)` for a specific file path
    /// (for 1-click UI correction of ambiguous branch-vs-role entries).
    pub fn override_entry_interpretation(
        &mut self,
        path: &Path,
        new_number: CelNumber,
        new_roles: Vec<String>,
    ) -> Result<()> {
        let mut updated_any = false;
        for track in &mut self.tracks {
            let mut extracted: Option<(CelNumber, CelLayerEntry)> = None;
            for (old_num, cel_set) in &mut track.cel_sets {
                if let Some(pos) = cel_set.layers.iter().position(|e| e.path == path) {
                    let entry = cel_set.layers.remove(pos);
                    extracted = Some((old_num.clone(), entry));
                    break;
                }
            }
            if let Some((old_num, entry)) = extracted {
                if track
                    .cel_sets
                    .get(&old_num)
                    .is_some_and(|set| set.layers.is_empty())
                {
                    track.cel_sets.remove(&old_num);
                }
                let updated = CelLayerEntry::new(entry.path, new_roles.clone(), false);
                track.insert_layer(new_number.clone(), updated);
                updated_any = true;
            }
        }
        if updated_any {
            return Ok(());
        }

        for zlo in &mut self.zlo_items {
            if let Some(entry) = zlo.cel_set.layers.iter_mut().find(|e| e.path == path) {
                *entry = CelLayerEntry::new(entry.path.clone(), new_roles, false);
                return Ok(());
            }
        }

        Err(CheckerError::NotFound(format!(
            "entry not found for path '{}'",
            path.display()
        )))
    }
}

/// Parses a cut folder using `preset`, auto-detecting LO/Genga vs TP mode when `PresetMode::Auto`.
pub fn parse_cut_folder(dir: &Path, preset: &CheckerPreset) -> Result<ParsedCut> {
    if !dir.is_dir() {
        return Err(CheckerError::InvalidFolder(format!(
            "'{}' is not a readable directory",
            dir.display()
        )));
    }

    let resolved_mode = match preset.preset.mode {
        PresetMode::LoGenga => PresetMode::LoGenga,
        PresetMode::Tp => PresetMode::Tp,
        PresetMode::Auto => detect_folder_mode(dir, &preset.naming)?,
    };

    match resolved_mode {
        PresetMode::Tp => parse_tp_folder(dir, preset),
        PresetMode::LoGenga | PresetMode::Auto => parse_lo_genga_folder(dir, preset),
    }
}

fn detect_folder_mode(dir: &Path, naming: &NamingRules) -> Result<PresetMode> {
    let mut subdirs = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                // If the root folder itself holds flat LO/Genga cel images or root-level
                // timesheets, classify as LO/Genga even when archive folders like `old` exist.
                if has_extension(&path, TIMESHEET_EXTS)
                    && naming.extract_timesheet_page(stem).is_some()
                {
                    return Ok(PresetMode::LoGenga);
                }
                if has_extension(&path, LO_GENGA_IMAGE_EXTS)
                    && tokenize_lo_genga_stem(stem, naming).is_some()
                {
                    return Ok(PresetMode::LoGenga);
                }
            }
        } else if path.is_dir() {
            subdirs.push(path);
        }
    }

    for path in subdirs {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if naming.is_ignored_dir(name) {
            continue;
        }
        if naming.is_tp_timesheet_dir(name) {
            return Ok(PresetMode::Tp);
        }
        if dir_contains_any_image(&path, TP_IMAGE_EXTS)? {
            return Ok(PresetMode::Tp);
        }
    }
    Ok(PresetMode::LoGenga)
}

fn dir_contains_any_image(dir: &Path, allowed_exts: &[&str]) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() && has_extension(&path, allowed_exts) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[derive(Debug)]
struct RawLoGengaFile {
    path: PathBuf,
    cel_name: String,
    is_zlo: bool,
    stage_char: Option<char>,
    main_num: u32,
    raw_suffix: String,
    /// Explicit `_role` suffix separated by underscore (e.g. `A_1b_e.png`).
    explicit_role_suffix: Option<String>,
}

fn parse_lo_genga_folder(dir: &Path, preset: &CheckerPreset) -> Result<ParsedCut> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.is_file())
        .collect();
    entries.sort();

    let mut timesheets = Vec::new();
    let mut raw_files = Vec::new();
    let mut skipped_files = Vec::new();

    for path in entries {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            skipped_files.push(path);
            continue;
        };
        if preset.naming.matches_ignore_pattern(stem) {
            skipped_files.push(path);
            continue;
        }

        // 1. Check timesheet pattern first (PSD / PNG / JPG).
        if has_extension(&path, TIMESHEET_EXTS) {
            if let Some(page_number) = preset.naming.extract_timesheet_page(stem) {
                timesheets.push(TimesheetPage { page_number, path });
                continue;
            }
        }

        // 2. Parse LO/Genga cel / zLO material images.
        if !has_extension(&path, LO_GENGA_IMAGE_EXTS) {
            skipped_files.push(path);
            continue;
        }

        // 2a. Optional wildcard BG/LO/BOOK patterns (`bg_patterns`).
        if preset.naming.matches_bg_pattern(stem) {
            let num = extract_last_number(stem).unwrap_or(1);
            let cel_name = stem.to_string();
            raw_files.push(RawLoGengaFile {
                path,
                cel_name,
                is_zlo: true,
                stage_char: None,
                main_num: num,
                raw_suffix: String::new(),
                explicit_role_suffix: None,
            });
            continue;
        }

        // 2b. Optional custom cel templates (`cel_patterns`), falling back to built-in parser.
        if let Some(custom) = preset.naming.match_custom_cel(stem) {
            let is_zlo = preset.naming.is_bg_prefix(&custom.cel_name);
            raw_files.push(RawLoGengaFile {
                path,
                cel_name: custom.cel_name,
                is_zlo,
                stage_char: None,
                main_num: custom.main_num,
                raw_suffix: custom.raw_suffix,
                explicit_role_suffix: custom.explicit_role_suffix,
            });
            continue;
        }

        match tokenize_lo_genga_stem(stem, &preset.naming) {
            Some(token) => raw_files.push(RawLoGengaFile {
                path,
                cel_name: token.cel_name,
                is_zlo: token.is_zlo,
                stage_char: token.stage_char,
                main_num: token.main_num,
                raw_suffix: token.raw_suffix,
                explicit_role_suffix: token.explicit_role_suffix,
            }),
            None => skipped_files.push(path),
        }
    }

    timesheets.sort_by(|a, b| {
        a.page_number
            .cmp(&b.page_number)
            .then_with(|| a.path.cmp(&b.path))
    });

    // Determine production stage from L / G counts across non-zLO files.
    let mut layout_count = 0usize;
    let mut genga_count = 0usize;
    for item in &raw_files {
        match item.stage_char.map(|c| c.to_ascii_uppercase()) {
            Some('L') => layout_count += 1,
            Some('G') => genga_count += 1,
            _ => {}
        }
    }
    let stage = if genga_count > layout_count {
        WorkStage::Genga
    } else {
        WorkStage::Layout
    };

    // Pass 1: collect unambiguous single-letter lowercase branches per (cel_name, main_num)
    // so conflict resolution knows whether a sequential predecessor (e.g. `1a..1d` before `1e`) exists.
    let mut known_branches: BTreeMap<(String, u32), BTreeSet<char>> = BTreeMap::new();
    for item in &raw_files {
        if item.explicit_role_suffix.is_none() && item.raw_suffix.len() == 1 {
            let ch = item.raw_suffix.chars().next().unwrap();
            if ch.is_ascii_lowercase() && !preset.naming.is_role_char(ch) {
                if item.is_zlo {
                    known_branches
                        .entry((item.cel_name.clone(), item.main_num))
                        .or_default()
                        .insert(ch);
                } else {
                    for target_cel in expand_combined_cel_names(&item.cel_name) {
                        known_branches
                            .entry((target_cel, item.main_num))
                            .or_default()
                            .insert(ch);
                    }
                }
            }
        }
    }

    // Pass 2: resolve (branch, roles, ambiguous) and build union CelSets & zLO items.
    let mut cel_tracks_map: BTreeMap<String, CelTrackData> = BTreeMap::new();
    let mut zlo_sets_map: BTreeMap<(String, CelNumber), CelSet> = BTreeMap::new();
    let mut next_track_id = 0u32;

    for item in raw_files {
        if item.is_zlo {
            let branches_for_key = known_branches.get(&(item.cel_name.clone(), item.main_num));
            let (branch, roles, ambiguous) = resolve_suffix(
                &item.raw_suffix,
                item.explicit_role_suffix.as_deref(),
                &preset.naming,
                branches_for_key,
            );
            let cel_num = CelNumber::new(item.main_num, branch);
            let entry = CelLayerEntry::new(item.path, roles, ambiguous);
            let key = (item.cel_name.clone(), cel_num.clone());
            zlo_sets_map
                .entry(key)
                .or_insert_with(|| CelSet::new(item.cel_name.clone(), cel_num))
                .add_layer(entry);
        } else {
            for target_cel in expand_combined_cel_names(&item.cel_name) {
                let branches_for_key = known_branches.get(&(target_cel.clone(), item.main_num));
                let (branch, roles, ambiguous) = resolve_suffix(
                    &item.raw_suffix,
                    item.explicit_role_suffix.as_deref(),
                    &preset.naming,
                    branches_for_key,
                );
                let cel_num = CelNumber::new(item.main_num, branch);
                let entry = CelLayerEntry::new(item.path.clone(), roles, ambiguous);
                let track = cel_tracks_map.entry(target_cel.clone()).or_insert_with(|| {
                    let id = TrackId(next_track_id);
                    next_track_id += 1;
                    CelTrackData::new(id, target_cel, None, BlendMode::Multiply)
                });
                track.insert_layer(cel_num, entry);
            }
        }
    }

    let mut tracks: Vec<CelTrackData> = cel_tracks_map.into_values().collect();
    tracks.sort_by(|a, b| a.cel_name.cmp(&b.cel_name));
    // Reassign deterministic sequential TrackIds after sorting.
    for (idx, track) in tracks.iter_mut().enumerate() {
        track.track_id = TrackId(idx as u32);
    }

    let mut zlo_items = Vec::with_capacity(zlo_sets_map.len());
    for (idx, ((prefix, num), cel_set)) in zlo_sets_map.into_iter().enumerate() {
        let name = format!("{prefix}_{num}");
        zlo_items.push(ZloItem::new(
            ZloId(idx as u32),
            name,
            cel_set,
            BlendMode::Multiply,
        ));
    }

    // Default Z-order (bottom-to-top): LO / BG / BOOK at the bottom (最背面), then cel tracks A -> Z.
    let mut z_order_layers = Vec::with_capacity(tracks.len() + zlo_items.len());
    for zlo in &zlo_items {
        z_order_layers.push(ZLayerId::ZloPinned(zlo.id));
    }
    for track in &tracks {
        z_order_layers.push(ZLayerId::CelTrack(track.track_id));
    }

    Ok(ParsedCut {
        root_dir: dir.to_path_buf(),
        stage,
        tracks,
        zlo_items,
        timesheets,
        z_order: LayerZOrder::new(z_order_layers),
        skipped_files,
    })
}

/// Splits combined uppercase cel names (e.g. `"ABC"` -> `["A", "B", "C"]`,
/// `"DE"` -> `["D", "E"]`) while keeping single-letter names (`"A"`) and names
/// containing lowercase/symbols (`"Cshita"`, `"A_sub"`) intact.
fn expand_combined_cel_names(cel_name: &str) -> Vec<String> {
    if cel_name.len() >= 2 && cel_name.chars().all(|c| c.is_ascii_uppercase()) {
        let mut out = Vec::with_capacity(cel_name.len());
        for ch in cel_name.chars() {
            let s = ch.to_string();
            if !out.contains(&s) {
                out.push(s);
            }
        }
        return out;
    }
    vec![cel_name.to_string()]
}

struct StemToken {
    cel_name: String,
    is_zlo: bool,
    stage_char: Option<char>,
    main_num: u32,
    raw_suffix: String,
    explicit_role_suffix: Option<String>,
}

fn tokenize_lo_genga_stem(stem: &str, naming: &NamingRules) -> Option<StemToken> {
    // Find the rightmost `_` whose right-hand side starts with an ASCII digit.
    // This handles `AL_1a`, `LL_1`, `CshitaL_1bS`, `zLO_2e`, `A_subL_1a`, and `A_1b_e`.
    let mut split_idx = None;
    for (idx, ch) in stem.char_indices() {
        if ch == '_' {
            let right = &stem[idx + 1..];
            if right.chars().next().is_some_and(|c| c.is_ascii_digit()) {
                split_idx = Some(idx);
            }
        }
    }
    let idx = split_idx?;
    let left = &stem[..idx];
    let right = &stem[idx + 1..];
    if left.is_empty() || right.is_empty() {
        return None;
    }

    // Parse right-hand side: `<digits><suffix>` or `<digits><branch>_<roles>`.
    let digit_end = right
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(right.len());
    if digit_end == 0 {
        return None;
    }
    let main_num: u32 = right[..digit_end].parse().ok()?;
    let after_digits = &right[digit_end..];

    let (raw_suffix, explicit_role_suffix) = if let Some(u_idx) = after_digits.find('_') {
        let before = &after_digits[..u_idx];
        let after = &after_digits[u_idx + 1..];
        if !before.chars().all(|c| c.is_ascii_alphabetic())
            || after.is_empty()
            || !after.chars().all(|c| c.is_ascii_alphabetic())
        {
            return None;
        }
        (before.to_string(), Some(after.to_string()))
    } else {
        if !after_digits.chars().all(|c| c.is_ascii_alphabetic()) {
            return None;
        }
        (after_digits.to_string(), None)
    };

    // Check `bg_prefixes` (e.g. `zLO`, `BG`) before stripping L/G stage character.
    if naming.is_bg_prefix(left) {
        return Some(StemToken {
            cel_name: left.to_string(),
            is_zlo: true,
            stage_char: None,
            main_num,
            raw_suffix,
            explicit_role_suffix,
        });
    }

    // Strip trailing `L` or `G` from `left` (requiring at least 1 char remaining for cel name,
    // so `LL_1` -> cel `L`, stage `L`; `GG_1` -> cel `G`, stage `G`).
    let mut chars = left.chars();
    let last_char = chars.next_back()?;
    let (cel_name, stage_char) = if (last_char.eq_ignore_ascii_case(&'L')
        || last_char.eq_ignore_ascii_case(&'G'))
        && !chars.as_str().is_empty()
    {
        (chars.as_str().to_string(), Some(last_char))
    } else {
        (left.to_string(), None)
    };

    Some(StemToken {
        cel_name,
        is_zlo: false,
        stage_char,
        main_num,
        raw_suffix,
        explicit_role_suffix,
    })
}

fn resolve_suffix(
    raw_suffix: &str,
    explicit_role_suffix: Option<&str>,
    naming: &NamingRules,
    known_branches: Option<&BTreeSet<char>>,
) -> (Option<String>, Vec<String>, bool) {
    if let Some(explicit_roles) = explicit_role_suffix {
        let roles: Vec<String> = explicit_roles
            .chars()
            .filter(|c| naming.is_role_char(*c))
            .map(|c| c.to_ascii_lowercase().to_string())
            .collect();
        let branch = if raw_suffix.is_empty() {
            None
        } else {
            Some(raw_suffix.to_ascii_lowercase())
        };
        return (branch, roles, false);
    }

    if raw_suffix.is_empty() {
        return (None, Vec::new(), false);
    }

    let chars: Vec<char> = raw_suffix.chars().collect();
    if chars.len() == 1 {
        let ch = chars[0];
        if naming.is_role_char(ch) {
            if ch.is_ascii_uppercase() {
                // Uppercase single character -> prioritize role (e.g. `1E` -> role `e`).
                return (None, vec![ch.to_ascii_lowercase().to_string()], false);
            }
            // Lowercase single character: check if sequential preceding branch exists
            // (e.g. `1a..1d` exists when evaluating `1e` -> infer branch `e` with `ambiguous = true`).
            let has_prev_branch = ch.is_ascii_lowercase()
                && ch > 'a'
                && known_branches.is_some_and(|set| set.contains(&((ch as u8 - 1) as char)));
            if has_prev_branch {
                return (Some(ch.to_string()), Vec::new(), true);
            }
            return (None, vec![ch.to_string()], false);
        }
        return (Some(ch.to_ascii_lowercase().to_string()), Vec::new(), false);
    }

    // Multi-character suffix: peel registered role chars continuously from right to left.
    let mut peeled_roles = Vec::new();
    let mut split_pos = chars.len();
    while split_pos > 0 && naming.is_role_char(chars[split_pos - 1]) {
        peeled_roles.push(chars[split_pos - 1].to_ascii_lowercase().to_string());
        split_pos -= 1;
    }
    peeled_roles.reverse();

    let branch = if split_pos == 0 {
        None
    } else {
        Some(
            chars[..split_pos]
                .iter()
                .map(|c| c.to_ascii_lowercase())
                .collect(),
        )
    };

    (branch, peeled_roles, false)
}

fn parse_tp_folder(dir: &Path, preset: &CheckerPreset) -> Result<ParsedCut> {
    let mut subdirs: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .filter(|p| p.is_dir())
        .collect();
    subdirs.sort();

    let mut timesheets = Vec::new();
    let mut tracks = Vec::new();
    let mut skipped_files = Vec::new();

    for subdir in subdirs {
        let Some(dir_name) = subdir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if preset.naming.is_ignored_dir(dir_name) {
            continue;
        }
        if preset.naming.is_tp_timesheet_dir(dir_name) {
            let mut ts_files: Vec<PathBuf> = fs::read_dir(&subdir)?
                .filter_map(|e| e.ok().map(|entry| entry.path()))
                .filter(|p| p.is_file() && has_extension(p, TIMESHEET_EXTS))
                .collect();
            ts_files.sort();
            for (idx, path) in ts_files.into_iter().enumerate() {
                let page_number = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .and_then(extract_last_number)
                    .unwrap_or((idx + 1) as u32);
                timesheets.push(TimesheetPage { page_number, path });
            }
            continue;
        }

        let mut image_files: Vec<PathBuf> = fs::read_dir(&subdir)?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.is_file() && has_extension(p, TP_IMAGE_EXTS))
            .collect();
        if image_files.is_empty() {
            // Empty or non-image folder -> skip automatically.
            continue;
        }
        image_files.sort();

        let (cel_name, retake) = parse_tp_cel_dir_name(dir_name);
        let mut track = CelTrackData::new(TrackId(0), cel_name, retake, BlendMode::Alpha);

        for path in image_files {
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                skipped_files.push(path);
                continue;
            };
            if preset.naming.matches_ignore_pattern(stem) {
                skipped_files.push(path);
                continue;
            }
            match extract_tp_cel_number(stem) {
                Some(number) => {
                    track.insert_layer(number, CelLayerEntry::new(path, Vec::new(), false));
                }
                None => skipped_files.push(path),
            }
        }

        if !track.cel_sets.is_empty() {
            tracks.push(track);
        }
    }

    timesheets.sort_by(|a, b| {
        a.page_number
            .cmp(&b.page_number)
            .then_with(|| a.path.cmp(&b.path))
    });
    tracks.sort_by(|a, b| a.cel_name.cmp(&b.cel_name));
    for (idx, track) in tracks.iter_mut().enumerate() {
        track.track_id = TrackId(idx as u32);
    }

    let z_order = LayerZOrder::new(
        tracks
            .iter()
            .map(|t| ZLayerId::CelTrack(t.track_id))
            .collect(),
    );

    Ok(ParsedCut {
        root_dir: dir.to_path_buf(),
        stage: WorkStage::Tp,
        tracks,
        zlo_items: Vec::new(),
        timesheets,
        z_order,
        skipped_files,
    })
}

fn parse_tp_cel_dir_name(dir_name: &str) -> (String, Option<u32>) {
    if let Some(idx) = dir_name.rfind('_') {
        let left = &dir_name[..idx];
        let right = &dir_name[idx + 1..];
        let mut chars = right.chars();
        if let Some(prefix) = chars.next() {
            let digits = chars.as_str();
            if prefix.eq_ignore_ascii_case(&'R') && !left.is_empty() {
                if digits.is_empty() {
                    // Accept bare `_R` (e.g. `A_R`, `B_R`) as retake 1 of cel `A` / `B`.
                    return (left.to_string(), Some(1));
                }
                if digits.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(retake) = digits.parse::<u32>() {
                        return (left.to_string(), Some(retake));
                    }
                }
            }
        }
    }
    (dir_name.to_string(), None)
}

fn extract_tp_cel_number(stem: &str) -> Option<CelNumber> {
    let bytes = stem.as_bytes();
    let mut end = bytes.len();
    // Optional trailing ASCII alphabetic branch (e.g. `A0001a`).
    while end > 0 && bytes[end - 1].is_ascii_alphabetic() {
        end -= 1;
    }
    let digit_end = end;
    let mut digit_start = digit_end;
    while digit_start > 0 && bytes[digit_start - 1].is_ascii_digit() {
        digit_start -= 1;
    }
    if digit_start == digit_end {
        return None;
    }
    let main: u32 = stem[digit_start..digit_end].parse().ok()?;
    let branch = if digit_end < stem.len() {
        Some(stem[digit_end..].to_ascii_lowercase())
    } else {
        None
    };
    Some(CelNumber::new(main, branch))
}

fn extract_last_number(stem: &str) -> Option<u32> {
    let bytes = stem.as_bytes();
    let mut end = bytes.len();
    while end > 0 && !bytes[end - 1].is_ascii_digit() {
        end -= 1;
    }
    let mut start = end;
    while start > 0 && bytes[start - 1].is_ascii_digit() {
        start -= 1;
    }
    if start == end {
        return None;
    }
    stem[start..end].parse().ok()
}

fn has_extension(path: &Path, allowed: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| allowed.iter().any(|a| ext.eq_ignore_ascii_case(a)))
}
