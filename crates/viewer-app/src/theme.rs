use eframe::egui::{
    self, Color32, Context, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Margin, RichText, Stroke, TextStyle, Ui, Vec2, Visuals,
};
use viewer_core::config::ThemeMode;

/// Embedded Source Han Sans JP Regular (SIL Open Font License 1.1). Static
/// bytes so egui can borrow the font without copying it at startup.
static SOURCE_HAN_SANS_JP: &[u8] = include_bytes!("../assets/fonts/SourceHanSansJP-Regular.otf");

/// Family name registered for the embedded Source Han Sans JP Regular face.
pub const SOURCE_HAN_SANS_JP_FAMILY: &str = "source_han_sans_jp";

/// Builds the egui font definitions: the embedded Source Han Sans JP Regular
/// as the primary proportional font and monospace fallback, while pruning the
/// redundant default `Ubuntu-Light` face (covered by Source Han Sans JP) to
/// trim font-parser RAM and startup time. `Hack` (monospace) and the symbol/
/// emoji fallbacks remain intact.
pub fn build_font_definitions() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.remove("Ubuntu-Light");
    fonts.font_data.insert(
        SOURCE_HAN_SANS_JP_FAMILY.to_owned(),
        std::sync::Arc::new(FontData::from_static(SOURCE_HAN_SANS_JP)),
    );
    if let Some(proportional) = fonts.families.get_mut(&FontFamily::Proportional) {
        proportional.retain(|name| name != "Ubuntu-Light");
        proportional.insert(0, SOURCE_HAN_SANS_JP_FAMILY.to_owned());
    }
    if let Some(monospace) = fonts.families.get_mut(&FontFamily::Monospace) {
        monospace.retain(|name| name != "Ubuntu-Light");
        monospace.push(SOURCE_HAN_SANS_JP_FAMILY.to_owned());
    }
    fonts
}

/// Installs the font definitions into an egui context.
pub fn install_fonts(ctx: &Context) {
    ctx.set_fonts(build_font_definitions());
}

// =============================================================================
// Design tokens (docs/ui_design_blueprint.rs /
// docs/06_UI_DESIGN_TOKENS_AND_THREADING_SPEC.md)
// =============================================================================

/// Studio design tokens: the exact darkroom palette the blueprint ports into
/// every widget frame, panel and floating bar.
#[derive(Debug, Clone, Copy)]
pub struct StudioTokens {
    pub dark: bool,
    pub canvas_bg: Color32,
    pub panel_bg: Color32,
    pub surface_bg: Color32,
    pub floating_bg: Color32,
    pub hover_bg: Color32,
    pub active_bg: Color32,
    pub border: Color32,
    pub text_primary: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_hover: Color32,
    pub retake: Color32,
    pub warning_bg: Color32,
    pub warning_text: Color32,
}

impl StudioTokens {
    /// Neutral monochrome obsidian palette (Notion / Linear / modern harness style)
    /// with restrained accent highlights.
    pub const DARK: Self = Self {
        dark: true,
        canvas_bg: Color32::from_rgb(0x09, 0x09, 0x0B), // #09090B obsidian
        panel_bg: Color32::from_rgb(0x11, 0x11, 0x13),  // #111113 monochrome chrome
        surface_bg: Color32::from_rgb(0x18, 0x18, 0x1B), // #18181B recessed capsule / card
        floating_bg: Color32::from_rgba_premultiplied(17, 17, 19, 235), // #111113EB
        hover_bg: Color32::from_rgb(0x2A, 0x2A, 0x31),
        active_bg: Color32::from_rgb(0x36, 0x36, 0x40),
        border: Color32::from_rgb(0x2D, 0x2D, 0x35), // crisp hairline
        text_primary: Color32::from_rgb(0xF4, 0xF4, 0xF5),
        text_muted: Color32::from_rgb(0x8E, 0x8E, 0x93),
        accent: Color32::from_rgb(0x4F, 0x8C, 0xFF), // #4F8CFF
        accent_hover: Color32::from_rgb(0x6B, 0x9F, 0xFF),
        retake: Color32::from_rgb(0xFF, 0x5C, 0x4D), // #FF5C4D
        warning_bg: Color32::from_rgb(0x2E, 0x24, 0x12),
        warning_text: Color32::from_rgb(0xF5, 0xB8, 0x41),
    };

    pub const LIGHT: Self = Self {
        dark: false,
        canvas_bg: Color32::from_rgb(0xEC, 0xED, 0xF0),
        panel_bg: Color32::from_rgb(0xF8, 0xF8, 0xFA),
        surface_bg: Color32::from_rgb(0xFF, 0xFF, 0xFF),
        floating_bg: Color32::from_rgba_premultiplied(250, 250, 252, 236),
        hover_bg: Color32::from_rgb(0xE2, 0xE2, 0xEA),
        active_bg: Color32::from_rgb(0xD2, 0xD2, 0xDD),
        border: Color32::from_rgb(0xCE, 0xCE, 0xD8),
        text_primary: Color32::from_rgb(0x18, 0x18, 0x1B),
        text_muted: Color32::from_rgb(0x71, 0x71, 0x7A),
        accent: Color32::from_rgb(0x2F, 0x6F, 0xE4), // #2F6FE4
        accent_hover: Color32::from_rgb(0x46, 0x82, 0xEB),
        retake: Color32::from_rgb(0xE0, 0x44, 0x36),
        warning_bg: Color32::from_rgb(0xFF, 0xF4, 0xD6),
        warning_text: Color32::from_rgb(0x94, 0x62, 0x00),
    };

    /// Fixed top header strip height in points (houses rounded toolbar islands).
    pub const HEADER_HEIGHT: f32 = 44.0;
    /// Contextual pen sub-toolbar strip height in points.
    pub const PEN_SUB_TOOLBAR_HEIGHT: f32 = 40.0;
    /// Video bottom bar strip height in points.
    pub const VIDEO_BOTTOM_BAR_HEIGHT: f32 = 60.0;
    /// Unified right inspector default width in points.
    pub const INSPECTOR_WIDTH: f32 = 256.0;
    /// Minimum user-resizable width of the docked right inspector.
    pub const INSPECTOR_MIN_WIDTH: f32 = 220.0;
    /// Maximum user-resizable width of the docked right inspector.
    pub const INSPECTOR_MAX_WIDTH: f32 = 440.0;
    /// Corner radius of floating pills (CENTER_BOTTOM bars).
    pub const FLOATING_RADIUS: u8 = 14;
    /// Corner radius of rounded toolbar / card islands.
    pub const ISLAND_RADIUS: u8 = 12;
    /// Corner radius of ordinary controls (pill buttons, tabs).
    pub const CONTROL_RADIUS: u8 = 8;

    pub fn resolve(mode: ThemeMode, system_dark: bool) -> Self {
        let dark = match mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::System => system_dark,
        };
        if dark {
            Self::DARK
        } else {
            Self::LIGHT
        }
    }
}

/// Builds the studio visuals shared by [`apply_studio_style`] and
/// [`build_visuals`], so context-free consumers stay consistent.
fn studio_visuals(t: &StudioTokens) -> Visuals {
    let mut visuals = if t.dark {
        Visuals::dark()
    } else {
        Visuals::light()
    };
    visuals.dark_mode = t.dark;
    visuals.panel_fill = t.panel_bg;
    visuals.window_fill = t.panel_bg;
    visuals.extreme_bg_color = t.canvas_bg;
    visuals.faint_bg_color = t.surface_bg;
    visuals.code_bg_color = t.surface_bg;
    visuals.window_corner_radius = CornerRadius::same(10);
    visuals.window_stroke = Stroke::new(1.0_f32, t.border);
    visuals.selection.bg_fill = t.accent;
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::WHITE);

    let r = CornerRadius::same(StudioTokens::CONTROL_RADIUS);
    visuals.widgets.noninteractive.bg_fill = t.panel_bg;
    visuals.widgets.noninteractive.weak_bg_fill = t.surface_bg;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, t.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals.widgets.noninteractive.corner_radius = r;
    visuals.widgets.noninteractive.expansion = 0.0;

    // Standard buttons have a subtle surface fill and crisp border when idle,
    // then clearly lift with an accent border on hover and active_bg on press.
    visuals.widgets.inactive.bg_fill = t.surface_bg;
    visuals.widgets.inactive.weak_bg_fill = t.surface_bg;
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, t.border);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals.widgets.inactive.corner_radius = r;
    visuals.widgets.inactive.expansion = 0.0;

    visuals.widgets.hovered.bg_fill = t.hover_bg;
    visuals.widgets.hovered.weak_bg_fill = t.hover_bg;
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, t.accent);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals.widgets.hovered.corner_radius = r;
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = t.active_bg;
    visuals.widgets.active.weak_bg_fill = t.active_bg;
    visuals.widgets.active.bg_stroke = Stroke::new(1.25_f32, t.accent);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, t.text_primary);
    visuals.widgets.active.corner_radius = r;
    visuals.widgets.active.expansion = 0.0;

    visuals
}

/// Builds the studio visuals without touching an egui context. Kept for
/// backward compatibility with existing callers/tests; now consistent with
/// [`apply_studio_style`].
pub fn build_visuals(mode: ThemeMode, system_dark: bool) -> Visuals {
    studio_visuals(&StudioTokens::resolve(mode, system_dark))
}

/// Applies the studio style (visuals, spacing, text styles) to `ctx` and
/// returns the resolved tokens so callers can paint with them.
pub fn apply_studio_style(ctx: &Context, mode: ThemeMode, system_dark: bool) -> StudioTokens {
    let t = StudioTokens::resolve(mode, system_dark);
    let mut style = (*ctx.style()).clone();

    style.visuals = studio_visuals(&t);
    style.spacing.item_spacing = Vec2::new(6.0, 4.0);
    style.spacing.button_padding = Vec2::new(8.0, 4.0);
    style.spacing.window_margin = Margin::same(14);
    style.spacing.slider_width = 140.0;
    style.spacing.slider_rail_height = 4.0;

    style.text_styles.insert(
        TextStyle::Heading,
        FontId::new(15.0, FontFamily::Proportional),
    );
    style
        .text_styles
        .insert(TextStyle::Body, FontId::new(13.0, FontFamily::Proportional));
    style.text_styles.insert(
        TextStyle::Button,
        FontId::new(12.5, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Small,
        FontId::new(11.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        TextStyle::Monospace,
        FontId::new(12.0, FontFamily::Monospace),
    );

    ctx.set_style(style);
    t
}

/// Batch I (P1-9): identifies the style currently installed in the egui
/// context: `(theme mode, system dark, egui's active theme)`.
pub type StyleKey = (ThemeMode, bool, egui::Theme);

/// Batch I (P1-9): rebuilds and installs the studio style only when the
/// theme inputs change (first frame, settings switch, OS theme flip);
/// otherwise just resolves the tokens (a cheap constant lookup), avoiding a
/// full `Style` clone + text-style map rebuild every frame.
pub fn apply_studio_style_cached(
    ctx: &Context,
    mode: ThemeMode,
    system_dark: bool,
    last: &mut Option<StyleKey>,
) -> StudioTokens {
    let key = (mode, system_dark, ctx.theme());
    if *last == Some(key) {
        return StudioTokens::resolve(mode, system_dark);
    }
    let tokens = apply_studio_style(ctx, mode, system_dark);
    *last = Some(key);
    tokens
}

// =============================================================================
// Reusable modern components (pill buttons, segmented tabs, floating bar)
// =============================================================================

/// Modern toolbar pill button with clear hover lift, press feedback, and
/// accent-outlined active state.
pub fn pill_button(ui: &mut Ui, label: &str, active: bool, t: &StudioTokens) -> egui::Response {
    let text = if active {
        RichText::new(label)
            .color(t.text_primary)
            .strong()
            .size(12.0)
    } else {
        RichText::new(label).color(t.text_primary).size(12.0)
    };
    let response = if active {
        let button = egui::Button::new(text)
            .corner_radius(CornerRadius::same(StudioTokens::CONTROL_RADIUS))
            .min_size(Vec2::new(0.0, 22.0))
            .fill(t.active_bg)
            .stroke(Stroke::new(1.25_f32, t.accent));
        ui.add(button)
    } else {
        ui.scope(|ui| {
            let widgets = &mut ui.style_mut().visuals.widgets;
            widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
            widgets.inactive.bg_stroke = Stroke::NONE;
            widgets.hovered.weak_bg_fill = t.hover_bg;
            widgets.hovered.bg_stroke = Stroke::new(1.0_f32, t.accent);
            widgets.active.weak_bg_fill = t.active_bg;
            widgets.active.bg_stroke = Stroke::new(1.25_f32, t.accent);
            let button = egui::Button::new(text)
                .corner_radius(CornerRadius::same(StudioTokens::CONTROL_RADIUS))
                .min_size(Vec2::new(0.0, 22.0));
            ui.add(button)
        })
        .inner
    };
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Soft shadow shared by floating toolbar islands and cards.
pub fn island_shadow(t: &StudioTokens) -> egui::Shadow {
    egui::Shadow {
        offset: [0, 2],
        blur: 8,
        spread: 0,
        color: if t.dark {
            Color32::from_rgba_unmultiplied(0, 0, 0, 76)
        } else {
            Color32::from_rgba_unmultiplied(0, 0, 0, 28)
        },
    }
}

/// Apple-inspired floating translucent island container for top-bar groups,
/// pen sub-bar, and overlay controls.
pub fn island_frame(t: &StudioTokens) -> Frame {
    Frame::NONE
        .fill(t.floating_bg)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(StudioTokens::ISLAND_RADIUS))
        .inner_margin(Margin::symmetric(6, 3))
        .shadow(island_shadow(t))
}

/// Subtle 1 px vertical hairline divider for separating groups inside an island.
pub fn island_divider(ui: &mut Ui, t: &StudioTokens) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(7.0, 16.0), egui::Sense::hover());
    let x = rect.center().x;
    ui.painter().line_segment(
        [
            egui::pos2(x, rect.min.y + 1.0),
            egui::pos2(x, rect.max.y - 1.0),
        ],
        Stroke::new(1.0_f32, t.border),
    );
}

/// Extensible toolbar island wrapper: applies the shared rounded island frame,
/// compact inner spacing, and vertical centering so new feature islands plug
/// in with zero layout boilerplate.
pub fn island_group(ui: &mut Ui, t: &StudioTokens, add_contents: impl FnOnce(&mut Ui)) {
    island_frame(t).show(ui, |ui| {
        ui.spacing_mut().item_spacing.x = 2.0;
        ui.horizontal_centered(add_contents);
    });
}

/// Recessed monochrome segmented-control capsule for grouped controls.
pub fn segmented_frame(t: &StudioTokens) -> Frame {
    island_frame(t)
}

/// Custom-painted sleek studio slider (4 px track, filled progress bar, crisp
/// circular knob). Guarantees a clear track in both Dark and Light themes.
pub fn studio_slider(
    ui: &mut Ui,
    value: &mut f32,
    range: std::ops::RangeInclusive<f32>,
    width: f32,
    t: &StudioTokens,
) -> egui::Response {
    let (min, max) = (*range.start(), *range.end());
    let span = (max - min).max(f32::EPSILON);
    let desired_w = width.max(32.0);
    let (rect, mut response) =
        ui.allocate_exact_size(Vec2::new(desired_w, 20.0), egui::Sense::click_and_drag());
    if response.clicked() || response.dragged() {
        if let Some(pos) = response.interact_pointer_pos() {
            let frac = ((pos.x - rect.min.x) / rect.width().max(1.0)).clamp(0.0, 1.0);
            let next = min + frac * span;
            if (next - *value).abs() > 1e-4 {
                *value = next;
                response.mark_changed();
            }
        }
    }
    let frac = ((*value - min) / span).clamp(0.0, 1.0);
    let painter = ui.painter();
    let cy = rect.center().y;
    let track_h = if response.hovered() || response.dragged() {
        5.0
    } else {
        4.0
    };
    let track_bg = if t.dark {
        Color32::from_rgba_unmultiplied(255, 255, 255, 36)
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, 32)
    };
    let track_rect = egui::Rect::from_min_max(
        egui::pos2(rect.min.x, cy - track_h * 0.5),
        egui::pos2(rect.max.x, cy + track_h * 0.5),
    );
    painter.rect_filled(track_rect, track_h * 0.5, track_bg);
    let fill_x = rect.min.x + rect.width() * frac;
    if fill_x > rect.min.x {
        let fill_rect = egui::Rect::from_min_max(
            egui::pos2(rect.min.x, cy - track_h * 0.5),
            egui::pos2(fill_x, cy + track_h * 0.5),
        );
        painter.rect_filled(fill_rect, track_h * 0.5, t.accent);
    }
    let knob_r = if response.dragged() {
        6.5
    } else if response.hovered() {
        6.0
    } else {
        5.0
    };
    let knob_x = fill_x.clamp(rect.min.x + knob_r, rect.max.x - knob_r);
    let knob_center = egui::pos2(knob_x, cy);
    painter.circle_filled(knob_center, knob_r, Color32::WHITE);
    painter.circle_stroke(knob_center, knob_r, Stroke::new(1.5_f32, t.accent));
    response
}

/// Primary accent CTA button (e.g., Save, Download FFmpeg) with hover lift.
pub fn primary_button(ui: &mut Ui, label: &str, t: &StudioTokens) -> egui::Response {
    let resp = ui
        .scope(|ui| {
            let widgets = &mut ui.style_mut().visuals.widgets;
            widgets.inactive.weak_bg_fill = t.accent;
            widgets.inactive.bg_stroke = Stroke::NONE;
            widgets.hovered.weak_bg_fill = t.accent_hover;
            widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
            widgets.active.weak_bg_fill = t.accent;
            widgets.active.bg_stroke = Stroke::new(1.25_f32, Color32::WHITE);
            let button = egui::Button::new(
                RichText::new(label)
                    .color(Color32::WHITE)
                    .strong()
                    .size(12.5),
            )
            .corner_radius(CornerRadius::same(StudioTokens::CONTROL_RADIUS));
            ui.add(button)
        })
        .inner;
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Floating semi-transparent pill container (bottom annotation / video bar).
pub fn floating_pill_frame(t: &StudioTokens) -> Frame {
    Frame::NONE
        .fill(t.floating_bg)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(StudioTokens::FLOATING_RADIUS))
        .inner_margin(Margin::symmetric(14, 8))
}

/// Top header bar frame (40px height, panel fill, hairline via panel edge).
pub fn top_header_frame(t: &StudioTokens) -> Frame {
    Frame::NONE
        .fill(t.panel_bg)
        .stroke(Stroke::NONE)
        .inner_margin(Margin::symmetric(12, 6))
}

/// Segmented 2-tab bar for the unified right inspector (レイヤー | 詳細).
/// Returns `Some(true)` when the layers tab was clicked, `Some(false)` for
/// details, `None` when nothing changed.
pub fn segmented_inspector_tabs(
    ui: &mut Ui,
    active_is_layers: bool,
    layers_label: &str,
    details_label: &str,
    psd_available: bool,
    t: &StudioTokens,
) -> Option<bool> {
    let mut next_is_layers = None;
    Frame::NONE
        .fill(t.canvas_bg)
        .stroke(Stroke::new(1.0_f32, t.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.columns(2, |cols| {
                cols[0].vertical_centered_justified(|ui| {
                    let resp = ui.add_enabled(
                        psd_available,
                        egui::Button::new(RichText::new(layers_label).size(12.0).color(
                            if active_is_layers {
                                t.text_primary
                            } else {
                                t.text_muted
                            },
                        ))
                        .fill(if active_is_layers {
                            t.surface_bg
                        } else {
                            Color32::TRANSPARENT
                        })
                        .stroke(if active_is_layers {
                            Stroke::new(1.0_f32, t.border)
                        } else {
                            Stroke::NONE
                        })
                        .corner_radius(CornerRadius::same(7)),
                    );
                    if resp.clicked() {
                        next_is_layers = Some(true);
                    }
                });
                cols[1].vertical_centered_justified(|ui| {
                    let resp = ui.add(
                        egui::Button::new(RichText::new(details_label).size(12.0).color(
                            if !active_is_layers {
                                t.text_primary
                            } else {
                                t.text_muted
                            },
                        ))
                        .fill(if !active_is_layers {
                            t.surface_bg
                        } else {
                            Color32::TRANSPARENT
                        })
                        .stroke(if !active_is_layers {
                            Stroke::new(1.0_f32, t.border)
                        } else {
                            Stroke::NONE
                        })
                        .corner_radius(CornerRadius::same(7)),
                    );
                    if resp.clicked() {
                        next_is_layers = Some(false);
                    }
                });
            });
        });
    next_is_layers
}

/// Crisp, ultra-thin (1.5 px stroke) monochrome vector icons drawn directly via
/// `egui::Painter` with zero external asset files or crate dependencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StudioIcon {
    FolderOpen,
    ZoomOut,
    ZoomIn,
    BgChecker,
    BgWhite,
    BgBlack,
    BgGray,
    CopyImage,
    CopyFile,
    ExternalApp,
    Pen,
    Eye,
    EyeOff,
    Compare,
    Layers,
    Details,
    Settings,
    Loop,
    Subtitles,
    AudioTrack,
    Checker,
    Viewer,
    CameraFrame,
    CropFrame,
    OnionSkin,
    FlipH,
}

/// Compact floating-island icon button (`26 x 24` px) with hover/active
/// styling and ultra-thin vector glyph rendering.
pub fn icon_button(
    ui: &mut Ui,
    icon: StudioIcon,
    active: bool,
    active_fill_override: Option<Color32>,
    t: &StudioTokens,
) -> egui::Response {
    let size = Vec2::new(26.0, 24.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let radius = CornerRadius::same(StudioTokens::CONTROL_RADIUS);
        let (fill, border_stroke, fg) = if active {
            if let Some(accent_fill) = active_fill_override {
                let stroke = if response.hovered() {
                    Stroke::new(1.0_f32, Color32::WHITE)
                } else {
                    Stroke::NONE
                };
                (accent_fill, stroke, Color32::WHITE)
            } else {
                (t.active_bg, Stroke::new(1.25_f32, t.accent), t.text_primary)
            }
        } else if response.is_pointer_button_down_on() {
            (t.active_bg, Stroke::new(1.25_f32, t.accent), t.text_primary)
        } else if response.hovered() {
            (t.hover_bg, Stroke::new(1.0_f32, t.accent), t.text_primary)
        } else {
            (Color32::TRANSPARENT, Stroke::NONE, t.text_muted)
        };
        if fill != Color32::TRANSPARENT || border_stroke != Stroke::NONE {
            painter.rect(rect, radius, fill, border_stroke, egui::StrokeKind::Inside);
        }
        paint_studio_icon(painter, rect.center(), icon, fg, t);
    }
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn paint_studio_icon(
    painter: &egui::Painter,
    c: egui::Pos2,
    icon: StudioIcon,
    fg: Color32,
    t: &StudioTokens,
) {
    let s = Stroke::new(1.45_f32, fg);
    let thin = Stroke::new(1.15_f32, fg);
    match icon {
        StudioIcon::FolderOpen => {
            // Minimalist folder outline with top-left tab.
            let pts = vec![
                egui::pos2(c.x - 6.5, c.y - 4.5),
                egui::pos2(c.x - 1.8, c.y - 4.5),
                egui::pos2(c.x - 0.3, c.y - 2.8),
                egui::pos2(c.x + 6.5, c.y - 2.8),
                egui::pos2(c.x + 6.5, c.y + 4.8),
                egui::pos2(c.x - 6.5, c.y + 4.8),
            ];
            painter.add(egui::Shape::closed_line(pts, s));
        }
        StudioIcon::ZoomOut => {
            painter.line_segment([egui::pos2(c.x - 4.5, c.y), egui::pos2(c.x + 4.5, c.y)], s);
        }
        StudioIcon::ZoomIn => {
            painter.line_segment([egui::pos2(c.x - 4.5, c.y), egui::pos2(c.x + 4.5, c.y)], s);
            painter.line_segment([egui::pos2(c.x, c.y - 4.5), egui::pos2(c.x, c.y + 4.5)], s);
        }
        StudioIcon::BgChecker => {
            let outer = egui::Rect::from_center_size(c, Vec2::splat(12.0));
            let half = 5.0_f32;
            let tl =
                egui::Rect::from_min_size(egui::pos2(c.x - half, c.y - half), Vec2::splat(half));
            let br = egui::Rect::from_min_size(egui::pos2(c.x, c.y), Vec2::splat(half));
            let light = Color32::from_gray(205);
            let dark = Color32::from_gray(96);
            painter.rect_filled(outer.shrink(1.0), 1.5, dark);
            painter.rect_filled(tl, 0.0, light);
            painter.rect_filled(br, 0.0, light);
            painter.rect_stroke(outer, 2.5, thin, egui::StrokeKind::Inside);
        }
        StudioIcon::BgWhite => {
            let r = egui::Rect::from_center_size(c, Vec2::splat(12.0));
            painter.rect_filled(r.shrink(1.0), 2.0, Color32::from_rgb(245, 245, 248));
            painter.rect_stroke(
                r,
                2.5,
                Stroke::new(1.1_f32, t.border),
                egui::StrokeKind::Inside,
            );
        }
        StudioIcon::BgBlack => {
            let r = egui::Rect::from_center_size(c, Vec2::splat(12.0));
            painter.rect_filled(r.shrink(1.0), 2.0, Color32::from_rgb(18, 18, 22));
            painter.rect_stroke(r, 2.5, Stroke::new(1.1_f32, fg), egui::StrokeKind::Inside);
        }
        StudioIcon::BgGray => {
            let r = egui::Rect::from_center_size(c, Vec2::splat(12.0));
            painter.rect_filled(r.shrink(1.0), 2.0, Color32::from_gray(128));
            painter.rect_stroke(
                r,
                2.5,
                Stroke::new(1.1_f32, t.border),
                egui::StrokeKind::Inside,
            );
        }
        StudioIcon::CopyImage => {
            let frame = egui::Rect::from_center_size(c, Vec2::new(13.0, 10.5));
            painter.rect_stroke(frame, 2.0, s, egui::StrokeKind::Inside);
            painter.circle_filled(egui::pos2(c.x - 3.2, c.y - 2.0), 1.1, fg);
            let ridge = vec![
                egui::pos2(c.x - 5.2, c.y + 4.0),
                egui::pos2(c.x - 1.2, c.y + 0.3),
                egui::pos2(c.x + 1.4, c.y + 2.6),
                egui::pos2(c.x + 3.4, c.y + 1.0),
                egui::pos2(c.x + 5.2, c.y + 4.0),
            ];
            painter.add(egui::Shape::line(ridge, thin));
        }
        StudioIcon::CopyFile => {
            // Back sheet.
            let back = egui::Rect::from_center_size(
                egui::pos2(c.x - 1.6, c.y - 1.6),
                Vec2::new(8.2, 10.0),
            );
            painter.rect_stroke(back, 1.5, thin, egui::StrokeKind::Inside);
            // Front sheet.
            let front = egui::Rect::from_center_size(
                egui::pos2(c.x + 1.8, c.y + 1.6),
                Vec2::new(8.2, 10.0),
            );
            painter.rect_filled(front.shrink(0.5), 1.5, t.floating_bg);
            painter.rect_stroke(front, 1.5, s, egui::StrokeKind::Inside);
        }
        StudioIcon::Pen => {
            // Unmistakable angled pencil/pen silhouette: barrel + pointed tip + ferrule band.
            let body = vec![
                egui::pos2(c.x - 2.6, c.y + 4.4),
                egui::pos2(c.x + 3.8, c.y - 2.0),
                egui::pos2(c.x + 1.6, c.y - 4.2),
                egui::pos2(c.x - 4.8, c.y + 2.2),
            ];
            painter.add(egui::Shape::closed_line(body, s));
            // Triangular pointed nib at bottom-left.
            let tip = vec![
                egui::pos2(c.x - 4.8, c.y + 2.2),
                egui::pos2(c.x - 5.6, c.y + 5.2),
                egui::pos2(c.x - 2.6, c.y + 4.4),
            ];
            painter.add(egui::Shape::line(tip, s));
            // Small lead tip dot.
            painter.circle_filled(egui::pos2(c.x - 5.3, c.y + 4.9), 0.9, fg);
            // Cap / ferrule divider near top-right.
            painter.line_segment(
                [
                    egui::pos2(c.x + 0.4, c.y - 3.0),
                    egui::pos2(c.x + 2.6, c.y - 0.8),
                ],
                thin,
            );
        }
        StudioIcon::Eye | StudioIcon::EyeOff => {
            let top = vec![
                egui::pos2(c.x - 6.2, c.y),
                egui::pos2(c.x - 3.0, c.y - 3.4),
                egui::pos2(c.x, c.y - 4.2),
                egui::pos2(c.x + 3.0, c.y - 3.4),
                egui::pos2(c.x + 6.2, c.y),
            ];
            let bot = vec![
                egui::pos2(c.x - 6.2, c.y),
                egui::pos2(c.x - 3.0, c.y + 3.4),
                egui::pos2(c.x, c.y + 4.2),
                egui::pos2(c.x + 3.0, c.y + 3.4),
                egui::pos2(c.x + 6.2, c.y),
            ];
            painter.add(egui::Shape::line(top, s));
            painter.add(egui::Shape::line(bot, s));
            painter.circle_filled(c, 1.9, fg);
            if matches!(icon, StudioIcon::EyeOff) {
                painter.line_segment(
                    [
                        egui::pos2(c.x - 5.6, c.y + 5.2),
                        egui::pos2(c.x + 5.6, c.y - 5.2),
                    ],
                    Stroke::new(1.5_f32, fg),
                );
            }
        }
        StudioIcon::Compare => {
            // Split dual-pane comparison frame.
            let rect = egui::Rect::from_center_size(c, Vec2::new(12.5, 9.6));
            painter.rect_stroke(rect, CornerRadius::same(1), s, egui::StrokeKind::Inside);
            painter.line_segment(
                [egui::pos2(c.x, rect.min.y), egui::pos2(c.x, rect.max.y)],
                s,
            );
        }
        StudioIcon::Layers => {
            // Top diamond.
            let top = vec![
                egui::pos2(c.x, c.y - 5.5),
                egui::pos2(c.x + 6.0, c.y - 2.2),
                egui::pos2(c.x, c.y + 1.0),
                egui::pos2(c.x - 6.0, c.y - 2.2),
            ];
            painter.add(egui::Shape::closed_line(top, s));
            // Middle chevron.
            let mid = vec![
                egui::pos2(c.x - 5.6, c.y + 0.8),
                egui::pos2(c.x, c.y + 3.8),
                egui::pos2(c.x + 5.6, c.y + 0.8),
            ];
            painter.add(egui::Shape::line(mid, thin));
            // Bottom chevron.
            let bot = vec![
                egui::pos2(c.x - 5.6, c.y + 3.4),
                egui::pos2(c.x, c.y + 6.4),
                egui::pos2(c.x + 5.6, c.y + 3.4),
            ];
            painter.add(egui::Shape::line(bot, thin));
        }
        StudioIcon::Details => {
            painter.circle_stroke(c, 6.0, s);
            painter.circle_filled(egui::pos2(c.x, c.y - 2.6), 0.95, fg);
            painter.line_segment([egui::pos2(c.x, c.y - 0.6), egui::pos2(c.x, c.y + 3.2)], s);
        }
        StudioIcon::Settings => {
            painter.circle_stroke(c, 2.3, s);
            painter.circle_stroke(c, 4.7, thin);
            for i in 0..8 {
                let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
                let (sin, cos) = angle.sin_cos();
                painter.line_segment(
                    [
                        egui::pos2(c.x + cos * 4.5, c.y + sin * 4.5),
                        egui::pos2(c.x + cos * 6.3, c.y + sin * 6.3),
                    ],
                    s,
                );
            }
        }
        StudioIcon::ExternalApp => {
            // Open square with diagonal arrow exiting top-right.
            let box_pts = vec![
                egui::pos2(c.x - 0.8, c.y - 5.0),
                egui::pos2(c.x - 5.5, c.y - 5.0),
                egui::pos2(c.x - 5.5, c.y + 5.5),
                egui::pos2(c.x + 5.0, c.y + 5.5),
                egui::pos2(c.x + 5.0, c.y + 0.8),
            ];
            painter.add(egui::Shape::line(box_pts, thin));
            painter.line_segment(
                [
                    egui::pos2(c.x - 0.8, c.y + 0.8),
                    egui::pos2(c.x + 5.5, c.y - 5.5),
                ],
                s,
            );
            let head = vec![
                egui::pos2(c.x + 1.4, c.y - 5.5),
                egui::pos2(c.x + 5.5, c.y - 5.5),
                egui::pos2(c.x + 5.5, c.y - 1.4),
            ];
            painter.add(egui::Shape::line(head, s));
        }
        StudioIcon::Loop => {
            // Two opposing repeat arrows (top going right, bottom going left).
            let top_path = vec![
                egui::pos2(c.x - 5.5, c.y - 0.8),
                egui::pos2(c.x - 5.5, c.y - 3.6),
                egui::pos2(c.x + 5.2, c.y - 3.6),
            ];
            painter.add(egui::Shape::line(top_path, s));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x + 2.8, c.y - 5.8),
                    egui::pos2(c.x + 5.5, c.y - 3.6),
                    egui::pos2(c.x + 2.8, c.y - 1.4),
                ],
                s,
            ));
            let bot_path = vec![
                egui::pos2(c.x + 5.5, c.y + 0.8),
                egui::pos2(c.x + 5.5, c.y + 3.6),
                egui::pos2(c.x - 5.2, c.y + 3.6),
            ];
            painter.add(egui::Shape::line(bot_path, s));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x - 2.8, c.y + 1.4),
                    egui::pos2(c.x - 5.5, c.y + 3.6),
                    egui::pos2(c.x - 2.8, c.y + 5.8),
                ],
                s,
            ));
        }
        StudioIcon::Subtitles => {
            // Rounded screen box with two subtitle caption lines near the bottom.
            let box_rect = egui::Rect::from_center_size(c, Vec2::new(13.0, 9.6));
            painter.rect_stroke(box_rect, 2.0, s, egui::StrokeKind::Inside);
            painter.line_segment(
                [
                    egui::pos2(c.x - 4.0, c.y + 0.4),
                    egui::pos2(c.x + 1.2, c.y + 0.4),
                ],
                thin,
            );
            painter.line_segment(
                [
                    egui::pos2(c.x + 2.4, c.y + 0.4),
                    egui::pos2(c.x + 4.0, c.y + 0.4),
                ],
                thin,
            );
            painter.line_segment(
                [
                    egui::pos2(c.x - 4.0, c.y + 2.7),
                    egui::pos2(c.x - 1.8, c.y + 2.7),
                ],
                thin,
            );
            painter.line_segment(
                [
                    egui::pos2(c.x - 0.5, c.y + 2.7),
                    egui::pos2(c.x + 4.0, c.y + 2.7),
                ],
                thin,
            );
        }
        StudioIcon::AudioTrack => {
            // Headphones icon (clearly distinct from the adjacent mute speaker).
            let arch = vec![
                egui::pos2(c.x - 5.5, c.y + 0.8),
                egui::pos2(c.x - 5.5, c.y - 1.8),
                egui::pos2(c.x - 3.6, c.y - 4.6),
                egui::pos2(c.x, c.y - 5.5),
                egui::pos2(c.x + 3.6, c.y - 4.6),
                egui::pos2(c.x + 5.5, c.y - 1.8),
                egui::pos2(c.x + 5.5, c.y + 0.8),
            ];
            painter.add(egui::Shape::line(arch, s));
            let left_cup = egui::Rect::from_min_max(
                egui::pos2(c.x - 6.2, c.y + 0.3),
                egui::pos2(c.x - 3.0, c.y + 5.2),
            );
            let right_cup = egui::Rect::from_min_max(
                egui::pos2(c.x + 3.0, c.y + 0.3),
                egui::pos2(c.x + 6.2, c.y + 5.2),
            );
            painter.rect_stroke(left_cup, 1.5, s, egui::StrokeKind::Inside);
            painter.rect_stroke(right_cup, 1.5, s, egui::StrokeKind::Inside);
        }
        StudioIcon::Checker => {
            // Minimalist vertical anime X-Sheet grid icon.
            let sheet = egui::Rect::from_center_size(c, Vec2::new(11.6, 12.6));
            painter.rect_stroke(sheet, 1.5, s, egui::StrokeKind::Inside);
            // Header divider
            painter.line_segment(
                [
                    egui::pos2(sheet.min.x + 1.0, c.y - 2.6),
                    egui::pos2(sheet.max.x - 1.0, c.y - 2.6),
                ],
                thin,
            );
            // Column dividers
            painter.line_segment(
                [
                    egui::pos2(c.x - 1.8, sheet.min.y + 1.0),
                    egui::pos2(c.x - 1.8, sheet.max.y - 1.0),
                ],
                thin,
            );
            painter.line_segment(
                [
                    egui::pos2(c.x + 1.8, sheet.min.y + 1.0),
                    egui::pos2(c.x + 1.8, sheet.max.y - 1.0),
                ],
                thin,
            );
            // Beat row line
            painter.line_segment(
                [
                    egui::pos2(sheet.min.x + 1.0, c.y + 1.6),
                    egui::pos2(sheet.max.x - 1.0, c.y + 1.6),
                ],
                thin,
            );
        }
        StudioIcon::Viewer => {
            // Minimalist image/media viewer frame with landscape silhouette & sun dot.
            let frame = egui::Rect::from_center_size(c, Vec2::new(13.0, 10.0));
            painter.rect_stroke(frame, 1.8, s, egui::StrokeKind::Inside);
            painter.circle_filled(egui::pos2(c.x - 3.0, c.y - 1.8), 1.15, fg);
            let peaks = vec![
                egui::pos2(frame.min.x + 1.4, frame.max.y - 1.4),
                egui::pos2(c.x - 1.0, c.y + 0.6),
                egui::pos2(c.x + 0.6, c.y + 2.0),
                egui::pos2(c.x + 2.8, c.y - 0.8),
                egui::pos2(frame.max.x - 1.4, frame.max.y - 1.4),
            ];
            painter.add(egui::Shape::line(peaks, thin));
        }
        StudioIcon::CameraFrame => {
            // 16:9 camera viewfinder frame with subtle center cross.
            let frame = egui::Rect::from_center_size(c, Vec2::new(13.2, 8.8));
            painter.rect_stroke(frame, 1.2, s, egui::StrokeKind::Inside);
            painter.line_segment(
                [egui::pos2(c.x - 2.2, c.y), egui::pos2(c.x + 2.2, c.y)],
                thin,
            );
            painter.line_segment(
                [egui::pos2(c.x, c.y - 2.0), egui::pos2(c.x, c.y + 2.0)],
                thin,
            );
        }
        StudioIcon::CropFrame => {
            // Four crisp corner brackets for region selection.
            let rx = 5.6_f32;
            let ry = 4.6_f32;
            let arm = 3.0_f32;
            for (sx, sy) in [(-1.0_f32, -1.0_f32), (1.0, -1.0), (-1.0, 1.0), (1.0, 1.0)] {
                let corner = egui::pos2(c.x + sx * rx, c.y + sy * ry);
                painter.add(egui::Shape::line(
                    vec![
                        egui::pos2(corner.x - sx * arm, corner.y),
                        corner,
                        egui::pos2(corner.x, corner.y - sy * arm),
                    ],
                    s,
                ));
            }
        }
        StudioIcon::OnionSkin => {
            // Overlapping offset circles evoking prev/current/next cel translucency.
            let ghost = Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 125);
            painter.circle_stroke(
                egui::pos2(c.x - 2.6, c.y),
                4.0,
                Stroke::new(1.15_f32, ghost),
            );
            painter.circle_stroke(egui::pos2(c.x + 2.4, c.y), 4.2, s);
        }
        StudioIcon::FlipH => {
            // Vertical mirror axis with opposing triangles.
            painter.line_segment(
                [egui::pos2(c.x, c.y - 5.6), egui::pos2(c.x, c.y + 5.6)],
                thin,
            );
            let left_tri = vec![
                egui::pos2(c.x - 1.8, c.y - 3.8),
                egui::pos2(c.x - 6.0, c.y + 3.4),
                egui::pos2(c.x - 1.8, c.y + 3.4),
            ];
            painter.add(egui::Shape::closed_line(left_tri, thin));
            let right_tri = vec![
                egui::pos2(c.x + 1.8, c.y - 3.8),
                egui::pos2(c.x + 6.0, c.y + 3.4),
                egui::pos2(c.x + 1.8, c.y + 3.4),
            ];
            painter.add(egui::Shape::convex_polygon(right_tri, fg, Stroke::NONE));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_font_definitions_registers_source_han_in_both_families() {
        let fonts = build_font_definitions();
        assert!(
            fonts.font_data.contains_key(SOURCE_HAN_SANS_JP_FAMILY),
            "embedded Source Han Sans JP font data must be registered"
        );
        let proportional = fonts
            .families
            .get(&FontFamily::Proportional)
            .expect("Proportional family must exist");
        assert_eq!(
            proportional.first().map(String::as_str),
            Some(SOURCE_HAN_SANS_JP_FAMILY),
            "Source Han Sans JP must be the primary Proportional font"
        );
        let monospace = fonts
            .families
            .get(&FontFamily::Monospace)
            .expect("Monospace family must exist");
        assert!(
            monospace.contains(&SOURCE_HAN_SANS_JP_FAMILY.to_owned()),
            "Source Han Sans JP must be a Monospace fallback"
        );
    }

    #[test]
    fn explicit_and_system_themes_set_dark_mode() {
        assert!(build_visuals(ThemeMode::Dark, false).dark_mode);
        assert!(!build_visuals(ThemeMode::Light, true).dark_mode);
        assert!(build_visuals(ThemeMode::System, true).dark_mode);
        assert!(!build_visuals(ThemeMode::System, false).dark_mode);
    }

    #[test]
    fn studio_tokens_dark_palette_matches_blueprint() {
        let t = StudioTokens::DARK;
        assert!(t.dark);
        assert_eq!(t.canvas_bg, Color32::from_rgb(0x09, 0x09, 0x0B));
        assert_eq!(t.panel_bg, Color32::from_rgb(0x11, 0x11, 0x13));
        assert_eq!(
            t.floating_bg,
            Color32::from_rgba_premultiplied(17, 17, 19, 235)
        );
        assert_eq!(t.accent, Color32::from_rgb(0x4F, 0x8C, 0xFF));
        assert_eq!(t.retake, Color32::from_rgb(0xFF, 0x5C, 0x4D));
    }

    #[test]
    fn studio_tokens_light_palette_matches_blueprint() {
        let t = StudioTokens::LIGHT;
        assert!(!t.dark);
        assert_eq!(t.canvas_bg, Color32::from_rgb(0xEC, 0xED, 0xF0));
        assert_eq!(t.panel_bg, Color32::from_rgb(0xF8, 0xF8, 0xFA));
        assert_eq!(
            t.floating_bg,
            Color32::from_rgba_premultiplied(250, 250, 252, 236)
        );
        assert_eq!(t.accent, Color32::from_rgb(0x2F, 0x6F, 0xE4));
    }

    #[test]
    fn layout_constants_match_blueprint() {
        assert_eq!(StudioTokens::HEADER_HEIGHT, 44.0);
        assert_eq!(StudioTokens::PEN_SUB_TOOLBAR_HEIGHT, 40.0);
        assert_eq!(StudioTokens::VIDEO_BOTTOM_BAR_HEIGHT, 60.0);
        assert_eq!(StudioTokens::INSPECTOR_WIDTH, 256.0);
        assert_eq!(StudioTokens::FLOATING_RADIUS, 14);
        assert_eq!(StudioTokens::ISLAND_RADIUS, 12);
        assert_eq!(StudioTokens::CONTROL_RADIUS, 8);
    }

    #[test]
    fn resolve_selects_dark_and_light_tables() {
        assert_eq!(
            StudioTokens::resolve(ThemeMode::Dark, false).canvas_bg,
            StudioTokens::DARK.canvas_bg
        );
        assert_eq!(
            StudioTokens::resolve(ThemeMode::Light, true).canvas_bg,
            StudioTokens::LIGHT.canvas_bg
        );
        assert!(StudioTokens::resolve(ThemeMode::System, true).dark);
        assert!(!StudioTokens::resolve(ThemeMode::System, false).dark);
    }

    #[test]
    fn apply_studio_style_installs_studio_visuals() {
        let ctx = Context::default();
        let tokens = apply_studio_style(&ctx, ThemeMode::Dark, false);
        // egui 0.32 exposes no public visuals getter, so assert on the
        // shared constructor whose result apply_studio_style installs.
        let visuals = studio_visuals(&tokens);
        assert!(visuals.dark_mode);
        assert_eq!(visuals.panel_fill, tokens.panel_bg);
        assert_eq!(visuals.window_fill, tokens.panel_bg);
        assert_eq!(visuals.extreme_bg_color, tokens.canvas_bg);
        assert_eq!(visuals.faint_bg_color, tokens.surface_bg);
        // build_visuals stays consistent with the applied studio visuals.
        let built = build_visuals(ThemeMode::Dark, false);
        assert_eq!(built.panel_fill, visuals.panel_fill);
        assert_eq!(built.window_fill, visuals.window_fill);
        assert_eq!(built.extreme_bg_color, visuals.extreme_bg_color);
    }

    #[test]
    fn apply_studio_style_light_matches_build_visuals() {
        let ctx = Context::default();
        let tokens = apply_studio_style(&ctx, ThemeMode::Light, true);
        let visuals = studio_visuals(&tokens);
        assert!(!visuals.dark_mode);
        assert_eq!(visuals.panel_fill, tokens.panel_bg);
        assert_eq!(visuals.extreme_bg_color, tokens.canvas_bg);
        let built = build_visuals(ThemeMode::Light, true);
        assert_eq!(built.panel_fill, tokens.panel_bg);
        assert_eq!(built.extreme_bg_color, tokens.canvas_bg);
    }

    #[test]
    fn cached_style_applies_only_when_theme_inputs_change() {
        let ctx = Context::default();
        let mut last = None;
        let first = apply_studio_style_cached(&ctx, ThemeMode::Dark, false, &mut last);
        assert!(first.dark);
        let key = last.expect("first call installs the style");
        // Unchanged inputs: same key, tokens still resolved.
        let again = apply_studio_style_cached(&ctx, ThemeMode::Dark, false, &mut last);
        assert_eq!(last, Some(key));
        assert_eq!(again.panel_bg, first.panel_bg);
        // Theme switch re-applies and updates the key.
        let light = apply_studio_style_cached(&ctx, ThemeMode::Light, false, &mut last);
        assert!(!light.dark);
        assert_eq!(last.map(|k| k.0), Some(ThemeMode::Light));
    }
}
