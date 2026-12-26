#![forbid(unsafe_code)]
//! Real-time audio master clock, PCM ring queue, and a `cpal` output wrapper.
//!
//! The clock derives playback position from rendered sample-frame counts
//! with exact integer math (`u128` intermediates), so 44.1 kHz and 48 kHz
//! streams never drift. The ring queue is a bounded interleaved-`f32`
//! buffer; the `cpal` output callback only pops samples and advances the
//! clock — no allocation and no blocking I/O. Environments without an
//! audio device must fall back to [`crate::clock::ClockSource::Monotonic`];
//! [`CpalAudioOutput::try_open`] signals that with `MediaError::External`
//! instead of panicking.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use viewer_core::error::{MediaError, Result};

const NS_PER_SECOND: u128 = 1_000_000_000;

/// Default cap for queued interleaved samples (~1 s at 48 kHz stereo).
pub const DEFAULT_MAX_QUEUED_SAMPLES: usize = 96_000;

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Validated audio output geometry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioSpec {
    pub sample_rate: u32,
    pub channels: u16,
}

impl AudioSpec {
    /// Builds a spec, rejecting a zero sample rate or channel count.
    pub fn new(sample_rate: u32, channels: u16) -> Result<Self> {
        if sample_rate == 0 {
            return Err(MediaError::Config(
                "audio sample rate must be greater than zero".into(),
            ));
        }
        if channels == 0 {
            return Err(MediaError::Config(
                "audio channel count must be greater than zero".into(),
            ));
        }
        Ok(Self {
            sample_rate,
            channels,
        })
    }
}

/// Lock-free master clock: playback position in nanoseconds, derived from
/// the number of rendered sample frames since the last seek.
#[derive(Debug)]
pub struct AudioClockTracker {
    sample_rate: u32,
    played_frames: AtomicU64,
    base_pts_ns: AtomicU64,
    playing: AtomicBool,
    muted: AtomicBool,
    silent: AtomicBool,
    volume_milli: AtomicU32,
}

impl AudioClockTracker {
    /// Creates a clock at `base_pts_ns = 0`, playing, unmuted, full volume.
    pub fn new(sample_rate: u32) -> Result<Self> {
        if sample_rate == 0 {
            return Err(MediaError::Config(
                "audio sample rate must be greater than zero".into(),
            ));
        }
        Ok(Self {
            sample_rate,
            played_frames: AtomicU64::new(0),
            base_pts_ns: AtomicU64::new(0),
            playing: AtomicBool::new(true),
            muted: AtomicBool::new(false),
            silent: AtomicBool::new(true),
            volume_milli: AtomicU32::new(1000),
        })
    }

    pub fn sample_rate(&self) -> u32 {
        self.sample_rate
    }

    pub fn played_frames(&self) -> u64 {
        self.played_frames.load(Ordering::Acquire)
    }

    pub fn base_pts_ns(&self) -> u64 {
        self.base_pts_ns.load(Ordering::Acquire)
    }

    pub fn is_playing(&self) -> bool {
        self.playing.load(Ordering::Acquire)
    }

    pub fn is_muted(&self) -> bool {
        self.muted.load(Ordering::Acquire)
    }

    /// Whether the latest callback had no rendered audio samples. Playback
    /// clocks can use this to select their monotonic fallback.
    pub fn is_silent(&self) -> bool {
        self.silent.load(Ordering::Acquire)
    }

    /// Volume in per-mille (`0..=1000`); the render gain is `milli / 1000`.
    pub fn volume_milli(&self) -> u32 {
        self.volume_milli.load(Ordering::Acquire)
    }

    pub fn gain(&self) -> f32 {
        self.volume_milli.load(Ordering::Acquire) as f32 / 1000.0
    }

    /// `base_pts_ns + played_frames / sample_rate` in exact integer math.
    pub fn current_pts_ns(&self) -> u64 {
        let base = self.base_pts_ns.load(Ordering::Acquire);
        let played = self.played_frames.load(Ordering::Acquire);
        let elapsed_ns = (played as u128) * NS_PER_SECOND / (self.sample_rate as u128);
        let elapsed = u64::try_from(elapsed_ns).unwrap_or(u64::MAX);
        base.saturating_add(elapsed)
    }

    /// Called from the audio callback; advances the clock only while playing
    /// and unmuted. The callback itself also suppresses muted/paused output.
    pub fn on_samples_rendered(&self, frame_count: u64) {
        if !self.playing.load(Ordering::Acquire)
            || self.muted.load(Ordering::Acquire)
            || frame_count == 0
        {
            self.silent.store(true, Ordering::Release);
            return;
        }
        self.played_frames.fetch_add(frame_count, Ordering::Release);
        self.silent.store(false, Ordering::Release);
    }

    /// Re-bases the clock: `current_pts_ns()` becomes `pts_ns` immediately.
    pub fn seek_to_pts(&self, pts_ns: u64) {
        self.base_pts_ns.store(pts_ns, Ordering::Release);
        self.played_frames.store(0, Ordering::Release);
        self.silent.store(true, Ordering::Release);
    }

    pub fn set_playing(&self, playing: bool) {
        self.playing.store(playing, Ordering::Release);
        if !playing {
            self.silent.store(true, Ordering::Release);
        }
    }

    /// Sets linear volume clamped to `0.0..=1.0`; NaN is ignored.
    pub fn set_volume(&self, volume: f32) {
        if volume.is_nan() {
            return;
        }
        let clamped = volume.clamp(0.0, 1.0);
        let milli = (clamped * 1000.0).round() as u32;
        self.volume_milli.store(milli, Ordering::Release);
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Release);
        if muted {
            self.silent.store(true, Ordering::Release);
        }
    }
}

/// Bounded FIFO of interleaved `f32` samples for the audio callback.
pub struct AudioRingQueue {
    samples: Mutex<VecDeque<f32>>,
    max_samples: usize,
}

impl AudioRingQueue {
    /// Creates a queue holding at most `max_samples` interleaved samples
    /// (clamped to at least 1), pre-allocated so steady-state audio pushes do
    /// not reallocate.
    pub fn new(max_samples: usize) -> Self {
        let cap = max_samples.max(1);
        Self {
            samples: Mutex::new(VecDeque::with_capacity(cap)),
            max_samples: cap,
        }
    }

    pub fn max_samples(&self) -> usize {
        self.max_samples
    }

    pub fn len(&self) -> usize {
        lock_recover(&self.samples).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        lock_recover(&self.samples).clear();
    }

    /// Appends interleaved samples, safely dropping anything beyond the
    /// capacity cap.
    pub fn push_interleaved(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let mut queue = lock_recover(&self.samples);
        let available = self.max_samples.saturating_sub(queue.len());
        if available == 0 {
            return;
        }
        let take = samples.len().min(available);
        queue.extend(&samples[..take]);
    }

    /// Fills `out` with up to `out.len()` samples scaled by `gain`.
    /// When `muted`, `out` is filled with `0.0` silence and the queued
    /// samples are retained so playback can resume from the same position.
    /// When the queue under-runs, the remaining slots are written as silence.
    /// Returns the number of interleaved samples actually removed from the
    /// queue, allowing the callback to avoid advancing on under-run silence.
    pub fn pop_into(&self, out: &mut [f32], gain: f32, muted: bool) -> usize {
        if muted {
            out.fill(0.0);
            return 0;
        }
        let mut queue = lock_recover(&self.samples);
        let take = out.len().min(queue.len());
        if take > 0 {
            let (front, back) = queue.as_slices();
            let first = take.min(front.len());
            for (dst, &src) in out[..first].iter_mut().zip(&front[..first]) {
                *dst = src * gain;
            }
            if take > first {
                let rem = take - first;
                for (dst, &src) in out[first..take].iter_mut().zip(&back[..rem]) {
                    *dst = src * gain;
                }
            }
            queue.drain(..take);
        }
        if take < out.len() {
            out[take..].fill(0.0);
        }
        take
    }
}

/// `cpal` output device wrapper. Opening never panics: a missing device,
/// an unsupported sample format, or a stream build failure all surface as
/// `MediaError::External` so the caller can fall back to a monotonic clock.
pub struct CpalAudioOutput {
    spec: AudioSpec,
    tracker: Arc<AudioClockTracker>,
    queue: Arc<AudioRingQueue>,
    stream: Box<dyn StreamTrait>,
}

impl CpalAudioOutput {
    /// Opens the default output device and starts a silent output stream.
    pub fn try_open(spec: AudioSpec) -> Result<Self> {
        let requested_spec = AudioSpec::new(spec.sample_rate, spec.channels)?;
        let device = cpal::default_host()
            .default_output_device()
            .ok_or_else(|| {
                MediaError::External(format!(
                    "no default audio output device is available (requested {} Hz, {} channels)",
                    requested_spec.sample_rate, requested_spec.channels
                ))
            })?;
        let config = device.default_output_config().map_err(|error| {
            MediaError::External(format!("audio output configuration failed: {error}"))
        })?;
        if config.sample_format() != cpal::SampleFormat::F32 {
            return Err(MediaError::External(format!(
                "audio output device requires {:?} samples; the player renders f32 only",
                config.sample_format()
            )));
        }
        let channel_count = config.channels();
        let sample_rate = config.sample_rate();
        if channel_count == 0 || sample_rate.0 == 0 {
            return Err(MediaError::External(
                "audio output device reported an invalid sample rate or channel count".into(),
            ));
        }
        let device_spec = AudioSpec::new(sample_rate.0, channel_count)?;
        let channels = usize::from(channel_count);
        // The callback receives samples at the device's actual rate. There is
        // no resampler in this wrapper, so using the requested rate here would
        // make the audio-master clock drift when the device rate differs.
        let tracker = Arc::new(AudioClockTracker::new(sample_rate.0)?);
        let queue_cap = (sample_rate.0 as usize)
            .saturating_mul(channels)
            .max(DEFAULT_MAX_QUEUED_SAMPLES);
        let queue = Arc::new(AudioRingQueue::new(queue_cap));
        let callback_tracker = Arc::clone(&tracker);
        let callback_queue = Arc::clone(&queue);
        let stream = device
            .build_output_stream(
                &config.config(),
                move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                    let _ = info;
                    // Callback contract: pop samples and advance the clock
                    // only. No allocation, no blocking I/O.
                    let playing = callback_tracker.is_playing();
                    let muted = callback_tracker.is_muted();
                    let silent = muted || !playing;
                    let gain = callback_tracker.gain();
                    let rendered_samples = callback_queue.pop_into(data, gain, silent);
                    // Only samples actually removed from the queue advance the
                    // clock. A zero count marks an under-run as silent so the
                    // playback clock can automatically select monotonic pacing.
                    callback_tracker.on_samples_rendered((rendered_samples / channels) as u64);
                },
                |error| {
                    eprintln!("audio output stream error: {error}");
                },
                None,
            )
            .map_err(|error| {
                MediaError::External(format!("failed to build audio output stream: {error}"))
            })?;
        stream.play().map_err(|error| {
            MediaError::External(format!("failed to start audio output stream: {error}"))
        })?;
        Ok(Self {
            spec: device_spec,
            tracker,
            queue,
            stream: Box::new(stream),
        })
    }

    /// Returns the actual opened device sample rate and channel count.
    pub fn spec(&self) -> AudioSpec {
        self.spec
    }

    pub fn tracker(&self) -> Arc<AudioClockTracker> {
        Arc::clone(&self.tracker)
    }

    pub fn queue(&self) -> Arc<AudioRingQueue> {
        Arc::clone(&self.queue)
    }

    /// Pauses the output stream (the clock tracker is paused separately).
    pub fn pause(&self) -> Result<()> {
        self.stream
            .pause()
            .map_err(|error| MediaError::External(format!("audio stream pause failed: {error}")))
    }

    /// Resumes the output stream.
    pub fn resume(&self) -> Result<()> {
        self.stream.play().map_err(|error| {
            MediaError::External(format!("failed to start audio output stream: {error}"))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_spec_rejects_zero_rate_or_channels() {
        assert!(AudioSpec::new(0, 2).is_err());
        assert!(AudioSpec::new(48_000, 0).is_err());
        let spec = AudioSpec::new(44_100, 2).unwrap();
        assert_eq!((spec.sample_rate, spec.channels), (44_100, 2));
    }

    #[test]
    fn audio_clock_48k_pts_is_exact_integer_math() {
        let clock = AudioClockTracker::new(48_000).unwrap();
        clock.seek_to_pts(1_000_000_000);
        assert_eq!(clock.current_pts_ns(), 1_000_000_000);
        clock.on_samples_rendered(48_000); // exactly one second
        assert_eq!(clock.current_pts_ns(), 2_000_000_000);
        clock.on_samples_rendered(24_000); // half a second
        assert_eq!(clock.current_pts_ns(), 2_500_000_000);
        clock.on_samples_rendered(1); // +20_833 ns: 72_001 * 1e9 / 48_000
        assert_eq!(clock.current_pts_ns(), 2_500_020_833);
        assert_eq!(clock.played_frames(), 72_001);
    }

    #[test]
    fn audio_clock_44100_pts_is_exact_integer_math() {
        let clock = AudioClockTracker::new(44_100).unwrap();
        clock.on_samples_rendered(44_100);
        assert_eq!(clock.current_pts_ns(), 1_000_000_000);
        clock.on_samples_rendered(4_410); // exactly 100 ms
        assert_eq!(clock.current_pts_ns(), 1_100_000_000);
        clock.on_samples_rendered(100); // +2_267_573 ns: 48_610 * 1e9 / 44_100 (truncated)
        assert_eq!(clock.current_pts_ns(), 1_102_267_573);
    }

    #[test]
    fn audio_clock_does_not_advance_while_paused() {
        let clock = AudioClockTracker::new(48_000).unwrap();
        clock.set_playing(false);
        clock.on_samples_rendered(48_000);
        assert_eq!(clock.current_pts_ns(), 0);
        assert_eq!(clock.played_frames(), 0);
        assert!(clock.is_silent());
        clock.set_playing(true);
        clock.on_samples_rendered(48_000);
        assert_eq!(clock.current_pts_ns(), 1_000_000_000);
        assert!(!clock.is_silent());
    }

    #[test]
    fn audio_clock_underrun_marks_silent_without_advancing() {
        let clock = AudioClockTracker::new(48_000).unwrap();
        clock.on_samples_rendered(48_000);
        assert!(!clock.is_silent());
        clock.on_samples_rendered(0);
        assert!(clock.is_silent());
        assert_eq!(clock.played_frames(), 48_000);
        assert_eq!(clock.current_pts_ns(), 1_000_000_000);
    }

    #[test]
    fn audio_clock_seek_rebases_and_resets_played_frames() {
        let clock = AudioClockTracker::new(48_000).unwrap();
        clock.on_samples_rendered(96_000); // 2 s
        assert_eq!(clock.current_pts_ns(), 2_000_000_000);
        clock.seek_to_pts(5_000_000_000);
        assert_eq!(clock.current_pts_ns(), 5_000_000_000);
        assert_eq!(clock.played_frames(), 0);
        clock.on_samples_rendered(48_000);
        assert_eq!(clock.current_pts_ns(), 6_000_000_000);
    }

    #[test]
    fn audio_clock_volume_clamps_and_ignores_nan() {
        let clock = AudioClockTracker::new(48_000).unwrap();
        assert_eq!(clock.volume_milli(), 1000);
        clock.set_volume(0.5);
        assert_eq!(clock.volume_milli(), 500);
        clock.set_volume(1.5);
        assert_eq!(clock.volume_milli(), 1000);
        clock.set_volume(-2.0);
        assert_eq!(clock.volume_milli(), 0);
        clock.set_volume(f32::NAN); // ignored
        assert_eq!(clock.volume_milli(), 0);
        clock.set_volume(f32::INFINITY); // clamps to full
        assert_eq!(clock.volume_milli(), 1000);
        assert_eq!(clock.gain(), 1.0);
        clock.set_volume(0.25);
        assert_eq!(clock.gain(), 0.25);
    }

    #[test]
    fn audio_clock_muted_flag_roundtrips() {
        let clock = AudioClockTracker::new(48_000).unwrap();
        assert!(!clock.is_muted());
        clock.set_muted(true);
        assert!(clock.is_muted());
        clock.on_samples_rendered(48_000);
        assert_eq!(clock.played_frames(), 0);
        clock.set_muted(false);
        assert!(!clock.is_muted());
        clock.on_samples_rendered(48_000);
        assert_eq!(clock.current_pts_ns(), 1_000_000_000);
    }

    #[test]
    fn audio_clock_saturates_instead_of_overflowing() {
        let clock = AudioClockTracker::new(48_000).unwrap();
        clock.seek_to_pts(u64::MAX - 1_000);
        clock.on_samples_rendered(10_000_000_000); // ~2.4 days of audio
        assert_eq!(clock.current_pts_ns(), u64::MAX);
    }

    #[test]
    fn audio_clock_rejects_zero_sample_rate() {
        assert!(AudioClockTracker::new(0).is_err());
    }

    #[test]
    fn queue_push_and_pop_roundtrip_in_order() {
        let queue = AudioRingQueue::new(8);
        queue.push_interleaved(&[1.0, 2.0, 3.0, 4.0]);
        assert_eq!(queue.len(), 4);
        let mut out = [0.0; 4];
        assert_eq!(queue.pop_into(&mut out, 1.0, false), 4);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0]);
        assert!(queue.is_empty());
    }

    #[test]
    fn queue_applies_gain_to_popped_samples() {
        let queue = AudioRingQueue::new(8);
        queue.push_interleaved(&[1.0, -2.0, 0.5]);
        let mut out = [0.0; 3];
        queue.pop_into(&mut out, 0.5, false);
        assert_eq!(out, [0.5, -1.0, 0.25]);
    }

    #[test]
    fn queue_muted_output_is_silence() {
        let queue = AudioRingQueue::new(8);
        queue.push_interleaved(&[1.0, 2.0]);
        let mut out = [9.0; 2];
        assert_eq!(queue.pop_into(&mut out, 1.0, true), 0);
        assert_eq!(out, [0.0, 0.0]);
        assert_eq!(queue.len(), 2);
        assert_eq!(queue.pop_into(&mut out, 1.0, false), 2);
        assert_eq!(out, [1.0, 2.0]);
    }

    #[test]
    fn queue_underrun_zero_fills_remaining_slots() {
        let queue = AudioRingQueue::new(8);
        queue.push_interleaved(&[1.0, 2.0]);
        let mut out = [7.0; 5];
        assert_eq!(queue.pop_into(&mut out, 1.0, false), 2);
        assert_eq!(out, [1.0, 2.0, 0.0, 0.0, 0.0]);
    }

    #[test]
    fn queue_drops_samples_beyond_capacity() {
        let queue = AudioRingQueue::new(4);
        queue.push_interleaved(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        assert_eq!(queue.len(), 4);
        let mut out = [0.0; 6];
        queue.pop_into(&mut out, 1.0, false);
        assert_eq!(out, [1.0, 2.0, 3.0, 4.0, 0.0, 0.0]);
        // After draining, new pushes fit again.
        queue.push_interleaved(&[7.0, 8.0]);
        assert_eq!(queue.len(), 2);
    }

    #[test]
    fn queue_capacity_is_clamped_and_clear_resets() {
        assert_eq!(AudioRingQueue::new(0).max_samples(), 1);
        let queue = AudioRingQueue::new(2);
        queue.push_interleaved(&[1.0, 2.0]);
        queue.clear();
        assert!(queue.is_empty());
        let mut out = [5.0; 2];
        queue.pop_into(&mut out, 1.0, false);
        assert_eq!(out, [0.0, 0.0]);
    }

    #[test]
    fn queue_default_capacity_bounds_queued_samples() {
        let queue = AudioRingQueue::new(DEFAULT_MAX_QUEUED_SAMPLES);
        queue.push_interleaved(&[0.5; DEFAULT_MAX_QUEUED_SAMPLES + 1_000]);
        assert_eq!(queue.len(), DEFAULT_MAX_QUEUED_SAMPLES);
    }

    #[test]
    fn queue_push_empty_slice_is_a_noop() {
        let queue = AudioRingQueue::new(4);
        queue.push_interleaved(&[]);
        assert!(queue.is_empty());
    }

    /// Headless-safe: the call must return `Ok` or `Err`, never panic,
    /// regardless of whether an audio device exists.
    #[test]
    fn cpal_try_open_never_panics() {
        let spec = AudioSpec::new(48_000, 2).unwrap();
        let _ = CpalAudioOutput::try_open(spec);
    }
}
