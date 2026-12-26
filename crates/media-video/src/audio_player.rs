#![forbid(unsafe_code)]
//! Live multi-track PCM audio playback via `ffmpeg` + [`CpalAudioOutput`].
//!
//! Designed for zero idle cost: no audio device or subprocess is kept alive
//! while paused or when advanced video player mode is disabled. Supports
//! device-native stereo, 5.1ch, and 7.1ch PCM output as well as an explicit
//! 2.0ch stereo downmix mode.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use viewer_core::error::{MediaError, Result};

use crate::audio::{AudioRingQueue, AudioSpec, CpalAudioOutput};
use crate::ffi::{FfmpegFfiApi, FfmpegFfiAudioDecoder};
use crate::ffmpeg::{configure_hidden_command, FfmpegToolchain};

const NS_PER_SECOND: u64 = 1_000_000_000;

/// Builds a chained FFmpeg `atempo` filter string for playback speeds outside
/// `1.0x` (FFmpeg's `atempo` accepts `0.5..=2.0` per stage). Returns `None`
/// when `speed` is effectively `1.0`.
pub fn build_atempo_filter(speed: f64) -> Option<String> {
    if !speed.is_finite() || speed <= 0.0 || (speed - 1.0).abs() < 1e-3 {
        return None;
    }
    let mut remaining = speed.clamp(0.25, 4.0);
    let mut stages: Vec<String> = Vec::new();
    while remaining > 2.0 + 1e-6 {
        stages.push("atempo=2.0".to_owned());
        remaining /= 2.0;
    }
    while remaining < 0.5 - 1e-6 {
        stages.push("atempo=0.5".to_owned());
        remaining /= 0.5;
    }
    stages.push(format!("atempo={remaining:.4}"));
    Some(stages.join(","))
}

/// Builds the `ffmpeg` arguments for decoding an audio stream into interleaved
/// `f32le` PCM at `sample_rate` Hz and `decode_channels` channels.
pub fn build_audio_decode_args(
    video_path: &Path,
    stream_index: usize,
    pts_ns: u64,
    sample_rate: u32,
    decode_channels: u16,
    speed: f64,
) -> Vec<String> {
    let seek_s = format!("{}.{:09}", pts_ns / NS_PER_SECOND, pts_ns % NS_PER_SECOND);
    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-probesize".to_owned(),
        "131072".to_owned(),
        "-analyzeduration".to_owned(),
        "200000".to_owned(),
        "-ss".to_owned(),
        seek_s,
        "-i".to_owned(),
        video_path.display().to_string(),
        "-map".to_owned(),
        format!("0:{stream_index}"),
        "-vn".to_owned(),
        "-sn".to_owned(),
        "-dn".to_owned(),
    ];
    if let Some(filter) = build_atempo_filter(speed) {
        args.push("-af".to_owned());
        args.push(filter);
    }
    args.extend([
        "-f".to_owned(),
        "f32le".to_owned(),
        "-acodec".to_owned(),
        "pcm_f32le".to_owned(),
        "-ar".to_owned(),
        sample_rate.to_string(),
        "-ac".to_owned(),
        decode_channels.to_string(),
        "pipe:1".to_owned(),
    ]);
    args
}

/// Builds FFmpeg arguments to encapsulate a compressed surround stream into
/// IEC 61937 S/PDIF / HDMI HBR frames (`-c:a copy -f spdif pipe:1`) for
/// WASAPI Exclusive bitstream passthrough.
pub fn build_spdif_passthrough_args(
    video_path: &Path,
    stream_index: usize,
    pts_ns: u64,
    is_dtshd: bool,
) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".to_owned(),
        "-loglevel".to_owned(),
        "error".to_owned(),
        "-probesize".to_owned(),
        "131072".to_owned(),
        "-analyzeduration".to_owned(),
        "200000".to_owned(),
    ];
    // Two-stage seek for stream-copied IEC 61937 passthrough:
    // 1. Fast input seek 0.5 s before target (covers ~6-12 TrueHD major sync
    //    frames while minimizing pre-roll demux latency).
    // 2. Output `-ss` after `-i` trims packets precisely to `pts_ns` instead of
    //    staying stuck at the preceding video keyframe (which can be 2-5 s off).
    let target_secs = (pts_ns as f64 / 1_000_000_000.0).max(0.0);
    let fine_secs = if target_secs > 0.5 {
        let coarse_secs = target_secs - 0.5;
        args.push("-ss".to_owned());
        args.push(format!("{coarse_secs:.3}"));
        0.5
    } else {
        target_secs
    };
    args.extend(["-i".to_owned(), video_path.to_string_lossy().into_owned()]);
    if fine_secs > 0.001 {
        args.push("-ss".to_owned());
        args.push(format!("{fine_secs:.3}"));
    }
    args.extend([
        "-map".to_owned(),
        format!("0:{stream_index}"),
        "-vn".to_owned(),
        "-sn".to_owned(),
        "-dn".to_owned(),
        "-c:a".to_owned(),
        "copy".to_owned(),
    ]);
    if is_dtshd {
        args.push("-dtshd_rate".to_owned());
        args.push("768000".to_owned());
    }
    args.extend(["-f".to_owned(), "spdif".to_owned(), "pipe:1".to_owned()]);
    args
}

/// Spawns an FFmpeg process outputting IEC 61937 bitstream bytes on stdout.
pub fn spawn_spdif_passthrough_ffmpeg(
    toolchain: &FfmpegToolchain,
    video_path: &Path,
    stream_index: usize,
    pts_ns: u64,
    is_dtshd: bool,
) -> Result<Child> {
    let args = build_spdif_passthrough_args(video_path, stream_index, pts_ns, is_dtshd);
    let mut cmd = Command::new(&toolchain.ffmpeg);
    configure_hidden_command(&mut cmd);
    cmd.args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd.spawn()
        .map_err(|err| MediaError::External(format!("failed to spawn ffmpeg spdif muxer: {err}")))
}

/// Expands interleaved stereo `[L, R]` samples into `device_channels` (> 2)
/// by placing L/R in channels 0..2 and zeroing surround channels.
pub fn expand_stereo_to_device_channels(
    stereo: &[f32],
    device_channels: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    if device_channels <= 2 {
        out.extend_from_slice(stereo);
        return;
    }
    let frames = stereo.len() / 2;
    out.reserve(frames * device_channels);
    for &[l, r] in stereo.as_chunks::<2>().0 {
        out.push(l);
        out.push(r);
        for _ in 2..device_channels {
            out.push(0.0);
        }
    }
}

struct ActiveFeeder {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl ActiveFeeder {
    fn stop_now(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ActiveFeeder {
    fn drop(&mut self) {
        self.stop_now();
    }
}

/// Manages `cpal` output and a background `ffmpeg` PCM feeder thread.
pub struct VideoAudioPlayer {
    output: CpalAudioOutput,
    feeder: Option<ActiveFeeder>,
    volume: f32,
    muted: bool,
    playing: bool,
}

impl VideoAudioPlayer {
    /// Opens the default audio output device (silenced until [`Self::start_from`]).
    pub fn try_new() -> Result<Self> {
        let output = CpalAudioOutput::try_open(AudioSpec {
            sample_rate: 48_000,
            channels: 2,
        })?;
        output.tracker().set_playing(false);
        let _ = output.pause();
        Ok(Self {
            output,
            feeder: None,
            volume: 1.0,
            muted: false,
            playing: false,
        })
    }

    /// Returns the opened output device specification (sample rate & channel count).
    pub fn device_spec(&self) -> AudioSpec {
        self.output.spec()
    }

    /// Updates volume (`0.0..=1.0`) without restarting playback.
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        self.apply_gain();
    }

    /// Updates mute state without stalling the audio queue so unmuting stays
    /// synchronized with video.
    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.apply_gain();
    }

    fn apply_gain(&self) {
        let effective = if self.muted { 0.0 } else { self.volume };
        self.output.tracker().set_volume(effective);
        self.output.tracker().set_muted(false);
    }

    /// Starts (or restarts) decoding and playing `stream_index` from `pts_ns`.
    ///
    /// Uses in-process [`FfmpegFfiAudioDecoder`] when `speed == 1.0` and
    /// `ffi_api` supports `libavcodec` + `libswresample`, and automatically
    /// falls back to the `ffmpeg` subprocess pipe when `speed != 1.0`
    /// (`atempo`), when FFI DLLs are unavailable, or if FFI open fails.
    #[allow(clippy::too_many_arguments)]
    pub fn start_from(
        &mut self,
        ffi_api: Option<Arc<FfmpegFfiApi>>,
        toolchain: Option<&FfmpegToolchain>,
        video_path: &Path,
        stream_index: usize,
        pts_ns: u64,
        speed: f64,
        stereo_downmix: bool,
    ) {
        self.stop();

        let use_atempo = build_atempo_filter(speed).is_some();
        let can_try_ffi = !use_atempo
            && ffi_api
                .as_ref()
                .is_some_and(|api| api.supports_audio_decode());
        let ffmpeg_bin: Option<PathBuf> = toolchain.map(|tc| tc.ffmpeg.clone());
        if !can_try_ffi && ffmpeg_bin.is_none() {
            return;
        }

        let spec = self.output.spec();
        let device_channels = usize::from(spec.channels).max(1);
        let decode_channels = if stereo_downmix && device_channels > 2 {
            2u16
        } else {
            spec.channels
        };

        let args = build_audio_decode_args(
            video_path,
            stream_index,
            pts_ns,
            spec.sample_rate,
            decode_channels,
            speed,
        );
        let path_owned = video_path.to_path_buf();
        let queue: Arc<AudioRingQueue> = self.output.queue();
        queue.clear();

        self.apply_gain();
        self.output.tracker().seek_to_pts(pts_ns);
        self.output.tracker().set_playing(true);
        let _ = self.output.resume();
        self.playing = true;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let expand_stereo = stereo_downmix && device_channels > 2;

        let handle = thread::Builder::new()
            .name("video-audio-feeder".into())
            .spawn(move || {
                // Keep queue below ~75% full so memory stays bounded and stop latency stays low.
                let high_water = (queue.max_samples() * 3) / 4;
                let mut f32_buf = Vec::<f32>::with_capacity(2048);
                let mut expanded_buf = Vec::<f32>::new();

                let push_chunk = |samples: &[f32], expanded: &mut Vec<f32>| {
                    let to_push: &[f32] = if expand_stereo {
                        expand_stereo_to_device_channels(samples, device_channels, expanded);
                        expanded.as_slice()
                    } else {
                        samples
                    };
                    let mut offset = 0;
                    while offset < to_push.len() && !stop_flag.load(Ordering::Acquire) {
                        if queue.len() >= high_water {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        let free = queue.max_samples().saturating_sub(queue.len());
                        if free == 0 {
                            thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        let end = (offset + free).min(to_push.len());
                        queue.push_interleaved(&to_push[offset..end]);
                        offset = end;
                    }
                };

                // Fast path: zero-subprocess in-process FFI decode at 1.0x speed.
                if can_try_ffi {
                    if let Some(api) = ffi_api {
                        if let Ok(mut decoder) = FfmpegFfiAudioDecoder::open(
                            api,
                            &path_owned,
                            stream_index,
                            pts_ns,
                            spec.sample_rate,
                            decode_channels,
                        ) {
                            while !stop_flag.load(Ordering::Acquire) {
                                match decoder.decode_next_samples_into(&mut f32_buf) {
                                    Ok(true) => push_chunk(&f32_buf, &mut expanded_buf),
                                    Ok(false) | Err(_) => break,
                                }
                            }
                            return;
                        }
                    }
                }

                // Fallback: `ffmpeg` subprocess pipe (`atempo` or no FFI DLLs).
                let Some(ffmpeg_bin) = ffmpeg_bin else {
                    return;
                };
                let mut cmd = Command::new(ffmpeg_bin);
                configure_hidden_command(&mut cmd);
                cmd.args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                let Ok(mut child) = cmd.spawn() else {
                    return;
                };
                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill();
                    let _ = child.wait();
                    return;
                };

                // Read 2048 f32 samples (8 KiB) per chunk; align to frame boundary.
                let frame_bytes = usize::from(decode_channels).max(1) * 4;
                let chunk_bytes = (8192 / frame_bytes).max(1) * frame_bytes;
                let mut raw_buf = vec![0u8; chunk_bytes];
                let mut leftover = Vec::<u8>::with_capacity(frame_bytes);

                while !stop_flag.load(Ordering::Acquire) {
                    let Ok(n) = stdout.read(&mut raw_buf) else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    leftover.extend_from_slice(&raw_buf[..n]);
                    let usable = (leftover.len() / frame_bytes) * frame_bytes;
                    if usable == 0 {
                        continue;
                    }
                    f32_buf.clear();
                    for &bytes in leftover[..usable].as_chunks::<4>().0 {
                        f32_buf.push(f32::from_le_bytes(bytes));
                    }
                    leftover.drain(..usable);

                    push_chunk(&f32_buf, &mut expanded_buf);
                }

                let _ = child.kill();
                let _ = child.wait();
            })
            .ok();

        self.feeder = Some(ActiveFeeder { stop, handle });
    }

    /// Stops the background `ffmpeg` decoder, clears queued audio, and pauses
    /// the output stream so idle CPU/memory drop to zero.
    pub fn stop(&mut self) {
        if let Some(mut feeder) = self.feeder.take() {
            feeder.stop_now();
        }
        self.output.tracker().set_playing(false);
        self.output.queue().clear();
        let _ = self.output.pause();
        self.playing = false;
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }
}

impl Drop for VideoAudioPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_atempo_filter_handles_normal_slow_and_fast_speeds() {
        assert_eq!(build_atempo_filter(1.0), None);
        assert_eq!(build_atempo_filter(1.5).as_deref(), Some("atempo=1.5000"));
        assert_eq!(
            build_atempo_filter(0.25).as_deref(),
            Some("atempo=0.5,atempo=0.5000")
        );
        assert_eq!(
            build_atempo_filter(4.0).as_deref(),
            Some("atempo=2.0,atempo=2.0000")
        );
    }

    #[test]
    fn expand_stereo_to_5_1_places_lr_and_zeroes_surround() {
        let mut out = Vec::new();
        expand_stereo_to_device_channels(&[0.25, -0.5, 0.75, 1.0], 6, &mut out);
        assert_eq!(
            out,
            vec![0.25, -0.5, 0.0, 0.0, 0.0, 0.0, 0.75, 1.0, 0.0, 0.0, 0.0, 0.0]
        );
    }

    #[test]
    fn build_spdif_passthrough_args_includes_dtshd_rate_only_when_needed() {
        let args_truehd =
            build_spdif_passthrough_args(Path::new("movie.mkv"), 1, 12_500_000_000, false);
        assert!(args_truehd.contains(&"spdif".to_owned()));
        assert!(!args_truehd.contains(&"-dtshd_rate".to_owned()));
        // Two-stage seek: coarse 12.000 before -i, fine 0.500 after -i.
        assert!(args_truehd.contains(&"12.000".to_owned()));
        assert!(args_truehd.contains(&"0.500".to_owned()));

        let args_dtshd = build_spdif_passthrough_args(Path::new("movie.mkv"), 2, 0, true);
        assert!(args_dtshd.contains(&"-dtshd_rate".to_owned()));
        assert!(args_dtshd.contains(&"768000".to_owned()));
        assert!(!args_dtshd.contains(&"-ss".to_owned()));
    }
}
