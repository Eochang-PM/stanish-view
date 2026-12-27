#![forbid(unsafe_code)]

//! Custom `wgpu` NV12 -> RGB video renderer and low-RAM `wgpu` device setup.
//!
//! Uploads semi-planar NV12 video frames directly to persistent `R8Unorm` (Y)
//! and `Rg8Unorm` (UV) textures via `Queue::write_texture` (1.5 bytes/pixel,
//! zero UI-thread `ColorImage` allocation) and performs BT.601 / BT.709 /
//! BT.2020 + TV/PC range conversion and zoom-adaptive `Auto` linear/nearest
//! blending in a single fragment shader pass.

use std::borrow::Cow;
use std::collections::HashMap;
use std::num::NonZeroU64;
use std::sync::Arc;

use eframe::egui::{self, Rect};
use eframe::egui_wgpu::{
    Callback, CallbackResources, CallbackTrait, RenderState, ScreenDescriptor, WgpuConfiguration,
    WgpuSetup, WgpuSetupCreateNew,
};
use eframe::wgpu;
use media_video::VideoColorInfo;
use viewer_core::color::{ColorMatrix, ColorRange, TransferFunc};
use viewer_core::config::VideoUpscalerMode;
use viewer_core::media::{DecodedVideoFrame, VideoFrameFormat};

const UNIFORM_BYTES: usize = 96;

const NV12_SHADER_WGSL: &str = r#"
struct Nv12Uniforms {
    uv_rect: vec4<f32>,  // (u_min, v_min, u_max, v_max)
    params: vec4<f32>,   // (y_bias, y_scale, uv_scale, pixel_blend)
    coeffs: vec4<f32>,   // (cr_r, cb_g, cr_g, cb_b)
    flags: vec4<f32>,    // (target_is_srgb, effective_scale, uv_center, transfer_mode)
    hdr: vec4<f32>,      // (target_is_hdr_scrgb, gamut_bt2020_to_709, sdr_white_nits, source_peak_nits)
    extra: vec4<f32>,    // (upscaler_mode, 0.0, 0.0, 0.0)
};

@group(0) @binding(0) var<uniform> u: Nv12Uniforms;
@group(0) @binding(1) var y_tex: texture_2d<f32>;
@group(0) @binding(2) var uv_tex: texture_2d<f32>;
@group(0) @binding(3) var lin_sampler: sampler;
@group(0) @binding(4) var near_sampler: sampler;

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

fn yuv_to_signal_rgb(y_raw: f32, cb_raw: f32, cr_raw: f32) -> vec3<f32> {
    let yn = clamp((y_raw - u.params.x) * u.params.y, 0.0, 1.0);
    let un = clamp((cb_raw - u.flags.z) * u.params.z, -0.5, 0.5);
    let vn = clamp((cr_raw - u.flags.z) * u.params.z, -0.5, 0.5);
    let r = yn + u.coeffs.x * vn;
    let g = yn + u.coeffs.y * un + u.coeffs.z * vn;
    let b = yn + u.coeffs.w * un;
    return clamp(vec3<f32>(r, g, b), vec3<f32>(0.0), vec3<f32>(1.0));
}

fn linear_from_gamma_rgb(srgb: vec3<f32>) -> vec3<f32> {
    let cutoff = srgb < vec3<f32>(0.04045);
    let lower = srgb / vec3<f32>(12.92);
    let higher = pow((srgb + vec3<f32>(0.055)) / vec3<f32>(1.055), vec3<f32>(2.4));
    return select(higher, lower, cutoff);
}

fn gamma_from_linear_rgb(lin: vec3<f32>) -> vec3<f32> {
    let c = clamp(lin, vec3<f32>(0.0), vec3<f32>(1.0));
    let cutoff = c <= vec3<f32>(0.0031308);
    let lower = c * vec3<f32>(12.92);
    let higher = vec3<f32>(1.055) * pow(c, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055);
    return select(higher, lower, cutoff);
}

fn pq_eotf_nits(e: vec3<f32>) -> vec3<f32> {
    let m1 = 2610.0 / 16384.0;
    let m2 = (2523.0 / 4096.0) * 128.0;
    let c1 = 3424.0 / 4096.0;
    let c2 = (2413.0 / 4096.0) * 32.0;
    let c3 = (2392.0 / 4096.0) * 32.0;
    let ep = pow(clamp(e, vec3<f32>(0.0), vec3<f32>(1.0)), vec3<f32>(1.0 / m2));
    let num = max(ep - vec3<f32>(c1), vec3<f32>(0.0));
    let den = max(vec3<f32>(c2) - vec3<f32>(c3) * ep, vec3<f32>(1e-6));
    return pow(num / den, vec3<f32>(1.0 / m1)) * 10000.0;
}

fn pq_oetf_from_nits(nits: f32) -> f32 {
    let m1 = 2610.0 / 16384.0;
    let m2 = (2523.0 / 4096.0) * 128.0;
    let c1 = 3424.0 / 4096.0;
    let c2 = (2413.0 / 4096.0) * 32.0;
    let c3 = (2392.0 / 4096.0) * 32.0;
    let y = pow(clamp(nits / 10000.0, 0.0, 1.0), m1);
    return pow((c1 + c2 * y) / (1.0 + c3 * y), m2);
}

fn hlg_inv_oetf_ch(x: f32) -> f32 {
    let a = 0.17883277;
    let b = 1.0 - 4.0 * a;
    let c = 0.55991073;
    let v = clamp(x, 0.0, 1.0);
    if v <= 0.5 {
        return (v * v) / 3.0;
    }
    return (exp((v - c) / a) + b) / 12.0;
}

fn hlg_eotf_nits(e: vec3<f32>) -> vec3<f32> {
    let s = vec3<f32>(hlg_inv_oetf_ch(e.r), hlg_inv_oetf_ch(e.g), hlg_inv_oetf_ch(e.b));
    let ys = max(0.2627 * s.r + 0.6780 * s.g + 0.0593 * s.b, 1e-6);
    let gain = 1000.0 * pow(ys, 0.2);
    return s * gain;
}

fn bt2020_to_bt709(rgb: vec3<f32>) -> vec3<f32> {
    let r =  1.660491 * rgb.r - 0.587641 * rgb.g - 0.072850 * rgb.b;
    let g = -0.124550 * rgb.r + 1.132900 * rgb.g - 0.008349 * rgb.b;
    let b = -0.018151 * rgb.r - 0.100579 * rgb.g + 1.118730 * rgb.b;
    return vec3<f32>(r, g, b);
}

// Luminance- and hue-preserving BT.2020 -> BT.709 gamut mapping.
// Colors already inside BT.709 remain bit-exact 1:1 untouched; out-of-gamut
// wide-gamut primaries pull smoothly toward their BT.709 luma without hue shift.
fn gamut_map_bt2020_to_bt709(lin_2020: vec3<f32>) -> vec3<f32> {
    var c = bt2020_to_bt709(lin_2020);
    let y = clamp(dot(c, vec3<f32>(0.2126, 0.7152, 0.0722)), 0.0, 1.0);
    let min_c = min(c.r, min(c.g, c.b));
    if min_c < 0.0 {
        let t = clamp(y / max(y - min_c, 1e-6), 0.0, 1.0);
        c = mix(vec3<f32>(y), c, t);
    }
    let max_c = max(c.r, max(c.g, c.b));
    if max_c > 1.0 {
        let t_hi = clamp((1.0 - y) / max(max_c - y, 1e-6), 0.0, 1.0);
        c = mix(vec3<f32>(y), c, t_hi);
    }
    return clamp(c, vec3<f32>(0.0), vec3<f32>(1.0));
}

fn bt2390_eetf_nits(peak_nits: f32, max_mastering_nits: f32, target_max_nits: f32) -> f32 {
    let lw = max(pq_oetf_from_nits(max_mastering_nits), 1e-5);
    let max_lum = pq_oetf_from_nits(target_max_nits) / lw;
    let e1 = clamp(pq_oetf_from_nits(peak_nits) / lw, 0.0, 1.0);
    let ks = 1.5 * max_lum - 0.5;
    var e2 = e1;
    if e1 > ks {
        let t = clamp((e1 - ks) / max(1.0 - ks, 1e-5), 0.0, 1.0);
        let t2 = t * t;
        let t3 = t2 * t;
        e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * ks
           + (t3 - 2.0 * t2 + t) * (1.0 - ks)
           + (-2.0 * t3 + 3.0 * t2) * max_lum;
    }
    let pq_out = clamp(e2 * lw, 0.0, 1.0);
    return pq_eotf_nits(vec3<f32>(pq_out)).x;
}

// 9-tap hardware-bilinear-accelerated Catmull-Rom (B=0, C=0.5), mathematically
// identical to a 16-tap 4x4 Catmull-Rom bicubic filter. Keeps fine lines and
// text sharp at fit-downscale and slight-upscale ratios without harsh ringing.
fn sample_luma_catmull_rom(uv: vec2<f32>) -> f32 {
    let tex_size = vec2<f32>(textureDimensions(y_tex, 0));
    let inv_size = 1.0 / tex_size;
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

    var sum = 0.0;
    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc0.x,  tc0.y),  0.0).r * (w0.x  * w0.y);
    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc12.x, tc0.y),  0.0).r * (w12.x * w0.y);
    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc3.x,  tc0.y),  0.0).r * (w3.x  * w0.y);

    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc0.x,  tc12.y), 0.0).r * (w0.x  * w12.y);
    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc12.x, tc12.y), 0.0).r * (w12.x * w12.y);
    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc3.x,  tc12.y), 0.0).r * (w3.x  * w12.y);

    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc0.x,  tc3.y),  0.0).r * (w0.x  * w3.y);
    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc12.x, tc3.y),  0.0).r * (w12.x * w3.y);
    sum += textureSampleLevel(y_tex, lin_sampler, vec2<f32>(tc3.x,  tc3.y),  0.0).r * (w3.x  * w3.y);

    return clamp(sum, 0.0, 1.0);
}

// 4-tap rotated-grid bilinear supersampling for heavy downscales (< 50%),
// preventing moire/aliasing when shrinking 4K/1080p into a small window.
fn sample_luma_downscale_aa(uv: vec2<f32>, effective_scale: f32) -> f32 {
    let tex_size = vec2<f32>(textureDimensions(y_tex, 0));
    let radius = (0.35 / max(effective_scale, 0.125)) / tex_size;
    let o1 = vec2<f32>( radius.x * 0.85,  radius.y * 0.35);
    let o2 = vec2<f32>(-radius.x * 0.35,  radius.y * 0.85);
    let s0 = textureSampleLevel(y_tex, lin_sampler, uv + o1, 0.0).r;
    let s1 = textureSampleLevel(y_tex, lin_sampler, uv - o1, 0.0).r;
    let s2 = textureSampleLevel(y_tex, lin_sampler, uv + o2, 0.0).r;
    let s3 = textureSampleLevel(y_tex, lin_sampler, uv - o2, 0.0).r;
    return 0.25 * (s0 + s1 + s2 + s3);
}

fn sample_luma_smooth(uv: vec2<f32>, effective_scale: f32) -> f32 {
    if effective_scale >= 0.50 {
        return sample_luma_catmull_rom(uv);
    }
    let aa = sample_luma_downscale_aa(uv, effective_scale);
    if effective_scale <= 0.35 {
        return aa;
    }
    let cr = sample_luma_catmull_rom(uv);
    let t = clamp((0.50 - effective_scale) / 0.15, 0.0, 1.0);
    return mix(cr, aa, t);
}

// Contrast Adaptive Sharpening (AMD FidelityFX CAS) on luma.
// Uses the official CAS local-contrast attenuation `amp` so highlights and deep
// shadows never clip, while avoiding `[min, max]` clamping that would erase
// sharpening on peaks and fine edges.
fn sample_luma_cas(uv: vec2<f32>, effective_scale: f32) -> f32 {
    let base = sample_luma_smooth(uv, effective_scale);
    if effective_scale < 0.45 {
        return base;
    }
    let px = 1.0 / vec2<f32>(textureDimensions(y_tex, 0));
    let n = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(0.0, -px.y), 0.0).r;
    let s = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(0.0,  px.y), 0.0).r;
    let w = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(-px.x, 0.0), 0.0).r;
    let e = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>( px.x, 0.0), 0.0).r;
    let min_y = min(base, min(min(n, s), min(w, e)));
    let max_y = max(base, max(max(n, s), max(w, e)));
    let amp = sqrt(clamp(min(min_y, 1.0 - max_y) / max(max_y, 1e-4), 0.0, 1.0));
    let peak = mix(-0.18, -0.215, clamp((effective_scale - 0.8) * 0.7, 0.0, 1.0));
    let weight = amp * peak;
    let sharpened = (base + weight * (n + s + w + e)) / (1.0 + 4.0 * weight);
    return clamp(sharpened, 0.0, 1.0);
}

// Spatial edge-directed upscaling (FSR EASU/RCAS-inspired) on luma.
// Combines Catmull-Rom + edge-tangent smoothing with bounded RCAS unsharp
// reconstruction so edges stay crisp without harsh ringing.
fn sample_luma_fsr(uv: vec2<f32>, effective_scale: f32) -> f32 {
    let base = sample_luma_smooth(uv, effective_scale);
    if effective_scale < 0.50 {
        return base;
    }
    let px = 1.0 / vec2<f32>(textureDimensions(y_tex, 0));
    let n  = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(0.0, -px.y), 0.0).r;
    let s  = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(0.0,  px.y), 0.0).r;
    let w  = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(-px.x, 0.0), 0.0).r;
    let e  = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>( px.x, 0.0), 0.0).r;
    let nw = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(-px.x, -px.y), 0.0).r;
    let ne = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>( px.x, -px.y), 0.0).r;
    let sw = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(-px.x,  px.y), 0.0).r;
    let se = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>( px.x,  px.y), 0.0).r;

    // Directional gradient along the edge tangent to suppress stair-stepping on upscales.
    let gx = (ne + 2.0 * e + se) - (nw + 2.0 * w + sw);
    let gy = (sw + 2.0 * s + se) - (nw + 2.0 * n + ne);
    let grad_len = length(vec2<f32>(gx, gy));
    var dir_y = base;
    if effective_scale > 1.02 && grad_len > 0.02 {
        let tangent = vec2<f32>(-gy, gx) / grad_len;
        let step_uv = tangent * px * 0.35;
        let t0 = textureSampleLevel(y_tex, lin_sampler, uv + step_uv, 0.0).r;
        let t1 = textureSampleLevel(y_tex, lin_sampler, uv - step_uv, 0.0).r;
        let edge_blend = clamp((grad_len - 0.02) * 1.4, 0.0, 0.32);
        dir_y = mix(base, 0.5 * (t0 + t1), edge_blend);
    }
    let min_y = min(base, min(min(n, s), min(w, e)));
    let max_y = max(base, max(max(n, s), max(w, e)));
    let local_mean = 0.25 * (n + s + w + e);
    let detail = dir_y - local_mean;
    let strength = mix(0.65, 1.15, clamp((effective_scale - 0.8) * 0.8, 0.0, 1.0));
    let rcas = dir_y + detail * strength;
    let budget = 0.16 * (max_y - min_y) + 0.035;
    return clamp(rcas, max(0.0, min_y - budget), min(1.0, max_y + budget));
}

// Anime4K-inspired dark-line reconstruction & edge-aware sharpening on luma.
// Sharpens and subtly deepens cel-shaded dark outlines while allowing a small
// controlled overshoot envelope so thin lines actually gain crispness.
fn sample_luma_anime4k(uv: vec2<f32>, effective_scale: f32) -> f32 {
    let base = sample_luma_smooth(uv, effective_scale);
    if effective_scale < 0.50 {
        return base;
    }
    let px = 1.0 / vec2<f32>(textureDimensions(y_tex, 0));
    let tl = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(-px.x, -px.y), 0.0).r;
    let tc = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(  0.0, -px.y), 0.0).r;
    let tr = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>( px.x, -px.y), 0.0).r;
    let ml = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(-px.x,   0.0), 0.0).r;
    let mr = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>( px.x,   0.0), 0.0).r;
    let bl = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(-px.x,  px.y), 0.0).r;
    let bc = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>(  0.0,  px.y), 0.0).r;
    let br = textureSampleLevel(y_tex, lin_sampler, uv + vec2<f32>( px.x,  px.y), 0.0).r;

    let gx = (tr + 2.0 * mr + br) - (tl + 2.0 * ml + bl);
    let gy = (bl + 2.0 * bc + br) - (tl + 2.0 * tc + tr);
    let grad = length(vec2<f32>(gx, gy));

    let min_cross = min(base, min(min(tc, bc), min(ml, mr)));
    let max_cross = max(base, max(max(tc, bc), max(ml, mr)));
    let min_3x3 = min(min_cross, min(min(tl, tr), min(bl, br)));
    let max_3x3 = max(max_cross, max(max(tl, tr), max(bl, br)));

    let scale_gain = clamp(0.55 + (effective_scale - 0.5) * 0.45, 0.55, 1.15);
    let local_mean = 0.25 * (tc + bc + ml + mr);
    let detail = base - local_mean;
    let line_push = clamp(grad * 0.75, 0.0, 0.65);
    var out_y = base + detail * (0.95 + line_push) * scale_gain;
    if detail < -0.008 && grad > 0.04 {
        out_y -= clamp(grad * 0.18, 0.0, 0.14) * scale_gain;
    }
    let range = max_3x3 - min_3x3;
    let lo = max(0.0, min_3x3 - 0.18 * range - 0.02);
    let hi = min(1.0, max_3x3 + 0.12 * range + 0.02);
    return clamp(out_y, lo, hi);
}

fn sample_luma_upscaled(uv: vec2<f32>, effective_scale: f32) -> f32 {
    let mode = u.extra.x;
    if mode < 0.5 {
        return sample_luma_smooth(uv, effective_scale);
    } else if mode < 1.5 {
        return sample_luma_cas(uv, effective_scale);
    } else if mode < 2.5 {
        return sample_luma_fsr(uv, effective_scale);
    }
    return sample_luma_anime4k(uv, effective_scale);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let blend = u.params.w;
    let eff_scale = max(u.flags.y, 0.001);
    var signal: vec3<f32>;
    if blend <= 0.004 {
        let y_s = sample_luma_upscaled(in.uv, eff_scale);
        let uv_s = textureSampleLevel(uv_tex, lin_sampler, in.uv, 0.0).rg;
        signal = yuv_to_signal_rgb(y_s, uv_s.x, uv_s.y);
    } else if blend >= 0.996 {
        let y_s = textureSampleLevel(y_tex, near_sampler, in.uv, 0.0).r;
        let uv_s = textureSampleLevel(uv_tex, near_sampler, in.uv, 0.0).rg;
        signal = yuv_to_signal_rgb(y_s, uv_s.x, uv_s.y);
    } else {
        let y_smooth = sample_luma_upscaled(in.uv, eff_scale);
        let uv_lin = textureSampleLevel(uv_tex, lin_sampler, in.uv, 0.0).rg;
        let rgb_smooth = yuv_to_signal_rgb(y_smooth, uv_lin.x, uv_lin.y);
        let y_near = textureSampleLevel(y_tex, near_sampler, in.uv, 0.0).r;
        let uv_near = textureSampleLevel(uv_tex, near_sampler, in.uv, 0.0).rg;
        let rgb_near = yuv_to_signal_rgb(y_near, uv_near.x, uv_near.y);
        signal = mix(rgb_smooth, rgb_near, blend);
    }

    let transfer_mode = u.flags.w;
    if transfer_mode < 0.5 {
        // Fast SDR path (zero HDR overhead).
        if u.hdr.x > 0.5 {
            // Native scRGB target: SDR white maps to sdr_white_nits / 80.0.
            return vec4<f32>(linear_from_gamma_rgb(signal) * (u.hdr.z / 80.0), 1.0);
        }
        if u.flags.x > 0.5 {
            return vec4<f32>(linear_from_gamma_rgb(signal), 1.0);
        }
        return vec4<f32>(signal, 1.0);
    }

    // HDR / Linear color pipeline: EOTF -> linear display nits.
    var lin_nits: vec3<f32>;
    if transfer_mode < 1.5 {
        lin_nits = pq_eotf_nits(signal);
    } else if transfer_mode < 2.5 {
        lin_nits = hlg_eotf_nits(signal);
    } else {
        lin_nits = signal * u.hdr.z;
    }

    // Native HDR scRGB output (`Rgba16Float`, linear BT.709 primaries where 1.0 = 80 nits).
    if u.hdr.x > 0.5 {
        if u.hdr.y > 0.5 {
            lin_nits = bt2020_to_bt709(lin_nits);
        }
        return vec4<f32>(lin_nits / 80.0, 1.0);
    }

    // SDR display path: ITU-R BT.2390 EETF perceptual tone mapping -> BT.709.
    let sdr_white = max(u.hdr.z, 80.0);
    let src_peak = max(u.hdr.w, sdr_white);
    let peak = max(lin_nits.r, max(lin_nits.g, lin_nits.b));
    var mapped_nits = lin_nits;
    if peak > 1e-4 {
        let out_peak = bt2390_eetf_nits(peak, src_peak, sdr_white);
        mapped_nits = lin_nits * (out_peak / peak);
    }
    var lin_sdr = mapped_nits / sdr_white;
    if u.hdr.y > 0.5 {
        lin_sdr = gamut_map_bt2020_to_bt709(lin_sdr);
    } else {
        lin_sdr = clamp(lin_sdr, vec3<f32>(0.0), vec3<f32>(1.0));
    }
    if u.flags.x > 0.5 {
        return vec4<f32>(lin_sdr, 1.0);
    }
    return vec4<f32>(gamma_from_linear_rgb(lin_sdr), 1.0);
}
"#;

/// Builds a memory-optimized `wgpu` configuration for `eframe::NativeOptions`:
/// - `wgpu::MemoryHints::MemoryUsage` to prevent oversized DX12/Vulkan heap blocks;
/// - `desired_maximum_frame_latency = Some(1)` for lower swapchain RAM and latency;
/// - `PowerPreference::LowPower` by default (respecting `WGPU_POWER_PREF` env override)
///   so hybrid-GPU laptops stay quiet and cool (AGENTS.md invariant 5);
/// - requests optional `TEXTURE_FORMAT_16BIT_NORM` when supported by the GPU so
///   10-bit P010 HDR videos upload directly to `R16Unorm` / `Rg16Unorm` textures.
pub fn build_low_ram_wgpu_options() -> WgpuConfiguration {
    let setup = WgpuSetupCreateNew {
        power_preference: wgpu::PowerPreference::from_env()
            .unwrap_or(wgpu::PowerPreference::LowPower),
        device_descriptor: Arc::new(|adapter| {
            let is_gl = adapter.get_info().backend == wgpu::Backend::Gl;
            let base_limits = if is_gl {
                wgpu::Limits::downlevel_webgl2_defaults()
            } else {
                wgpu::Limits::default()
            };
            let adapter_max_dim = adapter.limits().max_texture_dimension_2d;
            let max_texture_dimension_2d = adapter_max_dim.clamp(2048, 16384);
            let optional_features = adapter.features() & wgpu::Features::TEXTURE_FORMAT_16BIT_NORM;
            wgpu::DeviceDescriptor {
                label: Some("stanish-view wgpu device"),
                required_features: optional_features,
                required_limits: wgpu::Limits {
                    max_texture_dimension_2d,
                    ..base_limits
                },
                memory_hints: wgpu::MemoryHints::MemoryUsage,
                trace: wgpu::Trace::Off,
            }
        }),
        ..WgpuSetupCreateNew::default()
    };
    WgpuConfiguration {
        desired_maximum_frame_latency: Some(1),
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..WgpuConfiguration::default()
    }
}

/// Returns `true` when the active `wgpu` device supports 16-bit normalized
/// textures (`R16Unorm` / `Rg16Unorm`) for native 10-bit P010 video upload.
pub fn supports_p010_textures(render_state: &RenderState) -> bool {
    render_state
        .device
        .features()
        .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
}

/// Per-video GPU texture and uniform slot so multiple independent videos
/// (e.g. side-by-side AB comparison) can render within the same frame without
/// overwriting each other's textures or uniform buffer.
struct Nv12Slot {
    uniform_buffer: wgpu::Buffer,
    y_texture: Option<wgpu::Texture>,
    uv_texture: Option<wgpu::Texture>,
    bind_group: Option<wgpu::BindGroup>,
    texture_dims: (u32, u32),
    texture_format: VideoFrameFormat,
    uploaded_key: Option<(usize, u64, u64, u64)>,
}

impl Nv12Slot {
    fn new(device: &wgpu::Device) -> Self {
        let uniform_buffer = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("stanish-nv12-uniforms"),
            size: UNIFORM_BYTES as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Self {
            uniform_buffer,
            y_texture: None,
            uv_texture: None,
            bind_group: None,
            texture_dims: (0, 0),
            texture_format: VideoFrameFormat::Nv12,
            uploaded_key: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_textures(
        &mut self,
        device: &wgpu::Device,
        bind_group_layout: &wgpu::BindGroupLayout,
        linear_sampler: &wgpu::Sampler,
        nearest_sampler: &wgpu::Sampler,
        width: u32,
        height: u32,
        format: VideoFrameFormat,
    ) {
        if width < 2 || height < 2 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return;
        }
        if self.texture_dims == (width, height)
            && self.texture_format == format
            && self.bind_group.is_some()
        {
            return;
        }
        self.release_textures();
        let (y_format, uv_format) = match format {
            VideoFrameFormat::P010 => (
                wgpu::TextureFormat::R16Unorm,
                wgpu::TextureFormat::Rg16Unorm,
            ),
            _ => (wgpu::TextureFormat::R8Unorm, wgpu::TextureFormat::Rg8Unorm),
        };
        let y_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("stanish-nv12-y"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: y_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let uv_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("stanish-nv12-uv"),
            size: wgpu::Extent3d {
                width: width / 2,
                height: height / 2,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: uv_format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let y_view = y_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let uv_view = uv_tex.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("stanish-nv12-bg"),
            layout: bind_group_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: self.uniform_buffer.as_entire_binding(),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&y_view),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&uv_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::Sampler(linear_sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 4,
                    resource: wgpu::BindingResource::Sampler(nearest_sampler),
                },
            ],
        });
        self.y_texture = Some(y_tex);
        self.uv_texture = Some(uv_tex);
        self.bind_group = Some(bind_group);
        self.texture_dims = (width, height);
        self.texture_format = format;
        self.uploaded_key = None;
    }

    fn release_textures(&mut self) {
        if let Some(tex) = self.y_texture.take() {
            tex.destroy();
        }
        if let Some(tex) = self.uv_texture.take() {
            tex.destroy();
        }
        self.bind_group = None;
        self.texture_dims = (0, 0);
        self.uploaded_key = None;
    }
}

/// Persistent GPU resources stored inside `egui_wgpu::Renderer::callback_resources`.
pub struct Nv12VideoResources {
    pipeline: wgpu::RenderPipeline,
    bind_group_layout: wgpu::BindGroupLayout,
    linear_sampler: wgpu::Sampler,
    nearest_sampler: wgpu::Sampler,
    target_is_srgb: bool,
    target_is_hdr_scrgb: bool,
    slots: HashMap<u64, Nv12Slot>,
}

impl Nv12VideoResources {
    #[cfg(test)]
    pub(crate) fn new_for_test(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        Self::new(device, target_format)
    }

    fn new(device: &wgpu::Device, target_format: wgpu::TextureFormat) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("stanish-nv12-shader"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(NV12_SHADER_WGSL)),
        });
        let linear_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("stanish-nv12-linear"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let nearest_sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("stanish-nv12-nearest"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Nearest,
            min_filter: wgpu::FilterMode::Nearest,
            mipmap_filter: wgpu::FilterMode::Nearest,
            ..Default::default()
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("stanish-nv12-bgl"),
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
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("stanish-nv12-pipeline-layout"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("stanish-nv12-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                buffers: &[],
                compilation_options: wgpu::PipelineCompilationOptions::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: target_format,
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
            pipeline,
            bind_group_layout,
            linear_sampler,
            nearest_sampler,
            target_is_srgb: target_format.is_srgb(),
            target_is_hdr_scrgb: matches!(target_format, wgpu::TextureFormat::Rgba16Float),
            slots: HashMap::new(),
        }
    }

    /// Destroys GPU textures for a single video slot and removes it.
    pub fn release_slot(&mut self, slot_id: u64) {
        if let Some(mut slot) = self.slots.remove(&slot_id) {
            slot.release_textures();
            slot.uniform_buffer.destroy();
        }
    }

    /// Destroys all active GPU Y and UV textures immediately when leaving video playback.
    pub fn release_textures(&mut self) {
        for (_, mut slot) in self.slots.drain() {
            slot.release_textures();
            slot.uniform_buffer.destroy();
        }
    }
}

/// Registers the NV12 GPU shader pipeline inside `render_state`'s callback resources.
pub fn init_nv12_renderer(render_state: &RenderState) {
    let resources = Nv12VideoResources::new(&render_state.device, render_state.target_format);
    render_state
        .renderer
        .write()
        .callback_resources
        .insert(resources);
}

/// Releases active NV12 GPU textures (e.g. when switching back to still images)
/// and polls the device so DX12/Vulkan/Metal reclaim VRAM immediately.
pub fn release_nv12_textures(render_state: &RenderState) {
    let mut renderer = render_state.renderer.write();
    if let Some(resources) = renderer.callback_resources.get_mut::<Nv12VideoResources>() {
        resources.release_textures();
    }
    let _ = render_state.device.poll(wgpu::PollType::Poll);
}

/// Releases GPU textures for a single NV12 video slot (e.g. closing side B of
/// dual-video AB comparison) without disturbing other active slots.
#[allow(dead_code)]
pub fn release_nv12_slot(render_state: &RenderState, slot_id: u64) {
    let mut renderer = render_state.renderer.write();
    if let Some(resources) = renderer.callback_resources.get_mut::<Nv12VideoResources>() {
        resources.release_slot(slot_id);
    }
    let _ = render_state.device.poll(wgpu::PollType::Poll);
}

/// Computes the clipped on-screen rectangle and corresponding normalized UV
/// sub-rectangle for drawing an image/video of `image_rect` clipped to
/// `bg_viewport`. Returns `None` when completely outside the viewport.
pub fn clipped_uv_rect(image_rect: Rect, bg_viewport: Rect) -> Option<(Rect, [f32; 4])> {
    if image_rect.width() <= 0.0
        || image_rect.height() <= 0.0
        || bg_viewport.width() <= 0.0
        || bg_viewport.height() <= 0.0
    {
        return None;
    }
    let visible = image_rect.intersect(bg_viewport);
    if visible.width() <= 0.0 || visible.height() <= 0.0 {
        return None;
    }
    let u0 = ((visible.min.x - image_rect.min.x) / image_rect.width()).clamp(0.0, 1.0);
    let v0 = ((visible.min.y - image_rect.min.y) / image_rect.height()).clamp(0.0, 1.0);
    let u1 = ((visible.max.x - image_rect.min.x) / image_rect.width()).clamp(0.0, 1.0);
    let v1 = ((visible.max.y - image_rect.min.y) / image_rect.height()).clamp(0.0, 1.0);
    Some((visible, [u0, v0, u1, v1]))
}

/// Packs uniform floats into a 96-byte array without `unsafe` or `bytemuck`.
#[allow(clippy::too_many_arguments)]
pub fn pack_nv12_uniforms(
    uv_rect: [f32; 4],
    format: VideoFrameFormat,
    color: VideoColorInfo,
    pixel_blend: f32,
    effective_scale: f32,
    target_is_srgb: bool,
    target_is_hdr_scrgb: bool,
    hdr10_plus_peak_nits: Option<f32>,
    upscaler: VideoUpscalerMode,
) -> [u8; UNIFORM_BYTES] {
    let (y_bias, y_scale, uv_scale, uv_center) = match (format, color.range) {
        (VideoFrameFormat::P010, ColorRange::Tv) => (
            4096.0_f32 / 65535.0,
            65535.0_f32 / 56064.0,
            65535.0_f32 / 57344.0,
            32768.0_f32 / 65535.0,
        ),
        (VideoFrameFormat::P010, ColorRange::Pc) => (
            0.0_f32,
            65535.0_f32 / 65472.0,
            65535.0_f32 / 65472.0,
            32768.0_f32 / 65535.0,
        ),
        (_, ColorRange::Tv) => (
            16.0_f32 / 255.0,
            255.0_f32 / 219.0,
            255.0_f32 / 224.0,
            128.0_f32 / 255.0,
        ),
        (_, ColorRange::Pc) => (0.0_f32, 1.0_f32, 1.0_f32, 128.0_f32 / 255.0),
    };
    let (cr_r, cb_g, cr_g, cb_b) = match color.matrix {
        ColorMatrix::Bt601 => (1.402_f32, -0.344_136_f32, -0.714_136_f32, 1.772_f32),
        ColorMatrix::Bt709 => (1.5748_f32, -0.187_324_f32, -0.468_124_f32, 1.8556_f32),
        ColorMatrix::Bt2020 => (1.4746_f32, -0.164_553_f32, -0.571_353_f32, 1.8814_f32),
    };
    let transfer_mode = match color.transfer {
        TransferFunc::Srgb => 0.0_f32,
        TransferFunc::Pq => 1.0_f32,
        TransferFunc::Hlg => 2.0_f32,
        TransferFunc::Linear => 3.0_f32,
    };
    let gamut_bt2020_to_709 = if color.matrix == ColorMatrix::Bt2020 {
        1.0_f32
    } else {
        0.0_f32
    };
    let sdr_white_nits = 203.0_f32;
    let source_peak_nits = hdr10_plus_peak_nits
        .filter(|v| v.is_finite() && *v > 0.0)
        .or_else(|| color.hdr.and_then(|h| h.effective_peak_nits()))
        .unwrap_or(1000.0)
        .max(sdr_white_nits);
    let safe_scale = if effective_scale.is_finite() {
        effective_scale.max(0.001)
    } else {
        1.0
    };
    let upscaler_mode = match upscaler {
        VideoUpscalerMode::Off => 0.0_f32,
        VideoUpscalerMode::Cas => 1.0_f32,
        VideoUpscalerMode::Fsr | VideoUpscalerMode::RtxVsr => 2.0_f32,
        VideoUpscalerMode::Anime4k => 3.0_f32,
    };
    let floats: [f32; 24] = [
        uv_rect[0],
        uv_rect[1],
        uv_rect[2],
        uv_rect[3],
        y_bias,
        y_scale,
        uv_scale,
        pixel_blend.clamp(0.0, 1.0),
        cr_r,
        cb_g,
        cr_g,
        cb_b,
        if target_is_srgb { 1.0 } else { 0.0 },
        safe_scale,
        uv_center,
        transfer_mode,
        if target_is_hdr_scrgb { 1.0 } else { 0.0 },
        gamut_bt2020_to_709,
        sdr_white_nits,
        source_peak_nits,
        upscaler_mode,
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

struct Nv12PaintCallback {
    slot_id: u64,
    frame: Arc<DecodedVideoFrame>,
    color: VideoColorInfo,
    uv_rect: [f32; 4],
    pixel_blend: f32,
    effective_scale: f32,
    upscaler: VideoUpscalerMode,
}

impl CallbackTrait for Nv12PaintCallback {
    fn prepare(
        &self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        _screen_descriptor: &ScreenDescriptor,
        _egui_encoder: &mut wgpu::CommandEncoder,
        callback_resources: &mut CallbackResources,
    ) -> Vec<wgpu::CommandBuffer> {
        let Some(resources) = callback_resources.get_mut::<Nv12VideoResources>() else {
            return Vec::new();
        };
        let (y_plane, uv_plane, bytes_per_row) = match self.frame.format {
            VideoFrameFormat::Nv12 => {
                let Some((y, uv)) = self.frame.nv12_planes() else {
                    return Vec::new();
                };
                (y, uv, self.frame.width)
            }
            VideoFrameFormat::P010 => {
                if !device
                    .features()
                    .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
                {
                    return Vec::new();
                }
                let Some((y, uv)) = self.frame.p010_planes() else {
                    return Vec::new();
                };
                (y, uv, self.frame.width.saturating_mul(2))
            }
            VideoFrameFormat::Rgba8 => return Vec::new(),
        };
        let width = self.frame.width;
        let height = self.frame.height;
        let bind_group_layout = &resources.bind_group_layout;
        let linear_sampler = &resources.linear_sampler;
        let nearest_sampler = &resources.nearest_sampler;
        let target_is_srgb = resources.target_is_srgb;
        let target_is_hdr_scrgb = resources.target_is_hdr_scrgb;
        let slot = resources
            .slots
            .entry(self.slot_id)
            .or_insert_with(|| Nv12Slot::new(device));
        slot.ensure_textures(
            device,
            bind_group_layout,
            linear_sampler,
            nearest_sampler,
            width,
            height,
            self.frame.format,
        );

        let key = (
            Arc::as_ptr(&self.frame) as usize,
            self.frame.session_id.get(),
            self.frame.frame_index,
            self.frame.pts_ns,
        );
        if slot.uploaded_key != Some(key) {
            if let (Some(y_tex), Some(uv_tex)) = (slot.y_texture.as_ref(), slot.uv_texture.as_ref())
            {
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: y_tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    y_plane,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(height),
                    },
                    wgpu::Extent3d {
                        width,
                        height,
                        depth_or_array_layers: 1,
                    },
                );
                queue.write_texture(
                    wgpu::TexelCopyTextureInfo {
                        texture: uv_tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d::ZERO,
                        aspect: wgpu::TextureAspect::All,
                    },
                    uv_plane,
                    wgpu::TexelCopyBufferLayout {
                        offset: 0,
                        bytes_per_row: Some(bytes_per_row),
                        rows_per_image: Some(height / 2),
                    },
                    wgpu::Extent3d {
                        width: width / 2,
                        height: height / 2,
                        depth_or_array_layers: 1,
                    },
                );
                slot.uploaded_key = Some(key);
            }
        }
        let uniform_bytes = pack_nv12_uniforms(
            self.uv_rect,
            self.frame.format,
            self.color,
            self.pixel_blend,
            self.effective_scale,
            target_is_srgb,
            target_is_hdr_scrgb,
            self.frame.hdr10_plus_peak_nits(),
            self.upscaler,
        );
        queue.write_buffer(&slot.uniform_buffer, 0, &uniform_bytes);
        Vec::new()
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        render_pass: &mut wgpu::RenderPass<'static>,
        callback_resources: &CallbackResources,
    ) {
        let Some(resources) = callback_resources.get::<Nv12VideoResources>() else {
            return;
        };
        let Some(bind_group) = resources
            .slots
            .get(&self.slot_id)
            .and_then(|slot| slot.bind_group.as_ref())
        else {
            return;
        };
        render_pass.set_pipeline(&resources.pipeline);
        render_pass.set_bind_group(0, bind_group, &[]);
        render_pass.draw(0..6, 0..1);
    }
}

/// Issues an `egui_wgpu` paint callback rendering `frame` (NV12) inside
/// `image_rect` clipped to `bg_viewport` using the primary video slot (`0`).
#[allow(clippy::too_many_arguments)]
pub fn paint_nv12_frame(
    painter: &egui::Painter,
    frame: Arc<DecodedVideoFrame>,
    color: VideoColorInfo,
    image_rect: Rect,
    bg_viewport: Rect,
    pixel_blend: f32,
    effective_scale: f32,
    upscaler: VideoUpscalerMode,
) {
    paint_nv12_frame_in_slot(
        painter,
        0,
        frame,
        color,
        image_rect,
        bg_viewport,
        pixel_blend,
        effective_scale,
        upscaler,
    );
}

/// Issues an `egui_wgpu` paint callback rendering `frame` (NV12) in an
/// explicit `slot_id` so two independent videos can render side-by-side in one
/// frame without overwriting each other's textures or uniforms.
#[allow(clippy::too_many_arguments)]
pub fn paint_nv12_frame_in_slot(
    painter: &egui::Painter,
    slot_id: u64,
    frame: Arc<DecodedVideoFrame>,
    color: VideoColorInfo,
    image_rect: Rect,
    bg_viewport: Rect,
    pixel_blend: f32,
    effective_scale: f32,
    upscaler: VideoUpscalerMode,
) {
    let Some((visible_rect, uv_rect)) = clipped_uv_rect(image_rect, bg_viewport) else {
        return;
    };
    let callback = Callback::new_paint_callback(
        visible_rect,
        Nv12PaintCallback {
            slot_id,
            frame,
            color,
            uv_rect,
            pixel_blend,
            effective_scale,
            upscaler,
        },
    );
    painter.with_clip_rect(bg_viewport).add(callback);
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Pos2, Vec2};

    #[test]
    fn clipped_uv_rect_maps_zoomed_subregion_and_rejects_offscreen() {
        let bg = Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(100.0, 100.0));
        let full = Rect::from_min_size(Pos2::new(-100.0, -50.0), Vec2::new(400.0, 200.0));
        let (vis, uv) = clipped_uv_rect(full, bg).unwrap();
        assert_eq!(vis, bg);
        assert!((uv[0] - 0.25).abs() < 1e-5);
        assert!((uv[1] - 0.25).abs() < 1e-5);
        assert!((uv[2] - 0.50).abs() < 1e-5);
        assert!((uv[3] - 0.75).abs() < 1e-5);

        let offscreen = Rect::from_min_size(Pos2::new(200.0, 200.0), Vec2::new(50.0, 50.0));
        assert!(clipped_uv_rect(offscreen, bg).is_none());
    }

    #[test]
    fn pack_nv12_uniforms_encodes_matrix_range_and_blend() {
        let color = VideoColorInfo {
            matrix: ColorMatrix::Bt709,
            range: ColorRange::Tv,
            ..VideoColorInfo::default()
        };
        let bytes = pack_nv12_uniforms(
            [0.0, 0.0, 1.0, 1.0],
            VideoFrameFormat::Nv12,
            color,
            0.5,
            0.78,
            false,
            false,
            None,
            VideoUpscalerMode::Cas,
        );
        assert_eq!(bytes.len(), UNIFORM_BYTES);
        let blend = f32::from_ne_bytes(bytes[28..32].try_into().unwrap());
        assert!((blend - 0.5).abs() < 1e-6);
        let cr_r = f32::from_ne_bytes(bytes[32..36].try_into().unwrap());
        assert!((cr_r - 1.5748).abs() < 1e-4);
        let is_srgb = f32::from_ne_bytes(bytes[48..52].try_into().unwrap());
        assert_eq!(is_srgb, 0.0);
        let eff_scale = f32::from_ne_bytes(bytes[52..56].try_into().unwrap());
        assert!((eff_scale - 0.78).abs() < 1e-5);
        let uv_center = f32::from_ne_bytes(bytes[56..60].try_into().unwrap());
        assert!((uv_center - (128.0 / 255.0)).abs() < 1e-5);
        let transfer_mode = f32::from_ne_bytes(bytes[60..64].try_into().unwrap());
        assert_eq!(transfer_mode, 0.0);
        let upscaler_mode = f32::from_ne_bytes(bytes[80..84].try_into().unwrap());
        assert_eq!(upscaler_mode, 1.0);
    }

    #[test]
    fn pack_p010_hdr_uniforms_encodes_16bit_norm_and_pq_flags() {
        let color = VideoColorInfo {
            matrix: ColorMatrix::Bt2020,
            range: ColorRange::Tv,
            transfer: TransferFunc::Pq,
            ..VideoColorInfo::default()
        };
        let bytes = pack_nv12_uniforms(
            [0.0, 0.0, 1.0, 1.0],
            VideoFrameFormat::P010,
            color,
            0.0,
            1.0,
            false,
            false,
            Some(2450.0),
            VideoUpscalerMode::Anime4k,
        );
        assert_eq!(bytes.len(), UNIFORM_BYTES);
        let y_bias = f32::from_ne_bytes(bytes[16..20].try_into().unwrap());
        assert!((y_bias - (4096.0 / 65535.0)).abs() < 1e-6);
        let uv_center = f32::from_ne_bytes(bytes[56..60].try_into().unwrap());
        assert!((uv_center - (32768.0 / 65535.0)).abs() < 1e-6);
        let transfer_mode = f32::from_ne_bytes(bytes[60..64].try_into().unwrap());
        assert_eq!(transfer_mode, 1.0);
        let hdr_scrgb = f32::from_ne_bytes(bytes[64..68].try_into().unwrap());
        assert_eq!(hdr_scrgb, 0.0);
        let gamut_2020 = f32::from_ne_bytes(bytes[68..72].try_into().unwrap());
        assert_eq!(gamut_2020, 1.0);
        let sdr_white = f32::from_ne_bytes(bytes[72..76].try_into().unwrap());
        assert!((sdr_white - 203.0).abs() < 1e-4);
        let src_peak = f32::from_ne_bytes(bytes[76..80].try_into().unwrap());
        assert!((src_peak - 2450.0).abs() < 1e-3);
        let upscaler_mode = f32::from_ne_bytes(bytes[80..84].try_into().unwrap());
        assert_eq!(upscaler_mode, 3.0);
    }
}
