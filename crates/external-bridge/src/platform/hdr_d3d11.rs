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

/// Transfer function of a presented video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrTransfer {
    Sdr,
    Pq,
    Hlg,
}

/// GPU upscaler / sharpening mode for the D3D11 DirectComposition presenter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HdrUpscalerMode {
    #[default]
    Off,
    Cas,
    Fsr,
    Anime4k,
    RtxVsr,
}

/// YCbCr matrix of a video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrColorMatrix {
    Bt601,
    Bt709,
    Bt2020,
}

/// YCbCr range of a video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HdrColorRange {
    Tv,
    Pc,
}

/// Semi-planar pixel format of an uploaded video frame.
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

/// Configuration for native HDR10 / HLG Dynamic Tone Mapping (DTM).
///
/// Always compiled in standard builds (zero ONNX/cuDNN dependencies). Combines
/// lightweight CPU scene luminance analysis with a full-resolution linear
/// BT.2020 HLSL tone-mapping pass.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hdr10DtmConfig {
    /// Enables HDR10 / HLG Dynamic Tone Mapping (default `false`).
    pub enabled: bool,
    /// Dynamic tone curve and highlight dimensionality blend (`0.0..=1.0`, default `0.65`).
    pub strength: f32,
    /// APL-gated midtone lift ceiling for dark-mastered / high-MaxCLL content (`0.0..=1.0`, default `0.25`).
    pub midtone_lift: f32,
    /// Shadow contrast tightening in the `10..80 nit` band (`0.0..=1.0`, default `0.10`);
    /// near-black (`< 10 nits`) is protected against black crush.
    pub shadow_tighten: f32,
    /// Manual display peak luminance override in nits (`0.0` = auto from `IDXGIOutput6`,
    /// otherwise clamped to `200..=10000`, e.g. `400..=4000`).
    pub display_max_override_nits: f32,
    /// When `true` (default), native per-frame HDR10+ dynamic metadata
    /// (`hdr10_plus_peak_nits > 0`) takes priority over DTM.
    pub respect_hdr10_plus: bool,
}

impl Default for Hdr10DtmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            strength: 0.70,
            midtone_lift: 0.0,
            shadow_tighten: 0.0,
            display_max_override_nits: 0.0,
            respect_hdr10_plus: true,
        }
    }
}

/// Live scene telemetry reported by the HDR10 Dynamic Tone Mapping analyzer.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Hdr10DtmStats {
    pub scene_apl_nits: f32,
    pub scene_p99_nits: f32,
    pub scene_peak_nits: f32,
    pub effective_target_peak_nits: f32,
    pub effective_display_max_nits: f32,
    pub scene_cut_detected: bool,
    pub active: bool,
}

/// Experimental shader-only Dynamic HDR parameters (compiled only with
/// `--features experimental-dynamic-hdr`; completely absent from default builds).
#[cfg(feature = "experimental-dynamic-hdr")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExpDynamicHdrConfig {
    pub enabled: bool,
    /// Manual target peak override in nits (`0.0` = auto from DXGI monitor max).
    pub display_max_override_nits: f32,
    /// Diffuse white anchor / BT.2446-style knee in nits (default 203.0).
    pub paper_white_knee_nits: f32,
    /// Maximum headroom expansion multiplier cap (default 2.2).
    pub max_headroom_cap: f32,
    /// Specular / 0-lag high-pass highlight boost weight (default 1.0).
    pub highlight_boost: f32,
    /// High-illumination diffuse area boost weight (default 0.35).
    pub illum_boost: f32,
    /// Flat achromatic paper-white suppression strength (default 0.85).
    pub paper_suppress: f32,
    /// Dark-scene milky shadow tightening strength (default 0.08).
    pub shadow_tighten: f32,
    /// Highlight curve exponent concentrating expansion near peaks (default 1.5).
    pub boost_curve_power: f32,
    /// SDR EOTF gamma around piecewise sRGB (2.2 = standard Windows sRGB, 2.4 = dark room).
    pub sdr_gamma: f32,
    /// AI Gain-Map HDR highlight boost strength (0.0 = off, 1.0 = full model highlight gain).
    pub ai_strength: f32,
    /// AI shadow darkening strength (0.0 = preserve original SDR shadows, 1.0 = full AI darkening).
    pub ai_shadow_tighten: f32,
    /// AI wide-gamut color blend (0.0 = strict original anime hue, 1.0 = full AI chromaticity).
    pub ai_color_blend: f32,
    /// Target inference width for ONNX SDR->HDR model (multiple of 8, e.g. 640).
    pub ai_infer_width: u32,
}

#[cfg(feature = "experimental-dynamic-hdr")]
impl Default for ExpDynamicHdrConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            display_max_override_nits: 0.0,
            paper_white_knee_nits: 190.0,
            max_headroom_cap: 4.0,
            highlight_boost: 1.15,
            illum_boost: 0.85,
            paper_suppress: 0.45,
            shadow_tighten: 0.16,
            boost_curve_power: 1.3,
            sdr_gamma: 2.2,
            ai_strength: 1.0,
            ai_shadow_tighten: 0.30,
            ai_color_blend: 0.15,
            ai_infer_width: 640,
        }
    }
}

/// Live telemetry reported by the experimental Dynamic HDR scene analyzer.
#[cfg(feature = "experimental-dynamic-hdr")]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExpDynamicHdrStats {
    pub scene_peak_nits: f32,
    pub scene_apl_nits: f32,
    pub effective_display_max_nits: f32,
    pub effective_headroom: f32,
    pub scene_cut_detected: bool,
}

/// Live status telemetry for the experimental ONNX AI Dynamic HDR engine.
#[cfg(feature = "experimental-dynamic-hdr")]
#[derive(Debug, Clone, Default)]
pub struct ExpAiHdrStatus {
    pub model_name: String,
    pub backend: String,
    pub infer_ms: f32,
    pub map_dims: (u32, u32),
    pub ready: bool,
    pub loading: bool,
    pub error: Option<String>,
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
    /// Effective display scale (`dst_px / src_px`) used by upscaling filters.
    pub effective_scale: f32,
    /// Active GPU upscaling / sharpening mode.
    pub upscaler: HdrUpscalerMode,
    /// Enables NVIDIA RTX Video HDR (SDR→HDR10) when source transfer is `Sdr`.
    /// Ignored for native HDR (`Pq` / `Hlg`) and wide-gamut BT.2020 SDR sources.
    pub rtx_hdr: bool,
    /// Native HDR10 / HLG Dynamic Tone Mapping configuration (always available).
    pub hdr10_dtm: Hdr10DtmConfig,
    /// Display DPI scale factor (`pixels_per_point`).
    pub dpi_scale: f32,
    /// Subtitles and hover tooltips composited above the video via DirectComposition.
    pub overlay: HdrOverlayContent<'a>,
    #[cfg(feature = "experimental-dynamic-hdr")]
    pub exp_dynamic_hdr: ExpDynamicHdrConfig,
}

/// Diagnostic status of the NVIDIA RTX Video Super Resolution pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RtxVsrStatus {
    #[default]
    Standby,
    Active,
    NotUpscaling,
    SourceTooLarge,
    NoNvidiaGpu,
    DriverRejected(i32),
    StepFailed(&'static str),
    VideoProcessorFailed,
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

    pub fn rtx_vsr_active(&self) -> bool {
        false
    }

    pub fn rtx_hdr_active(&self) -> bool {
        false
    }

    pub fn supports_rtx_video(&self) -> bool {
        false
    }

    pub fn rtx_vsr_status(&self) -> RtxVsrStatus {
        RtxVsrStatus::Standby
    }

    pub fn hdr10_dtm_stats(&self) -> Hdr10DtmStats {
        Hdr10DtmStats::default()
    }

    #[cfg(feature = "experimental-dynamic-hdr")]
    pub fn exp_dynamic_hdr_stats(&self) -> ExpDynamicHdrStats {
        ExpDynamicHdrStats::default()
    }

    #[cfg(feature = "experimental-dynamic-hdr")]
    pub fn load_exp_ai_model(&mut self, _path: &std::path::Path) {}

    #[cfg(feature = "experimental-dynamic-hdr")]
    pub fn unload_exp_ai_model(&mut self) {}

    #[cfg(feature = "experimental-dynamic-hdr")]
    pub fn exp_ai_hdr_status(&self) -> ExpAiHdrStatus {
        ExpAiHdrStatus::default()
    }

    pub fn hide(&mut self) {}

    pub fn release_resources(&mut self) {}
}

#[cfg_attr(not(windows), allow(dead_code))]
mod dtm_analyzer {
    use std::sync::OnceLock;

    use super::{Hdr10DtmConfig, Hdr10DtmStats, HdrFrameFormat, HdrPresentParams, HdrTransfer};

    const GRID_W: usize = 64;
    const GRID_H: usize = 36;
    const GRID_LEN: usize = GRID_W * GRID_H;
    const LUT_STEPS: usize = 1024;

    pub(crate) fn pq_eotf_nits_scalar(e: f32) -> f32 {
        const M1: f32 = 2610.0 / 16384.0;
        const M2: f32 = (2523.0 / 4096.0) * 128.0;
        const C1: f32 = 3424.0 / 4096.0;
        const C2: f32 = (2413.0 / 4096.0) * 32.0;
        const C3: f32 = (2392.0 / 4096.0) * 32.0;
        let ep = e.clamp(0.0, 1.0).powf(1.0 / M2);
        let num = (ep - C1).max(0.0);
        let den = (C2 - C3 * ep).max(1e-6);
        (num / den).powf(1.0 / M1) * 10_000.0
    }

    pub(crate) fn hlg_approx_nits_scalar(e: f32) -> f32 {
        const A: f32 = 0.17883277;
        const B: f32 = 1.0 - 4.0 * A;
        const C: f32 = 0.559_910_7;
        let v = e.clamp(0.0, 1.0);
        let s = if v <= 0.5 {
            (v * v) / 3.0
        } else {
            (((v - C) / A).exp() + B) / 12.0
        };
        1000.0 * s.max(1e-6).powf(1.2)
    }

    fn pq_eotf_lut() -> &'static [f32; LUT_STEPS + 1] {
        static LUT: OnceLock<[f32; LUT_STEPS + 1]> = OnceLock::new();
        LUT.get_or_init(|| {
            let mut tbl = [0.0_f32; LUT_STEPS + 1];
            for (i, slot) in tbl.iter_mut().enumerate() {
                *slot = pq_eotf_nits_scalar(i as f32 / LUT_STEPS as f32);
            }
            tbl
        })
    }

    fn hlg_eotf_lut() -> &'static [f32; LUT_STEPS + 1] {
        static LUT: OnceLock<[f32; LUT_STEPS + 1]> = OnceLock::new();
        LUT.get_or_init(|| {
            let mut tbl = [0.0_f32; LUT_STEPS + 1];
            for (i, slot) in tbl.iter_mut().enumerate() {
                *slot = hlg_approx_nits_scalar(i as f32 / LUT_STEPS as f32);
            }
            tbl
        })
    }

    #[inline]
    fn eval_lut(lut: &[f32; LUT_STEPS + 1], yn: f32) -> f32 {
        let pos = yn.clamp(0.0, 1.0) * LUT_STEPS as f32;
        let idx = (pos as usize).min(LUT_STEPS - 1);
        let frac = pos - idx as f32;
        lut[idx] + (lut[idx + 1] - lut[idx]) * frac
    }

    pub(crate) fn resolve_effective_display_max(cfg: Hdr10DtmConfig, display_max_nits: f32) -> f32 {
        if cfg.display_max_override_nits.is_finite() && cfg.display_max_override_nits >= 100.0 {
            cfg.display_max_override_nits.clamp(200.0, 10_000.0)
        } else if display_max_nits.is_finite() && display_max_nits >= 100.0 {
            display_max_nits.clamp(200.0, 10_000.0)
        } else {
            1000.0
        }
    }

    pub(crate) fn should_run_dtm(
        transfer: HdrTransfer,
        hdr10_plus_peak_nits: Option<f32>,
        cfg: Hdr10DtmConfig,
    ) -> bool {
        if transfer == HdrTransfer::Sdr || !cfg.enabled {
            return false;
        }
        let has_hdr10_plus = hdr10_plus_peak_nits.is_some_and(|v| v.is_finite() && v > 0.0);
        !(cfg.respect_hdr10_plus && has_hdr10_plus)
    }

    pub(crate) struct Hdr10DtmAnalyzer {
        smoothed_apl_nits: f32,
        smoothed_p99_nits: f32,
        smoothed_peak_nits: f32,
        initialized: bool,
        last_session_id: Option<u64>,
        last_key: Option<(usize, u64, u64, u64)>,
        prev_grid: Vec<f32>,
        curr_grid: Vec<f32>,
        samples_nits: Vec<f32>,
        pub(crate) last_stats: Hdr10DtmStats,
    }

    impl Hdr10DtmAnalyzer {
        pub(crate) fn new() -> Self {
            Self {
                smoothed_apl_nits: 40.0,
                smoothed_p99_nits: 1000.0,
                smoothed_peak_nits: 1000.0,
                initialized: false,
                last_session_id: None,
                last_key: None,
                prev_grid: Vec::with_capacity(GRID_LEN),
                curr_grid: Vec::with_capacity(GRID_LEN),
                samples_nits: Vec::with_capacity(GRID_LEN),
                last_stats: Hdr10DtmStats::default(),
            }
        }

        pub(crate) fn set_inactive(&mut self, display_max_nits: f32, cfg: Hdr10DtmConfig) {
            let eff_disp_max = resolve_effective_display_max(cfg, display_max_nits);
            self.last_stats.active = false;
            self.last_stats.scene_cut_detected = false;
            self.last_stats.effective_display_max_nits = eff_disp_max;
        }

        pub(crate) fn analyze(
            &mut self,
            p: &HdrPresentParams<'_>,
            y_bias: f32,
            y_scale: f32,
            display_max_nits: f32,
        ) -> Hdr10DtmStats {
            let cfg = p.hdr10_dtm;
            let eff_disp_max = resolve_effective_display_max(cfg, display_max_nits);
            if !should_run_dtm(p.transfer, p.hdr10_plus_peak_nits, cfg) {
                self.set_inactive(display_max_nits, cfg);
                return self.last_stats;
            }

            if self.last_key != Some(p.frame_key) && p.width >= 4 && p.height >= 4 {
                let w = p.width as usize;
                let h = p.height as usize;
                let cols = GRID_W.min(w);
                let rows = GRID_H.min(h);
                let lut = match p.transfer {
                    HdrTransfer::Hlg => hlg_eotf_lut(),
                    HdrTransfer::Pq | HdrTransfer::Sdr => pq_eotf_lut(),
                };

                self.curr_grid.clear();
                self.samples_nits.clear();
                let mut log_sum = 0.0_f64;
                let mut raw_peak = 0.0_f32;

                match p.format {
                    HdrFrameFormat::P010 => {
                        let row_bytes = w.saturating_mul(2);
                        if p.y_plane.len() >= row_bytes.saturating_mul(h) {
                            for gy in 0..rows {
                                let y = ((gy * 2 + 1) * h) / (rows * 2);
                                let row = &p.y_plane[y * row_bytes..(y + 1) * row_bytes];
                                for gx in 0..cols {
                                    let x = ((gx * 2 + 1) * w) / (cols * 2);
                                    let raw = u16::from_le_bytes([row[x * 2], row[x * 2 + 1]])
                                        as f32
                                        / 65535.0;
                                    let yn = ((raw - y_bias) * y_scale).clamp(0.0, 1.0);
                                    self.curr_grid.push(yn);
                                    if yn > 0.002 {
                                        let nits = eval_lut(lut, yn);
                                        log_sum += nits.max(0.05).ln() as f64;
                                        raw_peak = raw_peak.max(nits);
                                        self.samples_nits.push(nits);
                                    }
                                }
                            }
                        }
                    }
                    HdrFrameFormat::Nv12 => {
                        if p.y_plane.len() >= w.saturating_mul(h) {
                            for gy in 0..rows {
                                let y = ((gy * 2 + 1) * h) / (rows * 2);
                                let row = &p.y_plane[y * w..(y + 1) * w];
                                for gx in 0..cols {
                                    let x = ((gx * 2 + 1) * w) / (cols * 2);
                                    let raw = row[x] as f32 / 255.0;
                                    let yn = ((raw - y_bias) * y_scale).clamp(0.0, 1.0);
                                    self.curr_grid.push(yn);
                                    if yn > 0.002 {
                                        let nits = eval_lut(lut, yn);
                                        log_sum += nits.max(0.05).ln() as f64;
                                        raw_peak = raw_peak.max(nits);
                                        self.samples_nits.push(nits);
                                    }
                                }
                            }
                        }
                    }
                }

                let (raw_apl, raw_p99, raw_peak) = if !self.samples_nits.is_empty() {
                    let count = self.samples_nits.len();
                    let apl = (log_sum / count as f64).exp() as f32;
                    let p99_idx = ((count as f64 * 0.99).floor() as usize).min(count - 1);
                    let (_, p99_val, _) = self
                        .samples_nits
                        .select_nth_unstable_by(p99_idx, f32::total_cmp);
                    (
                        apl.clamp(0.05, 10_000.0),
                        (*p99_val).clamp(0.05, 10_000.0),
                        raw_peak.clamp(0.05, 10_000.0),
                    )
                } else {
                    (0.5, 100.0, 100.0)
                };

                let session_changed = self.last_session_id != Some(p.frame_key.1);
                let mut scene_cut = false;
                if !self.initialized || session_changed {
                    self.smoothed_apl_nits = raw_apl;
                    self.smoothed_p99_nits = raw_p99;
                    self.smoothed_peak_nits = raw_peak;
                    self.initialized = true;
                    scene_cut = session_changed && self.last_session_id.is_some();
                } else {
                    let mad = if self.prev_grid.len() == self.curr_grid.len()
                        && !self.curr_grid.is_empty()
                    {
                        let sum: f32 = self
                            .curr_grid
                            .iter()
                            .zip(self.prev_grid.iter())
                            .map(|(a, b)| (a - b).abs())
                            .sum();
                        sum / self.curr_grid.len() as f32
                    } else {
                        0.0
                    };
                    let apl_rel =
                        (raw_apl - self.smoothed_apl_nits).abs() / self.smoothed_apl_nits.max(5.0);
                    let p99_rel =
                        (raw_p99 - self.smoothed_p99_nits).abs() / self.smoothed_p99_nits.max(40.0);
                    if mad > 0.085 || apl_rel > 0.35 || p99_rel > 0.45 {
                        // Scene cut: snap immediately to avoid brightness lag.
                        self.smoothed_apl_nits = raw_apl;
                        self.smoothed_p99_nits = raw_p99;
                        self.smoothed_peak_nits = raw_peak;
                        scene_cut = true;
                    } else {
                        // Same shot: gentle IIR smoothing prevents luminance pumping.
                        const ALPHA: f32 = 0.15;
                        self.smoothed_apl_nits += (raw_apl - self.smoothed_apl_nits) * ALPHA;
                        self.smoothed_p99_nits += (raw_p99 - self.smoothed_p99_nits) * ALPHA;
                        self.smoothed_peak_nits += (raw_peak - self.smoothed_peak_nits) * ALPHA;
                    }
                }

                std::mem::swap(&mut self.prev_grid, &mut self.curr_grid);
                self.last_session_id = Some(p.frame_key.1);
                self.last_key = Some(p.frame_key);
                self.last_stats.scene_cut_detected = scene_cut;
            }

            let effective_target_peak = self
                .smoothed_p99_nits
                .max(eff_disp_max)
                .clamp(200.0, 10_000.0);

            self.last_stats.scene_apl_nits = self.smoothed_apl_nits;
            self.last_stats.scene_p99_nits = self.smoothed_p99_nits;
            self.last_stats.scene_peak_nits = self.smoothed_peak_nits;
            self.last_stats.effective_target_peak_nits = effective_target_peak;
            self.last_stats.effective_display_max_nits = eff_disp_max;
            self.last_stats.active = true;
            self.last_stats
        }
    }
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::c_void;
    use std::mem::ManuallyDrop;
    use std::time::{Duration, Instant};

    use windows::core::{s, w, Interface, GUID, PCSTR};
    use windows::Win32::Foundation::{HMODULE, HWND, RECT};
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
        ID3DBlob, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
        ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
        ID3D11VertexShader, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
        ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
        ID3D11VideoProcessorOutputView, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_DECODER,
        D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER,
        D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
        D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        D3D11_FILTER_MIN_MAG_MIP_POINT, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE,
        D3D11_MAP_WRITE_DISCARD, D3D11_SAMPLER_DESC, D3D11_SDK_VERSION,
        D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
        D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
        D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_USAGE_STAGING,
        D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
        D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
        D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VIEWPORT,
        D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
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
    #[cfg(feature = "experimental-dynamic-hdr")]
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_ALPHA_MODE_IGNORE, DXGI_ALPHA_MODE_PREMULTIPLIED,
        DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
        DXGI_COLOR_SPACE_TYPE, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020,
        DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
        DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R16G16_UNORM, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8G8_UNORM,
        DXGI_FORMAT_R8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory4, IDXGIOutput6,
        IDXGISurface, IDXGISwapChain1, IDXGISwapChain4, DXGI_ADAPTER_FLAG_SOFTWARE,
        DXGI_HDR_METADATA_HDR10, DXGI_HDR_METADATA_TYPE_HDR10, DXGI_PRESENT, DXGI_SCALING_STRETCH,
        DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};

    #[cfg(feature = "experimental-dynamic-hdr")]
    use super::super::exp_ai_hdr::ExpAiHdrEngine;
    use super::dtm_analyzer::{should_run_dtm, Hdr10DtmAnalyzer};
    #[cfg(feature = "experimental-dynamic-hdr")]
    use super::{ExpAiHdrStatus, ExpDynamicHdrStats};
    use super::{
        Hdr10DtmStats, Hdr10StaticMetadata, HdrColorMatrix, HdrColorRange, HdrDisplayInfo,
        HdrFrameFormat, HdrOverlayContent, HdrPresentParams, HdrTransfer, HdrUpscalerMode,
        RtxVsrStatus,
    };
    #[cfg(feature = "experimental-dynamic-hdr")]
    use std::path::{Path, PathBuf};

    const DISPLAY_QUERY_INTERVAL: Duration = Duration::from_millis(800);

    /// NVIDIA RTX Video Super Resolution D3D11 Video Processor stream extension GUID
    /// (`kNvidiaPPEInterfaceGUID` from Chromium / MPC Video Renderer / Kodi).
    const NVIDIA_PPE_GUID: GUID = GUID::from_values(
        0xd43ce1b3,
        0x1f4b,
        0x48ac,
        [0xba, 0xee, 0xc3, 0xc2, 0x53, 0x75, 0xe6, 0xf7],
    );

    /// NVIDIA RTX Video HDR (TrueHDR) D3D11 Video Processor stream extension GUID
    /// (`kNvidiaTrueHDRInterfaceGUID` from Chromium / MPC Video Renderer).
    const NVIDIA_TRUEHDR_GUID: GUID = GUID::from_values(
        0xfdd62bb4,
        0x620b,
        0x4fd7,
        [0x9a, 0xb3, 0x1e, 0x59, 0xd0, 0xd5, 0x44, 0xb3],
    );

    #[repr(C)]
    struct NvidiaStreamExt {
        version: u32,
        method: u32,
        enable: u32,
    }

    /// Pure zero-seasoning HDR10 passthrough HLSL shader with optional luma upscaling.
    ///
    /// - PQ + BT.2020: outputs exact decoded PQ code values (0..10,000 nits)
    ///   verbatim with zero tone-mapping or artificial boost.
    /// - PQ + BT.709: converts linear BT.709 -> BT.2020 and re-encodes PQ
    ///   without altering luminance.
    /// - HLG: applies ARIB STD-B67 EOTF (1000-nit reference) and encodes to PQ
    ///   BT.2020 without extra seasoning.
    #[cfg(not(feature = "experimental-dynamic-hdr"))]
    const HDR_HLSL: &str = r#"
cbuffer HdrUniforms : register(b0) {
    float4 uv_rect;   // (u0, v0, u1, v1)
    float4 params;    // (y_bias, y_scale, uv_scale, pixel_blend)
    float4 coeffs;    // (cr_r, cb_g, cr_g, cb_b)
    float4 flags;     // (uv_center, transfer_mode, matrix_is_bt2020, unused)
    float4 hdr_dyn;   // (hdr10_plus_peak_nits, display_max_nits, upscaler_mode, effective_scale)
    float4 dtm_a;     // (enabled, strength, midtone_lift, shadow_tighten)
    float4 dtm_b;     // (scene_apl_nits, src_peak_nits, eff_display_max_nits, is_hlg)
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

float luma2020_dtm(float3 rgb) {
    return dot(rgb, float3(0.2627, 0.6780, 0.0593));
}

// Cinema-faithful linear BT.2020 HDR10/HLG Dynamic Tone Mapping:
// - Luminance-preserving ratio scaling (zero hue shift)
// - Subtle APL-gated midtone lift for dark-mastered / high-MaxCLL streams
// - Shadow tightening in 10..80 nits with strict <10 nit black-crush protection
// - Zero-black-lift faithful luminance-range expansion: 0..10 nits strictly fixed at 1.0x
// - C1-continuous monotonic gain curve above 10 nits up to scene peak (capped <= 1.52x, zero kink/noise)
// - Optional midtone_lift (>12 nits only) & shadow_tighten (10..75 nits only) stay 0.0 in pure Cinema
// - C0-continuous BT.2390 Hermite spline highlight roll-off + top-1% specular tail
float3 apply_hdr10_dtm(float3 orig_nits) {
    float strength = saturate(dtm_a.y);
    if (strength <= 0.001) {
        return orig_nits;
    }
    float midtone_lift = saturate(dtm_a.z);
    float shadow_tighten = saturate(dtm_a.w);
    float scene_apl = max(dtm_b.x, 0.5);
    float src_peak = max(dtm_b.y, 40.0);
    float disp_max = max(dtm_b.z, 200.0);
    bool is_hlg = (dtm_b.w > 0.5);

    float max_c = max(orig_nits.r, max(orig_nits.g, orig_nits.b));
    if (max_c <= 1e-4) {
        return orig_nits;
    }
    float y_work = max(luma2020_dtm(orig_nits), 1e-4);
    float pq_y = pq_oetf_scalar(y_work);
    float hlg_scale = is_hlg ? 0.65 : 1.0;

    // Stage 1: Pure monotonic headroom expansion anchored strictly at 10 nits (pq ~= 0.300).
    // Below 10 nits, gain is mathematically 1.000x (zero black lift, zero black crush).
    float pq_anchor = 0.300; // ~10.0 nits in PQ
    float pq_ref = max(pq_oetf_scalar(max(src_peak, 160.0)), pq_anchor + 0.15);
    float u = saturate((pq_y - pq_anchor) / max(pq_ref - pq_anchor, 0.15));
    float w = u * u * (3.0 - 2.0 * u);
    float headroom_avail = saturate((disp_max / max(src_peak, 120.0) - 1.0) * 0.55);
    float max_gain = 1.0 + (0.52 * headroom_avail) * strength * hlg_scale;
    float gain = lerp(1.0, max_gain, w);

    // Optional midtone lift (0.0 in Cinema; active only above ~12 nits so blacks never lift).
    if (midtone_lift > 0.001) {
        float dark_guard = smoothstep(3.0, 14.0, scene_apl);
        float bright_taper = 1.0 - smoothstep(70.0, 220.0, scene_apl);
        float mid_mask = smoothstep(0.315, 0.44, pq_y) * (1.0 - smoothstep(0.58, 0.72, pq_y));
        gain *= (1.0 + midtone_lift * strength * hlg_scale * dark_guard * bright_taper * 0.35 * mid_mask);
    }

    // Optional shadow contrast tightening (0.0 in Cinema; strictly protects <8 nits).
    if (shadow_tighten > 0.001) {
        float shadow_band = smoothstep(8.0, 20.0, y_work) * (1.0 - smoothstep(45.0, 90.0, y_work));
        gain *= (1.0 - shadow_tighten * strength * 0.35 * shadow_band);
    }

    float3 rgb = orig_nits * clamp(gain, 0.72, 1.55);

    // Stage 2: Dynamic peak compression (BT.2390 Hermite roll-off + specular tail).
    float peak_mid = max(rgb.r, max(rgb.g, rgb.b));
    float eff_src_peak = max(src_peak, disp_max);
    float rolloff_blend = smoothstep(0.0, 0.5, strength);

    if (eff_src_peak > disp_max * 1.01) {
        float tail_reserve = smoothstep(disp_max * 1.01, disp_max * 1.25, eff_src_peak) * 0.03;
        float p99_ceiling = disp_max * (1.0 - tail_reserve);
        float mapped_full = bt2390_eetf_nits(min(peak_mid, eff_src_peak), eff_src_peak, p99_ceiling);
        if (peak_mid > eff_src_peak) {
            float excess = (peak_mid - eff_src_peak) / max(eff_src_peak, 200.0);
            mapped_full = p99_ceiling + (disp_max - p99_ceiling) * (excess / (1.0 + excess));
        }
        float final_peak = lerp(peak_mid, mapped_full, rolloff_blend);
        float ratio = final_peak / max(peak_mid, 1e-4);
        rgb *= ratio;

        float out_peak = max(rgb.r, max(rgb.g, rgb.b));
        float rolloff_zone = smoothstep(disp_max * 0.85, disp_max * 1.05, peak_mid)
                           * smoothstep(disp_max * 0.80, disp_max, out_peak);
        float compress_amount = saturate(1.0 - ratio);
        float desat = saturate(rolloff_zone * compress_amount * 0.40 * strength);
        if (desat > 0.001) {
            float y_out = luma2020_dtm(rgb);
            rgb = lerp(rgb, float3(y_out, y_out, y_out), desat);
        }
    } else if (peak_mid > disp_max * 0.88) {
        float knee = disp_max * 0.88;
        float excess = (peak_mid - knee) / max(disp_max - knee, 1.0);
        float soft_peak = knee + (disp_max - knee) * (excess / (1.0 + excess));
        float final_peak = lerp(peak_mid, soft_peak, rolloff_blend);
        rgb *= (final_peak / max(peak_mid, 1e-4));
    }

    return max(rgb, 0.0);
}

float sample_luma_cas(float2 uv, float eff_scale) {
    float base = y_tex.SampleLevel(lin_samp, uv, 0.0);
    if (eff_scale < 0.45) {
        return base;
    }
    uint tw, th;
    y_tex.GetDimensions(tw, th);
    float2 px = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
    float n = y_tex.SampleLevel(lin_samp, uv + float2(0.0, -px.y), 0.0);
    float s = y_tex.SampleLevel(lin_samp, uv + float2(0.0,  px.y), 0.0);
    float w = y_tex.SampleLevel(lin_samp, uv + float2(-px.x, 0.0), 0.0);
    float e = y_tex.SampleLevel(lin_samp, uv + float2( px.x, 0.0), 0.0);
    float min_y = min(base, min(min(n, s), min(w, e)));
    float max_y = max(base, max(max(n, s), max(w, e)));
    float amp = sqrt(saturate(min(min_y, 1.0 - max_y) / max(max_y, 1e-4)));
    float peak = lerp(-0.18, -0.215, saturate((eff_scale - 0.8) * 0.7));
    float weight = amp * peak;
    float sharpened = (base + weight * (n + s + w + e)) / (1.0 + 4.0 * weight);
    return saturate(sharpened);
}

float sample_luma_fsr(float2 uv, float eff_scale) {
    float base = y_tex.SampleLevel(lin_samp, uv, 0.0);
    if (eff_scale < 0.50) {
        return base;
    }
    uint tw, th;
    y_tex.GetDimensions(tw, th);
    float2 px = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
    float n  = y_tex.SampleLevel(lin_samp, uv + float2(0.0, -px.y), 0.0);
    float s  = y_tex.SampleLevel(lin_samp, uv + float2(0.0,  px.y), 0.0);
    float w  = y_tex.SampleLevel(lin_samp, uv + float2(-px.x, 0.0), 0.0);
    float e  = y_tex.SampleLevel(lin_samp, uv + float2( px.x, 0.0), 0.0);
    float nw = y_tex.SampleLevel(lin_samp, uv + float2(-px.x, -px.y), 0.0);
    float ne = y_tex.SampleLevel(lin_samp, uv + float2( px.x, -px.y), 0.0);
    float sw = y_tex.SampleLevel(lin_samp, uv + float2(-px.x,  px.y), 0.0);
    float se = y_tex.SampleLevel(lin_samp, uv + float2( px.x,  px.y), 0.0);
    float gx = (ne + 2.0 * e + se) - (nw + 2.0 * w + sw);
    float gy = (sw + 2.0 * s + se) - (nw + 2.0 * n + ne);
    float grad_len = length(float2(gx, gy));
    float dir_y = base;
    if (eff_scale > 1.02 && grad_len > 0.02) {
        float2 tangent = float2(-gy, gx) / grad_len;
        float2 step_uv = tangent * px * 0.35;
        float t0 = y_tex.SampleLevel(lin_samp, uv + step_uv, 0.0);
        float t1 = y_tex.SampleLevel(lin_samp, uv - step_uv, 0.0);
        float edge_blend = clamp((grad_len - 0.02) * 1.4, 0.0, 0.32);
        dir_y = lerp(base, 0.5 * (t0 + t1), edge_blend);
    }
    float min_y = min(base, min(min(n, s), min(w, e)));
    float max_y = max(base, max(max(n, s), max(w, e)));
    float local_mean = 0.25 * (n + s + w + e);
    float detail = dir_y - local_mean;
    float strength = lerp(0.65, 1.15, saturate((eff_scale - 0.8) * 0.8));
    float rcas = dir_y + detail * strength;
    float budget = 0.16 * (max_y - min_y) + 0.035;
    return clamp(rcas, max(0.0, min_y - budget), min(1.0, max_y + budget));
}

float sample_luma_anime4k(float2 uv, float eff_scale) {
    float base = y_tex.SampleLevel(lin_samp, uv, 0.0);
    if (eff_scale < 0.50) {
        return base;
    }
    uint tw, th;
    y_tex.GetDimensions(tw, th);
    float2 px = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
    float tl = y_tex.SampleLevel(lin_samp, uv + float2(-px.x, -px.y), 0.0);
    float tc = y_tex.SampleLevel(lin_samp, uv + float2(  0.0, -px.y), 0.0);
    float tr = y_tex.SampleLevel(lin_samp, uv + float2( px.x, -px.y), 0.0);
    float ml = y_tex.SampleLevel(lin_samp, uv + float2(-px.x,   0.0), 0.0);
    float mr = y_tex.SampleLevel(lin_samp, uv + float2( px.x,   0.0), 0.0);
    float bl = y_tex.SampleLevel(lin_samp, uv + float2(-px.x,  px.y), 0.0);
    float bc = y_tex.SampleLevel(lin_samp, uv + float2(  0.0,  px.y), 0.0);
    float br = y_tex.SampleLevel(lin_samp, uv + float2( px.x,  px.y), 0.0);
    float gx = (tr + 2.0 * mr + br) - (tl + 2.0 * ml + bl);
    float gy = (bl + 2.0 * bc + br) - (tl + 2.0 * tc + tr);
    float grad = length(float2(gx, gy));
    float min_cross = min(base, min(min(tc, bc), min(ml, mr)));
    float max_cross = max(base, max(max(tc, bc), max(ml, mr)));
    float min_3x3 = min(min_cross, min(min(tl, tr), min(bl, br)));
    float max_3x3 = max(max_cross, max(max(tl, tr), max(bl, br)));
    float scale_gain = clamp(0.55 + (eff_scale - 0.5) * 0.45, 0.55, 1.15);
    float local_mean = 0.25 * (tc + bc + ml + mr);
    float detail = base - local_mean;
    float line_push = clamp(grad * 0.75, 0.0, 0.65);
    float out_y = base + detail * (0.95 + line_push) * scale_gain;
    if (detail < -0.008 && grad > 0.04) {
        out_y -= clamp(grad * 0.18, 0.0, 0.14) * scale_gain;
    }
    float range = max_3x3 - min_3x3;
    float lo = max(0.0, min_3x3 - 0.18 * range - 0.02);
    float hi = min(1.0, max_3x3 + 0.12 * range + 0.02);
    return clamp(out_y, lo, hi);
}

float sample_luma_upscaled(float2 uv) {
    float mode = hdr_dyn.z;
    float eff_scale = max(hdr_dyn.w, 0.001);
    if (mode < 0.5) {
        return y_tex.SampleLevel(lin_samp, uv, 0.0);
    } else if (mode < 1.5) {
        return sample_luma_cas(uv, eff_scale);
    } else if (mode < 2.5) {
        return sample_luma_fsr(uv, eff_scale);
    }
    return sample_luma_anime4k(uv, eff_scale);
}

float4 ps_main(VsOut inp) : SV_Target {
    float blend = params.w;
    float3 signal;
    if (blend <= 0.004) {
        float y_s = sample_luma_upscaled(inp.uv);
        float2 uv_s = uv_tex.SampleLevel(lin_samp, inp.uv, 0.0);
        signal = yuv_to_signal_rgb(y_s, uv_s.x, uv_s.y);
    } else if (blend >= 0.996) {
        float y_s = y_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float2 uv_s = uv_tex.SampleLevel(near_samp, inp.uv, 0.0);
        signal = yuv_to_signal_rgb(y_s, uv_s.x, uv_s.y);
    } else {
        float y_lin = sample_luma_upscaled(inp.uv);
        float2 uv_lin = uv_tex.SampleLevel(lin_samp, inp.uv, 0.0);
        float3 rgb_lin = yuv_to_signal_rgb(y_lin, uv_lin.x, uv_lin.y);
        float y_near = y_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float2 uv_near = uv_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float3 rgb_near = yuv_to_signal_rgb(y_near, uv_near.x, uv_near.y);
        signal = lerp(rgb_lin, rgb_near, blend);
    }

    // Wide-gamut SDR (BT.2020) passthrough into PQ BT.2020 container (203 nit SDR white)
    // so BT.2020 primaries are preserved on Windows HDR displays without clipping to BT.709.
    if (flags.y < 0.5) {
        float3 nits = pow(max(signal, 0.0), 2.2) * 203.0;
        if (flags.z <= 0.5) {
            nits = bt709_to_bt2020(nits);
        }
        return float4(pq_oetf_from_nits(nits), 1.0);
    }

    bool dtm_enabled = (dtm_a.x > 0.5);

    // PQ (HDR10 / HDR10+): pure 1:1 passthrough by default; applies optional
    // HDR10 DTM when enabled, or overflow-only BT.2390 roll-off for HDR10+.
    if (flags.y < 1.5) {
        float scene_peak = hdr_dyn.x;
        float disp_max = hdr_dyn.y;
        bool needs_hdr10_plus_rolloff = (scene_peak > 100.0) && (disp_max >= 100.0) && (scene_peak > disp_max * 1.02);
        if (flags.z > 0.5 && !needs_hdr10_plus_rolloff && !dtm_enabled) {
            return float4(signal, 1.0);
        }
        float3 nits = pq_eotf_nits(signal);
        if (flags.z <= 0.5) {
            nits = bt709_to_bt2020(nits);
        }
        if (dtm_enabled) {
            nits = apply_hdr10_dtm(nits);
        } else if (needs_hdr10_plus_rolloff) {
            float peak = max(nits.r, max(nits.g, nits.b));
            if (peak > 1e-4) {
                float out_peak = bt2390_eetf_nits(peak, scene_peak, disp_max);
                nits *= (out_peak / peak);
            }
        }
        return float4(pq_oetf_from_nits(nits), 1.0);
    }

    // HLG (ARIB STD-B67) -> linear nits -> optional DTM -> PQ BT.2020.
    float3 nits = hlg_eotf_nits(signal);
    if (flags.z <= 0.5) {
        nits = bt709_to_bt2020(nits);
    }
    if (dtm_enabled) {
        nits = apply_hdr10_dtm(nits);
    }
    return float4(pq_oetf_from_nits(nits), 1.0);
}
"#;

    #[cfg(feature = "experimental-dynamic-hdr")]
    const HDR_HLSL: &str = r#"
cbuffer HdrUniforms : register(b0) {
    float4 uv_rect;   // (u0, v0, u1, v1)
    float4 params;    // (y_bias, y_scale, uv_scale, pixel_blend)
    float4 coeffs;    // (cr_r, cb_g, cr_g, cb_b)
    float4 flags;     // (uv_center, transfer_mode: 0=SDR 1=PQ 2=HLG, matrix_is_bt2020, unused)
    float4 hdr_dyn;   // (hdr10_plus_peak_nits, display_max_nits, upscaler_mode, effective_scale)
    float4 dtm_a;     // (enabled, strength, midtone_lift, shadow_tighten)
    float4 dtm_b;     // (scene_apl_nits, src_peak_nits, eff_display_max_nits, is_hlg)
    float4 exp_a;     // (enabled, scene_peak_nits, scene_apl_nits, paper_white_knee_nits)
    float4 exp_b;     // (max_headroom_cap, alpha_spec, alpha_illum, gamma_paper)
    float4 exp_c;     // (beta_dark, boost_curve_power, effective_display_max_nits, sdr_gamma)
    float4 exp_d;     // (ai_active, ai_strength, ai_color_blend, unused)
};

Texture2D<float>  y_tex      : register(t0);
Texture2D<float2> uv_tex     : register(t1);
Texture2D<float4> ai_map_tex : register(t2);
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

float pq_eotf_scalar(float e) {
    const float m1 = 2610.0 / 16384.0;
    const float m2 = (2523.0 / 4096.0) * 128.0;
    const float c1 = 3424.0 / 4096.0;
    const float c2 = (2413.0 / 4096.0) * 32.0;
    const float c3 = (2392.0 / 4096.0) * 32.0;
    float ep = pow(saturate(e), 1.0 / m2);
    float num = max(ep - c1, 0.0);
    float den = max(c2 - c3 * ep, 1e-6);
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
    return pq_eotf_scalar(pq_out);
}

float luma2020(float3 rgb) {
    return dot(rgb, float3(0.2627, 0.6780, 0.0593));
}

// Zero-black-lift faithful HDR10/HLG Dynamic Tone Mapping (identical to standard build).
float3 apply_hdr10_dtm(float3 orig_nits) {
    float strength = saturate(dtm_a.y);
    if (strength <= 0.001) {
        return orig_nits;
    }
    float midtone_lift = saturate(dtm_a.z);
    float shadow_tighten = saturate(dtm_a.w);
    float scene_apl = max(dtm_b.x, 0.5);
    float src_peak = max(dtm_b.y, 40.0);
    float disp_max = max(dtm_b.z, 200.0);
    bool is_hlg = (dtm_b.w > 0.5);

    float max_c = max(orig_nits.r, max(orig_nits.g, orig_nits.b));
    if (max_c <= 1e-4) {
        return orig_nits;
    }
    float y_work = max(luma2020(orig_nits), 1e-4);
    float pq_y = pq_oetf_scalar(y_work);
    float hlg_scale = is_hlg ? 0.65 : 1.0;

    float pq_anchor = 0.300; // ~10.0 nits in PQ
    float pq_ref = max(pq_oetf_scalar(max(src_peak, 160.0)), pq_anchor + 0.15);
    float u = saturate((pq_y - pq_anchor) / max(pq_ref - pq_anchor, 0.15));
    float w = u * u * (3.0 - 2.0 * u);
    float headroom_avail = saturate((disp_max / max(src_peak, 120.0) - 1.0) * 0.55);
    float max_gain = 1.0 + (0.52 * headroom_avail) * strength * hlg_scale;
    float gain = lerp(1.0, max_gain, w);

    if (midtone_lift > 0.001) {
        float dark_guard = smoothstep(3.0, 14.0, scene_apl);
        float bright_taper = 1.0 - smoothstep(70.0, 220.0, scene_apl);
        float mid_mask = smoothstep(0.315, 0.44, pq_y) * (1.0 - smoothstep(0.58, 0.72, pq_y));
        gain *= (1.0 + midtone_lift * strength * hlg_scale * dark_guard * bright_taper * 0.35 * mid_mask);
    }

    if (shadow_tighten > 0.001) {
        float shadow_band = smoothstep(8.0, 20.0, y_work) * (1.0 - smoothstep(45.0, 90.0, y_work));
        gain *= (1.0 - shadow_tighten * strength * 0.35 * shadow_band);
    }

    float3 rgb = orig_nits * clamp(gain, 0.72, 1.55);

    float peak_mid = max(rgb.r, max(rgb.g, rgb.b));
    float eff_src_peak = max(src_peak, disp_max);
    float rolloff_blend = smoothstep(0.0, 0.5, strength);

    if (eff_src_peak > disp_max * 1.01) {
        float tail_reserve = smoothstep(disp_max * 1.01, disp_max * 1.25, eff_src_peak) * 0.03;
        float p99_ceiling = disp_max * (1.0 - tail_reserve);
        float mapped_full = bt2390_eetf_nits(min(peak_mid, eff_src_peak), eff_src_peak, p99_ceiling);
        if (peak_mid > eff_src_peak) {
            float excess = (peak_mid - eff_src_peak) / max(eff_src_peak, 200.0);
            mapped_full = p99_ceiling + (disp_max - p99_ceiling) * (excess / (1.0 + excess));
        }
        float final_peak = lerp(peak_mid, mapped_full, rolloff_blend);
        float ratio = final_peak / max(peak_mid, 1e-4);
        rgb *= ratio;

        float out_peak = max(rgb.r, max(rgb.g, rgb.b));
        float rolloff_zone = smoothstep(disp_max * 0.85, disp_max * 1.05, peak_mid)
                           * smoothstep(disp_max * 0.80, disp_max, out_peak);
        float compress_amount = saturate(1.0 - ratio);
        float desat = saturate(rolloff_zone * compress_amount * 0.40 * strength);
        if (desat > 0.001) {
            float y_out = luma2020(rgb);
            rgb = lerp(rgb, float3(y_out, y_out, y_out), desat);
        }
    } else if (peak_mid > disp_max * 0.88) {
        float knee = disp_max * 0.88;
        float excess = (peak_mid - knee) / max(disp_max - knee, 1.0);
        float soft_peak = knee + (disp_max - knee) * (excess / (1.0 + excess));
        float final_peak = lerp(peak_mid, soft_peak, rolloff_blend);
        rgb *= (final_peak / max(peak_mid, 1e-4));
    }

    return max(rgb, 0.0);
}

float soft_clip_nits(float y, float l_max) {
    float knee = l_max * 0.85;
    if (y <= knee) return y;
    float t = (y - knee) / max(l_max - knee, 1.0);
    return knee + (l_max - knee) * (t / (1.0 + t));
}

float srgb_to_linear_ch(float c) {
    float v = saturate(c);
    float lin = (v <= 0.04045) ? (v / 12.92) : pow((v + 0.055) / 1.055, 2.4);
    float gamma_ratio = max(exp_c.w, 1.4) / 2.2;
    return (abs(gamma_ratio - 1.0) < 0.002) ? lin : pow(max(lin, 0.0), gamma_ratio);
}

float3 srgb_to_linear_rgb(float3 c) {
    return float3(srgb_to_linear_ch(c.r), srgb_to_linear_ch(c.g), srgb_to_linear_ch(c.b));
}

float y_norm_to_approx_nits(float yn, float transfer_mode, float paper_white_nits) {
    if (transfer_mode < 0.5) {
        return srgb_to_linear_ch(yn) * paper_white_nits;
    } else if (transfer_mode < 1.5) {
        return pq_eotf_scalar(yn);
    }
    float s = hlg_inv_oetf_ch(yn);
    return 1000.0 * pow(max(s, 1e-6), 1.2);
}

// Compact 12-tap isotropic circular blur (pixel-space ~3px & ~7.5px).
// Avoids wide-radius rectangular ghosting and 8-bit macroblock amplification on bright skies/windows.
float sample_local_blur_y_norm(float2 uv) {
    uint tw, th;
    y_tex.GetDimensions(tw, th);
    float2 px = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
    float2 r1 = px * 3.0;
    float2 r2 = px * 7.5;
    float2 d2 = px * 5.3;

    float c = saturate((y_tex.SampleLevel(lin_samp, uv, 0.0) - params.x) * params.y);

    float inner = 0.0;
    inner += saturate((y_tex.SampleLevel(lin_samp, uv + float2( r1.x,  0.0 ), 0.0) - params.x) * params.y);
    inner += saturate((y_tex.SampleLevel(lin_samp, uv + float2(-r1.x,  0.0 ), 0.0) - params.x) * params.y);
    inner += saturate((y_tex.SampleLevel(lin_samp, uv + float2( 0.0 ,  r1.y), 0.0) - params.x) * params.y);
    inner += saturate((y_tex.SampleLevel(lin_samp, uv + float2( 0.0 , -r1.y), 0.0) - params.x) * params.y);

    float outer = 0.0;
    outer += saturate((y_tex.SampleLevel(lin_samp, uv + float2( r2.x,  0.0 ), 0.0) - params.x) * params.y);
    outer += saturate((y_tex.SampleLevel(lin_samp, uv + float2(-r2.x,  0.0 ), 0.0) - params.x) * params.y);
    outer += saturate((y_tex.SampleLevel(lin_samp, uv + float2( 0.0 ,  r2.y), 0.0) - params.x) * params.y);
    outer += saturate((y_tex.SampleLevel(lin_samp, uv + float2( 0.0 , -r2.y), 0.0) - params.x) * params.y);
    outer += saturate((y_tex.SampleLevel(lin_samp, uv + float2( d2.x,  d2.y), 0.0) - params.x) * params.y);
    outer += saturate((y_tex.SampleLevel(lin_samp, uv + float2(-d2.x,  d2.y), 0.0) - params.x) * params.y);
    outer += saturate((y_tex.SampleLevel(lin_samp, uv + float2( d2.x, -d2.y), 0.0) - params.x) * params.y);
    outer += saturate((y_tex.SampleLevel(lin_samp, uv + float2(-d2.x, -d2.y), 0.0) - params.x) * params.y);

    return c * 0.20 + inner * 0.10 + outer * 0.05;
}

float3 apply_exp_dynamic_hdr(float3 orig_linear_nits, float2 uv) {
    float max_c = max(orig_linear_nits.r, max(orig_linear_nits.g, orig_linear_nits.b));
    if (max_c < 1e-4) return orig_linear_nits;
    float y_in = luma2020(orig_linear_nits);

    float scene_peak = max(exp_a.y, 100.0);
    float paper_knee = max(exp_a.w, 80.0);
    float headroom_cap = max(exp_b.x, 1.0);
    float alpha_spec = exp_b.y;
    float alpha_illum = exp_b.z;
    float gamma_paper = exp_b.w;
    float beta_dark = exp_c.x;
    float boost_pow = max(exp_c.y, 0.25);
    float disp_max = max(exp_c.z, 300.0);

    // Perceptual luminance [0..1] relative to scene peak (avoids linear-light dead-zone on sRGB 0..205).
    float peak_ref = max(scene_peak, paper_knee);
    float p_in = pow(saturate(y_in / peak_ref), 1.0 / 2.2);

    float y_blur_norm = sample_local_blur_y_norm(uv);
    float y_blur_nits = y_norm_to_approx_nits(y_blur_norm, flags.y, paper_knee);
    float p_blur = pow(saturate(y_blur_nits / peak_ref), 1.0 / 2.2);

    // Noise-immune 0-frame local peak (eye catchlights, glints, sparks).
    float local_highpass = saturate((y_in - y_blur_nits - 5.0) / max(y_blur_nits + 30.0, 30.0));

    // Chroma saturation: flat white paper/clothes have low sat; anime magic/fire/sky have high sat.
    float min_c = min(orig_linear_nits.r, min(orig_linear_nits.g, orig_linear_nits.b));
    float sat = (max_c - min_c) / max(max_c, 1e-4);

    // 1. Paper-white brake: targets mid-high flat achromatic surfaces (clothes/walls/paper),
    //    and smoothly releases at the very top (p_in > 0.90) so suns/windows/flashes still shine.
    float paper_band = smoothstep(0.58, 0.78, p_in) * (1.0 - smoothstep(0.90, 0.99, p_in));
    float w_paper = paper_band
                  * (1.0 - smoothstep(0.05, 0.25, local_highpass))
                  * (1.0 - smoothstep(0.14, 0.40, sat));

    // 2. Perceptual highlight curve (starts lifting smoothly from p_in = 0.45 up to 1.0).
    float h_curve = pow(smoothstep(0.45, 1.0, p_in), boost_pow);

    // 3. Direct, responsive boost terms (no double/triple gating):
    //    - alpha_illum lifts broad bright regions (sky, sunlight, bloom)
    //    - alpha_spec pops saturated anime effects (fire, magic, neon) and local speculars
    float illum_term = alpha_illum * (0.45 + 0.55 * smoothstep(0.45, 0.92, p_blur));
    float spec_term = alpha_spec * saturate(local_highpass * 1.45 + sat * 1.15);
    float w_boost = saturate(illum_term + spec_term) * (1.0 - 0.85 * gamma_paper * w_paper);

    // 4. Shadow contrast tightening (works on any scene; protects 0..0.04 near-black from crushing).
    float dark_band = smoothstep(0.04, 0.14, p_in) * (1.0 - smoothstep(0.28, 0.56, p_in));
    float g_shadow = 1.0 - beta_dark * dark_band * (1.0 - local_highpass);

    // 5. Dynamic peak headroom expansion with strict hue-preserving max-channel soft-clip.
    float headroom = clamp(disp_max / peak_ref, 1.0, headroom_cap);
    float g_boost = 1.0 + (headroom - 1.0) * h_curve * w_boost;

    float g_total = g_shadow * g_boost;
    float max_target = max_c * g_total;
    float max_out = soft_clip_nits(max_target, disp_max);
    float scale = max_out / max_c;
    return orig_linear_nits * scale;
}

// Hybrid AI Gain-Map HDR: applies neural semantic luminance gain (and optional wide-gamut chroma)
// onto full-resolution anime video so line-art & hue remain razor-sharp.
float3 apply_exp_ai_hdr(float3 orig_linear_nits, float2 uv) {
    float max_c = max(orig_linear_nits.r, max(orig_linear_nits.g, orig_linear_nits.b));
    if (max_c < 1e-4) return orig_linear_nits;
    float disp_max = max(exp_c.z, 300.0);
    float ai_strength = max(exp_d.y, 0.0);
    float color_blend = saturate(exp_d.z);
    float shadow_tighten = saturate(exp_d.w);

    // 3x3 Joint Bilateral Upsampling with sub-pixel edge/text confidence falloff.
    // Eliminates JPEG-like mosquito noise & ringing on sharp text/line-art (e.g. black text on white)
    // by pulling strictly from luminance-matched neighbors and falling back to gain=1.0 on thin strokes.
    uint mw, mh;
    ai_map_tex.GetDimensions(mw, mh);
    float4 ai = float4(orig_linear_nits, 1.0);
    float match_conf = 1.0;
    if (mw > 2 && mh > 2) {
        float2 map_size = float2(mw, mh);
        float2 pos = uv * map_size - 0.5;
        int2 center = int2(round(pos));
        int2 max_p = int2(int(mw) - 1, int(mh) - 1);

        float y_curr = max(luma2020(orig_linear_nits), 0.25);
        float log_curr = log2(y_curr);

        float4 accum = float4(0.0, 0.0, 0.0, 0.0);
        float w_sum = 0.0;
        float w_spatial_sum = 0.0;

        // Tight range selectivity rejects cross-edge contamination cleanly while keeping
        // smooth gradients seamless across the 3x3 neighborhood.
        const float k_range = 10.0;
        const float k_spatial = 0.85;

        [unroll]
        for (int oy = -1; oy <= 1; ++oy) {
            [unroll]
            for (int ox = -1; ox <= 1; ++ox) {
                int2 p = clamp(center + int2(ox, oy), int2(0, 0), max_p);
                float2 dp = float2(p) - pos;
                float ws = exp(-dot(dp, dp) * k_spatial);
                w_spatial_sum += ws;

                float4 s = ai_map_tex.Load(int3(p, 0));
                float y_tex_sdr = max(luma2020(max(s.rgb, 0.0)) / max(s.a, 0.05), 0.25);
                float d = log_curr - log2(y_tex_sdr);
                float wr = exp(-d * d * k_range);

                float w = ws * wr;
                accum += s * w;
                w_sum += w;
            }
        }

        // If no low-res texel matches this full-res pixel's luminance (e.g. thin black text
        // on a white background), fade confidence smoothly to 0 so original crisp pixels stay untouched.
        float match_ratio = w_sum / max(w_spatial_sum, 1e-4);
        match_conf = smoothstep(0.03, 0.28, match_ratio);
        if (w_sum > 1e-5) {
            ai = accum / w_sum;
        } else {
            match_conf = 0.0;
        }
    } else {
        ai = ai_map_tex.SampleLevel(lin_samp, uv, 0.0);
    }

    float3 ai_nits = max(ai.rgb, 0.0);
    float ai_gain = lerp(1.0, max(ai.a, 0.05), match_conf);
    color_blend *= match_conf;

    // Asymmetric gain: keep full AI highlight expansion (>= 1.0) while independently
    // controlling shadow darkening (< 1.0) and protecting deep near-black detail.
    float eff_gain;
    if (ai_gain >= 1.0) {
        eff_gain = lerp(1.0, ai_gain, ai_strength);
    } else {
        float shadow_floor = lerp(1.0, 0.45, shadow_tighten);
        float damped_gain = max(lerp(1.0, ai_gain, shadow_tighten), shadow_floor);
        float luma_nits = luma2020(orig_linear_nits);
        float deep_protect = smoothstep(0.5, 18.0, luma_nits);
        eff_gain = lerp(max(damped_gain, 0.82), damped_gain, deep_protect);
    }
    float3 luma_hdr = orig_linear_nits * eff_gain;

    float3 out_rgb = luma_hdr;
    if (color_blend > 0.001) {
        float y_target = luma2020(luma_hdr);
        float y_ai = max(luma2020(ai_nits), 1e-4);
        float3 ai_chroma_sharp = ai_nits * (y_target / y_ai);
        out_rgb = lerp(luma_hdr, ai_chroma_sharp, color_blend);
    }

    float out_max = max(out_rgb.r, max(out_rgb.g, out_rgb.b));
    if (out_max > 1e-4) {
        float clipped = soft_clip_nits(out_max, disp_max);
        out_rgb *= (clipped / out_max);
    }
    return max(out_rgb, 0.0);
}

float sample_luma_cas(float2 uv, float eff_scale) {
    float base = y_tex.SampleLevel(lin_samp, uv, 0.0);
    if (eff_scale < 0.45) {
        return base;
    }
    uint tw, th;
    y_tex.GetDimensions(tw, th);
    float2 px = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
    float n = y_tex.SampleLevel(lin_samp, uv + float2(0.0, -px.y), 0.0);
    float s = y_tex.SampleLevel(lin_samp, uv + float2(0.0,  px.y), 0.0);
    float w = y_tex.SampleLevel(lin_samp, uv + float2(-px.x, 0.0), 0.0);
    float e = y_tex.SampleLevel(lin_samp, uv + float2( px.x, 0.0), 0.0);
    float min_y = min(base, min(min(n, s), min(w, e)));
    float max_y = max(base, max(max(n, s), max(w, e)));
    float amp = sqrt(saturate(min(min_y, 1.0 - max_y) / max(max_y, 1e-4)));
    float peak = lerp(-0.18, -0.215, saturate((eff_scale - 0.8) * 0.7));
    float weight = amp * peak;
    float sharpened = (base + weight * (n + s + w + e)) / (1.0 + 4.0 * weight);
    return saturate(sharpened);
}

float sample_luma_fsr(float2 uv, float eff_scale) {
    float base = y_tex.SampleLevel(lin_samp, uv, 0.0);
    if (eff_scale < 0.50) {
        return base;
    }
    uint tw, th;
    y_tex.GetDimensions(tw, th);
    float2 px = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
    float n  = y_tex.SampleLevel(lin_samp, uv + float2(0.0, -px.y), 0.0);
    float s  = y_tex.SampleLevel(lin_samp, uv + float2(0.0,  px.y), 0.0);
    float w  = y_tex.SampleLevel(lin_samp, uv + float2(-px.x, 0.0), 0.0);
    float e  = y_tex.SampleLevel(lin_samp, uv + float2( px.x, 0.0), 0.0);
    float nw = y_tex.SampleLevel(lin_samp, uv + float2(-px.x, -px.y), 0.0);
    float ne = y_tex.SampleLevel(lin_samp, uv + float2( px.x, -px.y), 0.0);
    float sw = y_tex.SampleLevel(lin_samp, uv + float2(-px.x,  px.y), 0.0);
    float se = y_tex.SampleLevel(lin_samp, uv + float2( px.x,  px.y), 0.0);
    float gx = (ne + 2.0 * e + se) - (nw + 2.0 * w + sw);
    float gy = (sw + 2.0 * s + se) - (nw + 2.0 * n + ne);
    float grad_len = length(float2(gx, gy));
    float dir_y = base;
    if (eff_scale > 1.02 && grad_len > 0.02) {
        float2 tangent = float2(-gy, gx) / grad_len;
        float2 step_uv = tangent * px * 0.35;
        float t0 = y_tex.SampleLevel(lin_samp, uv + step_uv, 0.0);
        float t1 = y_tex.SampleLevel(lin_samp, uv - step_uv, 0.0);
        float edge_blend = clamp((grad_len - 0.02) * 1.4, 0.0, 0.32);
        dir_y = lerp(base, 0.5 * (t0 + t1), edge_blend);
    }
    float min_y = min(base, min(min(n, s), min(w, e)));
    float max_y = max(base, max(max(n, s), max(w, e)));
    float local_mean = 0.25 * (n + s + w + e);
    float detail = dir_y - local_mean;
    float strength = lerp(0.65, 1.15, saturate((eff_scale - 0.8) * 0.8));
    float rcas = dir_y + detail * strength;
    float budget = 0.16 * (max_y - min_y) + 0.035;
    return clamp(rcas, max(0.0, min_y - budget), min(1.0, max_y + budget));
}

float sample_luma_anime4k(float2 uv, float eff_scale) {
    float base = y_tex.SampleLevel(lin_samp, uv, 0.0);
    if (eff_scale < 0.50) {
        return base;
    }
    uint tw, th;
    y_tex.GetDimensions(tw, th);
    float2 px = 1.0 / max(float2(tw, th), float2(1.0, 1.0));
    float tl = y_tex.SampleLevel(lin_samp, uv + float2(-px.x, -px.y), 0.0);
    float tc = y_tex.SampleLevel(lin_samp, uv + float2(  0.0, -px.y), 0.0);
    float tr = y_tex.SampleLevel(lin_samp, uv + float2( px.x, -px.y), 0.0);
    float ml = y_tex.SampleLevel(lin_samp, uv + float2(-px.x,   0.0), 0.0);
    float mr = y_tex.SampleLevel(lin_samp, uv + float2( px.x,   0.0), 0.0);
    float bl = y_tex.SampleLevel(lin_samp, uv + float2(-px.x,  px.y), 0.0);
    float bc = y_tex.SampleLevel(lin_samp, uv + float2(  0.0,  px.y), 0.0);
    float br = y_tex.SampleLevel(lin_samp, uv + float2( px.x,  px.y), 0.0);
    float gx = (tr + 2.0 * mr + br) - (tl + 2.0 * ml + bl);
    float gy = (bl + 2.0 * bc + br) - (tl + 2.0 * tc + tr);
    float grad = length(float2(gx, gy));
    float min_cross = min(base, min(min(tc, bc), min(ml, mr)));
    float max_cross = max(base, max(max(tc, bc), max(ml, mr)));
    float min_3x3 = min(min_cross, min(min(tl, tr), min(bl, br)));
    float max_3x3 = max(max_cross, max(max(tl, tr), max(bl, br)));
    float scale_gain = clamp(0.55 + (eff_scale - 0.5) * 0.45, 0.55, 1.15);
    float local_mean = 0.25 * (tc + bc + ml + mr);
    float detail = base - local_mean;
    float line_push = clamp(grad * 0.75, 0.0, 0.65);
    float out_y = base + detail * (0.95 + line_push) * scale_gain;
    if (detail < -0.008 && grad > 0.04) {
        out_y -= clamp(grad * 0.18, 0.0, 0.14) * scale_gain;
    }
    float range = max_3x3 - min_3x3;
    float lo = max(0.0, min_3x3 - 0.18 * range - 0.02);
    float hi = min(1.0, max_3x3 + 0.12 * range + 0.02);
    return clamp(out_y, lo, hi);
}

float sample_luma_upscaled(float2 uv) {
    float mode = hdr_dyn.z;
    float eff_scale = max(hdr_dyn.w, 0.001);
    if (mode < 0.5) {
        return y_tex.SampleLevel(lin_samp, uv, 0.0);
    } else if (mode < 1.5) {
        return sample_luma_cas(uv, eff_scale);
    } else if (mode < 2.5) {
        return sample_luma_fsr(uv, eff_scale);
    }
    return sample_luma_anime4k(uv, eff_scale);
}

float4 ps_main(VsOut inp) : SV_Target {
    float blend = params.w;
    float3 signal;
    if (blend <= 0.004) {
        float y_s = sample_luma_upscaled(inp.uv);
        float2 uv_s = uv_tex.SampleLevel(lin_samp, inp.uv, 0.0);
        signal = yuv_to_signal_rgb(y_s, uv_s.x, uv_s.y);
    } else if (blend >= 0.996) {
        float y_s = y_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float2 uv_s = uv_tex.SampleLevel(near_samp, inp.uv, 0.0);
        signal = yuv_to_signal_rgb(y_s, uv_s.x, uv_s.y);
    } else {
        float y_lin = sample_luma_upscaled(inp.uv);
        float2 uv_lin = uv_tex.SampleLevel(lin_samp, inp.uv, 0.0);
        float3 rgb_lin = yuv_to_signal_rgb(y_lin, uv_lin.x, uv_lin.y);
        float y_near = y_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float2 uv_near = uv_tex.SampleLevel(near_samp, inp.uv, 0.0);
        float3 rgb_near = yuv_to_signal_rgb(y_near, uv_near.x, uv_near.y);
        signal = lerp(rgb_lin, rgb_near, blend);
    }

    bool exp_enabled = (exp_a.x > 0.5);
    bool dtm_enabled = (dtm_a.x > 0.5);

    // SDR -> Experimental Dynamic HDR10 (piecewise sRGB EOTF with tunable gamma).
    if (flags.y < 0.5) {
        float3 nits = srgb_to_linear_rgb(signal) * max(exp_a.w, 80.0);
        if (flags.z <= 0.5) {
            nits = bt709_to_bt2020(nits);
        }
        if (exp_enabled) {
            if (exp_d.x > 0.5) {
                nits = apply_exp_ai_hdr(nits, inp.uv);
            } else {
                nits = apply_exp_dynamic_hdr(nits, inp.uv);
            }
        }
        return float4(pq_oetf_from_nits(nits), 1.0);
    }

    // PQ (HDR10 / HDR10+)
    if (flags.y < 1.5) {
        float scene_peak = hdr_dyn.x;
        float disp_max = hdr_dyn.y;
        bool needs_hdr10_plus_rolloff = (scene_peak > 100.0) && (disp_max >= 100.0) && (scene_peak > disp_max * 1.02);
        if (flags.z > 0.5 && !needs_hdr10_plus_rolloff && !dtm_enabled && !exp_enabled) {
            return float4(signal, 1.0);
        }
        float3 nits = pq_eotf_nits(signal);
        if (flags.z <= 0.5) {
            nits = bt709_to_bt2020(nits);
        }
        if (dtm_enabled) {
            nits = apply_hdr10_dtm(nits);
        } else {
            if (needs_hdr10_plus_rolloff) {
                float peak = max(nits.r, max(nits.g, nits.b));
                if (peak > 1e-4) {
                    float out_peak = bt2390_eetf_nits(peak, scene_peak, disp_max);
                    nits *= (out_peak / peak);
                }
            }
            if (exp_enabled) {
                nits = apply_exp_dynamic_hdr(nits, inp.uv);
            }
        }
        return float4(pq_oetf_from_nits(nits), 1.0);
    }

    // HLG (ARIB STD-B67)
    float3 nits = hlg_eotf_nits(signal);
    if (flags.z <= 0.5) {
        nits = bt709_to_bt2020(nits);
    }
    if (dtm_enabled) {
        nits = apply_hdr10_dtm(nits);
    } else if (exp_enabled) {
        nits = apply_exp_dynamic_hdr(nits, inp.uv);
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
        dtm_a: [f32; 4],
        dtm_b: [f32; 4],
        #[cfg(feature = "experimental-dynamic-hdr")]
        exp_a: [f32; 4],
        #[cfg(feature = "experimental-dynamic-hdr")]
        exp_b: [f32; 4],
        #[cfg(feature = "experimental-dynamic-hdr")]
        exp_c: [f32; 4],
        #[cfg(feature = "experimental-dynamic-hdr")]
        exp_d: [f32; 4],
    }

    #[cfg(feature = "experimental-dynamic-hdr")]
    struct ExpSceneAnalyzer {
        smoothed_peak_nits: f32,
        smoothed_apl_nits: f32,
        initialized: bool,
        last_key: Option<(usize, u64, u64, u64)>,
        last_stats: ExpDynamicHdrStats,
    }

    #[cfg(feature = "experimental-dynamic-hdr")]
    impl ExpSceneAnalyzer {
        fn new() -> Self {
            Self {
                smoothed_peak_nits: 400.0,
                smoothed_apl_nits: 40.0,
                initialized: false,
                last_key: None,
                last_stats: ExpDynamicHdrStats::default(),
            }
        }

        fn pq_eotf_nits(e: f32) -> f32 {
            const M1: f32 = 2610.0 / 16384.0;
            const M2: f32 = (2523.0 / 4096.0) * 128.0;
            const C1: f32 = 3424.0 / 4096.0;
            const C2: f32 = (2413.0 / 4096.0) * 32.0;
            const C3: f32 = (2392.0 / 4096.0) * 32.0;
            let ep = e.clamp(0.0, 1.0).powf(1.0 / M2);
            let num = (ep - C1).max(0.0);
            let den = (C2 - C3 * ep).max(1e-6);
            (num / den).powf(1.0 / M1) * 10000.0
        }

        fn hlg_approx_nits(e: f32) -> f32 {
            const A: f32 = 0.17883277;
            const B: f32 = 1.0 - 4.0 * A;
            const C: f32 = 0.55991073;
            let v = e.clamp(0.0, 1.0);
            let s = if v <= 0.5 {
                (v * v) / 3.0
            } else {
                (((v - C) / A).exp() + B) / 12.0
            };
            1000.0 * s.max(1e-6).powf(1.2)
        }

        fn analyze(
            &mut self,
            p: &HdrPresentParams<'_>,
            y_bias: f32,
            y_scale: f32,
            display_max_nits: f32,
        ) -> ExpDynamicHdrStats {
            let cfg = p.exp_dynamic_hdr;
            let eff_disp_max = if cfg.display_max_override_nits >= 200.0 {
                cfg.display_max_override_nits
            } else if display_max_nits.is_finite() && display_max_nits >= 200.0 {
                display_max_nits
            } else {
                1000.0
            };
            let paper_knee = cfg.paper_white_knee_nits.clamp(80.0, 350.0);
            if self.last_key != Some(p.frame_key) && p.width >= 4 && p.height >= 4 {
                let step_x = (p.width / 120).max(1) as usize;
                let step_y = (p.height / 68).max(1) as usize;
                let w = p.width as usize;
                let h = p.height as usize;
                let mut hist = [0u32; 256];
                let mut active_count = 0u32;
                let mut apl_sum = 0.0_f64;

                match p.format {
                    HdrFrameFormat::P010 => {
                        let row_bytes = w * 2;
                        if p.y_plane.len() >= row_bytes * h {
                            let mut y = 0usize;
                            while y < h {
                                let row = &p.y_plane[y * row_bytes..(y + 1) * row_bytes];
                                let mut x = 0usize;
                                while x < w {
                                    let raw = u16::from_le_bytes([row[x * 2], row[x * 2 + 1]])
                                        as f32
                                        / 65535.0;
                                    let yn = ((raw - y_bias) * y_scale).clamp(0.0, 1.0);
                                    if yn > 0.015 {
                                        let bin = ((yn * 255.0).round() as usize).min(255);
                                        hist[bin] += 1;
                                        active_count += 1;
                                        let nits = match p.transfer {
                                            HdrTransfer::Sdr => {
                                                let s = if yn <= 0.04045 {
                                                    yn / 12.92
                                                } else {
                                                    ((yn + 0.055) / 1.055).powf(2.4)
                                                };
                                                s.powf(cfg.sdr_gamma.clamp(1.6, 2.8) / 2.2)
                                                    * paper_knee
                                            }
                                            HdrTransfer::Pq => Self::pq_eotf_nits(yn),
                                            HdrTransfer::Hlg => Self::hlg_approx_nits(yn),
                                        };
                                        apl_sum += nits as f64;
                                    }
                                    x += step_x;
                                }
                                y += step_y;
                            }
                        }
                    }
                    HdrFrameFormat::Nv12 => {
                        if p.y_plane.len() >= w * h {
                            let mut y = 0usize;
                            while y < h {
                                let row = &p.y_plane[y * w..(y + 1) * w];
                                let mut x = 0usize;
                                while x < w {
                                    let raw = row[x] as f32 / 255.0;
                                    let yn = ((raw - y_bias) * y_scale).clamp(0.0, 1.0);
                                    if yn > 0.015 {
                                        let bin = ((yn * 255.0).round() as usize).min(255);
                                        hist[bin] += 1;
                                        active_count += 1;
                                        let nits = match p.transfer {
                                            HdrTransfer::Sdr => {
                                                let s = if yn <= 0.04045 {
                                                    yn / 12.92
                                                } else {
                                                    ((yn + 0.055) / 1.055).powf(2.4)
                                                };
                                                s.powf(cfg.sdr_gamma.clamp(1.6, 2.8) / 2.2)
                                                    * paper_knee
                                            }
                                            HdrTransfer::Pq => Self::pq_eotf_nits(yn),
                                            HdrTransfer::Hlg => Self::hlg_approx_nits(yn),
                                        };
                                        apl_sum += nits as f64;
                                    }
                                    x += step_x;
                                }
                                y += step_y;
                            }
                        }
                    }
                }

                let (raw_peak_nits, raw_apl_nits) = if active_count > 0 {
                    // 99.9th percentile ignores isolated hot noise pixels.
                    let target = ((active_count as f64) * 0.999).ceil() as u32;
                    let mut acc = 0u32;
                    let mut peak_bin = 255usize;
                    for (bin, &cnt) in hist.iter().enumerate() {
                        acc += cnt;
                        if acc >= target {
                            peak_bin = bin;
                            break;
                        }
                    }
                    let peak_yn = peak_bin as f32 / 255.0;
                    let peak_nits = match p.transfer {
                        HdrTransfer::Sdr => {
                            let s = if peak_yn <= 0.04045 {
                                peak_yn / 12.92
                            } else {
                                ((peak_yn + 0.055) / 1.055).powf(2.4)
                            };
                            s.powf(cfg.sdr_gamma.clamp(1.6, 2.8) / 2.2) * paper_knee
                        }
                        HdrTransfer::Pq => Self::pq_eotf_nits(peak_yn),
                        HdrTransfer::Hlg => Self::hlg_approx_nits(peak_yn),
                    };
                    let apl_nits = (apl_sum / active_count as f64) as f32;
                    (peak_nits.max(paper_knee), apl_nits.max(1.0))
                } else {
                    (paper_knee, 10.0)
                };

                let mut scene_cut = false;
                if !self.initialized {
                    self.smoothed_peak_nits = raw_peak_nits;
                    self.smoothed_apl_nits = raw_apl_nits;
                    self.initialized = true;
                } else {
                    let apl_rel = (raw_apl_nits - self.smoothed_apl_nits).abs()
                        / self.smoothed_apl_nits.max(8.0);
                    let peak_rel = (raw_peak_nits - self.smoothed_peak_nits).abs()
                        / self.smoothed_peak_nits.max(50.0);
                    if apl_rel > 0.35 || peak_rel > 0.45 {
                        // Scene cut: snap immediately to prevent brightness lag.
                        self.smoothed_peak_nits = raw_peak_nits;
                        self.smoothed_apl_nits = raw_apl_nits;
                        scene_cut = true;
                    } else {
                        // Continuous shot: smooth EMA to eliminate brightness pumping.
                        const ALPHA: f32 = 0.08;
                        self.smoothed_peak_nits +=
                            (raw_peak_nits - self.smoothed_peak_nits) * ALPHA;
                        self.smoothed_apl_nits += (raw_apl_nits - self.smoothed_apl_nits) * ALPHA;
                    }
                }
                self.last_key = Some(p.frame_key);
                self.last_stats.scene_cut_detected = scene_cut;
            }

            let headroom = (eff_disp_max / self.smoothed_peak_nits.max(paper_knee))
                .clamp(1.0, cfg.max_headroom_cap.max(1.0));
            self.last_stats.scene_peak_nits = self.smoothed_peak_nits;
            self.last_stats.scene_apl_nits = self.smoothed_apl_nits;
            self.last_stats.effective_display_max_nits = eff_disp_max;
            self.last_stats.effective_headroom = headroom;
            self.last_stats
        }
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

    pub(super) fn compile_hlsl(entry: PCSTR, target: PCSTR) -> Option<ID3DBlob> {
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
        swap_format: DXGI_FORMAT,
        swap_is_hdr: bool,
        last_rect: (i32, i32, u32, u32),
        uploaded_key: Option<(usize, u64, u64, u64)>,
        applied_meta: Option<Option<Hdr10StaticMetadata>>,
        visible: bool,
        vp_enum: Option<ID3D11VideoProcessorEnumerator>,
        vp: Option<ID3D11VideoProcessor>,
        vp_dims: (u32, u32, u32, u32),
        vp_in_tex: Option<ID3D11Texture2D>,
        vp_stage_tex: Option<ID3D11Texture2D>,
        vp_in_view: Option<ID3D11VideoProcessorInputView>,
        vp_in_dims: (u32, u32),
        vp_in_fmt: HdrFrameFormat,
        vp_uploaded_key: Option<(usize, u64, u64, u64)>,
        vsr_unsupported: bool,
        vsr_reject_hr: Option<i32>,
        truehdr_unsupported: bool,
        rtx_vsr_active: bool,
        rtx_hdr_active: bool,
        vsr_status: RtxVsrStatus,
        is_nvidia_adapter: bool,
        explicit_nvidia_dgpu: bool,
        dtm_analyzer: Hdr10DtmAnalyzer,
        #[cfg(feature = "experimental-dynamic-hdr")]
        exp_analyzer: ExpSceneAnalyzer,
        #[cfg(feature = "experimental-dynamic-hdr")]
        exp_ai: ExpAiHdrEngine,
        #[cfg(feature = "experimental-dynamic-hdr")]
        ai_map_tex: Option<ID3D11Texture2D>,
        #[cfg(feature = "experimental-dynamic-hdr")]
        ai_map_srv: Option<ID3D11ShaderResourceView>,
        #[cfg(feature = "experimental-dynamic-hdr")]
        ai_map_dims: (u32, u32),
        #[cfg(feature = "experimental-dynamic-hdr")]
        ai_map_uploaded_gen: u64,
    }

    /// Searches DXGI hardware adapters for an NVIDIA GPU (`VendorId == 0x10DE`),
    /// returning `(adapter, is_secondary_dgpu)` where `is_secondary_dgpu` is `true`
    /// on hybrid iGPU+dGPU systems (adapter index > 0).
    fn find_nvidia_adapter(factory: &IDXGIFactory4) -> Option<(IDXGIAdapter, bool)> {
        const NVIDIA_VENDOR_ID: u32 = 0x10DE;
        let mut idx = 0u32;
        // SAFETY: Enumerating DXGI adapters via live `factory`.
        while let Ok(adapter1) = unsafe { factory.EnumAdapters1(idx) } {
            if let Ok(desc) = unsafe { adapter1.GetDesc1() } {
                let is_sw = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
                if !is_sw && desc.VendorId == NVIDIA_VENDOR_ID {
                    if let Ok(adapter) = adapter1.cast::<IDXGIAdapter>() {
                        return Some((adapter, idx > 0));
                    }
                }
            }
            idx += 1;
        }
        None
    }

    impl D3d11Pipeline {
        fn create(
            parent_hwnd: HWND,
            init_w: u32,
            init_h: u32,
            prefer_nvidia: bool,
            init_hdr: bool,
        ) -> Result<Self, &'static str> {
            let w = init_w.max(2);
            let h = init_h.max(2);

            // SAFETY: Creating DXGI factory 1/4 first so RTX VSR can target NVIDIA dGPU on hybrid systems.
            let factory: IDXGIFactory4 =
                unsafe { CreateDXGIFactory1() }.map_err(|_| "dxgi_factory")?;
            let selected_nv = if prefer_nvidia {
                find_nvidia_adapter(&factory)
            } else {
                None
            };

            let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let (adapter_arg, driver_type, explicit_nvidia_dgpu) = match selected_nv.as_ref() {
                Some((adapter, is_secondary)) => {
                    (Some(adapter), D3D_DRIVER_TYPE_UNKNOWN, *is_secondary)
                }
                None => (None, D3D_DRIVER_TYPE_HARDWARE, false),
            };
            let primary_flags = if prefer_nvidia {
                D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT
            } else {
                D3D11_CREATE_DEVICE_BGRA_SUPPORT
            };
            // SAFETY: Creating hardware D3D11 device with BGRA (+ VIDEO when RTX VSR) support.
            let created = unsafe {
                D3D11CreateDevice(
                    adapter_arg,
                    driver_type,
                    HMODULE::default(),
                    primary_flags,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            };
            if created.is_err() && prefer_nvidia {
                device = None;
                context = None;
                // SAFETY: Fallback without `VIDEO_SUPPORT` if a legacy driver rejects the flag.
                unsafe {
                    D3D11CreateDevice(
                        adapter_arg,
                        driver_type,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&feature_levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        None,
                        Some(&mut context),
                    )
                }
                .map_err(|_| "d3d11_dev")?;
            } else {
                created.map_err(|_| "d3d11_dev")?;
            }
            let device = device.ok_or("d3d11_dev")?;
            let context = context.ok_or("d3d11_dev")?;
            let dxgi_device: IDXGIDevice = device.cast().map_err(|_| "dxgi_dev")?;
            let is_nvidia_adapter = selected_nv.is_some()
                || unsafe { dxgi_device.GetAdapter() }
                    .ok()
                    .and_then(|a| a.cast::<IDXGIAdapter1>().ok())
                    .and_then(|a1| unsafe { a1.GetDesc1() }.ok())
                    .is_some_and(|d| d.VendorId == 0x10DE);
            let dcomp_device: IDCompositionDevice =
                unsafe { DCompositionCreateDevice(&dxgi_device) }.map_err(|_| "dcomp_dev")?;
            let dcomp_target: IDCompositionTarget =
                unsafe { dcomp_device.CreateTargetForHwnd(parent_hwnd, false) }
                    .map_err(|_| "dcomp_target")?;
            let root_visual = unsafe { dcomp_device.CreateVisual() }.map_err(|_| "dcomp_vis")?;
            let video_visual = unsafe { dcomp_device.CreateVisual() }.map_err(|_| "dcomp_vis")?;
            let overlay_visual = unsafe { dcomp_device.CreateVisual() }.map_err(|_| "dcomp_vis")?;
            unsafe {
                root_visual
                    .AddVisual(&video_visual, false, None)
                    .map_err(|_| "dcomp_vis")?;
                root_visual
                    .AddVisual(&overlay_visual, true, Some(&video_visual))
                    .map_err(|_| "dcomp_vis")?;
                dcomp_target
                    .SetRoot(&root_visual)
                    .map_err(|_| "dcomp_vis")?;
            }

            let init_fmt = if init_hdr {
                DXGI_FORMAT_R10G10B10A2_UNORM
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: w,
                Height: h,
                Format: init_fmt,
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
                unsafe { factory.CreateSwapChainForComposition(&device, &swap_desc, None) }
                    .map_err(|_| "swapchain")?;
            let swap_chain: IDXGISwapChain4 = swap_chain1.cast().map_err(|_| "swapchain4")?;

            // Configure matching initial color space (PQ BT.2020 for HDR10, sRGB BT.709 for SDR).
            let init_cs = if init_hdr {
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            };
            // SAFETY: `swap_chain` is live.
            if init_hdr {
                unsafe { swap_chain.SetColorSpace1(init_cs) }.map_err(|_| "colorspace")?;
            } else {
                let _ = unsafe { swap_chain.SetColorSpace1(init_cs) };
            }

            // SAFETY: Creating Direct2D & DirectWrite factories for the transparent overlay visual.
            let d2d_factory: ID2D1Factory =
                unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                    .map_err(|_| "d2d")?;
            let dwrite_factory: IDWriteFactory =
                unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }.map_err(|_| "dwrite")?;

            let vs_blob = compile_hlsl(s!("vs_main"), s!("vs_5_0")).ok_or("hlsl_vs")?;
            let ps_blob = compile_hlsl(s!("ps_main"), s!("ps_5_0")).ok_or("hlsl_ps")?;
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
                    .map_err(|_| "vs")?;
                device
                    .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                    .map_err(|_| "ps")?;
            }
            let vs = vs.ok_or("vs")?;
            let ps = ps.ok_or("ps")?;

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
            unsafe { device.CreateBuffer(&cb_desc, None, Some(&mut cbuffer)) }
                .map_err(|_| "cbuf")?;
            let cbuffer = cbuffer.ok_or("cbuf")?;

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
            let lin_sampler = make_sampler(D3D11_FILTER_MIN_MAG_MIP_LINEAR).ok_or("samp")?;
            let near_sampler = make_sampler(D3D11_FILTER_MIN_MAG_MIP_POINT).ok_or("samp")?;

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
                swap_format: init_fmt,
                swap_is_hdr: init_hdr,
                last_rect: (0, 0, 0, 0),
                uploaded_key: None,
                applied_meta: None,
                visible: false,
                vp_enum: None,
                vp: None,
                vp_dims: (0, 0, 0, 0),
                vp_in_tex: None,
                vp_stage_tex: None,
                vp_in_view: None,
                vp_in_dims: (0, 0),
                vp_in_fmt: HdrFrameFormat::Nv12,
                vp_uploaded_key: None,
                vsr_unsupported: false,
                vsr_reject_hr: None,
                truehdr_unsupported: false,
                rtx_vsr_active: false,
                rtx_hdr_active: false,
                vsr_status: RtxVsrStatus::Standby,
                is_nvidia_adapter,
                explicit_nvidia_dgpu,
                dtm_analyzer: Hdr10DtmAnalyzer::new(),
                #[cfg(feature = "experimental-dynamic-hdr")]
                exp_analyzer: ExpSceneAnalyzer::new(),
                #[cfg(feature = "experimental-dynamic-hdr")]
                exp_ai: ExpAiHdrEngine::new(),
                #[cfg(feature = "experimental-dynamic-hdr")]
                ai_map_tex: None,
                #[cfg(feature = "experimental-dynamic-hdr")]
                ai_map_srv: None,
                #[cfg(feature = "experimental-dynamic-hdr")]
                ai_map_dims: (0, 0),
                #[cfg(feature = "experimental-dynamic-hdr")]
                ai_map_uploaded_gen: 0,
            };
            pipe.recreate_rtv().ok_or("rtv")?;
            Ok(pipe)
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

        fn ensure_swapchain_size(&mut self, w: u32, h: u32, is_hdr: bool) -> bool {
            let w = w.max(2);
            let h = h.max(2);
            let target_fmt = if is_hdr {
                DXGI_FORMAT_R10G10B10A2_UNORM
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            if self.swap_dims == (w, h) && self.swap_format == target_fmt && self.rtv.is_some() {
                return true;
            }
            // Release RTV before resizing buffers.
            self.rtv = None;
            unsafe {
                self.context.OMSetRenderTargets(None, None);
            }
            // SAFETY: All outstanding back-buffer references have been released.
            let hr = unsafe {
                self.swap_chain
                    .ResizeBuffers(2, w, h, target_fmt, DXGI_SWAP_CHAIN_FLAG(0))
            };
            if hr.is_err() {
                return false;
            }
            self.swap_dims = (w, h);
            if self.swap_format != target_fmt {
                self.swap_format = target_fmt;
                // Force `ensure_swapchain_colorspace` to reapply matching colorspace.
                self.swap_is_hdr = !is_hdr;
            }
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

        #[cfg(feature = "experimental-dynamic-hdr")]
        fn ensure_ai_map_texture(&mut self, w: u32, h: u32) -> bool {
            if self.ai_map_tex.is_some() && self.ai_map_dims == (w, h) {
                return true;
            }
            self.ai_map_tex = None;
            self.ai_map_srv = None;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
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
            // SAFETY: Valid RGBA16F texture descriptor.
            if unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.is_err() {
                return false;
            }
            let Some(tex) = tex else { return false };
            let srv_desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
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
            if unsafe {
                self.device
                    .CreateShaderResourceView(&tex, Some(&srv_desc), Some(&mut srv))
            }
            .is_err()
            {
                return false;
            }
            let Some(srv) = srv else { return false };
            self.ai_map_tex = Some(tex);
            self.ai_map_srv = Some(srv);
            self.ai_map_dims = (w, h);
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
            let has_content = !overlay.subtitle_lines.is_empty()
                || !overlay.pgs_bitmaps.is_empty()
                || overlay.tooltip.is_some();
            if !has_content && !self.overlay_attached {
                // Avoid allocating a 4K (~66 MB) BGRA overlay swapchain until a
                // subtitle or tooltip is actually displayed.
                return false;
            }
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

        fn ensure_swapchain_colorspace(&mut self, is_hdr: bool) {
            if self.swap_is_hdr == is_hdr {
                return;
            }
            let cs = if is_hdr {
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            };
            // SAFETY: `swap_chain` is live and `R10G10B10A2_UNORM` supports both PQ2020 and sRGB709.
            if unsafe { self.swap_chain.SetColorSpace1(cs) }.is_ok() {
                self.swap_is_hdr = is_hdr;
            }
        }

        /// Attempts NVIDIA RTX Video Super Resolution and/or RTX Video HDR (TrueHDR)
        /// via D3D11 Video Processor. Native HDR sources (`Pq`/`Hlg`) never enable TrueHDR.
        fn try_present_rtx_vp(
            &mut self,
            p: &HdrPresentParams<'_>,
            rw: u32,
            rh: u32,
            is_wide_gamut_sdr: bool,
        ) -> bool {
            // Wide-gamut BT.2020 SDR stays on our 203-nit PQ HLSL shader path
            // (with FSR fallback when VSR is selected) so D3D11 VideoProcessor
            // never dims G22->G2084 to 80 nits or double-expands the gamut.
            if is_wide_gamut_sdr {
                return false;
            }
            let want_vsr_req = p.upscaler == HdrUpscalerMode::RtxVsr;
            let want_truehdr_req =
                p.rtx_hdr && p.transfer == HdrTransfer::Sdr && p.matrix != HdrColorMatrix::Bt2020;
            if !self.is_nvidia_adapter {
                if want_vsr_req {
                    self.vsr_status = RtxVsrStatus::NoNvidiaGpu;
                }
                return false;
            }
            if p.pixel_blend >= 0.99 {
                self.vsr_status = RtxVsrStatus::Standby;
                return false;
            }
            let mut can_vsr = false;
            if want_vsr_req {
                if self.vsr_unsupported {
                    self.vsr_status = self.vsr_reject_hr.map_or(
                        RtxVsrStatus::VideoProcessorFailed,
                        RtxVsrStatus::DriverRejected,
                    );
                } else if p.height > 1440 {
                    self.vsr_status = RtxVsrStatus::SourceTooLarge;
                } else if rw <= p.width && rh <= p.height {
                    self.vsr_status = RtxVsrStatus::NotUpscaling;
                } else {
                    can_vsr = true;
                }
            }
            let can_truehdr = want_truehdr_req && !self.truehdr_unsupported;
            if !can_vsr && !can_truehdr {
                return false;
            }
            let Ok(vdev) = self.device.cast::<ID3D11VideoDevice>() else {
                self.vsr_unsupported = true;
                self.vsr_status = RtxVsrStatus::VideoProcessorFailed;
                return false;
            };
            let Ok(vctx) = self.context.cast::<ID3D11VideoContext>() else {
                self.vsr_unsupported = true;
                self.vsr_status = RtxVsrStatus::VideoProcessorFailed;
                return false;
            };
            let want_dims = (p.width, p.height, rw, rh);
            if self.vp.is_none() || self.vp_dims != want_dims {
                self.vp = None;
                self.vp_enum = None;
                self.vp_in_view = None;
                let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: 60,
                        Denominator: 1,
                    },
                    InputWidth: p.width,
                    InputHeight: p.height,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: 60,
                        Denominator: 1,
                    },
                    OutputWidth: rw,
                    OutputHeight: rh,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                // SAFETY: Valid D3D11 video processor content descriptor.
                let Ok(vp_enum) = (unsafe { vdev.CreateVideoProcessorEnumerator(&content_desc) })
                else {
                    self.vsr_unsupported = true;
                    self.vsr_status = RtxVsrStatus::VideoProcessorFailed;
                    return false;
                };
                let Ok(vp) = (unsafe { vdev.CreateVideoProcessor(&vp_enum, 0) }) else {
                    self.vsr_unsupported = true;
                    self.vsr_status = RtxVsrStatus::VideoProcessorFailed;
                    return false;
                };
                self.vp_enum = Some(vp_enum);
                self.vp = Some(vp);
                self.vp_dims = want_dims;
            }

            if self.vp_in_tex.is_none()
                || self.vp_in_view.is_none()
                || self.vp_in_dims != (p.width, p.height)
                || self.vp_in_fmt != p.format
            {
                self.vp_in_view = None;
                self.vp_in_tex = None;
                self.vp_stage_tex = None;
                self.vp_uploaded_key = None;
                let dxgi_fmt = match p.format {
                    HdrFrameFormat::P010 => DXGI_FORMAT_P010,
                    HdrFrameFormat::Nv12 => DXGI_FORMAT_NV12,
                };
                let mut gpu_desc = D3D11_TEXTURE2D_DESC {
                    Width: p.width,
                    Height: p.height,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: dxgi_fmt,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_DECODER.0 as u32,
                    CPUAccessFlags: 0,
                    MiscFlags: 0,
                };
                let stage_desc = D3D11_TEXTURE2D_DESC {
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..gpu_desc
                };
                let mut in_tex: Option<ID3D11Texture2D> = None;
                let mut stage_tex: Option<ID3D11Texture2D> = None;
                // SAFETY: Prefer `D3D11_BIND_DECODER` for NVIDIA VSR decoder-surface compatibility,
                // falling back to `BindFlags = 0` if rejected.
                let mut in_ok = unsafe {
                    self.device
                        .CreateTexture2D(&gpu_desc, None, Some(&mut in_tex))
                }
                .is_ok();
                if !in_ok {
                    gpu_desc.BindFlags = 0;
                    in_tex = None;
                    in_ok = unsafe {
                        self.device
                            .CreateTexture2D(&gpu_desc, None, Some(&mut in_tex))
                    }
                    .is_ok();
                }
                if !in_ok {
                    self.vsr_status = RtxVsrStatus::StepFailed("vp_in_tex");
                    return false;
                }
                if unsafe {
                    self.device
                        .CreateTexture2D(&stage_desc, None, Some(&mut stage_tex))
                }
                .is_err()
                {
                    self.vsr_status = RtxVsrStatus::StepFailed("vp_stage_tex");
                    return false;
                }
                let (Some(in_tex), Some(stage_tex), Some(vp_enum)) =
                    (in_tex, stage_tex, self.vp_enum.as_ref())
                else {
                    self.vsr_status = RtxVsrStatus::StepFailed("vp_tex_null");
                    return false;
                };
                let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
                // SAFETY: Creating video processor input view on packed NV12/P010 texture.
                if unsafe {
                    vdev.CreateVideoProcessorInputView(
                        &in_tex,
                        vp_enum,
                        &iv_desc,
                        Some(&mut in_view),
                    )
                }
                .is_err()
                {
                    self.vsr_status = RtxVsrStatus::StepFailed("vp_in_view");
                    return false;
                }
                self.vp_in_tex = Some(in_tex);
                self.vp_stage_tex = Some(stage_tex);
                self.vp_in_view = in_view;
                self.vp_in_dims = (p.width, p.height);
                self.vp_in_fmt = p.format;
            }

            if self.vp_uploaded_key != Some(p.frame_key) {
                let (Some(stage), Some(in_tex)) =
                    (self.vp_stage_tex.as_ref(), self.vp_in_tex.as_ref())
                else {
                    return false;
                };
                let row_bytes = match p.format {
                    HdrFrameFormat::P010 => (p.width as usize).saturating_mul(2),
                    HdrFrameFormat::Nv12 => p.width as usize,
                };
                let h = p.height as usize;
                let uv_h = h / 2;
                if p.y_plane.len() < row_bytes.saturating_mul(h)
                    || p.uv_plane.len() < row_bytes.saturating_mul(uv_h)
                {
                    return false;
                }
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                // SAFETY: Mapping staging texture for row-by-row NV12/P010 upload.
                if unsafe {
                    self.context
                        .Map(stage, 0, D3D11_MAP_WRITE, 0, Some(&mut mapped))
                }
                .is_err()
                {
                    self.vsr_status = RtxVsrStatus::StepFailed("vp_map");
                    return false;
                }
                let dst_pitch = mapped.RowPitch as usize;
                if dst_pitch >= row_bytes {
                    // SAFETY: Mapped staging surface has `dst_pitch * (h + uv_h)` writable bytes.
                    unsafe {
                        let dst_base = mapped.pData as *mut u8;
                        for y in 0..h {
                            std::ptr::copy_nonoverlapping(
                                p.y_plane.as_ptr().add(y * row_bytes),
                                dst_base.add(y * dst_pitch),
                                row_bytes,
                            );
                        }
                        let uv_dst = dst_base.add(h * dst_pitch);
                        for y in 0..uv_h {
                            std::ptr::copy_nonoverlapping(
                                p.uv_plane.as_ptr().add(y * row_bytes),
                                uv_dst.add(y * dst_pitch),
                                row_bytes,
                            );
                        }
                    }
                }
                // SAFETY: Unmapping and copying staging texture to GPU default texture.
                unsafe {
                    self.context.Unmap(stage, 0);
                    self.context.CopyResource(in_tex, stage);
                }
                self.vp_uploaded_key = Some(p.frame_key);
            }

            let (Some(vp), Some(vp_enum), Some(in_view)) = (
                self.vp.as_ref(),
                self.vp_enum.as_ref(),
                self.vp_in_view.as_ref(),
            ) else {
                self.vsr_status = RtxVsrStatus::StepFailed("vp_missing");
                return false;
            };
            // SAFETY: Getting swapchain backbuffer 0 for video processor output view.
            let Ok(back_buf) = (unsafe { self.swap_chain.GetBuffer::<ID3D11Texture2D>(0) }) else {
                self.vsr_status = RtxVsrStatus::StepFailed("vp_backbuf");
                return false;
            };
            let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
            // SAFETY: Creating transient output view bound to swapchain backbuffer 0.
            if unsafe {
                vdev.CreateVideoProcessorOutputView(
                    &back_buf,
                    vp_enum,
                    &ov_desc,
                    Some(&mut out_view),
                )
            }
            .is_err()
            {
                self.vsr_status = RtxVsrStatus::StepFailed("vp_out_view");
                return false;
            }
            let Some(out_view) = out_view else {
                self.vsr_status = RtxVsrStatus::StepFailed("vp_out_view");
                return false;
            };

            let src_rect = RECT {
                left: (p.uv_rect[0] * p.width as f32).round() as i32,
                top: (p.uv_rect[1] * p.height as f32).round() as i32,
                right: (p.uv_rect[2] * p.width as f32).round().max(1.0) as i32,
                bottom: (p.uv_rect[3] * p.height as f32).round().max(1.0) as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: rw as i32,
                bottom: rh as i32,
            };
            let stream_cs: DXGI_COLOR_SPACE_TYPE = match (p.transfer, p.matrix, p.range) {
                (HdrTransfer::Pq, _, _) => DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020,
                (HdrTransfer::Hlg, _, _) => DXGI_COLOR_SPACE_YCBCR_STUDIO_GHLG_TOPLEFT_P2020,
                (HdrTransfer::Sdr, HdrColorMatrix::Bt601, HdrColorRange::Tv) => {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P601
                }
                (HdrTransfer::Sdr, HdrColorMatrix::Bt601, HdrColorRange::Pc) => {
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P601
                }
                (HdrTransfer::Sdr, HdrColorMatrix::Bt2020, HdrColorRange::Tv) => {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P2020
                }
                (HdrTransfer::Sdr, HdrColorMatrix::Bt2020, HdrColorRange::Pc) => {
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P2020
                }
                (HdrTransfer::Sdr, HdrColorMatrix::Bt709, HdrColorRange::Pc) => {
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                }
                (HdrTransfer::Sdr, HdrColorMatrix::Bt709, HdrColorRange::Tv) => {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                }
            };
            let out_cs = if p.transfer != HdrTransfer::Sdr || can_truehdr || is_wide_gamut_sdr {
                DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
            } else {
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
            };
            let vsr_ext = NvidiaStreamExt {
                version: 0x1,
                method: 0x2,
                enable: u32::from(can_vsr),
            };
            let truehdr_ext = NvidiaStreamExt {
                version: 0x4,
                method: 0x3,
                enable: u32::from(can_truehdr),
            };
            // SAFETY: Configuring video processor rects, color spaces, disabling auto-processing,
            // and setting NVIDIA VSR & TrueHDR stream extensions independently right before Blt.
            let (vsr_hr, truehdr_hr) = unsafe {
                vctx.VideoProcessorSetStreamFrameFormat(
                    vp,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                vctx.VideoProcessorSetStreamAutoProcessingMode(vp, 0, false);
                vctx.VideoProcessorSetStreamSourceRect(vp, 0, true, Some(&src_rect));
                vctx.VideoProcessorSetStreamDestRect(vp, 0, true, Some(&dst_rect));
                vctx.VideoProcessorSetOutputTargetRect(vp, true, Some(&dst_rect));
                if let Ok(vctx1) = self.context.cast::<ID3D11VideoContext1>() {
                    vctx1.VideoProcessorSetStreamColorSpace1(vp, 0, stream_cs);
                    vctx1.VideoProcessorSetOutputColorSpace1(vp, out_cs);
                }
                let v_hr = vctx.VideoProcessorSetStreamExtension(
                    vp,
                    0,
                    &NVIDIA_PPE_GUID,
                    std::mem::size_of::<NvidiaStreamExt>() as u32,
                    &vsr_ext as *const NvidiaStreamExt as *const c_void,
                );
                let h_hr = vctx.VideoProcessorSetStreamExtension(
                    vp,
                    0,
                    &NVIDIA_TRUEHDR_GUID,
                    std::mem::size_of::<NvidiaStreamExt>() as u32,
                    &truehdr_ext as *const NvidiaStreamExt as *const c_void,
                );
                (v_hr, h_hr)
            };
            let mut vsr_ok = can_vsr;
            if can_vsr && vsr_hr < 0 {
                self.vsr_unsupported = true;
                self.vsr_reject_hr = Some(vsr_hr);
                self.vsr_status = RtxVsrStatus::DriverRejected(vsr_hr);
                vsr_ok = false;
            }
            let mut truehdr_ok = can_truehdr;
            if can_truehdr && truehdr_hr < 0 {
                self.truehdr_unsupported = true;
                truehdr_ok = false;
            }
            if !vsr_ok && !truehdr_ok {
                return false;
            }
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(in_view.clone())),
                ..Default::default()
            }];
            // SAFETY: `streams[0]` owns a cloned COM reference that is released right after Blt.
            let blt_res = unsafe { vctx.VideoProcessorBlt(vp, &out_view, 0, &streams) };
            // SAFETY: Release cloned COM pointer inside `ManuallyDrop`.
            unsafe { ManuallyDrop::drop(&mut streams[0].pInputSurface) };
            if blt_res.is_err() {
                if want_vsr_req {
                    self.vsr_status = RtxVsrStatus::VideoProcessorFailed;
                }
                return false;
            }
            // SAFETY: Present swapchain without stalling eframe's vsync loop.
            let _ = unsafe { self.swap_chain.Present(0, DXGI_PRESENT(0)) };
            if vsr_ok {
                self.vsr_status = RtxVsrStatus::Active;
            }
            self.rtx_vsr_active = vsr_ok;
            self.rtx_hdr_active = truehdr_ok;
            true
        }

        fn present(
            &mut self,
            p: HdrPresentParams<'_>,
            display_max_nits: f32,
            display_hdr_active: bool,
        ) -> bool {
            self.rtx_vsr_active = false;
            self.rtx_hdr_active = false;
            self.vsr_status = RtxVsrStatus::Standby;
            let (rx, ry, rw, rh) = p.rect_px;
            if rw < 2 || rh < 2 {
                self.hide();
                return false;
            }
            let is_native_hdr = p.transfer != HdrTransfer::Sdr;
            let is_wide_gamut_sdr =
                !is_native_hdr && p.matrix == HdrColorMatrix::Bt2020 && display_hdr_active;
            let want_rtx_hdr = p.rtx_hdr && !is_native_hdr && p.matrix != HdrColorMatrix::Bt2020;
            let want_hdr10_dtm = should_run_dtm(p.transfer, p.hdr10_plus_peak_nits, p.hdr10_dtm);
            #[cfg(feature = "experimental-dynamic-hdr")]
            let want_exp_hdr_sdr = p.exp_dynamic_hdr.enabled && !is_native_hdr && !want_rtx_hdr;
            #[cfg(not(feature = "experimental-dynamic-hdr"))]
            let want_exp_hdr_sdr = false;
            let is_hdr_output =
                is_native_hdr || want_rtx_hdr || want_exp_hdr_sdr || is_wide_gamut_sdr;
            if !self.ensure_swapchain_size(rw, rh, is_hdr_output) {
                self.vsr_status = RtxVsrStatus::StepFailed("resize_swapchain");
                return false;
            }
            self.ensure_swapchain_colorspace(is_hdr_output);
            if is_native_hdr {
                self.apply_hdr_metadata_if_needed(p.metadata);
            }

            // Try NVIDIA RTX VSR / RTX Video HDR via D3D11 Video Processor when requested.
            // Bypass Video Processor when HDR10 DTM, BT.2020 wide-gamut SDR, or
            // experimental Dynamic HDR is active so our HLSL pipeline owns color/tone.
            #[cfg(feature = "experimental-dynamic-hdr")]
            let bypass_vp_for_exp = p.exp_dynamic_hdr.enabled;
            #[cfg(not(feature = "experimental-dynamic-hdr"))]
            let bypass_vp_for_exp = false;
            let bypass_vp = bypass_vp_for_exp || want_hdr10_dtm || is_wide_gamut_sdr;
            let used_vp = !bypass_vp
                && (p.upscaler == HdrUpscalerMode::RtxVsr || want_rtx_hdr)
                && self.try_present_rtx_vp(&p, rw, rh, is_wide_gamut_sdr);
            if !used_vp && !is_native_hdr && !want_exp_hdr_sdr && !is_wide_gamut_sdr {
                // SDR mode only uses DirectComposition for RTX VSR / RTX Video HDR / BT.2020 wide gamut;
                // fall back to wgpu SDR renderer otherwise.
                self.dtm_analyzer
                    .set_inactive(display_max_nits, p.hdr10_dtm);
                self.hide();
                return false;
            }

            if used_vp {
                self.dtm_analyzer
                    .set_inactive(display_max_nits, p.hdr10_dtm);
                // Release unused shader textures (~25 MB at 4K P010) while the
                // D3D11 Video Processor path owns the frame.
                if self.y_tex.is_some() || self.uv_tex.is_some() {
                    self.y_srv = None;
                    self.y_tex = None;
                    self.uv_srv = None;
                    self.uv_tex = None;
                    self.tex_dims = (0, 0);
                    self.uploaded_key = None;
                }
                let mut dcomp_dirty = false;
                if self.last_rect != p.rect_px || !self.visible {
                    // SAFETY: Flush the presented VSR/HDR frame before re-attaching
                    // the DirectComposition visual so DWM never latches an empty buffer.
                    unsafe {
                        if !self.visible {
                            self.context.Flush();
                            let _ = self.video_visual.SetContent(&self.swap_chain);
                        }
                        let _ = self.video_visual.SetOffsetX2(rx as f32);
                        let _ = self.video_visual.SetOffsetY2(ry as f32);
                        let _ = self.overlay_visual.SetOffsetX2(rx as f32);
                        let _ = self.overlay_visual.SetOffsetY2(ry as f32);
                    }
                    self.last_rect = p.rect_px;
                    self.visible = true;
                    dcomp_dirty = true;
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
                return true;
            }

            // Release unused Video Processor surfaces (~50 MB at 4K P010) when
            // running the direct HDR10 shader path.
            if self.vp_in_tex.is_some() || self.vp_stage_tex.is_some() {
                self.vp_in_view = None;
                self.vp_in_tex = None;
                self.vp_stage_tex = None;
                self.vp_in_dims = (0, 0);
                self.vp_uploaded_key = None;
            }
            if !self.ensure_video_textures(p.width, p.height, p.format) {
                return false;
            }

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
            let upscaler_mode = match p.upscaler {
                HdrUpscalerMode::Off => 0.0_f32,
                HdrUpscalerMode::Cas => 1.0_f32,
                HdrUpscalerMode::Fsr | HdrUpscalerMode::RtxVsr => 2.0_f32,
                HdrUpscalerMode::Anime4k => 3.0_f32,
            };
            let eff_scale = if p.effective_scale.is_finite() {
                p.effective_scale.max(0.001)
            } else {
                1.0
            };
            let dtm_stats = self
                .dtm_analyzer
                .analyze(&p, y_bias, y_scale, display_max_nits);
            #[cfg(feature = "experimental-dynamic-hdr")]
            let exp_stats = self
                .exp_analyzer
                .analyze(&p, y_bias, y_scale, display_max_nits);
            #[cfg(feature = "experimental-dynamic-hdr")]
            let exp_cfg = p.exp_dynamic_hdr;
            #[cfg(feature = "experimental-dynamic-hdr")]
            let ai_active = if exp_cfg.enabled && p.transfer == HdrTransfer::Sdr {
                self.exp_ai.submit_frame(
                    &p,
                    y_bias,
                    y_scale,
                    uv_scale,
                    uv_center,
                    (cr_r, cb_g, cr_g, cb_b),
                    exp_cfg.ai_infer_width,
                    exp_cfg.paper_white_knee_nits.clamp(80.0, 350.0),
                    exp_cfg.sdr_gamma,
                );
                if let Some(map) = self.exp_ai.latest_map() {
                    if self.ensure_ai_map_texture(map.width, map.height) {
                        if self.ai_map_uploaded_gen != map.gen {
                            if let Some(tex) = self.ai_map_tex.as_ref() {
                                let row_pitch = map.width.saturating_mul(8);
                                // SAFETY: `map.rgba16f` has `width * height * 4` u16 elements (8 bytes/px).
                                unsafe {
                                    self.context.UpdateSubresource(
                                        tex,
                                        0,
                                        None,
                                        map.rgba16f.as_ptr() as *const c_void,
                                        row_pitch,
                                        0,
                                    );
                                }
                                self.ai_map_uploaded_gen = map.gen;
                            }
                        }
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            } else {
                false
            };
            let uniforms = HdrUniforms {
                uv_rect: p.uv_rect,
                params: [y_bias, y_scale, uv_scale, p.pixel_blend.clamp(0.0, 1.0)],
                coeffs: [cr_r, cb_g, cr_g, cb_b],
                flags: [
                    uv_center,
                    match p.transfer {
                        HdrTransfer::Sdr => 0.0,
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
                    upscaler_mode,
                    eff_scale,
                ],
                dtm_a: [
                    if dtm_stats.active { 1.0 } else { 0.0 },
                    p.hdr10_dtm.strength.clamp(0.0, 1.0),
                    p.hdr10_dtm.midtone_lift.clamp(0.0, 1.0),
                    p.hdr10_dtm.shadow_tighten.clamp(0.0, 1.0),
                ],
                dtm_b: [
                    dtm_stats.scene_apl_nits,
                    dtm_stats.scene_p99_nits,
                    dtm_stats.effective_display_max_nits,
                    if p.transfer == HdrTransfer::Hlg {
                        1.0
                    } else {
                        0.0
                    },
                ],
                #[cfg(feature = "experimental-dynamic-hdr")]
                exp_a: [
                    if exp_cfg.enabled { 1.0 } else { 0.0 },
                    exp_stats.scene_peak_nits,
                    exp_stats.scene_apl_nits,
                    exp_cfg.paper_white_knee_nits.clamp(80.0, 350.0),
                ],
                #[cfg(feature = "experimental-dynamic-hdr")]
                exp_b: [
                    exp_cfg.max_headroom_cap.clamp(1.0, 6.0),
                    exp_cfg.highlight_boost.clamp(0.0, 2.0),
                    exp_cfg.illum_boost.clamp(0.0, 1.5),
                    exp_cfg.paper_suppress.clamp(0.0, 1.0),
                ],
                #[cfg(feature = "experimental-dynamic-hdr")]
                exp_c: [
                    exp_cfg.shadow_tighten.clamp(0.0, 0.5),
                    exp_cfg.boost_curve_power.clamp(0.25, 4.0),
                    exp_stats.effective_display_max_nits,
                    exp_cfg.sdr_gamma.clamp(1.6, 2.8),
                ],
                #[cfg(feature = "experimental-dynamic-hdr")]
                exp_d: [
                    if ai_active { 1.0 } else { 0.0 },
                    exp_cfg.ai_strength.clamp(0.0, 1.8),
                    exp_cfg.ai_color_blend.clamp(0.0, 1.0),
                    exp_cfg.ai_shadow_tighten.clamp(0.0, 1.0),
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
            #[cfg(feature = "experimental-dynamic-hdr")]
            let srvs = [
                self.y_srv.clone(),
                self.uv_srv.clone(),
                self.ai_map_srv.clone(),
            ];
            #[cfg(not(feature = "experimental-dynamic-hdr"))]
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
            let mut dcomp_dirty = false;
            if self.last_rect != p.rect_px || !self.visible {
                // SAFETY: Flush the drawn HDR10 frame before re-attaching the visual.
                unsafe {
                    if !self.visible {
                        self.context.Flush();
                        let _ = self.video_visual.SetContent(&self.swap_chain);
                    }
                    let _ = self.video_visual.SetOffsetX2(rx as f32);
                    let _ = self.video_visual.SetOffsetY2(ry as f32);
                    let _ = self.overlay_visual.SetOffsetX2(rx as f32);
                    let _ = self.overlay_visual.SetOffsetY2(ry as f32);
                }
                self.last_rect = p.rect_px;
                self.visible = true;
                dcomp_dirty = true;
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
            self.rtx_vsr_active = false;
            self.rtx_hdr_active = false;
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
                self.overlay_rt = None;
                self.overlay_swap_chain = None;
                self.overlay_dims = (0, 0);
            }
        }
    }

    impl Drop for D3d11Pipeline {
        fn drop(&mut self) {
            self.hide();
            self.vp_in_view = None;
            self.vp_in_tex = None;
            self.vp_stage_tex = None;
            self.vp = None;
            self.vp_enum = None;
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
        init_fail_step: Option<&'static str>,
        nvidia_adapter_missing: bool,
        has_nvidia_gpu: bool,
        cached_display: HdrDisplayInfo,
        last_display_check: Option<Instant>,
        #[cfg(feature = "experimental-dynamic-hdr")]
        pending_ai_model_path: Option<PathBuf>,
    }

    impl WindowsHdrPresenter {
        pub fn new(parent_hwnd: isize) -> Option<Self> {
            if parent_hwnd == 0 {
                return None;
            }
            // SAFETY: Lightweight one-time DXGI factory probe to detect NVIDIA GPU presence.
            let has_nvidia_gpu = unsafe { CreateDXGIFactory1::<IDXGIFactory4>() }
                .ok()
                .and_then(|f| find_nvidia_adapter(&f))
                .is_some();
            Some(Self {
                parent_hwnd: HWND(parent_hwnd as *mut c_void),
                pipeline: None,
                pipeline_failed: false,
                init_fail_step: None,
                nvidia_adapter_missing: !has_nvidia_gpu,
                has_nvidia_gpu,
                cached_display: HdrDisplayInfo::default(),
                last_display_check: None,
                #[cfg(feature = "experimental-dynamic-hdr")]
                pending_ai_model_path: None,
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
            let is_native_hdr = params.transfer != HdrTransfer::Sdr;
            let is_wide_gamut_sdr = !is_native_hdr
                && params.matrix == HdrColorMatrix::Bt2020
                && display_info.hdr_active;
            let want_rtx_hdr =
                params.rtx_hdr && !is_native_hdr && params.matrix != HdrColorMatrix::Bt2020;
            let want_hdr10_dtm = should_run_dtm(
                params.transfer,
                params.hdr10_plus_peak_nits,
                params.hdr10_dtm,
            );
            #[cfg(feature = "experimental-dynamic-hdr")]
            let want_exp_hdr_sdr =
                params.exp_dynamic_hdr.enabled && !is_native_hdr && !want_rtx_hdr;
            #[cfg(not(feature = "experimental-dynamic-hdr"))]
            let want_exp_hdr_sdr = false;
            let want_nvidia = (!is_wide_gamut_sdr
                && !want_hdr10_dtm
                && params.upscaler == HdrUpscalerMode::RtxVsr)
                || want_rtx_hdr;
            let is_hdr_output =
                is_native_hdr || want_rtx_hdr || want_exp_hdr_sdr || is_wide_gamut_sdr;
            let is_sdr_vsr_only = !is_hdr_output && want_nvidia;
            if !is_sdr_vsr_only && !display_info.hdr_active {
                self.hide();
                return false;
            }
            // On hybrid iGPU+dGPU machines, keep default iGPU for normal playback
            // and only switch the D3D11 DirectComposition pipeline to the NVIDIA
            // dGPU while RTX VSR or RTX Video HDR is active (releasing it once off).
            let need_recreate = match self.pipeline.as_ref() {
                None => true,
                Some(pipe)
                    if want_nvidia && !pipe.is_nvidia_adapter && !self.nvidia_adapter_missing =>
                {
                    true
                }
                Some(pipe) if !want_nvidia && pipe.explicit_nvidia_dgpu => true,
                Some(_) => false,
            };
            if need_recreate {
                self.pipeline = None;
                self.init_fail_step = None;
                let (_, _, rw, rh) = params.rect_px;
                match D3d11Pipeline::create(self.parent_hwnd, rw, rh, want_nvidia, is_hdr_output) {
                    #[cfg_attr(not(feature = "experimental-dynamic-hdr"), allow(unused_mut))]
                    Ok(mut pipe) => {
                        if want_nvidia && !pipe.is_nvidia_adapter {
                            self.nvidia_adapter_missing = true;
                        }
                        #[cfg(feature = "experimental-dynamic-hdr")]
                        if let Some(ref model_path) = self.pending_ai_model_path {
                            pipe.exp_ai.load_model(model_path);
                        }
                        self.pipeline = Some(pipe);
                    }
                    Err(step) => {
                        self.init_fail_step = Some(step);
                        if !want_nvidia {
                            self.pipeline_failed = true;
                        }
                        return false;
                    }
                }
            }
            if let Some(pipe) = self.pipeline.as_mut() {
                pipe.present(
                    params,
                    display_info.max_luminance_nits,
                    display_info.hdr_active,
                )
            } else {
                false
            }
        }

        pub fn rtx_vsr_active(&self) -> bool {
            self.pipeline.as_ref().is_some_and(|p| p.rtx_vsr_active)
        }

        pub fn rtx_hdr_active(&self) -> bool {
            self.pipeline.as_ref().is_some_and(|p| p.rtx_hdr_active)
        }

        pub fn supports_rtx_video(&self) -> bool {
            self.has_nvidia_gpu && !self.nvidia_adapter_missing
        }

        pub fn rtx_vsr_status(&self) -> RtxVsrStatus {
            if self.nvidia_adapter_missing {
                return RtxVsrStatus::NoNvidiaGpu;
            }
            if let Some(step) = self.init_fail_step {
                return RtxVsrStatus::StepFailed(step);
            }
            self.pipeline
                .as_ref()
                .map_or(RtxVsrStatus::Standby, |p| p.vsr_status)
        }

        pub fn hdr10_dtm_stats(&self) -> Hdr10DtmStats {
            self.pipeline
                .as_ref()
                .map_or_else(Hdr10DtmStats::default, |p| p.dtm_analyzer.last_stats)
        }

        #[cfg(feature = "experimental-dynamic-hdr")]
        pub fn exp_dynamic_hdr_stats(&self) -> ExpDynamicHdrStats {
            self.pipeline
                .as_ref()
                .map_or_else(ExpDynamicHdrStats::default, |p| p.exp_analyzer.last_stats)
        }

        #[cfg(feature = "experimental-dynamic-hdr")]
        pub fn load_exp_ai_model(&mut self, path: &Path) {
            self.pending_ai_model_path = Some(path.to_path_buf());
            if let Some(pipe) = self.pipeline.as_mut() {
                pipe.exp_ai.load_model(path);
            }
        }

        #[cfg(feature = "experimental-dynamic-hdr")]
        pub fn unload_exp_ai_model(&mut self) {
            self.pending_ai_model_path = None;
            if let Some(pipe) = self.pipeline.as_mut() {
                pipe.exp_ai.unload_model();
            }
        }

        #[cfg(feature = "experimental-dynamic-hdr")]
        pub fn exp_ai_hdr_status(&self) -> ExpAiHdrStatus {
            self.pipeline
                .as_ref()
                .map_or_else(ExpAiHdrStatus::default, |p| p.exp_ai.status())
        }

        pub fn hide(&mut self) {
            if let Some(pipe) = self.pipeline.as_mut() {
                pipe.hide();
            }
        }

        pub fn release_resources(&mut self) {
            self.pipeline = None;
            self.pipeline_failed = false;
            self.init_fail_step = None;
        }
    }
}

#[cfg(windows)]
pub use win_impl::WindowsHdrPresenter;

#[cfg(test)]
mod tests {
    use super::dtm_analyzer::{pq_eotf_nits_scalar, should_run_dtm, Hdr10DtmAnalyzer};
    use super::*;

    fn pq_oetf_scalar_test(nits: f32) -> f32 {
        const M1: f32 = 2610.0 / 16384.0;
        const M2: f32 = (2523.0 / 4096.0) * 128.0;
        const C1: f32 = 3424.0 / 4096.0;
        const C2: f32 = (2413.0 / 4096.0) * 32.0;
        const C3: f32 = (2392.0 / 4096.0) * 32.0;
        let y = (nits / 10_000.0).clamp(0.0, 1.0).powf(M1);
        ((C1 + C2 * y) / (1.0 + C3 * y)).powf(M2)
    }

    fn make_p010_y_plane(w: u32, h: u32, fill_nits: f32, hotspot_nits: Option<f32>) -> Vec<u8> {
        let count = (w * h) as usize;
        let fill_code = (pq_oetf_scalar_test(fill_nits) * 65535.0).round() as u16;
        let mut buf = Vec::with_capacity(count * 2);
        for i in 0..count {
            let code = if let Some(hot) = hotspot_nits {
                // Make top 2.5% of pixels bright so p99 captures them cleanly.
                if i < count / 40 {
                    (pq_oetf_scalar_test(hot) * 65535.0).round() as u16
                } else {
                    fill_code
                }
            } else {
                fill_code
            };
            buf.extend_from_slice(&code.to_le_bytes());
        }
        buf
    }

    #[allow(clippy::too_many_arguments)]
    fn dummy_params<'a>(
        y_plane: &'a [u8],
        uv_plane: &'a [u8],
        w: u32,
        h: u32,
        frame_index: u64,
        transfer: HdrTransfer,
        hdr10_plus_peak_nits: Option<f32>,
        hdr10_dtm: Hdr10DtmConfig,
    ) -> HdrPresentParams<'a> {
        HdrPresentParams {
            rect_px: (0, 0, w, h),
            uv_rect: [0.0, 0.0, 1.0, 1.0],
            frame_key: (1, 1, frame_index, frame_index * 16_666_666),
            width: w,
            height: h,
            format: HdrFrameFormat::P010,
            y_plane,
            uv_plane,
            matrix: HdrColorMatrix::Bt2020,
            range: HdrColorRange::Pc,
            transfer,
            metadata: None,
            hdr10_plus_peak_nits,
            pixel_blend: 0.0,
            effective_scale: 1.0,
            upscaler: HdrUpscalerMode::Off,
            rtx_hdr: false,
            hdr10_dtm,
            dpi_scale: 1.0,
            overlay: HdrOverlayContent::default(),
            #[cfg(feature = "experimental-dynamic-hdr")]
            exp_dynamic_hdr: ExpDynamicHdrConfig::default(),
        }
    }

    #[test]
    fn pq_eotf_matches_reference_anchors() {
        assert!((pq_eotf_nits_scalar(0.0) - 0.0).abs() < 1e-3);
        assert!((pq_eotf_nits_scalar(pq_oetf_scalar_test(100.0)) - 100.0).abs() < 0.2);
        assert!((pq_eotf_nits_scalar(pq_oetf_scalar_test(1000.0)) - 1000.0).abs() < 1.0);
        assert!((pq_eotf_nits_scalar(pq_oetf_scalar_test(4000.0)) - 4000.0).abs() < 3.0);
    }

    #[test]
    fn dtm_respects_hdr10_plus_and_sdr_guard() {
        let cfg = Hdr10DtmConfig {
            enabled: true,
            respect_hdr10_plus: true,
            ..Default::default()
        };
        assert!(!should_run_dtm(HdrTransfer::Sdr, None, cfg));
        assert!(should_run_dtm(HdrTransfer::Pq, None, cfg));
        assert!(should_run_dtm(HdrTransfer::Hlg, None, cfg));
        assert!(!should_run_dtm(HdrTransfer::Pq, Some(2200.0), cfg));

        let override_cfg = Hdr10DtmConfig {
            respect_hdr10_plus: false,
            ..cfg
        };
        assert!(should_run_dtm(HdrTransfer::Pq, Some(2200.0), override_cfg));
    }

    #[test]
    fn dtm_analyzer_computes_geometric_apl_p99_and_scene_cuts() {
        let mut analyzer = Hdr10DtmAnalyzer::new();
        let cfg = Hdr10DtmConfig {
            enabled: true,
            ..Default::default()
        };
        let uv = vec![0u8; 64 * 32];

        // Frame 1: dark 20-nit scene with 2.5% 2500-nit highlights.
        let y1 = make_p010_y_plane(128, 72, 20.0, Some(2500.0));
        let p1 = dummy_params(&y1, &uv, 128, 72, 1, HdrTransfer::Pq, None, cfg);
        let s1 = analyzer.analyze(&p1, 0.0, 1.0, 1000.0);
        assert!(s1.active);
        // Geometric APL stays near 20 nits instead of being pulled high by 2500-nit hotspots.
        assert!(s1.scene_apl_nits > 15.0 && s1.scene_apl_nits < 40.0);
        assert!(s1.scene_p99_nits > 2000.0 && s1.scene_p99_nits < 2700.0);
        assert!((s1.effective_target_peak_nits - s1.scene_p99_nits).abs() < 1.0);
        assert!((s1.effective_display_max_nits - 1000.0).abs() < 1.0);

        // Frame 2: slight brightness drift within same shot -> smooth IIR, no scene cut.
        let y2 = make_p010_y_plane(128, 72, 24.0, Some(2600.0));
        let p2 = dummy_params(&y2, &uv, 128, 72, 2, HdrTransfer::Pq, None, cfg);
        let s2 = analyzer.analyze(&p2, 0.0, 1.0, 1000.0);
        assert!(!s2.scene_cut_detected);
        assert!(s2.scene_apl_nits > s1.scene_apl_nits);

        // Frame 3: abrupt cut to bright 300-nit daylight -> immediate snap & scene cut flag.
        let y3 = make_p010_y_plane(128, 72, 300.0, None);
        let p3 = dummy_params(&y3, &uv, 128, 72, 3, HdrTransfer::Pq, None, cfg);
        let s3 = analyzer.analyze(&p3, 0.0, 1.0, 1000.0);
        assert!(s3.scene_cut_detected);
        assert!((s3.scene_apl_nits - 300.0).abs() < 15.0);
        // Scene fits inside 1000-nit display -> target peak clamps to display max.
        assert!((s3.effective_target_peak_nits - 1000.0).abs() < 1.0);
    }

    #[cfg(windows)]
    #[test]
    fn hdr_hlsl_compiles_cleanly() {
        use windows::core::s;
        assert!(
            win_impl::compile_hlsl(s!("vs_main"), s!("vs_5_0")).is_some(),
            "HDR vertex shader must compile with FXC"
        );
        assert!(
            win_impl::compile_hlsl(s!("ps_main"), s!("ps_5_0")).is_some(),
            "HDR pixel shader with DTM must compile with FXC"
        );
    }
}
