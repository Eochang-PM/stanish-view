#![forbid(unsafe_code)]

//! Native `eframe` application shell for Studio Media Viewer.
//!
//! This module owns the event loop, the egui panels, and every background
//! thread. All blocking work — image decoding, folder scans, file watching,
//! clipboard bridges, external-app launches, and configuration persistence —
//! runs off the UI thread. The UI thread only drains message channels,
//! repaints, and requests repaints for real deadlines (the chrome auto-hide
//! timer). AGENTS.md invariants 1, 6, and 7.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Context, Pos2, Rect, TextureHandle, Ui};
use external_bridge::launcher::ExternalAppLauncher;
#[cfg(feature = "experimental-dynamic-hdr")]
use external_bridge::platform::ExpDynamicHdrConfig;
use external_bridge::platform::{
    association_bridge, classify_storage_locality, clipboard_bridge, BitstreamCodec,
    BitstreamOutputStream, Hdr10DtmConfig, Hdr10StaticMetadata, HdrColorMatrix, HdrColorRange,
    HdrFrameFormat, HdrOverlayContent, HdrOverlayTooltip, HdrPgsBitmap, HdrPresentParams,
    HdrTransfer, HdrUpscalerMode, RtxVsrStatus, StorageLocality, WindowsHdrPresenter,
};
use external_bridge::watcher::FileChangeWatcher;
use media_annotate::FlatPngExporter;
use media_image::{decode_file, AsyncImageLoader, DecodedImage, FolderIndex, LoadResult};
use media_psd::{
    composite_prepared_with_overrides, read_clip_document_bytes, read_clip_preview_bytes,
    read_clip_preview_file, read_psd_composite_bytes, read_psd_composite_with_size,
    read_psd_document_layers_only_bytes, LayeredPsdExporter, PreparedPsd, PsdDocument, PsdLayer,
};
use media_video::{
    decoded_frame_to_pixel_buffer, install_ffmpeg_lgpl, managed_ffmpeg_dir, probe_media_tracks,
    spawn_spdif_passthrough_ffmpeg, supports_nv12_stream_output, supports_p010_stream_output,
    thumbnail_bucket, DebounceDecision, FfmpegFfiApi, FfmpegFfiBackend, FfmpegFfiSpdifSession,
    FfmpegProcessBackend, FfmpegToolchain, HoverDebounce, LiveSubtitleSession, MediaTrackList,
    StreamingVideoSession, StudioVideoEngine, SubtitleSource, ThumbnailCache, ThumbnailImage,
    ThumbnailWorker, VideoAudioPlayer, VideoColorInfo, VideoDecodeBackend,
};
use viewer_core::annotation::AnnotationKind;
use viewer_core::color::{ColorMatrix, ColorMetadata, ColorRange, TransferFunc};
use viewer_core::command::CommandId;
use viewer_core::config::{
    default_pictures_dir, load_config, resolve_config_path, resolve_screenshot_dir, save_config,
    AppConfig, ExternalAppPreset, HardwareProfilePref, ScaleFilterMode, ThemeMode,
    TransparentBgMode, UiLanguage, VideoUpscalerMode, WheelAction,
};
use viewer_core::media::{DecodedVideoFrame, PixelBuffer, SessionId, VideoFrameFormat};
use viewer_core::traits::{ClipboardBridge, MediaExporter, OsAssociationBridge};

use crate::annotate_session::{ActiveAnnotationTool, AnnotationSessionState};
use crate::canvas::{self, Canvas};
use crate::compare::{CompareLayoutMode, CompareState};
use crate::panels::{
    AnnotationPanelAction, DetailsData, LayerPanelAction, MetaRow, ScrubHover, VideoPanelAction,
};
use crate::psd_session::{
    is_clip_path, is_layered_image_path, scan_media_folder, PsdSessionState, MEDIA_EXTENSIONS,
};
use crate::state::ViewerState;
use crate::theme;
use crate::video_session::{is_video_path, VideoSessionState};

#[derive(Clone, Copy)]
enum ClipboardActionKind {
    Image,
    File,
}

/// Messages travelling from background threads to the UI thread. Every send
/// is paired with a repaint request on the sending thread, so the UI never
/// polls.
enum UiMessage {
    LoadFinished(LoadResult),
    PsdStage1Loaded {
        session_id: SessionId,
        path: PathBuf,
        result: std::result::Result<DecodedImage, String>,
    },
    /// On-demand reload of the original Stage-1 composite when resetting layers
    /// after its CPU pixel buffer was evicted to GPU. Preserves zoom/pan.
    PsdOriginalRestored {
        session_id: SessionId,
        path: PathBuf,
        result: std::result::Result<DecodedImage, String>,
    },
    /// On-demand reload of native full-resolution pixels triggered when zooming
    /// into an oversized Tier-1 still image whose CPU buffer was evicted.
    /// Preserves zoom/pan and swaps in with zero flicker.
    StillFullResLoaded {
        session_id: SessionId,
        path: PathBuf,
        result: std::result::Result<Arc<PixelBuffer>, String>,
    },
    PsdStage2Loaded {
        session_id: SessionId,
        path: PathBuf,
        result: std::result::Result<PreparedPsd, String>,
    },
    PsdRecomposited {
        session_id: SessionId,
        revision: u64,
        result: std::result::Result<(PixelBuffer, Option<Arc<egui::ColorImage>>), String>,
    },

    VideoFrameReady {
        ui_session: SessionId,
        engine_session: SessionId,
        frame_index: u64,
        seek_generation: u64,
        result: std::result::Result<Arc<DecodedVideoFrame>, String>,
    },
    /// Route A: a streaming session was opened off the UI thread after a
    /// header-only probe. Carries the ready session (or the failure cause).
    VideoStreamOpened {
        ui_session: SessionId,
        path: PathBuf,
        result: std::result::Result<Arc<StreamingVideoSession>, String>,
    },
    /// Route A: the streaming reader has a new frame ready for the UI to
    /// pull from the bounded window.
    VideoStreamFrameReady {
        ui_session: SessionId,
    },
    /// Opt-in advanced player: background ffprobe + sidecar subtitle scan completed.
    MediaTracksProbed {
        ui_session: SessionId,
        tracks: MediaTrackList,
    },
    /// Batch I (P1): one hover thumbnail extracted by the parked
    /// thumbnail worker (stamped with its video `SessionId`).
    ScrubThumbnailReady(ThumbnailImage),
    ExportProgress(String),
    ExportFinished(std::result::Result<PathBuf, String>),
    FfmpegInstallFinished(std::result::Result<PathBuf, String>),
    UpdateCheckFinished {
        manual: bool,
        result: std::result::Result<crate::updater::UpdateCheckOutcome, String>,
    },
    UpdateApplyFinished(std::result::Result<crate::updater::UpdateApplyOutcome, String>),
    FolderScanned {
        path: PathBuf,
        index: FolderIndex,
    },
    FolderScanFailed {
        path: PathBuf,
        cause: String,
    },
    FileChanged(PathBuf),
    FilePicked(Option<PathBuf>),
    CheckerCutFolderPicked(Option<PathBuf>),
    CheckerPresetImportPicked(Option<PathBuf>),
    CheckerPresetExportPicked(anime_checker::PresetExportKind, Option<PathBuf>),
    CheckerProjectSavePicked(Option<PathBuf>),
    CheckerProjectLoadPicked(Option<PathBuf>),
    CheckerXdtsExportPicked(Option<PathBuf>),
    CheckerXdtsImportPicked(Option<PathBuf>),
    ExternalAppExePicked(Option<PathBuf>),
    ScreenshotDirPicked(Option<PathBuf>),
    WatcherFailed(String),
    ConfigSaved(u64, std::result::Result<AppConfig, String>),
    AssocAction(std::result::Result<(), String>),
    ClipboardAction(std::result::Result<(), String>, ClipboardActionKind),
    ExternalLaunch(std::result::Result<(), String>),
    ShortcutPresetExported(std::result::Result<PathBuf, String>),
    ShortcutPresetImported(std::result::Result<std::collections::BTreeMap<String, String>, String>),
    CompareSlotImageLoaded {
        slot_id: u64,
        generation: u64,
        path: PathBuf,
        result: std::result::Result<Arc<DecodedImage>, String>,
    },
    CompareSlotVideoOpened {
        slot_id: u64,
        generation: u64,
        path: PathBuf,
        result: std::result::Result<Arc<StreamingVideoSession>, String>,
    },
    CompareSlotVideoFrameReady {
        slot_id: u64,
        generation: u64,
    },
}

/// State shared with the file-watcher thread. Only the currently displayed
/// path is needed to filter change batches.
#[derive(Default)]
struct WatcherShared {
    current_path: Option<PathBuf>,
}

/// Commands sent to the dedicated video worker thread. The worker blocks
/// on the channel while idle and coalesces queued steps; the UI thread
/// never decodes video itself.
enum VideoWorkerCommand {
    /// Route A: header-only `probe_stream_fast`, then a persistent
    /// `StreamingVideoSession`. Supersedes queued steps like `Open`.
    OpenStream {
        ui_session: SessionId,
        path: PathBuf,
    },
    /// Opens a secondary video stream for Compare Mode (slots 1..=3).
    OpenCompareStream {
        slot_id: u64,
        generation: u64,
        path: PathBuf,
    },
    Step {
        ui_session: SessionId,
        engine_session: SessionId,
        path: PathBuf,
        frame_index: u64,
        seek_generation: u64,
    },
}

/// One layer's `(visible, opacity)` override for a recomposite.
type LayerOverride = (bool, u8);
/// A queued recomposite: `(session, revision, overrides)`.
type PendingRecomposite = (SessionId, u64, Vec<LayerOverride>);
/// A dispatched recomposite with the shared document attached.
type CompositorRequest = (SessionId, u64, Vec<LayerOverride>, Arc<PreparedPsd>);

/// A coalescing mailbox for PSD recomposites. Unlike an mpsc backlog, this
/// stores only the newest pending override set; requests arriving while the
/// worker is compositing replace that slot immediately. The document itself
/// is stored once via [`PsdCompositorQueue::set_document`] and shared as
/// `Arc<PsdDocument>` — never cloned per edit.
#[derive(Default)]
struct PsdCompositorState {
    /// Batch F: holds a [`PreparedPsd`] (document + precomputed layer
    /// effects). Cleared by [`PsdCompositorQueue::clear_document`] whenever
    /// another file is opened so layer pixels are not retained.
    document: Option<(SessionId, Arc<PreparedPsd>)>,
    pending: Option<PendingRecomposite>,
    discard_watermarks: HashMap<SessionId, u64>,
    shutdown: bool,
}

#[derive(Default)]
struct PsdCompositorQueue {
    state: Mutex<PsdCompositorState>,
    wake: Condvar,
}

impl PsdCompositorQueue {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, PsdCompositorState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Replaces the pending request. Returns false only after shutdown.
    fn recomposite(
        &self,
        session_id: SessionId,
        revision: u64,
        overrides: Vec<LayerOverride>,
    ) -> bool {
        let mut state = self.lock_state();
        if state.shutdown {
            return false;
        }
        if state
            .discard_watermarks
            .get(&session_id)
            .is_some_and(|watermark| revision <= *watermark)
        {
            return true;
        }
        state.pending = Some((session_id, revision, overrides));
        self.wake.notify_one();
        true
    }

    /// Stores the Stage-2 document once for `session_id`. Later
    /// recomposites only send override sets against this shared document.
    /// Pending requests from a previous document are dropped.
    pub fn set_document(&self, session_id: SessionId, document: Arc<PreparedPsd>) -> bool {
        let mut state = self.lock_state();
        if state.shutdown {
            return false;
        }
        state.document = Some((session_id, document));
        state.pending = None;
        // Batch F: watermarks of older sessions can never match again.
        state
            .discard_watermarks
            .retain(|session, _| *session == session_id);
        self.wake.notify_one();
        true
    }

    /// Batch F (P0-2): drops the stored document and any pending request.
    /// Called from `open_image` for every newly opened file so the full
    /// layer pixel data of the previous PSD is released immediately
    /// instead of lingering until the next PSD's Stage-2 arrives. A
    /// composite already running keeps its own `Arc` and frees it when done;
    /// its result is rejected by the session guard.
    fn clear_document(&self) {
        let mut state = self.lock_state();
        state.document = None;
        state.pending = None;
        state.discard_watermarks.clear();
    }

    /// Establishes a reset barrier. Later revisions remain eligible.
    fn discard(&self, session_id: SessionId, revision: u64) {
        let mut state = self.lock_state();
        if state.shutdown {
            return;
        }
        let watermark = {
            let current = state
                .discard_watermarks
                .entry(session_id)
                .and_modify(|current| *current = (*current).max(revision))
                .or_insert(revision);
            *current
        };
        if state
            .pending
            .as_ref()
            .is_some_and(|(pending_session, pending_revision, _)| {
                *pending_session == session_id && *pending_revision <= watermark
            })
        {
            state.pending = None;
        }
        self.wake.notify_one();
    }

    fn shutdown(&self) {
        let mut state = self.lock_state();
        state.shutdown = true;
        state.pending = None;
        self.wake.notify_one();
    }

    /// Blocks without spinning while idle and takes the newest request.
    fn next_request(&self) -> Option<CompositorRequest> {
        let mut state = self.lock_state();
        loop {
            if state.shutdown {
                return None;
            }
            if let Some((session_id, revision, overrides)) = state.pending.take() {
                if let Some((document_session, document)) = &state.document {
                    if *document_session == session_id {
                        return Some((session_id, revision, overrides, Arc::clone(document)));
                    }
                }
                // No matching stored document: drop the stale request and
                // keep blocking for a valid one.
                continue;
            }
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    /// True when a newer request/reset arrived during the active composite.
    fn is_superseded(&self, session_id: SessionId, revision: u64) -> bool {
        let state = self.lock_state();
        if state.shutdown
            || state
                .discard_watermarks
                .get(&session_id)
                .is_some_and(|watermark| revision <= *watermark)
        {
            return true;
        }
        state
            .pending
            .as_ref()
            .is_some_and(|(pending_session, pending_revision, _)| {
                *pending_session != session_id || *pending_revision != revision
            })
    }
}

/// Creates the UI-side document metadata without cloning any layer pixels,
/// masks, raw effects, ICC data, or flattened previews. The full document is
/// moved into the compositor Arc and receives only visibility/opacity
/// overrides after this point.
fn psd_metadata_only(document: &PsdDocument) -> PsdDocument {
    PsdDocument {
        header: document.header,
        layers: document
            .layers
            .iter()
            .map(|layer| PsdLayer {
                name: layer.name.clone(),
                top: layer.top,
                left: layer.left,
                bottom: layer.bottom,
                right: layer.right,
                opacity: layer.opacity,
                clipping: layer.clipping,
                blend_mode: layer.blend_mode,
                visible: layer.visible,
                section: layer.section,
                pixels: None,
                mask: None,
                // Preserve only the effects badge, not the effect payload.
                raw_effects: layer.raw_effects.as_ref().map(|_| Vec::new()),
            })
            .collect(),
        composite_preview: None,
        icc_profile: document.icc_profile.clone(),
    }
}
/// Chrome / canvas menu actions collected during the frame-rendering
/// pass and executed after panel layout, so no state mutation happens
/// while egui panels are being built.
#[derive(Debug, Clone, Copy, PartialEq)]
enum ChromeAction {
    CopyImage,
    CopyFile,
    Fit,
    ActualSize,
    Fullscreen,
}

/// Actions requested by the top bar this frame.
#[derive(Default)]
struct TopBarOutcome {
    open: bool,
    pen: bool,
    toggle_annotations_visible: bool,
    compare: bool,
    checker: bool,
    layers: bool,
    details: bool,
    settings: bool,
    copy_image: bool,
    copy_file: bool,
    external_app: Option<ExternalAppPreset>,
    zoom_in: bool,
    zoom_out: bool,
    zoom_center: bool,
    bg_mode: Option<TransparentBgMode>,
}

/// Everything `run()` prepares before the event loop starts.
struct Startup {
    config: AppConfig,
    effective_hardware_profile: viewer_core::config::HardwareProfilePref,
    config_path: PathBuf,
    loader: Arc<AsyncImageLoader>,
    ui_tx: Sender<UiMessage>,
    ui_rx: Receiver<UiMessage>,
    dir_tx: Sender<Option<PathBuf>>,
    shared: Arc<Mutex<WatcherShared>>,
    launcher: ExternalAppLauncher,
    clipboard: Arc<dyn ClipboardBridge>,
    association: Arc<dyn OsAssociationBridge>,
    initial_path: Option<PathBuf>,
    video_worker_tx: Option<Sender<VideoWorkerCommand>>,
    psd_worker: Option<Arc<PsdCompositorQueue>>,
    psd_worker_handle: Option<std::thread::JoinHandle<()>>,
    video_backend_error: Option<String>,
    wgpu_render_state: Option<eframe::egui_wgpu::RenderState>,
    parent_hwnd: Option<isize>,
}

/// Editable copy of the persisted settings shown in the settings window.
#[derive(Clone)]
struct SettingsDraft {
    language: UiLanguage,
    theme: ThemeMode,
    transparent_bg: TransparentBgMode,
    scale_filter: ScaleFilterMode,
    wheel_action: WheelAction,
    default_stroke_width: f32,
    video_seek_seconds: u32,
    auto_check_updates: bool,
    show_full_filename: bool,
    advanced_video_player: bool,
    video_upscaler: VideoUpscalerMode,
    screenshot_dir: String,
    external_apps: Vec<ExternalAppPreset>,
    shortcuts: std::collections::BTreeMap<String, String>,
    new_app_name: String,
    new_app_exts: String,
    new_app_exe: String,
}

impl SettingsDraft {
    fn from_config(config: &AppConfig) -> Self {
        Self {
            language: config.language,
            theme: config.theme,
            transparent_bg: config.transparent_bg,
            scale_filter: config.scale_filter,
            wheel_action: config.wheel_action,
            default_stroke_width: crate::panels::clamp_stroke_width(config.default_stroke_width),
            video_seek_seconds: config.video_seek_seconds.clamp(1, 120),
            auto_check_updates: config.auto_check_updates,
            show_full_filename: config.show_full_filename,
            advanced_video_player: config.advanced_video_player,
            video_upscaler: config.video_upscaler,
            screenshot_dir: config.screenshot_dir.clone().unwrap_or_default(),
            external_apps: config.external_apps.clone(),
            shortcuts: config.shortcuts.clone(),
            new_app_name: String::new(),
            new_app_exts: String::new(),
            new_app_exe: String::new(),
        }
    }
}

/// HKCU default-app association actions offered in the settings window.
#[derive(Clone, Copy)]
#[cfg_attr(not(windows), allow(dead_code))]
enum AssociationAction {
    Register,
    Unregister,
    OpenSettings,
}

/// Selects the eframe renderer from the optional `SMV_RENDERER` override.
/// Case-insensitive "glow" selects the OpenGL fallback; unset or any other
/// value keeps the default wgpu renderer.
fn select_renderer(env_value: Option<&str>) -> eframe::Renderer {
    match env_value {
        Some(value) if value.eq_ignore_ascii_case("glow") => eframe::Renderer::Glow,
        _ => eframe::Renderer::Wgpu,
    }
}

/// Launches the native event loop. Compatible with
/// `let _ = viewer_app::app::run();` in `main.rs`.
/// Decodes the highest-resolution embedded PNG frame from `assets/icons/app.ico`
/// into an [`egui::IconData`] so debug/test builds and runtime window titlebars /
/// taskbars always display the StAnish View app icon.
fn load_window_icon() -> Option<egui::IconData> {
    const APP_ICO_BYTES: &[u8] = include_bytes!("../assets/icons/app.ico");
    const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if APP_ICO_BYTES.len() < 6 {
        return None;
    }
    let count = usize::from(u16::from_le_bytes([APP_ICO_BYTES[4], APP_ICO_BYTES[5]]));
    let mut best: Option<(u32, &[u8])> = None;
    for idx in 0..count {
        let entry_off = 6usize.checked_add(idx.checked_mul(16)?)?;
        let entry = APP_ICO_BYTES.get(entry_off..entry_off.checked_add(16)?)?;
        let width = if entry[0] == 0 {
            256u32
        } else {
            u32::from(entry[0])
        };
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let Some(payload) = APP_ICO_BYTES.get(offset..offset.checked_add(size)?) else {
            continue;
        };
        if !payload.starts_with(PNG_MAGIC) {
            continue;
        }
        if best.is_none_or(|(best_w, _)| width > best_w) {
            best = Some((width, payload));
        }
    }
    let (_, png_bytes) = best?;
    let decoded = media_image::decode_bytes(png_bytes).ok()?;
    Some(egui::IconData {
        rgba: decoded.buffer.rgba8.clone(),
        width: decoded.buffer.width,
        height: decoded.buffer.height,
    })
}

pub fn run() -> eframe::Result<()> {
    let exe_dir = match std::env::current_exe() {
        Ok(path) => path
            .parent()
            .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
        Err(error) => {
            eprintln!(
                "stanish-view: cannot resolve executable path ({error}); using current directory"
            );
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
        }
    };
    let config_path = resolve_config_path(&exe_dir);
    let config = match load_config(&config_path) {
        Ok(config) => config,
        // A missing config file is the normal first-run case: start silently
        // from defaults. Parse, permission, and other failures stay logged.
        Err(viewer_core::error::MediaError::Io(ref io_err))
            if io_err.kind() == std::io::ErrorKind::NotFound =>
        {
            AppConfig::default()
        }
        Err(error) => {
            eprintln!(
                "stanish-view: config load failed ({}): {error}; using defaults",
                config_path.display()
            );
            AppConfig::default()
        }
    };
    let initial_path = match cli_image_path() {
        Ok(path) => path,
        Err(message) => {
            eprintln!("stanish-view: {message}");
            return Err(eframe::Error::AppCreation(Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                message,
            ))));
        }
    };
    let logical_cores = std::thread::available_parallelism().map_or(2, std::num::NonZeroUsize::get);
    let effective_hardware_profile = viewer_core::config::resolve_effective_hardware_profile(
        config.hardware_profile,
        external_bridge::platform::system_memory_mb(),
        logical_cores,
    );
    let mut loader_config = config.clone();
    loader_config.hardware_profile = effective_hardware_profile;
    let loader = match AsyncImageLoader::new(&loader_config) {
        Ok(loader) => Arc::new(loader),
        Err(error) => {
            eprintln!("stanish-view: image loader failed to start: {error}");
            return Err(eframe::Error::AppCreation(Box::new(error)));
        }
    };
    let (ui_tx, ui_rx) = mpsc::channel();
    let (dir_tx, dir_rx) = mpsc::channel();
    let startup = Startup {
        config,
        effective_hardware_profile,
        config_path,
        loader,
        ui_tx,
        ui_rx,
        dir_tx,
        shared: Arc::new(Mutex::new(WatcherShared::default())),
        launcher: ExternalAppLauncher::new(),
        clipboard: Arc::from(clipboard_bridge()),
        association: Arc::from(association_bridge()),
        initial_path,
        video_worker_tx: None,
        psd_worker: None,
        psd_worker_handle: None,
        video_backend_error: None,
        wgpu_render_state: None,
        parent_hwnd: None,
    };
    let renderer = select_renderer(std::env::var("SMV_RENDERER").ok().as_deref());
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("StAnish View")
        .with_inner_size([1280.0, 800.0])
        .with_min_inner_size([640.0, 400.0]);
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let native_options = eframe::NativeOptions {
        viewport,
        renderer,
        wgpu_options: crate::video_wgpu::build_low_ram_wgpu_options(),
        ..eframe::NativeOptions::default()
    };
    external_bridge::platform::install_macos_open_file_handler();
    eframe::run_native(
        "StAnish View",
        native_options,
        Box::new(move |cc| {
            let ctx = cc.egui_ctx.clone();
            let wakeup_ctx = ctx.clone();
            external_bridge::platform::set_macos_open_file_wakeup(move || {
                wakeup_ctx.request_repaint();
            });
            theme::install_fonts(&ctx);
            let forwarder_tx = startup.ui_tx.clone();
            let watcher_tx = startup.ui_tx.clone();
            spawn_loader_forwarder(Arc::clone(&startup.loader), forwarder_tx, ctx.clone());
            spawn_watcher_thread(dir_rx, watcher_tx, ctx.clone(), Arc::clone(&startup.shared));
            // Defer FFmpeg detection, video worker startup, and PSD compositor
            // thread creation until actually needed so image-only launches
            // start faster with minimal threads and RAM.
            let mut startup = startup;
            #[cfg(windows)]
            {
                use wgpu::rwh::{HasWindowHandle, RawWindowHandle};
                if let Ok(handle) = cc.window_handle() {
                    if let RawWindowHandle::Win32(win32) = handle.as_raw() {
                        startup.parent_hwnd = Some(win32.hwnd.get());
                    }
                }
            }
            if let Some(render_state) = cc.wgpu_render_state.clone() {
                crate::video_wgpu::init_nv12_renderer(&render_state);
                crate::still_wgpu::init_still_renderer(&render_state);
                startup.wgpu_render_state = Some(render_state);
            }
            let mut app = StudioViewer::new(startup);
            if let Some(path) = app.initial_path.take() {
                app.open_image(&ctx, path);
            }
            if let Some(path) = external_bridge::platform::take_pending_open_files()
                .into_iter()
                .rfind(|p| !p.is_dir())
            {
                app.open_image(&ctx, path);
            }
            Ok(Box::new(app))
        }),
    )
}

/// Resolves and validates the optional command-line image path.
fn cli_image_path() -> std::result::Result<Option<PathBuf>, String> {
    let Some(argument) = std::env::args().nth(1) else {
        return Ok(None);
    };
    if argument.trim().is_empty() {
        return Err("empty command-line file path is not accepted".to_owned());
    }
    // macOS LaunchServices may pass a `-psn_...` Process Serial Number flag.
    if argument.starts_with("-psn_") {
        return Ok(None);
    }
    if argument.starts_with('-') {
        return Err(format!(
            "unknown command-line flag '{argument}' (expected an image file path)"
        ));
    }
    let path = PathBuf::from(&argument);
    if path.is_dir() {
        return Err(format!(
            "'{argument}' is a directory; expected an image file"
        ));
    }
    Ok(Some(path))
}

/// Dedicated blocking thread forwarding decoded images from the loader pool
/// to the UI channel. `recv` blocks until a decode finishes or the loader is
/// dropped; the UI thread itself never blocks.
fn spawn_loader_forwarder(loader: Arc<AsyncImageLoader>, ui_tx: Sender<UiMessage>, ctx: Context) {
    std::thread::spawn(move || {
        while let Some(result) = loader.recv() {
            if result.session_id.get() == 0 {
                break;
            }
            // A failed send only means the UI is gone; nothing left to notify.
            if ui_tx.send(UiMessage::LoadFinished(result)).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    });
}

/// Dedicated file-watcher thread. Receives watch-directory commands, blocks
/// on debounced change batches, filters them against the currently displayed
/// file, and notifies the UI only for real matches.
fn spawn_watcher_thread(
    dir_rx: Receiver<Option<PathBuf>>,
    ui_tx: Sender<UiMessage>,
    ctx: Context,
    shared: Arc<Mutex<WatcherShared>>,
) {
    std::thread::spawn(move || {
        let mut watcher: Option<FileChangeWatcher> = None;
        let mut watched_dir: Option<PathBuf> = None;
        loop {
            // With no active watcher, sleep in the OS channel wait rather than
            // polling or spinning. A disconnect means the UI has gone away.
            if watcher.is_none() {
                match dir_rx.recv() {
                    Ok(command) => {
                        apply_watch_command(command, &mut watcher, &mut watched_dir, &ui_tx, &ctx)
                    }
                    Err(_) => break,
                }
                continue;
            }

            // While watching, drain directory changes without busy-waiting.
            // The watcher's own blocking receive below supplies the wait.
            loop {
                match dir_rx.try_recv() {
                    Ok(command) => {
                        apply_watch_command(command, &mut watcher, &mut watched_dir, &ui_tx, &ctx)
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                }
            }
            if watcher.is_none() {
                continue;
            }

            let mut active = watcher.take();
            let mut recreate = false;
            if let Some(active_watcher) = active.as_mut() {
                match active_watcher.receive(Duration::from_millis(200)) {
                    Ok(Some(changed)) => {
                        let current = match shared.lock() {
                            Ok(guard) => guard.current_path.clone(),
                            Err(poisoned) => poisoned.into_inner().current_path.clone(),
                        };
                        if let Some(current) = current {
                            let direct_match = changed.iter().any(|candidate| {
                                candidate == &current
                                    || (candidate.file_name().is_some()
                                        && candidate.file_name() == current.file_name()
                                        && candidate.parent() == current.parent())
                            });
                            let matched = if direct_match {
                                true
                            } else {
                                let canonical = std::fs::canonicalize(&current).ok();
                                changed.iter().any(|candidate| {
                                    canonical.as_ref().is_some_and(|want| {
                                        std::fs::canonicalize(candidate).ok().as_ref() == Some(want)
                                    })
                                })
                            };
                            if matched {
                                notify(&ui_tx, &ctx, UiMessage::FileChanged(current));
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        notify(&ui_tx, &ctx, UiMessage::WatcherFailed(error.to_string()));
                        recreate = true;
                    }
                }
            }
            if recreate {
                active = match watched_dir.clone() {
                    Some(dir) => match create_watcher(&dir) {
                        Ok(recreated) => Some(recreated),
                        Err(cause) => {
                            notify(&ui_tx, &ctx, UiMessage::WatcherFailed(cause));
                            watched_dir = None;
                            None
                        }
                    },
                    None => None,
                };
            }
            watcher = active;
        }
    });
}

fn apply_watch_command(
    command: Option<PathBuf>,
    watcher: &mut Option<FileChangeWatcher>,
    watched_dir: &mut Option<PathBuf>,
    ui_tx: &Sender<UiMessage>,
    ctx: &Context,
) {
    match command {
        Some(dir) if watched_dir.as_deref() != Some(dir.as_path()) => {
            *watcher = None;
            *watched_dir = None;
            match create_watcher(&dir) {
                Ok(created) => {
                    *watcher = Some(created);
                    *watched_dir = Some(dir);
                }
                Err(cause) => {
                    notify(ui_tx, ctx, UiMessage::WatcherFailed(cause));
                }
            }
        }
        Some(_) => {}
        None => {
            *watcher = None;
            *watched_dir = None;
        }
    }
}

/// Creates a non-recursive watcher for `dir`. Only direct entries in the
/// active folder can match the displayed file, so avoiding subtree watches
/// (`bWatchSubtree = TRUE`) prevents heavy OS/filesystem overhead.
fn create_watcher(dir: &Path) -> std::result::Result<FileChangeWatcher, String> {
    FileChangeWatcher::new()
        .map_err(|error| format!("cannot create file watcher for {}: {error}", dir.display()))
        .and_then(|mut watcher| {
            watcher
                .watch_non_recursive(dir)
                .map_err(|error| format!("cannot watch {}: {error}", dir.display()))
                .map(|_| watcher)
        })
}

/// Sends a background message and requests exactly one repaint for it.
fn notify(ui_tx: &Sender<UiMessage>, ctx: &Context, message: UiMessage) {
    // A failed send only means the UI has shut down; nothing left to repaint.
    if ui_tx.send(message).is_ok() {
        ctx.request_repaint();
    }
}

/// Builds layered document metadata without filesystem access for UI-side fallback.
fn layered_decoded_image_with_file_size(
    buffer: PixelBuffer,
    file_size_bytes: u64,
    source_format: &str,
) -> DecodedImage {
    DecodedImage {
        buffer: Arc::new(buffer),
        color: ColorMetadata::default(),
        source_format: source_format.to_owned(),
        has_icc_profile: false,
        file_size_bytes,
    }
}

fn psd_decoded_image_with_file_size(buffer: PixelBuffer, file_size_bytes: u64) -> DecodedImage {
    layered_decoded_image_with_file_size(buffer, file_size_bytes, "psd")
}

/// True when a video stream's source pixel format may carry non-opaque alpha.
/// Standard opaque video formats (`yuv420p`, `nv12`, `p010le`, etc.) always
/// produce `a == 255` after `format=rgba`, allowing a zero-math premultiplied
/// upload into `egui::ColorImage` instead of per-pixel premultiplication.
fn pixel_format_has_alpha(pixel_format: &str) -> bool {
    let fmt = pixel_format.to_ascii_lowercase();
    fmt.contains("rgba")
        || fmt.contains("bgra")
        || fmt.contains("argb")
        || fmt.contains("abgr")
        || fmt.starts_with("yuva")
        || fmt.starts_with("gbrap")
        || fmt.starts_with("ya")
        || fmt == "pal8"
}

fn video_frame_color_image(
    frame: &DecodedVideoFrame,
    pixel_format: Option<&str>,
) -> egui::ColorImage {
    let size = [frame.width as usize, frame.height as usize];
    if pixel_format.is_some_and(pixel_format_has_alpha) {
        egui::ColorImage::from_rgba_unmultiplied(size, &frame.rgba8)
    } else {
        egui::ColorImage::from_rgba_premultiplied(size, &frame.rgba8)
    }
}

/// Dedicated PSD compositor worker: blocks in
/// [`PsdCompositorQueue::next_request`] while idle (0% CPU) and composites
/// the shared `Arc<PsdDocument>` with per-layer override sets. The queue
/// keeps only one pending request, so edits arriving during a composite
/// replace older work instead of building a backlog. Reset barriers
/// discard older revisions without dropping later edits.
/// Source of RGBA8 CPU pixels for background copy/screenshot/export jobs.
/// When a large still image's CPU buffer was evicted after GPU upload, the
/// background thread reloads it on demand so the UI thread never blocks and
/// steady-state RAM stays lean.
enum DisplayPixelSource {
    Ready(Arc<PixelBuffer>),
    ReloadFromFile { path: PathBuf, is_layered: bool },
}

fn resolve_display_pixel_source(
    source: DisplayPixelSource,
) -> std::result::Result<Arc<PixelBuffer>, String> {
    match source {
        DisplayPixelSource::Ready(buffer) => Ok(buffer),
        DisplayPixelSource::ReloadFromFile { path, is_layered } => {
            if is_layered {
                let res = if is_clip_path(&path) {
                    read_clip_preview_file(&path)
                } else {
                    read_psd_composite_with_size(&path)
                };
                res.map(|(buffer, _)| Arc::new(buffer))
                    .map_err(|error| error.to_string())
            } else {
                media_image::decode_file(&path)
                    .map(|image| image.buffer)
                    .map_err(|error| error.to_string())
            }
        }
    }
}

fn spawn_psd_compositor_worker(
    ui_tx: Sender<UiMessage>,
    ctx: Context,
    queue: Arc<PsdCompositorQueue>,
    build_egui_color_image: bool,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("psd-compositor".to_owned())
        .spawn(move || {
            while let Some((session_id, revision, overrides, document)) = queue.next_request() {
                // Batch F: effect layers reuse buffers precomputed once in
                // PreparedPsd::new (Stage-2 load thread).
                // On wgpu, still_wgpu uploads straight from `buffer.rgba8` in
                // stripes so building a full-size egui::ColorImage copy is
                // skipped completely (saving ~360 MB peak RAM on 9000x10000).
                let result = composite_prepared_with_overrides(&document, &overrides)
                    .map_err(|error| error.to_string())
                    .map(|buffer| {
                        let color_image = if build_egui_color_image {
                            Some(Arc::new(egui::ColorImage::from_rgba_unmultiplied(
                                [buffer.width as usize, buffer.height as usize],
                                &buffer.rgba8,
                            )))
                        } else {
                            None
                        };
                        (buffer, color_image)
                    });
                drop(document);
                // Do not publish a result if a newer edit, reset, session,
                // or shutdown arrived while this composite was running.
                if queue.is_superseded(session_id, revision) {
                    continue;
                }
                notify(
                    &ui_tx,
                    &ctx,
                    UiMessage::PsdRecomposited {
                        session_id,
                        revision,
                        result,
                    },
                );
            }
        })
}

/// Available video backends detected at runtime: direct LGPL FFI (preferred)
/// and/or `FfmpegProcessBackend` CLI fallback.
struct DetectedVideoBackends {
    ffi: Option<Arc<FfmpegFfiApi>>,
    process: Option<Arc<FfmpegProcessBackend>>,
}

/// Probes available video backends in priority order:
/// 1. Direct FFmpeg LGPL shared-library FFI (`FfmpegFfiApi`) — zero child
///    processes, lowest RAM & fastest seeks.
/// 2. `FfmpegProcessBackend` CLI fallback — used when LGPL shared libraries are
///    absent, ABI-mismatched, or fail to decode a specific file (including
///    static-binary macOS installs).
fn detect_video_backends(managed_dir: &Path) -> std::result::Result<DetectedVideoBackends, String> {
    let ffi = if managed_dir.is_dir() {
        FfmpegFfiApi::detect(Some(managed_dir))
            .or_else(|_| FfmpegFfiApi::detect(None))
            .ok()
            .map(Arc::new)
    } else {
        FfmpegFfiApi::detect(None).ok().map(Arc::new)
    };
    let process_res = if managed_dir.is_dir() {
        FfmpegProcessBackend::detect(Some(managed_dir))
            .or_else(|_| FfmpegProcessBackend::detect(None))
    } else {
        FfmpegProcessBackend::detect(None)
    };
    let process = process_res.as_ref().ok().map(|_| ());
    if ffi.is_some() || process.is_some() {
        Ok(DetectedVideoBackends {
            ffi,
            process: process_res.ok().map(Arc::new),
        })
    } else {
        Err(process_res.err().map_or_else(
            || "FFmpeg backend unavailable".to_owned(),
            |e| e.to_string(),
        ))
    }
}

/// Dedicated video worker: blocks on `cmd_rx` while idle (0% CPU) and
/// performs all probing / decoding off the UI thread. Prefers direct LGPL FFI
/// (`FfmpegFfiApi`) and automatically falls back to `FfmpegProcessBackend` on
/// any failure. `StudioVideoEngine` (and its prefetch thread) is created lazily
/// only if a legacy `Step` command is ever dispatched.
#[allow(clippy::too_many_arguments)]
fn spawn_video_worker(
    ffi_api: Option<Arc<FfmpegFfiApi>>,
    process_backend: Option<Arc<FfmpegProcessBackend>>,
    hardware_profile: HardwareProfilePref,
    prefer_nv12: bool,
    prefer_p010: bool,
    ui_tx: Sender<UiMessage>,
    ctx: Context,
    cmd_rx: Receiver<VideoWorkerCommand>,
) {
    let _ = std::thread::Builder::new()
        .name("studio-video-worker".to_owned())
        .spawn(move || {
            let mut lazy_engine: Option<Arc<StudioVideoEngine>> = None;
            while let Ok(first) = cmd_rx.recv() {
                let mut pending = vec![first];
                while let Ok(next) = cmd_rx.try_recv() {
                    pending.push(next);
                }
                let mut effective: Vec<VideoWorkerCommand> = Vec::new();
                for command in pending {
                    match command {
                        VideoWorkerCommand::OpenStream { .. } => {
                            // A newer OpenStream supersedes every queued
                            // step and any earlier OpenStream.
                            effective.retain(|queued| {
                                !matches!(
                                    queued,
                                    VideoWorkerCommand::Step { .. }
                                        | VideoWorkerCommand::OpenStream { .. }
                                )
                            });
                            effective.push(command);
                        }
                        VideoWorkerCommand::OpenCompareStream { slot_id, .. } => {
                            effective.retain(|queued| {
                                !matches!(
                                    queued,
                                    VideoWorkerCommand::OpenCompareStream {
                                        slot_id: prev_slot,
                                        ..
                                    } if *prev_slot == slot_id
                                )
                            });
                            effective.push(command);
                        }
                        VideoWorkerCommand::Step {
                            ui_session,
                            engine_session,
                            ..
                        } => {
                            // Keep only the newest queued step for this
                            // session. Steps for other sessions and Open
                            // ordering remain intact.
                            effective.retain(|queued| {
                                !matches!(
                                    queued,
                                    VideoWorkerCommand::Step {
                                        ui_session: last_ui,
                                        engine_session: last_engine,
                                        ..
                                    } if *last_ui == ui_session
                                        && *last_engine == engine_session
                                )
                            });
                            effective.push(command);
                        }
                    }
                }
                for command in effective {
                    match command {
                        VideoWorkerCommand::OpenStream { ui_session, path } => {
                            let make_frame_ready = || -> Arc<dyn Fn() + Send + Sync> {
                                let frame_tx = ui_tx.clone();
                                let frame_ctx = ctx.clone();
                                Arc::new(move || {
                                    if frame_tx
                                        .send(UiMessage::VideoStreamFrameReady { ui_session })
                                        .is_ok()
                                    {
                                        frame_ctx.request_repaint();
                                    }
                                })
                            };

                            // 1) Try direct in-process FFmpeg LGPL FFI first.
                            let requested_format = if prefer_p010 {
                                VideoFrameFormat::P010
                            } else if prefer_nv12 {
                                VideoFrameFormat::Nv12
                            } else {
                                VideoFrameFormat::Rgba8
                            };
                            let fallback_ffmpeg = process_backend
                                .as_ref()
                                .map(|b| b.toolchain().ffmpeg.clone());
                            let ffi_attempt = ffi_api.as_ref().map(|api| {
                                StreamingVideoSession::open_with_ffi(
                                    Arc::clone(api),
                                    fallback_ffmpeg,
                                    path.clone(),
                                    requested_format,
                                    hardware_profile,
                                    ui_session,
                                    make_frame_ready(),
                                )
                                .map(Arc::new)
                            });

                            let result = match ffi_attempt {
                                Some(Ok(session)) => Ok(session),
                                ffi_err => {
                                    // 2) Automatic fallback to `FfmpegProcessBackend` when
                                    // FFI is unavailable, ABI-incompatible, or failed to
                                    // open this stream.
                                    if let Some(backend) = process_backend.as_ref() {
                                        match backend.probe_stream_fast_with_color(&path) {
                                            Ok((info, color)) => {
                                                let process_format = if prefer_p010
                                                    && supports_p010_stream_output(&info)
                                                {
                                                    VideoFrameFormat::P010
                                                } else if prefer_nv12
                                                    && supports_nv12_stream_output(&info)
                                                {
                                                    VideoFrameFormat::Nv12
                                                } else {
                                                    VideoFrameFormat::Rgba8
                                                };
                                                StreamingVideoSession::open_with_session_color_and_format(
                                                    backend.toolchain().clone(),
                                                    path.clone(),
                                                    info,
                                                    color,
                                                    process_format,
                                                    hardware_profile,
                                                    ui_session,
                                                    make_frame_ready(),
                                                )
                                                .map(Arc::new)
                                                .map_err(|error| error.to_string())
                                            }
                                            Err(probe_error) => Err(probe_error.to_string()),
                                        }
                                    } else {
                                        match ffi_err {
                                            Some(Err(err)) => Err(err.to_string()),
                                            _ => Err("no FFmpeg backend available".to_owned()),
                                        }
                                    }
                                }
                            };
                            notify(
                                &ui_tx,
                                &ctx,
                                UiMessage::VideoStreamOpened {
                                    ui_session,
                                    path,
                                    result,
                                },
                            );
                        }
                        VideoWorkerCommand::OpenCompareStream {
                            slot_id,
                            generation,
                            path,
                        } => {
                            let make_frame_ready = || -> Arc<dyn Fn() + Send + Sync> {
                                let frame_tx = ui_tx.clone();
                                let frame_ctx = ctx.clone();
                                Arc::new(move || {
                                    if frame_tx
                                        .send(UiMessage::CompareSlotVideoFrameReady {
                                            slot_id,
                                            generation,
                                        })
                                        .is_ok()
                                    {
                                        frame_ctx.request_repaint();
                                    }
                                })
                            };
                            let requested_format = if prefer_p010 {
                                VideoFrameFormat::P010
                            } else if prefer_nv12 {
                                VideoFrameFormat::Nv12
                            } else {
                                VideoFrameFormat::Rgba8
                            };
                            let fallback_ffmpeg = process_backend
                                .as_ref()
                                .map(|b| b.toolchain().ffmpeg.clone());
                            let compare_session = SessionId::new(generation.max(1));
                            let ffi_attempt = ffi_api.as_ref().map(|api| {
                                StreamingVideoSession::open_with_ffi(
                                    Arc::clone(api),
                                    fallback_ffmpeg,
                                    path.clone(),
                                    requested_format,
                                    hardware_profile,
                                    compare_session,
                                    make_frame_ready(),
                                )
                                .map(Arc::new)
                            });
                            let result = match ffi_attempt {
                                Some(Ok(session)) => Ok(session),
                                ffi_err => {
                                    if let Some(backend) = process_backend.as_ref() {
                                        match backend.probe_stream_fast_with_color(&path) {
                                            Ok((info, color)) => {
                                                let process_format = if prefer_p010
                                                    && supports_p010_stream_output(&info)
                                                {
                                                    VideoFrameFormat::P010
                                                } else if prefer_nv12
                                                    && supports_nv12_stream_output(&info)
                                                {
                                                    VideoFrameFormat::Nv12
                                                } else {
                                                    VideoFrameFormat::Rgba8
                                                };
                                                StreamingVideoSession::open_with_session_color_and_format(
                                                    backend.toolchain().clone(),
                                                    path.clone(),
                                                    info,
                                                    color,
                                                    process_format,
                                                    hardware_profile,
                                                    compare_session,
                                                    make_frame_ready(),
                                                )
                                                .map(Arc::new)
                                                .map_err(|error| error.to_string())
                                            }
                                            Err(probe_error) => Err(probe_error.to_string()),
                                        }
                                    } else {
                                        match ffi_err {
                                            Some(Err(err)) => Err(err.to_string()),
                                            _ => Err("no FFmpeg backend available".to_owned()),
                                        }
                                    }
                                }
                            };
                            notify(
                                &ui_tx,
                                &ctx,
                                UiMessage::CompareSlotVideoOpened {
                                    slot_id,
                                    generation,
                                    path,
                                    result,
                                },
                            );
                        }
                        VideoWorkerCommand::Step {
                            ui_session,
                            engine_session,
                            path,
                            frame_index,
                            seek_generation,
                        } => {
                            let engine = lazy_engine.get_or_insert_with(|| {
                                let decode_backend: Arc<dyn VideoDecodeBackend> =
                                    if let Some(api) = ffi_api.as_ref() {
                                        Arc::new(FfmpegFfiBackend::new(Arc::clone(api)))
                                    } else if let Some(backend) = process_backend.as_ref() {
                                        Arc::clone(backend) as Arc<dyn VideoDecodeBackend>
                                    } else {
                                        unreachable!(
                                            "video worker is only spawned when a backend exists"
                                        )
                                    };
                                Arc::new(StudioVideoEngine::new(
                                    decode_backend,
                                    hardware_profile,
                                    None,
                                ))
                            });
                            let result = engine
                                .step_to_frame(engine_session, &path, frame_index)
                                .map(|step| step.frame)
                                .map_err(|error| error.to_string());
                            notify(
                                &ui_tx,
                                &ctx,
                                UiMessage::VideoFrameReady {
                                    ui_session,
                                    engine_session,
                                    frame_index,
                                    seek_generation,
                                    result,
                                },
                            );
                        }
                    }
                }
            }
        });
}

/// Wraps a decoded video frame in the viewer's decoded-image metadata.
/// The frame itself is produced by the video worker.
fn video_decoded_image(frame: &DecodedVideoFrame) -> DecodedImage {
    DecodedImage {
        buffer: Arc::new(PixelBuffer {
            width: frame.width,
            height: frame.height,
            rgba8: frame.rgba8.clone(),
        }),
        color: ColorMetadata::default(),
        source_format: "video".to_owned(),
        has_icc_profile: false,
        file_size_bytes: 0,
    }
}

/// Converts a pointer position to normalized image coordinates. Invalid
/// rectangles and NaN coordinates are mapped deterministically to zero.
fn normalized_canvas_point(rect: Rect, pos: Pos2) -> [f32; 2] {
    let width = rect.width();
    let height = rect.height();
    if !width.is_finite() || !height.is_finite() || width <= 0.0 || height <= 0.0 {
        return [0.0, 0.0];
    }
    let clamp = |value: f32| {
        if value.is_nan() {
            0.0
        } else {
            value.clamp(0.0, 1.0)
        }
    };
    [
        clamp((pos.x - rect.min.x) / width),
        clamp((pos.y - rect.min.y) / height),
    ]
}

/// Active corner-handle drag state for resizing a text annotation with its
/// opposite corner pinned in place.
#[derive(Clone, Copy)]
struct TextResizeState {
    index: usize,
    corner: crate::panels::TextResizeCorner,
    opposite_box: Pos2,
    opposite_text: Pos2,
    start_dist: f32,
    start_size: f32,
    undo_recorded: bool,
}

/// The native viewer application.
struct PgsCueCache {
    cue_start_ns: u64,
    canvas_width: u16,
    canvas_height: u16,
    textures: Vec<(TextureHandle, u16, u16, u16, u16)>,
    raw_bitmaps: Vec<(u16, u16, u16, u16, Vec<u8>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpdifFeederCmd {
    PlayFrom(u64),
    Pause,
    Shutdown,
}

struct SpdifFeederState {
    generation: u64,
    acked_generation: u64,
    cmd: SpdifFeederCmd,
    dead: bool,
}

struct SpdifFeederControl {
    state: Mutex<SpdifFeederState>,
    cmd_cv: Condvar,
    ack_cv: Condvar,
    interrupt: std::sync::atomic::AtomicBool,
}

impl SpdifFeederControl {
    fn new(initial_pts_ns: u64) -> Self {
        Self {
            state: Mutex::new(SpdifFeederState {
                generation: 1,
                acked_generation: 0,
                cmd: SpdifFeederCmd::PlayFrom(initial_pts_ns),
                dead: false,
            }),
            cmd_cv: Condvar::new(),
            ack_cv: Condvar::new(),
            interrupt: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn pause_and_wait(&self) {
        use std::sync::atomic::Ordering;
        self.interrupt.store(true, Ordering::Release);
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.dead {
            return;
        }
        state.generation = state.generation.saturating_add(1);
        let target = state.generation;
        state.cmd = SpdifFeederCmd::Pause;
        self.cmd_cv.notify_all();
        while !state.dead && state.acked_generation < target {
            state = match self.ack_cv.wait(state) {
                Ok(s) => s,
                Err(_) => return,
            };
        }
    }

    fn resume_from(&self, pts_ns: u64) -> bool {
        use std::sync::atomic::Ordering;
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.dead {
            return false;
        }
        self.interrupt.store(false, Ordering::Release);
        state.generation = state.generation.saturating_add(1);
        state.cmd = SpdifFeederCmd::PlayFrom(pts_ns);
        self.cmd_cv.notify_all();
        true
    }

    fn request_shutdown(&self) {
        use std::sync::atomic::Ordering;
        self.interrupt.store(true, Ordering::Release);
        if let Ok(mut state) = self.state.lock() {
            state.generation = state.generation.saturating_add(1);
            state.cmd = SpdifFeederCmd::Shutdown;
            self.cmd_cv.notify_all();
        }
    }
}

struct PersistentSpdifFeeder {
    video_path: PathBuf,
    stream_index: usize,
    control: Arc<SpdifFeederControl>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PersistentSpdifFeeder {
    fn matches(&self, video_path: &Path, stream_index: usize) -> bool {
        self.stream_index == stream_index && self.video_path == video_path
    }

    fn shutdown(&mut self) {
        self.control.request_shutdown();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Manages a Windows WASAPI Exclusive IEC 61937 bitstream stream fed primarily
/// by a persistent in-process FFmpeg LGPL FFI session (`FfmpegFfiSpdifSession`)
/// with automatic fallback to `ffmpeg -c:a copy -f spdif pipe:1`.
///
/// Keeps both the WASAPI Exclusive HDMI link and the input `AVFormatContext`
/// open across seeks and scrubbing so neither HDMI re-handshake nor file
/// re-open/probing occurs on seek.
struct BitstreamAudioPlayer {
    stream: BitstreamOutputStream,
    requested_codec: BitstreamCodec,
    source_sample_rate: u32,
    ffi_feeder: Option<PersistentSpdifFeeder>,
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
    child: Arc<Mutex<Option<std::process::Child>>>,
    feeder_handle: Option<std::thread::JoinHandle<()>>,
}

impl BitstreamAudioPlayer {
    #[allow(clippy::too_many_arguments)]
    fn try_start(
        ffi_api: Option<Arc<FfmpegFfiApi>>,
        toolchain: Option<FfmpegToolchain>,
        video_path: &Path,
        stream_index: usize,
        codec: BitstreamCodec,
        source_sample_rate: u32,
        source_channels: u16,
        pts_ns: u64,
        muted: bool,
    ) -> Option<Self> {
        let stream =
            match BitstreamOutputStream::try_open(codec, source_sample_rate, source_channels) {
                Ok(s) => s,
                Err(_) if codec == BitstreamCodec::DtsHd => BitstreamOutputStream::try_open(
                    BitstreamCodec::Dts,
                    source_sample_rate,
                    source_channels,
                )
                .ok()?,
                Err(_) => return None,
            };
        let mut player = Self {
            stream,
            requested_codec: codec,
            source_sample_rate,
            ffi_feeder: None,
            stop_flag: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            child: Arc::new(Mutex::new(None)),
            feeder_handle: None,
        };
        if !player.reseek(ffi_api, toolchain, video_path, stream_index, pts_ns, muted) {
            return None;
        }
        Some(player)
    }

    fn matches(&self, codec: BitstreamCodec, source_sample_rate: u32) -> bool {
        self.requested_codec == codec && self.source_sample_rate == source_sample_rate
    }

    fn stop_fallback_feeder(&mut self) {
        self.stop_flag
            .store(true, std::sync::atomic::Ordering::Release);
        if let Ok(mut guard) = self.child.lock() {
            if let Some(child) = guard.as_mut() {
                let _ = child.kill();
            }
        }
        if let Some(handle) = self.feeder_handle.take() {
            let _ = handle.join();
        }
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut child) = guard.take() {
                let _ = child.wait();
            }
        }
    }

    /// Pauses the active spdif feeder and flushes queued bytes while keeping
    /// both the WASAPI Exclusive HDMI output and the in-process FFI demuxer
    /// session open (outputs clean digital silence).
    fn pause_feeder(&mut self) {
        if let Some(feeder) = self.ffi_feeder.as_ref() {
            feeder.control.pause_and_wait();
        }
        self.stop_fallback_feeder();
        self.stream.queue().clear();
    }

    /// Seeks the spdif feeder to `pts_ns`, reusing both the open WASAPI
    /// Exclusive stream and (for the same file/track) the open in-process
    /// `FfmpegFfiSpdifSession` so seeks perform only a single `av_seek_frame`.
    fn reseek(
        &mut self,
        ffi_api: Option<Arc<FfmpegFfiApi>>,
        toolchain: Option<FfmpegToolchain>,
        video_path: &Path,
        stream_index: usize,
        pts_ns: u64,
        muted: bool,
    ) -> bool {
        self.stream.set_muted(muted);

        // Instant fast path: reuse persistent in-process FFI demuxer thread.
        if let Some(feeder) = self.ffi_feeder.as_ref() {
            if feeder.matches(video_path, stream_index) {
                feeder.control.pause_and_wait();
                self.stream.queue().clear();
                if feeder.control.resume_from(pts_ns) {
                    return true;
                }
            }
        }

        // File/track changed or previous persistent feeder died: shut it down cleanly.
        if let Some(mut old_feeder) = self.ffi_feeder.take() {
            old_feeder.shutdown();
        }
        self.stop_fallback_feeder();
        self.stream.queue().clear();

        let can_try_ffi = ffi_api
            .as_ref()
            .is_some_and(|api| api.supports_spdif_muxing());
        if !can_try_ffi && toolchain.is_none() {
            return false;
        }

        let active_codec = self.stream.codec();
        let is_dtshd = active_codec.needs_dtshd_rate();
        let path_owned = video_path.to_path_buf();
        let queue = self.stream.queue();

        // Persistent in-process FFI feeder thread.
        if can_try_ffi {
            if let Some(api) = ffi_api {
                let control = Arc::new(SpdifFeederControl::new(pts_ns));
                let ctrl_thread = Arc::clone(&control);
                let child_ref = Arc::clone(&self.child);
                let path_for_thread = path_owned.clone();
                let Ok(handle) = std::thread::Builder::new()
                    .name("stanish-spdif-feeder".into())
                    .spawn(move || {
                        use std::io::Read;
                        use std::sync::atomic::Ordering;

                        let push_all = |data: &[u8]| -> bool {
                            let mut offset = 0usize;
                            while offset < data.len()
                                && !ctrl_thread.interrupt.load(Ordering::Acquire)
                            {
                                let pushed = queue.push(&data[offset..]);
                                offset += pushed;
                                if offset < data.len() {
                                    std::thread::sleep(Duration::from_millis(2));
                                }
                            }
                            !ctrl_thread.interrupt.load(Ordering::Acquire)
                        };

                        match FfmpegFfiSpdifSession::open(api, &path_for_thread, stream_index) {
                            Ok(mut session) => loop {
                                let (run_gen, target_pts) = {
                                    let Ok(mut state) = ctrl_thread.state.lock() else {
                                        return;
                                    };
                                    loop {
                                        match state.cmd {
                                            SpdifFeederCmd::Shutdown => {
                                                state.acked_generation = state.generation;
                                                state.dead = true;
                                                ctrl_thread.ack_cv.notify_all();
                                                return;
                                            }
                                            SpdifFeederCmd::Pause => {
                                                if state.acked_generation != state.generation {
                                                    state.acked_generation = state.generation;
                                                    ctrl_thread.ack_cv.notify_all();
                                                }
                                            }
                                            SpdifFeederCmd::PlayFrom(pts) => {
                                                if state.acked_generation != state.generation {
                                                    break (state.generation, pts);
                                                }
                                            }
                                        }
                                        state = match ctrl_thread.cmd_cv.wait(state) {
                                            Ok(s) => s,
                                            Err(_) => return,
                                        };
                                    }
                                };

                                let mut wrote_any = false;
                                let res = session.stream_from(
                                    target_pts,
                                    is_dtshd,
                                    &ctrl_thread.interrupt,
                                    |chunk| {
                                        if !chunk.is_empty() {
                                            wrote_any = true;
                                        }
                                        push_all(chunk)
                                    },
                                );

                                let Ok(mut state) = ctrl_thread.state.lock() else {
                                    return;
                                };
                                if res.is_err() && !ctrl_thread.interrupt.load(Ordering::Acquire) {
                                    state.dead = true;
                                    state.acked_generation = state.generation;
                                    ctrl_thread.ack_cv.notify_all();
                                    drop(state);
                                    if !wrote_any {
                                        if let Some(ref tc) = toolchain {
                                            if let Ok(mut child) = spawn_spdif_passthrough_ffmpeg(
                                                tc,
                                                &path_for_thread,
                                                stream_index,
                                                target_pts,
                                                is_dtshd,
                                            ) {
                                                if let Some(mut stdout) = child.stdout.take() {
                                                    let ok_store =
                                                        if let Ok(mut guard) = child_ref.lock() {
                                                            if ctrl_thread
                                                                .interrupt
                                                                .load(Ordering::Acquire)
                                                            {
                                                                let _ = child.kill();
                                                                let _ = child.wait();
                                                                false
                                                            } else {
                                                                *guard = Some(child);
                                                                true
                                                            }
                                                        } else {
                                                            false
                                                        };
                                                    if ok_store {
                                                        let mut buf = [0u8; 8192];
                                                        while !ctrl_thread
                                                            .interrupt
                                                            .load(Ordering::Acquire)
                                                        {
                                                            let n = match stdout.read(&mut buf) {
                                                                Ok(0) | Err(_) => break,
                                                                Ok(n) => n,
                                                            };
                                                            if !push_all(&buf[..n]) {
                                                                break;
                                                            }
                                                        }
                                                        if let Ok(mut guard) = child_ref.lock() {
                                                            if let Some(mut c) = guard.take() {
                                                                let _ = c.kill();
                                                                let _ = c.wait();
                                                            }
                                                        }
                                                    }
                                                } else {
                                                    let _ = child.kill();
                                                    let _ = child.wait();
                                                }
                                            }
                                        }
                                    }
                                    return;
                                }
                                if state.generation == run_gen {
                                    state.acked_generation = run_gen;
                                    ctrl_thread.ack_cv.notify_all();
                                }
                            },
                            Err(_) => {
                                // FFI open failed: mark persistent feeder dead and
                                // fall back to `ffmpeg.exe` for this playback request.
                                if let Ok(mut state) = ctrl_thread.state.lock() {
                                    state.dead = true;
                                    state.acked_generation = state.generation;
                                    ctrl_thread.ack_cv.notify_all();
                                }
                                let Some(toolchain) = toolchain else {
                                    return;
                                };
                                if ctrl_thread.interrupt.load(Ordering::Acquire) {
                                    return;
                                }
                                let Ok(mut child) = spawn_spdif_passthrough_ffmpeg(
                                    &toolchain,
                                    &path_for_thread,
                                    stream_index,
                                    pts_ns,
                                    is_dtshd,
                                ) else {
                                    return;
                                };
                                let Some(mut stdout) = child.stdout.take() else {
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    return;
                                };
                                if let Ok(mut guard) = child_ref.lock() {
                                    if ctrl_thread.interrupt.load(Ordering::Acquire) {
                                        let _ = child.kill();
                                        let _ = child.wait();
                                        return;
                                    }
                                    *guard = Some(child);
                                }
                                let mut buf = [0u8; 8192];
                                while !ctrl_thread.interrupt.load(Ordering::Acquire) {
                                    let n = match stdout.read(&mut buf) {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => n,
                                    };
                                    if !push_all(&buf[..n]) {
                                        break;
                                    }
                                }
                                if let Ok(mut guard) = child_ref.lock() {
                                    if let Some(mut c) = guard.take() {
                                        let _ = c.kill();
                                        let _ = c.wait();
                                    }
                                }
                            }
                        }
                    })
                else {
                    return false;
                };
                self.ffi_feeder = Some(PersistentSpdifFeeder {
                    video_path: path_owned,
                    stream_index,
                    control,
                    handle: Some(handle),
                });
                return true;
            }
        }

        // Pure fallback when FFI is unavailable: `ffmpeg -c:a copy -f spdif pipe:1`.
        let Some(toolchain) = toolchain else {
            return false;
        };
        let stop_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop_flag);
        let child_ref = Arc::clone(&self.child);
        self.stop_flag = stop_flag;

        let Ok(feeder_handle) = std::thread::Builder::new()
            .name("stanish-spdif-feeder".into())
            .spawn(move || {
                use std::io::Read;
                use std::sync::atomic::Ordering;

                let push_all = |data: &[u8]| -> bool {
                    let mut offset = 0usize;
                    while offset < data.len() && !stop_thread.load(Ordering::Acquire) {
                        let pushed = queue.push(&data[offset..]);
                        offset += pushed;
                        if offset < data.len() {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                    !stop_thread.load(Ordering::Acquire)
                };

                let Ok(mut child) = spawn_spdif_passthrough_ffmpeg(
                    &toolchain,
                    &path_owned,
                    stream_index,
                    pts_ns,
                    is_dtshd,
                ) else {
                    return;
                };
                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                };
                if let Ok(mut guard) = child_ref.lock() {
                    if stop_thread.load(Ordering::Acquire) {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                    *guard = Some(child);
                }

                let mut buf = [0u8; 8192];
                while !stop_thread.load(Ordering::Acquire) {
                    let n = match stdout.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    if !push_all(&buf[..n]) {
                        break;
                    }
                }
                if let Ok(mut guard) = child_ref.lock() {
                    if let Some(mut c) = guard.take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                }
            })
        else {
            return false;
        };
        self.feeder_handle = Some(feeder_handle);
        true
    }

    fn active_label(&self) -> &'static str {
        self.stream.codec().display_name()
    }

    fn is_alive(&self) -> bool {
        self.stream.is_alive()
    }

    fn set_muted(&self, muted: bool) {
        self.stream.set_muted(muted);
    }

    fn stop(&mut self) {
        if let Some(mut feeder) = self.ffi_feeder.take() {
            feeder.shutdown();
        }
        self.stop_fallback_feeder();
        self.stream.queue().clear();
        self.stream.stop();
    }
}

impl Drop for BitstreamAudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct StudioViewer {
    state: ViewerState,
    canvas: Canvas,
    config_path: PathBuf,
    loader: Arc<AsyncImageLoader>,
    ui_tx: Sender<UiMessage>,
    ui_rx: Receiver<UiMessage>,
    dir_tx: Sender<Option<PathBuf>>,
    shared: Arc<Mutex<WatcherShared>>,
    launcher: ExternalAppLauncher,
    clipboard: Arc<dyn ClipboardBridge>,
    association: Arc<dyn OsAssociationBridge>,
    initial_path: Option<PathBuf>,
    image_texture: Option<TextureHandle>,
    nearest_blend_texture: Option<TextureHandle>,
    /// Bounded cache of small downsampled mip levels (indexed by `mip_level`,
    /// retaining only levels `<= MAX_CACHED_MIP_BYTES` so large 4K/6K mip
    /// intermediates never stay resident in CPU RAM).
    mip_cache: HashMap<usize, (usize, usize, Vec<u8>)>,
    image_texture_mip_level: usize,
    psd_color_image: Option<Arc<egui::ColorImage>>,
    wgpu_render_state: Option<eframe::egui_wgpu::RenderState>,
    hdr_presenter: Option<WindowsHdrPresenter>,
    /// True when the most recent video frame was presented via native Windows HDR10.
    last_native_hdr_presented: bool,
    /// True when native HDR10 was paused solely because fullscreen chrome or a popup is open.
    last_hdr_paused_by_chrome_only: bool,
    /// Delays `hdr_presenter.hide()` until both >=2 frames and >=35ms have elapsed
    /// after switching to the wgpu fallback (immune to high-polling-rate mouse
    /// bursts) so wgpu's live video frame is latched by DWM before DirectComposition
    /// detaches.
    hdr_hide_delay_frames: u8,
    hdr_hide_not_before: Option<Instant>,
    /// Last timestamp when native HDR DirectComposition presentation flipped
    /// between active and hidden, used to detect rapid HDR/MPO flapping.
    last_hdr_present_flip_at: Option<Instant>,
    /// Debounced deadline to reopen WASAPI Exclusive HDMI bitstream audio after
    /// HDR toggles or rapid fullscreen HDR/MPO transitions.
    bitstream_hdr_resync_at: Option<Instant>,
    /// Persisted UI quick-toggle: forces HDR videos to BT.2390 SDR tone-mapping when `true`.
    hdr_force_sdr: bool,
    /// Persisted UI quick-toggle: enables NVIDIA RTX Video HDR (SDR→HDR10) on SDR videos.
    rtx_hdr_enabled: bool,
    /// Persisted UI quick-toggle: bypasses the configured GPU upscaler (`補正なし`) when `true`.
    upscaler_bypass: bool,
    /// Open state of the HDR10 Dynamic Tone Mapping side panel (`Alt+H`).
    hdr_dtm_panel_open: bool,
    /// Monotonic generation counter for async config saves so stale `ConfigSaved`
    /// completions never overwrite newer in-memory UI edits.
    config_save_generation: std::sync::atomic::AtomicU64,
    #[cfg(feature = "experimental-dynamic-hdr")]
    exp_dynamic_hdr: ExpDynamicHdrConfig,
    /// Bottom-bar hover tooltip `(text, anchor_x_logical)` routed to the top
    /// DirectComposition overlay visual while native HDR10 is active.
    hdr_overlay_tooltip: Option<(String, f32)>,
    /// Active background session currently reloading native full-resolution
    /// pixels for an oversized Tier-1 still image when the user zooms in.
    full_res_upgrade_in_flight: Option<SessionId>,
    current_storage_locality: StorageLocality,
    deferred_neighbor_prefetch: bool,
    placeholder: Option<TextureHandle>,
    texture_filter: Option<ScaleFilterMode>,
    pointer_over_chrome: bool,
    file_dialog_open: bool,
    settings_draft: SettingsDraft,
    psd: PsdSessionState,
    annotate: AnnotationSessionState,
    annotation_drawing: bool,
    pen_filtered_pos: Option<Pos2>,
    pen_live_tip: Option<[f32; 2]>,
    pen_last_sample: Option<(Pos2, Instant)>,
    eraser_last_pos: Option<[f32; 2]>,
    eraser_undo_recorded: bool,
    inline_text_anchor: Option<([f32; 2], u64)>,
    inline_text_editing_index: Option<usize>,
    inline_text_focus_pending: bool,
    inline_text_rect: Option<Rect>,
    selected_text_index: Option<usize>,
    dragging_text: Option<(usize, [f32; 2], Pos2, bool)>,
    resizing_text: Option<TextResizeState>,
    brush_size_drag: Option<(Pos2, f32)>,
    text_size_slider_undo_armed: bool,
    last_text_click: Option<(usize, Instant)>,
    video: VideoSessionState,
    effective_hardware_profile: viewer_core::config::HardwareProfilePref,
    was_minimized: bool,
    paused_by_minimize: bool,
    idle_cache_trimmed: bool,
    video_worker_tx: Option<Sender<VideoWorkerCommand>>,
    video_backend_probed: bool,
    video_ffi_active: bool,
    ffi_api: Option<Arc<FfmpegFfiApi>>,
    psd_worker: Option<Arc<PsdCompositorQueue>>,
    psd_worker_handle: Option<std::thread::JoinHandle<()>>,
    video_backend_error: Option<String>,
    video_engine_session: Option<SessionId>,
    ffmpeg_installing: bool,
    ffmpeg_prompt_open: bool,
    pending_video_path: Option<PathBuf>,
    texture_dirty: bool,
    stream: Option<Arc<StreamingVideoSession>>,
    current_stream_frame: Option<Arc<DecodedVideoFrame>>,
    media_tracks: MediaTrackList,
    selected_audio_track: Option<usize>,
    selected_subtitle_track: Option<usize>,
    live_subtitles: Option<LiveSubtitleSession>,
    pgs_cue_cache: Option<PgsCueCache>,
    audio_player: Option<VideoAudioPlayer>,
    bitstream_player: Option<BitstreamAudioPlayer>,
    /// Fullscreen-only: chrome was revealed by an edge hover trigger or an
    /// explicit panel toggle. Reset on entering fullscreen so panels hide
    /// by default; non-fullscreen rendering ignores this flag.
    fullscreen_chrome_visible: bool,
    /// Bottom edge of the top floating chrome stack (including compare bar)
    /// measured on the previous frame, used for fullscreen keep-open hysteresis.
    last_fs_top_edge: f32,
    /// Last pointer position observed inside the window for cursor auto-hide.
    last_cursor_pos: Option<Pos2>,
    /// Last instant the pointer moved, clicked, or scrolled inside the window.
    last_cursor_move: Instant,
    /// Last minimum inner window width sent to the OS viewport so floating
    /// top islands never overlap when resizing narrower.
    last_min_inner_width: f32,
    /// Measured outer width of the right-side floating top islands from the
    /// previous frame, used to bound inspector drag width cleanly.
    last_top_right_width: f32,
    /// Batch I (P1-9): theme inputs of the style installed in the context.
    style_key: Option<theme::StyleKey>,
    /// Batch I (P1): seek-bar hover thumbnails. One parked worker, one
    /// bounded LRU (< 2 MB) and one GPU texture, all bound to
    /// `thumb_session` and dropped the moment the video changes.
    thumb_session: Option<SessionId>,
    thumb_worker: Option<ThumbnailWorker>,
    thumb_cache: ThumbnailCache,
    thumb_texture: Option<TextureHandle>,
    thumb_texture_frame: Option<u64>,
    thumb_debounce: HoverDebounce,
    update_checking: bool,
    update_applying: bool,
    update_startup_checked: bool,
    update_status_text: Option<String>,
    available_update: Option<crate::updater::ReleaseInfo>,
    update_banner_open: bool,
    update_modal_open: bool,
    update_error_text: Option<String>,
    settings_prev_open: bool,
    shortcuts_modal_open: bool,
    shortcuts_prev_open: bool,
    capturing_shortcut_for: Option<String>,
    shortcut_feedback: Option<String>,
    sequence_export_modal_open: bool,
    sequence_start_frame: u64,
    sequence_end_frame: u64,
    sequence_include_annotations: bool,
    export_progress: Option<String>,
    compare: CompareState,
    checker: Option<crate::checker::CheckerSession>,
}

impl StudioViewer {
    fn new(startup: Startup) -> Self {
        let mut state = ViewerState::new(startup.config);
        state.status_message = Some(
            crate::i18n::strings(state.config.language)
                .welcome_hint
                .to_owned(),
        );
        let settings_draft = SettingsDraft::from_config(&state.config);
        let init_hdr_force_sdr = state.config.hdr_force_sdr;
        let init_rtx_hdr_enabled = state.config.rtx_hdr_enabled;
        let init_upscaler_bypass = state.config.upscaler_bypass;
        let mut annotate = AnnotationSessionState::new();
        annotate.style.stroke_width =
            crate::panels::clamp_stroke_width(state.config.default_stroke_width);
        Self {
            state,
            canvas: Canvas::default(),
            config_path: startup.config_path,
            loader: startup.loader,
            ui_tx: startup.ui_tx,
            ui_rx: startup.ui_rx,
            dir_tx: startup.dir_tx,
            shared: startup.shared,
            launcher: startup.launcher,
            clipboard: startup.clipboard,
            association: startup.association,
            initial_path: startup.initial_path,
            image_texture: None,
            nearest_blend_texture: None,
            mip_cache: HashMap::new(),
            image_texture_mip_level: 0,
            psd_color_image: None,
            wgpu_render_state: startup.wgpu_render_state,
            hdr_presenter: startup.parent_hwnd.and_then(WindowsHdrPresenter::new),
            last_native_hdr_presented: false,
            last_hdr_paused_by_chrome_only: false,
            hdr_hide_delay_frames: 0,
            hdr_hide_not_before: None,
            last_hdr_present_flip_at: None,
            bitstream_hdr_resync_at: None,
            hdr_force_sdr: init_hdr_force_sdr,
            rtx_hdr_enabled: init_rtx_hdr_enabled,
            upscaler_bypass: init_upscaler_bypass,
            hdr_dtm_panel_open: false,
            config_save_generation: std::sync::atomic::AtomicU64::new(0),
            #[cfg(feature = "experimental-dynamic-hdr")]
            exp_dynamic_hdr: ExpDynamicHdrConfig::default(),
            hdr_overlay_tooltip: None,
            full_res_upgrade_in_flight: None,
            current_storage_locality: StorageLocality::LocalFast,
            deferred_neighbor_prefetch: false,
            placeholder: None,
            texture_filter: None,
            pointer_over_chrome: false,
            file_dialog_open: false,
            settings_draft,
            psd: PsdSessionState::new(),
            annotate,
            annotation_drawing: false,
            pen_filtered_pos: None,
            pen_live_tip: None,
            pen_last_sample: None,
            eraser_last_pos: None,
            eraser_undo_recorded: false,
            inline_text_anchor: None,
            inline_text_editing_index: None,
            inline_text_focus_pending: false,
            inline_text_rect: None,
            selected_text_index: None,
            dragging_text: None,
            resizing_text: None,
            brush_size_drag: None,
            text_size_slider_undo_armed: true,
            last_text_click: None,
            video: VideoSessionState::new(),
            effective_hardware_profile: startup.effective_hardware_profile,
            was_minimized: false,
            paused_by_minimize: false,
            idle_cache_trimmed: false,
            video_worker_tx: startup.video_worker_tx,
            video_backend_probed: false,
            video_ffi_active: false,
            ffi_api: None,
            psd_worker: startup.psd_worker,
            psd_worker_handle: startup.psd_worker_handle,
            video_backend_error: startup.video_backend_error,
            video_engine_session: None,
            ffmpeg_installing: false,
            ffmpeg_prompt_open: false,
            pending_video_path: None,
            texture_dirty: false,
            stream: None,
            current_stream_frame: None,
            media_tracks: MediaTrackList::default(),
            selected_audio_track: None,
            selected_subtitle_track: None,
            live_subtitles: None,
            pgs_cue_cache: None,
            audio_player: None,
            bitstream_player: None,
            fullscreen_chrome_visible: false,
            last_fs_top_edge: 0.0,
            last_cursor_pos: None,
            last_cursor_move: Instant::now(),
            last_min_inner_width: 0.0,
            last_top_right_width: 0.0,
            style_key: None,
            thumb_session: None,
            thumb_worker: None,
            thumb_cache: ThumbnailCache::new(),
            thumb_texture: None,
            thumb_texture_frame: None,
            thumb_debounce: HoverDebounce::new(),
            update_checking: false,
            update_applying: false,
            update_startup_checked: false,
            update_status_text: None,
            available_update: None,
            update_banner_open: false,
            update_modal_open: false,
            update_error_text: None,
            settings_prev_open: false,
            shortcuts_modal_open: false,
            shortcuts_prev_open: false,
            capturing_shortcut_for: None,
            shortcut_feedback: None,
            sequence_export_modal_open: false,
            sequence_start_frame: 0,
            sequence_end_frame: 0,
            sequence_include_annotations: true,
            export_progress: None,
            compare: CompareState::new(),
            checker: None,
        }
    }

    fn set_status(&mut self, message: impl Into<String>) {
        self.state
            .set_status_message(message.into(), Instant::now());
    }

    /// Frame index used for annotation overlay, input, and export: the
    /// current video frame when a video is active, otherwise frame 0.
    fn current_frame_index(&self) -> u64 {
        if self.video.active {
            self.video.current_frame
        } else {
            0
        }
    }

    /// Advances playback by one UI tick. The tick records the desired
    /// frame and queues at most one decode per step: while a decode is
    /// in flight, the newer desired frame is requested when that decode
    /// completes instead of building a backlog. Repaint wake scheduling
    /// lives in [`Self::schedule_video_repaint`], called at the end of
    /// `update`, so a play toggle handled later in the same frame is
    /// respected.
    fn tick_video_playback(&mut self, now: Instant) {
        let prev_frame = self.video.current_frame;
        if let Some(target) = self.video.advance_playback(now) {
            if target < prev_frame {
                // Loop wrapped back to start: restart audio from frame 0.
                self.sync_video_audio_from_current_frame();
            }
            let target_is_not_behind_display = self
                .video
                .displayed_frame
                .is_none_or(|displayed| target >= displayed)
                || self.video.explicit_seek_frame == Some(target);
            if target_is_not_behind_display {
                self.video.requested_frame = Some(target);
                if self.video.in_flight_frame.is_none()
                    && self.video.displayed_frame != Some(target)
                {
                    self.request_video_frame(target);
                }
            }
        } else if !self.video.is_playing_intent()
            && self
                .audio_player
                .as_ref()
                .is_some_and(VideoAudioPlayer::is_playing)
        {
            // Playback reached end with loop disabled: stop audio cleanly.
            self.stop_video_audio();
        }
        if self.video.clock.is_playing()
            && self
                .bitstream_player
                .as_ref()
                .is_some_and(|bt| !bt.is_alive())
        {
            // WASAPI Exclusive HDMI endpoint invalidated (e.g. DWM/HDR switch):
            // reopen and re-sync transparently without requiring a manual seek.
            self.bitstream_hdr_resync_at = None;
            self.sync_video_audio_from_current_frame();
        } else if let Some(deadline) = self.bitstream_hdr_resync_at {
            if !self.video.clock.is_playing() || self.bitstream_player.is_none() {
                self.bitstream_hdr_resync_at = None;
            } else if Instant::now() >= deadline {
                self.bitstream_hdr_resync_at = None;
                // Force a full WASAPI Exclusive close + reopen so the HDMI audio
                // driver and AVR re-lock IEC 61937 after fullscreen HDR/MPO
                // transitions even when `IAudioClient` kept returning `S_OK`.
                if let Some(mut old_bt) = self.bitstream_player.take() {
                    old_bt.stop();
                }
                self.sync_video_audio_from_current_frame();
            }
        }
    }

    fn schedule_bitstream_hdr_resync(&mut self) {
        if self.video.clock.is_playing() && self.bitstream_player.is_some() {
            self.bitstream_hdr_resync_at = Some(Instant::now() + Duration::from_millis(400));
        }
    }

    /// Sends a `Step` for `target` to the video worker, tracking it as
    /// the desired frame and as the in-flight decode so stale results
    /// can be discarded.
    fn request_video_frame(&mut self, target: u64) {
        if !self.video.active || self.video.loading {
            return;
        }
        // A forward playback response may already have displayed a newer
        // frame. Do not start another decode for an older desired frame;
        // explicit manual seeks are the exception because they intentionally
        // move backwards.
        let primary_target = target.min(self.video.primary_max_frame_index());
        if self
            .video
            .displayed_frame
            .is_some_and(|displayed| primary_target < displayed)
            && self.video.explicit_seek_frame != Some(target)
        {
            return;
        }
        // Route A: the persistent streaming session serves frames from its
        // bounded window. This path never blocks the UI thread.
        if self.stream.is_some() {
            self.request_stream_frame(target);
            self.sync_compare_video_slots(target);
            return;
        }
        let Some(engine_session) = self.video_engine_session else {
            return;
        };
        let Some(path) = self.state.current_path.clone() else {
            return;
        };
        let Some(tx) = self.video_worker_tx.clone() else {
            self.video.requested_frame = None;
            self.video.in_flight_frame = None;
            self.video.in_flight_generation = None;
            self.video.pause();
            self.set_status("Video worker is unavailable; video playback is paused.".to_owned());
            return;
        };
        self.video.requested_frame = Some(target);
        // Keep at most one decode outstanding. A newer desired frame is
        // recorded here and queued when the current response arrives;
        // the worker also coalesces any commands already in its queue.
        if self.video.in_flight_frame.is_some() {
            return;
        }
        self.video.in_flight_frame = Some(target);
        self.video.in_flight_generation = Some(self.video.seek_generation);
        if tx
            .send(VideoWorkerCommand::Step {
                ui_session: self.state.current_session,
                engine_session,
                path,
                frame_index: target,
                seek_generation: self.video.seek_generation,
            })
            .is_err()
        {
            self.video_worker_tx = None;
            self.video.requested_frame = None;
            self.video.in_flight_frame = None;
            self.video.in_flight_generation = None;
            self.video.pause();
            self.set_status("Video worker disconnected; video playback is unavailable.".to_owned());
        }
    }

    /// Polls the streaming session for exactly `target`. A
    /// nearest-earlier frame returned for a near-forward miss is *not*
    /// displayed as the requested frame: the reader keeps decoding
    /// forward (prefetch is preserved) and the next `frame_ready`
    /// notification retries, but the playback clock is held so it cannot
    /// run ahead of the undecided target. Only an exact hit is handed to
    /// [`Self::display_stream_frame`], which resumes a held clock.
    fn request_stream_frame(&mut self, target: u64) {
        self.video.requested_frame = Some(target);
        let Some(session) = self.stream.clone() else {
            return;
        };
        if let Some(error) = session.latest_error() {
            self.video.pause();
            self.set_status(format!("Video decode failed: {error}"));
            return;
        }
        let primary_target = target.min(self.video.primary_max_frame_index());
        let requested = session.request_frame(primary_target);
        if self.video.scrubber_dragging {
            // Prefer an exact requested frame when it has arrived. The
            // retained preview is only a fallback for an in-flight seek;
            // otherwise a newer decoder generation could mask the final
            // target until ScrubEnded.
            if let Some(frame) = requested.filter(|frame| frame.frame_index == primary_target) {
                self.display_stream_frame(&frame);
            } else if let Some(frame) = session.latest_stream_frame() {
                self.display_stream_frame(&frame);
            }
            return;
        }
        match requested {
            Some(frame) if frame.frame_index == primary_target => {
                self.display_stream_frame(&frame);
            }
            Some(_) | None => {
                self.video.begin_hold(target);
            }
        }
    }

    fn step_video_delta(&mut self, delta: i64) {
        // Batch F (P0-1): a frame step is an explicit pause. Cancel any
        // seek-hold auto-resume, otherwise `display_stream_frame` would
        // restart playback when the stepped frame arrives (hotkey path).
        self.stop_video_audio();
        if let Some(target) = self.video.step_delta(delta) {
            self.request_video_frame(target);
        }
    }

    /// Toggles play/pause. `play()` resets `last_tick`, releases any stale
    /// still/mip/thumbnail caches when playback starts, and requests the
    /// current frame so the wake schedule starts cleanly.
    fn toggle_video_play_pause(&mut self) {
        if self.video.active && !self.video.loading {
            self.video.toggle_play_pause(Instant::now());
            if self.video.is_playing_intent() {
                self.release_still_and_transient_caches_on_play();
                self.request_video_frame(self.video.current_frame);
            }
            self.sync_video_audio_from_current_frame();
        }
    }

    /// Whole-second seek (MPC-BE Left/Right) that preserves the playback
    /// state: a playing session resumes from the new position, a paused
    /// session stays paused.
    fn seek_video_seconds(&mut self, seconds: i64) {
        if let Some(target) = self
            .video
            .seek_delta_preserve_playback(self.video.seek_seconds_frames(seconds), Instant::now())
        {
            self.request_video_frame(target);
            self.sync_video_audio_from_current_frame();
        }
    }

    fn resolve_ffmpeg_toolchain(&self) -> Option<FfmpegToolchain> {
        let managed = managed_ffmpeg_dir(&self.config_path);
        let explicit = managed.is_dir().then_some(managed.as_path());
        FfmpegToolchain::resolve(explicit)
            .or_else(|_| FfmpegToolchain::resolve(None))
            .ok()
    }

    fn current_ffi_api(&self) -> Option<Arc<FfmpegFfiApi>> {
        self.ffi_api
            .clone()
            .or_else(|| self.stream.as_ref().and_then(|s| s.ffi_api().cloned()))
    }

    fn current_video_pts_ns(&self) -> u64 {
        if let Some(frame) = self.current_stream_frame.as_ref() {
            if frame.frame_index == self.video.current_frame
                && (frame.pts_ns > 0 || frame.frame_index == 0)
            {
                return frame.pts_ns;
            }
        }
        self.video.pts_for_frame(self.video.current_frame)
    }

    fn stop_video_audio(&mut self) {
        if let Some(player) = self.audio_player.as_mut() {
            player.stop();
        }
        if let Some(mut bt) = self.bitstream_player.take() {
            bt.stop();
        }
    }

    fn clear_advanced_media_state(&mut self) {
        self.stop_video_audio();
        self.media_tracks = MediaTrackList::default();
        self.selected_audio_track = None;
        self.selected_subtitle_track = None;
        if let Some(mut sub) = self.live_subtitles.take() {
            sub.stop();
        }
        self.pgs_cue_cache = None;
    }

    fn sync_video_audio_from_current_frame(&mut self) {
        if !self.video.active || self.video.loading {
            self.stop_video_audio();
            return;
        }
        // While video is in a brief seek-hold (`is_playing_intent() && !clock.is_playing()`),
        // silence the feeder without tearing down the WASAPI Exclusive HDMI link so the AV
        // receiver keeps its bitstream lock and resumes instantaneously on frame arrival.
        if !self.video.clock.is_playing() {
            if self.video.is_playing_intent() {
                if let Some(player) = self.audio_player.as_mut() {
                    player.stop();
                }
                if let Some(bt) = self.bitstream_player.as_mut() {
                    bt.pause_feeder();
                }
            } else {
                self.stop_video_audio();
            }
            return;
        }
        let Some(track_idx) = self.selected_audio_track else {
            self.stop_video_audio();
            return;
        };
        let Some(track) = self.media_tracks.audio_tracks.get(track_idx).cloned() else {
            self.stop_video_audio();
            return;
        };
        let stream_index = track.stream_index;
        let Some(video_path) = self.state.current_path.clone() else {
            self.stop_video_audio();
            return;
        };
        let ffi_api = self.current_ffi_api();
        let toolchain = self.resolve_ffmpeg_toolchain();
        if ffi_api.is_none() && toolchain.is_none() {
            self.stop_video_audio();
            return;
        }
        let pts_ns = self.current_video_pts_ns();
        let speed = self.video.clock.speed();
        let volume = self.video.volume;
        let muted = self.video.muted;
        let advanced = self.state.config.advanced_video_player;
        // When advanced mode is OFF, always play clean 2.0ch stereo PCM (never bitstream).
        let stereo_downmix = !advanced || self.state.config.audio_stereo_downmix;
        let allow_bitstream = advanced
            && self.state.config.audio_bitstream_passthrough
            && !stereo_downmix
            && (speed - 1.0).abs() < 1e-3;

        // Try Windows WASAPI Exclusive IEC 61937 bitstream passthrough when
        // enabled, at 1.0x speed, and the track codec supports bitstream output.
        if allow_bitstream {
            if let Some(codec) =
                BitstreamCodec::from_codec_and_profile(&track.codec, track.profile.as_deref())
            {
                // Fast path: reuse the already-open WASAPI Exclusive stream on seeks
                // within the same format (avoids 500–1200 ms HDMI AVR re-handshake).
                if let Some(bt) = self.bitstream_player.as_mut() {
                    if bt.is_alive()
                        && bt.matches(codec, track.sample_rate)
                        && bt.reseek(
                            ffi_api.clone(),
                            toolchain.clone(),
                            &video_path,
                            stream_index,
                            pts_ns,
                            muted,
                        )
                    {
                        return;
                    }
                }
                // Release any existing PCM or mismatched Exclusive stream first so WASAPI
                // Exclusive acquisition is never blocked by our own handle.
                if let Some(mut old_pcm) = self.audio_player.take() {
                    old_pcm.stop();
                }
                if let Some(mut old_bt) = self.bitstream_player.take() {
                    old_bt.stop();
                }
                if let Some(bt) = BitstreamAudioPlayer::try_start(
                    ffi_api.clone(),
                    toolchain.clone(),
                    &video_path,
                    stream_index,
                    codec,
                    track.sample_rate,
                    track.channels,
                    pts_ns,
                    muted,
                ) {
                    self.bitstream_player = Some(bt);
                    return;
                }
            }
        }

        // Fall back to multi-channel PCM (release any active Exclusive stream first).
        if let Some(mut old_bt) = self.bitstream_player.take() {
            old_bt.stop();
        }
        if self.audio_player.is_none() {
            match VideoAudioPlayer::try_new() {
                Ok(player) => self.audio_player = Some(player),
                Err(_) => return,
            }
        }
        if let Some(player) = self.audio_player.as_mut() {
            player.set_volume(volume);
            player.set_muted(muted);
            player.start_from(
                ffi_api,
                toolchain.as_ref(),
                &video_path,
                stream_index,
                pts_ns,
                speed,
                stereo_downmix,
            );
        }
    }

    fn spawn_media_track_probe(&self, ctx: &Context, ui_session: SessionId, path: PathBuf) {
        let Some(toolchain) = self.resolve_ffmpeg_toolchain() else {
            return;
        };
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Ok(tracks) = probe_media_tracks(&toolchain, &path) {
                notify(
                    &ui_tx,
                    &ctx,
                    UiMessage::MediaTracksProbed { ui_session, tracks },
                );
            }
        });
    }

    fn start_live_subtitle_from_current_frame(&mut self) {
        if let Some(mut old) = self.live_subtitles.take() {
            old.stop();
        }
        self.pgs_cue_cache = None;
        if !self.state.config.advanced_video_player || !self.video.active || self.video.loading {
            return;
        }
        let Some(track_index) = self.selected_subtitle_track else {
            return;
        };
        let Some(track) = self.media_tracks.subtitle_tracks.get(track_index).cloned() else {
            return;
        };
        if !track.is_supported() {
            return;
        }
        let is_pgs = track.is_pgs_bitmap();
        match track.source {
            SubtitleSource::External(path) => {
                match LiveSubtitleSession::open_external(&path, is_pgs) {
                    Ok(session) => self.live_subtitles = Some(session),
                    Err(err) => self.set_status(format!("Subtitle load failed: {err}")),
                }
            }
            SubtitleSource::Embedded { stream_index } => {
                let Some(video_path) = self.state.current_path.clone() else {
                    return;
                };
                let ffi_api = self.current_ffi_api();
                let toolchain = self.resolve_ffmpeg_toolchain();
                if ffi_api.is_none() && toolchain.is_none() {
                    return;
                }
                let pts_ns = self.current_video_pts_ns();
                self.live_subtitles = Some(LiveSubtitleSession::open_embedded(
                    ffi_api,
                    toolchain.as_ref(),
                    &video_path,
                    stream_index,
                    is_pgs,
                    pts_ns,
                ));
            }
        }
    }

    /// Displays a streamed frame: advances the session state, marks the
    /// texture dirty on index change only, and resumes the clock that
    /// was held for a pending seek once its target frame arrives.
    /// Frames stamped with a stale generation — either not the current
    /// UI session or not the active stream's session — are discarded
    /// before any state changes (AGENTS.md invariant 7).
    fn display_stream_frame(&mut self, frame: &Arc<DecodedVideoFrame>) {
        if frame.session_id != self.state.current_session {
            return;
        }
        if let Some(session) = self.stream.as_ref() {
            if frame.session_id != session.session_id() {
                return;
            }
        }
        if self.video.scrubber_dragging {
            if self
                .current_stream_frame
                .as_ref()
                .is_none_or(|shown| shown.frame_index != frame.frame_index)
            {
                self.current_stream_frame = Some(Arc::clone(frame));
                self.texture_dirty = true;
            }
            return;
        }
        if !self.video.accept_video_frame(frame.frame_index) {
            return;
        }
        if self
            .current_stream_frame
            .as_ref()
            .is_none_or(|shown| !Arc::ptr_eq(shown, frame))
        {
            self.current_stream_frame = Some(Arc::clone(frame));
            self.texture_dirty = true;
        }
        if self
            .video
            .release_hold_if_reached(frame.frame_index, Instant::now())
        {
            self.sync_video_audio_from_current_frame();
        }
    }

    /// Atomically exits scrub-preview mode and commits an exact playback seek
    /// to `target` without leaving a race window between `clear_stream_preview`
    /// and `request_frame`.
    fn finish_scrub_stream_frame(&mut self, target: u64) {
        self.video.requested_frame = Some(target);
        let Some(session) = self.stream.clone() else {
            self.request_video_frame(target);
            return;
        };
        if let Some(error) = session.latest_error() {
            self.video.pause();
            self.set_status(format!("Video decode failed: {error}"));
            return;
        }
        let primary_target = target.min(self.video.primary_max_frame_index());
        match session.finish_scrub_seek(primary_target) {
            Some(frame) if frame.frame_index == primary_target => {
                self.display_stream_frame(&frame);
            }
            Some(_) | None => {
                self.video.begin_hold(target);
            }
        }
        self.finish_scrub_compare_video_slots(target);
    }

    fn handle_video_action(&mut self, ctx: &Context, action: VideoPanelAction) {
        // Any user action cancels a pending auto-resume of the clock that
        // was paused while a stream seek was in flight, unless explicitly
        // carried across a scrub or consecutive click-seek below.
        //
        // Batch F (P0-1): only transport actions (play/pause, step, seek,
        // scrub) consume the hold. Non-transport actions (volume, mute,
        // speed, loop, zoom, timecode, annotation) keep it, so changing the
        // volume during a pending seek no longer leaves playback paused.
        match action {
            VideoPanelAction::TogglePlayPause => {
                self.toggle_video_play_pause();
            }
            VideoPanelAction::StepBack => {
                self.stop_video_audio();
                self.step_video_delta(-1);
            }
            VideoPanelAction::StepForward => {
                self.stop_video_audio();
                self.step_video_delta(1);
            }
            VideoPanelAction::SeekFrame(frame) => {
                if let Some(target) = self.video.seek_to_frame(frame) {
                    self.request_video_frame(target);
                    self.sync_video_audio_from_current_frame();
                }
            }
            VideoPanelAction::ScrubStarted => {
                // Silence feeder during scrub drag while keeping WASAPI Exclusive
                // HDMI lock alive if playing so sound returns immediately on drop.
                if let Some(player) = self.audio_player.as_mut() {
                    player.stop();
                }
                if let Some(bt) = self.bitstream_player.as_mut() {
                    bt.pause_feeder();
                }
                self.video.begin_scrub();
                self.state.video_scrubbing = true;
                if let Some(session) = self.stream.as_ref() {
                    session.begin_stream_preview();
                }
                for slot in self.compare.secondary_slots.iter().flatten() {
                    if let Some(session) = slot.stream.as_ref() {
                        session.begin_stream_preview();
                    }
                }
            }
            VideoPanelAction::ScrubEnded(frame) => {
                self.state.video_scrubbing = false;
                let was_scrubbing = self.video.scrubber_dragging;
                let target = if was_scrubbing {
                    self.video.end_scrub(frame, Instant::now())
                } else {
                    self.video.seek_to_frame(frame)
                };
                if let Some(target) = target {
                    if self.stream.is_some() {
                        self.finish_scrub_stream_frame(target);
                    } else {
                        self.request_video_frame(target);
                    }
                } else {
                    if let Some(session) = self.stream.as_ref() {
                        session.clear_stream_preview();
                    }
                    for slot in self.compare.secondary_slots.iter().flatten() {
                        if let Some(session) = slot.stream.as_ref() {
                            session.clear_stream_preview();
                        }
                    }
                }
                self.sync_video_audio_from_current_frame();
            }
            VideoPanelAction::SetSpeed(speed) => {
                self.video.set_speed(speed);
                self.sync_video_audio_from_current_frame();
            }
            VideoPanelAction::CycleTimecodeMode => {
                self.video.cycle_timecode_mode();
            }
            VideoPanelAction::ToggleLoop => {
                self.video.loop_enabled = !self.video.loop_enabled;
                if let Some(stream) = &self.stream {
                    stream.set_loop_enabled(self.video.loop_enabled);
                }
                for slot in self.compare.secondary_slots.iter().flatten() {
                    if let Some(stream) = slot.stream.as_ref() {
                        stream.set_loop_enabled(self.video.loop_enabled);
                    }
                }
            }
            VideoPanelAction::ToggleMute => {
                self.video.toggle_mute();
                if let Some(player) = self.audio_player.as_mut() {
                    player.set_muted(self.video.muted);
                }
                if let Some(bt) = self.bitstream_player.as_ref() {
                    bt.set_muted(self.video.muted);
                }
            }
            VideoPanelAction::SetVolume(volume) => {
                self.video.set_volume(volume);
                if let Some(player) = self.audio_player.as_mut() {
                    player.set_volume(self.video.volume);
                }
            }
            VideoPanelAction::SelectSubtitleTrack(track_opt) => {
                self.selected_subtitle_track = track_opt;
                self.start_live_subtitle_from_current_frame();
            }
            VideoPanelAction::SelectAudioTrack(track_opt) => {
                self.selected_audio_track = track_opt;
                self.sync_video_audio_from_current_frame();
            }
            VideoPanelAction::SetAudioStereoDownmix(downmix) => {
                if self.state.config.audio_stereo_downmix != downmix {
                    self.state.config.audio_stereo_downmix = downmix;
                    self.persist_shortcuts_only(ctx);
                    self.sync_video_audio_from_current_frame();
                }
            }
            VideoPanelAction::SetAudioBitstreamPassthrough(enabled) => {
                if self.state.config.audio_bitstream_passthrough != enabled {
                    self.state.config.audio_bitstream_passthrough = enabled;
                    self.persist_shortcuts_only(ctx);
                    self.sync_video_audio_from_current_frame();
                }
            }
            VideoPanelAction::ToggleVideoHdrOutput => {
                let (is_hdr_source, is_bt2020_sdr) =
                    self.stream.as_ref().map_or((false, false), |s| {
                        let c = s.color_info();
                        let hdr = matches!(c.transfer, TransferFunc::Pq | TransferFunc::Hlg);
                        (hdr, !hdr && c.matrix == ColorMatrix::Bt2020)
                    });
                if is_hdr_source || is_bt2020_sdr {
                    self.hdr_force_sdr = !self.hdr_force_sdr;
                    self.state.config.hdr_force_sdr = self.hdr_force_sdr;
                } else {
                    self.rtx_hdr_enabled = !self.rtx_hdr_enabled;
                    self.state.config.rtx_hdr_enabled = self.rtx_hdr_enabled;
                }
                self.schedule_bitstream_hdr_resync();
                self.persist_shortcuts_only(ctx);
                ctx.request_repaint();
            }
            VideoPanelAction::ToggleHdrDtmPanel => {
                self.hdr_dtm_panel_open = !self.hdr_dtm_panel_open;
                ctx.request_repaint();
            }
            VideoPanelAction::ToggleAudioSurround => {
                self.state.config.audio_stereo_downmix = !self.state.config.audio_stereo_downmix;
                self.persist_shortcuts_only(ctx);
                self.sync_video_audio_from_current_frame();
            }
            VideoPanelAction::ToggleVideoUpscaler => {
                self.upscaler_bypass = !self.upscaler_bypass;
                self.state.config.upscaler_bypass = self.upscaler_bypass;
                self.persist_shortcuts_only(ctx);
                ctx.request_repaint();
            }
            VideoPanelAction::SetScaleFilter(mode) => self.state.config.scale_filter = mode,
            VideoPanelAction::ZoomOut => self.state.set_zoom(self.state.zoom / 1.25),
            VideoPanelAction::ZoomIn => self.state.set_zoom(self.state.zoom * 1.25),
            VideoPanelAction::ZoomFitOrActual => {
                if self.state.fit_to_window {
                    self.state.set_actual_size();
                } else {
                    self.state.reset_view();
                }
            }
            VideoPanelAction::ToggleAnnotationBar => {
                self.state.show_annotation_bar = !self.state.show_annotation_bar;
                if self.state.show_annotation_bar {
                    if self.annotate.active_tool == ActiveAnnotationTool::None {
                        self.annotate.active_tool = ActiveAnnotationTool::Pen;
                    }
                } else {
                    self.annotate.active_tool = ActiveAnnotationTool::None;
                    self.annotation_drawing = false;
                    self.inline_text_anchor = None;
                    self.inline_text_focus_pending = false;
                    self.inline_text_rect = None;
                    self.annotate.pending_stroke.clear();
                }
            }
            VideoPanelAction::FinishAnnotation => {
                self.annotate.active_tool = ActiveAnnotationTool::None;
                self.annotation_drawing = false;
                self.inline_text_anchor = None;
                self.inline_text_focus_pending = false;
                self.inline_text_rect = None;
                self.annotate.pending_stroke.clear();
                self.state.show_annotation_bar = false;
            }
        }
        self.state.note_activity(Instant::now());
    }

    /// Non-blocking drain of every pending background message.
    fn drain_ui_messages(&mut self, ctx: &Context) {
        while let Ok(message) = self.ui_rx.try_recv() {
            match message {
                UiMessage::LoadFinished(result) => {
                    // apply_load_result enforces the SessionId generation
                    // guard and discards stale results.
                    if self.state.apply_load_result(result) {
                        self.psd_color_image = None;
                        self.full_res_upgrade_in_flight = None;
                        self.texture_dirty = true;
                        if self.deferred_neighbor_prefetch {
                            self.deferred_neighbor_prefetch = false;
                            self.prefetch_neighbors();
                        }
                    } else if self.state.current_image.is_none() {
                        self.full_res_upgrade_in_flight = None;
                        self.release_wgpu_still_textures();
                    }
                }
                UiMessage::PsdStage1Loaded {
                    session_id,
                    path,
                    result,
                } => {
                    if session_id != self.state.current_session
                        || self.state.current_path.as_deref() != Some(path.as_path())
                    {
                        continue;
                    }
                    match result {
                        Ok(image) => {
                            // Keep the untouched composite so "reset to
                            // original" can restore it without re-reading
                            // (or evict its CPU bytes together with
                            // `current_image` once uploaded to GPU).
                            self.psd.original_composite = Some(image.clone());
                            self.psd_color_image = None;
                            self.full_res_upgrade_in_flight = None;
                            self.state.current_image = Some(image);
                            self.state.reset_view();
                            self.texture_filter = None;
                            self.texture_dirty = true;
                            if self.deferred_neighbor_prefetch {
                                self.deferred_neighbor_prefetch = false;
                                self.prefetch_neighbors();
                            }
                        }
                        Err(cause) => {
                            self.set_status(format!("PSD preview failed: {cause}"));
                        }
                    }
                }
                UiMessage::PsdOriginalRestored {
                    session_id,
                    path,
                    result,
                } => {
                    if session_id != self.state.current_session
                        || self.state.current_path.as_deref() != Some(path.as_path())
                        || self.psd.edited
                    {
                        continue;
                    }
                    match result {
                        Ok(image) => {
                            self.psd.original_composite = Some(image.clone());
                            self.psd_color_image = None;
                            self.full_res_upgrade_in_flight = None;
                            self.state.current_image = Some(image);
                            self.texture_filter = None;
                            self.texture_dirty = true;
                            let s = crate::i18n::strings(self.state.config.language);
                            self.set_status(s.reset_done);
                        }
                        Err(cause) => {
                            self.set_status(format!("PSD reset failed: {cause}"));
                        }
                    }
                }
                UiMessage::StillFullResLoaded {
                    session_id,
                    path,
                    result,
                } => {
                    if session_id != self.state.current_session
                        || self.state.current_path.as_deref() != Some(path.as_path())
                    {
                        continue;
                    }
                    self.full_res_upgrade_in_flight = None;
                    if self.psd.edited || self.video.active {
                        continue;
                    }
                    if let Ok(buffer) = result {
                        if let Some(image) = self.state.current_image.as_mut() {
                            image.buffer = buffer;
                        }
                    }
                }
                UiMessage::PsdStage2Loaded {
                    session_id,
                    path,
                    result,
                } => {
                    // Reject stale generations and duplicates: only the
                    // still-loading current PSD may apply its document.
                    if session_id != self.state.current_session
                        || self.state.current_path.as_deref() != Some(path.as_path())
                        || !self.psd.stage2_loading
                    {
                        continue;
                    }
                    match result {
                        Ok(prepared) => {
                            // Keep only metadata in PsdSessionState. Cloning
                            // the full document here would deep-clone every
                            // layer pixel buffer on the UI thread.
                            let metadata = psd_metadata_only(prepared.document());
                            self.psd.apply_stage2_document(metadata);
                            // Lazily start the PSD compositor worker only when
                            // Stage-2 layers are actually loaded.
                            self.ensure_psd_worker(ctx);
                            if let Some(queue) = self.psd_worker.clone() {
                                queue.set_document(session_id, Arc::new(prepared));
                            }
                            // Stage-2 metadata must not replace the Stage-1
                            // merged preview until the user edits a layer.
                        }
                        Err(cause) => {
                            self.psd.stage2_loading = false;
                            self.set_status(format!("PSD layers failed: {cause}"));
                        }
                    }
                }
                UiMessage::PsdRecomposited {
                    session_id,
                    revision,
                    result,
                } => {
                    // Accept only strictly newer revisions for the active
                    // session: a stale worker result must never overwrite a
                    // newer composite (Invariant 7 / revision monotonicity).
                    if session_id != self.state.current_session
                        || revision <= self.psd.displayed_revision
                    {
                        continue;
                    }
                    self.psd.displayed_revision = revision;
                    match result {
                        Ok((buffer, color_image)) => {
                            if let Some(image) = self.state.current_image.as_mut() {
                                image.buffer = Arc::new(buffer);
                            } else {
                                let file_size_bytes = self
                                    .psd
                                    .original_composite
                                    .as_ref()
                                    .map(|image| image.file_size_bytes)
                                    .unwrap_or(0);
                                self.state.current_image =
                                    Some(psd_decoded_image_with_file_size(buffer, file_size_bytes));
                            }
                            self.psd_color_image = color_image;
                            // Keep the existing texture handle: paint_canvas
                            // updates it in place with handle.set when the
                            // dimensions match, instead of reallocating.
                            self.texture_dirty = true;
                            self.state.status_message = None;
                        }
                        Err(cause) => {
                            self.set_status(format!("Layer recomposite failed: {cause}"));
                        }
                    }
                }
                UiMessage::VideoStreamOpened {
                    ui_session,
                    path,
                    result,
                } => {
                    if ui_session != self.state.current_session
                        || self.state.current_path.as_deref() != Some(path.as_path())
                    {
                        continue;
                    }
                    self.texture_dirty = true;
                    match result {
                        Ok(session) => {
                            if session.session_id() != ui_session {
                                // Stamped for a different generation than the
                                // one that requested it: drop it rather
                                // than displaying stale-generation frames.
                                self.stream = None;
                                self.current_stream_frame = None;
                                self.video.clear();
                                self.set_status(
                                    "Video load failed: stream session mismatch.".to_owned(),
                                );
                                continue;
                            }
                            let info = session.info().clone();
                            self.video.apply_opened(info, Vec::new());
                            self.clear_advanced_media_state();
                            self.refresh_compare_timeline_length();
                            session.set_loop_enabled(self.video.loop_enabled);
                            self.stream = Some(session);
                            self.current_stream_frame = None;
                            // Ensure still-image, mip, and thumbnail caches are
                            // completely empty right as video playback begins.
                            self.release_caches_for_video(false);
                            // Auto-play newly opened videos (initial open, drop,
                            // and folder next/prev navigation).
                            self.video.play(Instant::now());
                            self.request_video_frame(self.video.current_frame);
                            self.spawn_media_track_probe(ctx, ui_session, path.clone());
                        }
                        Err(cause) => {
                            self.stream = None;
                            self.current_stream_frame = None;
                            self.video.clear();
                            self.clear_advanced_media_state();
                            self.set_status(format!("Video load failed: {cause}"));
                        }
                    }
                }
                UiMessage::MediaTracksProbed { ui_session, tracks } => {
                    if ui_session != self.state.current_session || !self.video.active {
                        continue;
                    }
                    let default_audio = tracks.default_audio_index();
                    let default_sub = tracks.default_subtitle_index();
                    self.media_tracks = tracks;
                    self.selected_audio_track = default_audio;
                    self.live_subtitles = None;
                    self.pgs_cue_cache = None;
                    if self.state.config.advanced_video_player {
                        self.selected_subtitle_track = default_sub;
                        if default_sub.is_some() {
                            self.start_live_subtitle_from_current_frame();
                        }
                    } else {
                        self.selected_subtitle_track = None;
                    }
                    self.sync_video_audio_from_current_frame();
                }
                UiMessage::ScrubThumbnailReady(image) => {
                    // SessionId generation guard (AGENTS.md invariant 7):
                    // a thumbnail of a previous video is discarded.
                    let live = self.stream.as_ref().map(|stream| stream.session_id());
                    if live != Some(image.session_id) || self.thumb_session != live {
                        continue;
                    }
                    let image = Arc::new(image);
                    self.thumb_cache.insert(Arc::clone(&image));
                    if self.thumb_debounce.bucket() == Some(image.frame_index) {
                        self.set_thumb_texture(ctx, &image);
                    }
                }
                UiMessage::VideoStreamFrameReady { ui_session } => {
                    if ui_session != self.state.current_session {
                        continue;
                    }
                    // Also require the active stream to be stamped for
                    // this UI session; a stale stream must not serve
                    // frames for a newer generation.
                    if self
                        .stream
                        .as_ref()
                        .is_some_and(|session| session.session_id() != ui_session)
                    {
                        continue;
                    }
                    let target = self.video.current_frame;
                    if self.stream.is_some() {
                        // Exact-frame gate + clock hold live in
                        // `request_stream_frame`; we are already inside
                        // `update()` before `paint_canvas`, so no redundant
                        // `request_repaint()` is needed here.
                        self.request_stream_frame(target);
                    }
                }
                UiMessage::VideoFrameReady {
                    ui_session,
                    engine_session,
                    frame_index,
                    seek_generation,
                    result,
                } => {
                    if ui_session != self.state.current_session
                        || Some(engine_session) != self.video_engine_session
                    {
                        continue;
                    }
                    self.texture_dirty = true;
                    let was_in_flight = self.video.in_flight_frame == Some(frame_index)
                        && self.video.in_flight_generation == Some(seek_generation);
                    if was_in_flight {
                        self.video.in_flight_frame = None;
                        self.video.in_flight_generation = None;
                    }
                    if seek_generation != self.video.seek_generation {
                        // This response belongs to an older explicit seek. It
                        // must not replace the new target, but releasing its
                        // in-flight slot lets the latest desired frame resume.
                        if self.video.in_flight_frame.is_none() {
                            if let Some(desired) = self.video.requested_frame {
                                if self.video.displayed_frame != Some(desired) {
                                    self.request_video_frame(desired);
                                }
                            }
                        }
                        continue;
                    }
                    match result {
                        Ok(frame) => {
                            if frame.frame_index != frame_index {
                                if was_in_flight && self.video.requested_frame != Some(frame_index)
                                {
                                    if let Some(desired) = self.video.requested_frame {
                                        self.request_video_frame(desired);
                                    }
                                } else {
                                    self.video.requested_frame = None;
                                    self.video.in_flight_frame = None;
                                    self.video.in_flight_generation = None;
                                    self.video.pause();
                                    self.set_status(
                                        "Video worker returned an unexpected frame.".to_owned(),
                                    );
                                }
                                continue;
                            }
                            if !self
                                .video
                                .accept_video_frame_with_generation(frame_index, seek_generation)
                            {
                                // A late frame may be stale, but it must
                                // not leave the latest desired frame unrequested.
                                if self.video.in_flight_frame.is_none() {
                                    if let Some(desired) = self.video.requested_frame {
                                        if desired != frame_index
                                            && self.video.displayed_frame != Some(desired)
                                        {
                                            self.request_video_frame(desired);
                                        }
                                    }
                                }
                                continue;
                            }
                            self.psd_color_image = None;
                            self.state.current_image = Some(video_decoded_image(&frame));
                            if self.video.in_flight_frame.is_none() {
                                if let Some(desired) = self.video.requested_frame {
                                    if desired != frame_index
                                        && self.video.displayed_frame != Some(desired)
                                    {
                                        self.request_video_frame(desired);
                                    }
                                }
                            }
                        }
                        Err(cause) => {
                            if was_in_flight || self.video.requested_frame == Some(frame_index) {
                                if self.video.requested_frame == Some(frame_index) {
                                    self.video.requested_frame = None;
                                    self.video.pause();
                                    self.set_status(format!("Video decode failed: {cause}"));
                                } else if let Some(desired) = self.video.requested_frame {
                                    self.request_video_frame(desired);
                                }
                            }
                        }
                    }
                }
                UiMessage::ExportProgress(text) => {
                    self.export_progress = Some(text);
                }
                UiMessage::ExportFinished(result) => {
                    self.export_progress = None;
                    let s = crate::i18n::strings(self.state.config.language);
                    match result {
                        Ok(path) => {
                            self.set_status(format!("{}: {}", s.export_completed, path.display()));
                        }
                        Err(cause) => {
                            self.set_status(format!("Export failed: {cause}"));
                        }
                    }
                }
                UiMessage::FfmpegInstallFinished(result) => {
                    self.ffmpeg_installing = false;
                    match result {
                        Ok(dir) => match detect_video_backends(&dir) {
                            Ok(detected) => {
                                let ffi_active = detected.ffi.is_some();
                                let ffi_for_ui = detected.ffi.clone();
                                let (tx, rx) = mpsc::channel::<VideoWorkerCommand>();
                                let prefer_p010 = self
                                    .wgpu_render_state
                                    .as_ref()
                                    .is_some_and(crate::video_wgpu::supports_p010_textures);
                                spawn_video_worker(
                                    detected.ffi,
                                    detected.process,
                                    self.effective_hardware_profile,
                                    self.wgpu_render_state.is_some(),
                                    prefer_p010,
                                    self.ui_tx.clone(),
                                    ctx.clone(),
                                    rx,
                                );
                                self.video_worker_tx = Some(tx);
                                self.video_backend_probed = true;
                                self.video_ffi_active = ffi_active;
                                self.ffi_api = ffi_for_ui;
                                self.video_backend_error = None;
                                self.ffmpeg_prompt_open = false;
                                self.set_status("FFmpeg installed and ready.");
                                if let Some(pending) = self.pending_video_path.take() {
                                    self.open_image(ctx, pending);
                                }
                            }
                            Err(error) => {
                                // Installed files exist but are not usable;
                                // record the concrete cause and keep the
                                // prompt available for a retry.
                                self.video_backend_error = Some(error.clone());
                                self.set_status(format!(
                                    "FFmpeg installed but detection failed: {error}"
                                ));
                            }
                        },
                        Err(cause) => {
                            self.video_backend_error = Some(cause.clone());
                            self.set_status(format!("FFmpeg download failed: {cause}"));
                        }
                    }
                }
                UiMessage::UpdateCheckFinished { manual, result } => {
                    self.update_checking = false;
                    let s = crate::i18n::strings(self.state.config.language);
                    match result {
                        Ok(crate::updater::UpdateCheckOutcome::NotConfigured) => {
                            if manual {
                                self.update_status_text = Some(s.update_not_configured.to_owned());
                            }
                        }
                        Ok(crate::updater::UpdateCheckOutcome::UpToDate { .. }) => {
                            if manual {
                                self.update_status_text = Some(s.update_up_to_date.to_owned());
                            }
                        }
                        Ok(crate::updater::UpdateCheckOutcome::Available(release)) => {
                            let skipped = !manual
                                && self.state.config.skipped_update_version.as_deref()
                                    == Some(release.tag_name.as_str());
                            if !skipped {
                                self.available_update = Some(*release);
                                self.update_error_text = None;
                                self.update_status_text = None;
                                if manual {
                                    self.update_banner_open = false;
                                    self.update_modal_open = true;
                                } else {
                                    let today = today_date_ymd();
                                    let already_notified_today =
                                        self.state.config.last_update_notified_date.as_deref()
                                            == Some(today.as_str());
                                    if !already_notified_today {
                                        self.update_banner_open = true;
                                        self.state.config.last_update_notified_date = Some(today);
                                        let path = self.config_path.clone();
                                        let cfg = self.state.config.clone();
                                        std::thread::spawn(move || {
                                            let _ = save_config(&path, &cfg);
                                        });
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            if manual {
                                self.update_status_text = Some(err);
                            }
                        }
                    }
                }
                UiMessage::UpdateApplyFinished(result) => {
                    self.update_applying = false;
                    match result {
                        Ok(crate::updater::UpdateApplyOutcome::RestartPending) => {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Ok(crate::updater::UpdateApplyOutcome::OpenedReleasePage) => {
                            self.update_modal_open = false;
                        }
                        Err(err) => {
                            self.update_error_text = Some(err);
                        }
                    }
                }
                UiMessage::FolderScanned { path, index } => {
                    if self.state.current_path.as_deref() == Some(path.as_path()) {
                        self.state.folder = index;
                        self.maybe_prefetch_neighbors();
                    }
                }
                UiMessage::FolderScanFailed { path, cause } => {
                    if self.state.current_path.as_deref() == Some(path.as_path()) {
                        self.set_status(format!(
                            "Folder scan failed ({}): {cause}",
                            path.display()
                        ));
                    }
                }
                UiMessage::FileChanged(path) => {
                    self.loader.invalidate(&path);
                    self.open_image(ctx, path);
                }
                UiMessage::WatcherFailed(cause) => {
                    self.set_status(format!("File watching stopped: {cause}"));
                }
                UiMessage::FilePicked(path) => {
                    self.file_dialog_open = false;
                    if let Some(path) = path {
                        self.open_image(ctx, path);
                    }
                }
                UiMessage::CheckerCutFolderPicked(path) => {
                    self.file_dialog_open = false;
                    if let (Some(dir), Some(session)) = (path, self.checker.as_mut()) {
                        session.open_cut_folder(dir, Some(ctx));
                    }
                }
                UiMessage::CheckerPresetImportPicked(path) => {
                    self.file_dialog_open = false;
                    if let (Some(file), Some(session)) = (path, self.checker.as_mut()) {
                        session.import_preset_from_path(&file);
                    }
                }
                UiMessage::CheckerPresetExportPicked(kind, path) => {
                    self.file_dialog_open = false;
                    if let (Some(dest), Some(session)) = (path, self.checker.as_mut()) {
                        match session.active_preset.export_to_file(&dest, kind) {
                            Ok(()) => {
                                session.status_notice =
                                    Some(format!("Exported preset: {}", dest.display()));
                            }
                            Err(err) => {
                                session.status_notice =
                                    Some(format!("Preset export failed: {err}"));
                            }
                        }
                    }
                }
                UiMessage::CheckerProjectSavePicked(path) => {
                    self.file_dialog_open = false;
                    if let (Some(dest), Some(session)) = (path, self.checker.as_mut()) {
                        session.save_project_to_path(&dest);
                    }
                }
                UiMessage::CheckerProjectLoadPicked(path) => {
                    self.file_dialog_open = false;
                    if let (Some(file), Some(session)) = (path, self.checker.as_mut()) {
                        session.load_project_from_path(&file, Some(ctx));
                    }
                }
                UiMessage::CheckerXdtsExportPicked(path) => {
                    self.file_dialog_open = false;
                    if let (Some(dest), Some(session)) = (path, self.checker.as_mut()) {
                        session.export_xdts_to_path(&dest);
                    }
                }
                UiMessage::CheckerXdtsImportPicked(path) => {
                    self.file_dialog_open = false;
                    if let (Some(file), Some(session)) = (path, self.checker.as_mut()) {
                        session.open_xdts_import_from_path(&file);
                    }
                }
                UiMessage::ExternalAppExePicked(path) => {
                    if let Some(path) = path {
                        if self.settings_draft.new_app_name.trim().is_empty() {
                            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                                self.settings_draft.new_app_name = stem.to_owned();
                            }
                        }
                        self.settings_draft.new_app_exe = path.to_string_lossy().into_owned();
                    }
                }
                UiMessage::ScreenshotDirPicked(path) => {
                    if let Some(path) = path {
                        self.settings_draft.screenshot_dir = path.to_string_lossy().into_owned();
                    }
                }
                UiMessage::ConfigSaved(save_gen, result) => match result {
                    Ok(config) => {
                        let latest_gen = self
                            .config_save_generation
                            .load(std::sync::atomic::Ordering::Acquire);
                        if save_gen < latest_gen {
                            continue;
                        }
                        let prev_adv = self.state.config.advanced_video_player;
                        self.state.config = config;
                        self.state.rebuild_commands_from_config();
                        if !prev_adv && self.state.config.advanced_video_player {
                            if self.video.active && !self.video.loading {
                                if self.media_tracks.audio_tracks.is_empty() {
                                    if let Some(path) = self.state.current_path.clone() {
                                        self.spawn_media_track_probe(
                                            ctx,
                                            self.state.current_session,
                                            path,
                                        );
                                    }
                                } else {
                                    let default_sub = self.media_tracks.default_subtitle_index();
                                    self.selected_subtitle_track = default_sub;
                                    if default_sub.is_some() {
                                        self.start_live_subtitle_from_current_frame();
                                    }
                                    self.sync_video_audio_from_current_frame();
                                }
                            }
                        } else if prev_adv && !self.state.config.advanced_video_player {
                            // Keep default audio playing in 2.0ch stereo PCM while disabling
                            // subtitles, HDR passthrough, bitstream, and upscaling.
                            self.hdr_force_sdr = false;
                            self.upscaler_bypass = false;
                            self.selected_subtitle_track = None;
                            if let Some(mut sub) = self.live_subtitles.take() {
                                sub.stop();
                            }
                            self.pgs_cue_cache = None;
                            self.selected_audio_track = self.media_tracks.default_audio_index();
                            self.sync_video_audio_from_current_frame();
                        }
                        self.set_status("Configuration saved.".to_owned());
                    }
                    Err(cause) => {
                        self.set_status(format!("Configuration not saved: {cause}"));
                    }
                },
                UiMessage::AssocAction(result) => match result {
                    Ok(()) => self.set_status("Association action completed.".to_owned()),
                    Err(cause) => {
                        self.set_status(format!("Association action failed: {cause}"));
                    }
                },
                UiMessage::ClipboardAction(result, kind) => {
                    let s = crate::i18n::strings(self.state.config.language);
                    match result {
                        Ok(()) => {
                            let message = match kind {
                                ClipboardActionKind::Image => s.clipboard_image_copied,
                                ClipboardActionKind::File => s.clipboard_file_copied,
                            };
                            self.set_status(message);
                        }
                        Err(cause) => self.set_status(format!("{}: {cause}", s.clipboard_failed)),
                    }
                }
                UiMessage::ExternalLaunch(result) => match result {
                    Ok(()) => self.set_status("External app launched.".to_owned()),
                    Err(cause) => {
                        self.set_status(format!("External app launch failed: {cause}"));
                    }
                },
                UiMessage::ShortcutPresetExported(result) => match result {
                    Ok(path) => {
                        let msg = if matches!(self.state.config.language, UiLanguage::Ja) {
                            format!("プリセットを書き出しました: {}", path.display())
                        } else {
                            format!("Exported shortcut preset: {}", path.display())
                        };
                        self.shortcut_feedback = Some(msg.clone());
                        self.set_status(msg);
                    }
                    Err(cause) => {
                        let msg = format!("Export failed: {cause}");
                        self.shortcut_feedback = Some(msg.clone());
                        self.set_status(msg);
                    }
                },
                UiMessage::ShortcutPresetImported(result) => match result {
                    Ok(map) => {
                        self.settings_draft.shortcuts = map.clone();
                        self.state.config.shortcuts = map;
                        self.state.rebuild_commands_from_config();
                        self.persist_shortcuts_only(ctx);
                        let msg = if matches!(self.state.config.language, UiLanguage::Ja) {
                            "ショートカットプリセットを読み込みました".to_owned()
                        } else {
                            "Imported shortcut preset.".to_owned()
                        };
                        self.shortcut_feedback = Some(msg.clone());
                        self.set_status(msg);
                    }
                    Err(cause) => {
                        let msg = format!("Import failed: {cause}");
                        self.shortcut_feedback = Some(msg.clone());
                        self.set_status(msg);
                    }
                },
                UiMessage::CompareSlotImageLoaded {
                    slot_id,
                    generation,
                    path,
                    result,
                } => {
                    if let Some(slot) = self.compare.slot_mut(slot_id, generation) {
                        if slot.path == path {
                            slot.loading = false;
                            match result {
                                Ok(image) => {
                                    slot.width = image.buffer.width;
                                    slot.height = image.buffer.height;
                                    slot.image = Some(image);
                                    slot.texture = None;
                                    slot.texture_dirty = true;
                                    slot.error = None;
                                }
                                Err(cause) => {
                                    slot.error = Some(cause);
                                }
                            }
                        }
                    }
                }
                UiMessage::CompareSlotVideoOpened {
                    slot_id,
                    generation,
                    path,
                    result,
                } => {
                    if let Some(slot) = self.compare.slot_mut(slot_id, generation) {
                        if slot.path == path {
                            slot.loading = false;
                            match result {
                                Ok(session) => {
                                    let info = session.info().clone();
                                    session.set_loop_enabled(self.video.loop_enabled);
                                    slot.width = info.width;
                                    slot.height = info.height;
                                    slot.total_frames = info.total_frames.unwrap_or(0);
                                    slot.fps = info.fps.as_f64();
                                    let primary_fps =
                                        self.video.info.as_ref().map_or(0.0, |i| i.fps.as_f64());
                                    let target = if self.video.active {
                                        crate::compare::map_sync_frame(
                                            self.video.current_frame,
                                            primary_fps,
                                            slot.fps,
                                            slot.total_frames,
                                        )
                                    } else {
                                        0
                                    };
                                    if let Some(frame) = session.request_frame(target) {
                                        slot.current_frame = Some(frame);
                                        slot.texture_dirty = true;
                                    }
                                    slot.stream = Some(session);
                                    slot.error = None;
                                }
                                Err(cause) => {
                                    slot.error = Some(cause);
                                }
                            }
                        }
                    }
                    self.refresh_compare_timeline_length();
                }
                UiMessage::CompareSlotVideoFrameReady {
                    slot_id,
                    generation,
                } => {
                    let primary_active = self.video.active;
                    let primary_frame = self.video.current_frame;
                    let primary_fps = self.video.info.as_ref().map_or(0.0, |i| i.fps.as_f64());
                    if let Some(slot) = self.compare.slot_mut(slot_id, generation) {
                        if let Some(session) = slot.stream.as_ref() {
                            let target = if primary_active {
                                crate::compare::map_sync_frame(
                                    primary_frame,
                                    primary_fps,
                                    slot.fps,
                                    slot.total_frames,
                                )
                            } else {
                                0
                            };
                            if let Some(frame) = session
                                .request_frame(target)
                                .or_else(|| session.latest_stream_frame())
                            {
                                let changed = slot
                                    .current_frame
                                    .as_ref()
                                    .is_none_or(|cur| !Arc::ptr_eq(cur, &frame));
                                if changed {
                                    slot.current_frame = Some(frame);
                                    slot.texture_dirty = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Maps key presses through the [`CommandRegistry`] binding table.
    fn handle_hotkeys(&mut self, ctx: &Context) {
        if self.shortcuts_modal_open {
            return;
        }
        let has_key_press = ctx.input(|input| {
            input
                .events
                .iter()
                .any(|event| matches!(event, egui::Event::Key { pressed: true, .. }))
        });
        if !has_key_press {
            return;
        }
        let events = ctx.input(|input| input.events.clone());
        let wants_keyboard_input = ctx.wants_keyboard_input() || self.inline_text_anchor.is_some();
        for event in events {
            let (key, modifiers) = match event {
                egui::Event::Key {
                    key,
                    modifiers,
                    pressed: true,
                    ..
                } => (key, modifiers),
                _ => continue,
            };
            if wants_keyboard_input {
                continue;
            }
            if let Some(sel_idx) = self.selected_text_index {
                if matches!(key, egui::Key::Delete | egui::Key::Backspace) {
                    let _ = self.annotate.remove_item(sel_idx);
                    self.selected_text_index = None;
                    self.dragging_text = None;
                    self.state.note_activity(Instant::now());
                    continue;
                }
                if key == egui::Key::Escape {
                    self.selected_text_index = None;
                    self.dragging_text = None;
                    continue;
                }
                if key == egui::Key::Enter {
                    self.begin_editing_selected_text(sel_idx);
                    ctx.request_repaint();
                    continue;
                }
            }
            if key == egui::Key::Escape
                && !modifiers.command
                && !modifiers.ctrl
                && !modifiers.alt
                && !modifiers.shift
                && !self.state.show_settings_modal
                && !self.update_modal_open
                && !self.sequence_export_modal_open
            {
                if self.state.show_annotation_bar {
                    self.commit_active_inline_text();
                    self.annotate.active_tool = ActiveAnnotationTool::None;
                    self.annotation_drawing = false;
                    self.annotate.pending_stroke.clear();
                    self.state.show_annotation_bar = false;
                    continue;
                }
                if self.state.show_details_drawer || self.state.show_layer_panel {
                    self.state.show_details_drawer = false;
                    self.state.show_layer_panel = false;
                    continue;
                }
                if self.compare.active {
                    self.close_compare_mode();
                    continue;
                }
                if self.state.is_fullscreen {
                    self.toggle_fullscreen(ctx);
                    continue;
                }
            }
            // Secondary convenience aliases (Ctrl/Cmd+Y redo, ,/. frame step).
            let custom_handled = match (key, modifiers) {
                (egui::Key::Y, m) if (m.command || m.ctrl) && !m.shift && !m.alt => {
                    let _ = self.annotate.redo();
                    true
                }
                (egui::Key::Comma, m) if !m.command && !m.ctrl && !m.alt && !m.shift => {
                    self.step_video_delta(-1);
                    true
                }
                (egui::Key::Period, m) if !m.command && !m.ctrl && !m.alt && !m.shift => {
                    self.step_video_delta(1);
                    true
                }
                _ => false,
            };
            if custom_handled {
                self.state.note_activity(Instant::now());
                continue;
            }
            let binding = key_binding(key, modifiers);
            let Some(command) = self
                .state
                .commands
                .find_by_binding(&binding)
                .map(|meta| meta.id.clone())
            else {
                continue;
            };
            ctx.input_mut(|i| i.consume_key(modifiers, key));
            self.state.note_activity(Instant::now());
            self.dispatch_command(ctx, command);
        }
    }

    /// Opens files dropped onto the window, or replaces the targeted compare
    /// pane in place (without adding panes) while Compare Mode is active.
    fn handle_dropped_files(&mut self, ctx: &Context) {
        let mut dropped: Vec<PathBuf> = Vec::new();
        ctx.input(|input| {
            for file in &input.raw.dropped_files {
                if let Some(path) = &file.path {
                    dropped.push(path.clone());
                }
            }
        });
        if dropped.is_empty() {
            return;
        }
        if let Some(sheet_path) = dropped
            .iter()
            .find(|p| {
                p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                    n.to_ascii_lowercase()
                        .ends_with(anime_checker::PROJECT_FILE_EXTENSION)
                })
            })
            .cloned()
        {
            if !self.state.checker_mode {
                self.toggle_checker_mode(ctx);
            }
            if let Some(session) = self.checker.as_mut() {
                session.load_project_from_path(&sheet_path, Some(ctx));
            }
            return;
        }
        if self.compare.active && self.state.current_path.is_some() {
            let pointer_pos = live_drop_pointer_pos(ctx);
            let target_pane = self.compare.drop_target_pane(pointer_pos);
            let max_panes = self.compare.target_panes;
            for (offset, path) in dropped.into_iter().enumerate() {
                let pane = target_pane + offset;
                if pane >= max_panes {
                    break;
                }
                if pane == 0 {
                    self.open_image(ctx, path);
                } else {
                    self.set_compare_slot(ctx, pane - 1, path);
                }
            }
        } else {
            for path in dropped {
                self.open_image(ctx, path);
            }
        }
    }

    fn dispatch_command(&mut self, ctx: &Context, command: CommandId) {
        match command.as_str() {
            "mpc-be.compare_toggle" => {
                self.toggle_compare_mode(ctx);
            }
            "mpc-be.play_pause" => {
                if self.video.active && !self.video.loading {
                    self.toggle_video_play_pause();
                } else if self.compare.active
                    && self.compare.target_panes == 2
                    && self.compare.mode_2up == CompareLayoutMode::Flip
                {
                    self.compare.flip_show_b = !self.compare.flip_show_b;
                } else {
                    self.set_status(
                        "Play/pause is only available while a video is loaded.".to_owned(),
                    );
                }
            }
            "mpc-be.step_forward" => {
                if self.video.active {
                    self.step_video_delta(1);
                } else {
                    self.set_status("Step forward is only available for video.".to_owned());
                }
            }
            "mpc-be.step_back" => {
                if self.video.active {
                    self.step_video_delta(-1);
                } else {
                    self.set_status("Step back is only available for video.".to_owned());
                }
            }
            "mpc-be.seek_forward" => {
                if self.video.active {
                    let secs = i64::from(self.state.config.video_seek_seconds.clamp(1, 120));
                    self.seek_video_seconds(secs);
                } else {
                    self.navigate(ctx, 1);
                }
            }
            "mpc-be.seek_back" => {
                if self.video.active {
                    let secs = i64::from(self.state.config.video_seek_seconds.clamp(1, 120));
                    self.seek_video_seconds(-secs);
                } else {
                    self.navigate(ctx, -1);
                }
            }
            "mpc-be.speed_up" => {
                if self.video.active {
                    self.video.step_speed_up();
                    self.sync_video_audio_from_current_frame();
                    self.set_status(format!("Speed: {}x", self.video.clock.speed()));
                } else {
                    self.set_status("Speed control is only available for video.".to_owned());
                }
            }
            "mpc-be.speed_down" => {
                if self.video.active {
                    self.video.step_speed_down();
                    self.sync_video_audio_from_current_frame();
                    self.set_status(format!("Speed: {}x", self.video.clock.speed()));
                } else {
                    self.set_status("Speed control is only available for video.".to_owned());
                }
            }
            "mpc-be.speed_reset" => {
                if self.video.active {
                    self.video.reset_speed();
                    self.sync_video_audio_from_current_frame();
                    self.set_status(format!("Speed: {}x", self.video.clock.speed()));
                } else {
                    self.set_status("Speed control is only available for video.".to_owned());
                }
            }
            "mpc-be.volume_up" => {
                if self.video.active {
                    self.video.adjust_volume(0.1);
                    if let Some(player) = self.audio_player.as_mut() {
                        player.set_volume(self.video.volume);
                    }
                } else {
                    self.set_status("Volume control is only available for video.".to_owned());
                }
            }
            "mpc-be.volume_down" => {
                if self.video.active {
                    self.video.adjust_volume(-0.1);
                    if let Some(player) = self.audio_player.as_mut() {
                        player.set_volume(self.video.volume);
                    }
                } else {
                    self.set_status("Volume control is only available for video.".to_owned());
                }
            }
            "mpc-be.mute" => {
                if self.video.active {
                    self.video.toggle_mute();
                    if let Some(player) = self.audio_player.as_mut() {
                        player.set_muted(self.video.muted);
                    }
                    if let Some(bt) = self.bitstream_player.as_ref() {
                        bt.set_muted(self.video.muted);
                    }
                } else {
                    self.set_status("Mute is only available for video.".to_owned());
                }
            }
            "mpc-be.interpolation_toggle" => {
                let mode = self.state.cycle_scale_filter();
                self.set_status(format!(
                    "Interpolation: {}",
                    crate::i18n::scale_filter_name(self.state.config.language, mode)
                ));
            }
            "mpc-be.details_panel" => {
                let open_details = !self.state.show_details_drawer;
                self.state.show_details_drawer = open_details;
                self.state.show_layer_panel = false;
                ctx.memory_mut(|m| {
                    if let Some(id) = m.focused() {
                        m.surrender_focus(id);
                    }
                });
            }
            "mpc-be.fullscreen" => self.toggle_fullscreen(ctx),
            "mpc-be.layers_panel" => {
                let psd_active = self.psd.document.is_some()
                    || self.psd.stage2_loading
                    || self
                        .state
                        .current_path
                        .as_deref()
                        .is_some_and(is_layered_image_path);
                if psd_active {
                    let open_layers = !self.state.show_layer_panel;
                    self.state.show_layer_panel = open_layers;
                    self.state.show_details_drawer = false;
                    if open_layers {
                        self.ensure_psd_stage2(ctx);
                    }
                }
            }
            "mpc-be.zoom_fit" => self.state.reset_view(),
            "mpc-be.zoom_actual" => self.state.set_actual_size(),
            "mpc-be.next_file" => self.navigate(ctx, 1),
            "mpc-be.prev_file" => self.navigate(ctx, -1),
            "mpc-be.pen_tool" => {
                let enable = self.annotate.active_tool != ActiveAnnotationTool::Pen;
                self.annotate.active_tool = if enable {
                    ActiveAnnotationTool::Pen
                } else {
                    ActiveAnnotationTool::None
                };
                self.annotation_drawing = false;
                self.clear_text_edit_state();
                self.annotate.pending_stroke.clear();
                self.state.show_annotation_bar = enable;
            }
            "mpc-be.eraser_tool" => {
                let enable = self.annotate.active_tool != ActiveAnnotationTool::Eraser;
                self.annotate.active_tool = if enable {
                    ActiveAnnotationTool::Eraser
                } else {
                    ActiveAnnotationTool::None
                };
                self.annotation_drawing = false;
                self.pen_filtered_pos = None;
                self.pen_live_tip = None;
                self.pen_last_sample = None;
                self.eraser_last_pos = None;
                self.eraser_undo_recorded = false;
                self.clear_text_edit_state();
                self.annotate.pending_stroke.clear();
                self.state.show_annotation_bar = enable;
            }
            "mpc-be.text_tool" => {
                let enable = self.annotate.active_tool != ActiveAnnotationTool::Text;
                self.annotate.active_tool = if enable {
                    ActiveAnnotationTool::Text
                } else {
                    ActiveAnnotationTool::None
                };
                self.annotation_drawing = false;
                self.clear_text_edit_state();
                self.annotate.pending_stroke.clear();
                self.state.show_annotation_bar = enable;
            }
            "mpc-be.brush_smaller" => {
                let cur = self.annotate.style.stroke_width;
                let next = if cur <= 2.0 { cur - 0.3 } else { cur * 0.82 };
                self.annotate.style.stroke_width = crate::panels::clamp_stroke_width(next);
            }
            "mpc-be.brush_larger" => {
                let cur = self.annotate.style.stroke_width;
                let next = if cur < 2.0 { cur + 0.3 } else { cur * 1.22 };
                self.annotate.style.stroke_width = crate::panels::clamp_stroke_width(next);
            }
            "mpc-be.toggle_annotations" => {
                self.annotate.show_annotations = !self.annotate.show_annotations;
                if !self.annotate.show_annotations {
                    self.commit_active_inline_text();
                    self.selected_text_index = None;
                }
            }
            "mpc-be.undo" => {
                self.clear_text_edit_state();
                let _ = self.annotate.undo();
            }
            "mpc-be.redo" => {
                self.clear_text_edit_state();
                let _ = self.annotate.redo();
            }
            "mpc-be.export_psd" => self.export_annotations(ctx, true),
            "mpc-be.export_png" => self.export_annotations(ctx, false),
            "mpc-be.quick_screenshot" => self.save_quick_screenshot(ctx),
            "mpc-be.external_app" => self.launch_external_app(ctx),
            "mpc-be.copy_image" => self.copy_image_to_clipboard(ctx),
            "mpc-be.copy_files" => self.copy_files_to_clipboard(ctx),
            _ => self.set_status(format!(
                "Command '{}' is not available in the image viewer",
                command.as_str()
            )),
        }
    }

    /// Queues a recomposite on the persistent PSD compositor worker. The
    /// worker coalesces queued requests to the newest revision, and the
    /// result is accepted only when `revision > displayed_revision` on the
    /// matching session, so an older layer edit can never overwrite a
    /// newer composite.
    fn schedule_recomposite(&mut self) {
        let Some(document) = self.psd.document.as_ref() else {
            return;
        };
        let overrides: Vec<LayerOverride> = document
            .layers
            .iter()
            .map(|layer| (layer.visible, layer.opacity))
            .collect();
        let session = self.state.current_session;
        let revision = self.psd.revision;
        let Some(queue) = self.psd_worker.clone() else {
            return;
        };
        if !queue.recomposite(session, revision, overrides) {
            // Worker gone: stop queueing; recomposites stay unavailable.
            self.psd_worker = None;
        }
    }

    /// Returns sorted unique frame indices that have at least one annotation.
    fn annotated_frame_indices(&self) -> Vec<u64> {
        let max_frame = self.video.total_frames().saturating_sub(1);
        let mut set = std::collections::BTreeSet::new();
        for item in &self.annotate.doc.items {
            let start = item.start;
            let end = if self.video.active {
                item.end.min(max_frame)
            } else {
                item.end
            };
            if start <= end {
                let capped_end = end.min(start.saturating_add(10_000));
                for f in start..=capped_end {
                    set.insert(f);
                }
            } else {
                set.insert(start);
            }
        }
        set.into_iter().collect()
    }

    /// Resolves the currently displayed frame (active NV12/RGBA8 video frame or
    /// still/PSD image) as a [`DisplayPixelSource`] for background clipboard /
    /// screenshot / export jobs. If a large still image evicted its CPU pixel
    /// buffer after GPU upload, returns a file-reload source so the worker
    /// thread reads it on demand without blocking the UI.
    fn active_display_pixel_source(&self) -> Option<DisplayPixelSource> {
        if self.video.active {
            if let Some(video_frame) = self.current_stream_frame.as_ref() {
                let color = self
                    .stream
                    .as_ref()
                    .map(|s| *s.color_info())
                    .unwrap_or_else(|| {
                        VideoColorInfo::resolve_for_dimensions(
                            video_frame.width,
                            video_frame.height,
                        )
                    });
                if let Ok(buf) = decoded_frame_to_pixel_buffer(video_frame, &color) {
                    return Some(DisplayPixelSource::Ready(Arc::new(buf)));
                }
            }
        }
        let image = self.state.current_image.as_ref()?;
        if image.has_cpu_pixels() {
            return Some(DisplayPixelSource::Ready(Arc::clone(&image.buffer)));
        }
        let path = self.state.current_path.clone()?;
        Some(DisplayPixelSource::ReloadFromFile {
            is_layered: is_layered_image_path(&path),
            path,
        })
    }

    /// Captures the current screen state (image / PSD composite / video frame
    /// plus any active annotations) directly as a PNG into the configured
    /// screenshot folder (`Alt+I`, MPC-BE style) without blocking the UI.
    fn save_quick_screenshot(&mut self, ctx: &Context) {
        let frame = self.current_frame_index();
        let Some(pixel_source) = self.active_display_pixel_source() else {
            let s = crate::i18n::strings(self.state.config.language);
            self.set_status(s.clipboard_no_image);
            return;
        };
        let document = self.annotate.doc.clone();
        let out_dir = resolve_screenshot_dir(&self.state.config);
        let file_stem = self
            .state
            .current_path
            .as_deref()
            .and_then(|p| p.file_stem())
            .and_then(|s| s.to_str())
            .unwrap_or("screenshot")
            .to_owned();
        let is_video = self.video.active;
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        let s = crate::i18n::strings(self.state.config.language);
        notify(
            &ui_tx,
            &ctx,
            UiMessage::ExportProgress(format!("{}...", s.exporting_progress)),
        );
        std::thread::spawn(move || {
            let result = (|| -> std::result::Result<PathBuf, String> {
                let buffer = resolve_display_pixel_source(pixel_source)?;
                std::fs::create_dir_all(&out_dir)
                    .map_err(|e| format!("Failed to create screenshot folder: {e}"))?;
                let stamp = screenshot_timestamp_compact();
                let base_name = if is_video {
                    format!("{file_stem}_f{frame:06}_{stamp}")
                } else {
                    format!("{file_stem}_{stamp}")
                };
                let mut out_path = out_dir.join(format!("{base_name}.png"));
                let mut suffix = 1u32;
                while out_path.exists() {
                    out_path = out_dir.join(format!("{base_name}_{suffix}.png"));
                    suffix = suffix.saturating_add(1);
                }
                FlatPngExporter::new()
                    .export(&document, frame, &buffer, &out_path)
                    .map_err(|e| e.to_string())?;
                Ok(out_path)
            })();
            notify(&ui_tx, &ctx, UiMessage::ExportFinished(result));
        });
    }

    /// worker thread. Cancelling the dialog is intentionally a no-op.
    fn export_annotations(&mut self, ctx: &Context, two_layer_psd: bool) {
        if self.video.active {
            self.video.pause();
        }
        let frame = self.current_frame_index();
        let Some(pixel_source) = self.active_display_pixel_source() else {
            self.set_status("Open an image or video before exporting annotations.".to_owned());
            return;
        };
        let document = self.annotate.doc.clone();
        let source_path = self.state.current_path.clone();
        let source_dir = source_path
            .as_deref()
            .and_then(|p| p.parent())
            .map(Path::to_path_buf);
        let file_stem = source_path
            .as_deref()
            .and_then(|path| path.file_stem())
            .and_then(|stem| stem.to_str())
            .unwrap_or("annotations")
            .to_owned();
        let default_name = if self.video.active {
            if two_layer_psd {
                format!("{file_stem}_f{frame:06}_annotated.psd")
            } else {
                format!("{file_stem}_f{frame:06}_annotated.png")
            }
        } else if two_layer_psd {
            format!("{file_stem}_annotated.psd")
        } else {
            format!("{file_stem}_annotated.png")
        };
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        let s = crate::i18n::strings(self.state.config.language);
        self.set_status("Choose an export destination...");
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new()
                .set_title(if two_layer_psd {
                    s.export_psd
                } else {
                    s.export_png
                })
                .set_file_name(default_name);
            dialog = if two_layer_psd {
                dialog.add_filter("Photoshop Document", &["psd"])
            } else {
                dialog.add_filter("PNG Image", &["png"])
            };
            if let Some(dir) = source_dir {
                dialog = dialog.set_directory(dir);
            }
            let Some(out_path) = dialog.save_file() else {
                return;
            };
            notify(
                &ui_tx,
                &ctx,
                UiMessage::ExportProgress(format!("{}...", s.exporting_progress)),
            );
            let buffer = match resolve_display_pixel_source(pixel_source) {
                Ok(buffer) => buffer,
                Err(error) => {
                    notify(&ui_tx, &ctx, UiMessage::ExportFinished(Err(error)));
                    return;
                }
            };
            let result = if two_layer_psd {
                let is_source_psd = source_path.as_deref().is_some_and(|p| {
                    p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("psd"))
                });
                let appended = if is_source_psd {
                    source_path
                        .as_deref()
                        .and_then(|src| std::fs::read(src).ok())
                        .and_then(|orig_bytes| {
                            let ann = media_annotate::render_annotation_layer(
                                &document,
                                frame,
                                buffer.width,
                                buffer.height,
                            )
                            .ok()?;
                            let has_annotations = !document.items_for_frame(frame).is_empty();
                            let mut extra: Vec<(&str, &PixelBuffer)> = Vec::new();
                            let merged = if has_annotations {
                                extra.push(("Annotations", &ann));
                                media_annotate::composite_over(&buffer, &ann).ok()?
                            } else {
                                (*buffer).clone()
                            };
                            media_psd::append_layers_to_psd(&out_path, &orig_bytes, &extra, &merged)
                                .ok()
                        })
                } else {
                    None
                };
                if appended.is_some() {
                    Ok(())
                } else {
                    LayeredPsdExporter::new().export(&document, frame, &buffer, &out_path)
                }
            } else {
                FlatPngExporter::new().export(&document, frame, &buffer, &out_path)
            };
            let result = result.map(|()| out_path).map_err(|error| error.to_string());
            notify(&ui_tx, &ctx, UiMessage::ExportFinished(result));
        });
    }

    /// Exports every video frame that has pen/text annotations as PNGs into a
    /// user-chosen folder, off the UI thread with O(1) single-frame memory.
    fn export_annotated_video_frames(&mut self, ctx: &Context) {
        self.video.pause();
        let Some(stream) = self.stream.as_ref() else {
            self.set_status("No active video stream.".to_owned());
            return;
        };
        let frames = self.annotated_frame_indices();
        if frames.is_empty() {
            self.set_status("No annotated frames to export.".to_owned());
            return;
        }
        let ffmpeg_path = stream.ffmpeg_path().to_path_buf();
        let media_path = stream.media_path().to_path_buf();
        let info = stream.info().clone();
        let document = self.annotate.doc.clone();
        let source_dir = media_path.parent().map(Path::to_path_buf);
        let file_stem = media_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("frame")
            .to_owned();
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        let s = crate::i18n::strings(self.state.config.language);
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title(s.export_annotated_frames);
            if let Some(dir) = source_dir {
                dialog = dialog.set_directory(dir);
            }
            let Some(out_dir) = dialog.pick_folder() else {
                return;
            };
            let result = crate::video_export::export_specific_video_frames(
                &ffmpeg_path,
                &media_path,
                &info,
                &frames,
                &document,
                &out_dir,
                &file_stem,
                |done, total| {
                    notify(
                        &ui_tx,
                        &ctx,
                        UiMessage::ExportProgress(format!(
                            "{} ({done}/{total})",
                            s.exporting_progress
                        )),
                    );
                },
            )
            .map(|_| out_dir);
            notify(&ui_tx, &ctx, UiMessage::ExportFinished(result));
        });
    }

    /// Opens the centered PNG sequence export modal for the active video.
    fn open_sequence_export_modal(&mut self) {
        self.video.pause();
        let last = self.video.total_frames().saturating_sub(1);
        self.sequence_start_frame = 0;
        self.sequence_end_frame = last;
        self.sequence_include_annotations = true;
        self.sequence_export_modal_open = true;
    }

    /// Exports a contiguous frame range as numbered PNGs via a single streaming
    /// FFmpeg pipe (O(1) single-frame memory) on a background thread.
    fn export_video_sequence(&mut self, ctx: &Context) {
        self.video.pause();
        let Some(stream) = self.stream.as_ref() else {
            self.set_status("No active video stream.".to_owned());
            return;
        };
        let max_frame = self.video.total_frames().saturating_sub(1);
        let start = self.sequence_start_frame.min(max_frame);
        let end = self.sequence_end_frame.min(max_frame).max(start);
        let include_annotations = self.sequence_include_annotations;
        let ffmpeg_path = stream.ffmpeg_path().to_path_buf();
        let media_path = stream.media_path().to_path_buf();
        let info = stream.info().clone();
        let document = if include_annotations {
            Some(self.annotate.doc.clone())
        } else {
            None
        };
        let source_dir = media_path.parent().map(Path::to_path_buf);
        let file_stem = media_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("frame")
            .to_owned();
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        let s = crate::i18n::strings(self.state.config.language);
        self.sequence_export_modal_open = false;
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title(s.sequence_export_title);
            if let Some(dir) = source_dir {
                dialog = dialog.set_directory(dir);
            }
            let Some(out_dir) = dialog.pick_folder() else {
                return;
            };
            let result = crate::video_export::export_video_sequence(
                &ffmpeg_path,
                &media_path,
                &info,
                start,
                end,
                document.as_ref(),
                &out_dir,
                &file_stem,
                |done, total| {
                    notify(
                        &ui_tx,
                        &ctx,
                        UiMessage::ExportProgress(format!(
                            "{} ({done}/{total})",
                            s.exporting_progress
                        )),
                    );
                },
            )
            .map(|_| out_dir);
            notify(&ui_tx, &ctx, UiMessage::ExportFinished(result));
        });
    }

    fn show_sequence_export_modal(&mut self, ctx: &Context, tokens: &theme::StudioTokens) {
        if !self.sequence_export_modal_open || !self.video.active {
            return;
        }
        let s = crate::i18n::strings(self.state.config.language);
        let max_frame = self.video.total_frames().saturating_sub(1);
        let annotated = self.annotated_frame_indices();
        let mut start_clicked = false;
        let mut close_clicked = false;
        egui::Window::new(s.sequence_export_title)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .min_width(360.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(s.sequence_start_frame);
                    ui.add(
                        egui::DragValue::new(&mut self.sequence_start_frame).range(0..=max_frame),
                    );
                    ui.add_space(12.0);
                    ui.label(s.sequence_end_frame);
                    ui.add(egui::DragValue::new(&mut self.sequence_end_frame).range(0..=max_frame));
                });
                if self.sequence_end_frame < self.sequence_start_frame {
                    self.sequence_end_frame = self.sequence_start_frame;
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    if ui.button(s.sequence_all_frames).clicked() {
                        self.sequence_start_frame = 0;
                        self.sequence_end_frame = max_frame;
                    }
                    if ui
                        .add_enabled(
                            !annotated.is_empty(),
                            egui::Button::new(s.sequence_annotated_range),
                        )
                        .clicked()
                    {
                        if let (Some(&first), Some(&last)) = (annotated.first(), annotated.last()) {
                            self.sequence_start_frame = first.min(max_frame);
                            self.sequence_end_frame = last.min(max_frame);
                        }
                    }
                });
                ui.add_space(6.0);
                ui.checkbox(
                    &mut self.sequence_include_annotations,
                    s.sequence_include_annotations,
                );
                let count = self
                    .sequence_end_frame
                    .saturating_sub(self.sequence_start_frame)
                    .saturating_add(1);
                ui.label(
                    egui::RichText::new(format!(
                        "{count} frames (f{}..=f{})",
                        self.sequence_start_frame, self.sequence_end_frame
                    ))
                    .small()
                    .color(tokens.text_muted),
                );
                ui.add_space(10.0);
                ui.separator();
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::primary_button(ui, s.sequence_start_export, tokens).clicked() {
                        start_clicked = true;
                    }
                    if ui.button(s.close).clicked() {
                        close_clicked = true;
                    }
                });
            });
        if start_clicked {
            self.export_video_sequence(ctx);
        }
        if close_clicked {
            self.sequence_export_modal_open = false;
        }
    }

    fn handle_annotation_action(&mut self, ctx: &Context, action: AnnotationPanelAction) {
        match action {
            AnnotationPanelAction::SelectTool(tool) => {
                self.annotate.active_tool = tool;
                self.annotation_drawing = false;
                self.pen_filtered_pos = None;
                self.pen_live_tip = None;
                self.pen_last_sample = None;
                self.eraser_last_pos = None;
                self.eraser_undo_recorded = false;
                self.resizing_text = None;
                self.brush_size_drag = None;
                self.clear_text_edit_state();
                self.annotate.pending_stroke.clear();
            }
            AnnotationPanelAction::SetColor(color) => {
                self.annotate.style.color = color;
                if self.inline_text_anchor.is_none() {
                    if let Some(sel_idx) = self.selected_text_index {
                        if let Some(item) = self.annotate.doc.items.get(sel_idx) {
                            if let AnnotationKind::Text { text, .. } = &item.kind {
                                let existing = text.clone();
                                let _ = self.annotate.update_text_item(
                                    sel_idx,
                                    existing,
                                    Some(color),
                                    None,
                                );
                            }
                        }
                    }
                }
            }
            AnnotationPanelAction::SetStrokeWidth(width) => {
                self.annotate.style.stroke_width = crate::panels::clamp_stroke_width(width);
            }
            AnnotationPanelAction::SetOutline(outline, outline_mode) => {
                self.annotate.style.outline = outline;
                self.annotate.style.outline_mode = outline_mode;
                if self.inline_text_anchor.is_none() {
                    if let Some(sel_idx) = self.selected_text_index {
                        let _ = self
                            .annotate
                            .set_item_outline(sel_idx, outline, outline_mode);
                    }
                }
            }
            AnnotationPanelAction::SetTextSize(size) => {
                let clamped = crate::panels::clamp_text_size(size);
                self.annotate.text_size = clamped;
                if self.inline_text_anchor.is_none() {
                    if let Some(sel_idx) = self.selected_text_index {
                        let record_undo = self.text_size_slider_undo_armed;
                        if self
                            .annotate
                            .resize_text_item(sel_idx, clamped, record_undo)
                        {
                            self.text_size_slider_undo_armed = false;
                        }
                    }
                }
            }
            AnnotationPanelAction::SetTextDraft(text) => self.annotate.text_draft = text,
            AnnotationPanelAction::Undo => {
                self.clear_text_edit_state();
                let _ = self.annotate.undo();
            }
            AnnotationPanelAction::Redo => {
                self.clear_text_edit_state();
                let _ = self.annotate.redo();
            }
            AnnotationPanelAction::Save => {}
            AnnotationPanelAction::Clear => {
                self.annotate.reset_for_new_media();
                self.annotation_drawing = false;
                self.clear_text_edit_state();
            }
            AnnotationPanelAction::ExportPng => self.export_annotations(ctx, false),
            AnnotationPanelAction::ExportPsd => self.export_annotations(ctx, true),
            AnnotationPanelAction::ExportAnnotatedFrames => {
                self.export_annotated_video_frames(ctx);
            }
            AnnotationPanelAction::OpenSequenceExport => {
                self.open_sequence_export_modal();
            }
            AnnotationPanelAction::Finish => {
                self.annotate.active_tool = ActiveAnnotationTool::None;
                self.annotation_drawing = false;
                self.inline_text_anchor = None;
                self.inline_text_focus_pending = false;
                self.inline_text_rect = None;
                self.annotate.pending_stroke.clear();
                self.state.show_annotation_bar = false;
            }
        }
        self.state.note_activity(Instant::now());
    }

    fn handle_layer_action(&mut self, ctx: &Context, action: LayerPanelAction) {
        match action {
            LayerPanelAction::ToggleCollapse(layer_index) => {
                let is_folder = self
                    .psd
                    .document
                    .as_ref()
                    .and_then(|document| document.layers.get(layer_index))
                    .is_some_and(|layer| {
                        matches!(
                            layer.section,
                            media_psd::PsdLayerSection::OpenFolder
                                | media_psd::PsdLayerSection::ClosedFolder
                        )
                    });
                if is_folder && !self.psd.collapsed_folders.remove(&layer_index) {
                    self.psd.collapsed_folders.insert(layer_index);
                }
            }
            LayerPanelAction::ToggleVisibility(layer_index) => {
                if self.psd.toggle_layer_visibility(layer_index) {
                    self.schedule_recomposite();
                }
            }
            LayerPanelAction::SetOpacity {
                layer_index,
                opacity,
            } => {
                if self.psd.set_layer_opacity(layer_index, opacity) {
                    self.schedule_recomposite();
                }
            }
            LayerPanelAction::SelectLayer(layer_index) => {
                self.psd.selected_layer = Some(layer_index);
            }
            LayerPanelAction::ResetToOriginal => {
                // Advance the reset watermark before notifying the worker:
                // older queued revisions are discarded, while later edits survive.
                let buffer = self.psd.reset_to_original();
                // The displayed buffer owns the actual pixels from here.
                if let Some(document) = self.psd.document.as_mut() {
                    document.composite_preview = None;
                }
                if let Some(queue) = self.psd_worker.clone() {
                    queue.discard(self.state.current_session, self.psd.revision);
                }
                if let Some(buffer) = buffer.filter(|b| !b.rgba8.is_empty()) {
                    if let Some(image) = self.state.current_image.as_mut() {
                        image.buffer = Arc::new(buffer);
                    }
                    self.psd_color_image = None;
                    self.texture_filter = None;
                    self.texture_dirty = true;
                    let s = crate::i18n::strings(self.state.config.language);
                    self.set_status(s.reset_done);
                } else if let Some(path) = self.state.current_path.clone() {
                    // Original Stage-1 CPU pixels were evicted to GPU: reload
                    // the flattened composite off the UI thread while keeping
                    // current zoom and pan intact.
                    let session = self.state.current_session;
                    let ui_tx = self.ui_tx.clone();
                    let ctx = ctx.clone();
                    let loader = Arc::clone(&self.loader);
                    std::thread::spawn(move || {
                        let is_clip = is_clip_path(&path);
                        let source_format = if is_clip { "clip" } else { "psd" };
                        let result = if is_clip {
                            read_clip_preview_file(&path)
                        } else {
                            read_psd_composite_with_size(&path)
                        }
                        .map(|(buf, file_size_bytes)| {
                            layered_decoded_image_with_file_size(
                                buf,
                                file_size_bytes,
                                source_format,
                            )
                        })
                        .map_err(|error| error.to_string());
                        if loader.current_session_id() != session {
                            return;
                        }
                        notify(
                            &ui_tx,
                            &ctx,
                            UiMessage::PsdOriginalRestored {
                                session_id: session,
                                path,
                                result,
                            },
                        );
                    });
                }
            }
        }
        self.state.note_activity(Instant::now());
    }

    fn annotation_image_rect(&self, viewport: Rect, pixels_per_point: f32) -> Option<Rect> {
        let dimensions = if let Some(frame) = self.current_stream_frame.as_ref() {
            (frame.width, frame.height)
        } else {
            let image = self.state.current_image.as_ref()?;
            (image.buffer.width, image.buffer.height)
        };
        if dimensions.0 == 0 || dimensions.1 == 0 {
            return None;
        }
        let raw = canvas::image_rect(
            viewport,
            dimensions.0,
            dimensions.1,
            self.state.zoom,
            self.state.pan,
            self.state.fit_to_window,
        );
        Some(canvas::snap_rect_to_physical_pixels(
            raw,
            pixels_per_point,
            dimensions,
        ))
    }

    fn clear_text_edit_state(&mut self) {
        self.inline_text_anchor = None;
        self.inline_text_editing_index = None;
        self.inline_text_focus_pending = false;
        self.inline_text_rect = None;
        self.selected_text_index = None;
        self.dragging_text = None;
        self.resizing_text = None;
        self.last_text_click = None;
        self.annotate.text_draft.clear();
    }

    fn begin_editing_selected_text(&mut self, index: usize) {
        let Some(item) = self.annotate.doc.items.get(index) else {
            return;
        };
        let style = media_annotate::AnnotationStyle::from_item(item);
        if let AnnotationKind::Text {
            position,
            text,
            font_size,
        } = &item.kind
        {
            self.annotate.style.color = style.color;
            self.annotate.style.outline = style.outline;
            self.annotate.style.outline_mode = style.outline_mode;
            if let Some(sz) = font_size {
                self.annotate.text_size = crate::panels::clamp_text_size(*sz);
            }
            self.annotate.text_draft = text.clone();
            self.inline_text_anchor = Some((*position, item.start));
            self.inline_text_editing_index = Some(index);
            self.selected_text_index = Some(index);
            self.inline_text_focus_pending = true;
            self.dragging_text = None;
            self.resizing_text = None;
        }
    }

    fn commit_active_inline_text(&mut self) {
        let Some((norm_pos, frame)) = self.inline_text_anchor.take() else {
            return;
        };
        let edit_index = self.inline_text_editing_index.take();
        self.inline_text_focus_pending = false;
        self.inline_text_rect = None;
        let font_size = self.annotate.text_font_size();
        if let Some(idx) = edit_index {
            let draft = std::mem::take(&mut self.annotate.text_draft);
            match self.annotate.update_text_item(
                idx,
                draft,
                Some(self.annotate.style.color),
                Some(font_size),
            ) {
                Ok(true) => {
                    if idx < self.annotate.doc.items.len() {
                        self.selected_text_index = Some(idx);
                    } else {
                        self.selected_text_index = None;
                    }
                }
                Ok(false) => {}
                Err(error) => self.set_status(format!("Text annotation failed: {error}")),
            }
        } else if !self.annotate.text_draft.trim().is_empty() {
            match self
                .annotate
                .commit_text_with_size(norm_pos, frame, Some(font_size))
            {
                Ok(true) => {
                    self.selected_text_index = self.annotate.doc.items.len().checked_sub(1);
                }
                Ok(false) => {}
                Err(error) => self.set_status(format!("Text annotation failed: {error}")),
            }
        } else {
            self.annotate.text_draft.clear();
        }
    }

    fn hit_test_text_item(
        &self,
        painter: &egui::Painter,
        image_rect: Rect,
        pos: Pos2,
        frame: u64,
    ) -> Option<usize> {
        for (idx, item) in self.annotate.doc.items.iter().enumerate().rev() {
            if frame < item.start || frame > item.end {
                continue;
            }
            if let AnnotationKind::Text {
                position,
                text,
                font_size,
            } = &item.kind
            {
                let rect = crate::panels::text_item_screen_rect(
                    painter, image_rect, *position, text, *font_size,
                )
                .expand(8.0);
                if rect.contains(pos) {
                    return Some(idx);
                }
            }
        }
        None
    }

    /// Handles Pen/Text canvas input. All document edits stay in the
    /// headless annotation session; persistence is delegated to workers.
    fn selected_text_box_rect(
        &self,
        painter: &egui::Painter,
        image_rect: Rect,
        frame: u64,
    ) -> Option<(usize, Rect, f32)> {
        let idx = self.selected_text_index?;
        let item = self.annotate.doc.items.get(idx)?;
        if frame < item.start || frame > item.end {
            return None;
        }
        if let AnnotationKind::Text {
            position,
            text,
            font_size,
        } = &item.kind
        {
            let rect = crate::panels::text_item_screen_rect(
                painter, image_rect, *position, text, *font_size,
            )
            .expand(6.0);
            Some((idx, rect, font_size.unwrap_or(24.0)))
        } else {
            None
        }
    }

    fn handle_annotation_input(&mut self, ui: &Ui, viewport: Rect) {
        if !ui.input(|i| i.pointer.primary_down()) {
            self.text_size_slider_undo_armed = true;
        }
        let Some(image_rect) = self.annotation_image_rect(viewport, ui.ctx().pixels_per_point())
        else {
            self.annotation_drawing = false;
            self.pen_filtered_pos = None;
            self.pen_live_tip = None;
            self.pen_last_sample = None;
            self.eraser_last_pos = None;
            self.eraser_undo_recorded = false;
            self.dragging_text = None;
            self.resizing_text = None;
            self.brush_size_drag = None;
            return;
        };
        let frame = self.current_frame_index();
        if let Some(hover) = ui.input(|i| i.pointer.hover_pos()) {
            if image_rect.contains(hover) || self.brush_size_drag.is_some() {
                match self.annotate.active_tool {
                    ActiveAnnotationTool::Pen | ActiveAnnotationTool::Eraser => {
                        if self.brush_size_drag.is_some() || ui.input(|i| i.modifiers.alt) {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                        } else {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                        }
                    }
                    ActiveAnnotationTool::Text => {
                        if let Some(state) = self.resizing_text {
                            let cursor = match state.corner {
                                crate::panels::TextResizeCorner::TopLeft
                                | crate::panels::TextResizeCorner::BottomRight => {
                                    egui::CursorIcon::ResizeNwSe
                                }
                                crate::panels::TextResizeCorner::TopRight
                                | crate::panels::TextResizeCorner::BottomLeft => {
                                    egui::CursorIcon::ResizeNeSw
                                }
                            };
                            ui.ctx().set_cursor_icon(cursor);
                        } else if let Some((corner, _)) = self
                            .selected_text_box_rect(ui.painter(), image_rect, frame)
                            .and_then(|(_, rect, _)| {
                                crate::panels::hit_test_text_resize_handle(rect, hover)
                            })
                        {
                            let cursor = match corner {
                                crate::panels::TextResizeCorner::TopLeft
                                | crate::panels::TextResizeCorner::BottomRight => {
                                    egui::CursorIcon::ResizeNwSe
                                }
                                crate::panels::TextResizeCorner::TopRight
                                | crate::panels::TextResizeCorner::BottomLeft => {
                                    egui::CursorIcon::ResizeNeSw
                                }
                            };
                            ui.ctx().set_cursor_icon(cursor);
                        } else if self.dragging_text.is_some() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                        } else if self
                            .hit_test_text_item(ui.painter(), image_rect, hover, frame)
                            .is_some()
                        {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
                        } else {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
                        }
                    }
                    ActiveAnnotationTool::None => {}
                }
            }
        }

        let eraser_r_px =
            crate::panels::eraser_radius_screen(image_rect, self.annotate.style.stroke_width);
        let eraser_rx = eraser_r_px / image_rect.width().max(1.0);
        let eraser_ry = eraser_r_px / image_rect.height().max(1.0);

        // Velocity-adaptive EMA stabilizer for pen-tablet & mouse drawing:
        // slow precision work gets gentle jitter smoothing (alpha ~0.38),
        // while fast sweeps rise to ~0.94 for near-zero lag tracking.
        let push_stabilized = |annotate: &mut AnnotationSessionState,
                               filtered: &mut Option<Pos2>,
                               live_tip: &mut Option<[f32; 2]>,
                               last_sample: &mut Option<(Pos2, Instant)>,
                               pos: egui::Pos2,
                               force_exact: bool| {
            let raw_norm = normalized_canvas_point(image_rect, pos);
            *live_tip = Some(raw_norm);
            let now = Instant::now();
            let smooth_pos = if force_exact {
                *filtered = Some(pos);
                *last_sample = Some((pos, now));
                pos
            } else {
                let speed_px_per_sec = match *last_sample {
                    Some((prev_p, prev_t)) => {
                        let dt = now.duration_since(prev_t).as_secs_f32().clamp(0.002, 0.05);
                        prev_p.distance(pos) / dt
                    }
                    None => 0.0,
                };
                *last_sample = Some((pos, now));
                let t_speed = ((speed_px_per_sec - 80.0) / 820.0).clamp(0.0, 1.0);
                let alpha = 0.38 + 0.56 * t_speed;
                let next = match *filtered {
                    Some(prev) => Pos2::new(
                        prev.x + alpha * (pos.x - prev.x),
                        prev.y + alpha * (pos.y - prev.y),
                    ),
                    None => pos,
                };
                *filtered = Some(next);
                next
            };
            let pt = normalized_canvas_point(image_rect, smooth_pos);
            let should_push = force_exact
                || match annotate.pending_stroke.last() {
                    None => true,
                    Some(&prev) => {
                        let prev_screen = egui::pos2(
                            image_rect.min.x + prev[0] * image_rect.width(),
                            image_rect.min.y + prev[1] * image_rect.height(),
                        );
                        // 0.75 px minimum spacing keeps fine kanji/retakes crisp
                        // without bloating point arrays on high-Hz pen tablets.
                        prev_screen.distance_sq(smooth_pos) >= 0.5625
                    }
                };
            if should_push {
                annotate.push_stroke_point(pt);
            }
        };

        let events = ui.input(|input| input.events.clone());
        for event in events {
            match event {
                egui::Event::PointerMoved(pos) => {
                    if let Some((start_pos, start_width)) = self.brush_size_drag {
                        let dx = pos.x - start_pos.x;
                        let factor = (dx / 140.0).exp2();
                        let linear = dx * 0.012;
                        self.annotate.style.stroke_width =
                            crate::panels::clamp_stroke_width(start_width * factor + linear);
                        ui.ctx().request_repaint();
                    } else if self.annotation_drawing {
                        match self.annotate.active_tool {
                            ActiveAnnotationTool::Pen => {
                                push_stabilized(
                                    &mut self.annotate,
                                    &mut self.pen_filtered_pos,
                                    &mut self.pen_live_tip,
                                    &mut self.pen_last_sample,
                                    pos,
                                    false,
                                );
                                ui.ctx().request_repaint();
                            }
                            ActiveAnnotationTool::Eraser => {
                                let cur = normalized_canvas_point(image_rect, pos);
                                let prev = self.eraser_last_pos.unwrap_or(cur);
                                if self.annotate.erase_at(
                                    prev,
                                    cur,
                                    eraser_rx,
                                    eraser_ry,
                                    frame,
                                    !self.eraser_undo_recorded,
                                ) {
                                    self.eraser_undo_recorded = true;
                                }
                                self.eraser_last_pos = Some(cur);
                                ui.ctx().request_repaint();
                            }
                            _ => {}
                        }
                    } else if let Some(state) = self.resizing_text {
                        let cur_dist = pos.distance(state.opposite_box).max(8.0);
                        let ratio = (cur_dist / state.start_dist.max(8.0)).clamp(0.2, 6.0);
                        let next_size = crate::panels::clamp_text_size(state.start_size * ratio);
                        let new_pos = self.annotate.doc.items.get(state.index).and_then(|item| {
                            if let AnnotationKind::Text { text, .. } = &item.kind {
                                let new_size = crate::panels::text_item_screen_rect(
                                    ui.painter(),
                                    image_rect,
                                    [0.0, 0.0],
                                    text,
                                    Some(next_size),
                                )
                                .size();
                                let new_top_left = match state.corner {
                                    crate::panels::TextResizeCorner::BottomRight => {
                                        state.opposite_text
                                    }
                                    crate::panels::TextResizeCorner::BottomLeft => Pos2::new(
                                        state.opposite_text.x - new_size.x,
                                        state.opposite_text.y,
                                    ),
                                    crate::panels::TextResizeCorner::TopRight => Pos2::new(
                                        state.opposite_text.x,
                                        state.opposite_text.y - new_size.y,
                                    ),
                                    crate::panels::TextResizeCorner::TopLeft => Pos2::new(
                                        state.opposite_text.x - new_size.x,
                                        state.opposite_text.y - new_size.y,
                                    ),
                                };
                                Some(normalized_canvas_point(image_rect, new_top_left))
                            } else {
                                None
                            }
                        });
                        if self.annotate.resize_text_item_at(
                            state.index,
                            next_size,
                            new_pos,
                            !state.undo_recorded,
                        ) {
                            if let Some(active) = self.resizing_text.as_mut() {
                                active.undo_recorded = true;
                            }
                            self.annotate.text_size = next_size;
                            ui.ctx().request_repaint();
                        }
                    } else if let Some((idx, orig_norm, start_pos, ref mut undo_recorded)) =
                        self.dragging_text
                    {
                        let delta_px = pos - start_pos;
                        if delta_px.length_sq() >= 4.0 {
                            let dx = delta_px.x / image_rect.width().max(1.0);
                            let dy = delta_px.y / image_rect.height().max(1.0);
                            let new_pos = [
                                (orig_norm[0] + dx).clamp(0.0, 1.0),
                                (orig_norm[1] + dy).clamp(0.0, 1.0),
                            ];
                            if self.annotate.move_text_item(idx, new_pos, !*undo_recorded) {
                                *undo_recorded = true;
                                ui.ctx().request_repaint();
                            }
                        }
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers,
                } => {
                    if !image_rect.contains(pos) {
                        if self.inline_text_anchor.is_some() {
                            self.commit_active_inline_text();
                        }
                        continue;
                    }
                    if modifiers.alt
                        && matches!(
                            self.annotate.active_tool,
                            ActiveAnnotationTool::Pen | ActiveAnnotationTool::Eraser
                        )
                    {
                        self.selected_text_index = None;
                        self.brush_size_drag = Some((pos, self.annotate.style.stroke_width));
                        ui.ctx().request_repaint();
                        continue;
                    }
                    let point = normalized_canvas_point(image_rect, pos);
                    if matches!(
                        self.annotate.active_tool,
                        ActiveAnnotationTool::Pen
                            | ActiveAnnotationTool::Eraser
                            | ActiveAnnotationTool::Text
                    ) && self.video.is_playing()
                    {
                        self.video.pause();
                    }
                    match self.annotate.active_tool {
                        ActiveAnnotationTool::Pen => {
                            self.annotate.show_annotations = true;
                            self.selected_text_index = None;
                            self.annotation_drawing = true;
                            self.annotate.pending_stroke.clear();
                            self.pen_filtered_pos = Some(pos);
                            self.pen_live_tip = Some(point);
                            self.pen_last_sample = Some((pos, Instant::now()));
                            self.annotate.push_stroke_point(point);
                            ui.ctx().request_repaint();
                        }
                        ActiveAnnotationTool::Eraser => {
                            self.selected_text_index = None;
                            self.annotation_drawing = true;
                            self.eraser_last_pos = Some(point);
                            self.eraser_undo_recorded = self
                                .annotate
                                .erase_at(point, point, eraser_rx, eraser_ry, frame, true);
                            ui.ctx().request_repaint();
                        }
                        ActiveAnnotationTool::Text => {
                            self.annotate.show_annotations = true;
                            if self.inline_text_anchor.is_some() {
                                self.commit_active_inline_text();
                            }
                            if let Some((sel_idx, corner, opposite_box, box_rect, start_size)) =
                                self.selected_text_box_rect(ui.painter(), image_rect, frame)
                                    .and_then(|(idx, rect, sz)| {
                                        crate::panels::hit_test_text_resize_handle(rect, pos)
                                            .map(|(c, opp)| (idx, c, opp, rect, sz))
                                    })
                            {
                                let text_rect = box_rect.shrink(6.0);
                                let opposite_text = match corner {
                                    crate::panels::TextResizeCorner::TopLeft => {
                                        text_rect.right_bottom()
                                    }
                                    crate::panels::TextResizeCorner::TopRight => {
                                        text_rect.left_bottom()
                                    }
                                    crate::panels::TextResizeCorner::BottomLeft => {
                                        text_rect.right_top()
                                    }
                                    crate::panels::TextResizeCorner::BottomRight => {
                                        text_rect.left_top()
                                    }
                                };
                                let start_dist = pos.distance(opposite_box).max(12.0);
                                self.resizing_text = Some(TextResizeState {
                                    index: sel_idx,
                                    corner,
                                    opposite_box,
                                    opposite_text,
                                    start_dist,
                                    start_size,
                                    undo_recorded: false,
                                });
                                self.dragging_text = None;
                                ui.ctx().request_repaint();
                            } else if let Some(hit_idx) =
                                self.hit_test_text_item(ui.painter(), image_rect, pos, frame)
                            {
                                let now = Instant::now();
                                let is_double = self.last_text_click.is_some_and(|(prev_i, t)| {
                                    prev_i == hit_idx
                                        && now.duration_since(t) <= Duration::from_millis(350)
                                });
                                self.last_text_click = Some((hit_idx, now));
                                if is_double {
                                    self.begin_editing_selected_text(hit_idx);
                                } else {
                                    self.selected_text_index = Some(hit_idx);
                                    if let Some(item) = self.annotate.doc.items.get(hit_idx) {
                                        let style =
                                            media_annotate::AnnotationStyle::from_item(item);
                                        self.annotate.style.color = style.color;
                                        self.annotate.style.outline = style.outline;
                                        self.annotate.style.outline_mode = style.outline_mode;
                                        if let AnnotationKind::Text {
                                            position,
                                            font_size,
                                            ..
                                        } = &item.kind
                                        {
                                            if let Some(sz) = font_size {
                                                self.annotate.text_size =
                                                    crate::panels::clamp_text_size(*sz);
                                            }
                                            self.dragging_text =
                                                Some((hit_idx, *position, pos, false));
                                        }
                                    }
                                }
                                ui.ctx().request_repaint();
                            } else {
                                self.selected_text_index = None;
                                self.last_text_click = None;
                                self.annotate.text_draft.clear();
                                self.inline_text_anchor = Some((point, frame));
                                self.inline_text_editing_index = None;
                                self.inline_text_focus_pending = true;
                                ui.ctx().request_repaint();
                            }
                        }
                        ActiveAnnotationTool::None => {}
                    }
                }
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    ..
                } => {
                    if self.annotation_drawing {
                        match self.annotate.active_tool {
                            ActiveAnnotationTool::Pen => {
                                push_stabilized(
                                    &mut self.annotate,
                                    &mut self.pen_filtered_pos,
                                    &mut self.pen_live_tip,
                                    &mut self.pen_last_sample,
                                    pos,
                                    true,
                                );
                                self.annotation_drawing = false;
                                self.pen_filtered_pos = None;
                                self.pen_live_tip = None;
                                self.pen_last_sample = None;
                                if let Err(error) = self.annotate.finish_stroke(frame) {
                                    self.set_status(format!("Pen annotation failed: {error}"));
                                }
                            }
                            ActiveAnnotationTool::Eraser => {
                                let cur = normalized_canvas_point(image_rect, pos);
                                let prev = self.eraser_last_pos.unwrap_or(cur);
                                let _ = self.annotate.erase_at(
                                    prev,
                                    cur,
                                    eraser_rx,
                                    eraser_ry,
                                    frame,
                                    !self.eraser_undo_recorded,
                                );
                                self.annotation_drawing = false;
                                self.eraser_last_pos = None;
                                self.eraser_undo_recorded = false;
                            }
                            _ => {
                                self.annotation_drawing = false;
                            }
                        }
                    }
                    self.dragging_text = None;
                    self.resizing_text = None;
                    self.brush_size_drag = None;
                }
                _ => {}
            }
        }
        // Keep tracking responsive across coalesced OS frames and finalize
        // cleanly if the primary button was released outside the viewport.
        if self.annotation_drawing {
            let (primary_down, latest_pos) =
                ui.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos()));
            match self.annotate.active_tool {
                ActiveAnnotationTool::Pen => {
                    if let Some(pos) = latest_pos {
                        push_stabilized(
                            &mut self.annotate,
                            &mut self.pen_filtered_pos,
                            &mut self.pen_live_tip,
                            &mut self.pen_last_sample,
                            pos,
                            !primary_down,
                        );
                    }
                    if !primary_down {
                        self.annotation_drawing = false;
                        self.pen_filtered_pos = None;
                        self.pen_live_tip = None;
                        self.pen_last_sample = None;
                        if let Err(error) = self.annotate.finish_stroke(frame) {
                            self.set_status(format!("Pen annotation failed: {error}"));
                        }
                    } else {
                        ui.ctx().request_repaint();
                    }
                }
                ActiveAnnotationTool::Eraser => {
                    if let Some(pos) = latest_pos {
                        let cur = normalized_canvas_point(image_rect, pos);
                        let prev = self.eraser_last_pos.unwrap_or(cur);
                        if self.annotate.erase_at(
                            prev,
                            cur,
                            eraser_rx,
                            eraser_ry,
                            frame,
                            !self.eraser_undo_recorded,
                        ) {
                            self.eraser_undo_recorded = true;
                        }
                        self.eraser_last_pos = Some(cur);
                    }
                    if !primary_down {
                        self.annotation_drawing = false;
                        self.eraser_last_pos = None;
                        self.eraser_undo_recorded = false;
                    } else {
                        ui.ctx().request_repaint();
                    }
                }
                _ => {
                    self.annotation_drawing = false;
                }
            }
        }
        if !ui.input(|i| i.pointer.primary_down()) {
            self.dragging_text = None;
            self.resizing_text = None;
            self.brush_size_drag = None;
        }
    }

    /// Photoshop / Clip Studio style transparent inline text box anchored
    /// directly at the clicked point on the image/video.
    fn show_inline_text_editor(
        &mut self,
        ctx: &Context,
        _tokens: &theme::StudioTokens,
        viewport: Rect,
    ) {
        let Some((norm_pos, _frame)) = self.inline_text_anchor else {
            self.inline_text_rect = None;
            return;
        };
        if !self.state.show_annotation_bar
            || self.annotate.active_tool != ActiveAnnotationTool::Text
        {
            self.clear_text_edit_state();
            return;
        }
        let Some(image_rect) = self.annotation_image_rect(viewport, ctx.pixels_per_point()) else {
            self.clear_text_edit_state();
            return;
        };
        let scale = crate::panels::annotation_display_scale(image_rect);
        let screen_font_size = (self.annotate.text_font_size() * scale).clamp(6.0, 240.0);
        let raw_pos = egui::pos2(
            image_rect.min.x + norm_pos[0].clamp(0.0, 1.0) * image_rect.width(),
            image_rect.min.y + norm_pos[1].clamp(0.0, 1.0) * image_rect.height(),
        );
        let screen = ctx.screen_rect();
        let frame_pad_x = 4.0_f32;
        let frame_pad_y = 2.0_f32;
        let anchor_pos = egui::pos2(
            (raw_pos.x - frame_pad_x).clamp(
                screen.min.x + 2.0,
                (screen.max.x - 48.0).max(screen.min.x + 2.0),
            ),
            (raw_pos.y - frame_pad_y).clamp(
                screen.min.y + 2.0,
                (screen.max.y - (screen_font_size + 12.0)).max(screen.min.y + 2.0),
            ),
        );
        let s = crate::i18n::strings(self.state.config.language);
        let [r, g, b, a] = self.annotate.style.color;
        let text_color = egui::Color32::from_rgba_unmultiplied(r, g, b, a);
        let font_id = egui::FontId::proportional(screen_font_size);
        let measure_text = if self.annotate.text_draft.is_empty() {
            s.hint_text
        } else {
            self.annotate.text_draft.as_str()
        };
        let measured_w = ctx.fonts(|fonts| {
            measure_text
                .split('\n')
                .map(|line| {
                    fonts
                        .layout_no_wrap(line.to_owned(), font_id.clone(), text_color)
                        .size()
                        .x
                })
                .fold(0.0_f32, f32::max)
        });
        let max_w = (screen.max.x - anchor_pos.x - 16.0).max(64.0);
        let desired_w = (measured_w + screen_font_size.max(28.0)).clamp(64.0, max_w);
        let mut commit = false;
        let mut cancel = false;
        let accent = egui::Color32::from_rgba_unmultiplied(79, 140, 255, 210);
        let editor_frame = egui::Frame::NONE
            .fill(egui::Color32::TRANSPARENT)
            .stroke(egui::Stroke::new(1.0_f32, accent))
            .corner_radius(egui::CornerRadius::same(2))
            .inner_margin(egui::Margin::symmetric(
                frame_pad_x as i8,
                frame_pad_y as i8,
            ));
        let mut layouter = |ui: &egui::Ui, buf: &dyn egui::TextBuffer, _wrap_width: f32| {
            ui.fonts(|f| f.layout_no_wrap(buf.as_str().to_owned(), font_id.clone(), text_color))
        };
        let area_resp = egui::Area::new(egui::Id::new("inline_text_editor"))
            .fixed_pos(anchor_pos)
            .movable(false)
            .interactable(true)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                editor_frame.show(ui, |ui| {
                    ui.set_min_width(desired_w);
                    let response = ui.add(
                        egui::TextEdit::multiline(&mut self.annotate.text_draft)
                            .id_salt("inline_canvas_text_input")
                            .frame(false)
                            .margin(egui::Margin::ZERO)
                            .clip_text(false)
                            .desired_rows(1)
                            .return_key(Some(egui::KeyboardShortcut::new(
                                egui::Modifiers::CTRL,
                                egui::Key::Enter,
                            )))
                            .background_color(egui::Color32::TRANSPARENT)
                            .font(font_id.clone())
                            .text_color(text_color)
                            .hint_text(s.hint_text)
                            .desired_width(desired_w)
                            .layouter(&mut layouter),
                    );
                    if self.inline_text_focus_pending {
                        response.request_focus();
                        self.inline_text_focus_pending = false;
                    }
                    let plain_enter_commit = ui.input(|i| {
                        let ime_active = i.events.iter().any(|e| matches!(e, egui::Event::Ime(_)));
                        !ime_active
                            && !i.modifiers.ctrl
                            && !i.modifiers.command
                            && !i.modifiers.shift
                            && i.key_pressed(egui::Key::Enter)
                    });
                    if (response.has_focus() || response.lost_focus()) && plain_enter_commit {
                        commit = true;
                    }
                    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        cancel = true;
                    }
                });
            });
        self.inline_text_rect = Some(area_resp.response.rect);
        if cancel {
            self.annotate.text_draft.clear();
            self.inline_text_anchor = None;
            self.inline_text_editing_index = None;
            self.inline_text_focus_pending = false;
            self.inline_text_rect = None;
            ctx.request_repaint();
        } else if commit {
            self.commit_active_inline_text();
            ctx.request_repaint();
        }
    }

    fn navigate(&mut self, ctx: &Context, direction: i32) {
        let next = if direction >= 0 {
            self.state.folder.next_path()
        } else {
            self.state.folder.prev_path()
        };
        match next {
            Some(path) => self.open_image(ctx, path),
            None => {
                let msg = if self.video.active {
                    "No videos in this folder."
                } else {
                    "No images in this folder."
                };
                self.set_status(msg.to_owned());
            }
        }
    }

    /// Starts an asynchronous load for `path` and schedules the folder scan
    /// and watch update on background threads. Performs no blocking work.
    fn open_image(&mut self, ctx: &Context, path: PathBuf) {
        if path.as_os_str().is_empty() {
            self.set_status("Refusing to open an empty file path.".to_owned());
            return;
        }
        let session = self.loader.next_session_id();
        // Batch F (P0-2): release the previous PSD's layer pixels held by
        // the compositor worker before anything else is loaded.
        if let Some(queue) = self.psd_worker.as_ref() {
            queue.clear_document();
        }
        self.state.begin_load(session, path.clone());
        self.full_res_upgrade_in_flight = None;
        self.annotate.reset_for_new_media();
        self.annotation_drawing = false;
        self.clear_text_edit_state();
        self.canvas.reset_interaction();
        self.state.status_message = None;
        self.state.status_expires_at = None;
        let mut recovered_lock = false;
        match self.shared.lock() {
            Ok(mut guard) => guard.current_path = Some(path.clone()),
            Err(poisoned) => {
                // A panicked writer should not blind the file watcher;
                // recover the guard, keep the value, and record it.
                poisoned.into_inner().current_path = Some(path.clone());
                recovered_lock = true;
            }
        }
        if recovered_lock {
            self.set_status(
                "Recovered from a corrupted internal lock; file watching continued.".to_owned(),
            );
        }
        let locality = classify_storage_locality(&path);
        self.current_storage_locality = locality;
        self.deferred_neighbor_prefetch = false;
        if locality.is_network() {
            // Suppress live `ReadDirectoryChangesW` directory watching on
            // SMB/NAS shares to avoid network stalls and remote handle overhead.
            let _ = self.dir_tx.send(None);
        } else if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                // A failed send only means the watcher thread is gone;
                // WatcherFailed messages would have reported it earlier.
                let _ = self.dir_tx.send(Some(parent.to_path_buf()));
            }
        }
        if is_video_path(&path) {
            self.state.reset_view();
            self.state.show_layer_panel = false;
            self.state.video_scrubbing = false;
            // Immediately drop all still-image, PSD, CPU mip, GPU still, and
            // hover-thumbnail caches before starting video decoding so RAM
            // never spikes during still -> video transitions.
            self.release_caches_for_video(true);
            // Drop any previous streaming session immediately so old decoders
            // and frame ring buffers are freed before opening the new stream.
            self.stream = None;
            self.current_stream_frame = None;
            self.sync_scrub_thumbnail_session();
            self.ensure_video_backend(ctx);
            match self.video_worker_tx.clone() {
                Some(tx) => {
                    self.video.begin_video_load();
                    self.video_engine_session = None;
                    if tx
                        .send(VideoWorkerCommand::OpenStream {
                            ui_session: session,
                            path: path.clone(),
                        })
                        .is_err()
                    {
                        self.video_worker_tx = None;
                        self.video.clear();
                        self.set_status(
                            "Video worker disconnected; video playback is unavailable.".to_owned(),
                        );
                    }
                }
                None => {
                    self.video.clear();
                    self.video_engine_session = None;
                    // No backend: remember the request and offer the managed
                    // LGPL download instead of a dead-end status message.
                    self.pending_video_path = Some(path.clone());
                    self.ffmpeg_prompt_open = true;
                    self.set_status("FFmpeg is required to play this video.");
                }
            }
        } else if is_layered_image_path(&path) {
            self.video.clear();
            self.video_engine_session = None;
            self.stream = None;
            self.current_stream_frame = None;
            self.release_wgpu_video_textures();
            self.sync_scrub_thumbnail_session();
            self.state.video_scrubbing = false;
            self.nearest_blend_texture = None;
            self.psd.begin_psd_load();
            let run_stage2_now = self.state.show_layer_panel;
            self.psd.stage2_loading = run_stage2_now;
            let ui_tx = self.ui_tx.clone();
            let ctx = ctx.clone();
            let stage_path = path.clone();
            let loader = Arc::clone(&self.loader);
            std::thread::spawn(move || {
                let is_clip = is_clip_path(&stage_path);
                let source_format = if is_clip { "clip" } else { "psd" };
                if !run_stage2_now {
                    // Fast seek-based Stage 1 path: skips Layer and Mask Info
                    // (PSD) or external raster chunks (.clip) so large files
                    // over SMB/NAS transfer only the preview section and keep
                    // peak RAM low, closing the OS handle before decoding.
                    let stage1 = if is_clip {
                        read_clip_preview_file(&stage_path)
                    } else {
                        read_psd_composite_with_size(&stage_path)
                    }
                    .map(|(buffer, file_size_bytes)| {
                        layered_decoded_image_with_file_size(buffer, file_size_bytes, source_format)
                    })
                    .map_err(|error| error.to_string());
                    if loader.current_session_id() != session {
                        return;
                    }
                    notify(
                        &ui_tx,
                        &ctx,
                        UiMessage::PsdStage1Loaded {
                            session_id: session,
                            path: stage_path,
                            result: stage1,
                        },
                    );
                    return;
                }
                // Layers panel is already open: single disk read for Stage 1 +
                // Stage 2, releasing the OS file handle immediately.
                let bytes = match std::fs::read(&stage_path) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        let cause = error.to_string();
                        notify(
                            &ui_tx,
                            &ctx,
                            UiMessage::PsdStage1Loaded {
                                session_id: session,
                                path: stage_path.clone(),
                                result: Err(cause.clone()),
                            },
                        );
                        notify(
                            &ui_tx,
                            &ctx,
                            UiMessage::PsdStage2Loaded {
                                session_id: session,
                                path: stage_path,
                                result: Err(cause),
                            },
                        );
                        return;
                    }
                };
                if loader.current_session_id() != session {
                    return;
                }
                let file_size_bytes = bytes.len() as u64;
                let stage1 = if is_clip {
                    read_clip_preview_bytes(&bytes)
                } else {
                    read_psd_composite_bytes(&bytes)
                }
                .map(|buffer| {
                    layered_decoded_image_with_file_size(buffer, file_size_bytes, source_format)
                })
                .map_err(|error| error.to_string());
                notify(
                    &ui_tx,
                    &ctx,
                    UiMessage::PsdStage1Loaded {
                        session_id: session,
                        path: stage_path.clone(),
                        result: stage1,
                    },
                );
                if loader.current_session_id() != session {
                    return;
                }
                let doc_result = if is_clip {
                    read_clip_document_bytes(&bytes)
                } else {
                    read_psd_document_layers_only_bytes(&bytes)
                };
                drop(bytes);
                if loader.current_session_id() != session {
                    return;
                }
                let stage2 = doc_result
                    .map(PreparedPsd::new)
                    .map_err(|error| error.to_string());
                if loader.current_session_id() != session {
                    return;
                }
                notify(
                    &ui_tx,
                    &ctx,
                    UiMessage::PsdStage2Loaded {
                        session_id: session,
                        path: stage_path,
                        result: stage2,
                    },
                );
            });
        } else {
            self.nearest_blend_texture = None;
            self.psd.clear();
            self.state.show_layer_panel = false;
            self.video.clear();
            self.clear_advanced_media_state();
            self.video_engine_session = None;
            self.stream = None;
            self.current_stream_frame = None;
            self.release_wgpu_video_textures();
            self.sync_scrub_thumbnail_session();
            self.state.video_scrubbing = false;
            self.loader.request(path.clone(), session);
        }
        let target_is_video = is_video_path(&path);
        let folder_matches_kind = self
            .state
            .folder
            .paths()
            .first()
            .is_some_and(|first| is_video_path(first) == target_is_video);
        if folder_matches_kind && self.state.folder.select(&path) {
            self.maybe_prefetch_neighbors();
        } else {
            self.spawn_folder_scan(ctx, path);
        }
    }

    /// Directory scanning is file I/O and must never run on the UI thread.
    fn spawn_folder_scan(&self, ctx: &Context, path: PathBuf) {
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let message = match scan_media_folder(&path) {
                Ok(index) => UiMessage::FolderScanned { path, index },
                Err(error) => UiMessage::FolderScanFailed {
                    path,
                    cause: error.to_string(),
                },
            };
            notify(&ui_tx, &ctx, message);
        });
    }

    /// Releases GPU NV12 Y/UV video textures immediately when leaving video mode.
    fn release_wgpu_video_textures(&self) {
        if let Some(render_state) = self.wgpu_render_state.as_ref() {
            crate::video_wgpu::release_nv12_textures(render_state);
        }
    }

    /// Releases GPU still-image textures immediately when leaving still mode.
    fn release_wgpu_still_textures(&self) {
        if let Some(render_state) = self.wgpu_render_state.as_ref() {
            crate::still_wgpu::release_still_textures(render_state);
        }
    }

    /// Immediately frees still-image LRU cache, PSD documents, CPU mip cache,
    /// GPU still textures, and scrub-thumbnail cache when entering or starting
    /// video playback so switching from stills to video never stacks memory.
    fn release_caches_for_video(&mut self, drop_thumb_worker: bool) {
        self.loader.clear_cache();
        self.state.current_image = None;
        self.psd.clear();
        if let Some(queue) = self.psd_worker.as_ref() {
            queue.clear_document();
        }
        self.psd_color_image = None;
        self.image_texture = None;
        self.nearest_blend_texture = None;
        self.texture_filter = None;
        self.mip_cache.clear();
        self.mip_cache.shrink_to_fit();
        self.image_texture_mip_level = 0;
        self.release_wgpu_still_textures();
        self.thumb_cache.clear();
        self.thumb_texture = None;
        self.thumb_texture_frame = None;
        if drop_thumb_worker {
            self.thumb_worker = None;
            self.thumb_session = None;
            self.thumb_debounce.reset();
        }
        self.deferred_neighbor_prefetch = false;
        self.full_res_upgrade_in_flight = None;
    }

    /// Lightweight cache trim executed whenever video playback resumes from
    /// pause: flushes any lingering still-image, CPU mip, GPU still, and hover
    /// thumbnail caches without dropping the active video texture or session.
    fn release_still_and_transient_caches_on_play(&mut self) {
        self.loader.clear_cache();
        if !self.mip_cache.is_empty() {
            self.mip_cache.clear();
            self.mip_cache.shrink_to_fit();
        }
        self.psd_color_image = None;
        self.release_wgpu_still_textures();
        if !self.thumb_cache.is_empty() {
            self.thumb_cache.clear();
        }
        self.thumb_texture = None;
        self.thumb_texture_frame = None;
        if let Some(worker) = self.thumb_worker.as_ref() {
            worker.cancel();
        }
    }

    /// Evicts resident CPU pixel bytes for large still / PSD Stage-1 images
    /// once they have been uploaded to the persistent GPU texture, so large
    /// files (e.g. 9000x10000 PSD = 360 MB) stay well below reference RAM.
    fn maybe_evict_large_cpu_image(&mut self) {
        if self.psd.edited || self.video.active {
            return;
        }
        let Some(path) = self.state.current_path.clone() else {
            return;
        };
        let threshold = self
            .effective_hardware_profile
            .tuning()
            .cpu_image_evict_threshold_bytes;
        let should_evict = self.state.current_image.as_ref().is_some_and(|image| {
            image.has_cpu_pixels()
                && image.source_format != "video"
                && image.cpu_pixel_bytes() >= threshold
        });
        if !should_evict {
            return;
        }
        if let Some(image) = self.state.current_image.as_ref() {
            let evicted = image.without_cpu_pixels();
            self.state.current_image = Some(evicted.clone());
            if self.psd.original_composite.is_some() {
                self.psd.original_composite = Some(evicted);
            }
        }
        // Drop any matching LRU cache entry so the Arc<PixelBuffer> refcount
        // drops to zero immediately.
        self.loader.invalidate(&path);
    }

    /// Triggers an asynchronous background reload of native full-resolution
    /// pixels when the user zooms into an oversized Tier-1 still image whose
    /// CPU buffer was evicted. Tier-1 remains visible with zero flicker until
    /// the reload finishes.
    fn request_full_res_still_upgrade(&mut self, ctx: &Context) {
        if self.video.active || self.psd.edited {
            return;
        }
        let session = self.state.current_session;
        if self.full_res_upgrade_in_flight == Some(session) {
            return;
        }
        let Some(path) = self.state.current_path.clone() else {
            return;
        };
        self.full_res_upgrade_in_flight = Some(session);
        let is_layered = is_layered_image_path(&path);
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        let loader = Arc::clone(&self.loader);
        std::thread::spawn(move || {
            if loader.current_session_id() != session {
                return;
            }
            let result = resolve_display_pixel_source(DisplayPixelSource::ReloadFromFile {
                path: path.clone(),
                is_layered,
            });
            if loader.current_session_id() != session {
                return;
            }
            notify(
                &ui_tx,
                &ctx,
                UiMessage::StillFullResLoaded {
                    session_id: session,
                    path,
                    result,
                },
            );
        });
    }

    /// Lazily spawns the persistent PSD compositor worker on first Stage-2 load.
    fn ensure_psd_worker(&mut self, ctx: &Context) {
        if self.psd_worker.is_some() {
            return;
        }
        let psd_queue = Arc::new(PsdCompositorQueue::default());
        let build_egui_color_image = self.wgpu_render_state.is_none();
        match spawn_psd_compositor_worker(
            self.ui_tx.clone(),
            ctx.clone(),
            Arc::clone(&psd_queue),
            build_egui_color_image,
        ) {
            Ok(handle) => {
                self.psd_worker = Some(psd_queue);
                self.psd_worker_handle = Some(handle);
            }
            Err(error) => {
                eprintln!("stanish-view: PSD compositor worker failed to start: {error}");
            }
        }
    }

    /// On slow/remote drives (SMB/NAS, USB), defers neighbor prefetch until the
    /// active foreground image finishes loading so background I/O never stalls
    /// the image the user is waiting to see.
    fn maybe_prefetch_neighbors(&mut self) {
        if self.video.active {
            return;
        }
        let foreground_ready = self
            .state
            .current_path
            .as_deref()
            .is_some_and(|p| self.loader.cached(p).is_some())
            || self.psd.original_composite.is_some();
        if self.current_storage_locality.is_slow_or_remote() && !foreground_ready {
            self.deferred_neighbor_prefetch = true;
            return;
        }
        self.deferred_neighbor_prefetch = false;
        self.prefetch_neighbors();
    }

    /// Prefetches the direct neighbours of the current folder cursor without
    /// moving the cursor itself. Uses session-guarded sequential 1-item
    /// prefetch on network/removable drives and Safe profile to avoid parallel
    /// random I/O thrashing.
    fn prefetch_neighbors(&self) {
        let len = self.state.folder.len();
        if len == 0 {
            return;
        }
        let current = self.state.folder.current_index().unwrap_or(0);
        let paths = self.state.folder.paths();
        let next = paths[(current + 1) % len].clone();
        let slow_or_remote = self.current_storage_locality.is_slow_or_remote();
        let single_neighbor = slow_or_remote
            || self
                .effective_hardware_profile
                .tuning()
                .prefetch_neighbor_count
                <= 1;
        let candidates: Vec<PathBuf> = if single_neighbor {
            vec![next]
        } else {
            let previous = paths[(current + len - 1) % len].clone();
            vec![next, previous]
        };
        let paths = candidates
            .into_iter()
            .filter(|path| !is_layered_image_path(path) && !is_video_path(path))
            .collect::<Vec<_>>();
        if !paths.is_empty() {
            self.loader.prefetch_neighbors_for_session(
                Some(self.state.current_session),
                &paths,
                slow_or_remote,
            );
        }
    }

    /// Lazily probes FFmpeg (preferring direct LGPL FFI with automatic CLI
    /// fallback) and spawns the video worker thread the first time a video is
    /// opened or Settings inspects the backend status.
    fn ensure_video_backend(&mut self, ctx: &Context) {
        if self.video_worker_tx.is_some() || self.video_backend_probed {
            return;
        }
        self.video_backend_probed = true;
        let managed_dir = managed_ffmpeg_dir(&self.config_path);
        match detect_video_backends(&managed_dir) {
            Ok(detected) => {
                let ffi_active = detected.ffi.is_some();
                let ffi_for_ui = detected.ffi.clone();
                let (tx, rx) = mpsc::channel::<VideoWorkerCommand>();
                let prefer_p010 = self
                    .wgpu_render_state
                    .as_ref()
                    .is_some_and(crate::video_wgpu::supports_p010_textures);
                spawn_video_worker(
                    detected.ffi,
                    detected.process,
                    self.effective_hardware_profile,
                    self.wgpu_render_state.is_some(),
                    prefer_p010,
                    self.ui_tx.clone(),
                    ctx.clone(),
                    rx,
                );
                self.video_worker_tx = Some(tx);
                self.video_ffi_active = ffi_active;
                self.ffi_api = ffi_for_ui;
                self.video_backend_error = None;
            }
            Err(error) => {
                eprintln!("stanish-view: FFmpeg backend unavailable: {error}");
                self.video_worker_tx = None;
                self.video_backend_error = Some(error);
            }
        }
    }

    /// Starts Stage 2 full-layer decoding for the active `.psd` / `.clip` file
    /// on demand when the user opens the Layers panel.
    fn ensure_psd_stage2(&mut self, ctx: &Context) {
        if self.psd.document.is_some() || self.psd.stage2_loading {
            return;
        }
        let Some(stage_path) = self.state.current_path.clone() else {
            return;
        };
        if !is_layered_image_path(&stage_path) {
            return;
        }
        self.psd.stage2_loading = true;
        let session = self.state.current_session;
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        let loader = Arc::clone(&self.loader);
        std::thread::spawn(move || {
            let bytes = match std::fs::read(&stage_path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    notify(
                        &ui_tx,
                        &ctx,
                        UiMessage::PsdStage2Loaded {
                            session_id: session,
                            path: stage_path,
                            result: Err(error.to_string()),
                        },
                    );
                    return;
                }
            };
            if loader.current_session_id() != session {
                return;
            }
            let is_clip = is_clip_path(&stage_path);
            let doc_result = if is_clip {
                read_clip_document_bytes(&bytes)
            } else {
                read_psd_document_layers_only_bytes(&bytes)
            };
            drop(bytes);
            if loader.current_session_id() != session {
                return;
            }
            let stage2 = doc_result
                .map(PreparedPsd::new)
                .map_err(|error| error.to_string());
            if loader.current_session_id() != session {
                return;
            }
            notify(
                &ui_tx,
                &ctx,
                UiMessage::PsdStage2Loaded {
                    session_id: session,
                    path: stage_path,
                    result: stage2,
                },
            );
        });
    }

    fn toggle_fullscreen(&mut self, ctx: &Context) {
        self.state.is_fullscreen = !self.state.is_fullscreen;
        self.fullscreen_chrome_visible = false;
        self.pointer_over_chrome = false;
        self.state.note_activity(Instant::now());
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(self.state.is_fullscreen));
    }

    /// Builds the bottom-bar video HDR/SDR toggle pill `(label, tooltip, accent, clickable)`.
    fn build_video_status_badge(&mut self) -> Option<(String, String, bool, bool)> {
        if !self.state.config.advanced_video_player {
            return None;
        }
        let color = self.stream.as_ref().map(|s| *s.color_info())?;
        let hdr10_plus_peak = self
            .current_stream_frame
            .as_ref()
            .and_then(|f| f.hdr10_plus_peak_nits());
        let is_hdr_source = matches!(color.transfer, TransferFunc::Pq | TransferFunc::Hlg);
        if !is_hdr_source {
            let matrix = match color.matrix {
                ColorMatrix::Bt601 => "BT.601",
                ColorMatrix::Bt709 => "BT.709",
                ColorMatrix::Bt2020 => "BT.2020",
            };
            let depth = if color.bit_depth > 8 {
                format!("{}-bit", color.bit_depth)
            } else {
                "8-bit".to_owned()
            };
            let display_info = self
                .hdr_presenter
                .as_mut()
                .map(|h| h.query_display_hdr())
                .unwrap_or_default();
            if color.matrix == ColorMatrix::Bt2020 {
                if display_info.hdr_active && !self.hdr_force_sdr {
                    return Some((
                        "BT.2020".to_owned(),
                        format!(
                            "BT.2020 広色域パススルー出力 ({depth}) · 色域破綻防止のため RTX Video HDR 自動バイパス · クリックで SDR 切替"
                        ),
                        true,
                        true,
                    ));
                }
                if display_info.hdr_active {
                    return Some((
                        "SDR 2020".to_owned(),
                        format!(
                            "SDR 表示 ({matrix} · {depth} · 手動 OFF) · クリックで BT.2020 広色域パススルーに戻す"
                        ),
                        false,
                        true,
                    ));
                }
                return Some((
                    "SDR 2020".to_owned(),
                    format!("SDR 表示 ({matrix} · {depth} · Windows HDR オフ)"),
                    false,
                    false,
                ));
            }
            let can_rtx_hdr = display_info.hdr_active
                && self
                    .hdr_presenter
                    .as_ref()
                    .is_some_and(WindowsHdrPresenter::supports_rtx_video);
            if can_rtx_hdr && self.rtx_hdr_enabled {
                let rtx_hdr_running = self
                    .hdr_presenter
                    .as_ref()
                    .is_some_and(WindowsHdrPresenter::rtx_hdr_active)
                    || self.last_hdr_paused_by_chrome_only;
                let (label, tip, accent) = if rtx_hdr_running {
                    (
                        "RTX HDR",
                        format!(
                            "RTX Video HDR 出力 (SDR→HDR10 · {matrix} · {depth} · NVIDIA App 側設定有効時に適用) · クリックで SDR に戻す"
                        ),
                        true,
                    )
                } else {
                    (
                        "RTX HDR",
                        "RTX Video HDR 待機中 (非対応またはドライバ拒否) · クリックで SDR に戻す"
                            .to_owned(),
                        false,
                    )
                };
                return Some((label.to_owned(), tip, accent, true));
            }
            if can_rtx_hdr {
                return Some((
                    "SDR".to_owned(),
                    format!("SDR 表示 ({matrix} · {depth}) · クリックで RTX Video HDR 有効化"),
                    false,
                    true,
                ));
            }
            return Some((
                "SDR".to_owned(),
                format!("SDR 表示 ({matrix} · {depth})"),
                false,
                false,
            ));
        }

        let display_info = self
            .hdr_presenter
            .as_mut()
            .map(|h| h.query_display_hdr())
            .unwrap_or_default();
        let can_toggle_hdr = display_info.hdr_active;
        let native_active = !self.hdr_force_sdr
            && (self.last_native_hdr_presented
                || (self.last_hdr_paused_by_chrome_only && display_info.hdr_active));

        if native_active {
            let dtm_cfg = self.state.config.hdr10_dtm;
            let dtm_stats = self
                .hdr_presenter
                .as_ref()
                .map(WindowsHdrPresenter::hdr10_dtm_stats)
                .unwrap_or_default();
            let hdr10_plus_wins =
                hdr10_plus_peak.is_some() && (!dtm_cfg.enabled || dtm_cfg.respect_hdr10_plus);
            let dtm_active = !hdr10_plus_wins && (dtm_stats.active || dtm_cfg.enabled);
            let label = if hdr10_plus_wins {
                "HDR10+"
            } else if dtm_active && color.transfer == TransferFunc::Hlg {
                "HLG DTM"
            } else if dtm_active {
                "HDR10 DTM"
            } else if color.transfer == TransferFunc::Hlg {
                "HLG"
            } else {
                "HDR10"
            };
            let mut details = Vec::new();
            if display_info.max_luminance_nits > 0.0 {
                details.push(format!(
                    "モニター {:.0} nit",
                    display_info.max_luminance_nits
                ));
            }
            if let Some(dyn_peak) = hdr10_plus_peak {
                details.push(format!("シーン {dyn_peak:.0} nit"));
            } else if let Some(static_peak) = color.hdr.and_then(|h| h.effective_peak_nits()) {
                details.push(format!("ソース {static_peak:.0} nit"));
            }
            if dtm_active && dtm_stats.active {
                details.push(format!(
                    "DTM APL {:.1} / P99 {:.0} nit",
                    dtm_stats.scene_apl_nits, dtm_stats.scene_p99_nits
                ));
            }
            let mut tip = if details.is_empty() {
                format!("ネイティブ {label} 出力")
            } else {
                format!("ネイティブ {label} 出力 ({})", details.join(" / "))
            };
            if can_toggle_hdr {
                tip.push_str(" · 左クリックで SDR 切替 / 右クリック・Alt+H で DTM 調整");
            } else {
                tip.push_str(" · Alt+H で DTM 調整");
            }
            Some((label.to_owned(), tip, true, can_toggle_hdr))
        } else {
            let tip = if self.hdr_force_sdr && display_info.hdr_active {
                "SDR 変換表示 (手動 OFF) · クリックで HDR 出力に戻す"
            } else if !display_info.hdr_active {
                #[cfg(windows)]
                {
                    "SDR 変換表示 (Windows HDR オフ)"
                }
                #[cfg(not(windows))]
                {
                    "SDR 変換表示"
                }
            } else {
                "SDR 変換表示 (オーバーレイ表示中)"
            };
            Some(("HDR→SDR".to_owned(), tip.to_owned(), false, can_toggle_hdr))
        }
    }

    /// Builds the bottom-bar audio format toggle pill `(label, tooltip, accent, clickable)`.
    fn build_audio_status_badge(&self) -> Option<(String, String, bool, bool)> {
        if !self.state.config.advanced_video_player {
            return None;
        }
        let active_track = self
            .selected_audio_track
            .and_then(|idx| self.media_tracks.audio_tracks.get(idx));
        let compact_name = |full: &str| -> String {
            let upper = full.to_ascii_uppercase();
            if upper.contains("TRUEHD") && upper.contains("ATMOS") {
                "ATMOS".to_owned()
            } else if upper.contains("TRUEHD") {
                "TrueHD".to_owned()
            } else if upper.contains("ATMOS") {
                "DD+ Atmos".to_owned()
            } else if upper.contains("E-AC-3")
                || upper.contains("EAC3")
                || upper.contains("DIGITAL PLUS")
            {
                "EAC3".to_owned()
            } else if upper.contains("AC-3")
                || upper.contains("AC3")
                || upper.contains("DOLBY DIGITAL")
            {
                "AC3".to_owned()
            } else if upper.contains("DTS:X") {
                "DTS:X".to_owned()
            } else if upper.contains("DTS-HD") {
                "DTS-HD".to_owned()
            } else if upper.contains("DTS") {
                "DTS".to_owned()
            } else if upper.contains("AAC") {
                "AAC".to_owned()
            } else if upper.contains("FLAC") {
                "FLAC".to_owned()
            } else if upper.contains("OPUS") {
                "OPUS".to_owned()
            } else if upper.contains("PCM") {
                "PCM".to_owned()
            } else if upper.contains("MP3") {
                "MP3".to_owned()
            } else if upper.contains("VORBIS") {
                "OGG".to_owned()
            } else {
                full.chars().take(8).collect()
            }
        };

        if let Some(bt_player) = self.bitstream_player.as_ref() {
            let bt_label = bt_player.active_label();
            let (short, tip) = if let Some(track) = active_track {
                let full = track.format_badge();
                let ch = track.channel_label();
                let short = if bt_label == "DTS" && (full.starts_with("DTS-HD") || full == "DTS:X")
                {
                    "DTS".to_owned()
                } else {
                    compact_name(&full)
                };
                let detail = if ch.is_empty() {
                    full
                } else {
                    format!("{full} ({ch})")
                };
                (
                    short,
                    format!("ビットストリーム出力: {detail} · クリックで 2.0ch 切替"),
                )
            } else {
                (
                    compact_name(bt_label),
                    format!("ビットストリーム出力: {bt_label} · クリックで 2.0ch 切替"),
                )
            };
            return Some((short, tip, true, true));
        }

        let track = active_track?;
        let is_surround = track.channels > 2;
        let full = track.format_badge();
        let ch = track.channel_label();
        if is_surround && self.state.config.audio_stereo_downmix {
            return Some((
                "2.0ch".to_owned(),
                format!("2.0ch ステレオ変換中 ({full}) · クリックでサラウンド出力に戻す"),
                false,
                true,
            ));
        }
        let short = compact_name(&full);
        let mut tip = if ch.is_empty() {
            format!("PCM 出力: {full}")
        } else {
            format!("PCM 出力: {full} ({ch})")
        };
        if let Some(spec) = self
            .audio_player
            .as_ref()
            .map(VideoAudioPlayer::device_spec)
        {
            tip.push_str(&format!(" · {}ch / {} Hz", spec.channels, spec.sample_rate));
        }
        if is_surround {
            tip.push_str(" · クリックで 2.0ch 切替");
        }
        Some((short, tip, is_surround, is_surround))
    }

    /// Builds the bottom-bar GPU upscaler toggle pill `(label, tooltip, accent, clickable)`.
    fn build_upscaler_status_badge(&self) -> Option<(String, String, bool, bool)> {
        if !self.state.config.advanced_video_player {
            return None;
        }
        let mode = self.state.config.video_upscaler;
        if mode == VideoUpscalerMode::Off {
            return None;
        }
        let vsr_status = self
            .hdr_presenter
            .as_ref()
            .map_or(RtxVsrStatus::Standby, WindowsHdrPresenter::rtx_vsr_status);
        let vsr_running = !self.upscaler_bypass && vsr_status == RtxVsrStatus::Active;
        let (label, mode_desc) = match mode {
            VideoUpscalerMode::Off => return None,
            VideoUpscalerMode::Cas => ("CAS", "CAS".to_owned()),
            VideoUpscalerMode::Fsr => ("FSR", "FSR".to_owned()),
            VideoUpscalerMode::Anime4k => ("Anime4K", "Anime4K".to_owned()),
            VideoUpscalerMode::RtxVsr => {
                if self.upscaler_bypass {
                    ("VSR", "RTX VSR".to_owned())
                } else if vsr_running {
                    ("VSR", "RTX VSR (NVIDIA dGPU 動作中)".to_owned())
                } else {
                    let reason = match vsr_status {
                        RtxVsrStatus::NotUpscaling => {
                            "表示サイズが元解像度以下 → FSR 代替".to_owned()
                        }
                        RtxVsrStatus::SourceTooLarge => "元解像度が 1440p 超 → FSR 代替".to_owned(),
                        RtxVsrStatus::NoNvidiaGpu => "NVIDIA GPU 未検出 → FSR 代替".to_owned(),
                        RtxVsrStatus::DriverRejected(hr) => {
                            format!("ドライバ拡張拒否 (0x{:08X}) → FSR 代替", hr as u32)
                        }
                        RtxVsrStatus::StepFailed(step) => {
                            format!("VSR 初期化失敗 ({step}) → FSR 代替")
                        }
                        RtxVsrStatus::VideoProcessorFailed => "D3D11 VP 失敗 → FSR 代替".to_owned(),
                        RtxVsrStatus::Standby | RtxVsrStatus::Active => "FSR 代替".to_owned(),
                    };
                    ("VSR·FSR", format!("RTX VSR ({reason})"))
                }
            }
        };
        let rtx_hdr_active_now = self
            .hdr_presenter
            .as_ref()
            .is_some_and(WindowsHdrPresenter::rtx_hdr_active);
        if !self.upscaler_bypass && rtx_hdr_active_now && mode != VideoUpscalerMode::RtxVsr {
            return Some((
                label.to_owned(),
                format!(
                    "超解像: {mode_desc} (RTX Video HDR 優先のため一時バイパス · RTX VSR なら併用可) · クリックで補正なしに切替"
                ),
                false,
                true,
            ));
        }
        if self.upscaler_bypass {
            Some((
                label.to_owned(),
                format!("超解像: 補正なし ({mode_desc} 待機) · クリックで有効化"),
                false,
                true,
            ))
        } else {
            Some((
                label.to_owned(),
                format!("超解像: {mode_desc} · クリックで補正なしに切替"),
                true,
                true,
            ))
        }
    }

    /// Fullscreen chrome is revealed only by an edge hover or by an
    /// explicitly opened panel. Keeping this state separate from the normal
    /// idle timer prevents an arbitrary pointer movement in the middle of
    /// the media from bringing the chrome back.
    fn update_fullscreen_chrome(&mut self, ctx: &Context) {
        if !self.state.is_fullscreen {
            self.fullscreen_chrome_visible = false;
            return;
        }
        let psd_active = self.psd.document.is_some()
            || self.psd.stage2_loading
            || self
                .state
                .current_path
                .as_deref()
                .is_some_and(is_layered_image_path);
        if self.state.show_details_drawer
            || self.state.show_settings_modal
            || self.state.show_annotation_bar
            || (self.state.show_layer_panel && psd_active)
            || self.video.scrubber_dragging
            || egui::Popup::is_any_open(ctx)
        {
            self.fullscreen_chrome_visible = true;
            return;
        }
        // Keep chrome open while actively pressing/dragging on a chrome widget
        // (e.g. compare opacity slider or a slightly dragged button click).
        if self.fullscreen_chrome_visible
            && self.pointer_over_chrome
            && !self.compare.dragging_wipe
            && ctx.input(|i| i.pointer.any_down())
        {
            return;
        }
        let pointer = ctx.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()));
        let Some(pointer) = pointer else {
            self.fullscreen_chrome_visible = false;
            return;
        };
        let screen = ctx.screen_rect();
        let (top_trigger, bottom_trigger) = if self.fullscreen_chrome_visible {
            let min_keep = screen.min.y + if self.compare.active { 120.0 } else { 84.0 };
            let top_keep = (self.last_fs_top_edge + 28.0).max(min_keep);
            (top_keep, screen.max.y - 112.0)
        } else {
            (screen.min.y + 64.0, screen.max.y - 88.0)
        };
        self.fullscreen_chrome_visible = pointer.y <= top_trigger || pointer.y >= bottom_trigger;
    }

    /// Hides the mouse cursor over the media canvas after 2 seconds of
    /// pointer inactivity (both windowed and fullscreen) and restores it
    /// immediately on pointer movement, click, or scroll.
    fn update_cursor_auto_hide(&mut self, ctx: &Context) {
        const CURSOR_AUTO_HIDE_DELAY: Duration = Duration::from_secs(2);

        let (focused, pointer_pos, pointer_active, scrolled) = ctx.input(|i| {
            let pos = i.pointer.hover_pos().or_else(|| i.pointer.interact_pos());
            let active = i.pointer.any_down() || i.pointer.delta().length_sq() > 0.25;
            let scrolled =
                i.smooth_scroll_delta.length_sq() > 0.0 || i.raw_scroll_delta.length_sq() > 0.0;
            (i.viewport().focused.unwrap_or(true), pos, active, scrolled)
        });

        let Some(pos) = pointer_pos else {
            self.last_cursor_pos = None;
            return;
        };

        let now = Instant::now();
        let moved = self
            .last_cursor_pos
            .is_none_or(|prev| (prev - pos).length_sq() > 0.25);
        if moved || pointer_active || scrolled {
            self.last_cursor_pos = Some(pos);
            self.last_cursor_move = now;
        }

        let modal_or_ui_active = !focused
            || self.pointer_over_chrome
            || self.state.show_settings_modal
            || self.shortcuts_modal_open
            || self.ffmpeg_prompt_open
            || self.update_modal_open
            || self.sequence_export_modal_open
            || self.file_dialog_open
            || self.inline_text_rect.is_some()
            || ctx.wants_keyboard_input()
            || ctx
                .layer_id_at(pos)
                .is_some_and(|id| id.order != egui::Order::Background);

        if modal_or_ui_active {
            self.last_cursor_move = now;
            return;
        }

        let elapsed = now.saturating_duration_since(self.last_cursor_move);
        if elapsed >= CURSOR_AUTO_HIDE_DELAY {
            ctx.set_cursor_icon(egui::CursorIcon::None);
        } else {
            ctx.request_repaint_after(CURSOR_AUTO_HIDE_DELAY - elapsed);
        }
    }

    fn open_file_dialog(&mut self, ctx: &Context) {
        if self.file_dialog_open {
            return;
        }
        self.file_dialog_open = true;
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        let s = crate::i18n::strings(self.state.config.language);
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title(s.open_media_dialog)
                .add_filter(s.media_files_filter, MEDIA_EXTENSIONS)
                .pick_file();
            notify(&ui_tx, &ctx, UiMessage::FilePicked(picked));
        });
    }

    /// Starts the managed LGPL FFmpeg download on a background thread. The
    /// UI thread only flips state and schedules; download, extraction, and
    /// staging all happen off-thread and report through `UiMessage`.
    fn start_ffmpeg_install(&mut self, ctx: &Context) {
        if self.ffmpeg_installing {
            return;
        }
        self.ffmpeg_installing = true;
        self.set_status("Downloading FFmpeg (LGPL)...");
        let dest = managed_ffmpeg_dir(&self.config_path);
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = install_ffmpeg_lgpl(&dest)
                .map(|_| dest)
                .map_err(|error| error.to_string());
            notify(&ui_tx, &ctx, UiMessage::FfmpegInstallFinished(result));
        });
    }

    /// Checks GitHub Releases on a background thread (never blocks UI).
    /// Automatic startup checks wait 3 seconds off-thread before launching
    /// PowerShell so first-frame decode and startup stay instantaneous.
    fn start_update_check(&mut self, ctx: &Context, manual: bool) {
        if self.update_checking {
            return;
        }
        self.update_checking = true;
        if manual {
            let s = crate::i18n::strings(self.state.config.language);
            self.update_status_text = Some(s.checking_updates.to_owned());
        }
        let repo = crate::updater::effective_repo(self.state.config.update_repo.as_deref());
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if !manual {
                std::thread::sleep(Duration::from_secs(3));
            }
            let result = crate::updater::check_latest_release(repo.as_deref());
            notify(
                &ui_tx,
                &ctx,
                UiMessage::UpdateCheckFinished { manual, result },
            );
        });
    }

    /// Downloads, verifies SHA-256, and launches the update on a background thread.
    fn start_update_apply(&mut self, ctx: &Context) {
        if self.update_applying {
            return;
        }
        let Some(release) = self.available_update.clone() else {
            return;
        };
        let Ok(current_exe) = std::env::current_exe() else {
            self.update_error_text = Some("failed to resolve current executable path".to_owned());
            return;
        };
        let mode = crate::updater::detect_install_mode(&current_exe);
        self.update_applying = true;
        self.update_error_text = None;
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = crate::updater::download_and_apply_update(&release, mode, &current_exe);
            notify(&ui_tx, &ctx, UiMessage::UpdateApplyFinished(result));
        });
    }

    /// Persists the skipped release tag so automatic startup checks stay quiet.
    fn skip_available_update(&mut self, ctx: &Context) {
        let Some(tag) = self.available_update.as_ref().map(|r| r.tag_name.clone()) else {
            self.update_modal_open = false;
            return;
        };
        self.update_modal_open = false;
        let mut config = self.state.config.clone();
        config.skipped_update_version = Some(tag);
        let save_gen = self
            .config_save_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        let path = self.config_path.clone();
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let message = match save_config(&path, &config) {
                Ok(()) => UiMessage::ConfigSaved(save_gen, Ok(config)),
                Err(error) => UiMessage::ConfigSaved(save_gen, Err(error.to_string())),
            };
            notify(&ui_tx, &ctx, message);
        });
    }

    /// Persists the settings draft through `save_config` on a background
    /// thread; the UI state only changes once the save succeeded.
    fn save_settings(&mut self, ctx: &Context) {
        let mut config = self.state.config.clone();
        config.language = self.settings_draft.language;
        config.theme = self.settings_draft.theme;
        config.transparent_bg = self.settings_draft.transparent_bg;
        config.scale_filter = self.settings_draft.scale_filter;
        config.wheel_action = self.settings_draft.wheel_action;
        let next_width =
            crate::panels::clamp_stroke_width(self.settings_draft.default_stroke_width);
        if (config.default_stroke_width - next_width).abs() > f32::EPSILON {
            self.annotate.style.stroke_width = next_width;
        }
        config.default_stroke_width = next_width;
        config.video_seek_seconds = self.settings_draft.video_seek_seconds.clamp(1, 120);
        config.auto_check_updates = self.settings_draft.auto_check_updates;
        config.show_full_filename = self.settings_draft.show_full_filename;
        config.advanced_video_player = self.settings_draft.advanced_video_player;
        config.video_upscaler = self.settings_draft.video_upscaler;
        let screenshot_trimmed = self.settings_draft.screenshot_dir.trim();
        config.screenshot_dir = if screenshot_trimmed.is_empty() {
            None
        } else {
            Some(screenshot_trimmed.to_owned())
        };
        config.external_apps = self.settings_draft.external_apps.clone();
        config.shortcuts = self.settings_draft.shortcuts.clone();
        let save_gen = self
            .config_save_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        let path = self.config_path.clone();
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let message = match save_config(&path, &config) {
                Ok(()) => UiMessage::ConfigSaved(save_gen, Ok(config)),
                Err(error) => UiMessage::ConfigSaved(save_gen, Err(error.to_string())),
            };
            notify(&ui_tx, &ctx, message);
        });
        self.set_status("Saving configuration...".to_owned());
    }

    fn persist_shortcuts_only(&self, ctx: &Context) {
        let config = self.state.config.clone();
        let save_gen = self
            .config_save_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        let path = self.config_path.clone();
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let message = match save_config(&path, &config) {
                Ok(()) => UiMessage::ConfigSaved(save_gen, Ok(config)),
                Err(error) => UiMessage::ConfigSaved(save_gen, Err(error.to_string())),
            };
            notify(&ui_tx, &ctx, message);
        });
    }

    fn export_shortcut_preset(&self, ctx: &Context) {
        let effective: std::collections::BTreeMap<String, String> = self
            .state
            .commands
            .commands()
            .iter()
            .map(|m| (m.id.as_str().to_owned(), m.binding.clone()))
            .collect();
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Export Shortcut Preset")
                .set_file_name("stanish-view-shortcuts.json")
                .add_filter("JSON Preset", &["json"])
                .save_file()
            else {
                return;
            };
            let result = serde_json::to_string_pretty(&effective)
                .map_err(|e| e.to_string())
                .and_then(|json| std::fs::write(&path, json).map_err(|e| e.to_string()))
                .map(|()| path);
            notify(&ui_tx, &ctx, UiMessage::ShortcutPresetExported(result));
        });
    }

    fn import_shortcut_preset(&self, ctx: &Context) {
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let Some(path) = rfd::FileDialog::new()
                .set_title("Import Shortcut Preset")
                .add_filter("JSON Preset", &["json"])
                .pick_file()
            else {
                return;
            };
            let result = std::fs::read_to_string(&path)
                .map_err(|e| e.to_string())
                .and_then(|raw| {
                    serde_json::from_str::<std::collections::BTreeMap<String, String>>(&raw)
                        .map_err(|e| e.to_string())
                });
            notify(&ui_tx, &ctx, UiMessage::ShortcutPresetImported(result));
        });
    }

    fn open_external_app_exe_dialog(&self, ctx: &Context) {
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picked = rfd::FileDialog::new()
                .set_title("Select External Application")
                .add_filter("Executable", &["exe", "bat", "cmd"])
                .pick_file();
            notify(&ui_tx, &ctx, UiMessage::ExternalAppExePicked(picked));
        });
    }

    fn open_screenshot_dir_dialog(&self, ctx: &Context) {
        let initial = {
            let trimmed = self.settings_draft.screenshot_dir.trim();
            if trimmed.is_empty() {
                default_pictures_dir()
            } else {
                PathBuf::from(trimmed)
            }
        };
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut dialog = rfd::FileDialog::new().set_title("Select Screenshot Folder");
            if initial.exists() {
                dialog = dialog.set_directory(initial);
            }
            let picked = dialog.pick_folder();
            notify(&ui_tx, &ctx, UiMessage::ScreenshotDirPicked(picked));
        });
    }

    fn matching_external_apps(&self) -> Vec<ExternalAppPreset> {
        let ext = self
            .state
            .current_path
            .as_deref()
            .and_then(|p| p.extension())
            .map(|e| e.to_string_lossy().to_lowercase());
        self.state
            .config
            .external_apps
            .iter()
            .filter(|preset| {
                preset.enabled
                    && (preset.file_extensions.is_empty()
                        || ext.as_deref().is_some_and(|e| {
                            preset
                                .file_extensions
                                .iter()
                                .any(|c| c.trim().trim_start_matches('.').eq_ignore_ascii_case(e))
                        }))
            })
            .cloned()
            .collect()
    }

    fn launch_external_app_preset(&mut self, ctx: &Context, preset: ExternalAppPreset) {
        let Some(path) = self.state.current_path.clone() else {
            return;
        };
        let launcher = self.launcher;
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let message = match launcher.launch_preset(&preset, &path) {
                Ok(()) => UiMessage::ExternalLaunch(Ok(())),
                Err(error) => UiMessage::ExternalLaunch(Err(error.to_string())),
            };
            notify(&ui_tx, &ctx, message);
        });
    }

    /// Runs an HKCU association action on a background thread.
    fn run_association_action(&self, ctx: &Context, action: AssociationAction) {
        let association = Arc::clone(&self.association);
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = match action {
                AssociationAction::Register => association.register(),
                AssociationAction::Unregister => association.unregister(),
                AssociationAction::OpenSettings => association.open_settings(),
            };
            let message = match result {
                Ok(()) => UiMessage::AssocAction(Ok(())),
                Err(error) => UiMessage::AssocAction(Err(error.to_string())),
            };
            notify(&ui_tx, &ctx, message);
        });
    }

    fn copy_image_to_clipboard(&mut self, ctx: &Context) {
        let s = crate::i18n::strings(self.state.config.language);
        let Some(pixel_source) = self.active_display_pixel_source() else {
            self.set_status(s.clipboard_no_image);
            return;
        };
        let clipboard = Arc::clone(&self.clipboard);
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let message = match resolve_display_pixel_source(pixel_source) {
                Ok(buffer) => match clipboard.copy_png(&buffer) {
                    Ok(()) => UiMessage::ClipboardAction(Ok(()), ClipboardActionKind::Image),
                    Err(error) => UiMessage::ClipboardAction(
                        Err(error.to_string()),
                        ClipboardActionKind::Image,
                    ),
                },
                Err(error) => UiMessage::ClipboardAction(Err(error), ClipboardActionKind::Image),
            };
            notify(&ui_tx, &ctx, message);
        });
    }

    fn copy_files_to_clipboard(&mut self, ctx: &Context) {
        let Some(path) = self.state.current_path.clone() else {
            let s = crate::i18n::strings(self.state.config.language);
            self.set_status(s.clipboard_no_image);
            return;
        };
        let clipboard = Arc::clone(&self.clipboard);
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let message = match clipboard.copy_files(std::slice::from_ref(&path)) {
                Ok(()) => UiMessage::ClipboardAction(Ok(()), ClipboardActionKind::File),
                Err(error) => {
                    UiMessage::ClipboardAction(Err(error.to_string()), ClipboardActionKind::File)
                }
            };
            notify(&ui_tx, &ctx, message);
        });
    }

    /// Launches the configured external app for the current image.
    fn launch_external_app(&mut self, ctx: &Context) {
        let Some(path) = self.state.current_path.clone() else {
            self.set_status("No image loaded; nothing to open externally.".to_owned());
            return;
        };
        let presets = &self.state.config.external_apps;
        if presets.is_empty() {
            self.set_status(
                "No external apps configured; add a preset in the config file.".to_owned(),
            );
            return;
        }
        let extension = path
            .extension()
            .map(|ext| ext.to_string_lossy().to_lowercase());
        let selected = presets
            .iter()
            .find(|preset| {
                preset.enabled
                    && extension.as_deref().is_some_and(|ext| {
                        preset.file_extensions.iter().any(|candidate| {
                            candidate
                                .trim()
                                .trim_start_matches('.')
                                .eq_ignore_ascii_case(ext)
                        })
                    })
            })
            .or_else(|| presets.iter().find(|preset| preset.enabled));
        let Some(preset) = selected else {
            self.set_status("No enabled external apps configured.".to_owned());
            return;
        };
        let preset = preset.clone();
        let launcher = self.launcher;
        let ui_tx = self.ui_tx.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let message = match launcher.launch_preset(&preset, &path) {
                Ok(()) => UiMessage::ExternalLaunch(Ok(())),
                Err(error) => UiMessage::ExternalLaunch(Err(error.to_string())),
            };
            notify(&ui_tx, &ctx, message);
        });
    }

    /// Single-row 36 px top bar: 開く on the left, truncated filename plus
    /// folder badge centered (badge only for non-video), and right groups
    /// in guaranteed left-to-right order — zoom, background
    /// switcher (non-video only), copy buttons, ペン, レイヤー/詳細, 設定.
    /// Windowed: permanently docked `TopBottomPanel::top`. Fullscreen:
    /// floating foreground `Area` only while `fullscreen_chrome_visible`.
    fn show_chrome(
        &mut self,
        ctx: &Context,
        tokens: &theme::StudioTokens,
        right_reserve: f32,
    ) -> (f32, f32, f32) {
        let now = Instant::now();
        if self.state.is_fullscreen && !self.fullscreen_chrome_visible {
            self.pointer_over_chrome = false;
            return (0.0, 0.0, 0.0);
        }
        let psd_active = self.psd.document.is_some()
            || self.psd.stage2_loading
            || self
                .state
                .current_path
                .as_deref()
                .is_some_and(is_layered_image_path);
        let s = crate::i18n::strings(self.state.config.language);
        let video_active = self.video.active;
        let mut outcome = TopBarOutcome::default();

        // Lay out the right-side floating islands FIRST so we know their exact
        // left edge (`right_rect.min.x`) in the same frame and can dynamically
        // truncate the filename island before the two could ever collide.
        let right_resp = egui::Area::new(egui::Id::new("top_right_islands"))
            .anchor(
                egui::Align2::RIGHT_TOP,
                egui::vec2(-(right_reserve + 12.0), 10.0),
            )
            .movable(false)
            .interactable(true)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(8.0, 0.0);
                ui.spacing_mut().button_padding = egui::vec2(7.0, 3.0);
                ui.horizontal_centered(|ui| {
                    // Modular right-side islands in natural left-to-right order.
                    // Append new `render_*_island` slots here for future features.
                    self.render_view_island(ui, tokens, s, &mut outcome);
                    if !video_active {
                        self.render_bg_island(ui, tokens, s, &mut outcome);
                    }
                    self.render_copy_island(ui, tokens, s, false, &mut outcome);
                    self.render_studio_island(ui, tokens, s, psd_active, &mut outcome);
                });
            });
        let right_rect = right_resp.response.rect;
        let has_index_badge = !video_active && !self.state.folder.is_empty();
        let fixed_left_chrome = if has_index_badge {
            148.0_f32
        } else {
            100.0_f32
        };
        let max_left_island_w = (right_rect.min.x - 24.0).max(0.0);
        let max_name_w = if self.state.config.show_full_filename {
            (max_left_island_w - fixed_left_chrome).max(24.0)
        } else {
            (max_left_island_w - fixed_left_chrome).clamp(24.0, 220.0)
        };

        let left_resp = egui::Area::new(egui::Id::new("top_left_island"))
            .fixed_pos(egui::pos2(12.0, 10.0))
            .movable(false)
            .interactable(true)
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
                ui.spacing_mut().button_padding = egui::vec2(7.0, 3.0);
                ui.horizontal_centered(|ui| {
                    self.render_checker_mode_island(ui, tokens, s, &mut outcome);
                    self.render_file_island(ui, tokens, s, video_active, max_name_w, &mut outcome);
                });
            });

        let left_rect = left_resp.response.rect;
        let hovered = ctx
            .pointer_hover_pos()
            .is_some_and(|pos| left_rect.contains(pos) || right_rect.contains(pos));
        let overlay_bottom_y = left_rect.max.y.max(right_rect.max.y);
        self.pointer_over_chrome = hovered;
        if outcome.zoom_center {
            if self.state.fit_to_window {
                self.state.set_actual_size();
            } else {
                self.state.reset_view();
            }
            self.state.note_activity(now);
        }
        if outcome.zoom_in {
            self.state.set_zoom(self.state.zoom * 1.25);
            self.state.note_activity(now);
        }
        if outcome.zoom_out {
            self.state.set_zoom(self.state.zoom / 1.25);
            self.state.note_activity(now);
        }
        if let Some(mode) = outcome.bg_mode {
            self.state.config.transparent_bg = mode;
        }
        if outcome.copy_image {
            self.copy_image_to_clipboard(ctx);
        }
        if outcome.copy_file {
            self.copy_files_to_clipboard(ctx);
        }
        if let Some(preset) = outcome.external_app {
            self.launch_external_app_preset(ctx, preset);
        }
        if outcome.open {
            self.open_file_dialog(ctx);
        }
        if outcome.settings {
            self.state.show_settings_modal = true;
            self.fullscreen_chrome_visible = self.state.is_fullscreen;
        }
        if outcome.details {
            let open_details = !self.state.show_details_drawer;
            self.state.show_details_drawer = open_details;
            self.state.show_layer_panel = false;
            self.fullscreen_chrome_visible = self.state.is_fullscreen;
            self.state.note_activity(now);
        }
        if outcome.pen {
            self.state.show_annotation_bar = !self.state.show_annotation_bar;
            if self.state.show_annotation_bar {
                if self.annotate.active_tool == ActiveAnnotationTool::None {
                    self.annotate.active_tool = ActiveAnnotationTool::Pen;
                }
            } else {
                self.annotate.active_tool = ActiveAnnotationTool::None;
                self.annotation_drawing = false;
                self.clear_text_edit_state();
                self.annotate.pending_stroke.clear();
            }
            self.fullscreen_chrome_visible = self.state.is_fullscreen;
            self.state.note_activity(now);
        }
        if outcome.toggle_annotations_visible {
            self.annotate.show_annotations = !self.annotate.show_annotations;
            if !self.annotate.show_annotations {
                self.commit_active_inline_text();
                self.selected_text_index = None;
            }
            self.state.note_activity(now);
        }
        if outcome.compare {
            self.toggle_compare_mode(ctx);
            self.state.note_activity(now);
        }
        if outcome.checker {
            self.toggle_checker_mode(ctx);
            self.state.note_activity(now);
        }
        if outcome.layers {
            let open_layers = !self.state.show_layer_panel;
            self.state.show_layer_panel = open_layers;
            self.state.show_details_drawer = false;
            if open_layers {
                self.ensure_psd_stage2(ctx);
            }
            self.fullscreen_chrome_visible = self.state.is_fullscreen;
            self.state.note_activity(now);
        }
        (overlay_bottom_y, left_rect.width(), right_rect.width())
    }

    fn render_file_island(
        &self,
        ui: &mut Ui,
        tokens: &theme::StudioTokens,
        s: &crate::i18n::UiStrings,
        video_active: bool,
        max_name_w: f32,
        outcome: &mut TopBarOutcome,
    ) {
        theme::island_group(ui, tokens, |ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            if theme::icon_button(ui, theme::StudioIcon::FolderOpen, false, None, tokens)
                .on_hover_text(format!("{} (Ctrl+O)", s.open))
                .clicked()
            {
                outcome.open = true;
            }
            if let Some(path) = self.state.current_path.as_ref() {
                theme::island_divider(ui, tokens);
                let name = file_name_text(Some(path.as_path()));
                ui.scope(|ui| {
                    ui.set_max_width(max_name_w);
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&name)
                                .strong()
                                .size(12.0)
                                .color(tokens.text_primary),
                        )
                        .truncate(),
                    )
                    .on_hover_text(name);
                });
            }
            if !video_active && !self.state.folder.is_empty() {
                if let Some(index) = self.state.folder.current_index() {
                    let badge = format!("{}/{}", index + 1, self.state.folder.len());
                    egui::Frame::NONE
                        .fill(tokens.hover_bg)
                        .corner_radius(egui::CornerRadius::same(7))
                        .inner_margin(egui::Margin::symmetric(6, 2))
                        .show(ui, |ui| {
                            ui.label(
                                egui::RichText::new(badge)
                                    .monospace()
                                    .color(tokens.text_muted)
                                    .size(11.0),
                            );
                        });
                }
            }
        });
    }

    fn render_studio_island(
        &self,
        ui: &mut Ui,
        tokens: &theme::StudioTokens,
        s: &crate::i18n::UiStrings,
        psd_active: bool,
        outcome: &mut TopBarOutcome,
    ) {
        theme::island_group(ui, tokens, |ui| {
            let pen_active = self.state.show_annotation_bar;
            if theme::icon_button(
                ui,
                theme::StudioIcon::Pen,
                pen_active,
                Some(tokens.retake),
                tokens,
            )
            .on_hover_text(s.annotate)
            .clicked()
            {
                outcome.pen = true;
            }
            if !self.annotate.doc.items.is_empty() {
                let visible = self.annotate.show_annotations;
                let icon = if visible {
                    theme::StudioIcon::Eye
                } else {
                    theme::StudioIcon::EyeOff
                };
                let tip = if visible {
                    s.hide_annotations
                } else {
                    s.show_annotations
                };
                if theme::icon_button(ui, icon, visible, None, tokens)
                    .on_hover_text(tip)
                    .clicked()
                {
                    outcome.toggle_annotations_visible = true;
                }
            }
            theme::island_divider(ui, tokens);
            if theme::icon_button(
                ui,
                theme::StudioIcon::Compare,
                self.compare.active,
                None,
                tokens,
            )
            .on_hover_text(s.compare)
            .clicked()
            {
                outcome.compare = true;
            }
            theme::island_divider(ui, tokens);
            if psd_active
                && theme::icon_button(
                    ui,
                    theme::StudioIcon::Layers,
                    self.state.show_layer_panel,
                    None,
                    tokens,
                )
                .on_hover_text(s.layers)
                .clicked()
            {
                outcome.layers = true;
            }
            if theme::icon_button(
                ui,
                theme::StudioIcon::Details,
                self.state.show_details_drawer,
                None,
                tokens,
            )
            .on_hover_text(s.details)
            .clicked()
            {
                outcome.details = true;
            }
            theme::island_divider(ui, tokens);
            if theme::icon_button(
                ui,
                theme::StudioIcon::Settings,
                self.state.show_settings_modal,
                None,
                tokens,
            )
            .on_hover_text(s.settings)
            .clicked()
            {
                outcome.settings = true;
            }
        });
    }

    /// Dedicated leftmost mode-switch island for entering Anime Checker Mode.
    fn render_checker_mode_island(
        &self,
        ui: &mut Ui,
        tokens: &theme::StudioTokens,
        s: &crate::i18n::UiStrings,
        outcome: &mut TopBarOutcome,
    ) {
        theme::island_group(ui, tokens, |ui| {
            if theme::icon_button(
                ui,
                theme::StudioIcon::Checker,
                self.state.checker_mode,
                None,
                tokens,
            )
            .on_hover_text(format!("{} (Ctrl+Shift+X)", s.anime_checker))
            .clicked()
            {
                outcome.checker = true;
            }
        });
    }

    fn render_copy_island(
        &self,
        ui: &mut Ui,
        tokens: &theme::StudioTokens,
        s: &crate::i18n::UiStrings,
        compact_width: bool,
        outcome: &mut TopBarOutcome,
    ) {
        let matching = if self.state.current_path.is_some() {
            self.matching_external_apps()
        } else {
            Vec::new()
        };
        let is_ja = matches!(self.state.config.language, UiLanguage::Ja);
        theme::island_group(ui, tokens, |ui| {
            if theme::icon_button(ui, theme::StudioIcon::CopyImage, false, None, tokens)
                .on_hover_text(s.copy_image)
                .clicked()
            {
                outcome.copy_image = true;
            }
            if !compact_width
                && theme::icon_button(ui, theme::StudioIcon::CopyFile, false, None, tokens)
                    .on_hover_text(s.copy_file)
                    .clicked()
            {
                outcome.copy_file = true;
            }
            theme::island_divider(ui, tokens);
            let ext_tip = match matching.len() {
                0 => {
                    if is_ja {
                        "外部アプリで開く（設定から登録）".to_owned()
                    } else {
                        "Open with external app (configure in Settings)".to_owned()
                    }
                }
                1 => {
                    if is_ja {
                        format!("{} で開く", matching[0].name)
                    } else {
                        format!("Open with {}", matching[0].name)
                    }
                }
                n => {
                    if is_ja {
                        format!("外部アプリで開く（{n}件）")
                    } else {
                        format!("Open with external app ({n})")
                    }
                }
            };
            let ext_btn =
                theme::icon_button(ui, theme::StudioIcon::ExternalApp, false, None, tokens)
                    .on_hover_text(ext_tip);
            match matching.len() {
                0 => {
                    if ext_btn.clicked() {
                        outcome.settings = true;
                    }
                }
                1 => {
                    if ext_btn.clicked() {
                        outcome.external_app = Some(matching[0].clone());
                    }
                }
                _ => {
                    egui::Popup::menu(&ext_btn).show(|ui| {
                        for preset in &matching {
                            let label = if is_ja {
                                format!("{} で開く", preset.name)
                            } else {
                                format!("Open with {}", preset.name)
                            };
                            if ui.button(label).clicked() {
                                outcome.external_app = Some(preset.clone());
                                ui.close();
                            }
                        }
                    });
                }
            }
        });
    }

    fn render_bg_island(
        &self,
        ui: &mut Ui,
        tokens: &theme::StudioTokens,
        s: &crate::i18n::UiStrings,
        outcome: &mut TopBarOutcome,
    ) {
        theme::island_group(ui, tokens, |ui| {
            for (mode, icon, tip) in [
                (
                    TransparentBgMode::Checker,
                    theme::StudioIcon::BgChecker,
                    s.bg_checker,
                ),
                (
                    TransparentBgMode::White,
                    theme::StudioIcon::BgWhite,
                    s.bg_white,
                ),
                (
                    TransparentBgMode::Black,
                    theme::StudioIcon::BgBlack,
                    s.bg_black,
                ),
                (
                    TransparentBgMode::Gray,
                    theme::StudioIcon::BgGray,
                    s.bg_gray,
                ),
            ] {
                let active = self.state.config.transparent_bg == mode;
                if theme::icon_button(ui, icon, active, None, tokens)
                    .on_hover_text(format!("{}: {tip}", s.background))
                    .clicked()
                {
                    outcome.bg_mode = Some(mode);
                }
            }
        });
    }

    fn render_view_island(
        &self,
        ui: &mut Ui,
        tokens: &theme::StudioTokens,
        s: &crate::i18n::UiStrings,
        outcome: &mut TopBarOutcome,
    ) {
        theme::island_group(ui, tokens, |ui| {
            if theme::icon_button(ui, theme::StudioIcon::ZoomOut, false, None, tokens)
                .on_hover_text(format!("{} − (Alt+Wheel)", s.zoom))
                .clicked()
            {
                outcome.zoom_out = true;
            }
            let center_label = if self.state.fit_to_window {
                s.fit.to_owned()
            } else {
                format!("{}%", (self.state.zoom * 100.0).round() as i32)
            };
            let center_tip = if self.state.fit_to_window {
                s.actual_size_context
            } else {
                s.fit_context
            };
            if ui
                .add(
                    egui::Button::new(
                        egui::RichText::new(center_label)
                            .monospace()
                            .size(11.5)
                            .color(tokens.text_primary),
                    )
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(egui::CornerRadius::same(
                        theme::StudioTokens::CONTROL_RADIUS,
                    ))
                    .min_size(egui::vec2(0.0, 24.0)),
                )
                .on_hover_text(center_tip)
                .clicked()
            {
                outcome.zoom_center = true;
            }
            if theme::icon_button(ui, theme::StudioIcon::ZoomIn, false, None, tokens)
                .on_hover_text(format!("{} + (Alt+Wheel)", s.zoom))
                .clicked()
            {
                outcome.zoom_in = true;
            }
        });
    }

    /// Transient single-row status toast & live export progress spinner:
    /// bottom-right `Area`, foreground, non-interactive. While an export is
    /// running, renders a spinning progress pill; once complete, auto-dismisses
    /// after 1.8 s via one `request_repaint_after` so idle CPU returns to zero.
    fn show_status_toast(&mut self, ctx: &Context, tokens: &theme::StudioTokens) {
        if let Some(progress) = self.export_progress.as_ref() {
            egui::Area::new(egui::Id::new("status_toast"))
                .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -14.0))
                .order(egui::Order::Foreground)
                .interactable(false)
                .movable(false)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(tokens.floating_bg)
                        .stroke(egui::Stroke::new(1.0_f32, tokens.accent))
                        .corner_radius(egui::CornerRadius::same(
                            theme::StudioTokens::CONTROL_RADIUS,
                        ))
                        .inner_margin(egui::Margin::symmetric(12, 6))
                        .show(ui, |ui| {
                            ui.set_max_width(380.0);
                            ui.horizontal(|ui| {
                                ui.add(egui::Spinner::new().size(14.0).color(tokens.accent));
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(progress)
                                            .strong()
                                            .size(12.0)
                                            .color(tokens.text_primary),
                                    )
                                    .truncate(),
                                );
                            });
                        });
                });
            return;
        }
        let now = Instant::now();
        let Some(expires) = self.state.status_expires_at else {
            return;
        };
        if now >= expires {
            self.state.status_message = None;
            self.state.status_expires_at = None;
            return;
        }
        let Some(message) = self.state.status_message.clone() else {
            return;
        };
        egui::Area::new(egui::Id::new("status_toast"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -14.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .movable(false)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(tokens.floating_bg)
                    .stroke(egui::Stroke::new(1.0_f32, tokens.border))
                    .corner_radius(egui::CornerRadius::same(
                        theme::StudioTokens::CONTROL_RADIUS,
                    ))
                    .inner_margin(egui::Margin::symmetric(12, 6))
                    .show(ui, |ui| {
                        ui.set_max_width(380.0);
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(message)
                                        .size(12.0)
                                        .color(tokens.text_primary),
                                )
                                .truncate(),
                            );
                        });
                    });
            });
        let remaining = expires.saturating_duration_since(now);
        ctx.request_repaint_after(remaining);
    }

    /// Builds the metadata rows for the unified inspector's 詳細 tab.
    /// Pure data: no UI, no file I/O — the caller renders it. Video
    /// StreamInfo carries no codec, rotation, or audio stream data, so
    /// those fields are marked unavailable rather than invented.
    fn build_details_data(&self) -> DetailsData {
        let s = crate::i18n::strings(self.state.config.language);
        let mut video_rows = Vec::new();
        let mut loading_video = false;
        if self.video.active {
            match self.video.info.as_ref() {
                Some(info) => {
                    video_rows.push(MetaRow {
                        label: s.fps,
                        value: format!("{}/{}", info.fps.num, info.fps.den),
                    });
                    video_rows.push(MetaRow {
                        label: s.total_frames,
                        value: self.video.total_frames().to_string(),
                    });
                    video_rows.push(MetaRow {
                        label: s.current_timecode,
                        value: self.video.format_current_timecode(),
                    });
                    video_rows.push(MetaRow {
                        label: s.current_frame,
                        value: format!(
                            "{} / {}",
                            self.video.current_frame,
                            self.video.max_frame_index()
                        ),
                    });
                    video_rows.push(MetaRow {
                        label: s.pixel_format,
                        value: info.pixel_format.as_str().to_owned(),
                    });
                    video_rows.push(MetaRow {
                        label: s.codec,
                        value: s.unavailable_backend.to_owned(),
                    });
                    video_rows.push(MetaRow {
                        label: s.rotation,
                        value: s.unavailable_backend.to_owned(),
                    });
                    video_rows.push(MetaRow {
                        label: s.audio,
                        value: s.unavailable_backend.to_owned(),
                    });
                    if let Some(duration_ns) = info.duration_ns {
                        video_rows.push(MetaRow {
                            label: s.duration_ns,
                            value: duration_ns.to_string(),
                        });
                    }
                }
                None => loading_video = true,
            }
        }
        let mut image_rows = Vec::new();
        if let Some(image) = self.state.current_image.as_ref() {
            let path_text = self.state.current_path.as_deref().map_or_else(
                || "—".to_owned(),
                |path| path.to_string_lossy().into_owned(),
            );
            image_rows.push(MetaRow {
                label: s.file,
                value: file_name_text(self.state.current_path.as_deref()),
            });
            image_rows.push(MetaRow {
                label: s.path,
                value: path_text,
            });
            image_rows.push(MetaRow {
                label: s.resolution,
                value: format!("{} × {}", image.buffer.width, image.buffer.height),
            });
            image_rows.push(MetaRow {
                label: s.format,
                value: image.source_format.clone(),
            });
            image_rows.push(MetaRow {
                label: s.file_size,
                value: human_bytes(image.file_size_bytes),
            });
            image_rows.push(MetaRow {
                label: s.icc_profile,
                value: if image.has_icc_profile {
                    s.icc_yes
                } else {
                    s.icc_no
                }
                .to_owned(),
            });
            image_rows.push(MetaRow {
                label: s.color_space,
                value: format!(
                    "{:?} / {:?} / {:?}",
                    image.color.matrix, image.color.range, image.color.transfer
                ),
            });
            image_rows.push(MetaRow {
                label: s.alpha,
                value: format!("{:?}", image.color.alpha),
            });
            image_rows.push(MetaRow {
                label: s.zoom,
                value: format!("{:.0}%", self.state.zoom * 100.0),
            });
            image_rows.push(MetaRow {
                label: s.interpolation,
                value: crate::i18n::scale_filter_name(
                    self.state.config.language,
                    self.state.config.scale_filter,
                )
                .to_owned(),
            });
            if let Some(index) = self.state.folder.current_index() {
                image_rows.push(MetaRow {
                    label: s.position,
                    value: format!("{}/{}", index + 1, self.state.folder.len()),
                });
            }
        }
        let no_image_text = if self.state.current_image.is_none() {
            self.state
                .status_message
                .clone()
                .unwrap_or_else(|| s.no_image_loaded.to_owned())
        } else {
            s.no_image_loaded.to_owned()
        };
        DetailsData {
            video_rows,
            loading_video,
            image_rows,
            no_image_text,
        }
    }

    /// Centered settings modal (min width 440) with grouped sections —
    /// 表示・言語, キャンバス, ファイル関連付け, 動画バックエンド — and a
    /// primary save button.
    fn show_settings_window(&mut self, ctx: &Context, tokens: &theme::StudioTokens) {
        if !self.state.show_settings_modal {
            self.settings_draft = SettingsDraft::from_config(&self.state.config);
            self.settings_prev_open = false;
            return;
        }
        let just_opened = !self.settings_prev_open;
        if just_opened {
            self.ensure_video_backend(ctx);
        }
        let s = crate::i18n::strings(self.state.config.language);
        let mut save_clicked = false;
        let mut close_clicked = false;
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut association_action: Option<AssociationAction> = None;
        let installing = self.ffmpeg_installing;
        let mut ffmpeg_download_clicked = false;
        let mut update_check_clicked = false;
        let mut language_changed = false;
        let scroll_max_h = (ctx.screen_rect().height() - 210.0).clamp(220.0, 440.0);
        let window_resp = egui::Window::new(s.settings)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .min_width(460.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.strong(
                        egui::RichText::new(s.settings)
                            .size(15.0)
                            .color(tokens.text_primary),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::pill_button(ui, "×", false, tokens)
                            .on_hover_text(s.close)
                            .clicked()
                        {
                            close_clicked = true;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.separator();
                ui.add_space(4.0);
                egui::ScrollArea::vertical()
                    .id_salt("settings_scroll_area")
                    .max_height(scroll_max_h)
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .show(ui, |ui| {
                        ui.strong(
                            egui::RichText::new(s.settings_display_language)
                                .color(tokens.text_primary),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(s.language);
                            if ui
                                .radio_value(
                                    &mut self.settings_draft.language,
                                    UiLanguage::Ja,
                                    s.lang_ja,
                                )
                                .changed()
                            {
                                language_changed = true;
                            }
                            if ui
                                .radio_value(
                                    &mut self.settings_draft.language,
                                    UiLanguage::En,
                                    s.lang_en,
                                )
                                .changed()
                            {
                                language_changed = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(s.theme);
                            ui.radio_value(
                                &mut self.settings_draft.theme,
                                ThemeMode::System,
                                s.theme_system,
                            );
                            ui.radio_value(
                                &mut self.settings_draft.theme,
                                ThemeMode::Dark,
                                s.theme_dark,
                            );
                            ui.radio_value(
                                &mut self.settings_draft.theme,
                                ThemeMode::Light,
                                s.theme_light,
                            );
                        });
                        ui.checkbox(
                            &mut self.settings_draft.show_full_filename,
                            s.show_full_filename,
                        );
                        ui.add_space(8.0);
                        ui.strong(
                            egui::RichText::new(s.settings_canvas).color(tokens.text_primary),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(s.background);
                            ui.radio_value(
                                &mut self.settings_draft.transparent_bg,
                                TransparentBgMode::Checker,
                                s.bg_checker,
                            );
                            ui.radio_value(
                                &mut self.settings_draft.transparent_bg,
                                TransparentBgMode::White,
                                s.bg_white,
                            );
                            ui.radio_value(
                                &mut self.settings_draft.transparent_bg,
                                TransparentBgMode::Black,
                                s.bg_black,
                            );
                            ui.radio_value(
                                &mut self.settings_draft.transparent_bg,
                                TransparentBgMode::Gray,
                                s.bg_gray,
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label(s.interpolation);
                            ui.radio_value(
                                &mut self.settings_draft.scale_filter,
                                ScaleFilterMode::AutoNearestAbove200,
                                s.interp_auto,
                            );
                            ui.radio_value(
                                &mut self.settings_draft.scale_filter,
                                ScaleFilterMode::Smooth,
                                s.interp_smooth,
                            );
                            ui.radio_value(
                                &mut self.settings_draft.scale_filter,
                                ScaleFilterMode::Nearest,
                                s.interp_nearest,
                            );
                        });
                        ui.horizontal(|ui| {
                            ui.label(s.wheel_action);
                            ui.radio_value(
                                &mut self.settings_draft.wheel_action,
                                WheelAction::Navigate,
                                s.wheel_navigate,
                            );
                            ui.radio_value(
                                &mut self.settings_draft.wheel_action,
                                WheelAction::Zoom,
                                s.wheel_zoom,
                            );
                        });
                        let is_ja_top = matches!(self.state.config.language, UiLanguage::Ja);
                        ui.horizontal(|ui| {
                            ui.label(if is_ja_top {
                                "ペンのデフォルト太さ"
                            } else {
                                "Default pen width"
                            });
                            ui.add(
                                egui::DragValue::new(&mut self.settings_draft.default_stroke_width)
                                    .range(0.4..=24.0)
                                    .speed(0.1)
                                    .max_decimals(1)
                                    .suffix("px"),
                            );
                            if (self.settings_draft.default_stroke_width - 3.0).abs() > 0.01
                                && ui
                                    .button(if is_ja_top {
                                        "初期値 (3.0)"
                                    } else {
                                        "Default (3.0)"
                                    })
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                            {
                                self.settings_draft.default_stroke_width = 3.0;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(if is_ja_top {
                                "動画シーク秒数 (← / →)"
                            } else {
                                "Video seek step (← / →)"
                            });
                            ui.add(
                                egui::DragValue::new(&mut self.settings_draft.video_seek_seconds)
                                    .range(1..=120)
                                    .speed(0.2)
                                    .suffix(if is_ja_top { "秒" } else { "s" }),
                            );
                            if self.settings_draft.video_seek_seconds != 5
                                && ui
                                    .button(if is_ja_top {
                                        "初期値 (5秒)"
                                    } else {
                                        "Default (5s)"
                                    })
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .clicked()
                            {
                                self.settings_draft.video_seek_seconds = 5;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(if is_ja_top {
                                "ショートカット"
                            } else {
                                "Shortcuts"
                            });
                            let custom_count = self.settings_draft.shortcuts.len();
                            let btn_label = if custom_count > 0 {
                                if is_ja_top {
                                    format!("ショートカット設定... ({custom_count}件変更中)")
                                } else {
                                    format!("Customize Shortcuts... ({custom_count} custom)")
                                }
                            } else if is_ja_top {
                                "ショートカット設定...".to_owned()
                            } else {
                                "Customize Shortcuts...".to_owned()
                            };
                            if ui
                                .button(btn_label)
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .clicked()
                            {
                                self.shortcuts_modal_open = true;
                                self.capturing_shortcut_for = None;
                                self.shortcut_feedback = None;
                            }
                        });
                        ui.add_space(8.0);
                        ui.strong(
                            egui::RichText::new(s.settings_file_association)
                                .color(tokens.text_primary),
                        );
                        ui.add_space(4.0);
                        #[cfg(windows)]
                        ui.horizontal(|ui| {
                            if ui.button(s.register_default).clicked() {
                                association_action = Some(AssociationAction::Register);
                            }
                            if ui.button(s.unregister).clicked() {
                                association_action = Some(AssociationAction::Unregister);
                            }
                            if ui.button(s.open_system_settings).clicked() {
                                association_action = Some(AssociationAction::OpenSettings);
                            }
                        });
                        #[cfg(not(windows))]
                        ui.label(
                            egui::RichText::new(match self.state.config.language {
                                UiLanguage::Ja => "Finder で対象ファイルを選択 →「情報を見る」→「このアプリケーションで開く」→「すべてを変更」で規定アプリに設定できます。",
                                UiLanguage::En => "In Finder, select a file → Get Info → Open with → Change All to set as default app.",
                            })
                            .size(11.0)
                            .color(tokens.text_muted),
                        );
                        ui.add_space(8.0);
                        ui.strong(
                            egui::RichText::new(s.settings_video_backend)
                                .color(tokens.text_primary),
                        );
                        ui.add_space(4.0);
                        if self.video_ffi_active {
                            let ffi_label = if matches!(self.state.config.language, UiLanguage::Ja) {
                                format!("{} (直接 FFI / LGPL)", s.status_ready)
                            } else {
                                format!("{} (Direct FFI / LGPL)", s.status_ready)
                            };
                            ui.label(ffi_label);
                        } else {
                            let show_download = if self.video_worker_tx.is_some() {
                                #[cfg(windows)]
                                {
                                    let cli_label =
                                        if matches!(self.state.config.language, UiLanguage::Ja) {
                                            format!(
                                                "{} (外部 ffmpeg.exe フォールバック中 — LGPL DLL を導入すると子プロセス無しで高速化)",
                                                s.status_ready
                                            )
                                        } else {
                                            format!(
                                                "{} (CLI ffmpeg fallback — download LGPL DLLs for direct FFI)",
                                                s.status_ready
                                            )
                                        };
                                    ui.label(cli_label);
                                    true
                                }
                                #[cfg(not(windows))]
                                {
                                    let cli_label =
                                        if matches!(self.state.config.language, UiLanguage::Ja) {
                                            format!("{} (外部 ffmpeg)", s.status_ready)
                                        } else {
                                            format!("{} (CLI ffmpeg)", s.status_ready)
                                        };
                                    ui.label(cli_label);
                                    false
                                }
                            } else {
                                ui.label(s.status_not_installed);
                                true
                            };
                            if show_download {
                                let download = ui.add_enabled(
                                    !installing,
                                    egui::Button::new(if installing {
                                        s.downloading
                                    } else {
                                        s.download_ffmpeg
                                    }),
                                );
                                if download.clicked() {
                                    ffmpeg_download_clicked = true;
                                }
                            }
                        }
                        ui.add_space(6.0);
                        ui.checkbox(
                            &mut self.settings_draft.advanced_video_player,
                            s.advanced_video_player,
                        );
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(s.advanced_video_player_hint)
                                    .size(11.0)
                                    .color(tokens.text_muted),
                            )
                            .wrap(),
                        );
                        if self.settings_draft.advanced_video_player {
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                ui.label(s.video_upscaler);
                                let cur_label = match self.settings_draft.video_upscaler {
                                    VideoUpscalerMode::Off => s.video_upscaler_off,
                                    VideoUpscalerMode::Cas => s.video_upscaler_cas,
                                    VideoUpscalerMode::Fsr => s.video_upscaler_fsr,
                                    VideoUpscalerMode::Anime4k => s.video_upscaler_anime4k,
                                    VideoUpscalerMode::RtxVsr => s.video_upscaler_rtx_vsr,
                                };
                                egui::ComboBox::from_id_salt("settings_video_upscaler")
                                    .selected_text(cur_label)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut self.settings_draft.video_upscaler,
                                            VideoUpscalerMode::Off,
                                            s.video_upscaler_off,
                                        );
                                        ui.selectable_value(
                                            &mut self.settings_draft.video_upscaler,
                                            VideoUpscalerMode::Cas,
                                            s.video_upscaler_cas,
                                        );
                                        ui.selectable_value(
                                            &mut self.settings_draft.video_upscaler,
                                            VideoUpscalerMode::Fsr,
                                            s.video_upscaler_fsr,
                                        );
                                        ui.selectable_value(
                                            &mut self.settings_draft.video_upscaler,
                                            VideoUpscalerMode::Anime4k,
                                            s.video_upscaler_anime4k,
                                        );
                                        #[cfg(windows)]
                                        ui.selectable_value(
                                            &mut self.settings_draft.video_upscaler,
                                            VideoUpscalerMode::RtxVsr,
                                            s.video_upscaler_rtx_vsr,
                                        );
                                    });
                            });
                        }
                        ui.add_space(8.0);
                        ui.strong(
                            egui::RichText::new(s.settings_updates).color(tokens.text_primary),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "v{}",
                                    crate::updater::CURRENT_VERSION
                                ))
                                .color(tokens.text_muted),
                            );
                            let check_btn = ui.add_enabled(
                                !self.update_checking,
                                egui::Button::new(if self.update_checking {
                                    s.checking_updates
                                } else {
                                    s.check_updates_now
                                }),
                            );
                            if check_btn.clicked() {
                                update_check_clicked = true;
                            }
                        });
                        ui.checkbox(
                            &mut self.settings_draft.auto_check_updates,
                            s.auto_check_updates,
                        );
                        if let Some(ref status) = self.update_status_text {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(status).small().color(tokens.text_muted),
                                )
                                .wrap(),
                            );
                        }
                        ui.add_space(8.0);
                        let is_ja = matches!(self.state.config.language, UiLanguage::Ja);
                        ui.strong(
                            egui::RichText::new(if is_ja {
                                "スクリーンショット保存先 (Alt+I)"
                            } else {
                                "Screenshot Save Folder (Alt+I)"
                            })
                            .color(tokens.text_primary),
                        );
                        ui.add_space(4.0);
                        let mut browse_screenshot_dir = false;
                        let default_pic_hint = default_pictures_dir().display().to_string();
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings_draft.screenshot_dir)
                                    .hint_text(default_pic_hint)
                                    .desired_width(250.0),
                            );
                            if ui
                                .button(if is_ja { "参照..." } else { "Browse..." })
                                .clicked()
                            {
                                browse_screenshot_dir = true;
                            }
                            if !self.settings_draft.screenshot_dir.trim().is_empty()
                                && ui
                                    .button(if is_ja { "初期値" } else { "Default" })
                                    .clicked()
                            {
                                self.settings_draft.screenshot_dir.clear();
                            }
                        });
                        if browse_screenshot_dir {
                            self.open_screenshot_dir_dialog(ctx);
                        }
                        ui.add_space(8.0);
                        ui.strong(
                            egui::RichText::new(if is_ja {
                                "外部アプリ連携（拡張子別起動）"
                            } else {
                                "External Apps (By Extension)"
                            })
                            .color(tokens.text_primary),
                        );
                        ui.add_space(4.0);
                        let mut remove_idx: Option<usize> = None;
                        for (idx, preset) in
                            self.settings_draft.external_apps.iter_mut().enumerate()
                        {
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut preset.enabled, "");
                                ui.strong(&preset.name);
                                let exts = if preset.file_extensions.is_empty() {
                                    "*".to_owned()
                                } else {
                                    preset.file_extensions.join(", ")
                                };
                                ui.label(
                                    egui::RichText::new(format!("[{exts}]"))
                                        .small()
                                        .color(tokens.accent),
                                );
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(&preset.executable)
                                            .small()
                                            .color(tokens.text_muted),
                                    )
                                    .truncate(),
                                );
                                if theme::pill_button(ui, "×", false, tokens).clicked() {
                                    remove_idx = Some(idx);
                                }
                            });
                        }
                        if let Some(idx) = remove_idx {
                            self.settings_draft.external_apps.remove(idx);
                        }
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings_draft.new_app_name)
                                    .hint_text(if is_ja {
                                        "アプリ名 (例: Photoshop)"
                                    } else {
                                        "Name (e.g. Photoshop)"
                                    })
                                    .desired_width(135.0),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings_draft.new_app_exts)
                                    .hint_text(if is_ja {
                                        "拡張子 (例: psd, psb)"
                                    } else {
                                        "Exts (e.g. psd, psb)"
                                    })
                                    .desired_width(135.0),
                            );
                        });
                        let mut browse_exe_clicked = false;
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings_draft.new_app_exe)
                                    .hint_text(if is_ja {
                                        "実行ファイル (.exe) のパス"
                                    } else {
                                        "Executable (.exe) path"
                                    })
                                    .desired_width(210.0),
                            );
                            if ui
                                .button(if is_ja { "参照..." } else { "Browse..." })
                                .clicked()
                            {
                                browse_exe_clicked = true;
                            }
                            let can_add = !self.settings_draft.new_app_name.trim().is_empty()
                                && !self.settings_draft.new_app_exe.trim().is_empty();
                            if ui
                                .add_enabled(
                                    can_add,
                                    egui::Button::new(if is_ja { "追加" } else { "Add" }),
                                )
                                .clicked()
                            {
                                let name = self.settings_draft.new_app_name.trim().to_owned();
                                let exe = self.settings_draft.new_app_exe.trim().to_owned();
                                let exts: Vec<String> = self
                                    .settings_draft
                                    .new_app_exts
                                    .split([',', ';', ' '])
                                    .map(|e| e.trim().trim_start_matches('.').to_lowercase())
                                    .filter(|e| !e.is_empty())
                                    .collect();
                                let id =
                                    format!("ext-{}", self.settings_draft.external_apps.len() + 1);
                                self.settings_draft.external_apps.push(ExternalAppPreset {
                                    id,
                                    name,
                                    executable: exe,
                                    arguments: vec!["{path}".to_owned()],
                                    enabled: true,
                                    file_extensions: exts,
                                    ..ExternalAppPreset::default()
                                });
                                self.settings_draft.new_app_name.clear();
                                self.settings_draft.new_app_exts.clear();
                                self.settings_draft.new_app_exe.clear();
                            }
                        });
                        if browse_exe_clicked {
                            self.open_external_app_exe_dialog(ctx);
                        }
                        ui.add_space(4.0);
                    });
                ui.add_space(6.0);
                ui.separator();
                ui.add_space(4.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::primary_button(ui, s.save, tokens).clicked() {
                        save_clicked = true;
                    }
                    if ui
                        .button(s.close)
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        close_clicked = true;
                    }
                });
            });
        // Click outside the settings window to close it cleanly.
        if !just_opened
            && !self.shortcuts_modal_open
            && !self.update_modal_open
            && !self.sequence_export_modal_open
        {
            if let Some(resp) = window_resp {
                let clicked_outside = ctx.input(|i| {
                    i.pointer.primary_pressed()
                        && i.pointer
                            .interact_pos()
                            .is_some_and(|pos| !resp.response.rect.contains(pos))
                });
                if clicked_outside {
                    close_clicked = true;
                }
            }
        }
        if language_changed {
            // Apply the language immediately so the open window switches
            // language live; Save persists it through the config save path.
            self.state.config.language = self.settings_draft.language;
            ctx.request_repaint();
        }
        if ffmpeg_download_clicked {
            self.start_ffmpeg_install(ctx);
        }
        if update_check_clicked {
            self.start_update_check(ctx, true);
        }
        if let Some(action) = association_action {
            self.run_association_action(ctx, action);
        }
        if save_clicked {
            self.save_settings(ctx);
            close_clicked = true;
        }
        if close_clicked {
            self.state.show_settings_modal = false;
            self.shortcuts_modal_open = false;
        }
        self.settings_prev_open = self.state.show_settings_modal;
    }

    fn show_shortcuts_window(&mut self, ctx: &Context, tokens: &theme::StudioTokens) {
        if !self.shortcuts_modal_open {
            self.shortcuts_prev_open = false;
            self.capturing_shortcut_for = None;
            return;
        }
        let just_opened = !self.shortcuts_prev_open;
        let is_ja = self.state.config.language == UiLanguage::Ja;
        let s = crate::i18n::strings(self.state.config.language);

        // Capture the next key press when a command row is armed.
        if let Some(target_id) = self.capturing_shortcut_for.clone() {
            let events = ctx.input(|i| i.events.clone());
            for event in events {
                if let egui::Event::Key {
                    key,
                    modifiers,
                    pressed: true,
                    ..
                } = event
                {
                    if key == egui::Key::Escape {
                        self.capturing_shortcut_for = None;
                        self.shortcut_feedback = None;
                        break;
                    }
                    let binding = key_binding(key, modifiers);
                    let mut probe = self.state.commands.clone();
                    match probe.set_user_binding(&CommandId::new(target_id.as_str()), &binding) {
                        Ok(()) => {
                            let default_binding = viewer_core::command::default_mpc_be_commands()
                                .into_iter()
                                .find(|m| m.id.as_str() == target_id)
                                .map(|m| m.binding);
                            if default_binding
                                .as_deref()
                                .is_some_and(|def| def.eq_ignore_ascii_case(&binding))
                            {
                                self.settings_draft.shortcuts.remove(&target_id);
                                self.state.config.shortcuts.remove(&target_id);
                            } else {
                                self.settings_draft
                                    .shortcuts
                                    .insert(target_id.clone(), binding.clone());
                                self.state
                                    .config
                                    .shortcuts
                                    .insert(target_id.clone(), binding.clone());
                            }
                            self.state.rebuild_commands_from_config();
                            self.persist_shortcuts_only(ctx);
                            let label = self
                                .state
                                .commands
                                .find(&CommandId::new(target_id.as_str()))
                                .map(|m| localized_command_label(m.id.as_str(), &m.label, is_ja))
                                .unwrap_or(target_id.as_str());
                            self.shortcut_feedback = Some(if is_ja {
                                format!("「{label}」を {binding} に設定しました")
                            } else {
                                format!("Bound \"{label}\" to {binding}")
                            });
                            self.capturing_shortcut_for = None;
                        }
                        Err(_) => {
                            let conflict = self
                                .state
                                .commands
                                .find_by_binding(&binding)
                                .map(|m| localized_command_label(m.id.as_str(), &m.label, is_ja))
                                .unwrap_or("other");
                            self.shortcut_feedback = Some(if is_ja {
                                format!("{binding} は「{conflict}」で使用中です")
                            } else {
                                format!("{binding} is already used by \"{conflict}\"")
                            });
                            self.capturing_shortcut_for = None;
                        }
                    }
                    break;
                }
            }
        }

        let defaults: HashMap<String, String> = viewer_core::command::default_mpc_be_commands()
            .into_iter()
            .map(|m| (m.id.0, m.binding))
            .collect();
        let commands = self.state.commands.commands().to_vec();

        let mut close_clicked = false;
        let mut reset_all_clicked = false;
        let mut reset_single: Option<String> = None;
        let mut start_capture: Option<Option<String>> = None;
        let mut export_clicked = false;
        let mut import_clicked = false;

        let groups: &[(&[&str], &str, &str)] = &[
            (
                &["annotation"],
                "注釈・描画 (Photoshop互換)",
                "Annotation & Drawing (Photoshop)",
            ),
            (&["view"], "表示・パネル", "View & Panels"),
            (
                &["playback"],
                "再生・ファイル移動 (MPC-BE互換)",
                "Playback & Navigation (MPC-BE)",
            ),
            (
                &["export", "external", "clipboard"],
                "書き出し・外部連携・クリップボード",
                "Export, External App & Clipboard",
            ),
            (&["volume"], "音量 (MPC-BE互換)", "Volume (MPC-BE)"),
        ];

        let window_resp = egui::Window::new("shortcuts_modal")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .fixed_size(egui::vec2(560.0, 520.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(if is_ja {
                            "ショートカット設定"
                        } else {
                            "Keyboard Shortcuts"
                        })
                        .strong()
                        .size(14.0)
                        .color(tokens.text_primary),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::pill_button(ui, "×", false, tokens).clicked() {
                            close_clicked = true;
                        }
                    });
                });
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(if is_ja {
                        "キーをクリックして新しいショートカットを入力（Escでキャンセル）。標準は Photoshop / MPC-BE 互換です。"
                    } else {
                        "Click a key to rebind (Esc to cancel). Defaults follow Photoshop & MPC-BE conventions."
                    })
                    .small()
                    .color(tokens.text_muted),
                );
                if let Some(msg) = &self.shortcut_feedback {
                    ui.add_space(2.0);
                    ui.label(egui::RichText::new(msg).small().color(tokens.accent));
                }
                ui.add_space(4.0);
                ui.separator();

                egui::ScrollArea::vertical()
                    .id_salt("shortcuts_scroll")
                    .max_height(380.0)
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                    .show(ui, |ui| {
                        for (cats, title_ja, title_en) in groups {
                            ui.add_space(6.0);
                            ui.label(
                                egui::RichText::new(if is_ja { *title_ja } else { *title_en })
                                    .strong()
                                    .size(12.0)
                                    .color(tokens.text_muted),
                            );
                            ui.add_space(2.0);
                            for meta in commands
                                .iter()
                                .filter(|m| cats.contains(&m.category.as_str()))
                            {
                                let cmd_id = meta.id.as_str();
                                let is_capturing = self
                                    .capturing_shortcut_for
                                    .as_deref()
                                    == Some(cmd_id);
                                let is_customized = defaults
                                    .get(cmd_id)
                                    .is_some_and(|def| !def.eq_ignore_ascii_case(&meta.binding));
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(localized_command_label(
                                            cmd_id,
                                            &meta.label,
                                            is_ja,
                                        ))
                                        .color(tokens.text_primary),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            // Keep comfortable clearance from the vertical scrollbar.
                                            ui.add_space(18.0);
                                            if is_customized {
                                                if theme::pill_button(ui, "↺", false, tokens)
                                                    .on_hover_text(if is_ja {
                                                        "デフォルトに戻す"
                                                    } else {
                                                        "Reset to default"
                                                    })
                                                    .clicked()
                                                {
                                                    reset_single = Some(cmd_id.to_owned());
                                                }
                                            } else {
                                                // Reserve a fixed slot so all key buttons align cleanly.
                                                ui.allocate_space(egui::vec2(24.0, 20.0));
                                            }
                                            let btn_label = if is_capturing {
                                                if is_ja {
                                                    "キーを入力... (Esc)".to_owned()
                                                } else {
                                                    "Press key... (Esc)".to_owned()
                                                }
                                            } else {
                                                meta.binding.clone()
                                            };
                                            if theme::pill_button(
                                                ui,
                                                &btn_label,
                                                is_capturing,
                                                tokens,
                                            )
                                            .clicked()
                                            {
                                                if is_capturing {
                                                    start_capture = Some(None);
                                                } else {
                                                    start_capture = Some(Some(cmd_id.to_owned()));
                                                }
                                            }
                                        },
                                    );
                                });
                            }
                        }
                        ui.add_space(6.0);
                    });

                ui.separator();
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .button(if is_ja {
                            "デフォルトに戻す"
                        } else {
                            "Reset Defaults"
                        })
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        reset_all_clicked = true;
                    }
                    if ui
                        .button(if is_ja {
                            "書き出し..."
                        } else {
                            "Export..."
                        })
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        export_clicked = true;
                    }
                    if ui
                        .button(if is_ja {
                            "読み込み..."
                        } else {
                            "Import..."
                        })
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        import_clicked = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::primary_button(ui, s.close, tokens).clicked() {
                            close_clicked = true;
                        }
                    });
                });
            });

        if !just_opened && self.capturing_shortcut_for.is_none() {
            if let Some(resp) = window_resp {
                let clicked_outside = ctx.input(|i| {
                    i.pointer.primary_pressed()
                        && i.pointer
                            .interact_pos()
                            .is_some_and(|pos| !resp.response.rect.contains(pos))
                });
                if clicked_outside {
                    close_clicked = true;
                }
            }
        }

        if let Some(next_capture) = start_capture {
            self.capturing_shortcut_for = next_capture;
            self.shortcut_feedback = None;
        }
        if let Some(cmd_id) = reset_single {
            self.settings_draft.shortcuts.remove(&cmd_id);
            self.state.config.shortcuts.remove(&cmd_id);
            self.state.rebuild_commands_from_config();
            self.persist_shortcuts_only(ctx);
            self.shortcut_feedback = Some(if is_ja {
                "デフォルトに戻しました".to_owned()
            } else {
                "Reset to default".to_owned()
            });
        }
        if reset_all_clicked {
            self.settings_draft.shortcuts.clear();
            self.state.config.shortcuts.clear();
            self.state.rebuild_commands_from_config();
            self.persist_shortcuts_only(ctx);
            self.capturing_shortcut_for = None;
            self.shortcut_feedback = Some(if is_ja {
                "すべてのショートカットをデフォルトに戻しました".to_owned()
            } else {
                "Reset all shortcuts to defaults".to_owned()
            });
        }
        if export_clicked {
            self.export_shortcut_preset(ctx);
        }
        if import_clicked {
            self.import_shortcut_preset(ctx);
        }
        if close_clicked {
            self.shortcuts_modal_open = false;
            self.capturing_shortcut_for = None;
        }
        self.shortcuts_prev_open = self.shortcuts_modal_open;
    }

    /// Subtle once-per-day floating notification banner shown on startup when
    /// a newer release is available, without interrupting with a center modal.
    fn show_update_banner(
        &mut self,
        ctx: &Context,
        tokens: &theme::StudioTokens,
        right_reserve: f32,
        bottom_reserve: f32,
    ) {
        if !self.update_banner_open || self.update_modal_open {
            return;
        }
        let Some(release) = self.available_update.clone() else {
            self.update_banner_open = false;
            return;
        };
        let s = crate::i18n::strings(self.state.config.language);
        let mut open_details = false;
        let mut dismiss = false;
        let bottom_offset = if bottom_reserve > 0.0 {
            -(bottom_reserve + 14.0)
        } else {
            -16.0
        };
        let resp = egui::Area::new(egui::Id::new("update_notify_banner"))
            .anchor(
                egui::Align2::RIGHT_BOTTOM,
                egui::vec2(-16.0 - right_reserve, bottom_offset),
            )
            .order(egui::Order::Foreground)
            .interactable(true)
            .movable(false)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(tokens.floating_bg)
                    .stroke(egui::Stroke::new(1.0_f32, tokens.accent))
                    .corner_radius(egui::CornerRadius::same(theme::StudioTokens::ISLAND_RADIUS))
                    .inner_margin(egui::Margin::symmetric(12, 8))
                    .shadow(theme::island_shadow(tokens))
                    .show(ui, |ui| {
                        ui.horizontal_centered(|ui| {
                            let (dot_rect, _) =
                                ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter()
                                .circle_filled(dot_rect.center(), 4.0, tokens.accent);
                            ui.label(
                                egui::RichText::new(format!(
                                    "{} ({})",
                                    s.update_banner_available, release.tag_name
                                ))
                                .size(12.0)
                                .strong()
                                .color(tokens.text_primary),
                            );
                            ui.add_space(4.0);
                            if theme::primary_button(ui, s.update_banner_details, tokens).clicked()
                            {
                                open_details = true;
                            }
                            if theme::pill_button(ui, "×", false, tokens).clicked() {
                                dismiss = true;
                            }
                        });
                    });
            });
        if ctx
            .pointer_hover_pos()
            .is_some_and(|pos| resp.response.rect.contains(pos))
        {
            self.pointer_over_chrome = true;
        }
        if open_details {
            self.update_banner_open = false;
            self.update_modal_open = true;
        }
        if dismiss {
            self.update_banner_open = false;
        }
    }

    /// Centered modal shown when a newer GitHub Release is available.
    fn show_update_modal(&mut self, ctx: &Context, tokens: &theme::StudioTokens) {
        if !self.update_modal_open {
            return;
        }
        let Some(release) = self.available_update.clone() else {
            self.update_modal_open = false;
            return;
        };
        let s = crate::i18n::strings(self.state.config.language);
        let applying = self.update_applying;
        let mut update_clicked = false;
        let mut later_clicked = false;
        let mut skip_clicked = false;
        egui::Window::new(s.update_modal_title)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .min_width(440.0)
            .max_width(520.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(format!("v{}", crate::updater::CURRENT_VERSION))
                            .color(tokens.text_muted),
                    );
                    ui.label(egui::RichText::new("→").color(tokens.text_muted));
                    ui.strong(egui::RichText::new(&release.tag_name).color(tokens.accent));
                });
                if !release.title.is_empty() && release.title != release.tag_name {
                    ui.add_space(2.0);
                    ui.label(egui::RichText::new(&release.title).color(tokens.text_primary));
                }
                ui.add_space(8.0);
                egui::Frame::new()
                    .fill(tokens.surface_bg)
                    .stroke(egui::Stroke::new(1.0_f32, tokens.border))
                    .corner_radius(egui::CornerRadius::same(
                        theme::StudioTokens::CONTROL_RADIUS,
                    ))
                    .inner_margin(egui::Margin::same(10))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(240.0)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                let notes = if release.body.trim().is_empty() {
                                    s.update_no_notes
                                } else {
                                    release.body.trim()
                                };
                                render_release_notes(ui, notes, tokens);
                            });
                    });
                if let Some(ref err) = self.update_error_text {
                    ui.add_space(6.0);
                    ui.add(egui::Label::new(egui::RichText::new(err).color(tokens.retake)).wrap());
                }
                ui.add_space(10.0);
                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!applying, egui::Button::new(s.update_skip_version))
                        .clicked()
                    {
                        skip_clicked = true;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let update_label = if applying {
                            s.update_applying
                        } else {
                            s.update_now
                        };
                        ui.add_enabled_ui(!applying, |ui| {
                            if theme::primary_button(ui, update_label, tokens).clicked() {
                                update_clicked = true;
                            }
                        });
                        if ui
                            .add_enabled(!applying, egui::Button::new(s.update_later))
                            .clicked()
                        {
                            later_clicked = true;
                        }
                    });
                });
            });
        if update_clicked {
            self.start_update_apply(ctx);
        }
        if later_clicked {
            self.update_modal_open = false;
        }
        if skip_clicked {
            self.skip_available_update(ctx);
        }
    }

    /// Modeless, centered prompt shown when a video was requested but no
    /// FFmpeg backend is available. Offers the managed LGPL download; the
    /// UI thread never performs any download or extraction work itself.
    fn show_ffmpeg_prompt_window(&mut self, ctx: &Context) {
        if !(self.ffmpeg_prompt_open && self.video_worker_tx.is_none()) {
            return;
        }
        let s = crate::i18n::strings(self.state.config.language);
        let installing = self.ffmpeg_installing;
        let managed_dir = managed_ffmpeg_dir(&self.config_path);
        let managed_dir_text = managed_dir.to_string_lossy().into_owned();
        let mut download_clicked = false;
        let mut close_clicked = false;
        egui::Window::new(s.ffmpeg_title)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .collapsible(false)
            .resizable(false)
            .show(ctx, |ui| {
                ui.add(egui::Label::new(s.ffmpeg_body).wrap());
                ui.add(egui::Label::new(egui::RichText::new(managed_dir_text).weak()).wrap());
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let download = ui.add_enabled(
                        !installing,
                        egui::Button::new(if installing {
                            s.downloading
                        } else {
                            s.download_ffmpeg
                        }),
                    );
                    if download.clicked() {
                        download_clicked = true;
                    }
                    if ui.button(s.close).clicked() {
                        close_clicked = true;
                    }
                });
            });
        if download_clicked {
            self.start_ffmpeg_install(ctx);
        }
        if close_clicked {
            self.ffmpeg_prompt_open = false;
        }
    }

    /// Keeps the GPU texture in sync with the current image and the
    /// effective interpolation filter. Re-uploads only when the image or the
    /// resolved filter actually changes.
    fn paint_canvas(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        bg_viewport: Rect,
        media_viewport: Rect,
    ) {
        const MAX_MIP_LEVELS: usize = 4;
        // Retain only small CPU mip buffers (<= 4 MiB, e.g. <= 1024x1024);
        // larger mip levels are generated ephemerally on level change and
        // dropped right after GPU upload so high-res still images never bloat RAM.
        const MAX_CACHED_MIP_BYTES: usize = 4 * 1024 * 1024;
        let ppp = ctx.pixels_per_point();
        if self.compare.active {
            if let Some(hdr) = self.hdr_presenter.as_mut() {
                hdr.hide();
            }
            self.paint_compare_canvas(ui, ctx, bg_viewport, media_viewport, ppp);
            return;
        }

        let mut presented_native_hdr = false;
        let has_visible_annotations =
            self.annotate.show_annotations && !self.annotate.doc.items.is_empty();
        let hdr_hard_occluded = self.state.show_settings_modal
            || self.state.show_annotation_bar
            || has_visible_annotations
            || self.ffmpeg_prompt_open
            || self.file_dialog_open;
        let hdr_soft_occluded = self.fullscreen_chrome_visible || egui::Popup::is_any_open(ctx);
        let hdr_occluded = hdr_hard_occluded || hdr_soft_occluded;

        // Refresh live subtitle state once per frame so DirectComposition can
        // composite both text & PGS subtitles directly over native HDR10.
        let mut active_sub_lines: Vec<String> = Vec::new();
        let mut active_pgs_key: Option<u64> = None;
        if self.state.config.advanced_video_player && self.video.active {
            let pts_ns = self.current_video_pts_ns();
            if self
                .live_subtitles
                .as_ref()
                .is_some_and(|sub| sub.needs_reseek_for(pts_ns))
            {
                self.start_live_subtitle_from_current_frame();
            }
            if let Some(live_sub) = self.live_subtitles.as_ref() {
                active_sub_lines = live_sub.active_text_cues_at(pts_ns);
                if active_sub_lines.is_empty() {
                    if let Some(cue_key) = live_sub.active_bitmap_cue_key_at(pts_ns) {
                        active_pgs_key = Some(cue_key);
                        let needs_upload = self
                            .pgs_cue_cache
                            .as_ref()
                            .is_none_or(|cached| cached.cue_start_ns != cue_key);
                        if needs_upload {
                            let decoded = live_sub.decode_active_bitmap_cue_at(pts_ns);
                            let mut canvas_width = 0u16;
                            let mut canvas_height = 0u16;
                            let mut textures = Vec::with_capacity(decoded.len());
                            let mut raw_bitmaps = Vec::with_capacity(decoded.len());
                            for (i, item) in decoded.into_iter().enumerate() {
                                canvas_width = item.canvas_width;
                                canvas_height = item.canvas_height;
                                let img = egui::ColorImage::from_rgba_unmultiplied(
                                    [usize::from(item.width), usize::from(item.height)],
                                    &item.rgba,
                                );
                                let tex = ctx.load_texture(
                                    format!("pgs-sub-{cue_key}-{i}"),
                                    img,
                                    egui::TextureOptions::LINEAR,
                                );
                                textures.push((tex, item.x, item.y, item.width, item.height));
                                raw_bitmaps.push((
                                    item.x,
                                    item.y,
                                    item.width,
                                    item.height,
                                    item.rgba,
                                ));
                            }
                            self.pgs_cue_cache = Some(PgsCueCache {
                                cue_start_ns: cue_key,
                                canvas_width,
                                canvas_height,
                                textures,
                                raw_bitmaps,
                            });
                        }
                    } else if self.pgs_cue_cache.is_some() {
                        self.pgs_cue_cache = None;
                    }
                }
            }
        }

        // Fast-path: Native Windows HDR10 (PQ BT.2020) passthrough when Windows HDR
        // is active, otherwise WGPU NV12/P010 GPU shader rendering.
        let painted_nv12 = if let Some(frame) = self.current_stream_frame.as_ref() {
            if frame.is_yuv_planar()
                && self.wgpu_render_state.is_some()
                && frame.width > 0
                && frame.height > 0
            {
                if bg_viewport.width() > 0.0 && bg_viewport.height() > 0.0 {
                    ui.painter().rect_filled(
                        bg_viewport,
                        0.0,
                        egui::Color32::from_rgb(0x09, 0x0A, 0x0D),
                    );
                }
                let effective_scale = canvas::effective_display_scale(
                    media_viewport,
                    (frame.width, frame.height),
                    self.state.zoom,
                    self.state.fit_to_window,
                    ppp,
                );
                let color = self
                    .stream
                    .as_ref()
                    .map(|s| *s.color_info())
                    .unwrap_or_else(|| {
                        VideoColorInfo::resolve_for_dimensions(frame.width, frame.height)
                    });
                let active_upscaler =
                    if self.state.config.advanced_video_player && !self.upscaler_bypass {
                        self.state.config.video_upscaler
                    } else {
                        VideoUpscalerMode::Off
                    };
                let want_rtx_hdr = self.state.config.advanced_video_player
                    && self.rtx_hdr_enabled
                    && matches!(color.transfer, TransferFunc::Srgb | TransferFunc::Linear)
                    && color.matrix != ColorMatrix::Bt2020;
                #[cfg(feature = "experimental-dynamic-hdr")]
                let want_exp_dynamic_hdr = self.state.config.advanced_video_player
                    && self.exp_dynamic_hdr.enabled
                    && !want_rtx_hdr;
                #[cfg(not(feature = "experimental-dynamic-hdr"))]
                let want_exp_dynamic_hdr = false;
                // Video upscalers (CAS / FSR / Anime4K / RTX VSR) and RTX Video HDR
                // must not be bypassed by `AutoNearestAbove200` on HiDPI displays;
                // only explicit `Nearest` mode forces pixel-art blending.
                let pixel_blend = match self.state.config.scale_filter {
                    ScaleFilterMode::Smooth => 0.0,
                    ScaleFilterMode::Nearest => 1.0,
                    ScaleFilterMode::AutoNearestAbove200 => {
                        if active_upscaler != VideoUpscalerMode::Off
                            || want_rtx_hdr
                            || want_exp_dynamic_hdr
                        {
                            0.0
                        } else {
                            canvas::auto_pixel_blend(effective_scale)
                        }
                    }
                };
                let raw_rect = canvas::image_rect(
                    media_viewport,
                    frame.width,
                    frame.height,
                    self.state.zoom,
                    self.state.pan,
                    self.state.fit_to_window,
                );
                let rect = canvas::snap_rect_to_physical_pixels(
                    raw_rect,
                    ppp,
                    (frame.width, frame.height),
                );
                let hdr_upscaler = match active_upscaler {
                    VideoUpscalerMode::Off => HdrUpscalerMode::Off,
                    VideoUpscalerMode::Cas => HdrUpscalerMode::Cas,
                    VideoUpscalerMode::Fsr => HdrUpscalerMode::Fsr,
                    VideoUpscalerMode::Anime4k => HdrUpscalerMode::Anime4k,
                    VideoUpscalerMode::RtxVsr => HdrUpscalerMode::RtxVsr,
                };
                // Keep advanced native HDR10, RTX VSR & RTX Video HDR strictly opt-in
                // under `advanced_video_player`; native HDR never uses RTX Video HDR.
                let hdr_transfer = if self.state.config.advanced_video_player {
                    match color.transfer {
                        TransferFunc::Pq if !self.hdr_force_sdr => Some(HdrTransfer::Pq),
                        TransferFunc::Hlg if !self.hdr_force_sdr => Some(HdrTransfer::Hlg),
                        TransferFunc::Srgb | TransferFunc::Linear
                            if active_upscaler == VideoUpscalerMode::RtxVsr
                                || want_rtx_hdr
                                || want_exp_dynamic_hdr
                                || (color.matrix == ColorMatrix::Bt2020 && !self.hdr_force_sdr) =>
                        {
                            Some(HdrTransfer::Sdr)
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                if !hdr_occluded {
                    if let (Some(transfer), Some(hdr_presenter)) =
                        (hdr_transfer, self.hdr_presenter.as_mut())
                    {
                        if let Some((vis_rect, uv_rect)) =
                            crate::video_wgpu::clipped_uv_rect(rect, bg_viewport)
                        {
                            let planes = match frame.format {
                                VideoFrameFormat::P010 => frame
                                    .p010_planes()
                                    .map(|(y, uv)| (HdrFrameFormat::P010, y, uv)),
                                VideoFrameFormat::Nv12 => frame
                                    .nv12_planes()
                                    .map(|(y, uv)| (HdrFrameFormat::Nv12, y, uv)),
                                VideoFrameFormat::Rgba8 => None,
                            };
                            if let Some((fmt, y_plane, uv_plane)) = planes {
                                let rx = (vis_rect.min.x * ppp).round() as i32;
                                let ry = (vis_rect.min.y * ppp).round() as i32;
                                let rw = (vis_rect.width() * ppp).round().max(0.0) as u32;
                                let rh = (vis_rect.height() * ppp).round().max(0.0) as u32;
                                let metadata = color.hdr.map(|h| Hdr10StaticMetadata {
                                    max_cll_nits: h.max_cll_nits.unwrap_or(0).min(u16::MAX as u32)
                                        as u16,
                                    max_fall_nits: h.max_fall_nits.unwrap_or(0).min(u16::MAX as u32)
                                        as u16,
                                    max_mastering_nits: h.max_mastering_nits.unwrap_or(0),
                                    min_mastering_ten_thousandths: h
                                        .min_mastering_ten_thousandths
                                        .unwrap_or(50),
                                    primaries_50000: h.primaries_50000,
                                });
                                let sub_refs: Vec<&str> =
                                    active_sub_lines.iter().map(String::as_str).collect();
                                let (pgs_canvas_size, pgs_bitmaps): (
                                    (u16, u16),
                                    Vec<HdrPgsBitmap<'_>>,
                                ) = if active_pgs_key.is_some() {
                                    if let Some(cached) = self.pgs_cue_cache.as_ref() {
                                        (
                                            (cached.canvas_width, cached.canvas_height),
                                            cached
                                                .raw_bitmaps
                                                .iter()
                                                .map(|(x, y, w, h, rgba)| HdrPgsBitmap {
                                                    x: *x,
                                                    y: *y,
                                                    width: *w,
                                                    height: *h,
                                                    rgba: rgba.as_slice(),
                                                })
                                                .collect(),
                                        )
                                    } else {
                                        ((0, 0), Vec::new())
                                    }
                                } else {
                                    ((0, 0), Vec::new())
                                };
                                let overlay_tooltip =
                                    self.hdr_overlay_tooltip.as_ref().map(|(text, anchor_x)| {
                                        HdrOverlayTooltip {
                                            text: text.as_str(),
                                            anchor_x_px: *anchor_x * ppp,
                                        }
                                    });
                                let params = HdrPresentParams {
                                    rect_px: (rx, ry, rw, rh),
                                    uv_rect,
                                    frame_key: (
                                        Arc::as_ptr(frame) as usize,
                                        frame.session_id.get(),
                                        frame.frame_index,
                                        frame.pts_ns,
                                    ),
                                    width: frame.width,
                                    height: frame.height,
                                    format: fmt,
                                    y_plane,
                                    uv_plane,
                                    matrix: match color.matrix {
                                        ColorMatrix::Bt601 => HdrColorMatrix::Bt601,
                                        ColorMatrix::Bt709 => HdrColorMatrix::Bt709,
                                        ColorMatrix::Bt2020 => HdrColorMatrix::Bt2020,
                                    },
                                    range: match color.range {
                                        ColorRange::Tv => HdrColorRange::Tv,
                                        ColorRange::Pc => HdrColorRange::Pc,
                                    },
                                    transfer,
                                    metadata,
                                    hdr10_plus_peak_nits: frame.hdr10_plus_peak_nits(),
                                    pixel_blend,
                                    effective_scale,
                                    upscaler: hdr_upscaler,
                                    rtx_hdr: want_rtx_hdr,
                                    hdr10_dtm: Hdr10DtmConfig {
                                        enabled: self.state.config.hdr10_dtm.enabled,
                                        strength: self.state.config.hdr10_dtm.strength,
                                        midtone_lift: self.state.config.hdr10_dtm.midtone_lift,
                                        shadow_tighten: self.state.config.hdr10_dtm.shadow_tighten,
                                        display_max_override_nits: self
                                            .state
                                            .config
                                            .hdr10_dtm
                                            .display_max_override_nits,
                                        respect_hdr10_plus: self
                                            .state
                                            .config
                                            .hdr10_dtm
                                            .respect_hdr10_plus,
                                    },
                                    dpi_scale: ppp,
                                    overlay: HdrOverlayContent {
                                        subtitle_lines: &sub_refs,
                                        pgs_cue_key: active_pgs_key,
                                        pgs_canvas_size,
                                        pgs_bitmaps: &pgs_bitmaps,
                                        tooltip: overlay_tooltip,
                                        dark_mode: ui.visuals().dark_mode,
                                    },
                                    #[cfg(feature = "experimental-dynamic-hdr")]
                                    exp_dynamic_hdr: self.exp_dynamic_hdr,
                                };
                                presented_native_hdr = hdr_presenter.present(params);
                            }
                        }
                    }
                }
                if !presented_native_hdr {
                    crate::video_wgpu::paint_nv12_frame(
                        ui.painter(),
                        Arc::clone(frame),
                        color,
                        rect,
                        bg_viewport,
                        pixel_blend,
                        effective_scale,
                        active_upscaler,
                    );
                }
                // No egui RGBA textures are needed while rendering via NV12/HDR shader.
                self.image_texture = None;
                self.nearest_blend_texture = None;
                self.texture_dirty = false;
                true
            } else {
                false
            }
        } else {
            false
        };

        if self.last_native_hdr_presented != presented_native_hdr {
            let now = Instant::now();
            if self
                .last_hdr_present_flip_at
                .is_some_and(|prev| now.duration_since(prev) <= Duration::from_millis(2500))
            {
                self.schedule_bitstream_hdr_resync();
            }
            self.last_hdr_present_flip_at = Some(now);
        }
        self.last_native_hdr_presented = presented_native_hdr;
        self.last_hdr_paused_by_chrome_only = !hdr_hard_occluded && hdr_soft_occluded;
        if presented_native_hdr {
            self.hdr_hide_delay_frames = 2;
            self.hdr_hide_not_before = None;
        } else if let Some(hdr) = self.hdr_presenter.as_mut() {
            if self.current_stream_frame.is_none() {
                self.hdr_hide_delay_frames = 0;
                self.hdr_hide_not_before = None;
                hdr.release_resources();
            } else {
                let now = Instant::now();
                let deadline = *self
                    .hdr_hide_not_before
                    .get_or_insert_with(|| now + Duration::from_millis(35));
                if self.hdr_hide_delay_frames > 0 || now < deadline {
                    // Wait for both >=2 frames AND >=35ms (at least 2 VBlanks)
                    // so high-polling-rate mouse events cannot detach DirectComposition
                    // before wgpu's fallback frame is latched by DWM.
                    self.hdr_hide_delay_frames = self.hdr_hide_delay_frames.saturating_sub(1);
                    if let Some(rem) = deadline.checked_duration_since(now) {
                        ctx.request_repaint_after(rem.min(Duration::from_millis(16)));
                    } else {
                        ctx.request_repaint();
                    }
                } else {
                    hdr.hide();
                }
            }
        }

        // Fast-path for still / PSD images on wgpu: 9-tap Catmull-Rom +
        // bounded <=16 MiB chunked staging upload + two-tier adaptive GPU
        // resolution (Tier-1 lean display tier for fit/zoomed-out oversized
        // images, seamless Tier-2 native upgrade when zooming in, and in-GPU
        // downgrade back to Tier-1 when zooming back out).
        let painted_still_wgpu = if !painted_nv12 && self.current_stream_frame.is_none() {
            if let (Some(render_state), Some(image)) = (
                self.wgpu_render_state.clone(),
                self.state.current_image.as_ref(),
            ) {
                let width = image.buffer.width;
                let height = image.buffer.height;
                if crate::still_wgpu::can_upload_still(&render_state, width, height) {
                    let effective_scale = canvas::effective_display_scale(
                        media_viewport,
                        (width, height),
                        self.state.zoom,
                        self.state.fit_to_window,
                        ppp,
                    );
                    let tuning = self.effective_hardware_profile.tuning();
                    let gpu_info =
                        crate::still_wgpu::uploaded_still_info(&render_state, width, height);
                    let needs_initial_or_dirty = self.texture_dirty || gpu_info.is_none();
                    let needs_upgrade = gpu_info.is_some_and(|info| {
                        crate::still_wgpu::should_upgrade_to_full_res(info, effective_scale)
                    });

                    if (needs_initial_or_dirty || needs_upgrade) && image.has_cpu_pixels() {
                        let tier = crate::still_wgpu::choose_still_tier(
                            width,
                            height,
                            effective_scale,
                            tuning.still_tier1_max_dim,
                            tuning.still_gpu_max_mip_levels,
                            needs_upgrade,
                        );
                        let opaque = matches!(image.source_format.as_str(), "jpeg" | "bmp");
                        if crate::still_wgpu::upload_still_image_tiered(
                            &render_state,
                            width,
                            height,
                            &image.buffer.rgba8,
                            opaque,
                            tier,
                        ) {
                            self.texture_dirty = false;
                            self.full_res_upgrade_in_flight = None;
                            self.image_texture = None;
                            self.nearest_blend_texture = None;
                            self.mip_cache.clear();
                            self.mip_cache.shrink_to_fit();
                            self.image_texture_mip_level = 0;
                            self.psd_color_image = None;
                            self.maybe_evict_large_cpu_image();
                        }
                    } else if needs_upgrade && !image.has_cpu_pixels() {
                        // Keep Tier-1 visible with zero flicker while native
                        // full-res pixels reload off the UI thread.
                        self.request_full_res_still_upgrade(ctx);
                    } else {
                        // If a background full-res reload finished after the
                        // user already zoomed back out, evict its CPU bytes
                        // immediately without performing an unneeded upload.
                        if image.has_cpu_pixels() {
                            self.maybe_evict_large_cpu_image();
                        }
                        if let Some(info) = gpu_info {
                            if crate::still_wgpu::should_downgrade_to_tier1(
                                info,
                                effective_scale,
                                tuning.still_tier1_max_dim,
                            ) {
                                crate::still_wgpu::downgrade_still_to_tier1(
                                    &render_state,
                                    tuning.still_tier1_max_dim,
                                    tuning.still_gpu_max_mip_levels,
                                );
                            }
                        }
                    }

                    if let Some(info) =
                        crate::still_wgpu::uploaded_still_info(&render_state, width, height)
                    {
                        self.canvas
                            .paint_canvas_background(ui, &self.state, bg_viewport, false);
                        let pixel_blend = match self.state.config.scale_filter {
                            ScaleFilterMode::Smooth => 0.0,
                            ScaleFilterMode::Nearest => 1.0,
                            ScaleFilterMode::AutoNearestAbove200 => {
                                canvas::auto_pixel_blend(effective_scale)
                            }
                        };
                        let raw_rect = canvas::image_rect(
                            media_viewport,
                            width,
                            height,
                            self.state.zoom,
                            self.state.pan,
                            self.state.fit_to_window,
                        );
                        let rect =
                            canvas::snap_rect_to_physical_pixels(raw_rect, ppp, (width, height));
                        let shader_scale = info.shader_effective_scale(effective_scale);
                        crate::still_wgpu::paint_still_image(
                            ui.painter(),
                            rect,
                            bg_viewport,
                            pixel_blend,
                            shader_scale,
                        );
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        if !painted_nv12 && !painted_still_wgpu {
            // Streamed RGBA8 frames (alpha video or Glow fallback) win over still images.
            let (texture, nearest_overlay, image_size) = if let Some(frame) =
                self.current_stream_frame.as_ref()
            {
                let width = frame.width as usize;
                let height = frame.height as usize;
                if width == 0 || height == 0 {
                    (self.placeholder_texture(ctx), None, None)
                } else {
                    let effective_scale = canvas::effective_display_scale(
                        media_viewport,
                        (frame.width, frame.height),
                        self.state.zoom,
                        self.state.fit_to_window,
                        ppp,
                    );
                    let (base_filter, blend) = match self.state.config.scale_filter {
                        ScaleFilterMode::Smooth => (ScaleFilterMode::Smooth, 0.0),
                        ScaleFilterMode::Nearest => (ScaleFilterMode::Nearest, 0.0),
                        ScaleFilterMode::AutoNearestAbove200 => {
                            let b = canvas::auto_pixel_blend(effective_scale);
                            if b >= 0.996 {
                                (ScaleFilterMode::Nearest, 0.0)
                            } else if b <= 0.004 {
                                (ScaleFilterMode::Smooth, 0.0)
                            } else {
                                (ScaleFilterMode::Smooth, b)
                            }
                        }
                    };
                    let frame_dirty = self.texture_dirty;
                    if frame_dirty && !self.mip_cache.is_empty() {
                        self.mip_cache.clear();
                    }
                    let needs_update = match &self.image_texture {
                        None => true,
                        Some(handle) => {
                            frame_dirty
                                || self.texture_filter != Some(base_filter)
                                || self.image_texture_mip_level != 0
                                || handle.size()[0] != width
                                || handle.size()[1] != height
                        }
                    };
                    let pix_fmt = self.stream.as_ref().map(|s| s.info().pixel_format.as_str());
                    let fallback_color = self
                        .stream
                        .as_ref()
                        .map(|s| *s.color_info())
                        .unwrap_or_else(|| {
                            VideoColorInfo::resolve_for_dimensions(frame.width, frame.height)
                        });
                    let mut shared_video_image: Option<Arc<egui::ColorImage>> = None;
                    let build_video_color_image = || -> Arc<egui::ColorImage> {
                        if frame.is_yuv_planar() {
                            if let Ok(buf) = decoded_frame_to_pixel_buffer(frame, &fallback_color) {
                                return Arc::new(egui::ColorImage::from_rgba_premultiplied(
                                    [width, height],
                                    &buf.rgba8,
                                ));
                            }
                        }
                        Arc::new(video_frame_color_image(frame, pix_fmt))
                    };
                    if needs_update {
                        let color_image = build_video_color_image();
                        shared_video_image = Some(Arc::clone(&color_image));
                        let image_data = egui::ImageData::Color(color_image);
                        let options = canvas::texture_options(base_filter, self.state.zoom);
                        let same_size = self
                            .image_texture
                            .as_ref()
                            .is_some_and(|handle| handle.size() == [width, height]);
                        let updated = match self.image_texture.take() {
                            Some(mut handle) if same_size => {
                                handle.set(image_data, options);
                                handle
                            }
                            _ => ctx.load_texture("current-image", image_data, options),
                        };
                        self.image_texture = Some(updated);
                        self.texture_filter = Some(base_filter);
                        self.image_texture_mip_level = 0;
                        self.texture_dirty = false;
                    }
                    let overlay = if blend > 0.004 {
                        let needs_nearest = match &self.nearest_blend_texture {
                            None => true,
                            Some(handle) => frame_dirty || handle.size() != [width, height],
                        };
                        if needs_nearest {
                            let color_image =
                                shared_video_image.unwrap_or_else(build_video_color_image);
                            let image_data = egui::ImageData::Color(color_image);
                            let same_size = self
                                .nearest_blend_texture
                                .as_ref()
                                .is_some_and(|handle| handle.size() == [width, height]);
                            let updated = match self.nearest_blend_texture.take() {
                                Some(mut handle) if same_size => {
                                    handle.set(image_data, egui::TextureOptions::NEAREST);
                                    handle
                                }
                                _ => ctx.load_texture(
                                    "current-image-nearest",
                                    image_data,
                                    egui::TextureOptions::NEAREST,
                                ),
                            };
                            self.nearest_blend_texture = Some(updated);
                        }
                        self.nearest_blend_texture
                            .as_ref()
                            .map(|h| (h.clone(), blend))
                    } else {
                        self.nearest_blend_texture = None;
                        None
                    };
                    (
                        self.image_texture
                            .as_ref()
                            .expect("image texture created above")
                            .clone(),
                        overlay,
                        Some((frame.width, frame.height)),
                    )
                }
            } else {
                match &self.state.current_image {
                    Some(image) => {
                        let width = image.buffer.width as usize;
                        let height = image.buffer.height as usize;
                        if width == 0 || height == 0 || !image.has_cpu_pixels() {
                            (self.placeholder_texture(ctx), None, None)
                        } else {
                            if self.texture_dirty {
                                self.mip_cache.clear();
                                self.nearest_blend_texture = None;
                                self.image_texture_mip_level = 0;
                            }
                            let effective_scale = canvas::effective_display_scale(
                                media_viewport,
                                (image.buffer.width, image.buffer.height),
                                self.state.zoom,
                                self.state.fit_to_window,
                                ppp,
                            );
                            let (base_filter, desired_mip, blend) = match self
                                .state
                                .config
                                .scale_filter
                            {
                                ScaleFilterMode::Nearest => (ScaleFilterMode::Nearest, 0, 0.0),
                                ScaleFilterMode::Smooth => (
                                    ScaleFilterMode::Smooth,
                                    canvas::mip_level_for_scale(effective_scale, MAX_MIP_LEVELS),
                                    0.0,
                                ),
                                ScaleFilterMode::AutoNearestAbove200 => {
                                    let b = canvas::auto_pixel_blend(effective_scale);
                                    if b >= 0.996 {
                                        (ScaleFilterMode::Nearest, 0, 0.0)
                                    } else if b <= 0.004 {
                                        (
                                            ScaleFilterMode::Smooth,
                                            canvas::mip_level_for_scale(
                                                effective_scale,
                                                MAX_MIP_LEVELS,
                                            ),
                                            0.0,
                                        )
                                    } else {
                                        (ScaleFilterMode::Smooth, 0, b)
                                    }
                                }
                            };
                            let (actual_mip, target_w, target_h) =
                                mip_target_dimensions(width, height, desired_mip);
                            if actual_mip == 0 && !self.mip_cache.is_empty() {
                                // Release cached zoomed-out mips when inspecting at >= 100%.
                                self.mip_cache.clear();
                                self.mip_cache.shrink_to_fit();
                            }
                            let needs_update = match &self.image_texture {
                                None => true,
                                Some(handle) => {
                                    self.texture_dirty
                                        || self.texture_filter != Some(base_filter)
                                        || self.image_texture_mip_level != actual_mip
                                        || handle.size()[0] != target_w
                                        || handle.size()[1] != target_h
                                }
                            };
                            let opaque_still =
                                matches!(image.source_format.as_str(), "jpeg" | "bmp");
                            let make_color_image = |w: usize, h: usize, rgba: &[u8]| {
                                if opaque_still {
                                    egui::ColorImage::from_rgba_premultiplied([w, h], rgba)
                                } else {
                                    egui::ColorImage::from_rgba_unmultiplied([w, h], rgba)
                                }
                            };
                            let mut shared_full_image: Option<Arc<egui::ColorImage>> = None;
                            if needs_update {
                                let color_image = if actual_mip == 0 {
                                    let prepared = self
                                        .psd_color_image
                                        .take()
                                        .filter(|prepared| prepared.size == [width, height])
                                        .unwrap_or_else(|| {
                                            Arc::new(make_color_image(
                                                width,
                                                height,
                                                &image.buffer.rgba8,
                                            ))
                                        });
                                    shared_full_image = Some(Arc::clone(&prepared));
                                    egui::ImageData::Color(prepared)
                                } else if let Some((mw, mh, mbuf)) = self.mip_cache.get(&actual_mip)
                                {
                                    egui::ImageData::Color(Arc::new(make_color_image(
                                        *mw, *mh, mbuf,
                                    )))
                                } else {
                                    // Step down from the deepest cached level < actual_mip,
                                    // or from the source image. Only cache levels <= 4 MiB so
                                    // large intermediates are freed immediately after upload.
                                    let start_level = (1..actual_mip)
                                        .rev()
                                        .find(|lvl| self.mip_cache.contains_key(lvl))
                                        .unwrap_or(0);
                                    let mut cur_w;
                                    let mut cur_h;
                                    let mut owned_buf: Option<Vec<u8>>;
                                    if start_level == 0 {
                                        cur_w = width;
                                        cur_h = height;
                                        owned_buf = None;
                                    } else {
                                        let (cw, ch, cbuf) = &self.mip_cache[&start_level];
                                        cur_w = *cw;
                                        cur_h = *ch;
                                        owned_buf = Some(cbuf.clone());
                                    }
                                    for lvl in (start_level + 1)..=actual_mip {
                                        let src: &[u8] =
                                            owned_buf.as_deref().unwrap_or(&image.buffer.rgba8);
                                        let (nw, nh, nbuf) =
                                            canvas::downsample_rgba_2x(cur_w, cur_h, src);
                                        cur_w = nw;
                                        cur_h = nh;
                                        if nbuf.len() <= MAX_CACHED_MIP_BYTES && lvl < actual_mip {
                                            self.mip_cache.insert(lvl, (nw, nh, nbuf.clone()));
                                        }
                                        owned_buf = Some(nbuf);
                                    }
                                    let final_buf = owned_buf.unwrap_or_default();
                                    let data = egui::ImageData::Color(Arc::new(make_color_image(
                                        cur_w, cur_h, &final_buf,
                                    )));
                                    if final_buf.len() <= MAX_CACHED_MIP_BYTES {
                                        self.mip_cache
                                            .insert(actual_mip, (cur_w, cur_h, final_buf));
                                    }
                                    data
                                };
                                let options = canvas::texture_options(base_filter, self.state.zoom);
                                let same_size = self
                                    .image_texture
                                    .as_ref()
                                    .is_some_and(|handle| handle.size() == [target_w, target_h]);
                                let updated = match self.image_texture.take() {
                                    Some(mut handle) if same_size => {
                                        handle.set(color_image, options);
                                        handle
                                    }
                                    _ => ctx.load_texture("current-image", color_image, options),
                                };
                                self.image_texture = Some(updated);
                                self.texture_filter = Some(base_filter);
                                self.image_texture_mip_level = actual_mip;
                                self.texture_dirty = false;
                            }
                            let overlay = if blend > 0.004 {
                                let needs_nearest = match &self.nearest_blend_texture {
                                    None => true,
                                    Some(handle) => handle.size() != [width, height],
                                };
                                if needs_nearest {
                                    let color_image = shared_full_image
                                        .or_else(|| {
                                            self.psd_color_image
                                                .take()
                                                .filter(|p| p.size == [width, height])
                                        })
                                        .unwrap_or_else(|| {
                                            Arc::new(make_color_image(
                                                width,
                                                height,
                                                &image.buffer.rgba8,
                                            ))
                                        });
                                    let updated = ctx.load_texture(
                                        "current-image-nearest",
                                        egui::ImageData::Color(color_image),
                                        egui::TextureOptions::NEAREST,
                                    );
                                    self.nearest_blend_texture = Some(updated);
                                }
                                self.nearest_blend_texture
                                    .as_ref()
                                    .map(|h| (h.clone(), blend))
                            } else {
                                self.nearest_blend_texture = None;
                                None
                            };
                            // Never retain a duplicate PSD ColorImage past upload.
                            self.psd_color_image = None;
                            (
                                self.image_texture
                                    .as_ref()
                                    .expect("image texture created above")
                                    .clone(),
                                overlay,
                                Some((image.buffer.width, image.buffer.height)),
                            )
                        }
                    }
                    None => (self.placeholder_texture(ctx), None, None),
                }
            };
            self.canvas.paint_in_rects_with_overlay(
                ui,
                &self.state,
                &texture,
                nearest_overlay.as_ref().map(|(h, b)| (h, *b)),
                bg_viewport,
                media_viewport,
                image_size,
                self.video.active,
            );
        }
        if let Some(image_rect) = self.annotation_image_rect(media_viewport, ppp) {
            if !presented_native_hdr && self.state.config.advanced_video_player && self.video.active
            {
                if !active_sub_lines.is_empty() {
                    let refs: Vec<&str> = active_sub_lines.iter().map(String::as_str).collect();
                    crate::panels::paint_subtitle_overlay(ui.painter(), image_rect, &refs);
                } else if active_pgs_key.is_some() {
                    if let Some(cached) = self.pgs_cue_cache.as_ref() {
                        crate::panels::paint_bitmap_subtitle_overlay(
                            ui.painter(),
                            image_rect,
                            cached.canvas_width,
                            cached.canvas_height,
                            &cached.textures,
                        );
                    }
                }
            }
            if self.annotate.show_annotations {
                let selected_for_draw = if self.state.show_annotation_bar
                    && self.annotate.active_tool == ActiveAnnotationTool::Text
                    && self.inline_text_anchor.is_none()
                {
                    self.selected_text_index
                } else {
                    None
                };
                crate::panels::draw_annotations_overlay(
                    ui.painter(),
                    image_rect,
                    &self.annotate,
                    self.current_frame_index(),
                    self.inline_text_editing_index,
                    selected_for_draw,
                    self.pen_live_tip,
                );
            }
            if self.state.show_annotation_bar
                && (!self.pointer_over_chrome || self.brush_size_drag.is_some())
            {
                let cursor_pos = self
                    .brush_size_drag
                    .map(|(anchor, _)| anchor)
                    .or_else(|| ui.input(|i| i.pointer.latest_pos()));
                if let Some(pos) = cursor_pos {
                    crate::panels::draw_annotation_cursor(
                        ui.painter(),
                        image_rect,
                        pos,
                        &self.annotate,
                    );
                }
            }
        }
    }

    fn placeholder_texture(&mut self, ctx: &Context) -> TextureHandle {
        if self.placeholder.is_none() {
            let placeholder = egui::ColorImage::from_rgba_unmultiplied([1, 1], &[0, 0, 0, 0]);
            self.placeholder =
                Some(ctx.load_texture("placeholder", placeholder, egui::TextureOptions::default()));
        }
        self.placeholder
            .as_ref()
            .expect("placeholder texture created above")
            .clone()
    }

    /// Schedules the chrome auto-hide deadline while fullscreen chrome is
    /// pending to disappear. In windowed mode chrome stays visible, so no
    /// idle timer wakeup is scheduled; idle CPU remains ~0%.
    fn schedule_chrome_repaint(&self, ctx: &Context) {
        if !self.state.is_fullscreen || !self.fullscreen_chrome_visible {
            return;
        }
        if self.pointer_over_chrome
            || self.state.video_scrubbing
            || self.state.show_details_drawer
            || self.state.show_settings_modal
            || self.state.show_annotation_bar
            || self.state.show_layer_panel
        {
            return;
        }
        let idle = Duration::from_millis(self.state.config.ui_idle_hide_ms.max(1));
        let now = Instant::now();
        let Some(elapsed) = now.checked_duration_since(self.state.last_pointer_activity) else {
            return;
        };
        if elapsed >= idle {
            return;
        }
        if let Some(remaining) = idle.checked_sub(elapsed) {
            ctx.request_repaint_after(remaining);
        }
    }

    /// Schedules the next playback wake from the current video state.
    /// Paused, scrubbing, loading, and still-image states return `None`
    /// from `next_wake_delay`, so no repaint is requested while idle.
    fn schedule_video_repaint(&self, ctx: &Context) {
        if let Some(delay) = self.video.next_wake_delay() {
            ctx.request_repaint_after(delay);
        }
    }

    /// Batch I (P1): drops the thumbnail worker, cache and texture as soon
    /// as the active stream session changes (or closes).
    fn sync_scrub_thumbnail_session(&mut self) {
        let live = self.stream.as_ref().map(|stream| stream.session_id());
        if live != self.thumb_session {
            self.thumb_session = live;
            self.thumb_worker = None;
            self.thumb_cache.clear();
            self.thumb_texture = None;
            self.thumb_texture_frame = None;
            self.thumb_debounce.reset();
        }
    }

    /// Batch I (P1): hover thumbnail driver. Without a hover this resets the
    /// debounce and cancels any in-flight thumbnail extraction so the worker
    /// parks immediately at 0% CPU.
    fn update_scrub_thumbnail(
        &mut self,
        ctx: &Context,
        tokens: &theme::StudioTokens,
        hover: Option<ScrubHover>,
        right_reserve: f32,
    ) {
        let hover = hover.filter(|_| !self.video.scrubber_dragging);
        let (Some(hover), Some(stream)) = (hover, self.stream.clone()) else {
            self.thumb_debounce.reset();
            if let Some(worker) = self.thumb_worker.as_ref() {
                worker.cancel();
            }
            return;
        };
        let bucket = thumbnail_bucket(hover.frame, self.video.total_frames(), stream.info().fps);
        if let Some(image) = self.thumb_cache.get(bucket) {
            self.thumb_debounce.satisfy(bucket);
            self.set_thumb_texture(ctx, &image);
        } else {
            match self.thumb_debounce.observe(Some(bucket), Instant::now()) {
                DebounceDecision::Idle => {}
                DebounceDecision::Wait(delay) => ctx.request_repaint_after(delay),
                DebounceDecision::Fire(target) => {
                    self.ensure_thumb_worker(ctx, &stream);
                    if let Some(worker) = self.thumb_worker.as_ref() {
                        worker.request(target);
                    }
                }
            }
        }
        let timecode = self.video.format_timecode_at(hover.frame);
        crate::panels::show_scrub_thumbnail(
            ctx,
            tokens,
            &hover,
            self.thumb_texture.as_ref(),
            &timecode,
            right_reserve,
        );
    }

    /// Lazily spawns the parked thumbnail worker on the first settled hover.
    /// Uses direct in-process FFmpeg LGPL FFI when available, with automatic
    /// CLI fallback.
    fn ensure_thumb_worker(&mut self, ctx: &Context, stream: &StreamingVideoSession) {
        if self
            .thumb_worker
            .as_ref()
            .is_some_and(|worker| worker.session_id() == stream.session_id())
        {
            return;
        }
        let tx = self.ui_tx.clone();
        let repaint = ctx.clone();
        let deliver: Arc<dyn Fn(ThumbnailImage) + Send + Sync> = Arc::new(move |image| {
            if tx.send(UiMessage::ScrubThumbnailReady(image)).is_ok() {
                repaint.request_repaint();
            }
        });
        self.thumb_worker = if let Some(ffi) = stream.ffi_api() {
            let fallback = (!stream.ffmpeg_path().as_os_str().is_empty())
                .then(|| stream.ffmpeg_path().to_path_buf());
            ThumbnailWorker::spawn_with_ffi(
                Arc::clone(ffi),
                fallback,
                stream.media_path().to_path_buf(),
                stream.info(),
                stream.color_info(),
                stream.session_id(),
                deliver,
            )
            .ok()
        } else {
            ThumbnailWorker::spawn_with_color(
                stream.ffmpeg_path().to_path_buf(),
                stream.media_path().to_path_buf(),
                stream.info(),
                stream.color_info(),
                stream.session_id(),
                deliver,
            )
            .ok()
        };
    }

    /// Updates the single thumbnail texture in place (`TextureHandle::set`).
    fn set_thumb_texture(&mut self, ctx: &Context, image: &ThumbnailImage) {
        if self.thumb_texture.is_some() && self.thumb_texture_frame == Some(image.frame_index) {
            return;
        }
        let color = egui::ColorImage::from_rgba_unmultiplied(
            [image.width as usize, image.height as usize],
            &image.rgba,
        );
        match self.thumb_texture.as_mut() {
            Some(handle) => handle.set(color, egui::TextureOptions::LINEAR),
            None => {
                self.thumb_texture =
                    Some(ctx.load_texture("scrub_thumbnail", color, egui::TextureOptions::LINEAR));
            }
        }
        self.thumb_texture_frame = Some(image.frame_index);
    }
}

impl Drop for StudioViewer {
    fn drop(&mut self) {
        // Kill any live ffmpeg children (thumbnail + streaming) immediately
        // before joining other workers so shutdown never lingers.
        self.thumb_worker = None;
        self.thumb_cache.clear();
        self.close_compare_mode();
        self.stream = None;
        self.current_stream_frame = None;
        self.release_wgpu_video_textures();
        self.release_wgpu_still_textures();
        self.video_worker_tx = None;
        self.loader.clear_cache();
        self.loader.shutdown();
        let _ = self.dir_tx.send(None);
        // Cleanly stop and join the compositor so no worker outlives the UI.
        if let Some(queue) = self.psd_worker.take() {
            queue.shutdown();
        }
        if let Some(handle) = self.psd_worker_handle.take() {
            if handle.join().is_err() {
                eprintln!("stanish-view: PSD compositor worker panicked during shutdown");
            }
        }
    }
}

impl StudioViewer {
    /// Toggles Multi-Media Compare Mode (2–4 panes). Empty panes are
    /// auto-populated with the next sibling file(s) in the current folder.
    fn toggle_compare_mode(&mut self, ctx: &Context) {
        if self.compare.active {
            self.close_compare_mode();
            return;
        }
        if self.state.current_path.is_none() {
            return;
        }
        self.compare.active = true;
        self.fill_empty_compare_slots(ctx);
    }

    /// Exits Compare Mode and immediately drops all secondary decoders and
    /// GPU NV12 slots (`1..=3`) so VRAM and RAM are reclaimed right away.
    fn close_compare_mode(&mut self) {
        let released = self.compare.close_and_take_slot_ids();
        if let Some(render_state) = self.wgpu_render_state.as_ref() {
            for slot_id in released {
                crate::video_wgpu::release_nv12_slot(render_state, slot_id);
            }
        }
        self.refresh_compare_timeline_length();
    }

    /// Toggles opt-in Anime Checker (X-Sheet) Mode (`Ctrl+Shift+X`).
    fn toggle_checker_mode(&mut self, _ctx: &Context) {
        if self.state.checker_mode {
            self.exit_checker_mode();
            return;
        }
        if self.video.is_playing() {
            self.video.pause();
            self.stop_video_audio();
        }
        if self.compare.active {
            self.close_compare_mode();
        }
        let presets_dir = self
            .config_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("presets");
        let tuning = self.effective_hardware_profile.tuning();
        self.checker = Some(crate::checker::CheckerSession::new(presets_dir, tuning));
        self.state.checker_mode = true;
    }

    /// Exits Anime Checker Mode and immediately releases all checker GPU & CPU caches.
    fn exit_checker_mode(&mut self) {
        if let Some(mut session) = self.checker.take() {
            session.release_resources(self.wgpu_render_state.as_ref());
        }
        self.state.checker_mode = false;
    }

    /// Per-frame update & dispatch while Anime Checker Mode is active.
    fn update_checker_mode(
        &mut self,
        ctx: &Context,
        tokens: &theme::StudioTokens,
        s: &crate::i18n::UiStrings,
    ) {
        let Some(session) = self.checker.as_mut() else {
            self.state.checker_mode = false;
            return;
        };

        // 1. Handle files/folders dropped onto the window in checker mode.
        let mut dropped: Vec<PathBuf> = Vec::new();
        ctx.input(|input| {
            for file in &input.raw.dropped_files {
                if let Some(path) = &file.path {
                    dropped.push(path.clone());
                }
            }
        });
        if !dropped.is_empty() {
            session.handle_dropped_paths(dropped, Some(ctx));
        }

        // 2. Tick playback & poll async decode / folder parse (zero idle repaints when paused).
        let repaint_delay =
            session.tick_and_poll(Instant::now(), self.wgpu_render_state.as_ref(), Some(ctx));
        if let Some(delay) = repaint_delay {
            ctx.request_repaint_after(delay);
        }

        // 3. Render checker UI & collect pure actions.
        let wgpu_available = self.wgpu_render_state.is_some();
        let actions =
            crate::checker::render_checker_workspace(ctx, session, wgpu_available, s, tokens);

        // 4. Dispatch actions (off-thread rfd dialogs or pure session transitions).
        let mut should_exit = false;
        let mut open_cut_dialog = false;
        let mut import_preset_dialog = false;
        let mut export_preset_kind = None;
        let mut save_project_dialog = false;
        let mut load_project_dialog = false;
        let mut export_xdts_dialog = false;
        let mut import_xdts_dialog = false;

        for action in actions {
            match action {
                crate::checker::CheckerAction::ExitChecker => should_exit = true,
                crate::checker::CheckerAction::OpenCutFolderDialog => open_cut_dialog = true,
                crate::checker::CheckerAction::ImportPresetDialog => import_preset_dialog = true,
                crate::checker::CheckerAction::ExportPresetDialog(kind) => {
                    export_preset_kind = Some(kind);
                }
                crate::checker::CheckerAction::SaveProjectDialog => save_project_dialog = true,
                crate::checker::CheckerAction::LoadProjectDialog => load_project_dialog = true,
                crate::checker::CheckerAction::ExportXdtsDialog => export_xdts_dialog = true,
                crate::checker::CheckerAction::ImportXdtsDialog => import_xdts_dialog = true,
                other => session.apply_action(other, Some(ctx)),
            }
        }

        if should_exit {
            self.exit_checker_mode();
            return;
        }
        if open_cut_dialog && !self.file_dialog_open {
            self.file_dialog_open = true;
            let ui_tx = self.ui_tx.clone();
            let c = ctx.clone();
            let title = s.checker_open_cut;
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new().set_title(title).pick_folder();
                notify(&ui_tx, &c, UiMessage::CheckerCutFolderPicked(picked));
            });
        }
        if import_preset_dialog && !self.file_dialog_open {
            self.file_dialog_open = true;
            let ui_tx = self.ui_tx.clone();
            let c = ctx.clone();
            let title = s.checker_import_preset;
            std::thread::spawn(move || {
                let picked = rfd::FileDialog::new()
                    .set_title(title)
                    .add_filter("StAnish Preset", &["toml"])
                    .pick_file();
                notify(&ui_tx, &c, UiMessage::CheckerPresetImportPicked(picked));
            });
        }
        if let Some(kind) = export_preset_kind {
            if !self.file_dialog_open {
                self.file_dialog_open = true;
                let ui_tx = self.ui_tx.clone();
                let c = ctx.clone();
                let title = s.checker_export_preset;
                let default_name = self
                    .checker
                    .as_ref()
                    .map(|ch| {
                        format!(
                            "{}{}",
                            ch.active_preset.preset.name,
                            anime_checker::PRESET_FILE_EXTENSION
                        )
                    })
                    .unwrap_or_else(|| format!("studio{}", anime_checker::PRESET_FILE_EXTENSION));
                std::thread::spawn(move || {
                    let picked = rfd::FileDialog::new()
                        .set_title(title)
                        .set_file_name(&default_name)
                        .add_filter("StAnish Preset", &["toml"])
                        .save_file();
                    notify(
                        &ui_tx,
                        &c,
                        UiMessage::CheckerPresetExportPicked(kind, picked),
                    );
                });
            }
        }
        if save_project_dialog && !self.file_dialog_open {
            if let Some(ch) = self.checker.as_ref() {
                if let Some(cut) = ch.cut.as_ref() {
                    self.file_dialog_open = true;
                    let ui_tx = self.ui_tx.clone();
                    let c = ctx.clone();
                    let title = s.checker_save_project;
                    let cut_dir = cut.root_dir.clone();
                    let cut_name = cut_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("cut");
                    let default_name =
                        format!("{cut_name}{}", anime_checker::PROJECT_FILE_EXTENSION);
                    std::thread::spawn(move || {
                        let picked = rfd::FileDialog::new()
                            .set_title(title)
                            .set_directory(&cut_dir)
                            .set_file_name(&default_name)
                            .add_filter("StAnish Sheet Project", &["json"])
                            .save_file();
                        notify(&ui_tx, &c, UiMessage::CheckerProjectSavePicked(picked));
                    });
                }
            }
        }
        if load_project_dialog && !self.file_dialog_open {
            self.file_dialog_open = true;
            let ui_tx = self.ui_tx.clone();
            let c = ctx.clone();
            let title = s.checker_load_project;
            let start_dir = self
                .checker
                .as_ref()
                .and_then(|ch| ch.cut.as_ref())
                .map(|cut| cut.root_dir.clone());
            std::thread::spawn(move || {
                let mut dialog = rfd::FileDialog::new()
                    .set_title(title)
                    .add_filter("StAnish Sheet Project", &["json"]);
                if let Some(dir) = start_dir {
                    dialog = dialog.set_directory(dir);
                }
                let picked = dialog.pick_file();
                notify(&ui_tx, &c, UiMessage::CheckerProjectLoadPicked(picked));
            });
        }
        if export_xdts_dialog && !self.file_dialog_open {
            if let Some(ch) = self.checker.as_ref() {
                if let Some(cut) = ch.cut.as_ref() {
                    self.file_dialog_open = true;
                    let ui_tx = self.ui_tx.clone();
                    let c = ctx.clone();
                    let title = s.checker_export_xdts;
                    let cut_dir = cut.root_dir.clone();
                    let default_name = format!(
                        "{}{}",
                        cut.root_dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("timesheet"),
                        anime_checker::XDTS_FILE_EXTENSION
                    );
                    std::thread::spawn(move || {
                        let picked = rfd::FileDialog::new()
                            .set_title(title)
                            .set_directory(&cut_dir)
                            .set_file_name(&default_name)
                            .add_filter("Exchange Digital Time Sheet", &["xdts"])
                            .save_file();
                        notify(&ui_tx, &c, UiMessage::CheckerXdtsExportPicked(picked));
                    });
                }
            }
        }
        if import_xdts_dialog && !self.file_dialog_open {
            if let Some(ch) = self.checker.as_ref() {
                if let Some(cut) = ch.cut.as_ref() {
                    self.file_dialog_open = true;
                    let ui_tx = self.ui_tx.clone();
                    let c = ctx.clone();
                    let title = s.checker_import_xdts;
                    let cut_dir = cut.root_dir.clone();
                    std::thread::spawn(move || {
                        let picked = rfd::FileDialog::new()
                            .set_title(title)
                            .set_directory(&cut_dir)
                            .add_filter("Exchange Digital Time Sheet", &["xdts"])
                            .pick_file();
                        notify(&ui_tx, &c, UiMessage::CheckerXdtsImportPicked(picked));
                    });
                }
            }
        }
    }

    /// Updates `self.video.compare_total_frames` so playback, seeking, and
    /// looping span the full duration of the longest video in Compare Mode.
    fn refresh_compare_timeline_length(&mut self) {
        let longest = if self.compare.active && self.video.active {
            let primary_fps = self.video.info.as_ref().map_or(0.0, |i| i.fps.as_f64());
            self.compare.longest_secondary_frame_span(primary_fps)
        } else {
            None
        };
        self.video.set_compare_total_frames(longest);
    }

    /// Changes the Compare Mode pane count (`2`, `3`, or `4`), immediately
    /// releasing any excess GPU slots and auto-filling newly exposed panes
    /// from the folder when available.
    fn set_compare_pane_count(&mut self, ctx: &Context, panes: usize) {
        let released = self.compare.set_target_panes(panes);
        if let Some(render_state) = self.wgpu_render_state.as_ref() {
            for slot_id in released {
                crate::video_wgpu::release_nv12_slot(render_state, slot_id);
            }
        }
        self.refresh_compare_timeline_length();
        self.fill_empty_compare_slots(ctx);
    }

    /// Populates any empty secondary panes within `target_panes` using the
    /// next sibling files in the current folder.
    fn fill_empty_compare_slots(&mut self, ctx: &Context) {
        let sec_count = self.compare.secondary_count();
        for sec_idx in 0..sec_count {
            if self.compare.secondary_slots[sec_idx].is_some() {
                continue;
            }
            let Some(next) = self.next_uncompared_folder_path() else {
                break;
            };
            self.set_compare_slot(ctx, sec_idx, next);
        }
    }

    /// Finds the next file in the current folder not yet shown in Compare Mode.
    fn next_uncompared_folder_path(&self) -> Option<PathBuf> {
        let paths = self.state.folder.paths();
        if paths.len() <= 1 {
            return None;
        }
        let start = self.state.folder.current_index().unwrap_or(0);
        for offset in 1..paths.len() {
            let candidate = &paths[(start + offset) % paths.len()];
            if self.state.current_path.as_deref() == Some(candidate.as_path()) {
                continue;
            }
            if self.compare.contains_path(candidate) {
                continue;
            }
            return Some(candidate.clone());
        }
        None
    }

    /// Sets or replaces secondary compare slot `sec_index` (`0` = B, `1` = C,
    /// `2` = D) in place, decoding images or opening video streams off the UI
    /// thread.
    fn set_compare_slot(&mut self, ctx: &Context, sec_index: usize, path: PathBuf) {
        if path.as_os_str().is_empty() {
            return;
        }
        let Some((slot_id, generation)) = self.compare.set_slot(sec_index, path.clone()) else {
            return;
        };
        if let Some(render_state) = self.wgpu_render_state.as_ref() {
            crate::video_wgpu::release_nv12_slot(render_state, slot_id);
        }
        self.refresh_compare_timeline_length();
        if is_video_path(&path) {
            self.ensure_video_backend(ctx);
            if let Some(tx) = self.video_worker_tx.clone() {
                if tx
                    .send(VideoWorkerCommand::OpenCompareStream {
                        slot_id,
                        generation,
                        path,
                    })
                    .is_err()
                {
                    if let Some(slot) = self.compare.slot_mut(slot_id, generation) {
                        slot.loading = false;
                        slot.error = Some("Video worker unavailable".to_owned());
                    }
                }
            } else if let Some(slot) = self.compare.slot_mut(slot_id, generation) {
                slot.loading = false;
                slot.error = Some("FFmpeg is required for video".to_owned());
            }
        } else {
            let ui_tx = self.ui_tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let result = decode_still_for_overlay(&path).map(Arc::new);
                notify(
                    &ui_tx,
                    &ctx,
                    UiMessage::CompareSlotImageLoaded {
                        slot_id,
                        generation,
                        path,
                        result,
                    },
                );
            });
        }
    }

    /// Synchronizes every active secondary video slot to the primary video's
    /// frame index / timestamp (audio remains on slot A only).
    fn sync_compare_video_slots(&mut self, primary_frame: u64) {
        if !self.compare.active {
            return;
        }
        let primary_fps = self.video.info.as_ref().map_or(0.0, |i| i.fps.as_f64());
        for slot in self.compare.secondary_slots.iter_mut().flatten() {
            let Some(session) = slot.stream.as_ref() else {
                continue;
            };
            let target = crate::compare::map_sync_frame(
                primary_frame,
                primary_fps,
                slot.fps,
                slot.total_frames,
            );
            if let Some(frame) = session
                .request_frame(target)
                .or_else(|| session.latest_stream_frame())
            {
                let changed = slot
                    .current_frame
                    .as_ref()
                    .is_none_or(|cur| !Arc::ptr_eq(cur, &frame));
                if changed {
                    slot.current_frame = Some(frame);
                    slot.texture_dirty = true;
                }
            }
        }
    }

    /// Exits scrub-preview mode and commits an exact seek on every active
    /// secondary compare video stream.
    fn finish_scrub_compare_video_slots(&mut self, primary_frame: u64) {
        if !self.compare.active {
            return;
        }
        let primary_fps = self.video.info.as_ref().map_or(0.0, |i| i.fps.as_f64());
        for slot in self.compare.secondary_slots.iter_mut().flatten() {
            let Some(session) = slot.stream.as_ref() else {
                continue;
            };
            let target = crate::compare::map_sync_frame(
                primary_frame,
                primary_fps,
                slot.fps,
                slot.total_frames,
            );
            if let Some(frame) = session
                .finish_scrub_seek(target)
                .or_else(|| session.latest_stream_frame())
            {
                let changed = slot
                    .current_frame
                    .as_ref()
                    .is_none_or(|cur| !Arc::ptr_eq(cur, &frame));
                if changed {
                    slot.current_frame = Some(frame);
                    slot.texture_dirty = true;
                }
            }
        }
    }

    /// Floating Compare Mode control bar (top-center below the main islands).
    fn show_compare_bar(
        &mut self,
        ctx: &Context,
        tokens: &theme::StudioTokens,
        s: &crate::i18n::UiStrings,
        right_reserve: f32,
        top_y: f32,
    ) -> (f32, bool) {
        let mut next_panes: Option<usize> = None;
        let mut close_clicked = false;
        let mut hovered = false;
        let mut bottom_y = top_y;

        let screen = ctx.screen_rect();
        let center_x = screen.min.x + (screen.width() - right_reserve) * 0.5;
        let area_resp = egui::Area::new(egui::Id::new("compare-control-bar"))
            .order(egui::Order::Foreground)
            .pivot(egui::Align2::CENTER_TOP)
            .fixed_pos(Pos2::new(center_x, top_y + 6.0))
            .show(ctx, |ui| {
                theme::island_group(ui, tokens, |ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    for (panes, label) in [
                        (2_usize, s.compare_2up),
                        (3_usize, s.compare_3up),
                        (4_usize, s.compare_4up),
                    ] {
                        let active = self.compare.target_panes == panes;
                        if ui
                            .selectable_label(active, egui::RichText::new(label).size(11.5))
                            .clicked()
                            && !active
                        {
                            next_panes = Some(panes);
                        }
                    }
                    theme::island_divider(ui, tokens);

                    if self.compare.target_panes == 2 {
                        for (mode, label) in [
                            (CompareLayoutMode::SideBySide, s.compare_side_by_side),
                            (CompareLayoutMode::SplitWipe, s.compare_wipe),
                            (CompareLayoutMode::Flip, s.compare_flip),
                            (CompareLayoutMode::Overlay, s.compare_overlay),
                        ] {
                            let active = self.compare.mode_2up == mode;
                            let text = if mode == CompareLayoutMode::Flip && active {
                                let side = if self.compare.flip_show_b { "B" } else { "A" };
                                format!("{label} ({side})")
                            } else {
                                label.to_owned()
                            };
                            let resp =
                                ui.selectable_label(active, egui::RichText::new(text).size(11.5));
                            if resp.clicked() {
                                self.compare.mode_2up = mode;
                                if mode == CompareLayoutMode::Flip && active {
                                    self.compare.flip_show_b = !self.compare.flip_show_b;
                                }
                            }
                        }
                        if self.compare.mode_2up == CompareLayoutMode::Overlay {
                            ui.label(
                                egui::RichText::new(s.compare_opacity)
                                    .size(11.0)
                                    .color(tokens.text_muted),
                            );
                            let mut pct = (self.compare.overlay_opacity * 100.0).round() as i32;
                            let slider = egui::Slider::new(&mut pct, 0..=100)
                                .suffix("%")
                                .show_value(true);
                            let slider_resp = ui.add_sized([104.0, 18.0], slider);
                            if slider_resp.changed() {
                                self.compare.overlay_opacity = (pct as f32 / 100.0).clamp(0.0, 1.0);
                            }
                            if slider_resp.dragged() || slider_resp.has_focus() {
                                hovered = true;
                            }
                        }
                        theme::island_divider(ui, tokens);
                    }

                    if ui
                        .small_button(egui::RichText::new(format!("× {}", s.close)).size(11.5))
                        .clicked()
                    {
                        close_clicked = true;
                    }
                });
            });
        let bar_rect = area_resp.response.rect;
        let pointer_in_bar = ctx
            .input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()))
            .is_some_and(|p| bar_rect.expand(12.0).contains(p));
        if area_resp.response.hovered() || area_resp.response.contains_pointer() || pointer_in_bar {
            hovered = true;
        }
        bottom_y = bottom_y.max(bar_rect.max.y);

        if let Some(panes) = next_panes {
            self.set_compare_pane_count(ctx, panes);
        }
        if close_clicked {
            self.close_compare_mode();
        }
        (bottom_y, hovered)
    }

    /// Renders 2–4 media items in Compare Mode with synchronized zoom/pan.
    fn paint_compare_canvas(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        bg_viewport: Rect,
        media_viewport: Rect,
        ppp: f32,
    ) {
        self.canvas
            .paint_canvas_background(ui, &self.state, bg_viewport, self.video.active);
        let target_panes = self.compare.target_panes;
        let mode_2up = self.compare.mode_2up;
        let rects =
            crate::compare::compute_compare_slot_rects(media_viewport, target_panes, mode_2up);
        self.compare.last_slot_rects = rects.clone();
        let s = crate::i18n::strings(self.state.config.language);
        let primary_name = file_name_text(self.state.current_path.as_deref());

        if target_panes == 2 && mode_2up == CompareLayoutMode::SplitWipe {
            let ratio = self.compare.split_ratio.clamp(0.0, 1.0);
            let split_x = media_viewport.min.x + media_viewport.width() * ratio;
            let left_clip =
                Rect::from_min_max(media_viewport.min, Pos2::new(split_x, media_viewport.max.y));
            let right_clip =
                Rect::from_min_max(Pos2::new(split_x, media_viewport.min.y), media_viewport.max);
            if left_clip.width() > 0.5 {
                self.paint_primary_in_slot(ui, ctx, media_viewport, left_clip, ppp);
                self.paint_slot_badge(ui, left_clip, "A", &primary_name, 0.0);
            }
            if right_clip.width() > 0.5 {
                if let Some(b_label) = self.compare.secondary_slots[0]
                    .as_ref()
                    .map(|sl| sl.label.clone())
                {
                    self.paint_secondary_slot(
                        ui,
                        ctx,
                        0,
                        media_viewport,
                        right_clip,
                        ppp,
                        egui::Color32::WHITE,
                    );
                    self.paint_slot_badge(ui, right_clip, "B", &b_label, 0.0);
                } else {
                    self.paint_empty_compare_pane(ui, right_clip, "B", s.compare_drop_hint);
                }
            }

            // Interactive vertical split-wipe handle.
            // Keep the grip circle and grab hit-rect inside `media_viewport` even at 0% / 100%
            // so the user can always grab it back from the window/fullscreen edge.
            let grip_x = split_x.clamp(
                media_viewport.min.x + 12.0,
                (media_viewport.max.x - 12.0).max(media_viewport.min.x + 12.0),
            );
            let handle_min_x = (split_x - 12.0)
                .min(grip_x - 12.0)
                .max(media_viewport.min.x);
            let handle_max_x = (split_x + 12.0)
                .max(grip_x + 12.0)
                .min(media_viewport.max.x);
            let handle_rect = Rect::from_min_max(
                Pos2::new(handle_min_x, media_viewport.min.y),
                Pos2::new(handle_max_x, media_viewport.max.y),
            );
            let wipe_resp = ui.interact(
                handle_rect,
                egui::Id::new("compare-wipe-divider"),
                egui::Sense::click_and_drag(),
            );
            self.compare.dragging_wipe = wipe_resp.dragged();
            if wipe_resp.dragged() {
                if let Some(pos) = ctx.pointer_interact_pos() {
                    let edge_snap = 2.0_f32;
                    let new_ratio = if pos.x <= media_viewport.min.x + edge_snap {
                        0.0
                    } else if pos.x >= media_viewport.max.x - edge_snap {
                        1.0
                    } else {
                        ((pos.x - media_viewport.min.x) / media_viewport.width().max(1.0))
                            .clamp(0.0, 1.0)
                    };
                    self.compare.split_ratio = new_ratio;
                }
            }
            let divider_color = if wipe_resp.hovered() || wipe_resp.dragged() {
                egui::Color32::from_rgb(0xFF, 0xD1, 0x66)
            } else {
                egui::Color32::from_white_alpha(220)
            };
            let line_min = media_viewport.min.x + 1.0;
            let line_max = (media_viewport.max.x - 1.0).max(line_min);
            let line_x = split_x.clamp(line_min, line_max);
            ui.painter().line_segment(
                [
                    Pos2::new(line_x, media_viewport.min.y),
                    Pos2::new(line_x, media_viewport.max.y),
                ],
                egui::Stroke::new(2.0_f32, divider_color),
            );
            let grip_center = Pos2::new(grip_x, media_viewport.center().y);
            ui.painter()
                .circle_filled(grip_center, 11.0, egui::Color32::from_black_alpha(190));
            ui.painter().circle_stroke(
                grip_center,
                11.0,
                egui::Stroke::new(1.5_f32, divider_color),
            );
            ui.painter().text(
                grip_center,
                egui::Align2::CENTER_CENTER,
                "◀▶",
                egui::FontId::proportional(9.0),
                divider_color,
            );
            if wipe_resp.hovered() || wipe_resp.dragged() {
                ctx.set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
            }
        } else if target_panes == 2 && mode_2up == CompareLayoutMode::Flip {
            self.compare.dragging_wipe = false;
            if self.compare.flip_show_b {
                if let Some(b_label) = self.compare.secondary_slots[0]
                    .as_ref()
                    .map(|sl| sl.label.clone())
                {
                    self.paint_secondary_slot(
                        ui,
                        ctx,
                        0,
                        media_viewport,
                        media_viewport,
                        ppp,
                        egui::Color32::WHITE,
                    );
                    self.paint_slot_badge(ui, media_viewport, "B", &b_label, 0.0);
                } else {
                    self.paint_empty_compare_pane(ui, media_viewport, "B", s.compare_drop_hint);
                }
            } else {
                self.paint_primary_in_slot(ui, ctx, media_viewport, media_viewport, ppp);
                self.paint_slot_badge(ui, media_viewport, "A", &primary_name, 0.0);
            }
        } else if target_panes == 2 && mode_2up == CompareLayoutMode::Overlay {
            self.compare.dragging_wipe = false;
            let opacity_b = self.compare.overlay_opacity.clamp(0.0, 1.0);
            let has_b = self.compare.secondary_slots[0].is_some();
            let opacity_a = if has_b { 1.0 - opacity_b } else { 1.0 };
            self.paint_primary_in_slot(ui, ctx, media_viewport, media_viewport, ppp);
            self.paint_slot_badge_with_opacity(
                ui,
                media_viewport,
                "A",
                &primary_name,
                0.0,
                opacity_a,
            );
            if let Some(b_label) = self.compare.secondary_slots[0]
                .as_ref()
                .map(|sl| sl.label.clone())
            {
                let alpha = (opacity_b * 255.0).round() as u8;
                if alpha > 0 {
                    self.paint_secondary_slot(
                        ui,
                        ctx,
                        0,
                        media_viewport,
                        media_viewport,
                        ppp,
                        egui::Color32::from_white_alpha(alpha),
                    );
                }
                self.paint_slot_badge_with_opacity(
                    ui,
                    media_viewport,
                    "B",
                    &b_label,
                    28.0,
                    opacity_b,
                );
            } else {
                let pill_rect = Rect::from_center_size(
                    media_viewport.center(),
                    egui::vec2(
                        260.0_f32.min(media_viewport.width() - 24.0).max(100.0),
                        32.0,
                    ),
                );
                ui.painter().rect_filled(
                    pill_rect,
                    egui::CornerRadius::same(6),
                    egui::Color32::from_black_alpha(185),
                );
                ui.painter().text(
                    pill_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    s.compare_drop_hint,
                    egui::FontId::proportional(12.0),
                    egui::Color32::from_white_alpha(220),
                );
            }
        } else {
            // 2-pane Side-by-Side, 3-pane Inverted Triangle (▽), or 4-pane 2×2 Grid.
            self.compare.dragging_wipe = false;
            let primary_rect = rects[0];
            self.paint_primary_in_slot(ui, ctx, primary_rect, primary_rect, ppp);
            ui.painter().rect_stroke(
                primary_rect,
                egui::CornerRadius::ZERO,
                egui::Stroke::new(1.0_f32, egui::Color32::from_white_alpha(36)),
                egui::StrokeKind::Inside,
            );
            self.paint_slot_badge(ui, primary_rect, "A", &primary_name, 0.0);

            let sec_count = self.compare.secondary_count();
            for i in 0..sec_count {
                let Some(&slot_rect) = rects.get(i + 1) else {
                    break;
                };
                let letter = crate::compare::slot_letter(i + 1);
                if let Some(label) = self.compare.secondary_slots[i]
                    .as_ref()
                    .map(|sl| sl.label.clone())
                {
                    self.paint_secondary_slot(
                        ui,
                        ctx,
                        i,
                        slot_rect,
                        slot_rect,
                        ppp,
                        egui::Color32::WHITE,
                    );
                    ui.painter().rect_stroke(
                        slot_rect,
                        egui::CornerRadius::ZERO,
                        egui::Stroke::new(1.0_f32, egui::Color32::from_white_alpha(36)),
                        egui::StrokeKind::Inside,
                    );
                    self.paint_slot_badge(ui, slot_rect, letter, &label, 0.0);
                } else {
                    self.paint_empty_compare_pane(ui, slot_rect, letter, s.compare_drop_hint);
                }
            }
        }

        // Highlight the exact target pane while dragging files over the window.
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let pointer_pos = live_drop_pointer_pos(ctx);
            let target_pane = self.compare.drop_target_pane(pointer_pos);
            ctx.request_repaint_after(Duration::from_millis(33));
            if let Some(&target_rect) = rects.get(target_pane) {
                let highlight = egui::Color32::from_rgb(0xFF, 0xD1, 0x66);
                ui.painter().rect_filled(
                    target_rect,
                    egui::CornerRadius::ZERO,
                    egui::Color32::from_rgba_unmultiplied(0xFF, 0xD1, 0x66, 28),
                );
                ui.painter().rect_stroke(
                    target_rect.shrink(1.5),
                    egui::CornerRadius::same(4),
                    egui::Stroke::new(2.0_f32, highlight),
                    egui::StrokeKind::Inside,
                );
                let letter = crate::compare::slot_letter(target_pane);
                let banner = format!("[{letter}] {}", s.compare_drop_replace);
                let banner_rect = Rect::from_center_size(
                    target_rect.center(),
                    egui::vec2(220.0_f32.min(target_rect.width() - 16.0).max(80.0), 30.0),
                );
                ui.painter().rect_filled(
                    banner_rect,
                    egui::CornerRadius::same(6),
                    egui::Color32::from_black_alpha(205),
                );
                ui.painter().text(
                    banner_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    banner,
                    egui::FontId::proportional(12.0),
                    highlight,
                );
            }
        }
    }

    fn paint_empty_compare_pane(&self, ui: &mut Ui, rect: Rect, letter: &str, hint: &str) {
        ui.painter().rect_stroke(
            rect.shrink(2.0),
            egui::CornerRadius::same(4),
            egui::Stroke::new(1.0_f32, egui::Color32::from_white_alpha(48)),
            egui::StrokeKind::Inside,
        );
        self.paint_slot_badge(ui, rect, letter, "—", 0.0);
        ui.painter().with_clip_rect(rect).text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            hint,
            egui::FontId::proportional(12.5),
            egui::Color32::from_white_alpha(180),
        );
    }

    /// Paints slot A (primary media) inside `slot_viewport` clipped to `clip_rect`.
    fn paint_primary_in_slot(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        slot_viewport: Rect,
        clip_rect: Rect,
        ppp: f32,
    ) {
        if let Some(frame) = self.current_stream_frame.as_ref() {
            if frame.width > 0 && frame.height > 0 {
                let effective_scale = canvas::effective_display_scale(
                    slot_viewport,
                    (frame.width, frame.height),
                    self.state.zoom,
                    self.state.fit_to_window,
                    ppp,
                );
                let pixel_blend = match self.state.config.scale_filter {
                    ScaleFilterMode::Smooth => 0.0,
                    ScaleFilterMode::Nearest => 1.0,
                    ScaleFilterMode::AutoNearestAbove200 => {
                        canvas::auto_pixel_blend(effective_scale)
                    }
                };
                let raw_rect = canvas::image_rect(
                    slot_viewport,
                    frame.width,
                    frame.height,
                    self.state.zoom,
                    self.state.pan,
                    self.state.fit_to_window,
                );
                let rect = canvas::snap_rect_to_physical_pixels(
                    raw_rect,
                    ppp,
                    (frame.width, frame.height),
                );
                if frame.is_yuv_planar() && self.wgpu_render_state.is_some() {
                    let color = self
                        .stream
                        .as_ref()
                        .map(|s| *s.color_info())
                        .unwrap_or_else(|| {
                            VideoColorInfo::resolve_for_dimensions(frame.width, frame.height)
                        });
                    let active_upscaler =
                        if self.state.config.advanced_video_player && !self.upscaler_bypass {
                            self.state.config.video_upscaler
                        } else {
                            VideoUpscalerMode::Off
                        };
                    crate::video_wgpu::paint_nv12_frame_in_slot(
                        ui.painter(),
                        0,
                        Arc::clone(frame),
                        color,
                        rect,
                        clip_rect,
                        pixel_blend,
                        effective_scale,
                        active_upscaler,
                    );
                    return;
                }
                let pix_fmt = self.stream.as_ref().map(|s| s.info().pixel_format.as_str());
                let fallback_color = self
                    .stream
                    .as_ref()
                    .map(|s| *s.color_info())
                    .unwrap_or_else(|| {
                        VideoColorInfo::resolve_for_dimensions(frame.width, frame.height)
                    });
                let needs_update = self.texture_dirty
                    || self
                        .image_texture
                        .as_ref()
                        .is_none_or(|h| h.size() != [frame.width as usize, frame.height as usize]);
                if needs_update {
                    let color_img = if frame.is_yuv_planar() {
                        decoded_frame_to_pixel_buffer(frame, &fallback_color)
                            .map(|b| {
                                egui::ColorImage::from_rgba_premultiplied(
                                    [frame.width as usize, frame.height as usize],
                                    &b.rgba8,
                                )
                            })
                            .unwrap_or_else(|_| video_frame_color_image(frame, pix_fmt))
                    } else {
                        video_frame_color_image(frame, pix_fmt)
                    };
                    let handle = ctx.load_texture(
                        "compare-primary-video",
                        egui::ImageData::Color(Arc::new(color_img)),
                        canvas::texture_options(self.state.config.scale_filter, self.state.zoom),
                    );
                    self.image_texture = Some(handle);
                    self.texture_dirty = false;
                }
                if let Some(tex) = self.image_texture.as_ref() {
                    ui.painter().with_clip_rect(clip_rect).image(
                        tex.id(),
                        rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        egui::Color32::WHITE,
                    );
                }
                return;
            }
        }

        // Primary still / PSD image.
        if let Some(image) = self.state.current_image.as_ref() {
            let width = image.buffer.width;
            let height = image.buffer.height;
            if width == 0 || height == 0 {
                return;
            }
            let effective_scale = canvas::effective_display_scale(
                slot_viewport,
                (width, height),
                self.state.zoom,
                self.state.fit_to_window,
                ppp,
            );
            let pixel_blend = match self.state.config.scale_filter {
                ScaleFilterMode::Smooth => 0.0,
                ScaleFilterMode::Nearest => 1.0,
                ScaleFilterMode::AutoNearestAbove200 => canvas::auto_pixel_blend(effective_scale),
            };
            let raw_rect = canvas::image_rect(
                slot_viewport,
                width,
                height,
                self.state.zoom,
                self.state.pan,
                self.state.fit_to_window,
            );
            let rect = canvas::snap_rect_to_physical_pixels(raw_rect, ppp, (width, height));
            if let Some(render_state) = self.wgpu_render_state.clone() {
                if let Some(info) =
                    crate::still_wgpu::uploaded_still_info(&render_state, width, height)
                {
                    let shader_scale = info.shader_effective_scale(effective_scale);
                    crate::still_wgpu::paint_still_image(
                        ui.painter(),
                        rect,
                        clip_rect,
                        pixel_blend,
                        shader_scale,
                    );
                    return;
                }
            }
            if image.has_cpu_pixels() {
                let needs_update = self.texture_dirty
                    || self
                        .image_texture
                        .as_ref()
                        .is_none_or(|h| h.size() != [width as usize, height as usize]);
                if needs_update {
                    let color = egui::ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &image.buffer.rgba8,
                    );
                    let handle = ctx.load_texture(
                        "compare-primary-still",
                        egui::ImageData::Color(Arc::new(color)),
                        canvas::texture_options(self.state.config.scale_filter, self.state.zoom),
                    );
                    self.image_texture = Some(handle);
                    self.texture_dirty = false;
                }
            }
            if let Some(tex) = self.image_texture.as_ref() {
                ui.painter().with_clip_rect(clip_rect).image(
                    tex.id(),
                    rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
            }
        }
    }

    /// Paints secondary compare slot `index` (B/C/D) inside `slot_viewport`
    /// clipped to `clip_rect`, sharing the synchronized zoom and pan.
    /// When `tint` is semi-transparent (Overlay mode), uses the RGBA texture
    /// path so alpha blending works uniformly for both videos and stills.
    #[allow(clippy::too_many_arguments)]
    fn paint_secondary_slot(
        &mut self,
        ui: &mut Ui,
        ctx: &Context,
        index: usize,
        slot_viewport: Rect,
        clip_rect: Rect,
        ppp: f32,
        tint: egui::Color32,
    ) {
        let has_wgpu = self.wgpu_render_state.is_some();
        let zoom = self.state.zoom;
        let pan = self.state.pan;
        let fit = self.state.fit_to_window;
        let scale_filter = self.state.config.scale_filter;
        let Some(slot) = self
            .compare
            .secondary_slots
            .get_mut(index)
            .and_then(Option::as_mut)
        else {
            return;
        };
        if let Some(err) = slot.error.as_deref() {
            ui.painter().with_clip_rect(clip_rect).text(
                slot_viewport.center(),
                egui::Align2::CENTER_CENTER,
                err,
                egui::FontId::proportional(12.0),
                egui::Color32::from_rgb(0xFF, 0x7A, 0x7A),
            );
            return;
        }
        if slot.loading {
            ui.painter().with_clip_rect(clip_rect).text(
                slot_viewport.center(),
                egui::Align2::CENTER_CENTER,
                "Loading...",
                egui::FontId::proportional(12.5),
                egui::Color32::from_white_alpha(180),
            );
            return;
        }

        if let Some(frame) = slot.current_frame.as_ref() {
            if frame.width > 0 && frame.height > 0 {
                let effective_scale = canvas::effective_display_scale(
                    slot_viewport,
                    (frame.width, frame.height),
                    zoom,
                    fit,
                    ppp,
                );
                let pixel_blend = match scale_filter {
                    ScaleFilterMode::Smooth => 0.0,
                    ScaleFilterMode::Nearest => 1.0,
                    ScaleFilterMode::AutoNearestAbove200 => {
                        canvas::auto_pixel_blend(effective_scale)
                    }
                };
                let raw_rect =
                    canvas::image_rect(slot_viewport, frame.width, frame.height, zoom, pan, fit);
                let rect = canvas::snap_rect_to_physical_pixels(
                    raw_rect,
                    ppp,
                    (frame.width, frame.height),
                );
                if frame.is_yuv_planar() && has_wgpu && tint == egui::Color32::WHITE {
                    let color = slot
                        .stream
                        .as_ref()
                        .map(|s| *s.color_info())
                        .unwrap_or_else(|| {
                            VideoColorInfo::resolve_for_dimensions(frame.width, frame.height)
                        });
                    let active_upscaler =
                        if self.state.config.advanced_video_player && !self.upscaler_bypass {
                            self.state.config.video_upscaler
                        } else {
                            VideoUpscalerMode::Off
                        };
                    crate::video_wgpu::paint_nv12_frame_in_slot(
                        ui.painter(),
                        slot.slot_id,
                        Arc::clone(frame),
                        color,
                        rect,
                        clip_rect,
                        pixel_blend,
                        effective_scale,
                        active_upscaler,
                    );
                    return;
                }
                let pix_fmt = slot.stream.as_ref().map(|s| s.info().pixel_format.as_str());
                let fallback_color = slot
                    .stream
                    .as_ref()
                    .map(|s| *s.color_info())
                    .unwrap_or_else(|| {
                        VideoColorInfo::resolve_for_dimensions(frame.width, frame.height)
                    });
                if slot.texture_dirty || slot.texture.is_none() {
                    let color_img = if frame.is_yuv_planar() {
                        decoded_frame_to_pixel_buffer(frame, &fallback_color)
                            .map(|b| {
                                egui::ColorImage::from_rgba_premultiplied(
                                    [frame.width as usize, frame.height as usize],
                                    &b.rgba8,
                                )
                            })
                            .unwrap_or_else(|_| video_frame_color_image(frame, pix_fmt))
                    } else {
                        video_frame_color_image(frame, pix_fmt)
                    };
                    let tex_name = format!("compare-slot-{}", slot.slot_id);
                    let options = canvas::texture_options(scale_filter, zoom);
                    let handle = match slot.texture.take() {
                        Some(mut h)
                            if h.size() == [frame.width as usize, frame.height as usize] =>
                        {
                            h.set(egui::ImageData::Color(Arc::new(color_img)), options);
                            h
                        }
                        _ => ctx.load_texture(
                            tex_name,
                            egui::ImageData::Color(Arc::new(color_img)),
                            options,
                        ),
                    };
                    slot.texture = Some(handle);
                    slot.texture_dirty = false;
                }
                if let Some(tex) = slot.texture.as_ref() {
                    ui.painter().with_clip_rect(clip_rect).image(
                        tex.id(),
                        rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        tint,
                    );
                }
                return;
            }
        }

        if let Some(image) = slot.image.as_ref() {
            let width = image.buffer.width;
            let height = image.buffer.height;
            if width == 0 || height == 0 {
                return;
            }
            if (slot.texture_dirty || slot.texture.is_none()) && image.has_cpu_pixels() {
                let color = egui::ColorImage::from_rgba_unmultiplied(
                    [width as usize, height as usize],
                    &image.buffer.rgba8,
                );
                let tex_name = format!("compare-slot-still-{}", slot.slot_id);
                let handle = ctx.load_texture(
                    tex_name,
                    egui::ImageData::Color(Arc::new(color)),
                    canvas::texture_options(scale_filter, zoom),
                );
                slot.texture = Some(handle);
                slot.texture_dirty = false;
            }
            if let Some(tex) = slot.texture.as_ref() {
                let raw_rect = canvas::image_rect(slot_viewport, width, height, zoom, pan, fit);
                let rect = canvas::snap_rect_to_physical_pixels(raw_rect, ppp, (width, height));
                ui.painter().with_clip_rect(clip_rect).image(
                    tex.id(),
                    rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    tint,
                );
            }
        }
    }

    /// Draws a sleek corner badge (`A`/`B`/`C`/`D` + filename) inside a compare tile.
    fn paint_slot_badge(
        &self,
        ui: &mut Ui,
        tile_rect: Rect,
        letter: &str,
        filename: &str,
        y_offset: f32,
    ) {
        self.paint_slot_badge_with_opacity(ui, tile_rect, letter, filename, y_offset, 1.0);
    }

    /// Draws a corner badge scaled by `opacity` (`0.0` hides the badge completely,
    /// `0.0 < opacity <= 1.0` modulates visibility so active media stands out).
    fn paint_slot_badge_with_opacity(
        &self,
        ui: &mut Ui,
        tile_rect: Rect,
        letter: &str,
        filename: &str,
        y_offset: f32,
        opacity: f32,
    ) {
        let opacity = opacity.clamp(0.0, 1.0);
        if opacity <= 0.005 || tile_rect.width() < 60.0 || tile_rect.height() < 32.0 {
            return;
        }
        let vis = 0.22 + 0.78 * opacity;
        let bg_alpha = (180.0 * vis).round().clamp(0.0, 255.0) as u8;
        let letter_alpha = (255.0 * vis).round().clamp(0.0, 255.0) as u8;
        let text_alpha = (230.0 * vis).round().clamp(0.0, 255.0) as u8;
        let badge_pos = Pos2::new(tile_rect.min.x + 8.0, tile_rect.min.y + 8.0 + y_offset);
        let max_text_w = (tile_rect.width() - 48.0).clamp(40.0, 220.0);
        let child_rect = Rect::from_min_size(badge_pos, egui::vec2(max_text_w + 32.0, 24.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(child_rect), |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(bg_alpha))
                .corner_radius(egui::CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(6, 3))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        ui.label(egui::RichText::new(letter).strong().size(11.0).color(
                            egui::Color32::from_rgba_unmultiplied(0xFF, 0xD1, 0x66, letter_alpha),
                        ));
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(filename)
                                    .size(11.0)
                                    .color(egui::Color32::from_white_alpha(text_alpha)),
                            )
                            .truncate(),
                        );
                    });
                });
        });
    }
}

/// Decodes a still image (standard formats, PSD, or CLIP) off the UI thread
/// for Compare Mode slots or Onion Skin overlays.
fn decode_still_for_overlay(path: &Path) -> std::result::Result<DecodedImage, String> {
    if is_layered_image_path(path) {
        let is_clip = is_clip_path(path);
        let source_format = if is_clip { "clip" } else { "psd" };
        let (buffer, file_size) = if is_clip {
            read_clip_preview_file(path).map_err(|e| e.to_string())?
        } else {
            read_psd_composite_with_size(path).map_err(|e| e.to_string())?
        };
        Ok(layered_decoded_image_with_file_size(
            buffer,
            file_size,
            source_format,
        ))
    } else {
        decode_file(path).map_err(|e| e.to_string())
    }
}

impl eframe::App for StudioViewer {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        let system_dark = matches!(ctx.system_theme(), Some(egui::Theme::Dark));
        let tokens = theme::apply_studio_style_cached(
            ctx,
            self.state.config.theme,
            system_dark,
            &mut self.style_key,
        );
        if !self.update_startup_checked {
            self.update_startup_checked = true;
            if self.state.config.auto_check_updates
                && crate::updater::effective_repo(self.state.config.update_repo.as_deref())
                    .is_some()
            {
                self.start_update_check(ctx, false);
            }
        }
        self.drain_ui_messages(ctx);
        let toggle_checker_shortcut = !ctx.wants_keyboard_input()
            && ctx
                .input(|i| i.modifiers.command && i.modifiers.shift && i.key_pressed(egui::Key::X));
        if toggle_checker_shortcut {
            self.toggle_checker_mode(ctx);
        }
        if self.state.checker_mode {
            let s = crate::i18n::strings(self.state.config.language);
            self.update_checker_mode(ctx, &tokens, s);
            return;
        }
        if let Some(path) = external_bridge::platform::take_pending_open_files()
            .into_iter()
            .rfind(|p| !p.is_dir())
        {
            self.open_image(ctx, path);
        }
        self.sync_scrub_thumbnail_session();
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        if minimized && !self.was_minimized {
            if self.video.is_playing() {
                self.video.pause();
                self.stop_video_audio();
                self.paused_by_minimize = true;
            }
            // Trim background caches on minimize so other apps keep RAM.
            self.loader.retain_only(self.state.current_path.as_deref());
            self.mip_cache.clear();
            self.mip_cache.shrink_to_fit();
            self.nearest_blend_texture = None;
            self.thumb_cache.clear();
            if let Some(stream) = self.stream.as_ref() {
                stream.trim_idle_buffers();
            }
            for slot in self.compare.secondary_slots.iter().flatten() {
                if let Some(stream) = slot.stream.as_ref() {
                    stream.trim_idle_buffers();
                }
            }
            if let Some(render_state) = self.wgpu_render_state.as_ref() {
                let tuning = self.effective_hardware_profile.tuning();
                crate::still_wgpu::downgrade_still_to_tier1(
                    render_state,
                    tuning.still_tier1_max_dim,
                    tuning.still_gpu_max_mip_levels,
                );
            }
        } else if !minimized && self.was_minimized && self.paused_by_minimize {
            self.paused_by_minimize = false;
            if self.video.active && !self.video.is_playing() {
                self.video.play(Instant::now());
                self.sync_video_audio_from_current_frame();
            }
        }
        self.was_minimized = minimized;
        let now = Instant::now();
        if !minimized {
            self.tick_video_playback(now);
            // After 30 seconds of inactivity (and no active video playback),
            // drop prefetched neighbor images and idle video scratch buffers
            // while keeping the active image/frame intact.
            let idle_for = now.saturating_duration_since(self.state.last_pointer_activity);
            if idle_for >= Duration::from_secs(30) {
                if !self.idle_cache_trimmed && !self.video.is_playing() {
                    self.loader.retain_only(self.state.current_path.as_deref());
                    if self.image_texture_mip_level == 0 {
                        self.mip_cache.clear();
                        self.mip_cache.shrink_to_fit();
                    }
                    if let Some(stream) = self.stream.as_ref() {
                        stream.trim_idle_buffers();
                    }
                    self.thumb_cache.clear();
                    self.idle_cache_trimmed = true;
                }
            } else {
                self.idle_cache_trimmed = false;
            }
        }
        self.handle_hotkeys(ctx);
        self.handle_dropped_files(ctx);
        let fullscreen = self.state.is_fullscreen;
        self.update_fullscreen_chrome(ctx);
        let s = crate::i18n::strings(self.state.config.language);
        // Windowed registration order: top bar -> optional pen sub-toolbar ->
        // optional video bottom bar -> right inspector -> CentralPanel.
        // In fullscreen, measured outer rects drive exact inspector offsets.
        let psd_active = self.psd.document.is_some()
            || self.psd.stage2_loading
            || self
                .state
                .current_path
                .as_deref()
                .is_some_and(is_layered_image_path);
        let inspector_open =
            (self.state.show_layer_panel && psd_active) || self.state.show_details_drawer;
        // In windowed mode, lay out the docked right inspector FIRST so we get
        // its exact measured outer width (including borders/margins) and snap
        // all floating islands strictly to its left edge with zero overlap.
        // Fixed minimum width for the left file island ("開く" + truncated name +
        // folder badge) so MinInnerSize and inspector max-width never oscillate.
        const MIN_LEFT_ISLAND_W: f32 = 188.0;
        let mut right_reserve = 0.0_f32;
        if !fullscreen && inspector_open {
            let details = self.build_details_data();
            let dynamic_inspector_max = if self.last_top_right_width > 0.0 {
                let min_top_bar_w = MIN_LEFT_ISLAND_W + self.last_top_right_width + 36.0;
                (ctx.screen_rect().width() - min_top_bar_w).clamp(
                    theme::StudioTokens::INSPECTOR_MIN_WIDTH,
                    theme::StudioTokens::INSPECTOR_MAX_WIDTH,
                )
            } else {
                theme::StudioTokens::INSPECTOR_MAX_WIDTH
            };
            let (tab_click, actions, outer_w) = crate::panels::show_unified_inspector(
                ctx,
                &mut self.psd,
                self.state.show_layer_panel,
                &details,
                s,
                &tokens,
                crate::panels::UnifiedInspectorLayout {
                    docked: true,
                    top_offset: 0.0,
                    bottom_offset: 0.0,
                    max_width: dynamic_inspector_max,
                },
            );
            right_reserve = outer_w;
            if let Some(is_layers) = tab_click {
                self.state.show_layer_panel = is_layers;
                self.state.show_details_drawer = !is_layers;
                if is_layers {
                    self.ensure_psd_stage2(ctx);
                }
                self.state.note_activity(Instant::now());
            }
            for action in actions {
                self.handle_layer_action(ctx, action);
            }
        }
        {
            let (toggle_panel, toggle_enable) = ctx.input(|i| {
                let alt_h = i.modifiers.alt && !i.modifiers.ctrl && i.key_pressed(egui::Key::H);
                (alt_h && !i.modifiers.shift, alt_h && i.modifiers.shift)
            });
            if toggle_panel {
                self.hdr_dtm_panel_open = !self.hdr_dtm_panel_open;
            }
            if toggle_enable {
                let is_sdr_video = self.stream.as_ref().is_some_and(|s| {
                    matches!(
                        s.color_info().transfer,
                        TransferFunc::Srgb | TransferFunc::Linear
                    )
                });
                #[cfg(feature = "experimental-dynamic-hdr")]
                if is_sdr_video {
                    self.exp_dynamic_hdr.enabled = !self.exp_dynamic_hdr.enabled;
                } else {
                    self.state.config.hdr10_dtm.enabled = !self.state.config.hdr10_dtm.enabled;
                    self.persist_shortcuts_only(ctx);
                }
                #[cfg(not(feature = "experimental-dynamic-hdr"))]
                {
                    let _ = is_sdr_video;
                    self.state.config.hdr10_dtm.enabled = !self.state.config.hdr10_dtm.enabled;
                    self.persist_shortcuts_only(ctx);
                }
            }
            if self.hdr_dtm_panel_open {
                let dtm_stats = self
                    .hdr_presenter
                    .as_ref()
                    .map(WindowsHdrPresenter::hdr10_dtm_stats)
                    .unwrap_or_default();
                let mut dtm_persist = false;
                #[cfg(feature = "experimental-dynamic-hdr")]
                let (exp_stats, ai_status) = (
                    self.hdr_presenter
                        .as_ref()
                        .map(|h| h.exp_dynamic_hdr_stats())
                        .unwrap_or_default(),
                    self.hdr_presenter
                        .as_ref()
                        .map(|h| h.exp_ai_hdr_status())
                        .unwrap_or_default(),
                );
                #[cfg(feature = "experimental-dynamic-hdr")]
                let mut pick_ai_model = false;
                #[cfg(feature = "experimental-dynamic-hdr")]
                let mut unload_ai_model = false;
                let dtm_resp = egui::SidePanel::right("hdr_dtm_panel")
                    .resizable(false)
                    .default_width(288.0)
                    .show(ctx, |ui| {
                        ui.horizontal(|ui| {
                            ui.heading("HDR10 Dynamic Tone Mapping");
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if ui.small_button("×").clicked() {
                                        self.hdr_dtm_panel_open = false;
                                    }
                                },
                            );
                        });
                        ui.label(
                            egui::RichText::new("Alt+H: パネル / Alt+Shift+H: ON-OFF切替")
                                .small()
                                .color(tokens.text_muted),
                        );
                        ui.separator();
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            if ui
                                .checkbox(
                                    &mut self.state.config.hdr10_dtm.enabled,
                                    "HDR10 / HLG DTM を有効化",
                                )
                                .changed()
                            {
                                dtm_persist = true;
                            }
                            if ui
                                .checkbox(
                                    &mut self.state.config.hdr10_dtm.respect_hdr10_plus,
                                    "HDR10+ 動的メタデータを優先",
                                )
                                .changed()
                            {
                                dtm_persist = true;
                            }
                            ui.add_space(4.0);
                            ui.group(|ui| {
                                if dtm_stats.active {
                                    let status_text = if dtm_stats.scene_cut_detected {
                                        "状態: 稼働中 (シーンカット検出)"
                                    } else {
                                        "状態: 稼働中 (4K HLSL)"
                                    };
                                    ui.colored_label(tokens.accent, status_text);
                                    ui.label(format!(
                                        "Scene APL: {:.1} nit  |  P99: {:.0} nit",
                                        dtm_stats.scene_apl_nits, dtm_stats.scene_p99_nits
                                    ));
                                    ui.label(format!(
                                        "Scene Peak: {:.0} nit",
                                        dtm_stats.scene_peak_nits
                                    ));
                                    ui.label(format!(
                                        "Target → Display: {:.0} → {:.0} nit",
                                        dtm_stats.effective_target_peak_nits,
                                        dtm_stats.effective_display_max_nits
                                    ));
                                } else {
                                    ui.label(
                                        egui::RichText::new(
                                            "状態: 待機中 (HDR10 / HLG 再生時に適用)",
                                        )
                                        .color(tokens.text_muted),
                                    );
                                    if dtm_stats.effective_display_max_nits > 0.0 {
                                        ui.label(format!(
                                            "Display Max: {:.0} nit",
                                            dtm_stats.effective_display_max_nits
                                        ));
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("Cinema (標準)").clicked() {
                                    self.state.config.hdr10_dtm.strength = 0.70;
                                    self.state.config.hdr10_dtm.midtone_lift = 0.0;
                                    self.state.config.hdr10_dtm.shadow_tighten = 0.0;
                                    dtm_persist = true;
                                }
                                if ui.button("Reference (控えめ)").clicked() {
                                    self.state.config.hdr10_dtm.strength = 0.45;
                                    self.state.config.hdr10_dtm.midtone_lift = 0.0;
                                    self.state.config.hdr10_dtm.shadow_tighten = 0.0;
                                    dtm_persist = true;
                                }
                                if ui.button("Bright Room").clicked() {
                                    self.state.config.hdr10_dtm.strength = 0.80;
                                    self.state.config.hdr10_dtm.midtone_lift = 0.50;
                                    self.state.config.hdr10_dtm.shadow_tighten = 0.15;
                                    dtm_persist = true;
                                }
                            });
                            ui.add_space(6.0);
                            let s1 = ui.add(
                                egui::Slider::new(
                                    &mut self.state.config.hdr10_dtm.strength,
                                    0.0..=1.0,
                                )
                                .text("適用度 (Strength)"),
                            );
                            let s2 = ui.add(
                                egui::Slider::new(
                                    &mut self.state.config.hdr10_dtm.midtone_lift,
                                    0.0..=1.0,
                                )
                                .text("中間調リフト (APL連動)"),
                            );
                            let s3 = ui.add(
                                egui::Slider::new(
                                    &mut self.state.config.hdr10_dtm.shadow_tighten,
                                    0.0..=1.0,
                                )
                                .text("暗部締まり (<10nit保護)"),
                            );
                            let s4 = ui.add(
                                egui::Slider::new(
                                    &mut self.state.config.hdr10_dtm.display_max_override_nits,
                                    0.0..=4000.0,
                                )
                                .step_by(50.0)
                                .text("表示ピーク上限 (0=自動)"),
                            );
                            for resp in [s1, s2, s3, s4] {
                                if resp.drag_stopped() || (resp.changed() && !resp.dragged()) {
                                    dtm_persist = true;
                                }
                            }

                            #[cfg(feature = "experimental-dynamic-hdr")]
                            {
                                ui.add_space(10.0);
                                ui.separator();
                                ui.strong("Dynamic HDR (Exp / SDR→HDR)");
                                ui.checkbox(
                                    &mut self.exp_dynamic_hdr.enabled,
                                    "実験的 SDR→HDR を有効化",
                                );
                                ui.add_space(4.0);
                                ui.group(|ui| {
                                    ui.strong("AI SDR→HDR (ONNX / CUDA)");
                                    ui.horizontal(|ui| {
                                        if ui.button("ONNXモデルを選択...").clicked() {
                                            pick_ai_model = true;
                                        }
                                        if (ai_status.ready
                                            || ai_status.loading
                                            || !ai_status.model_name.is_empty())
                                            && ui.button("解除").clicked()
                                        {
                                            unload_ai_model = true;
                                        }
                                    });
                                    if ai_status.loading {
                                        ui.label(format!("読込中: {}...", ai_status.model_name));
                                    } else if ai_status.ready {
                                        ui.label(format!(
                                            "稼働中: {} [{}]",
                                            ai_status.model_name, ai_status.backend
                                        ));
                                        ui.label(format!(
                                            "推論: {:.1} ms  |  Map: {}x{}",
                                            ai_status.infer_ms,
                                            ai_status.map_dims.0,
                                            ai_status.map_dims.1
                                        ));
                                    } else {
                                        ui.label("未選択 (シェーダ単体フォールバック)");
                                    }
                                    if let Some(ref err) = ai_status.error {
                                        ui.colored_label(egui::Color32::LIGHT_RED, err);
                                    }
                                    ui.add(
                                        egui::Slider::new(
                                            &mut self.exp_dynamic_hdr.ai_strength,
                                            0.0..=1.8,
                                        )
                                        .text("AI ハイライト伸び"),
                                    );
                                    ui.add(
                                        egui::Slider::new(
                                            &mut self.exp_dynamic_hdr.ai_shadow_tighten,
                                            0.0..=1.0,
                                        )
                                        .text("AI 暗部引き締め (0=元維持)"),
                                    );
                                    ui.add(
                                        egui::Slider::new(
                                            &mut self.exp_dynamic_hdr.ai_color_blend,
                                            0.0..=1.0,
                                        )
                                        .text("AI色ブレンド (0=色相維持)"),
                                    );
                                    ui.add(
                                        egui::Slider::new(
                                            &mut self.exp_dynamic_hdr.ai_infer_width,
                                            256..=1920,
                                        )
                                        .step_by(64.0)
                                        .text("AI推論幅 (px)"),
                                    );
                                });
                                ui.add_space(4.0);
                                ui.group(|ui| {
                                    ui.label(format!(
                                        "Scene Peak (99.9%): {:.0} nit",
                                        exp_stats.scene_peak_nits
                                    ));
                                    ui.label(format!(
                                        "Scene APL: {:.1} nit",
                                        exp_stats.scene_apl_nits
                                    ));
                                    ui.label(format!(
                                        "Display Max: {:.0} nit  |  Headroom: {:.2}x",
                                        exp_stats.effective_display_max_nits,
                                        exp_stats.effective_headroom
                                    ));
                                });
                                ui.add_space(4.0);
                                ui.horizontal_wrapped(|ui| {
                                    if ui.button("Anime HDR").clicked() {
                                        let en = self.exp_dynamic_hdr.enabled;
                                        self.exp_dynamic_hdr = ExpDynamicHdrConfig {
                                            enabled: en,
                                            ..Default::default()
                                        };
                                    }
                                    if ui.button("Punchy").clicked() {
                                        self.exp_dynamic_hdr.paper_white_knee_nits = 180.0;
                                        self.exp_dynamic_hdr.highlight_boost = 1.50;
                                        self.exp_dynamic_hdr.illum_boost = 1.15;
                                        self.exp_dynamic_hdr.paper_suppress = 0.25;
                                        self.exp_dynamic_hdr.shadow_tighten = 0.26;
                                        self.exp_dynamic_hdr.max_headroom_cap = 5.0;
                                        self.exp_dynamic_hdr.boost_curve_power = 1.05;
                                    }
                                    if ui.button("Paper Safe").clicked() {
                                        self.exp_dynamic_hdr.paper_white_knee_nits = 180.0;
                                        self.exp_dynamic_hdr.paper_suppress = 0.85;
                                        self.exp_dynamic_hdr.illum_boost = 0.45;
                                        self.exp_dynamic_hdr.highlight_boost = 1.15;
                                        self.exp_dynamic_hdr.shadow_tighten = 0.14;
                                        self.exp_dynamic_hdr.max_headroom_cap = 3.2;
                                        self.exp_dynamic_hdr.boost_curve_power = 1.5;
                                    }
                                });
                                ui.add_space(4.0);
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.display_max_override_nits,
                                        0.0..=2000.0,
                                    )
                                    .step_by(50.0)
                                    .text("Peak目標 (0=自動)"),
                                );
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.paper_white_knee_nits,
                                        100.0..=300.0,
                                    )
                                    .step_by(5.0)
                                    .text("Paper White Knee"),
                                );
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.highlight_boost,
                                        0.0..=2.0,
                                    )
                                    .text("光源・鏡面ブースト"),
                                );
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.illum_boost,
                                        0.0..=1.5,
                                    )
                                    .text("強照度エリア伸び"),
                                );
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.paper_suppress,
                                        0.0..=1.0,
                                    )
                                    .text("紙の白ブレーキ"),
                                );
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.shadow_tighten,
                                        0.0..=0.45,
                                    )
                                    .text("暗部引き締め"),
                                );
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.sdr_gamma,
                                        1.80..=2.60,
                                    )
                                    .step_by(0.05)
                                    .text("SDR ガンマ (2.2=標準)"),
                                );
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.max_headroom_cap,
                                        1.0..=6.0,
                                    )
                                    .text("最大倍率上限"),
                                );
                                ui.add(
                                    egui::Slider::new(
                                        &mut self.exp_dynamic_hdr.boost_curve_power,
                                        0.5..=3.0,
                                    )
                                    .text("ハイライト集中度(p)"),
                                );
                            }
                        });
                    });
                right_reserve += dtm_resp.response.rect.width();
                if dtm_persist {
                    self.persist_shortcuts_only(ctx);
                }
                #[cfg(feature = "experimental-dynamic-hdr")]
                if pick_ai_model {
                    if let Some(path) = rfd::FileDialog::new()
                        .add_filter("ONNX Model", &["onnx"])
                        .pick_file()
                    {
                        if let Some(h) = self.hdr_presenter.as_mut() {
                            h.load_exp_ai_model(&path);
                        }
                        self.exp_dynamic_hdr.enabled = true;
                    }
                }
                #[cfg(feature = "experimental-dynamic-hdr")]
                if unload_ai_model {
                    if let Some(h) = self.hdr_presenter.as_mut() {
                        h.unload_exp_ai_model();
                    }
                }
            }
        }
        let mut fs_top_edge = 0.0_f32;
        let mut fs_bottom_edge = 0.0_f32;
        let mut scrub_hover: Option<ScrubHover> = None;
        // Always clear `pointer_over_chrome` each frame after `update_fullscreen_chrome`
        // so hiding fullscreen chrome right after hovering a bar never leaves
        // `pointer_blocked` stuck at `true` on the canvas.
        self.pointer_over_chrome = false;
        if !fullscreen || self.fullscreen_chrome_visible {
            let (top_y, _left_w, right_w) = self.show_chrome(ctx, &tokens, right_reserve);
            fs_top_edge = top_y;
            if right_w > 0.0 {
                self.last_top_right_width = right_w;
            }
            // Dynamically clamp OS window minimum width so the left and right
            // floating islands never collide even with the inspector open.
            if !fullscreen && right_w > 0.0 {
                let required_min_w = (MIN_LEFT_ISLAND_W + right_w + 36.0 + right_reserve)
                    .ceil()
                    .max(640.0);
                if (required_min_w - self.last_min_inner_width).abs() > 2.0 {
                    self.last_min_inner_width = required_min_w;
                    ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                        required_min_w,
                        400.0,
                    )));
                    // If opening the inspector made the current window narrower
                    // than required_min_w, expand the window once to fit cleanly.
                    let screen = ctx.screen_rect();
                    if (inspector_open || self.hdr_dtm_panel_open)
                        && screen.width() + 2.0 < required_min_w
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                            required_min_w,
                            screen.height().max(400.0),
                        )));
                    }
                }
            }
            if self.state.show_annotation_bar {
                if !ctx.input(|i| i.pointer.primary_down()) {
                    self.text_size_slider_undo_armed = true;
                }
                let annotated_count = if self.video.active {
                    self.annotated_frame_indices().len()
                } else {
                    0
                };
                let (actions, pen_bottom_y, pen_hovered) = crate::panels::show_annotation_bar(
                    ctx,
                    &mut self.annotate,
                    s,
                    &tokens,
                    right_reserve,
                    fs_top_edge,
                    self.video.active,
                    annotated_count,
                );
                if pen_hovered {
                    self.pointer_over_chrome = true;
                }
                fs_top_edge = pen_bottom_y;
                for action in actions {
                    self.handle_annotation_action(ctx, action);
                }
            }
            if self.compare.active {
                let (cmp_bottom_y, cmp_hovered) =
                    self.show_compare_bar(ctx, &tokens, s, right_reserve, fs_top_edge);
                if cmp_hovered {
                    self.pointer_over_chrome = true;
                }
                fs_top_edge = cmp_bottom_y;
            }
            if fs_top_edge > 0.0 {
                self.last_fs_top_edge = fs_top_edge;
            }
            if self.video.active {
                let annotation_ticks: Vec<u64> = self
                    .annotate
                    .doc
                    .items
                    .iter()
                    .map(|item| item.start)
                    .collect();
                let video_badge_owned = self.build_video_status_badge();
                let audio_badge_owned = self.build_audio_status_badge();
                let upscaler_badge_owned = self.build_upscaler_status_badge();
                let data = crate::panels::BottomBarData {
                    video_active: true,
                    video_loading: self.video.loading,
                    annotation_ticks: &annotation_ticks,
                    advanced_video_player: self.state.config.advanced_video_player,
                    audio_tracks: &self.media_tracks.audio_tracks,
                    selected_audio_track: self.selected_audio_track,
                    audio_stereo_downmix: self.state.config.audio_stereo_downmix,
                    audio_bitstream_passthrough: self.state.config.audio_bitstream_passthrough,
                    audio_passthrough_status: self
                        .bitstream_player
                        .as_ref()
                        .map(BitstreamAudioPlayer::active_label),
                    audio_output_spec: self
                        .audio_player
                        .as_ref()
                        .map(VideoAudioPlayer::device_spec),
                    subtitle_tracks: &self.media_tracks.subtitle_tracks,
                    selected_subtitle_track: self.selected_subtitle_track,
                    video_status_badge: video_badge_owned.as_ref().map(|(l, t, a, c)| {
                        crate::panels::StatusBadge {
                            label: l.as_str(),
                            tooltip: t.as_str(),
                            accent: *a,
                            clickable: *c,
                        }
                    }),
                    audio_status_badge: audio_badge_owned.as_ref().map(|(l, t, a, c)| {
                        crate::panels::StatusBadge {
                            label: l.as_str(),
                            tooltip: t.as_str(),
                            accent: *a,
                            clickable: *c,
                        }
                    }),
                    upscaler_status_badge: upscaler_badge_owned.as_ref().map(|(l, t, a, c)| {
                        crate::panels::StatusBadge {
                            label: l.as_str(),
                            tooltip: t.as_str(),
                            accent: *a,
                            clickable: *c,
                        }
                    }),
                    native_hdr_active: self.last_native_hdr_presented,
                };
                let (actions, hovered, bottom_reserve, hover, bar_tooltip) =
                    crate::panels::show_bottom_bar(
                        ctx,
                        &self.video,
                        s,
                        &tokens,
                        &data,
                        right_reserve,
                    );
                if self.hdr_overlay_tooltip != bar_tooltip {
                    self.hdr_overlay_tooltip = bar_tooltip;
                    ctx.request_repaint();
                }
                scrub_hover = hover;
                if hovered {
                    self.pointer_over_chrome = true;
                }
                fs_bottom_edge = bottom_reserve;
                for action in actions {
                    self.handle_video_action(ctx, action);
                }
            } else if self.hdr_overlay_tooltip.is_some() {
                self.hdr_overlay_tooltip = None;
            }
        } else if self.hdr_overlay_tooltip.is_some() {
            self.hdr_overlay_tooltip = None;
        }
        if self.state.video_scrubbing && !ctx.input(|i| i.pointer.any_down()) {
            self.state.video_scrubbing = false;
            self.video.scrubber_dragging = false;
        }
        self.update_scrub_thumbnail(ctx, &tokens, scrub_hover, right_reserve);
        self.show_update_banner(ctx, &tokens, right_reserve, fs_bottom_edge);
        self.show_status_toast(ctx, &tokens);
        // In fullscreen the inspector is a foreground overlay below the top islands.
        let fs_inspector_open =
            (self.state.show_layer_panel && psd_active) || self.state.show_details_drawer;
        if fullscreen && fs_inspector_open {
            let details = self.build_details_data();
            let (tab_click, actions, _) = crate::panels::show_unified_inspector(
                ctx,
                &mut self.psd,
                self.state.show_layer_panel,
                &details,
                s,
                &tokens,
                crate::panels::UnifiedInspectorLayout {
                    docked: false,
                    top_offset: fs_top_edge,
                    bottom_offset: fs_bottom_edge,
                    max_width: theme::StudioTokens::INSPECTOR_MAX_WIDTH,
                },
            );
            if let Some(is_layers) = tab_click {
                self.state.show_layer_panel = is_layers;
                self.state.show_details_drawer = !is_layers;
                if is_layers {
                    self.ensure_psd_stage2(ctx);
                }
                self.fullscreen_chrome_visible = self.state.is_fullscreen;
                self.state.note_activity(Instant::now());
            }
            for action in actions {
                self.handle_layer_action(ctx, action);
            }
        }
        self.show_settings_window(ctx, &tokens);
        self.show_shortcuts_window(ctx, &tokens);
        self.show_ffmpeg_prompt_window(ctx);
        self.show_update_modal(ctx, &tokens);
        self.show_sequence_export_modal(ctx, &tokens);
        let dark = match self.state.config.theme {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => system_dark,
        };
        let canvas_bg = canvas::background_color(self.state.config.transparent_bg, dark);
        let central = egui::CentralPanel::default().frame(egui::Frame::NONE.fill(canvas_bg));
        let mut menu_actions: Vec<ChromeAction> = Vec::new();
        let pointer_over_inline_text = self
            .inline_text_rect
            .zip(ctx.pointer_hover_pos())
            .is_some_and(|(rect, pos)| rect.contains(pos));
        let pointer_blocked = self.pointer_over_chrome
            || pointer_over_inline_text
            || self.compare.dragging_wipe
            || self.state.video_scrubbing
            || self.state.show_settings_modal
            || self.update_modal_open
            || self.sequence_export_modal_open
            || ctx.is_using_pointer();
        let mut canvas_viewport = Rect::NOTHING;
        let response = central.show(ctx, |ui| {
            let full_viewport = ui.max_rect();
            // In windowed mode, frame media cleanly between the floating top
            // islands and bottom video island while keeping the full-bleed
            // canvas background edge-to-edge (zero underlay bars).
            let viewport = if !fullscreen {
                let top_inset = if fs_top_edge > 0.0 {
                    (fs_top_edge - full_viewport.min.y + 8.0).max(0.0)
                } else {
                    0.0
                };
                let bottom_inset = if self.video.active && fs_bottom_edge > 0.0 {
                    (fs_bottom_edge + 8.0).max(0.0)
                } else {
                    0.0
                };
                let min_y = (full_viewport.min.y + top_inset).min(full_viewport.max.y - 40.0);
                let max_y = (full_viewport.max.y - bottom_inset).max(min_y + 40.0);
                egui::Rect::from_min_max(
                    egui::pos2(full_viewport.min.x, min_y),
                    egui::pos2(full_viewport.max.x, max_y),
                )
            } else {
                full_viewport
            };
            let annotation_active =
                self.state.show_annotation_bar && self.annotate.is_tool_active();
            if pointer_blocked {
                self.canvas.cancel_drag();
            } else {
                if annotation_active {
                    self.handle_annotation_input(ui, viewport);
                }
                let input = self.canvas.handle_input_with_annotation(
                    ui,
                    &mut self.state,
                    viewport,
                    annotation_active,
                );
                if input.folder_step != 0 {
                    self.navigate(ctx, input.folder_step);
                }
                // Clicking outside the Layers/Details inspector closes it
                // without accidentally toggling video playback.
                let any_inspector_open =
                    (self.state.show_layer_panel && psd_active) || self.state.show_details_drawer;
                if input.single_click && any_inspector_open && !annotation_active {
                    self.state.show_layer_panel = false;
                    self.state.show_details_drawer = false;
                    self.state.note_activity(Instant::now());
                } else if input.single_click && self.video.active && !annotation_active {
                    // Single click toggles playback only for an active video and
                    // no active annotation tool; a double click toggles
                    // fullscreen and reverts the first click's toggle, so the
                    // playback state survives the gesture.
                    self.toggle_video_play_pause();
                    self.state.note_activity(Instant::now());
                }
                if input.fullscreen {
                    if input.revert_single_click && self.video.active && !annotation_active {
                        self.toggle_video_play_pause();
                    }
                    self.toggle_fullscreen(ctx);
                }
            }
            canvas_viewport = viewport;
            self.paint_canvas(ui, ctx, full_viewport, viewport);
        });
        if canvas_viewport != Rect::NOTHING {
            self.show_inline_text_editor(ctx, &tokens, canvas_viewport);
        }
        // Canvas right-click menu: image copy, file copy, external apps,
        // separator, then fit / 100% / fullscreen.
        let matching_external_apps = self.matching_external_apps();
        let mut launch_preset: Option<ExternalAppPreset> = None;
        response.response.context_menu(|ui| {
            if ui.button(s.copy_image).clicked() {
                menu_actions.push(ChromeAction::CopyImage);
            }
            if ui.button(s.copy_file).clicked() {
                menu_actions.push(ChromeAction::CopyFile);
            }
            if !matching_external_apps.is_empty() && self.state.current_path.is_some() {
                ui.separator();
                for preset in &matching_external_apps {
                    let label = if matches!(self.state.config.language, UiLanguage::Ja) {
                        format!("{} で開く", preset.name)
                    } else {
                        format!("Open with {}", preset.name)
                    };
                    if ui.button(label).clicked() {
                        launch_preset = Some(preset.clone());
                    }
                }
            }
            ui.separator();
            if ui.button(s.fit_context).clicked() {
                menu_actions.push(ChromeAction::Fit);
            }
            if ui.button(s.actual_size_context).clicked() {
                menu_actions.push(ChromeAction::ActualSize);
            }
            if ui.button(s.fullscreen).clicked() {
                menu_actions.push(ChromeAction::Fullscreen);
            }
        });
        if let Some(preset) = launch_preset {
            self.launch_external_app_preset(ctx, preset);
        }
        for action in menu_actions {
            match action {
                ChromeAction::CopyImage => self.copy_image_to_clipboard(ctx),
                ChromeAction::CopyFile => self.copy_files_to_clipboard(ctx),
                ChromeAction::Fit => {
                    self.state.reset_view();
                    self.state.note_activity(Instant::now());
                }
                ChromeAction::ActualSize => {
                    self.state.set_actual_size();
                    self.state.note_activity(Instant::now());
                }
                ChromeAction::Fullscreen => self.toggle_fullscreen(ctx),
            }
        }
        self.update_cursor_auto_hide(ctx);
        self.schedule_chrome_repaint(ctx);
        self.schedule_video_repaint(ctx);
    }
}

/// Returns the live pointer position in egui logical viewport coordinates
/// during an OS file drag-and-drop.
///
/// On Windows, OLE `IDropTarget` does not deliver `WM_MOUSEMOVE` events while
/// dragging files from Explorer, leaving `pointer_hover_pos()` stale or `None`.
/// Querying `GetCursorPos` and subtracting `viewport().inner_rect.min` yields
/// the exact drop tile (A / B / C / D) even in 3-pane and 4-pane layouts.
fn live_drop_pointer_pos(ctx: &Context) -> Option<Pos2> {
    if let Some((px, py)) = external_bridge::platform::cursor_screen_pos() {
        if let Some(inner) = ctx.input(|i| i.viewport().inner_rect) {
            let ppp = ctx.pixels_per_point().max(0.5);
            return Some(Pos2::new(
                px as f32 / ppp - inner.min.x,
                py as f32 / ppp - inner.min.y,
            ));
        }
    }
    ctx.pointer_hover_pos()
        .or_else(|| ctx.input(|i| i.pointer.latest_pos()))
}

/// Computes the clamped mip level and target `(width, height)` for 2x box
/// downsampling in O(1) arithmetic without allocating any pixel buffer.
fn mip_target_dimensions(width: usize, height: usize, desired_mip: usize) -> (usize, usize, usize) {
    let mut w = width;
    let mut h = height;
    let mut actual = 0;
    while actual < desired_mip && (w > 2 || h > 2) {
        w = (w / 2).max(1);
        h = (h / 2).max(1);
        actual += 1;
    }
    (actual, w, h)
}

/// Formats the current system time as `YYYYMMDD_HHMMSS` (UTC) without
/// external date/time dependencies.
fn screenshot_timestamp_compact() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let min = (rem % 3_600) / 60;
    let sec = rem % 60;
    // Howard Hinnant's civil-from-days algorithm.
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}_{hour:02}{min:02}{sec:02}")
}

/// Formats the current date as `YYYY-MM-DD` (UTC) for once-per-day update
/// notification throttling without external date/time dependencies.
fn today_date_ymd() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn localized_command_label<'a>(id: &str, fallback: &'a str, is_ja: bool) -> &'a str {
    if !is_ja {
        return fallback;
    }
    match id {
        "mpc-be.play_pause" => "再生 / 一時停止",
        "mpc-be.step_forward" => "1フレーム進む",
        "mpc-be.step_back" => "1フレーム戻る",
        "mpc-be.seek_forward" => "早送り / 次のファイル",
        "mpc-be.seek_back" => "巻き戻し / 前のファイル",
        "mpc-be.speed_up" => "再生速度を上げる",
        "mpc-be.speed_down" => "再生速度を下げる",
        "mpc-be.speed_reset" => "再生速度をリセット",
        "mpc-be.next_file" => "次のファイル",
        "mpc-be.prev_file" => "前のファイル",
        "mpc-be.volume_up" => "音量を上げる",
        "mpc-be.volume_down" => "音量を下げる",
        "mpc-be.mute" => "ミュート切替",
        "mpc-be.fullscreen" => "フルスクリーン切替",
        "mpc-be.interpolation_toggle" => "拡大補間切替 (自動 / スムーズ / ニアレスト)",
        "mpc-be.details_panel" => "詳細パネル切替",
        "mpc-be.layers_panel" => "レイヤーパネル切替",
        "mpc-be.zoom_fit" => "画面に合わせる",
        "mpc-be.zoom_actual" => "等倍表示 (100%)",
        "mpc-be.pen_tool" => "ペン / ブラシツール",
        "mpc-be.eraser_tool" => "消しゴムツール",
        "mpc-be.text_tool" => "テキストツール",
        "mpc-be.brush_smaller" => "ブラシサイズを小さく",
        "mpc-be.brush_larger" => "ブラシサイズを大きく",
        "mpc-be.toggle_annotations" => "注釈の表示 / 非表示",
        "mpc-be.undo" => "元に戻す (Undo)",
        "mpc-be.redo" => "やり直す (Redo)",
        "mpc-be.export_psd" => "PSD書き出し (名前を付けて保存)",
        "mpc-be.export_png" => "PNG書き出し (名前を付けて保存)",
        "mpc-be.quick_screenshot" => "クイックスクリーンショット (PNG)",
        "mpc-be.external_app" => "外部アプリで開く",
        "mpc-be.copy_image" => "画像をクリップボードにコピー",
        "mpc-be.copy_files" => "ファイルパスをコピー",
        _ => fallback,
    }
}

/// Renders lightweight Markdown release notes cleanly inside the update modal
/// without raw `###` / `**` syntax clutter.
fn render_release_notes(ui: &mut egui::Ui, notes: &str, tokens: &theme::StudioTokens) {
    let mut first_block = true;
    for raw_line in notes.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if !first_block {
                ui.add_space(4.0);
            }
            continue;
        }
        if line.starts_with("**Full Changelog**:") || line.starts_with("Full Changelog:") {
            continue;
        }
        if let Some(heading) = line
            .strip_prefix("#### ")
            .or_else(|| line.strip_prefix("### "))
            .or_else(|| line.strip_prefix("## "))
            .or_else(|| line.strip_prefix("# "))
        {
            if !first_block {
                ui.add_space(6.0);
            }
            ui.label(
                egui::RichText::new(heading.trim().replace("**", ""))
                    .strong()
                    .size(12.5)
                    .color(tokens.accent),
            );
            ui.add_space(2.0);
            first_block = false;
            continue;
        }
        let (is_bullet, content) = if let Some(rest) = line.strip_prefix("- ") {
            (true, rest.trim())
        } else if let Some(rest) = line.strip_prefix("* ") {
            (true, rest.trim())
        } else {
            (false, line)
        };
        let mut job = egui::text::LayoutJob::default();
        let normal_fmt = egui::TextFormat {
            font_id: egui::FontId::proportional(12.0),
            color: tokens.text_primary,
            ..Default::default()
        };
        let bold_fmt = egui::TextFormat {
            font_id: egui::FontId::proportional(12.0),
            color: tokens.text_primary,
            extra_letter_spacing: 0.2,
            ..Default::default()
        };
        if is_bullet {
            job.append(
                "• ",
                0.0,
                egui::TextFormat {
                    font_id: egui::FontId::proportional(12.0),
                    color: tokens.accent,
                    ..Default::default()
                },
            );
        }
        let cleaned = content.replace('`', "");
        if let Some(after_open) = cleaned.strip_prefix("**") {
            if let Some((lead, rest)) = after_open.split_once("**") {
                job.append(lead, 0.0, bold_fmt);
                job.append(rest, 0.0, normal_fmt);
            } else {
                job.append(&cleaned.replace("**", ""), 0.0, normal_fmt);
            }
        } else {
            job.append(&cleaned.replace("**", ""), 0.0, normal_fmt);
        }
        ui.add(egui::Label::new(job).wrap());
        ui.add_space(2.0);
        first_block = false;
    }
}

/// Builds a registry binding string such as `Ctrl+Shift+C` or `Alt+Enter`.
/// Accepts `Cmd` (`Modifiers::command`) as well as `Ctrl` (`Modifiers::ctrl`)
/// so macOS users can use either `Cmd` or `Ctrl` seamlessly.
fn key_binding(key: egui::Key, modifiers: egui::Modifiers) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if modifiers.command || modifiers.ctrl {
        parts.push("Ctrl".to_owned());
    }
    if modifiers.alt {
        parts.push("Alt".to_owned());
    }
    if modifiers.shift {
        parts.push("Shift".to_owned());
    }
    let key_name = match key {
        egui::Key::ArrowRight => "Right",
        egui::Key::ArrowLeft => "Left",
        egui::Key::ArrowUp => "Up",
        egui::Key::ArrowDown => "Down",
        egui::Key::Space => "Space",
        egui::Key::Enter => "Enter",
        egui::Key::Tab => "Tab",
        egui::Key::OpenBracket => "[",
        egui::Key::CloseBracket => "]",
        egui::Key::PageUp => "PageUp",
        egui::Key::PageDown => "PageDown",
        egui::Key::Comma => ",",
        egui::Key::Period => ".",
        _ => key.name(),
    };
    parts.push(key_name.to_owned());
    parts.join("+")
}

fn file_name_text(path: Option<&Path>) -> String {
    match path {
        Some(path) => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned()),
        None => "—".to_owned(),
    }
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 1usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

#[cfg(test)]
mod tests {
    use super::*;
    use viewer_core::command::CommandRegistry;

    fn assert_binding(
        registry: &CommandRegistry,
        key: egui::Key,
        modifiers: egui::Modifiers,
        expected: &str,
    ) {
        let binding = key_binding(key, modifiers);
        assert_eq!(
            registry
                .find_by_binding(&binding)
                .map(|meta| meta.id.as_str()),
            Some(expected),
            "unexpected command for {binding}"
        );
    }

    #[test]
    fn pixel_format_has_alpha_classifies_opaque_and_alpha_streams() {
        assert!(!pixel_format_has_alpha("yuv420p"));
        assert!(!pixel_format_has_alpha("nv12"));
        assert!(!pixel_format_has_alpha("p010le"));
        assert!(!pixel_format_has_alpha("yuv444p10le"));
        assert!(pixel_format_has_alpha("yuva420p"));
        assert!(pixel_format_has_alpha("rgba"));
        assert!(pixel_format_has_alpha("bgra"));
        assert!(pixel_format_has_alpha("gbrap"));
    }

    #[test]
    fn mip_target_dimensions_clamps_small_images_and_halves_cleanly() {
        assert_eq!(mip_target_dimensions(4000, 3000, 0), (0, 4000, 3000));
        assert_eq!(mip_target_dimensions(4000, 3000, 1), (1, 2000, 1500));
        assert_eq!(mip_target_dimensions(4000, 3000, 2), (2, 1000, 750));
        assert_eq!(mip_target_dimensions(2, 2, 4), (0, 2, 2));
        assert_eq!(mip_target_dimensions(4, 2, 4), (1, 2, 1));
    }

    #[test]
    fn select_renderer_is_case_insensitive_for_glow() {
        assert!(matches!(
            select_renderer(Some("glow")),
            eframe::Renderer::Glow
        ));
        assert!(matches!(
            select_renderer(Some("GLOW")),
            eframe::Renderer::Glow
        ));
        assert!(matches!(
            select_renderer(Some("Glow")),
            eframe::Renderer::Glow
        ));
    }

    #[test]
    fn select_renderer_defaults_to_wgpu() {
        assert!(matches!(select_renderer(None), eframe::Renderer::Wgpu));
        assert!(matches!(
            select_renderer(Some("other")),
            eframe::Renderer::Wgpu
        ));
        assert!(matches!(
            select_renderer(Some("wgpu")),
            eframe::Renderer::Wgpu
        ));
        assert!(matches!(select_renderer(Some("")), eframe::Renderer::Wgpu));
    }

    #[test]
    fn key_bindings_hit_default_commands() {
        let registry = CommandRegistry::default();
        assert_binding(
            &registry,
            egui::Key::ArrowRight,
            egui::Modifiers::default(),
            "mpc-be.seek_forward",
        );
        assert_binding(
            &registry,
            egui::Key::ArrowLeft,
            egui::Modifiers::default(),
            "mpc-be.seek_back",
        );
        assert_binding(
            &registry,
            egui::Key::C,
            egui::Modifiers {
                command: true,
                ..egui::Modifiers::default()
            },
            "mpc-be.copy_image",
        );
        assert_binding(
            &registry,
            egui::Key::C,
            egui::Modifiers {
                command: true,
                shift: true,
                ..egui::Modifiers::default()
            },
            "mpc-be.copy_files",
        );
        assert_binding(
            &registry,
            egui::Key::Enter,
            egui::Modifiers {
                alt: true,
                ..egui::Modifiers::default()
            },
            "mpc-be.fullscreen",
        );
        assert_binding(
            &registry,
            egui::Key::N,
            egui::Modifiers::default(),
            "mpc-be.interpolation_toggle",
        );
        assert_binding(
            &registry,
            egui::Key::Tab,
            egui::Modifiers::default(),
            "mpc-be.details_panel",
        );
        assert_binding(
            &registry,
            egui::Key::B,
            egui::Modifiers::default(),
            "mpc-be.pen_tool",
        );
        assert_binding(
            &registry,
            egui::Key::E,
            egui::Modifiers::default(),
            "mpc-be.eraser_tool",
        );
        assert_binding(
            &registry,
            egui::Key::E,
            egui::Modifiers {
                shift: true,
                ..egui::Modifiers::default()
            },
            "mpc-be.external_app",
        );
        assert_binding(
            &registry,
            egui::Key::OpenBracket,
            egui::Modifiers::default(),
            "mpc-be.brush_smaller",
        );
        assert_binding(
            &registry,
            egui::Key::CloseBracket,
            egui::Modifiers::default(),
            "mpc-be.brush_larger",
        );
    }

    fn empty_psd_document() -> PsdDocument {
        PsdDocument {
            header: media_psd::PsdHeader {
                width: 1,
                height: 1,
                channels: 3,
                depth: 8,
                color_mode: 3,
            },
            layers: Vec::new(),
            composite_preview: None,
            icc_profile: None,
        }
    }

    #[test]
    fn psd_queue_coalesces_pending_requests_and_supersedes_active_result() {
        let queue = PsdCompositorQueue::default();
        let session = SessionId::new(42);
        assert!(queue.set_document(session, Arc::new(PreparedPsd::new(empty_psd_document()))));
        assert!(queue.recomposite(session, 1, vec![(true, 255)]));
        let (active_session, active_revision, active_overrides, _) =
            queue.next_request().expect("first request");
        assert_eq!((active_session, active_revision), (session, 1));
        assert_eq!(active_overrides, vec![(true, 255)]);

        // These replace one slot rather than forming an mpsc backlog.
        assert!(queue.recomposite(session, 2, vec![(false, 255)]));
        assert!(queue.recomposite(session, 3, vec![(true, 128)]));
        assert!(queue.is_superseded(session, active_revision));
        let (next_session, next_revision, next_overrides, _) =
            queue.next_request().expect("latest request");
        assert_eq!((next_session, next_revision), (session, 3));
        assert_eq!(next_overrides, vec![(true, 128)]);
        assert!(!queue.is_superseded(session, next_revision));
        queue.shutdown();
        assert!(queue.next_request().is_none());
    }

    #[test]
    fn psd_queue_clear_document_releases_document_and_pending() {
        // Batch F (P0-2): opening another file must drop the stored
        // PreparedPsd so its layer pixels are not retained.
        let queue = PsdCompositorQueue::default();
        let session = SessionId::new(44);
        let prepared = Arc::new(PreparedPsd::new(empty_psd_document()));
        assert!(queue.set_document(session, Arc::clone(&prepared)));
        assert!(queue.recomposite(session, 1, vec![(true, 255)]));
        queue.discard(session, 0);
        assert_eq!(Arc::strong_count(&prepared), 2);
        queue.clear_document();
        assert_eq!(Arc::strong_count(&prepared), 1);
        {
            let state = queue.lock_state();
            assert!(state.document.is_none());
            assert!(state.pending.is_none());
            assert!(state.discard_watermarks.is_empty());
        }
        queue.shutdown();
    }

    #[test]
    fn psd_queue_discard_barrier_keeps_only_later_edits() {
        let queue = PsdCompositorQueue::default();
        let session = SessionId::new(43);
        assert!(queue.set_document(session, Arc::new(PreparedPsd::new(empty_psd_document()))));
        assert!(queue.recomposite(session, 4, vec![(true, 255)]));
        let (_, active_revision, _, _) = queue.next_request().expect("active request");
        queue.discard(session, active_revision);
        assert!(queue.is_superseded(session, active_revision));

        // A queued edit at the reset barrier is removed; a later edit survives.
        assert!(queue.recomposite(session, 5, vec![(true, 255)]));
        queue.discard(session, 5);
        assert!(queue.lock_state().pending.is_none());
        assert!(queue.recomposite(session, 6, vec![(true, 255)]));
        let (_, revision, _, _) = queue.next_request().expect("later edit");
        assert_eq!(revision, 6);
        queue.shutdown();
    }

    #[test]
    fn resolve_display_pixel_source_handles_ready_and_on_demand_file_reload() {
        let ready = Arc::new(PixelBuffer::new(1, 1, vec![10, 20, 30, 255]).unwrap());
        let resolved = resolve_display_pixel_source(DisplayPixelSource::Ready(Arc::clone(&ready)))
            .expect("ready buffer must resolve");
        assert!(Arc::ptr_eq(&ready, &resolved));

        // On-demand reload after CPU pixel eviction decodes a standard image cleanly.
        let dir = tempfile::tempdir().unwrap();
        let png_path = dir.path().join("evicted.png");
        let src_buf = PixelBuffer::new(2, 2, [200, 100, 50, 255].repeat(4)).unwrap();
        FlatPngExporter::new()
            .export(
                &viewer_core::annotation::AnnotationDoc::new(),
                0,
                &src_buf,
                &png_path,
            )
            .unwrap();
        let reloaded = resolve_display_pixel_source(DisplayPixelSource::ReloadFromFile {
            path: png_path,
            is_layered: false,
        })
        .expect("on-demand PNG reload must succeed");
        assert_eq!((reloaded.width, reloaded.height), (2, 2));
        assert_eq!(&reloaded.rgba8[..4], &[200, 100, 50, 255]);

        // Missing file returns an explicit error instead of panicking.
        let missing = resolve_display_pixel_source(DisplayPixelSource::ReloadFromFile {
            path: dir.path().join("missing.psd"),
            is_layered: true,
        });
        assert!(missing.is_err());
    }

    #[test]
    fn release_caches_for_video_clears_loader_mip_psd_and_thumb_caches() {
        let dir = tempfile::tempdir().unwrap();
        let png_path = dir.path().join("still.png");
        let src_buf = PixelBuffer::new(4, 4, [255, 128, 64, 255].repeat(16)).unwrap();
        FlatPngExporter::new()
            .export(
                &viewer_core::annotation::AnnotationDoc::new(),
                0,
                &src_buf,
                &png_path,
            )
            .unwrap();

        let config = AppConfig::default();
        let loader = Arc::new(AsyncImageLoader::new(&config).unwrap());
        let _sid = loader.request_load(png_path.clone());
        let loaded = loader
            .recv_timeout(Duration::from_secs(5))
            .expect("still image should load")
            .result
            .expect("still decode ok");
        assert_eq!(loader.cache_len(), 1);
        assert!(loader.cache_total_bytes() > 0);

        let (ui_tx, ui_rx) = mpsc::channel();
        let (dir_tx, _dir_rx) = mpsc::channel();
        let psd_queue = Arc::new(PsdCompositorQueue::default());
        let prepared = Arc::new(PreparedPsd::new(empty_psd_document()));
        psd_queue.set_document(SessionId::new(1), Arc::clone(&prepared));
        let mut viewer = StudioViewer::new(Startup {
            config,
            effective_hardware_profile: HardwareProfilePref::Auto,
            config_path: dir.path().join("config.toml"),
            loader: Arc::clone(&loader),
            ui_tx,
            ui_rx,
            dir_tx,
            shared: Arc::new(Mutex::new(WatcherShared::default())),
            launcher: ExternalAppLauncher::new(),
            clipboard: Arc::from(clipboard_bridge()),
            association: Arc::from(association_bridge()),
            initial_path: None,
            video_worker_tx: None,
            psd_worker: Some(Arc::clone(&psd_queue)),
            psd_worker_handle: None,
            video_backend_error: None,
            wgpu_render_state: None,
            parent_hwnd: None,
        });

        viewer.state.current_image = Some(loaded);
        viewer.mip_cache.insert(1, (2, 2, vec![0u8; 16]));
        viewer.thumb_cache.insert(Arc::new(ThumbnailImage {
            session_id: SessionId::new(1),
            frame_index: 0,
            width: 4,
            height: 2,
            rgba: vec![0u8; 32],
        }));

        viewer.release_caches_for_video(true);

        assert_eq!(loader.cache_len(), 0);
        assert_eq!(loader.cache_total_bytes(), 0);
        assert!(viewer.state.current_image.is_none());
        assert!(viewer.mip_cache.is_empty());
        assert!(viewer.thumb_cache.is_empty());
        assert_eq!(Arc::strong_count(&prepared), 1);

        // Also verify `release_still_and_transient_caches_on_play` trims caches on resume.
        viewer.mip_cache.insert(1, (2, 2, vec![0u8; 16]));
        viewer.thumb_cache.insert(Arc::new(ThumbnailImage {
            session_id: SessionId::new(2),
            frame_index: 24,
            width: 4,
            height: 2,
            rgba: vec![0u8; 32],
        }));
        viewer.release_still_and_transient_caches_on_play();
        assert!(viewer.mip_cache.is_empty());
        assert!(viewer.thumb_cache.is_empty());
    }
}
