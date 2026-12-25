#![forbid(unsafe_code)]
//! Off-thread FFmpeg video frame & PNG-sequence exporter with annotation burn-in.
//!
//! Streams raw RGBA frames directly from `ffmpeg.exe` into a single reused
//! `Vec<u8>` buffer (O(1) RAM regardless of clip length) and writes PNGs via
//! `FlatPngExporter`. Never runs on the UI thread (AGENTS.md invariants #1 & #5).

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};

use media_annotate::FlatPngExporter;
use viewer_core::annotation::AnnotationDoc;
use viewer_core::media::{PixelBuffer, VideoStreamInfo};
use viewer_core::traits::MediaExporter;

fn configure_hidden(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let _ = cmd;
}

/// Computes the exact frame timestamp in seconds from `info.fps`.
pub fn frame_timestamp_secs(frame_index: u64, info: &VideoStreamInfo) -> f64 {
    let num = info.fps.num.max(1) as f64;
    let den = info.fps.den.max(1) as f64;
    (frame_index as f64) * den / num
}

/// Decodes a single exact video frame to RGBA8 using `ffmpeg` and exports it
/// with annotations composited for `frame_index`.
#[allow(clippy::too_many_arguments)]
pub fn export_specific_video_frames(
    ffmpeg_path: &Path,
    media_path: &Path,
    info: &VideoStreamInfo,
    frames: &[u64],
    document: &AnnotationDoc,
    out_dir: &Path,
    file_stem: &str,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<usize, String> {
    if frames.is_empty() {
        return Err("no frames selected for export".to_owned());
    }
    let width = info.width;
    let height = info.height;
    let frame_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "video frame dimensions overflow".to_owned())?;
    if frame_bytes == 0 {
        return Err("video frame dimensions are zero".to_owned());
    }

    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create output directory: {e}"))?;

    let exporter = FlatPngExporter::new();
    let mut buffer = PixelBuffer {
        width,
        height,
        rgba8: vec![0_u8; frame_bytes],
    };
    let total = frames.len();
    let mut exported = 0_usize;
    on_progress(0, total);

    for &frame_index in frames {
        let ts = frame_timestamp_secs(frame_index, info);
        let mut cmd = Command::new(ffmpeg_path);
        configure_hidden(&mut cmd);
        cmd.args(["-v", "error", "-nostdin", "-ss"])
            .arg(format!("{ts:.6}"))
            .arg("-i")
            .arg(media_path)
            .args([
                "-frames:v",
                "1",
                "-f",
                "rawvideo",
                "-pix_fmt",
                "rgba",
                "pipe:1",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn ffmpeg for frame {frame_index}: {e}"))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| "ffmpeg stdout pipe unavailable".to_owned())?;
        let read_res = stdout.read_exact(&mut buffer.rgba8);
        let output = child
            .wait_with_output()
            .map_err(|e| format!("ffmpeg wait failed for frame {frame_index}: {e}"))?;
        if let Err(err) = read_res {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "failed to decode frame {frame_index}: {err} ({})",
                stderr.trim()
            ));
        }

        let out_path = out_dir.join(format!("{file_stem}_f{frame_index:06}_annotated.png"));
        exporter
            .export(document, frame_index, &buffer, &out_path)
            .map_err(|e| format!("failed to write {}: {e}", out_path.display()))?;
        exported += 1;
        on_progress(exported, total);
    }

    Ok(exported)
}

/// Streams a contiguous frame range `[start_frame..=end_frame]` from a single
/// `ffmpeg` process and writes numbered PNGs (`<stem>_<frame:06>.png`),
/// optionally compositing annotations for each frame.
#[allow(clippy::too_many_arguments)]
pub fn export_video_sequence(
    ffmpeg_path: &Path,
    media_path: &Path,
    info: &VideoStreamInfo,
    start_frame: u64,
    end_frame: u64,
    document: Option<&AnnotationDoc>,
    out_dir: &Path,
    file_stem: &str,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<usize, String> {
    if end_frame < start_frame {
        return Err("end_frame must be >= start_frame".to_owned());
    }
    let width = info.width;
    let height = info.height;
    let frame_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| "video frame dimensions overflow".to_owned())?;
    if frame_bytes == 0 {
        return Err("video frame dimensions are zero".to_owned());
    }

    std::fs::create_dir_all(out_dir)
        .map_err(|e| format!("failed to create output directory: {e}"))?;

    let frame_count = end_frame - start_frame + 1;
    let filter = format!("select='between(n\\,{start_frame}\\,{end_frame})'");
    let mut cmd = Command::new(ffmpeg_path);
    configure_hidden(&mut cmd);
    cmd.args(["-v", "error", "-nostdin", "-i"])
        .arg(media_path)
        .args([
            "-vf",
            &filter,
            "-fps_mode",
            "passthrough",
            "-frames:v",
            &frame_count.to_string(),
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgba",
            "pipe:1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn ffmpeg for sequence export: {e}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg stdout pipe unavailable".to_owned())?;

    let exporter = FlatPngExporter::new();
    let empty_doc = AnnotationDoc::default();
    let active_doc = document.unwrap_or(&empty_doc);
    let mut buffer = PixelBuffer {
        width,
        height,
        rgba8: vec![0_u8; frame_bytes],
    };
    let total = frame_count as usize;
    let mut exported = 0_usize;
    on_progress(0, total);

    for offset in 0..frame_count {
        match stdout.read_exact(&mut buffer.rgba8) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                // Reached actual end of video stream cleanly.
                break;
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "failed reading frame {}: {err}",
                    start_frame + offset
                ));
            }
        }
        let frame_index = start_frame + offset;
        let out_path = out_dir.join(format!("{file_stem}_{frame_index:06}.png"));
        exporter
            .export(active_doc, frame_index, &buffer, &out_path)
            .map_err(|e| format!("failed to write {}: {e}", out_path.display()))?;
        exported += 1;
        on_progress(exported, total);
    }

    let output = child
        .wait_with_output()
        .map_err(|e| format!("ffmpeg wait failed: {e}"))?;
    if exported == 0 && !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("ffmpeg sequence export failed: {}", stderr.trim()));
    }
    Ok(exported)
}

#[cfg(test)]
mod tests {
    use super::*;
    use viewer_core::media::RationalFps;

    #[test]
    fn frame_timestamp_secs_uses_rational_fps() {
        let info = VideoStreamInfo {
            width: 1920,
            height: 1080,
            fps: RationalFps { num: 24, den: 1 },
            total_frames: Some(240),
            duration_ns: Some(10_000_000_000),
            pixel_format: "yuv420p".to_owned(),
        };
        assert!((frame_timestamp_secs(0, &info) - 0.0).abs() < 1e-9);
        assert!((frame_timestamp_secs(24, &info) - 1.0).abs() < 1e-9);
        assert!((frame_timestamp_secs(12, &info) - 0.5).abs() < 1e-9);
    }
}
