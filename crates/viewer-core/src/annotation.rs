//! Annotation sidecar model: normalized pen/text items scoped to a
//! frame range, persisted as `*.ann.json` with schema-versioned
//! extensions (docs/03, docs/08 extensibility point 5).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::default_schema_version;
use crate::error::{MediaError, Result};

/// One annotation payload. All coordinates are normalized to
/// `0.0..=1.0` relative to the displayed frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AnnotationKind {
    Stroke {
        points: Vec<[f32; 2]>,
    },
    Text {
        position: [f32; 2],
        text: String,
        font_size: Option<f32>,
    },
}

impl AnnotationKind {
    /// Validates finite, in-range coordinates, non-empty stroke/text
    /// payloads, and a positive font size when present.
    pub fn validate(&self) -> Result<()> {
        match self {
            AnnotationKind::Stroke { points } => {
                if points.is_empty() {
                    return Err(MediaError::Annotation(
                        "Stroke annotation requires at least one point".into(),
                    ));
                }
                for (index, point) in points.iter().enumerate() {
                    validate_normalized_point(point)
                        .map_err(|error| wrap_coordinate_error(index, error))?;
                }
            }
            AnnotationKind::Text {
                position,
                text,
                font_size,
            } => {
                validate_normalized_point(position)?;
                if text.trim().is_empty() {
                    return Err(MediaError::Annotation(
                        "Text annotation requires non-empty text".into(),
                    ));
                }
                if let Some(size) = font_size {
                    if !size.is_finite() || *size <= 0.0 {
                        return Err(MediaError::Annotation(format!(
                            "Text annotation font_size must be finite and > 0 (got {size})"
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}

fn wrap_coordinate_error(index: usize, error: MediaError) -> MediaError {
    match error {
        MediaError::Annotation(message) => {
            MediaError::Annotation(format!("Stroke point {index}: {message}"))
        }
        other => other,
    }
}

fn validate_normalized_point(point: &[f32; 2]) -> Result<()> {
    for (axis, coordinate) in point.iter().enumerate() {
        if !coordinate.is_finite() {
            return Err(MediaError::Annotation(format!(
                "normalized coordinate {axis} is not finite: {coordinate}"
            )));
        }
        if !(0.0..=1.0).contains(coordinate) {
            return Err(MediaError::Annotation(format!(
                "normalized coordinate {axis} is outside 0.0..=1.0: {coordinate}"
            )));
        }
    }
    Ok(())
}

/// One annotation item with an inclusive frame range. `schema_version`
/// defaults to 1 and `extensions` carries forward-compatible metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnnotationItem {
    pub kind: AnnotationKind,
    pub start: u64,
    pub end: u64,
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub extensions: BTreeMap<String, serde_json::Value>,
}

impl Default for AnnotationItem {
    fn default() -> Self {
        Self {
            kind: AnnotationKind::Stroke {
                points: vec![[0.0, 0.0]],
            },
            start: 0,
            end: 0,
            schema_version: 1,
            extensions: BTreeMap::new(),
        }
    }
}

impl AnnotationItem {
    /// Creates a validated item (schema_version = 1).
    pub fn new(kind: AnnotationKind, start: u64, end: u64) -> Result<Self> {
        kind.validate()?;
        if start > end {
            return Err(MediaError::Annotation(format!(
                "annotation frame range is empty: start {start} > end {end}"
            )));
        }
        Ok(Self {
            kind,
            start,
            end,
            schema_version: 1,
            extensions: BTreeMap::new(),
        })
    }

    /// Re-validates a deserialized item.
    pub fn validate(&self) -> Result<()> {
        self.kind.validate()?;
        if self.start > self.end {
            return Err(MediaError::Annotation(format!(
                "annotation frame range is empty: start {} > end {}",
                self.start, self.end
            )));
        }
        if self.schema_version == 0 {
            return Err(MediaError::Annotation(
                "AnnotationItem: schema_version must be >= 1".into(),
            ));
        }
        Ok(())
    }
}

/// Annotation document persisted next to a media file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AnnotationDoc {
    pub items: Vec<AnnotationItem>,
    pub schema_version: u32,
    pub extensions: BTreeMap<String, serde_json::Value>,
}

impl Default for AnnotationDoc {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            schema_version: 1,
            extensions: BTreeMap::new(),
        }
    }
}

impl AnnotationDoc {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates and appends an item.
    pub fn add_item(&mut self, item: AnnotationItem) -> Result<()> {
        item.validate()?;
        self.items.push(item);
        Ok(())
    }

    /// Items whose inclusive frame range contains `frame`.
    pub fn items_for_frame(&self, frame: u64) -> Vec<&AnnotationItem> {
        self.items
            .iter()
            .filter(|item| item.start <= frame && frame <= item.end)
            .collect()
    }

    /// Validates every item (e.g. after deserialization).
    pub fn validate(&self) -> Result<()> {
        for item in &self.items {
            item.validate()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_doc() -> AnnotationDoc {
        let mut doc = AnnotationDoc::new();
        doc.add_item(
            AnnotationItem::new(
                AnnotationKind::Stroke {
                    points: vec![[0.0, 0.0], [0.25, 0.5], [1.0, 1.0]],
                },
                0,
                100,
            )
            .unwrap(),
        )
        .unwrap();
        doc.add_item(
            AnnotationItem::new(
                AnnotationKind::Text {
                    position: [0.5, 0.5],
                    text: "memo".into(),
                    font_size: Some(24.0),
                },
                10,
                20,
            )
            .unwrap(),
        )
        .unwrap();
        doc
    }

    #[test]
    fn annotation_doc_json_round_trip() {
        let mut doc = sample_doc();
        doc.extensions
            .insert("author".into(), serde_json::json!("worker"));
        let json = serde_json::to_string(&doc).unwrap();
        let back: AnnotationDoc = serde_json::from_str(&json).unwrap();
        assert_eq!(back, doc);
        back.validate().unwrap();
    }

    #[test]
    fn annotation_partial_json_uses_defaults() {
        let doc: AnnotationDoc = serde_json::from_str(r#"{"items": []}"#).unwrap();
        assert_eq!(doc.schema_version, 1);
        assert!(doc.extensions.is_empty());

        let item: AnnotationItem = serde_json::from_str(
            r#"{"kind": {"Stroke": {"points": [[0.0, 0.0]]}}, "start": 0, "end": 5}"#,
        )
        .unwrap();
        assert_eq!(item.schema_version, 1);
        assert!(item.extensions.is_empty());
    }

    #[test]
    fn items_for_frame_is_inclusive() {
        let doc = sample_doc();
        assert_eq!(doc.items_for_frame(9).len(), 1); // stroke only
        assert_eq!(doc.items_for_frame(10).len(), 2); // boundary inclusive
        assert_eq!(doc.items_for_frame(15).len(), 2);
        assert_eq!(doc.items_for_frame(20).len(), 2); // boundary inclusive
        assert_eq!(doc.items_for_frame(21).len(), 1); // text ended
        assert_eq!(doc.items_for_frame(100).len(), 1);
        assert_eq!(doc.items_for_frame(101).len(), 0);
    }

    #[test]
    fn annotation_validation_rejects_bad_input() {
        assert!(AnnotationItem::new(AnnotationKind::Stroke { points: vec![] }, 0, 1,).is_err());
        assert!(AnnotationItem::new(
            AnnotationKind::Stroke {
                points: vec![[1.5, 0.0]]
            },
            0,
            1,
        )
        .is_err());
        assert!(AnnotationItem::new(
            AnnotationKind::Stroke {
                points: vec![[f32::NAN, 0.0]]
            },
            0,
            1,
        )
        .is_err());
        assert!(AnnotationItem::new(
            AnnotationKind::Text {
                position: [0.0, 0.0],
                text: "  ".into(),
                font_size: None,
            },
            0,
            1,
        )
        .is_err());
        assert!(AnnotationItem::new(
            AnnotationKind::Text {
                position: [0.0, 0.0],
                text: "ok".into(),
                font_size: Some(-1.0),
            },
            0,
            1,
        )
        .is_err());
        assert!(AnnotationItem::new(
            AnnotationKind::Stroke {
                points: vec![[0.0, 0.0]]
            },
            10,
            9,
        )
        .is_err());
    }
}
