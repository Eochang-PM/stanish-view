#![forbid(unsafe_code)]
//! Multi-media Compare Mode (2–4 panes) state and pure layout geometry.
//!
//! - Slot 0 ("A") is always the primary media already loaded in `StudioViewer`.
//! - Secondary slots ("B", "C", "D") use GPU `slot_id`s `1`, `2`, `3` matching
//!   `crate::video_wgpu::paint_nv12_frame_in_slot`.
//! - Layouts by selected pane count (`2`, `3`, or `4`):
//!   - 2 panes: Side-by-Side (1×2) / Split-Wipe / Flip / Translucent Overlay.
//!   - 3 panes: Inverted triangle (`▽`) — top row 2 equal slots (A, B),
//!     bottom row 1 centered slot (C) with the exact same width as a top slot.
//!   - 4 panes: 2×2 grid (A, B, C, D).
//! - Dropping a file onto a pane replaces that exact pane in place without
//!   changing the pane count.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui::{Pos2, Rect, TextureHandle};
use media_image::DecodedImage;
use media_video::StreamingVideoSession;
use viewer_core::media::DecodedVideoFrame;

/// Maximum simultaneous media panes in Compare Mode (A, B, C, D).
pub const MAX_COMPARE_SLOTS: usize = 4;

/// Layout gap between adjacent compare tiles in logical points.
pub const COMPARE_GAP: f32 = 4.0;

/// Display mode when `target_panes == 2`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompareLayoutMode {
    #[default]
    SideBySide,
    SplitWipe,
    Flip,
    /// Translucent overlay of slot B over slot A (ideal for comparing a
    /// current cut against a previous revision or reference video/still).
    Overlay,
}

/// One secondary comparison slot (B = slot_id 1, C = slot_id 2, D = slot_id 3).
pub struct CompareSlot {
    pub slot_id: u64,
    pub generation: u64,
    pub path: PathBuf,
    pub label: String,
    pub loading: bool,
    pub error: Option<String>,
    pub image: Option<Arc<DecodedImage>>,
    pub texture: Option<TextureHandle>,
    pub texture_dirty: bool,
    pub stream: Option<Arc<StreamingVideoSession>>,
    pub current_frame: Option<Arc<DecodedVideoFrame>>,
    pub total_frames: u64,
    pub fps: f64,
    pub width: u32,
    pub height: u32,
}

impl CompareSlot {
    pub fn new(slot_id: u64, generation: u64, path: PathBuf) -> Self {
        let label = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("Media")
            .to_owned();
        Self {
            slot_id,
            generation,
            path,
            label,
            loading: true,
            error: None,
            image: None,
            texture: None,
            texture_dirty: false,
            stream: None,
            current_frame: None,
            total_frames: 0,
            fps: 0.0,
            width: 0,
            height: 0,
        }
    }
}

/// Active multi-media comparison session state.
pub struct CompareState {
    pub active: bool,
    /// Selected number of panes (`2`, `3`, or `4`).
    pub target_panes: usize,
    pub mode_2up: CompareLayoutMode,
    /// Normalized wipe position in `[0.0, 1.0]` for `CompareLayoutMode::SplitWipe`.
    pub split_ratio: f32,
    /// Overlay opacity of slot B in `[0.0, 1.0]` for `CompareLayoutMode::Overlay`.
    pub overlay_opacity: f32,
    /// When `mode_2up == Flip`: `false` displays A, `true` displays B.
    pub flip_show_b: bool,
    /// True while the user is dragging the Split-Wipe divider handle.
    pub dragging_wipe: bool,
    /// Secondary slots (index 0 = B / slot_id 1, index 1 = C / slot_id 2, index 2 = D / slot_id 3).
    /// `None` means the pane is currently empty (waiting for a dropped file).
    pub secondary_slots: [Option<CompareSlot>; 3],
    /// Last rendered pane rectangles (`len == target_panes`) for drop hit-testing.
    pub last_slot_rects: Vec<Rect>,
    next_generation: u64,
}

impl Default for CompareState {
    fn default() -> Self {
        Self::new()
    }
}

impl CompareState {
    pub fn new() -> Self {
        Self {
            active: false,
            target_panes: 2,
            mode_2up: CompareLayoutMode::SideBySide,
            split_ratio: 0.5,
            overlay_opacity: 0.45,
            flip_show_b: false,
            dragging_wipe: false,
            secondary_slots: [None, None, None],
            last_slot_rects: Vec::new(),
            next_generation: 1,
        }
    }

    /// Number of secondary panes (`target_panes - 1`, in `1..=3`).
    pub fn secondary_count(&self) -> usize {
        self.target_panes.clamp(2, MAX_COMPARE_SLOTS) - 1
    }

    /// Sets or replaces secondary slot `sec_index` (`0` = B, `1` = C, `2` = D)
    /// in place, returning `(slot_id, generation)` for async loading.
    pub fn set_slot(&mut self, sec_index: usize, path: PathBuf) -> Option<(u64, u64)> {
        if sec_index >= 3 {
            return None;
        }
        let slot_id = (sec_index as u64) + 1;
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        self.secondary_slots[sec_index] = Some(CompareSlot::new(slot_id, generation, path));
        Some((slot_id, generation))
    }

    /// Updates `target_panes` (`2..=4`) and drops any secondary slots beyond
    /// the new count, returning their GPU `slot_id`s for immediate release.
    pub fn set_target_panes(&mut self, panes: usize) -> Vec<u64> {
        let clamped = panes.clamp(2, MAX_COMPARE_SLOTS);
        self.target_panes = clamped;
        if clamped != 2 {
            self.dragging_wipe = false;
            self.flip_show_b = false;
        }
        let keep_sec = clamped - 1;
        let mut released = Vec::new();
        for entry in self.secondary_slots.iter_mut().skip(keep_sec) {
            if let Some(slot) = entry.take() {
                released.push(slot.slot_id);
            }
        }
        released
    }

    /// Returns whether `path` is already loaded in any active secondary slot.
    pub fn contains_path(&self, path: &Path) -> bool {
        let count = self.secondary_count();
        self.secondary_slots[..count]
            .iter()
            .flatten()
            .any(|s| s.path == path)
    }

    /// Deactivates Compare Mode and drops all secondary slots, returning their
    /// `slot_id`s so GPU NV12 textures can be released immediately.
    pub fn close_and_take_slot_ids(&mut self) -> Vec<u64> {
        self.active = false;
        self.flip_show_b = false;
        self.dragging_wipe = false;
        self.last_slot_rects.clear();
        let mut released = Vec::new();
        for entry in &mut self.secondary_slots {
            if let Some(slot) = entry.take() {
                released.push(slot.slot_id);
            }
        }
        released
    }

    pub fn slot_mut(&mut self, slot_id: u64, generation: u64) -> Option<&mut CompareSlot> {
        let idx = slot_id.checked_sub(1)? as usize;
        self.secondary_slots
            .get_mut(idx)?
            .as_mut()
            .filter(|s| s.slot_id == slot_id && s.generation == generation)
    }

    /// Returns which pane (`0` = A, `1` = B, `2` = C, `3` = D) a dropped file
    /// at `pos` should replace.
    ///
    /// - In 2-pane overlapped modes (`SplitWipe`, `Flip`, `Overlay`), drops
    ///   replace slot B (`1`) so dragging a previous revision or other movie
    ///   compares it directly against A without altering pane count.
    /// - In tiled modes (`SideBySide`, 3-pane `▽`, 4-pane 2×2), hits the exact
    ///   pane under `pos` (falling back to slot B `1` if outside).
    pub fn drop_target_pane(&self, pos: Option<Pos2>) -> usize {
        if self.target_panes == 2 && self.mode_2up != CompareLayoutMode::SideBySide {
            return 1;
        }
        if let Some(p) = pos {
            for (idx, rect) in self.last_slot_rects.iter().enumerate() {
                if rect.contains(p) {
                    return idx;
                }
            }
            // Outside strict tile bounds (e.g. side margins beside C in 3-pane
            // mode or thin gutters): pick the nearest tile instead of always
            // falling back to B.
            if let Some((best_idx, _)) =
                self.last_slot_rects
                    .iter()
                    .enumerate()
                    .min_by(|(_, a), (_, b)| {
                        let da = (a.clamp(p) - p).length_sq();
                        let db = (b.clamp(p) - p).length_sq();
                        da.total_cmp(&db)
                    })
            {
                return best_idx;
            }
        }
        1
    }

    /// Returns the longest active secondary video's length converted into
    /// primary-stream frame units (or `None` if no secondary video is loaded).
    pub fn longest_secondary_frame_span(&self, primary_fps: f64) -> Option<u64> {
        let count = self.secondary_count();
        self.secondary_slots[..count]
            .iter()
            .flatten()
            .filter(|slot| slot.total_frames > 0)
            .map(|slot| effective_primary_frame_span(primary_fps, slot.fps, slot.total_frames))
            .max()
    }
}

/// Computes the exact screen-space tile rectangles for `target_panes` (2..=4).
///
/// - 2 panes (`SideBySide`): 2 equal horizontal columns.
/// - 2 panes (`SplitWipe` / `Flip` / `Overlay`): both share `viewport`.
/// - 3 panes: inverted triangle (`▽`) — top row 2 equal tiles (A left, B right),
///   bottom row 1 centered tile (C) with the exact same width as A and B.
/// - 4 panes: 2×2 grid (A top-left, B top-right, C bottom-left, D bottom-right).
pub fn compute_compare_slot_rects(
    viewport: Rect,
    target_panes: usize,
    mode_2up: CompareLayoutMode,
) -> Vec<Rect> {
    let w = viewport.width().max(1.0);
    let h = viewport.height().max(1.0);
    let gap = COMPARE_GAP.min(w * 0.1).min(h * 0.1);

    match target_panes {
        0 | 1 => vec![viewport],
        2 => match mode_2up {
            CompareLayoutMode::SideBySide => {
                let half_w = ((w - gap) * 0.5).max(1.0);
                let left = Rect::from_min_max(
                    viewport.min,
                    Pos2::new(viewport.min.x + half_w, viewport.max.y),
                );
                let right = Rect::from_min_max(
                    Pos2::new(viewport.min.x + half_w + gap, viewport.min.y),
                    viewport.max,
                );
                vec![left, right]
            }
            CompareLayoutMode::SplitWipe | CompareLayoutMode::Flip | CompareLayoutMode::Overlay => {
                vec![viewport, viewport]
            }
        },
        3 => {
            // Inverted triangle (▽): top 2 equal tiles, bottom 1 centered tile
            // with the exact same width as each top tile.
            let half_w = ((w - gap) * 0.5).max(1.0);
            let half_h = ((h - gap) * 0.5).max(1.0);
            let top_left = Rect::from_min_max(
                viewport.min,
                Pos2::new(viewport.min.x + half_w, viewport.min.y + half_h),
            );
            let top_right = Rect::from_min_max(
                Pos2::new(viewport.min.x + half_w + gap, viewport.min.y),
                Pos2::new(viewport.max.x, viewport.min.y + half_h),
            );
            let bottom_x = viewport.min.x + (w - half_w) * 0.5;
            let bottom_center = Rect::from_min_max(
                Pos2::new(bottom_x, viewport.min.y + half_h + gap),
                Pos2::new(bottom_x + half_w, viewport.max.y),
            );
            vec![top_left, top_right, bottom_center]
        }
        _ => {
            // 2×2 grid for 4 panes.
            let half_w = ((w - gap) * 0.5).max(1.0);
            let half_h = ((h - gap) * 0.5).max(1.0);
            let top_left = Rect::from_min_max(
                viewport.min,
                Pos2::new(viewport.min.x + half_w, viewport.min.y + half_h),
            );
            let top_right = Rect::from_min_max(
                Pos2::new(viewport.min.x + half_w + gap, viewport.min.y),
                Pos2::new(viewport.max.x, viewport.min.y + half_h),
            );
            let bottom_left = Rect::from_min_max(
                Pos2::new(viewport.min.x, viewport.min.y + half_h + gap),
                Pos2::new(viewport.min.x + half_w, viewport.max.y),
            );
            let bottom_right = Rect::from_min_max(
                Pos2::new(viewport.min.x + half_w + gap, viewport.min.y + half_h + gap),
                viewport.max,
            );
            vec![top_left, top_right, bottom_left, bottom_right]
        }
    }
}

/// Maps primary video `primary_frame` to a secondary video slot's frame index.
///
/// When both clips share the same frame rate (within 0.01 fps) or either FPS is
/// unavailable, frame indices are locked 1:1 (ideal for animation retakes).
/// Otherwise, maps by elapsed timestamp so different frame-rate videos stay in
/// time sync, clamped to `secondary_total - 1`.
pub fn map_sync_frame(
    primary_frame: u64,
    primary_fps: f64,
    secondary_fps: f64,
    secondary_total: u64,
) -> u64 {
    if secondary_total == 0 {
        return 0;
    }
    let last = secondary_total - 1;
    let mapped =
        if primary_fps > 0.0 && secondary_fps > 0.0 && (primary_fps - secondary_fps).abs() > 0.01 {
            ((primary_frame as f64 / primary_fps) * secondary_fps)
                .round()
                .max(0.0) as u64
        } else {
            primary_frame
        };
    mapped.min(last)
}

/// Converts a secondary video's total frame count into equivalent primary-video
/// frame units so Compare Mode plays and loops on the longest clip's timeline.
pub fn effective_primary_frame_span(
    primary_fps: f64,
    secondary_fps: f64,
    secondary_total: u64,
) -> u64 {
    if secondary_total == 0 {
        return 0;
    }
    if primary_fps > 0.0 && secondary_fps > 0.0 && (primary_fps - secondary_fps).abs() > 0.01 {
        ((secondary_total as f64 / secondary_fps) * primary_fps)
            .ceil()
            .max(1.0) as u64
    } else {
        secondary_total
    }
}

/// Human-readable slot badge letter (`"A"`, `"B"`, `"C"`, `"D"`).
pub const fn slot_letter(display_index: usize) -> &'static str {
    match display_index {
        0 => "A",
        1 => "B",
        2 => "C",
        _ => "D",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_2up_side_by_side_splits_equally() {
        let vp = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1004.0, 600.0));
        let rects = compute_compare_slot_rects(vp, 2, CompareLayoutMode::SideBySide);
        assert_eq!(rects.len(), 2);
        assert!((rects[0].width() - 500.0).abs() < 0.01);
        assert!((rects[1].width() - 500.0).abs() < 0.01);
        assert!((rects[1].min.x - rects[0].max.x - COMPARE_GAP).abs() < 0.01);
        assert!((rects[0].height() - 600.0).abs() < 0.01);
    }

    #[test]
    fn layout_2up_overlay_shares_full_viewport() {
        let vp = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(800.0, 600.0));
        let rects = compute_compare_slot_rects(vp, 2, CompareLayoutMode::Overlay);
        assert_eq!(rects, vec![vp, vp]);
    }

    #[test]
    fn layout_3up_inverted_triangle_centers_bottom_slot_with_equal_width() {
        let vp = Rect::from_min_max(Pos2::new(10.0, 20.0), Pos2::new(1014.0, 624.0));
        let rects = compute_compare_slot_rects(vp, 3, CompareLayoutMode::SideBySide);
        assert_eq!(rects.len(), 3);
        let [a, b, c] = [rects[0], rects[1], rects[2]];
        assert!((a.width() - 500.0).abs() < 0.01);
        assert!((b.width() - 500.0).abs() < 0.01);
        assert!((c.width() - 500.0).abs() < 0.01);
        assert!((a.min.y - b.min.y).abs() < 0.01);
        assert!((c.center().x - vp.center().x).abs() < 0.01);
        assert!(c.min.y > a.max.y);
    }

    #[test]
    fn layout_4up_grid_has_four_non_overlapping_quadrants() {
        let vp = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1004.0, 604.0));
        let rects = compute_compare_slot_rects(vp, 4, CompareLayoutMode::SideBySide);
        assert_eq!(rects.len(), 4);
        for r in &rects {
            assert!((r.width() - 500.0).abs() < 0.01);
            assert!((r.height() - 300.0).abs() < 0.01);
        }
        assert!((rects[0].min.y - rects[1].min.y).abs() < 0.01);
        assert!((rects[2].min.y - rects[3].min.y).abs() < 0.01);
        assert!(rects[2].min.y > rects[0].max.y);
    }

    #[test]
    fn drop_target_hits_exact_pane_in_tiled_mode_and_b_in_overlay() {
        let vp = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1004.0, 604.0));
        let mut state = CompareState::new();
        state.target_panes = 3;
        state.last_slot_rects = compute_compare_slot_rects(vp, 3, CompareLayoutMode::SideBySide);
        assert_eq!(state.drop_target_pane(Some(Pos2::new(100.0, 100.0))), 0);
        assert_eq!(state.drop_target_pane(Some(Pos2::new(800.0, 100.0))), 1);
        assert_eq!(state.drop_target_pane(Some(Pos2::new(500.0, 500.0))), 2);

        state.target_panes = 2;
        state.mode_2up = CompareLayoutMode::Overlay;
        state.last_slot_rects = compute_compare_slot_rects(vp, 2, CompareLayoutMode::Overlay);
        assert_eq!(state.drop_target_pane(Some(Pos2::new(100.0, 100.0))), 1);
    }

    #[test]
    fn set_target_panes_releases_trimmed_gpu_slot_ids() {
        let mut state = CompareState::new();
        state.target_panes = 4;
        state.set_slot(0, PathBuf::from("b.mp4"));
        state.set_slot(1, PathBuf::from("c.mp4"));
        state.set_slot(2, PathBuf::from("d.mp4"));
        let released = state.set_target_panes(2);
        assert_eq!(released, vec![2, 3]);
        assert!(state.secondary_slots[0].is_some());
        assert!(state.secondary_slots[1].is_none());
        assert!(state.secondary_slots[2].is_none());
    }

    #[test]
    fn sync_frame_maps_identical_fps_one_to_one_and_clamps() {
        assert_eq!(map_sync_frame(12, 24.0, 24.0, 100), 12);
        assert_eq!(map_sync_frame(150, 24.0, 24.0, 100), 99);
        assert_eq!(map_sync_frame(5, 24.0, 24.0, 0), 0);
    }

    #[test]
    fn sync_frame_maps_different_fps_by_timestamp() {
        assert_eq!(map_sync_frame(24, 24.0, 30.0, 200), 30);
    }
}
