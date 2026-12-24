#![forbid(unsafe_code)]

//! Batch 8 Phase B: cross-crate end-to-end workflow tests.
//!
//! Deterministic and self-contained: all media is synthesized in a
//! `tempfile` directory (real PNGs produced by `FlatPngExporter`, a dummy
//! `.mp4` payload, a `.txt` decoy), video comes from
//! `SyntheticVideoBackend`, and no external FFmpeg or display is needed.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use external_bridge::launcher::ExternalAppLauncher;
use media_annotate::{load_sidecar_if_exists, save_sidecar, sidecar_path_for, FlatPngExporter};
use media_image::{decode_file, AsyncImageLoader};
use media_psd::{
    composite_visible, read_psd_composite, read_psd_document, write_two_layer_psd,
    TwoLayerPsdExporter,
};
use media_video::{StudioVideoEngine, SyntheticVideoBackend, VideoDecodeBackend};
use viewer_app::annotate_session::AnnotationSessionState;
use viewer_app::psd_session::{scan_media_folder, PsdSessionState};
use viewer_app::state::ViewerState;
use viewer_app::video_session::VideoSessionState;
use viewer_core::annotation::AnnotationDoc;
use viewer_core::command::CommandId;
use viewer_core::config::{
    load_config, save_config, AppConfig, ExternalAppPreset, HardwareProfilePref,
};
use viewer_core::media::{PixelBuffer, RationalFps};
use viewer_core::traits::{MediaExporter, VideoEngine};

/// Builds a solid RGBA8 buffer of the given size.
fn solid_buffer(width: u32, height: u32, rgba: [u8; 4]) -> PixelBuffer {
    let mut rgba8 = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..(width * height) {
        rgba8.extend_from_slice(&rgba);
    }
    PixelBuffer::new(width, height, rgba8).expect("solid buffer must be valid")
}

/// Writes a real PNG (via `FlatPngExporter` with an empty document) so the
/// image pipeline can decode it without depending on the `image` crate.
fn write_png(path: &Path, base: &PixelBuffer) {
    FlatPngExporter::new()
        .export(&AnnotationDoc::new(), 0, base, path)
        .expect("FlatPngExporter must write a PNG");
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .expect("path must have a file name")
        .to_string_lossy()
        .into_owned()
}

#[test]
fn e2e_image_folder_annotation_and_two_layer_psd_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path();

    // --- Fixture: two real PNGs (natural-order trap: 2 before 10), a dummy
    // video, and a non-media decoy. ---
    let base = solid_buffer(16, 16, [32, 64, 96, 255]);
    let png_2 = root.join("2.png");
    let png_10 = root.join("10.png");
    write_png(&png_2, &base);
    write_png(&png_10, &base);
    let dummy_mp4 = root.join("clip.mp4");
    std::fs::write(&dummy_mp4, b"not a real mp4").expect("write dummy mp4");
    std::fs::write(root.join("readme.txt"), b"not media").expect("write txt decoy");

    // --- Folder scan: natural order, same-kind media only, selection. ---
    let index = scan_media_folder(&png_2).expect("scan_media_folder");
    let names: Vec<String> = index.paths().iter().map(|p| file_name(p)).collect();
    assert_eq!(names, vec!["2.png", "10.png"]);
    assert_eq!(index.current_path(), Some(png_2.as_path()));
    assert_eq!(index.current_index(), Some(0));

    let video_index = scan_media_folder(&dummy_mp4).expect("scan_media_folder video");
    let video_names: Vec<String> = video_index.paths().iter().map(|p| file_name(p)).collect();
    assert_eq!(video_names, vec!["clip.mp4"]);

    // --- Async decode with a SessionId generation guard. ---
    let loader = AsyncImageLoader::new(&AppConfig::default()).expect("AsyncImageLoader");
    let session_id = loader.request_load(png_2.clone());
    let result = loader
        .recv_timeout(Duration::from_secs(10))
        .expect("loader must deliver a result");
    assert_eq!(result.session_id, session_id);
    assert_eq!(result.path, png_2);
    let decoded = result.result.expect("PNG decode must succeed");
    assert_eq!(decoded.buffer.width, 16);
    assert_eq!(decoded.buffer.height, 16);
    assert_eq!(decoded.source_format, "png");

    // --- Frame-0 annotation: pen stroke + text. ---
    let mut session = AnnotationSessionState::new();
    session.push_stroke_point([0.1, 0.2]);
    session.push_stroke_point([0.5, 0.5]);
    session.push_stroke_point([0.9, 0.8]);
    assert!(session.finish_stroke(0).expect("finish_stroke"));
    session.text_draft = "E2E frame 0".to_string();
    assert!(session.commit_text([0.5, 0.5], 0).expect("commit_text"));
    assert_eq!(session.doc.items_for_frame(0).len(), 2);
    assert!(session.doc.items_for_frame(25).is_empty());

    // --- Sidecar round-trip, plus the missing-file default. ---
    let sidecar = sidecar_path_for(&png_2);
    save_sidecar(&sidecar, &session.doc).expect("save_sidecar");
    let loaded = load_sidecar_if_exists(&sidecar).expect("load_sidecar_if_exists");
    assert_eq!(loaded.items_for_frame(0).len(), 2);
    assert_eq!(&loaded, &session.doc);
    let missing = load_sidecar_if_exists(&root.join("absent.png.ann.json"))
        .expect("missing sidecar must load as empty");
    assert!(missing.items.is_empty());

    // --- Flat PNG export of the annotated frame. ---
    let flat_out = root.join("exported_flat.png");
    FlatPngExporter::new()
        .export(&session.doc, 0, &base, &flat_out)
        .expect("FlatPngExporter export");
    let flat = decode_file(&flat_out).expect("decode exported flat PNG");
    assert_eq!((flat.buffer.width, flat.buffer.height), (16, 16));

    // --- Two-layer PSD export and stage-2 read-back. ---
    let psd_out = root.join("exported.psd");
    TwoLayerPsdExporter::new()
        .export(&session.doc, 0, &base, &psd_out)
        .expect("TwoLayerPsdExporter export");
    let document = read_psd_document(&psd_out).expect("read_psd_document");
    assert_eq!(document.header.width, 16);
    assert_eq!(document.header.height, 16);
    assert_eq!(document.layers.len(), 2);
    assert_eq!(document.layers[0].name, "Base");
    assert_eq!(document.layers[1].name, "Annotation");
    assert!(document.layers[0].visible);
    assert!(document.layers[1].visible);
    assert!(document.composite_preview.is_some());
}

#[test]
fn e2e_psd_two_stage_load_layer_toggle_and_recomposite() {
    let dir = tempfile::tempdir().expect("tempdir");
    let psd_path = dir.path().join("two_layer.psd");

    // Base layer: solid color. Annotation layer: transparent except one
    // opaque red pixel at the origin, so hiding it changes the composite.
    let base = solid_buffer(8, 8, [20, 40, 60, 255]);
    let mut annotation = solid_buffer(8, 8, [0, 0, 0, 0]);
    annotation.rgba8[0..4].copy_from_slice(&[255, 0, 0, 255]);
    write_two_layer_psd(&psd_path, &base, &annotation, "Base", "Annotation")
        .expect("write_two_layer_psd");

    // --- Stage 1: merged composite preview only. ---
    let stage1 = read_psd_composite(&psd_path).expect("read_psd_composite");
    assert_eq!((stage1.width, stage1.height), (8, 8));
    assert_eq!(&stage1.rgba8[0..4], &[255, 0, 0, 255]);
    assert_eq!(&stage1.rgba8[4..8], &[20, 40, 60, 255]);

    // --- Stage 2 through PsdSessionState. ---
    let mut state = PsdSessionState::new();
    state.begin_psd_load();
    assert!(state.stage2_loading);
    assert_eq!(state.revision, 1);
    let revision_before_stage2 = state.revision;
    state.apply_stage2_document(read_psd_document(&psd_path).expect("read_psd_document"));
    assert!(!state.stage2_loading);
    assert_eq!(state.revision, revision_before_stage2 + 1);

    // Rows are top-to-bottom: annotation (storage index 1) first.
    let rows = state.visible_layer_rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].layer_index, 1);
    assert_eq!(rows[0].name, "Annotation");
    assert!(rows[0].visible);
    assert_eq!(rows[1].layer_index, 0);
    assert_eq!(rows[1].name, "Base");

    // --- Recomposite before / after hiding the annotation layer. ---
    let document = state.document.as_ref().expect("document applied");
    let before = composite_visible(document).expect("composite_visible before hide");
    assert_eq!(&before.rgba8[0..4], &[255, 0, 0, 255]);

    let revision_before_toggle = state.revision;
    assert!(state.toggle_layer_visibility(1));
    assert_eq!(state.revision, revision_before_toggle + 1);
    assert!(!state.visible_layer_rows()[0].visible);
    let document = state.document.as_ref().expect("document still present");
    let after = composite_visible(document).expect("composite_visible after hide");
    assert_eq!(&after.rgba8[0..4], &[20, 40, 60, 255]);

    // --- Opacity: real change bumps revision, no-op / missing do not. ---
    let revision_before_opacity = state.revision;
    assert!(state.set_layer_opacity(0, 128));
    assert_eq!(state.revision, revision_before_opacity + 1);
    assert_eq!(state.visible_layer_rows()[1].opacity, 128);
    assert!(!state.set_layer_opacity(0, 128));
    assert!(!state.set_layer_opacity(99, 10));
    assert!(!state.toggle_layer_visibility(99));
    assert_eq!(state.revision, revision_before_opacity + 1);
}

#[test]
fn e2e_video_session_engine_stepping_timecode_and_frame_annotations() {
    let dir = tempfile::tempdir().expect("tempdir");
    let dummy_path: PathBuf = dir.path().join("synthetic.mp4");
    std::fs::write(&dummy_path, b"synthetic").expect("write dummy mp4");

    // --- Engine over a deterministic synthetic backend: 24 fps, 60 frames,
    // GOP size 24. ---
    let backend: Arc<dyn VideoDecodeBackend> = Arc::new(SyntheticVideoBackend::new(
        16,
        16,
        RationalFps { num: 24, den: 1 },
        60,
        24,
    ));
    let engine = StudioVideoEngine::new(backend, HardwareProfilePref::Auto, None);
    let session = engine.begin_session(&dummy_path);
    let info = engine.stream_info(&dummy_path).expect("stream_info");
    assert_eq!(info.total_frames, Some(60));
    assert_eq!(info.fps, RationalFps { num: 24, den: 1 });

    // --- VideoSessionState load from probe + rational PTS table. ---
    let pts_table: Vec<u64> = (0..60_u64).map(|i| i * 1_000_000_000 / 24).collect();
    let mut video = VideoSessionState::new();
    video.begin_video_load();
    assert!(video.loading);
    video.apply_opened(info, pts_table);
    assert!(!video.loading);
    assert_eq!(video.total_frames(), 60);
    assert_eq!(video.max_frame_index(), 59);
    assert_eq!(video.current_frame, 0);

    // --- Integer stepping and engine cache. ---
    assert_eq!(video.step_delta(25), Some(25));
    assert_eq!(video.current_frame, 25);
    assert_eq!(video.step_delta(-1), Some(24));
    assert_eq!(video.current_frame, 24);
    assert_eq!(video.step_delta(1), Some(25));
    assert_eq!(video.current_frame, 25);
    assert_eq!(video.seek_to_frame(25), Some(25));
    let first = engine
        .step_to_frame(session, &dummy_path, 25)
        .expect("first step_to_frame(25)");
    assert!(!first.cache_hit);
    // Frame 25 sits within the prefetch margin of the cached GOP start (24),
    // so the initial decode also fires the previous-GOP prefetch.
    assert!(first.triggered_prev_gop_prefetch);
    assert_eq!(first.frame.frame_index, 25);
    let second = engine
        .step_to_frame(session, &dummy_path, 25)
        .expect("second step_to_frame(25)");
    assert!(second.cache_hit);
    assert_eq!(second.frame.frame_index, 25);
    assert!(engine.wait_for_prefetch_idle(Duration::from_secs(5)));
    let neighbour = engine
        .step_to_frame(session, &dummy_path, 24)
        .expect("step_to_frame(24)");
    assert!(neighbour.cache_hit);

    // --- Timecode at frame 25 in all three formats. ---
    assert_eq!(video.format_current_timecode(), "00:00:01:01");
    video.timecode_mode = video.timecode_mode.cycle();
    assert_eq!(video.format_current_timecode(), "Frame #00025 / 00060");
    video.timecode_mode = video.timecode_mode.cycle();
    assert_eq!(video.format_current_timecode(), "01+01");

    // --- Per-frame annotations stay separated by frame. ---
    let mut annotations = AnnotationSessionState::new();
    annotations.push_stroke_point([0.1, 0.1]);
    annotations.push_stroke_point([0.9, 0.9]);
    assert!(annotations.finish_stroke(0).expect("frame 0 stroke"));
    annotations.text_draft = "frame 0".to_string();
    assert!(annotations
        .commit_text([0.5, 0.5], 0)
        .expect("frame 0 text"));
    annotations.push_stroke_point([0.2, 0.8]);
    assert!(annotations.finish_stroke(25).expect("frame 25 stroke"));
    assert_eq!(annotations.doc.items_for_frame(0).len(), 2);
    assert!(annotations.doc.items_for_frame(10).is_empty());
    assert_eq!(annotations.doc.items_for_frame(25).len(), 1);

    let flat_out = dir.path().join("frame25.png");
    FlatPngExporter::new()
        .export(
            &annotations.doc,
            25,
            &solid_buffer(8, 8, [255, 255, 255, 255]),
            &flat_out,
        )
        .expect("FlatPngExporter frame 25");
    let decoded = decode_file(&flat_out).expect("decode frame-25 export");
    assert_eq!((decoded.buffer.width, decoded.buffer.height), (8, 8));

    // --- Wake scheduling: paused never wakes, playing wakes within bounds. ---
    video.pause();
    assert!(!video.is_playing());
    assert_eq!(video.next_wake_delay(), None);
    video.play(Instant::now());
    assert!(video.is_playing());
    let delay = video
        .next_wake_delay()
        .expect("playing must schedule a wake");
    assert!(delay >= Duration::from_millis(1) && delay <= Duration::from_millis(50));
    video.pause();
    assert_eq!(video.next_wake_delay(), None);
}

#[test]
fn e2e_config_commands_and_external_launcher_workflow() {
    let dir = tempfile::tempdir().expect("tempdir");
    let config_path = dir.path().join("config.toml");

    // --- Config round-trip through TOML, including a preset and a custom
    // shortcut set. ---
    let mut config = AppConfig::default();
    config
        .shortcuts
        .insert("mpc-be.copy_image".to_string(), "Ctrl+Alt+C".to_string());
    // Conflicts with the default play/pause binding ("Space"); must be
    // ignored by ViewerState::new rather than displacing it.
    config
        .shortcuts
        .insert("mpc-be.text_tool".to_string(), "Space".to_string());
    config.external_apps.push(ExternalAppPreset {
        id: "mpc-be".to_string(),
        name: "MPC-BE".to_string(),
        executable: "mpc-be.exe".to_string(),
        arguments: vec!["{path}".to_string()],
        enabled: true,
        file_extensions: vec!["mp4".to_string(), "mkv".to_string()],
        schema_version: 1,
        extensions: Default::default(),
    });
    save_config(&config_path, &config).expect("save_config");
    let loaded = load_config(&config_path).expect("load_config");
    assert_eq!(loaded, config);

    // --- ViewerState applies custom bindings and keeps MPC-BE defaults. ---
    let state = ViewerState::new(loaded);
    let copy = state
        .commands
        .find(&CommandId::new("mpc-be.copy_image"))
        .expect("copy_image command");
    assert_eq!(copy.binding, "Ctrl+Alt+C");
    let space = state
        .commands
        .find_by_binding("Space")
        .expect("Space binding");
    assert_eq!(space.id.as_str(), "mpc-be.play_pause");
    let text_tool = state
        .commands
        .find(&CommandId::new("mpc-be.text_tool"))
        .expect("text_tool command");
    assert_eq!(text_tool.binding, "T");
    let mute = state
        .commands
        .find(&CommandId::new("mpc-be.mute"))
        .expect("mute command");
    assert_eq!(mute.binding, "M");
    assert_eq!(state.config.external_apps.len(), 1);
    assert_eq!(state.config.external_apps[0].id, "mpc-be");

    // --- External launcher: {path} expansion preserves spaces and
    // Japanese characters as single arguments (no shell splitting). ---
    let media_path = Path::new(r"C:\メディア フォルダ\画像 01.png");
    let arguments = vec![
        "{path}".to_string(),
        "--input={path}".to_string(),
        "plain".to_string(),
    ];
    let expanded = ExternalAppLauncher::expand_arguments(&arguments, media_path);
    assert_eq!(expanded.len(), 3);
    assert_eq!(expanded[0], media_path.to_string_lossy());
    assert_eq!(expanded[1], format!("--input={}", media_path.display()));
    assert_eq!(expanded[2], "plain");
    // Instance form behaves identically.
    let launcher = ExternalAppLauncher::new();
    assert_eq!(launcher.expand(&arguments, media_path), expanded);
}
