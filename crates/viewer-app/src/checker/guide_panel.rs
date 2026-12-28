#![forbid(unsafe_code)]

//! Collapsible 2-tab left layer panel for Anime Checker Mode, visually unified
//! with StAnish View's PSD Layer Panel (`panels.rs`: `LAYER_ROW_HEIGHT = 28.0`,
//! shared top selected-layer opacity & blend card, custom vector disclosure
//! chevrons, custom vector eye visibility toggles, and segmented inspector tabs).
//!
//! - Tab 1 (**レイヤー / Layers**):
//!   - Shared PSD-style selected-layer control card at the top controlling both
//!     Cel Groups (`A`, `B`, `C`…) and `LO / BG / BOOK` items identically
//!     (name, blend pill, realtime `0%..=100%` `theme::studio_slider` opacity).
//!   - Cel track groups (`A`, `B`, `C (R1)`…) with track-level eye toggle,
//!     collapse chevron, count badge, optional dimmed `%` tag, blend pill, and
//!     inline Z-order `↑`/`↓`.
//!   - Indented child rows (`AL_1.png`, `AL_1e.png [e]`…) with individual file
//!     eye toggles:
//!     - **Single-click**: jumps timeline to the cel's placed frame (or selects
//!       track with a notice if unplaced).
//!     - **Double-click**: toggles Solo Inspect (`ToggleSoloPreview`).
//!     - Clicking the eye icon only toggles visibility (never jumps or solos).
//!   - **`LO / BG / BOOK`** group (XDTS / CLIP STUDIO PAINT convention) with eye
//!     toggle, blend pill, full-length pin vs timeline expansion, quick Z
//!     placement (`Top` / `Mid` / `Bot`), single-click jump/select, and
//!     double-click Solo Inspect.
//!   - Collapsible **Timesheets** section with overlay eye toggle and click Solo Inspect.
//! - Tab 2 (**Z順・補正 / Z-Order**): Unified top-to-bottom Z-order stack with
//!   eye toggles and active-track non-destructive blend/offset/scale controls.

use std::path::Path;

use anime_checker::{
    BlendMode, CelNumber, LayerTransform, TrackId, WorkStage, ZLayerId, ZQuickPlacement,
    ZloPlacement,
};
use eframe::egui::{self, Color32, Context, CornerRadius, RichText, Stroke, Ui};

use crate::i18n::UiStrings;
use crate::panels::LAYER_ROW_HEIGHT;
use crate::theme::{self, StudioTokens};

use super::session::{CheckerSession, LeftPanelTab};
use super::CheckerAction;

/// Renders the collapsible 2-tab left layer/Z-order panel when enabled.
pub fn show_guide_panel(
    ctx: &Context,
    session: &CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = Vec::new();
    if !session.show_guide_panel {
        return actions;
    }

    egui::SidePanel::left("anime_checker_guide_panel")
        .resizable(true)
        .default_width(276.0)
        .width_range(220.0..=400.0)
        .frame(
            egui::Frame::NONE
                .fill(t.panel_bg)
                .stroke(Stroke::new(1.0_f32, t.border))
                .inner_margin(egui::Margin::symmetric(8, 8)),
        )
        .show(ctx, |ui| {
            // Compact panel header + segmented 2-tab bar matching `panels.rs` unified inspector.
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(s.layers)
                        .strong()
                        .size(12.5)
                        .color(t.text_primary),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("×")
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .clicked()
                    {
                        actions.push(CheckerAction::ToggleGuidePanel);
                    }
                });
            });
            ui.add_space(4.0);

            if let Some(show_layers) = theme::segmented_inspector_tabs(
                ui,
                session.left_panel_tab == LeftPanelTab::Assets,
                s.checker_assets_tab,
                s.checker_guide_panel,
                true,
                t,
            ) {
                let next_tab = if show_layers {
                    LeftPanelTab::Assets
                } else {
                    LeftPanelTab::GuideAndZOrder
                };
                actions.push(CheckerAction::SelectLeftPanelTab(next_tab));
            }
            ui.add_space(6.0);

            let Some(cut) = session.cut.as_ref() else {
                ui.label(
                    RichText::new(s.checker_drop_hint)
                        .small()
                        .color(t.text_muted),
                );
                return;
            };

            // Keep the shared PSD-style selected-layer opacity card pinned above the
            // scrollable layer list (identical to `panels.rs::render_layers_tab`).
            if session.left_panel_tab == LeftPanelTab::Assets {
                render_selected_layer_opacity_card(ui, session, cut, s, t, &mut actions);
                if cut.stage == WorkStage::Tp && !cut.tracks.is_empty() {
                    let all_pure_white = cut.tracks.iter().all(|tr| {
                        session
                            .track_blends
                            .get(&tr.track_id)
                            .copied()
                            .unwrap_or(tr.default_blend)
                            == BlendMode::PureWhiteKey
                    });
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(4.0, 0.0);
                        if paint_compact_chip(ui, "255白抜き", all_pure_white, t)
                            .on_hover_text("RGB(255,255,255) のみを透過（TP抜き白）")
                            .clicked()
                        {
                            let next = if all_pure_white {
                                BlendMode::Alpha
                            } else {
                                BlendMode::PureWhiteKey
                            };
                            for tr in &cut.tracks {
                                actions.push(CheckerAction::SetTrackBlend(tr.track_id, next));
                            }
                        }
                    });
                }
                let cut_roles = session.cut_correction_roles();
                if !cut_roles.is_empty() {
                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(3.0, 3.0);
                        ui.label(
                            RichText::new(s.checker_roles_label)
                                .small()
                                .color(t.text_muted),
                        );
                        for role in &cut_roles {
                            let visible = !session.hidden_roles.contains(role);
                            if paint_compact_chip(ui, role, visible, t)
                                .on_hover_text(s.checker_toggle_visibility)
                                .clicked()
                            {
                                actions.push(CheckerAction::ToggleRoleVisible(role.clone()));
                            }
                        }
                    });
                }
                ui.add_space(4.0);
            }

            egui::ScrollArea::vertical()
                .id_salt("checker_layer_panel_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| match session.left_panel_tab {
                    LeftPanelTab::Assets => {
                        render_layers_tab(ui, session, cut, s, t, &mut actions);
                    }
                    LeftPanelTab::GuideAndZOrder => {
                        render_zorder_and_transform_tab(ui, session, cut, s, t, &mut actions);
                    }
                });
        });

    actions
}

/// Shared PSD-style selected-layer control strip (matching `panels.rs` lines 1882-1944)
/// supporting both Cel Groups (`A`, `B`, `C`…) and `LO / BG / BOOK` items uniformly.
fn render_selected_layer_opacity_card(
    ui: &mut Ui,
    session: &CheckerSession,
    cut: &anime_checker::ParsedCut,
    s: &UiStrings,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    enum ActiveTarget<'a> {
        CelTrack {
            track: &'a anime_checker::CelTrackData,
            blend: BlendMode,
            opacity: f32,
        },
        LoBgBook {
            zlo: &'a anime_checker::ZloItem,
        },
    }

    let target = session
        .selected_layer_zlo
        .and_then(|zid| cut.zlo_items.iter().find(|z| z.id == zid))
        .map(|zlo| ActiveTarget::LoBgBook { zlo })
        .or_else(|| {
            session
                .active_track_id
                .and_then(|tid| cut.tracks.iter().find(|tr| tr.track_id == tid))
                .or_else(|| cut.tracks.first())
                .map(|track| {
                    let blend = session
                        .track_blends
                        .get(&track.track_id)
                        .copied()
                        .unwrap_or(track.default_blend);
                    let opacity = session
                        .track_opacities
                        .get(&track.track_id)
                        .copied()
                        .unwrap_or(1.0);
                    ActiveTarget::CelTrack {
                        track,
                        blend,
                        opacity,
                    }
                })
        })
        .or_else(|| {
            cut.zlo_items
                .first()
                .map(|zlo| ActiveTarget::LoBgBook { zlo })
        });

    let Some(target) = target else {
        return;
    };

    let (display_name, cur_blend, cur_opacity) = match &target {
        ActiveTarget::CelTrack {
            track,
            blend,
            opacity,
        } => (track.display_label(), *blend, *opacity),
        ActiveTarget::LoBgBook { zlo } => (zlo.name.clone(), zlo.blend_mode, zlo.opacity),
    };

    egui::Frame::NONE
        .fill(t.surface_bg)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(StudioTokens::ISLAND_RADIUS))
        .inner_margin(egui::Margin::symmetric(10, 8))
        .shadow(theme::island_shadow(t))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(&display_name)
                            .strong()
                            .size(12.5)
                            .color(t.text_primary),
                    )
                    .truncate(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if paint_blend_pill(ui, cur_blend, s.checker_cycle_blend, t).clicked() {
                        let next = next_blend_mode(cur_blend);
                        match &target {
                            ActiveTarget::CelTrack { track, .. } => {
                                actions.push(CheckerAction::SetTrackBlend(track.track_id, next));
                            }
                            ActiveTarget::LoBgBook { zlo } => {
                                actions.push(CheckerAction::SetZloBlend(zlo.id, next));
                            }
                        }
                    }
                });
            });
            ui.add_space(4.0);
            let mut percent_f = (cur_opacity.clamp(0.0, 1.0) * 100.0).round();
            ui.horizontal(|ui| {
                ui.label(RichText::new(s.opacity).color(t.text_muted).size(11.0));
                let slider_w = (ui.available_width() - 44.0).max(56.0);
                let resp = theme::studio_slider(ui, &mut percent_f, 0.0..=100.0, slider_w, t);
                let percent = percent_f.round().clamp(0.0, 100.0) as u8;
                ui.add_sized(
                    [34.0, 18.0],
                    egui::Label::new(
                        RichText::new(format!("{percent}%"))
                            .monospace()
                            .color(t.text_primary)
                            .size(11.0),
                    ),
                );
                if resp.changed() {
                    let next_op = (f32::from(percent) / 100.0).clamp(0.0, 1.0);
                    match &target {
                        ActiveTarget::CelTrack { track, .. } => {
                            actions.push(CheckerAction::SetTrackOpacity {
                                track_id: track.track_id,
                                opacity: next_op,
                            });
                        }
                        ActiveTarget::LoBgBook { zlo } => {
                            actions.push(CheckerAction::SetZloOpacity(zlo.id, next_op));
                        }
                    }
                }
            });
        });
}

fn render_layers_tab(
    ui: &mut Ui,
    session: &CheckerSession,
    cut: &anime_checker::ParsedCut,
    s: &UiStrings,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    ui.spacing_mut().item_spacing.y = 1.0;

    // 1. Cel track groups in top-to-bottom Z-order (default Z -> A, topmost first)
    let z_layers = cut.z_order.layers();
    let z_len = z_layers.len();
    let mut ordered_tracks: Vec<&anime_checker::CelTrackData> =
        Vec::with_capacity(cut.tracks.len());
    for z_entry in z_layers.iter().rev() {
        if let ZLayerId::CelTrack(tid) = *z_entry {
            if let Some(track) = cut.tracks.iter().find(|tr| tr.track_id == tid) {
                ordered_tracks.push(track);
            }
        }
    }
    for track in cut.tracks.iter().rev() {
        if !ordered_tracks
            .iter()
            .any(|tr| tr.track_id == track.track_id)
        {
            ordered_tracks.push(track);
        }
    }

    let drag_z_mem_id = egui::Id::new("checker_layer_drag_z_idx");
    let mut dragging_z: Option<usize> = ui.memory(|m| m.data.get_temp(drag_z_mem_id));
    let pointer_pos = ui.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()));
    let mut track_row_rects: Vec<(usize, egui::Rect)> = Vec::with_capacity(ordered_tracks.len());

    for track in ordered_tracks {
        let group_key = format!("track_{}", track.track_id.0);
        let collapsed = is_group_collapsed(ui.ctx(), &cut.root_dir, &group_key, false);
        let track_visible = !session.hidden_tracks.contains(&track.track_id);
        let is_selected =
            session.selected_layer_zlo.is_none() && session.active_track_id == Some(track.track_id);
        let cur_blend = session
            .track_blends
            .get(&track.track_id)
            .copied()
            .unwrap_or(track.default_blend);
        let cur_opacity = session
            .track_opacities
            .get(&track.track_id)
            .copied()
            .unwrap_or(1.0);
        let opacity_pct = (cur_opacity.clamp(0.0, 1.0) * 100.0).round() as u8;
        let z_idx = z_layers
            .iter()
            .position(|id| *id == ZLayerId::CelTrack(track.track_id));

        // 28 px PSD-style cel group header row (supports drag-and-drop Z-order reordering)
        ui.push_id(("cel_group", track.track_id.0), |ui| {
            let (rect, row_resp) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
                egui::Sense::click_and_drag(),
            );
            if let Some(idx) = z_idx {
                track_row_rects.push((idx, rect));
            }
            let is_dragging_self = z_idx.is_some() && dragging_z == z_idx;
            paint_layer_row_bg(ui, rect, is_selected || is_dragging_self, false, t);
            if let (Some(src_idx), Some(dst_idx), Some(pos)) = (dragging_z, z_idx, pointer_pos) {
                if src_idx != dst_idx && rect.contains(pos) {
                    let line_y = if pos.y < rect.center().y {
                        rect.min.y
                    } else {
                        rect.max.y
                    };
                    ui.painter().line_segment(
                        [
                            egui::pos2(rect.min.x + 4.0, line_y),
                            egui::pos2(rect.max.x - 4.0, line_y),
                        ],
                        Stroke::new(2.0_f32, t.accent),
                    );
                }
            }

            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            child.spacing_mut().item_spacing.x = 2.0;
            let mut sub_button_clicked = false;

            child.add_space(4.0);
            if paint_disclosure_chevron(&mut child, collapsed, t).clicked() {
                sub_button_clicked = true;
                toggle_group_collapsed(child.ctx(), &cut.root_dir, &group_key, false);
            }
            if paint_eye_toggle(
                &mut child,
                track_visible,
                false,
                s.checker_toggle_visibility,
                t,
            )
            .clicked()
            {
                sub_button_clicked = true;
                actions.push(CheckerAction::ToggleTrackVisible(track.track_id));
            }

            let label_text = format!("{} ({})", track.display_label(), track.cel_sets.len());
            let name_color = if track_visible {
                t.text_primary
            } else {
                t.text_muted
            };
            let name_resp = child
                .add(
                    egui::Label::new(
                        RichText::new(&label_text)
                            .strong()
                            .size(12.0)
                            .color(name_color),
                    )
                    .truncate()
                    .sense(egui::Sense::click_and_drag()),
                )
                .on_hover_text(&label_text);

            child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.add_space(4.0);
                if let Some(idx) = z_idx {
                    if paint_micro_arrow(ui, false, idx > 0, t).clicked() {
                        sub_button_clicked = true;
                        actions.push(CheckerAction::MoveZLayer {
                            from: idx,
                            to: idx - 1,
                        });
                    }
                    if paint_micro_arrow(ui, true, idx + 1 < z_len, t).clicked() {
                        sub_button_clicked = true;
                        actions.push(CheckerAction::MoveZLayer {
                            from: idx,
                            to: idx + 1,
                        });
                    }
                }
                if paint_blend_pill(ui, cur_blend, s.checker_cycle_blend, t).clicked() {
                    sub_button_clicked = true;
                    actions.push(CheckerAction::SetTrackBlend(
                        track.track_id,
                        next_blend_mode(cur_blend),
                    ));
                }
                let is_solo_track = session.solo_track_id == Some(track.track_id);
                if paint_compact_chip(ui, "S", is_solo_track, t)
                    .on_hover_text(s.checker_solo_track_hint)
                    .clicked()
                {
                    sub_button_clicked = true;
                    actions.push(CheckerAction::ToggleSoloTrack(track.track_id));
                }
                if opacity_pct < 100 {
                    ui.label(
                        RichText::new(format!("{opacity_pct}%"))
                            .monospace()
                            .size(10.0)
                            .color(t.text_muted),
                    );
                }
            });

            if !sub_button_clicked {
                if let Some(idx) = z_idx {
                    if row_resp.drag_started_by(egui::PointerButton::Primary)
                        || name_resp.drag_started_by(egui::PointerButton::Primary)
                    {
                        dragging_z = Some(idx);
                    }
                    if row_resp.dragged_by(egui::PointerButton::Primary)
                        || name_resp.dragged_by(egui::PointerButton::Primary)
                    {
                        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
                    }
                }
                if row_resp.clicked() || name_resp.clicked() {
                    actions.push(CheckerAction::SelectActiveTrack(track.track_id));
                }
            }
        });

        if !collapsed {
            for (cel_num, cel_set) in &track.cel_sets {
                let ordered = cel_set.ordered_layers(&session.active_preset.naming.roles);
                if ordered.len() <= 1 {
                    if let Some(entry) = ordered.first() {
                        render_file_layer_row(
                            ui,
                            session,
                            &entry.path,
                            1,
                            Some(&cel_num.to_string()),
                            &entry.roles,
                            Some((track.track_id, cel_num)),
                            None,
                            track_visible,
                            s,
                            t,
                            actions,
                        );
                    }
                } else {
                    let sub_key = format!("cel_{}_{cel_num}", track.track_id.0);
                    let sub_collapsed = is_group_collapsed(ui.ctx(), &cut.root_dir, &sub_key, true);
                    let any_visible = ordered
                        .iter()
                        .any(|e| !session.hidden_paths.contains(&e.path));

                    let is_cel_solo = session.solo_preview_cel.as_ref()
                        == Some(&(track.track_id, cel_num.clone()));
                    ui.push_id(("cel_sub", track.track_id.0, cel_num.to_string()), |ui| {
                        let (rect, row_resp) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
                            egui::Sense::click(),
                        );
                        paint_layer_row_bg(ui, rect, false, is_cel_solo, t);
                        let mut child = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(rect)
                                .layout(egui::Layout::left_to_right(egui::Align::Center)),
                        );
                        child.spacing_mut().item_spacing.x = 2.0;
                        let mut sub_button_clicked = false;

                        child.add_space(12.0 + 4.0);
                        if paint_disclosure_chevron(&mut child, sub_collapsed, t).clicked() {
                            sub_button_clicked = true;
                            toggle_group_collapsed(child.ctx(), &cut.root_dir, &sub_key, true);
                        }
                        if paint_eye_toggle(
                            &mut child,
                            any_visible,
                            !track_visible,
                            s.checker_toggle_visibility,
                            t,
                        )
                        .clicked()
                        {
                            sub_button_clicked = true;
                            for entry in &ordered {
                                let is_vis = !session.hidden_paths.contains(&entry.path);
                                if any_visible == is_vis {
                                    actions
                                        .push(CheckerAction::TogglePathVisible(entry.path.clone()));
                                }
                            }
                        }

                        let sub_label = format!("#{cel_num} ({})", ordered.len());
                        let sub_resp = child.add(
                            egui::Label::new(
                                RichText::new(sub_label).monospace().size(11.5).color(
                                    if is_cel_solo {
                                        t.warning_text
                                    } else if track_visible && any_visible {
                                        t.text_primary
                                    } else {
                                        t.text_muted
                                    },
                                ),
                            )
                            .truncate()
                            .sense(egui::Sense::click()),
                        );
                        if is_cel_solo {
                            child.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.add_space(4.0);
                                    ui.label(
                                        RichText::new(s.checker_solo_prefix)
                                            .color(t.warning_text)
                                            .size(10.0),
                                    );
                                },
                            );
                        }

                        if !sub_button_clicked {
                            let dbl = row_resp.double_clicked() || sub_resp.double_clicked();
                            let click = row_resp.clicked() || sub_resp.clicked();
                            if dbl {
                                actions.push(CheckerAction::SelectActiveTrack(track.track_id));
                                actions.push(CheckerAction::ToggleSoloCelGroup {
                                    track_id: track.track_id,
                                    cel_number: cel_num.clone(),
                                });
                            } else if click {
                                actions.push(CheckerAction::JumpToCel {
                                    track_id: track.track_id,
                                    cel_number: cel_num.clone(),
                                });
                            }
                        }
                    });

                    if !sub_collapsed {
                        for entry in ordered.into_iter().rev() {
                            render_file_layer_row(
                                ui,
                                session,
                                &entry.path,
                                2,
                                None,
                                &entry.roles,
                                Some((track.track_id, cel_num)),
                                None,
                                track_visible,
                                s,
                                t,
                                actions,
                            );
                        }
                    }
                }
            }
        }
    }

    if let Some(src_idx) = dragging_z {
        if !ui.input(|i| i.pointer.primary_down()) {
            if let Some(pos) = pointer_pos {
                if let Some((dst_idx, rect)) = track_row_rects
                    .iter()
                    .find(|(idx, r)| *idx != src_idx && r.contains(pos))
                {
                    // Panel displays top-to-bottom (higher z_idx = higher on screen).
                    let place_above = pos.y < rect.center().y;
                    let target_idx = if place_above {
                        if src_idx < *dst_idx {
                            *dst_idx
                        } else {
                            (*dst_idx + 1).min(z_len.saturating_sub(1))
                        }
                    } else if src_idx > *dst_idx {
                        *dst_idx
                    } else {
                        dst_idx.saturating_sub(1)
                    };
                    if target_idx != src_idx {
                        actions.push(CheckerAction::MoveZLayer {
                            from: src_idx,
                            to: target_idx,
                        });
                    }
                }
            }
            dragging_z = None;
        }
    }
    ui.memory_mut(|m| {
        if let Some(idx) = dragging_z {
            m.data.insert_temp(drag_z_mem_id, idx);
        } else {
            m.data.remove::<usize>(drag_z_mem_id);
        }
    });

    // 2. LO / BG / BOOK section (XDTS / CLIP STUDIO PAINT industry-standard naming)
    if !cut.zlo_items.is_empty() {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(2.0);

        let zlo_group_key = "lo_bg_book_section";
        let zlo_collapsed = is_group_collapsed(ui.ctx(), &cut.root_dir, zlo_group_key, false);
        let any_zlo_visible = cut.zlo_items.iter().any(|z| z.visible);

        ui.push_id("lo_bg_book_header", |ui| {
            let (rect, row_resp) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
                egui::Sense::click(),
            );
            paint_layer_row_bg(ui, rect, false, false, t);
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            child.spacing_mut().item_spacing.x = 2.0;
            let mut sub_button_clicked = false;

            child.add_space(4.0);
            if paint_disclosure_chevron(&mut child, zlo_collapsed, t).clicked() {
                sub_button_clicked = true;
                toggle_group_collapsed(child.ctx(), &cut.root_dir, zlo_group_key, false);
            }
            if paint_eye_toggle(
                &mut child,
                any_zlo_visible,
                false,
                s.checker_toggle_visibility,
                t,
            )
            .clicked()
            {
                sub_button_clicked = true;
                for zlo in &cut.zlo_items {
                    if zlo.visible == any_zlo_visible {
                        actions.push(CheckerAction::ToggleZloVisible(zlo.id));
                    }
                }
            }
            child.add(
                egui::Label::new(
                    RichText::new(format!(
                        "{} ({})",
                        s.checker_lo_bg_book_group,
                        cut.zlo_items.len()
                    ))
                    .strong()
                    .size(12.0)
                    .color(if any_zlo_visible {
                        t.text_primary
                    } else {
                        t.text_muted
                    }),
                )
                .truncate(),
            );
            if !sub_button_clicked && row_resp.clicked() {
                toggle_group_collapsed(ui.ctx(), &cut.root_dir, zlo_group_key, false);
            }
        });

        if !zlo_collapsed {
            for zlo in &cut.zlo_items {
                render_lo_bg_book_item(ui, session, cut, zlo, s, t, actions);
            }
        }
    }

    // 3. Timesheets section (collapsible list at the bottom; click for Solo Inspect)
    if !cut.timesheets.is_empty() {
        ui.add_space(6.0);
        ui.separator();
        ui.add_space(2.0);

        let ts_group_key = "timesheets_section";
        let ts_collapsed = is_group_collapsed(ui.ctx(), &cut.root_dir, ts_group_key, false);

        ui.push_id("timesheets_header", |ui| {
            let (rect, row_resp) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
                egui::Sense::click(),
            );
            paint_layer_row_bg(ui, rect, false, false, t);
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            child.spacing_mut().item_spacing.x = 2.0;
            let mut sub_button_clicked = false;

            child.add_space(4.0);
            if paint_disclosure_chevron(&mut child, ts_collapsed, t).clicked() {
                sub_button_clicked = true;
                toggle_group_collapsed(child.ctx(), &cut.root_dir, ts_group_key, false);
            }
            if paint_eye_toggle(
                &mut child,
                session.show_timesheet_overlay,
                false,
                s.checker_sheet_overlay,
                t,
            )
            .clicked()
            {
                sub_button_clicked = true;
                actions.push(CheckerAction::ToggleTimesheetVisible);
            }
            child.add(
                egui::Label::new(
                    RichText::new(format!(
                        "{} ({})",
                        s.checker_timesheets_group,
                        cut.timesheets.len()
                    ))
                    .strong()
                    .size(12.0)
                    .color(if session.show_timesheet_overlay {
                        t.text_primary
                    } else {
                        t.text_muted
                    }),
                )
                .truncate(),
            );
            if !sub_button_clicked && row_resp.clicked() {
                toggle_group_collapsed(ui.ctx(), &cut.root_dir, ts_group_key, false);
            }
        });

        if !ts_collapsed {
            for ts in &cut.timesheets {
                let is_solo = session.solo_preview_path.as_deref() == Some(ts.path.as_path());
                let file_name = ts
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("sheet");
                let label = format!("P{}  {file_name}", ts.page_number);

                ui.push_id(("ts_page", ts.page_number, file_name), |ui| {
                    let (rect, row_resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
                        egui::Sense::click(),
                    );
                    paint_layer_row_bg(ui, rect, false, is_solo, t);
                    let mut child = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    child.add_space(12.0 + 20.0);
                    let name_resp = child
                        .add(
                            egui::Label::new(RichText::new(&label).size(12.0).color(if is_solo {
                                t.warning_text
                            } else {
                                t.text_primary
                            }))
                            .truncate()
                            .sense(egui::Sense::click()),
                        )
                        .on_hover_text(file_name);
                    if row_resp.clicked() || name_resp.clicked() {
                        actions.push(CheckerAction::ToggleSoloPreview(ts.path.clone()));
                    }
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_file_layer_row(
    ui: &mut Ui,
    session: &CheckerSession,
    path: &Path,
    depth: usize,
    number_prefix: Option<&str>,
    roles: &[String],
    jump_target: Option<(anime_checker::TrackId, &CelNumber)>,
    zlo_select: Option<anime_checker::ZloId>,
    parent_visible: bool,
    s: &UiStrings,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    let is_solo = session.solo_preview_path.as_deref() == Some(path);
    let file_visible = !session.hidden_paths.contains(path);
    let effective_visible = parent_visible && file_visible;
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");

    ui.push_id(("file_row", path), |ui| {
        let (rect, row_resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
            egui::Sense::click(),
        );
        paint_layer_row_bg(ui, rect, false, is_solo, t);

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        child.spacing_mut().item_spacing.x = 2.0;
        let mut sub_button_clicked = false;

        child.add_space(depth as f32 * 12.0 + 4.0);
        child.add_space(16.0); // Chevron column alignment (matching `panels.rs`)

        // Eye toggle: ONLY toggles visibility (never triggers jump or Solo Preview).
        if paint_eye_toggle(
            &mut child,
            file_visible,
            !parent_visible,
            s.checker_toggle_visibility,
            t,
        )
        .clicked()
        {
            sub_button_clicked = true;
            actions.push(CheckerAction::TogglePathVisible(path.to_path_buf()));
        }

        let mut display = String::new();
        if let Some(num) = number_prefix {
            display.push_str(&format!("[{num}] "));
        }
        display.push_str(file_name);

        let name_color = if is_solo {
            t.warning_text
        } else if effective_visible {
            t.text_primary
        } else {
            t.text_muted
        };

        let name_resp = child
            .add(
                egui::Label::new(RichText::new(&display).size(12.0).color(name_color))
                    .truncate()
                    .sense(egui::Sense::click()),
            )
            .on_hover_text(file_name);

        let mut badge_clicked = false;
        let mut badge_dbl = false;
        child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(4.0);
            if is_solo {
                let solo_lbl = ui.add(
                    egui::Label::new(
                        RichText::new(s.checker_solo_prefix)
                            .color(t.warning_text)
                            .size(10.0),
                    )
                    .sense(egui::Sense::click()),
                );
                if solo_lbl.double_clicked() {
                    badge_dbl = true;
                } else if solo_lbl.clicked() {
                    badge_clicked = true;
                }
            }
            if !roles.is_empty() {
                let role_lbl = ui.add(
                    egui::Label::new(
                        RichText::new(format!("[{}]", roles.join(",")))
                            .color(if effective_visible {
                                t.accent_hover
                            } else {
                                t.text_muted
                            })
                            .size(10.0),
                    )
                    .sense(egui::Sense::click()),
                );
                if role_lbl.double_clicked() {
                    badge_dbl = true;
                } else if role_lbl.clicked() {
                    badge_clicked = true;
                }
            }
        });

        if !sub_button_clicked {
            let dbl = row_resp.double_clicked() || name_resp.double_clicked() || badge_dbl;
            let click = row_resp.clicked() || name_resp.clicked() || badge_clicked;
            if dbl {
                if let Some(zid) = zlo_select {
                    actions.push(CheckerAction::SelectZloLayer(zid));
                } else if let Some((tid, _)) = jump_target {
                    actions.push(CheckerAction::SelectActiveTrack(tid));
                }
                actions.push(CheckerAction::ToggleSoloPreview(path.to_path_buf()));
            } else if click {
                if let Some((tid, num)) = jump_target {
                    actions.push(CheckerAction::JumpToCel {
                        track_id: tid,
                        cel_number: num.clone(),
                    });
                } else if let Some(zid) = zlo_select {
                    actions.push(CheckerAction::SelectZloLayer(zid));
                }
            }
        }
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ZloZPlacementState {
    Bottom,
    Top,
    AboveTrack(TrackId),
}

fn zlo_z_placement_state(cut: &anime_checker::ParsedCut, z_id: ZLayerId) -> ZloZPlacementState {
    let layers = cut.z_order.layers();
    let Some(my_pos) = layers.iter().position(|id| *id == z_id) else {
        return ZloZPlacementState::Bottom;
    };
    let cel_positions: Vec<(usize, TrackId)> = layers
        .iter()
        .enumerate()
        .filter_map(|(idx, id)| match *id {
            ZLayerId::CelTrack(tid) => Some((idx, tid)),
            _ => None,
        })
        .collect();
    let (Some(&(first_cel_idx, _)), Some(&(last_cel_idx, _))) =
        (cel_positions.first(), cel_positions.last())
    else {
        return if my_pos + 1 == layers.len() && layers.len() > 1 {
            ZloZPlacementState::Top
        } else {
            ZloZPlacementState::Bottom
        };
    };
    if my_pos < first_cel_idx {
        ZloZPlacementState::Bottom
    } else if my_pos > last_cel_idx {
        ZloZPlacementState::Top
    } else if let Some(&(_, below_tid)) = cel_positions.iter().rev().find(|(idx, _)| *idx < my_pos)
    {
        ZloZPlacementState::AboveTrack(below_tid)
    } else {
        ZloZPlacementState::Bottom
    }
}

fn format_above_cel_label(cel_name: &str, s: &UiStrings) -> String {
    if s.checker_z_top == "Top" {
        format!("Above {cel_name}")
    } else {
        format!("{cel_name} の上")
    }
}

fn render_lo_bg_book_item(
    ui: &mut Ui,
    session: &CheckerSession,
    cut: &anime_checker::ParsedCut,
    zlo: &anime_checker::ZloItem,
    s: &UiStrings,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    let ordered = zlo
        .cel_set
        .ordered_layers(&session.active_preset.naming.roles);
    let has_children = ordered.len() > 1;
    let item_key = format!("zlo_item_{}", zlo.id.0);
    let collapsed = is_group_collapsed(ui.ctx(), &cut.root_dir, &item_key, true);
    let primary_path = ordered.last().map(|e| e.path.as_path());
    let is_solo = primary_path.is_some_and(|p| session.solo_preview_path.as_deref() == Some(p));
    let is_selected = session.selected_layer_zlo == Some(zlo.id);
    let pinned = matches!(zlo.placement, ZloPlacement::PinnedFullLength);
    let opacity_pct = (zlo.opacity.clamp(0.0, 1.0) * 100.0).round() as u8;
    let timeline_track_id = match zlo.placement {
        ZloPlacement::TimelineTrack(tid) => Some(tid),
        ZloPlacement::PinnedFullLength => None,
    };
    let z_id = match zlo.placement {
        ZloPlacement::PinnedFullLength => ZLayerId::ZloPinned(zlo.id),
        ZloPlacement::TimelineTrack(tid) => ZLayerId::ZloTrack(zlo.id, tid),
    };

    // Main 28 px PSD-style LO / BG / BOOK row (opacity is unified in the top PSD card)
    ui.push_id(("lo_bg_row", zlo.id.0), |ui| {
        let (rect, row_resp) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
            egui::Sense::click(),
        );
        paint_layer_row_bg(ui, rect, is_selected, is_solo, t);

        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        child.spacing_mut().item_spacing.x = 2.0;
        let mut sub_button_clicked = false;

        child.add_space(12.0 + 4.0);
        if has_children {
            if paint_disclosure_chevron(&mut child, collapsed, t).clicked() {
                sub_button_clicked = true;
                toggle_group_collapsed(child.ctx(), &cut.root_dir, &item_key, true);
            }
        } else {
            child.add_space(16.0);
        }

        if paint_eye_toggle(
            &mut child,
            zlo.visible,
            false,
            s.checker_toggle_visibility,
            t,
        )
        .clicked()
        {
            sub_button_clicked = true;
            actions.push(CheckerAction::ToggleZloVisible(zlo.id));
        }

        let name_color = if is_solo {
            t.warning_text
        } else if zlo.visible {
            t.text_primary
        } else {
            t.text_muted
        };
        let name_resp = child
            .add(
                egui::Label::new(RichText::new(&zlo.name).size(12.0).color(name_color))
                    .truncate()
                    .sense(egui::Sense::click()),
            )
            .on_hover_text(&zlo.name);

        let z_state = zlo_z_placement_state(cut, z_id);
        let current_label = match z_state {
            ZloZPlacementState::Top => s.checker_z_top.to_string(),
            ZloZPlacementState::Bottom => s.checker_z_bottom.to_string(),
            ZloZPlacementState::AboveTrack(tid) => cut
                .tracks
                .iter()
                .find(|tr| tr.track_id == tid)
                .map(|tr| format_above_cel_label(&tr.cel_name, s))
                .unwrap_or_else(|| s.checker_z_bottom.to_string()),
        };
        let cel_tracks_top_down: Vec<(TrackId, String)> = cut
            .z_order
            .layers()
            .iter()
            .rev()
            .filter_map(|layer_id| match *layer_id {
                ZLayerId::CelTrack(tid) => cut
                    .tracks
                    .iter()
                    .find(|tr| tr.track_id == tid)
                    .map(|tr| (tid, tr.cel_name.clone())),
                _ => None,
            })
            .collect();

        child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            ui.spacing_mut().button_padding = egui::vec2(5.0, 1.0);
            ui.add_space(4.0);
            let menu_resp = ui.menu_button(
                RichText::new(&current_label)
                    .size(10.0)
                    .color(t.text_primary),
                |ui| {
                    if ui
                        .selectable_label(z_state == ZloZPlacementState::Top, s.checker_z_top)
                        .clicked()
                    {
                        actions.push(CheckerAction::PlaceZloQuick(
                            z_id,
                            ZQuickPlacement::TopGuide,
                        ));
                        ui.close();
                    }
                    if !cel_tracks_top_down.is_empty() {
                        ui.separator();
                        for (tid, cel_name) in &cel_tracks_top_down {
                            let item_label = format_above_cel_label(cel_name, s);
                            let selected = z_state == ZloZPlacementState::AboveTrack(*tid);
                            if ui.selectable_label(selected, &item_label).clicked() {
                                actions.push(CheckerAction::PlaceZloAboveTrack {
                                    layer_id: z_id,
                                    below_track: *tid,
                                });
                                ui.close();
                            }
                        }
                    }
                    ui.separator();
                    if ui
                        .selectable_label(z_state == ZloZPlacementState::Bottom, s.checker_z_bottom)
                        .clicked()
                    {
                        actions.push(CheckerAction::PlaceZloQuick(
                            z_id,
                            ZQuickPlacement::BottomBg,
                        ));
                        ui.close();
                    }
                },
            );
            if menu_resp.response.clicked() || menu_resp.inner.is_some() {
                sub_button_clicked = true;
            }
            let pin_label = if pinned {
                s.checker_pin_full
            } else {
                s.checker_to_timeline
            };
            if paint_compact_chip(ui, pin_label, pinned, t).clicked() {
                sub_button_clicked = true;
                actions.push(CheckerAction::ToggleZloPlacement(zlo.id));
            }
            if paint_blend_pill(ui, zlo.blend_mode, s.checker_cycle_blend, t).clicked() {
                sub_button_clicked = true;
                actions.push(CheckerAction::SetZloBlend(
                    zlo.id,
                    next_blend_mode(zlo.blend_mode),
                ));
            }
            if opacity_pct < 100 {
                ui.label(
                    RichText::new(format!("{opacity_pct}%"))
                        .monospace()
                        .size(10.0)
                        .color(t.text_muted),
                );
            }
        });

        if !sub_button_clicked {
            let dbl = row_resp.double_clicked() || name_resp.double_clicked();
            let click = row_resp.clicked() || name_resp.clicked();
            if dbl {
                actions.push(CheckerAction::SelectZloLayer(zlo.id));
                if let Some(p) = primary_path {
                    actions.push(CheckerAction::ToggleSoloPreview(p.to_path_buf()));
                }
            } else if click {
                if let Some(tid) = timeline_track_id {
                    actions.push(CheckerAction::JumpToCel {
                        track_id: tid,
                        cel_number: CelNumber::plain(1),
                    });
                } else {
                    actions.push(CheckerAction::SelectZloLayer(zlo.id));
                }
            }
        }
    });

    // Expandable individual files when a LO / BG / BOOK item has multiple role layers
    if has_children && !collapsed {
        let zlo_cel_num = CelNumber::plain(1);
        for entry in ordered.into_iter().rev() {
            render_file_layer_row(
                ui,
                session,
                &entry.path,
                2,
                None,
                &entry.roles,
                timeline_track_id.map(|tid| (tid, &zlo_cel_num)),
                Some(zlo.id),
                zlo.visible,
                s,
                t,
                actions,
            );
        }
    }
}

fn render_zorder_and_transform_tab(
    ui: &mut Ui,
    session: &CheckerSession,
    cut: &anime_checker::ParsedCut,
    s: &UiStrings,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    // 1. Unified Z-Order stack (top-to-bottom) in 28 px PSD layer row style
    ui.label(
        RichText::new(s.checker_z_order)
            .strong()
            .small()
            .color(t.text_muted),
    );
    ui.add_space(4.0);

    let layers = cut.z_order.layers();
    let len = layers.len();
    for rev_idx in 0..len {
        let actual_idx = len - 1 - rev_idx;
        let layer_id = layers[actual_idx];
        let label = describe_z_layer(cut, layer_id);
        let is_selected = match layer_id {
            ZLayerId::CelTrack(tid) => {
                session.selected_layer_zlo.is_none() && Some(tid) == session.active_track_id
            }
            ZLayerId::ZloPinned(zid) | ZLayerId::ZloTrack(zid, _) => {
                session.selected_layer_zlo == Some(zid)
            }
        };
        let is_visible = match layer_id {
            ZLayerId::CelTrack(tid) => !session.hidden_tracks.contains(&tid),
            ZLayerId::ZloPinned(zid) | ZLayerId::ZloTrack(zid, _) => cut
                .zlo_items
                .iter()
                .find(|z| z.id == zid)
                .is_some_and(|z| z.visible),
        };

        ui.push_id(("z_row", actual_idx), |ui| {
            let (rect, row_resp) = ui.allocate_exact_size(
                egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
                egui::Sense::click(),
            );
            paint_layer_row_bg(ui, rect, is_selected, false, t);
            let mut child = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            child.spacing_mut().item_spacing.x = 2.0;
            let mut sub_button_clicked = false;

            child.add_space(6.0);
            if paint_eye_toggle(
                &mut child,
                is_visible,
                false,
                s.checker_toggle_visibility,
                t,
            )
            .clicked()
            {
                sub_button_clicked = true;
                match layer_id {
                    ZLayerId::CelTrack(tid) => {
                        actions.push(CheckerAction::ToggleTrackVisible(tid));
                    }
                    ZLayerId::ZloPinned(zid) | ZLayerId::ZloTrack(zid, _) => {
                        actions.push(CheckerAction::ToggleZloVisible(zid));
                    }
                }
            }

            let name_resp = child
                .add(
                    egui::Label::new(RichText::new(&label).size(12.0).color(if is_visible {
                        t.text_primary
                    } else {
                        t.text_muted
                    }))
                    .truncate()
                    .sense(egui::Sense::click()),
                )
                .on_hover_text(&label);

            child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.add_space(4.0);
                if paint_micro_arrow(ui, false, actual_idx > 0, t).clicked() {
                    sub_button_clicked = true;
                    actions.push(CheckerAction::MoveZLayer {
                        from: actual_idx,
                        to: actual_idx - 1,
                    });
                }
                if paint_micro_arrow(ui, true, actual_idx + 1 < len, t).clicked() {
                    sub_button_clicked = true;
                    actions.push(CheckerAction::MoveZLayer {
                        from: actual_idx,
                        to: actual_idx + 1,
                    });
                }
            });

            if !sub_button_clicked && (row_resp.clicked() || name_resp.clicked()) {
                match layer_id {
                    ZLayerId::CelTrack(tid) => {
                        actions.push(CheckerAction::SelectActiveTrack(tid));
                    }
                    ZLayerId::ZloPinned(zid) | ZLayerId::ZloTrack(zid, _) => {
                        actions.push(CheckerAction::SelectZloLayer(zid));
                    }
                }
            }
        });
    }

    // 2. Active track blend, opacity & non-destructive transform card (matching `panels.rs`)
    if let Some(tid) = session.active_track_id {
        if let Some(track) = cut.tracks.iter().find(|tr| tr.track_id == tid) {
            ui.add_space(8.0);
            egui::Frame::NONE
                .fill(t.surface_bg)
                .stroke(Stroke::new(1.0_f32, t.border))
                .corner_radius(CornerRadius::same(StudioTokens::ISLAND_RADIUS))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .shadow(theme::island_shadow(t))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(format!(
                            "{}: {}",
                            s.checker_track_settings,
                            track.display_label()
                        ))
                        .strong()
                        .size(12.0)
                        .color(t.text_primary),
                    );
                    ui.add_space(4.0);

                    let cur_blend = session
                        .track_blends
                        .get(&tid)
                        .copied()
                        .unwrap_or(track.default_blend);
                    ui.horizontal(|ui| {
                        blend_mode_buttons(ui, cur_blend, |m| {
                            actions.push(CheckerAction::SetTrackBlend(tid, m));
                        });
                    });
                    ui.add_space(4.0);

                    let cur_op = session.track_opacities.get(&tid).copied().unwrap_or(1.0);
                    let mut op_pct = (cur_op.clamp(0.0, 1.0) * 100.0).round();
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(s.opacity).small().color(t.text_muted));
                        let slider_w = (ui.available_width() - 44.0).max(52.0);
                        if theme::studio_slider(ui, &mut op_pct, 0.0..=100.0, slider_w, t).changed()
                        {
                            actions.push(CheckerAction::SetTrackOpacity {
                                track_id: tid,
                                opacity: (op_pct / 100.0).clamp(0.0, 1.0),
                            });
                        }
                        ui.label(
                            RichText::new(format!("{:.0}%", op_pct.clamp(0.0, 100.0)))
                                .monospace()
                                .size(11.0)
                                .color(t.text_primary),
                        );
                    });
                    ui.add_space(4.0);

                    let mut tr = session
                        .track_transforms
                        .get(&tid)
                        .copied()
                        .unwrap_or_default();
                    let mut changed = false;
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Offset X").small().color(t.text_muted));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut tr.offset_px[0])
                                    .speed(1.0)
                                    .suffix("px"),
                            )
                            .changed();
                        ui.label(RichText::new("Y").small().color(t.text_muted));
                        changed |= ui
                            .add(
                                egui::DragValue::new(&mut tr.offset_px[1])
                                    .speed(1.0)
                                    .suffix("px"),
                            )
                            .changed();
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Scale").small().color(t.text_muted));
                        let mut scale = tr.scale[0];
                        if ui
                            .add(
                                egui::DragValue::new(&mut scale)
                                    .speed(0.01)
                                    .range(0.1..=4.0),
                            )
                            .changed()
                        {
                            tr.scale = [scale, scale];
                            changed = true;
                        }
                        if ui.small_button("Reset").clicked() {
                            tr = LayerTransform::default();
                            changed = true;
                        }
                    });
                    if changed {
                        actions.push(CheckerAction::SetTrackTransform(tid, tr));
                    }
                });
        }
    }
}

/// Paints the PSD-matching rounded row background highlight plus an optional
/// amber left accent indicator while Solo Preview is active on this row.
fn paint_layer_row_bg(ui: &Ui, rect: egui::Rect, selected: bool, is_solo: bool, t: &StudioTokens) {
    let pointer_in_row = ui.rect_contains_pointer(rect);
    let fill = if is_solo || selected {
        t.active_bg
    } else if pointer_in_row {
        t.hover_bg
    } else {
        Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(StudioTokens::CONTROL_RADIUS), fill);
    if is_solo {
        let bar = egui::Rect::from_min_max(
            egui::pos2(rect.min.x + 1.0, rect.min.y + 4.0),
            egui::pos2(rect.min.x + 3.5, rect.max.y - 4.0),
        );
        ui.painter().rect_filled(bar, 1.5, t.warning_text);
    }
}

/// Custom-painted vector disclosure chevron matching `panels.rs` (`render_layer_row`).
fn paint_disclosure_chevron(ui: &mut Ui, collapsed: bool, t: &StudioTokens) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(16.0, 18.0), egui::Sense::click());
    let c = rect.center();
    let stroke = Stroke::new(1.4_f32, t.text_muted);
    if collapsed {
        ui.painter().line_segment(
            [egui::pos2(c.x - 2.0, c.y - 3.5), egui::pos2(c.x + 2.5, c.y)],
            stroke,
        );
        ui.painter().line_segment(
            [egui::pos2(c.x + 2.5, c.y), egui::pos2(c.x - 2.0, c.y + 3.5)],
            stroke,
        );
    } else {
        ui.painter().line_segment(
            [egui::pos2(c.x - 3.5, c.y - 2.0), egui::pos2(c.x, c.y + 2.5)],
            stroke,
        );
        ui.painter().line_segment(
            [egui::pos2(c.x, c.y + 2.5), egui::pos2(c.x + 3.5, c.y - 2.0)],
            stroke,
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Custom-painted vector eye toggle matching `panels.rs` (`render_layer_row`).
/// Never relies on emoji glyphs; renders dimmed when a parent track is hidden.
fn paint_eye_toggle(
    ui: &mut Ui,
    visible: bool,
    dimmed: bool,
    tooltip: &str,
    t: &StudioTokens,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(20.0, 18.0), egui::Sense::click());
    let ec = rect.center();
    let eye_color = if visible && !dimmed {
        t.text_primary
    } else {
        t.text_muted
    };
    if visible {
        let stroke = Stroke::new(1.25_f32, eye_color);
        ui.painter().line_segment(
            [egui::pos2(ec.x - 5.5, ec.y), egui::pos2(ec.x, ec.y - 3.5)],
            stroke,
        );
        ui.painter().line_segment(
            [egui::pos2(ec.x, ec.y - 3.5), egui::pos2(ec.x + 5.5, ec.y)],
            stroke,
        );
        ui.painter().line_segment(
            [egui::pos2(ec.x + 5.5, ec.y), egui::pos2(ec.x, ec.y + 3.5)],
            stroke,
        );
        ui.painter().line_segment(
            [egui::pos2(ec.x, ec.y + 3.5), egui::pos2(ec.x - 5.5, ec.y)],
            stroke,
        );
        ui.painter().circle_filled(ec, 1.8, eye_color);
    } else {
        ui.painter().line_segment(
            [egui::pos2(ec.x - 4.5, ec.y), egui::pos2(ec.x + 4.5, ec.y)],
            Stroke::new(1.3_f32, eye_color),
        );
    }
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Compact clickable blend-mode abbreviation pill matching `panels.rs`.
fn paint_blend_pill(
    ui: &mut Ui,
    mode: BlendMode,
    tooltip: &str,
    t: &StudioTokens,
) -> egui::Response {
    let label = blend_mode_short(mode);
    let btn = egui::Button::new(RichText::new(label).size(10.0).color(t.text_muted))
        .fill(t.surface_bg)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(4))
        .min_size(egui::vec2(30.0, 18.0));
    ui.add(btn)
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Compact micro button for inline controls (`Pin` / `To Sheet` / `Top` / `Mid` / `Bot`).
fn paint_compact_chip(ui: &mut Ui, label: &str, active: bool, t: &StudioTokens) -> egui::Response {
    let btn = egui::Button::new(RichText::new(label).size(10.0).color(if active {
        t.text_primary
    } else {
        t.text_muted
    }))
    .fill(if active { t.active_bg } else { t.surface_bg })
    .stroke(Stroke::new(
        1.0_f32,
        if active { t.accent } else { t.border },
    ))
    .corner_radius(CornerRadius::same(4))
    .min_size(egui::vec2(0.0, 18.0));
    ui.add(btn).on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Compact Z-order `↑` / `↓` arrow button rendered inside a 28 px layer row.
fn paint_micro_arrow(ui: &mut Ui, up: bool, enabled: bool, t: &StudioTokens) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut resp) = ui.allocate_exact_size(egui::vec2(16.0, 18.0), sense);
    if enabled {
        resp = resp.on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.hovered() {
            ui.painter()
                .rect_filled(rect, CornerRadius::same(4), t.surface_bg);
        }
    }
    let color = if enabled {
        if resp.hovered() {
            t.text_primary
        } else {
            t.text_muted
        }
    } else {
        t.text_muted.gamma_multiply(0.3)
    };
    let c = rect.center();
    let stroke = Stroke::new(1.3_f32, color);
    if up {
        ui.painter().line_segment(
            [egui::pos2(c.x - 3.0, c.y + 1.5), egui::pos2(c.x, c.y - 2.0)],
            stroke,
        );
        ui.painter().line_segment(
            [egui::pos2(c.x, c.y - 2.0), egui::pos2(c.x + 3.0, c.y + 1.5)],
            stroke,
        );
    } else {
        ui.painter().line_segment(
            [egui::pos2(c.x - 3.0, c.y - 1.5), egui::pos2(c.x, c.y + 2.0)],
            stroke,
        );
        ui.painter().line_segment(
            [egui::pos2(c.x, c.y + 2.0), egui::pos2(c.x + 3.0, c.y - 1.5)],
            stroke,
        );
    }
    resp
}

fn is_group_collapsed(ctx: &Context, cut_root: &Path, key: &str, default_collapsed: bool) -> bool {
    let id = egui::Id::new(("checker_layer_collapsed", cut_root, key));
    ctx.data(|d| d.get_temp::<bool>(id).unwrap_or(default_collapsed))
}

fn toggle_group_collapsed(ctx: &Context, cut_root: &Path, key: &str, default_collapsed: bool) {
    let id = egui::Id::new(("checker_layer_collapsed", cut_root, key));
    ctx.data_mut(|d| {
        let cur = d.get_temp::<bool>(id).unwrap_or(default_collapsed);
        d.insert_temp(id, !cur);
    });
}

fn describe_z_layer(cut: &anime_checker::ParsedCut, id: ZLayerId) -> String {
    match id {
        ZLayerId::CelTrack(tid) => cut
            .tracks
            .iter()
            .find(|tr| tr.track_id == tid)
            .map_or_else(|| format!("Cel #{}", tid.0), |tr| tr.display_label()),
        ZLayerId::ZloPinned(zid) => cut
            .zlo_items
            .iter()
            .find(|z| z.id == zid)
            .map_or_else(|| format!("LO/BG #{}", zid.0), |z| format!("📌 {}", z.name)),
        ZLayerId::ZloTrack(zid, _) => cut
            .zlo_items
            .iter()
            .find(|z| z.id == zid)
            .map_or_else(|| format!("LO/BG #{}", zid.0), |z| format!("🎞 {}", z.name)),
    }
}

fn blend_mode_short(mode: BlendMode) -> &'static str {
    match mode {
        BlendMode::Multiply => "Mul",
        BlendMode::LumaKeyWhite => "Key",
        BlendMode::PureWhiteKey => "W255",
        BlendMode::Alpha => "Norm",
    }
}

fn next_blend_mode(mode: BlendMode) -> BlendMode {
    match mode {
        BlendMode::Multiply => BlendMode::LumaKeyWhite,
        BlendMode::LumaKeyWhite => BlendMode::PureWhiteKey,
        BlendMode::PureWhiteKey => BlendMode::Alpha,
        BlendMode::Alpha => BlendMode::Multiply,
    }
}

fn blend_mode_buttons(ui: &mut Ui, current: BlendMode, mut on_pick: impl FnMut(BlendMode)) {
    for (mode, label) in [
        (BlendMode::Multiply, "Mul"),
        (BlendMode::LumaKeyWhite, "Key"),
        (BlendMode::PureWhiteKey, "W255"),
        (BlendMode::Alpha, "Norm"),
    ] {
        let selected = current == mode;
        if ui.selectable_label(selected, label).clicked() && !selected {
            on_pick(mode);
        }
    }
}
