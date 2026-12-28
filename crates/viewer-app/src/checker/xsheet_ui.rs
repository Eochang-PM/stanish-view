#![forbid(unsafe_code)]

//! Right-docked vertical 1-strip X-Sheet timeline with UV-cropped timesheet image blocks,
//! sticky column headers, video-editor-style left-click/drag seek & scrub, right-click
//! quick-pick cel placement, `Alt + Wheel` isotropic 2D zoom, separate floating Full Sheet
//! viewer window, and 4-point block calibration mode.

use anime_checker::{CellMark, ColumnId, SheetBlockRect, SheetColumn, TrackId};
use eframe::egui::{
    self, Align2, Color32, Context, CursorIcon, FontId, Id, Pos2, Rect, RichText, Sense, Stroke,
    Ui, Vec2,
};
use viewer_core::media::{format_timecode, TimecodeFormat};

use crate::i18n::UiStrings;
use crate::theme::{self, StudioTokens};

use super::session::CheckerSession;
use super::CheckerAction;

const HEADER_BAND_H: f32 = 24.0;
const PAGE_GAP: f32 = 14.0;
const RULER_W: f32 = 46.0;
const DEFAULT_A4_ASPECT: f32 = 1.414;
const XSHEET_ZOOM_MIN: f32 = 0.5;
const XSHEET_ZOOM_MAX: f32 = 4.0;

/// Computes isotropic 2D page dimensions `(page_w, page_h)` preserving the
/// timesheet image's aspect ratio (or A4 portrait `1.414` when unloaded).
pub fn compute_xsheet_page_size(base_w: f32, aspect_h_over_w: f32, zoom: f32) -> (f32, f32) {
    let clamped_zoom = zoom.clamp(XSHEET_ZOOM_MIN, XSHEET_ZOOM_MAX);
    let safe_w = base_w.max(320.0);
    let safe_aspect = if aspect_h_over_w.is_finite() && aspect_h_over_w > 0.1 {
        aspect_h_over_w
    } else {
        DEFAULT_A4_ASPECT
    };
    let page_w = safe_w * clamped_zoom;
    let page_h = (safe_w * safe_aspect) * clamped_zoom;
    (page_w, page_h)
}

/// Computes the UV crop rectangle `[u0, v0]..[u1, v1]` for one time block in the
/// 1-strip vertical timeline, expanding horizontally when margin columns sit outside
/// `0.0..=1.0` (`x0 < 0.0` or `x1 > 1.0`).
///
/// Returns `(uv_rect, col_x_min, col_x_max)` where `col_x_min..=col_x_max` is the
/// block-local horizontal span covering all columns.
pub fn compute_strip_block_uv(block: SheetBlockRect, columns: &[SheetColumn]) -> (Rect, f32, f32) {
    let col_x_min = columns.iter().map(|c| c.x0).fold(0.0_f32, f32::min);
    let col_x_max = columns.iter().map(|c| c.x1).fold(1.0_f32, f32::max);
    let bw = (block.x1 - block.x0).max(0.01);
    let u0 = (block.x0 + col_x_min * bw).clamp(0.0, 1.0);
    let u1 = (block.x0 + col_x_max * bw).clamp(0.0, 1.0);
    let v0 = block.y0.clamp(0.0, 1.0);
    let v1 = block.y1.clamp(0.0, 1.0);
    (
        Rect::from_min_max(Pos2::new(u0, v0), Pos2::new(u1, v1)),
        col_x_min,
        col_x_max,
    )
}

/// Maps a pointer position inside a strip block to `(global_frame, Option<ColumnId>)`.
pub fn strip_block_hit_test(
    local_x_frac: f32,
    local_y_frac: f32,
    frames_per_block: u32,
    start_frame: u32,
    columns: &[SheetColumn],
    col_x_min: f32,
    col_x_max: f32,
) -> (u32, Option<ColumnId>) {
    let clamped_v = local_y_frac.clamp(0.0, 0.9999);
    let frame_in_block = (clamped_v * frames_per_block.max(1) as f32).floor() as u32;
    let global_frame = start_frame + frame_in_block;
    let col_id = if (0.0..=1.0).contains(&local_x_frac) {
        let block_u = col_x_min + local_x_frac * (col_x_max - col_x_min);
        columns
            .iter()
            .find(|c| block_u >= c.x0 && block_u <= c.x1)
            .map(|c| c.id)
    } else {
        None
    };
    (global_frame, col_id)
}

#[derive(Clone, Copy)]
struct StripContextHit {
    global_frame: u32,
    column_id: Option<ColumnId>,
}

#[derive(Clone)]
struct MarkDragState {
    track_id: TrackId,
    from_frame: u32,
    mark: CellMark,
    current_frame: u32,
}

/// Renders the right-docked vertical X-Sheet panel and returns pure [`CheckerAction`]s.
pub fn show_xsheet_panel(
    ctx: &Context,
    session: &mut CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let mut actions = Vec::new();

    egui::SidePanel::right("anime_checker_xsheet")
        .resizable(true)
        .default_width(440.0)
        .width_range(340.0..=780.0)
        .frame(
            egui::Frame::NONE
                .fill(t.panel_bg)
                .stroke(Stroke::new(1.0_f32, t.border))
                .inner_margin(egui::Margin::symmetric(8, 6)),
        )
        .show(ctx, |ui| {
            // Top controls row inside X-Sheet panel
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    RichText::new(s.checker_xsheet)
                        .strong()
                        .size(13.0)
                        .color(t.text_primary),
                );
                ui.separator();
                if theme::pill_button(
                    ui,
                    s.checker_sheet_overlay,
                    session.show_timesheet_overlay,
                    t,
                )
                .on_hover_text("T")
                .clicked()
                {
                    actions.push(CheckerAction::ToggleTimesheetVisible);
                }
                if theme::pill_button(ui, s.checker_full_sheet, session.show_full_sheet_window, t)
                    .clicked()
                {
                    actions.push(CheckerAction::ToggleFullSheetWindow);
                }
                if theme::pill_button(ui, s.checker_calibrate, session.calibration_mode, t)
                    .clicked()
                {
                    actions.push(CheckerAction::ToggleCalibrationMode);
                }
                if session.calibration_mode
                    && theme::primary_button(ui, s.checker_confirm_save, t).clicked()
                {
                    actions.push(CheckerAction::ConfirmCalibrationAndSave);
                }
            });

            ui.add_space(3.0);
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(s.opacity).small().color(t.text_muted));
                let mut op = session.timesheet_opacity;
                if theme::studio_slider(ui, &mut op, 0.0..=1.0, 76.0, t).changed() {
                    actions.push(CheckerAction::SetTimesheetOpacity(op));
                }
                ui.label(
                    RichText::new(format!("{:.0}%", session.timesheet_opacity * 100.0))
                        .small()
                        .monospace()
                        .color(t.text_muted),
                );
                ui.separator();
                if theme::pill_button(ui, s.checker_add_margin_col, false, t).clicked() {
                    let margin_count = session
                        .layout
                        .columns
                        .iter()
                        .filter(|c| c.is_margin)
                        .count();
                    let label = if margin_count == 0 {
                        "A下".to_owned()
                    } else {
                        format!("欄外{}", margin_count + 1)
                    };
                    let offset = (margin_count as f32) * 0.14;
                    actions.push(CheckerAction::AddMarginColumn {
                        label,
                        x0: -0.14 - offset,
                        x1: -0.02 - offset,
                    });
                }
                ui.separator();
                ui.label(RichText::new(s.zoom).small().color(t.text_muted));
                let mut zoom = session.xsheet_zoom;
                if theme::studio_slider(ui, &mut zoom, XSHEET_ZOOM_MIN..=XSHEET_ZOOM_MAX, 76.0, t)
                    .changed()
                {
                    session.xsheet_zoom = zoom.clamp(XSHEET_ZOOM_MIN, XSHEET_ZOOM_MAX);
                }
                ui.label(
                    RichText::new(format!("{:.0}%", session.xsheet_zoom * 100.0))
                        .small()
                        .monospace()
                        .color(t.text_muted),
                );
            });

            ui.add_space(4.0);
            ui.separator();

            // Active column quick-selector strip (follows current timesheet column order)
            if let Some(cut) = session.cut.as_ref() {
                if !cut.tracks.is_empty() {
                    let mut ordered_cols: Vec<&SheetColumn> =
                        session.layout.columns.iter().collect();
                    ordered_cols.sort_by(|a, b| a.x0.total_cmp(&b.x0));
                    let mut ordered_track_ids = Vec::new();
                    for col in ordered_cols {
                        if let Some(tid) = col.track_id {
                            if !ordered_track_ids.contains(&tid) {
                                ordered_track_ids.push(tid);
                            }
                        }
                    }
                    for track in &cut.tracks {
                        if !ordered_track_ids.contains(&track.track_id) {
                            ordered_track_ids.push(track.track_id);
                        }
                    }
                    ui.horizontal_wrapped(|ui| {
                        for tid in ordered_track_ids {
                            if let Some(track) = cut.tracks.iter().find(|tr| tr.track_id == tid) {
                                let active = session.active_track_id == Some(tid);
                                if theme::pill_button(ui, &track.display_label(), active, t)
                                    .clicked()
                                {
                                    actions.push(CheckerAction::SelectActiveTrack(tid));
                                }
                            }
                        }
                    });
                    ui.add_space(4.0);
                }
            }

            // Unified Alt + Mouse Wheel isotropic 2D zoom when pointer hovers X-Sheet area
            // (plain wheel scrolls vertically normally; Ctrl+Wheel is not used).
            let area_rect = ui.available_rect_before_wrap();
            let pointer_in_xsheet =
                ui.input(|i| i.pointer.hover_pos().is_some_and(|p| area_rect.contains(p)));
            if pointer_in_xsheet {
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
                    session.xsheet_zoom =
                        (session.xsheet_zoom * factor).clamp(XSHEET_ZOOM_MIN, XSHEET_ZOOM_MAX);
                }
            }

            if session.calibration_mode {
                let base_w = (ui.available_width() - 12.0).max(320.0);
                egui::ScrollArea::both()
                    .id_salt("anime_checker_xsheet_cal_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        render_calibration_pages(ui, session, base_w, t, &mut actions);
                    });
            } else {
                render_vertical_strip_timeline(ui, session, s, t, &mut actions);
            }
        });

    actions
}

/// Renders the separate floating Full Sheet viewer window (headers, camera notes,
/// dialogue, and all blocks uncropped) with page switching and `Alt + Wheel` zoom.
pub fn show_full_sheet_window(
    ctx: &Context,
    session: &mut CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
) -> Vec<CheckerAction> {
    let actions = Vec::new();
    if !session.show_full_sheet_window {
        return actions;
    }

    let page_count = session.layout.page_count.max(1);
    if session.full_sheet_page_idx >= page_count {
        session.full_sheet_page_idx = 0;
    }
    let mut open = session.show_full_sheet_window;

    egui::Window::new(s.checker_full_sheet)
        .id(Id::new("anime_checker_full_sheet_window"))
        .open(&mut open)
        .resizable(true)
        .default_size(Vec2::new(620.0, 760.0))
        .show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(session.full_sheet_page_idx > 0, egui::Button::new("◀"))
                    .clicked()
                {
                    session.full_sheet_page_idx -= 1;
                }
                ui.label(
                    RichText::new(format!(
                        "Sheet #{} / {}",
                        session.full_sheet_page_idx + 1,
                        page_count
                    ))
                    .monospace()
                    .strong(),
                );
                if ui
                    .add_enabled(
                        session.full_sheet_page_idx + 1 < page_count,
                        egui::Button::new("▶"),
                    )
                    .clicked()
                {
                    session.full_sheet_page_idx += 1;
                }
                ui.separator();
                ui.label(RichText::new(s.zoom).small().color(t.text_muted));
                let mut z = session.full_sheet_zoom;
                if theme::studio_slider(ui, &mut z, XSHEET_ZOOM_MIN..=XSHEET_ZOOM_MAX, 100.0, t)
                    .changed()
                {
                    session.full_sheet_zoom = z.clamp(XSHEET_ZOOM_MIN, XSHEET_ZOOM_MAX);
                }
                ui.label(
                    RichText::new(format!("{:.0}%", session.full_sheet_zoom * 100.0))
                        .small()
                        .monospace()
                        .color(t.text_muted),
                );
            });
            ui.separator();

            let avail_rect = ui.available_rect_before_wrap();
            let hovered = ui.input(|i| {
                i.pointer
                    .hover_pos()
                    .is_some_and(|p| avail_rect.contains(p))
            });
            if hovered {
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
                    session.full_sheet_zoom =
                        (session.full_sheet_zoom * factor).clamp(XSHEET_ZOOM_MIN, XSHEET_ZOOM_MAX);
                }
            }

            let base_w = (ui.available_width() - 12.0).max(320.0);
            let aspect = page_aspect_ratio(session, session.full_sheet_page_idx);
            let (page_w, page_h) =
                compute_xsheet_page_size(base_w, aspect, session.full_sheet_zoom);

            egui::ScrollArea::both()
                .id_salt("anime_checker_full_sheet_scroll")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(Vec2::new(page_w, page_h), Sense::hover());
                    let painter = ui.painter_at(rect);
                    painter.rect_filled(rect, 4.0, Color32::from_rgb(248, 248, 248));
                    if let Some(ts_page) = session
                        .cut
                        .as_ref()
                        .and_then(|c| c.timesheets.get(session.full_sheet_page_idx))
                    {
                        if let Some(tex) = session.timesheet_textures.get(&ts_page.path) {
                            painter.image(
                                tex.id(),
                                rect,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        } else {
                            painter.text(
                                rect.center(),
                                Align2::CENTER_CENTER,
                                "Loading timesheet...",
                                FontId::proportional(14.0),
                                t.text_muted,
                            );
                        }
                    } else {
                        painter.text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "No timesheet image loaded",
                            FontId::proportional(14.0),
                            t.text_muted,
                        );
                    }
                    // Draw subtle block outlines for reference
                    for block in &session.layout.blocks {
                        let br = Rect::from_min_max(
                            Pos2::new(
                                rect.min.x + block.x0 * page_w,
                                rect.min.y + block.y0 * page_h,
                            ),
                            Pos2::new(
                                rect.min.x + block.x1 * page_w,
                                rect.min.y + block.y1 * page_h,
                            ),
                        );
                        painter.rect_stroke(
                            br,
                            0.0,
                            Stroke::new(
                                1.2_f32,
                                Color32::from_rgba_unmultiplied(79, 140, 255, 160),
                            ),
                            egui::StrokeKind::Inside,
                        );
                    }
                });
        });

    session.show_full_sheet_window = open;
    actions
}

/// Renders the default 1-strip continuous vertical timeline (UV-cropped blocks stacked
/// vertically + sticky column headers + video-editor left-drag seek + right-click placement).
fn render_vertical_strip_timeline(
    ui: &mut Ui,
    session: &mut CheckerSession,
    s: &UiStrings,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    let scroll_req = session.scroll_to_frame_request.take();
    let layout = &session.layout;
    let frames_per_block = layout.frames_per_block.max(1);
    let zoom_ui_scale = session.xsheet_zoom.clamp(0.85, 1.75);
    let ruler_w = RULER_W * zoom_ui_scale;
    let header_h = HEADER_BAND_H * zoom_ui_scale;

    let ref_block = layout
        .blocks
        .first()
        .copied()
        .unwrap_or_else(|| SheetBlockRect::new(0.06, 0.12, 0.48, 0.94));
    let (ref_uv, col_x_min, col_x_max) = compute_strip_block_uv(ref_block, &layout.columns);
    let col_span = (col_x_max - col_x_min).max(0.01);

    let avail_w = ui.available_width();
    let base_strip_w = (avail_w - ruler_w - 16.0).max(220.0);
    let strip_w = base_strip_w * session.xsheet_zoom;

    // Read previous frame's horizontal scroll offset so the sticky column header stays synced.
    let scroll_x_mem_id = Id::new("anime_checker_strip_scroll_x");
    let scroll_offset_x: f32 = ui
        .memory(|m| m.data.get_temp(scroll_x_mem_id))
        .unwrap_or(0.0);

    // 1. Sticky Column Header Bar (always pinned above the vertical scroll area)
    let (hdr_bar_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, header_h), Sense::hover());
    let hdr_painter = ui.painter_at(hdr_bar_rect);
    hdr_painter.rect_filled(hdr_bar_rect, 2.0, t.surface_bg);
    hdr_painter.rect_stroke(
        hdr_bar_rect,
        2.0,
        Stroke::new(1.0_f32, t.border),
        egui::StrokeKind::Inside,
    );

    // Left sticky ruler header cell
    let ruler_hdr_rect = Rect::from_min_max(
        hdr_bar_rect.min,
        Pos2::new(
            (hdr_bar_rect.min.x + ruler_w).min(hdr_bar_rect.max.x),
            hdr_bar_rect.max.y,
        ),
    );
    hdr_painter.text(
        ruler_hdr_rect.center(),
        Align2::CENTER_CENTER,
        "Frame",
        FontId::monospace((10.0 * zoom_ui_scale).clamp(9.0, 13.0)),
        t.text_muted,
    );

    // Scroll-synced sticky column headers
    let cols_clip_rect = Rect::from_min_max(
        Pos2::new(ruler_hdr_rect.max.x, hdr_bar_rect.min.y),
        hdr_bar_rect.max,
    );
    let cols_painter = ui.painter_at(cols_clip_rect);
    let drag_col_mem_id = Id::new("anime_checker_hdr_drag_col");
    let mut dragging_col: Option<ColumnId> = ui.memory(|m| m.data.get_temp(drag_col_mem_id));
    let pointer_pos = ui.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()));
    let mut sorted_col_ids: Vec<(ColumnId, f32)> =
        layout.columns.iter().map(|c| (c.id, c.x0)).collect();
    sorted_col_ids.sort_by(|a, b| a.1.total_cmp(&b.1));
    let mut col_rects: Vec<(ColumnId, Rect, bool)> = Vec::with_capacity(layout.columns.len());

    for col in &layout.columns {
        let u0 = (col.x0 - col_x_min) / col_span;
        let u1 = (col.x1 - col_x_min) / col_span;
        let cx0 = cols_clip_rect.min.x + u0 * strip_w - scroll_offset_x;
        let cx1 = cols_clip_rect.min.x + u1 * strip_w - scroll_offset_x;
        let col_rect = Rect::from_min_max(
            Pos2::new(cx0, cols_clip_rect.min.y),
            Pos2::new(cx1, cols_clip_rect.max.y),
        );
        col_rects.push((col.id, col_rect, col.is_margin));
        if col_rect.max.x < cols_clip_rect.min.x || col_rect.min.x > cols_clip_rect.max.x {
            continue;
        }
        let visible_hdr = col_rect.intersect(cols_clip_rect);
        let is_active = col.track_id.is_some() && col.track_id == session.active_track_id;
        let is_dragging_self = dragging_col == Some(col.id);
        let is_drop_target = dragging_col.is_some_and(|src| src != col.id)
            && !col.is_margin
            && pointer_pos.is_some_and(|p| p.x >= col_rect.min.x && p.x <= col_rect.max.x);
        let fill = if is_dragging_self {
            Color32::from_rgba_unmultiplied(79, 140, 255, 130)
        } else if is_drop_target {
            Color32::from_rgba_unmultiplied(245, 184, 65, 95)
        } else if is_active {
            Color32::from_rgba_unmultiplied(79, 140, 255, 85)
        } else if col.is_margin {
            Color32::from_rgba_unmultiplied(245, 184, 65, 45)
        } else {
            Color32::from_rgba_unmultiplied(28, 28, 34, 170)
        };
        cols_painter.rect_filled(visible_hdr, 2.0, fill);
        cols_painter.rect_stroke(
            visible_hdr,
            2.0,
            Stroke::new(
                if is_drop_target { 2.0_f32 } else { 1.0_f32 },
                if is_drop_target {
                    t.warning_text
                } else if is_active || is_dragging_self {
                    t.accent
                } else {
                    t.border
                },
            ),
            egui::StrokeKind::Inside,
        );
        cols_painter.text(
            col_rect.center(),
            Align2::CENTER_CENTER,
            column_display_label(session, col),
            FontId::proportional((11.5 * zoom_ui_scale).clamp(10.0, 15.0)),
            t.text_primary,
        );

        let hdr_resp = ui.interact(
            visible_hdr,
            Id::new(("strip_sticky_hdr", col.id.0)),
            Sense::click_and_drag(),
        );
        if hdr_resp.clicked() {
            if let Some(tid) = col.track_id {
                actions.push(CheckerAction::SelectActiveTrack(tid));
            }
        }
        if col.is_margin {
            if hdr_resp.dragged() {
                let delta_x = hdr_resp.drag_delta().x / strip_w.max(1.0) * col_span;
                if delta_x.abs() > 1e-4 {
                    actions.push(CheckerAction::MoveSheetColumn {
                        id: col.id,
                        delta_x,
                    });
                }
            }
        } else {
            if hdr_resp.drag_started_by(egui::PointerButton::Primary) {
                dragging_col = Some(col.id);
            }
            if hdr_resp.dragged_by(egui::PointerButton::Primary) {
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            }
        }

        let col_pos = sorted_col_ids.iter().position(|(id, _)| *id == col.id);
        let left_neighbor = col_pos
            .and_then(|idx| idx.checked_sub(1))
            .and_then(|i| sorted_col_ids.get(i))
            .map(|(id, _)| *id);
        let right_neighbor = col_pos
            .and_then(|idx| sorted_col_ids.get(idx + 1))
            .map(|(id, _)| *id);
        let cur_col_id = col.id;
        let cur_track_id = col.track_id;
        hdr_resp.context_menu(|ui| {
            if let Some(left_id) = left_neighbor {
                if ui.button("← 左の列と入替").clicked() {
                    actions.push(CheckerAction::SwapSheetColumns {
                        a: cur_col_id,
                        b: left_id,
                    });
                    ui.close();
                }
            }
            if let Some(right_id) = right_neighbor {
                if ui.button("右の列と入替 →").clicked() {
                    actions.push(CheckerAction::SwapSheetColumns {
                        a: cur_col_id,
                        b: right_id,
                    });
                    ui.close();
                }
            }
            if let Some(cut) = session.cut.as_ref() {
                if !cut.tracks.is_empty() {
                    ui.separator();
                    for track in &cut.tracks {
                        let selected = cur_track_id == Some(track.track_id);
                        if ui
                            .selectable_label(selected, track.display_label())
                            .clicked()
                        {
                            actions.push(CheckerAction::AssignColumnTrack {
                                column_id: cur_col_id,
                                track_id: Some(track.track_id),
                            });
                            ui.close();
                        }
                    }
                    if cur_track_id.is_some() && ui.button("未割当にする").clicked() {
                        actions.push(CheckerAction::AssignColumnTrack {
                            column_id: cur_col_id,
                            track_id: None,
                        });
                        ui.close();
                    }
                }
            }
        });
    }

    if let Some(src_id) = dragging_col {
        if !ui.input(|i| i.pointer.primary_down()) {
            if let Some(pos) = pointer_pos {
                if let Some((dst_id, _, _)) = col_rects.iter().find(|(id, rect, is_margin)| {
                    *id != src_id && !*is_margin && pos.x >= rect.min.x && pos.x <= rect.max.x
                }) {
                    actions.push(CheckerAction::SwapSheetColumns {
                        a: src_id,
                        b: *dst_id,
                    });
                }
            }
            dragging_col = None;
        }
    }
    ui.memory_mut(|m| {
        if let Some(id) = dragging_col {
            m.data.insert_temp(drag_col_mem_id, id);
        } else {
            m.data.remove::<ColumnId>(drag_col_mem_id);
        }
    });

    ui.add_space(2.0);

    // 2. Vertically stacked continuous strip inside ScrollArea::both()
    let current_frame = session.clock.current_frame;
    let current_loc = layout.from_global_frame(current_frame);

    let mut scroll_area = egui::ScrollArea::both()
        .id_salt("anime_checker_strip_scroll")
        .auto_shrink([false, false]);
    if let Some(target_frame) = scroll_req {
        if let Some((target_page, target_block, target_in_block)) =
            layout.from_global_frame(target_frame)
        {
            let mut y_acc = 0.0_f32;
            let mut target_y: Option<f32> = None;
            'find_y: for page_idx in 0..layout.page_count {
                let page_aspect = page_aspect_ratio(session, page_idx);
                for (block_idx, block) in layout.blocks.iter().enumerate() {
                    let (uv_rect, _, _) = compute_strip_block_uv(*block, &layout.columns);
                    let uv_w = uv_rect.width().max(0.01);
                    let uv_h = uv_rect.height().max(0.01);
                    let block_aspect = (uv_h / uv_w) * page_aspect;
                    let block_h = (base_strip_w * block_aspect) * session.xsheet_zoom;
                    if page_idx == target_page && block_idx == target_block {
                        let row_h = block_h / frames_per_block as f32;
                        target_y = Some(y_acc + (target_in_block as f32 + 0.5) * row_h);
                        break 'find_y;
                    }
                    y_acc += block_h;
                }
            }
            if let Some(y) = target_y {
                let view_h = ui.available_height().max(120.0);
                scroll_area = scroll_area.vertical_scroll_offset((y - view_h * 0.35).max(0.0));
            }
        }
        if let Some(active_tid) = session.active_track_id {
            if let Some(col) = layout
                .columns
                .iter()
                .find(|c| c.track_id == Some(active_tid))
            {
                let col_center_u = ((col.x0 + col.x1) * 0.5 - col_x_min) / col_span;
                let col_center_x = col_center_u * strip_w;
                let view_w = cols_clip_rect.width().max(100.0);
                if col_center_x < scroll_offset_x || col_center_x > scroll_offset_x + view_w {
                    scroll_area = scroll_area
                        .horizontal_scroll_offset((col_center_x - view_w * 0.5).max(0.0));
                }
            }
        }
    }

    let mark_drag_mem_id = Id::new("anime_checker_mark_drag");
    let mut active_mark_drag: Option<MarkDragState> =
        ui.memory(|m| m.data.get_temp(mark_drag_mem_id));
    if active_mark_drag.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        active_mark_drag = None;
    }
    let strip_pointer_pos =
        ui.input(|i| i.pointer.interact_pos().or_else(|| i.pointer.hover_pos()));
    let strip_press_origin = ui.input(|i| i.pointer.press_origin());
    let primary_down = ui.input(|i| i.pointer.primary_down());

    let scroll_out = scroll_area.show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;

        for page_idx in 0..layout.page_count {
            let page_aspect = page_aspect_ratio(session, page_idx);
            let ts_tex = session
                .cut
                .as_ref()
                .and_then(|c| c.timesheets.get(page_idx))
                .and_then(|p| session.timesheet_textures.get(&p.path));

            for (block_idx, block) in layout.blocks.iter().enumerate() {
                let Some(start_frame) = layout.to_global_frame(page_idx, block_idx, 0) else {
                    continue;
                };
                let (uv_rect, b_col_min, b_col_max) =
                    compute_strip_block_uv(*block, &layout.columns);
                let uv_w = uv_rect.width().max(0.01);
                let uv_h = uv_rect.height().max(0.01);
                // Preserve exact pixel aspect ratio of the cropped timesheet block!
                let block_aspect = (uv_h / uv_w) * page_aspect;
                let block_h = (base_strip_w * block_aspect) * session.xsheet_zoom;
                let total_row_w = ruler_w + strip_w;

                let (slice_rect, slice_resp) = ui
                    .allocate_exact_size(Vec2::new(total_row_w, block_h), Sense::click_and_drag());
                let painter = ui.painter_at(slice_rect);

                let ruler_rect = Rect::from_min_max(
                    slice_rect.min,
                    Pos2::new(slice_rect.min.x + ruler_w, slice_rect.max.y),
                );
                let grid_rect = Rect::from_min_max(
                    Pos2::new(slice_rect.min.x + ruler_w, slice_rect.min.y),
                    slice_rect.max,
                );
                let row_h = grid_rect.height() / frames_per_block as f32;

                // Update target frame when dragging a placed cel mark vertically across blocks
                if primary_down {
                    if let (Some(drag), Some(pos)) = (active_mark_drag.as_mut(), strip_pointer_pos)
                    {
                        if pos.y >= grid_rect.min.y && pos.y <= grid_rect.max.y {
                            let ly = ((pos.y - grid_rect.min.y) / grid_rect.height().max(1.0))
                                .clamp(0.0, 0.9999);
                            let f_in_block = (ly * frames_per_block as f32).floor() as u32;
                            drag.current_frame = start_frame + f_in_block;
                        }
                    }
                }

                // Base paper backdrop
                let page_bg = if t.dark {
                    Color32::from_rgb(0x16, 0x16, 0x1A)
                } else {
                    Color32::from_rgb(0xFB, 0xFB, 0xFC)
                };
                painter.rect_filled(grid_rect, 0.0, page_bg);
                let ruler_bg = if t.dark {
                    Color32::from_rgb(0x12, 0x13, 0x17)
                } else {
                    Color32::from_rgb(0xEE, 0xEF, 0xF4)
                };
                painter.rect_filled(ruler_rect, 0.0, ruler_bg);

                // UV-cropped timesheet image overlay behind the grid
                if session.show_timesheet_overlay {
                    if let Some(tex) = ts_tex {
                        let alpha =
                            (session.timesheet_opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                        painter.image(
                            tex.id(),
                            grid_rect,
                            uv_rect,
                            Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
                        );
                    }
                }

                // Column grid lines
                let b_span = (b_col_max - b_col_min).max(0.01);
                for col in &layout.columns {
                    let u0 = (col.x0 - b_col_min) / b_span;
                    let u1 = (col.x1 - b_col_min) / b_span;
                    let cx0 = grid_rect.min.x + u0 * grid_rect.width();
                    let cx1 = grid_rect.min.x + u1 * grid_rect.width();
                    let col_body = Rect::from_min_max(
                        Pos2::new(cx0, grid_rect.min.y),
                        Pos2::new(cx1, grid_rect.max.y),
                    );
                    painter.rect_stroke(
                        col_body,
                        0.0,
                        Stroke::new(
                            0.8_f32,
                            if col.is_margin {
                                Color32::from_rgba_unmultiplied(245, 184, 65, 145)
                            } else {
                                Color32::from_rgba_unmultiplied(140, 140, 155, 95)
                            },
                        ),
                        egui::StrokeKind::Inside,
                    );
                }

                // Frame rows, ruler ticks, loop bar, marks & hold lines
                let mark_font_size = (row_h * 0.72).clamp(9.5, 18.0);
                let ruler_font_size = (9.5 * zoom_ui_scale).clamp(8.5, 13.0);

                for f_in_block in 0..frames_per_block {
                    let global_frame = start_frame + f_in_block;
                    let y0 = grid_rect.min.y + f_in_block as f32 * row_h;
                    let y1 = y0 + row_h;

                    let (line_w, line_col) = if f_in_block % 24 == 0 {
                        (1.5_f32, Color32::from_rgba_unmultiplied(180, 180, 195, 195))
                    } else if f_in_block % 6 == 0 {
                        (1.0_f32, Color32::from_rgba_unmultiplied(140, 140, 155, 135))
                    } else {
                        (0.5_f32, Color32::from_rgba_unmultiplied(120, 120, 135, 65))
                    };
                    painter.line_segment(
                        [
                            Pos2::new(grid_rect.min.x, y0),
                            Pos2::new(grid_rect.max.x, y0),
                        ],
                        Stroke::new(line_w, line_col),
                    );

                    // Dim frames past the cut's end frame while keeping them right-clickable
                    if global_frame >= session.clock.total_frames {
                        let dim = if t.dark {
                            Color32::from_rgba_unmultiplied(0, 0, 0, 78)
                        } else {
                            Color32::from_rgba_unmultiplied(0, 0, 0, 36)
                        };
                        painter.rect_filled(
                            Rect::from_min_max(
                                Pos2::new(grid_rect.min.x, y0),
                                Pos2::new(grid_rect.max.x, y1),
                            ),
                            0.0,
                            dim,
                        );
                    }
                    // Crisp crimson end-of-cut line on the bottom edge of the final frame
                    if global_frame + 1 == session.clock.total_frames
                        && session.clock.total_frames < layout.total_frames()
                    {
                        painter.line_segment(
                            [
                                Pos2::new(grid_rect.min.x, y1),
                                Pos2::new(grid_rect.max.x, y1),
                            ],
                            Stroke::new(2.0_f32, t.retake),
                        );
                    }

                    if let (Some(lo), Some(hi)) = (session.clock.loop_in, session.clock.loop_out) {
                        if global_frame >= lo && global_frame <= hi {
                            painter.rect_filled(
                                Rect::from_min_max(
                                    Pos2::new(grid_rect.min.x - 4.0, y0),
                                    Pos2::new(grid_rect.min.x, y1),
                                ),
                                0.0,
                                t.accent,
                            );
                        }
                    }

                    // 1-based anime sheet ruler ticks aligned to the bottom ruling line (`y1`)
                    // of every 6th frame (frame 6 = 00+06, frame 24 = 01+00, etc.).
                    if (f_in_block + 1) % 6 == 0 {
                        let tick_1based = global_frame + 1;
                        let tc =
                            format_timecode(u64::from(tick_1based), TimecodeFormat::AnimeSheet24);
                        let is_second = tick_1based % 24 == 0;
                        let tick_y = y1.min(ruler_rect.max.y - ruler_font_size * 0.55);
                        painter.line_segment(
                            [
                                Pos2::new(ruler_rect.max.x - 3.5, y1),
                                Pos2::new(ruler_rect.max.x, y1),
                            ],
                            Stroke::new(
                                if is_second { 1.4_f32 } else { 1.0_f32 },
                                if is_second {
                                    t.text_primary
                                } else {
                                    t.text_muted
                                },
                            ),
                        );
                        painter.text(
                            Pos2::new(ruler_rect.max.x - 5.0, tick_y),
                            Align2::RIGHT_CENTER,
                            tc,
                            FontId::monospace(ruler_font_size),
                            if is_second {
                                t.text_primary
                            } else {
                                t.text_muted
                            },
                        );
                    }
                    if global_frame == current_frame {
                        let tc = format_timecode(
                            u64::from(global_frame + 1),
                            TimecodeFormat::AnimeSheet24,
                        );
                        let badge_rect = Rect::from_min_max(
                            Pos2::new(ruler_rect.min.x + 1.0, y0),
                            Pos2::new(ruler_rect.max.x - 1.0, y1),
                        );
                        painter.rect_filled(badge_rect, 2.0, ruler_bg);
                        painter.text(
                            Pos2::new(ruler_rect.max.x - 5.0, (y0 + y1) * 0.5),
                            Align2::RIGHT_CENTER,
                            tc,
                            FontId::monospace(ruler_font_size),
                            t.accent,
                        );
                    }

                    for col in &layout.columns {
                        let Some(tid) = col.track_id else {
                            continue;
                        };
                        let u0 = (col.x0 - b_col_min) / b_span;
                        let u1 = (col.x1 - b_col_min) / b_span;
                        let cx0 = grid_rect.min.x + u0 * grid_rect.width();
                        let cx1 = grid_rect.min.x + u1 * grid_rect.width();
                        let cx_mid = (cx0 + cx1) * 0.5;
                        let cy_mid = (y0 + y1) * 0.5;

                        let cell_rect = Rect::from_min_max(Pos2::new(cx0, y0), Pos2::new(cx1, y1));
                        let is_drag_source = active_mark_drag
                            .as_ref()
                            .is_some_and(|d| d.track_id == tid && d.from_frame == global_frame);
                        let is_drag_target = active_mark_drag
                            .as_ref()
                            .is_some_and(|d| d.track_id == tid && d.current_frame == global_frame);

                        let explicit_mark = session
                            .timeline
                            .tracks
                            .get(&tid)
                            .and_then(|tr| tr.marks.get(&global_frame));
                        if is_drag_source {
                            painter.rect_stroke(
                                cell_rect.shrink(1.0),
                                2.0,
                                Stroke::new(1.0_f32, t.text_muted),
                                egui::StrokeKind::Inside,
                            );
                            if let Some(mark) = explicit_mark {
                                let label = match mark {
                                    CellMark::Cel(num) => num.to_string(),
                                    CellMark::Blank => "×".to_owned(),
                                };
                                painter.text(
                                    Pos2::new(cx_mid, cy_mid),
                                    Align2::CENTER_CENTER,
                                    label,
                                    FontId::monospace(mark_font_size),
                                    t.text_muted,
                                );
                            }
                        } else {
                            match explicit_mark {
                                Some(CellMark::Cel(num)) => {
                                    painter.text(
                                        Pos2::new(cx_mid, cy_mid),
                                        Align2::CENTER_CENTER,
                                        num.to_string(),
                                        FontId::monospace(mark_font_size),
                                        t.text_primary,
                                    );
                                }
                                Some(CellMark::Blank) => {
                                    painter.text(
                                        Pos2::new(cx_mid, cy_mid),
                                        Align2::CENTER_CENTER,
                                        "×",
                                        FontId::monospace(mark_font_size),
                                        t.retake,
                                    );
                                }
                                None => {
                                    if session.timeline.effective_cel(tid, global_frame).is_some() {
                                        painter.line_segment(
                                            [
                                                Pos2::new(cx_mid, y0 + 1.0),
                                                Pos2::new(cx_mid, y1 - 1.0),
                                            ],
                                            Stroke::new(
                                                1.2_f32,
                                                Color32::from_rgba_unmultiplied(160, 175, 200, 120),
                                            ),
                                        );
                                    }
                                }
                            }
                        }

                        if is_drag_target {
                            if let Some(drag) = active_mark_drag.as_ref() {
                                painter.rect_filled(
                                    cell_rect.shrink(0.5),
                                    2.0,
                                    Color32::from_rgba_unmultiplied(79, 140, 255, 115),
                                );
                                painter.rect_stroke(
                                    cell_rect.shrink(0.5),
                                    2.0,
                                    Stroke::new(1.5_f32, t.accent),
                                    egui::StrokeKind::Inside,
                                );
                                let (label, color) = match &drag.mark {
                                    CellMark::Cel(num) => (num.to_string(), t.text_primary),
                                    CellMark::Blank => ("×".to_owned(), t.retake),
                                };
                                painter.text(
                                    Pos2::new(cx_mid, cy_mid),
                                    Align2::CENTER_CENTER,
                                    label,
                                    FontId::monospace(mark_font_size),
                                    color,
                                );
                            }
                        }
                    }
                }

                // Subtle block seam divider + badge at block start
                painter.line_segment(
                    [slice_rect.left_top(), slice_rect.right_top()],
                    Stroke::new(1.5_f32, t.border),
                );
                painter.text(
                    Pos2::new(ruler_rect.min.x + 2.0, slice_rect.min.y + 2.0),
                    Align2::LEFT_TOP,
                    format!("S{}B{}", page_idx + 1, block_idx + 1),
                    FontId::monospace(8.5),
                    t.text_muted,
                );

                // Playhead highlight bar + auto-scroll during playback
                if current_loc == Some((page_idx, block_idx, current_loc.map_or(0, |l| l.2))) {
                    let f_in_block = current_loc.unwrap().2;
                    let py0 = grid_rect.min.y + f_in_block as f32 * row_h;
                    let playhead_rect = Rect::from_min_max(
                        Pos2::new(slice_rect.min.x, py0),
                        Pos2::new(slice_rect.max.x, py0 + row_h),
                    );
                    painter.rect_filled(
                        playhead_rect,
                        0.0,
                        Color32::from_rgba_unmultiplied(79, 140, 255, 62),
                    );
                    painter.line_segment(
                        [
                            Pos2::new(slice_rect.min.x, py0),
                            Pos2::new(slice_rect.max.x, py0),
                        ],
                        Stroke::new(2.0_f32, t.accent),
                    );
                    if session.clock.playing && session.xsheet_auto_follow {
                        ui.scroll_to_rect(playhead_rect.expand(row_h * 2.0), None);
                    }
                }

                // Hover cursor hint: Grab over placed marks (draggable), PointingHand for scrub
                if active_mark_drag.is_some() {
                    ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
                } else if slice_resp.hovered() {
                    let hovering_mark = strip_pointer_pos.is_some_and(|pos| {
                        if !grid_rect.contains(pos) {
                            return false;
                        }
                        let lx = (pos.x - grid_rect.min.x) / grid_rect.width().max(1.0);
                        let ly = (pos.y - grid_rect.min.y) / grid_rect.height().max(1.0);
                        let (gf, col_id) = strip_block_hit_test(
                            lx,
                            ly,
                            frames_per_block,
                            start_frame,
                            &layout.columns,
                            b_col_min,
                            b_col_max,
                        );
                        col_id
                            .and_then(|cid| {
                                layout
                                    .columns
                                    .iter()
                                    .find(|c| c.id == cid)
                                    .and_then(|c| c.track_id)
                            })
                            .is_some_and(|tid| {
                                session
                                    .timeline
                                    .tracks
                                    .get(&tid)
                                    .is_some_and(|tr| tr.marks.contains_key(&gf))
                            })
                    });
                    ui.ctx().set_cursor_icon(if hovering_mark {
                        CursorIcon::Grab
                    } else {
                        CursorIcon::PointingHand
                    });
                }

                // Video-editor-style interaction:
                // - Alt + Left-click or Middle-click: instant mark delete
                // - Left-drag starting on a placed cel mark: drag-to-move mark vertically
                // - Left-click or Left-drag on empty cell / ruler: immediate seek & scrub
                let alt_held = ui.input(|i| i.modifiers.alt);
                if !alt_held
                    && active_mark_drag.is_none()
                    && slice_resp.drag_started_by(egui::PointerButton::Primary)
                {
                    if let Some(pos) =
                        strip_press_origin.or_else(|| slice_resp.interact_pointer_pos())
                    {
                        if grid_rect.contains(pos) {
                            let lx = (pos.x - grid_rect.min.x) / grid_rect.width().max(1.0);
                            let ly = (pos.y - grid_rect.min.y) / grid_rect.height().max(1.0);
                            let (gf, col_id) = strip_block_hit_test(
                                lx,
                                ly,
                                frames_per_block,
                                start_frame,
                                &layout.columns,
                                b_col_min,
                                b_col_max,
                            );
                            if let Some(tid) = col_id.and_then(|cid| {
                                layout
                                    .columns
                                    .iter()
                                    .find(|c| c.id == cid)
                                    .and_then(|c| c.track_id)
                            }) {
                                if let Some(mark) = session
                                    .timeline
                                    .tracks
                                    .get(&tid)
                                    .and_then(|tr| tr.marks.get(&gf))
                                    .cloned()
                                {
                                    active_mark_drag = Some(MarkDragState {
                                        track_id: tid,
                                        from_frame: gf,
                                        mark,
                                        current_frame: gf,
                                    });
                                    actions.push(CheckerAction::SelectActiveTrack(tid));
                                }
                            }
                        }
                    }
                }

                let quick_delete =
                    slice_resp.middle_clicked() || (slice_resp.clicked() && alt_held);
                if quick_delete {
                    if let Some(pos) = slice_resp.interact_pointer_pos() {
                        let lx = (pos.x - grid_rect.min.x) / grid_rect.width().max(1.0);
                        let ly = (pos.y - grid_rect.min.y) / grid_rect.height().max(1.0);
                        let (gf, col_id) = strip_block_hit_test(
                            lx,
                            ly,
                            frames_per_block,
                            start_frame,
                            &layout.columns,
                            b_col_min,
                            b_col_max,
                        );
                        let track_id = col_id
                            .and_then(|cid| {
                                layout
                                    .columns
                                    .iter()
                                    .find(|c| c.id == cid)
                                    .and_then(|c| c.track_id)
                            })
                            .or(session.active_track_id);
                        if let Some(tid) = track_id {
                            actions.push(CheckerAction::ClearCellMark {
                                track_id: tid,
                                frame: gf,
                            });
                            actions.push(CheckerAction::SelectActiveTrack(tid));
                        }
                        actions.push(CheckerAction::SeekFrame(gf));
                    }
                } else if active_mark_drag.is_none()
                    && (slice_resp.clicked_by(egui::PointerButton::Primary)
                        || slice_resp.dragged_by(egui::PointerButton::Primary))
                {
                    if let Some(pos) = slice_resp.interact_pointer_pos() {
                        let lx = (pos.x - grid_rect.min.x) / grid_rect.width().max(1.0);
                        let ly = (pos.y - grid_rect.min.y) / grid_rect.height().max(1.0);
                        let (gf, col_id) = strip_block_hit_test(
                            lx,
                            ly,
                            frames_per_block,
                            start_frame,
                            &layout.columns,
                            b_col_min,
                            b_col_max,
                        );
                        if let Some(tid) = col_id.and_then(|cid| {
                            layout
                                .columns
                                .iter()
                                .find(|c| c.id == cid)
                                .and_then(|c| c.track_id)
                        }) {
                            actions.push(CheckerAction::SelectActiveTrack(tid));
                        }
                        actions.push(CheckerAction::SeekFrame(gf));
                    }
                }

                // Right-click context menu: sole placement entry point (cel numbers on top,
                // followed by Blank ×, Clear, and Loop In/Out).
                let menu_mem_id = Id::new(("strip_ctx_hit", page_idx, block_idx));
                if slice_resp.secondary_clicked() {
                    if let Some(pos) = slice_resp.interact_pointer_pos() {
                        let lx = (pos.x - grid_rect.min.x) / grid_rect.width().max(1.0);
                        let ly = (pos.y - grid_rect.min.y) / grid_rect.height().max(1.0);
                        let (gf, col_id) = strip_block_hit_test(
                            lx,
                            ly,
                            frames_per_block,
                            start_frame,
                            &layout.columns,
                            b_col_min,
                            b_col_max,
                        );
                        ui.memory_mut(|m| {
                            m.data.insert_temp(
                                menu_mem_id,
                                StripContextHit {
                                    global_frame: gf,
                                    column_id: col_id,
                                },
                            );
                        });
                    }
                }
                slice_resp.context_menu(|ui| {
                    render_cell_context_menu(ui, session, menu_mem_id, s, t, actions);
                });
            }
        }
        // Keep ref_uv used cleanly for aspect consistency
        let _ = ref_uv;
    });

    if let Some(drag) = active_mark_drag.as_ref() {
        if !primary_down {
            if drag.current_frame != drag.from_frame {
                actions.push(CheckerAction::MoveCellMark {
                    track_id: drag.track_id,
                    from_frame: drag.from_frame,
                    to_frame: drag.current_frame,
                });
                actions.push(CheckerAction::SeekFrame(drag.current_frame));
            }
            active_mark_drag = None;
        }
    }
    ui.memory_mut(|m| {
        if let Some(drag) = active_mark_drag {
            m.data.insert_temp(mark_drag_mem_id, drag);
        } else {
            m.data.remove::<MarkDragState>(mark_drag_mem_id);
        }
        m.data
            .insert_temp(scroll_x_mem_id, scroll_out.state.offset.x);
    });
}

fn render_cell_context_menu(
    ui: &mut Ui,
    session: &CheckerSession,
    menu_mem_id: Id,
    s: &UiStrings,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    ui.set_min_width(220.0);
    let stored_hit: Option<StripContextHit> = ui.memory(|m| m.data.get_temp(menu_mem_id));
    let Some(hit) = stored_hit else {
        ui.label(RichText::new("Select a cell").small().color(t.text_muted));
        return;
    };
    let track_id = hit
        .column_id
        .and_then(|cid| {
            session
                .layout
                .columns
                .iter()
                .find(|c| c.id == cid)
                .and_then(|c| c.track_id)
        })
        .or(session.active_track_id);
    let track_name = track_id
        .and_then(|tid| {
            session
                .cut
                .as_ref()
                .and_then(|c| c.tracks.iter().find(|tr| tr.track_id == tid))
                .map(|tr| tr.display_label())
        })
        .unwrap_or_default();
    let tc = format_timecode(
        u64::from(hit.global_frame + 1),
        TimecodeFormat::AnimeSheet24,
    );
    let title = if track_name.is_empty() {
        format!("Frame {} ({tc})", hit.global_frame + 1)
    } else {
        format!("{track_name} — Frame {} ({tc})", hit.global_frame + 1)
    };
    ui.label(RichText::new(title).strong().size(12.5));
    ui.separator();

    if let Some(tid) = track_id {
        let numbers = session.available_numbers_for_track(tid);
        if !numbers.is_empty() {
            egui::ScrollArea::vertical()
                .max_height(200.0)
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                        for num in numbers {
                            let btn = egui::Button::new(
                                RichText::new(num.to_string()).strong().size(13.0),
                            )
                            .min_size(Vec2::new(40.0, 28.0));
                            if ui.add(btn).clicked() {
                                actions.push(CheckerAction::SetCellMark {
                                    track_id: tid,
                                    frame: hit.global_frame,
                                    mark: CellMark::Cel(num),
                                });
                                actions.push(CheckerAction::SelectActiveTrack(tid));
                                actions.push(CheckerAction::SeekFrame(hit.global_frame));
                                ui.close();
                            }
                        }
                    });
                });
            ui.separator();
        }

        if ui.button(s.checker_blank_cel).clicked() {
            actions.push(CheckerAction::SetCellMark {
                track_id: tid,
                frame: hit.global_frame,
                mark: CellMark::Blank,
            });
            actions.push(CheckerAction::SelectActiveTrack(tid));
            actions.push(CheckerAction::SeekFrame(hit.global_frame));
            ui.close();
        }
        if ui.button(s.checker_clear_mark).clicked() {
            actions.push(CheckerAction::ClearCellMark {
                track_id: tid,
                frame: hit.global_frame,
            });
            actions.push(CheckerAction::SelectActiveTrack(tid));
            actions.push(CheckerAction::SeekFrame(hit.global_frame));
            ui.close();
        }
    }

    ui.separator();
    if ui
        .button(format!(
            "{} (#{})",
            s.checker_set_cut_end,
            hit.global_frame + 1
        ))
        .clicked()
    {
        actions.push(CheckerAction::SetCutLength(hit.global_frame + 1));
        ui.close();
    }
    if session.clock.total_frames != session.layout.total_frames()
        && ui.button(s.checker_reset_cut_end).clicked()
    {
        actions.push(CheckerAction::ResetCutLength);
        ui.close();
    }

    ui.separator();
    if ui
        .button(format!("Set Loop {}", s.checker_loop_in))
        .clicked()
    {
        actions.push(CheckerAction::SetLoopIn(Some(hit.global_frame)));
        ui.close();
    }
    if ui
        .button(format!("Set Loop {}", s.checker_loop_out))
        .clicked()
    {
        actions.push(CheckerAction::SetLoopOut(Some(hit.global_frame)));
        ui.close();
    }
}

/// Full-page 4-point calibration view (shown only while `session.calibration_mode == true`).
fn render_calibration_pages(
    ui: &mut Ui,
    session: &CheckerSession,
    base_w: f32,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    let layout = &session.layout;
    let frames_per_block = layout.frames_per_block.max(1);
    let zoom_ui_scale = session.xsheet_zoom.clamp(0.85, 1.8);
    let header_band_h = HEADER_BAND_H * zoom_ui_scale;

    for page_idx in 0..layout.page_count {
        let aspect = page_aspect_ratio(session, page_idx);
        let (page_w, page_h) = compute_xsheet_page_size(base_w, aspect, session.xsheet_zoom);

        let (page_rect, _) = ui.allocate_exact_size(Vec2::new(page_w, page_h), Sense::hover());
        let painter = ui.painter_at(page_rect);

        painter.rect_filled(page_rect, 4.0, Color32::from_rgb(0x16, 0x16, 0x1A));
        painter.rect_stroke(
            page_rect,
            4.0,
            Stroke::new(1.0_f32, t.border),
            egui::StrokeKind::Inside,
        );

        if let Some(ts_page) = session
            .cut
            .as_ref()
            .and_then(|c| c.timesheets.get(page_idx))
        {
            if let Some(tex) = session.timesheet_textures.get(&ts_page.path) {
                painter.image(
                    tex.id(),
                    page_rect,
                    Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
        }

        for (block_idx, block) in layout.blocks.iter().enumerate() {
            let block_rect = Rect::from_min_max(
                Pos2::new(
                    page_rect.min.x + block.x0 * page_w,
                    page_rect.min.y + block.y0 * page_h,
                ),
                Pos2::new(
                    page_rect.min.x + block.x1 * page_w,
                    page_rect.min.y + block.y1 * page_h,
                ),
            );
            let row_h = block_rect.height() / frames_per_block as f32;
            let header_y0 = (block_rect.min.y - header_band_h).max(page_rect.min.y + 18.0);
            let header_y1 = block_rect.min.y;

            // Subtle 6-frame horizontal grid lines so user aligns against sheet rulings
            for f in (0..=frames_per_block).step_by(6) {
                let y = block_rect.min.y + f as f32 * row_h;
                let w = if f % 24 == 0 { 1.4_f32 } else { 0.8_f32 };
                painter.line_segment(
                    [
                        Pos2::new(block_rect.min.x, y),
                        Pos2::new(block_rect.max.x, y),
                    ],
                    Stroke::new(w, Color32::from_rgba_unmultiplied(245, 184, 65, 160)),
                );
            }

            for col in &layout.columns {
                let Some((u0, u1)) = layout.column_page_x_range(block_idx, col) else {
                    continue;
                };
                let cx0 = page_rect.min.x + u0 * page_w;
                let cx1 = page_rect.min.x + u1 * page_w;
                let col_hdr =
                    Rect::from_min_max(Pos2::new(cx0, header_y0), Pos2::new(cx1, header_y1));
                painter.rect_filled(
                    col_hdr,
                    2.0,
                    Color32::from_rgba_unmultiplied(24, 24, 30, 190),
                );
                painter.rect_stroke(
                    col_hdr,
                    2.0,
                    Stroke::new(1.0_f32, t.warning_text),
                    egui::StrokeKind::Inside,
                );
                painter.text(
                    col_hdr.center(),
                    Align2::CENTER_CENTER,
                    column_display_label(session, col),
                    FontId::proportional(11.0),
                    t.text_primary,
                );

                // Drag header to move column
                let hdr_resp = ui.interact(
                    col_hdr,
                    Id::new(("cal_col_hdr", page_idx, block_idx, col.id.0)),
                    Sense::drag(),
                );
                if hdr_resp.dragged() {
                    let delta_x = hdr_resp.drag_delta().x / block_rect.width().max(1.0);
                    if delta_x.abs() > 1e-4 {
                        actions.push(CheckerAction::MoveSheetColumn {
                            id: col.id,
                            delta_x,
                        });
                    }
                }

                // Vertical column divider line
                painter.line_segment(
                    [
                        Pos2::new(cx0, block_rect.min.y),
                        Pos2::new(cx0, block_rect.max.y),
                    ],
                    Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(79, 140, 255, 180)),
                );

                // Right-edge resize handle
                let edge_rect = Rect::from_center_size(
                    Pos2::new(cx1, col_hdr.center().y),
                    Vec2::new(8.0, header_band_h),
                );
                let edge_resp = ui
                    .interact(
                        edge_rect,
                        Id::new(("cal_col_resize", page_idx, block_idx, col.id.0)),
                        Sense::drag(),
                    )
                    .on_hover_cursor(CursorIcon::ResizeHorizontal);
                if edge_resp.dragged() {
                    let new_x1 = col.x1 + edge_resp.drag_delta().x / block_rect.width().max(1.0);
                    if new_x1 > col.x0 + 0.04 {
                        actions.push(CheckerAction::ResizeSheetColumn {
                            id: col.id,
                            x0: col.x0,
                            x1: new_x1,
                        });
                    }
                }
            }

            painter.rect_stroke(
                block_rect,
                0.0,
                Stroke::new(1.6_f32, t.warning_text),
                egui::StrokeKind::Outside,
            );
            draw_block_corner_handle(
                ui, &painter, page_rect, page_idx, block_idx, *block, true, t, actions,
            );
            draw_block_corner_handle(
                ui, &painter, page_rect, page_idx, block_idx, *block, false, t, actions,
            );
        }

        ui.add_space(PAGE_GAP);
    }
}

fn page_aspect_ratio(session: &CheckerSession, page_idx: usize) -> f32 {
    if let Some(cut) = session.cut.as_ref() {
        if let Some(ts_page) = cut.timesheets.get(page_idx) {
            if let Some(tex) = session.timesheet_textures.get(&ts_page.path) {
                let [tw, th] = tex.size();
                if tw > 0 && th > 0 {
                    return th as f32 / tw as f32;
                }
            }
        }
        if let Some(tex) = session.timesheet_textures.values().next() {
            let [tw, th] = tex.size();
            if tw > 0 && th > 0 {
                return th as f32 / tw as f32;
            }
        }
    }
    DEFAULT_A4_ASPECT
}

#[allow(clippy::too_many_arguments)]
fn draw_block_corner_handle(
    ui: &mut Ui,
    painter: &egui::Painter,
    page_rect: Rect,
    page_idx: usize,
    block_idx: usize,
    block: SheetBlockRect,
    is_top_left: bool,
    t: &StudioTokens,
    actions: &mut Vec<CheckerAction>,
) {
    let px = page_rect.min.x + if is_top_left { block.x0 } else { block.x1 } * page_rect.width();
    let py = page_rect.min.y + if is_top_left { block.y0 } else { block.y1 } * page_rect.height();
    let center = Pos2::new(px, py);
    let handle_rect = Rect::from_center_size(center, Vec2::splat(16.0));
    let id = Id::new(("xsheet_cal_handle", page_idx, block_idx, is_top_left));
    let resp = ui
        .interact(handle_rect, id, Sense::drag())
        .on_hover_cursor(CursorIcon::Grab);

    painter.circle_filled(center, 6.5, t.warning_text);
    painter.circle_stroke(center, 6.5, Stroke::new(1.5_f32, Color32::BLACK));

    if resp.dragged() {
        let du = resp.drag_delta().x / page_rect.width().max(1.0);
        let dv = resp.drag_delta().y / page_rect.height().max(1.0);
        let mut updated = block;
        if is_top_left {
            updated.x0 = (updated.x0 + du).clamp(0.0, updated.x1 - 0.08);
            updated.y0 = (updated.y0 + dv).clamp(0.0, updated.y1 - 0.08);
        } else {
            updated.x1 = (updated.x1 + du).clamp(updated.x0 + 0.08, 1.0);
            updated.y1 = (updated.y1 + dv).clamp(updated.y0 + 0.08, 1.0);
        }
        actions.push(CheckerAction::UpdateBlockRect {
            block_idx,
            rect: updated,
        });
    }
}

fn column_display_label(session: &CheckerSession, col: &SheetColumn) -> String {
    if let (Some(tid), Some(cut)) = (col.track_id, session.cut.as_ref()) {
        if let Some(track) = cut.tracks.iter().find(|tr| tr.track_id == tid) {
            return track.display_label();
        }
    }
    col.label.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anime_checker::{SheetLayoutPreset, TimesheetLayout};

    #[test]
    fn xsheet_page_size_scales_isotropically_and_clamps_zoom() {
        let (w1, h1) = compute_xsheet_page_size(400.0, 1.5, 1.0);
        assert!((w1 - 400.0).abs() < 1e-3);
        assert!((h1 - 600.0).abs() < 1e-3);

        let (w2, h2) = compute_xsheet_page_size(400.0, 1.5, 2.5);
        assert!((w2 - 1000.0).abs() < 1e-3);
        assert!((h2 - 1500.0).abs() < 1e-3);
        assert!(((h2 / w2) - 1.5).abs() < 1e-4);

        // Out-of-range zoom clamps cleanly to [0.5, 4.0]
        let (w_lo, h_lo) = compute_xsheet_page_size(400.0, 1.414, 0.1);
        assert!((w_lo - 200.0).abs() < 1e-3);
        assert!(((h_lo / w_lo) - 1.414).abs() < 1e-4);

        let (w_hi, h_hi) = compute_xsheet_page_size(400.0, 1.414, 10.0);
        assert!((w_hi - 1600.0).abs() < 1e-3);
        assert!(((h_hi / w_hi) - 1.414).abs() < 1e-4);
    }

    #[test]
    fn strip_block_uv_crops_six_sec_blocks_and_expands_for_margin_columns() {
        let mut layout = TimesheetLayout::from_preset(&SheetLayoutPreset::six_sec(), 1);
        let b0 = layout.blocks[0]; // x0=0.06, y0=0.12, x1=0.48, y1=0.94
        let b1 = layout.blocks[1]; // x0=0.52, y0=0.12, x1=0.94, y1=0.94

        // Standard 6-sec blocks without margin columns
        let (uv0, min0, max0) = compute_strip_block_uv(b0, &layout.columns);
        assert!((uv0.min.x - 0.06).abs() < 1e-4);
        assert!((uv0.max.x - 0.48).abs() < 1e-4);
        assert!((uv0.min.y - 0.12).abs() < 1e-4);
        assert!((uv0.max.y - 0.94).abs() < 1e-4);
        assert!((min0 - 0.0).abs() < 1e-4);
        assert!((max0 - 1.0).abs() < 1e-4);

        let (uv1, _, _) = compute_strip_block_uv(b1, &layout.columns);
        assert!((uv1.min.x - 0.52).abs() < 1e-4);
        assert!((uv1.max.x - 0.94).abs() < 1e-4);

        // Adding margin column `A下` at x0=-0.14..-0.02 expands UV left to reveal left margin
        let margin_id = layout.add_margin_column("A下", None, -0.14, -0.02);
        let (uv0_ext, min_ext, max_ext) = compute_strip_block_uv(b0, &layout.columns);
        assert!(uv0_ext.min.x < 0.06);
        assert!((min_ext - (-0.14)).abs() < 1e-4);
        assert!((max_ext - 1.0).abs() < 1e-4);

        // Strip hit-test resolves both margin column and 2nd-block global frames (72..144)
        let (gf_margin, hit_col) =
            strip_block_hit_test(0.05, 0.5, 72, 0, &layout.columns, min_ext, max_ext);
        assert_eq!(gf_margin, 36);
        assert_eq!(hit_col, Some(margin_id));

        let (gf_b1, _) = strip_block_hit_test(0.5, 0.0, 72, 72, &layout.columns, min_ext, max_ext);
        assert_eq!(gf_b1, 72);
    }
}
