use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, Pos2, Rect, TextureFilter, TextureHandle, TextureOptions, TextureWrapMode, Ui,
    Vec2,
};
use viewer_core::config::{ScaleFilterMode, TransparentBgMode};

use crate::state::ViewerState;

/// Resolves the automatic interpolation mode and creates egui texture options.
pub fn texture_options(mode: ScaleFilterMode, zoom: f32) -> TextureOptions {
    let nearest = mode == ScaleFilterMode::Nearest
        || (mode == ScaleFilterMode::AutoNearestAbove200 && zoom >= 2.0);
    let filter = if nearest {
        TextureFilter::Nearest
    } else {
        TextureFilter::Linear
    };
    TextureOptions {
        magnification: filter,
        minification: filter,
        ..TextureOptions::LINEAR
    }
}

/// Physical screen pixels per source image pixel, accounting for fit-to-window
/// scaling, manual zoom, and HiDPI `pixels_per_point`.
pub fn effective_display_scale(
    viewport: Rect,
    image_size: (u32, u32),
    zoom: f32,
    fit_to_window: bool,
    pixels_per_point: f32,
) -> f32 {
    let (w, h) = image_size;
    if w == 0 || h == 0 {
        return (zoom * pixels_per_point).max(0.001);
    }
    let fit = if fit_to_window && viewport.width() > 0.0 && viewport.height() > 0.0 {
        (viewport.width() / w as f32).min(viewport.height() / h as f32)
    } else {
        1.0
    };
    (fit * zoom * pixels_per_point.max(0.5)).max(0.001)
}

/// Progressive blend factor `[0.0, 1.0]` for `Auto` interpolation as the user
/// zooms in: `0.0` (pure smooth) at `<= 1.0x`, smoothly sharpening on a
/// logarithmic curve between `1.0x` and `4.0x`, and `1.0` (pure crisp nearest
/// pixels) at `>= 4.0x`.
pub fn auto_pixel_blend(effective_scale: f32) -> f32 {
    const FULL_PIXEL_SCALE: f32 = 4.0;
    if !effective_scale.is_finite() || effective_scale <= 1.0 {
        return 0.0;
    }
    if effective_scale >= FULL_PIXEL_SCALE {
        return 1.0;
    }
    (effective_scale.ln() / FULL_PIXEL_SCALE.ln()).clamp(0.0, 1.0)
}

/// Selects the 2x box-filter mipmap level (`0..=max_level`) for zoomed-out
/// rendering on the software/Glow fallback path. Keeps Mip 0 down to ~54%
/// scale (`LOD_BIAS = +0.08`) so 70–95% fit views never upscale a half-res mip
/// and blur fine lines, while still anti-aliasing <=50% downscales cleanly.
pub fn mip_level_for_scale(effective_scale: f32, max_level: usize) -> usize {
    const DOWNSCALE_LOD_BIAS: f32 = 0.08;
    if max_level == 0 || !effective_scale.is_finite() || effective_scale >= 0.56 {
        return 0;
    }
    let level = (-effective_scale.log2() + DOWNSCALE_LOD_BIAS)
        .floor()
        .max(0.0) as usize;
    level.min(max_level)
}

/// Snaps a logical-point media rectangle onto physical display pixel
/// boundaries so 1:1 (100%) display aligns source pixels cleanly without
/// half-pixel resampling blur, and scaled edges stay crisp.
pub fn snap_rect_to_physical_pixels(
    rect: Rect,
    pixels_per_point: f32,
    image_size: (u32, u32),
) -> Rect {
    if !rect.min.x.is_finite()
        || !rect.min.y.is_finite()
        || !rect.max.x.is_finite()
        || !rect.max.y.is_finite()
    {
        return rect;
    }
    let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
        pixels_per_point
    } else {
        1.0
    };
    let (img_w, img_h) = image_size;
    let raw_w_px = rect.width() * ppp;
    let raw_h_px = rect.height() * ppp;
    let near_actual_size = img_w > 0
        && img_h > 0
        && (raw_w_px - img_w as f32).abs() <= 0.75
        && (raw_h_px - img_h as f32).abs() <= 0.75;
    if near_actual_size {
        let size_px = Vec2::new(img_w as f32, img_h as f32);
        let min_px = (rect.center() * ppp - size_px * 0.5).round();
        return Rect::from_min_size(
            Pos2::new(min_px.x / ppp, min_px.y / ppp),
            Vec2::new(size_px.x / ppp, size_px.y / ppp),
        );
    }
    let min_x = (rect.min.x * ppp).round();
    let min_y = (rect.min.y * ppp).round();
    let max_x = (rect.max.x * ppp).round().max(min_x + 1.0);
    let max_y = (rect.max.y * ppp).round().max(min_y + 1.0);
    Rect::from_min_max(
        Pos2::new(min_x / ppp, min_y / ppp),
        Pos2::new(max_x / ppp, max_y / ppp),
    )
}

/// Downsamples an RGBA8 image by 2x using an alpha-weighted box filter so
/// transparent edges do not pick up dark halos while opaque regions run on a
/// fast integer average path.
pub fn downsample_rgba_2x(width: usize, height: usize, rgba: &[u8]) -> (usize, usize, Vec<u8>) {
    let dst_w = (width / 2).max(1);
    let dst_h = (height / 2).max(1);
    let mut out = vec![0u8; dst_w * dst_h * 4];
    if width == 0 || height == 0 || rgba.len() < width * height * 4 {
        return (dst_w, dst_h, out);
    }
    for dy in 0..dst_h {
        let sy0 = dy * 2;
        let sy1 = (sy0 + 1).min(height - 1);
        let row0 = sy0 * width * 4;
        let row1 = sy1 * width * 4;
        let dst_row = dy * dst_w * 4;
        for dx in 0..dst_w {
            let sx0 = dx * 2;
            let sx1 = (sx0 + 1).min(width - 1);
            let i00 = row0 + sx0 * 4;
            let i10 = row0 + sx1 * 4;
            let i01 = row1 + sx0 * 4;
            let i11 = row1 + sx1 * 4;
            let a00 = u32::from(rgba[i00 + 3]);
            let a10 = u32::from(rgba[i10 + 3]);
            let a01 = u32::from(rgba[i01 + 3]);
            let a11 = u32::from(rgba[i11 + 3]);
            let a_sum = a00 + a10 + a01 + a11;
            let o = dst_row + dx * 4;
            if a_sum == 0 {
                continue;
            } else if a_sum == 1020 {
                out[o] = ((u32::from(rgba[i00])
                    + u32::from(rgba[i10])
                    + u32::from(rgba[i01])
                    + u32::from(rgba[i11])
                    + 2)
                    >> 2) as u8;
                out[o + 1] = ((u32::from(rgba[i00 + 1])
                    + u32::from(rgba[i10 + 1])
                    + u32::from(rgba[i01 + 1])
                    + u32::from(rgba[i11 + 1])
                    + 2)
                    >> 2) as u8;
                out[o + 2] = ((u32::from(rgba[i00 + 2])
                    + u32::from(rgba[i10 + 2])
                    + u32::from(rgba[i01 + 2])
                    + u32::from(rgba[i11 + 2])
                    + 2)
                    >> 2) as u8;
                out[o + 3] = 255;
            } else {
                let half = a_sum / 2;
                let r = u32::from(rgba[i00]) * a00
                    + u32::from(rgba[i10]) * a10
                    + u32::from(rgba[i01]) * a01
                    + u32::from(rgba[i11]) * a11;
                let g = u32::from(rgba[i00 + 1]) * a00
                    + u32::from(rgba[i10 + 1]) * a10
                    + u32::from(rgba[i01 + 1]) * a01
                    + u32::from(rgba[i11 + 1]) * a11;
                let b = u32::from(rgba[i00 + 2]) * a00
                    + u32::from(rgba[i10 + 2]) * a10
                    + u32::from(rgba[i01 + 2]) * a01
                    + u32::from(rgba[i11 + 2]) * a11;
                out[o] = ((r + half) / a_sum) as u8;
                out[o + 1] = ((g + half) / a_sum) as u8;
                out[o + 2] = ((b + half) / a_sum) as u8;
                out[o + 3] = ((a_sum + 2) >> 2) as u8;
            }
        }
    }
    (dst_w, dst_h, out)
}

pub fn background_color(mode: TransparentBgMode, dark: bool) -> Color32 {
    match mode {
        TransparentBgMode::Checker => Color32::from_gray(if dark { 45 } else { 225 }),
        TransparentBgMode::White => Color32::WHITE,
        TransparentBgMode::Black => Color32::BLACK,
        TransparentBgMode::Gray => Color32::from_gray(128),
    }
}

/// Paints a clipped checkerboard or solid transparency background.
pub fn paint_background(painter: &egui::Painter, rect: Rect, mode: TransparentBgMode, dark: bool) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let painter = painter.with_clip_rect(rect);
    let base = background_color(mode, dark);
    painter.rect_filled(rect, 0.0, base);
    if mode != TransparentBgMode::Checker {
        return;
    }
    let cell = 12.0;
    let light = Color32::from_gray(if dark { 72 } else { 245 });
    let dark_cell = Color32::from_gray(if dark { 45 } else { 205 });
    let mut row = 0usize;
    let mut y = rect.min.y;
    while y < rect.max.y {
        let mut column = 0usize;
        let mut x = rect.min.x;
        while x < rect.max.x {
            let color = if (row + column).is_multiple_of(2) {
                light
            } else {
                dark_cell
            };
            if color != base {
                let cell_rect = Rect::from_min_size(Pos2::new(x, y), Vec2::splat(cell));
                painter.rect_filled(cell_rect, 0.0, color);
            }
            x += cell;
            column += 1;
        }
        y += cell;
        row += 1;
    }
}

/// Computes the image rectangle, including fit-to-window and pan offsets.
pub fn image_rect(
    viewport: Rect,
    image_width: u32,
    image_height: u32,
    zoom: f32,
    pan: [f32; 2],
    fit_to_window: bool,
) -> Rect {
    if image_width == 0 || image_height == 0 {
        return viewport;
    }
    let fit = if fit_to_window {
        (viewport.width() / image_width as f32).min(viewport.height() / image_height as f32)
    } else {
        1.0
    };
    let scale = (fit * zoom).max(0.001);
    let size = Vec2::new(image_width as f32 * scale, image_height as f32 * scale);
    Rect::from_center_size(viewport.center() + Vec2::new(pan[0], pan[1]), size)
}

/// Zooms around `anchor` (the pointer), keeping the image pixel under
/// the cursor stationary. While `fit_to_window` is active, the first
/// tick starts from the actual effective scale (fit × zoom) so the
/// image does not jump on the first wheel event.
fn zoom_around_pointer(state: &mut ViewerState, viewport: Rect, anchor: Pos2, factor: f32) {
    let Some(image) = &state.current_image else {
        return;
    };
    let img_w = image.buffer.width as f32;
    let img_h = image.buffer.height as f32;
    if img_w <= 0.0 || img_h <= 0.0 {
        return;
    }
    let fit = if state.fit_to_window {
        (viewport.width() / img_w).min(viewport.height() / img_h)
    } else {
        1.0
    };
    // Effective scale before this tick, mirroring `image_rect`.
    let old_scale = (fit * state.zoom).max(0.001);
    let old_size = Vec2::new(img_w * old_scale, img_h * old_scale);
    let old_center = viewport.center() + Vec2::new(state.pan[0], state.pan[1]);
    // Normalized image coordinate under the cursor; scale-invariant.
    let u = (anchor - old_center) / old_size + Vec2::splat(0.5);
    // Zoom multiplies the effective scale. `set_zoom` clears
    // `fit_to_window`, so the new zoom equals the new effective scale.
    let target_zoom = (old_scale * factor).clamp(0.05, 64.0);
    let new_size = Vec2::new(img_w * target_zoom, img_h * target_zoom);
    let new_center = anchor - (u - Vec2::splat(0.5)) * new_size;
    state.pan = [
        new_center.x - viewport.center().x,
        new_center.y - viewport.center().y,
    ];
    state.set_zoom(target_zoom);
}

/// Maximum pointer travel (pixels) between press and release for the
/// gesture to count as a single click rather than a drag/pan.
pub const CLICK_SLOP_PX: f32 = 4.0;

/// Pure click-vs-drag classification helper (unit-testable): a release
/// reports a single click only when the press stayed inside the viewport,
/// the release is inside the viewport, travel is below [`CLICK_SLOP_PX`],
/// no annotation tool is active, and the gesture is not a double-click.
pub fn is_single_click_release(
    press: Option<Pos2>,
    release: Pos2,
    viewport: Rect,
    annotation_active: bool,
    is_double_click: bool,
) -> bool {
    if annotation_active || is_double_click {
        return false;
    }
    let Some(press) = press else { return false };
    if !viewport.contains(press) || !viewport.contains(release) {
        return false;
    }
    (release - press).length() < CLICK_SLOP_PX
}

/// Result of one pass of canvas input handling.
#[derive(Debug, Default, Clone, Copy)]
pub struct CanvasInput {
    /// A double-click was recognized (fullscreen toggle requested).
    pub fullscreen: bool,
    /// A non-drag single click was completed (release inside viewport).
    pub single_click: bool,
    /// The double-click consumed the preceding single-click gesture:
    /// callers should revert the toggle that single click performed.
    pub revert_single_click: bool,
    /// Plain mouse-wheel folder navigation: `-1` = previous, `+1` = next.
    pub folder_step: i32,
}

impl CanvasInput {
    fn none() -> Self {
        Self::default()
    }
}

/// Mouse interaction state for zoom, pan, double-click fullscreen, and
/// single-click detection, plus a cached 2x2 tiled checkerboard texture.
#[derive(Default)]
pub struct Canvas {
    dragging: bool,
    last_pointer: Option<Pos2>,
    last_click: Option<Instant>,
    press_pos: Option<Pos2>,
    click_reported: bool,
    double_active: bool,
    /// Cached 2x2 repeating checkerboard texture keyed by `dark` mode so
    /// painting a checkerboard across a 4K viewport takes 1 GPU quad instead
    /// of ~57,600 CPU-tessellated rectangles per frame.
    checker_texture: Option<(bool, TextureHandle)>,
}

impl std::fmt::Debug for Canvas {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Canvas")
            .field("dragging", &self.dragging)
            .field("last_pointer", &self.last_pointer)
            .field("last_click", &self.last_click)
            .field("press_pos", &self.press_pos)
            .field("click_reported", &self.click_reported)
            .field("double_active", &self.double_active)
            .finish()
    }
}

impl Canvas {
    /// Cancels any active canvas pan/click gesture (e.g., when a floating
    /// chrome island or video scrubber owns the pointer).
    pub fn cancel_drag(&mut self) {
        self.dragging = false;
        self.last_pointer = None;
        self.press_pos = None;
        self.click_reported = false;
    }

    /// Resets interaction state when switching media while preserving the
    /// cached GPU checkerboard texture.
    pub fn reset_interaction(&mut self) {
        self.dragging = false;
        self.last_pointer = None;
        self.last_click = None;
        self.press_pos = None;
        self.click_reported = false;
        self.double_active = false;
    }

    fn ensure_checker_texture(&mut self, ctx: &egui::Context, dark: bool) -> TextureHandle {
        if let Some((cached_dark, handle)) = self.checker_texture.as_ref() {
            if *cached_dark == dark {
                return handle.clone();
            }
        }
        let light = Color32::from_gray(if dark { 72 } else { 245 });
        let dark_cell = Color32::from_gray(if dark { 45 } else { 205 });
        let image = egui::ColorImage {
            size: [2, 2],
            source_size: Vec2::new(2.0, 2.0),
            pixels: vec![light, dark_cell, dark_cell, light],
        };
        let options = TextureOptions {
            magnification: TextureFilter::Nearest,
            minification: TextureFilter::Nearest,
            wrap_mode: TextureWrapMode::Repeat,
            mipmap_mode: None,
        };
        let handle = match self.checker_texture.take() {
            Some((_, mut existing)) => {
                existing.set(image, options);
                existing
            }
            None => ctx.load_texture("canvas-checker", image, options),
        };
        self.checker_texture = Some((dark, handle.clone()));
        handle
    }

    /// Handles canvas events without annotation guards.
    pub fn handle_input(
        &mut self,
        ui: &Ui,
        state: &mut ViewerState,
        viewport: Rect,
    ) -> CanvasInput {
        self.handle_input_with_annotation(ui, state, viewport, false)
    }

    /// Handles canvas events with an optional annotation-tool guard. While a
    /// Pen/Text tool is active, dragging is reserved for annotation input and
    /// double-click fullscreen is suppressed. Wheel zoom remains available.
    /// A non-drag primary click (release inside the viewport, travel below
    /// [`CLICK_SLOP_PX`], no annotation tool, not the second half of a
    /// double-click) is reported through [`CanvasInput::single_click`]; a
    /// recognized double-click sets [`CanvasInput::revert_single_click`] so
    /// the caller can undo the toggle the first click performed.
    pub fn handle_input_with_annotation(
        &mut self,
        ui: &Ui,
        state: &mut ViewerState,
        viewport: Rect,
        annotation_active: bool,
    ) -> CanvasInput {
        let mut result = CanvasInput::none();
        if annotation_active {
            self.dragging = false;
            self.last_pointer = None;
            self.press_pos = None;
            self.click_reported = false;
        }
        ui.input(|input| {
            for event in &input.events {
                match event {
                    egui::Event::PointerMoved(position) => {
                        state.note_activity(Instant::now());
                        if self.dragging && !annotation_active {
                            if let Some(previous) = self.last_pointer.replace(*position) {
                                let delta = *position - previous;
                                state.pan[0] += delta.x;
                                state.pan[1] += delta.y;
                            }
                        }
                    }
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        ..
                    } => {
                        state.note_activity(Instant::now());
                        if *pressed && viewport.contains(*pos) && !annotation_active {
                            let now = Instant::now();
                            let double_click = self.last_click.is_some_and(|last| {
                                now.checked_duration_since(last)
                                    .is_some_and(|elapsed| elapsed <= Duration::from_millis(500))
                            });
                            if double_click {
                                result.fullscreen = true;
                                result.revert_single_click = self.click_reported;
                                self.last_click = None;
                                self.dragging = false;
                                self.press_pos = None;
                                self.click_reported = false;
                                self.double_active = true;
                            } else {
                                self.last_click = Some(now);
                                self.dragging = true;
                                self.last_pointer = Some(*pos);
                                self.press_pos = Some(*pos);
                                self.click_reported = false;
                            }
                        } else if !*pressed {
                            let press = self.press_pos.take();
                            self.dragging = false;
                            self.last_pointer = None;
                            if is_single_click_release(
                                press,
                                *pos,
                                viewport,
                                annotation_active,
                                self.double_active,
                            ) {
                                result.single_click = true;
                                self.click_reported = true;
                            }
                            self.double_active = false;
                        }
                    }
                    egui::Event::MouseWheel {
                        unit,
                        delta,
                        modifiers,
                    } => {
                        state.note_activity(Instant::now());
                        if let Some(pointer) =
                            input.pointer.hover_pos().filter(|p| viewport.contains(*p))
                        {
                            let plain = !modifiers.ctrl
                                && !modifiers.shift
                                && !modifiers.command
                                && !modifiers.alt;
                            let alt_only = modifiers.alt
                                && !modifiers.ctrl
                                && !modifiers.shift
                                && !modifiers.command;
                            let zoom_wheel = match state.config.wheel_action {
                                viewer_core::config::WheelAction::Navigate => alt_only,
                                viewer_core::config::WheelAction::Zoom => plain,
                            };
                            let nav_wheel = match state.config.wheel_action {
                                viewer_core::config::WheelAction::Navigate => plain,
                                viewer_core::config::WheelAction::Zoom => alt_only,
                            };
                            if zoom_wheel {
                                // Zoom anchored at pointer.
                                let lines = match unit {
                                    egui::MouseWheelUnit::Line => delta.y,
                                    egui::MouseWheelUnit::Point => delta.y / 40.0,
                                    egui::MouseWheelUnit::Page => delta.y * 3.0,
                                };
                                let factor = 1.12_f32.powf(lines.clamp(-5.0, 5.0));
                                if state.current_image.is_some() {
                                    zoom_around_pointer(state, viewport, pointer, factor);
                                } else {
                                    let base = if state.fit_to_window { 1.0 } else { state.zoom };
                                    state.set_zoom(base * factor);
                                }
                            } else if nav_wheel && delta.y.abs() > 0.01 {
                                // Step through previous / next media in folder.
                                result.folder_step = if delta.y > 0.0 { -1 } else { 1 };
                            }
                        }
                    }
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Middle,
                        pressed: true,
                        ..
                    } => {
                        state.note_activity(Instant::now());
                        if viewport.contains(*pos) {
                            state.reset_view();
                        }
                    }
                    _ => {}
                }
            }
        });
        result
    }

    /// Draws the background and the current RGBA texture.
    /// `image_size` supplies the displayed surface dimensions (still image
    /// or streamed video frame); `None` draws only the background.
    /// While `video_active` is true the checkerboard is replaced by the
    /// solid dark video background (`Color32::from_rgb(0x09, 0x0A, 0x0D)`).
    pub fn paint(
        &mut self,
        ui: &mut Ui,
        state: &ViewerState,
        texture: &TextureHandle,
        viewport: Rect,
        image_size: Option<(u32, u32)>,
        video_active: bool,
    ) {
        self.paint_in_rects(
            ui,
            state,
            texture,
            viewport,
            viewport,
            image_size,
            video_active,
        );
    }

    /// Paints the background edge-to-edge across `bg_viewport` (eliminating any
    /// top/bottom band behind floating islands), while fitting the media inside
    /// `media_viewport` so floating controls never cover fitted images/videos.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_in_rects(
        &mut self,
        ui: &mut Ui,
        state: &ViewerState,
        texture: &TextureHandle,
        bg_viewport: Rect,
        media_viewport: Rect,
        image_size: Option<(u32, u32)>,
        video_active: bool,
    ) {
        self.paint_in_rects_with_overlay(
            ui,
            state,
            texture,
            None,
            bg_viewport,
            media_viewport,
            image_size,
            video_active,
        );
    }

    /// Paints only the edge-to-edge canvas background (video dark backdrop,
    /// tiled GPU checkerboard, or solid color) so custom `wgpu` media renderers
    /// can composite directly on top without duplicating background logic.
    pub fn paint_canvas_background(
        &mut self,
        ui: &mut Ui,
        state: &ViewerState,
        bg_viewport: Rect,
        video_active: bool,
    ) {
        let dark = ui.visuals().dark_mode;
        if video_active {
            if bg_viewport.width() > 0.0 && bg_viewport.height() > 0.0 {
                ui.painter()
                    .rect_filled(bg_viewport, 0.0, Color32::from_rgb(0x09, 0x0A, 0x0D));
            }
        } else if state.config.transparent_bg == TransparentBgMode::Checker {
            if bg_viewport.width() > 0.0 && bg_viewport.height() > 0.0 {
                const CHECKER_TILE_PX: f32 = 24.0;
                let checker = self.ensure_checker_texture(ui.ctx(), dark);
                let uv = Rect::from_min_max(
                    Pos2::ZERO,
                    Pos2::new(
                        bg_viewport.width() / CHECKER_TILE_PX,
                        bg_viewport.height() / CHECKER_TILE_PX,
                    ),
                );
                ui.painter().with_clip_rect(bg_viewport).image(
                    checker.id(),
                    bg_viewport,
                    uv,
                    Color32::WHITE,
                );
            }
        } else {
            paint_background(ui.painter(), bg_viewport, state.config.transparent_bg, dark);
        }
    }

    /// Same as [`Self::paint_in_rects`], plus an optional `(nearest_texture, blend)`
    /// overlay for progressive smooth-to-pixel zoom transitions in `Auto` mode.
    #[allow(clippy::too_many_arguments)]
    pub fn paint_in_rects_with_overlay(
        &mut self,
        ui: &mut Ui,
        state: &ViewerState,
        texture: &TextureHandle,
        nearest_overlay: Option<(&TextureHandle, f32)>,
        bg_viewport: Rect,
        media_viewport: Rect,
        image_size: Option<(u32, u32)>,
        video_active: bool,
    ) {
        self.paint_canvas_background(ui, state, bg_viewport, video_active);
        if let Some((width, height)) = image_size {
            let raw_rect = image_rect(
                media_viewport,
                width,
                height,
                state.zoom,
                state.pan,
                state.fit_to_window,
            );
            let rect = snap_rect_to_physical_pixels(
                raw_rect,
                ui.ctx().pixels_per_point(),
                (width, height),
            );
            let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
            let painter = ui.painter().with_clip_rect(bg_viewport);
            match nearest_overlay {
                Some((nearest_tex, blend)) if blend >= 0.996 => {
                    painter.image(nearest_tex.id(), rect, uv, Color32::WHITE);
                }
                Some((nearest_tex, blend)) if blend > 0.004 => {
                    painter.image(texture.id(), rect, uv, Color32::WHITE);
                    let alpha = (blend.clamp(0.0, 1.0) * 255.0).round() as u8;
                    painter.image(nearest_tex.id(), rect, uv, Color32::from_white_alpha(alpha));
                }
                _ => {
                    painter.image(texture.id(), rect, uv, Color32::WHITE);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use media_image::DecodedImage;
    use viewer_core::color::ColorMetadata;
    use viewer_core::media::PixelBuffer;

    #[test]
    fn texture_filter_follows_auto_threshold() {
        let smooth = texture_options(ScaleFilterMode::AutoNearestAbove200, 1.99);
        let nearest = texture_options(ScaleFilterMode::AutoNearestAbove200, 2.0);
        assert!(matches!(smooth.magnification, TextureFilter::Linear));
        assert!(matches!(nearest.magnification, TextureFilter::Nearest));
    }

    #[test]
    fn auto_pixel_blend_and_mip_levels_scale_progressively() {
        assert_eq!(auto_pixel_blend(0.5), 0.0);
        assert_eq!(auto_pixel_blend(1.0), 0.0);
        let mid = auto_pixel_blend(2.0);
        assert!((mid - 0.5).abs() < 0.01);
        assert!(auto_pixel_blend(3.0) > mid);
        assert_eq!(auto_pixel_blend(4.0), 1.0);
        assert_eq!(auto_pixel_blend(8.0), 1.0);

        assert_eq!(mip_level_for_scale(1.0, 4), 0);
        assert_eq!(mip_level_for_scale(0.85, 4), 0);
        assert_eq!(mip_level_for_scale(0.78, 4), 0);
        assert_eq!(mip_level_for_scale(0.60, 4), 0);
        assert_eq!(mip_level_for_scale(0.5, 4), 1);
        assert_eq!(mip_level_for_scale(0.35, 4), 1);
        assert_eq!(mip_level_for_scale(0.25, 4), 2);
        assert_eq!(mip_level_for_scale(0.125, 4), 3);
        assert_eq!(mip_level_for_scale(0.01, 4), 4);
    }

    #[test]
    fn snap_rect_to_physical_pixels_locks_actual_size_and_aligns_edges() {
        // Fractional 1:1 rectangle locks to exact integer physical pixels.
        let raw = Rect::from_min_size(Pos2::new(10.37, 20.62), Vec2::new(100.2, 50.1));
        let snapped = snap_rect_to_physical_pixels(raw, 1.0, (100, 50));
        assert_eq!(snapped.min.x, snapped.min.x.round());
        assert_eq!(snapped.min.y, snapped.min.y.round());
        assert!((snapped.width() - 100.0).abs() < 1e-5);
        assert!((snapped.height() - 50.0).abs() < 1e-5);

        // HiDPI (1.5x) scaled rectangle aligns both edges onto physical pixels.
        let scaled = Rect::from_min_size(Pos2::new(5.2, 7.1), Vec2::new(123.3, 61.7));
        let snapped_hidpi = snap_rect_to_physical_pixels(scaled, 1.5, (1920, 1080));
        assert!(((snapped_hidpi.min.x * 1.5) - (snapped_hidpi.min.x * 1.5).round()).abs() < 1e-4);
        assert!(((snapped_hidpi.min.y * 1.5) - (snapped_hidpi.min.y * 1.5).round()).abs() < 1e-4);
        assert!(((snapped_hidpi.max.x * 1.5) - (snapped_hidpi.max.x * 1.5).round()).abs() < 1e-4);
        assert!(((snapped_hidpi.max.y * 1.5) - (snapped_hidpi.max.y * 1.5).round()).abs() < 1e-4);
    }

    #[test]
    fn downsample_rgba_2x_preserves_opaque_and_transparent_edges() {
        // 2x2: one opaque white pixel + three fully transparent black pixels.
        let src = [255, 255, 255, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let (w, h, dst) = downsample_rgba_2x(2, 2, &src);
        assert_eq!((w, h), (1, 1));
        // Alpha-weighted RGB stays pure white (255,255,255) instead of dark-fringed gray.
        assert_eq!(&dst[..3], &[255, 255, 255]);
        assert_eq!(dst[3], 64);
    }

    #[test]
    fn image_rect_centers_and_pans() {
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0));
        let rect = image_rect(viewport, 100, 50, 1.0, [10.0, 0.0], true);
        assert!((rect.width() - 200.0).abs() < 0.01);
        assert!((rect.center().x - 110.0).abs() < 0.01);
    }

    #[test]
    fn zoom_from_fit_uses_effective_scale_and_preserves_cursor_anchor() {
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let anchor = Pos2::new(100.0, 120.0);
        let mut state = ViewerState {
            current_image: Some(DecodedImage {
                buffer: std::sync::Arc::new(PixelBuffer {
                    width: 6000,
                    height: 4000,
                    rgba8: Vec::new(),
                }),
                color: ColorMetadata::default(),
                source_format: "psd".to_owned(),
                has_icc_profile: false,
                file_size_bytes: 0,
            }),
            ..ViewerState::default()
        };
        let old_rect = image_rect(
            viewport,
            6000,
            4000,
            state.zoom,
            state.pan,
            state.fit_to_window,
        );
        let old_u = (anchor - old_rect.center()) / old_rect.size() + Vec2::splat(0.5);

        zoom_around_pointer(&mut state, viewport, anchor, 1.12);

        assert!(!state.fit_to_window);
        assert!((state.zoom - 0.224).abs() < 0.0001);
        assert!(state.zoom < 1.0);
        let new_rect = image_rect(
            viewport,
            6000,
            4000,
            state.zoom,
            state.pan,
            state.fit_to_window,
        );
        let new_u = (anchor - new_rect.center()) / new_rect.size() + Vec2::splat(0.5);
        assert!((old_u.x - new_u.x).abs() < 0.0001);
        assert!((old_u.y - new_u.y).abs() < 0.0001);
    }

    #[test]
    fn single_click_helper_rules() {
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0));
        // Press inside, release inside, tiny travel: a click.
        let press = Pos2::new(50.0, 50.0);
        assert!(is_single_click_release(
            Some(press),
            Pos2::new(51.0, 51.0),
            viewport,
            false,
            false
        ));
        // Travel at/above the slop radius is a drag.
        assert!(!is_single_click_release(
            Some(press),
            Pos2::new(50.0 + CLICK_SLOP_PX, 50.0),
            viewport,
            false,
            false
        ));
        // Release outside the viewport never reports a click.
        assert!(!is_single_click_release(
            Some(press),
            Pos2::new(300.0, 50.0),
            viewport,
            false,
            false
        ));
        // Annotation tools and double clicks suppress the report.
        assert!(!is_single_click_release(
            Some(press),
            press,
            viewport,
            true,
            false
        ));
        assert!(!is_single_click_release(
            Some(press),
            press,
            viewport,
            false,
            true
        ));
        // No press recorded: no click.
        assert!(!is_single_click_release(
            None, press, viewport, false, false
        ));
    }

    #[test]
    fn click_drag_and_double_click_flow() {
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0));
        let press = |pos: Pos2| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::default(),
        };
        let release = |pos: Pos2| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        };
        let run = |events: Vec<egui::Event>| -> CanvasInput {
            let mut canvas = Canvas::default();
            let mut state = ViewerState::default();
            let context = egui::Context::default();
            let mut out = CanvasInput::none();
            let _ = context.run(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    events,
                    ..egui::RawInput::default()
                },
                |context| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(context, |ui| {
                            out = canvas.handle_input(ui, &mut state, viewport);
                        });
                },
            );
            out
        };
        // Plain click inside the viewport.
        let result = run(vec![
            press(Pos2::new(50.0, 50.0)),
            release(Pos2::new(50.0, 50.0)),
        ]);
        assert!(result.single_click);
        assert!(!result.fullscreen);
        // Drag beyond the slop radius: no click.
        let result = run(vec![
            press(Pos2::new(50.0, 50.0)),
            egui::Event::PointerMoved(Pos2::new(90.0, 50.0)),
            release(Pos2::new(90.0, 50.0)),
        ]);
        assert!(!result.single_click);
        // Second press of a double click: fullscreen + revert the first
        // click's toggle, and the second release reports no click.
        let result = run(vec![
            press(Pos2::new(50.0, 50.0)),
            release(Pos2::new(50.0, 50.0)),
            press(Pos2::new(51.0, 50.0)),
            release(Pos2::new(51.0, 50.0)),
        ]);
        assert!(result.fullscreen);
        assert!(result.revert_single_click);
        // The first click of the double click is still reported; the
        // caller toggles playback and then reverts it (net zero).
        assert!(result.single_click);
        // Annotation tools suppress clicks entirely.
        let mut canvas = Canvas::default();
        let mut state = ViewerState::default();
        let context = egui::Context::default();
        let mut out = CanvasInput::none();
        let _ = context.run(
            egui::RawInput {
                screen_rect: Some(viewport),
                events: vec![press(Pos2::new(50.0, 50.0)), release(Pos2::new(50.0, 50.0))],
                ..egui::RawInput::default()
            },
            |context| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(context, |ui| {
                        out = canvas.handle_input_with_annotation(ui, &mut state, viewport, true);
                    });
            },
        );
        assert!(!out.single_click);
    }

    #[test]
    fn middle_click_inside_viewport_resets_fit() {
        let viewport = Rect::from_min_size(Pos2::ZERO, Vec2::new(200.0, 100.0));
        let mut state = ViewerState {
            fit_to_window: false,
            zoom: 3.0,
            pan: [20.0, -10.0],
            ..ViewerState::default()
        };
        let mut canvas = Canvas::default();
        let input = egui::RawInput {
            screen_rect: Some(viewport),
            events: vec![egui::Event::PointerButton {
                pos: Pos2::new(50.0, 50.0),
                button: egui::PointerButton::Middle,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            }],
            ..egui::RawInput::default()
        };
        let context = egui::Context::default();
        let _ = context.run(input, |context| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE)
                .show(context, |ui| {
                    canvas.handle_input(ui, &mut state, ui.max_rect());
                });
        });

        assert!(state.fit_to_window);
        assert_eq!(state.zoom, 1.0);
        assert_eq!(state.pan, [0.0, 0.0]);
    }
}
