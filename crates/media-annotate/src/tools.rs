//! Annotation tools (pen/text), the tool registry, style metadata,
//! and bounded undo/redo history (Batch 3 Phase A).

use serde::{Deserialize, Serialize};
use viewer_core::annotation::{AnnotationDoc, AnnotationItem, AnnotationKind};
use viewer_core::error::{MediaError, Result};
use viewer_core::traits::AnnotationTool;

/// Outline color choice for strokes and text (intentionally limited to two
/// high-contrast options: white or black).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutlineColor {
    /// Crisp white outline (`#FFFFFF`).
    #[default]
    White,
    /// Deep black outline (`#101010`).
    Black,
}

/// Visual style applied to an annotation item and persisted under the
/// item `extensions` key `"style"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnnotationStyle {
    /// RGBA color; defaults to the annotation red.
    pub color: [u8; 4],
    /// Stroke width; must be finite and strictly positive.
    pub stroke_width: f32,
    /// Optional outline behind strokes and text.
    #[serde(default)]
    pub outline: bool,
    /// Explicit outline color (white or black) when `outline` is enabled.
    #[serde(default)]
    pub outline_mode: OutlineColor,
}

impl Default for AnnotationStyle {
    fn default() -> Self {
        Self {
            color: [255, 48, 48, 255],
            stroke_width: 3.0,
            outline: false,
            outline_mode: OutlineColor::White,
        }
    }
}

impl AnnotationStyle {
    /// Returns the RGBA outline color matching the item alpha.
    pub fn outline_color(&self) -> [u8; 4] {
        let a = self.color[3];
        match self.outline_mode {
            OutlineColor::White => [255, 255, 255, a],
            OutlineColor::Black => [16, 16, 16, a],
        }
    }

    /// Rejects non-finite or non-positive stroke widths.
    pub fn validate(&self) -> Result<()> {
        if !self.stroke_width.is_finite() || self.stroke_width <= 0.0 {
            return Err(MediaError::Annotation(format!(
                "AnnotationStyle: stroke_width must be finite and > 0 (got {})",
                self.stroke_width
            )));
        }
        Ok(())
    }

    /// Validates this style and stores it in `item.extensions` under
    /// the `"style"` key.
    pub fn apply_to_item(&self, item: &mut AnnotationItem) -> Result<()> {
        self.validate()?;
        let value = serde_json::to_value(self).map_err(|error| {
            MediaError::Annotation(format!("AnnotationStyle: serialization failed: {error}"))
        })?;
        item.extensions.insert("style".to_string(), value);
        Ok(())
    }

    /// Restores the `"style"` extension, falling back to
    /// [`AnnotationStyle::default`] when the key is missing, malformed,
    /// or fails [`AnnotationStyle::validate`].
    pub fn from_item(item: &AnnotationItem) -> AnnotationStyle {
        match item.extensions.get("style") {
            Some(value) => serde_json::from_value::<AnnotationStyle>(value.clone())
                .ok()
                .filter(|style| style.validate().is_ok())
                .unwrap_or_default(),
            None => AnnotationStyle::default(),
        }
    }
}

/// Builds an item scoped to a single frame (`start == end == frame`),
/// optionally carrying `style` metadata.
pub fn single_frame_item(
    kind: AnnotationKind,
    frame: u64,
    style: Option<&AnnotationStyle>,
) -> Result<AnnotationItem> {
    let mut item = AnnotationItem::new(kind, frame, frame)?;
    if let Some(style) = style {
        style.apply_to_item(&mut item)?;
    }
    Ok(item)
}

/// Freehand pen strokes over an inclusive frame range.
#[derive(Debug, Clone, Copy, Default)]
pub struct PenTool;

impl AnnotationTool for PenTool {
    fn tool_id(&self) -> &str {
        "pen"
    }

    fn display_name(&self) -> &str {
        "Pen"
    }
}

impl PenTool {
    /// Builds a validated stroke item and applies `style`.
    pub fn build_stroke(
        &self,
        points: Vec<[f32; 2]>,
        start_frame: u64,
        end_frame: u64,
        style: &AnnotationStyle,
    ) -> Result<AnnotationItem> {
        if points.is_empty() {
            return Err(MediaError::Annotation(
                "PenTool: stroke requires at least one point".into(),
            ));
        }
        let mut item =
            self.build_item(AnnotationKind::Stroke { points }, start_frame, end_frame)?;
        style.apply_to_item(&mut item)?;
        Ok(item)
    }
}

/// Text labels at a normalized position over an inclusive frame range.
#[derive(Debug, Clone, Copy, Default)]
pub struct TextTool;

impl AnnotationTool for TextTool {
    fn tool_id(&self) -> &str {
        "text"
    }

    fn display_name(&self) -> &str {
        "Text"
    }
}

impl TextTool {
    /// Builds a validated text item and applies `style`.
    pub fn build_text(
        &self,
        position: [f32; 2],
        text: impl Into<String>,
        font_size: Option<f32>,
        start_frame: u64,
        end_frame: u64,
        style: &AnnotationStyle,
    ) -> Result<AnnotationItem> {
        let text = text.into();
        if text.trim().is_empty() {
            return Err(MediaError::Annotation(
                "TextTool: text must not be empty".into(),
            ));
        }
        if let Some(size) = font_size {
            if !size.is_finite() || size <= 0.0 {
                return Err(MediaError::Annotation(format!(
                    "TextTool: font_size must be finite and > 0 (got {size})"
                )));
            }
        }
        let mut item = self.build_item(
            AnnotationKind::Text {
                position,
                text,
                font_size,
            },
            start_frame,
            end_frame,
        )?;
        style.apply_to_item(&mut item)?;
        Ok(item)
    }
}

/// Ordered registry of annotation tools keyed by [`AnnotationTool::tool_id`].
pub struct ToolRegistry {
    tools: Vec<Box<dyn AnnotationTool>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self { tools: Vec::new() }
    }

    /// Registry pre-populated with the MVP tool set (pen, text).
    pub fn default_mvp_tools() -> Self {
        let mut registry = Self::new();
        registry.register(Box::new(PenTool));
        registry.register(Box::new(TextTool));
        registry
    }

    /// Registers `tool`, replacing any existing tool with the same id
    /// in place (list order is preserved).
    pub fn register(&mut self, tool: Box<dyn AnnotationTool>) {
        let tool_id = tool.tool_id();
        if let Some(slot) = self
            .tools
            .iter_mut()
            .find(|existing| existing.tool_id() == tool_id)
        {
            *slot = tool;
        } else {
            self.tools.push(tool);
        }
    }

    pub fn get(&self, tool_id: &str) -> Option<&dyn AnnotationTool> {
        self.tools
            .iter()
            .find(|tool| tool.tool_id() == tool_id)
            .map(|tool| &**tool)
    }

    /// All tools in registration order.
    pub fn list(&self) -> Vec<&dyn AnnotationTool> {
        self.tools.iter().map(|tool| &**tool).collect()
    }
}

/// Bounded undo/redo stacks of annotation document snapshots.
///
/// `push_snapshot` records the pre-edit state; `undo`/`redo` exchange
/// the current state with the opposite stack.
#[derive(Debug, Clone)]
pub struct AnnotationHistory {
    undo: Vec<AnnotationDoc>,
    redo: Vec<AnnotationDoc>,
    max_depth: usize,
}

impl Default for AnnotationHistory {
    fn default() -> Self {
        Self::new(100)
    }
}

impl AnnotationHistory {
    /// Creates a history with `max_depth` clamped to at least 1.
    pub fn new(max_depth: usize) -> Self {
        Self {
            undo: Vec::new(),
            redo: Vec::new(),
            max_depth: max_depth.clamp(1, usize::MAX),
        }
    }

    /// Records the current document as an undo snapshot, clearing redo.
    pub fn push_snapshot(&mut self, current: AnnotationDoc) {
        self.redo.clear();
        self.undo.push(current);
        Self::trim(&mut self.undo, self.max_depth);
    }

    /// Pops the previous snapshot, pushes `current` onto redo, and
    /// returns the snapshot (or `None` when undo is empty).
    pub fn undo(&mut self, current: AnnotationDoc) -> Option<AnnotationDoc> {
        let previous = self.undo.pop()?;
        self.redo.push(current);
        Self::trim(&mut self.redo, self.max_depth);
        Some(previous)
    }

    /// Pops the next snapshot, pushes `current` onto undo, and returns
    /// the snapshot (or `None` when redo is empty).
    pub fn redo(&mut self, current: AnnotationDoc) -> Option<AnnotationDoc> {
        let next = self.redo.pop()?;
        self.undo.push(current);
        Self::trim(&mut self.undo, self.max_depth);
        Some(next)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    fn trim(stack: &mut Vec<AnnotationDoc>, max_depth: usize) {
        if stack.len() > max_depth {
            let excess = stack.len() - max_depth;
            stack.drain(..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn stroke_style() -> AnnotationStyle {
        AnnotationStyle {
            color: [10, 20, 30, 255],
            stroke_width: 5.5,
            ..AnnotationStyle::default()
        }
    }

    fn doc_with_marker(marker: u64) -> AnnotationDoc {
        let mut doc = AnnotationDoc::new();
        doc.extensions
            .insert("marker".into(), serde_json::json!(marker));
        doc
    }

    #[derive(Default)]
    struct FakeTool {
        id: &'static str,
        name: &'static str,
    }

    impl AnnotationTool for FakeTool {
        fn tool_id(&self) -> &str {
            self.id
        }

        fn display_name(&self) -> &str {
            self.name
        }
    }

    #[test]
    fn registry_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ToolRegistry>();
    }

    #[test]
    fn pen_tool_ids_and_build_stroke() {
        let pen = PenTool;
        assert_eq!(<PenTool as AnnotationTool>::tool_id(&pen), "pen");
        assert_eq!(<PenTool as AnnotationTool>::display_name(&pen), "Pen");
        let item = pen
            .build_stroke(
                vec![[0.0, 0.0], [0.5, 0.5], [1.0, 1.0]],
                3,
                9,
                &stroke_style(),
            )
            .unwrap();
        assert_eq!(item.start, 3);
        assert_eq!(item.end, 9);
        match &item.kind {
            AnnotationKind::Stroke { points } => assert_eq!(points.len(), 3),
            other => panic!("expected Stroke, got {other:?}"),
        }
        assert_eq!(AnnotationStyle::from_item(&item), stroke_style());
    }

    #[test]
    fn pen_tool_rejects_empty_points() {
        let error = PenTool
            .build_stroke(vec![], 0, 5, &AnnotationStyle::default())
            .unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
    }

    #[test]
    fn text_tool_ids_and_build_text() {
        let text = TextTool;
        assert_eq!(<TextTool as AnnotationTool>::tool_id(&text), "text");
        assert_eq!(<TextTool as AnnotationTool>::display_name(&text), "Text");
        let item = text
            .build_text(
                [0.25, 0.75],
                "note".to_string(),
                Some(24.0),
                1,
                4,
                &stroke_style(),
            )
            .unwrap();
        assert_eq!(item.start, 1);
        assert_eq!(item.end, 4);
        match &item.kind {
            AnnotationKind::Text {
                position,
                text,
                font_size,
            } => {
                assert_eq!(position, &[0.25, 0.75]);
                assert_eq!(text, "note");
                assert_eq!(*font_size, Some(24.0));
            }
            other => panic!("expected Text, got {other:?}"),
        }
        assert_eq!(AnnotationStyle::from_item(&item), stroke_style());
    }

    #[test]
    fn text_tool_rejects_empty_and_bad_font_size() {
        let empty = TextTool
            .build_text([0.0, 0.0], "   ", None, 0, 1, &AnnotationStyle::default())
            .unwrap_err();
        assert!(matches!(empty, MediaError::Annotation(_)), "got {empty:?}");

        let negative = TextTool
            .build_text(
                [0.0, 0.0],
                "ok",
                Some(-1.0),
                0,
                1,
                &AnnotationStyle::default(),
            )
            .unwrap_err();
        assert!(
            matches!(negative, MediaError::Annotation(_)),
            "got {negative:?}"
        );

        let nan = TextTool
            .build_text(
                [0.0, 0.0],
                "ok",
                Some(f32::NAN),
                0,
                1,
                &AnnotationStyle::default(),
            )
            .unwrap_err();
        assert!(matches!(nan, MediaError::Annotation(_)), "got {nan:?}");
    }

    #[test]
    fn style_validate_rejects_bad_stroke_width() {
        assert!(AnnotationStyle::default().validate().is_ok());
        for width in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let style = AnnotationStyle {
                stroke_width: width,
                ..AnnotationStyle::default()
            };
            assert!(
                style.validate().is_err(),
                "stroke_width {width} must be rejected"
            );
        }
        // apply_to_item must refuse to write an invalid style.
        let mut item = AnnotationItem::new(
            AnnotationKind::Stroke {
                points: vec![[0.0, 0.0]],
            },
            0,
            0,
        )
        .unwrap();
        let invalid = AnnotationStyle {
            stroke_width: 0.0,
            ..AnnotationStyle::default()
        };
        assert!(invalid.apply_to_item(&mut item).is_err());
        assert!(item.extensions.is_empty());
    }

    #[test]
    fn style_extensions_round_trip_and_fallback() {
        let mut item = AnnotationItem::new(
            AnnotationKind::Stroke {
                points: vec![[0.0, 0.0]],
            },
            0,
            2,
        )
        .unwrap();
        let style = stroke_style();
        style.apply_to_item(&mut item).unwrap();
        // The style is stored as a JSON object under "style".
        assert_eq!(AnnotationStyle::from_item(&item), style);
        let stored = item.extensions.get("style").expect("style key present");
        assert_eq!(stored["stroke_width"], serde_json::json!(5.5));
        assert_eq!(stored["color"], serde_json::json!([10, 20, 30, 255]));

        // Missing key falls back to default.
        let bare = AnnotationItem::new(
            AnnotationKind::Stroke {
                points: vec![[0.0, 0.0]],
            },
            0,
            0,
        )
        .unwrap();
        assert_eq!(
            AnnotationStyle::from_item(&bare),
            AnnotationStyle::default()
        );

        // Malformed value (wrong type / wrong shape) falls back to default.
        for malformed in [
            serde_json::json!("not an object"),
            serde_json::json!({ "color": [1, 2, 3] }),
            serde_json::json!({ "color": [1, 2, 3, 4] }),
        ] {
            let mut broken = AnnotationItem {
                kind: AnnotationKind::Stroke {
                    points: vec![[0.0, 0.0]],
                },
                start: 0,
                end: 0,
                schema_version: 1,
                extensions: BTreeMap::new(),
            };
            broken
                .extensions
                .insert("style".to_string(), malformed.clone());
            assert_eq!(
                AnnotationStyle::from_item(&broken),
                AnnotationStyle::default(),
                "malformed {malformed} must fall back"
            );
        }

        // Semantically invalid (stroke_width <= 0) falls back to default.
        let mut invalid_width = AnnotationItem {
            kind: AnnotationKind::Stroke {
                points: vec![[0.0, 0.0]],
            },
            start: 0,
            end: 0,
            schema_version: 1,
            extensions: BTreeMap::new(),
        };
        invalid_width.extensions.insert(
            "style".to_string(),
            serde_json::json!({ "color": [1, 2, 3, 4], "stroke_width": -2.0 }),
        );
        assert_eq!(
            AnnotationStyle::from_item(&invalid_width),
            AnnotationStyle::default()
        );
    }

    #[test]
    fn single_frame_item_spans_one_frame() {
        let style = stroke_style();
        let item = single_frame_item(
            AnnotationKind::Stroke {
                points: vec![[0.1, 0.2]],
            },
            7,
            Some(&style),
        )
        .unwrap();
        assert_eq!(item.start, 7);
        assert_eq!(item.end, 7);
        assert_eq!(AnnotationStyle::from_item(&item), style);

        let bare = single_frame_item(
            AnnotationKind::Text {
                position: [0.5, 0.5],
                text: "x".into(),
                font_size: None,
            },
            0,
            None,
        )
        .unwrap();
        assert_eq!(bare.start, 0);
        assert_eq!(bare.end, 0);
        assert!(bare.extensions.is_empty());

        // Invalid kind is still rejected.
        assert!(single_frame_item(
            AnnotationKind::Stroke { points: vec![] },
            1,
            Some(&AnnotationStyle::default())
        )
        .is_err());
        // Invalid style propagates.
        assert!(single_frame_item(
            AnnotationKind::Stroke {
                points: vec![[0.0, 0.0]]
            },
            1,
            Some(&AnnotationStyle {
                stroke_width: -1.0,
                ..AnnotationStyle::default()
            })
        )
        .is_err());
    }

    #[test]
    fn registry_default_mvp_and_duplicate_overwrite() {
        let registry = ToolRegistry::default_mvp_tools();
        assert_eq!(registry.list().len(), 2);
        assert_eq!(registry.list()[0].tool_id(), "pen");
        assert_eq!(registry.list()[0].display_name(), "Pen");
        assert_eq!(registry.list()[1].tool_id(), "text");
        assert_eq!(registry.list()[1].display_name(), "Text");
        assert_eq!(registry.get("pen").unwrap().tool_id(), "pen");
        assert!(registry.get("eraser").is_none());

        // Duplicate registration replaces in place, order preserved.
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(FakeTool {
            id: "pen",
            name: "FirstPen",
        }));
        registry.register(Box::new(FakeTool {
            id: "text",
            name: "Text",
        }));
        registry.register(Box::new(FakeTool {
            id: "pen",
            name: "SecondPen",
        }));
        assert_eq!(registry.list().len(), 2);
        assert_eq!(registry.list()[0].display_name(), "SecondPen");
        assert_eq!(registry.list()[1].tool_id(), "text");
        assert_eq!(registry.get("pen").unwrap().display_name(), "SecondPen");
    }

    #[test]
    fn history_push_undo_redo_round_trip() {
        let mut history = AnnotationHistory::new(5);
        assert!(!history.can_undo());
        assert!(!history.can_redo());
        assert!(history.undo(doc_with_marker(0)).is_none());
        assert!(history.redo(doc_with_marker(0)).is_none());

        let d0 = doc_with_marker(0);
        let d1 = doc_with_marker(1);
        history.push_snapshot(d0.clone());
        history.push_snapshot(d1.clone());
        assert!(history.can_undo());

        // Undo pops the most recent snapshot; the passed current state moves to redo.
        assert_eq!(history.undo(doc_with_marker(2)), Some(d1.clone()));
        assert!(history.can_undo()); // d0 remains
        assert!(history.can_redo());

        // Redo pops from redo; the passed current state moves to undo.
        assert_eq!(history.redo(doc_with_marker(3)), Some(doc_with_marker(2)));
        assert!(!history.can_redo());
        assert!(history.can_undo());

        // Drain the remaining snapshots, then walk the redo stack back.
        assert_eq!(history.undo(doc_with_marker(4)), Some(doc_with_marker(3)));
        assert!(history.can_undo()); // d0 remains
        assert_eq!(history.undo(doc_with_marker(5)), Some(doc_with_marker(0)));
        assert!(!history.can_undo());
        assert!(history.can_redo());
        assert_eq!(history.redo(doc_with_marker(6)), Some(doc_with_marker(5)));
        assert!(history.can_redo()); // marker 4 still pending
        assert_eq!(history.redo(doc_with_marker(7)), Some(doc_with_marker(4)));
        assert!(!history.can_redo());
    }

    #[test]
    fn history_push_clears_redo() {
        let mut history = AnnotationHistory::new(5);
        history.push_snapshot(doc_with_marker(0));
        history.undo(doc_with_marker(1)).unwrap();
        assert!(history.can_redo());
        history.push_snapshot(doc_with_marker(2));
        assert!(history.can_undo());
        assert!(!history.can_redo(), "push_snapshot must clear redo");
    }

    #[test]
    fn history_respects_max_depth() {
        let mut history = AnnotationHistory::new(2);
        history.push_snapshot(doc_with_marker(0));
        history.push_snapshot(doc_with_marker(1));
        history.push_snapshot(doc_with_marker(2)); // evicts marker 0
        assert_eq!(history.undo(doc_with_marker(3)), Some(doc_with_marker(2)));
        assert_eq!(history.undo(doc_with_marker(9)), Some(doc_with_marker(1)));
        assert!(!history.can_undo());
        assert!(history.undo(doc_with_marker(9)).is_none());
        // Both undos pushed their current states onto redo.
        assert!(history.can_redo());
        assert_eq!(history.redo(doc_with_marker(0)), Some(doc_with_marker(9)));
        assert!(history.can_redo()); // marker 3 still pending
    }

    #[test]
    fn history_zero_depth_clamps_to_one() {
        let mut history = AnnotationHistory::new(0);
        history.push_snapshot(doc_with_marker(0));
        history.push_snapshot(doc_with_marker(1)); // keeps only marker 1
        assert_eq!(history.undo(doc_with_marker(2)), Some(doc_with_marker(1)));
        assert!(!history.can_undo());
    }

    #[test]
    fn history_default_depth_is_100() {
        let mut history = AnnotationHistory::default();
        for index in 0..120u64 {
            history.push_snapshot(doc_with_marker(index));
        }
        // Only the newest 100 snapshots survive.
        for _ in 0..100 {
            assert!(history.can_undo());
            history.undo(doc_with_marker(u64::MAX));
        }
        assert!(!history.can_undo());
    }
}
