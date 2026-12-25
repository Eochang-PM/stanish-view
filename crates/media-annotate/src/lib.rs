#![forbid(unsafe_code)]

//! `media-annotate` — Layer 1 annotation tooling and sidecar
//! persistence for Studio Media Viewer (Batch 3 Phases A and B).
//!
//! Pure item construction, tool registry, undo/redo history, and
//! `*.ann.json` sidecar I/O built on [`viewer_core`], plus software
//! rasterization, alpha compositing, flat PNG export, and the
//! annotation overlay pass; no `unsafe` code (forbidden crate-wide,
//! AGENTS.md invariant 6).

pub mod exporter;
pub mod raster;
pub mod sidecar;
pub mod tools;

pub use exporter::{AnnotationOverlayPass, FlatPngExporter};
pub use raster::{composite_over, render_annotation_layer, render_stroke_layer, render_text_layer};
pub use sidecar::{load_sidecar, load_sidecar_if_exists, save_sidecar, sidecar_path_for};
pub use tools::{
    single_frame_item, AnnotationHistory, AnnotationStyle, OutlineColor, PenTool, TextTool,
    ToolRegistry,
};
