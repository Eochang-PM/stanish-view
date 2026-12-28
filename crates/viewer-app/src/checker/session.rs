#![forbid(unsafe_code)]

//! Headless session state and async orchestration for Anime Checker Mode.
//!
//! Coordinates [`PresetStore`], background `parse_cut_folder`, [`TimesheetLayout`],
//! [`XSheetTimeline`], [`PlaybackClock`], [`AsyncCheckerLoader`], and GPU/egui
//! texture uploads while guaranteeing zero idle repaints when paused and loaded.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anime_checker::{
    build_xdts_document, normalize_relative_path, parse_cut_folder, parse_xdts_file,
    resolve_relative_path, suggest_xdts_track_mapping, AnchorMode, AsyncCheckerLoader, BlendMode,
    CameraFramePreset, CelLayerEntry, CelNumber, CelSet, CheckerPreset, CheckerProjectFile,
    ColumnId, LayerTransform, MissingBaseFallback, NamingRules, ParsedCut, ParsedXdts,
    PlaybackClock, PresetExportKind, PresetImportConflict, PresetStore, SavedSheetColumn,
    SavedTrackState, SavedZLayerKey, SavedZloState, SheetColumn, SheetLayoutPreset,
    TimesheetLayout, TrackId, WorkStage, XSheetTimeline, XdtsDocument, ZLayerId, ZloId, ZloItem,
    ZloPlacement, PRESET_FILE_EXTENSION, PROJECT_FILE_EXTENSION, PROJECT_SCHEMA_VERSION,
    XDTS_FILE_EXTENSION,
};
use eframe::egui::{ColorImage, Context, TextureHandle, TextureOptions};
use eframe::egui_wgpu::RenderState;
use viewer_core::config::HardwareTuning;
use viewer_core::media::{PixelBuffer, RationalFps, SessionId};

use super::wgpu_compositor::{
    has_checker_gpu_texture, init_checker_renderer, release_checker_gpu_resources,
    upload_checker_texture, CheckerCanvasView, CheckerLayerDraw, NO_TINT,
};
use super::CheckerAction;

/// Opacity multiplier applied to previous/next Onion Skin ghost frames.
pub const ONION_SKIN_OPACITY_SCALE: f32 = 0.32;
/// Subtle cool-blue ink tint for the previous Onion Skin frame.
pub const ONION_SKIN_PREV_TINT: [f32; 4] = [0.20, 0.55, 1.0, 0.90];
/// Subtle warm-red ink tint for the next Onion Skin frame.
pub const ONION_SKIN_NEXT_TINT: [f32; 4] = [1.0, 0.30, 0.25, 0.90];

/// Active tab inside the left-docked Anime Checker explorer/guide panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LeftPanelTab {
    #[default]
    Assets,
    GuideAndZOrder,
}

/// One resolved compositing layer for a specific frame (ordered bottom-to-top).
#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedLayer {
    pub path: PathBuf,
    pub blend_mode: BlendMode,
    pub opacity: f32,
    pub transform: LayerTransform,
    pub anchor: AnchorMode,
}

/// Modal state when importing a `.stanish-preset.toml` whose name already exists.
#[derive(Debug, Clone)]
pub struct PendingPresetConflict {
    pub toml_str: String,
    pub original_name: String,
    pub save_as_draft: String,
}

/// Modal state when importing an `.xdts` file so the user can confirm or adjust
/// how each XDTS cell track maps onto the loaded cut's cel tracks.
#[derive(Debug, Clone)]
pub struct PendingXdtsImport {
    pub file_name: String,
    pub parsed: ParsedXdts,
    pub selected_table_idx: usize,
    pub track_mappings: Vec<Option<TrackId>>,
    pub apply_duration: bool,
    pub clear_existing: bool,
}

impl PendingXdtsImport {
    pub fn rebuild_suggestions(&mut self, cut_tracks: &[(TrackId, String)]) {
        self.track_mappings = self
            .parsed
            .tables
            .get(self.selected_table_idx)
            .map(|tt| suggest_xdts_track_mapping(&tt.tracks, cut_tracks))
            .unwrap_or_default();
    }
}

/// Classification category displayed in the Naming Rules Editor live preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamingPreviewKind {
    CelCustom,
    Bg,
    Timesheet,
    Ignored,
    StandardFallback,
}

/// Modal state for editing the active preset's [`NamingRules`] in-app with live preview.
#[derive(Debug, Clone)]
pub struct NamingEditorState {
    pub preset_name: String,
    pub cel_patterns_text: String,
    pub bg_patterns_text: String,
    pub bg_prefixes_text: String,
    pub roles_text: String,
    pub timesheet_patterns_text: String,
    pub timesheet_pattern: String,
    pub tp_timesheet_dir: String,
    pub ignore_dirs_text: String,
    pub ignore_patterns_text: String,
    /// Sample file stems captured once when opening the modal (zero per-frame disk I/O).
    pub sample_stems: Vec<String>,
    pub custom_test_stem: String,
    pub validation_error: Option<String>,
}

impl NamingEditorState {
    pub fn from_preset(preset: &CheckerPreset, sample_stems: Vec<String>) -> Self {
        let n = &preset.naming;
        Self {
            preset_name: preset.preset.name.clone(),
            cel_patterns_text: n.cel_patterns.join("\n"),
            bg_patterns_text: n.bg_patterns.join("\n"),
            bg_prefixes_text: n.bg_prefixes.join(", "),
            roles_text: n.roles.join(", "),
            timesheet_patterns_text: n.timesheet_patterns.join("\n"),
            timesheet_pattern: n.timesheet_pattern.clone(),
            tp_timesheet_dir: n.tp_timesheet_dir.clone(),
            ignore_dirs_text: n.ignore_dirs.join(", "),
            ignore_patterns_text: n.ignore_patterns.join("\n"),
            sample_stems,
            custom_test_stem: String::new(),
            validation_error: None,
        }
    }

    pub fn to_naming_rules(&self) -> NamingRules {
        NamingRules {
            roles: split_csv_tokens(&self.roles_text),
            bg_prefixes: split_csv_tokens(&self.bg_prefixes_text),
            timesheet_pattern: self.timesheet_pattern.trim().to_owned(),
            tp_timesheet_dir: self.tp_timesheet_dir.trim().to_owned(),
            ignore_dirs: split_csv_tokens(&self.ignore_dirs_text),
            cel_patterns: split_lines(&self.cel_patterns_text),
            bg_patterns: split_lines(&self.bg_patterns_text),
            timesheet_patterns: split_lines(&self.timesheet_patterns_text),
            ignore_patterns: split_lines(&self.ignore_patterns_text),
        }
    }

    /// Classifies a single file stem (without extension) against `rules` in parser priority order.
    pub fn preview_classification(rules: &NamingRules, stem: &str) -> (NamingPreviewKind, String) {
        let stem = stem.trim();
        if stem.is_empty() {
            return (NamingPreviewKind::StandardFallback, String::new());
        }
        if rules.matches_ignore_pattern(stem) {
            return (NamingPreviewKind::Ignored, "ignore_patterns".to_owned());
        }
        if let Some(page) = rules.extract_timesheet_page(stem) {
            return (NamingPreviewKind::Timesheet, format!("p.{page}"));
        }
        if rules.matches_bg_pattern(stem) {
            return (NamingPreviewKind::Bg, "bg_patterns".to_owned());
        }
        if let Some(m) = rules.match_custom_cel(stem) {
            let mut desc = format!("{} #{}", m.cel_name, m.main_num);
            if !m.raw_suffix.is_empty() {
                desc.push_str(&m.raw_suffix);
            }
            if let Some(role) = m.explicit_role_suffix.as_deref().filter(|r| !r.is_empty()) {
                desc.push_str(&format!(" [role:{role}]"));
            }
            return (NamingPreviewKind::CelCustom, desc);
        }
        if let Some((prefix, _)) = stem.split_once('_') {
            if rules.is_bg_prefix(prefix) {
                return (NamingPreviewKind::Bg, format!("bg_prefixes ({prefix})"));
            }
        }
        (NamingPreviewKind::StandardFallback, "standard".to_owned())
    }
}

fn split_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn split_csv_tokens(text: &str) -> Vec<String> {
    text.split(|c: char| c == ',' || c == '、' || c.is_whitespace())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

struct ParseJobOutcome {
    session_id: SessionId,
    cut_dir: PathBuf,
    auto_preset: Option<CheckerPreset>,
    result: std::result::Result<ParsedCut, String>,
}

/// Main Anime Checker session container owned by `StudioViewer` when checker mode is active.
pub struct CheckerSession {
    pub preset_store: PresetStore,
    pub available_presets: Vec<CheckerPreset>,
    pub saved_preset_names: HashSet<String>,
    pub active_preset: CheckerPreset,
    pub cut: Option<ParsedCut>,
    pub layout: TimesheetLayout,
    pub timeline: XSheetTimeline,
    pub clock: PlaybackClock,
    pub view: CheckerCanvasView,
    pub active_track_id: Option<TrackId>,
    pub selected_layer_zlo: Option<ZloId>,
    pub show_guide_panel: bool,
    pub left_panel_tab: LeftPanelTab,
    pub show_full_sheet_window: bool,
    pub full_sheet_page_idx: usize,
    pub full_sheet_zoom: f32,
    pub frame_select_mode: bool,
    pub frame_drag_start: Option<[f32; 2]>,
    pub frame_drag_current: Option<[f32; 2]>,
    pub solo_preview_path: Option<PathBuf>,
    /// Optional cel-group solo preview (`track_id`, `cel_number`) compositing all
    /// non-hidden layers belonging to that cel.
    pub solo_preview_cel: Option<(TrackId, CelNumber)>,
    /// Cel-track solo playback mode: persists across play/scrub/step, hiding all other
    /// cel tracks and `LO / BG / BOOK` items so a single cel's animation can be inspected.
    pub solo_track_id: Option<TrackId>,
    /// One-click Onion Skin toggle rendering previous (blue) & next (red) frames behind current.
    pub onion_skin_enabled: bool,
    /// Lowercase correction role codes hidden globally (e.g. `"e"`, `"s"`).
    pub hidden_roles: HashSet<String>,
    pub show_timesheet_overlay: bool,
    pub timesheet_opacity: f32,
    pub calibration_mode: bool,
    pub missing_base_fallback: MissingBaseFallback,
    pub track_transforms: HashMap<TrackId, LayerTransform>,
    pub track_blends: HashMap<TrackId, BlendMode>,
    pub track_opacities: HashMap<TrackId, f32>,
    pub hidden_tracks: HashSet<TrackId>,
    pub hidden_paths: HashSet<PathBuf>,
    pub pending_preset_conflict: Option<PendingPresetConflict>,
    pub pending_xdts_import: Option<PendingXdtsImport>,
    pub naming_editor: Option<NamingEditorState>,
    pub status_notice: Option<String>,
    pub timesheet_textures: HashMap<PathBuf, TextureHandle>,
    pub fallback_textures: HashMap<PathBuf, TextureHandle>,
    pub image_dimensions: HashMap<PathBuf, [f32; 2]>,
    pub canvas_size_locked_from_cel: bool,
    pub prefetch_frames: u32,
    /// Isotropic 2D zoom multiplier for the X-Sheet panel (`0.5..=4.0`).
    pub xsheet_zoom: f32,
    pub xsheet_auto_follow: bool,
    /// One-shot vertical/horizontal scroll focus request for the X-Sheet strip.
    pub scroll_to_frame_request: Option<u32>,

    /// Last fully-uploaded frame presented atomically so cel transitions never
    /// flash blank or partial frames while an incoming texture finishes decoding.
    last_presented_layers: Vec<CheckerLayerDraw>,
    current_frame_ready: bool,
    loader: AsyncCheckerLoader,
    session_counter: u64,
    active_session: SessionId,
    parse_rx: Option<Receiver<ParseJobOutcome>>,
    parse_in_flight: bool,
    pending_project_load: Option<(PathBuf, CheckerProjectFile)>,
    last_tick: Option<Instant>,
    last_requested_frame: Option<u32>,
    gpu_budget_bytes: usize,
}

impl CheckerSession {
    /// Creates a new checker session, automatically resolving the last-used preset
    /// (falling back to `Default_LO_Genga_6sec` on first launch).
    pub fn new(presets_dir: PathBuf, tuning: HardwareTuning) -> Self {
        let preset_store = PresetStore::new(presets_dir);
        let available_presets = preset_store
            .list_presets()
            .unwrap_or_else(|_| CheckerPreset::builtins());
        let saved_preset_names = preset_store.list_saved_preset_names();
        let active_preset = preset_store.resolve_last_used();
        let layout = TimesheetLayout::from_preset(&active_preset.sheet_layout, 1);
        let total_frames = layout.total_frames().max(1);
        let timeline = XSheetTimeline::new(total_frames);
        let clock = PlaybackClock::new(total_frames);
        let loader = AsyncCheckerLoader::from_hardware_tuning(tuning)
            .unwrap_or_else(|_| AsyncCheckerLoader::new(64 * 1024 * 1024, 2).expect("loader pool"));
        let prefetch_frames = match tuning.image_loader_max_threads {
            0..=1 => 12,
            2..=3 => 16,
            _ => 24,
        };
        let gpu_budget_bytes = tuning
            .image_cache_budget_mb
            .saturating_mul(2 * 1024 * 1024)
            .clamp(48 * 1024 * 1024, 256 * 1024 * 1024);

        let mut view = CheckerCanvasView {
            bg_mode: viewer_core::config::TransparentBgMode::White,
            ..CheckerCanvasView::default()
        };
        if let Some(frame) = active_preset.sheet_layout.default_camera_frame {
            view.canvas_size = frame.ref_size();
            view.camera_frame_rect = Some(frame.rect());
            view.show_camera_guide = true;
        }

        Self {
            preset_store,
            available_presets,
            saved_preset_names,
            active_preset,
            cut: None,
            layout,
            timeline,
            clock,
            view,
            active_track_id: None,
            selected_layer_zlo: None,
            show_guide_panel: false,
            left_panel_tab: LeftPanelTab::Assets,
            show_full_sheet_window: false,
            full_sheet_page_idx: 0,
            full_sheet_zoom: 1.0,
            frame_select_mode: false,
            frame_drag_start: None,
            frame_drag_current: None,
            solo_preview_path: None,
            solo_preview_cel: None,
            solo_track_id: None,
            onion_skin_enabled: false,
            hidden_roles: HashSet::new(),
            show_timesheet_overlay: true,
            timesheet_opacity: 0.45,
            calibration_mode: false,
            missing_base_fallback: MissingBaseFallback::Empty,
            track_transforms: HashMap::new(),
            track_blends: HashMap::new(),
            track_opacities: HashMap::new(),
            hidden_tracks: HashSet::new(),
            hidden_paths: HashSet::new(),
            pending_preset_conflict: None,
            pending_xdts_import: None,
            naming_editor: None,
            status_notice: None,
            timesheet_textures: HashMap::new(),
            fallback_textures: HashMap::new(),
            image_dimensions: HashMap::new(),
            canvas_size_locked_from_cel: false,
            prefetch_frames,
            xsheet_zoom: 1.0,
            xsheet_auto_follow: true,
            scroll_to_frame_request: None,
            last_presented_layers: Vec::new(),
            current_frame_ready: true,
            loader,
            session_counter: 1,
            active_session: SessionId::new(1),
            parse_rx: None,
            parse_in_flight: false,
            pending_project_load: None,
            last_tick: None,
            last_requested_frame: None,
            gpu_budget_bytes,
        }
    }

    pub fn active_session(&self) -> SessionId {
        self.active_session
    }

    pub fn is_loading(&self) -> bool {
        self.parse_in_flight || self.loader.has_in_flight()
    }

    pub fn is_solo_active(&self) -> bool {
        self.solo_preview_path.is_some() || self.solo_preview_cel.is_some()
    }

    /// Returns all distinct lowercase correction role codes actually present in the loaded
    /// cut, ordered by the active preset's `naming.roles` (with extras sorted alphabetically).
    pub fn cut_correction_roles(&self) -> Vec<String> {
        let Some(cut) = self.cut.as_ref() else {
            return Vec::new();
        };
        let mut discovered = BTreeSet::new();
        for track in &cut.tracks {
            for cel_set in track.cel_sets.values() {
                for layer in &cel_set.layers {
                    for role in &layer.roles {
                        let norm = role.trim().to_ascii_lowercase();
                        if !norm.is_empty() {
                            discovered.insert(norm);
                        }
                    }
                }
            }
        }
        for zlo in &cut.zlo_items {
            for layer in &zlo.cel_set.layers {
                for role in &layer.roles {
                    let norm = role.trim().to_ascii_lowercase();
                    if !norm.is_empty() {
                        discovered.insert(norm);
                    }
                }
            }
        }
        if discovered.is_empty() {
            return Vec::new();
        }
        let mut ordered = Vec::with_capacity(discovered.len());
        for configured in &self.active_preset.naming.roles {
            let norm = configured.trim().to_ascii_lowercase();
            if discovered.remove(&norm) {
                ordered.push(norm);
            }
        }
        ordered.extend(discovered);
        ordered
    }

    fn clear_solo(&mut self) -> bool {
        let had_path = self.solo_preview_path.take().is_some();
        let had_cel = self.solo_preview_cel.take().is_some();
        had_path || had_cel
    }

    fn enqueue_solo_cel_layers(&mut self) {
        let paths: Vec<PathBuf> = self
            .current_draw_layers()
            .into_iter()
            .map(|l| l.path)
            .collect();
        if !paths.is_empty() {
            self.loader
                .request_frame_and_prefetch(self.active_session, &paths, &[]);
        }
    }

    fn next_session(&mut self) -> SessionId {
        self.session_counter = self.session_counter.wrapping_add(1).max(1);
        let id = SessionId::new(self.session_counter);
        self.active_session = id;
        self.loader.begin_session(id);
        id
    }

    /// Launches non-blocking folder parsing on a background thread using the current
    /// last-used preset (or auto-discovered project `.stanish-preset.toml` if present).
    pub fn open_cut_folder(&mut self, dir: PathBuf, ctx: Option<&Context>) {
        self.open_cut_folder_with_options(dir, ctx, true);
    }

    fn open_cut_folder_with_options(
        &mut self,
        dir: PathBuf,
        ctx: Option<&Context>,
        allow_auto_preset: bool,
    ) {
        if !dir.is_dir() {
            self.status_notice = Some(format!("Not a directory: {}", dir.display()));
            return;
        }
        let session_id = self.next_session();
        let fallback_preset = self.active_preset.clone();
        let (tx, rx) = mpsc::channel();
        self.parse_rx = Some(rx);
        self.parse_in_flight = true;
        self.pending_project_load = None;
        self.status_notice = Some(format!("Loading cut: {}", dir.display()));

        let repaint_ctx = ctx.cloned();
        std::thread::spawn(move || {
            let auto_preset = if allow_auto_preset {
                PresetStore::discover_project_preset(&dir)
                    .ok()
                    .flatten()
                    .and_then(|path| {
                        CheckerPreset::import_from_file(&path, Some(&fallback_preset))
                            .ok()
                            .map(|(preset, _)| preset)
                    })
            } else {
                None
            };
            let effective_preset = auto_preset.as_ref().unwrap_or(&fallback_preset);
            let result = parse_cut_folder(&dir, effective_preset).map_err(|err| err.to_string());
            let _ = tx.send(ParseJobOutcome {
                session_id,
                cut_dir: dir,
                auto_preset,
                result,
            });
            if let Some(c) = repaint_ctx {
                c.request_repaint();
            }
        });
    }

    /// Applies an already-parsed [`ParsedCut`] (called when background parse completes,
    /// and directly callable from headless tests).
    pub fn apply_parsed_cut(&mut self, cut: ParsedCut) {
        let page_count = cut.timesheets.len().max(1);
        let mut layout = TimesheetLayout::from_preset(&self.active_preset.sheet_layout, page_count);
        bind_layout_columns_to_cut(&mut layout, &cut);

        let total_frames = layout.total_frames().max(1);
        self.layout = layout;
        self.timeline = XSheetTimeline::new(total_frames);
        self.clock = PlaybackClock::new(total_frames);
        self.active_track_id = cut.tracks.first().map(|t| t.track_id);
        self.selected_layer_zlo = None;
        self.show_guide_panel = true;
        self.left_panel_tab = LeftPanelTab::Assets;
        self.solo_preview_path = None;
        self.solo_preview_cel = None;
        self.solo_track_id = None;
        self.pending_xdts_import = None;
        self.full_sheet_page_idx = 0;
        self.track_blends.clear();
        self.track_transforms.clear();
        self.track_opacities.clear();
        self.hidden_tracks.clear();
        self.hidden_paths.clear();
        self.hidden_roles.clear();
        for track in &cut.tracks {
            self.track_blends
                .insert(track.track_id, track.default_blend);
            self.track_transforms
                .insert(track.track_id, LayerTransform::default());
            self.track_opacities.insert(track.track_id, 1.0);
        }
        self.timesheet_textures.clear();
        self.fallback_textures.clear();
        self.image_dimensions.clear();
        self.last_presented_layers.clear();
        self.current_frame_ready = true;
        self.canvas_size_locked_from_cel = false;
        self.apply_default_camera_frame_from_preset();
        self.last_requested_frame = None;

        // Enqueue timesheet pages (PSD composite / TGA / PNG) for async decoding.
        let ts_paths: Vec<PathBuf> = cut.timesheets.iter().map(|ts| ts.path.clone()).collect();
        self.cut = Some(cut);
        if !ts_paths.is_empty() {
            self.loader
                .request_frame_and_prefetch(self.active_session, &ts_paths, &[]);
        }
        self.enqueue_current_and_prefetch();
    }

    /// Handles files or folders dropped onto the window while in Anime Checker Mode.
    pub fn handle_dropped_paths(&mut self, paths: Vec<PathBuf>, ctx: Option<&Context>) {
        for path in paths {
            if path.is_dir() {
                self.open_cut_folder(path, ctx);
                return;
            }
            if is_preset_path(&path) {
                self.import_preset_from_path(&path);
                continue;
            }
            if is_project_path(&path) {
                self.load_project_from_path(&path, ctx);
                return;
            }
            if is_xdts_path(&path) {
                self.open_xdts_import_from_path(&path);
                return;
            }
            if is_supported_extra_image(&path) {
                self.add_extra_bg_or_book(path);
            }
        }
    }

    /// Imports a `.stanish-preset.toml` file, triggering the conflict modal if a duplicate
    /// name already exists in [`PresetStore`].
    pub fn import_preset_from_path(&mut self, path: &Path) {
        let raw = match std::fs::read_to_string(path) {
            Ok(s) => s,
            Err(err) => {
                self.status_notice = Some(format!("Failed to read preset: {err}"));
                return;
            }
        };
        match self
            .preset_store
            .import_preset(&raw, Some(&self.active_preset), None)
        {
            Ok(preset) => {
                self.apply_selected_preset(preset);
                self.refresh_preset_list();
                self.status_notice = Some("Preset imported.".to_owned());
            }
            Err(anime_checker::CheckerError::PresetConflict(name)) => {
                self.pending_preset_conflict = Some(PendingPresetConflict {
                    toml_str: raw,
                    original_name: name.clone(),
                    save_as_draft: format!("{name}_copy"),
                });
            }
            Err(err) => {
                self.status_notice = Some(format!("Preset import failed: {err}"));
            }
        }
    }

    /// Adds an extra dropped BG / BOOK image (e.g. `.psd` / `.png` / `.tga`) as a `zLO` item.
    pub fn add_extra_bg_or_book(&mut self, path: PathBuf) {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("BG")
            .to_owned();
        if let Some(cut) = self.cut.as_mut() {
            let next_id = cut.zlo_items.iter().map(|z| z.id.0 + 1).max().unwrap_or(0);
            let zlo_id = ZloId(next_id);
            let mut cel_set = CelSet::new(stem.clone(), CelNumber::plain(1));
            cel_set.add_layer(CelLayerEntry::new(path.clone(), Vec::new(), false));
            let blend = match cut.stage {
                WorkStage::Tp => BlendMode::Alpha,
                WorkStage::Layout | WorkStage::Genga => BlendMode::Multiply,
            };
            let item = ZloItem::new(zlo_id, stem.clone(), cel_set, blend);
            cut.zlo_items.push(item);
            cut.z_order.push_bottom(ZLayerId::ZloPinned(zlo_id));
            self.last_requested_frame = None;
            self.enqueue_current_and_prefetch();
            self.status_notice = Some(format!("Added BG/BOOK layer: {stem}"));
        }
    }

    /// Resolves all visible layers for `frame` in bottom-to-top Z-order.
    pub fn visible_layers_for_frame(&self, frame: u32) -> Vec<ResolvedLayer> {
        self.resolve_layers_for_frame(frame, true)
    }

    fn resolve_layers_for_frame(&self, frame: u32, include_pinned_zlo: bool) -> Vec<ResolvedLayer> {
        let Some(cut) = self.cut.as_ref() else {
            return Vec::new();
        };
        let role_order = &self.active_preset.naming.roles;
        let anchor = self.active_preset.preset.default_anchor;
        let mut out = Vec::new();

        for z_entry in cut.z_order.layers() {
            match *z_entry {
                ZLayerId::CelTrack(track_id) => {
                    if let Some(solo_tid) = self.solo_track_id {
                        if track_id != solo_tid {
                            continue;
                        }
                    }
                    if self.hidden_tracks.contains(&track_id) {
                        continue;
                    }
                    let Some(track) = cut.tracks.iter().find(|t| t.track_id == track_id) else {
                        continue;
                    };
                    let Some(cel_num) = self.timeline.effective_cel(track_id, frame) else {
                        continue;
                    };
                    let prev_num = self
                        .timeline
                        .tracks
                        .get(&track_id)
                        .and_then(|t| t.previous_cel_before(frame));
                    let entries = track.resolve_frame_layers(
                        cel_num,
                        role_order,
                        true,
                        role_order,
                        self.missing_base_fallback,
                        prev_num,
                    );
                    let blend = self
                        .track_blends
                        .get(&track_id)
                        .copied()
                        .unwrap_or(track.default_blend);
                    let opacity = self
                        .track_opacities
                        .get(&track_id)
                        .copied()
                        .unwrap_or(1.0)
                        .clamp(0.0, 1.0);
                    let transform = self
                        .track_transforms
                        .get(&track_id)
                        .copied()
                        .unwrap_or_default();
                    for entry in entries {
                        if self.hidden_paths.contains(&entry.path)
                            || self.entry_has_hidden_role(entry)
                        {
                            continue;
                        }
                        out.push(ResolvedLayer {
                            path: entry.path.clone(),
                            blend_mode: blend,
                            opacity,
                            transform,
                            anchor,
                        });
                    }
                }
                ZLayerId::ZloPinned(zlo_id) => {
                    if self.solo_track_id.is_some() || !include_pinned_zlo {
                        continue;
                    }
                    let Some(zlo) = cut.zlo_items.iter().find(|z| z.id == zlo_id) else {
                        continue;
                    };
                    if !zlo.visible || zlo.placement != ZloPlacement::PinnedFullLength {
                        continue;
                    }
                    let entries = zlo
                        .cel_set
                        .resolve_visible_layers(role_order, true, role_order);
                    for entry in entries {
                        if self.hidden_paths.contains(&entry.path)
                            || self.entry_has_hidden_role(entry)
                        {
                            continue;
                        }
                        out.push(ResolvedLayer {
                            path: entry.path.clone(),
                            blend_mode: zlo.blend_mode,
                            opacity: zlo.opacity,
                            transform: LayerTransform::default(),
                            anchor,
                        });
                    }
                }
                ZLayerId::ZloTrack(zlo_id, track_id) => {
                    if self.solo_track_id.is_some() {
                        continue;
                    }
                    let Some(zlo) = cut.zlo_items.iter().find(|z| z.id == zlo_id) else {
                        continue;
                    };
                    if !zlo.visible || self.hidden_tracks.contains(&track_id) {
                        continue;
                    }
                    if self.timeline.effective_cel(track_id, frame).is_none() {
                        continue;
                    }
                    let entries = zlo
                        .cel_set
                        .resolve_visible_layers(role_order, true, role_order);
                    let transform = self
                        .track_transforms
                        .get(&track_id)
                        .copied()
                        .unwrap_or_default();
                    for entry in entries {
                        if self.hidden_paths.contains(&entry.path)
                            || self.entry_has_hidden_role(entry)
                        {
                            continue;
                        }
                        out.push(ResolvedLayer {
                            path: entry.path.clone(),
                            blend_mode: zlo.blend_mode,
                            opacity: zlo.opacity,
                            transform,
                            anchor,
                        });
                    }
                }
            }
        }
        out
    }

    fn entry_has_hidden_role(&self, entry: &CelLayerEntry) -> bool {
        !self.hidden_roles.is_empty()
            && entry
                .roles
                .iter()
                .any(|r| self.hidden_roles.contains(&r.to_ascii_lowercase()))
    }

    /// Resolves `(prev_frame, next_frame)` for Onion Skin, preferring distinct adjacent
    /// cel drawings (stepping past held copies and blank marks) while respecting track solo.
    fn onion_skin_neighbor_frames(&self) -> (Option<u32>, Option<u32>) {
        if !self.onion_skin_enabled || self.is_solo_active() || self.cut.is_none() {
            return (None, None);
        }
        let cur = self.clock.current_frame;
        let total = self.clock.total_frames.max(1);
        let cel_signature = |f: u32| -> Vec<PathBuf> {
            self.resolve_layers_for_frame(f, false)
                .into_iter()
                .map(|l| l.path)
                .collect()
        };
        let cur_sig = cel_signature(cur);

        let prev_key = |from: u32| -> Option<u32> {
            match self.solo_track_id {
                Some(tid) => self.timeline.prev_keyframe_in_track(tid, from),
                None => self.timeline.prev_keyframe(from),
            }
        };
        let next_key = |from: u32| -> Option<u32> {
            match self.solo_track_id {
                Some(tid) => self.timeline.next_keyframe_in_track(tid, from),
                None => self.timeline.next_keyframe(from),
            }
        };

        let mut prev_found = None;
        let mut cursor = cur;
        for _ in 0..64 {
            let Some(cand) = prev_key(cursor) else {
                break;
            };
            let sig = cel_signature(cand);
            if !sig.is_empty() && sig != cur_sig {
                prev_found = Some(cand);
                break;
            }
            if cand == 0 {
                break;
            }
            cursor = cand;
        }
        if prev_found.is_none() {
            if let Some(cand) = cur.checked_sub(1) {
                let sig = cel_signature(cand);
                if !sig.is_empty() && sig != cur_sig {
                    prev_found = Some(cand);
                }
            }
        }

        let mut next_found = None;
        let mut cursor = cur;
        for _ in 0..64 {
            let Some(cand) = next_key(cursor) else {
                break;
            };
            if cand >= total {
                break;
            }
            let sig = cel_signature(cand);
            if !sig.is_empty() && sig != cur_sig {
                next_found = Some(cand);
                break;
            }
            cursor = cand;
        }
        if next_found.is_none() && cur + 1 < total {
            let cand = cur + 1;
            let sig = cel_signature(cand);
            if !sig.is_empty() && sig != cur_sig {
                next_found = Some(cand);
            }
        }

        (prev_found, next_found)
    }

    fn resolved_to_draw_layer(
        &self,
        layer: ResolvedLayer,
        opacity_scale: f32,
        tint: [f32; 4],
    ) -> CheckerLayerDraw {
        let dims = self
            .image_dimensions
            .get(&layer.path)
            .copied()
            .unwrap_or(self.view.canvas_size);
        CheckerLayerDraw {
            path: layer.path,
            layer_size: dims,
            blend_mode: layer.blend_mode,
            opacity: (layer.opacity * opacity_scale).clamp(0.0, 1.0),
            tint,
            transform: layer.transform,
            anchor: layer.anchor,
        }
    }

    /// Builds [`CheckerLayerDraw`] records for the current preview canvas.
    /// When `solo_preview_path` is active, returns only that single asset for solo inspection.
    pub fn current_draw_layers(&self) -> Vec<CheckerLayerDraw> {
        if let Some(solo_path) = self.solo_preview_path.as_ref() {
            let dims = self
                .image_dimensions
                .get(solo_path)
                .copied()
                .unwrap_or(self.view.canvas_size);
            return vec![CheckerLayerDraw {
                path: solo_path.clone(),
                layer_size: dims,
                blend_mode: BlendMode::Alpha,
                opacity: 1.0,
                tint: NO_TINT,
                transform: LayerTransform::default(),
                anchor: self.active_preset.preset.default_anchor,
            }];
        }

        if let Some((track_id, cel_num)) = self.solo_preview_cel.as_ref() {
            if let Some(cut) = self.cut.as_ref() {
                if let Some(track) = cut.tracks.iter().find(|t| t.track_id == *track_id) {
                    if let Some(cel_set) = track.cel_sets.get(cel_num) {
                        let blend = self
                            .track_blends
                            .get(track_id)
                            .copied()
                            .unwrap_or(track.default_blend);
                        let opacity = self
                            .track_opacities
                            .get(track_id)
                            .copied()
                            .unwrap_or(1.0)
                            .clamp(0.0, 1.0);
                        let transform = self
                            .track_transforms
                            .get(track_id)
                            .copied()
                            .unwrap_or_default();
                        let anchor = self.active_preset.preset.default_anchor;
                        return cel_set
                            .ordered_layers(&self.active_preset.naming.roles)
                            .into_iter()
                            .filter(|entry| {
                                !self.hidden_paths.contains(&entry.path)
                                    && !self.entry_has_hidden_role(entry)
                            })
                            .map(|entry| {
                                let dims = self
                                    .image_dimensions
                                    .get(&entry.path)
                                    .copied()
                                    .unwrap_or(self.view.canvas_size);
                                CheckerLayerDraw {
                                    path: entry.path.clone(),
                                    layer_size: dims,
                                    blend_mode: blend,
                                    opacity,
                                    tint: NO_TINT,
                                    transform,
                                    anchor,
                                }
                            })
                            .collect();
                    }
                }
            }
            return Vec::new();
        }

        let mut layers = Vec::new();
        if self.onion_skin_enabled {
            let (prev_frame, next_frame) = self.onion_skin_neighbor_frames();
            if let Some(pf) = prev_frame {
                for layer in self.resolve_layers_for_frame(pf, false) {
                    layers.push(self.resolved_to_draw_layer(
                        layer,
                        ONION_SKIN_OPACITY_SCALE,
                        ONION_SKIN_PREV_TINT,
                    ));
                }
            }
            if let Some(nf) = next_frame {
                for layer in self.resolve_layers_for_frame(nf, false) {
                    layers.push(self.resolved_to_draw_layer(
                        layer,
                        ONION_SKIN_OPACITY_SCALE,
                        ONION_SKIN_NEXT_TINT,
                    ));
                }
            }
        }

        for layer in self.visible_layers_for_frame(self.clock.current_frame) {
            layers.push(self.resolved_to_draw_layer(layer, 1.0, NO_TINT));
        }
        layers
    }

    /// Returns the layers to present on screen. While an incoming frame still has
    /// layers decoding or uploading, holds the last complete frame atomically so
    /// playback transitions never flicker.
    pub fn display_draw_layers(&self) -> Vec<CheckerLayerDraw> {
        if !self.current_frame_ready && !self.last_presented_layers.is_empty() {
            return self.last_presented_layers.clone();
        }
        self.current_draw_layers()
    }

    /// Advances playback clock, polls background folder parse & image decodes, uploads
    /// newly decoded textures, and returns the optional repaint delay.
    ///
    /// Returns `None` when paused and no background work is in flight (zero idle load).
    pub fn tick_and_poll(
        &mut self,
        now: Instant,
        wgpu_render_state: Option<&RenderState>,
        ctx: Option<&Context>,
    ) -> Option<Duration> {
        if let Some(rs) = wgpu_render_state {
            init_checker_renderer(rs, self.gpu_budget_bytes);
        }

        // 1. Poll background folder parse completion.
        let mut parsed_outcome = None;
        if let Some(rx) = self.parse_rx.as_ref() {
            if let Ok(outcome) = rx.try_recv() {
                parsed_outcome = Some(outcome);
            }
        }
        if let Some(outcome) = parsed_outcome {
            self.parse_rx = None;
            self.parse_in_flight = false;
            if outcome.session_id == self.active_session {
                if let Some(auto_preset) = outcome.auto_preset {
                    self.active_preset = auto_preset;
                    self.status_notice = Some(format!(
                        "Loaded project preset '{}'",
                        self.active_preset.preset.name
                    ));
                }
                match outcome.result {
                    Ok(cut) => {
                        let summary = format!(
                            "Cut loaded: {} ({} tracks, {} sheets)",
                            outcome
                                .cut_dir
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("cut"),
                            cut.tracks.len(),
                            cut.timesheets.len()
                        );
                        self.apply_parsed_cut(cut);
                        if let Some((proj_path, project)) = self.pending_project_load.take() {
                            match self.import_project(project) {
                                Ok(()) => {
                                    self.status_notice = Some(format!(
                                        "Loaded sheet: {}",
                                        proj_path
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .unwrap_or("project")
                                    ));
                                }
                                Err(err) => {
                                    self.status_notice =
                                        Some(format!("Sheet restore failed: {err}"));
                                }
                            }
                        } else {
                            self.status_notice = Some(summary);
                        }
                    }
                    Err(err) => {
                        self.pending_project_load = None;
                        self.status_notice = Some(format!("Cut parse failed: {err}"));
                    }
                }
            }
        }

        // 2. Advance integer playback clock.
        if self.clock.playing {
            let delta_ns = match self.last_tick {
                Some(prev) => now.saturating_duration_since(prev).as_nanos(),
                None => 0,
            };
            self.last_tick = Some(now);
            let prev_frame = self.clock.current_frame;
            let next_frame = self.clock.advance_ns(delta_ns);
            if next_frame != prev_frame {
                self.last_requested_frame = None;
            }
        } else {
            self.last_tick = None;
        }

        // 3. Ensure current frame & lookahead frames are queued for decode.
        if self.last_requested_frame != Some(self.clock.current_frame) {
            self.enqueue_current_and_prefetch();
        }

        // 4. Drain decoded images from AsyncCheckerLoader and upload to GPU / egui.
        let mut active_paths: HashSet<PathBuf> = self
            .current_draw_layers()
            .into_iter()
            .map(|l| l.path)
            .collect();
        for held in &self.last_presented_layers {
            active_paths.insert(held.path.clone());
        }
        let ready = self.loader.poll_ready(self.active_session);
        let ts_paths: BTreeSet<PathBuf> = self
            .cut
            .as_ref()
            .map(|c| c.timesheets.iter().map(|t| t.path.clone()).collect())
            .unwrap_or_default();
        let zlo_paths: BTreeSet<PathBuf> = self
            .cut
            .as_ref()
            .map(|c| {
                c.zlo_items
                    .iter()
                    .flat_map(|z| z.cel_set.layers.iter().map(|l| l.path.clone()))
                    .collect()
            })
            .unwrap_or_default();

        for event in ready {
            if let Ok(buf) = event.result {
                let dims = [buf.width as f32, buf.height as f32];
                self.image_dimensions.insert(event.path.clone(), dims);

                if ts_paths.contains(&event.path) {
                    if let Some(egui_ctx) = ctx {
                        let color_img = pixel_buffer_to_color_image(&buf);
                        let handle = egui_ctx.load_texture(
                            format!("checker_ts_{}", event.path.display()),
                            color_img,
                            TextureOptions::LINEAR,
                        );
                        self.timesheet_textures.insert(event.path.clone(), handle);
                    }
                    // Also upload to compositor when inspecting a timesheet in solo preview.
                    if self.solo_preview_path.as_ref() == Some(&event.path) {
                        if let Some(rs) = wgpu_render_state {
                            upload_checker_texture(rs, event.path.clone(), &buf, &active_paths);
                        } else if let Some(egui_ctx) = ctx {
                            let color_img = pixel_buffer_to_color_image(&buf);
                            let handle = egui_ctx.load_texture(
                                format!("checker_layer_{}", event.path.display()),
                                color_img,
                                TextureOptions::LINEAR,
                            );
                            self.fallback_textures.insert(event.path.clone(), handle);
                        }
                    }
                } else {
                    if !self.canvas_size_locked_from_cel {
                        if !zlo_paths.contains(&event.path) {
                            self.update_canvas_size(dims);
                            self.canvas_size_locked_from_cel = true;
                        } else if self.image_dimensions.len() == 1 {
                            self.update_canvas_size(dims);
                        }
                    }
                    if let Some(rs) = wgpu_render_state {
                        upload_checker_texture(rs, event.path.clone(), &buf, &active_paths);
                    } else if let Some(egui_ctx) = ctx {
                        let color_img = pixel_buffer_to_color_image(&buf);
                        let handle = egui_ctx.load_texture(
                            format!("checker_layer_{}", event.path.display()),
                            color_img,
                            TextureOptions::LINEAR,
                        );
                        self.fallback_textures.insert(event.path.clone(), handle);
                    }
                }
            }
        }

        // Also upload any cached layers for the current view (including solo preview)
        // that were prefetched silently or evicted from GPU LRU earlier.
        let target_layers = self.current_draw_layers();
        if let Some(rs) = wgpu_render_state {
            for layer in &target_layers {
                if !has_checker_gpu_texture(rs, &layer.path) {
                    if let Some(buf) = self.loader.get_cached(&layer.path) {
                        self.image_dimensions
                            .insert(layer.path.clone(), [buf.width as f32, buf.height as f32]);
                        upload_checker_texture(rs, layer.path.clone(), &buf, &active_paths);
                    }
                }
            }
            // Proactively warm up to 2 upcoming cached layers into GPU memory during playback
            // so cel switches are already resident on the GPU before the playhead arrives.
            if self.clock.playing && !self.is_solo_active() {
                let (start, end) = self.clock.active_range();
                let span = (end - start).saturating_add(1).max(1);
                let frame = self.clock.current_frame;
                let mut uploaded = 0usize;
                'warm: for step in 1..=6u32 {
                    let target = start + ((frame.saturating_sub(start) + step) % span);
                    for layer in self.visible_layers_for_frame(target) {
                        if !has_checker_gpu_texture(rs, &layer.path) {
                            if let Some(buf) = self.loader.get_cached(&layer.path) {
                                self.image_dimensions.insert(
                                    layer.path.clone(),
                                    [buf.width as f32, buf.height as f32],
                                );
                                upload_checker_texture(rs, layer.path, &buf, &active_paths);
                                uploaded += 1;
                                if uploaded >= 2 {
                                    break 'warm;
                                }
                            }
                        }
                    }
                }
            }
        } else if let Some(egui_ctx) = ctx {
            for layer in &target_layers {
                if !self.fallback_textures.contains_key(&layer.path) {
                    if let Some(buf) = self.loader.get_cached(&layer.path) {
                        self.image_dimensions
                            .insert(layer.path.clone(), [buf.width as f32, buf.height as f32]);
                        let color_img = pixel_buffer_to_color_image(&buf);
                        let handle = egui_ctx.load_texture(
                            format!("checker_layer_{}", layer.path.display()),
                            color_img,
                            TextureOptions::LINEAR,
                        );
                        self.fallback_textures.insert(layer.path.clone(), handle);
                    }
                }
            }
        }

        // Atomic frame presentation: commit `target_layers` only once every layer's
        // texture is resident on GPU / egui so cel transitions never flash incomplete.
        let all_ready = if let Some(rs) = wgpu_render_state {
            target_layers
                .iter()
                .all(|l| has_checker_gpu_texture(rs, &l.path))
        } else if ctx.is_some() {
            target_layers
                .iter()
                .all(|l| self.fallback_textures.contains_key(&l.path))
        } else {
            true
        };
        if all_ready {
            self.last_presented_layers = target_layers;
            self.current_frame_ready = true;
        } else {
            self.current_frame_ready = false;
        }

        // 5. Compute exact next repaint deadline (zero repaints when paused & idle!).
        if self.clock.playing {
            let dur_ns = self.clock.fps.frame_duration_ns().max(1_000_000);
            let scaled_ns = ((dur_ns as f64) / self.clock.speed_multiplier.max(0.05))
                .round()
                .max(4_000_000.0) as u64;
            let mut delay = Duration::from_nanos(scaled_ns.min(100_000_000));
            if !self.current_frame_ready {
                delay = delay.min(Duration::from_millis(8));
            }
            Some(delay)
        } else if self.is_loading() || !self.current_frame_ready {
            Some(Duration::from_millis(12))
        } else {
            None
        }
    }

    fn enqueue_current_and_prefetch(&mut self) {
        let frame = self.clock.current_frame;
        self.last_requested_frame = Some(frame);
        if self.cut.is_none() {
            return;
        }
        let mut current_paths: Vec<PathBuf> = self
            .visible_layers_for_frame(frame)
            .into_iter()
            .map(|l| l.path)
            .collect();
        if self.onion_skin_enabled && !self.is_solo_active() {
            let (prev_frame, next_frame) = self.onion_skin_neighbor_frames();
            for neighbor in [prev_frame, next_frame].into_iter().flatten() {
                for layer in self.resolve_layers_for_frame(neighbor, false) {
                    if !current_paths.contains(&layer.path) {
                        current_paths.push(layer.path);
                    }
                }
            }
        }

        let (start, end) = self.clock.active_range();
        let span = (end - start).saturating_add(1).max(1);
        let mut ahead_set = BTreeSet::new();
        for step in 1..=self.prefetch_frames {
            let offset = (frame.saturating_sub(start) + step) % span;
            let target = start + offset;
            for layer in self.visible_layers_for_frame(target) {
                if !current_paths.contains(&layer.path) {
                    ahead_set.insert(layer.path);
                }
            }
        }
        let ahead_paths: Vec<PathBuf> = ahead_set.into_iter().collect();
        if !current_paths.is_empty() || !ahead_paths.is_empty() {
            self.loader.request_frame_and_prefetch(
                self.active_session,
                &current_paths,
                &ahead_paths,
            );
        }
    }

    /// Finds the next frame on the timeline where `cel_number` is placed on `track_id`
    /// strictly after `current_frame`, wrapping around to the earliest placed frame if
    /// none exists after `current_frame`. Returns `None` if unplaced.
    pub fn find_timeline_frame_for_cel(
        &self,
        track_id: TrackId,
        cel_number: &CelNumber,
        current_frame: u32,
    ) -> Option<u32> {
        let track = self.timeline.tracks.get(&track_id)?;
        let mut first_match: Option<u32> = None;
        for (&frame, mark) in &track.marks {
            if matches!(mark, anime_checker::CellMark::Cel(num) if num == cel_number) {
                if first_match.is_none() {
                    first_match = Some(frame);
                }
                if frame > current_frame {
                    return Some(frame);
                }
            }
        }
        first_match
    }

    /// Executes a pure [`CheckerAction`] on the session state.
    pub fn apply_action(&mut self, action: CheckerAction, ctx: Option<&Context>) {
        match action {
            CheckerAction::ExitChecker
            | CheckerAction::OpenCutFolderDialog
            | CheckerAction::SaveProjectDialog
            | CheckerAction::LoadProjectDialog
            | CheckerAction::ExportXdtsDialog
            | CheckerAction::ImportXdtsDialog
            | CheckerAction::ExportPresetDialog(_)
            | CheckerAction::ImportPresetDialog => {
                // Handled by app.rs (mode exit / rfd dialogs).
            }
            CheckerAction::ApplyXdtsImport => {
                self.apply_pending_xdts_import();
            }
            CheckerAction::CancelXdtsImport => {
                self.pending_xdts_import = None;
            }
            CheckerAction::SelectPreset(name) => {
                let found = self.preset_store.load_preset(&name).ok().or_else(|| {
                    self.available_presets
                        .iter()
                        .find(|p| p.preset.name == name)
                        .cloned()
                });
                if let Some(preset) = found {
                    self.apply_selected_preset(preset);
                    if let Some(root) = self.cut.as_ref().map(|c| c.root_dir.clone()) {
                        self.open_cut_folder_with_options(root, ctx, false);
                    }
                } else {
                    self.status_notice = Some(format!("Preset '{name}' could not be loaded"));
                }
            }
            CheckerAction::DeletePreset(name) => {
                self.delete_saved_preset(&name, ctx);
            }
            CheckerAction::OpenNamingEditor => {
                let samples = self.collect_naming_preview_samples();
                self.naming_editor =
                    Some(NamingEditorState::from_preset(&self.active_preset, samples));
            }
            CheckerAction::CloseNamingEditor => {
                self.naming_editor = None;
            }
            CheckerAction::SaveNamingEditor => {
                self.save_naming_editor(ctx);
            }
            CheckerAction::ResolvePresetConflict { overwrite, save_as } => {
                if let Some(pending) = self.pending_preset_conflict.take() {
                    let policy = if overwrite {
                        PresetImportConflict::Overwrite
                    } else {
                        PresetImportConflict::SaveAs(save_as)
                    };
                    match self.preset_store.import_preset(
                        &pending.toml_str,
                        Some(&self.active_preset),
                        Some(policy),
                    ) {
                        Ok(preset) => {
                            self.apply_selected_preset(preset);
                            self.refresh_preset_list();
                            self.status_notice = Some("Preset saved.".to_owned());
                        }
                        Err(err) => {
                            self.status_notice = Some(format!("Preset import failed: {err}"));
                        }
                    }
                }
            }
            CheckerAction::CancelPresetConflict => {
                self.pending_preset_conflict = None;
            }
            CheckerAction::SaveCalibratedLayoutToPreset => {
                self.save_calibrated_layout();
            }
            CheckerAction::ConfirmCalibrationAndSave => {
                self.save_calibrated_layout();
                self.calibration_mode = false;
            }
            CheckerAction::SetAnchor(anchor) => {
                self.active_preset.preset.default_anchor = anchor;
            }
            CheckerAction::ToggleFlipH => {
                self.view.flip_h = !self.view.flip_h;
            }
            CheckerAction::ToggleCameraGuide => {
                self.view.show_camera_guide = !self.view.show_camera_guide;
            }
            CheckerAction::ToggleFrameSelectMode => {
                self.frame_select_mode = !self.frame_select_mode;
                self.frame_drag_start = None;
                self.frame_drag_current = None;
            }
            CheckerAction::SetFrameAspectLock(lock) => {
                self.view.frame_aspect_lock = lock;
            }
            CheckerAction::SetCameraFrameRect(rect) => {
                if rect.is_some() {
                    self.view.show_camera_guide = true;
                }
                self.view.camera_frame_rect = rect;
                self.frame_drag_start = None;
                self.frame_drag_current = None;
            }
            CheckerAction::ResetCameraFrameRect => {
                self.view.camera_frame_rect = None;
                self.frame_select_mode = false;
                self.frame_drag_start = None;
                self.frame_drag_current = None;
            }
            CheckerAction::SaveCameraFrameToPreset => {
                self.save_camera_frame_to_preset();
            }
            CheckerAction::ApplyDefaultCameraFrame => {
                self.apply_default_camera_frame_from_preset();
                self.frame_select_mode = false;
                self.frame_drag_start = None;
                self.frame_drag_current = None;
            }
            CheckerAction::ClearDefaultCameraFrame => {
                self.clear_default_camera_frame_from_preset();
            }
            CheckerAction::SetFrameOverlayOpacity(opacity) => {
                self.view.frame_overlay_opacity = opacity.clamp(0.0, 1.0);
            }
            CheckerAction::SetCanvasBg(bg) => {
                self.view.bg_mode = bg;
            }
            CheckerAction::ToggleGuidePanel => {
                self.show_guide_panel = !self.show_guide_panel;
            }
            CheckerAction::SelectLeftPanelTab(tab) => {
                self.left_panel_tab = tab;
                self.show_guide_panel = true;
            }
            CheckerAction::ToggleSoloPreview(path) => {
                if self.solo_preview_path.as_ref() == Some(&path) {
                    self.solo_preview_path = None;
                    self.last_requested_frame = None;
                    self.enqueue_current_and_prefetch();
                } else {
                    self.clock.pause();
                    self.solo_preview_cel = None;
                    self.solo_preview_path = Some(path.clone());
                    self.loader
                        .request_frame_and_prefetch(self.active_session, &[path], &[]);
                }
            }
            CheckerAction::ToggleSoloCelGroup {
                track_id,
                cel_number,
            } => {
                let target = (track_id, cel_number);
                if self.solo_preview_cel.as_ref() == Some(&target) {
                    self.solo_preview_cel = None;
                    self.last_requested_frame = None;
                    self.enqueue_current_and_prefetch();
                } else {
                    self.clock.pause();
                    self.solo_preview_path = None;
                    self.solo_preview_cel = Some(target);
                    self.enqueue_solo_cel_layers();
                }
            }
            CheckerAction::ToggleSoloTrack(track_id) => {
                if self.solo_track_id == Some(track_id) {
                    self.solo_track_id = None;
                } else {
                    self.clear_solo();
                    self.solo_track_id = Some(track_id);
                    self.active_track_id = Some(track_id);
                    self.selected_layer_zlo = None;
                }
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::ToggleOnionSkin => {
                self.onion_skin_enabled = !self.onion_skin_enabled;
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::ToggleRoleVisible(role) => {
                let norm = role.trim().to_ascii_lowercase();
                if !norm.is_empty() {
                    if !self.hidden_roles.remove(&norm) {
                        self.hidden_roles.insert(norm);
                    }
                    if self.solo_preview_cel.is_some() {
                        self.enqueue_solo_cel_layers();
                    } else {
                        self.last_requested_frame = None;
                        self.enqueue_current_and_prefetch();
                    }
                }
            }
            CheckerAction::ClearSoloPreview => {
                if self.clear_solo() {
                    self.last_requested_frame = None;
                    self.enqueue_current_and_prefetch();
                }
            }
            CheckerAction::ToggleFullSheetWindow => {
                self.show_full_sheet_window = !self.show_full_sheet_window;
            }
            CheckerAction::ToggleTimesheetVisible => {
                self.show_timesheet_overlay = !self.show_timesheet_overlay;
            }
            CheckerAction::SetTimesheetOpacity(opacity) => {
                self.timesheet_opacity = opacity.clamp(0.0, 1.0);
            }
            CheckerAction::ToggleCalibrationMode => {
                self.calibration_mode = !self.calibration_mode;
            }
            CheckerAction::AddMarginColumn { label, x0, x1 } => {
                let track_id = self
                    .cut
                    .as_ref()
                    .and_then(|c| c.track_by_name(&label).map(|t| t.track_id))
                    .or(self.active_track_id);
                self.layout.add_margin_column(label, track_id, x0, x1);
            }
            CheckerAction::MoveSheetColumn { id, delta_x } => {
                self.layout.move_column(id, delta_x);
            }
            CheckerAction::ResizeSheetColumn { id, x0, x1 } => {
                self.layout.resize_column(id, x0, x1);
            }
            CheckerAction::SwapSheetColumns { a, b } => {
                if a != b {
                    let idx_a = self.layout.columns.iter().position(|c| c.id == a);
                    let idx_b = self.layout.columns.iter().position(|c| c.id == b);
                    if let (Some(ia), Some(ib)) = (idx_a, idx_b) {
                        let (label_a, track_a) = (
                            self.layout.columns[ia].label.clone(),
                            self.layout.columns[ia].track_id,
                        );
                        let (label_b, track_b) = (
                            self.layout.columns[ib].label.clone(),
                            self.layout.columns[ib].track_id,
                        );
                        self.layout.columns[ia].label = label_b.clone();
                        self.layout.columns[ia].track_id = track_b;
                        self.layout.columns[ib].label = label_a.clone();
                        self.layout.columns[ib].track_id = track_a;
                        self.status_notice = Some(format!("列を入替: {label_a} ⇄ {label_b}"));
                    }
                }
            }
            CheckerAction::AssignColumnTrack {
                column_id,
                track_id,
            } => {
                if let Some(target_idx) = self.layout.columns.iter().position(|c| c.id == column_id)
                {
                    if let Some(tid) = track_id {
                        let existing_idx = self
                            .layout
                            .columns
                            .iter()
                            .position(|c| c.id != column_id && c.track_id == Some(tid));
                        if let Some(other_idx) = existing_idx {
                            let (label_t, track_t) = (
                                self.layout.columns[target_idx].label.clone(),
                                self.layout.columns[target_idx].track_id,
                            );
                            let (label_o, track_o) = (
                                self.layout.columns[other_idx].label.clone(),
                                self.layout.columns[other_idx].track_id,
                            );
                            self.layout.columns[target_idx].label = label_o.clone();
                            self.layout.columns[target_idx].track_id = track_o;
                            self.layout.columns[other_idx].label = label_t;
                            self.layout.columns[other_idx].track_id = track_t;
                            self.status_notice = Some(format!("列へ割当: {label_o}"));
                        } else {
                            let new_label = self
                                .cut
                                .as_ref()
                                .and_then(|c| c.tracks.iter().find(|t| t.track_id == tid))
                                .map(|t| t.display_label())
                                .unwrap_or_else(|| format!("T{}", tid.0));
                            self.layout.columns[target_idx].track_id = Some(tid);
                            self.layout.columns[target_idx].label = new_label.clone();
                            self.status_notice = Some(format!("列へ割当: {new_label}"));
                        }
                        self.active_track_id = Some(tid);
                    } else {
                        self.layout.columns[target_idx].track_id = None;
                    }
                }
            }

            CheckerAction::UpdateBlockRect { block_idx, rect } => {
                if let Some(slot) = self.layout.blocks.get_mut(block_idx) {
                    let clamped = rect.clamped();
                    if clamped.x0 + 0.05 < clamped.x1 && clamped.y0 + 0.05 < clamped.y1 {
                        *slot = clamped;
                    }
                }
            }
            CheckerAction::SelectActiveTrack(track_id) => {
                self.active_track_id = Some(track_id);
                self.selected_layer_zlo = None;
            }
            CheckerAction::SelectZloLayer(zlo_id) => {
                self.selected_layer_zlo = Some(zlo_id);
            }
            CheckerAction::JumpToCel {
                track_id,
                cel_number,
            } => {
                let matching_zlo = self.cut.as_ref().and_then(|c| {
                    c.zlo_items.iter().find(|z| {
                        matches!(z.placement, ZloPlacement::TimelineTrack(tid) if tid == track_id)
                    })
                });
                if let Some(zlo) = matching_zlo {
                    self.selected_layer_zlo = Some(zlo.id);
                } else {
                    self.active_track_id = Some(track_id);
                    self.selected_layer_zlo = None;
                }
                if let Some(target_frame) = self.find_timeline_frame_for_cel(
                    track_id,
                    &cel_number,
                    self.clock.current_frame,
                ) {
                    self.clear_solo();
                    self.clock.seek(target_frame);
                    self.scroll_to_frame_request = Some(target_frame);
                    self.last_requested_frame = None;
                    self.enqueue_current_and_prefetch();
                } else {
                    let label = self
                        .cut
                        .as_ref()
                        .and_then(|c| {
                            c.tracks
                                .iter()
                                .find(|t| t.track_id == track_id)
                                .map(|t| t.display_label())
                                .or_else(|| {
                                    c.zlo_items
                                        .iter()
                                        .find(|z| matches!(z.placement, ZloPlacement::TimelineTrack(tid) if tid == track_id))
                                        .map(|z| z.name.clone())
                                })
                        })
                        .unwrap_or_else(|| format!("Track {}", track_id.0));
                    self.status_notice =
                        Some(format!("{label} #{cel_number}: unplaced on timeline"));
                }
            }
            CheckerAction::ToggleTrackVisible(track_id) => {
                if !self.hidden_tracks.remove(&track_id) {
                    self.hidden_tracks.insert(track_id);
                }
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::TogglePathVisible(path) => {
                if !self.hidden_paths.remove(&path) {
                    self.hidden_paths.insert(path);
                }
                if self.solo_preview_cel.is_some() {
                    self.enqueue_solo_cel_layers();
                } else {
                    self.last_requested_frame = None;
                    self.enqueue_current_and_prefetch();
                }
            }
            CheckerAction::SetTrackOpacity { track_id, opacity } => {
                self.track_opacities
                    .insert(track_id, opacity.clamp(0.0, 1.0));
            }
            CheckerAction::SetCellMark {
                track_id,
                frame,
                mark,
            } => {
                self.clear_solo();
                self.timeline.set_mark(track_id, frame, mark);
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::ClearCellMark { track_id, frame } => {
                self.clear_solo();
                self.timeline.clear_mark(track_id, frame);
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::MoveCellMark {
                track_id,
                from_frame,
                to_frame,
            } => {
                self.clear_solo();
                if self.timeline.move_mark(track_id, from_frame, to_frame) {
                    self.last_requested_frame = None;
                    self.enqueue_current_and_prefetch();
                }
            }
            CheckerAction::ToggleZloVisible(zlo_id) => {
                if let Some(cut) = self.cut.as_mut() {
                    if let Some(item) = cut.zlo_items.iter_mut().find(|z| z.id == zlo_id) {
                        item.visible = !item.visible;
                        self.last_requested_frame = None;
                    }
                }
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::ToggleZloPlacement(zlo_id) => {
                self.toggle_zlo_placement(zlo_id);
            }
            CheckerAction::PlaceZloQuick(layer_id, placement) => {
                if let Some(cut) = self.cut.as_mut() {
                    cut.z_order.place_zlo_quick(layer_id, placement);
                }
            }
            CheckerAction::PlaceZloAboveTrack {
                layer_id,
                below_track,
            } => {
                if let Some(cut) = self.cut.as_mut() {
                    cut.z_order.place_above_track(layer_id, below_track);
                }
            }
            CheckerAction::MoveZLayer { from, to } => {
                if let Some(cut) = self.cut.as_mut() {
                    cut.z_order.move_layer(from, to);
                }
            }
            CheckerAction::SetTrackBlend(track_id, blend) => {
                self.track_blends.insert(track_id, blend);
            }
            CheckerAction::SetTrackTransform(track_id, transform) => {
                self.track_transforms.insert(track_id, transform);
            }
            CheckerAction::SetZloBlend(zlo_id, blend) => {
                if let Some(cut) = self.cut.as_mut() {
                    if let Some(item) = cut.zlo_items.iter_mut().find(|z| z.id == zlo_id) {
                        item.blend_mode = blend;
                    }
                }
            }
            CheckerAction::SetZloOpacity(zlo_id, opacity) => {
                if let Some(cut) = self.cut.as_mut() {
                    if let Some(item) = cut.zlo_items.iter_mut().find(|z| z.id == zlo_id) {
                        item.opacity = opacity.clamp(0.0, 1.0);
                    }
                }
            }
            CheckerAction::AddExtraBgOrBook(path) => {
                self.add_extra_bg_or_book(path);
            }
            CheckerAction::TogglePlayPause => {
                self.clear_solo();
                self.clock.toggle_play();
                self.last_tick = self.clock.playing.then(Instant::now);
            }
            CheckerAction::StepForward => {
                self.clear_solo();
                self.clock.pause();
                self.clock.step_forward();
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::StepBackward => {
                self.clear_solo();
                self.clock.pause();
                self.clock.step_backward();
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::SeekFrame(frame) => {
                self.clear_solo();
                self.clock.seek(frame);
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::PrevKeyframe => {
                self.clear_solo();
                if let Some(prev) = self.timeline.prev_keyframe(self.clock.current_frame) {
                    self.clock.seek(prev);
                    self.last_requested_frame = None;
                    self.enqueue_current_and_prefetch();
                }
            }
            CheckerAction::NextKeyframe => {
                self.clear_solo();
                if let Some(next) = self.timeline.next_keyframe(self.clock.current_frame) {
                    self.clock.seek(next);
                    self.last_requested_frame = None;
                    self.enqueue_current_and_prefetch();
                }
            }
            CheckerAction::SetFps(fps) => {
                self.clock.set_fps(fps);
            }
            CheckerAction::SetSpeedMultiplier(mult) => {
                self.clock.set_speed_multiplier(mult);
            }
            CheckerAction::SetLoopIn(frame) => {
                self.clock.set_loop_range(frame, self.clock.loop_out);
            }
            CheckerAction::SetLoopOut(frame) => {
                self.clock.set_loop_range(self.clock.loop_in, frame);
            }
            CheckerAction::ClearLoopRange => {
                self.clock.set_loop_range(None, None);
            }
            CheckerAction::SetCutLength(frames) => {
                let clamped = frames.max(1);
                self.clock.set_total_frames(clamped);
                self.timeline.total_frames = clamped;
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::ResetCutLength => {
                let full = self.layout.total_frames().max(1);
                self.clock.set_total_frames(full);
                self.timeline.total_frames = full;
                self.last_requested_frame = None;
                self.enqueue_current_and_prefetch();
            }
            CheckerAction::ResetView => {
                self.view.fit_to_window = true;
                self.view.zoom = 1.0;
                self.view.pan = [0.0, 0.0];
            }
            CheckerAction::SetActualSize => {
                self.view.fit_to_window = false;
                self.view.zoom = 1.0;
                self.view.pan = [0.0, 0.0];
            }
            CheckerAction::ZoomIn => {
                self.view.fit_to_window = false;
                self.view.zoom = (self.view.zoom * 1.25).clamp(0.05, 32.0);
            }
            CheckerAction::ZoomOut => {
                self.view.fit_to_window = false;
                self.view.zoom = (self.view.zoom / 1.25).clamp(0.05, 32.0);
            }
        }
    }

    fn collect_naming_preview_samples(&self) -> Vec<String> {
        let mut samples = Vec::new();
        let mut push_path = |path: &Path| {
            if samples.len() >= 12 {
                return;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                let owned = stem.to_owned();
                if !samples.contains(&owned) {
                    samples.push(owned);
                }
            }
        };
        if let Some(cut) = self.cut.as_ref() {
            for track in &cut.tracks {
                for cel_set in track.cel_sets.values() {
                    for layer in &cel_set.layers {
                        push_path(&layer.path);
                    }
                }
            }
            for zlo in &cut.zlo_items {
                for layer in &zlo.cel_set.layers {
                    push_path(&layer.path);
                }
            }
            for ts in &cut.timesheets {
                push_path(&ts.path);
            }
        }
        if samples.is_empty() {
            samples = vec![
                "AL_1".to_owned(),
                "AL_1a".to_owned(),
                "BG_1".to_owned(),
                "cut01_ts1".to_owned(),
            ];
        }
        samples
    }

    fn save_naming_editor(&mut self, ctx: Option<&Context>) {
        let Some(editor) = self.naming_editor.as_mut() else {
            return;
        };
        let trimmed_name = editor.preset_name.trim().to_owned();
        if trimmed_name.is_empty() {
            editor.validation_error = Some("Preset name cannot be empty.".to_owned());
            return;
        }
        let mut updated = self.active_preset.clone();
        updated.preset.name = trimmed_name;
        updated.naming = editor.to_naming_rules();
        if let Err(err) = updated.validate() {
            editor.validation_error = Some(err.to_string());
            return;
        }
        match self
            .preset_store
            .save_preset(&updated, PresetExportKind::StudioPack)
        {
            Ok(_) => {
                let saved_name = updated.preset.name.clone();
                self.naming_editor = None;
                self.apply_selected_preset(updated);
                self.refresh_preset_list();
                self.status_notice = Some(format!("Saved naming rules to preset '{saved_name}'"));
                if let Some(root) = self.cut.as_ref().map(|c| c.root_dir.clone()) {
                    self.open_cut_folder_with_options(root, ctx, false);
                }
            }
            Err(err) => {
                if let Some(ed) = self.naming_editor.as_mut() {
                    ed.validation_error = Some(format!("Save failed: {err}"));
                }
            }
        }
    }

    fn delete_saved_preset(&mut self, name: &str, ctx: Option<&Context>) {
        match self.preset_store.delete_preset(name) {
            Ok(true) => {
                self.refresh_preset_list();
                let was_active = self.active_preset.preset.name == name;
                let is_builtin = CheckerPreset::is_builtin_name(name);
                if self
                    .naming_editor
                    .as_ref()
                    .is_some_and(|e| e.preset_name.trim() == name)
                {
                    self.naming_editor = None;
                }
                if was_active {
                    let replacement = if is_builtin {
                        self.preset_store
                            .load_preset(name)
                            .unwrap_or_else(|_| self.preset_store.resolve_last_used())
                    } else {
                        self.preset_store.resolve_last_used()
                    };
                    self.apply_selected_preset(replacement);
                    if let Some(root) = self.cut.as_ref().map(|c| c.root_dir.clone()) {
                        self.open_cut_folder_with_options(root, ctx, false);
                    }
                }
                self.status_notice = Some(if is_builtin {
                    format!("Reset preset '{name}' to default")
                } else {
                    format!("Deleted preset '{name}'")
                });
            }
            Ok(false) => {
                self.status_notice = Some(format!("Preset '{name}' cannot be deleted"));
            }
            Err(err) => {
                self.status_notice = Some(format!("Failed to delete preset: {err}"));
            }
        }
    }

    fn save_calibrated_layout(&mut self) {
        self.active_preset.sheet_layout = SheetLayoutPreset {
            frames_per_block: self.layout.frames_per_block,
            blocks: self.layout.blocks.clone(),
            default_columns: self
                .layout
                .columns
                .iter()
                .filter(|c| !c.is_margin)
                .map(|c| c.label.clone())
                .collect(),
            default_camera_frame: self.active_preset.sheet_layout.default_camera_frame,
        };
        match self
            .preset_store
            .save_preset(&self.active_preset, PresetExportKind::StudioPack)
        {
            Ok(_) => {
                let _ = self
                    .preset_store
                    .set_last_used(&self.active_preset.preset.name);
                self.refresh_preset_list();
                self.status_notice = Some(format!(
                    "Saved calibration to preset '{}'",
                    self.active_preset.preset.name
                ));
            }
            Err(err) => {
                self.status_notice = Some(format!("Failed to save preset: {err}"));
            }
        }
    }

    /// Updates the virtual canvas size while translating any existing camera frame
    /// by the active [`AnchorMode`] delta so the frame stays pixel-locked to already
    /// displayed artwork when the first cel loads.
    fn update_canvas_size(&mut self, new_size: [f32; 2]) {
        let old_size = self.view.canvas_size;
        if (old_size[0] - new_size[0]).abs() < f32::EPSILON
            && (old_size[1] - new_size[1]).abs() < f32::EPSILON
        {
            return;
        }
        self.view.canvas_size = new_size;
        let (dx, dy) = anchor_delta(self.active_preset.preset.default_anchor, old_size, new_size);
        if let Some([x0, y0, x1, y1]) = self.view.camera_frame_rect {
            self.view.camera_frame_rect = Some([x0 + dx, y0 + dy, x1 + dx, y1 + dy]);
        }
    }

    /// Applies the active preset's saved standard-paper camera frame (if any) to the
    /// current view, translating by [`AnchorMode`] if the current canvas size differs.
    fn apply_default_camera_frame_from_preset(&mut self) {
        if let Some(frame) = self.active_preset.sheet_layout.default_camera_frame {
            if !self.canvas_size_locked_from_cel && self.image_dimensions.is_empty() {
                self.view.canvas_size = frame.ref_size();
                self.view.camera_frame_rect = Some(frame.rect());
            } else {
                let (dx, dy) = anchor_delta(
                    self.active_preset.preset.default_anchor,
                    frame.ref_size(),
                    self.view.canvas_size,
                );
                let [x0, y0, x1, y1] = frame.rect();
                self.view.camera_frame_rect = Some([x0 + dx, y0 + dy, x1 + dx, y1 + dy]);
            }
            self.view.show_camera_guide = true;
        } else {
            self.view.camera_frame_rect = None;
        }
    }

    fn save_camera_frame_to_preset(&mut self) {
        let Some(rect) = self.view.camera_frame_rect else {
            return;
        };
        let frame = CameraFramePreset::new(rect, self.view.canvas_size);
        self.active_preset.sheet_layout.default_camera_frame = Some(frame);
        match self
            .preset_store
            .save_preset(&self.active_preset, PresetExportKind::StudioPack)
        {
            Ok(_) => {
                let _ = self
                    .preset_store
                    .set_last_used(&self.active_preset.preset.name);
                self.refresh_preset_list();
                self.status_notice = Some(format!(
                    "Saved default frame to preset '{}'",
                    self.active_preset.preset.name
                ));
            }
            Err(err) => {
                self.status_notice = Some(format!("Failed to save preset: {err}"));
            }
        }
    }

    fn clear_default_camera_frame_from_preset(&mut self) {
        self.active_preset.sheet_layout.default_camera_frame = None;
        match self
            .preset_store
            .save_preset(&self.active_preset, PresetExportKind::StudioPack)
        {
            Ok(_) => {
                let _ = self
                    .preset_store
                    .set_last_used(&self.active_preset.preset.name);
                self.refresh_preset_list();
                self.status_notice = Some(format!(
                    "Cleared default frame from preset '{}'",
                    self.active_preset.preset.name
                ));
            }
            Err(err) => {
                self.status_notice = Some(format!("Failed to save preset: {err}"));
            }
        }
    }

    fn toggle_zlo_placement(&mut self, zlo_id: ZloId) {
        let Some(cut) = self.cut.as_mut() else {
            return;
        };
        let Some(item) = cut.zlo_items.iter_mut().find(|z| z.id == zlo_id) else {
            return;
        };
        match item.placement {
            ZloPlacement::PinnedFullLength => {
                let next_tid = TrackId(
                    cut.tracks
                        .iter()
                        .map(|t| t.track_id.0 + 1)
                        .chain(self.timeline.tracks.keys().map(|k| k.0 + 1))
                        .max()
                        .unwrap_or(100),
                );
                item.placement = ZloPlacement::TimelineTrack(next_tid);
                let name = item.name.clone();
                let old_z = ZLayerId::ZloPinned(zlo_id);
                let new_z = ZLayerId::ZloTrack(zlo_id, next_tid);
                replace_z_entry(&mut cut.z_order, old_z, new_z);
                // Initialize frame 0 so the expanded zLO stays visible immediately.
                self.timeline.set_mark(
                    next_tid,
                    0,
                    anime_checker::CellMark::Cel(CelNumber::plain(1)),
                );
                self.layout
                    .add_margin_column(name, Some(next_tid), 1.02, 1.16);
                self.last_requested_frame = None;
            }
            ZloPlacement::TimelineTrack(tid) => {
                item.placement = ZloPlacement::PinnedFullLength;
                let old_z = ZLayerId::ZloTrack(zlo_id, tid);
                let new_z = ZLayerId::ZloPinned(zlo_id);
                replace_z_entry(&mut cut.z_order, old_z, new_z);
                self.layout.columns.retain(|c| c.track_id != Some(tid));
                self.last_requested_frame = None;
            }
        }
    }

    /// Returns the sorted natural-order cel numbers available for `track_id`.
    pub fn available_numbers_for_track(&self, track_id: TrackId) -> Vec<CelNumber> {
        if let Some(cut) = self.cut.as_ref() {
            if let Some(track) = cut.tracks.iter().find(|t| t.track_id == track_id) {
                return track.sorted_numbers();
            }
            if cut
                .zlo_items
                .iter()
                .any(|z| matches!(z.placement, ZloPlacement::TimelineTrack(tid) if tid == track_id))
            {
                return vec![CelNumber::plain(1)];
            }
        }
        Vec::new()
    }

    pub fn apply_selected_preset(&mut self, preset: CheckerPreset) {
        let _ = self.preset_store.set_last_used(&preset.preset.name);
        let pages = self.cut.as_ref().map_or(1, |c| c.timesheets.len().max(1));
        let mut layout = TimesheetLayout::from_preset(&preset.sheet_layout, pages);
        if let Some(cut) = self.cut.as_ref() {
            bind_layout_columns_to_cut(&mut layout, cut);
        }
        self.layout = layout;
        let total_frames = self.layout.total_frames().max(1);
        self.timeline.total_frames = total_frames;
        self.clock.total_frames = total_frames;
        self.active_preset = preset;
        self.apply_default_camera_frame_from_preset();
    }

    pub fn refresh_preset_list(&mut self) {
        if let Ok(list) = self.preset_store.list_presets() {
            self.available_presets = list;
        }
        self.saved_preset_names = self.preset_store.list_saved_preset_names();
    }

    /// Exports the active cut's timeline, layout columns, Z-order, visibility/blend/opacity,
    /// hidden relative paths, hidden correction roles, camera frame, and playback settings
    /// into a portable `.stanish-sheet.json` project document.
    pub fn export_project(&self) -> Option<CheckerProjectFile> {
        let cut = self.cut.as_ref()?;

        let track_name_for_id = |tid: TrackId| -> Option<String> {
            cut.tracks
                .iter()
                .find(|tr| tr.track_id == tid)
                .map(|tr| tr.cel_name.clone())
                .or_else(|| {
                    cut.zlo_items
                        .iter()
                        .find(|z| {
                            matches!(z.placement, ZloPlacement::TimelineTrack(ztid) if ztid == tid)
                        })
                        .map(|z| z.name.clone())
                })
        };

        let columns: Vec<SavedSheetColumn> = self
            .layout
            .columns
            .iter()
            .map(|c| SavedSheetColumn {
                label: c.label.clone(),
                bound_cel_name: c.track_id.and_then(&track_name_for_id),
                x0: c.x0,
                x1: c.x1,
                is_margin: c.is_margin,
            })
            .collect();

        let mut tracks = BTreeMap::new();
        for track in &cut.tracks {
            let marks = self
                .timeline
                .tracks
                .get(&track.track_id)
                .map(|t| t.marks.clone())
                .unwrap_or_default();
            let blend_mode = self
                .track_blends
                .get(&track.track_id)
                .copied()
                .unwrap_or(track.default_blend);
            let opacity = self
                .track_opacities
                .get(&track.track_id)
                .copied()
                .unwrap_or(1.0)
                .clamp(0.0, 1.0);
            let transform = self
                .track_transforms
                .get(&track.track_id)
                .copied()
                .unwrap_or_default();
            let hidden = self.hidden_tracks.contains(&track.track_id);
            tracks.insert(
                track.cel_name.clone(),
                SavedTrackState {
                    marks,
                    blend_mode,
                    opacity,
                    transform,
                    hidden,
                },
            );
        }

        let mut zlo_items = BTreeMap::new();
        for zlo in &cut.zlo_items {
            let timeline_marks = match zlo.placement {
                ZloPlacement::PinnedFullLength => None,
                ZloPlacement::TimelineTrack(tid) => Some(
                    self.timeline
                        .tracks
                        .get(&tid)
                        .map(|t| t.marks.clone())
                        .unwrap_or_default(),
                ),
            };
            zlo_items.insert(
                zlo.name.clone(),
                SavedZloState {
                    visible: zlo.visible,
                    blend_mode: zlo.blend_mode,
                    opacity: zlo.opacity.clamp(0.0, 1.0),
                    timeline_marks,
                },
            );
        }

        let mut z_order = Vec::with_capacity(cut.z_order.layers().len());
        for z_entry in cut.z_order.layers() {
            match *z_entry {
                ZLayerId::CelTrack(tid) => {
                    if let Some(tr) = cut.tracks.iter().find(|t| t.track_id == tid) {
                        z_order.push(SavedZLayerKey::Cel(tr.cel_name.clone()));
                    }
                }
                ZLayerId::ZloPinned(zid) | ZLayerId::ZloTrack(zid, _) => {
                    if let Some(zlo) = cut.zlo_items.iter().find(|z| z.id == zid) {
                        z_order.push(SavedZLayerKey::Zlo(zlo.name.clone()));
                    }
                }
            }
        }

        let mut hidden_relative_paths: Vec<String> = self
            .hidden_paths
            .iter()
            .filter_map(|abs| normalize_relative_path(&cut.root_dir, abs))
            .collect();
        hidden_relative_paths.sort();
        hidden_relative_paths.dedup();

        let mut hidden_roles: Vec<String> = self.hidden_roles.iter().cloned().collect();
        hidden_roles.sort();

        Some(CheckerProjectFile {
            schema_version: PROJECT_SCHEMA_VERSION,
            preset_name: self.active_preset.preset.name.clone(),
            anchor: self.active_preset.preset.default_anchor,
            fps_num: self.clock.fps.num,
            fps_den: self.clock.fps.den,
            speed_multiplier: self.clock.speed_multiplier,
            total_frames: Some(self.clock.total_frames),
            loop_in: self.clock.loop_in,
            loop_out: self.clock.loop_out,
            camera_frame_rect: self.view.camera_frame_rect,
            show_camera_guide: self.view.show_camera_guide,
            frame_overlay_opacity: self.view.frame_overlay_opacity,
            canvas_size: self.view.canvas_size,
            columns,
            tracks,
            zlo_items,
            z_order,
            hidden_relative_paths,
            hidden_roles,
        })
    }

    /// Restores a validated [`CheckerProjectFile`] onto the currently loaded cut folder,
    /// matching tracks by `cel_name` and `LO / BG / BOOK` items by `name`.
    pub fn import_project(
        &mut self,
        project: CheckerProjectFile,
    ) -> std::result::Result<(), String> {
        project.validate().map_err(|err| err.to_string())?;
        if self.cut.is_none() {
            return Err("Open a cut folder before loading a .stanish-sheet.json project.".into());
        }

        self.active_preset.preset.default_anchor = project.anchor;
        self.clock.set_fps(RationalFps {
            num: project.fps_num,
            den: project.fps_den,
        });
        self.clock.set_speed_multiplier(project.speed_multiplier);
        self.view.canvas_size = project.canvas_size;
        self.view.camera_frame_rect = project.camera_frame_rect;
        self.view.show_camera_guide = project.show_camera_guide;
        self.view.frame_overlay_opacity = project.frame_overlay_opacity.clamp(0.0, 1.0);
        self.clear_solo();
        self.solo_track_id = None;

        self.hidden_roles = project
            .hidden_roles
            .iter()
            .map(|r| r.trim().to_ascii_lowercase())
            .filter(|r| !r.is_empty())
            .collect();

        let total_frames = self.layout.total_frames().max(1);
        self.timeline = XSheetTimeline::new(total_frames);
        self.hidden_tracks.clear();
        self.hidden_paths.clear();

        let cut = self.cut.as_mut().expect("cut checked above");

        // Build lookup map of normalized relative path -> exact discovered PathBuf in `cut`.
        let mut rel_to_cut_path: HashMap<String, PathBuf> = HashMap::new();
        for tr in &cut.tracks {
            for cel_set in tr.cel_sets.values() {
                for layer in &cel_set.layers {
                    if let Some(rel) = normalize_relative_path(&cut.root_dir, &layer.path) {
                        rel_to_cut_path.insert(rel.to_ascii_lowercase(), layer.path.clone());
                    }
                }
            }
        }
        for zlo in &cut.zlo_items {
            for layer in &zlo.cel_set.layers {
                if let Some(rel) = normalize_relative_path(&cut.root_dir, &layer.path) {
                    rel_to_cut_path.insert(rel.to_ascii_lowercase(), layer.path.clone());
                }
            }
        }
        for rel in &project.hidden_relative_paths {
            let key = rel.replace('\\', "/").to_ascii_lowercase();
            if let Some(exact) = rel_to_cut_path.get(&key) {
                self.hidden_paths.insert(exact.clone());
            } else if let Some(resolved) = resolve_relative_path(&cut.root_dir, rel) {
                self.hidden_paths.insert(resolved);
            }
        }

        // Restore per-track state by stable `cel_name`.
        for track in &cut.tracks {
            let saved = project.tracks.get(&track.cel_name).or_else(|| {
                project
                    .tracks
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&track.cel_name))
                    .map(|(_, v)| v)
            });
            if let Some(state) = saved {
                for (&frame, mark) in &state.marks {
                    self.timeline.set_mark(track.track_id, frame, mark.clone());
                }
                self.track_blends.insert(track.track_id, state.blend_mode);
                self.track_opacities
                    .insert(track.track_id, state.opacity.clamp(0.0, 1.0));
                self.track_transforms
                    .insert(track.track_id, state.transform);
                if state.hidden {
                    self.hidden_tracks.insert(track.track_id);
                }
            }
        }

        // Restore per-LO/BG/BOOK state by stable `zlo.name`.
        let mut next_zlo_tid = cut
            .tracks
            .iter()
            .map(|t| t.track_id.0.saturating_add(1))
            .max()
            .unwrap_or(100)
            .max(100);
        for zlo in &mut cut.zlo_items {
            let saved = project.zlo_items.get(&zlo.name).or_else(|| {
                project
                    .zlo_items
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(&zlo.name))
                    .map(|(_, v)| v)
            });
            if let Some(state) = saved {
                zlo.visible = state.visible;
                zlo.blend_mode = state.blend_mode;
                zlo.opacity = state.opacity.clamp(0.0, 1.0);
                if let Some(marks) = &state.timeline_marks {
                    let tid = TrackId(next_zlo_tid);
                    next_zlo_tid = next_zlo_tid.saturating_add(1);
                    zlo.placement = ZloPlacement::TimelineTrack(tid);
                    for (&frame, mark) in marks {
                        self.timeline.set_mark(tid, frame, mark.clone());
                    }
                } else {
                    zlo.placement = ZloPlacement::PinnedFullLength;
                }
            }
        }

        // Reconstruct unified Z-order from stable names, preserving any newly discovered items.
        if !project.z_order.is_empty() {
            let mut restored_z = Vec::with_capacity(cut.tracks.len() + cut.zlo_items.len());
            for key in &project.z_order {
                match key {
                    SavedZLayerKey::Cel(name) => {
                        if let Some(tr) = cut.track_by_name(name) {
                            let id = ZLayerId::CelTrack(tr.track_id);
                            if !restored_z.contains(&id) {
                                restored_z.push(id);
                            }
                        }
                    }
                    SavedZLayerKey::Zlo(name) => {
                        if let Some(zlo) = cut.zlo_by_name(name) {
                            let id = match zlo.placement {
                                ZloPlacement::PinnedFullLength => ZLayerId::ZloPinned(zlo.id),
                                ZloPlacement::TimelineTrack(tid) => ZLayerId::ZloTrack(zlo.id, tid),
                            };
                            if !restored_z.contains(&id) {
                                restored_z.push(id);
                            }
                        }
                    }
                }
            }
            for tr in &cut.tracks {
                let id = ZLayerId::CelTrack(tr.track_id);
                if !restored_z.contains(&id) {
                    restored_z.push(id);
                }
            }
            for zlo in &cut.zlo_items {
                let id = match zlo.placement {
                    ZloPlacement::PinnedFullLength => ZLayerId::ZloPinned(zlo.id),
                    ZloPlacement::TimelineTrack(tid) => ZLayerId::ZloTrack(zlo.id, tid),
                };
                if !restored_z.contains(&id) {
                    restored_z.push(id);
                }
            }
            cut.z_order = anime_checker::LayerZOrder::new(restored_z);
        }

        // Restore sheet columns (including reordered standard columns and margin columns).
        if !project.columns.is_empty() {
            let mut new_cols = Vec::with_capacity(project.columns.len());
            for (idx, saved_col) in project.columns.iter().enumerate() {
                let track_id = saved_col.bound_cel_name.as_deref().and_then(|name| {
                    cut.track_by_name(name).map(|t| t.track_id).or_else(|| {
                        cut.zlo_by_name(name).and_then(|z| match z.placement {
                            ZloPlacement::TimelineTrack(tid) => Some(tid),
                            ZloPlacement::PinnedFullLength => None,
                        })
                    })
                });
                new_cols.push(SheetColumn {
                    id: ColumnId(idx as u32),
                    label: saved_col.label.clone(),
                    track_id,
                    x0: saved_col.x0,
                    x1: saved_col.x1,
                    is_margin: saved_col.is_margin,
                });
            }
            self.layout.replace_columns(new_cols);
        }

        let restored_total = project.total_frames.map(|f| f.max(1)).unwrap_or_else(|| {
            self.timeline
                .total_frames
                .max(self.layout.total_frames())
                .max(1)
        });
        self.timeline.total_frames = restored_total;
        self.clock.set_total_frames(restored_total);
        self.clock.set_loop_range(project.loop_in, project.loop_out);
        self.last_presented_layers.clear();
        self.current_frame_ready = true;
        self.last_requested_frame = None;
        self.enqueue_current_and_prefetch();
        Ok(())
    }

    /// Saves the current session state to a `.stanish-sheet.json` file on disk.
    pub fn save_project_to_path(&mut self, path: &Path) {
        let Some(project) = self.export_project() else {
            self.status_notice = Some("Open a cut folder before saving a sheet project.".into());
            return;
        };
        match project.save_to_file(path) {
            Ok(()) => {
                self.status_notice = Some(format!(
                    "Saved sheet: {}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("project")
                ));
            }
            Err(err) => {
                self.status_notice = Some(format!("Sheet save failed: {err}"));
            }
        }
    }

    /// Loads and restores a `.stanish-sheet.json` project file from disk.
    /// If no cut is open yet or the sheet lives in another cut folder, automatically
    /// opens its parent cut folder in the background and restores the sheet on completion.
    pub fn load_project_from_path(&mut self, path: &Path, ctx: Option<&Context>) {
        let project = match CheckerProjectFile::load_from_file(path) {
            Ok(p) => p,
            Err(err) => {
                self.status_notice = Some(format!("Sheet load failed: {err}"));
                return;
            }
        };
        self.refresh_preset_list();
        let matched_preset = self
            .preset_store
            .load_preset(&project.preset_name)
            .ok()
            .or_else(|| {
                self.available_presets
                    .iter()
                    .find(|p| p.preset.name == project.preset_name)
                    .cloned()
            });
        let needs_preset_switch = matched_preset
            .as_ref()
            .is_some_and(|p| p.preset.name != self.active_preset.preset.name);

        let parent_dir = path.parent().filter(|p| p.is_dir());
        let same_cut_loaded = match (self.cut.as_ref(), parent_dir) {
            (Some(cut), Some(parent)) => {
                cut.root_dir == parent
                    || std::fs::canonicalize(&cut.root_dir)
                        .ok()
                        .zip(std::fs::canonicalize(parent).ok())
                        .is_some_and(|(a, b)| a == b)
            }
            (Some(_), None) => true,
            (None, _) => false,
        };
        if same_cut_loaded && !needs_preset_switch {
            match self.import_project(project) {
                Ok(()) => {
                    self.status_notice = Some(format!(
                        "Loaded sheet: {}",
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("project")
                    ));
                }
                Err(err) => {
                    self.status_notice = Some(format!("Sheet restore failed: {err}"));
                }
            }
            return;
        }
        let cut_dir = if same_cut_loaded {
            self.cut.as_ref().map(|c| c.root_dir.clone())
        } else {
            parent_dir.map(Path::to_path_buf)
        };
        let Some(cut_dir) = cut_dir else {
            self.status_notice = Some(
                "Could not locate parent cut folder for this .stanish-sheet.json file.".into(),
            );
            return;
        };
        let has_saved_preset = matched_preset.is_some();
        if let Some(matched) = matched_preset {
            self.apply_selected_preset(matched);
        }
        self.open_cut_folder_with_options(cut_dir, ctx, !has_saved_preset);
        self.pending_project_load = Some((path.to_path_buf(), project));
    }

    /// Builds a spec-compliant XDTS v5 document from the active cut's cel tracks
    /// (ordered bottom-to-top in Z-order per XDTS spec) and current cut length.
    pub fn export_xdts(&self) -> Option<XdtsDocument> {
        let cut = self.cut.as_ref()?;
        let cut_name = cut
            .root_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("cut");
        let mut ordered_tids = Vec::with_capacity(cut.tracks.len());
        for z in cut.z_order.layers() {
            if let ZLayerId::CelTrack(tid) = *z {
                if cut.tracks.iter().any(|tr| tr.track_id == tid) && !ordered_tids.contains(&tid) {
                    ordered_tids.push(tid);
                }
            }
        }
        for tr in &cut.tracks {
            if !ordered_tids.contains(&tr.track_id) {
                ordered_tids.push(tr.track_id);
            }
        }
        let ordered_tracks: Vec<(&str, Option<&anime_checker::TimelineTrack>)> = ordered_tids
            .iter()
            .filter_map(|&tid| {
                let tr = cut.tracks.iter().find(|t| t.track_id == tid)?;
                Some((tr.cel_name.as_str(), self.timeline.tracks.get(&tid)))
            })
            .collect();
        Some(build_xdts_document(
            cut_name,
            self.clock.total_frames,
            &ordered_tracks,
        ))
    }

    /// Writes the active cut's timeline to an official `.xdts` file on disk.
    pub fn export_xdts_to_path(&mut self, path: &Path) {
        let Some(doc) = self.export_xdts() else {
            self.status_notice = Some("Open a cut folder before exporting XDTS.".into());
            return;
        };
        match doc.save_to_file(path) {
            Ok(()) => {
                self.status_notice = Some(format!(
                    "Exported XDTS: {}",
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("timesheet.xdts")
                ));
            }
            Err(err) => {
                self.status_notice = Some(format!("XDTS export failed: {err}"));
            }
        }
    }

    /// Returns all tracks in the loaded cut that can receive imported XDTS marks
    /// (all cel tracks plus any `zLO` items currently placed as timeline tracks).
    pub fn cut_mappable_tracks(&self) -> Vec<(TrackId, String)> {
        let Some(cut) = self.cut.as_ref() else {
            return Vec::new();
        };
        let mut tracks: Vec<(TrackId, String)> = cut
            .tracks
            .iter()
            .map(|tr| (tr.track_id, tr.display_label()))
            .collect();
        for zlo in &cut.zlo_items {
            if let ZloPlacement::TimelineTrack(tid) = zlo.placement {
                tracks.push((tid, zlo.name.clone()));
            }
        }
        tracks
    }

    /// Parses an `.xdts` file and opens the track-mapping confirmation modal so the user
    /// can review or adjust how each XDTS cell column maps onto the loaded cut's tracks.
    pub fn open_xdts_import_from_path(&mut self, path: &Path) {
        if self.cut.is_none() {
            self.status_notice = Some("Open a cut folder before importing XDTS.".into());
            return;
        }
        let parsed = match parse_xdts_file(path) {
            Ok(p) => p,
            Err(err) => {
                self.status_notice = Some(format!("XDTS load failed: {err}"));
                return;
            }
        };
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("timesheet.xdts")
            .to_owned();
        let cut_tracks = self.cut_mappable_tracks();
        let track_mappings = parsed
            .tables
            .first()
            .map(|tt| suggest_xdts_track_mapping(&tt.tracks, &cut_tracks))
            .unwrap_or_default();
        self.pending_xdts_import = Some(PendingXdtsImport {
            file_name,
            parsed,
            selected_table_idx: 0,
            track_mappings,
            apply_duration: true,
            clear_existing: true,
        });
    }

    /// Applies the user-confirmed [`PendingXdtsImport`] track mapping onto the active timeline.
    pub fn apply_pending_xdts_import(&mut self) {
        let Some(pending) = self.pending_xdts_import.take() else {
            return;
        };
        let Some(table) = pending.parsed.tables.get(pending.selected_table_idx) else {
            return;
        };

        self.clear_solo();
        if pending.clear_existing {
            self.timeline.tracks.clear();
        }

        let mut mapped_tracks = 0usize;
        let mut applied_marks = 0usize;
        for (xdts_track, target_tid) in table.tracks.iter().zip(pending.track_mappings.iter()) {
            let Some(tid) = *target_tid else {
                continue;
            };
            mapped_tracks += 1;
            for (&frame, mark) in &xdts_track.marks {
                self.timeline.set_mark(tid, frame, mark.clone());
                applied_marks += 1;
            }
        }

        if pending.apply_duration {
            let dur = table.duration.max(1);
            let frames_per_page = (self.layout.blocks.len().max(1) as u32)
                .saturating_mul(self.layout.frames_per_block.max(1));
            if frames_per_page > 0 {
                let needed_pages = dur.div_ceil(frames_per_page) as usize;
                if needed_pages > self.layout.page_count {
                    self.layout.page_count = needed_pages;
                }
            }
            self.timeline.total_frames = dur;
            self.clock.set_total_frames(dur);
        }

        self.last_presented_layers.clear();
        self.current_frame_ready = true;
        self.last_requested_frame = None;
        self.enqueue_current_and_prefetch();
        self.status_notice = Some(format!(
            "Imported XDTS: {} ({mapped_tracks} tracks, {applied_marks} marks)",
            pending.file_name
        ));
    }

    /// Releases all CPU LRU caches, egui textures, and GPU `wgpu` textures immediately
    /// when exiting Anime Checker Mode (AGENTS.md invariants #1, #5).
    pub fn release_resources(&mut self, wgpu_render_state: Option<&RenderState>) {
        self.clock.pause();
        self.last_tick = None;
        self.parse_rx = None;
        self.parse_in_flight = false;
        self.pending_project_load = None;
        self.pending_xdts_import = None;
        self.naming_editor = None;
        let _ = self.next_session();
        self.loader.clear_cache();
        self.timesheet_textures.clear();
        self.fallback_textures.clear();
        self.image_dimensions.clear();
        self.last_presented_layers.clear();
        self.current_frame_ready = true;
        self.last_requested_frame = None;
        if let Some(rs) = wgpu_render_state {
            release_checker_gpu_resources(rs);
        }
    }
}

fn anchor_delta(anchor: AnchorMode, old_size: [f32; 2], new_size: [f32; 2]) -> (f32, f32) {
    match anchor {
        AnchorMode::Center => (
            (new_size[0] - old_size[0]) * 0.5,
            (new_size[1] - old_size[1]) * 0.5,
        ),
        AnchorMode::TopCenter => ((new_size[0] - old_size[0]) * 0.5, 0.0),
        AnchorMode::TopLeft => (0.0, 0.0),
    }
}

fn replace_z_entry(z_order: &mut anime_checker::LayerZOrder, old_id: ZLayerId, new_id: ZLayerId) {
    let mut list = z_order.layers().to_vec();
    if let Some(pos) = list.iter().position(|id| *id == old_id) {
        list[pos] = new_id;
    } else {
        list.push(new_id);
    }
    *z_order = anime_checker::LayerZOrder::new(list);
}

fn is_stale_combined_column(col: &anime_checker::SheetColumn, cut: &ParsedCut) -> bool {
    if col.is_margin || col.track_id.is_some() {
        return false;
    }
    let label = col.label.trim();
    if label.len() < 2 || !label.chars().all(|c| c.is_ascii_uppercase()) {
        return false;
    }
    label.chars().any(|ch| {
        let mut buf = [0u8; 4];
        let single = ch.encode_utf8(&mut buf);
        cut.track_by_name(single).is_some()
    })
}

fn bind_layout_columns_to_cut(layout: &mut TimesheetLayout, cut: &ParsedCut) {
    // Bind existing columns to discovered cel tracks by case-insensitive label match.
    for col in &mut layout.columns {
        if let Some(track) = cut.track_by_name(&col.label) {
            col.track_id = Some(track.track_id);
        }
    }
    // Remove stale unbound combined cel columns (e.g. "ABC", "DE") left in older
    // saved presets when any of their constituent single-letter tracks exist.
    layout
        .columns
        .retain(|col| !is_stale_combined_column(col, cut));
    // Any discovered track not present in default_columns gets appended cleanly.
    for track in &cut.tracks {
        let already_bound = layout
            .columns
            .iter()
            .any(|c| c.track_id == Some(track.track_id));
        if !already_bound {
            let col_idx = layout.columns.len();
            let total = (col_idx + 1).max(1) as f32;
            let x0 = (col_idx as f32) / total;
            let x1 = 1.0_f32;
            let id = layout.add_margin_column(track.display_label(), Some(track.track_id), x0, x1);
            if let Some(col) = layout.columns.iter_mut().find(|c| c.id == id) {
                col.is_margin = false;
            }
        }
    }
    rebalance_standard_columns(layout);
}

fn rebalance_standard_columns(layout: &mut TimesheetLayout) {
    let std_indices: Vec<usize> = layout
        .columns
        .iter()
        .enumerate()
        .filter_map(|(i, c)| (!c.is_margin).then_some(i))
        .collect();
    let count = std_indices.len().max(1) as f32;
    for (slot, col_idx) in std_indices.into_iter().enumerate() {
        layout.columns[col_idx].x0 = slot as f32 / count;
        layout.columns[col_idx].x1 = (slot + 1) as f32 / count;
    }
}

fn pixel_buffer_to_color_image(buf: &PixelBuffer) -> ColorImage {
    ColorImage::from_rgba_unmultiplied([buf.width as usize, buf.height as usize], &buf.rgba8)
}

fn is_preset_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(PRESET_FILE_EXTENSION))
}

fn is_project_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.ends_with(PROJECT_FILE_EXTENSION))
}

fn is_xdts_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| name.to_ascii_lowercase().ends_with(XDTS_FILE_EXTENSION))
}

fn is_supported_extra_image(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ["png", "jpg", "jpeg", "tga", "psd"]
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use anime_checker::{CellMark, PresetExportKind};
    use tempfile::TempDir;
    use viewer_core::config::HardwareProfilePref;

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, b"").unwrap();
    }

    #[test]
    fn session_auto_applies_last_used_preset_stamps_steps_and_releases() {
        let presets_dir = TempDir::new().unwrap();
        let store = PresetStore::new(presets_dir.path());
        let mut custom = CheckerPreset::default_lo_genga_3sec();
        custom.preset.name = "MyStudio_3sec".into();
        store
            .save_preset(&custom, PresetExportKind::StudioPack)
            .unwrap();
        store.set_last_used("MyStudio_3sec").unwrap();

        // 1. Last-Used preset is automatically applied on session creation.
        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );
        assert_eq!(session.active_preset.preset.name, "MyStudio_3sec");
        assert_eq!(session.layout.total_frames(), 72);

        // 2. Apply parsed LO cut folder headlessly.
        let cut_dir = TempDir::new().unwrap();
        touch(&cut_dir.path().join("AL_1.png"));
        touch(&cut_dir.path().join("AL_1a.png"));
        touch(&cut_dir.path().join("AL_2.png"));
        touch(&cut_dir.path().join("BG_1.png"));
        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        session.apply_parsed_cut(cut);

        let track_a = session.active_track_id.expect("track A selected");
        assert!(session.show_guide_panel);
        assert_eq!(session.left_panel_tab, LeftPanelTab::Assets);

        // Seeking / selecting tracks (left-click scrub) never mutates timeline marks.
        session.apply_action(CheckerAction::SelectActiveTrack(track_a), None);
        session.apply_action(CheckerAction::SeekFrame(10), None);
        assert_eq!(session.clock.current_frame, 10);
        assert!(session.timeline.tracks.is_empty());
        session.apply_action(CheckerAction::SeekFrame(0), None);

        // Right-click placement: 1 -> frame 0, 1a -> frame 2, 2 -> frame 4, Blank -> frame 6
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 2,
                mark: CellMark::Cel(CelNumber::new(1, Some("a"))),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 4,
                mark: CellMark::Cel(CelNumber::plain(2)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 6,
                mark: CellMark::Blank,
            },
            None,
        );

        // 3. Verify visible layers per frame (pinned BG_1 at bottom + track A on top).
        let f0 = session.visible_layers_for_frame(0);
        assert_eq!(f0.len(), 2);
        assert!(f0[0].path.ends_with("BG_1.png"));
        assert!(f0[1].path.ends_with("AL_1.png"));

        // Solo preview shows only the selected file, toggles off on re-click,
        // and exits automatically on timeline seek or ClearSoloPreview (Esc).
        let solo_target = cut_dir.path().join("AL_2.png");
        session.apply_action(CheckerAction::ToggleSoloPreview(solo_target.clone()), None);
        assert_eq!(session.solo_preview_path.as_ref(), Some(&solo_target));
        let solo_layers = session.current_draw_layers();
        assert_eq!(solo_layers.len(), 1);
        assert_eq!(solo_layers[0].path, solo_target);
        // Re-click clears solo preview
        session.apply_action(CheckerAction::ToggleSoloPreview(solo_target.clone()), None);
        assert!(session.solo_preview_path.is_none());
        // Seek also clears solo preview automatically
        session.apply_action(CheckerAction::ToggleSoloPreview(solo_target.clone()), None);
        session.apply_action(CheckerAction::SeekFrame(0), None);
        assert!(session.solo_preview_path.is_none());
        // ClearSoloPreview (Esc) clears solo preview
        session.apply_action(CheckerAction::ToggleSoloPreview(solo_target), None);
        session.apply_action(CheckerAction::ClearSoloPreview, None);
        assert!(session.solo_preview_path.is_none());

        // Step forward to frame 2 -> BG_1.png (bottom) + AL_1a.png (top)
        session.apply_action(CheckerAction::StepForward, None);
        session.apply_action(CheckerAction::StepForward, None);
        assert_eq!(session.clock.current_frame, 2);
        let f2 = session.visible_layers_for_frame(session.clock.current_frame);
        assert!(f2[0].path.ends_with("BG_1.png"));
        assert!(f2[1].path.ends_with("AL_1a.png"));

        // Frame 6 has Blank cel -> only pinned BG_1 remains visible
        let f6 = session.visible_layers_for_frame(6);
        assert_eq!(f6.len(), 1);
        assert!(f6[0].path.ends_with("BG_1.png"));

        // Clearing Blank at frame 6 immediately restores hold from frame 4 (AL_2.png)
        session.apply_action(
            CheckerAction::ClearCellMark {
                track_id: track_a,
                frame: 6,
            },
            None,
        );
        let f6_restored = session.visible_layers_for_frame(6);
        assert_eq!(f6_restored.len(), 2);
        assert!(f6_restored[0].path.ends_with("BG_1.png"));
        assert!(f6_restored[1].path.ends_with("AL_2.png"));
        assert!((session.xsheet_zoom - 1.0).abs() < f32::EPSILON);

        // 4. Resource release pauses playback, invalidates session, clears caches.
        let prev_session = session.active_session();
        session.apply_action(CheckerAction::TogglePlayPause, None);
        assert!(session.clock.playing);
        session.release_resources(None);
        assert!(!session.clock.playing);
        assert_ne!(session.active_session(), prev_session);
        assert!(session.timesheet_textures.is_empty());
        assert!(session.fallback_textures.is_empty());
        assert!(session.image_dimensions.is_empty());

        // 5. Paused & idle session requests zero repaints (AGENTS.md invariant #1).
        session.cut = None;
        assert!(session.tick_and_poll(Instant::now(), None, None).is_none());
    }

    #[test]
    fn apply_parsed_cut_prunes_stale_unbound_combined_columns_like_abc() {
        let presets_dir = TempDir::new().unwrap();
        let store = PresetStore::new(presets_dir.path());
        let mut legacy = CheckerPreset::default_lo_genga_6sec();
        legacy.preset.name = "LegacyCombinedCols".into();
        legacy.naming.roles = vec!["e".into()];
        legacy.sheet_layout.default_columns = vec![
            "A".into(),
            "ABC".into(),
            "B".into(),
            "C".into(),
            "DE".into(),
            "D".into(),
        ];
        store
            .save_preset(&legacy, PresetExportKind::StudioPack)
            .unwrap();
        store.set_last_used("LegacyCombinedCols").unwrap();

        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );

        let cut_dir = TempDir::new().unwrap();
        touch(&cut_dir.path().join("ABCL_1e.png"));
        touch(&cut_dir.path().join("AL_1.png"));
        touch(&cut_dir.path().join("BL_1.png"));
        touch(&cut_dir.path().join("CL_1e.png"));

        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        session.apply_parsed_cut(cut);

        let labels: Vec<&str> = session
            .layout
            .columns
            .iter()
            .map(|c| c.label.as_str())
            .collect();
        // "ABC" is pruned because A/B/C are merged into single-letter tracks;
        // "DE" has neither D nor E in `cut.tracks` so it is left untouched.
        assert!(
            !labels.contains(&"ABC"),
            "stale ABC column remained: {labels:?}"
        );
        assert!(labels.contains(&"A"));
        assert!(labels.contains(&"B"));
        assert!(labels.contains(&"C"));
        assert!(labels.contains(&"D"));
    }

    #[test]
    fn hidden_tracks_and_hidden_paths_exclude_and_restore_visible_layers() {
        let presets_dir = TempDir::new().unwrap();
        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );
        session.active_preset.naming.roles = vec!["e".into()];

        let cut_dir = TempDir::new().unwrap();
        let al1 = cut_dir.path().join("AL_1.png");
        let al1e = cut_dir.path().join("AL_1e.png");
        let bl1 = cut_dir.path().join("BL_1.png");
        let zlo1 = cut_dir.path().join("BG_1.png");
        touch(&al1);
        touch(&al1e);
        touch(&bl1);
        touch(&zlo1);

        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        let track_a = cut.track_by_name("A").unwrap().track_id;
        let track_b = cut.track_by_name("B").unwrap().track_id;
        let zlo_id = cut.zlo_items[0].id;
        session.apply_parsed_cut(cut);

        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_b,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );

        // Baseline: AL_1 + AL_1e + BL_1 + zLO_1 = 4 layers
        let base_paths: Vec<PathBuf> = session
            .visible_layers_for_frame(0)
            .into_iter()
            .map(|l| l.path)
            .collect();
        assert_eq!(base_paths.len(), 4);
        assert!(base_paths.contains(&al1));
        assert!(base_paths.contains(&al1e));
        assert!(base_paths.contains(&bl1));
        assert!(base_paths.contains(&zlo1));

        // 1. Hide single file AL_1e -> AL_1 remains, AL_1e excluded
        session.apply_action(CheckerAction::TogglePathVisible(al1e.clone()), None);
        let after_hide_file: Vec<PathBuf> = session
            .visible_layers_for_frame(0)
            .into_iter()
            .map(|l| l.path)
            .collect();
        assert_eq!(after_hide_file.len(), 3);
        assert!(after_hide_file.contains(&al1));
        assert!(!after_hide_file.contains(&al1e));

        // Re-show AL_1e -> immediately restored
        session.apply_action(CheckerAction::TogglePathVisible(al1e.clone()), None);
        assert_eq!(session.visible_layers_for_frame(0).len(), 4);

        // 2. Hide entire cel track A -> both AL_1 and AL_1e excluded; B and zLO remain
        session.apply_action(CheckerAction::ToggleTrackVisible(track_a), None);
        let after_hide_track: Vec<PathBuf> = session
            .visible_layers_for_frame(0)
            .into_iter()
            .map(|l| l.path)
            .collect();
        assert_eq!(after_hide_track.len(), 2);
        assert!(!after_hide_track.contains(&al1));
        assert!(!after_hide_track.contains(&al1e));
        assert!(after_hide_track.contains(&bl1));
        assert!(after_hide_track.contains(&zlo1));

        // Re-show track A -> both AL_1 and AL_1e immediately restored
        session.apply_action(CheckerAction::ToggleTrackVisible(track_a), None);
        assert_eq!(session.visible_layers_for_frame(0).len(), 4);

        // 3. Hide LO / BG / BOOK item -> zLO_1 excluded, re-show restores
        session.apply_action(CheckerAction::ToggleZloVisible(zlo_id), None);
        assert_eq!(session.visible_layers_for_frame(0).len(), 3);
        session.apply_action(CheckerAction::ToggleZloVisible(zlo_id), None);
        assert_eq!(session.visible_layers_for_frame(0).len(), 4);
    }

    #[test]
    fn find_timeline_frame_for_cel_jumps_forward_wraps_and_handles_unplaced() {
        let presets_dir = TempDir::new().unwrap();
        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );

        let cut_dir = TempDir::new().unwrap();
        touch(&cut_dir.path().join("AL_1.png"));
        touch(&cut_dir.path().join("AL_2.png"));
        touch(&cut_dir.path().join("AL_3.png"));

        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        let track_a = cut.track_by_name("A").unwrap().track_id;
        session.apply_parsed_cut(cut);

        let cel1 = CelNumber::plain(1);
        let cel2 = CelNumber::plain(2);
        let cel3 = CelNumber::plain(3);

        // Place cel 1 at frames 2 and 14, cel 2 at frame 8, leave cel 3 unplaced.
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 2,
                mark: CellMark::Cel(cel1.clone()),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 8,
                mark: CellMark::Cel(cel2.clone()),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 14,
                mark: CellMark::Cel(cel1.clone()),
            },
            None,
        );

        // From frame 0 -> jumps to first placement strictly after 0 (frame 2)
        assert_eq!(
            session.find_timeline_frame_for_cel(track_a, &cel1, 0),
            Some(2)
        );
        // From frame 2 -> jumps to next placement (frame 14)
        assert_eq!(
            session.find_timeline_frame_for_cel(track_a, &cel1, 2),
            Some(14)
        );
        // From frame 14 -> wraps back to earliest placement (frame 2)
        assert_eq!(
            session.find_timeline_frame_for_cel(track_a, &cel1, 14),
            Some(2)
        );
        // Cel 2 placed only at frame 8 -> always resolves to 8
        assert_eq!(
            session.find_timeline_frame_for_cel(track_a, &cel2, 20),
            Some(8)
        );
        // Cel 3 unplaced -> returns None
        assert_eq!(session.find_timeline_frame_for_cel(track_a, &cel3, 0), None);

        // JumpToCel action seeks and selects active track when placed, and preserves
        // current frame with status notice when unplaced.
        session.apply_action(
            CheckerAction::JumpToCel {
                track_id: track_a,
                cel_number: cel1.clone(),
            },
            None,
        );
        assert_eq!(session.clock.current_frame, 2);
        assert_eq!(session.active_track_id, Some(track_a));

        session.apply_action(
            CheckerAction::JumpToCel {
                track_id: track_a,
                cel_number: cel3,
            },
            None,
        );
        assert_eq!(session.clock.current_frame, 2);
        assert!(session.status_notice.is_some());
    }

    #[test]
    fn track_opacities_propagate_to_visible_layers_and_clamp() {
        let presets_dir = TempDir::new().unwrap();
        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );

        let cut_dir = TempDir::new().unwrap();
        touch(&cut_dir.path().join("AL_1.png"));
        touch(&cut_dir.path().join("BL_1.png"));

        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        let track_a = cut.track_by_name("A").unwrap().track_id;
        let track_b = cut.track_by_name("B").unwrap().track_id;
        session.apply_parsed_cut(cut);

        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_b,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );

        // Default opacity is 1.0
        let initial = session.visible_layers_for_frame(0);
        assert_eq!(initial.len(), 2);
        assert!((initial[0].opacity - 1.0).abs() < 1e-6);
        assert!((initial[1].opacity - 1.0).abs() < 1e-6);

        // Update track A to 0.35 and track B out-of-range (clamped to 0.0)
        session.apply_action(
            CheckerAction::SetTrackOpacity {
                track_id: track_a,
                opacity: 0.35,
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetTrackOpacity {
                track_id: track_b,
                opacity: -0.5,
            },
            None,
        );

        let updated = session.visible_layers_for_frame(0);
        let a_layer = updated
            .iter()
            .find(|l| l.path.ends_with("AL_1.png"))
            .unwrap();
        let b_layer = updated
            .iter()
            .find(|l| l.path.ends_with("BL_1.png"))
            .unwrap();
        assert!((a_layer.opacity - 0.35).abs() < 1e-6);
        assert!((b_layer.opacity - 0.0).abs() < 1e-6);
    }

    #[test]
    fn solo_track_hides_other_tracks_and_zlo_and_persists_across_playback_step_seek() {
        let presets_dir = TempDir::new().unwrap();
        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );

        let cut_dir = TempDir::new().unwrap();
        touch(&cut_dir.path().join("AL_1.png"));
        touch(&cut_dir.path().join("AL_2.png"));
        touch(&cut_dir.path().join("BL_1.png"));
        touch(&cut_dir.path().join("BG_1.png"));

        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        let track_a = cut.track_by_name("A").unwrap().track_id;
        let track_b = cut.track_by_name("B").unwrap().track_id;
        session.apply_parsed_cut(cut);

        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 1,
                mark: CellMark::Cel(CelNumber::plain(2)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_b,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );

        // Baseline: zLO_1 + A + B = 3 layers
        assert_eq!(session.visible_layers_for_frame(0).len(), 3);

        // Toggle track solo on A -> only A visible (B and zLO hidden)
        session.apply_action(CheckerAction::ToggleSoloTrack(track_a), None);
        assert_eq!(session.solo_track_id, Some(track_a));
        let f0 = session.visible_layers_for_frame(0);
        assert_eq!(f0.len(), 1);
        assert!(f0[0].path.ends_with("AL_1.png"));

        // Persists across StepForward and SeekFrame
        session.apply_action(CheckerAction::StepForward, None);
        assert_eq!(session.solo_track_id, Some(track_a));
        let f1 = session.visible_layers_for_frame(session.clock.current_frame);
        assert_eq!(f1.len(), 1);
        assert!(f1[0].path.ends_with("AL_2.png"));

        session.apply_action(CheckerAction::SeekFrame(0), None);
        assert_eq!(session.solo_track_id, Some(track_a));
        assert_eq!(session.visible_layers_for_frame(0).len(), 1);

        // Clicking ToggleSoloTrack(A) again restores all layers
        session.apply_action(CheckerAction::ToggleSoloTrack(track_a), None);
        assert!(session.solo_track_id.is_none());
        assert_eq!(session.visible_layers_for_frame(0).len(), 3);
    }

    #[test]
    fn onion_skin_prepends_blue_prev_and_red_next_cel_layers_without_pinned_zlo() {
        let presets_dir = TempDir::new().unwrap();
        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );

        let cut_dir = TempDir::new().unwrap();
        touch(&cut_dir.path().join("AL_1.png"));
        touch(&cut_dir.path().join("AL_2.png"));
        touch(&cut_dir.path().join("AL_3.png"));
        touch(&cut_dir.path().join("BG_1.png"));

        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        let track_a = cut.track_by_name("A").unwrap().track_id;
        session.apply_parsed_cut(cut);

        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 3,
                mark: CellMark::Cel(CelNumber::plain(2)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 6,
                mark: CellMark::Cel(CelNumber::plain(3)),
            },
            None,
        );

        session.apply_action(CheckerAction::SeekFrame(3), None);
        session.apply_action(CheckerAction::ToggleOnionSkin, None);
        assert!(session.onion_skin_enabled);

        let layers = session.current_draw_layers();
        // Order: prev cel (AL_1, blue tint), next cel (AL_3, red tint),
        // then normal current-frame layers (zLO_1 + AL_2, NO_TINT).
        assert_eq!(layers.len(), 4);
        assert!(layers[0].path.ends_with("AL_1.png"));
        assert_eq!(layers[0].tint, ONION_SKIN_PREV_TINT);
        assert!((layers[0].opacity - ONION_SKIN_OPACITY_SCALE).abs() < 1e-5);

        assert!(layers[1].path.ends_with("AL_3.png"));
        assert_eq!(layers[1].tint, ONION_SKIN_NEXT_TINT);
        assert!((layers[1].opacity - ONION_SKIN_OPACITY_SCALE).abs() < 1e-5);

        assert!(layers[2].path.ends_with("BG_1.png"));
        assert_eq!(layers[2].tint, NO_TINT);
        assert!(layers[3].path.ends_with("AL_2.png"));
        assert_eq!(layers[3].tint, NO_TINT);
    }

    #[test]
    fn toggle_role_visible_hides_and_restores_correction_role_layers() {
        let presets_dir = TempDir::new().unwrap();
        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );
        session.active_preset.naming.roles = vec!["e".into(), "s".into()];

        let cut_dir = TempDir::new().unwrap();
        touch(&cut_dir.path().join("AL_1.png"));
        touch(&cut_dir.path().join("AL_1e.png"));
        touch(&cut_dir.path().join("AL_1s.png"));

        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        let track_a = cut.track_by_name("A").unwrap().track_id;
        session.apply_parsed_cut(cut);

        assert_eq!(session.cut_correction_roles(), vec!["e", "s"]);

        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 0,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );
        assert_eq!(session.visible_layers_for_frame(0).len(), 3);

        // Hide role "e" -> AL_1e excluded, base AL_1 and AL_1s remain
        session.apply_action(CheckerAction::ToggleRoleVisible("e".into()), None);
        let paths: Vec<PathBuf> = session
            .visible_layers_for_frame(0)
            .into_iter()
            .map(|l| l.path)
            .collect();
        assert_eq!(paths.len(), 2);
        assert!(paths.iter().any(|p| p.ends_with("AL_1.png")));
        assert!(paths.iter().any(|p| p.ends_with("AL_1s.png")));
        assert!(!paths.iter().any(|p| p.ends_with("AL_1e.png")));

        // Toggle role "e" back ON -> restored immediately
        session.apply_action(CheckerAction::ToggleRoleVisible("e".into()), None);
        assert_eq!(session.visible_layers_for_frame(0).len(), 3);
    }

    #[test]
    fn export_and_import_project_roundtrips_full_checker_state() {
        let presets_dir = TempDir::new().unwrap();
        let mut session = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );
        session.active_preset.naming.roles = vec!["e".into()];

        let cut_dir = TempDir::new().unwrap();
        let al1 = cut_dir.path().join("AL_1.png");
        let al1e = cut_dir.path().join("AL_1e.png");
        let bl1 = cut_dir.path().join("BL_1.png");
        let zlo1 = cut_dir.path().join("BG_1.png");
        touch(&al1);
        touch(&al1e);
        touch(&bl1);
        touch(&zlo1);

        let cut = parse_cut_folder(cut_dir.path(), &session.active_preset).unwrap();
        let track_a = cut.track_by_name("A").unwrap().track_id;
        let track_b = cut.track_by_name("B").unwrap().track_id;
        let zlo_id = cut.zlo_items[0].id;
        session.apply_parsed_cut(cut);

        // Mutate marks, columns, margin column, Z-order, visibility, blend, opacity,
        // hidden path, hidden role, camera frame, and playback loop.
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_a,
                frame: 2,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCellMark {
                track_id: track_b,
                frame: 5,
                mark: CellMark::Cel(CelNumber::plain(1)),
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetTrackOpacity {
                track_id: track_a,
                opacity: 0.72,
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetTrackBlend(track_b, BlendMode::LumaKeyWhite),
            None,
        );
        session.apply_action(CheckerAction::ToggleTrackVisible(track_b), None);
        session.apply_action(CheckerAction::TogglePathVisible(al1e.clone()), None);
        session.apply_action(CheckerAction::ToggleRoleVisible("e".into()), None);
        session.apply_action(CheckerAction::ToggleZloPlacement(zlo_id), None);
        session.apply_action(CheckerAction::SetZloOpacity(zlo_id, 0.45), None);
        session.apply_action(
            CheckerAction::AddMarginColumn {
                label: "A下".into(),
                x0: -0.14,
                x1: -0.02,
            },
            None,
        );
        session.apply_action(
            CheckerAction::SetCameraFrameRect(Some([120.0, 60.0, 1620.0, 960.0])),
            None,
        );
        session.apply_action(CheckerAction::SetFrameOverlayOpacity(0.8), None);
        session.apply_action(CheckerAction::SetLoopIn(Some(2)), None);
        session.apply_action(CheckerAction::SetLoopOut(Some(20)), None);
        session.apply_action(CheckerAction::SetFps(RationalFps { num: 12, den: 1 }), None);

        let exported = session.export_project().expect("export project");
        assert!(exported.validate().is_ok());
        let json = exported.to_json_pretty().expect("serialize");

        // Fresh session opens the same cut folder and imports the saved JSON project.
        let mut restored = CheckerSession::new(
            presets_dir.path().to_path_buf(),
            HardwareProfilePref::Eco.tuning(),
        );
        restored.active_preset.naming.roles = vec!["e".into()];
        let cut2 = parse_cut_folder(cut_dir.path(), &restored.active_preset).unwrap();
        restored.apply_parsed_cut(cut2);

        let parsed_proj = CheckerProjectFile::from_json_str(&json).expect("deserialize");
        restored.import_project(parsed_proj).expect("import");

        let r_cut = restored.cut.as_ref().unwrap();
        let r_track_a = r_cut.track_by_name("A").unwrap().track_id;
        let r_track_b = r_cut.track_by_name("B").unwrap().track_id;

        assert_eq!(
            restored.timeline.effective_cel(r_track_a, 2),
            Some(&CelNumber::plain(1))
        );
        assert_eq!(
            restored.timeline.effective_cel(r_track_b, 5),
            Some(&CelNumber::plain(1))
        );
        assert!((restored.track_opacities[&r_track_a] - 0.72).abs() < 1e-5);
        assert_eq!(restored.track_blends[&r_track_b], BlendMode::LumaKeyWhite);
        assert!(restored.hidden_tracks.contains(&r_track_b));
        assert!(restored.hidden_paths.contains(&al1e));
        assert!(restored.hidden_roles.contains("e"));
        assert!(matches!(
            r_cut.zlo_items[0].placement,
            ZloPlacement::TimelineTrack(_)
        ));
        assert!((r_cut.zlo_items[0].opacity - 0.45).abs() < 1e-5);
        assert!(restored
            .layout
            .columns
            .iter()
            .any(|c| c.is_margin && c.label == "A下"));
        assert_eq!(
            restored.view.camera_frame_rect,
            Some([120.0, 60.0, 1620.0, 960.0])
        );
        assert!((restored.view.frame_overlay_opacity - 0.8).abs() < 1e-5);
        assert_eq!(restored.clock.loop_in, Some(2));
        assert_eq!(restored.clock.loop_out, Some(20));
        assert_eq!(restored.clock.fps, RationalFps { num: 12, den: 1 });
    }
}
