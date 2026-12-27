#![forbid(unsafe_code)]

//! Top toolbar (presets, export/import, camera frame range select, anchor, flip, background),
//! bottom 24fps transport bar + read-only active track cel reference strip, and preset
//! conflict modal for Anime Checker Mode.

use anime_checker::{AnchorMode, PresetExportKind, WorkStage};
use eframe::egui::{self, Color32, Context, RichText, Stroke};
use viewer_core::config::TransparentBgMode;
use viewer_core::media::{format_timecode, RationalFps, TimecodeFormat};

use crate::i18n::UiStrings;
use crate::theme::{self, StudioTokens};

use super::session::CheckerSession;
use super::wgpu_compositor::FrameAspectLock;
use super::CheckerAction;

const FPS_PRESETS: &[(u32, &str)] = &[(24, "24fps"), (12, "12fps"), (8, "8fps"), (30, "30fps")];
const SPEED_PRESETS: &[(f64, &str)] = &[(0.5, "0.5x"), (1.0, "1.0x"), (2.0, "2.0x")];

/// Renders the floating translucent 1-row Anime Checker top islands over the
/// preview canvas `viewport` (matching StAnish View's normal viewer chrome
/// without consuming vertical viewport height).
pub fn show_checker_top_bar(
    ctx: &Context,
    viewport: egui::Rect,
    session: &CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = Vec::new();
    let pad_x = 12.0_f32;
    let pad_y = 10.0_f32;

    // 1. Left floating islands: Navigation / Cut badge + Studio Preset selector
    let left_resp = egui::Area::new(egui::Id::new("anime_checker_top_left_islands"))
        .fixed_pos(egui::pos2(viewport.min.x + pad_x, viewport.min.y + pad_y))
        .movable(false)
        .interactable(true)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
            ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
            ui.horizontal_centered(|ui| {
                theme::island_group(ui, t, |ui| {
                    if theme::pill_button(ui, s.checker_back_to_viewer, false, t).clicked() {
                        actions.push(CheckerAction::ExitChecker);
                    }
                    theme::island_divider(ui, t);
                    if theme::pill_button(ui, s.checker_open_cut, false, t).clicked() {
                        actions.push(CheckerAction::OpenCutFolderDialog);
                    }
                    if let Some(cut) = session.cut.as_ref() {
                        theme::island_divider(ui, t);
                        let stage_badge = match cut.stage {
                            WorkStage::Layout => "LO",
                            WorkStage::Genga => "Genga",
                            WorkStage::Tp => "TP",
                        };
                        let folder_name = cut
                            .root_dir
                            .file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("Cut");
                        ui.label(
                            RichText::new(format!("{folder_name} [{stage_badge}]"))
                                .strong()
                                .size(11.5)
                                .color(t.text_primary),
                        );
                    }
                });

                theme::island_group(ui, t, |ui| {
                    egui::ComboBox::from_id_salt("checker_preset_combo")
                        .selected_text(&session.active_preset.preset.name)
                        .width(124.0)
                        .show_ui(ui, |ui| {
                            for preset in &session.available_presets {
                                let selected =
                                    preset.preset.name == session.active_preset.preset.name;
                                if ui.selectable_label(selected, &preset.preset.name).clicked()
                                    && !selected
                                {
                                    actions.push(CheckerAction::SelectPreset(
                                        preset.preset.name.clone(),
                                    ));
                                }
                            }
                        });
                    theme::island_divider(ui, t);
                    ui.menu_button(RichText::new(s.checker_export_preset).size(11.5), |ui| {
                        if ui.button(s.checker_export_studio_pack).clicked() {
                            actions.push(CheckerAction::ExportPresetDialog(
                                PresetExportKind::StudioPack,
                            ));
                            ui.close();
                        }
                        if ui.button(s.checker_export_layout_only).clicked() {
                            actions.push(CheckerAction::ExportPresetDialog(
                                PresetExportKind::LayoutOnly,
                            ));
                            ui.close();
                        }
                        if ui.button(s.checker_export_naming_only).clicked() {
                            actions.push(CheckerAction::ExportPresetDialog(
                                PresetExportKind::NamingOnly,
                            ));
                            ui.close();
                        }
                    });
                    if theme::pill_button(ui, s.checker_import_preset, false, t).clicked() {
                        actions.push(CheckerAction::ImportPresetDialog);
                    }
                });
            });
        });

    // 2. Right floating islands: Camera Frame controls + Display & Alignment controls.
    // Stay on the same single row whenever width permits; drop cleanly onto row 2 only
    // when the central viewport becomes very narrow so islands never collide.
    let left_rect = left_resp.response.rect;
    let est_right_w = if session.view.camera_frame_rect.is_some() {
        685.0_f32
    } else if session
        .active_preset
        .sheet_layout
        .default_camera_frame
        .is_some()
    {
        615.0_f32
    } else {
        490.0_f32
    };
    let single_row_fits = (viewport.max.x - pad_x) - (left_rect.max.x + 10.0) >= est_right_w;
    let right_y = if single_row_fits {
        viewport.min.y + pad_y
    } else {
        left_rect.max.y + 6.0
    };

    egui::Area::new(egui::Id::new("anime_checker_top_right_islands"))
        .fixed_pos(egui::pos2(viewport.max.x - pad_x, right_y))
        .pivot(egui::Align2::RIGHT_TOP)
        .movable(false)
        .interactable(true)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
            ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
            ui.horizontal_centered(|ui| {
                // Unified Camera Frame island
                theme::island_group(ui, t, |ui| {
                    if theme::pill_button(
                        ui,
                        s.checker_camera_guide,
                        session.view.show_camera_guide,
                        t,
                    )
                    .clicked()
                    {
                        actions.push(CheckerAction::ToggleCameraGuide);
                    }
                    theme::island_divider(ui, t);
                    if theme::pill_button(ui, s.checker_frame_select, session.frame_select_mode, t)
                        .clicked()
                    {
                        actions.push(CheckerAction::ToggleFrameSelectMode);
                    }
                    let cur_lock = session.view.frame_aspect_lock;
                    let lock_label = match cur_lock {
                        FrameAspectLock::Ratio16x9 => "16:9",
                        FrameAspectLock::Ratio4x3 => "4:3",
                        FrameAspectLock::Free => s.checker_frame_free,
                    };
                    ui.menu_button(RichText::new(lock_label).size(11.5), |ui| {
                        for (lock, label) in [
                            (FrameAspectLock::Ratio16x9, "16:9"),
                            (FrameAspectLock::Ratio4x3, "4:3"),
                            (FrameAspectLock::Free, s.checker_frame_free),
                        ] {
                            if ui.selectable_label(cur_lock == lock, label).clicked() {
                                actions.push(CheckerAction::SetFrameAspectLock(lock));
                                ui.close();
                            }
                        }
                    });
                    theme::island_divider(ui, t);
                    let mut frame_op_pct = (session.view.frame_overlay_opacity * 100.0).round();
                    let slider_resp =
                        theme::studio_slider(ui, &mut frame_op_pct, 0.0..=100.0, 48.0, t)
                            .on_hover_text(s.checker_frame_opacity);
                    if slider_resp.changed() {
                        actions.push(CheckerAction::SetFrameOverlayOpacity(
                            (frame_op_pct / 100.0).clamp(0.0, 1.0),
                        ));
                    }
                    ui.label(
                        RichText::new(format!("{:.0}%", frame_op_pct.clamp(0.0, 100.0)))
                            .monospace()
                            .size(10.5)
                            .color(t.text_muted),
                    )
                    .on_hover_text(s.checker_frame_opacity);
                    if let Some([x0, y0, x1, y1]) = session.view.camera_frame_rect {
                        theme::island_divider(ui, t);
                        ui.label(
                            RichText::new(format!("{:.0}×{:.0}", (x1 - x0).abs(), (y1 - y0).abs()))
                                .monospace()
                                .size(10.5)
                                .color(t.text_muted),
                        );
                        if theme::pill_button(ui, s.checker_frame_save_default, false, t).clicked()
                        {
                            actions.push(CheckerAction::SaveCameraFrameToPreset);
                        }
                        if theme::pill_button(ui, s.checker_frame_reset, false, t).clicked() {
                            actions.push(CheckerAction::ResetCameraFrameRect);
                        }
                    } else if session
                        .active_preset
                        .sheet_layout
                        .default_camera_frame
                        .is_some()
                    {
                        theme::island_divider(ui, t);
                        if theme::pill_button(ui, s.checker_frame_apply_default, false, t).clicked()
                        {
                            actions.push(CheckerAction::ApplyDefaultCameraFrame);
                        }
                        if theme::pill_button(ui, s.checker_frame_clear_default, false, t).clicked()
                        {
                            actions.push(CheckerAction::ClearDefaultCameraFrame);
                        }
                    }
                });

                // Display & Alignment island
                theme::island_group(ui, t, |ui| {
                    if theme::pill_button(ui, s.checker_assets_tab, session.show_guide_panel, t)
                        .clicked()
                    {
                        actions.push(CheckerAction::ToggleGuidePanel);
                    }
                    theme::island_divider(ui, t);
                    if theme::pill_button(ui, s.checker_flip_h, session.view.flip_h, t).clicked() {
                        actions.push(CheckerAction::ToggleFlipH);
                    }
                    theme::island_divider(ui, t);
                    let cur_anchor = session.active_preset.preset.default_anchor;
                    let anchor_label = match cur_anchor {
                        AnchorMode::Center => s.checker_anchor_center,
                        AnchorMode::TopCenter => s.checker_anchor_top_center,
                        AnchorMode::TopLeft => s.checker_anchor_top_left,
                    };
                    ui.menu_button(
                        RichText::new(format!("{}: {anchor_label}", s.checker_anchor_label))
                            .size(11.5),
                        |ui| {
                            for (mode, label) in [
                                (AnchorMode::TopCenter, s.checker_anchor_top_center),
                                (AnchorMode::Center, s.checker_anchor_center),
                                (AnchorMode::TopLeft, s.checker_anchor_top_left),
                            ] {
                                if ui.selectable_label(cur_anchor == mode, label).clicked() {
                                    actions.push(CheckerAction::SetAnchor(mode));
                                    ui.close();
                                }
                            }
                        },
                    );
                    theme::island_divider(ui, t);
                    let bg_label = match session.view.bg_mode {
                        TransparentBgMode::White => s.bg_white,
                        TransparentBgMode::Gray => s.bg_gray,
                        TransparentBgMode::Black => s.bg_black,
                        TransparentBgMode::Checker => s.bg_checker,
                    };
                    ui.menu_button(RichText::new(bg_label).size(11.5), |ui| {
                        for (mode, label) in [
                            (TransparentBgMode::White, s.bg_white),
                            (TransparentBgMode::Gray, s.bg_gray),
                            (TransparentBgMode::Black, s.bg_black),
                            (TransparentBgMode::Checker, s.bg_checker),
                        ] {
                            if ui
                                .selectable_label(session.view.bg_mode == mode, label)
                                .clicked()
                            {
                                actions.push(CheckerAction::SetCanvasBg(mode));
                                ui.close();
                            }
                        }
                    });
                });
            });
        });

    actions
}

/// Renders the bottom read-only cel reference strip + 24fps transport bar.
/// Cel placement is intentionally consolidated into the X-Sheet right-click menu to
/// prevent accidental frame edits from the bottom bar.
pub fn show_checker_bottom_bar(
    ctx: &Context,
    session: &CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = Vec::new();

    egui::TopBottomPanel::bottom("anime_checker_bottom_bar")
        .frame(
            egui::Frame::NONE
                .fill(t.panel_bg)
                .stroke(Stroke::new(1.0_f32, t.border))
                .inner_margin(egui::Margin::symmetric(10, 6)),
        )
        .show(ctx, |ui| {
            // Row 1: Read-only reference chips for the active cel track (no click-to-place)
            if let Some(tid) = session.active_track_id {
                let numbers = session.available_numbers_for_track(tid);
                let active_cel = session
                    .timeline
                    .effective_cel(tid, session.clock.current_frame);
                let track_label = session
                    .cut
                    .as_ref()
                    .and_then(|c| c.tracks.iter().find(|tr| tr.track_id == tid))
                    .map(|tr| tr.display_label())
                    .unwrap_or_else(|| format!("Track {}", tid.0));
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{track_label} ({}):", numbers.len()))
                            .strong()
                            .small()
                            .color(t.text_muted),
                    );
                    egui::ScrollArea::horizontal()
                        .id_salt("checker_palette_ref_scroll")
                        .show(ui, |ui| {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                for num in &numbers {
                                    let is_current = active_cel == Some(num);
                                    let (bg, fg, border) = if is_current {
                                        (t.active_bg, t.text_primary, t.accent)
                                    } else {
                                        (t.surface_bg, t.text_muted, t.border)
                                    };
                                    egui::Frame::NONE
                                        .fill(bg)
                                        .stroke(Stroke::new(1.0_f32, border))
                                        .corner_radius(6.0)
                                        .inner_margin(egui::Margin::symmetric(6, 2))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(num.to_string())
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(fg),
                                            );
                                        });
                                }
                                if numbers.is_empty() {
                                    ui.label(
                                        RichText::new("—").small().color(Color32::from_gray(120)),
                                    );
                                }
                            });
                        });
                });
                ui.add_space(4.0);
            }

            // Row 2: 24fps transport bar
            ui.horizontal_centered(|ui| {
                if theme::pill_button(ui, s.checker_prev_key, false, t).clicked() {
                    actions.push(CheckerAction::PrevKeyframe);
                }
                if theme::pill_button(ui, "◀", false, t)
                    .on_hover_text(s.step_back)
                    .clicked()
                {
                    actions.push(CheckerAction::StepBackward);
                }
                let play_label = if session.clock.playing {
                    s.pause
                } else {
                    s.play
                };
                if theme::primary_button(ui, play_label, t).clicked() {
                    actions.push(CheckerAction::TogglePlayPause);
                }
                if theme::pill_button(ui, "▶", false, t)
                    .on_hover_text(s.step_forward)
                    .clicked()
                {
                    actions.push(CheckerAction::StepForward);
                }
                if theme::pill_button(ui, s.checker_next_key, false, t).clicked() {
                    actions.push(CheckerAction::NextKeyframe);
                }

                ui.separator();

                let tc24 = format_timecode(
                    u64::from(session.clock.current_frame),
                    TimecodeFormat::AnimeSheet24,
                );
                ui.label(
                    RichText::new(format!(
                        "{tc24}  (#{:03}/{:03})",
                        session.clock.current_frame + 1,
                        session.clock.total_frames
                    ))
                    .monospace()
                    .strong()
                    .color(t.text_primary),
                );

                ui.separator();

                // FPS selector
                egui::ComboBox::from_id_salt("checker_fps_combo")
                    .selected_text(format!("{}fps", session.clock.fps.num))
                    .width(68.0)
                    .show_ui(ui, |ui| {
                        for &(num, label) in FPS_PRESETS {
                            let sel = session.clock.fps.num == num;
                            if ui.selectable_label(sel, label).clicked() && !sel {
                                actions.push(CheckerAction::SetFps(RationalFps { num, den: 1 }));
                            }
                        }
                    });

                // Speed selector
                egui::ComboBox::from_id_salt("checker_speed_combo")
                    .selected_text(format!("{:.1}x", session.clock.speed_multiplier))
                    .width(56.0)
                    .show_ui(ui, |ui| {
                        for &(mult, label) in SPEED_PRESETS {
                            let sel = (session.clock.speed_multiplier - mult).abs() < 0.01;
                            if ui.selectable_label(sel, label).clicked() && !sel {
                                actions.push(CheckerAction::SetSpeedMultiplier(mult));
                            }
                        }
                    });

                ui.separator();

                // Loop In / Out / Clear
                let in_label = match session.clock.loop_in {
                    Some(f) => format!("{}:{}", s.checker_loop_in, f + 1),
                    None => s.checker_loop_in.to_owned(),
                };
                if theme::pill_button(ui, &in_label, session.clock.loop_in.is_some(), t).clicked() {
                    actions.push(CheckerAction::SetLoopIn(Some(session.clock.current_frame)));
                }
                let out_label = match session.clock.loop_out {
                    Some(f) => format!("{}:{}", s.checker_loop_out, f + 1),
                    None => s.checker_loop_out.to_owned(),
                };
                if theme::pill_button(ui, &out_label, session.clock.loop_out.is_some(), t).clicked()
                {
                    actions.push(CheckerAction::SetLoopOut(Some(session.clock.current_frame)));
                }
                if (session.clock.loop_in.is_some() || session.clock.loop_out.is_some())
                    && theme::pill_button(ui, s.checker_loop_clear, false, t).clicked()
                {
                    actions.push(CheckerAction::ClearLoopRange);
                }

                // Right-aligned zoom controls & status notice
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if theme::pill_button(ui, "+", false, t).clicked() {
                        actions.push(CheckerAction::ZoomIn);
                    }
                    let zoom_label = if session.view.fit_to_window {
                        s.fit.to_owned()
                    } else {
                        format!("{:.0}%", session.view.zoom * 100.0)
                    };
                    if theme::pill_button(ui, &zoom_label, false, t).clicked() {
                        if session.view.fit_to_window {
                            actions.push(CheckerAction::SetActualSize);
                        } else {
                            actions.push(CheckerAction::ResetView);
                        }
                    }
                    if theme::pill_button(ui, "-", false, t).clicked() {
                        actions.push(CheckerAction::ZoomOut);
                    }
                    if let Some(notice) = session.status_notice.as_deref() {
                        ui.separator();
                        ui.label(RichText::new(notice).small().color(t.text_muted));
                    }
                });
            });
        });

    actions
}

/// Renders the lightweight duplicate-preset conflict modal when importing a preset.
pub fn show_preset_conflict_modal(
    ctx: &Context,
    session: &mut CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = Vec::new();
    let Some(pending) = session.pending_preset_conflict.as_mut() else {
        return actions;
    };

    egui::Window::new(s.checker_conflict_title)
        .collapsible(false)
        .resizable(false)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            ui.label(
                RichText::new(format!("\"{}\"", pending.original_name))
                    .strong()
                    .color(t.text_primary),
            );
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(s.checker_save_as);
                ui.text_edit_singleline(&mut pending.save_as_draft);
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if theme::primary_button(ui, s.checker_overwrite, t).clicked() {
                    actions.push(CheckerAction::ResolvePresetConflict {
                        overwrite: true,
                        save_as: String::new(),
                    });
                }
                if theme::pill_button(ui, s.checker_save_as, false, t).clicked() {
                    actions.push(CheckerAction::ResolvePresetConflict {
                        overwrite: false,
                        save_as: pending.save_as_draft.trim().to_owned(),
                    });
                }
                if theme::pill_button(ui, s.checker_cancel, false, t).clicked() {
                    actions.push(CheckerAction::CancelPresetConflict);
                }
            });
        });

    actions
}
