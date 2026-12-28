#![forbid(unsafe_code)]

//! Top toolbar (presets, export/import, camera frame range select, anchor, flip, background),
//! bottom 24fps transport bar + read-only active track cel reference strip, and preset
//! conflict modal for Anime Checker Mode.

use anime_checker::{AnchorMode, CheckerPreset, PresetExportKind, WorkStage};
use eframe::egui::{self, Color32, Context, RichText, Stroke};
use viewer_core::config::TransparentBgMode;
use viewer_core::media::{format_timecode, RationalFps, TimecodeFormat};

use crate::i18n::UiStrings;
use crate::theme::{self, StudioTokens};

use super::session::{CheckerSession, NamingEditorState, NamingPreviewKind};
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
            ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
            ui.spacing_mut().interact_size.y = 22.0;
            ui.horizontal_centered(|ui| {
                // Dedicated leftmost mode-switch island (same position as Viewer's Checker switch)
                theme::island_group(ui, t, |ui| {
                    if theme::icon_button(ui, theme::StudioIcon::Viewer, false, None, t)
                        .on_hover_text(format!("{} (Ctrl+Shift+X)", s.checker_back_to_viewer))
                        .clicked()
                    {
                        actions.push(CheckerAction::ExitChecker);
                    }
                });

                // Unified File & Cut island (all open/save/import/export actions live here)
                theme::island_group(ui, t, |ui| {
                    let file_btn =
                        theme::icon_button(ui, theme::StudioIcon::FolderOpen, false, None, t)
                            .on_hover_text(s.checker_file_menu);
                    egui::Popup::menu(&file_btn).show(|ui| {
                        if ui.button(s.checker_open_cut).clicked() {
                            actions.push(CheckerAction::OpenCutFolderDialog);
                            ui.close();
                        }
                        ui.separator();
                        if ui
                            .add_enabled(
                                session.cut.is_some(),
                                egui::Button::new(s.checker_save_project),
                            )
                            .clicked()
                        {
                            actions.push(CheckerAction::SaveProjectDialog);
                            ui.close();
                        }
                        if ui.button(s.checker_load_project).clicked() {
                            actions.push(CheckerAction::LoadProjectDialog);
                            ui.close();
                        }
                        ui.separator();
                        if ui
                            .add_enabled(
                                session.cut.is_some(),
                                egui::Button::new(s.checker_import_xdts),
                            )
                            .clicked()
                        {
                            actions.push(CheckerAction::ImportXdtsDialog);
                            ui.close();
                        }
                        if ui
                            .add_enabled(
                                session.cut.is_some(),
                                egui::Button::new(s.checker_export_xdts),
                            )
                            .clicked()
                        {
                            actions.push(CheckerAction::ExportXdtsDialog);
                            ui.close();
                        }
                        ui.separator();
                        ui.menu_button(s.checker_export_preset, |ui| {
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
                        if ui.button(s.checker_import_preset).clicked() {
                            actions.push(CheckerAction::ImportPresetDialog);
                            ui.close();
                        }
                    });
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

                // Studio Preset selector island
                theme::island_group(ui, t, |ui| {
                    ui.menu_button(
                        RichText::new(&session.active_preset.preset.name).size(11.5),
                        |ui| {
                            let is_ja = s.checker_edit_naming.contains('命');
                            for preset in &session.available_presets {
                                let name = &preset.preset.name;
                                let selected = *name == session.active_preset.preset.name;
                                let has_saved = session.saved_preset_names.contains(name);
                                let is_builtin = CheckerPreset::is_builtin_name(name);
                                ui.horizontal(|ui| {
                                    if ui.selectable_label(selected, name).clicked() {
                                        if !selected {
                                            actions.push(CheckerAction::SelectPreset(name.clone()));
                                        }
                                        ui.close();
                                    }
                                    if has_saved {
                                        let (btn_text, tip) = if is_builtin {
                                            (
                                                "↺",
                                                if is_ja {
                                                    "初期設定に戻す"
                                                } else {
                                                    "Reset to built-in default"
                                                },
                                            )
                                        } else {
                                            (
                                                "×",
                                                if is_ja {
                                                    "このプリセットを削除"
                                                } else {
                                                    "Delete preset"
                                                },
                                            )
                                        };
                                        if ui
                                            .add(
                                                egui::Button::new(
                                                    RichText::new(btn_text)
                                                        .small()
                                                        .color(Color32::from_rgb(220, 110, 110)),
                                                )
                                                .frame(false),
                                            )
                                            .on_hover_text(tip)
                                            .clicked()
                                        {
                                            actions.push(CheckerAction::DeletePreset(name.clone()));
                                            ui.close();
                                        }
                                    }
                                });
                            }
                            ui.separator();
                            if ui.button(s.checker_edit_naming).clicked() {
                                actions.push(CheckerAction::OpenNamingEditor);
                                ui.close();
                            }
                        },
                    );
                });
            });
        });

    // 2. Right floating islands: Camera Frame controls + Display & Alignment controls.
    // Stay on the same single row whenever width permits; drop cleanly onto row 2 only
    // when the central viewport becomes very narrow so islands never collide.
    let left_rect = left_resp.response.rect;
    let est_right_w = if session.view.camera_frame_rect.is_some() {
        560.0_f32
    } else if session
        .active_preset
        .sheet_layout
        .default_camera_frame
        .is_some()
    {
        490.0_f32
    } else {
        370.0_f32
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
            ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
            ui.spacing_mut().interact_size.y = 22.0;
            ui.horizontal_centered(|ui| {
                // Unified Camera Frame island
                theme::island_group(ui, t, |ui| {
                    if theme::icon_button(
                        ui,
                        theme::StudioIcon::CameraFrame,
                        session.view.show_camera_guide,
                        None,
                        t,
                    )
                    .on_hover_text(s.checker_camera_guide)
                    .clicked()
                    {
                        actions.push(CheckerAction::ToggleCameraGuide);
                    }
                    if theme::icon_button(
                        ui,
                        theme::StudioIcon::CropFrame,
                        session.frame_select_mode,
                        None,
                        t,
                    )
                    .on_hover_text(s.checker_frame_select)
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

                // Display & Alignment island (reuses viewer StudioIcons for visual unity)
                theme::island_group(ui, t, |ui| {
                    if theme::icon_button(
                        ui,
                        theme::StudioIcon::Layers,
                        session.show_guide_panel,
                        None,
                        t,
                    )
                    .on_hover_text(s.checker_assets_tab)
                    .clicked()
                    {
                        actions.push(CheckerAction::ToggleGuidePanel);
                    }
                    theme::island_divider(ui, t);
                    if theme::icon_button(
                        ui,
                        theme::StudioIcon::OnionSkin,
                        session.onion_skin_enabled,
                        None,
                        t,
                    )
                    .on_hover_text(s.checker_onion_skin)
                    .clicked()
                    {
                        actions.push(CheckerAction::ToggleOnionSkin);
                    }
                    if theme::icon_button(
                        ui,
                        theme::StudioIcon::FlipH,
                        session.view.flip_h,
                        None,
                        t,
                    )
                    .on_hover_text(s.checker_flip_h)
                    .clicked()
                    {
                        actions.push(CheckerAction::ToggleFlipH);
                    }
                    theme::island_divider(ui, t);
                    let cur_anchor = session.active_preset.preset.default_anchor;
                    let anchor_label = match cur_anchor {
                        AnchorMode::Center => s.checker_anchor_center,
                        AnchorMode::TopCenter => s.checker_anchor_top_center,
                        AnchorMode::TopLeft => s.checker_anchor_top_left,
                    };
                    ui.menu_button(RichText::new(anchor_label).size(11.5), |ui| {
                        ui.label(
                            RichText::new(s.checker_anchor_label)
                                .small()
                                .color(t.text_muted),
                        );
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
                    })
                    .response
                    .on_hover_text(format!("{}: {anchor_label}", s.checker_anchor_label));
                    theme::island_divider(ui, t);
                    let (bg_icon, bg_label) = match session.view.bg_mode {
                        TransparentBgMode::White => (theme::StudioIcon::BgWhite, s.bg_white),
                        TransparentBgMode::Gray => (theme::StudioIcon::BgGray, s.bg_gray),
                        TransparentBgMode::Black => (theme::StudioIcon::BgBlack, s.bg_black),
                        TransparentBgMode::Checker => (theme::StudioIcon::BgChecker, s.bg_checker),
                    };
                    let bg_btn = theme::icon_button(ui, bg_icon, false, None, t)
                        .on_hover_text(format!("{}: {bg_label}", s.background));
                    egui::Popup::menu(&bg_btn).show(|ui| {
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

/// Renders the floating translucent bottom scrubber + 24fps transport island over
/// the preview canvas `viewport`, matching StAnish View's video player bottom bar.
pub fn show_checker_bottom_bar(
    ctx: &Context,
    viewport: egui::Rect,
    session: &CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = Vec::new();
    let canvas_width = viewport.width().max(320.0);
    let bar_width = (canvas_width * 0.90)
        .clamp(320.0, 860.0)
        .min((canvas_width - 24.0).max(280.0));
    let pill_frame = egui::Frame::NONE
        .fill(t.floating_bg)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(egui::CornerRadius::same(StudioTokens::FLOATING_RADIUS))
        .inner_margin(egui::Margin::symmetric(14, 7))
        .shadow(theme::island_shadow(t));

    egui::Area::new(egui::Id::new("anime_checker_bottom_bar"))
        .fixed_pos(egui::pos2(viewport.center().x, viewport.max.y - 14.0))
        .pivot(egui::Align2::CENTER_BOTTOM)
        .movable(false)
        .interactable(true)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            pill_frame.show(ui, |ui| {
                ui.set_width(bar_width);
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                ui.spacing_mut().button_padding = egui::vec2(6.0, 2.0);
                ui.spacing_mut().interact_size.y = 22.0;

                // Row 1: Custom-painted sleek timeline scrubber (matches video player)
                render_checker_scrubber(ui, session, t, &mut actions);

                // Row 2: Transport controls, timecode, FPS/Speed menus, loop, and zoom
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    if paint_play_pause_button(ui, session.clock.playing, s, t) {
                        actions.push(CheckerAction::TogglePlayPause);
                    }
                    let step_group = egui::Frame::NONE
                        .fill(t.panel_bg)
                        .stroke(Stroke::new(1.0_f32, t.border))
                        .corner_radius(egui::CornerRadius::same(StudioTokens::CONTROL_RADIUS))
                        .inner_margin(egui::Margin::symmetric(2, 0));
                    step_group.show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 0.0;
                            if paint_step_button(ui, true, s.step_back, t) {
                                actions.push(CheckerAction::StepBackward);
                            }
                            if paint_step_button(ui, false, s.step_forward, t) {
                                actions.push(CheckerAction::StepForward);
                            }
                        });
                    });
                    if theme::pill_button(ui, s.checker_prev_key, false, t).clicked() {
                        actions.push(CheckerAction::PrevKeyframe);
                    }
                    if theme::pill_button(ui, s.checker_next_key, false, t).clicked() {
                        actions.push(CheckerAction::NextKeyframe);
                    }

                    theme::island_divider(ui, t);

                    let tc24 = format_timecode(
                        u64::from(session.clock.current_frame + 1),
                        TimecodeFormat::AnimeSheet24,
                    );
                    let sheet_max = session.layout.total_frames().max(1);
                    let tc_text = format!(
                        "{tc24}  (#{:03}/{:03})",
                        session.clock.current_frame + 1,
                        session.clock.total_frames
                    );
                    ui.menu_button(
                        RichText::new(tc_text)
                            .monospace()
                            .size(11.5)
                            .color(t.text_primary),
                        |ui| {
                            ui.label(
                                RichText::new(s.checker_cut_length_title)
                                    .small()
                                    .color(t.text_muted),
                            );
                            if ui
                                .button(format!(
                                    "{} (#{})",
                                    s.checker_set_cut_end,
                                    session.clock.current_frame + 1
                                ))
                                .clicked()
                            {
                                actions.push(CheckerAction::SetCutLength(
                                    session.clock.current_frame + 1,
                                ));
                                ui.close();
                            }
                            ui.horizontal(|ui| {
                                let mut len = session.clock.total_frames;
                                let max_len = sheet_max.max(len).max(1);
                                let resp = ui.add(
                                    egui::DragValue::new(&mut len)
                                        .range(1..=max_len)
                                        .speed(1.0)
                                        .suffix(format!(" {}", s.checker_cut_length_frames)),
                                );
                                if resp.changed() && len != session.clock.total_frames {
                                    actions.push(CheckerAction::SetCutLength(len));
                                }
                            });
                            ui.separator();
                            for frames in [24_u32, 48, 72, 96, 144] {
                                if frames <= sheet_max {
                                    let secs = frames / 24;
                                    let selected = session.clock.total_frames == frames;
                                    let label = format!(
                                        "{secs}+00 ({frames}{})",
                                        s.checker_cut_length_frames
                                    );
                                    if ui.selectable_label(selected, label).clicked() {
                                        actions.push(CheckerAction::SetCutLength(frames));
                                        ui.close();
                                    }
                                }
                            }
                            if session.clock.total_frames != sheet_max {
                                ui.separator();
                                if ui.button(s.checker_reset_cut_end).clicked() {
                                    actions.push(CheckerAction::ResetCutLength);
                                    ui.close();
                                }
                            }
                        },
                    )
                    .response
                    .on_hover_text(s.checker_cut_length_title);

                    theme::island_divider(ui, t);

                    // Compact FPS & Speed dropdowns (matching floating top-bar style)
                    ui.menu_button(
                        RichText::new(format!("{}fps", session.clock.fps.num)).size(11.5),
                        |ui| {
                            for &(num, label) in FPS_PRESETS {
                                let sel = session.clock.fps.num == num;
                                if ui.selectable_label(sel, label).clicked() {
                                    if !sel {
                                        actions.push(CheckerAction::SetFps(RationalFps {
                                            num,
                                            den: 1,
                                        }));
                                    }
                                    ui.close();
                                }
                            }
                        },
                    );
                    ui.menu_button(
                        RichText::new(format!("{:.1}x", session.clock.speed_multiplier)).size(11.5),
                        |ui| {
                            for &(mult, label) in SPEED_PRESETS {
                                let sel = (session.clock.speed_multiplier - mult).abs() < 0.01;
                                if ui.selectable_label(sel, label).clicked() {
                                    if !sel {
                                        actions.push(CheckerAction::SetSpeedMultiplier(mult));
                                    }
                                    ui.close();
                                }
                            }
                        },
                    );

                    theme::island_divider(ui, t);

                    // Loop In / Out / Clear
                    let in_label = match session.clock.loop_in {
                        Some(f) => format!("{}:{}", s.checker_loop_in, f + 1),
                        None => s.checker_loop_in.to_owned(),
                    };
                    if theme::pill_button(ui, &in_label, session.clock.loop_in.is_some(), t)
                        .clicked()
                    {
                        actions.push(CheckerAction::SetLoopIn(Some(session.clock.current_frame)));
                    }
                    let out_label = match session.clock.loop_out {
                        Some(f) => format!("{}:{}", s.checker_loop_out, f + 1),
                        None => s.checker_loop_out.to_owned(),
                    };
                    if theme::pill_button(ui, &out_label, session.clock.loop_out.is_some(), t)
                        .clicked()
                    {
                        actions.push(CheckerAction::SetLoopOut(Some(session.clock.current_frame)));
                    }
                    if (session.clock.loop_in.is_some() || session.clock.loop_out.is_some())
                        && theme::pill_button(ui, s.checker_loop_clear, false, t).clicked()
                    {
                        actions.push(CheckerAction::ClearLoopRange);
                    }

                    // Right-aligned zoom controls & status notice (reuses viewer Zoom icons)
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if theme::icon_button(ui, theme::StudioIcon::ZoomIn, false, None, t)
                            .on_hover_text(format!("{} +", s.zoom))
                            .clicked()
                        {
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
                        if theme::icon_button(ui, theme::StudioIcon::ZoomOut, false, None, t)
                            .on_hover_text(format!("{} -", s.zoom))
                            .clicked()
                        {
                            actions.push(CheckerAction::ZoomOut);
                        }
                        if let Some(notice) = session.status_notice.as_deref() {
                            theme::island_divider(ui, t);
                            ui.add(
                                egui::Label::new(RichText::new(notice).small().color(t.text_muted))
                                    .truncate(),
                            );
                        }
                    });
                });
            });
        });

    actions
}

/// Custom-painted timeline scrubber matching StAnish View's video player bar.
fn render_checker_scrubber(
    ui: &mut egui::Ui,
    session: &CheckerSession,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    let max_frame = session.clock.total_frames.saturating_sub(1);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 12.0),
        egui::Sense::click_and_drag(),
    );
    let frame_at = |x: f32| -> u32 {
        if max_frame == 0 || rect.width() <= 0.0 {
            0
        } else {
            let fraction = ((x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
            ((fraction * max_frame as f32).round() as u32).min(max_frame)
        }
    };
    if response.dragged() || response.clicked() {
        if let Some(pos) = response.interact_pointer_pos() {
            let target = frame_at(pos.x);
            if target != session.clock.current_frame {
                actions.push(CheckerAction::SeekFrame(target));
            }
        }
    }

    let active_hover = response.hovered() || response.dragged();
    let track_h = if active_hover { 5.5_f32 } else { 4.0_f32 };
    let painter = ui.painter();
    let center_y = rect.center().y;
    let track_bg = if t.dark {
        Color32::from_rgba_unmultiplied(255, 255, 255, 34)
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, 28)
    };
    let track = egui::Rect::from_center_size(rect.center(), egui::vec2(rect.width(), track_h));
    painter.rect_filled(track, track_h * 0.5, track_bg);

    // Highlight active loop In..Out range when configured
    if max_frame > 0 && (session.clock.loop_in.is_some() || session.clock.loop_out.is_some()) {
        let start_f = session.clock.loop_in.unwrap_or(0).min(max_frame);
        let end_f = session.clock.loop_out.unwrap_or(max_frame).min(max_frame);
        let (lo, hi) = if start_f <= end_f {
            (start_f, end_f)
        } else {
            (end_f, start_f)
        };
        let x0 = rect.min.x + (lo as f32 / max_frame as f32) * rect.width();
        let x1 = rect.min.x + (hi as f32 / max_frame as f32) * rect.width();
        let loop_rect = egui::Rect::from_min_max(
            egui::pos2(x0, center_y - track_h * 0.5),
            egui::pos2(x1.max(x0 + 2.0), center_y + track_h * 0.5),
        );
        let loop_fill =
            Color32::from_rgba_unmultiplied(t.accent.r(), t.accent.g(), t.accent.b(), 88);
        painter.rect_filled(loop_rect, track_h * 0.5, loop_fill);
    }

    if let Some(hover_pos) = response.hover_pos() {
        let hover_w = (hover_pos.x - rect.min.x).clamp(0.0, rect.width());
        let hover_fill = if t.dark {
            Color32::from_rgba_unmultiplied(255, 255, 255, 42)
        } else {
            Color32::from_rgba_unmultiplied(0, 0, 0, 24)
        };
        let hover_rect = egui::Rect::from_min_size(
            egui::pos2(rect.min.x, center_y - track_h * 0.5),
            egui::vec2(hover_w, track_h),
        );
        painter.rect_filled(hover_rect, track_h * 0.5, hover_fill);
    }

    let progress = if max_frame == 0 {
        0.0
    } else {
        (session.clock.current_frame as f32 / max_frame as f32).clamp(0.0, 1.0)
    };
    let progress_rect = egui::Rect::from_min_size(
        egui::pos2(rect.min.x, center_y - track_h * 0.5),
        egui::vec2(rect.width() * progress, track_h),
    );
    painter.rect_filled(progress_rect, track_h * 0.5, t.accent);

    let thumb_radius = if active_hover { 6.5_f32 } else { 5.0_f32 };
    let thumb_x = if rect.width() >= thumb_radius * 2.0 {
        (rect.min.x + progress * rect.width())
            .clamp(rect.min.x + thumb_radius, rect.max.x - thumb_radius)
    } else {
        rect.center().x
    };
    let thumb_center = egui::pos2(thumb_x, center_y);
    painter.circle_filled(thumb_center, thumb_radius, Color32::WHITE);
    painter.circle_stroke(thumb_center, thumb_radius, Stroke::new(1.75_f32, t.accent));
}

/// Custom-painted Play / Pause icon button matching `panels.rs` video transport.
fn paint_play_pause_button(
    ui: &mut egui::Ui,
    playing: bool,
    s: &UiStrings,
    t: &StudioTokens,
) -> bool {
    let label = if playing { s.pause } else { s.play };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(32.0, 24.0), egui::Sense::click());
    let painter = ui.painter();
    if response.hovered() {
        painter.rect_filled(
            rect,
            egui::CornerRadius::same(StudioTokens::CONTROL_RADIUS),
            t.hover_bg,
        );
    }
    let color = if response.hovered() {
        t.accent
    } else {
        t.text_primary
    };
    let cx = rect.center().x;
    let cy = rect.center().y;
    if playing {
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(cx - 5.5, cy - 6.5), egui::vec2(3.5, 13.0)),
            1.0,
            color,
        );
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(cx + 2.0, cy - 6.5), egui::vec2(3.5, 13.0)),
            1.0,
            color,
        );
    } else {
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(cx - 6.0, cy - 6.5),
                egui::pos2(cx - 6.0, cy + 6.5),
                egui::pos2(cx + 7.5, cy),
            ],
            color,
            Stroke::NONE,
        ));
    }
    let clicked = response.clicked();
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(label);
    clicked
}

/// Custom-painted frame-step button (`|<` / `>|`) matching `panels.rs` video transport.
fn paint_step_button(
    ui: &mut egui::Ui,
    backwards: bool,
    tooltip: &'static str,
    t: &StudioTokens,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(26.0, 24.0), egui::Sense::click());
    let painter = ui.painter();
    if response.hovered() {
        painter.rect_filled(
            rect,
            egui::CornerRadius::same(StudioTokens::CONTROL_RADIUS),
            t.hover_bg,
        );
    }
    let color = if response.hovered() {
        t.accent
    } else {
        t.text_primary
    };
    let cx = rect.center().x;
    let cy = rect.center().y;
    if backwards {
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(cx - 8.5, cy - 6.0), egui::vec2(2.0, 12.0)),
            1.0,
            color,
        );
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(cx - 2.5, cy),
                egui::pos2(cx + 6.5, cy - 5.5),
                egui::pos2(cx + 6.5, cy + 5.5),
            ],
            color,
            Stroke::NONE,
        ));
    } else {
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(cx + 2.5, cy),
                egui::pos2(cx - 6.5, cy - 5.5),
                egui::pos2(cx - 6.5, cy + 5.5),
            ],
            color,
            Stroke::NONE,
        ));
        painter.rect_filled(
            egui::Rect::from_min_size(egui::pos2(cx + 6.5, cy - 6.0), egui::vec2(2.0, 12.0)),
            1.0,
            color,
        );
    }
    let clicked = response.clicked();
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip);
    clicked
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

/// Renders the XDTS track-mapping modal so the user can review or adjust how each
/// XDTS cell column maps onto the loaded cut's cel tracks (e.g. `A` -> `AL`).
pub fn show_xdts_import_modal(
    ctx: &Context,
    session: &mut CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = Vec::new();
    if session.pending_xdts_import.is_none() {
        return actions;
    }

    let cut_tracks = session.cut_mappable_tracks();
    let Some(pending) = session.pending_xdts_import.as_mut() else {
        return actions;
    };

    let mut open = true;
    egui::Window::new(s.checker_xdts_import_title)
        .id(egui::Id::new("anime_checker_xdts_import_modal"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_width(420.0)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            let table_count = pending.parsed.tables.len();
            if table_count == 0 {
                return;
            }
            if pending.selected_table_idx >= table_count {
                pending.selected_table_idx = 0;
            }

            let cur_dur = pending.parsed.tables[pending.selected_table_idx].duration;
            let tc_dur = format_timecode(u64::from(cur_dur), TimecodeFormat::AnimeSheet24);
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(&pending.file_name)
                        .strong()
                        .color(t.text_primary),
                );
                ui.label(
                    RichText::new(format!(
                        "— {cur_dur}{} ({tc_dur})",
                        s.checker_cut_length_frames
                    ))
                    .monospace()
                    .small()
                    .color(t.text_muted),
                );
            });

            if table_count > 1 {
                ui.add_space(4.0);
                let prev_idx = pending.selected_table_idx;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(s.checker_xdts_table_label)
                            .small()
                            .color(t.text_muted),
                    );
                    let cur_name = pending.parsed.tables[pending.selected_table_idx]
                        .name
                        .clone();
                    egui::ComboBox::from_id_salt("xdts_import_table_select")
                        .selected_text(cur_name)
                        .show_ui(ui, |ui| {
                            for (idx, tt) in pending.parsed.tables.iter().enumerate() {
                                ui.selectable_value(
                                    &mut pending.selected_table_idx,
                                    idx,
                                    format!(
                                        "{} ({}{})",
                                        tt.name, tt.duration, s.checker_cut_length_frames
                                    ),
                                );
                            }
                        });
                });
                if pending.selected_table_idx != prev_idx {
                    pending.rebuild_suggestions(&cut_tracks);
                }
            }

            ui.add_space(6.0);
            ui.separator();

            let xdts_tracks = &pending.parsed.tables[pending.selected_table_idx].tracks;
            if pending.track_mappings.len() != xdts_tracks.len() {
                pending.track_mappings.resize(xdts_tracks.len(), None);
            }

            egui::ScrollArea::vertical()
                .max_height(260.0)
                .show(ui, |ui| {
                    egui::Grid::new("xdts_track_mapping_grid")
                        .num_columns(3)
                        .spacing([10.0, 6.0])
                        .striped(true)
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(s.checker_xdts_source_col)
                                    .small()
                                    .strong()
                                    .color(t.text_muted),
                            );
                            ui.label("");
                            ui.label(
                                RichText::new(s.checker_xdts_target_col)
                                    .small()
                                    .strong()
                                    .color(t.text_muted),
                            );
                            ui.end_row();

                            for (idx, xtr) in xdts_tracks.iter().enumerate() {
                                let mapped = pending.track_mappings[idx];
                                let name_col = if mapped.is_some() {
                                    t.text_primary
                                } else {
                                    t.text_muted
                                };
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(&xtr.name).strong().color(name_col));
                                    ui.label(
                                        RichText::new(format!("({})", xtr.marks.len()))
                                            .monospace()
                                            .small()
                                            .color(t.text_muted),
                                    );
                                });
                                ui.label(RichText::new("→").color(t.text_muted));
                                let selected_label = mapped
                                    .and_then(|tid| {
                                        cut_tracks
                                            .iter()
                                            .find(|(id, _)| *id == tid)
                                            .map(|(_, label)| label.as_str())
                                    })
                                    .unwrap_or(s.checker_xdts_skip_track);
                                egui::ComboBox::from_id_salt(("xdts_map_row", idx))
                                    .width(190.0)
                                    .selected_text(selected_label)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(
                                            &mut pending.track_mappings[idx],
                                            None,
                                            s.checker_xdts_skip_track,
                                        );
                                        for (tid, label) in &cut_tracks {
                                            ui.selectable_value(
                                                &mut pending.track_mappings[idx],
                                                Some(*tid),
                                                label,
                                            );
                                        }
                                    });
                                ui.end_row();
                            }
                        });
                });

            ui.separator();
            ui.checkbox(&mut pending.apply_duration, s.checker_xdts_apply_duration);
            ui.checkbox(&mut pending.clear_existing, s.checker_xdts_clear_existing);
            ui.add_space(6.0);

            let any_mapped = pending.track_mappings.iter().any(Option::is_some);
            ui.horizontal(|ui| {
                ui.add_enabled_ui(any_mapped, |ui| {
                    if theme::primary_button(ui, s.checker_xdts_apply_btn, t).clicked() {
                        actions.push(CheckerAction::ApplyXdtsImport);
                    }
                });
                if theme::pill_button(ui, s.checker_cancel, false, t).clicked() {
                    actions.push(CheckerAction::CancelXdtsImport);
                }
            });
        });

    if !open {
        actions.push(CheckerAction::CancelXdtsImport);
    }

    actions
}

/// Renders the in-app Naming Rules Editor modal with live classification preview.
pub fn show_naming_editor_modal(
    ctx: &Context,
    session: &mut CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = Vec::new();
    let active_name = session.active_preset.preset.name.clone();
    let can_delete = session.saved_preset_names.contains(&active_name);
    let active_is_builtin = CheckerPreset::is_builtin_name(&active_name);
    let Some(editor) = session.naming_editor.as_mut() else {
        return actions;
    };

    let mut open = true;
    let is_ja = s.checker_edit_naming.contains('命');
    let title = if is_ja {
        "命名規則の編集（プリセット）"
    } else {
        "Edit Naming Rules (Preset)"
    };

    egui::Window::new(title)
        .id(egui::Id::new("anime_checker_naming_editor_modal"))
        .open(&mut open)
        .collapsible(false)
        .resizable(true)
        .default_width(560.0)
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .max_height(460.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(if is_ja { "プリセット名:" } else { "Preset Name:" })
                                .strong()
                                .color(t.text_primary),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut editor.preset_name)
                                .desired_width(240.0),
                        );
                        ui.label(
                            RichText::new(if is_ja {
                                "（別名にすると新規保存）"
                            } else {
                                "(new name saves a copy)"
                            })
                            .small()
                            .color(t.text_muted),
                        );
                    });

                    ui.add_space(6.0);
                    ui.separator();
                    ui.add_space(4.0);

                    ui.label(
                        RichText::new(if is_ja {
                            "セルパターン (cel_patterns / 1行1パターン・トークン: {cel} {num} {branch} {role} {*})"
                        } else {
                            "Cel Patterns (cel_patterns / 1 per line — tokens: {cel} {num} {branch} {role} {*})"
                        })
                        .small()
                        .strong()
                        .color(t.text_primary),
                    );
                    ui.add(
                        egui::TextEdit::multiline(&mut editor.cel_patterns_text)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .font(egui::TextStyle::Monospace)
                            .hint_text("{*}_{cel}_{num}{role}"),
                    );

                    ui.add_space(6.0);
                    egui::Grid::new("naming_editor_grid")
                        .num_columns(2)
                        .spacing([10.0, 6.0])
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(if is_ja {
                                    "修正ロール (roles)"
                                } else {
                                    "Correction Roles (roles)"
                                })
                                .small()
                                .color(t.text_primary),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut editor.roles_text)
                                    .desired_width(300.0)
                                    .font(egui::TextStyle::Monospace)
                                    .hint_text("e, s, k"),
                            );
                            ui.end_row();

                            ui.label(
                                RichText::new(if is_ja {
                                    "BG/LO接頭辞 (bg_prefixes)"
                                } else {
                                    "BG/LO Prefixes (bg_prefixes)"
                                })
                                .small()
                                .color(t.text_primary),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut editor.bg_prefixes_text)
                                    .desired_width(300.0)
                                    .font(egui::TextStyle::Monospace)
                                    .hint_text("BG, BOOK, LO"),
                            );
                            ui.end_row();

                            ui.label(
                                RichText::new(if is_ja {
                                    "シート正規表現 (timesheet_pattern)"
                                } else {
                                    "Timesheet Pattern (timesheet_pattern)"
                                })
                                .small()
                                .color(t.text_primary),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut editor.timesheet_pattern)
                                    .desired_width(300.0)
                                    .font(egui::TextStyle::Monospace),
                            );
                            ui.end_row();

                            ui.label(
                                RichText::new(if is_ja {
                                    "TPシートフォルダ (tp_timesheet_dir)"
                                } else {
                                    "TP Timesheet Folder (tp_timesheet_dir)"
                                })
                                .small()
                                .color(t.text_primary),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut editor.tp_timesheet_dir)
                                    .desired_width(300.0)
                                    .font(egui::TextStyle::Monospace)
                                    .hint_text("ts"),
                            );
                            ui.end_row();

                            ui.label(
                                RichText::new(if is_ja {
                                    "無視フォルダ (ignore_dirs)"
                                } else {
                                    "Ignore Folders (ignore_dirs)"
                                })
                                .small()
                                .color(t.text_primary),
                            );
                            ui.add(
                                egui::TextEdit::singleline(&mut editor.ignore_dirs_text)
                                    .desired_width(300.0)
                                    .font(egui::TextStyle::Monospace)
                                    .hint_text("pool, old, bak, tmp"),
                            );
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    ui.columns(3, |cols| {
                        cols[0].label(
                            RichText::new("bg_patterns")
                                .small()
                                .color(t.text_muted),
                        );
                        cols[0].add(
                            egui::TextEdit::multiline(&mut editor.bg_patterns_text)
                                .desired_rows(2)
                                .desired_width(f32::INFINITY)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("*BG*"),
                        );
                        cols[1].label(
                            RichText::new("timesheet_patterns")
                                .small()
                                .color(t.text_muted),
                        );
                        cols[1].add(
                            egui::TextEdit::multiline(&mut editor.timesheet_patterns_text)
                                .desired_rows(2)
                                .desired_width(f32::INFINITY)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("*sheet*{page}*"),
                        );
                        cols[2].label(
                            RichText::new("ignore_patterns")
                                .small()
                                .color(t.text_muted),
                        );
                        cols[2].add(
                            egui::TextEdit::multiline(&mut editor.ignore_patterns_text)
                                .desired_rows(2)
                                .desired_width(f32::INFINITY)
                                .font(egui::TextStyle::Monospace)
                                .hint_text("*_bak*"),
                        );
                    });

                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);

                    // Live classification preview
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(if is_ja {
                                "ライブ判定プレビュー"
                            } else {
                                "Live Classification Preview"
                            })
                            .small()
                            .strong()
                            .color(t.text_primary),
                        );
                        ui.add(
                            egui::TextEdit::singleline(&mut editor.custom_test_stem)
                                .desired_width(220.0)
                                .font(egui::TextStyle::Monospace)
                                .hint_text(if is_ja {
                                    "任意のファイル名(拡張子なし)でテスト…"
                                } else {
                                    "Test any filename stem…"
                                }),
                        );
                    });

                    let preview_rules = editor.to_naming_rules();
                    ui.add_space(4.0);
                    egui::Grid::new("naming_preview_grid")
                        .num_columns(3)
                        .spacing([10.0, 3.0])
                        .striped(true)
                        .show(ui, |ui| {
                            let custom_trimmed = editor.custom_test_stem.trim();
                            if !custom_trimmed.is_empty() {
                                render_preview_row(ui, &preview_rules, custom_trimmed, is_ja, t);
                            }
                            for stem in &editor.sample_stems {
                                render_preview_row(ui, &preview_rules, stem, is_ja, t);
                            }
                        });
                });

            if let Some(err) = editor.validation_error.as_deref() {
                ui.add_space(4.0);
                ui.label(
                    RichText::new(err)
                        .small()
                        .color(Color32::from_rgb(235, 95, 95)),
                );
            }

            ui.add_space(8.0);
            ui.separator();
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let save_label = if is_ja {
                    "保存して再読込"
                } else {
                    "Save & Reload"
                };
                if theme::primary_button(ui, save_label, t).clicked() {
                    actions.push(CheckerAction::SaveNamingEditor);
                }
                if theme::pill_button(ui, s.checker_cancel, false, t).clicked() {
                    actions.push(CheckerAction::CloseNamingEditor);
                }
                if can_delete {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let del_label = if active_is_builtin {
                            if is_ja {
                                "初期設定に戻す"
                            } else {
                                "Reset to Default"
                            }
                        } else if is_ja {
                            "プリセットを削除"
                        } else {
                            "Delete Preset"
                        };
                        if ui
                            .add(egui::Button::new(
                                RichText::new(del_label)
                                    .small()
                                    .color(Color32::from_rgb(225, 105, 105)),
                            ))
                            .clicked()
                        {
                            actions.push(CheckerAction::DeletePreset(active_name.clone()));
                        }
                    });
                }
            });
        });

    if !open {
        actions.push(CheckerAction::CloseNamingEditor);
    }

    actions
}

fn render_preview_row(
    ui: &mut egui::Ui,
    rules: &anime_checker::NamingRules,
    stem: &str,
    is_ja: bool,
    t: &StudioTokens,
) {
    let (kind, detail) = NamingEditorState::preview_classification(rules, stem);
    let (badge, color) = match kind {
        NamingPreviewKind::CelCustom => (if is_ja { "セル" } else { "Cel" }, t.accent),
        NamingPreviewKind::Bg => ("BG / LO", Color32::from_rgb(95, 190, 145)),
        NamingPreviewKind::Timesheet => (
            if is_ja { "シート" } else { "Sheet" },
            Color32::from_rgb(225, 175, 85),
        ),
        NamingPreviewKind::Ignored => (
            if is_ja { "除外" } else { "Ignore" },
            Color32::from_rgb(215, 110, 110),
        ),
        NamingPreviewKind::StandardFallback => {
            (if is_ja { "標準パーサ" } else { "Standard" }, t.text_muted)
        }
    };
    ui.label(
        RichText::new(stem)
            .monospace()
            .small()
            .color(t.text_primary),
    );
    ui.label(RichText::new(badge).small().strong().color(color));
    ui.label(
        RichText::new(detail)
            .monospace()
            .small()
            .color(t.text_muted),
    );
    ui.end_row();
}
