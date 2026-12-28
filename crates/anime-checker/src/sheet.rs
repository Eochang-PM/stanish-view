//! Block + free-column timesheet overlay geometry (3s / 6s / multi-page concatenation
//! and arbitrary margin columns).

use serde::{Deserialize, Serialize};

use crate::model::TrackId;
use crate::preset::{SheetBlockRect, SheetLayoutPreset};

/// Stable identifier for a column on the timesheet overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ColumnId(pub u32);

/// One cel column on the timesheet overlay.
///
/// `x0` and `x1` are block-local normalized horizontal coordinates where `0.0..=1.0`
/// spans each time block's `[block.x0, block.x1]`. Margin columns (`is_margin = true`)
/// may sit outside `0.0..=1.0` (e.g. negative X to the left of column `A`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SheetColumn {
    pub id: ColumnId,
    pub label: String,
    pub track_id: Option<TrackId>,
    pub x0: f32,
    pub x1: f32,
    pub is_margin: bool,
}

/// Result of hit-testing a page-normalized `(u, v)` pointer position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SheetHit {
    pub global_frame: u32,
    pub column_id: ColumnId,
    pub page_idx: usize,
    pub block_idx: usize,
    pub frame_in_block: u32,
}

/// Multi-page, multi-block timesheet geometry and column layout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimesheetLayout {
    pub frames_per_block: u32,
    pub blocks: Vec<SheetBlockRect>,
    pub page_count: usize,
    pub columns: Vec<SheetColumn>,
    next_column_id: u32,
}

impl TimesheetLayout {
    /// Builds a layout from a [`SheetLayoutPreset`] and sheet `page_count` (minimum 1).
    pub fn from_preset(preset: &SheetLayoutPreset, page_count: usize) -> Self {
        let count = preset.default_columns.len();
        let mut columns = Vec::with_capacity(count);
        for (idx, label) in preset.default_columns.iter().enumerate() {
            let x0 = idx as f32 / count.max(1) as f32;
            let x1 = (idx + 1) as f32 / count.max(1) as f32;
            columns.push(SheetColumn {
                id: ColumnId(idx as u32),
                label: label.clone(),
                track_id: None,
                x0,
                x1,
                is_margin: false,
            });
        }
        Self {
            frames_per_block: preset.frames_per_block.max(1),
            blocks: preset.blocks.clone(),
            page_count: page_count.max(1),
            next_column_id: columns.len() as u32,
            columns,
        }
    }

    /// Number of frames covered by a single timesheet page.
    pub fn frames_per_page(&self) -> u32 {
        self.frames_per_block
            .saturating_mul(self.blocks.len() as u32)
    }

    /// Total frames across all concatenated timesheet pages.
    pub fn total_frames(&self) -> u32 {
        self.frames_per_page()
            .saturating_mul(self.page_count as u32)
    }

    /// Maps `(page_idx, block_idx, frame_in_block)` to a 0-based `global_frame`.
    pub fn to_global_frame(
        &self,
        page_idx: usize,
        block_idx: usize,
        frame_in_block: u32,
    ) -> Option<u32> {
        if page_idx >= self.page_count
            || block_idx >= self.blocks.len()
            || frame_in_block >= self.frames_per_block
        {
            return None;
        }
        let page_offset = (page_idx as u32).checked_mul(self.frames_per_page())?;
        let block_offset = (block_idx as u32).checked_mul(self.frames_per_block)?;
        page_offset
            .checked_add(block_offset)?
            .checked_add(frame_in_block)
    }

    /// Maps a 0-based `global_frame` back to `(page_idx, block_idx, frame_in_block)`.
    pub fn from_global_frame(&self, global_frame: u32) -> Option<(usize, usize, u32)> {
        let fpp = self.frames_per_page();
        if fpp == 0 || global_frame >= self.total_frames() {
            return None;
        }
        let page_idx = (global_frame / fpp) as usize;
        let rem = global_frame % fpp;
        let block_idx = (rem / self.frames_per_block) as usize;
        let frame_in_block = rem % self.frames_per_block;
        Some((page_idx, block_idx, frame_in_block))
    }

    /// Adds a free-positioned margin column (e.g., `A下` to the left of column `A`).
    pub fn add_margin_column(
        &mut self,
        label: impl Into<String>,
        track_id: Option<TrackId>,
        x0: f32,
        x1: f32,
    ) -> ColumnId {
        let (lo, hi) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let hi = if (hi - lo).abs() < 0.01 {
            lo + 0.05
        } else {
            hi
        };
        let id = ColumnId(self.next_column_id);
        self.next_column_id += 1;
        self.columns.push(SheetColumn {
            id,
            label: label.into(),
            track_id,
            x0: lo,
            x1: hi,
            is_margin: true,
        });
        id
    }

    /// Replaces all columns (e.g. when restoring a `.stanish-sheet.json` project) and
    /// advances `next_column_id` past every restored column ID.
    pub fn replace_columns(&mut self, columns: Vec<SheetColumn>) {
        let next_id = columns
            .iter()
            .map(|c| c.id.0.saturating_add(1))
            .max()
            .unwrap_or(0);
        self.columns = columns;
        self.next_column_id = self.next_column_id.max(next_id);
    }

    /// Translates a column horizontally by `delta_x` in block-local normalized units.
    pub fn move_column(&mut self, id: ColumnId, delta_x: f32) -> bool {
        let Some(col) = self.columns.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        col.x0 += delta_x;
        col.x1 += delta_x;
        true
    }

    /// Resizes a column's horizontal bounds in block-local normalized units.
    pub fn resize_column(&mut self, id: ColumnId, new_x0: f32, new_x1: f32) -> bool {
        if !new_x0.is_finite() || !new_x1.is_finite() || new_x0 >= new_x1 {
            return false;
        }
        let Some(col) = self.columns.iter_mut().find(|c| c.id == id) else {
            return false;
        };
        col.x0 = new_x0;
        col.x1 = new_x1;
        true
    }

    /// Converts a column's block-local X span into page-normalized `(u0, u1)` for `block_idx`.
    pub fn column_page_x_range(&self, block_idx: usize, col: &SheetColumn) -> Option<(f32, f32)> {
        let block = self.blocks.get(block_idx)?;
        let bw = block.x1 - block.x0;
        Some((block.x0 + col.x0 * bw, block.x0 + col.x1 * bw))
    }

    /// Converts a block-local frame index into page-normalized vertical `(v0, v1)`.
    pub fn frame_page_y_range(&self, block_idx: usize, frame_in_block: u32) -> Option<(f32, f32)> {
        let block = self.blocks.get(block_idx)?;
        if frame_in_block >= self.frames_per_block {
            return None;
        }
        let bh = block.y1 - block.y0;
        let step = bh / self.frames_per_block as f32;
        let v0 = block.y0 + frame_in_block as f32 * step;
        Some((v0, v0 + step))
    }

    /// Pure hit-test from page-normalized coordinates `(u, v) ∈ [0.0, 1.0]^2`
    /// to `(global_frame, column_id)`.
    pub fn hit_test(&self, page_idx: usize, u: f32, v: f32) -> Option<SheetHit> {
        if page_idx >= self.page_count || !u.is_finite() || !v.is_finite() {
            return None;
        }
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            return None;
        }

        // Check margin columns first, then standard columns, preferring the block whose
        // horizontal span is closest to `u` when a margin column sits outside [0.0, 1.0].
        let mut best_hit: Option<(f32, bool, SheetHit)> = None;

        for (block_idx, block) in self.blocks.iter().enumerate() {
            if v < block.y0 || v > block.y1 {
                continue;
            }
            let bw = block.x1 - block.x0;
            let bh = block.y1 - block.y0;
            if bw <= 0.0 || bh <= 0.0 {
                continue;
            }

            let local_u = (u - block.x0) / bw;
            let local_v = ((v - block.y0) / bh).clamp(0.0, 0.999_999);
            let frame_in_block = (local_v * self.frames_per_block as f32).floor() as u32;
            let Some(global_frame) = self.to_global_frame(page_idx, block_idx, frame_in_block)
            else {
                continue;
            };

            let block_center = (block.x0 + block.x1) * 0.5;
            let dist = (u - block_center).abs();

            for col in &self.columns {
                if local_u >= col.x0 && local_u <= col.x1 {
                    let hit = SheetHit {
                        global_frame,
                        column_id: col.id,
                        page_idx,
                        block_idx,
                        frame_in_block,
                    };
                    let replace = match best_hit {
                        None => true,
                        Some((best_dist, best_is_margin, _)) => {
                            (col.is_margin && !best_is_margin && (dist - best_dist).abs() < 0.05)
                                || dist < best_dist
                        }
                    };
                    if replace {
                        best_hit = Some((dist, col.is_margin, hit));
                    }
                }
            }
        }

        best_hit.map(|(_, _, hit)| hit)
    }
}
