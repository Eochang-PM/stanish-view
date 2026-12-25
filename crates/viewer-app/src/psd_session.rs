//! Headless PSD session state and media-folder scanning
//! (Batch 5 Phase A).
//!
//! Pure, UI-independent logic for the viewer-app layer panel:
//! [`PsdSessionState`] tracks the loaded [`PsdDocument`], collapse
//! state, and a revision counter, and derives top-to-bottom
//! [`LayerRowInfo`] rows for the panel. [`scan_media_folder`] is the
//! blocking directory scan; app code must run it on a background
//! thread (AGENTS.md invariant 1) — nothing in this module performs
//! I/O on the UI path.
//!
//! # Layer hierarchy convention
//!
//! `PsdDocument::layers` is stored bottom-to-top (Photoshop file
//! order). Adobe's group layout in that storage order is
//! `[divider, contents..., folder]`, which reversed into UI
//! top-to-bottom order becomes `[folder, contents..., divider]`.
//! [`PsdSessionState::visible_layer_rows`] therefore iterates the
//! layers in reverse and treats each [`PsdLayerSection::FolderDivider`]
//! as closing the innermost open folder; rows outside any folder get
//! depth 0. Malformed input degrades gracefully: a folder without a
//! closing divider stays open until the end of the list, and orphan
//! dividers are ignored — no panics.
//!
//! Only [`PsdSessionState::collapsed_folders`] (keyed by original PSD
//! layer index) hides descendants; the `visible` flag of each layer is
//! carried on its row (UI greyed-out state) instead of filtering rows
//! out.

use std::collections::HashSet;
use std::path::Path;

use media_image::{DecodedImage, FolderIndex};
use media_psd::{PsdBlendMode, PsdDocument, PsdLayerSection};
use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;

/// Media file extensions recognized when scanning a folder for
/// navigation (compared ASCII-case-insensitively).
pub const MEDIA_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "webp", "gif", "bmp", "tga", "tif", "tiff", "psd", "clip", "mp4", "mov",
    "m4v", "mkv", "webm", "avi",
];

/// True when `path` carries a `psd` extension (ASCII case-insensitive).
pub fn is_psd_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("psd"))
}

/// True when `path` carries a `clip` (CLIP STUDIO PAINT) extension (ASCII case-insensitive).
pub fn is_clip_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("clip"))
}

/// True when `path` is a layered raster document supported by the Stage 1 + Stage 2
/// preview/layer pipeline (`.psd` or `.clip`).
pub fn is_layered_image_path(path: &Path) -> bool {
    is_psd_path(path) || is_clip_path(path)
}

/// Scans the folder containing `current_path` (non-recursive) for
/// same-kind [`MEDIA_EXTENSIONS`] files (videos only when `current_path`
/// is a video, images/PSD only when `current_path` is an image) and
/// returns the natural-sorted [`FolderIndex`] with `current_path`
/// selected when present.
///
/// This performs blocking directory I/O: callers on the UI thread must
/// run it on a background thread. A missing or empty parent directory
/// yields a meaningful error rather than a panic; I/O failures
/// propagate as [`MediaError::Io`].
pub fn scan_media_folder(current_path: &Path) -> Result<FolderIndex> {
    let parent = current_path.parent().ok_or_else(|| {
        MediaError::Decoder(format!(
            "scan_media_folder: '{}' has no parent directory",
            current_path.display()
        ))
    })?;
    if parent.as_os_str().is_empty() {
        return Err(MediaError::Decoder(format!(
            "scan_media_folder: '{}' has an empty parent directory",
            current_path.display()
        )));
    }
    let target_is_video = crate::video_session::is_video_path(current_path);
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(parent)? {
        let entry = entry?;
        // Filter by extension on the bare file name BEFORE calling
        // `entry.path()` or `entry.file_type()` so non-media files avoid
        // `PathBuf` allocations and metadata checks in large NAS folders.
        let file_name = entry.file_name();
        let name_path = Path::new(&file_name);
        let is_media = name_path.extension().is_some_and(|extension| {
            MEDIA_EXTENSIONS
                .iter()
                .any(|media| extension.eq_ignore_ascii_case(media))
        });
        if !is_media || crate::video_session::is_video_path(name_path) != target_is_video {
            continue;
        }
        // Only regular files count; symlinks, directories, and other
        // entry types are skipped. On Windows `DirEntry::file_type()` reads
        // attributes straight from `WIN32_FIND_DATAW` (zero per-file SMB RPC).
        if !entry.file_type()?.is_file() {
            continue;
        }
        paths.push(entry.path());
    }
    let mut index = FolderIndex::new(paths);
    index.select(current_path);
    Ok(index)
}

/// One top-to-bottom row of the layer panel, derived from
/// [`PsdSessionState::visible_layer_rows`].
#[derive(Debug, Clone, PartialEq)]
pub struct LayerRowInfo {
    /// Original index of the layer inside `PsdDocument::layers`.
    pub layer_index: usize,
    pub name: String,
    /// Indentation depth; 0 for root-level rows.
    pub depth: usize,
    pub is_folder: bool,
    /// The layer's own visibility flag (Phase B renders hidden layers
    /// greyed out rather than removing them).
    pub visible: bool,
    pub opacity: u8,
    pub blend_mode: PsdBlendMode,
    /// True when this row's folder is collapsed (chevron state).
    pub collapsed: bool,
    /// True when the layer carries raw Photoshop effects the simple
    /// compositor cannot fully reproduce (drives the fx badge and the
    /// unrendered-effects warning).
    pub has_effects: bool,
}

/// Headless PSD session state: loaded document, loading phase, a
/// revision counter for UI invalidation, and collapsed-folder bookkeeping.
#[derive(Debug, Default)]
pub struct PsdSessionState {
    pub document: Option<PsdDocument>,
    pub stage2_loading: bool,
    pub revision: u64,
    pub collapsed_folders: HashSet<usize>,
    /// Selected layer (original PSD storage index); defaults to the
    /// top-most visible content layer on load.
    pub selected_layer: Option<usize>,
    /// Original flattened Stage-1 composite captured when the preview loads,
    /// so [`PsdSessionState::reset_to_original`] can restore it
    /// without any file I/O or recompositing.
    pub original_composite: Option<DecodedImage>,
    /// Per-layer `(visible, opacity)` captured when the stage-2 document
    /// is applied; the source of truth for reset.
    pub initial_layer_states: Vec<(bool, u8)>,
    /// True once the user has edited visibility or opacity since load.
    pub edited: bool,
    /// Highest recomposited revision the UI has accepted; monotonic
    /// guard so stale worker results never overwrite fresher frames.
    pub displayed_revision: u64,
}

impl PsdSessionState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Marks the start of a PSD load: drops the previous document,
    /// enters the loading phase, and clears collapse state.
    pub fn begin_psd_load(&mut self) {
        self.document = None;
        self.stage2_loading = true;
        self.revision = self.revision.wrapping_add(1);
        self.collapsed_folders.clear();
        self.selected_layer = None;
        self.original_composite = None;
        self.initial_layer_states.clear();
        self.edited = false;
        // Reject composites from the previous load before accepting the new
        // session's first edit. This watermark never moves backwards within
        // a load/reset sequence.
        self.displayed_revision = self.revision;
    }

    /// Resets to the clean non-PSD default state, including
    /// `revision` (back to 0) — a full reset, not a monotonic bump.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Applies the fully decoded stage-2 document.
    pub fn apply_stage2_document(&mut self, document: PsdDocument) {
        self.initial_layer_states = document
            .layers
            .iter()
            .map(|layer| (layer.visible, layer.opacity))
            .collect();
        // Default selection: top-most *visible content* layer (storage
        // order is bottom-to-top, so the last visible content layer in
        // storage order wins). Folders and dividers are not selectable
        // as the default; a document without one selects nothing.
        self.selected_layer = document
            .layers
            .iter()
            .enumerate()
            .rev()
            .find(|(_, layer)| layer.visible && matches!(layer.section, PsdLayerSection::Content))
            .map(|(index, _)| index);
        self.document = Some(document);
        self.stage2_loading = false;
        self.edited = false;
        self.revision = self.revision.wrapping_add(1);
    }

    /// Flips the visibility of a non-divider layer. Returns whether
    /// the state changed (and bumped `revision`).
    pub fn toggle_layer_visibility(&mut self, layer_index: usize) -> bool {
        let Some(layer) = self
            .document
            .as_mut()
            .and_then(|document| document.layers.get_mut(layer_index))
        else {
            return false;
        };
        if layer.section == PsdLayerSection::FolderDivider {
            return false;
        }
        layer.visible = !layer.visible;
        self.revision = self.revision.wrapping_add(1);
        self.edited = true;
        true
    }

    /// Sets a layer's opacity when it exists and the value actually
    /// changes. Returns whether the state changed.
    pub fn set_layer_opacity(&mut self, layer_index: usize, opacity: u8) -> bool {
        let Some(layer) = self
            .document
            .as_mut()
            .and_then(|document| document.layers.get_mut(layer_index))
        else {
            return false;
        };
        if layer.opacity == opacity {
            return false;
        }
        layer.opacity = opacity;
        self.revision = self.revision.wrapping_add(1);
        self.edited = true;
        true
    }

    /// Pure top-to-bottom rows for the layer panel (see the module
    /// docs for the hierarchy convention). Only collapsed-folder
    /// descendants are filtered out; every other row is returned with
    /// its current visibility, opacity, and blend mode.
    pub fn visible_layer_rows(&self) -> Vec<LayerRowInfo> {
        let Some(document) = &self.document else {
            return Vec::new();
        };
        let mut rows = Vec::new();
        // One entry per open folder: whether that folder is hidden
        // (collapsed or nested inside a hidden folder).
        let mut open_folders: Vec<bool> = Vec::new();
        let mut hidden_ancestors = 0usize;
        for (layer_index, layer) in document.layers.iter().enumerate().rev() {
            match layer.section {
                PsdLayerSection::FolderDivider => {
                    // Closes the innermost open folder.
                    if open_folders.pop() == Some(true) {
                        hidden_ancestors -= 1;
                    }
                }
                PsdLayerSection::OpenFolder | PsdLayerSection::ClosedFolder => {
                    let collapsed = self.collapsed_folders.contains(&layer_index);
                    // A collapsed folder still shows its own row; only
                    // its descendants are hidden.
                    let hidden_by_ancestor = hidden_ancestors > 0;
                    if !hidden_by_ancestor {
                        rows.push(LayerRowInfo {
                            layer_index,
                            name: layer.name.clone(),
                            depth: open_folders.len(),
                            is_folder: true,
                            visible: layer.visible,
                            opacity: layer.opacity,
                            blend_mode: layer.blend_mode,
                            collapsed,
                            has_effects: layer.raw_effects.is_some(),
                        });
                    }
                    let hidden = hidden_by_ancestor || collapsed;
                    open_folders.push(hidden);
                    if hidden {
                        hidden_ancestors += 1;
                    }
                }
                PsdLayerSection::Content => {
                    if hidden_ancestors == 0 {
                        rows.push(LayerRowInfo {
                            layer_index,
                            name: layer.name.clone(),
                            depth: open_folders.len(),
                            is_folder: false,
                            visible: layer.visible,
                            opacity: layer.opacity,
                            blend_mode: layer.blend_mode,
                            collapsed: false,
                            has_effects: layer.raw_effects.is_some(),
                        });
                    }
                }
            }
        }
        rows
    }

    /// True when any layer carries raw Photoshop effects that the
    /// simple compositor cannot fully reproduce (UI shows the amber
    /// notice and fx badges).
    pub fn has_unrendered_effects(&self) -> bool {
        self.document.as_ref().is_some_and(|document| {
            document
                .layers
                .iter()
                .any(|layer| layer.raw_effects.is_some())
        })
    }

    /// Restores the original composite and the initial per-layer
    /// visibility/opacity, clears `edited`, and bumps `revision` so the UI
    /// refreshes. The displayed revision advances to the reset barrier so
    /// stale in-flight composites cannot overwrite the restored image. Returns
    /// the restored
    /// composite buffer (from [`Self::original_composite`]) when
    /// available; callers apply it to the display immediately — no
    /// worker round-trip, no file I/O.
    pub fn reset_to_original(&mut self) -> Option<PixelBuffer> {
        let document = self.document.as_mut()?;
        for (layer, (visible, opacity)) in document
            .layers
            .iter_mut()
            .zip(self.initial_layer_states.iter())
        {
            layer.visible = *visible;
            layer.opacity = *opacity;
        }
        let buffer = self
            .original_composite
            .as_ref()
            .map(|image| (*image.buffer).clone());
        if let Some(buffer) = buffer.clone() {
            document.composite_preview = Some(buffer);
        }
        self.edited = false;
        self.revision = self.revision.wrapping_add(1);
        self.displayed_revision = self.revision;
        buffer
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use media_psd::{PsdHeader, PsdLayer};
    use std::path::Path;

    fn layer(name: &str, section: PsdLayerSection) -> PsdLayer {
        PsdLayer {
            name: name.to_owned(),
            top: 0,
            left: 0,
            bottom: 1,
            right: 1,
            opacity: 255,
            clipping: false,
            blend_mode: PsdBlendMode::Normal,
            visible: true,
            section,
            pixels: None,
            mask: None,
            raw_effects: None,
        }
    }

    fn doc(layers: Vec<PsdLayer>) -> PsdDocument {
        PsdDocument {
            header: PsdHeader {
                width: 1,
                height: 1,
                channels: 3,
                depth: 8,
                color_mode: 3,
            },
            layers,
            composite_preview: None,
            icc_profile: None,
        }
    }

    /// `(name, depth, is_folder)` for every row, top to bottom.
    fn summary(state: &PsdSessionState) -> Vec<(String, usize, bool)> {
        state
            .visible_layer_rows()
            .iter()
            .map(|row| (row.name.clone(), row.depth, row.is_folder))
            .collect()
    }

    /// Typed expected-row list for [`summary`] comparisons.
    fn expected(rows: &[(&str, usize, bool)]) -> Vec<(String, usize, bool)> {
        rows.iter()
            .map(|(name, depth, is_folder)| ((*name).to_owned(), *depth, *is_folder))
            .collect()
    }

    #[test]
    fn is_psd_path_matches_case_insensitive_extension() {
        assert!(is_psd_path(Path::new("photo.psd")));
        assert!(is_psd_path(Path::new("photo.PSD")));
        assert!(is_psd_path(Path::new("photo.PsD")));
        assert!(is_psd_path(Path::new(r"C:\pics\holiday.psd")));
        assert!(!is_psd_path(Path::new("photo.png")));
        assert!(!is_psd_path(Path::new("psd")));
        assert!(!is_psd_path(Path::new("photo.psd.txt")));
        assert!(!is_psd_path(Path::new("")));
    }

    #[test]
    fn scan_media_folder_natural_sorts_and_selects_current() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "img10.png",
            "img2.JPG",
            "notes.txt",
            "photo.psd",
            "clip.TGA",
        ] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        // A directory whose name ends in .psd must not be listed.
        std::fs::create_dir(dir.path().join("fake.psd")).unwrap();

        let index = scan_media_folder(&dir.path().join("img10.png")).unwrap();
        let names: Vec<String> = index
            .paths()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["clip.TGA", "img2.JPG", "img10.png", "photo.psd"]);
        assert_eq!(index.current_index(), Some(2));
        assert_eq!(
            index.current_path(),
            Some(dir.path().join("img10.png").as_path())
        );
    }

    #[test]
    fn scan_media_folder_includes_videos_and_excludes_non_media() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["clip.mp4", "movie.MOV", "notes.txt", "archive.zip"] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let index = scan_media_folder(&dir.path().join("clip.mp4")).unwrap();
        let names: Vec<String> = index
            .paths()
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        // .mp4/.mov are picked up (case-insensitively); .txt/.zip are not.
        assert_eq!(names, ["clip.mp4", "movie.MOV"]);
        assert_eq!(index.current_index(), Some(0));
        assert_eq!(
            index.current_path(),
            Some(dir.path().join("clip.mp4").as_path())
        );
    }

    #[test]
    fn scan_media_folder_separates_images_and_videos() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.png", "b.psd", "c.mp4", "d.MOV", "notes.txt"] {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }

        let img_index = scan_media_folder(&dir.path().join("a.png")).unwrap();
        let img_names: Vec<String> = img_index
            .paths()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(img_names, ["a.png", "b.psd"]);

        let vid_index = scan_media_folder(&dir.path().join("c.mp4")).unwrap();
        let vid_names: Vec<String> = vid_index
            .paths()
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(vid_names, ["c.mp4", "d.MOV"]);
    }

    #[test]
    fn scan_media_folder_rejects_missing_or_empty_parent() {
        // No parent directory at all.
        let missing = scan_media_folder(Path::new("")).unwrap_err();
        assert!(matches!(missing, MediaError::Decoder(_)), "got {missing:?}");
        // Bare file name: the parent is the empty path.
        let empty = scan_media_folder(Path::new("img.png")).unwrap_err();
        assert!(matches!(empty, MediaError::Decoder(_)), "got {empty:?}");
    }

    #[test]
    fn scan_media_folder_propagates_io_errors() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.png");
        std::fs::write(&file, b"x").unwrap();
        // The "parent" is a regular file, so the directory scan fails.
        let error = scan_media_folder(&file.join("b.png")).unwrap_err();
        assert!(matches!(error, MediaError::Io(_)), "got {error:?}");
    }

    #[test]
    fn visible_layer_rows_is_empty_without_or_beside_layers() {
        let mut state = PsdSessionState::new();
        assert!(state.visible_layer_rows().is_empty());
        state.apply_stage2_document(doc(Vec::new()));
        assert!(state.visible_layer_rows().is_empty());
    }

    #[test]
    fn rows_reverse_storage_order_and_skip_dividers() {
        let mut state = PsdSessionState::new();
        state.apply_stage2_document(doc(vec![
            layer("bottom", PsdLayerSection::Content),
            layer("top", PsdLayerSection::Content),
        ]));
        let rows = state.visible_layer_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "top");
        assert_eq!(rows[0].layer_index, 1);
        assert_eq!(rows[1].name, "bottom");
        assert_eq!(rows[1].layer_index, 0);
        assert!(rows.iter().all(|row| row.depth == 0 && !row.is_folder));

        // An orphan divider with no open folder is ignored.
        let mut orphan = PsdSessionState::new();
        orphan.apply_stage2_document(doc(vec![
            layer("div", PsdLayerSection::FolderDivider),
            layer("c", PsdLayerSection::Content),
        ]));
        let rows = orphan.visible_layer_rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "c");
        assert_eq!(rows[0].depth, 0);
    }

    #[test]
    fn folder_group_rows_follow_divider_convention() {
        // Storage bottom-to-top: divider, X, Y, folder A.
        // UI top-to-bottom: folder A, Y, X (the divider closes A).
        let mut state = PsdSessionState::new();
        state.apply_stage2_document(doc(vec![
            layer("divA", PsdLayerSection::FolderDivider),
            layer("X", PsdLayerSection::Content),
            layer("Y", PsdLayerSection::Content),
            layer("A", PsdLayerSection::OpenFolder),
        ]));
        assert_eq!(
            summary(&state),
            expected(&[("A", 0, true), ("Y", 1, false), ("X", 1, false)])
        );
        assert_eq!(state.visible_layer_rows()[0].layer_index, 3);

        // A folder without a closing divider stays open to the end.
        let mut open = PsdSessionState::new();
        open.apply_stage2_document(doc(vec![
            layer("child", PsdLayerSection::Content),
            layer("F", PsdLayerSection::ClosedFolder),
        ]));
        let rows = open.visible_layer_rows();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, "F");
        assert_eq!(rows[0].depth, 0);
        assert_eq!(rows[1].name, "child");
        assert_eq!(rows[1].depth, 1);
    }

    #[test]
    fn sibling_and_nested_folders_resolve_with_dividers() {
        // Storage bottom-to-top:
        // 0 divider(closes B), 1 Z, 2 folder B,
        // 3 divider(closes A), 4 X, 5 Y, 6 folder A.
        let mut state = PsdSessionState::new();
        state.apply_stage2_document(doc(vec![
            layer("divB", PsdLayerSection::FolderDivider),
            layer("Z", PsdLayerSection::Content),
            layer("B", PsdLayerSection::OpenFolder),
            layer("divA", PsdLayerSection::FolderDivider),
            layer("X", PsdLayerSection::Content),
            layer("Y", PsdLayerSection::Content),
            layer("A", PsdLayerSection::OpenFolder),
        ]));
        assert_eq!(
            summary(&state),
            expected(&[
                ("A", 0, true),
                ("Y", 1, false),
                ("X", 1, false),
                ("B", 0, true),
                ("Z", 1, false),
            ])
        );

        // Nested storage follows `media-psd` parser order: the outer
        // divider opens a recursive sequence containing C2 and the inner
        // divider/group. Reversed for the UI this is Out, In, C1, C2.
        // Indices: 0 divOut, 1 C2, 2 divIn, 3 C1, 4 folder In, 5 folder Out.
        let mut nested = PsdSessionState::new();
        nested.apply_stage2_document(doc(vec![
            layer("divOut", PsdLayerSection::FolderDivider),
            layer("C2", PsdLayerSection::Content),
            layer("divIn", PsdLayerSection::FolderDivider),
            layer("C1", PsdLayerSection::Content),
            layer("In", PsdLayerSection::OpenFolder),
            layer("Out", PsdLayerSection::OpenFolder),
        ]));
        assert_eq!(
            summary(&nested),
            expected(&[
                ("Out", 0, true),
                ("In", 1, true),
                ("C1", 2, false),
                ("C2", 1, false),
            ])
        );
    }

    #[test]
    fn collapsed_folders_hide_descendants_only() {
        fn build() -> PsdSessionState {
            let mut state = PsdSessionState::new();
            state.apply_stage2_document(doc(vec![
                layer("divB", PsdLayerSection::FolderDivider),
                layer("Z", PsdLayerSection::Content),
                layer("B", PsdLayerSection::OpenFolder),
                layer("divA", PsdLayerSection::FolderDivider),
                layer("X", PsdLayerSection::Content),
                layer("Y", PsdLayerSection::Content),
                layer("A", PsdLayerSection::OpenFolder),
            ]));
            state
        }

        // Collapsing B hides Z but keeps A's subtree.
        let mut state = build();
        state.collapsed_folders.insert(2);
        assert_eq!(
            summary(&state),
            expected(&[
                ("A", 0, true),
                ("Y", 1, false),
                ("X", 1, false),
                ("B", 0, true)
            ])
        );
        assert!(state.visible_layer_rows()[3].collapsed);

        // Collapsing A keeps A's own row (collapsed) but hides its
        // descendants Y and X; B's subtree is untouched.
        let mut state = build();
        state.collapsed_folders.insert(6);
        assert_eq!(
            summary(&state),
            expected(&[("A", 0, true), ("B", 0, true), ("Z", 1, false)])
        );

        // Nested collapse hides only the inner folder's descendants.
        let mut nested = PsdSessionState::new();
        nested.apply_stage2_document(doc(vec![
            layer("divOut", PsdLayerSection::FolderDivider),
            layer("C2", PsdLayerSection::Content),
            layer("divIn", PsdLayerSection::FolderDivider),
            layer("C1", PsdLayerSection::Content),
            layer("In", PsdLayerSection::OpenFolder),
            layer("Out", PsdLayerSection::OpenFolder),
        ]));
        nested.collapsed_folders.insert(4);
        assert_eq!(
            summary(&nested),
            expected(&[("Out", 0, true), ("In", 1, true), ("C2", 1, false)])
        );
    }

    #[test]
    fn rows_carry_visibility_opacity_and_blend_mode() {
        let mut state = PsdSessionState::new();
        let mut hidden = layer("h", PsdLayerSection::Content);
        hidden.visible = false;
        hidden.opacity = 128;
        hidden.blend_mode = PsdBlendMode::Multiply;
        state.apply_stage2_document(doc(vec![hidden]));
        let rows = state.visible_layer_rows();
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].visible);
        assert_eq!(rows[0].opacity, 128);
        assert_eq!(rows[0].blend_mode, PsdBlendMode::Multiply);
        assert!(!rows[0].is_folder);
        assert_eq!(rows[0].layer_index, 0);
    }

    #[test]
    fn begin_psd_load_and_stage2_transition_update_revision() {
        let mut state = PsdSessionState::new();
        state.collapsed_folders.insert(5);
        let revision = state.revision;
        state.begin_psd_load();
        assert!(state.document.is_none());
        assert!(state.stage2_loading);
        assert_eq!(state.revision, revision + 1);
        assert!(state.collapsed_folders.is_empty());
        state.apply_stage2_document(doc(vec![layer("a", PsdLayerSection::Content)]));
        assert!(state.document.is_some());
        assert!(!state.stage2_loading);
        assert_eq!(state.revision, revision + 2);
    }

    #[test]
    fn toggle_layer_visibility_skips_dividers_and_missing_indices() {
        let mut state = PsdSessionState::new();
        assert!(!state.toggle_layer_visibility(0)); // no document yet
        state.apply_stage2_document(doc(vec![
            layer("a", PsdLayerSection::Content),
            layer("div", PsdLayerSection::FolderDivider),
        ]));
        let revision = state.revision;
        assert!(!state.toggle_layer_visibility(9));
        assert!(!state.toggle_layer_visibility(1)); // dividers never toggle
        assert_eq!(state.revision, revision);
        assert!(state.document.as_ref().unwrap().layers[1].visible);
        assert!(state.toggle_layer_visibility(0));
        assert!(!state.document.as_ref().unwrap().layers[0].visible);
        assert_eq!(state.revision, revision + 1);
        assert!(state.toggle_layer_visibility(0));
        assert!(state.document.as_ref().unwrap().layers[0].visible);
        assert_eq!(state.revision, revision + 2);
    }

    #[test]
    fn set_layer_opacity_only_bumps_revision_on_change() {
        let mut state = PsdSessionState::new();
        assert!(!state.set_layer_opacity(0, 10)); // no document yet
        state.apply_stage2_document(doc(vec![layer("a", PsdLayerSection::Content)]));
        let revision = state.revision;
        assert!(!state.set_layer_opacity(9, 10));
        assert!(!state.set_layer_opacity(0, 255)); // unchanged value
        assert_eq!(state.revision, revision);
        assert!(state.set_layer_opacity(0, 100));
        assert_eq!(state.document.as_ref().unwrap().layers[0].opacity, 100);
        assert_eq!(state.revision, revision + 1);
    }

    #[test]
    fn clear_resets_to_default_state() {
        let mut state = PsdSessionState::new();
        state.begin_psd_load();
        state.collapsed_folders.insert(1);
        state.clear();
        assert!(state.document.is_none());
        assert!(!state.stage2_loading);
        assert_eq!(state.revision, 0);
        assert!(state.collapsed_folders.is_empty());
    }

    /// Builds a [`DecodedImage`] wrapping a 1x1 RGBA buffer for reset
    /// tests.
    fn decoded(rgba8: Vec<u8>) -> DecodedImage {
        DecodedImage {
            buffer: std::sync::Arc::new(PixelBuffer {
                width: 1,
                height: 1,
                rgba8,
            }),
            color: viewer_core::color::ColorMetadata::default(),
            source_format: "psd".to_owned(),
            has_icc_profile: false,
            file_size_bytes: 0,
        }
    }

    #[test]
    fn selected_layer_defaults_to_topmost_visible_content_layer() {
        let mut state = PsdSessionState::new();
        let mut hidden_top = layer("hidden-top", PsdLayerSection::Content);
        hidden_top.visible = false;
        state.apply_stage2_document(doc(vec![
            layer("bottom", PsdLayerSection::Content),
            layer("mid", PsdLayerSection::Content),
            hidden_top,
        ]));
        // Top-most *visible* content layer: "mid" (index 1); the hidden
        // top layer is skipped.
        assert_eq!(state.selected_layer, Some(1));

        // Folders are not selected as the default.
        let mut with_folder = PsdSessionState::new();
        with_folder.apply_stage2_document(doc(vec![
            layer("art", PsdLayerSection::Content),
            layer("folder", PsdLayerSection::OpenFolder),
        ]));
        assert_eq!(with_folder.selected_layer, Some(0));

        // No visible content layer at all -> nothing selected.
        let mut hidden = layer("only", PsdLayerSection::Content);
        hidden.visible = false;
        let mut none = PsdSessionState::new();
        none.apply_stage2_document(doc(vec![hidden]));
        assert_eq!(none.selected_layer, None);

        // begin_psd_load clears the previous selection.
        state.begin_psd_load();
        assert_eq!(state.selected_layer, None);
    }

    #[test]
    fn edited_flag_tracks_visibility_and_opacity_changes() {
        let mut state = PsdSessionState::new();
        state.apply_stage2_document(doc(vec![layer("a", PsdLayerSection::Content)]));
        assert!(!state.edited);
        assert!(!state.set_layer_opacity(0, 255)); // unchanged value
        assert!(!state.edited);
        assert!(state.set_layer_opacity(0, 100));
        assert!(state.edited);
        // A fresh stage-2 document clears the flag.
        state.apply_stage2_document(doc(vec![layer("a", PsdLayerSection::Content)]));
        assert!(!state.edited);
        assert!(state.toggle_layer_visibility(0));
        assert!(state.edited);
    }

    #[test]
    fn reset_to_original_restores_states_and_returns_composite() {
        let mut state = PsdSessionState::new();
        let mut effects = layer("fx", PsdLayerSection::Content);
        effects.raw_effects = Some(vec![1, 2, 3]);
        state.apply_stage2_document(doc(vec![layer("base", PsdLayerSection::Content), effects]));
        assert!(state.has_unrendered_effects());
        state.original_composite = Some(decoded(vec![9, 9, 9, 255]));
        assert!(state.set_layer_opacity(0, 30));
        assert!(state.toggle_layer_visibility(1));
        assert!(state.edited);

        let restored = state.reset_to_original().expect("original composite");
        assert_eq!(restored.rgba8, vec![9, 9, 9, 255]);
        let document = state.document.as_ref().unwrap();
        assert!(document.layers[0].visible);
        assert_eq!(document.layers[0].opacity, 255);
        assert!(document.layers[1].visible);
        assert_eq!(
            document.composite_preview.as_ref().unwrap().rgba8,
            vec![9, 9, 9, 255]
        );
        assert!(!state.edited);
        assert_eq!(state.displayed_revision, state.revision);

        // Without a document, reset is a no-op returning None.
        let mut empty = PsdSessionState::new();
        assert_eq!(empty.reset_to_original(), None);
        assert!(!empty.has_unrendered_effects());
    }

    #[test]
    fn displayed_revision_guard_accepts_only_newer_revisions() {
        // Mirrors the UI-side monotonicity rule: a recomposited frame is
        // accepted only when its revision is strictly newer than the
        // displayed one, so opacity dragging updates live without stale
        // frames overwriting fresher ones.
        let mut state = PsdSessionState::new();
        state.apply_stage2_document(doc(vec![layer("a", PsdLayerSection::Content)]));
        assert!(state.revision > state.displayed_revision);
        state.displayed_revision = state.revision; // UI accepts first composite
        assert!(state.set_layer_opacity(0, 10));
        assert!(state.revision > state.displayed_revision);
        state.displayed_revision = state.revision;
        // Reset advances the guard to reject stale in-flight composites.
        assert!(state.reset_to_original().is_none()); // no original captured
        assert_eq!(state.displayed_revision, state.revision);
        // A subsequent edit is newer than the reset barrier and is accepted.
        assert!(state.set_layer_opacity(0, 20));
        assert!(state.revision > state.displayed_revision);
    }

    #[test]
    fn layer_rows_carry_has_effects_flag() {
        let mut state = PsdSessionState::new();
        let mut fx = layer("fx", PsdLayerSection::Content);
        fx.raw_effects = Some(vec![7]);
        state.apply_stage2_document(doc(vec![layer("plain", PsdLayerSection::Content), fx]));
        let rows = state.visible_layer_rows();
        assert_eq!(rows.len(), 2);
        // Top-to-bottom order: fx first (storage order reversed).
        assert!(rows[0].has_effects);
        assert!(!rows[1].has_effects);
    }
}
