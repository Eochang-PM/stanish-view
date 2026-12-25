#![forbid(unsafe_code)]

//! Custom `wgpu` still-image renderer with 9-tap Catmull-Rom bicubic
//! interpolation, bounded <=16 MiB chunked staging upload, two-tier adaptive
//! GPU resolution for oversized images (e.g. 9000x10000 PSDs), GPU-generated
//! mipmap chains, and premultiplied alpha compositing.
//!
//! Key memory properties:
//! - Uploads reuse a single `<= 16 MiB` `COPY_SRC | MAP_WRITE` staging buffer
//!   submitted and waited per chunk, then explicitly destroyed — preventing
//!   `Queue::write_texture` from accumulating hundreds of MB in DX12 upload heaps.
//! - Oversized images in fit / zoomed-out views upload a streaming area-averaged
//!   Tier-1 texture (e.g. 3686x4096 = ~60 MB + mips) straight into the 16 MiB
//!   staging buffer with zero full-size intermediate CPU allocation, then let
//!   the UI evict the 360 MB CPU buffer immediately.
//! - Zooming in seamlessly upgrades to Tier-2 native resolution (1 mip level =
//!   zero extra mip VRAM, 16 MiB chunked transfer) while keeping Tier-1 on screen
//!   until ready; zooming back out downgrades in-GPU (~1 ms, zero disk I/O) and
//!   immediately destroys the full-resolution texture.

use std::borrow::Cow;
use std::num::NonZeroU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use eframe::egui::{self, Rect};
use eframe::egui_wgpu::{
    Callback, CallbackResources, CallbackTrait, RenderState, ScreenDescriptor,
};
use eframe::wgpu;

use crate::video_wgpu::clipped_uv_rect;

const UNIFORM_BYTES: usize = 64;
/// Strict upper bound on temporary GPU staging heap memory per upload chunk.
pub const MAX_STAGING_CHUNK_BYTES: usize = 16 * 1024 * 1024;
/// Minimum uncompressed byte size before two-tier adaptive GPU resolution engages
/// (standard <= 4K 32 MiB images always upload natively in one pass).
pub const OVERSIZED_STILL_MIN_BYTES: u64 = 32 * 1024 * 1024;
/// Hysteresis threshold for upgrading Tier-1 -> Tier-2: trigger once physical
/// display scale exceeds `tier1_ratio * UPGRADE_HYSTERESIS_FACTOR`.
pub const TIER_UPGRADE_HYSTERESIS: f32 = 0.85;
/// Hysteresis threshold for downgrading Tier-2 -> Tier-1 in-GPU once zoomed
/// back out well below Tier-1 resolution (prevents ping-ponging).
pub const TIER_DOWNGRADE_HYSTERESIS: f32 = 0.55;
/// Maximum CPU worker threads used during streaming area-downsampling into a
/// mapped staging chunk.
const MAX_DOWNSAMPLE_THREADS: usize = 4;

const MIP_DOWNSAMPLE_SHADER_WGSL: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var lin_sampler: sampler;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>( 1.0, -1.0),
    );
    var tcoords = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    var out: VertexOut;
    out.position = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = tcoords[idx];
    return out;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    // 4-tap bilinear box average in premultiplied alpha space so odd mip
    // dimensions never drop pixels and transparent edges stay halo-free.
    let src_size = vec2<f32>(textureDimensions(src_tex, 0));
    let half_texel = 0.5 / max(src_size, vec2<f32>(1.0));
    let s0 = textureSampleLevel(src_tex, lin_sampler, in.uv + vec2<f32>(-half_texel.x, -half_texel.y), 0.0);
    let s1 = textureSampleLevel(src_tex, lin_sampler, in.uv + vec2<f32>( half_texel.x, -half_texel.y), 0.0);
    let s2 = textureSampleLevel(src_tex, lin_sampler, in.uv + vec2<f32>(-half_texel.x,  half_texel.y), 0.0);
    let s3 = textureSampleLevel(src_tex, lin_sampler, in.uv + vec2<f32>( half_texel.x,  half_texel.y), 0.0);
    return 0.25 * (s0 + s1 + s2 + s3);
}
"#;

const STILL_SHADER_WGSL: &str = r#"
struct StillUniforms {
    uv_rect: vec4<f32>,  // (u_min, v_min, u_max, v_max)
    params: vec4<f32>,   // (pixel_blend, target_is_srgb, effective_scale, max_mip_f)
    pad0: vec4<f32>,
    pad1: vec4<f32>,
};

@group(0) @binding(0) var<uniform> u: StillUniforms;
@group(0) @binding(1) var img_tex: texture_2d<f32>;
@group(0) @binding(2) var lin_sampler: sampler;
@group(0) @binding(3) var near_sampler: sampler;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VertexOut {
    var positions = array<vec2<f32>, 6>(
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0,  1.0),
        vec2<f32>( 1.0, -1.0),
    );
    var tcoords = array<vec2<f32>, 6>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(1.0, 1.0),
    );
    let t = tcoords[idx];
    var out: VertexOut;
    out.position = vec4<f32>(positions[idx], 0.0, 1.0);
    out.uv = mix(u.uv_rect.xy, u.uv_rect.zw, t);
    return out;
}

fn linear_from_gamma_rgb(srgb: vec3<f32>) -> vec3<f32> {
    let cutoff = srgb < vec3<f32>(0.04045);
    let lower = srgb / vec3<f32>(12.92);
    let higher = pow((srgb + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

fn srgb_premul_to_linear_premul(c: vec4<f32>) -> vec4<f32> {
    let a = clamp(c.a, 0.0, 1.0);
    if a <= 1e-5 {
        return vec4<f32>(0.0, 0.0, 0.0, 0.0);
    }
    let srgb = clamp(c.rgb / a, vec3<f32>(0.0), vec3<f32>(1.0));
    return vec4<f32>(linear_from_gamma_rgb(srgb) * a, a);
}

// 9-tap hardware-bilinear-accelerated Catmull-Rom sampled at explicit `mip_level`.
// Clamps premultiplied RGB to [0, alpha] to prevent negative-lobe alpha halos.
fn sample_catmull_rom_mip(uv: vec2<f32>, mip_level: f32) -> vec4<f32> {
    let tex_size = vec2<f32>(textureDimensions(img_tex, i32(mip_level)));
    let inv_size = 1.0 / max(tex_size, vec2<f32>(1.0));
    let sample_pos = uv * tex_size;
    let tex_pos1 = floor(sample_pos - 0.5) + 0.5;
    let f = sample_pos - tex_pos1;

    let w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    let w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    let w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    let w3 = f * f * (-0.5 + 0.5 * f);

    let w12 = w1 + w2;
    let offset12 = w2 / max(w12, vec2<f32>(1e-5));

    let tc0 = (tex_pos1 - 1.0) * inv_size;
    let tc12 = (tex_pos1 + offset12) * inv_size;
    let tc3 = (tex_pos1 + 2.0) * inv_size;

    var sum = vec4<f32>(0.0);
    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc0.x,  tc0.y),  mip_level) * (w0.x  * w0.y);
    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc12.x, tc0.y),  mip_level) * (w12.x * w0.y);
    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc3.x,  tc0.y),  mip_level) * (w3.x  * w0.y);

    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc0.x,  tc12.y), mip_level) * (w0.x  * w12.y);
    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc12.x, tc12.y), mip_level) * (w12.x * w12.y);
    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc3.x,  tc12.y), mip_level) * (w3.x  * w12.y);

    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc0.x,  tc3.y),  mip_level) * (w0.x  * w3.y);
    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc12.x, tc3.y),  mip_level) * (w12.x * w3.y);
    sum += textureSampleLevel(img_tex, lin_sampler, vec2<f32>(tc3.x,  tc3.y),  mip_level) * (w3.x  * w3.y);

    let a = clamp(sum.a, 0.0, 1.0);
    let rgb = clamp(sum.rgb, vec3<f32>(0.0), vec3<f32>(a));
    return vec4<f32>(rgb, a);
}

fn sample_downscale_aa(uv: vec2<f32>, mip_level: f32, shrink_ratio: f32) -> vec4<f32> {
    let mip_size = vec2<f32>(textureDimensions(img_tex, i32(mip_level)));
    let radius = min(shrink_ratio * 0.35, 3.0) / max(mip_size, vec2<f32>(1.0));
    let o1 = vec2<f32>( radius.x * 0.85,  radius.y * 0.35);
    let o2 = vec2<f32>(-radius.x * 0.35,  radius.y * 0.85);
    let s0 = textureSampleLevel(img_tex, lin_sampler, uv + o1, mip_level);
    let s1 = textureSampleLevel(img_tex, lin_sampler, uv - o1, mip_level);
    let s2 = textureSampleLevel(img_tex, lin_sampler, uv + o2, mip_level);
    let s3 = textureSampleLevel(img_tex, lin_sampler, uv - o2, mip_level);
    return 0.25 * (s0 + s1 + s2 + s3);
}

// Samples the highest-detail mip level whose resolution is >= the target
// display size (effective_scale in [0.5, 1.0] relative to that mip) using
// 9-tap Catmull-Rom, smoothing only the last 8% near each mip boundary.
// For single-mip Tier-2 textures (`max_mip_f == 0`), blends smoothly to 4-tap
// rotated-grid AA below 50% so zoomed-in full-res views need zero mip VRAM.
fn sample_smooth(uv: vec2<f32>, effective_scale: f32, max_mip_f: f32) -> vec4<f32> {
    if effective_scale >= 1.0 {
        return sample_catmull_rom_mip(uv, 0.0);
    }
    if max_mip_f <= 0.5 {
        if effective_scale >= 0.50 {
            return sample_catmull_rom_mip(uv, 0.0);
        }
        let aa = sample_downscale_aa(uv, 0.0, 1.0 / max(effective_scale, 0.125));
        if effective_scale <= 0.35 {
            return aa;
        }
        let cr = sample_catmull_rom_mip(uv, 0.0);
        let t = clamp((0.50 - effective_scale) / 0.15, 0.0, 1.0);
        return mix(cr, aa, t);
    }
    let ideal_mip = max(0.0, -log2(max(effective_scale, 0.0001)));
    let base_mip = clamp(floor(ideal_mip), 0.0, max_mip_f);
    if ideal_mip > max_mip_f + 0.5 {
        let extra_shrink = exp2(ideal_mip - max_mip_f);
        return sample_downscale_aa(uv, max_mip_f, extra_shrink);
    }
    let c0 = sample_catmull_rom_mip(uv, base_mip);
    let frac_mip = ideal_mip - base_mip;
    if frac_mip > 0.92 && base_mip + 1.0 <= max_mip_f {
        let c1 = sample_catmull_rom_mip(uv, base_mip + 1.0);
        let t = clamp((frac_mip - 0.92) / 0.08, 0.0, 1.0);
        return mix(c0, c1, t);
    }
    return c0;
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let blend = u.params.x;
    let eff_scale = max(u.params.z, 0.001);
    let max_mip_f = u.params.w;
    var color: vec4<f32>;
    if blend <= 0.004 {
        color = sample_smooth(in.uv, eff_scale, max_mip_f);
    } else if blend >= 0.996 {
        color = textureSampleLevel(img_tex, near_sampler, in.uv, 0.0);
    } else {
        let c_smooth = sample_smooth(in.uv, eff_scale, max_mip_f);
        let c_near = textureSampleLevel(img_tex, near_sampler, in.uv, 0.0);
        color = mix(c_smooth, c_near, blend);
    }
    if u.params.y > 0.5 {
        return srgb_premul_to_linear_premul(color);
    }
    return color;
}
"#;

/// Resolved GPU texture upload target for a still image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StillTextureTier {
    /// Downsampled display tier for fit / zoomed-out views of oversized images.
    DisplayTier {
        width: u32,
        height: u32,
        mip_levels: u32,
    },
    /// Native 1:1 resolution texture.
    FullResolution {
        width: u32,
        height: u32,
        mip_levels: u32,
    },
}

impl StillTextureTier {
    pub fn dimensions(self) -> (u32, u32) {
        match self {
            Self::DisplayTier { width, height, .. }
            | Self::FullResolution { width, height, .. } => (width, height),
        }
    }

    pub fn mip_levels(self) -> u32 {
        match self {
            Self::DisplayTier { mip_levels, .. } | Self::FullResolution { mip_levels, .. } => {
                mip_levels
            }
        }
    }

    pub fn is_full_resolution(self) -> bool {
        matches!(self, Self::FullResolution { .. })
    }
}

/// Snapshot of the currently resident GPU still texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadedStillInfo {
    pub logical_dims: (u32, u32),
    pub gpu_dims: (u32, u32),
    pub is_full_resolution: bool,
}

impl UploadedStillInfo {
    /// Ratio of resident GPU texture resolution to logical source resolution
    /// (`1.0` for Tier-2 native textures, `< 1.0` for Tier-1 display textures).
    pub fn tier_scale_ratio(self) -> f32 {
        if self.logical_dims.0 == 0 || self.logical_dims.1 == 0 {
            return 1.0;
        }
        let rx = self.gpu_dims.0 as f32 / self.logical_dims.0 as f32;
        let ry = self.gpu_dims.1 as f32 / self.logical_dims.1 as f32;
        rx.min(ry).clamp(0.001, 1.0)
    }

    /// Converts logical `effective_scale` (screen physical pixels per logical
    /// source pixel) to GPU-texture-relative scale so the fragment shader picks
    /// the exact Catmull-Rom mip level for the resident texture dimensions.
    pub fn shader_effective_scale(self, logical_effective_scale: f32) -> f32 {
        if !logical_effective_scale.is_finite() {
            return 1.0;
        }
        (logical_effective_scale / self.tier_scale_ratio()).max(0.001)
    }
}

/// Computes the GPU mipmap count (including base level 0) clamped to
/// `max_levels` and the dimensions' natural chain length.
pub fn still_mip_level_count(width: u32, height: u32, max_levels: u32) -> u32 {
    let max_dim = width.max(height).max(1);
    let natural = (u32::BITS - max_dim.leading_zeros()).max(1);
    natural.clamp(1, max_levels.max(1))
}

/// Computes aspect-preserving Tier-1 dimensions bounded by `max_dim`, or
/// returns `None` if `(src_w, src_h)` does not qualify as an oversized image.
pub fn tier1_dimensions(src_w: u32, src_h: u32, max_dim: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || max_dim == 0 {
        return None;
    }
    let long_edge = src_w.max(src_h);
    let raw_bytes = u64::from(src_w) * u64::from(src_h) * 4;
    if long_edge <= max_dim || raw_bytes <= OVERSIZED_STILL_MIN_BYTES {
        return None;
    }
    let (dst_w, dst_h) = if src_w >= src_h {
        let h = ((u64::from(src_h) * u64::from(max_dim) + u64::from(src_w) / 2) / u64::from(src_w))
            .max(1) as u32;
        (max_dim, h)
    } else {
        let w = ((u64::from(src_w) * u64::from(max_dim) + u64::from(src_h) / 2) / u64::from(src_h))
            .max(1) as u32;
        (w, max_dim)
    };
    Some((dst_w.min(src_w), dst_h.min(src_h)))
}

/// Decides whether an image should upload as a lean Tier-1 display texture or
/// as native Tier-2 full resolution. Oversized Tier-2 uploads use a single mip
/// level (0 extra mip VRAM) since they are only active while zoomed in.
pub fn choose_still_tier(
    src_w: u32,
    src_h: u32,
    logical_effective_scale: f32,
    tier1_max_dim: u32,
    max_mip_levels: u32,
    force_full: bool,
) -> StillTextureTier {
    if let Some((t1_w, t1_h)) = tier1_dimensions(src_w, src_h, tier1_max_dim) {
        let tier1_ratio = (t1_w as f32 / src_w as f32).min(t1_h as f32 / src_h as f32);
        let fits_tier1 = !force_full
            && logical_effective_scale.is_finite()
            && logical_effective_scale <= tier1_ratio * TIER_UPGRADE_HYSTERESIS;
        if fits_tier1 {
            return StillTextureTier::DisplayTier {
                width: t1_w,
                height: t1_h,
                mip_levels: still_mip_level_count(t1_w, t1_h, max_mip_levels.min(5)),
            };
        }
        // Oversized native Tier-2: keep mip_levels = 1 (saves ~120 MB on
        // 9000x10000); the shader blends 4-tap AA cleanly down to 35% and
        // zooming further out downgrades in-GPU back to Tier-1 with full mips.
        return StillTextureTier::FullResolution {
            width: src_w,
            height: src_h,
            mip_levels: 1,
        };
    }
    StillTextureTier::FullResolution {
        width: src_w,
        height: src_h,
        mip_levels: still_mip_level_count(src_w, src_h, max_mip_levels),
    }
}

/// True when a resident Tier-1 texture should seamlessly upgrade to Tier-2
/// native resolution at `logical_effective_scale`.
pub fn should_upgrade_to_full_res(info: UploadedStillInfo, logical_effective_scale: f32) -> bool {
    !info.is_full_resolution
        && logical_effective_scale.is_finite()
        && logical_effective_scale > info.tier_scale_ratio() * TIER_UPGRADE_HYSTERESIS
}

/// True when a resident oversized Tier-2 texture should downgrade in-GPU back
/// to Tier-1 (freeing hundreds of MB of VRAM/RAM without disk I/O).
pub fn should_downgrade_to_tier1(
    info: UploadedStillInfo,
    logical_effective_scale: f32,
    tier1_max_dim: u32,
) -> bool {
    if !info.is_full_resolution || !logical_effective_scale.is_finite() {
        return false;
    }
    let Some((t1_w, t1_h)) =
        tier1_dimensions(info.logical_dims.0, info.logical_dims.1, tier1_max_dim)
    else {
        return false;
    };
    let tier1_ratio =
        (t1_w as f32 / info.logical_dims.0 as f32).min(t1_h as f32 / info.logical_dims.1 as f32);
    logical_effective_scale < tier1_ratio * TIER_DOWNGRADE_HYSTERESIS
}

/// Computes the 256-byte-aligned row stride and bounded row count per staging
/// chunk so temporary upload heap allocation never exceeds [`MAX_STAGING_CHUNK_BYTES`]
/// (except for a single pathological row wider than 4 million pixels).
pub fn staging_chunk_layout(width: u32, height: u32) -> (usize, u32) {
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
    let unpadded = (width as usize).saturating_mul(4);
    let padded_row = unpadded.next_multiple_of(align).max(align);
    let max_rows = (MAX_STAGING_CHUNK_BYTES / padded_row).max(1);
    let chunk_rows = (max_rows as u32).min(height.max(1));
    (padded_row, chunk_rows)
}

/// Converts one straight-alpha RGBA8 row into premultiplied RGBA8 in `dst`.
fn premultiply_rgba_row(src: &[u8], dst: &mut [u8]) {
    let (src_px, _) = src.as_chunks::<4>();
    let (dst_px, _) = dst.as_chunks_mut::<4>();
    for (s, d) in src_px.iter().zip(dst_px.iter_mut()) {
        let a = s[3];
        if a == 255 {
            *d = *s;
        } else if a == 0 {
            *d = [0, 0, 0, 0];
        } else {
            let af = u32::from(a);
            d[0] = ((u32::from(s[0]) * af + 127) / 255) as u8;
            d[1] = ((u32::from(s[1]) * af + 127) / 255) as u8;
            d[2] = ((u32::from(s[2]) * af + 127) / 255) as u8;
            d[3] = a;
        }
    }
}

/// Converts a straight-alpha RGBA8 slice into premultiplied RGBA8 inside `dst`
/// (reusing its allocation). Fully opaque (`a == 255`) and fully transparent
/// (`a == 0`) pixels take branch-friendly fast paths.
pub fn premultiply_rgba_into(src: &[u8], dst: &mut Vec<u8>) {
    dst.clear();
    dst.resize(src.len(), 0);
    premultiply_rgba_row(src, dst);
}

/// Area-averages a contiguous range of output rows `dst_y_start..dst_y_start+rows`
/// from `(src_w, src_h)` straight-alpha RGBA8 directly into premultiplied RGBA8
/// rows laid out at `padded_row_bytes` stride (typically a mapped GPU staging
/// buffer), with zero intermediate full-image allocation and halo-free alpha.
#[allow(clippy::too_many_arguments)]
pub fn downsample_area_rows_into_padded(
    src_rgba: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
    dst_y_start: usize,
    rows: usize,
    padded_row_bytes: usize,
    opaque: bool,
    dst_mapped: &mut [u8],
) {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 || rows == 0 {
        return;
    }
    let src_stride = src_w * 4;
    let x_bounds: Vec<(usize, usize)> = (0..dst_w)
        .map(|dx| {
            let sx0 = (dx * src_w) / dst_w;
            let sx1 = (((dx + 1) * src_w) / dst_w).max(sx0 + 1).min(src_w);
            (sx0, sx1)
        })
        .collect();
    let x_bounds_ref = &x_bounds;

    let process_strip = |strip_y_offset: usize, strip_dst: &mut [u8]| {
        for (local_row, dst_row_padded) in strip_dst.chunks_mut(padded_row_bytes).enumerate() {
            let dy = dst_y_start + strip_y_offset + local_row;
            if dy >= dst_h {
                break;
            }
            let sy0 = (dy * src_h) / dst_h;
            let sy1 = (((dy + 1) * src_h) / dst_h).max(sy0 + 1).min(src_h);
            let dst_row = &mut dst_row_padded[..dst_w * 4];
            if opaque {
                for (dx, &(sx0, sx1)) in x_bounds_ref.iter().enumerate() {
                    let mut r_sum = 0u32;
                    let mut g_sum = 0u32;
                    let mut b_sum = 0u32;
                    let mut count = 0u32;
                    for sy in sy0..sy1 {
                        let row_off = sy * src_stride;
                        for sx in sx0..sx1 {
                            let i = row_off + sx * 4;
                            r_sum += u32::from(src_rgba[i]);
                            g_sum += u32::from(src_rgba[i + 1]);
                            b_sum += u32::from(src_rgba[i + 2]);
                            count += 1;
                        }
                    }
                    let half = count / 2;
                    let o = dx * 4;
                    dst_row[o] = ((r_sum + half) / count) as u8;
                    dst_row[o + 1] = ((g_sum + half) / count) as u8;
                    dst_row[o + 2] = ((b_sum + half) / count) as u8;
                    dst_row[o + 3] = 255;
                }
            } else {
                for (dx, &(sx0, sx1)) in x_bounds_ref.iter().enumerate() {
                    let mut pr_sum = 0u64;
                    let mut pg_sum = 0u64;
                    let mut pb_sum = 0u64;
                    let mut a_sum = 0u64;
                    let mut count = 0u64;
                    for sy in sy0..sy1 {
                        let row_off = sy * src_stride;
                        for sx in sx0..sx1 {
                            let i = row_off + sx * 4;
                            let a = u64::from(src_rgba[i + 3]);
                            if a == 255 {
                                pr_sum += u64::from(src_rgba[i]) * 255;
                                pg_sum += u64::from(src_rgba[i + 1]) * 255;
                                pb_sum += u64::from(src_rgba[i + 2]) * 255;
                                a_sum += 255;
                            } else if a > 0 {
                                pr_sum += u64::from(src_rgba[i]) * a;
                                pg_sum += u64::from(src_rgba[i + 1]) * a;
                                pb_sum += u64::from(src_rgba[i + 2]) * a;
                                a_sum += a;
                            }
                            count += 1;
                        }
                    }
                    let o = dx * 4;
                    if a_sum == 0 {
                        dst_row[o] = 0;
                        dst_row[o + 1] = 0;
                        dst_row[o + 2] = 0;
                        dst_row[o + 3] = 0;
                    } else {
                        let out_a = ((a_sum + count / 2) / count).min(255) as u8;
                        let denom = count * 255;
                        let half_denom = denom / 2;
                        let pr = ((pr_sum + half_denom) / denom).min(u64::from(out_a)) as u8;
                        let pg = ((pg_sum + half_denom) / denom).min(u64::from(out_a)) as u8;
                        let pb = ((pb_sum + half_denom) / denom).min(u64::from(out_a)) as u8;
                        dst_row[o] = pr;
                        dst_row[o + 1] = pg;
                        dst_row[o + 2] = pb;
                        dst_row[o + 3] = out_a;
                    }
                }
            }
        }
    };

    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .clamp(1, MAX_DOWNSAMPLE_THREADS);
    if threads <= 1 || rows < 32 {
        process_strip(0, &mut dst_mapped[..rows * padded_row_bytes]);
        return;
    }
    let rows_per_thread = rows.div_ceil(threads);
    let strip_bytes = rows_per_thread * padded_row_bytes;
    std::thread::scope(|scope| {
        for (idx, chunk) in dst_mapped[..rows * padded_row_bytes]
            .chunks_mut(strip_bytes)
            .enumerate()
        {
            let y_off = idx * rows_per_thread;
            scope.spawn(move || process_strip(y_off, chunk));
        }
    });
}

/// Packs still-image shader uniforms into 64 bytes without `unsafe`.
pub fn pack_still_uniforms(
    uv_rect: [f32; 4],
    pixel_blend: f32,
    effective_scale: f32,
    max_mip_level: u32,
    target_is_srgb: bool,
) -> [u8; UNIFORM_BYTES] {
    let safe_scale = if effective_scale.is_finite() {
        effective_scale.max(0.001)
    } else {
        1.0
    };
    let floats: [f32; 16] = [
        uv_rect[0],
        uv_rect[1],
        uv_rect[2],
        uv_rect[3],
        pixel_blend.clamp(0.0, 1.0),
        if target_is_srgb { 1.0 } else { 0.0 },
        safe_scale,
        max_mip_level as f32,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
        0.0,
    ];
    let mut bytes = [0u8; UNIFORM_BYTES];
    for (idx, value) in floats.iter().enumerate() {
        bytes[idx * 4..(idx + 1) * 4].copy_from_slice(&value.to_ne_bytes());
    }
    bytes
}

/// Maps `buffer[..len]` synchronously for CPU write using `device.poll(Wait)`.
fn map_staging_write(device: &wgpu::Device, buffer: &wgpu::Buffer, len: u64) -> bool {
    let done = Arc::new(AtomicBool::new(false));
    let ok = Arc::new(AtomicBool::new(false));
    {
        let done = Arc::clone(&done);
        let ok = Arc::clone(&ok);
        buffer
            .slice(..len)
            .map_async(wgpu::MapMode::Write, move |res| {
                ok.store(res.is_ok(), Ordering::Release);
                done.store(true, Ordering::Release);
            });
    }
    let _ = device.poll(wgpu::PollType::Wait);
    done.load(Ordering::Acquire) && ok.load(Ordering::Acquire)
}

/// Persistent GPU resources stored inside `egui_wgpu::Renderer::callback_resources`.
pub struct StillImageResources {
    render_pipeline: wgpu::RenderPipeline,
    mip_pipeline: wgpu::RenderPipeline,
    render_bgl: wgpu::BindGroupLayout,
    mip_bgl: wgpu::BindGroupLayout,
    uniform_buffer: wgpu::Buffer,
    linear_sampler: wgpu::Sampler,
    nearest_sampler: wgpu::Sampler,
    target_is_srgb: bool,
    max_texture_dim: u32,
    texture: Option<wgpu::Texture>,
    bind_group: Option<wgpu::BindGroup>,
    logical_dims: (u32, u32),
    texture_dims: (u32, u32),
    mip_level_count: u32,
    is_full_resolution: bool,
}

impl StillImageResources {
    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let render_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("stanish-still-shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(STILL_SHADER_WGSL)),
        });
        let mip_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("stanish-still-mip-shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(MIP_DOWNSAMPLE_SHADER_WGSL)),
        });
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stanish-still-uniforms"),
            size: UNIFORM_BYTES as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("stanish-still-linear"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("stanish-still-nearest"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let render_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stanish-still-render-bgl"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: NonZeroU64::new(UNIFORM_BYTES as u64),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let render_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("stanish-still-render-layout"),
            bind_group_layouts: &[&render_bgl],
            push_constant_ranges: &[],
        });
        let render_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("stanish-still-render-pipeline"),
            layout: Some(&render_layout),
            vertex: wgpu::VertexState {
                module: &render_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &render_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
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
        });

        let mip_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stanish-still-mip-bgl"),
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
        let mip_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("stanish-still-mip-layout"),
            bind_group_layouts: &[&mip_bgl],
            push_constant_ranges: &[],
        });
        let mip_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("stanish-still-mip-pipeline"),
            layout: Some(&mip_layout),
            vertex: wgpu::VertexState {
                module: &mip_shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &mip_shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu::BlendState::REPLACE),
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
        });

        Self {
            render_pipeline,
            mip_pipeline,
            render_bgl,
            mip_bgl,
            uniform_buffer,
            linear_sampler,
            nearest_sampler,
            target_is_srgb: target_format.is_srgb(),
            max_texture_dim: device.limits().max_texture_dimension_2d,
            texture: None,
            bind_group: None,
            logical_dims: (0, 0),
            texture_dims: (0, 0),
            mip_level_count: 1,
            is_full_resolution: false,
        }
    }

    fn create_still_texture(
        &self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
        mip_level_count: u32,
    ) -> (wgpu::Texture, wgpu::BindGroup) {
        let tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("stanish-still-rgba"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_DST
                | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stanish-still-bg"),
            layout: &self.render_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(&self.nearest_sampler),
                },
            ],
        });
        (tex, bind_group)
    }

    fn ensure_texture(
        &mut self,
        device: &wgpu::Device,
        width: u32,
        height: u32,
        mip_level_count: u32,
    ) {
        if self.texture_dims == (width, height)
            && self.mip_level_count == mip_level_count
            && self.bind_group.is_some()
        {
            return;
        }
        self.release_textures();
        let (tex, bind_group) = self.create_still_texture(device, width, height, mip_level_count);
        self.texture = Some(tex);
        self.bind_group = Some(bind_group);
        self.texture_dims = (width, height);
        self.mip_level_count = mip_level_count;
    }

    fn encode_downsample_pass(
        &self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        src_view: &wgpu::TextureView,
        dst_view: &wgpu::TextureView,
    ) {
        let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stanish-still-mip-bg"),
            layout: &self.mip_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(src_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.linear_sampler),
                },
            ],
        });
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("stanish-still-mip-pass"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: dst_view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            occlusion_query_set: None,
            timestamp_writes: None,
        });
        pass.set_pipeline(&self.mip_pipeline);
        pass.set_bind_group(0, &bg, &[]);
        pass.draw(0..6, 0..1);
    }

    fn generate_mipmaps(&self, device: &wgpu::Device, queue: &wgpu::Queue) {
        let Some(tex) = self.texture.as_ref() else {
            return;
        };
        if self.mip_level_count <= 1 {
            return;
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("stanish-still-mipgen"),
        });
        for level in 1..self.mip_level_count {
            let src_view = tex.create_view(&wgpu::TextureViewDescriptor {
                label: Some("stanish-still-mip-src"),
                base_mip_level: level - 1,
                mip_level_count: Some(1),
                ..Default::default()
            });
            let dst_view = tex.create_view(&wgpu::TextureViewDescriptor {
                label: Some("stanish-still-mip-dst"),
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            });
            self.encode_downsample_pass(device, &mut encoder, &src_view, &dst_view);
        }
        queue.submit(std::iter::once(encoder.finish()));
    }

    /// Uploads RGBA8 pixels (either natively or streaming area-downsampled to
    /// `tier.dimensions()`) through a single reused `<= 16 MiB` staging buffer
    /// that is destroyed immediately after the final chunk finishes.
    #[allow(clippy::too_many_arguments)]
    fn upload_chunked(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        src_width: u32,
        src_height: u32,
        rgba8: &[u8],
        opaque: bool,
        tier: StillTextureTier,
    ) -> bool {
        let (dst_w, dst_h) = tier.dimensions();
        let mip_levels = tier.mip_levels();
        if dst_w == 0 || dst_h == 0 || dst_w > self.max_texture_dim || dst_h > self.max_texture_dim
        {
            return false;
        }
        self.ensure_texture(device, dst_w, dst_h, mip_levels);
        let Some(tex) = self.texture.as_ref() else {
            return false;
        };

        let (padded_row, chunk_rows) = staging_chunk_layout(dst_w, dst_h);
        let staging_bytes = (padded_row * (chunk_rows as usize)) as u64;
        let staging = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stanish-still-staging-chunk"),
            size: staging_bytes,
            usage: wgpu::BufferUsages::COPY_SRC | wgpu::BufferUsages::MAP_WRITE,
            mapped_at_creation: false,
        });

        let same_size = dst_w == src_width && dst_h == src_height;
        let dst_row_bytes = (dst_w as usize) * 4;
        let mut y = 0u32;
        while y < dst_h {
            let rows = chunk_rows.min(dst_h - y);
            let copy_len = (padded_row * (rows as usize)) as u64;
            if !map_staging_write(device, &staging, copy_len) {
                staging.destroy();
                return false;
            }
            {
                let mut mapped = staging.slice(..copy_len).get_mapped_range_mut();
                if same_size {
                    let src_stride = (src_width as usize) * 4;
                    for r in 0..(rows as usize) {
                        let src_off = ((y as usize) + r) * src_stride;
                        let src_row = &rgba8[src_off..src_off + src_stride];
                        let dst_off = r * padded_row;
                        let dst_row = &mut mapped[dst_off..dst_off + dst_row_bytes];
                        if opaque {
                            dst_row.copy_from_slice(src_row);
                        } else {
                            premultiply_rgba_row(src_row, dst_row);
                        }
                    }
                } else {
                    downsample_area_rows_into_padded(
                        rgba8,
                        src_width as usize,
                        src_height as usize,
                        dst_w as usize,
                        dst_h as usize,
                        y as usize,
                        rows as usize,
                        padded_row,
                        opaque,
                        &mut mapped,
                    );
                }
            }
            staging.unmap();
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("stanish-still-chunk-copy"),
            });
            encoder.copy_buffer_to_texture(
                wgpu::TexelCopyBufferInfo {
                    buffer: &staging,
                    layout: wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(padded_row as u32),
                        rows_per_image: Some(rows),
                    },
                },
                wgpu::TexelCopyTextureInfo {
                    texture: tex,
                    mip_level: 0,
                    origin: wgpu::Origin3d { x: 0, y, z: 0 },
                    aspect: wgpu::TextureAspect::All,
                },
                wgpu::Extent3d {
                    width: dst_w,
                    height: rows,
                    depth_or_array_layers: 1,
                },
            );
            queue.submit(std::iter::once(encoder.finish()));
            let _ = device.poll(wgpu::PollType::Wait);
            y += rows;
        }
        staging.destroy();

        self.generate_mipmaps(device, queue);
        if self.mip_level_count > 1 {
            let _ = device.poll(wgpu::PollType::Wait);
        }
        self.logical_dims = (src_width, src_height);
        self.is_full_resolution = tier.is_full_resolution();
        true
    }

    /// Downgrades a resident full-resolution GPU texture to a lean Tier-1
    /// display texture directly on the GPU (zero disk I/O, zero CPU RAM) and
    /// immediately destroys the old oversized texture.
    fn downgrade_to_tier1(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        tier1_max_dim: u32,
        max_mip_levels: u32,
    ) -> bool {
        if !self.is_full_resolution {
            return false;
        }
        let (src_w, src_h) = self.logical_dims;
        let Some((t1_w, t1_h)) = tier1_dimensions(src_w, src_h, tier1_max_dim) else {
            return false;
        };
        let mip_levels = still_mip_level_count(t1_w, t1_h, max_mip_levels.min(5));
        self.downgrade_to_dimensions(device, queue, t1_w, t1_h, mip_levels)
    }

    fn downgrade_to_dimensions(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        t1_w: u32,
        t1_h: u32,
        mip_levels: u32,
    ) -> bool {
        if t1_w == 0 || t1_h == 0 || t1_w > self.max_texture_dim || t1_h > self.max_texture_dim {
            return false;
        }
        let Some(old_tex) = self.texture.as_ref() else {
            return false;
        };
        let (new_tex, new_bg) = self.create_still_texture(device, t1_w, t1_h, mip_levels);

        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("stanish-still-downgrade-tier1"),
        });
        let src_view = old_tex.create_view(&wgpu::TextureViewDescriptor {
            label: Some("stanish-still-downgrade-src"),
            base_mip_level: 0,
            mip_level_count: Some(1),
            ..Default::default()
        });
        let dst_view = new_tex.create_view(&wgpu::TextureViewDescriptor {
            label: Some("stanish-still-downgrade-dst"),
            base_mip_level: 0,
            mip_level_count: Some(1),
            ..Default::default()
        });
        self.encode_downsample_pass(device, &mut encoder, &src_view, &dst_view);
        for level in 1..mip_levels {
            let m_src = new_tex.create_view(&wgpu::TextureViewDescriptor {
                label: Some("stanish-still-mip-src"),
                base_mip_level: level - 1,
                mip_level_count: Some(1),
                ..Default::default()
            });
            let m_dst = new_tex.create_view(&wgpu::TextureViewDescriptor {
                label: Some("stanish-still-mip-dst"),
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            });
            self.encode_downsample_pass(device, &mut encoder, &m_src, &m_dst);
        }
        queue.submit(std::iter::once(encoder.finish()));
        let _ = device.poll(wgpu::PollType::Wait);

        if let Some(old) = self.texture.replace(new_tex) {
            old.destroy();
        }
        self.bind_group = Some(new_bg);
        self.texture_dims = (t1_w, t1_h);
        self.mip_level_count = mip_levels;
        self.is_full_resolution = false;
        let _ = device.poll(wgpu::PollType::Poll);
        true
    }

    fn uploaded_info(&self) -> Option<UploadedStillInfo> {
        if self.bind_group.is_none() || self.logical_dims.0 == 0 || self.logical_dims.1 == 0 {
            return None;
        }
        Some(UploadedStillInfo {
            logical_dims: self.logical_dims,
            gpu_dims: self.texture_dims,
            is_full_resolution: self.is_full_resolution,
        })
    }

    /// Immediately destroys the active GPU still texture (e.g. when entering
    /// video playback or clearing the canvas).
    pub fn release_textures(&mut self) {
        if let Some(tex) = self.texture.take() {
            tex.destroy();
        }
        self.bind_group = None;
        self.logical_dims = (0, 0);
        self.texture_dims = (0, 0);
        self.mip_level_count = 1;
        self.is_full_resolution = false;
    }
}

/// Registers the custom still-image renderer in `render_state`.
pub fn init_still_renderer(render_state: &RenderState) {
    let resources = StillImageResources::new(&render_state.device, render_state.target_format);
    render_state
        .renderer
        .write()
        .callback_resources
        .insert(resources);
}

/// Releases any resident still-image GPU texture immediately.
pub fn release_still_textures(render_state: &RenderState) {
    let mut renderer = render_state.renderer.write();
    if let Some(resources) = renderer.callback_resources.get_mut::<StillImageResources>() {
        resources.release_textures();
    }
    let _ = render_state.device.poll(wgpu::PollType::Poll);
}

/// True when `width x height` fits inside this adapter's 2D texture dimension
/// limits so the custom GPU pipeline can render it directly (including Tier-2).
pub fn can_upload_still(render_state: &RenderState, width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let renderer = render_state.renderer.read();
    renderer
        .callback_resources
        .get::<StillImageResources>()
        .is_some_and(|res| width <= res.max_texture_dim && height <= res.max_texture_dim)
}

/// Returns metadata for the resident GPU still texture if it matches the
/// requested logical `(width, height)`.
pub fn uploaded_still_info(
    render_state: &RenderState,
    logical_width: u32,
    logical_height: u32,
) -> Option<UploadedStillInfo> {
    let renderer = render_state.renderer.read();
    renderer
        .callback_resources
        .get::<StillImageResources>()
        .and_then(StillImageResources::uploaded_info)
        .filter(|info| info.logical_dims == (logical_width, logical_height))
}

/// Uploads straight-alpha RGBA8 pixels to the persistent GPU texture in bounded
/// `<= 16 MiB` chunks according to `tier` (streaming area-downsampled for
/// Tier-1 or native 1:1 for Tier-2) and generates GPU mipmaps when `mip_levels > 1`.
#[allow(clippy::too_many_arguments)]
pub fn upload_still_image_tiered(
    render_state: &RenderState,
    width: u32,
    height: u32,
    rgba8: &[u8],
    opaque: bool,
    tier: StillTextureTier,
) -> bool {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(rgba8.len()) {
        return false;
    }
    let mut renderer = render_state.renderer.write();
    let Some(resources) = renderer.callback_resources.get_mut::<StillImageResources>() else {
        return false;
    };
    resources.upload_chunked(
        &render_state.device,
        &render_state.queue,
        width,
        height,
        rgba8,
        opaque,
        tier,
    )
}

/// Downgrades a resident full-resolution GPU still texture to Tier-1 directly
/// on the GPU, immediately destroying the old full-resolution texture.
pub fn downgrade_still_to_tier1(
    render_state: &RenderState,
    tier1_max_dim: u32,
    max_mip_levels: u32,
) -> bool {
    let mut renderer = render_state.renderer.write();
    let Some(resources) = renderer.callback_resources.get_mut::<StillImageResources>() else {
        return false;
    };
    resources.downgrade_to_tier1(
        &render_state.device,
        &render_state.queue,
        tier1_max_dim,
        max_mip_levels,
    )
}

struct StillPaintCallback {
    uv_rect: [f32; 4],
    pixel_blend: f32,
    effective_scale: f32,
}

impl CallbackTrait for StillPaintCallback {
    fn prepare(
        &self,
        _device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(resources) = callback_resources.get::<StillImageResources>() else {
            return Vec::new();
        };
        let max_mip = resources.mip_level_count.saturating_sub(1);
        let uniform_bytes = pack_still_uniforms(
            self.uv_rect,
            self.pixel_blend,
            self.effective_scale,
            max_mip,
            resources.target_is_srgb,
        );
        queue.write_buffer(&resources.uniform_buffer, 0, &uniform_bytes);
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &CallbackResources,
    ) {
        let Some(resources) = callback_resources.get::<StillImageResources>() else {
            return;
        };
        let Some(bind_group) = resources.bind_group.as_ref() else {
            return;
        };
        render_pass.set_pipeline(&resources.render_pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        render_pass.draw(0..6, 0..1);
    }
}

/// Issues an `egui_wgpu` paint callback rendering the active uploaded still
/// texture inside `image_rect` clipped to `bg_viewport`. `shader_effective_scale`
/// must already be converted relative to the resident GPU texture dimensions.
pub fn paint_still_image(
    painter: &egui::Painter,
    image_rect: Rect,
    bg_viewport: Rect,
    pixel_blend: f32,
    shader_effective_scale: f32,
) {
    let Some((visible_rect, uv_rect)) = clipped_uv_rect(image_rect, bg_viewport) else {
        return;
    };
    let callback = Callback::new_paint_callback(
        visible_rect,
        StillPaintCallback {
            uv_rect,
            pixel_blend,
            effective_scale: shader_effective_scale,
        },
    );
    painter.with_clip_rect(bg_viewport).add(callback);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn still_mip_level_count_clamps_to_natural_chain_and_cap() {
        assert_eq!(still_mip_level_count(1, 1, 6), 1);
        assert_eq!(still_mip_level_count(16, 16, 6), 5);
        assert_eq!(still_mip_level_count(9000, 10000, 6), 6);
        assert_eq!(still_mip_level_count(9000, 10000, 5), 5);
        assert_eq!(still_mip_level_count(1920, 1080, 1), 1);
    }

    #[test]
    fn tier_selection_uses_display_tier_for_fit_and_single_mip_full_res_when_zoomed() {
        // 4K (3840x2160 = 31.6 MiB) stays native FullResolution with mips on Auto (4096).
        let uhd = choose_still_tier(3840, 2160, 0.3, 4096, 6, false);
        assert!(uhd.is_full_resolution());
        assert_eq!(uhd.dimensions(), (3840, 2160));
        assert_eq!(uhd.mip_levels(), 6);

        // 9000x10000 PSD at 10% fit picks Tier-1 (3686x4096, 5 mips).
        let psd_fit = choose_still_tier(9000, 10000, 0.10, 4096, 6, false);
        assert!(!psd_fit.is_full_resolution());
        assert_eq!(psd_fit.dimensions(), (3686, 4096));
        assert_eq!(psd_fit.mip_levels(), 5);

        // 9000x10000 PSD zoomed to 50% (above 0.4096 * 0.85 = 0.348) picks Tier-2
        // native resolution with 1 mip level (zero extra mip VRAM).
        let psd_zoom = choose_still_tier(9000, 10000, 0.50, 4096, 6, false);
        assert!(psd_zoom.is_full_resolution());
        assert_eq!(psd_zoom.dimensions(), (9000, 10000));
        assert_eq!(psd_zoom.mip_levels(), 1);
    }

    #[test]
    fn upgrade_and_downgrade_hysteresis_prevents_ping_pong_and_scales_shader_lod() {
        let tier1 = UploadedStillInfo {
            logical_dims: (9000, 10000),
            gpu_dims: (3686, 4096),
            is_full_resolution: false,
        };
        assert!(!should_upgrade_to_full_res(tier1, 0.10));
        assert!(!should_upgrade_to_full_res(tier1, 0.34));
        assert!(should_upgrade_to_full_res(tier1, 0.36));

        // At 10% logical scale, screen is 900x1000 px -> shader scale relative
        // to 3686x4096 GPU texture is ~0.244 (never falsely drops to Mip 3).
        let shader_scale = tier1.shader_effective_scale(0.10);
        assert!((shader_scale - (0.10 * 9000.0 / 3686.0)).abs() < 0.01);

        let tier2 = UploadedStillInfo {
            logical_dims: (9000, 10000),
            gpu_dims: (9000, 10000),
            is_full_resolution: true,
        };
        // Deadband between 22.5% and 34.8% prevents oscillation.
        assert!(!should_downgrade_to_tier1(tier2, 0.30, 4096));
        assert!(should_downgrade_to_tier1(tier2, 0.15, 4096));
        assert!((tier2.shader_effective_scale(0.50) - 0.50).abs() < 1e-5);
    }

    #[test]
    fn staging_chunk_layout_strictly_bounds_chunk_bytes_and_aligns_rows() {
        for (w, h) in [(9000, 10000), (3686, 4096), (1920, 1080), (13, 7)] {
            let (padded, rows) = staging_chunk_layout(w, h);
            assert_eq!(padded % (wgpu::COPY_BYTES_PER_ROW_ALIGNMENT as usize), 0);
            assert!(padded >= (w as usize) * 4);
            assert!(rows >= 1 && rows <= h);
            assert!(padded * (rows as usize) <= MAX_STAGING_CHUNK_BYTES);
        }
    }

    #[test]
    fn downsample_area_rows_preserves_halo_free_premultiplied_alpha() {
        // 4x2 source: left half opaque white, right half fully transparent black.
        let mut src = vec![0u8; 4 * 2 * 4];
        for y in 0..2 {
            for x in 0..2 {
                let i = (y * 4 + x) * 4;
                src[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        // Downsample 4x2 -> 1x1: 4 white + 4 transparent -> premultiplied (128,128,128,128).
        let mut dst = vec![0u8; 256];
        downsample_area_rows_into_padded(&src, 4, 2, 1, 1, 0, 1, 256, false, &mut dst);
        assert_eq!(&dst[..4], &[128, 128, 128, 128]);
    }

    #[test]
    fn premultiply_rgba_into_handles_opaque_transparent_and_semi_transparent() {
        let src = [
            200, 100, 50, 255, // opaque
            200, 100, 50, 0, // transparent
            200, 100, 50, 128, // semi-transparent
        ];
        let mut dst = Vec::new();
        premultiply_rgba_into(&src, &mut dst);
        assert_eq!(&dst[0..4], &[200, 100, 50, 255]);
        assert_eq!(&dst[4..8], &[0, 0, 0, 0]);
        assert_eq!(dst[8], 100);
        assert_eq!(dst[9], 50);
        assert_eq!(dst[10], 25);
        assert_eq!(dst[11], 128);
    }

    #[test]
    fn pack_still_uniforms_encodes_blend_scale_mip_and_srgb() {
        let bytes = pack_still_uniforms([0.1, 0.2, 0.9, 0.8], 0.4, 0.78, 5, true);
        assert_eq!(bytes.len(), UNIFORM_BYTES);
        let blend = f32::from_ne_bytes(bytes[16..20].try_into().unwrap());
        let is_srgb = f32::from_ne_bytes(bytes[20..24].try_into().unwrap());
        let scale = f32::from_ne_bytes(bytes[24..28].try_into().unwrap());
        let max_mip = f32::from_ne_bytes(bytes[28..32].try_into().unwrap());
        assert!((blend - 0.4).abs() < 1e-6);
        assert_eq!(is_srgb, 1.0);
        assert!((scale - 0.78).abs() < 1e-5);
        assert_eq!(max_mip, 5.0);
    }

    fn block_on_simple<F: std::future::Future>(future: F) -> F::Output {
        use std::pin::pin;
        use std::task::{Context, Poll, Waker};
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut fut = pin!(future);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(val) => return val,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }

    #[test]
    fn still_chunked_upload_tier_downgrade_and_nv12_compile_on_gpu() {
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let Ok(adapter) = block_on_simple(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: false,
        })) else {
            return;
        };
        let Ok((device, queue)) =
            block_on_simple(adapter.request_device(&wgpu::DeviceDescriptor::default()))
        else {
            return;
        };
        let mut still = StillImageResources::new(&device, wgpu::TextureFormat::Bgra8Unorm);
        // Chunked native upload + mipmap generation.
        let src = vec![200u8; 64 * 64 * 4];
        assert!(still.upload_chunked(
            &device,
            &queue,
            64,
            64,
            &src,
            false,
            StillTextureTier::FullResolution {
                width: 64,
                height: 64,
                mip_levels: 4,
            },
        ));
        let info = still.uploaded_info().expect("uploaded info");
        assert_eq!(info.logical_dims, (64, 64));
        assert_eq!(info.gpu_dims, (64, 64));
        assert!(info.is_full_resolution);

        // In-GPU downgrade from full resolution -> smaller Tier-1 + mipmaps.
        assert!(still.downgrade_to_dimensions(&device, &queue, 32, 32, 3));
        let downgraded = still.uploaded_info().expect("downgraded info");
        assert_eq!(downgraded.logical_dims, (64, 64));
        assert_eq!(downgraded.gpu_dims, (32, 32));
        assert!(!downgraded.is_full_resolution);

        // Streaming Tier-1 downsampled chunked upload.
        assert!(still.upload_chunked(
            &device,
            &queue,
            64,
            64,
            &src,
            false,
            StillTextureTier::DisplayTier {
                width: 32,
                height: 32,
                mip_levels: 3,
            },
        ));
        let tier1_info = still.uploaded_info().expect("tier1 info");
        assert_eq!(tier1_info.logical_dims, (64, 64));
        assert_eq!(tier1_info.gpu_dims, (32, 32));
        assert!(!tier1_info.is_full_resolution);

        still.release_textures();
        assert!(still.uploaded_info().is_none());

        let mut nv12 = crate::video_wgpu::Nv12VideoResources::new_for_test(
            &device,
            wgpu::TextureFormat::Bgra8Unorm,
        );
        nv12.release_textures();
    }
}
