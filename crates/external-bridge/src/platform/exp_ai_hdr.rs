//! Asynchronous ONNX Runtime (CUDA / DirectML) SDR-to-HDR inference engine
//! for the `--features experimental-dynamic-hdr` prototype.
//!
//! Runs SDR→HDR models (such as `HDRTVNet++` or `HDRTVDM` from
//! `rigaya/HWEnc-onnx-models`) on a downscaled copy of the frame in a
//! dedicated background thread, extracts a smooth `RGBA16F` `(R_nits, G_nits,
//! B_nits, Y_gain)` map, and hands it to the full-resolution D3D11 HLSL shader
//! so original anime line-art and hue stay crisp while semantic HDR scene
//! reorganization comes from the neural model.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

static ORT_ENV: OnceLock<Result<Arc<ort::environment::Environment>, String>> = OnceLock::new();

fn global_ort_env() -> Result<Arc<ort::environment::Environment>, String> {
    ORT_ENV
        .get_or_init(|| {
            ort::init()
                .build()
                .map(Arc::new)
                .map_err(|e| format!("ort::init failed: {e}"))
        })
        .clone()
}

use half::f16;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::{Tensor, TensorElementType, ValueType};

use super::hdr_d3d11::{ExpAiHdrStatus, HdrFrameFormat, HdrPresentParams, HdrTransfer};

/// Completed low-res HDR gain & color map ready for D3D11 `RGBA16F` upload.
pub(crate) struct AiHdrMap {
    pub gen: u64,
    pub frame_key: (usize, u64, u64, u64),
    pub width: u32,
    pub height: u32,
    /// Packed `half::f16` bits: 4 × `u16` per pixel `(r_nits, g_nits, b_nits, gain)`.
    pub rgba16f: Vec<u16>,
}

struct FrameJob {
    frame_key: (usize, u64, u64, u64),
    width: u32,
    height: u32,
    /// NCHW `[1, 3, height, width]` RGB BT.709 SDR in `[0.0, 1.0]`.
    rgb_nchw: Vec<f32>,
    /// Per-pixel linear SDR luminance in nits (`width * height`).
    y_sdr_nits: Vec<f32>,
}

enum WorkerCommand {
    LoadModel(PathBuf),
    UnloadModel,
    Shutdown,
}

struct SharedState {
    cmd: Option<WorkerCommand>,
    pending_frame: Option<FrameJob>,
    latest_map: Option<Arc<AiHdrMap>>,
    status: ExpAiHdrStatus,
}

pub(crate) struct ExpAiHdrEngine {
    shared: Arc<(Mutex<SharedState>, Condvar, Condvar)>,
    worker: Option<JoinHandle<()>>,
    last_submitted_key: Option<(usize, u64, u64, u64)>,
    loaded_path: Option<PathBuf>,
}

impl ExpAiHdrEngine {
    pub(crate) fn new() -> Self {
        let shared = Arc::new((
            Mutex::new(SharedState {
                cmd: None,
                pending_frame: None,
                latest_map: None,
                status: ExpAiHdrStatus::default(),
            }),
            Condvar::new(),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("exp-ai-hdr-worker".to_string())
            .spawn(move || worker_loop(worker_shared))
            .ok();
        Self {
            shared,
            worker,
            last_submitted_key: None,
            loaded_path: None,
        }
    }

    pub(crate) fn load_model(&mut self, path: &Path) {
        let owned = path.to_path_buf();
        self.loaded_path = Some(owned.clone());
        self.last_submitted_key = None;
        let (lock, cvar, _) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.status.loading = true;
            st.status.ready = false;
            st.status.error = None;
            st.status.model_name = owned
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| owned.display().to_string());
            st.pending_frame = None;
            st.latest_map = None;
            st.cmd = Some(WorkerCommand::LoadModel(owned));
            cvar.notify_one();
        }
    }

    pub(crate) fn unload_model(&mut self) {
        self.loaded_path = None;
        self.last_submitted_key = None;
        let (lock, cvar, _) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.cmd = Some(WorkerCommand::UnloadModel);
            st.pending_frame = None;
            st.latest_map = None;
            st.status = ExpAiHdrStatus::default();
            cvar.notify_one();
        }
    }

    pub(crate) fn status(&self) -> ExpAiHdrStatus {
        let (lock, _, _) = &*self.shared;
        lock.lock().map(|st| st.status.clone()).unwrap_or_default()
    }

    pub(crate) fn latest_map(&self) -> Option<Arc<AiHdrMap>> {
        let (lock, _, _) = &*self.shared;
        lock.lock()
            .ok()
            .and_then(|st| st.latest_map.as_ref().map(Arc::clone))
    }

    pub(crate) fn is_model_ready(&self) -> bool {
        let (lock, _, _) = &*self.shared;
        lock.lock().map(|st| st.status.ready).unwrap_or(false)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn submit_frame(
        &mut self,
        p: &HdrPresentParams<'_>,
        y_bias: f32,
        y_scale: f32,
        uv_scale: f32,
        uv_center: f32,
        coeffs: (f32, f32, f32, f32),
        infer_width: u32,
        paper_knee: f32,
        sdr_gamma: f32,
    ) {
        if p.transfer != HdrTransfer::Sdr || p.width < 16 || p.height < 16 {
            return;
        }
        if !self.is_model_ready() {
            return;
        }
        if self.last_submitted_key == Some(p.frame_key) {
            return;
        }
        let target_w = infer_width.clamp(256, 1920);
        let dst_w = ((target_w.min(p.width) + 4) / 8 * 8).max(64);
        let raw_h = ((p.height as f64 * dst_w as f64) / p.width as f64).round() as u32;
        let dst_h = ((raw_h + 4) / 8 * 8).max(64);

        let Some(job) = downsample_yuv_to_rgb_nchw(
            p, y_bias, y_scale, uv_scale, uv_center, coeffs, dst_w, dst_h, paper_knee, sdr_gamma,
        ) else {
            return;
        };

        self.last_submitted_key = Some(p.frame_key);
        let (lock, cvar, done_cvar) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.pending_frame = Some(job);
            cvar.notify_one();
            // Wait briefly for the exact current frame's AI map so moving objects stay
            // aligned with 0-frame lag instead of stamping the previous frame's gain map.
            let deadline = Instant::now() + Duration::from_millis(28);
            while st.status.ready
                && st.status.error.is_none()
                && st.latest_map.as_ref().map(|m| m.frame_key) != Some(p.frame_key)
            {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                if rem.is_zero() {
                    break;
                }
                match done_cvar.wait_timeout(st, rem) {
                    Ok((guard, timeout_res)) => {
                        st = guard;
                        if timeout_res.timed_out() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
}

impl Drop for ExpAiHdrEngine {
    fn drop(&mut self) {
        let (lock, cvar, _) = &*self.shared;
        if let Ok(mut st) = lock.lock() {
            st.cmd = Some(WorkerCommand::Shutdown);
            cvar.notify_one();
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModelDtype {
    F16,
    F32,
}

struct LoadedSession {
    session: Session,
    input_dtype: ModelDtype,
    output_dtype: ModelDtype,
}

fn build_session(
    env: &ort::environment::Environment,
    path: &Path,
    allow_cuda: bool,
) -> Result<(LoadedSession, &'static str), String> {
    let cuda_res = if allow_cuda {
        Some((|| -> ort::Result<Session> {
            let mut b = Session::builder(env)?
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_execution_providers([ort::ep::CUDA::default().build()])?;
            b.commit_from_file(path)
        })())
    } else {
        None
    };

    let (session, backend) = match cuda_res {
        Some(Ok(s)) => (s, "CUDA"),
        cuda_other => {
            let cuda_err_msg = match cuda_other {
                Some(Err(e)) => format!("CUDA: {e} | "),
                _ => String::new(),
            };
            let try_dml = (|| -> ort::Result<Session> {
                let mut b = Session::builder(env)?
                    .with_optimization_level(GraphOptimizationLevel::Level3)?
                    .with_execution_providers([ort::ep::DirectML::default().build()])?;
                b.commit_from_file(path)
            })();
            match try_dml {
                Ok(s) => (
                    s,
                    if allow_cuda {
                        "DirectML (CUDA fallback)"
                    } else {
                        "DirectML (cuDNN未導入のため自動切替)"
                    },
                ),
                Err(dml_err) => {
                    let try_cpu = (|| -> ort::Result<Session> {
                        let mut b = Session::builder(env)?
                            .with_optimization_level(GraphOptimizationLevel::Level3)?;
                        b.commit_from_file(path)
                    })();
                    match try_cpu {
                        Ok(s) => (s, "CPU (GPU fallback)"),
                        Err(cpu_err) => {
                            return Err(format!(
                                "{cuda_err_msg}DirectML: {dml_err} | CPU: {cpu_err}"
                            ));
                        }
                    }
                }
            }
        }
    };

    let input_dtype = detect_dtype(session.inputs().first().map(|i| i.dtype()));
    let output_dtype = detect_dtype(session.outputs().first().map(|o| o.dtype()));
    Ok((
        LoadedSession {
            session,
            input_dtype,
            output_dtype,
        },
        backend,
    ))
}

fn detect_dtype(vtype: Option<&ValueType>) -> ModelDtype {
    if let Some(ValueType::Tensor { ty, .. }) = vtype {
        if *ty == TensorElementType::Float16 {
            return ModelDtype::F16;
        }
    }
    ModelDtype::F32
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

fn srgb_to_linear_ch(c: f32, gamma_ratio: f32) -> f32 {
    let v = c.clamp(0.0, 1.0);
    let lin = if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    };
    if (gamma_ratio - 1.0).abs() < 0.002 {
        lin
    } else {
        lin.max(0.0).powf(gamma_ratio)
    }
}

#[allow(clippy::too_many_arguments)]
fn downsample_yuv_to_rgb_nchw(
    p: &HdrPresentParams<'_>,
    y_bias: f32,
    y_scale: f32,
    uv_scale: f32,
    uv_center: f32,
    coeffs: (f32, f32, f32, f32),
    dst_w: u32,
    dst_h: u32,
    paper_knee: f32,
    sdr_gamma: f32,
) -> Option<FrameJob> {
    let sw = p.width as usize;
    let sh = p.height as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let plane_len = dw * dh;
    let (cr_r, cb_g, cr_g, cb_b) = coeffs;
    let gamma_ratio = sdr_gamma.clamp(1.6, 2.8) / 2.2;

    let mut rgb_nchw = vec![0.0_f32; plane_len * 3];
    let mut y_sdr_nits = vec![0.0_f32; plane_len];

    match p.format {
        HdrFrameFormat::P010 => {
            let y_row_bytes = sw * 2;
            let uv_h = sh / 2;
            if p.y_plane.len() < y_row_bytes * sh || p.uv_plane.len() < y_row_bytes * uv_h {
                return None;
            }
            for dy in 0..dh {
                let sy = ((dy * sh) / dh).min(sh - 1);
                let uv_y = (sy / 2).min(uv_h - 1);
                let y_row = &p.y_plane[sy * y_row_bytes..(sy + 1) * y_row_bytes];
                let uv_row = &p.uv_plane[uv_y * y_row_bytes..(uv_y + 1) * y_row_bytes];
                for dx in 0..dw {
                    let sx = ((dx * sw) / dw).min(sw - 1);
                    let uv_x = (sx / 2) * 4;
                    let y_raw =
                        u16::from_le_bytes([y_row[sx * 2], y_row[sx * 2 + 1]]) as f32 / 65535.0;
                    let cb_raw =
                        u16::from_le_bytes([uv_row[uv_x], uv_row[uv_x + 1]]) as f32 / 65535.0;
                    let cr_raw =
                        u16::from_le_bytes([uv_row[uv_x + 2], uv_row[uv_x + 3]]) as f32 / 65535.0;

                    let yn = ((y_raw - y_bias) * y_scale).clamp(0.0, 1.0);
                    let un = ((cb_raw - uv_center) * uv_scale).clamp(-0.5, 0.5);
                    let vn = ((cr_raw - uv_center) * uv_scale).clamp(-0.5, 0.5);
                    let r = (yn + cr_r * vn).clamp(0.0, 1.0);
                    let g = (yn + cb_g * un + cr_g * vn).clamp(0.0, 1.0);
                    let b = (yn + cb_b * un).clamp(0.0, 1.0);

                    let idx = dy * dw + dx;
                    rgb_nchw[idx] = r;
                    rgb_nchw[plane_len + idx] = g;
                    rgb_nchw[plane_len * 2 + idx] = b;

                    let rl = srgb_to_linear_ch(r, gamma_ratio);
                    let gl = srgb_to_linear_ch(g, gamma_ratio);
                    let bl = srgb_to_linear_ch(b, gamma_ratio);
                    y_sdr_nits[idx] = (0.2126 * rl + 0.7152 * gl + 0.0722 * bl) * paper_knee;
                }
            }
        }
        HdrFrameFormat::Nv12 => {
            let uv_h = sh / 2;
            if p.y_plane.len() < sw * sh || p.uv_plane.len() < sw * uv_h {
                return None;
            }
            for dy in 0..dh {
                let sy = ((dy * sh) / dh).min(sh - 1);
                let uv_y = (sy / 2).min(uv_h - 1);
                let y_row = &p.y_plane[sy * sw..(sy + 1) * sw];
                let uv_row = &p.uv_plane[uv_y * sw..(uv_y + 1) * sw];
                for dx in 0..dw {
                    let sx = ((dx * sw) / dw).min(sw - 1);
                    let uv_x = (sx / 2) * 2;
                    let y_raw = y_row[sx] as f32 / 255.0;
                    let cb_raw = uv_row[uv_x] as f32 / 255.0;
                    let cr_raw = uv_row[uv_x + 1] as f32 / 255.0;

                    let yn = ((y_raw - y_bias) * y_scale).clamp(0.0, 1.0);
                    let un = ((cb_raw - uv_center) * uv_scale).clamp(-0.5, 0.5);
                    let vn = ((cr_raw - uv_center) * uv_scale).clamp(-0.5, 0.5);
                    let r = (yn + cr_r * vn).clamp(0.0, 1.0);
                    let g = (yn + cb_g * un + cr_g * vn).clamp(0.0, 1.0);
                    let b = (yn + cb_b * un).clamp(0.0, 1.0);

                    let idx = dy * dw + dx;
                    rgb_nchw[idx] = r;
                    rgb_nchw[plane_len + idx] = g;
                    rgb_nchw[plane_len * 2 + idx] = b;

                    let rl = srgb_to_linear_ch(r, gamma_ratio);
                    let gl = srgb_to_linear_ch(g, gamma_ratio);
                    let bl = srgb_to_linear_ch(b, gamma_ratio);
                    y_sdr_nits[idx] = (0.2126 * rl + 0.7152 * gl + 0.0722 * bl) * paper_knee;
                }
            }
        }
    }

    Some(FrameJob {
        frame_key: p.frame_key,
        width: dst_w,
        height: dst_h,
        rgb_nchw,
        y_sdr_nits,
    })
}

fn run_inference(loaded: &mut LoadedSession, job: &FrameJob) -> Result<Vec<f32>, String> {
    let w = job.width as usize;
    let h = job.height as usize;
    let expected = 3 * w * h;

    let outputs = match loaded.input_dtype {
        ModelDtype::F16 => {
            let f16_data: Vec<f16> = job.rgb_nchw.iter().map(|&v| f16::from_f32(v)).collect();
            let tensor = Tensor::from_array(([1usize, 3, h, w], f16_data))
                .map_err(|e| format!("tensor f16: {e}"))?;
            loaded
                .session
                .run(ort::inputs![tensor])
                .map_err(|e| format!("run f16: {e}"))?
        }
        ModelDtype::F32 => {
            let tensor = Tensor::from_array(([1usize, 3, h, w], job.rgb_nchw.clone()))
                .map_err(|e| format!("tensor f32: {e}"))?;
            loaded
                .session
                .run(ort::inputs![tensor])
                .map_err(|e| format!("run f32: {e}"))?
        }
    };

    let out_val = &outputs[0];
    let out_f32: Vec<f32> = match loaded.output_dtype {
        ModelDtype::F16 => {
            let (_, slice) = out_val
                .try_extract_tensor::<f16>()
                .map_err(|e| format!("extract f16: {e}"))?;
            slice.iter().map(|v| v.to_f32()).collect()
        }
        ModelDtype::F32 => {
            let (_, slice) = out_val
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("extract f32: {e}"))?;
            slice.to_vec()
        }
    };

    if out_f32.len() < expected {
        return Err(format!(
            "unexpected output len {} (expected >= {})",
            out_f32.len(),
            expected
        ));
    }
    Ok(out_f32)
}

fn worker_loop(shared: Arc<(Mutex<SharedState>, Condvar, Condvar)>) {
    let env = match global_ort_env() {
        Ok(e) => e,
        Err(e) => {
            let (lock, _, done_cvar) = &*shared;
            if let Ok(mut st) = lock.lock() {
                st.status.error = Some(e);
                done_cvar.notify_all();
            }
            return;
        }
    };

    let mut loaded: Option<LoadedSession> = None;
    let mut current_model_path: Option<PathBuf> = None;
    let mut using_cuda = false;
    let mut map_gen: u64 = 0;
    let mut prev_rgb: Vec<f32> = Vec::new();
    let mut prev_rgba: Vec<f32> = Vec::new();
    let mut prev_dims: (u32, u32) = (0, 0);

    loop {
        let (cmd, job) = {
            let (lock, cvar, _) = &*shared;
            let mut st = match lock.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            while st.cmd.is_none() && (st.pending_frame.is_none() || loaded.is_none()) {
                st = match cvar.wait(st) {
                    Ok(g) => g,
                    Err(_) => return,
                };
            }
            let cmd = st.cmd.take();
            let job = if cmd.is_none() {
                st.pending_frame.take()
            } else {
                None
            };
            (cmd, job)
        };

        if let Some(cmd) = cmd {
            match cmd {
                WorkerCommand::Shutdown => return,
                WorkerCommand::UnloadModel => {
                    loaded = None;
                    current_model_path = None;
                    using_cuda = false;
                    prev_rgb.clear();
                    prev_rgba.clear();
                    prev_dims = (0, 0);
                }
                WorkerCommand::LoadModel(path) => {
                    loaded = None;
                    current_model_path = Some(path.clone());
                    using_cuda = false;
                    prev_rgb.clear();
                    prev_rgba.clear();
                    prev_dims = (0, 0);
                    let res = build_session(&env, &path, true);
                    let (lock, _, _) = &*shared;
                    if let Ok(mut st) = lock.lock() {
                        st.status.loading = false;
                        match res {
                            Ok((sess, backend)) => {
                                loaded = Some(sess);
                                using_cuda = backend == "CUDA";
                                st.status.ready = true;
                                st.status.backend = backend.to_string();
                                st.status.error = None;
                            }
                            Err(err) => {
                                st.status.ready = false;
                                st.status.backend.clear();
                                st.status.error = Some(err);
                            }
                        }
                    }
                }
            }
            continue;
        }

        let (Some(sess), Some(job)) = (loaded.as_mut(), job) else {
            continue;
        };

        let t0 = Instant::now();
        let out = run_inference(sess, &job);
        let infer_ms = t0.elapsed().as_secs_f32() * 1000.0;

        match out {
            Ok(pq_nchw) => {
                let w = job.width as usize;
                let h = job.height as usize;
                let n = w * h;

                // Scene-cut detection on downscaled input RGB to snap EMA immediately.
                let dims = (job.width, job.height);
                let mut scene_cut = prev_dims != dims || prev_rgb.len() != job.rgb_nchw.len();
                if !scene_cut && n > 0 {
                    let step = (n / 512).max(1);
                    let mut diff_sum = 0.0_f32;
                    let mut samples = 0usize;
                    let mut i = 0usize;
                    while i < n {
                        diff_sum += (job.rgb_nchw[i] - prev_rgb[i]).abs()
                            + (job.rgb_nchw[n + i] - prev_rgb[n + i]).abs()
                            + (job.rgb_nchw[2 * n + i] - prev_rgb[2 * n + i]).abs();
                        samples += 3;
                        i += step;
                    }
                    if samples > 0 && (diff_sum / samples as f32) > 0.11 {
                        scene_cut = true;
                    }
                }

                if prev_rgba.len() != n * 4 {
                    prev_rgba.resize(n * 4, 0.0);
                    scene_cut = true;
                }

                let mut rgba16f = vec![0u16; n * 4];
                for i in 0..n {
                    let r_nits = pq_eotf_nits(pq_nchw[i]);
                    let g_nits = pq_eotf_nits(pq_nchw[n + i]);
                    let b_nits = pq_eotf_nits(pq_nchw[2 * n + i]);
                    let y_ai = 0.2627 * r_nits + 0.6780 * g_nits + 0.0593 * b_nits;
                    let y_sdr = job.y_sdr_nits[i];
                    // Smoothly protect near-black from division spikes while letting shadows tighten.
                    let gain = if y_sdr < 0.5 {
                        (y_ai / 0.5).clamp(0.4, 2.0)
                    } else {
                        (y_ai / y_sdr).clamp(0.15, 12.0)
                    };

                    // Motion-gated anti-flicker: snap immediately (alpha = 1.0) on any moving pixel
                    // so moving objects never leave ghost trails; gently damp only static regions.
                    let px_diff = if scene_cut {
                        1.0
                    } else {
                        (job.rgb_nchw[i] - prev_rgb[i]).abs()
                            + (job.rgb_nchw[n + i] - prev_rgb[n + i]).abs()
                            + (job.rgb_nchw[2 * n + i] - prev_rgb[2 * n + i]).abs()
                    };
                    let alpha = if px_diff >= 0.025 {
                        1.0
                    } else {
                        0.70 + (px_diff / 0.025) * 0.30
                    };

                    let base = i * 4;
                    let (fr, fg, fb, fa) = if alpha >= 0.999 {
                        (r_nits, g_nits, b_nits, gain)
                    } else {
                        (
                            prev_rgba[base] + (r_nits - prev_rgba[base]) * alpha,
                            prev_rgba[base + 1] + (g_nits - prev_rgba[base + 1]) * alpha,
                            prev_rgba[base + 2] + (b_nits - prev_rgba[base + 2]) * alpha,
                            prev_rgba[base + 3] + (gain - prev_rgba[base + 3]) * alpha,
                        )
                    };
                    prev_rgba[base] = fr;
                    prev_rgba[base + 1] = fg;
                    prev_rgba[base + 2] = fb;
                    prev_rgba[base + 3] = fa;

                    rgba16f[base] = f16::from_f32(fr.min(10000.0)).to_bits();
                    rgba16f[base + 1] = f16::from_f32(fg.min(10000.0)).to_bits();
                    rgba16f[base + 2] = f16::from_f32(fb.min(10000.0)).to_bits();
                    rgba16f[base + 3] = f16::from_f32(fa).to_bits();
                }

                prev_rgb = job.rgb_nchw;
                prev_dims = dims;
                map_gen = map_gen.wrapping_add(1).max(1);

                let map = Arc::new(AiHdrMap {
                    gen: map_gen,
                    frame_key: job.frame_key,
                    width: job.width,
                    height: job.height,
                    rgba16f,
                });

                let (lock, _, done_cvar) = &*shared;
                if let Ok(mut st) = lock.lock() {
                    st.latest_map = Some(map);
                    st.status.infer_ms = infer_ms;
                    st.status.map_dims = dims;
                    st.status.error = None;
                    done_cvar.notify_all();
                }
            }
            Err(err) => {
                let is_cuda_runtime_missing = using_cuda
                    && (err.contains("cudnn")
                        || err.contains("Cudnn")
                        || err.contains("LoadLibrary")
                        || err.contains("CUDA"));
                if is_cuda_runtime_missing {
                    if let Some(path) = current_model_path.clone() {
                        loaded = None;
                        using_cuda = false;
                        match build_session(&env, &path, false) {
                            Ok((sess, backend)) => {
                                loaded = Some(sess);
                                let (lock, _, _) = &*shared;
                                if let Ok(mut st) = lock.lock() {
                                    st.status.ready = true;
                                    st.status.backend = backend.to_string();
                                    st.status.error = None;
                                    if st.pending_frame.is_none() {
                                        st.pending_frame = Some(job);
                                    }
                                }
                                continue;
                            }
                            Err(fb_err) => {
                                let (lock, _, done_cvar) = &*shared;
                                if let Ok(mut st) = lock.lock() {
                                    st.status.infer_ms = infer_ms;
                                    st.status.error = Some(format!("{err} | fallback: {fb_err}"));
                                    done_cvar.notify_all();
                                }
                                continue;
                            }
                        }
                    }
                }
                let (lock, _, done_cvar) = &*shared;
                if let Ok(mut st) = lock.lock() {
                    st.status.infer_ms = infer_ms;
                    st.status.error = Some(err);
                    done_cvar.notify_all();
                }
            }
        }
    }
}
