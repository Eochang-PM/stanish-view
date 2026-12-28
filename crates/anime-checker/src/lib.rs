#![forbid(unsafe_code)]

//! `anime-checker` — Layer 2 core engine for StAnish View Anime Checker & X-Sheet Overlay.
//!
//! Provides studio presets (`.stanish-preset.toml`), union cel-set & `zLO` data models,
//! LO/Genga & TP folder parsers, block + free-column timesheet geometry, sparse X-Sheet
//! timeline editing with 24fps integer playback clock, and `SessionId`-guarded async LRU
//! image/PSD decoding.
//!
//! Dependency direction: Layer 2 crate depending only on `viewer-core`, `media-image`,
//! and `media-psd` (plus existing workspace serialization/parallelism crates).

pub mod error;
pub mod loader;
pub mod model;
pub mod parser;
pub mod preset;
pub mod project;
pub mod sheet;
pub mod timeline;
pub mod xdts;

pub use error::{CheckerError, Result};
pub use loader::{decode_checker_image, AsyncCheckerLoader, CheckerImageCache, CheckerLoadEvent};
pub use model::{
    AnchorMode, BlendMode, CelLayerEntry, CelNumber, CelSet, CelTrackData, LayerTransform,
    LayerZOrder, MissingBaseFallback, TrackId, ZLayerId, ZQuickPlacement, ZloId, ZloItem,
    ZloPlacement,
};
pub use parser::{parse_cut_folder, ParsedCut, TimesheetPage, WorkStage};
pub use preset::{
    CameraFramePreset, CheckerPreset, NamingRules, PresetExportKind, PresetImportConflict,
    PresetMeta, PresetMode, PresetStore, SheetBlockRect, SheetLayoutPreset, PRESET_FILE_EXTENSION,
    PRESET_SCHEMA_VERSION,
};
pub use project::{
    is_safe_relative_path, normalize_relative_path, resolve_relative_path, CheckerProjectFile,
    SavedSheetColumn, SavedTrackState, SavedZLayerKey, SavedZloState, PROJECT_FILE_EXTENSION,
    PROJECT_SCHEMA_VERSION,
};
pub use sheet::{ColumnId, SheetColumn, SheetHit, TimesheetLayout};
pub use timeline::{CellMark, PlaybackClock, TimelineTrack, XSheetTimeline};
pub use xdts::{
    build_xdts_document, parse_xdts_cell_value, parse_xdts_file, parse_xdts_str,
    suggest_xdts_track_mapping, ParsedXdts, ParsedXdtsTable, ParsedXdtsTrack, XdtsDocument,
    XDTS_FILE_EXTENSION, XDTS_HEADER_LINE, XDTS_SYMBOL_NULL_CELL, XDTS_VERSION,
};
