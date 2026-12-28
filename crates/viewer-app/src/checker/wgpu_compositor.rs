#![forbid(unsafe_code)]

//! Virtual-canvas non-stretching multi-layer `wgpu` compositor for Anime Checker.
//!
//! - Every layer is positioned on a virtual canvas in 1:1 pixel units using
//!   [`AnchorMode`] (`Center` / `TopCenter` / `TopLeft`) and its 2D affine matrix
//!   [`LayerTransform`] — oversized A-size BGs or guide sheets never stretch.
//! - Supports `BlendMode::Alpha` (TP), `BlendMode::Multiply` (LO/Genga), and
//!   `BlendMode::LumaKeyWhite` in WGSL, plus horizontal flip, overscan visibility,
//!   and camera 100% frame guide overlay.
//! - Maintains a bounded GPU texture LRU cache that safely drops evicted and
//!   cleared textures without calling [`wgpu::Texture::destroy`] synchronously,
//!   ensuring in-flight command buffers always finish cleanly on `wgpu 25`.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};

use anime_checker::{AnchorMode, BlendMode, LayerTransform};
use eframe::egui::{self, Color32, Pos2, Rect, Stroke, TextureHandle};
use eframe::egui_wgpu::{
    Callback, CallbackResources, CallbackTrait, RenderState, ScreenDescriptor,
};
use eframe::wgpu;
use viewer_core::config::TransparentBgMode;
use viewer_core::media::PixelBuffer;

/// Dynamic uniform slot stride (256 bytes satisfies DX12/Vulkan/Metal/GLES alignment).
const UNIFORM_STRIDE: usize = 256;
/// Maximum simultaneous composited layers rendered in one pass.
const MAX_LAYERS_PER_FRAME: usize = 64;
/// Default GPU texture LRU budget (128 MiB) when no explicit budget is passed.
const DEFAULT_GPU_LRU_BYTES: usize = 128 * 1024 * 1024;

/// Neutral ink tint (`strength = 0.0`, no color shift).
pub const NO_TINT: [f32; 4] = [1.0, 1.0, 1.0, 0.0];

const CHECKER_LAYER_SHADER_WGSL: &str = r#"
struct LayerUniforms {
    // NDC corner positions inside the callback viewport:
    // p0_p1 = (tl.x, tl.y, tr.x, tr.y)
    // p2_p3 = (bl.x, bl.y, br.x, br.y)
    p0_p1: vec4<f32>,
    p2_p3: vec4<f32>,
    // params = (opacity, target_is_srgb, blend_mode_id, 0.0)
    // blend_mode_id: 0 = Alpha, 1 = Multiply, 2 = LumaKeyWhite, 3 = PureWhiteKey
    params: vec4<f32>,
    // tint = (r, g, b, strength) in sRGB; strength == 0.0 leaves pixels untouched.
    tint: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: LayerUniforms;
@group(1) @binding(0) var layer_tex: texture_2d<f32>;
@group(1) @binding(1) var lin_sampler: sampler;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    let p0 = u.p0_p1.xy;
    let p1 = u.p0_p1.zw;
    let p2 = u.p2_p3.xy;
    let p3 = u.p2_p3.zw;

    var positions = array<vec2<f32>, 6>(p0, p1, p2, p2, p1, p3);
    var uvs = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );

    var out: VertexOut;
    out.position = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = uvs[idx];
    return out;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let cutoff = c < vec3<f32>(0.04045);
    let lower = c / vec3<f32>(12.92);
    let higher = pow((c + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

fn encode_color(rgb: vec3<f32>, target_is_srgb: bool) -> vec3<f32> {
    if target_is_srgb {
        return srgb_to_linear(clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0)));
    }
    return clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
}

@fragment
fn fs_alpha(in: VertexOut) -> @location(0) vec4<f32> {
    let s = textureSample(layer_tex, lin_sampler, in.uv);
    let alpha = clamp(s.a * u.params.x, 0.0, 1.0);
    let tinted = mix(s.rgb, u.tint.rgb, clamp(u.tint.w * 0.7, 0.0, 1.0));
    let rgb = encode_color(tinted, u.params.y > 0.5);
    return vec4<f32>(rgb, alpha);
}

@fragment
fn fs_multiply(in: VertexOut) -> @location(0) vec4<f32> {
    let s = textureSample(layer_tex, lin_sampler, in.uv);
    let eff_alpha = clamp(s.a * u.params.x, 0.0, 1.0);
    let luma = dot(s.rgb, vec3<f32>(0.299, 0.587, 0.114));
    let ink = clamp(1.0 - luma, 0.0, 1.0);
    let tinted = mix(s.rgb, mix(vec3<f32>(1.0), u.tint.rgb, ink), clamp(u.tint.w, 0.0, 1.0));
    // Blend towards white (1.0) according to effective alpha so transparent areas
    // leave the underlying destination untouched under hardware dst * src multiply.
    let factor_srgb = mix(vec3<f32>(1.0), tinted, eff_alpha);
    let factor = encode_color(factor_srgb, u.params.y > 0.5);
    return vec4<f32>(factor, 1.0);
}

@fragment
fn fs_luma_key_white(in: VertexOut) -> @location(0) vec4<f32> {
    let s = textureSample(layer_tex, lin_sampler, in.uv);
    let luma = dot(s.rgb, vec3<f32>(0.299, 0.587, 0.114));
    let ink_alpha = clamp((1.0 - luma) * 1.15, 0.0, 1.0);
    let alpha = clamp(ink_alpha * s.a * u.params.x, 0.0, 1.0);
    let ink = clamp(1.0 - luma, 0.0, 1.0);
    let tinted = mix(s.rgb, mix(vec3<f32>(1.0), u.tint.rgb, ink), clamp(u.tint.w, 0.0, 1.0));
    let rgb = encode_color(tinted, u.params.y > 0.5);
    return vec4<f32>(rgb, alpha);
}

@fragment
fn fs_pure_white_key(in: VertexOut) -> @location(0) vec4<f32> {
    let s = textureSample(layer_tex, lin_sampler, in.uv);
    // Knock out ONLY exact pure white RGB(255, 255, 255) (254/255 = 0.99608 stays opaque).
    let is_pure_white = s.r >= 0.998 && s.g >= 0.998 && s.b >= 0.998;
    let alpha = select(clamp(s.a * u.params.x, 0.0, 1.0), 0.0, is_pure_white);
    let tinted = mix(s.rgb, u.tint.rgb, clamp(u.tint.w * 0.7, 0.0, 1.0));
    let rgb = encode_color(tinted, u.params.y > 0.5);
    return vec4<f32>(rgb, alpha);
}
"#;

/// Aspect-ratio lock applied while dragging a camera frame rectangle on anime paper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FrameAspectLock {
    Free,
    #[default]
    Ratio16x9,
    Ratio4x3,
}

impl FrameAspectLock {
    pub fn ratio(self) -> Option<f32> {
        match self {
            Self::Free => None,
            Self::Ratio16x9 => Some(16.0 / 9.0),
            Self::Ratio4x3 => Some(4.0 / 3.0),
        }
    }
}

/// View parameters for the checker virtual canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckerCanvasView {
    /// Reference virtual canvas dimensions in pixels (e.g. standard cel or 1920×1080).
    pub canvas_size: [f32; 2],
    pub zoom: f32,
    pub pan: [f32; 2],
    pub fit_to_window: bool,
    pub flip_h: bool,
    pub show_camera_guide: bool,
    pub bg_mode: TransparentBgMode,
    /// Optional user-selected camera 100% frame in virtual-canvas pixel coordinates
    /// `[x0, y0, x1, y1]`. `None` uses the full virtual canvas `[0, 0, canvas_w, canvas_h]`.
    pub camera_frame_rect: Option<[f32; 4]>,
    /// Aspect-ratio constraint while dragging a new camera frame rectangle.
    pub frame_aspect_lock: FrameAspectLock,
    /// Draws a semi-transparent dark mask outside `camera_frame_rect` so overscan remains legible.
    pub show_overscan_mask: bool,
    /// Opacity multiplier (`0.0..=1.0`, default `0.55`) applied to both the overscan
    /// mask and camera 100% / 90% frame guides.
    pub frame_overlay_opacity: f32,
}

impl Default for CheckerCanvasView {
    fn default() -> Self {
        Self {
            canvas_size: [1920.0, 1080.0],
            zoom: 1.0,
            pan: [0.0, 0.0],
            fit_to_window: true,
            flip_h: false,
            show_camera_guide: true,
            bg_mode: TransparentBgMode::White,
            camera_frame_rect: None,
            frame_aspect_lock: FrameAspectLock::Ratio16x9,
            show_overscan_mask: true,
            frame_overlay_opacity: 0.55,
        }
    }
}

/// One resolved layer scheduled for compositing on the virtual canvas.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckerLayerDraw {
    pub path: PathBuf,
    pub layer_size: [f32; 2],
    pub blend_mode: BlendMode,
    pub opacity: f32,
    /// Optional ink tint `[r, g, b, strength]` in sRGB (`strength == 0.0` disables tinting).
    pub tint: [f32; 4],
    pub transform: LayerTransform,
    pub anchor: AnchorMode,
}

/// Computes the display scale (logical points per virtual-canvas pixel).
pub fn compute_effective_scale(
    viewport_size: [f32; 2],
    canvas_size: [f32; 2],
    zoom: f32,
    fit_to_window: bool,
) -> f32 {
    let vw = viewport_size[0].max(1.0);
    let vh = viewport_size[1].max(1.0);
    let cw = canvas_size[0].max(1.0);
    let ch = canvas_size[1].max(1.0);
    if fit_to_window {
        let margin = 0.92;
        ((vw * margin) / cw).min((vh * margin) / ch).max(0.01)
    } else {
        zoom.clamp(0.05, 32.0)
    }
}

/// Returns the screen-space rectangle of the camera 100% virtual canvas frame.
pub fn canvas_screen_rect(
    viewport: Rect,
    canvas_size: [f32; 2],
    zoom: f32,
    pan: [f32; 2],
    fit_to_window: bool,
) -> Rect {
    let scale = compute_effective_scale(
        [viewport.width(), viewport.height()],
        canvas_size,
        zoom,
        fit_to_window,
    );
    let draw_w = canvas_size[0].max(1.0) * scale;
    let draw_h = canvas_size[1].max(1.0) * scale;
    let center = viewport.center() + egui::vec2(pan[0], pan[1]);
    Rect::from_center_size(center, egui::vec2(draw_w, draw_h))
}

/// Converts a screen-space pointer position back to virtual-canvas pixel coordinates,
/// accurately accounting for zoom, pan, and horizontal flip.
pub fn screen_to_canvas_point(
    viewport: Rect,
    view: &CheckerCanvasView,
    screen_pos: Pos2,
) -> [f32; 2] {
    let canvas_rect = canvas_screen_rect(
        viewport,
        view.canvas_size,
        view.zoom,
        view.pan,
        view.fit_to_window,
    );
    let scale = (canvas_rect.width() / view.canvas_size[0].max(1.0)).max(1e-4);
    let mut cx = (screen_pos.x - canvas_rect.min.x) / scale;
    let cy = (screen_pos.y - canvas_rect.min.y) / scale;
    if view.flip_h {
        cx = view.canvas_size[0] - cx;
    }
    [cx, cy]
}

/// Computes a normalized virtual-canvas camera frame `[x0, y0, x1, y1]` from drag
/// endpoints `start` and `current`, enforcing [`FrameAspectLock`] when active.
pub fn compute_drag_frame_rect(
    start: [f32; 2],
    current: [f32; 2],
    aspect: FrameAspectLock,
) -> [f32; 4] {
    let dx = current[0] - start[0];
    let dy = current[1] - start[1];
    let (end_x, end_y) = match aspect.ratio() {
        None => (current[0], current[1]),
        Some(ratio) => {
            let sx = if dx >= 0.0 { 1.0 } else { -1.0 };
            let sy = if dy >= 0.0 { 1.0 } else { -1.0 };
            let mut w = dx.abs();
            let mut h = dy.abs();
            if w / ratio >= h {
                h = w / ratio;
            } else {
                w = h * ratio;
            }
            (start[0] + sx * w, start[1] + sy * h)
        }
    };
    [
        start[0].min(end_x),
        start[1].min(end_y),
        start[0].max(end_x),
        start[1].max(end_y),
    ]
}

/// Projects a virtual-canvas camera frame rectangle `[x0, y0, x1, y1]` into screen-space,
/// tracking zoom, pan, and horizontal flip.
pub fn camera_frame_screen_rect(
    viewport: Rect,
    view: &CheckerCanvasView,
    override_rect: Option<[f32; 4]>,
) -> Rect {
    let canvas_rect = canvas_screen_rect(
        viewport,
        view.canvas_size,
        view.zoom,
        view.pan,
        view.fit_to_window,
    );
    let scale = canvas_rect.width() / view.canvas_size[0].max(1.0);
    let cw = view.canvas_size[0];
    let [x0, y0, x1, y1] = override_rect.or(view.camera_frame_rect).unwrap_or([
        0.0,
        0.0,
        view.canvas_size[0],
        view.canvas_size[1],
    ]);

    let (fx0, fx1) = if view.flip_h {
        let a = cw - x0;
        let b = cw - x1;
        (a.min(b), a.max(b))
    } else {
        (x0.min(x1), x0.max(x1))
    };
    let (fy0, fy1) = (y0.min(y1), y0.max(y1));

    Rect::from_min_max(
        Pos2::new(
            canvas_rect.min.x + fx0 * scale,
            canvas_rect.min.y + fy0 * scale,
        ),
        Pos2::new(
            canvas_rect.min.x + fx1 * scale,
            canvas_rect.min.y + fy1 * scale,
        ),
    )
}

/// Pure wrapper computing the non-stretching 2D affine matrix `[a, b, tx, c, d, ty]`
/// placing `layer_size` onto `canvas_size` according to `anchor` and `transform`.
pub fn layer_canvas_affine(
    canvas_size: [f32; 2],
    layer_size: [f32; 2],
    anchor: AnchorMode,
    transform: &LayerTransform,
) -> [f32; 6] {
    transform.affine_2d(canvas_size, layer_size, anchor)
}

/// Projects the 4 corners `(TL, TR, BL, BR)` of `layer` into screen-space `Pos2`
/// coordinates without stretching differing paper sizes, applying optional horizontal flip.
/// Also returns the virtual-canvas 2D affine matrix `[a, b, tx, c, d, ty]`.
pub fn layer_screen_quad(
    viewport: Rect,
    view: &CheckerCanvasView,
    layer: &CheckerLayerDraw,
) -> ([Pos2; 4], [f32; 6]) {
    let canvas_rect = canvas_screen_rect(
        viewport,
        view.canvas_size,
        view.zoom,
        view.pan,
        view.fit_to_window,
    );
    let scale = canvas_rect.width() / view.canvas_size[0].max(1.0);
    let affine = layer_canvas_affine(
        view.canvas_size,
        layer.layer_size,
        layer.anchor,
        &layer.transform,
    );
    let [a, b, tx, c, d, ty] = affine;
    let [lw, lh] = layer.layer_size;
    let cw = view.canvas_size[0];

    let local_corners = [[0.0, 0.0], [lw, 0.0], [0.0, lh], [lw, lh]];
    let mut out = [Pos2::ZERO; 4];
    for (i, [lx, ly]) in local_corners.into_iter().enumerate() {
        let mut cx = a * lx + b * ly + tx;
        let cy = c * lx + d * ly + ty;
        if view.flip_h {
            cx = cw - cx;
        }
        out[i] = Pos2::new(
            canvas_rect.min.x + cx * scale,
            canvas_rect.min.y + cy * scale,
        );
    }
    (out, affine)
}

struct GpuTextureEntry {
    _texture: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
    byte_size: usize,
    last_touch: u64,
}

/// Resident `wgpu` pipelines and bounded LRU texture cache for Anime Checker compositing.
pub struct CheckerWgpuResources {
    alpha_pipeline: wgpu::RenderPipeline,
    multiply_pipeline: wgpu::RenderPipeline,
    luma_key_pipeline: wgpu::RenderPipeline,
    pure_white_key_pipeline: wgpu::RenderPipeline,
    texture_bgl: wgpu::BindGroupLayout,
    uniform_buffer: wgpu::Buffer,
    uniform_bg: wgpu::BindGroup,
    linear_sampler: wgpu::Sampler,
    target_is_srgb: bool,
    max_texture_dim: u32,
    textures: HashMap<PathBuf, GpuTextureEntry>,
    total_bytes: usize,
    max_bytes: usize,
    tick: u64,
}

impl CheckerWgpuResources {
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat, max_bytes: usize) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("stanish-checker-layer-shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(CHECKER_LAYER_SHADER_WGSL)),
        });

        let uniform_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stanish-checker-uniform-bgl"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: true,
                    min_binding_size: NonZeroU64::new(64),
                },
                count: None,
            }],
        });

        let texture_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stanish-checker-tex-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });

        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("stanish-checker-pipeline-layout"),
            bind_group_layouts: &[&uniform_bgl, &texture_bgl],
            push_constant_ranges: &[],
        });

        let make_pipeline =
            |label: &str, entry_point: &str, blend: wgpu::BlendState| -> wgpu::RenderPipeline {
                device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                    label: Some(label),
                    layout: Some(&pipeline_layout),
                    vertex: wgpu::VertexState {
                        module: &shader,
                        entry_point: Some("vs_main"),
                        buffers: &[],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    },
                    fragment: Some(wgpu::FragmentState {
                        module: &shader,
                        entry_point: Some(entry_point),
                        targets: &[Some(wgpu::ColorTargetState {
                            format: target_format,
                            blend: Some(blend),
                            write_mask: wgpu::ColorWrites::ALL,
                        })],
                        compilation_options: wgpu::PipelineCompilationOptions::default(),
                    }),
                    primitive: wgpu::PrimitiveState {
                        topology: wgpu::PrimitiveTopology::TriangleList,
                        ..Default::default()
                    },
                    depth_stencil: None,
                    multisample: wgpu::MultisampleState::default(),
                    multiview: None,
                    cache: None,
                })
            };

        let alpha_pipeline = make_pipeline(
            "stanish-checker-alpha-pipeline",
            "fs_alpha",
            wgpu::BlendState::ALPHA_BLENDING,
        );

        let multiply_blend = wgpu::BlendState {
            color: wgpu::BlendComponent {
                src_factor: wgpu::BlendFactor::Zero,
                dst_factor: wgpu::BlendFactor::Src,
                operation: wgpu::BlendOperation::Add,
            },
            alpha: wgpu::BlendComponent::OVER,
        };
        let multiply_pipeline = make_pipeline(
            "stanish-checker-multiply-pipeline",
            "fs_multiply",
            multiply_blend,
        );

        let luma_key_pipeline = make_pipeline(
            "stanish-checker-luma-key-pipeline",
            "fs_luma_key_white",
            wgpu::BlendState::ALPHA_BLENDING,
        );

        let pure_white_key_pipeline = make_pipeline(
            "stanish-checker-pure-white-key-pipeline",
            "fs_pure_white_key",
            wgpu::BlendState::ALPHA_BLENDING,
        );

        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stanish-checker-uniform-buf"),
            size: (UNIFORM_STRIDE * MAX_LAYERS_PER_FRAME) as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let uniform_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stanish-checker-uniform-bg"),
            layout: &uniform_bgl,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &uniform_buffer,
                    offset: 0,
                    size: NonZeroU64::new(64),
                }),
            }],
        });

        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("stanish-checker-linear-sampler"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });

        Self {
            alpha_pipeline,
            multiply_pipeline,
            luma_key_pipeline,
            pure_white_key_pipeline,
            texture_bgl,
            uniform_buffer,
            uniform_bg,
            linear_sampler,
            target_is_srgb: target_format.is_srgb(),
            max_texture_dim: device.limits().max_texture_dimension_2d,
            textures: HashMap::new(),
            total_bytes: 0,
            max_bytes: max_bytes.max(1),
            tick: 0,
        }
    }

    fn upload_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        path: PathBuf,
        buffer: &PixelBuffer,
        active_paths: &HashSet<PathBuf>,
    ) -> bool {
        let (w, h) = (buffer.width, buffer.height);
        if w == 0 || h == 0 || w > self.max_texture_dim || h > self.max_texture_dim {
            return false;
        }
        let byte_size = buffer.rgba8.len();
        if let Some(existing) = self.textures.get_mut(&path) {
            if existing.width == w && existing.height == h {
                self.tick = self.tick.wrapping_add(1);
                existing.last_touch = self.tick;
                return true;
            }
        }
        if let Some(old) = self.textures.remove(&path) {
            self.total_bytes = self.total_bytes.saturating_sub(old.byte_size);
            // Drop without synchronous `texture.destroy()` so any in-flight
            // `Queue::submit` referencing the old texture finishes cleanly.
            drop(old);
        }

        // Evict LRU entries not referenced by the active frame before creating the
        // new texture. Never evict `active_paths` even if the current frame temporarily
        // exceeds `max_bytes`, and never invoke `texture.destroy()` synchronously.
        while self.total_bytes.saturating_add(byte_size) > self.max_bytes {
            let Some(victim) = self
                .textures
                .iter()
                .filter(|(k, _)| !active_paths.contains(*k))
                .min_by_key(|(_, e)| e.last_touch)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.textures.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.byte_size);
                drop(removed);
            }
        }

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("stanish-checker-layer-rgba"),
            size: wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });

        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &buffer.rgba8,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * 4),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stanish-checker-layer-bg"),
            layout: &self.texture_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
            ],
        });

        self.tick = self.tick.wrapping_add(1);
        self.textures.insert(
            path,
            GpuTextureEntry {
                _texture: texture,
                bind_group,
                width: w,
                height: h,
                byte_size,
                last_touch: self.tick,
            },
        );
        self.total_bytes = self.total_bytes.saturating_add(byte_size);
        true
    }

    fn prepare_layers(&mut self, queue: &wgpu::Queue, layers: &[PreparedDrawLayer]) {
        let target_is_srgb = self.target_is_srgb;
        for (slot, layer) in layers.iter().take(MAX_LAYERS_PER_FRAME).enumerate() {
            if let Some(entry) = self.textures.get_mut(&layer.path) {
                self.tick = self.tick.wrapping_add(1);
                entry.last_touch = self.tick;
            }
            let uniform_bytes = pack_layer_uniforms(layer, target_is_srgb);
            queue.write_buffer(
                &self.uniform_buffer,
                (slot * UNIFORM_STRIDE) as u64,
                &uniform_bytes,
            );
        }
    }

    fn draw_layers(&self, render_pass: &mut wgpu::RenderPass<'_>, layers: &[PreparedDrawLayer]) {
        for (slot, layer) in layers.iter().take(MAX_LAYERS_PER_FRAME).enumerate() {
            let Some(entry) = self.textures.get(&layer.path) else {
                continue;
            };
            let pipeline = match layer.blend_mode {
                BlendMode::Alpha => &self.alpha_pipeline,
                BlendMode::Multiply => &self.multiply_pipeline,
                BlendMode::LumaKeyWhite => &self.luma_key_pipeline,
                BlendMode::PureWhiteKey => &self.pure_white_key_pipeline,
            };
            let dynamic_offset = (slot * UNIFORM_STRIDE) as u32;
            render_pass.set_pipeline(pipeline);
            render_pass.set_bind_group(0, &self.uniform_bg, &[dynamic_offset]);
            render_pass.set_bind_group(1, &entry.bind_group, &[]);
            render_pass.draw(0..6, 0..1);
        }
    }

    fn release_all(&mut self) {
        // Drop textures safely without calling `texture.destroy()` synchronously so
        // any pending command buffers finish cleanly before GPU memory reclamation.
        self.textures.clear();
        self.total_bytes = 0;
    }
}

/// Registers the Anime Checker `wgpu` compositor in `render_state` if not yet present.
pub fn init_checker_renderer(render_state: &RenderState, max_bytes: usize) {
    let mut renderer = render_state.renderer.write();
    if renderer
        .callback_resources
        .get::<CheckerWgpuResources>()
        .is_none()
    {
        let budget = if max_bytes == 0 {
            DEFAULT_GPU_LRU_BYTES
        } else {
            max_bytes.max(16 * 1024 * 1024)
        };
        let resources =
            CheckerWgpuResources::new(&render_state.device, render_state.target_format, budget);
        renderer.callback_resources.insert(resources);
    }
}

/// Uploads a decoded RGBA8 [`PixelBuffer`] into the GPU texture LRU cache while
/// protecting `active_paths` (all layers needed by the current frame) from eviction.
pub fn upload_checker_texture(
    render_state: &RenderState,
    path: PathBuf,
    buffer: &PixelBuffer,
    active_paths: &HashSet<PathBuf>,
) -> bool {
    init_checker_renderer(render_state, DEFAULT_GPU_LRU_BYTES);
    let mut renderer = render_state.renderer.write();
    if let Some(resources) = renderer
        .callback_resources
        .get_mut::<CheckerWgpuResources>()
    {
        return resources.upload_texture(
            &render_state.device,
            &render_state.queue,
            path,
            buffer,
            active_paths,
        );
    }
    false
}

/// Checks if a layer path is currently resident in the GPU texture LRU cache.
pub fn has_checker_gpu_texture(render_state: &RenderState, path: &Path) -> bool {
    let renderer = render_state.renderer.read();
    renderer
        .callback_resources
        .get::<CheckerWgpuResources>()
        .is_some_and(|res| res.textures.contains_key(path))
}

/// Safely drops all GPU textures owned by the Anime Checker compositor.
pub fn release_checker_gpu_resources(render_state: &RenderState) {
    let mut renderer = render_state.renderer.write();
    if let Some(resources) = renderer
        .callback_resources
        .get_mut::<CheckerWgpuResources>()
    {
        resources.release_all();
    }
    let _ = render_state.device.poll(wgpu::PollType::Poll);
}

#[derive(Clone)]
struct PreparedDrawLayer {
    path: PathBuf,
    ndc_corners: [[f32; 2]; 4],
    blend_mode: BlendMode,
    opacity: f32,
    tint: [f32; 4],
}

struct CheckerCompositeCallback {
    layers: Vec<PreparedDrawLayer>,
}

fn pack_layer_uniforms(layer: &PreparedDrawLayer, target_is_srgb: bool) -> [u8; 64] {
    let mode_id = match layer.blend_mode {
        BlendMode::Alpha => 0.0_f32,
        BlendMode::Multiply => 1.0_f32,
        BlendMode::LumaKeyWhite => 2.0_f32,
        BlendMode::PureWhiteKey => 3.0_f32,
    };
    let floats: [f32; 16] = [
        layer.ndc_corners[0][0],
        layer.ndc_corners[0][1],
        layer.ndc_corners[1][0],
        layer.ndc_corners[1][1],
        layer.ndc_corners[2][0],
        layer.ndc_corners[2][1],
        layer.ndc_corners[3][0],
        layer.ndc_corners[3][1],
        layer.opacity.clamp(0.0, 1.0),
        if target_is_srgb { 1.0 } else { 0.0 },
        mode_id,
        0.0,
        layer.tint[0].clamp(0.0, 1.0),
        layer.tint[1].clamp(0.0, 1.0),
        layer.tint[2].clamp(0.0, 1.0),
        layer.tint[3].clamp(0.0, 1.0),
    ];
    let mut bytes = [0u8; 64];
    for (i, f) in floats.iter().enumerate() {
        bytes[i * 4..(i + 1) * 4].copy_from_slice(&f.to_le_bytes());
    }
    bytes
}

impl CallbackTrait for CheckerCompositeCallback {
    fn prepare(
        &self,
        _device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(resources) = callback_resources.get_mut::<CheckerWgpuResources>() else {
            return Vec::new();
        };
        resources.prepare_layers(queue, &self.layers);
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &CallbackResources,
    ) {
        let Some(resources) = callback_resources.get::<CheckerWgpuResources>() else {
            return;
        };
        resources.draw_layers(render_pass, &self.layers);
    }
}

/// Paints the virtual-canvas background, all visible checker layers (via `wgpu` when
/// available, or `egui` texture fallback on Glow), optional overscan mask around
/// `camera_frame_rect`, and the camera 100% frame guide.
#[allow(clippy::too_many_arguments)]
pub fn paint_checker_canvas(
    painter: &egui::Painter,
    viewport: Rect,
    view: &CheckerCanvasView,
    layers: &[CheckerLayerDraw],
    wgpu_available: bool,
    fallback_textures: &HashMap<PathBuf, TextureHandle>,
    preview_drag_frame: Option<[f32; 4]>,
    solo_preview_active: bool,
) {
    if viewport.width() <= 1.0 || viewport.height() <= 1.0 {
        return;
    }

    let clipped = painter.with_clip_rect(viewport);
    let mut layers_bounds: Option<Rect> = None;
    for layer in layers.iter().take(MAX_LAYERS_PER_FRAME) {
        let (quad, _) = layer_screen_quad(viewport, view, layer);
        let min_x = quad.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
        let max_x = quad.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
        let min_y = quad.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
        let max_y = quad.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
        let rect = Rect::from_min_max(Pos2::new(min_x, min_y), Pos2::new(max_x, max_y));
        layers_bounds = Some(match layers_bounds {
            Some(acc) => acc.union(rect),
            None => rect,
        });
    }

    // 1. Paint transparency backdrop strictly behind actual drawn layers (no fixed default box).
    paint_canvas_backdrop(&clipped, viewport, layers_bounds, view.bg_mode);

    // 2. Composite layers in Z-order.
    if wgpu_available {
        let mut prepared = Vec::with_capacity(layers.len().min(MAX_LAYERS_PER_FRAME));
        let vw = viewport.width().max(1.0);
        let vh = viewport.height().max(1.0);
        for layer in layers.iter().take(MAX_LAYERS_PER_FRAME) {
            let (quad, _) = layer_screen_quad(viewport, view, layer);
            let mut ndc = [[0.0_f32; 2]; 4];
            for (i, pos) in quad.into_iter().enumerate() {
                ndc[i] = [
                    ((pos.x - viewport.min.x) / vw) * 2.0 - 1.0,
                    1.0 - ((pos.y - viewport.min.y) / vh) * 2.0,
                ];
            }
            prepared.push(PreparedDrawLayer {
                path: layer.path.clone(),
                ndc_corners: ndc,
                blend_mode: layer.blend_mode,
                opacity: layer.opacity,
                tint: layer.tint,
            });
        }
        if !prepared.is_empty() {
            clipped.add(Callback::new_paint_callback(
                viewport,
                CheckerCompositeCallback { layers: prepared },
            ));
        }
    } else {
        // Glow / software fallback using egui textures.
        for layer in layers {
            let Some(tex) = fallback_textures.get(&layer.path) else {
                continue;
            };
            let (quad, _) = layer_screen_quad(viewport, view, layer);
            let min_x = quad.iter().map(|p| p.x).fold(f32::INFINITY, f32::min);
            let max_x = quad.iter().map(|p| p.x).fold(f32::NEG_INFINITY, f32::max);
            let min_y = quad.iter().map(|p| p.y).fold(f32::INFINITY, f32::min);
            let max_y = quad.iter().map(|p| p.y).fold(f32::NEG_INFINITY, f32::max);
            let dest = Rect::from_min_max(Pos2::new(min_x, min_y), Pos2::new(max_x, max_y));
            let uv = if view.flip_h {
                Rect::from_min_max(Pos2::new(1.0, 0.0), Pos2::new(0.0, 1.0))
            } else {
                Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1.0, 1.0))
            };
            let strength = layer.tint[3].clamp(0.0, 1.0);
            let tint_r =
                ((1.0 - strength + layer.tint[0].clamp(0.0, 1.0) * strength) * 255.0).round() as u8;
            let tint_g =
                ((1.0 - strength + layer.tint[1].clamp(0.0, 1.0) * strength) * 255.0).round() as u8;
            let tint_b =
                ((1.0 - strength + layer.tint[2].clamp(0.0, 1.0) * strength) * 255.0).round() as u8;
            let alpha_u8 = (layer.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
            clipped.image(
                tex.id(),
                dest,
                uv,
                Color32::from_rgba_unmultiplied(tint_r, tint_g, tint_b, alpha_u8),
            );
        }
    }

    // 3. Overscan semi-transparent mask & Camera 100% frame guide overlay.
    // Automatically suppressed while Solo Preview is active so raw source images
    // can be inspected cleanly without frame overlays or dimming.
    let overlay_opacity = view.frame_overlay_opacity.clamp(0.0, 1.0);
    if !solo_preview_active && (overlay_opacity > 0.001 || preview_drag_frame.is_some()) {
        let effective_opacity = if preview_drag_frame.is_some() {
            overlay_opacity.max(0.55)
        } else {
            overlay_opacity
        };
        let active_frame_canvas = preview_drag_frame.or(view.camera_frame_rect);
        let show_frame = active_frame_canvas.is_some()
            && (view.show_camera_guide || preview_drag_frame.is_some());
        if show_frame {
            let frame_rect = camera_frame_screen_rect(viewport, view, preview_drag_frame);
            let [fw, fh] = active_frame_canvas.map_or(view.canvas_size, |[x0, y0, x1, y1]| {
                [(x1 - x0).abs(), (y1 - y0).abs()]
            });

            if view.show_overscan_mask {
                paint_overscan_mask(&clipped, viewport, frame_rect, effective_opacity);
            }
            let guide_alpha = (effective_opacity * 255.0).round().clamp(0.0, 255.0) as u8;
            let safe_alpha = (effective_opacity * 120.0).round().clamp(0.0, 255.0) as u8;
            let guide_color = if preview_drag_frame.is_some() {
                Color32::from_rgba_unmultiplied(245, 184, 65, 240)
            } else {
                Color32::from_rgba_unmultiplied(79, 140, 255, guide_alpha)
            };
            let guide_stroke = Stroke::new(1.5_f32, guide_color);
            clipped.rect_stroke(frame_rect, 0.0, guide_stroke, egui::StrokeKind::Outside);
            // Subtle 90% action-safe inner hairline guide
            let safe_inset_x = frame_rect.width() * 0.05;
            let safe_inset_y = frame_rect.height() * 0.05;
            let safe_rect = frame_rect.shrink2(egui::vec2(safe_inset_x, safe_inset_y));
            clipped.rect_stroke(
                safe_rect,
                0.0,
                Stroke::new(
                    1.0_f32,
                    Color32::from_rgba_unmultiplied(79, 140, 255, safe_alpha),
                ),
                egui::StrokeKind::Inside,
            );
            clipped.text(
                Pos2::new(frame_rect.min.x + 6.0, frame_rect.min.y + 4.0),
                egui::Align2::LEFT_TOP,
                format!("100% ({fw:.0}×{fh:.0})"),
                egui::FontId::monospace(10.5),
                guide_color,
            );
        }
    }
}

fn paint_overscan_mask(painter: &egui::Painter, viewport: Rect, frame_rect: Rect, opacity: f32) {
    let mask_alpha = (opacity.clamp(0.0, 1.0) * 255.0).round().clamp(0.0, 255.0) as u8;
    if mask_alpha == 0 {
        return;
    }
    let mask_color = Color32::from_rgba_unmultiplied(8, 10, 14, mask_alpha);
    let inner = frame_rect.intersect(viewport);
    if !inner.is_positive() {
        painter.rect_filled(viewport, 0.0, mask_color);
        return;
    }
    // Top strip
    if inner.min.y > viewport.min.y {
        painter.rect_filled(
            Rect::from_min_max(viewport.min, Pos2::new(viewport.max.x, inner.min.y)),
            0.0,
            mask_color,
        );
    }
    // Bottom strip
    if inner.max.y < viewport.max.y {
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(viewport.min.x, inner.max.y), viewport.max),
            0.0,
            mask_color,
        );
    }
    // Left strip
    if inner.min.x > viewport.min.x {
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(viewport.min.x, inner.min.y),
                Pos2::new(inner.min.x, inner.max.y),
            ),
            0.0,
            mask_color,
        );
    }
    // Right strip
    if inner.max.x < viewport.max.x {
        painter.rect_filled(
            Rect::from_min_max(
                Pos2::new(inner.max.x, inner.min.y),
                Pos2::new(viewport.max.x, inner.max.y),
            ),
            0.0,
            mask_color,
        );
    }
}

fn paint_canvas_backdrop(
    painter: &egui::Painter,
    viewport: Rect,
    backdrop_rect: Option<Rect>,
    bg_mode: TransparentBgMode,
) {
    let outer_bg = Color32::from_rgb(0x16, 0x16, 0x1A);
    painter.rect_filled(viewport, 0.0, outer_bg);

    let Some(content_rect) = backdrop_rect else {
        return;
    };

    match bg_mode {
        TransparentBgMode::White => {
            painter.rect_filled(content_rect, 0.0, Color32::from_rgb(248, 248, 248));
        }
        TransparentBgMode::Gray => {
            painter.rect_filled(content_rect, 0.0, Color32::from_rgb(128, 128, 128));
        }
        TransparentBgMode::Black => {
            painter.rect_filled(content_rect, 0.0, Color32::from_rgb(16, 16, 18));
        }
        TransparentBgMode::Checker => {
            let light = Color32::from_rgb(208, 208, 212);
            let dark = Color32::from_rgb(156, 156, 162);
            let vis = content_rect.intersect(viewport);
            painter.rect_filled(vis, 0.0, light);
            let tile = 16.0_f32;
            let cols = (vis.width() / tile).ceil() as i32;
            let rows = (vis.height() / tile).ceil() as i32;
            for r in 0..rows {
                for c in 0..cols {
                    if (r + c) % 2 == 1 {
                        let min =
                            Pos2::new(vis.min.x + c as f32 * tile, vis.min.y + r as f32 * tile);
                        let max =
                            Pos2::new((min.x + tile).min(vis.max.x), (min.y + tile).min(vis.max.y));
                        painter.rect_filled(Rect::from_min_max(min, max), 0.0, dark);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_paper_sizes_are_never_stretched_and_respect_anchor_modes() {
        let viewport = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1920.0, 1080.0));
        let view = CheckerCanvasView {
            canvas_size: [1920.0, 1080.0],
            zoom: 1.0,
            pan: [0.0, 0.0],
            fit_to_window: false,
            flip_h: false,
            show_camera_guide: true,
            bg_mode: TransparentBgMode::White,
            camera_frame_rect: None,
            frame_aspect_lock: FrameAspectLock::Ratio16x9,
            show_overscan_mask: true,
            frame_overlay_opacity: 0.55,
        };

        // Oversized A-size BG (3840×2160) on a 1920×1080 virtual canvas at TopCenter anchor.
        let bg_layer = CheckerLayerDraw {
            path: PathBuf::from("zLO_1.png"),
            layer_size: [3840.0, 2160.0],
            blend_mode: BlendMode::Multiply,
            opacity: 1.0,
            tint: NO_TINT,
            transform: LayerTransform::default(),
            anchor: AnchorMode::TopCenter,
        };
        let (quad_top, affine_top) = layer_screen_quad(viewport, &view, &bg_layer);
        // Width stays 3840 (exact 1:1 pixel ratio, overscanning horizontally by 960px on each side).
        assert!((quad_top[1].x - quad_top[0].x - 3840.0).abs() < 1e-3);
        assert!((quad_top[2].y - quad_top[0].y - 2160.0).abs() < 1e-3);
        assert!((quad_top[0].x - (-960.0)).abs() < 1e-3);
        assert!((quad_top[0].y - 0.0).abs() < 1e-3);
        assert_eq!(affine_top, [1.0, 0.0, -960.0, 0.0, 1.0, 0.0]);

        // Smaller cel (1000×600) centered on the 1920×1080 canvas with +20px X offset.
        let cel_layer = CheckerLayerDraw {
            path: PathBuf::from("AL_1.png"),
            layer_size: [1000.0, 600.0],
            blend_mode: BlendMode::Multiply,
            opacity: 1.0,
            tint: NO_TINT,
            transform: LayerTransform {
                offset_px: [20.0, -10.0],
                scale: [1.0, 1.0],
                rotation_rad: 0.0,
            },
            anchor: AnchorMode::Center,
        };
        let (quad_center, affine_center) = layer_screen_quad(viewport, &view, &cel_layer);
        assert!((quad_center[1].x - quad_center[0].x - 1000.0).abs() < 1e-3);
        assert!((quad_center[2].y - quad_center[0].y - 600.0).abs() < 1e-3);
        // Center anchor: (1920-1000)/2 + 20 = 480, (1080-600)/2 - 10 = 230
        assert!((quad_center[0].x - 480.0).abs() < 1e-3);
        assert!((quad_center[0].y - 230.0).abs() < 1e-3);
        assert_eq!(affine_center, [1.0, 0.0, 480.0, 0.0, 1.0, 230.0]);

        // Horizontal flip mirrors X coordinates around the virtual canvas center (960).
        let mut flipped_view = view;
        flipped_view.flip_h = true;
        let (quad_flip, _) = layer_screen_quad(viewport, &flipped_view, &cel_layer);
        assert!((quad_flip[0].x - (1920.0 - 480.0)).abs() < 1e-3);
        assert!((quad_flip[1].x - (1920.0 - 1480.0)).abs() < 1e-3);
    }

    fn block_on_simple<F: std::future::Future>(future: F) -> F::Output {
        use std::task::{Context, Poll, Waker};
        let mut cx = Context::from_waker(Waker::noop());
        let mut pinned = std::pin::pin!(future);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(val) => return val,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[test]
    fn checker_wgsl_pipelines_upload_and_release_compile_on_gpu() {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let Ok(adapter) = block_on_simple(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: None,
        })) else {
            return;
        };
        let Ok((device, queue)) =
            block_on_simple(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            return;
        };

        let mut res = CheckerWgpuResources::new(
            &device,
            wgpu::TextureFormat::Bgra8UnormSrgb,
            32 * 1024 * 1024,
        );
        let buf = PixelBuffer::new(16, 16, vec![220u8; 16 * 16 * 4]).unwrap();
        let p = PathBuf::from("AL_1.png");
        let active = HashSet::from([p.clone()]);
        assert!(res.upload_texture(&device, &queue, p.clone(), &buf, &active));
        assert!(res.textures.contains_key(&p));
        assert_eq!(res.total_bytes, 16 * 16 * 4);

        res.release_all();
        assert!(res.textures.is_empty());
        assert_eq!(res.total_bytes, 0);
    }

    #[test]
    fn playback_loop_tiny_lru_eviction_and_release_never_triggers_wgpu_validation_error() {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let Ok(adapter) = block_on_simple(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: None,
        })) else {
            return;
        };
        let Ok((device, queue)) =
            block_on_simple(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            return;
        };

        device.push_error_scope(wgpu::ErrorFilter::Validation);

        let target_format = wgpu::TextureFormat::Rgba8UnormSrgb;
        let render_target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("stanish-checker-test-rt"),
            size: wgpu::Extent3d {
                width: 64,
                height: 64,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: target_format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let target_view = render_target.create_view(&wgpu::TextureViewDescriptor::default());

        // Intentionally set LRU budget to exactly 1 texture (16x16 RGBA = 1024 bytes)
        // while rendering 2 layers per frame across a 3-frame loop.
        let single_tex_bytes = 16 * 16 * 4;
        let mut res = CheckerWgpuResources::new(&device, target_format, single_tex_bytes);
        let buf_a = PixelBuffer::new(16, 16, vec![200u8; single_tex_bytes]).unwrap();
        let buf_b = PixelBuffer::new(16, 16, vec![120u8; single_tex_bytes]).unwrap();

        let frames = [
            (PathBuf::from("AL_1.png"), PathBuf::from("BL_1.png")),
            (PathBuf::from("AL_2.png"), PathBuf::from("BL_2.png")),
            (PathBuf::from("AL_3.png"), PathBuf::from("BL_3.png")),
        ];

        let make_prepared = |p0: &PathBuf, p1: &PathBuf| -> Vec<PreparedDrawLayer> {
            let quad = [[-1.0, 1.0], [1.0, 1.0], [-1.0, -1.0], [1.0, -1.0]];
            vec![
                PreparedDrawLayer {
                    path: p0.clone(),
                    ndc_corners: quad,
                    blend_mode: BlendMode::Alpha,
                    opacity: 1.0,
                    tint: NO_TINT,
                },
                PreparedDrawLayer {
                    path: p1.clone(),
                    ndc_corners: quad,
                    blend_mode: BlendMode::Multiply,
                    opacity: 0.9,
                    tint: [0.20, 0.55, 1.0, 0.90],
                },
            ]
        };

        // Run 3 full playback loops (9 submissions) without waiting between frames so
        // earlier command buffers remain in-flight while LRU eviction & loopback occur.
        for step in 0..9 {
            let (p0, p1) = &frames[step % frames.len()];
            let active = HashSet::from([p0.clone(), p1.clone()]);
            assert!(res.upload_texture(&device, &queue, p0.clone(), &buf_a, &active));
            assert!(res.upload_texture(&device, &queue, p1.clone(), &buf_b, &active));

            // Active-frame protection: both layers of the current frame stay resident
            // even though their combined size (2048 B) exceeds `max_bytes` (1024 B),
            // while inactive textures from previous frames were evicted cleanly.
            assert!(res.textures.contains_key(p0));
            assert!(res.textures.contains_key(p1));
            assert_eq!(res.textures.len(), 2);

            let layers = make_prepared(p0, p1);
            res.prepare_layers(&queue, &layers);
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("stanish-checker-test-enc"),
            });
            {
                let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("stanish-checker-test-pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target_view,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                });
                res.draw_layers(&mut rpass, &layers);
            }
            queue.submit(std::iter::once(encoder.finish()));
        }

        // Also replace an in-flight texture path with new dimensions, submit, and
        // immediately release_all() while the submission is still pending.
        let resized = PixelBuffer::new(24, 24, vec![180u8; 24 * 24 * 4]).unwrap();
        let (p0, p1) = &frames[0];
        let active = HashSet::from([p0.clone(), p1.clone()]);
        assert!(res.upload_texture(&device, &queue, p0.clone(), &resized, &active));
        assert!(res.upload_texture(&device, &queue, p1.clone(), &buf_b, &active));
        let layers = make_prepared(p0, p1);
        res.prepare_layers(&queue, &layers);
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("stanish-checker-test-enc-final"),
        });
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("stanish-checker-test-pass-final"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target_view,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
            });
            res.draw_layers(&mut rpass, &layers);
        }
        queue.submit(std::iter::once(encoder.finish()));

        // Safe drop without synchronous `texture.destroy()` must not poison the pending submit.
        res.release_all();
        assert!(res.textures.is_empty());
        assert_eq!(res.total_bytes, 0);

        let _ = device.poll(wgpu::PollType::Wait);
        let validation_err = block_on_simple(device.pop_error_scope());
        assert!(
            validation_err.is_none(),
            "unexpected wgpu validation error during tiny-LRU playback loop: {validation_err:?}"
        );
    }

    #[test]
    fn camera_frame_rect_aspect_lock_and_screen_projection_follow_zoom_pan_and_flip() {
        // 1. Aspect-ratio lock calculation
        let r169 =
            compute_drag_frame_rect([100.0, 50.0], [420.0, 100.0], FrameAspectLock::Ratio16x9);
        assert!((r169[0] - 100.0).abs() < 1e-3);
        assert!((r169[1] - 50.0).abs() < 1e-3);
        assert!((r169[2] - 420.0).abs() < 1e-3);
        assert!((r169[3] - (50.0 + 320.0 * 9.0 / 16.0)).abs() < 1e-3);

        let r43 =
            compute_drag_frame_rect([400.0, 300.0], [200.0, 100.0], FrameAspectLock::Ratio4x3);
        let w43 = r43[2] - r43[0];
        let h43 = r43[3] - r43[1];
        assert!(((w43 / h43) - (4.0 / 3.0)).abs() < 1e-3);

        let rfree = compute_drag_frame_rect([10.0, 20.0], [110.0, 70.0], FrameAspectLock::Free);
        assert_eq!(rfree, [10.0, 20.0, 110.0, 70.0]);

        // 2. Projection tracks zoom, pan, and horizontal flip
        let viewport = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(1000.0, 1000.0));
        let mut view = CheckerCanvasView {
            canvas_size: [1000.0, 1000.0],
            zoom: 0.5,
            pan: [100.0, -50.0],
            fit_to_window: false,
            flip_h: false,
            show_camera_guide: true,
            bg_mode: TransparentBgMode::White,
            camera_frame_rect: Some([200.0, 100.0, 600.0, 400.0]),
            frame_aspect_lock: FrameAspectLock::Ratio4x3,
            show_overscan_mask: true,
            frame_overlay_opacity: 0.55,
        };
        // Canvas rect at zoom=0.5, pan=(100, -50): center=(600, 450), size=500x500 -> min=(350, 200)
        let sr = camera_frame_screen_rect(viewport, &view, None);
        assert!((sr.min.x - (350.0 + 200.0 * 0.5)).abs() < 1e-3);
        assert!((sr.min.y - (200.0 + 100.0 * 0.5)).abs() < 1e-3);
        assert!((sr.width() - 200.0).abs() < 1e-3);
        assert!((sr.height() - 150.0).abs() < 1e-3);

        // Flip-H mirrors [200..600] inside 1000 -> [400..800]
        view.flip_h = true;
        let sr_flip = camera_frame_screen_rect(viewport, &view, None);
        assert!((sr_flip.min.x - (350.0 + 400.0 * 0.5)).abs() < 1e-3);
        assert!((sr_flip.max.x - (350.0 + 800.0 * 0.5)).abs() < 1e-3);

        // screen_to_canvas_point round-trips under Flip-H + zoom + pan
        let canvas_pt = screen_to_canvas_point(viewport, &view, sr_flip.min);
        assert!((canvas_pt[0] - 600.0).abs() < 1e-3);
        assert!((canvas_pt[1] - 100.0).abs() < 1e-3);
    }
}
