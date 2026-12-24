//! Headless annotation session state (Batch 5 Phase A).
//!
//! Pure logic bridging `media-annotate` tool construction and
//! `viewer-core` annotation documents for the viewer-app UI: the
//! active tool selection, style, in-progress pen stroke points and
//! text draft, bounded undo/redo history, and the dirty flag the app
//! uses to decide whether the sidecar needs saving. No I/O happens
//! here; sidecar persistence is a later phase.

use media_annotate::{AnnotationHistory, AnnotationStyle, PenTool, TextTool};
use viewer_core::annotation::AnnotationDoc;
use viewer_core::error::Result;

/// The currently selected annotation tool (UI state only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveAnnotationTool {
    #[default]
    None,
    Pen,
    Text,
}

/// Headless annotation editing state for one media file.
#[derive(Debug, Default)]
pub struct AnnotationSessionState {
    pub doc: AnnotationDoc,
    pub history: AnnotationHistory,
    pub active_tool: ActiveAnnotationTool,
    pub style: AnnotationStyle,
    pub pending_stroke: Vec<[f32; 2]>,
    pub text_draft: String,
    pub dirty: bool,
}

impl AnnotationSessionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// True while a drawing tool (pen or text) is selected.
    pub fn is_tool_active(&self) -> bool {
        self.active_tool != ActiveAnnotationTool::None
    }

    /// Clears media-scoped state for a new media file while retaining
    /// the selected tool and style.
    pub fn reset_for_new_media(&mut self) {
        self.doc = AnnotationDoc::default();
        self.history = AnnotationHistory::default();
        self.pending_stroke.clear();
        self.text_draft.clear();
        self.dirty = false;
    }

    /// Replaces the document (e.g. after a sidecar load) with a fresh
    /// history; in-progress stroke points and the text draft are
    /// discarded and `dirty` resets to false. Tool and style persist.
    pub fn load_doc(&mut self, doc: AnnotationDoc) {
        self.doc = doc;
        self.history = AnnotationHistory::default();
        self.pending_stroke.clear();
        self.text_draft.clear();
        self.dirty = false;
    }

    /// Appends one pen point with both coordinates clamped to
    /// `0.0..=1.0` (see [`clamp_coordinate`]).
    pub fn push_stroke_point(&mut self, point: [f32; 2]) {
        self.pending_stroke
            .push([clamp_coordinate(point[0]), clamp_coordinate(point[1])]);
    }

    /// Builds the pending stroke as a single-frame pen item at
    /// `frame`, records the pre-edit document snapshot, and marks the
    /// document dirty. An empty pending stroke is a no-op (`Ok(false)`).
    ///
    /// On any construction or validation failure the error propagates
    /// and the state (pending stroke, history, dirty flag) is left
    /// untouched.
    pub fn finish_stroke(&mut self, frame: u64) -> Result<bool> {
        if self.pending_stroke.is_empty() {
            return Ok(false);
        }
        // Build and add against clones first so a failure cannot
        // corrupt the history or the pending stroke.
        let item = PenTool.build_stroke(self.pending_stroke.clone(), frame, frame, &self.style)?;
        let mut updated = self.doc.clone();
        updated.add_item(item)?;
        self.history.push_snapshot(self.doc.clone());
        self.doc = updated;
        self.pending_stroke.clear();
        self.dirty = true;
        Ok(true)
    }

    /// Commits the text draft as a single-frame text item at
    /// `normalized_pos` (clamped to `0.0..=1.0`). A blank (whitespace
    /// only) draft is a no-op (`Ok(false)`). On failure the error
    /// propagates and the draft/state are left untouched.
    pub fn commit_text(&mut self, normalized_pos: [f32; 2], frame: u64) -> Result<bool> {
        self.commit_text_with_size(normalized_pos, frame, None)
    }

    /// Commits the text draft with an optional explicit font size in pixels.
    pub fn commit_text_with_size(
        &mut self,
        normalized_pos: [f32; 2],
        frame: u64,
        font_size: Option<f32>,
    ) -> Result<bool> {
        if self.text_draft.trim().is_empty() {
            return Ok(false);
        }
        let position = [
            clamp_coordinate(normalized_pos[0]),
            clamp_coordinate(normalized_pos[1]),
        ];
        let item = TextTool.build_text(
            position,
            self.text_draft.clone(),
            font_size,
            frame,
            frame,
            &self.style,
        )?;
        let mut updated = self.doc.clone();
        updated.add_item(item)?;
        self.history.push_snapshot(self.doc.clone());
        self.doc = updated;
        self.text_draft.clear();
        self.dirty = true;
        Ok(true)
    }

    /// Derives a readable logical text font size (1000 px long-edge basis)
    /// from the current stroke-width slider.
    pub fn text_font_size(&self) -> f32 {
        (16.0 + self.style.stroke_width * 2.5).clamp(18.0, 80.0)
    }

    /// Updates an existing text item's contents, color, and/or logical font
    /// size with a single undo snapshot. Blank text deletes the item instead.
    pub fn update_text_item(
        &mut self,
        index: usize,
        new_text: String,
        new_color: Option<[u8; 4]>,
        new_font_size: Option<f32>,
    ) -> Result<bool> {
        if index >= self.doc.items.len() {
            return Ok(false);
        }
        if new_text.trim().is_empty() {
            return Ok(self.remove_item(index));
        }
        let mut updated = self.doc.clone();
        let item = &mut updated.items[index];
        let mut style = AnnotationStyle::from_item(item);
        if let Some(color) = new_color {
            style.color = color;
        }
        match &mut item.kind {
            viewer_core::annotation::AnnotationKind::Text {
                text, font_size, ..
            } => {
                *text = new_text;
                if let Some(sz) = new_font_size {
                    *font_size = Some(sz);
                }
            }
            _ => return Ok(false),
        }
        style.apply_to_item(item)?;
        updated.validate()?;
        self.history.push_snapshot(self.doc.clone());
        self.doc = updated;
        self.dirty = true;
        Ok(true)
    }

    /// Moves an existing text item to `new_pos` (clamped to `0.0..=1.0`).
    /// Pass `record_undo = true` on drag start so an entire drag becomes one
    /// clean undo step.
    pub fn move_text_item(&mut self, index: usize, new_pos: [f32; 2], record_undo: bool) -> bool {
        let Some(item) = self.doc.items.get(index) else {
            return false;
        };
        if !matches!(
            item.kind,
            viewer_core::annotation::AnnotationKind::Text { .. }
        ) {
            return false;
        }
        if record_undo {
            self.history.push_snapshot(self.doc.clone());
        }
        if let viewer_core::annotation::AnnotationKind::Text { position, .. } =
            &mut self.doc.items[index].kind
        {
            *position = [clamp_coordinate(new_pos[0]), clamp_coordinate(new_pos[1])];
            self.dirty = true;
            true
        } else {
            false
        }
    }

    /// Removes one annotation item by index with an undo snapshot.
    pub fn remove_item(&mut self, index: usize) -> bool {
        if index >= self.doc.items.len() {
            return false;
        }
        self.history.push_snapshot(self.doc.clone());
        self.doc.items.remove(index);
        self.dirty = true;
        true
    }

    /// Pops the previous snapshot into `doc`; `false` (with no state
    /// change) when nothing is undoable.
    pub fn undo(&mut self) -> bool {
        match self.history.undo(self.doc.clone()) {
            Some(doc) => {
                self.doc = doc;
                self.dirty = true;
                true
            }
            None => false,
        }
    }

    /// Pops the next snapshot into `doc`; `false` (with no state
    /// change) when nothing is redoable.
    pub fn redo(&mut self) -> bool {
        match self.history.redo(self.doc.clone()) {
            Some(doc) => {
                self.doc = doc;
                self.dirty = true;
                true
            }
            None => false,
        }
    }
}

/// Clamps one normalized coordinate to `0.0..=1.0`.
///
/// NaN is not a valid annotation coordinate, so it maps to `0.0` as a
/// deterministic finite fallback; infinities saturate to the range
/// bounds through `f32::clamp` comparisons (never panic).
fn clamp_coordinate(value: f32) -> f32 {
    if value.is_nan() {
        0.0
    } else {
        value.clamp(0.0, 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use viewer_core::annotation::{AnnotationItem, AnnotationKind};
    use viewer_core::error::MediaError;

    #[test]
    fn new_state_is_inactive_and_clean() {
        let state = AnnotationSessionState::new();
        assert_eq!(state.active_tool, ActiveAnnotationTool::None);
        assert!(!state.is_tool_active());
        assert!(!state.dirty);
        assert!(state.doc.items.is_empty());
        assert!(state.pending_stroke.is_empty());
        assert!(state.text_draft.is_empty());
        assert!(!state.history.can_undo());
        assert!(!state.history.can_redo());
    }

    #[test]
    fn finish_stroke_builds_item_and_marks_dirty() {
        let mut state = AnnotationSessionState::new();
        state.active_tool = ActiveAnnotationTool::Pen;
        assert!(state.is_tool_active());

        // Empty pending stroke is a no-op.
        assert!(!state.finish_stroke(7).unwrap());
        assert!(!state.dirty);

        state.push_stroke_point([0.1, 0.2]);
        state.push_stroke_point([0.9, 0.8]);
        assert!(state.finish_stroke(7).unwrap());
        assert!(state.dirty);
        assert!(state.pending_stroke.is_empty());
        assert_eq!(state.doc.items.len(), 1);
        assert_eq!(state.doc.items[0].start, 7);
        assert_eq!(state.doc.items[0].end, 7);
        match &state.doc.items[0].kind {
            AnnotationKind::Stroke { points } => {
                assert_eq!(points, &vec![[0.1, 0.2], [0.9, 0.8]]);
            }
            other => panic!("expected Stroke, got {other:?}"),
        }
        assert_eq!(state.doc.items_for_frame(7).len(), 1);
        assert!(state.history.can_undo());
        assert!(!state.history.can_redo());
    }

    #[test]
    fn push_stroke_point_clamps_coordinates_deterministically() {
        let mut state = AnnotationSessionState::new();
        state.push_stroke_point([1.5, -0.5]);
        state.push_stroke_point([f32::NAN, f32::INFINITY]);
        state.push_stroke_point([f32::NEG_INFINITY, 0.5]);
        // Out-of-range values clamp; NaN falls back to 0.0; infinities
        // saturate to the bounds.
        assert_eq!(
            state.pending_stroke,
            vec![[1.0, 0.0], [0.0, 1.0], [0.0, 0.5]]
        );
        assert!(state.finish_stroke(0).unwrap());
        match &state.doc.items[0].kind {
            AnnotationKind::Stroke { points } => {
                assert_eq!(points, &vec![[1.0, 0.0], [0.0, 1.0], [0.0, 0.5]]);
            }
            other => panic!("expected Stroke, got {other:?}"),
        }
    }

    #[test]
    fn commit_text_builds_item_and_rejects_blank_draft() {
        let mut state = AnnotationSessionState::new();
        state.active_tool = ActiveAnnotationTool::Text;

        // Blank / whitespace-only drafts are a no-op and keep the draft.
        state.text_draft = "   ".to_owned();
        assert!(!state.commit_text([0.5, 0.5], 3).unwrap());
        assert_eq!(state.text_draft, "   ");
        assert!(!state.dirty);
        assert!(!state.history.can_undo());

        state.text_draft = "note".to_owned();
        assert!(state.commit_text([1.4, -0.2], 3).unwrap());
        assert!(state.text_draft.is_empty());
        assert!(state.dirty);
        assert_eq!(state.doc.items.len(), 1);
        match &state.doc.items[0].kind {
            AnnotationKind::Text {
                position,
                text,
                font_size,
            } => {
                // Position clamped into 0.0..=1.0.
                assert_eq!(position, &[1.0, 0.0]);
                assert_eq!(text, "note");
                assert_eq!(*font_size, None);
            }
            other => panic!("expected Text, got {other:?}"),
        }
        assert_eq!(state.doc.items[0].start, 3);
        assert_eq!(state.doc.items[0].end, 3);
    }

    #[test]
    fn undo_redo_round_trip_and_dirty_transitions() {
        let mut state = AnnotationSessionState::new();
        assert!(!state.undo()); // nothing to undo
        assert!(!state.redo()); // nothing to redo
        assert!(!state.dirty);

        state.push_stroke_point([0.5, 0.5]);
        assert!(state.finish_stroke(1).unwrap());
        assert!(state.dirty);
        assert!(state.history.can_undo());

        assert!(state.undo());
        assert!(state.doc.items.is_empty());
        assert!(state.dirty);
        assert!(state.history.can_redo());

        assert!(state.redo());
        assert_eq!(state.doc.items.len(), 1);
        assert!(!state.redo()); // redo stack drained

        // Undo again, then an empty undo leaves the state untouched.
        assert!(state.undo());
        assert!(!state.undo());
        assert!(state.doc.items.is_empty());
        assert_eq!(state.doc.items_for_frame(1).len(), 0);
    }

    #[test]
    fn failed_commit_preserves_state() {
        let mut state = AnnotationSessionState::new();
        state.style.stroke_width = 0.0; // invalid style: build must fail

        state.push_stroke_point([0.5, 0.5]);
        let error = state.finish_stroke(1).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
        assert_eq!(state.pending_stroke, vec![[0.5, 0.5]]);
        assert!(!state.dirty);
        assert!(!state.history.can_undo());
        assert!(state.doc.items.is_empty());

        state.text_draft = "x".to_owned();
        assert!(state.commit_text([0.0, 0.0], 1).is_err());
        assert_eq!(state.text_draft, "x");
        assert!(!state.dirty);
        assert!(state.doc.items.is_empty());
    }

    #[test]
    fn reset_for_new_media_keeps_tool_and_style() {
        let mut state = AnnotationSessionState::new();
        state.active_tool = ActiveAnnotationTool::Text;
        state.style.stroke_width = 7.5;
        state.push_stroke_point([0.0, 0.0]);
        state.finish_stroke(0).unwrap();
        state.text_draft = "draft".to_owned();
        state.dirty = true;

        state.reset_for_new_media();

        assert_eq!(state.active_tool, ActiveAnnotationTool::Text);
        assert_eq!(state.style.stroke_width, 7.5);
        assert!(state.doc.items.is_empty());
        assert!(!state.history.can_undo());
        assert!(!state.history.can_redo());
        assert!(state.pending_stroke.is_empty());
        assert!(state.text_draft.is_empty());
        assert!(!state.dirty);
    }

    #[test]
    fn load_doc_replaces_document_and_resets_history() {
        let mut state = AnnotationSessionState::new();
        state.active_tool = ActiveAnnotationTool::Pen;
        state.push_stroke_point([0.0, 0.0]);
        state.finish_stroke(0).unwrap();
        state.push_stroke_point([0.2, 0.2]); // in-progress edit
        state.text_draft = "wip".to_owned();
        state.dirty = true;

        let mut incoming = AnnotationDoc::default();
        incoming
            .add_item(
                AnnotationItem::new(
                    AnnotationKind::Text {
                        position: [0.5, 0.5],
                        text: "in".to_owned(),
                        font_size: None,
                    },
                    2,
                    4,
                )
                .unwrap(),
            )
            .unwrap();
        state.load_doc(incoming.clone());

        assert_eq!(state.doc, incoming);
        assert!(!state.history.can_undo());
        assert!(!state.history.can_redo());
        assert!(state.pending_stroke.is_empty());
        assert!(state.text_draft.is_empty());
        assert!(!state.dirty);
        // Tool and style persist across a document load.
        assert_eq!(state.active_tool, ActiveAnnotationTool::Pen);
    }
}
