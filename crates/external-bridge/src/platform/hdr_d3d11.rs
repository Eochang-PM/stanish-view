//! Windows native HDR10 (`DXGI_FORMAT_R10G10B10A2_UNORM` + `PQ BT.2020`)
//! D3D11 overlay presenter with zero artificial tone-mapping or brightness cap.
//!
//! Design goals:
//! - Detects whether Windows HDR is currently enabled on the monitor hosting
//!   the viewer window via `IDXGIOutput6::GetDesc1()`.
//! - Presents 10-bit PQ BT.2020 frames directly to a 10-bit `R10G10B10A2_UNORM`
//!   `DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020` swapchain with **no software
//!   tone-mapping, no contrast/saturation boost, and no 1000-nit hard clamp**
//!   (future-proof for HDR400, HDR1000, HDR1400, and 4000+ nit displays).
//! - Forwards the video's exact SMPTE ST 2086 mastering display metadata and
//!   CTA-861.3 MaxCLL/MaxFALL via `IDXGISwapChain4::SetHDRMetaData`.
//! - Converts HLG (ARIB STD-B67) mathematically to PQ BT.2020 without extra
//!   seasoning so HLG streams also play natively in HDR.

/// Live HDR capability/state of the monitor hosting the viewer window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HdrDisplayInfo {
    /// `true` when Windows HDR (Advanced Color / PQ BT.2020) is active on the monitor.
    pub hdr_active: bool,
    /// Monitor's reported peak luminance in nits (e.g. 1000.0, 1400.0), or 0.0 if unknown.
    pub max_luminance_nits: f32,
    /// Monitor's reported minimum luminance in nits.
    pub min_luminance_nits: f32,
}

impl Default for HdrDisplayInfo {
    fn default() -> Self {
        Self {
            hdr_active: false,
            max_luminance_nits: 0.0,
            min_luminance_nits: 0.0,
        }
    }
}

/// Primaries in 0.00002 CIE 1931 units (`coord * 50_000`): `(R, G, B, White)`.
pub type HdrPrimaries50000 = ([u16; 2], [u16; 2], [u16; 2], [u16; 2]);

/// Static HDR10 mastering & content light-level metadata in DXGI units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Hdr10StaticMetadata {
    /// MaxCLL in 1 nit units (`cd/m^2`).
    pub max_cll_nits: u16,
    /// MaxFALL in 1 nit units (`cd/m^2`).
    pub max_fall_nits: u16,
    /// Max mastering display luminance in 1 nit units (`cd/m^2`).
    pub max_mastering_nits: u32,
    /// Min mastering display luminance in 0.0001 nit units.
    pub min_mastering_ten_thousandths: u32,
    /// Primaries in 0.00002 CIE 1931 units (`coord * 50_000`): `(R, G, B, White)`.
    pub primaries_50000: Option<HdrPrimaries50000>,
}

/// Transfer function of an HDR video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrTransfer {
    Pq,
    Hlg,
}

/// YCbCr matrix of an HDR video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrColorMatrix {
    Bt601,
    Bt709,
    Bt2020,
}

/// YCbCr range of an HDR video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrColorRange {
    Tv,
    Pc,
}

/// Semi-planar pixel format of an uploaded HDR frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrFrameFormat {
    Nv12,
    P010,
}

/// Single decoded Blu-ray PGS bitmap subtitle object for DirectComposition overlay.
#[derive(Clone, Copy)]
pub struct HdrPgsBitmap<'a> {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
    /// Unmultiplied RGBA8 pixels (`width * height * 4` bytes).
    pub rgba: &'a [u8],
}

/// Hover tooltip to composite above the HDR10 video via DirectComposition.
#[derive(Clone, Copy)]
pub struct HdrOverlayTooltip<'a> {
    pub text: &'a str,
    /// Horizontal anchor center in parent-client physical pixels.
    pub anchor_x_px: f32,
}

/// Transparent premultiplied-alpha overlay items composited directly above
/// the native HDR10 video via DirectComposition.
#[derive(Default)]
pub struct HdrOverlayContent<'a> {
    /// Active text subtitle lines (SRT/ASS/VTT).
    pub subtitle_lines: &'a [&'a str],
    /// Active Blu-ray PGS cue key (`Some(start_ns)`) + canvas size + bitmaps.
    pub pgs_cue_key: Option<u64>,
    pub pgs_canvas_size: (u16, u16),
    pub pgs_bitmaps: &'a [HdrPgsBitmap<'a>],
    /// Optional bottom-bar hover tooltip anchored above the bar.
    pub tooltip: Option<HdrOverlayTooltip<'a>>,
    /// True when the viewer is in dark mode (for tooltip surface styling).
    pub dark_mode: bool,
}

/// Per-frame presentation parameters passed from the viewer UI.
pub struct HdrPresentParams<'a> {
    /// Target rectangle in parent-client physical pixels `(x, y, width, height)`.
    pub rect_px: (i32, i32, u32, u32),
    /// Normalized sub-rectangle `[u0, v0, u1, v1]` for zoom/pan clipping.
    pub uv_rect: [f32; 4],
    /// Unique key identifying the decoded frame to skip redundant GPU uploads.
    pub frame_key: (usize, u64, u64, u64),
    pub width: u32,
    pub height: u32,
    pub format: HdrFrameFormat,
    pub y_plane: &'a [u8],
    pub uv_plane: &'a [u8],
    pub matrix: HdrColorMatrix,
    pub range: HdrColorRange,
    pub transfer: HdrTransfer,
    pub metadata: Option<Hdr10StaticMetadata>,
    /// Optional per-frame HDR10+ (SMPTE ST 2094-40) scene peak luminance in nits.
    /// When present and higher than the display's reported peak luminance,
    /// applies faithful ITU-R BT.2390 highlight roll-off above the knee while
    /// keeping everything below the knee (and all scenes fitting inside the
    /// monitor, e.g. HDR1000/HDR1400) bit-exact 1:1 PQ passthrough.
    pub hdr10_plus_peak_nits: Option<f32>,
    /// `0.0` = smooth linear, `1.0` = crisp nearest-neighbor.
    pub pixel_blend: f32,
    /// Display DPI scale factor (`pixels_per_point`).
    pub dpi_scale: f32,
    /// Subtitles and hover tooltips composited above the HDR10 video via DirectComposition.
    pub overlay: HdrOverlayContent<'a>,
}

#[cfg(not(windows))]
pub struct WindowsHdrPresenter;

#[cfg(not(windows))]
impl WindowsHdrPresenter {
    pub fn new(_parent_hwnd: isize) -> Option<Self> {
        None
    }

    pub fn query_display_hdr(&mut self) -> HdrDisplayInfo {
        HdrDisplayInfo::default()
    }

    pub fn present(&mut self, _params: HdrPresentParams<'_>) -> bool {
        false
    }

    pub fn hide(&mut self) {}

    pub fn release_resources(&mut self) {}
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;
    use std::time::{Duration, Instant};

    use windows::core::{s, w, Interface, PCSTR};
    use windows::Win32::Foundation::{HMODULE, HWND};
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT, D2D_POINT_2F, D2D_RECT_F,
        D2D_SIZE_U,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, ID2D1Factory, ID2D1RenderTarget, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
        D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
        D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT,
        D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT,
        D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    };
    use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
    use windows::Win32::Graphics::Direct3D::{
        ID3DBlob, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
        ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
        ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE,
        D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD,
        D3D11_SAMPLER_DESC, D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC,
        D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC,
        D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_VIEWPORT,
    };
    use windows::Win32::Graphics::DirectComposition::{
        DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWriteCreateFactory, IDWriteFactory, DWRITE_FACTORY_TYPE_SHARED,
        DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT_BOLD,
        DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_TEXT_METRICS, DWRITE_WORD_WRAPPING_WRAP,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED,
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIDevice, IDXGIFactory4, IDXGIOutput6, IDXGISurface,
        IDXGISwapChain1, IDXGISwapChain4, DXGI_HDR_METADATA_HDR10, DXGI_HDR_METADATA_TYPE_HDR10,
        DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
        DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};

    use super::{
        Hdr10StaticMetadata, HdrColorMatrix, HdrColorRange, HdrDisplayInfo, HdrFrameFormat,
        HdrOverlayContent, HdrPresentParams, HdrTransfer,
    };

    const DISPLAY_QUERY_INTERVAL: Duration = Duration::from_millis(800);

    /// Pure zero-seasoning HDR10 passthrough HLSL shader.
    ///
    /// - PQ + BT.2020: outputs exact decoded PQ code values (0..10,000 nits)
    ///   verbatim with zero tone-mapping or artificial boost.
    /// - PQ + BT.709: converts linear BT.709 -> BT.2020 and re-encodes PQ
    ///   without altering luminance.
    /// - HLG: applies ARIB STD-B67 EOTF (1000-nit reference) and encodes to PQ
    ///   BT.2020 without extra seasoning.
    const HDR_HLSL: &str = r#"
cbuffer HdrUniforms : register(b0) {
    float4 uv_rect;   // (u0, v0, u1, v1)
    float4 params;    // (y_bias, y_scale, uv_scale, pixel_blend)
    float4 coeffs;    // (cr_r, cb_g, cr_g, cb_b)
    float4 flags;     // (uv_center, transfer_mode, matrix_is_bt2020, unused)
    float4 hdr_dyn;   // (hdr10_plus_peak_nits, display_max_nits, 0, 0)
};

Texture2D<float>  y_tex  : register(t0);
Texture2D<float2> uv_tex : register(t1);
SamplerState lin_samp  : register(s0);
SamplerState near_samp : register(s1);

struct VsOut {
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut vs_main(uint idx : SV_VertexID) {
    float2 positions[6] = {
        float2(-1.0,  1.0),
        float2( 1.0,  1.0),
        float2(-1.0, -1.0),
        float2(-1.0, -1.0),
        float2( 1.0,  1.0),
        float2( 1.0, -1.0)
    };
    float2 tcoords[6] = {
        float2(0.0, 0.0),
        float2(1.0, 0.0),
        float2(0.0, 1.0),
        float2(0.0, 1.0),
        float2(1.0, 0.0),
        float2(1.0, 1.0)
    };
    VsOut o;
    o.pos = float4(positions[idx], 0.0, 1.0);
    o.uv  = lerp(uv_rect.xy, uv_rect.zw, tcoords[idx]);
    return o;
}

float3 yuv_to_signal_rgb(float y_raw, float cb_raw, float cr_raw) {
    float yn = saturate((y_raw - params.x) * params.y);
    float un = clamp((cb_raw - flags.x) * params.z, -0.5, 0.5);
    float vn = clamp((cr_raw - flags.x) * params.z, -0.5, 0.5);
    float r = yn + coeffs.x * vn;
    float g = yn + coeffs.y * un + coeffs.z * vn;
    float b = yn + coeffs.w * un;
    return saturate(float3(r, g, b));
}

float3 pq_eotf_nits(float3 e) {
    const float m1 = 2610.0 / 16384.0;
    const float m2 = (2523.0 / 4096.0) * 128.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = (2413.0 / 4096.0) * 32.0;
    const float c3 = (2392.0 / 4096.0) * 32.0;
    float3 ep = pow(saturate(e), 1.0 / m2);
    float3 num = max(ep - c1, 0.0);
    float3 den = max(c2 - c3 * ep, 1e-6);
    return pow(num / den, 1.0 / m1) * 10000.0;
}

float3 pq_oetf_from_nits(float3 nits) {
    const float m1 = 2610.0 / 16384.0;
    const float m2 = (2523.0 / 4096.0) * 128.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = (2413.0 / 4096.0) * 32.0;
    const float c3 = (2392.0 / 4096.0) * 32.0;
    float3 y = pow(saturate(nits / 10000.0), m1);
    return pow((c1 + c2 * y) / (1.0 + c3 * y), m2);
}

float hlg_inv_oetf_ch(float x) {
    const float a = 0.17883277;
    const float b = 1.0 - 4.0 * a;
    const float c = 0.55991073;
    float v = saturate(x);
    if (v <= 0.5) {
        return (v * v) / 3.0;
    }
    return (exp((v - c) / a) + b) / 12.0;
}

float3 hlg_eotf_nits(float3 e) {
    float3 s = float3(hlg_inv_oetf_ch(e.r), hlg_inv_oetf_ch(e.g), hlg_inv_oetf_ch(e.b));
    float ys = max(0.2627 * s.r + 0.6780 * s.g + 0.0593 * s.b, 1e-6);
    float gain = 1000.0 * pow(ys, 0.2);
    return s * gain;
}

float3 bt709_to_bt2020(float3 rgb) {
    float r = 0.627404 * rgb.r + 0.329283 * rgb.g + 0.043313 * rgb.b;
    float g = 0.069097 * rgb.r + 0.919540 * rgb.g + 0.011362 * rgb.b;
    float b = 0.016391 * rgb.r + 0.088013 * rgb.g + 0.895595 * rgb.b;
    return max(float3(r, g, b), 0.0);
}

float pq_oetf_scalar(float nits) {
    const float m1 = 2610.0 / 16384.0;
    const float m2 = (2523.0 / 4096.0) * 128.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = (2413.0 / 4096.0) * 32.0;
    const float c3 = (2392.0 / 4096.0) * 32.0;
    float y = pow(saturate(nits / 10000.0), m1);
    return pow((c1 + c2 * y) / (1.0 + c3 * y), m2);
}

float bt2390_eetf_nits(float peak_nits, float src_peak_nits, float dst_peak_nits) {
    float lw = max(pq_oetf_scalar(src_peak_nits), 1e-5);
    float max_lum = pq_oetf_scalar(dst_peak_nits) / lw;
    float e1 = saturate(pq_oetf_scalar(peak_nits) / lw);
    float ks = 1.5 * max_lum - 0.5;
    float e2 = e1;
    if (e1 > ks) {
        float t = saturate((e1 - ks) / max(1.0 - ks, 1e-5));
        float t2 = t * t;
        float t3 = t2 * t;
        e2 = (2.0 * t3 - 3.0 * t2 + 1.0) * ks
           + (t3 - 2.0 * t2 + t) * (1.0 - ks)
           + (-2.0 * t3 + 3.0 * t2) * max_lum;
    }
    float pq_out = saturate(e2 * lw);
    return pq_eotf_nits(float3(pq_out, pq_out, pq_out)).x;
}

float4 ps_main(VsOut inp) : SV_Target {
    float blend = params.w;
    float3 signal;
    if (blend <= 0.004) {
        float y_s = y_tex.SampleLevel(lin_samp, inp.uv, 0.0);
        float2 uv_s = uv_tex.SampleLevel(lin_samp, inp.uv, 0.0);
        signal = yuv_to_signal_rgb(y_s, uv_s.x, uv_s.y);
    } else if (blend >= 0.996) {
        float y_s = y_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float2 uv_s = uv_tex.SampleLevel(near_samp, inp.uv, 0.0);
        signal = yuv_to_signal_rgb(y_s, uv_s.x, uv_s.y);
    } else {
        float y_lin = y_tex.SampleLevel(lin_samp, inp.uv, 0.0);
        float2 uv_lin = uv_tex.SampleLevel(lin_samp, inp.uv, 0.0);
        float3 rgb_lin = yuv_to_signal_rgb(y_lin, uv_lin.x, uv_lin.y);
        float y_near = y_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float2 uv_near = uv_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float3 rgb_near = yuv_to_signal_rgb(y_near, uv_near.x, uv_near.y);
        signal = lerp(rgb_lin, rgb_near, blend);
    }

    // PQ (HDR10 / HDR10+): pure 1:1 passthrough by default; only when HDR10+
    // dynamic scene peak exceeds the monitor's capability (e.g. 4000-nit scene
    // on an HDR1000/HDR1400 display) apply overflow-only BT.2390 roll-off above
    // the knee while leaving all midtones and shadows bit-exact 1:1.
    if (flags.y < 1.5) {
        float scene_peak = hdr_dyn.x;
        float disp_max = hdr_dyn.y;
        bool needs_hdr10_plus_rolloff = (scene_peak > 100.0) && (disp_max >= 100.0) && (scene_peak > disp_max * 1.02);
        if (flags.z > 0.5 && !needs_hdr10_plus_rolloff) {
            return float4(signal, 1.0);
        }
        float3 nits = pq_eotf_nits(signal);
        if (flags.z <= 0.5) {
            nits = bt709_to_bt2020(nits);
        }
        if (needs_hdr10_plus_rolloff) {
            float peak = max(nits.r, max(nits.g, nits.b));
            if (peak > 1e-4) {
                float out_peak = bt2390_eetf_nits(peak, scene_peak, disp_max);
                nits *= (out_peak / peak);
            }
        }
        return float4(pq_oetf_from_nits(nits), 1.0);
    }

    // HLG (ARIB STD-B67) -> linear nits -> PQ BT.2020 without extra seasoning.
    float3 nits = hlg_eotf_nits(signal);
    if (flags.z <= 0.5) {
        nits = bt709_to_bt2020(nits);
    }
    return float4(pq_oetf_from_nits(nits), 1.0);
}
"#;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct HdrUniforms {
        uv_rect: [f32; 4],
        params: [f32; 4],
        coeffs: [f32; 4],
        flags: [f32; 4],
        hdr_dyn: [f32; 4],
    }

    /// Compact dirty-check key for the transparent DirectComposition overlay layer.
    #[derive(Debug, Clone, PartialEq, Eq)]
    struct OverlayDirtyKey {
        dims: (u32, u32),
        dpi_milli: u32,
        dark_mode: bool,
        subtitle_text: String,
        pgs_cue_key: Option<u64>,
        pgs_count: usize,
        tooltip_text: Option<String>,
        tooltip_anchor_px: i32,
    }

    fn compile_hlsl(entry: PCSTR, target: PCSTR) -> Option<ID3DBlob> {
        let mut code: Option<ID3DBlob> = None;
        let mut err: Option<ID3DBlob> = None;
        // SAFETY: `HDR_HLSL` is valid UTF-8 ASCII HLSL source; output pointers are valid.
        let hr = unsafe {
            D3DCompile(
                HDR_HLSL.as_ptr() as *const c_void,
                HDR_HLSL.len(),
                None,
                None,
                None,
                entry,
                target,
                0,
                0,
                &mut code,
                Some(&mut err),
            )
        };
        if hr.is_ok() {
            code
        } else {
            None
        }
    }

    fn build_dxgi_hdr10_meta(meta: Option<Hdr10StaticMetadata>) -> DXGI_HDR_METADATA_HDR10 {
        // Default BT.2020 primaries + D65 white point in 0.00002 CIE 1931 units.
        let (r, g, b, w_pt) = meta.and_then(|m| m.primaries_50000).unwrap_or((
            [35400, 14600],
            [8500, 39850],
            [6550, 2300],
            [15635, 16450],
        ));
        let max_mastering = meta
            .map(|m| m.max_mastering_nits)
            .filter(|&v| v > 0)
            .unwrap_or(1000);
        let min_mastering = meta.map(|m| m.min_mastering_ten_thousandths).unwrap_or(50); // 0.005 nits
        let max_cll = meta.map(|m| m.max_cll_nits).unwrap_or(0);
        let max_fall = meta.map(|m| m.max_fall_nits).unwrap_or(0);
        DXGI_HDR_METADATA_HDR10 {
            RedPrimary: r,
            GreenPrimary: g,
            BluePrimary: b,
            WhitePoint: w_pt,
            MaxMasteringLuminance: max_mastering,
            MinMasteringLuminance: min_mastering,
            MaxContentLightLevel: max_cll,
            MaxFrameAverageLightLevel: max_fall,
        }
    }

    struct D3d11Pipeline {
        device: ID3D11Device,
        context: ID3D11DeviceContext,
        factory: IDXGIFactory4,
        dcomp_device: IDCompositionDevice,
        _dcomp_target: IDCompositionTarget,
        _root_visual: IDCompositionVisual,
        video_visual: IDCompositionVisual,
        overlay_visual: IDCompositionVisual,
        swap_chain: IDXGISwapChain4,
        rtv: Option<ID3D11RenderTargetView>,
        d2d_factory: ID2D1Factory,
        dwrite_factory: IDWriteFactory,
        overlay_swap_chain: Option<IDXGISwapChain1>,
        overlay_rt: Option<ID2D1RenderTarget>,
        overlay_dims: (u32, u32),
        overlay_attached: bool,
        overlay_key: Option<OverlayDirtyKey>,
        vs: ID3D11VertexShader,
        ps: ID3D11PixelShader,
        cbuffer: ID3D11Buffer,
        lin_sampler: ID3D11SamplerState,
        near_sampler: ID3D11SamplerState,
        y_tex: Option<ID3D11Texture2D>,
        y_srv: Option<ID3D11ShaderResourceView>,
        uv_tex: Option<ID3D11Texture2D>,
        uv_srv: Option<ID3D11ShaderResourceView>,
        tex_dims: (u32, u32),
        tex_format: HdrFrameFormat,
        swap_dims: (u32, u32),
        last_rect: (i32, i32, u32, u32),
        uploaded_key: Option<(usize, u64, u64, u64)>,
        applied_meta: Option<Option<Hdr10StaticMetadata>>,
        visible: bool,
    }

    impl D3d11Pipeline {
        fn create(parent_hwnd: HWND, init_w: u32, init_h: u32) -> Option<Self> {
            let w = init_w.max(2);
            let h = init_h.max(2);

            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            // SAFETY: Creating hardware D3D11 device with BGRA support for Direct2D/DComp.
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .ok()?;
            let device = device?;
            let context = context?;

            // SAFETY: Creating DXGI factory 1/4 and DirectComposition visual tree.
            let factory: IDXGIFactory4 = unsafe { CreateDXGIFactory1() }.ok()?;
            let dxgi_device: IDXGIDevice = device.cast().ok()?;
            let dcomp_device: IDCompositionDevice =
                unsafe { DCompositionCreateDevice(&dxgi_device) }.ok()?;
            let dcomp_target: IDCompositionTarget =
                unsafe { dcomp_device.CreateTargetForHwnd(parent_hwnd, false) }.ok()?;
            let root_visual = unsafe { dcomp_device.CreateVisual() }.ok()?;
            let video_visual = unsafe { dcomp_device.CreateVisual() }.ok()?;
            let overlay_visual = unsafe { dcomp_device.CreateVisual() }.ok()?;
            unsafe {
                root_visual.AddVisual(&video_visual, false, None).ok()?;
                root_visual
                    .AddVisual(&overlay_visual, true, Some(&video_visual))
                    .ok()?;
                dcomp_target.SetRoot(&root_visual).ok()?;
            }

            let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: DXGI_FORMAT_R10G10B10A2_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            // SAFETY: `device` is live; composition swapchain binds directly to DirectComposition.
            let swap_chain1 =
                unsafe { factory.CreateSwapChainForComposition(&device, &swap_desc, None) }.ok()?;
            let swap_chain: IDXGISwapChain4 = swap_chain1.cast().ok()?;

            // Enable native 10-bit PQ BT.2020 color space on the swapchain.
            // SAFETY: `swap_chain` is live.
            unsafe { swap_chain.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020) }
                .ok()?;

            // SAFETY: Creating Direct2D & DirectWrite factories for the transparent overlay visual.
            let d2d_factory: ID2D1Factory =
                unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }.ok()?;
            let dwrite_factory: IDWriteFactory =
                unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.ok()?;

            let vs_blob = compile_hlsl(s!("vs_main"), s!("vs_5_0"))?;
            let ps_blob = compile_hlsl(s!("ps_main"), s!("ps_5_0"))?;
            let mut vs: Option<ID3D11VertexShader> = None;
            let mut ps: Option<ID3D11PixelShader> = None;
            // SAFETY: Blobs are valid compiled DXBC bytecode.
            unsafe {
                let vs_bytes = std::slice::from_raw_parts(
                    vs_blob.GetBufferPointer() as *const u8,
                    vs_blob.GetBufferSize(),
                );
                let ps_bytes = std::slice::from_raw_parts(
                    ps_blob.GetBufferPointer() as *const u8,
                    ps_blob.GetBufferSize(),
                );
                device
                    .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                    .ok()?;
                device
                    .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                    .ok()?;
            }
            let vs = vs?;
            let ps = ps?;

            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<HdrUniforms>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let mut cbuffer: Option<ID3D11Buffer> = None;
            // SAFETY: Valid constant buffer descriptor.
            unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut cbuffer)) }.ok()?;
            let cbuffer = cbuffer?;

            let make_sampler = |filter| -> Option<ID3D11SamplerState> {
                let desc = D3D11_SAMPLER_DESC {
                    Filter: filter,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    ComparisonFunc: D3D11_COMPARISON_NEVER,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                };
                let mut samp: Option<ID3D11SamplerState> = None;
                // SAFETY: Valid sampler descriptor.
                unsafe { device.CreateSamplerState(&desc, Some(&mut samp)) }.ok()?;
                samp
            };
            let lin_sampler = make_sampler(D3D11_FILTER_MIN_MAG_MIP_LINEAR)?;
            let near_sampler = make_sampler(D3D11_FILTER_MIN_MAG_MIP_POINT)?;

            let mut pipe = Self {
                device,
                context,
                factory,
                dcomp_device,
                _dcomp_target: dcomp_target,
                _root_visual: root_visual,
                video_visual,
                overlay_visual,
                swap_chain,
                rtv: None,
                d2d_factory,
                dwrite_factory,
                overlay_swap_chain: None,
                overlay_rt: None,
                overlay_dims: (0, 0),
                overlay_attached: false,
                overlay_key: None,
                vs,
                ps,
                cbuffer,
                lin_sampler,
                near_sampler,
                y_tex: None,
                y_srv: None,
                uv_tex: None,
                uv_srv: None,
                tex_dims: (0, 0),
                tex_format: HdrFrameFormat::P010,
                swap_dims: (w, h),
                last_rect: (0, 0, 0, 0),
                uploaded_key: None,
                applied_meta: None,
                visible: false,
            };
            pipe.recreate_rtv()?;
            Some(pipe)
        }

        fn recreate_rtv(&mut self) -> Option<()> {
            self.rtv = None;
            // SAFETY: Back buffer 0 is owned by the live swap chain.
            let back_buf: ID3D11Texture2D = unsafe { self.swap_chain.GetBuffer(0) }.ok()?;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            // SAFETY: `back_buf` is a valid swapchain back buffer texture.
            unsafe {
                self.device
                    .CreateRenderTargetView(&back_buf, None, Some(&mut rtv))
            }
            .ok()?;
            self.rtv = rtv;
            Some(())
        }

        fn ensure_swapchain_size(&mut self, w: u32, h: u32) -> bool {
            let w = w.max(2);
            let h = h.max(2);
            if self.swap_dims == (w, h) && self.rtv.is_some() {
                return true;
            }
            // Release RTV before resizing buffers.
            self.rtv = None;
            unsafe {
                self.context.OMSetRenderTargets(None, None);
            }
            // SAFETY: All outstanding back-buffer references have been released.
            let hr = unsafe {
                self.swap_chain.ResizeBuffers(
                    2,
                    w,
                    h,
                    DXGI_FORMAT_R10G10B10A2_UNORM,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )
            };
            if hr.is_err() {
                return false;
            }
            self.swap_dims = (w, h);
            self.recreate_rtv().is_some()
        }

        fn ensure_video_textures(&mut self, w: u32, h: u32, fmt: HdrFrameFormat) -> bool {
            if w < 2 || h < 2 || !w.is_multiple_of(2) || !h.is_multiple_of(2) {
                return false;
            }
            if self.tex_dims == (w, h)
                && self.tex_format == fmt
                && self.y_tex.is_some()
                && self.uv_tex.is_some()
            {
                return true;
            }
            self.y_tex = None;
            self.y_srv = None;
            self.uv_tex = None;
            self.uv_srv = None;
            self.uploaded_key = None;

            let (y_fmt, uv_fmt): (DXGI_FORMAT, DXGI_FORMAT) = match fmt {
                HdrFrameFormat::P010 => (DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM),
                HdrFrameFormat::Nv12 => (DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM),
            };
            let create_tex_srv =
                |tw: u32,
                 th: u32,
                 format: DXGI_FORMAT|
                 -> Option<(ID3D11Texture2D, ID3D11ShaderResourceView)> {
                    let desc = D3D11_TEXTURE2D_DESC {
                        Width: tw,
                        Height: th,
                        MipLevels: 1,
                        ArraySize: 1,
                        Format: format,
                        SampleDesc: DXGI_SAMPLE_DESC {
                            Count: 1,
                            Quality: 0,
                        },
                        Usage: D3D11_USAGE_DEFAULT,
                        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                        CPUAccessFlags: 0,
                        MiscFlags: 0,
                    };
                    let mut tex: Option<ID3D11Texture2D> = None;
                    // SAFETY: Valid texture descriptor.
                    unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.ok()?;
                    let tex = tex?;
                    let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_SRV {
                                MostDetailedMip: 0,
                                MipLevels: 1,
                            },
                        },
                    };
                    let mut srv: Option<ID3D11ShaderResourceView> = None;
                    // SAFETY: `tex` is live and matches `srv_desc`.
                    unsafe {
                        self.device
                            .CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))
                    }
                    .ok()?;
                    Some((tex, srv?))
                };
            let Some((y_tex, y_srv)) = create_tex_srv(w, h, y_fmt) else {
                return false;
            };
            let Some((uv_tex, uv_srv)) = create_tex_srv(w / 2, h / 2, uv_fmt) else {
                return false;
            };
            self.y_tex = Some(y_tex);
            self.y_srv = Some(y_srv);
            self.uv_tex = Some(uv_tex);
            self.uv_srv = Some(uv_srv);
            self.tex_dims = (w, h);
            self.tex_format = fmt;
            true
        }

        fn apply_hdr_metadata_if_needed(&mut self, meta: Option<Hdr10StaticMetadata>) {
            if self.applied_meta == Some(meta) {
                return;
            }
            let dxgi_meta = build_dxgi_hdr10_meta(meta);
            // SAFETY: `dxgi_meta` is a plain C struct of `size_of::<DXGI_HDR_METADATA_HDR10>()` bytes.
            let _ = unsafe {
                let meta_bytes = std::slice::from_raw_parts(
                    &dxgi_meta as *const DXGI_HDR_METADATA_HDR10 as *const u8,
                    std::mem::size_of::<DXGI_HDR_METADATA_HDR10>(),
                );
                self.swap_chain
                    .SetHDRMetaData(DXGI_HDR_METADATA_TYPE_HDR10, Some(meta_bytes))
            };
            self.applied_meta = Some(meta);
        }

        fn ensure_overlay_surface(&mut self, w: u32, h: u32) -> bool {
            let w = w.max(2);
            let h = h.max(2);
            if self.overlay_swap_chain.is_some()
                && self.overlay_dims == (w, h)
                && self.overlay_rt.is_some()
            {
                return true;
            }
            self.overlay_rt = None;
            if let Some(sc) = self.overlay_swap_chain.as_ref() {
                // SAFETY: Render target was dropped above so no backbuffer references remain.
                let hr = unsafe {
                    sc.ResizeBuffers(2, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SWAP_CHAIN_FLAG(0))
                };
                if hr.is_err() {
                    self.overlay_swap_chain = None;
                    self.overlay_dims = (0, 0);
                    return false;
                }
            } else {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: w,
                    Height: h,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    Flags: 0,
                };
                // SAFETY: Creating premultiplied-alpha composition swapchain for overlay visual.
                let Ok(sc) = (unsafe {
                    self.factory
                        .CreateSwapChainForComposition(&self.device, &desc, None)
                }) else {
                    return false;
                };
                self.overlay_swap_chain = Some(sc);
            }
            let Some(sc) = self.overlay_swap_chain.as_ref() else {
                return false;
            };
            // SAFETY: Binding Direct2D render target to swapchain backbuffer 0.
            let Ok(surface) = (unsafe { sc.GetBuffer::<IDXGISurface>(0) }) else {
                return false;
            };
            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };
            let Ok(rt) = (unsafe {
                self.d2d_factory
                    .CreateDxgiSurfaceRenderTarget(&surface, &rt_props)
            }) else {
                return false;
            };
            self.overlay_rt = Some(rt);
            self.overlay_dims = (w, h);
            true
        }

        /// Updates the transparent DirectComposition overlay visual (subtitles + hover tooltip).
        /// Returns `true` when DirectComposition visual attachment changed and needs `Commit()`.
        fn update_overlay(
            &mut self,
            rx: i32,
            rw: u32,
            rh: u32,
            dpi_scale: f32,
            overlay: &HdrOverlayContent<'_>,
        ) -> bool {
            // Keep the transparent premultiplied-alpha overlay swapchain bound to
            // `overlay_visual` continuously while HDR is active instead of detaching
            // on idle. Attaching/detaching an overlapping swapchain causes Windows DWM
            // to renegotiate MPO/Independent-Flip planes, which produces a 1-frame
            // flicker on hover or subtitle cue transitions. When idle, we clear once
            // to transparent (0,0,0,0) and skip all redraws via `overlay_key`.
            let subtitle_text = if overlay.subtitle_lines.is_empty() {
                String::new()
            } else {
                overlay.subtitle_lines.join("\n")
            };
            let tooltip_anchor_px = overlay
                .tooltip
                .map(|t| (t.anchor_x_px - rx as f32).round() as i32)
                .unwrap_or(0);
            let key = OverlayDirtyKey {
                dims: (rw, rh),
                dpi_milli: (dpi_scale.clamp(0.5, 4.0) * 1000.0).round() as u32,
                dark_mode: overlay.dark_mode,
                subtitle_text: subtitle_text.clone(),
                pgs_cue_key: overlay.pgs_cue_key,
                pgs_count: overlay.pgs_bitmaps.len(),
                tooltip_text: overlay.tooltip.map(|t| t.text.to_owned()),
                tooltip_anchor_px,
            };

            let mut dcomp_dirty = false;
            if self.overlay_key.as_ref() != Some(&key) || !self.overlay_attached {
                if !self.ensure_overlay_surface(rw, rh) {
                    return false;
                }
                let Some(rt) = self.overlay_rt.as_ref() else {
                    return false;
                };
                let fw = rw as f32;
                let fh = rh as f32;
                let ppp = dpi_scale.clamp(0.75, 4.0);

                // SAFETY: Drawing premultiplied-alpha overlay via Direct2D & DirectWrite.
                unsafe {
                    rt.BeginDraw();
                    rt.Clear(Some(&D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 0.0,
                    }));

                    // 1. Blu-ray PGS bitmap subtitles.
                    if !overlay.pgs_bitmaps.is_empty() {
                        let cw = f32::from(overlay.pgs_canvas_size.0.max(1));
                        let ch = f32::from(overlay.pgs_canvas_size.1.max(1));
                        let sx = fw / cw;
                        let sy = fh / ch;
                        let bmp_props = D2D1_BITMAP_PROPERTIES {
                            pixelFormat: D2D1_PIXEL_FORMAT {
                                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                            },
                            dpiX: 96.0,
                            dpiY: 96.0,
                        };
                        for item in overlay.pgs_bitmaps {
                            let bw = usize::from(item.width);
                            let bh = usize::from(item.height);
                            if bw == 0 || bh == 0 || item.rgba.len() < bw * bh * 4 {
                                continue;
                            }
                            let mut bgra = vec![0u8; bw * bh * 4];
                            for (src, dst) in item
                                .rgba
                                .as_chunks::<4>()
                                .0
                                .iter()
                                .zip(bgra.as_chunks_mut::<4>().0.iter_mut())
                            {
                                let a = u16::from(src[3]);
                                dst[0] = ((u16::from(src[2]) * a + 127) / 255) as u8;
                                dst[1] = ((u16::from(src[1]) * a + 127) / 255) as u8;
                                dst[2] = ((u16::from(src[0]) * a + 127) / 255) as u8;
                                dst[3] = src[3];
                            }
                            if let Ok(bmp) = rt.CreateBitmap(
                                D2D_SIZE_U {
                                    width: u32::from(item.width),
                                    height: u32::from(item.height),
                                },
                                Some(bgra.as_ptr() as *const c_void),
                                u32::from(item.width) * 4,
                                &bmp_props,
                            ) {
                                let left = f32::from(item.x) * sx;
                                let top = f32::from(item.y) * sy;
                                let dest = D2D_RECT_F {
                                    left,
                                    top,
                                    right: left + f32::from(item.width) * sx,
                                    bottom: top + f32::from(item.height) * sy,
                                };
                                rt.DrawBitmap(
                                    &bmp,
                                    Some(&dest),
                                    1.0,
                                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                    None,
                                );
                            }
                        }
                    }

                    // 2. Text subtitles (SRT / ASS / VTT).
                    if !subtitle_text.is_empty() {
                        let font_size = (fh * 0.042).clamp(17.0 * ppp, 52.0 * ppp);
                        let max_w = (fw * 0.86).max(64.0);
                        let max_h = (fh * 0.35).max(48.0);
                        if let Ok(fmt) = self.dwrite_factory.CreateTextFormat(
                            w!("Yu Gothic UI"),
                            None,
                            DWRITE_FONT_WEIGHT_BOLD,
                            DWRITE_FONT_STYLE_NORMAL,
                            DWRITE_FONT_STRETCH_NORMAL,
                            font_size,
                            w!("ja-JP"),
                        ) {
                            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
                            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
                            let utf16: Vec<u16> = subtitle_text.encode_utf16().collect();
                            if let Ok(layout) = self
                                .dwrite_factory
                                .CreateTextLayout(&utf16, &fmt, max_w, max_h)
                            {
                                let mut metrics = DWRITE_TEXT_METRICS::default();
                                if layout.GetMetrics(&mut metrics).is_ok() {
                                    let pad_x = 14.0 * ppp;
                                    let pad_y = 7.0 * ppp;
                                    let box_w = (metrics
                                        .widthIncludingTrailingWhitespace
                                        .max(metrics.width)
                                        + pad_x * 2.0)
                                        .min(fw - 16.0 * ppp);
                                    let box_h = metrics.height + pad_y * 2.0;
                                    let bottom_margin = (fh * 0.055).max(16.0 * ppp);
                                    let left = ((fw - box_w) * 0.5).max(8.0 * ppp);
                                    let top = (fh - bottom_margin - box_h).max(8.0 * ppp);
                                    let rr = D2D1_ROUNDED_RECT {
                                        rect: D2D_RECT_F {
                                            left,
                                            top,
                                            right: left + box_w,
                                            bottom: top + box_h,
                                        },
                                        radiusX: 7.0 * ppp,
                                        radiusY: 7.0 * ppp,
                                    };
                                    if let (Ok(bg_brush), Ok(fg_brush)) = (
                                        rt.CreateSolidColorBrush(
                                            &D2D1_COLOR_F {
                                                r: 0.0,
                                                g: 0.0,
                                                b: 0.0,
                                                a: 0.72,
                                            },
                                            None,
                                        ),
                                        rt.CreateSolidColorBrush(
                                            &D2D1_COLOR_F {
                                                r: 1.0,
                                                g: 1.0,
                                                b: 1.0,
                                                a: 1.0,
                                            },
                                            None,
                                        ),
                                    ) {
                                        rt.FillRoundedRectangle(&rr, &bg_brush);
                                        let text_x = (fw - max_w) * 0.5;
                                        rt.DrawTextLayout(
                                            D2D_POINT_2F {
                                                x: text_x,
                                                y: top + pad_y,
                                            },
                                            &layout,
                                            &fg_brush,
                                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                                        );
                                    }
                                }
                            }
                        }
                    }

                    // 3. Bottom-bar hover tooltip floating right above the video bottom edge.
                    if let Some(tip) = overlay.tooltip {
                        let font_size = 12.0 * ppp;
                        let max_w = (fw - 32.0 * ppp).clamp(120.0 * ppp, 460.0 * ppp);
                        let max_h = 120.0 * ppp;
                        if let Ok(fmt) = self.dwrite_factory.CreateTextFormat(
                            w!("Yu Gothic UI"),
                            None,
                            DWRITE_FONT_WEIGHT_SEMI_BOLD,
                            DWRITE_FONT_STYLE_NORMAL,
                            DWRITE_FONT_STRETCH_NORMAL,
                            font_size,
                            w!("ja-JP"),
                        ) {
                            let _ = fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_LEADING);
                            let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP);
                            let utf16: Vec<u16> = tip.text.encode_utf16().collect();
                            if let Ok(layout) = self
                                .dwrite_factory
                                .CreateTextLayout(&utf16, &fmt, max_w, max_h)
                            {
                                let mut metrics = DWRITE_TEXT_METRICS::default();
                                if layout.GetMetrics(&mut metrics).is_ok() {
                                    let pad_x = 10.0 * ppp;
                                    let pad_y = 6.0 * ppp;
                                    let text_w =
                                        metrics.widthIncludingTrailingWhitespace.max(metrics.width);
                                    let box_w = (text_w + pad_x * 2.0).min(fw - 16.0 * ppp);
                                    let box_h = metrics.height + pad_y * 2.0;
                                    let local_anchor = tip.anchor_x_px - rx as f32;
                                    let left = (local_anchor - box_w * 0.5)
                                        .clamp(8.0 * ppp, (fw - box_w - 8.0 * ppp).max(8.0 * ppp));
                                    let top = (fh - box_h - 10.0 * ppp).max(8.0 * ppp);
                                    let rr = D2D1_ROUNDED_RECT {
                                        rect: D2D_RECT_F {
                                            left,
                                            top,
                                            right: left + box_w,
                                            bottom: top + box_h,
                                        },
                                        radiusX: 7.0 * ppp,
                                        radiusY: 7.0 * ppp,
                                    };
                                    let (bg_col, border_col, text_col) = if overlay.dark_mode {
                                        (
                                            D2D1_COLOR_F {
                                                r: 0.11,
                                                g: 0.12,
                                                b: 0.15,
                                                a: 0.94,
                                            },
                                            D2D1_COLOR_F {
                                                r: 1.0,
                                                g: 1.0,
                                                b: 1.0,
                                                a: 0.16,
                                            },
                                            D2D1_COLOR_F {
                                                r: 0.94,
                                                g: 0.95,
                                                b: 0.97,
                                                a: 1.0,
                                            },
                                        )
                                    } else {
                                        (
                                            D2D1_COLOR_F {
                                                r: 0.98,
                                                g: 0.98,
                                                b: 0.99,
                                                a: 0.96,
                                            },
                                            D2D1_COLOR_F {
                                                r: 0.0,
                                                g: 0.0,
                                                b: 0.0,
                                                a: 0.16,
                                            },
                                            D2D1_COLOR_F {
                                                r: 0.12,
                                                g: 0.13,
                                                b: 0.16,
                                                a: 1.0,
                                            },
                                        )
                                    };
                                    if let (Ok(bg_b), Ok(bd_b), Ok(tx_b)) = (
                                        rt.CreateSolidColorBrush(&bg_col, None),
                                        rt.CreateSolidColorBrush(&border_col, None),
                                        rt.CreateSolidColorBrush(&text_col, None),
                                    ) {
                                        rt.FillRoundedRectangle(&rr, &bg_b);
                                        rt.DrawRoundedRectangle(&rr, &bd_b, 1.0 * ppp, None);
                                        rt.DrawTextLayout(
                                            D2D_POINT_2F {
                                                x: left + pad_x,
                                                y: top + pad_y,
                                            },
                                            &layout,
                                            &tx_b,
                                            D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                                        );
                                    }
                                }
                            }
                        }
                    }

                    if rt.EndDraw(None, None).is_err() {
                        self.overlay_rt = None;
                        self.overlay_key = None;
                        return false;
                    }
                }
                if let Some(sc) = self.overlay_swap_chain.as_ref() {
                    // SAFETY: Presenting transparent overlay swapchain.
                    unsafe {
                        let _ = sc.Present(0, DXGI_PRESENT(0));
                    }
                    if !self.overlay_attached {
                        // SAFETY: Binding overlay swapchain to top DirectComposition visual.
                        unsafe {
                            let _ = self.overlay_visual.SetContent(sc);
                        }
                        self.overlay_attached = true;
                        dcomp_dirty = true;
                    }
                }
                self.overlay_key = Some(key);
            }
            dcomp_dirty
        }

        fn present(&mut self, p: HdrPresentParams<'_>, display_max_nits: f32) -> bool {
            let (rx, ry, rw, rh) = p.rect_px;
            if rw < 2 || rh < 2 {
                self.hide();
                return false;
            }
            let mut dcomp_dirty = false;
            if self.last_rect != p.rect_px || !self.visible {
                // SAFETY: Positioning DirectComposition video & overlay visuals.
                unsafe {
                    let _ = self.video_visual.SetOffsetX2(rx as f32);
                    let _ = self.video_visual.SetOffsetY2(ry as f32);
                    let _ = self.overlay_visual.SetOffsetX2(rx as f32);
                    let _ = self.overlay_visual.SetOffsetY2(ry as f32);
                    if !self.visible {
                        let _ = self.video_visual.SetContent(&self.swap_chain);
                    }
                }
                self.last_rect = p.rect_px;
                self.visible = true;
                dcomp_dirty = true;
            }
            if !self.ensure_swapchain_size(rw, rh) {
                return false;
            }
            if !self.ensure_video_textures(p.width, p.height, p.format) {
                return false;
            }
            self.apply_hdr_metadata_if_needed(p.metadata);

            if self.uploaded_key != Some(p.frame_key) {
                let row_pitch = match p.format {
                    HdrFrameFormat::P010 => p.width.saturating_mul(2),
                    HdrFrameFormat::Nv12 => p.width,
                };
                if let (Some(y_tex), Some(uv_tex)) = (self.y_tex.as_ref(), self.uv_tex.as_ref()) {
                    // SAFETY: Plane slices match `row_pitch * height` and `row_pitch * (height / 2)`.
                    unsafe {
                        self.context.UpdateSubresource(
                            y_tex,
                            0,
                            None,
                            p.y_plane.as_ptr() as *const c_void,
                            row_pitch,
                            0,
                        );
                        self.context.UpdateSubresource(
                            uv_tex,
                            0,
                            None,
                            p.uv_plane.as_ptr() as *const c_void,
                            row_pitch,
                            0,
                        );
                    }
                    self.uploaded_key = Some(p.frame_key);
                }
            }

            let (y_bias, y_scale, uv_scale, uv_center) = match (p.format, p.range) {
                (HdrFrameFormat::P010, HdrColorRange::Tv) => (
                    4096.0_f32 / 65535.0,
                    65535.0_f32 / 56064.0,
                    65535.0_f32 / 57344.0,
                    32768.0_f32 / 65535.0,
                ),
                (HdrFrameFormat::P010, HdrColorRange::Pc) => (
                    0.0_f32,
                    65535.0_f32 / 65472.0,
                    65535.0_f32 / 65472.0,
                    32768.0_f32 / 65535.0,
                ),
                (HdrFrameFormat::Nv12, HdrColorRange::Tv) => (
                    16.0_f32 / 255.0,
                    255.0_f32 / 219.0,
                    255.0_f32 / 224.0,
                    128.0_f32 / 255.0,
                ),
                (HdrFrameFormat::Nv12, HdrColorRange::Pc) => {
                    (0.0_f32, 1.0_f32, 1.0_f32, 128.0_f32 / 255.0)
                }
            };
            let (cr_r, cb_g, cr_g, cb_b) = match p.matrix {
                HdrColorMatrix::Bt601 => (1.402_f32, -0.344_136_f32, -0.714_136_f32, 1.772_f32),
                HdrColorMatrix::Bt709 => (1.5748_f32, -0.187_324_f32, -0.468_124_f32, 1.8556_f32),
                HdrColorMatrix::Bt2020 => (1.4746_f32, -0.164_553_f32, -0.571_353_f32, 1.8814_f32),
            };
            let uniforms = HdrUniforms {
                uv_rect: p.uv_rect,
                params: [y_bias, y_scale, uv_scale, p.pixel_blend.clamp(0.0, 1.0)],
                coeffs: [cr_r, cb_g, cr_g, cb_b],
                flags: [
                    uv_center,
                    match p.transfer {
                        HdrTransfer::Pq => 1.0,
                        HdrTransfer::Hlg => 2.0,
                    },
                    if p.matrix == HdrColorMatrix::Bt2020 {
                        1.0
                    } else {
                        0.0
                    },
                    0.0,
                ],
                hdr_dyn: [
                    p.hdr10_plus_peak_nits
                        .filter(|v| v.is_finite() && *v > 0.0)
                        .unwrap_or(0.0),
                    if display_max_nits.is_finite() && display_max_nits > 0.0 {
                        display_max_nits
                    } else {
                        0.0
                    },
                    0.0,
                    0.0,
                ],
            };

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: Mapping dynamic constant buffer for discard write.
            if unsafe {
                self.context.Map(
                    &self.cbuffer,
                    0,
                    D3D11_MAP_WRITE_DISCARD,
                    0,
                    Some(&mut mapped),
                )
            }
            .is_err()
            {
                return false;
            }
            // SAFETY: `mapped.pData` is valid for `size_of::<HdrUniforms>()` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    &uniforms as *const HdrUniforms as *const u8,
                    mapped.pData as *mut u8,
                    std::mem::size_of::<HdrUniforms>(),
                );
                self.context.Unmap(&self.cbuffer, 0);
            }

            let Some(rtv) = self.rtv.as_ref() else {
                return false;
            };
            let viewport = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: rw as f32,
                Height: rh as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let rtvs = [Some(rtv.clone())];
            let cbs = [Some(self.cbuffer.clone())];
            let srvs = [self.y_srv.clone(), self.uv_srv.clone()];
            let samps = [
                Some(self.lin_sampler.clone()),
                Some(self.near_sampler.clone()),
            ];
            // SAFETY: All D3D11 pipeline objects are live and bound to `self.context`.
            unsafe {
                self.context.OMSetRenderTargets(Some(&rtvs), None);
                self.context.RSSetViewports(Some(&[viewport]));
                self.context
                    .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                self.context.VSSetShader(&self.vs, None);
                self.context.VSSetConstantBuffers(0, Some(&cbs));
                self.context.PSSetShader(&self.ps, None);
                self.context.PSSetConstantBuffers(0, Some(&cbs));
                self.context.PSSetShaderResources(0, Some(&srvs));
                self.context.PSSetSamplers(0, Some(&samps));
                self.context.Draw(6, 0);
                // Present with sync=0 so we never stall eframe's vsync loop.
                let _ = self.swap_chain.Present(0, DXGI_PRESENT(0));
            }
            if self.update_overlay(rx, rw, rh, p.dpi_scale, &p.overlay) {
                dcomp_dirty = true;
            }
            if dcomp_dirty {
                // SAFETY: Atomically committing DirectComposition visual tree changes.
                unsafe {
                    let _ = self.dcomp_device.Commit();
                }
            }
            true
        }

        fn hide(&mut self) {
            if self.visible || self.overlay_attached {
                // SAFETY: Detaching DirectComposition visual contents atomically.
                unsafe {
                    let _ = self.video_visual.SetContent(None);
                    let _ = self.overlay_visual.SetContent(None);
                    let _ = self.dcomp_device.Commit();
                }
                self.visible = false;
                self.overlay_attached = false;
                self.overlay_key = None;
            }
        }
    }

    impl Drop for D3d11Pipeline {
        fn drop(&mut self) {
            self.hide();
            self.overlay_rt = None;
            self.overlay_swap_chain = None;
            self.rtv = None;
            self.y_srv = None;
            self.y_tex = None;
            self.uv_srv = None;
            self.uv_tex = None;
        }
    }

    fn query_monitor_hdr_live(parent_hwnd: HWND) -> HdrDisplayInfo {
        // SAFETY: Querying monitor handle for `parent_hwnd`.
        let hmon = unsafe { MonitorFromWindow(parent_hwnd, MONITOR_DEFAULTTONEAREST) };
        if hmon.is_invalid() {
            return HdrDisplayInfo::default();
        }
        // SAFETY: Enumerating DXGI adapters and outputs to inspect `IDXGIOutput6::GetDesc1`.
        let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory4>() }) else {
            return HdrDisplayInfo::default();
        };
        let mut adapter_idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            adapter_idx += 1;
            let mut output_idx = 0u32;
            while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
                output_idx += 1;
                let Ok(output6) = output.cast::<IDXGIOutput6>() else {
                    continue;
                };
                let Ok(desc) = (unsafe { output6.GetDesc1() }) else {
                    continue;
                };
                if desc.Monitor == hmon {
                    let hdr_active = desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                    return HdrDisplayInfo {
                        hdr_active,
                        max_luminance_nits: desc.MaxLuminance,
                        min_luminance_nits: desc.MinLuminance,
                    };
                }
            }
        }
        HdrDisplayInfo::default()
    }

    pub struct WindowsHdrPresenter {
        parent_hwnd: HWND,
        pipeline: Option<D3d11Pipeline>,
        pipeline_failed: bool,
        cached_display: HdrDisplayInfo,
        last_display_check: Option<Instant>,
    }

    impl WindowsHdrPresenter {
        pub fn new(parent_hwnd: isize) -> Option<Self> {
            if parent_hwnd == 0 {
                return None;
            }
            Some(Self {
                parent_hwnd: HWND(parent_hwnd as *mut c_void),
                pipeline: None,
                pipeline_failed: false,
                cached_display: HdrDisplayInfo::default(),
                last_display_check: None,
            })
        }

        pub fn query_display_hdr(&mut self) -> HdrDisplayInfo {
            let now = Instant::now();
            if let Some(last) = self.last_display_check {
                if now.duration_since(last) < DISPLAY_QUERY_INTERVAL {
                    return self.cached_display;
                }
            }
            let info = query_monitor_hdr_live(self.parent_hwnd);
            self.cached_display = info;
            self.last_display_check = Some(now);
            info
        }

        pub fn present(&mut self, params: HdrPresentParams<'_>) -> bool {
            if self.pipeline_failed {
                return false;
            }
            let display_info = self.query_display_hdr();
            if !display_info.hdr_active {
                self.hide();
                return false;
            }
            if self.pipeline.is_none() {
                let (_, _, rw, rh) = params.rect_px;
                match D3d11Pipeline::create(self.parent_hwnd, rw, rh) {
                    Some(pipe) => self.pipeline = Some(pipe),
                    None => {
                        self.pipeline_failed = true;
                        return false;
                    }
                }
            }
            if let Some(pipe) = self.pipeline.as_mut() {
                pipe.present(params, display_info.max_luminance_nits)
            } else {
                false
            }
        }

        pub fn hide(&mut self) {
            if let Some(pipe) = self.pipeline.as_mut() {
                pipe.hide();
            }
        }

        pub fn release_resources(&mut self) {
            self.pipeline = None;
            self.pipeline_failed = false;
        }
    }
}

#[cfg(windows)]
pub use win_impl::WindowsHdrPresenter;
