#![forbid(unsafe_code)]

//! Opt-in Anime Checker (X-Sheet Mode) UI, session coordinator, and `wgpu`
//! virtual-canvas multi-layer compositor for StAnish View.
//!
//! All modules under `checker/` are pure safe Rust and remain completely
//! dormant while `ViewerState::checker_mode == false` (zero normal-mode overhead).

pub mod guide_panel;
pub mod session;
pub mod toolbar;
pub mod wgpu_compositor;
pub mod xsheet_ui;

use std::path::PathBuf;

use anime_checker::{
    AnchorMode, BlendMode, CelNumber, CellMark, ColumnId, LayerTransform, PresetExportKind,
    SheetBlockRect, TrackId, ZLayerId, ZQuickPlacement, ZloId,
};
use eframe::egui;
use viewer_core::config::TransparentBgMode;
use viewer_core::media::RationalFps;

pub use session::{CheckerSession, LeftPanelTab, ResolvedLayer};
pub use wgpu_compositor::{
    camera_frame_screen_rect, canvas_screen_rect, compute_drag_frame_rect, compute_effective_scale,
    init_checker_renderer, layer_canvas_affine, layer_screen_quad, paint_checker_canvas,
    release_checker_gpu_resources, screen_to_canvas_point, CheckerCanvasView, CheckerLayerDraw,
    FrameAspectLock, NO_TINT,
};

/// Pure UI events emitted by checker panels (`toolbar`, `xsheet_ui`, `guide_panel`).
/// Executed centrally by [`CheckerSession::apply_action`] / `app.rs` so panels never
/// perform blocking I/O.
#[derive(Debug, Clone, PartialEq)]
pub enum CheckerAction {
    ExitChecker,
    OpenCutFolderDialog,
    SaveProjectDialog,
    LoadProjectDialog,
    ExportXdtsDialog,
    ImportXdtsDialog,
    ApplyXdtsImport,
    CancelXdtsImport,
    SelectPreset(String),
    DeletePreset(String),
    OpenNamingEditor,
    CloseNamingEditor,
    SaveNamingEditor,
    ExportPresetDialog(PresetExportKind),
    ImportPresetDialog,
    ResolvePresetConflict {
        overwrite: bool,
        save_as: String,
    },
    CancelPresetConflict,
    SaveCalibratedLayoutToPreset,
    ConfirmCalibrationAndSave,
    SetAnchor(AnchorMode),
    ToggleFlipH,
    ToggleCameraGuide,
    ToggleFrameSelectMode,
    SetFrameAspectLock(FrameAspectLock),
    SetCameraFrameRect(Option<[f32; 4]>),
    ResetCameraFrameRect,
    SaveCameraFrameToPreset,
    ApplyDefaultCameraFrame,
    ClearDefaultCameraFrame,
    SetFrameOverlayOpacity(f32),
    SetCanvasBg(TransparentBgMode),
    ToggleGuidePanel,
    SelectLeftPanelTab(LeftPanelTab),
    ToggleSoloPreview(PathBuf),
    ToggleSoloCelGroup {
        track_id: TrackId,
        cel_number: CelNumber,
    },
    ToggleSoloTrack(TrackId),
    ToggleOnionSkin,
    ToggleRoleVisible(String),
    ClearSoloPreview,
    ToggleFullSheetWindow,
    ToggleTimesheetVisible,
    SetTimesheetOpacity(f32),
    ToggleCalibrationMode,
    AddMarginColumn {
        label: String,
        x0: f32,
        x1: f32,
    },
    MoveSheetColumn {
        id: ColumnId,
        delta_x: f32,
    },
    ResizeSheetColumn {
        id: ColumnId,
        x0: f32,
        x1: f32,
    },
    SwapSheetColumns {
        a: ColumnId,
        b: ColumnId,
    },
    AssignColumnTrack {
        column_id: ColumnId,
        track_id: Option<TrackId>,
    },
    UpdateBlockRect {
        block_idx: usize,
        rect: SheetBlockRect,
    },
    SelectActiveTrack(TrackId),
    SelectZloLayer(ZloId),
    JumpToCel {
        track_id: TrackId,
        cel_number: CelNumber,
    },
    ToggleTrackVisible(TrackId),
    TogglePathVisible(PathBuf),
    SetTrackOpacity {
        track_id: TrackId,
        opacity: f32,
    },
    SetCellMark {
        track_id: TrackId,
        frame: u32,
        mark: CellMark,
    },
    ClearCellMark {
        track_id: TrackId,
        frame: u32,
    },
    MoveCellMark {
        track_id: TrackId,
        from_frame: u32,
        to_frame: u32,
    },
    ToggleZloVisible(ZloId),
    ToggleZloPlacement(ZloId),
    PlaceZloQuick(ZLayerId, ZQuickPlacement),
    PlaceZloAboveTrack {
        layer_id: ZLayerId,
        below_track: TrackId,
    },
    MoveZLayer {
        from: usize,
        to: usize,
    },
    SetTrackBlend(TrackId, BlendMode),
    SetTrackTransform(TrackId, LayerTransform),
    SetZloBlend(ZloId, BlendMode),
    SetZloOpacity(ZloId, f32),
    AddExtraBgOrBook(PathBuf),
    TogglePlayPause,
    StepForward,
    StepBackward,
    SeekFrame(u32),
    PrevKeyframe,
    NextKeyframe,
    SetFps(RationalFps),
    SetSpeedMultiplier(f64),
    SetLoopIn(Option<u32>),
    SetLoopOut(Option<u32>),
    ClearLoopRange,
    SetCutLength(u32),
    ResetCutLength,
    ResetView,
    SetActualSize,
    ZoomIn,
    ZoomOut,
}

/// Renders the complete Anime Checker workspace (top bar, bottom transport bar,
/// 2-tab left Asset Tree / Guide & Z-Order panel, right 1-strip X-Sheet timeline,
/// central virtual canvas with camera frame selection & solo preview banner,
/// optional Full Sheet window, and preset conflict modal) and collects all pure
/// [`CheckerAction`]s emitted this frame.
pub fn render_checker_workspace(
    ctx: &egui::Context,
    session: &mut CheckerSession,
    wgpu_available: bool,
    s: &crate::i18n::UiStrings,
    t: &crate::theme::StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = collect_checker_hotkeys(ctx, session);

    actions.extend(guide_panel::show_guide_panel(ctx, session, s, t));
    actions.extend(xsheet_ui::show_xsheet_panel(ctx, session, s, t));
    actions.extend(xsheet_ui::show_full_sheet_window(ctx, session, s, t));

    // Central virtual canvas panel with Alt+Wheel zoom, pan, frame range selection,
    // wgpu non-stretching multi-layer compositing, and solo-inspect banner.
    egui::CentralPanel::default()
        .frame(egui::Frame::NONE.fill(t.canvas_bg))
        .show(ctx, |ui| {
            let avail = ui.available_size();
            let (viewport, resp) = ui.allocate_exact_size(avail, egui::Sense::click_and_drag());

            if session.frame_select_mode {
                // Left-drag defines camera frame rectangle on virtual canvas; middle-drag pans.
                // Capture `pointer.press_origin()` immediately on primary press / drag start so
                // the rectangle starts at the exact click pixel with 0px drag-threshold lag.
                if resp.hovered() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::Crosshair);
                }
                if resp.hovered() && ui.input(|i| i.pointer.primary_pressed()) {
                    if let Some(origin_pos) = ui
                        .input(|i| i.pointer.press_origin())
                        .or_else(|| ui.input(|i| i.pointer.interact_pos()))
                        .or(resp.interact_pointer_pos())
                    {
                        let origin_pt = screen_to_canvas_point(viewport, &session.view, origin_pos);
                        session.frame_drag_start = Some(origin_pt);
                        session.frame_drag_current = Some(origin_pt);
                    }
                }
                if resp.drag_started_by(egui::PointerButton::Primary) {
                    if let Some(origin_pos) = ui
                        .input(|i| i.pointer.press_origin())
                        .or(resp.interact_pointer_pos())
                    {
                        let origin_pt = screen_to_canvas_point(viewport, &session.view, origin_pos);
                        session.frame_drag_start = Some(origin_pt);
                        let cur_pt = resp
                            .interact_pointer_pos()
                            .map(|p| screen_to_canvas_point(viewport, &session.view, p))
                            .unwrap_or(origin_pt);
                        session.frame_drag_current = Some(cur_pt);
                    }
                }
                if resp.dragged_by(egui::PointerButton::Primary) {
                    if let Some(pos) = resp.interact_pointer_pos() {
                        let pt = screen_to_canvas_point(viewport, &session.view, pos);
                        if session.frame_drag_start.is_none() {
                            let origin_pt = ui
                                .input(|i| i.pointer.press_origin())
                                .map(|p| screen_to_canvas_point(viewport, &session.view, p))
                                .unwrap_or(pt);
                            session.frame_drag_start = Some(origin_pt);
                        }
                        session.frame_drag_current = Some(pt);
                    }
                }
                if resp.drag_stopped_by(egui::PointerButton::Primary) {
                    if let (Some(start), Some(cur)) = (
                        session.frame_drag_start.take(),
                        session.frame_drag_current.take(),
                    ) {
                        let rect =
                            compute_drag_frame_rect(start, cur, session.view.frame_aspect_lock);
                        if (rect[2] - rect[0]).abs() >= 8.0 && (rect[3] - rect[1]).abs() >= 8.0 {
                            actions.push(CheckerAction::SetCameraFrameRect(Some(rect)));
                        }
                        actions.push(CheckerAction::ToggleFrameSelectMode);
                    }
                } else if !ui.input(|i| i.pointer.primary_down())
                    && session.frame_drag_start.is_some()
                {
                    session.frame_drag_start = None;
                    session.frame_drag_current = None;
                }
                if resp.dragged_by(egui::PointerButton::Middle) {
                    let delta = resp.drag_delta();
                    session.view.pan[0] += delta.x;
                    session.view.pan[1] += delta.y;
                    session.view.fit_to_window = false;
                }
            } else {
                // Normal pan with left or middle drag.
                if resp.dragged_by(egui::PointerButton::Primary)
                    || resp.dragged_by(egui::PointerButton::Middle)
                {
                    let delta = resp.drag_delta();
                    session.view.pan[0] += delta.x;
                    session.view.pan[1] += delta.y;
                    session.view.fit_to_window = false;
                }
                if resp.double_clicked() {
                    if session.view.fit_to_window {
                        actions.push(CheckerAction::SetActualSize);
                    } else {
                        actions.push(CheckerAction::ResetView);
                    }
                }
            }

            // Unified Alt + Mouse Wheel zoom convention (matching standard viewer & X-Sheet).
            if resp.hovered() {
                let alt_scroll_y = ui.input(|i| {
                    if !i.modifiers.alt {
                        return 0.0_f32;
                    }
                    if i.smooth_scroll_delta.y.abs() > 0.01 {
                        i.smooth_scroll_delta.y
                    } else {
                        i.raw_scroll_delta.y
                    }
                });
                if alt_scroll_y.abs() > 0.1 {
                    let factor = (1.0 + alt_scroll_y * 0.0025).clamp(0.5, 2.0);
                    let cur = wgpu_compositor::compute_effective_scale(
                        [viewport.width(), viewport.height()],
                        session.view.canvas_size,
                        session.view.zoom,
                        session.view.fit_to_window,
                    );
                    session.view.fit_to_window = false;
                    session.view.zoom = (cur * factor).clamp(0.05, 32.0);
                }
            }

            let preview_drag_frame = match (session.frame_drag_start, session.frame_drag_current) {
                (Some(start), Some(cur))
                    if (cur[0] - start[0]).abs() >= 2.0 || (cur[1] - start[1]).abs() >= 2.0 =>
                {
                    Some(compute_drag_frame_rect(
                        start,
                        cur,
                        session.view.frame_aspect_lock,
                    ))
                }
                _ => None,
            };

            let draw_layers = session.display_draw_layers();
            wgpu_compositor::paint_checker_canvas(
                ui.painter(),
                viewport,
                &session.view,
                &draw_layers,
                wgpu_available,
                &session.fallback_textures,
                preview_drag_frame,
                session.solo_preview_path.is_some(),
            );

            // Floating translucent top & bottom islands over preview canvas (matches normal viewer & video player)
            actions.extend(toolbar::show_checker_top_bar(ctx, viewport, session, s, t));
            actions.extend(toolbar::show_checker_bottom_bar(
                ctx, viewport, session, s, t,
            ));

            // Solo preview floating banner positioned cleanly below the top floating islands
            if session.is_solo_active() {
                let banner_title = if let Some(solo_path) = session.solo_preview_path.as_ref() {
                    solo_path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("asset")
                        .to_owned()
                } else if let Some((tid, cel_num)) = session.solo_preview_cel.as_ref() {
                    let track_name = session
                        .cut
                        .as_ref()
                        .and_then(|c| c.tracks.iter().find(|tr| tr.track_id == *tid))
                        .map(|tr| tr.display_label())
                        .unwrap_or_else(|| format!("Track {}", tid.0));
                    format!("{track_name} #{cel_num}")
                } else {
                    String::new()
                };

                // For Cel Group Solo, collect its layers (Z -> A) for inline viewer toggles
                let cel_solo_entries: Vec<(PathBuf, String, bool)> = session
                    .solo_preview_cel
                    .as_ref()
                    .and_then(|(tid, cel_num)| {
                        let cut = session.cut.as_ref()?;
                        let track = cut.tracks.iter().find(|tr| tr.track_id == *tid)?;
                        let cel_set = track.cel_sets.get(cel_num)?;
                        let ordered = cel_set.ordered_layers(&session.active_preset.naming.roles);
                        Some(
                            ordered
                                .into_iter()
                                .rev()
                                .map(|entry| {
                                    let name = entry
                                        .path
                                        .file_name()
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("layer")
                                        .to_owned();
                                    let vis = !session.hidden_paths.contains(&entry.path);
                                    (entry.path.clone(), name, vis)
                                })
                                .collect(),
                        )
                    })
                    .unwrap_or_default();

                let banner_pos = egui::pos2(viewport.center().x, viewport.min.y + 52.0);
                egui::Area::new(egui::Id::new("checker_solo_banner"))
                    .fixed_pos(banner_pos)
                    .pivot(egui::Align2::CENTER_TOP)
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        crate::theme::island_frame(t).show(ui, |ui| {
                            ui.set_max_width((viewport.width() - 32.0).max(240.0));
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;
                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new(format!(
                                            "{}: {banner_title}",
                                            s.checker_solo_prefix
                                        ))
                                        .strong()
                                        .size(12.0)
                                        .color(t.warning_text),
                                    );
                                    crate::theme::island_divider(ui, t);
                                    if crate::theme::pill_button(
                                        ui,
                                        s.checker_solo_return,
                                        false,
                                        t,
                                    )
                                    .clicked()
                                    {
                                        actions.push(CheckerAction::ClearSoloPreview);
                                    }
                                });
                                if !cel_solo_entries.is_empty() {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                                        for (path, name, vis) in &cel_solo_entries {
                                            if crate::theme::pill_button(ui, name, *vis, t)
                                                .clicked()
                                            {
                                                actions.push(CheckerAction::TogglePathVisible(
                                                    path.clone(),
                                                ));
                                            }
                                        }
                                    });
                                }
                            });
                        });
                    });
            } else if let Some(solo_tid) = session.solo_track_id {
                let track_name = session
                    .cut
                    .as_ref()
                    .and_then(|c| c.tracks.iter().find(|tr| tr.track_id == solo_tid))
                    .map(|tr| tr.display_label())
                    .unwrap_or_else(|| format!("Track {}", solo_tid.0));
                let banner_pos = egui::pos2(viewport.center().x, viewport.min.y + 52.0);
                egui::Area::new(egui::Id::new("checker_solo_track_banner"))
                    .fixed_pos(banner_pos)
                    .pivot(egui::Align2::CENTER_TOP)
                    .order(egui::Order::Foreground)
                    .show(ctx, |ui| {
                        crate::theme::island_frame(t).show(ui, |ui| {
                            ui.horizontal_centered(|ui| {
                                ui.label(
                                    egui::RichText::new(format!(
                                        "{}: {track_name}",
                                        s.checker_solo_track_prefix
                                    ))
                                    .strong()
                                    .size(12.0)
                                    .color(t.accent_hover),
                                );
                                crate::theme::island_divider(ui, t);
                                if crate::theme::pill_button(
                                    ui,
                                    s.checker_solo_track_clear,
                                    false,
                                    t,
                                )
                                .clicked()
                                {
                                    actions.push(CheckerAction::ToggleSoloTrack(solo_tid));
                                }
                            });
                        });
                    });
            }

            if session.cut.is_none() {
                ui.painter().text(
                    viewport.center(),
                    egui::Align2::CENTER_CENTER,
                    s.checker_drop_hint,
                    egui::FontId::proportional(15.0),
                    t.text_muted,
                );
            }
        });

    actions.extend(toolbar::show_preset_conflict_modal(ctx, session, s, t));
    actions.extend(toolbar::show_xdts_import_modal(ctx, session, s, t));
    actions.extend(toolbar::show_naming_editor_modal(ctx, session, s, t));
    actions
}

fn collect_checker_hotkeys(ctx: &egui::Context, session: &CheckerSession) -> Vec<CheckerAction> {
    let mut actions = Vec::new();
    if ctx.wants_keyboard_input()
        || session.pending_preset_conflict.is_some()
        || session.pending_xdts_import.is_some()
        || session.naming_editor.is_some()
    {
        return actions;
    }
    ctx.input(|i| {
        if i.key_pressed(egui::Key::S)
            && i.modifiers.command
            && !i.modifiers.shift
            && !i.modifiers.alt
        {
            actions.push(CheckerAction::SaveProjectDialog);
        }
        if i.key_pressed(egui::Key::Space) {
            actions.push(CheckerAction::TogglePlayPause);
        }
        if i.key_pressed(egui::Key::ArrowLeft) || i.key_pressed(egui::Key::Comma) {
            actions.push(CheckerAction::StepBackward);
        }
        if i.key_pressed(egui::Key::ArrowRight) || i.key_pressed(egui::Key::Period) {
            actions.push(CheckerAction::StepForward);
        }
        if i.key_pressed(egui::Key::T) && !i.modifiers.ctrl && !i.modifiers.alt {
            actions.push(CheckerAction::ToggleTimesheetVisible);
        }
        if i.key_pressed(egui::Key::Num0) && !i.modifiers.ctrl {
            actions.push(CheckerAction::ResetView);
        }
        if i.key_pressed(egui::Key::Num1) && !i.modifiers.ctrl {
            actions.push(CheckerAction::SetActualSize);
        }
        if i.key_pressed(egui::Key::Delete) || i.key_pressed(egui::Key::Backspace) {
            if let Some(tid) = session.active_track_id {
                actions.push(CheckerAction::ClearCellMark {
                    track_id: tid,
                    frame: session.clock.current_frame,
                });
            }
        }
        if i.key_pressed(egui::Key::Escape) {
            if session.is_solo_active() {
                actions.push(CheckerAction::ClearSoloPreview);
            } else if session.frame_select_mode {
                actions.push(CheckerAction::ToggleFrameSelectMode);
            } else if session.calibration_mode {
                actions.push(CheckerAction::ToggleCalibrationMode);
            } else {
                actions.push(CheckerAction::ExitChecker);
            }
        }
    });
    actions
}
