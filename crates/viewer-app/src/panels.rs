//! egui panels and canvas overlay for annotations and PSD layers
//! (Batch 5 Phase B, restyled for Batch C Studio design).
//!
//! Panels are pure UI projections: they read/mutate only the headless
//! session state handed to them and return action enums describing what
//! the user did. `app.rs` executes those actions (background saves,
//! exports, recomposites), so no I/O ever happens here and the UI
//! thread never blocks.
//!
//! Batch E layout: in windowed mode the video bottom bar is a docked
//! `TopBottomPanel::bottom` (48 px) and the annotation sub-toolbar a
//! docked `TopBottomPanel::top` (32 px) below the main top bar; in
//! fullscreen both float as foreground `Area` overlays. The layer and
//! details views live in one 288 px unified right inspector with
//! segmented tabs.

use eframe::egui::{self, Align2, Color32, FontId, Painter, Pos2, Rect, RichText, Stroke, Ui};
use media_annotate::AnnotationStyle;
use media_psd::PsdBlendMode;
use viewer_core::annotation::AnnotationKind;
use viewer_core::config::ScaleFilterMode;

use crate::annotate_session::{
    ActiveAnnotationTool, AnnotationSessionState, TEXT_SIZE_DEFAULT, TEXT_SIZE_MAX, TEXT_SIZE_MIN,
};
use crate::i18n::UiStrings;
use crate::psd_session::{LayerRowInfo, PsdSessionState};
use crate::theme;
use crate::video_session::{VideoSessionState, SPEED_PRESETS};

/// The five preset annotation swatches, in display order (red, blue, green, white, black).
pub const ANNOTATION_COLORS: [[u8; 4]; 5] = [
    [255, 48, 48, 255],
    [56, 152, 255, 255],
    [48, 209, 88, 255],
    [255, 255, 255, 255],
    [24, 24, 24, 255],
];

/// Line-width slider bounds (quadratic curve places default 3.0 px at ~1/3).
pub const STROKE_WIDTH_MIN: f32 = 0.4;
pub const STROKE_WIDTH_MAX: f32 = 24.0;

/// Height of one compact layer row in the unified inspector.
pub const LAYER_ROW_HEIGHT: f32 = 28.0;

/// Vertical gap between stacked floating bottom bars (video transport
/// and annotation bar).
pub const FLOATING_BAR_GAP: f32 = 8.0;

/// Base bottom offset of every floating bar, per the blueprint.
pub const FLOATING_BAR_OFFSET: f32 = -14.0;

/// UI events produced by the annotation bar. `app.rs` executes them.
#[derive(Debug, Clone, PartialEq)]
pub enum AnnotationPanelAction {
    SelectTool(ActiveAnnotationTool),
    SetColor([u8; 4]),
    SetOutline(bool, media_annotate::OutlineColor),
    SetStrokeWidth(f32),
    SetTextSize(f32),
    SetTextDraft(String),
    Undo,
    Redo,
    Save,
    Clear,
    ExportPng,
    ExportPsd,
    ExportAnnotatedFrames,
    OpenSequenceExport,
    /// 完了: close the sub-toolbar and drop back to the None tool.
    Finish,
}

/// UI events produced by the layer panel. `app.rs` executes them.
#[derive(Debug, Clone, PartialEq)]
pub enum LayerPanelAction {
    ToggleCollapse(usize),
    ToggleVisibility(usize),
    SetOpacity { layer_index: usize, opacity: u8 },
    SelectLayer(usize),
    ResetToOriginal,
}

/// UI events produced by the unified bottom bar. `app.rs` executes them
/// by talking to the video worker / viewer state; this panel itself does
/// no I/O.
#[derive(Debug, Clone, PartialEq)]
pub enum VideoPanelAction {
    TogglePlayPause,
    StepBack,
    StepForward,
    SeekFrame(u64),
    ScrubStarted,
    ScrubEnded(u64),
    SetSpeed(f64),
    CycleTimecodeMode,
    ToggleLoop,
    ToggleMute,
    SetVolume(f32),
    SetScaleFilter(ScaleFilterMode),
    ZoomOut,
    ZoomIn,
    /// Middle zoom control: fit-to-window <-> actual size (100 %).
    ZoomFitOrActual,
    ToggleAnnotationBar,
    /// 完了 button on the annotation capsule.
    FinishAnnotation,
    /// Opt-in advanced player: select subtitle track (`None` = off).
    SelectSubtitleTrack(Option<usize>),
    /// Opt-in advanced player: select audio track (`None` = off).
    SelectAudioTrack(Option<usize>),
    /// Opt-in advanced player: toggle 2.0ch stereo downmix vs device-native surround.
    SetAudioStereoDownmix(bool),
    /// Opt-in advanced player: toggle Windows WASAPI Exclusive IEC 61937 bitstream passthrough.
    SetAudioBitstreamPassthrough(bool),
    /// Opt-in advanced player: quick-toggle native HDR10 output vs SDR tone-mapped fallback.
    ToggleVideoHdrOutput,
    /// Opt-in advanced player: open/close the HDR10 Dynamic Tone Mapping panel.
    ToggleHdrDtmPanel,
    /// Opt-in advanced player: quick-toggle surround/bitstream output vs 2.0ch stereo fallback.
    ToggleAudioSurround,
    /// Opt-in advanced player: quick-toggle configured GPU upscaler ON vs OFF (bypass).
    ToggleVideoUpscaler,
}

/// Scrubber geometry from the blueprint: 4 px rounded track, 4x10 px
/// annotation ticks, 12 px thumb (same diameter while hovered or dragged).
pub const SCRUBBER_TRACK_HEIGHT: f32 = 4.0;
pub const SCRUBBER_TICK_WIDTH: f32 = 4.0;
pub const SCRUBBER_TICK_HEIGHT: f32 = 10.0;
pub const SCRUBBER_THUMB_RADIUS: f32 = 6.0;
pub const SCRUBBER_THUMB_RADIUS_ACTIVE: f32 = 6.0;
/// Annotation tick colour (red #FF5C4D), independent of the theme.
pub const SCRUBBER_TICK_COLOR: Color32 = Color32::from_rgb(0xFF, 0x5C, 0x4D);

/// One `(label, value)` metadata row of the details tab. Labels are
/// `&'static` UI strings; values are formatted by `app.rs` from session
/// data only (no I/O).
pub struct MetaRow {
    pub label: &'static str,
    pub value: String,
}

/// Everything the details tab renders, prepared by `app.rs` each frame.
/// Empty `video_rows` / `image_rows` make the corresponding section
/// vanish; `no_image_text` is shown when both are empty.
pub struct DetailsData {
    pub video_rows: Vec<MetaRow>,
    pub loading_video: bool,
    pub image_rows: Vec<MetaRow>,
    pub no_image_text: String,
}

/// Label for a playback-speed preset, e.g. `0.25x`, `1.00x`, `2.00x`.
pub fn speed_label(preset: f64) -> String {
    format!("{preset:.2}x")
}

/// Modern capsule status pill displayed on the video bottom bar
/// (e.g. `HDR10+`, `HDR10`, `HDR→SDR`, `SDR`, `ATMOS`, `TrueHD`, `AAC`).
#[derive(Debug, Clone, Copy)]
pub struct StatusBadge<'a> {
    pub label: &'a str,
    pub tooltip: &'a str,
    /// Highlights the pill with the app theme accent and a glowing live dot.
    pub accent: bool,
    /// When `true`, renders as an interactive toggle pill with pointer cursor.
    pub clickable: bool,
}

/// Everything `app.rs` prepares each frame for the unified bottom bar.
/// The bar is a pure projection: it reads these values and returns
/// actions; it never touches session state directly.
pub struct BottomBarData<'a> {
    /// True while a video session is loaded (drives the scrubber row
    /// and the transport controls).
    pub video_active: bool,
    /// True while the video is still probing/opening.
    pub video_loading: bool,
    /// Start frames of committed annotation items (video timeline ticks).
    pub annotation_ticks: &'a [u64],
    /// Opt-in advanced video player toggle (`AppConfig::advanced_video_player`).
    pub advanced_video_player: bool,
    /// Discovered audio tracks for the current video.
    pub audio_tracks: &'a [media_video::AudioTrackInfo],
    /// Currently selected index in `audio_tracks` (`None` = off).
    pub selected_audio_track: Option<usize>,
    /// True when forcing 2.0ch stereo downmix.
    pub audio_stereo_downmix: bool,
    /// True when Windows WASAPI Exclusive IEC 61937 bitstream passthrough is enabled.
    pub audio_bitstream_passthrough: bool,
    /// Active WASAPI Exclusive bitstream format label (e.g. Dolby TrueHD / Atmos), when active.
    pub audio_passthrough_status: Option<&'a str>,
    /// Active audio output device spec (sample rate & channels), when opened.
    pub audio_output_spec: Option<media_video::AudioSpec>,
    /// Discovered subtitle tracks (embedded + external sidecars).
    pub subtitle_tracks: &'a [media_video::SubtitleTrackInfo],
    /// Currently selected index in `subtitle_tracks` (`None` = off).
    pub selected_subtitle_track: Option<usize>,
    /// Compact video output badge (`HDR10+`, `HDR10`, `HLG`, `HDR→SDR`, `SDR`).
    pub video_status_badge: Option<StatusBadge<'a>>,
    /// Compact audio output badge (`ATMOS`, `TrueHD`, `DTS:X`, `AAC`, `2.0ch`, etc.).
    pub audio_status_badge: Option<StatusBadge<'a>>,
    /// Compact upscaler badge (`VSR`, `Anime4K`, `FSR`, `CAS`).
    pub upscaler_status_badge: Option<StatusBadge<'a>>,
    /// True while Windows DirectComposition native HDR10 is actively presenting
    /// so badge hover tooltips route to the top DirectComposition overlay visual.
    pub native_hdr_active: bool,
}

/// Batch I (P1): pointer hover over the scrubber (not while dragging).
/// `anchor_y` is the top edge of the video bar; the thumbnail popup sits
/// above it so the locked bar layout is never covered or resized.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScrubHover {
    pub frame: u64,
    pub pointer_x: f32,
    pub anchor_y: f32,
}

/// Default popup image size before the first thumbnail arrives (16:9).
pub const SCRUB_THUMB_PLACEHOLDER: egui::Vec2 = egui::vec2(192.0, 108.0);

/// Video bottom bar, shown only when `data.video_active`. Windowed:
/// docked `TopBottomPanel::bottom("video_bottom_bar")` at exactly 48 px.
/// Fullscreen: floating foreground `Area` anchored `CENTER_BOTTOM`.
/// Row 1 is the custom-painted 4 px scrubber with 12 px thumb and
/// #FF5C4D annotation markers; row 2 is left transport controls and a
/// dedicated right-aligned mute/volume block. Returns the actions
/// requested this frame and whether the pointer hovers the bar.
/// Hovered bottom-bar status badge tooltip `(text, anchor_x_logical)`.
pub type BadgeHoverTooltip = (String, f32);

/// Return payload from [`show_bottom_bar`].
pub type BottomBarResult = (
    Vec<VideoPanelAction>,
    bool,
    f32,
    Option<ScrubHover>,
    Option<BadgeHoverTooltip>,
);

pub fn show_bottom_bar(
    ctx: &egui::Context,
    video: &VideoSessionState,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
    data: &BottomBarData,
    right_reserve: f32,
) -> BottomBarResult {
    let mut actions = Vec::new();
    let mut scrub_hover: Option<ScrubHover> = None;
    let mut hover_tooltip: Option<(String, f32)> = None;
    let screen = ctx.screen_rect();
    let canvas_width = (screen.width() - right_reserve).max(320.0);
    let bar_width = (canvas_width * 0.90)
        .clamp(320.0, 860.0)
        .min((canvas_width - 24.0).max(280.0));
    let pill_frame = egui::Frame::NONE
        .fill(tokens.floating_bg)
        .stroke(Stroke::new(1.0_f32, tokens.border))
        .corner_radius(egui::CornerRadius::same(
            theme::StudioTokens::FLOATING_RADIUS,
        ))
        .inner_margin(egui::Margin::symmetric(14, 7))
        .shadow(theme::island_shadow(tokens));
    let area_response = egui::Area::new(egui::Id::new("video_bottom_bar"))
        .anchor(
            egui::Align2::CENTER_BOTTOM,
            egui::vec2(-right_reserve * 0.5, FLOATING_BAR_OFFSET),
        )
        .movable(false)
        .interactable(true)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            pill_frame.show(ui, |ui| {
                ui.set_width(bar_width);
                render_video_bottom_bar_inner(
                    ui,
                    video,
                    strings,
                    tokens,
                    data,
                    &mut actions,
                    &mut scrub_hover,
                    &mut hover_tooltip,
                );
            });
        });
    let bar_rect = area_response.response.rect;
    let overlay_bottom_reserve = (screen.max.y - bar_rect.min.y).max(0.0);
    let hovered = ctx
        .pointer_hover_pos()
        .is_some_and(|pos| bar_rect.contains(pos));
    if let Some(hover) = scrub_hover.as_mut() {
        hover.anchor_y = bar_rect.min.y;
    }
    (
        actions,
        hovered,
        overlay_bottom_reserve,
        scrub_hover,
        hover_tooltip,
    )
}

/// Batch I (P1): independent floating thumbnail card above the scrubber
/// (`theme::island_frame`, tooltip order, non-interactive). The X position
/// is clamped to the window; the bar itself is untouched (AGENTS.md #9).
pub fn show_scrub_thumbnail(
    ctx: &egui::Context,
    tokens: &theme::StudioTokens,
    hover: &ScrubHover,
    texture: Option<&egui::TextureHandle>,
    timecode: &str,
    right_reserve: f32,
) {
    let image_size = texture.map_or(SCRUB_THUMB_PLACEHOLDER, |tex| tex.size_vec2());
    let screen = ctx.screen_rect();
    let max_x = (screen.max.x - right_reserve.max(0.0)).max(screen.min.x);
    let canvas_w = (max_x - screen.min.x).max(0.0);
    // island_frame: 6 px horizontal margin + 1 px stroke on each side.
    let half_w = image_size.x * 0.5 + 7.0;
    let center_x = if canvas_w > half_w * 2.0 + 16.0 {
        hover
            .pointer_x
            .clamp(screen.min.x + half_w + 8.0, max_x - half_w - 8.0)
    } else {
        (screen.min.x + max_x) * 0.5
    };
    egui::Area::new(egui::Id::new("scrub_thumbnail_popup"))
        .order(egui::Order::Tooltip)
        .interactable(false)
        .movable(false)
        .pivot(Align2::CENTER_BOTTOM)
        .fixed_pos(egui::pos2(center_x, hover.anchor_y - FLOATING_BAR_GAP))
        .show(ctx, |ui| {
            theme::island_frame(tokens).show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(0.0, 3.0);
                ui.vertical_centered(|ui| {
                    let corner = egui::CornerRadius::same(4);
                    match texture {
                        Some(tex) => {
                            ui.add(
                                egui::Image::new(egui::load::SizedTexture::new(
                                    tex.id(),
                                    image_size,
                                ))
                                .corner_radius(corner),
                            );
                        }
                        None => {
                            let (rect, _) =
                                ui.allocate_exact_size(image_size, egui::Sense::hover());
                            ui.painter().rect_filled(rect, corner, tokens.active_bg);
                        }
                    }
                    ui.label(
                        RichText::new(timecode)
                            .monospace()
                            .size(11.0)
                            .color(tokens.text_primary),
                    );
                });
            });
        });
}

#[allow(clippy::too_many_arguments)]
fn render_video_bottom_bar_inner(
    ui: &mut Ui,
    video: &VideoSessionState,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
    data: &BottomBarData,
    actions: &mut Vec<VideoPanelAction>,
    scrub_hover: &mut Option<ScrubHover>,
    hover_tooltip: &mut Option<(String, f32)>,
) {
    if data.video_active && data.video_loading {
        ui.label(strings.loading_video);
        return;
    }
    // A 12 px scrubber row plus a 28 px transport row fits the docked
    // 48 px bar with 4 px vertical margins and no accidental overlap.
    ui.spacing_mut().item_spacing = egui::vec2(6.0, 0.0);
    ui.spacing_mut().interact_size.y = 28.0;
    if data.video_active {
        *scrub_hover = render_scrubber(ui, video, tokens, data.annotation_ticks, actions);
    }
    ui.horizontal(|ui| {
        render_video_controls_left(ui, video, strings, tokens, actions);
        // Right-aligned volume group: in right_to_left layout, add slider first
        // then speaker icon so visually `[speaker] [slider]` sits cleanly on the right.
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let mut volume_percent = (video.volume * 100.0).round();
            let slider_resp =
                theme::studio_slider(ui, &mut volume_percent, 0.0..=100.0, 84.0, tokens);
            if slider_resp.changed() {
                actions.push(VideoPanelAction::SetVolume(
                    (volume_percent / 100.0).clamp(0.0, 1.0),
                ));
            }
            if paint_mute_button(
                ui,
                video.muted || video.volume <= 0.001,
                strings.mute,
                tokens,
            ) {
                actions.push(VideoPanelAction::ToggleMute);
            }
            if data.advanced_video_player {
                render_advanced_track_menus(ui, strings, tokens, data, actions);
                if let Some(badge) = data.upscaler_status_badge {
                    if paint_status_badge(ui, badge, tokens, data.native_hdr_active, hover_tooltip)
                    {
                        actions.push(VideoPanelAction::ToggleVideoUpscaler);
                    }
                }
                if let Some(badge) = data.audio_status_badge {
                    if paint_status_badge(ui, badge, tokens, data.native_hdr_active, hover_tooltip)
                    {
                        actions.push(VideoPanelAction::ToggleAudioSurround);
                    }
                }
                if let Some(badge) = data.video_status_badge {
                    let (clicked, secondary_clicked) = paint_status_badge_with_secondary(
                        ui,
                        badge,
                        tokens,
                        data.native_hdr_active,
                        hover_tooltip,
                    );
                    if clicked {
                        actions.push(VideoPanelAction::ToggleVideoHdrOutput);
                    } else if secondary_clicked {
                        actions.push(VideoPanelAction::ToggleHdrDtmPanel);
                    }
                }
            }
        });
    });
}

/// Theme-aligned interactive capsule status pill (`HDR10+`, `HDR→SDR`, `ATMOS`, `VSR`, etc.).
/// Returns `true` when clicked (only possible if `badge.clickable` is `true`).
fn paint_status_badge(
    ui: &mut Ui,
    badge: StatusBadge<'_>,
    tokens: &theme::StudioTokens,
    native_hdr_active: bool,
    hover_tooltip: &mut Option<(String, f32)>,
) -> bool {
    paint_status_badge_with_secondary(ui, badge, tokens, native_hdr_active, hover_tooltip).0
}

fn paint_status_badge_with_secondary(
    ui: &mut Ui,
    badge: StatusBadge<'_>,
    tokens: &theme::StudioTokens,
    native_hdr_active: bool,
    hover_tooltip: &mut Option<(String, f32)>,
) -> (bool, bool) {
    let (base_fill, border_color, text_color, dot_color) = if badge.accent {
        (
            tokens.accent.gamma_multiply(0.16),
            tokens.accent.gamma_multiply(0.75),
            tokens.accent,
            Some(tokens.accent),
        )
    } else {
        (tokens.surface_bg, tokens.border, tokens.text_muted, None)
    };

    let frame_resp = egui::Frame::NONE
        .fill(base_fill)
        .stroke(Stroke::new(1.0_f32, border_color))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.5;
                if let Some(dot) = dot_color {
                    let (dot_rect, _) =
                        ui.allocate_exact_size(egui::vec2(5.0, 12.0), egui::Sense::hover());
                    ui.painter().circle_filled(dot_rect.center(), 2.3, dot);
                }
                ui.add(
                    egui::Label::new(
                        RichText::new(badge.label)
                            .strong()
                            .size(10.0)
                            .color(text_color),
                    )
                    .selectable(false),
                );
            });
        });
    let resp = ui.interact(
        frame_resp.response.rect,
        ui.make_persistent_id(("status_badge", badge.label)),
        egui::Sense::click(),
    );
    if badge.clickable && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(
            resp.rect,
            egui::CornerRadius::same(10),
            if badge.accent {
                tokens.accent.gamma_multiply(0.12)
            } else {
                tokens.hover_bg.gamma_multiply(0.45)
            },
        );
    }
    if native_hdr_active {
        if resp.hovered() {
            *hover_tooltip = Some((badge.tooltip.to_owned(), resp.rect.center().x));
        }
    } else {
        resp.clone().on_hover_text(badge.tooltip);
    }
    (badge.clickable && resp.clicked(), resp.secondary_clicked())
}

/// Opt-in compact `音声` and `字幕` icon popup menus rendered inside the video
/// bottom bar ONLY when `AppConfig::advanced_video_player` is enabled.
fn render_advanced_track_menus(
    ui: &mut Ui,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
    data: &BottomBarData,
    actions: &mut Vec<VideoPanelAction>,
) {
    // In right-to-left layout, adding Audio first then Subtitles places
    // `[HDR] [AUD] [字幕icon] [音声icon] [mute] [slider]` cleanly from left to right.
    let audio_active = data.selected_audio_track.is_some();
    let audio_btn = theme::icon_button(
        ui,
        theme::StudioIcon::AudioTrack,
        audio_active,
        None,
        tokens,
    )
    .on_hover_text(strings.audio_tracks);
    egui::Popup::menu(&audio_btn).show(|ui| {
        ui.set_min_width(210.0);
        if data.audio_tracks.is_empty() {
            ui.label(
                RichText::new(strings.no_tracks)
                    .size(11.5)
                    .color(tokens.text_muted),
            );
        } else {
            if ui
                .selectable_label(data.selected_audio_track.is_none(), strings.off)
                .clicked()
            {
                actions.push(VideoPanelAction::SelectAudioTrack(None));
                ui.close();
            }
            for (idx, track) in data.audio_tracks.iter().enumerate() {
                let selected = data.selected_audio_track == Some(idx);
                if ui
                    .selectable_label(selected, track.display_label(idx))
                    .clicked()
                {
                    actions.push(VideoPanelAction::SelectAudioTrack(Some(idx)));
                    ui.close();
                }
            }
        }
        ui.separator();
        if ui
            .selectable_label(!data.audio_stereo_downmix, strings.audio_auto_channels)
            .clicked()
        {
            actions.push(VideoPanelAction::SetAudioStereoDownmix(false));
            ui.close();
        }
        if ui
            .selectable_label(data.audio_stereo_downmix, strings.audio_stereo_downmix)
            .clicked()
        {
            actions.push(VideoPanelAction::SetAudioStereoDownmix(true));
            ui.close();
        }
        if cfg!(windows) {
            ui.separator();
            if ui
                .selectable_label(
                    data.audio_bitstream_passthrough,
                    strings.audio_bitstream_passthrough,
                )
                .clicked()
            {
                actions.push(VideoPanelAction::SetAudioBitstreamPassthrough(
                    !data.audio_bitstream_passthrough,
                ));
                ui.close();
            }
        }
        let active_track = data
            .selected_audio_track
            .and_then(|idx| data.audio_tracks.get(idx));
        if let Some(bt_label) = data.audio_passthrough_status {
            ui.separator();
            let status_text = if let Some(track) = active_track {
                let badge = track.format_badge();
                let ch = track.channel_label();
                if bt_label == "DTS" && (badge.starts_with("DTS-HD") || badge == "DTS:X") {
                    format!("WASAPI Exclusive: DTS Core ({ch})")
                } else if !ch.is_empty() {
                    format!("WASAPI Exclusive: {badge} ({ch})")
                } else {
                    format!("WASAPI Exclusive: {badge}")
                }
            } else {
                format!("WASAPI Exclusive: {bt_label}")
            };
            ui.label(RichText::new(status_text).size(10.5).color(tokens.accent));
        } else if let Some(spec) = data.audio_output_spec {
            ui.separator();
            let device_ch_text = match spec.channels {
                6 => "5.1ch".to_owned(),
                7 => "6.1ch".to_owned(),
                8 => "7.1ch".to_owned(),
                2 => "2.0ch".to_owned(),
                n => format!("{n}ch"),
            };
            let src_ch_text = active_track
                .map(media_video::AudioTrackInfo::channel_label)
                .filter(|s| !s.is_empty());
            let ch_text = if data.audio_stereo_downmix && spec.channels > 2 {
                format!("2.0ch → {device_ch_text}")
            } else if let Some(src) = src_ch_text.filter(|s| s != &device_ch_text) {
                format!("{src} → {device_ch_text}")
            } else {
                device_ch_text
            };
            ui.label(
                RichText::new(format!("PCM: {} · {} Hz", ch_text, spec.sample_rate))
                    .size(10.5)
                    .color(tokens.text_muted),
            );
        }
    });

    let sub_active = data.selected_subtitle_track.is_some();
    let sub_btn = theme::icon_button(ui, theme::StudioIcon::Subtitles, sub_active, None, tokens)
        .on_hover_text(strings.subtitles);
    egui::Popup::menu(&sub_btn).show(|ui| {
        ui.set_min_width(210.0);
        if data.subtitle_tracks.is_empty() {
            ui.label(
                RichText::new(strings.no_tracks)
                    .size(11.5)
                    .color(tokens.text_muted),
            );
        } else {
            if ui
                .selectable_label(data.selected_subtitle_track.is_none(), strings.off)
                .clicked()
            {
                actions.push(VideoPanelAction::SelectSubtitleTrack(None));
                ui.close();
            }
            for (idx, track) in data.subtitle_tracks.iter().enumerate() {
                let selected = data.selected_subtitle_track == Some(idx);
                let resp = ui.add_enabled(
                    track.is_supported(),
                    egui::Button::selectable(selected, track.display_label(idx)),
                );
                if resp.clicked() {
                    actions.push(VideoPanelAction::SelectSubtitleTrack(Some(idx)));
                    ui.close();
                }
            }
        }
    });
}

/// Renders active subtitle cues near the bottom-center of `media_rect` with a
/// clean dark translucent backdrop and crisp drop shadow for legibility on any
/// scene brightness.
pub fn paint_subtitle_overlay(painter: &Painter, media_rect: Rect, cues: &[&str]) {
    if cues.is_empty() || media_rect.width() < 80.0 || media_rect.height() < 60.0 {
        return;
    }
    let combined = cues.join("\n");
    let font_size = (media_rect.height() * 0.042).clamp(14.0_f32, 34.0_f32);
    let font_id = FontId::proportional(font_size);
    let max_text_width = (media_rect.width() * 0.86).max(120.0);

    let galley = painter.layout(
        combined.clone(),
        font_id.clone(),
        Color32::WHITE,
        max_text_width,
    );
    let shadow_galley = painter.layout(
        combined,
        font_id,
        Color32::from_rgba_unmultiplied(0, 0, 0, 220),
        max_text_width,
    );

    let text_size = galley.size();
    let pad_x = (font_size * 0.55).clamp(8.0_f32, 18.0_f32);
    let pad_y = (font_size * 0.28).clamp(4.0_f32, 10.0_f32);
    let bottom_margin = (media_rect.height() * 0.065).clamp(14.0_f32, 56.0_f32);

    let box_w = (text_size.x + pad_x * 2.0).min(media_rect.width() - 16.0);
    let box_h = text_size.y + pad_y * 2.0;
    let center_x = media_rect.center().x;
    let box_max_y = media_rect.max.y - bottom_margin;
    let box_rect = Rect::from_min_max(
        Pos2::new(
            center_x - box_w * 0.5,
            (box_max_y - box_h).max(media_rect.min.y + 8.0),
        ),
        Pos2::new(center_x + box_w * 0.5, box_max_y),
    );

    let clip = painter.with_clip_rect(media_rect);
    clip.rect_filled(
        box_rect,
        egui::CornerRadius::same(6),
        Color32::from_rgba_unmultiplied(10, 12, 16, 178),
    );
    let text_pos = Pos2::new(center_x - text_size.x * 0.5, box_rect.min.y + pad_y);
    clip.galley(
        Pos2::new(text_pos.x + 1.25, text_pos.y + 1.25),
        shadow_galley,
        Color32::BLACK,
    );
    clip.galley(text_pos, galley, Color32::WHITE);
}

/// Renders decoded Blu-ray PGS bitmap subtitle textures at their exact scaled
/// coordinates inside `media_rect`.
pub fn paint_bitmap_subtitle_overlay(
    painter: &Painter,
    media_rect: Rect,
    canvas_width: u16,
    canvas_height: u16,
    bitmaps: &[(egui::TextureHandle, u16, u16, u16, u16)],
) {
    if bitmaps.is_empty() || canvas_width == 0 || canvas_height == 0 {
        return;
    }
    let scale_x = media_rect.width() / f32::from(canvas_width);
    let scale_y = media_rect.height() / f32::from(canvas_height);
    let clip = painter.with_clip_rect(media_rect);
    let uv = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0));
    for (tex, x, y, w, h) in bitmaps {
        let dst = Rect::from_min_size(
            Pos2::new(
                media_rect.min.x + f32::from(*x) * scale_x,
                media_rect.min.y + f32::from(*y) * scale_y,
            ),
            egui::vec2(f32::from(*w) * scale_x, f32::from(*h) * scale_y),
        );
        clip.image(tex.id(), dst, uv, Color32::WHITE);
    }
}

/// Row 1 of video mode: the custom-painted full-inner-width timeline
/// scrubber. Click-to-jump and smooth scrubbing report through
/// `ScrubStarted` -> `SeekFrame` -> `ScrubEnded`; there is no numeric
/// text box beside it.
fn render_scrubber(
    ui: &mut Ui,
    video: &VideoSessionState,
    tokens: &theme::StudioTokens,
    ticks: &[u64],
    actions: &mut Vec<VideoPanelAction>,
) -> Option<ScrubHover> {
    let max_frame = video.max_frame_index();
    // Twelve pixels contain the requested 12 px thumb; the track itself
    // remains exactly four pixels high.
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), 12.0),
        egui::Sense::click_and_drag(),
    );
    let clicked = response.clicked();
    if response.drag_started() {
        actions.push(VideoPanelAction::ScrubStarted);
    }
    let pointer_x = response.interact_pointer_pos().map(|pos| pos.x);
    let frame_at = |x: f32| -> u64 {
        if max_frame == 0 || rect.width() <= 0.0 {
            0
        } else {
            let fraction = ((x - rect.min.x) / rect.width()).clamp(0.0, 1.0);
            ((fraction * max_frame as f32).round() as u64).min(max_frame)
        }
    };
    if response.dragged() {
        if let Some(x) = pointer_x {
            let target = frame_at(x);
            if target != video.current_frame {
                actions.push(VideoPanelAction::SeekFrame(target));
            }
        }
    } else if clicked {
        if let Some(x) = pointer_x {
            let target = frame_at(x);
            actions.push(VideoPanelAction::ScrubStarted);
            actions.push(VideoPanelAction::SeekFrame(target));
            actions.push(VideoPanelAction::ScrubEnded(target));
        }
    }
    let drag_lost_focus = video.scrubber_dragging
        && !response.dragged()
        && !clicked
        && !ui.input(|i| i.pointer.primary_down());
    if (response.drag_stopped() && !clicked) || drag_lost_focus {
        let target = pointer_x.map(frame_at).unwrap_or(video.current_frame);
        actions.push(VideoPanelAction::ScrubEnded(target));
    }
    let active_hover = response.hovered() || response.dragged();
    let track_h = if active_hover {
        SCRUBBER_TRACK_HEIGHT + 1.5
    } else {
        SCRUBBER_TRACK_HEIGHT
    };
    let painter = ui.painter();
    let center_y = rect.center().y;
    let track_bg = if tokens.dark {
        Color32::from_rgba_unmultiplied(255, 255, 255, 34)
    } else {
        Color32::from_rgba_unmultiplied(0, 0, 0, 28)
    };
    let track = Rect::from_center_size(rect.center(), egui::vec2(rect.width(), track_h));
    painter.rect_filled(track, track_h * 0.5, track_bg);
    // Subtle ghost hover fill up to pointer position (QuickTime / YouTube feel).
    if let Some(hover_pos) = response.hover_pos() {
        let hover_w = (hover_pos.x - rect.min.x).clamp(0.0, rect.width());
        let hover_fill = if tokens.dark {
            Color32::from_rgba_unmultiplied(255, 255, 255, 42)
        } else {
            Color32::from_rgba_unmultiplied(0, 0, 0, 24)
        };
        let hover_rect = Rect::from_min_size(
            egui::pos2(rect.min.x, center_y - track_h * 0.5),
            egui::vec2(hover_w, track_h),
        );
        painter.rect_filled(hover_rect, track_h * 0.5, hover_fill);
    }
    let progress = if max_frame == 0 {
        0.0
    } else {
        (video.current_frame as f32 / max_frame as f32).clamp(0.0, 1.0)
    };
    let progress_width = rect.width() * progress;
    let progress_rect = Rect::from_min_size(
        egui::pos2(rect.min.x, center_y - track_h * 0.5),
        egui::vec2(progress_width, track_h),
    );
    painter.rect_filled(progress_rect, track_h * 0.5, tokens.accent);
    for tick_frame in ticks {
        if max_frame == 0 {
            break;
        }
        let fraction = (*tick_frame as f32 / max_frame as f32).clamp(0.0, 1.0);
        let center = egui::pos2(rect.min.x + fraction * rect.width(), center_y);
        painter.rect_filled(
            Rect::from_center_size(
                center,
                egui::vec2(SCRUBBER_TICK_WIDTH, SCRUBBER_TICK_HEIGHT),
            ),
            1.0,
            SCRUBBER_TICK_COLOR,
        );
    }
    let thumb_radius = if active_hover {
        SCRUBBER_THUMB_RADIUS_ACTIVE
    } else {
        SCRUBBER_THUMB_RADIUS - 0.5
    };
    let thumb_x = if rect.width() >= thumb_radius * 2.0 {
        (rect.min.x + progress * rect.width())
            .clamp(rect.min.x + thumb_radius, rect.max.x - thumb_radius)
    } else {
        rect.center().x
    };
    let thumb_center = egui::pos2(thumb_x, center_y);
    painter.circle_filled(thumb_center, thumb_radius, Color32::WHITE);
    painter.circle_stroke(
        thumb_center,
        thumb_radius,
        Stroke::new(1.75_f32, tokens.accent),
    );
    // Batch I (P1): hover (not drag) position for the thumbnail popup.
    if response.dragged() || max_frame == 0 {
        return None;
    }
    response.hover_pos().map(|pos| ScrubHover {
        frame: frame_at(pos.x),
        pointer_x: pos.x.clamp(rect.min.x, rect.max.x),
        anchor_y: rect.min.y,
    })
}

/// Crisp vector speaker icon button for video mute toggle.
fn paint_mute_button(
    ui: &mut Ui,
    muted: bool,
    tooltip: &'static str,
    tokens: &theme::StudioTokens,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(26.0, 24.0), egui::Sense::click());
    let painter = ui.painter();
    if response.hovered() {
        painter.rect_filled(
            rect,
            egui::CornerRadius::same(theme::StudioTokens::CONTROL_RADIUS),
            tokens.hover_bg,
        );
    }
    let color = if muted {
        tokens.text_muted
    } else {
        tokens.text_primary
    };
    let c = rect.center();
    // Speaker body + cone
    painter.add(egui::Shape::convex_polygon(
        vec![
            egui::pos2(c.x - 7.0, c.y - 2.5),
            egui::pos2(c.x - 3.5, c.y - 2.5),
            egui::pos2(c.x + 0.5, c.y - 6.0),
            egui::pos2(c.x + 0.5, c.y + 6.0),
            egui::pos2(c.x - 3.5, c.y + 2.5),
            egui::pos2(c.x - 7.0, c.y + 2.5),
        ],
        color,
        Stroke::NONE,
    ));
    if muted {
        painter.line_segment(
            [
                egui::pos2(c.x + 3.0, c.y - 3.5),
                egui::pos2(c.x + 7.5, c.y + 3.5),
            ],
            Stroke::new(1.5_f32, tokens.retake),
        );
        painter.line_segment(
            [
                egui::pos2(c.x + 7.5, c.y - 3.5),
                egui::pos2(c.x + 3.0, c.y + 3.5),
            ],
            Stroke::new(1.5_f32, tokens.retake),
        );
    } else {
        painter.line_segment(
            [
                egui::pos2(c.x + 3.5, c.y - 2.5),
                egui::pos2(c.x + 3.5, c.y + 2.5),
            ],
            Stroke::new(1.4_f32, color),
        );
        painter.line_segment(
            [
                egui::pos2(c.x + 6.5, c.y - 4.5),
                egui::pos2(c.x + 6.5, c.y + 4.5),
            ],
            Stroke::new(1.4_f32, color),
        );
    }
    let clicked = response.clicked();
    response.on_hover_text(tooltip);
    clicked
}

/// Row 2 left group (video mode): play/pause, grouped frame stepping
/// with tooltips, clickable monospace timecode, compact speed pill,
/// and loop. Mute/volume live in the dedicated right block.
fn paint_step_button(
    ui: &mut Ui,
    backwards: bool,
    tooltip: &'static str,
    tokens: &theme::StudioTokens,
) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::click());
    let painter = ui.painter();
    if response.hovered() {
        painter.rect_filled(
            rect,
            egui::CornerRadius::same(theme::StudioTokens::CONTROL_RADIUS),
            tokens.hover_bg,
        );
    }
    let color = if response.hovered() {
        tokens.accent
    } else {
        tokens.text_primary
    };
    let center = rect.center();
    let cx = center.x;
    let cy = center.y;
    if backwards {
        painter.rect_filled(
            Rect::from_min_size(egui::pos2(cx - 10.0, cy - 7.0), egui::vec2(2.0, 14.0)),
            1.0,
            color,
        );
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(cx - 3.0, cy),
                egui::pos2(cx + 7.0, cy - 6.0),
                egui::pos2(cx + 7.0, cy + 6.0),
            ],
            color,
            Stroke::NONE,
        ));
    } else {
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(cx + 3.0, cy),
                egui::pos2(cx - 7.0, cy - 6.0),
                egui::pos2(cx - 7.0, cy + 6.0),
            ],
            color,
            Stroke::NONE,
        ));
        painter.rect_filled(
            Rect::from_min_size(egui::pos2(cx + 8.0, cy - 7.0), egui::vec2(2.0, 14.0)),
            1.0,
            color,
        );
    }
    let clicked = response.clicked();
    response.on_hover_text(tooltip);
    clicked
}

fn render_video_controls_left(
    ui: &mut Ui,
    video: &VideoSessionState,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
    actions: &mut Vec<VideoPanelAction>,
) {
    // Custom-painted Play/Pause: triangle when paused, two bars when
    // playing — no unicode glyphs that can render as missing boxes.
    let play_label = if video.is_playing_intent() {
        strings.pause
    } else {
        strings.play
    };
    let (play_rect, play_response) =
        ui.allocate_exact_size(egui::vec2(36.0, 28.0), egui::Sense::click());
    let painter = ui.painter();
    if play_response.hovered() {
        painter.rect_filled(
            play_rect,
            egui::CornerRadius::same(theme::StudioTokens::CONTROL_RADIUS),
            tokens.hover_bg,
        );
    }
    let play_color = if play_response.hovered() {
        tokens.accent
    } else {
        tokens.text_primary
    };
    let cx = play_rect.center().x;
    let cy = play_rect.center().y;
    if video.is_playing_intent() {
        painter.rect_filled(
            Rect::from_min_size(egui::pos2(cx - 6.0, cy - 7.0), egui::vec2(4.0, 14.0)),
            1.0,
            play_color,
        );
        painter.rect_filled(
            Rect::from_min_size(egui::pos2(cx + 2.0, cy - 7.0), egui::vec2(4.0, 14.0)),
            1.0,
            play_color,
        );
    } else {
        painter.add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(cx - 7.0, cy - 7.0),
                egui::pos2(cx - 7.0, cy + 7.0),
                egui::pos2(cx + 8.0, cy),
            ],
            play_color,
            Stroke::NONE,
        ));
    }
    if play_response.clicked() {
        actions.push(VideoPanelAction::TogglePlayPause);
    }
    play_response.on_hover_text(play_label);
    let step_group = egui::Frame::NONE
        .fill(tokens.panel_bg)
        .stroke(Stroke::new(1.0_f32, tokens.border))
        .corner_radius(egui::CornerRadius::same(
            theme::StudioTokens::CONTROL_RADIUS,
        ))
        .inner_margin(egui::Margin::symmetric(2, 0));
    step_group.show(ui, |ui| {
        ui.horizontal(|ui| {
            if paint_step_button(ui, true, strings.step_back, tokens) {
                actions.push(VideoPanelAction::StepBack);
            }
            if paint_step_button(ui, false, strings.step_forward, tokens) {
                actions.push(VideoPanelAction::StepForward);
            }
        });
    });
    theme::island_divider(ui, tokens);
    let timecode_tooltip = match video.timecode_mode {
        crate::video_session::VideoTimecodeMode::Smpte => strings.tc_smpte,
        crate::video_session::VideoTimecodeMode::FrameNumber => strings.tc_frame,
        crate::video_session::VideoTimecodeMode::AnimeSheet24 => strings.tc_sheet24,
    };
    let timecode_abbr = match video.timecode_mode {
        crate::video_session::VideoTimecodeMode::Smpte => "TC",
        crate::video_session::VideoTimecodeMode::FrameNumber => "FRM",
        crate::video_session::VideoTimecodeMode::AnimeSheet24 => "24fps",
    };
    let timecode_text = format!("{} {}", timecode_abbr, video.format_current_timecode());
    let timecode_response = ui
        .add(
            egui::Button::new(
                RichText::new(timecode_text)
                    .monospace()
                    .size(12.0)
                    .color(tokens.text_primary),
            )
            .stroke(Stroke::NONE)
            .corner_radius(egui::CornerRadius::same(
                theme::StudioTokens::CONTROL_RADIUS,
            )),
        )
        .on_hover_text(timecode_tooltip);
    if timecode_response.clicked() {
        actions.push(VideoPanelAction::CycleTimecodeMode);
    }
    // Compact speed pill: each click advances to the next preset.
    let speed_index = SPEED_PRESETS
        .iter()
        .position(|preset| *preset == video.clock.speed())
        .unwrap_or(2);
    let next_speed = SPEED_PRESETS[(speed_index + 1) % SPEED_PRESETS.len()];
    if theme::pill_button(
        ui,
        &speed_label(video.clock.speed()),
        (video.clock.speed() - 1.0).abs() > 0.01,
        tokens,
    )
    .on_hover_text(strings.speed)
    .clicked()
    {
        actions.push(VideoPanelAction::SetSpeed(next_speed));
    }
    if theme::icon_button(
        ui,
        theme::StudioIcon::Loop,
        video.loop_enabled,
        None,
        tokens,
    )
    .on_hover_text(strings.loop_)
    .clicked()
    {
        actions.push(VideoPanelAction::ToggleLoop);
    }
}
/// Short label for a blend mode in the layer panel.
pub fn blend_mode_abbr(mode: PsdBlendMode) -> &'static str {
    match mode {
        PsdBlendMode::Normal => "Nrm",
        PsdBlendMode::PassThrough => "Pass",
        PsdBlendMode::Multiply => "Mul",
        PsdBlendMode::Screen => "Scr",
        PsdBlendMode::Overlay => "Ovl",
        PsdBlendMode::Darken => "Drk",
        PsdBlendMode::Lighten => "Lgt",
        PsdBlendMode::ColorDodge => "Ddg",
        PsdBlendMode::ColorBurn => "Brn",
        PsdBlendMode::LinearDodge => "Ldg",
    }
}

/// Clamps a line width into the slider range; non-finite values fall
/// back to the default width instead of propagating NaN.
pub fn clamp_stroke_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(STROKE_WIDTH_MIN, STROKE_WIDTH_MAX)
    } else {
        AnnotationStyle::default().stroke_width
    }
}

/// Quadratic slider mapping: places default `3.0` at ~1/3 of the bar (`0.332`)
/// so fine strokes (`0.4..=3.0`) get generous precision.
pub fn stroke_width_to_slider_t(width: f32) -> f32 {
    let w = clamp_stroke_width(width);
    ((w - STROKE_WIDTH_MIN) / (STROKE_WIDTH_MAX - STROKE_WIDTH_MIN))
        .clamp(0.0, 1.0)
        .sqrt()
}

/// Inverse of [`stroke_width_to_slider_t`].
pub fn slider_t_to_stroke_width(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    STROKE_WIDTH_MIN + (STROKE_WIDTH_MAX - STROKE_WIDTH_MIN) * t * t
}

/// Clamps a logical text font size into `[TEXT_SIZE_MIN, TEXT_SIZE_MAX]`.
pub fn clamp_text_size(size: f32) -> f32 {
    if size.is_finite() {
        size.clamp(TEXT_SIZE_MIN, TEXT_SIZE_MAX)
    } else {
        TEXT_SIZE_DEFAULT
    }
}

/// Quadratic slider mapping for text font sizes (`10..=140`, default `28` near 1/3).
pub fn text_size_to_slider_t(size: f32) -> f32 {
    let s = clamp_text_size(size);
    ((s - TEXT_SIZE_MIN) / (TEXT_SIZE_MAX - TEXT_SIZE_MIN))
        .clamp(0.0, 1.0)
        .sqrt()
}

/// Inverse of [`text_size_to_slider_t`].
pub fn slider_t_to_text_size(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    TEXT_SIZE_MIN + (TEXT_SIZE_MAX - TEXT_SIZE_MIN) * t * t
}

/// Corner of a selected text annotation's resize box.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextResizeCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

/// Returns the hit corner and its opposite anchor point in screen coordinates
/// when `pos` is over one of the selected text item's corner handles.
pub fn hit_test_text_resize_handle(text_rect: Rect, pos: Pos2) -> Option<(TextResizeCorner, Pos2)> {
    const HANDLE_HIT_RADIUS: f32 = 9.0;
    let corners = [
        (
            TextResizeCorner::BottomRight,
            text_rect.right_bottom(),
            text_rect.left_top(),
        ),
        (
            TextResizeCorner::TopRight,
            text_rect.right_top(),
            text_rect.left_bottom(),
        ),
        (
            TextResizeCorner::BottomLeft,
            text_rect.left_bottom(),
            text_rect.right_top(),
        ),
        (
            TextResizeCorner::TopLeft,
            text_rect.left_top(),
            text_rect.right_bottom(),
        ),
    ];
    for (corner, handle_pos, opposite) in corners {
        if pos.distance(handle_pos) <= HANDLE_HIT_RADIUS {
            return Some((corner, opposite));
        }
    }
    None
}

/// Maps a normalized `0.0..=1.0` point onto `rect`, clamping first so
/// out-of-range input never draws outside the image rectangle.
pub fn normalized_to_pos(rect: Rect, point: [f32; 2]) -> Pos2 {
    let x = if point[0].is_finite() {
        point[0].clamp(0.0, 1.0)
    } else {
        0.0
    };
    let y = if point[1].is_finite() {
        point[1].clamp(0.0, 1.0)
    } else {
        0.0
    };
    Pos2::new(
        rect.min.x + x * rect.width(),
        rect.min.y + y * rect.height(),
    )
}

fn egui_color(color: [u8; 4]) -> Color32 {
    Color32::from_rgba_unmultiplied(color[0], color[1], color[2], color[3])
}

/// Contextual pen sub-toolbar, shown only while `state.show_annotation_bar`
/// is set. Windowed: docked `TopBottomPanel::top("pen_sub_toolbar")`
/// at exactly 32 px immediately below the main top bar. Fullscreen:
/// floating foreground `Area` below the top overlay. Contains the
/// ペン/テキスト tool switch, colour swatches, stroke width, 元に戻す
/// (Undo), クリア (Clear), 書き出し (Export PNG), and 完了 (Done).
#[allow(clippy::too_many_arguments)]
pub fn show_annotation_bar(
    ctx: &egui::Context,
    session: &mut AnnotationSessionState,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
    right_reserve: f32,
    top_y: f32,
    video_active: bool,
    annotated_frame_count: usize,
) -> (Vec<AnnotationPanelAction>, f32, bool) {
    let mut actions = Vec::new();
    let capsule_frame = egui::Frame::NONE
        .fill(tokens.floating_bg)
        .stroke(Stroke::new(1.0_f32, tokens.border))
        .corner_radius(egui::CornerRadius::same(theme::StudioTokens::ISLAND_RADIUS))
        .inner_margin(egui::Margin::symmetric(10, 4))
        .shadow(theme::island_shadow(tokens));
    let resp = egui::Area::new(egui::Id::new("pen_sub_toolbar"))
        .anchor(
            egui::Align2::CENTER_TOP,
            egui::vec2(-right_reserve * 0.5, top_y + 8.0),
        )
        .movable(false)
        .interactable(true)
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            capsule_frame.show(ui, |ui| {
                render_annotation_bar_inner(
                    ui,
                    session,
                    strings,
                    tokens,
                    video_active,
                    annotated_frame_count,
                    &mut actions,
                );
            });
        });
    let rect = resp.response.rect;
    let mut hovered = ctx
        .pointer_hover_pos()
        .is_some_and(|pos| rect.contains(pos));
    if session.color_picker_open {
        let picker_pos = egui::pos2(
            (rect.center().x - 130.0).max(ctx.screen_rect().min.x + 8.0),
            rect.max.y + 6.0,
        );
        let picker_resp = egui::Area::new(egui::Id::new("annotation_custom_color_picker"))
            .fixed_pos(picker_pos)
            .order(egui::Order::Foreground)
            .interactable(true)
            .movable(false)
            .show(ctx, |ui| {
                egui::Frame::NONE
                    .fill(tokens.floating_bg)
                    .stroke(Stroke::new(1.0_f32, tokens.border))
                    .corner_radius(egui::CornerRadius::same(theme::StudioTokens::ISLAND_RADIUS))
                    .inner_margin(egui::Margin::same(10))
                    .shadow(theme::island_shadow(tokens))
                    .show(ui, |ui| {
                        let [r, g, b, _] = session.custom_color;
                        let mut c32 = Color32::from_rgb(r, g, b);
                        if egui::color_picker::color_picker_color32(
                            ui,
                            &mut c32,
                            egui::color_picker::Alpha::Opaque,
                        ) {
                            let next = [c32.r(), c32.g(), c32.b(), 255];
                            session.custom_color = next;
                            actions.push(AnnotationPanelAction::SetColor(next));
                        }
                    });
            });
        let picker_rect = picker_resp.response.rect;
        if ctx
            .pointer_hover_pos()
            .is_some_and(|pos| picker_rect.contains(pos))
        {
            hovered = true;
        }
        let clicked_outside = ctx.input(|i| {
            i.pointer.primary_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|pos| !picker_rect.contains(pos) && !rect.contains(pos))
        });
        if clicked_outside {
            session.color_picker_open = false;
        }
    }
    let overlay_bottom_y = rect.max.y + 4.0;
    (actions, overlay_bottom_y, hovered)
}

fn render_annotation_bar_inner(
    ui: &mut Ui,
    session: &mut AnnotationSessionState,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
    video_active: bool,
    annotated_frame_count: usize,
    actions: &mut Vec<AnnotationPanelAction>,
) {
    ui.spacing_mut().item_spacing.x = 4.0;
    ui.horizontal_centered(|ui| {
        for (tool, label) in [
            (ActiveAnnotationTool::Pen, strings.pen),
            (ActiveAnnotationTool::Eraser, strings.eraser),
            (ActiveAnnotationTool::Text, strings.text),
        ] {
            let selected = session.active_tool == tool;
            if theme::pill_button(ui, label, selected, tokens).clicked() {
                actions.push(AnnotationPanelAction::SelectTool(tool));
            }
        }
        theme::island_divider(ui, tokens);
        for color in ANNOTATION_COLORS {
            let selected = session.style.color == color;
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            let center = rect.center();
            let hovered = response.hovered();
            let radius = if hovered { 7.6 } else { 7.0 };
            ui.painter()
                .circle_filled(center, radius, egui_color(color));
            let is_dark_swatch =
                (u16::from(color[0]) + u16::from(color[1]) + u16::from(color[2])) < 140;
            let idle_ring = if tokens.dark && is_dark_swatch {
                Stroke::new(
                    1.25_f32,
                    Color32::from_rgba_unmultiplied(255, 255, 255, 145),
                )
            } else if !tokens.dark && color[0] > 230 && color[1] > 230 && color[2] > 230 {
                Stroke::new(1.1_f32, Color32::from_rgba_unmultiplied(0, 0, 0, 95))
            } else {
                Stroke::new(0.85_f32, tokens.border)
            };
            ui.painter().circle_stroke(center, radius, idle_ring);
            if selected {
                ui.painter()
                    .circle_stroke(center, 9.2, Stroke::new(1.75_f32, tokens.accent));
            } else if hovered {
                ui.painter()
                    .circle_stroke(center, 9.0, Stroke::new(1.5_f32, tokens.text_primary));
            }
            if response.clicked() {
                session.color_picker_open = false;
                actions.push(AnnotationPanelAction::SetColor(color));
            }
        }
        // 6th swatch: custom color picker (click to pick any RGB color).
        {
            let custom = session.custom_color;
            let is_preset = ANNOTATION_COLORS.contains(&session.style.color);
            let selected = !is_preset || session.color_picker_open;
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(20.0, 20.0), egui::Sense::click());
            let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
            let center = rect.center();
            let hovered = response.hovered();
            let radius = if hovered { 7.6 } else { 7.0 };
            ui.painter()
                .circle_filled(center, radius, egui_color(custom));
            let custom_luma = 0.299 * f32::from(custom[0])
                + 0.587 * f32::from(custom[1])
                + 0.114 * f32::from(custom[2]);
            let pip_col = if custom_luma >= 145.0 {
                Color32::from_rgba_unmultiplied(20, 20, 24, 210)
            } else {
                Color32::from_rgba_unmultiplied(255, 255, 255, 225)
            };
            let pip_stroke = Stroke::new(1.25_f32, pip_col);
            ui.painter().line_segment(
                [
                    egui::pos2(center.x - 3.0, center.y),
                    egui::pos2(center.x + 3.0, center.y),
                ],
                pip_stroke,
            );
            ui.painter().line_segment(
                [
                    egui::pos2(center.x, center.y - 3.0),
                    egui::pos2(center.x, center.y + 3.0),
                ],
                pip_stroke,
            );
            if selected {
                ui.painter()
                    .circle_stroke(center, 9.2, Stroke::new(1.75_f32, tokens.accent));
            } else if hovered {
                ui.painter()
                    .circle_stroke(center, 9.0, Stroke::new(1.5_f32, tokens.text_primary));
            } else {
                ui.painter()
                    .circle_stroke(center, radius, Stroke::new(1.1_f32, tokens.text_muted));
            }
            if response.clicked() {
                session.color_picker_open = !session.color_picker_open;
                if session.color_picker_open {
                    actions.push(AnnotationPanelAction::SetColor(custom));
                }
            }
        }
        theme::island_divider(ui, tokens);
        if theme::pill_button(ui, strings.outline, session.style.outline, tokens).clicked() {
            let next = !session.style.outline;
            session.style.outline = next;
            actions.push(AnnotationPanelAction::SetOutline(
                next,
                session.style.outline_mode,
            ));
        }
        for (mode, fill, tip) in [
            (
                media_annotate::OutlineColor::White,
                Color32::from_rgb(255, 255, 255),
                strings.bg_white,
            ),
            (
                media_annotate::OutlineColor::Black,
                Color32::from_rgb(20, 20, 20),
                strings.bg_black,
            ),
        ] {
            let active = session.style.outline && session.style.outline_mode == mode;
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::click());
            let response = response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(tip);
            let hovered = response.hovered();
            let center = rect.center();
            let radius = if hovered { 6.2_f32 } else { 5.4_f32 };
            let paint_fill = if session.style.outline {
                fill
            } else {
                fill.gamma_multiply(0.55)
            };
            ui.painter().circle_filled(center, radius, paint_fill);
            if active {
                ui.painter()
                    .circle_stroke(center, 7.6_f32, Stroke::new(1.75_f32, tokens.accent));
            } else if hovered {
                ui.painter().circle_stroke(
                    center,
                    7.4_f32,
                    Stroke::new(1.4_f32, tokens.text_primary),
                );
            } else if mode == media_annotate::OutlineColor::Black && ui.visuals().dark_mode {
                ui.painter().circle_stroke(
                    center,
                    radius,
                    Stroke::new(1.1_f32, Color32::from_rgba_unmultiplied(235, 238, 245, 165)),
                );
            } else {
                ui.painter()
                    .circle_stroke(center, radius, Stroke::new(1.0_f32, tokens.border));
            }
            if response.clicked() {
                session.style.outline = true;
                session.style.outline_mode = mode;
                actions.push(AnnotationPanelAction::SetOutline(true, mode));
            }
        }
        theme::island_divider(ui, tokens);
        if session.active_tool == ActiveAnnotationTool::Text {
            let mut t = text_size_to_slider_t(session.text_size);
            let size_response = theme::studio_slider(ui, &mut t, 0.0..=1.0, 96.0, tokens);
            if size_response.changed() {
                let next = slider_t_to_text_size(t);
                session.text_size = next;
                actions.push(AnnotationPanelAction::SetTextSize(next));
            }
            ui.label(
                RichText::new(format!("{:.0}", session.text_font_size()))
                    .size(11.0)
                    .monospace()
                    .color(tokens.text_muted),
            );
        } else {
            let mut t = stroke_width_to_slider_t(session.style.stroke_width);
            let stroke_response = theme::studio_slider(ui, &mut t, 0.0..=1.0, 96.0, tokens);
            if stroke_response.changed() {
                let next = slider_t_to_stroke_width(t);
                session.style.stroke_width = next;
                actions.push(AnnotationPanelAction::SetStrokeWidth(next));
            }
            let mut width_val = session.style.stroke_width;
            let drag = ui
                .add(
                    egui::DragValue::new(&mut width_val)
                        .range(STROKE_WIDTH_MIN..=STROKE_WIDTH_MAX)
                        .speed(0.1)
                        .max_decimals(1)
                        .suffix("px"),
                )
                .on_hover_cursor(egui::CursorIcon::ResizeHorizontal);
            if drag.changed() {
                let next = clamp_stroke_width(width_val);
                session.style.stroke_width = next;
                actions.push(AnnotationPanelAction::SetStrokeWidth(next));
            }
        }
        theme::island_divider(ui, tokens);
        ui.add_enabled_ui(session.history.can_undo(), |ui| {
            if theme::pill_button(ui, strings.undo, false, tokens).clicked() {
                actions.push(AnnotationPanelAction::Undo);
            }
        });
        if theme::pill_button(ui, strings.clear, false, tokens).clicked() {
            actions.push(AnnotationPanelAction::Clear);
        }
        ui.menu_button(strings.export_menu, |ui| {
            if video_active {
                if ui.button(strings.export_current_frame).clicked() {
                    actions.push(AnnotationPanelAction::ExportPng);
                    ui.close();
                }
                if ui.button(strings.export_psd).clicked() {
                    actions.push(AnnotationPanelAction::ExportPsd);
                    ui.close();
                }
                let batch_label = format!(
                    "{} ({annotated_frame_count})",
                    strings.export_annotated_frames
                );
                if ui
                    .add_enabled(annotated_frame_count > 0, egui::Button::new(batch_label))
                    .clicked()
                {
                    actions.push(AnnotationPanelAction::ExportAnnotatedFrames);
                    ui.close();
                }
                if ui.button(strings.export_sequence).clicked() {
                    actions.push(AnnotationPanelAction::OpenSequenceExport);
                    ui.close();
                }
            } else {
                if ui.button(strings.export_png).clicked() {
                    actions.push(AnnotationPanelAction::ExportPng);
                    ui.close();
                }
                if ui.button(strings.export_psd).clicked() {
                    actions.push(AnnotationPanelAction::ExportPsd);
                    ui.close();
                }
            }
        });
        if theme::primary_button(ui, strings.done, tokens).clicked() {
            actions.push(AnnotationPanelAction::Finish);
        }
    });
}

/// Renders one 28 px compact layer row: indentation, folder chevron,
/// eye toggle, truncated name with hover tooltip, blend abbreviation,
/// and a subtle `fx` badge for layers with raw effects. Clicking the
/// row (including a folder row, but not its child buttons) selects it.
fn render_layer_row(
    ui: &mut Ui,
    row: &LayerRowInfo,
    selected: bool,
    tokens: &theme::StudioTokens,
    actions: &mut Vec<LayerPanelAction>,
) {
    let (rect, row_response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), LAYER_ROW_HEIGHT),
        egui::Sense::click(),
    );
    let pointer_in_row = ui.rect_contains_pointer(rect);
    let fill = if selected {
        tokens.active_bg
    } else if pointer_in_row {
        tokens.hover_bg
    } else {
        Color32::TRANSPARENT
    };
    ui.painter().rect_filled(
        rect,
        egui::CornerRadius::same(theme::StudioTokens::CONTROL_RADIUS),
        fill,
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    let mut sub_button_clicked = false;
    child.add_space(row.depth as f32 * 12.0 + 4.0);
    if row.is_folder {
        let (chev_rect, chev_resp) =
            child.allocate_exact_size(egui::vec2(16.0, 18.0), egui::Sense::click());
        let c = chev_rect.center();
        let stroke = Stroke::new(1.4_f32, tokens.text_muted);
        if row.collapsed {
            child.painter().line_segment(
                [egui::pos2(c.x - 2.0, c.y - 3.5), egui::pos2(c.x + 2.5, c.y)],
                stroke,
            );
            child.painter().line_segment(
                [egui::pos2(c.x + 2.5, c.y), egui::pos2(c.x - 2.0, c.y + 3.5)],
                stroke,
            );
        } else {
            child.painter().line_segment(
                [egui::pos2(c.x - 3.5, c.y - 2.0), egui::pos2(c.x, c.y + 2.5)],
                stroke,
            );
            child.painter().line_segment(
                [egui::pos2(c.x, c.y + 2.5), egui::pos2(c.x + 3.5, c.y - 2.0)],
                stroke,
            );
        }
        if chev_resp.clicked() {
            sub_button_clicked = true;
            actions.push(LayerPanelAction::ToggleCollapse(row.layer_index));
        }
    } else {
        child.add_space(16.0);
    }
    // Custom-painted vector eye icon (never relies on emoji glyphs).
    let (eye_rect, eye_resp) =
        child.allocate_exact_size(egui::vec2(20.0, 18.0), egui::Sense::click());
    let ec = eye_rect.center();
    let eye_color = if row.visible {
        tokens.text_primary
    } else {
        tokens.text_muted
    };
    if row.visible {
        let stroke = Stroke::new(1.25_f32, eye_color);
        child.painter().line_segment(
            [egui::pos2(ec.x - 5.5, ec.y), egui::pos2(ec.x, ec.y - 3.5)],
            stroke,
        );
        child.painter().line_segment(
            [egui::pos2(ec.x, ec.y - 3.5), egui::pos2(ec.x + 5.5, ec.y)],
            stroke,
        );
        child.painter().line_segment(
            [egui::pos2(ec.x + 5.5, ec.y), egui::pos2(ec.x, ec.y + 3.5)],
            stroke,
        );
        child.painter().line_segment(
            [egui::pos2(ec.x, ec.y + 3.5), egui::pos2(ec.x - 5.5, ec.y)],
            stroke,
        );
        child.painter().circle_filled(ec, 1.8, eye_color);
    } else {
        child.painter().line_segment(
            [egui::pos2(ec.x - 4.5, ec.y), egui::pos2(ec.x + 4.5, ec.y)],
            Stroke::new(1.3_f32, eye_color),
        );
    }
    if eye_resp.clicked() {
        sub_button_clicked = true;
        actions.push(LayerPanelAction::ToggleVisibility(row.layer_index));
    }
    let name_resp =
        child
            .add(
                egui::Label::new(RichText::new(row.name.as_str()).size(12.0).color(
                    if row.visible {
                        tokens.text_primary
                    } else {
                        tokens.text_muted
                    },
                ))
                .truncate()
                .sense(egui::Sense::click()),
            )
            .on_hover_text(row.name.as_str());
    let mut badge_clicked = false;
    child.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
        ui.add_space(4.0);
        if row.has_effects
            && ui
                .add(
                    egui::Label::new(RichText::new("fx").color(tokens.warning_text).size(10.0))
                        .sense(egui::Sense::click()),
                )
                .clicked()
        {
            badge_clicked = true;
        }
        if ui
            .add(
                egui::Label::new(
                    RichText::new(blend_mode_abbr(row.blend_mode))
                        .color(tokens.text_muted)
                        .size(10.0),
                )
                .sense(egui::Sense::click()),
            )
            .clicked()
        {
            badge_clicked = true;
        }
    });
    if !sub_button_clicked && (row_response.clicked() || name_resp.clicked() || badge_clicked) {
        actions.push(LayerPanelAction::SelectLayer(row.layer_index));
    }
}

/// Layout for the unified inspector. Docked mode reserves a resizable right
/// panel (`220..=440` px, bounded by `max_width` so it never crowds the top
/// floating islands); floating mode keeps the central canvas at full screen size.
#[derive(Debug, Clone, Copy)]
pub struct UnifiedInspectorLayout {
    pub docked: bool,
    pub top_offset: f32,
    pub bottom_offset: f32,
    pub max_width: f32,
}

/// The unified resizable right inspector: segmented レイヤー/詳細 tabs, one
/// shared selected-layer control strip (name, blend pill, full-width
/// realtime 0..100 opacity), the compact layer list with effects notice
/// and reset, and the details grid. Returns the tab click (`Some(true)`
/// = layers) plus the layer actions requested this frame. Pure UI
/// projection; no I/O happens here.
pub fn show_unified_inspector(
    ctx: &egui::Context,
    psd: &mut PsdSessionState,
    show_layers_tab: bool,
    details: &DetailsData,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
    layout: UnifiedInspectorLayout,
) -> (Option<bool>, Vec<LayerPanelAction>, f32) {
    let mut actions = Vec::new();
    let mut tab_click = None;
    let mut docked_outer_width = 0.0_f32;
    if layout.docked {
        let max_w = layout.max_width.clamp(
            theme::StudioTokens::INSPECTOR_MIN_WIDTH,
            theme::StudioTokens::INSPECTOR_MAX_WIDTH,
        );
        let resp = egui::SidePanel::right("unified_inspector")
            .resizable(true)
            .default_width(theme::StudioTokens::INSPECTOR_WIDTH.min(max_w))
            .width_range(theme::StudioTokens::INSPECTOR_MIN_WIDTH..=max_w)
            .show(ctx, |ui| {
                let (tab, layer_actions) = render_unified_inspector_contents(
                    ui,
                    psd,
                    show_layers_tab,
                    details,
                    strings,
                    tokens,
                );
                tab_click = tab;
                actions.extend(layer_actions);
            });
        docked_outer_width = resp.response.rect.width();
    } else {
        // Fullscreen uses an overlay rather than a SidePanel so the
        // CentralPanel remains the full screen rectangle. Offsets keep
        // the floating inspector clear of the floating chrome bars.
        let screen = ctx.screen_rect();
        let width = theme::StudioTokens::INSPECTOR_WIDTH;
        let top_offset = if layout.top_offset.is_finite() {
            layout.top_offset.max(0.0)
        } else {
            0.0
        };
        let bottom_offset = if layout.bottom_offset.is_finite() {
            layout.bottom_offset.max(0.0)
        } else {
            0.0
        };
        let height = (screen.height() - top_offset - bottom_offset).max(0.0);
        egui::Area::new(egui::Id::new("unified_inspector"))
            .fixed_pos(egui::pos2(screen.max.x - width, screen.min.y + top_offset))
            .order(egui::Order::Foreground)
            .interactable(true)
            .movable(false)
            .show(ctx, |ui| {
                ui.set_width((width - 16.0).max(0.0));
                ui.set_height((height - 16.0).max(0.0));
                egui::Frame::default()
                    .fill(tokens.floating_bg)
                    .stroke(Stroke::new(1.0_f32, tokens.border))
                    .corner_radius(egui::CornerRadius::same(12))
                    .inner_margin(egui::Margin::same(8))
                    .show(ui, |ui| {
                        let (tab, layer_actions) = render_unified_inspector_contents(
                            ui,
                            psd,
                            show_layers_tab,
                            details,
                            strings,
                            tokens,
                        );
                        tab_click = tab;
                        actions.extend(layer_actions);
                    });
            });
    }
    (tab_click, actions, docked_outer_width)
}

fn render_unified_inspector_contents(
    ui: &mut Ui,
    psd: &mut PsdSessionState,
    show_layers_tab: bool,
    details: &DetailsData,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
) -> (Option<bool>, Vec<LayerPanelAction>) {
    let psd_active = psd.document.is_some() || psd.stage2_loading;
    let tab_click = theme::segmented_inspector_tabs(
        ui,
        show_layers_tab,
        strings.layers,
        strings.details,
        psd_active,
        tokens,
    );
    let mut actions = Vec::new();
    if show_layers_tab {
        render_layers_tab(ui, psd, strings, tokens, &mut actions);
    } else {
        render_details_tab(ui, details, strings, tokens);
    }
    (tab_click, actions)
}

fn render_layers_tab(
    ui: &mut Ui,
    psd: &mut PsdSessionState,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
    actions: &mut Vec<LayerPanelAction>,
) {
    if psd.stage2_loading {
        let avail = ui.available_size();
        let box_size = egui::vec2(avail.x.max(60.0), avail.y.max(140.0));
        let (rect, _) = ui.allocate_exact_size(box_size, egui::Sense::hover());
        let center = rect.center();
        let radius = 14.0_f32;
        let stroke_w = 2.6_f32;
        // Subtle circular track + smoothly rotating accent arc.
        ui.painter()
            .circle_stroke(center, radius, Stroke::new(stroke_w, tokens.border));
        let t = ui.input(|i| i.time) as f32;
        let start_angle = t * 4.2_f32;
        let sweep = std::f32::consts::TAU * 0.32_f32;
        let segments = 24_usize;
        let points: Vec<Pos2> = (0..=segments)
            .map(|i| {
                let frac = i as f32 / segments as f32;
                let angle = start_angle + sweep * frac;
                Pos2::new(
                    center.x + radius * angle.cos(),
                    center.y + radius * angle.sin(),
                )
            })
            .collect();
        ui.painter().add(egui::Shape::line(
            points,
            Stroke::new(stroke_w, tokens.accent),
        ));
        ui.ctx().request_repaint();
        return;
    }
    if psd.has_unrendered_effects() {
        egui::Frame::NONE
            .fill(tokens.warning_bg)
            .corner_radius(egui::CornerRadius::same(
                theme::StudioTokens::CONTROL_RADIUS,
            ))
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.label(
                    RichText::new(strings.effects_warning)
                        .color(tokens.warning_text)
                        .size(11.0),
                );
            });
        ui.add_space(4.0);
    }
    let rows = psd.visible_layer_rows();
    if rows.is_empty() {
        ui.label(strings.no_layers);
        return;
    }
    // One shared selected-layer control strip: name, blend-mode pill,
    // realtime opacity slider (0..100 %), and an inline reset-to-original icon
    // button that stays in a fixed slot so toggling layers never shifts the list.
    let active_row = psd
        .selected_layer
        .and_then(|idx| rows.iter().find(|candidate| candidate.layer_index == idx))
        .or_else(|| rows.first());
    if let Some(row) = active_row {
        let active_index = row.layer_index;
        egui::Frame::NONE
            .fill(tokens.surface_bg)
            .stroke(Stroke::new(1.0_f32, tokens.border))
            .corner_radius(egui::CornerRadius::same(theme::StudioTokens::ISLAND_RADIUS))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .shadow(theme::island_shadow(tokens))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(row.name.as_str())
                                .strong()
                                .color(tokens.text_primary),
                        )
                        .truncate(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        egui::Frame::NONE
                            .fill(tokens.hover_bg)
                            .corner_radius(egui::CornerRadius::same(
                                theme::StudioTokens::CONTROL_RADIUS,
                            ))
                            .inner_margin(egui::Margin::symmetric(6, 2))
                            .show(ui, |ui| {
                                ui.label(
                                    RichText::new(blend_mode_abbr(row.blend_mode))
                                        .color(tokens.text_primary)
                                        .size(10.0),
                                );
                            });
                    });
                });
                ui.add_space(4.0);
                let mut percent_f = ((row.opacity as u32 * 100 + 127) / 255).min(100) as f32;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(strings.opacity)
                            .color(tokens.text_muted)
                            .size(11.0),
                    );
                    let slider_w = (ui.available_width() - 68.0).max(52.0);
                    let response =
                        theme::studio_slider(ui, &mut percent_f, 0.0..=100.0, slider_w, tokens);
                    let percent = percent_f.round().clamp(0.0, 100.0) as u8;
                    ui.add_sized(
                        [34.0, 18.0],
                        egui::Label::new(
                            RichText::new(format!("{percent}%"))
                                .monospace()
                                .color(tokens.text_primary)
                                .size(11.0),
                        ),
                    );
                    if layer_reset_icon_button(ui, psd.edited, strings.reset_to_original, tokens)
                        .clicked()
                    {
                        actions.push(LayerPanelAction::ResetToOriginal);
                    }
                    if response.changed() {
                        actions.push(LayerPanelAction::SetOpacity {
                            layer_index: active_index,
                            opacity: ((percent as u32 * 255 + 50) / 100).min(255) as u8,
                        });
                    }
                });
            });
        ui.add_space(4.0);
    }
    egui::ScrollArea::vertical()
        .id_salt("layer_rows")
        .show(ui, |ui| {
            for row in &rows {
                ui.push_id(row.layer_index, |ui| {
                    let selected = psd.selected_layer == Some(row.layer_index);
                    render_layer_row(ui, row, selected, tokens, actions);
                });
            }
        });
}

/// Fixed-slot icon button next to the opacity slider that resets all layer
/// edits back to the original PSD composite without shifting the layer list.
fn layer_reset_icon_button(
    ui: &mut Ui,
    enabled: bool,
    tooltip: &str,
    tokens: &theme::StudioTokens,
) -> egui::Response {
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), sense);
    if enabled {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response = response.on_hover_text(tooltip);

    if ui.is_rect_visible(rect) {
        let painter = ui.painter();
        let bg = if enabled && response.is_pointer_button_down_on() {
            tokens.active_bg
        } else if enabled && response.hovered() {
            tokens.hover_bg
        } else {
            egui::Color32::TRANSPARENT
        };
        let border = if enabled && response.hovered() {
            Stroke::new(1.0_f32, tokens.border)
        } else {
            Stroke::NONE
        };
        painter.rect(
            rect,
            egui::CornerRadius::same(theme::StudioTokens::CONTROL_RADIUS),
            bg,
            border,
            egui::StrokeKind::Inside,
        );

        let icon_color = if enabled {
            if response.hovered() {
                tokens.text_primary
            } else {
                tokens.accent
            }
        } else {
            tokens.text_muted.gamma_multiply(0.35)
        };
        let center = rect.center();
        let radius = 5.5_f32;
        let stroke = Stroke::new(1.6_f32, icon_color);
        // Counter-clockwise arc from bottom-left (+135 deg) around bottom/right/top to top-left (-150 deg).
        let start_deg = 135.0_f32;
        let end_deg = -150.0_f32;
        let steps = 16usize;
        let mut pts = Vec::with_capacity(steps + 1);
        for i in 0..=steps {
            let t = i as f32 / steps as f32;
            let rad = (start_deg + (end_deg - start_deg) * t).to_radians();
            pts.push(egui::pos2(
                center.x + radius * rad.cos(),
                center.y + radius * rad.sin(),
            ));
        }
        painter.add(egui::Shape::line(pts, stroke));

        // Arrowhead at the counter-clockwise end (-150 deg).
        let end_rad = end_deg.to_radians();
        let tip = egui::pos2(
            center.x + radius * end_rad.cos(),
            center.y + radius * end_rad.sin(),
        );
        // Direction pointing back along the arc (+tangent) and inward/outward wings.
        let back = egui::vec2(-end_rad.sin(), end_rad.cos());
        let wing_len = 3.4_f32;
        let rot = |v: egui::Vec2, deg: f32| {
            let r = deg.to_radians();
            egui::vec2(v.x * r.cos() - v.y * r.sin(), v.x * r.sin() + v.y * r.cos())
        };
        let wing_a = tip + rot(back, 36.0) * wing_len;
        let wing_b = tip + rot(back, -42.0) * wing_len;
        painter.line_segment([tip, wing_a], stroke);
        painter.line_segment([tip, wing_b], stroke);
    }
    response
}

fn render_details_tab(
    ui: &mut Ui,
    details: &DetailsData,
    strings: &UiStrings,
    tokens: &theme::StudioTokens,
) {
    ui.label(
        RichText::new(strings.image_details)
            .strong()
            .color(tokens.text_primary),
    );
    ui.separator();
    if details.loading_video && details.video_rows.is_empty() {
        ui.label(strings.loading_video);
    }
    egui::ScrollArea::vertical()
        .id_salt("details_rows")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if !details.video_rows.is_empty() {
                render_details_rows(ui, &details.video_rows, tokens);
            }
            if !details.image_rows.is_empty() {
                if !details.video_rows.is_empty() {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(4.0);
                }
                render_details_rows(ui, &details.image_rows, tokens);
            }
            if details.video_rows.is_empty() && details.image_rows.is_empty() {
                ui.label(details.no_image_text.as_str());
            }
        });
}

/// Renders key/value metadata rows strictly within the current inspector width
/// (truncating long paths with full-text hover tooltips) so opening Details
/// keeps the exact same compact width as the Layers tab.
fn render_details_rows(ui: &mut Ui, rows: &[MetaRow], tokens: &theme::StudioTokens) {
    let total_w = ui.available_width().max(120.0);
    let label_w = (total_w * 0.40).clamp(76.0, 112.0);
    let value_w = (total_w - label_w - 8.0).max(60.0);
    for row in rows {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.add_sized(
                [label_w, 18.0],
                egui::Label::new(RichText::new(row.label).size(11.5).color(tokens.text_muted))
                    .truncate(),
            );
            ui.add_sized(
                [value_w, 18.0],
                egui::Label::new(
                    RichText::new(&row.value)
                        .size(11.5)
                        .color(tokens.text_primary),
                )
                .truncate(),
            )
            .on_hover_text(&row.value);
        });
        ui.add_space(2.0);
    }
}

/// Centripetal Catmull-Rom spline interpolation (alpha = 0.5).
/// Passes strictly through drawn control points with zero corner-cutting or
/// overshoot on tight Japanese handwriting and variable-speed pen-tablet strokes.
fn smooth_stroke_positions(raw: &[Pos2]) -> Vec<Pos2> {
    if raw.len() < 3 {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(raw.len() * 4);
    out.push(raw[0]);
    let dt = |a: Pos2, b: Pos2| -> f32 { a.distance(b).sqrt().max(1e-4) };
    let lerp_pt = |a: Pos2, b: Pos2, ta: f32, tb: f32, t: f32| -> Pos2 {
        let denom = (tb - ta).max(1e-5);
        let w1 = (tb - t) / denom;
        let w2 = (t - ta) / denom;
        Pos2::new(w1 * a.x + w2 * b.x, w1 * a.y + w2 * b.y)
    };
    for i in 0..raw.len() - 1 {
        let p0 = if i == 0 {
            Pos2::new(2.0 * raw[0].x - raw[1].x, 2.0 * raw[0].y - raw[1].y)
        } else {
            raw[i - 1]
        };
        let p1 = raw[i];
        let p2 = raw[i + 1];
        let p3 = if i + 2 >= raw.len() {
            let last = raw[raw.len() - 1];
            let prev = raw[raw.len() - 2];
            Pos2::new(2.0 * last.x - prev.x, 2.0 * last.y - prev.y)
        } else {
            raw[i + 2]
        };
        let chord = p1.distance(p2);
        if chord < 0.25 {
            out.push(p2);
            continue;
        }
        let steps = ((chord / 3.0).ceil() as usize).clamp(2, 10);
        let t0 = 0.0_f32;
        let t1 = t0 + dt(p0, p1);
        let t2 = t1 + dt(p1, p2);
        let t3 = t2 + dt(p2, p3);
        for step in 1..=steps {
            let t = t1 + (t2 - t1) * (step as f32 / steps as f32);
            let a1 = lerp_pt(p0, p1, t0, t1, t);
            let a2 = lerp_pt(p1, p2, t1, t2, t);
            let a3 = lerp_pt(p2, p3, t2, t3, t);
            let b1 = lerp_pt(a1, a2, t0, t2, t);
            let b2 = lerp_pt(a2, a3, t1, t3, t);
            out.push(lerp_pt(b1, b2, t1, t2, t));
        }
    }
    out
}

/// Screen-space eraser brush radius derived from the stroke width slider.
pub fn eraser_radius_screen(image_rect: Rect, stroke_width: f32) -> f32 {
    let scale = annotation_display_scale(image_rect);
    (stroke_width * 2.4 * scale).clamp(8.0, 72.0)
}

/// Draws a dual-contrast circular brush/eraser cursor at `pos` while hovering
/// over the canvas with Pen or Eraser active.
pub fn draw_annotation_cursor(
    painter: &Painter,
    image_rect: Rect,
    pos: Pos2,
    session: &AnnotationSessionState,
) {
    if !image_rect.contains(pos) {
        return;
    }
    let painter = painter.with_clip_rect(image_rect);
    match session.active_tool {
        ActiveAnnotationTool::Pen => {
            let scale = annotation_display_scale(image_rect);
            let radius = ((session.style.stroke_width * scale).max(1.0) * 0.5).max(2.5);
            painter.circle_stroke(
                pos,
                radius + 0.75,
                Stroke::new(1.25_f32, Color32::from_rgba_unmultiplied(0, 0, 0, 170)),
            );
            painter.circle_stroke(
                pos,
                radius,
                Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 230)),
            );
        }
        ActiveAnnotationTool::Eraser => {
            let radius = eraser_radius_screen(image_rect, session.style.stroke_width);
            painter.circle_filled(
                pos,
                radius,
                Color32::from_rgba_unmultiplied(255, 255, 255, 22),
            );
            painter.circle_stroke(
                pos,
                radius + 0.75,
                Stroke::new(1.25_f32, Color32::from_rgba_unmultiplied(0, 0, 0, 185)),
            );
            painter.circle_stroke(
                pos,
                radius,
                Stroke::new(1.1_f32, Color32::from_rgba_unmultiplied(255, 255, 255, 240)),
            );
        }
        ActiveAnnotationTool::Text | ActiveAnnotationTool::None => {}
    }
}

/// Display scale factor tied to the rendered media's long edge (1000 px basis)
/// so pen widths and text sizes stay proportionally identical between windowed,
/// fullscreen, and zoomed views.
pub fn annotation_display_scale(image_rect: Rect) -> f32 {
    (image_rect.width().max(image_rect.height()) / 1000.0).max(0.1)
}

/// Computes the screen-space bounding rectangle of a text annotation item for
/// consistent hit-testing, selection frames, and overlay placement.
pub fn text_item_screen_rect(
    painter: &Painter,
    image_rect: Rect,
    position: [f32; 2],
    text: &str,
    font_size: Option<f32>,
) -> Rect {
    let scale = annotation_display_scale(image_rect);
    let screen_size = (font_size.unwrap_or(24.0) * scale).clamp(6.0, 240.0);
    let origin = normalized_to_pos(image_rect, position);
    let galley = painter.layout_no_wrap(
        text.to_owned(),
        FontId::proportional(screen_size),
        Color32::WHITE,
    );
    let size = egui::vec2(galley.size().x.max(24.0), galley.size().y.max(screen_size));
    Rect::from_min_size(origin, size)
}

fn draw_polyline(
    painter: &Painter,
    points: &[[f32; 2]],
    live_tip: Option<[f32; 2]>,
    rect: Rect,
    style: &AnnotationStyle,
) {
    let mut raw: Vec<Pos2> = points
        .iter()
        .map(|point| normalized_to_pos(rect, *point))
        .collect();
    if let Some(tip) = live_tip {
        let tip_pos = normalized_to_pos(rect, tip);
        if raw
            .last()
            .is_none_or(|last| last.distance_sq(tip_pos) >= 0.25)
        {
            raw.push(tip_pos);
        }
    }
    let color = egui_color(style.color);
    let scale = annotation_display_scale(rect);
    let width = (style.stroke_width * scale).max(0.5);
    let paint_pass = |w: f32, col: Color32, smoothed: Option<&Vec<Pos2>>| {
        let r = w * 0.5;
        if let Some(pts) = smoothed {
            if let Some(first) = pts.first() {
                painter.circle_filled(*first, r, col);
            }
            if let Some(last) = pts.last() {
                painter.circle_filled(*last, r, col);
            }
            painter.add(egui::Shape::line(pts.clone(), Stroke::new(w, col)));
        } else if let Some(first) = raw.first() {
            painter.circle_filled(*first, r, col);
        }
    };
    let smoothed = (raw.len() >= 2).then(|| smooth_stroke_positions(&raw));
    if style.outline {
        let outline_w = width + (2.5 * scale).max(2.0);
        paint_pass(
            outline_w,
            egui_color(style.outline_color()),
            smoothed.as_ref(),
        );
    }
    paint_pass(width, color, smoothed.as_ref());
}

/// Draws the annotations recorded for `frame_index` plus the in-progress
/// pen stroke, clipped to `image_rect`. Called on the UI thread with the
/// painter only — no I/O.
pub fn draw_annotations_overlay(
    painter: &Painter,
    image_rect: Rect,
    session: &AnnotationSessionState,
    frame_index: u64,
    hidden_item_index: Option<usize>,
    selected_item_index: Option<usize>,
    live_tip: Option<[f32; 2]>,
) {
    if image_rect.width() <= 0.0 || image_rect.height() <= 0.0 {
        return;
    }
    let scale = annotation_display_scale(image_rect);
    let painter = painter.with_clip_rect(image_rect);
    for (idx, item) in session.doc.items.iter().enumerate() {
        if frame_index < item.start || frame_index > item.end {
            continue;
        }
        if hidden_item_index == Some(idx) {
            continue;
        }
        let style = AnnotationStyle::from_item(item);
        match &item.kind {
            AnnotationKind::Stroke { points } => {
                draw_polyline(&painter, points, None, image_rect, &style);
            }
            AnnotationKind::Text {
                position,
                text,
                font_size,
            } => {
                let screen_size = (font_size.unwrap_or(24.0) * scale).clamp(6.0, 240.0);
                let base_pos = normalized_to_pos(image_rect, *position);
                let font_id = FontId::proportional(screen_size);
                if style.outline {
                    let d = (screen_size * 0.075).clamp(1.2, 3.2);
                    let d_diag = d * 0.72;
                    let outline_col = egui_color(style.outline_color());
                    for (ox, oy) in [
                        (-d, 0.0),
                        (d, 0.0),
                        (0.0, -d),
                        (0.0, d),
                        (-d_diag, -d_diag),
                        (d_diag, -d_diag),
                        (-d_diag, d_diag),
                        (d_diag, d_diag),
                    ] {
                        painter.text(
                            egui::pos2(base_pos.x + ox, base_pos.y + oy),
                            Align2::LEFT_TOP,
                            text.as_str(),
                            font_id.clone(),
                            outline_col,
                        );
                    }
                }
                painter.text(
                    base_pos,
                    Align2::LEFT_TOP,
                    text.as_str(),
                    font_id,
                    egui_color(style.color),
                );
                if selected_item_index == Some(idx) {
                    let text_rect =
                        text_item_screen_rect(&painter, image_rect, *position, text, *font_size)
                            .expand(6.0);
                    let accent = Color32::from_rgb(79, 140, 255);
                    painter.rect_stroke(
                        text_rect,
                        egui::CornerRadius::same(2),
                        Stroke::new(1.25_f32, accent),
                        egui::StrokeKind::Outside,
                    );
                    for corner in [
                        text_rect.left_top(),
                        text_rect.right_top(),
                        text_rect.left_bottom(),
                        text_rect.right_bottom(),
                    ] {
                        let handle = Rect::from_center_size(corner, egui::vec2(7.0, 7.0));
                        painter.rect_filled(handle, egui::CornerRadius::same(1), Color32::WHITE);
                        painter.rect_stroke(
                            handle,
                            egui::CornerRadius::same(1),
                            Stroke::new(1.25_f32, accent),
                            egui::StrokeKind::Outside,
                        );
                    }
                }
            }
        }
    }
    if !session.pending_stroke.is_empty() {
        draw_polyline(
            &painter,
            &session.pending_stroke,
            live_tip,
            image_rect,
            &session.style,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swatches_are_exactly_the_five_specified_colors() {
        assert_eq!(
            ANNOTATION_COLORS,
            [
                [255, 48, 48, 255],
                [56, 152, 255, 255],
                [48, 209, 88, 255],
                [255, 255, 255, 255],
                [24, 24, 24, 255],
            ]
        );
    }

    #[test]
    fn blend_mode_abbreviations_cover_every_variant() {
        assert_eq!(blend_mode_abbr(PsdBlendMode::Normal), "Nrm");
        assert_eq!(blend_mode_abbr(PsdBlendMode::PassThrough), "Pass");
        assert_eq!(blend_mode_abbr(PsdBlendMode::Multiply), "Mul");
        assert_eq!(blend_mode_abbr(PsdBlendMode::Screen), "Scr");
        assert_eq!(blend_mode_abbr(PsdBlendMode::Overlay), "Ovl");
        assert_eq!(blend_mode_abbr(PsdBlendMode::Darken), "Drk");
        assert_eq!(blend_mode_abbr(PsdBlendMode::Lighten), "Lgt");
        assert_eq!(blend_mode_abbr(PsdBlendMode::ColorDodge), "Ddg");
        assert_eq!(blend_mode_abbr(PsdBlendMode::ColorBurn), "Brn");
        assert_eq!(blend_mode_abbr(PsdBlendMode::LinearDodge), "Ldg");
    }

    #[test]
    fn stroke_width_clamps_and_rejects_non_finite() {
        assert_eq!(clamp_stroke_width(0.1), STROKE_WIDTH_MIN);
        assert_eq!(clamp_stroke_width(0.5), 0.5);
        assert_eq!(clamp_stroke_width(30.0), 24.0);
        assert_eq!(clamp_stroke_width(7.5), 7.5);
        assert_eq!(clamp_stroke_width(f32::NAN), 3.0);
        assert_eq!(clamp_stroke_width(f32::INFINITY), 3.0);
        let default_t = stroke_width_to_slider_t(3.0);
        assert!((default_t - (1.0 / 3.0)).abs() < 0.02);
        assert!((slider_t_to_stroke_width(default_t) - 3.0).abs() < 1e-4);
    }

    #[test]
    fn normalized_to_pos_maps_and_clamps() {
        let rect = Rect::from_min_size(Pos2::new(10.0, 20.0), egui::vec2(100.0, 200.0));
        assert_eq!(normalized_to_pos(rect, [0.0, 0.0]), Pos2::new(10.0, 20.0));
        assert_eq!(normalized_to_pos(rect, [1.0, 1.0]), Pos2::new(110.0, 220.0));
        assert_eq!(normalized_to_pos(rect, [0.5, 0.25]), Pos2::new(60.0, 70.0));
        assert_eq!(normalized_to_pos(rect, [2.0, -1.0]), Pos2::new(110.0, 20.0));
        assert_eq!(
            normalized_to_pos(rect, [f32::NAN, f32::INFINITY]),
            Pos2::new(10.0, 20.0)
        );
    }

    #[test]
    fn video_panel_actions_carry_their_payloads() {
        assert_eq!(
            VideoPanelAction::SeekFrame(42),
            VideoPanelAction::SeekFrame(42)
        );
        assert_eq!(
            VideoPanelAction::ScrubEnded(7),
            VideoPanelAction::ScrubEnded(7)
        );
        assert_eq!(
            VideoPanelAction::SetSpeed(1.5),
            VideoPanelAction::SetSpeed(1.5)
        );
        assert_eq!(
            VideoPanelAction::SetVolume(0.5),
            VideoPanelAction::SetVolume(0.5)
        );
        assert_ne!(
            VideoPanelAction::SeekFrame(1),
            VideoPanelAction::SeekFrame(2)
        );
        assert_ne!(VideoPanelAction::StepBack, VideoPanelAction::StepForward);
    }

    #[test]
    fn speed_labels_cover_all_presets() {
        assert_eq!(speed_label(0.25), "0.25x");
        assert_eq!(speed_label(0.5), "0.50x");
        assert_eq!(speed_label(1.0), "1.00x");
        assert_eq!(speed_label(1.5), "1.50x");
        assert_eq!(speed_label(2.0), "2.00x");
        assert_eq!(speed_label(4.0), "4.00x");
        for preset in SPEED_PRESETS {
            assert!(!speed_label(*preset).is_empty());
        }
    }

    #[test]
    fn overlay_frame_filtering_shows_only_requested_frame() {
        // Mirrors what draw_annotations_overlay does: it draws
        // doc.items_for_frame(frame_index), so items recorded for other
        // frames must not appear.
        let mut state = AnnotationSessionState::new();
        state.push_stroke_point([0.1, 0.2]);
        state.push_stroke_point([0.9, 0.8]);
        assert!(state.finish_stroke(0).unwrap());
        state.push_stroke_point([0.1, 0.2]);
        state.push_stroke_point([0.9, 0.8]);
        assert!(state.finish_stroke(2).unwrap());
        assert_eq!(state.doc.items_for_frame(0).len(), 1);
        assert_eq!(state.doc.items_for_frame(1).len(), 0);
        assert_eq!(state.doc.items_for_frame(2).len(), 1);
    }

    #[test]
    fn action_variants_carry_their_payloads() {
        let action = AnnotationPanelAction::SetStrokeWidth(12.0);
        assert_eq!(action, AnnotationPanelAction::SetStrokeWidth(12.0));
        let layer = LayerPanelAction::SetOpacity {
            layer_index: 3,
            opacity: 128,
        };
        assert_eq!(
            layer,
            LayerPanelAction::SetOpacity {
                layer_index: 3,
                opacity: 128
            }
        );
        assert_eq!(
            LayerPanelAction::SelectLayer(5),
            LayerPanelAction::SelectLayer(5)
        );
        assert_ne!(
            LayerPanelAction::SelectLayer(4),
            LayerPanelAction::SelectLayer(5)
        );
        assert_eq!(
            LayerPanelAction::ResetToOriginal,
            LayerPanelAction::ResetToOriginal
        );
        assert_ne!(
            LayerPanelAction::ResetToOriginal,
            LayerPanelAction::SelectLayer(0)
        );
    }

    #[test]
    fn layer_row_geometry_matches_blueprint() {
        assert_eq!(LAYER_ROW_HEIGHT, 28.0);
        assert_eq!(FLOATING_BAR_OFFSET, -14.0);
        assert_eq!(theme::StudioTokens::INSPECTOR_WIDTH, 256.0);
        assert_eq!(theme::StudioTokens::CONTROL_RADIUS, 8);
    }

    #[test]
    fn details_data_defaults_to_empty_sections() {
        let data = DetailsData {
            video_rows: Vec::new(),
            loading_video: false,
            image_rows: Vec::new(),
            no_image_text: crate::i18n::JA.no_image_loaded.to_owned(),
        };
        assert!(data.video_rows.is_empty());
        assert!(data.image_rows.is_empty());
        assert!(!data.no_image_text.is_empty());
    }
}
