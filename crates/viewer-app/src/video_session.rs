#![forbid(unsafe_code)]
//! Headless video session state for the viewer-app layer (Batch 7 Phase A).
//!
//! Pure, GUI-independent playback bookkeeping: integer frame stepping,
//! VFR-aware frame selection via [`media_video::select_frame_for_pts`],
//! wall-clock pacing through [`media_video::PlaybackClock`], speed/volume/
//! mute guards, and timecode-mode cycling. All frame math is integer-based
//! (AGENTS.md invariant 3); no file or network I/O happens here. The UI
//! layer (Phase B) owns decoding, worker threads, and repaint scheduling:
//! [`VideoSessionState::next_wake_delay`] returns `None` while paused so the
//! app can keep zero idle load (invariant 1).

use std::path::Path;
use std::time::{Duration, Instant};

use media_video::{select_frame_for_pts, PlaybackClock, VIDEO_EXTENSIONS};
use viewer_core::media::{RationalFps, TimecodeFormat, VideoStreamInfo};

/// Playback speed presets cycled by the transport bar (MPC-BE style).
pub const SPEED_PRESETS: &[f64] = &[0.25, 0.5, 1.0, 1.5, 2.0, 4.0];

/// True when `path` carries a video container extension from
/// [`media_video::VIDEO_EXTENSIONS`]; the extension is normalized to
/// lowercase (ASCII case-insensitive match) before comparison.
pub fn is_video_path(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        VIDEO_EXTENSIONS
            .iter()
            .any(|video| extension.eq_ignore_ascii_case(video))
    })
}

/// Timecode display mode cycled by the transport-bar timecode button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoTimecodeMode {
    /// `HH:MM:SS:FF` at the nominal integer FPS.
    Smpte,
    /// Zero-padded frame counter with the total frame count.
    FrameNumber,
    /// Independent 24 fps animation-sheet counter `SS+FF`.
    AnimeSheet24,
}

/// User-intent state for the video transport, independent of the clock.
/// A hold keeps the play intent alive while a stream frame is still decoding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransportIntent {
    #[default]
    Paused,
    Playing,
    HoldingForFrame {
        target: u64,
    },
    Scrubbing {
        resume_after: bool,
    },
}

impl VideoTimecodeMode {
    /// `Smpte` → `FrameNumber` → `AnimeSheet24` → `Smpte`.
    pub fn cycle(self) -> Self {
        match self {
            Self::Smpte => Self::FrameNumber,
            Self::FrameNumber => Self::AnimeSheet24,
            Self::AnimeSheet24 => Self::Smpte,
        }
    }

    /// Short transport-bar label for this mode.
    pub fn label(self) -> &'static str {
        match self {
            Self::Smpte => "SMPTE",
            Self::FrameNumber => "Frame",
            Self::AnimeSheet24 => "24fps Sheet",
        }
    }
}

/// Headless video session state. Everything is integer frame bookkeeping;
/// wall-clock pacing lives inside [`PlaybackClock`].
#[derive(Debug)]
pub struct VideoSessionState {
    /// True while a video file is open.
    pub active: bool,
    /// True while the background worker probes the file and fetches frame 0.
    pub loading: bool,
    pub info: Option<VideoStreamInfo>,
    /// Ascending PTS table (nanoseconds) produced by the probe.
    pub pts_table: Vec<u64>,
    pub clock: PlaybackClock,
    /// Desired transport state. The clock may be stopped for a frame hold or
    /// a scrub without losing the user play/pause intent.
    pub intent: TransportIntent,
    /// Logical playback/seek target. Decoded frames may arrive behind this
    /// value while the worker is decoding.
    pub current_frame: u64,
    /// Last frame actually accepted for display.
    pub displayed_frame: Option<u64>,
    /// Explicit manual seek/step/wrap target pending display.
    pub explicit_seek_frame: Option<u64>,
    /// Generation incremented by explicit seeks. Worker responses from an
    /// older generation are stale even when their frame index is newer.
    pub seek_generation: u64,
    /// Latest frame index a decode was requested for.
    pub requested_frame: Option<u64>,
    /// Frame index the worker is currently decoding (`None` when no
    /// decode is queued). Tracked separately from `requested_frame`
    /// (the desired frame) so playback queues at most one decode per
    /// step without stalling.
    pub in_flight_frame: Option<u64>,
    /// Seek generation associated with `in_flight_frame`.
    pub in_flight_generation: Option<u64>,
    pub timecode_mode: VideoTimecodeMode,
    pub loop_enabled: bool,
    pub muted: bool,
    /// `0.0..=1.0`.
    pub volume: f32,
    /// True while the scrubber is being dragged (playback is suppressed).
    pub scrubber_dragging: bool,
    /// Wall-clock time of the previous playback tick; only meaningful
    /// while playing.
    pub last_tick: Option<Instant>,
    /// Optional extended timeline length (in primary-FPS frame units) used
    /// during Compare Mode when a secondary video is longer than the primary
    /// video, so playback and looping run to the end of the longest video.
    pub compare_total_frames: Option<u64>,
}

impl VideoSessionState {
    /// Placeholder fps so the default clock is always valid; it is replaced
    /// by the stream fps in `apply_opened`.
    const PLACEHOLDER_FPS: RationalFps = RationalFps { num: 24, den: 1 };

    pub fn new() -> Self {
        Self {
            active: false,
            loading: false,
            info: None,
            pts_table: Vec::new(),
            clock: PlaybackClock::new(Self::PLACEHOLDER_FPS),
            intent: TransportIntent::Paused,
            current_frame: 0,
            displayed_frame: None,
            explicit_seek_frame: None,
            seek_generation: 0,
            requested_frame: None,
            in_flight_frame: None,
            in_flight_generation: None,
            timecode_mode: VideoTimecodeMode::Smpte,
            loop_enabled: true,
            muted: false,
            volume: 1.0,
            scrubber_dragging: false,
            last_tick: None,
            compare_total_frames: None,
        }
    }

    /// Marks the start of a video load; the worker later applies the probe
    /// result via `apply_opened` (or the app calls `clear` on failure).
    pub fn begin_video_load(&mut self) {
        self.active = true;
        self.loading = true;
        self.info = None;
        self.pts_table.clear();
        self.intent = TransportIntent::Paused;
        self.current_frame = 0;
        self.displayed_frame = None;
        self.explicit_seek_frame = None;
        self.seek_generation = self.seek_generation.wrapping_add(1);
        self.requested_frame = None;
        self.in_flight_frame = None;
        self.in_flight_generation = None;
        self.clock.pause();
        self.last_tick = None;
        self.scrubber_dragging = false;
        self.compare_total_frames = None;
    }

    /// Resets to the clean non-video state when switching to a still image.
    pub fn clear(&mut self) {
        self.active = false;
        self.loading = false;
        self.info = None;
        self.pts_table.clear();
        self.intent = TransportIntent::Paused;
        self.current_frame = 0;
        self.displayed_frame = None;
        self.explicit_seek_frame = None;
        self.seek_generation = self.seek_generation.wrapping_add(1);
        self.requested_frame = None;
        self.in_flight_frame = None;
        self.in_flight_generation = None;
        self.clock.pause();
        self.last_tick = None;
        self.scrubber_dragging = false;
        self.compare_total_frames = None;
    }

    /// Applies a successful probe result: the clock restarts at the first
    /// PTS while carrying the previous speed over.
    pub fn apply_opened(&mut self, info: VideoStreamInfo, pts_table: Vec<u64>) {
        let speed = self.clock.speed();
        let fps = info.fps;
        self.loading = false;
        self.intent = TransportIntent::Paused;
        self.info = Some(info);
        self.pts_table = pts_table;
        self.clock = PlaybackClock::new(fps);
        self.clock.set_speed(speed);
        self.current_frame = 0;
        self.displayed_frame = None;
        self.explicit_seek_frame = None;
        self.seek_generation = self.seek_generation.wrapping_add(1);
        self.in_flight_frame = None;
        self.in_flight_generation = None;
        self.requested_frame = Some(0);
        let first_pts = self.pts_table.first().copied().unwrap_or(0);
        self.clock.seek_to_pts(first_pts);
    }

    /// Frame count of the primary video itself (ignoring Compare Mode extension).
    pub fn primary_total_frames(&self) -> u64 {
        if self.pts_table.is_empty() {
            self.info
                .as_ref()
                .and_then(|info| info.total_frames)
                .unwrap_or(0)
        } else {
            self.pts_table.len() as u64
        }
    }

    /// Highest valid frame index of the primary video itself.
    pub fn primary_max_frame_index(&self) -> u64 {
        self.primary_total_frames().saturating_sub(1)
    }

    /// Active timeline frame count: in Compare Mode, extends to the longest
    /// video's equivalent frame span so playback and looping never wrap early.
    pub fn total_frames(&self) -> u64 {
        self.primary_total_frames()
            .max(self.compare_total_frames.unwrap_or(0))
    }

    pub fn max_frame_index(&self) -> u64 {
        self.total_frames().saturating_sub(1)
    }

    /// Updates the Compare Mode timeline override (`None` to restore primary
    /// length), clamping `current_frame` if the timeline shrank.
    pub fn set_compare_total_frames(&mut self, longest_secondary: Option<u64>) {
        self.compare_total_frames = longest_secondary.filter(|&n| n > 0);
        let max_idx = self.max_frame_index();
        if self.current_frame > max_idx {
            self.current_frame = max_idx;
            let pts = self.pts_for_frame(max_idx);
            self.clock.seek_to_pts(pts);
        }
    }

    pub fn is_playing(&self) -> bool {
        self.active && !self.loading && self.clock.is_playing()
    }

    /// True while the user wants playback, including a temporary frame hold.
    pub fn is_playing_intent(&self) -> bool {
        matches!(
            self.intent,
            TransportIntent::Playing | TransportIntent::HoldingForFrame { .. }
        )
    }

    /// Pause the clock without losing the playing intent while a target frame
    /// is being fetched. Calls made while paused are intentionally ignored.
    pub fn begin_hold(&mut self, target: u64) {
        if self.is_playing_intent() {
            self.clock.pause();
            self.last_tick = None;
            self.intent = TransportIntent::HoldingForFrame { target };
        }
    }

    /// Release a hold when its target (clamped to primary stream bounds) arrives.
    pub fn release_hold_if_reached(&mut self, frame: u64, now: Instant) -> bool {
        let primary_max = self.primary_max_frame_index();
        if !matches!(self.intent, TransportIntent::HoldingForFrame { target } if target.min(primary_max) == frame)
        {
            return false;
        }
        self.clock.play();
        self.last_tick = Some(now);
        self.intent = TransportIntent::Playing;
        true
    }

    /// Start a scrub while remembering whether playback should resume.
    pub fn begin_scrub(&mut self) {
        let resume_after = match self.intent {
            TransportIntent::Scrubbing { resume_after } => resume_after,
            _ => self.is_playing_intent(),
        };
        self.clock.pause();
        self.last_tick = None;
        self.intent = TransportIntent::Scrubbing { resume_after };
        self.scrubber_dragging = true;
    }

    /// Finish a scrub, seek to the final frame, and restore the prior intent.
    pub fn end_scrub(&mut self, frame: u64, now: Instant) -> Option<u64> {
        let resume_after = match self.intent {
            TransportIntent::Scrubbing { resume_after } => resume_after,
            _ => false,
        };
        self.scrubber_dragging = false;
        let target = self.seek_to_frame(frame);
        if resume_after {
            self.clock.play();
            self.last_tick = Some(now);
            self.intent = TransportIntent::Playing;
        } else {
            self.clock.pause();
            self.last_tick = None;
            self.intent = TransportIntent::Paused;
        }
        target
    }

    /// Starts playback from `now`; rewinds to frame 0 when parked at the
    /// end so play-after-end restarts the video.
    pub fn play(&mut self, now: Instant) {
        if !self.active || self.loading {
            return;
        }
        if self.total_frames() == 0 {
            return;
        }
        // Playback is a new desired-frame stream; a pending manual seek
        // must not reject frames once playback resumes.
        self.explicit_seek_frame = None;
        if self.total_frames() > 0 && self.current_frame >= self.max_frame_index() {
            self.current_frame = 0;
            self.mark_explicit_seek(0);
            let first_pts = self.pts_for_frame(0);
            self.clock.seek_to_pts(first_pts);
        }
        self.clock.play();
        self.last_tick = Some(now);
        self.intent = TransportIntent::Playing;
    }

    pub fn pause(&mut self) {
        self.clock.pause();
        self.last_tick = None;
        self.intent = TransportIntent::Paused;
    }

    /// Toggles playback; returns the new playing state.
    pub fn toggle_play_pause(&mut self, now: Instant) -> bool {
        match self.intent {
            TransportIntent::Playing | TransportIntent::HoldingForFrame { .. } => {
                self.pause();
                false
            }
            TransportIntent::Scrubbing { .. } => {
                // Cancel a future resume without ending the drag or starting the clock.
                self.intent = TransportIntent::Scrubbing {
                    resume_after: false,
                };
                false
            }
            TransportIntent::Paused => {
                self.play(now);
                self.clock.is_playing()
            }
        }
    }

    /// Sets the playback speed; non-finite values are ignored.
    pub fn set_speed(&mut self, speed: f64) {
        if speed.is_finite() {
            self.clock.set_speed(speed);
        }
    }

    /// Moves to the next higher preset; stays at the top preset.
    pub fn step_speed_up(&mut self) -> f64 {
        let current = self.clock.speed();
        let next = SPEED_PRESETS
            .iter()
            .copied()
            .find(|preset| *preset > current)
            .unwrap_or(SPEED_PRESETS[SPEED_PRESETS.len() - 1]);
        self.set_speed(next);
        self.clock.speed()
    }

    /// Moves to the next lower preset; stays at the bottom preset.
    pub fn step_speed_down(&mut self) -> f64 {
        let current = self.clock.speed();
        let next = SPEED_PRESETS
            .iter()
            .copied()
            .rev()
            .find(|preset| *preset < current)
            .unwrap_or(SPEED_PRESETS[0]);
        self.set_speed(next);
        self.clock.speed()
    }

    /// Resets to the default 1.0x speed.
    pub fn reset_speed(&mut self) -> f64 {
        self.set_speed(1.0);
        self.clock.speed()
    }

    /// Sets the volume clamped to `0.0..=1.0`; non-finite values are ignored.
    pub fn set_volume(&mut self, volume: f32) {
        if volume.is_finite() {
            self.volume = volume.clamp(0.0, 1.0);
        }
    }

    /// Applies a relative volume delta with the same guards; returns the
    /// resulting volume.
    pub fn adjust_volume(&mut self, delta: f32) -> f32 {
        if delta.is_finite() {
            let next = self.volume.clamp(0.0, 1.0) + delta;
            self.volume = next.clamp(0.0, 1.0);
        }
        self.volume
    }

    pub fn toggle_mute(&mut self) -> bool {
        self.muted = !self.muted;
        self.muted
    }

    pub fn cycle_timecode_mode(&mut self) -> VideoTimecodeMode {
        self.timecode_mode = self.timecode_mode.cycle();
        self.timecode_mode
    }

    /// PTS of `frame_index`: the table entry when present, otherwise an
    /// integer `frame * frame_duration_ns` approximation from the stream fps.
    pub fn pts_for_frame(&self, frame_index: u64) -> u64 {
        if let Ok(index) = usize::try_from(frame_index) {
            if let Some(&pts) = self.pts_table.get(index) {
                return pts;
            }
        }
        let duration_ns = self.info_fps().frame_duration_ns();
        if self.compare_total_frames.is_some() {
            if let Some(&last_pts) = self.pts_table.last() {
                let last_idx = (self.pts_table.len() as u64).saturating_sub(1);
                let extra = frame_index.saturating_sub(last_idx);
                let extra_ns = u64::try_from(u128::from(extra).saturating_mul(duration_ns))
                    .unwrap_or(u64::MAX);
                return last_pts.saturating_add(extra_ns);
            }
        }
        u64::try_from((frame_index as u128).saturating_mul(duration_ns)).unwrap_or(u64::MAX)
    }

    /// Starts a new explicit seek generation so responses from the previous
    /// generation cannot overwrite the requested target.
    fn mark_explicit_seek(&mut self, target: u64) {
        self.seek_generation = self.seek_generation.wrapping_add(1);
        self.explicit_seek_frame = Some(target);
    }

    pub fn clamp_frame(&self, frame: u64) -> u64 {
        frame.min(self.max_frame_index())
    }

    /// Accepts a decoded frame for display without moving the logical
    /// playback target. During forward playback, valid frames may arrive
    /// behind `current_frame`; only frames older than the last displayed
    /// frame are stale. An explicit seek temporarily restricts acceptance
    /// to its requested target so a late playback frame cannot undo a
    /// backward seek.
    pub fn accept_video_frame(&mut self, frame_index: u64) -> bool {
        let primary_max = self.primary_max_frame_index();
        if let Some(explicit) = self.explicit_seek_frame {
            if frame_index != explicit.min(primary_max) {
                return false;
            }
        } else if self
            .displayed_frame
            .is_some_and(|displayed| frame_index < displayed)
        {
            return false;
        }
        self.displayed_frame = Some(frame_index);
        if self
            .explicit_seek_frame
            .is_some_and(|explicit| explicit.min(primary_max) == frame_index)
        {
            self.explicit_seek_frame = None;
        }
        true
    }

    /// Accepts a worker response only when its seek generation is current.
    /// This rejects late responses superseded by an explicit seek even after
    /// the seek target itself has been displayed.
    pub fn accept_video_frame_with_generation(
        &mut self,
        frame_index: u64,
        seek_generation: u64,
    ) -> bool {
        if seek_generation != self.seek_generation {
            return false;
        }
        self.accept_video_frame(frame_index)
    }

    /// Integer frame step (+1/-1 etc.). Pauses playback first, adds `delta`
    /// with saturating arithmetic, clamps into `0..=max_frame_index()`, and
    /// syncs the clock. Returns `None` while no video is loaded.
    pub fn step_delta(&mut self, delta: i64) -> Option<u64> {
        self.intent = TransportIntent::Paused;
        if !self.active || self.loading {
            return None;
        }
        self.clock.pause();
        self.last_tick = None;
        let stepped = (self.current_frame as i128).saturating_add(i128::from(delta));
        let bounded = stepped.clamp(0, i128::from(self.max_frame_index()));
        let target = u64::try_from(bounded).unwrap_or(0);
        self.current_frame = target;
        self.mark_explicit_seek(target);
        let pts = self.pts_for_frame(target);
        self.clock.seek_to_pts(pts);
        Some(target)
    }

    /// Whole-second seek that preserves the playback state (MPC-BE
    /// Left/Right): moves `current_frame` by `delta` with integer
    /// saturating arithmetic, clamps into `0..=max_frame_index()`, and
    /// syncs the clock PTS. Unlike [`Self::step_delta`] the play state is
    /// kept: a playing session resumes immediately from the new position
    /// (fresh `last_tick`), a paused session stays paused. Returns `None`
    /// while no video is loaded.
    pub fn seek_delta_preserve_playback(&mut self, delta: i64, now: Instant) -> Option<u64> {
        if !self.active || self.loading {
            return None;
        }
        let previous_intent = self.intent;
        let stepped = (self.current_frame as i128).saturating_add(i128::from(delta));
        let bounded = stepped.clamp(0, i128::from(self.max_frame_index()));
        let target = u64::try_from(bounded).unwrap_or(0);
        self.current_frame = target;
        self.mark_explicit_seek(target);
        let pts = self.pts_for_frame(target);
        self.clock.seek_to_pts(pts);
        match previous_intent {
            TransportIntent::Playing => {
                // Resume immediately from the new position so the next tick
                // paces from the seek point instead of a stale wall-clock delta.
                self.clock.play();
                self.last_tick = Some(now);
                self.intent = TransportIntent::Playing;
            }
            TransportIntent::HoldingForFrame { .. } => {
                self.clock.pause();
                self.last_tick = None;
                self.intent = TransportIntent::HoldingForFrame { target };
            }
            TransportIntent::Scrubbing { resume_after } => {
                self.clock.pause();
                self.last_tick = None;
                self.intent = TransportIntent::Scrubbing { resume_after };
            }
            TransportIntent::Paused => {
                self.clock.pause();
                self.last_tick = None;
                self.intent = TransportIntent::Paused;
            }
        }
        Some(target)
    }

    /// Integer frame delta for a whole-second seek (MPC-BE Right/Left):
    /// the fps rounded to the nearest integer frame rate, minimum 1 frame.
    pub fn seek_seconds_frames(&self, seconds: i64) -> i64 {
        let fps = self.info_fps();
        let frames_per_second = if fps.num == 0 || fps.den == 0 {
            1
        } else {
            let rounded =
                (u128::from(fps.num) * 2 + u128::from(fps.den)) / (2 * u128::from(fps.den));
            u64::try_from(rounded).unwrap_or(u64::MAX).max(1)
        };
        seconds.saturating_mul(i64::try_from(frames_per_second).unwrap_or(i64::MAX))
    }

    /// Clamps `frame`, syncs the clock, and returns the target index.
    pub fn seek_to_frame(&mut self, frame: u64) -> Option<u64> {
        if !self.active || self.loading {
            return None;
        }
        let target = self.clamp_frame(frame);
        self.current_frame = target;
        if matches!(self.intent, TransportIntent::HoldingForFrame { .. }) {
            self.intent = TransportIntent::HoldingForFrame { target };
        }
        self.mark_explicit_seek(target);
        let pts = self.pts_for_frame(target);
        self.clock.seek_to_pts(pts);
        Some(target)
    }

    /// One playback tick: advances the clock by the wall-clock delta since
    /// `last_tick` (clamped to 100 ms) and returns the frame that should be
    /// displayed next. Returns `None` while paused, loading, or scrubbing.
    /// Handles loop wrap-around and end-of-stream auto-pause.
    pub fn advance_playback(&mut self, now: Instant) -> Option<u64> {
        if !self.is_playing() || self.scrubber_dragging {
            return None;
        }
        let previous = self.last_tick.unwrap_or(now);
        let elapsed = now
            .checked_duration_since(previous)
            .unwrap_or_default()
            .min(Duration::from_millis(100));
        self.last_tick = Some(now);
        self.clock.advance(elapsed.as_nanos() as u64);
        let target = if !self.pts_table.is_empty()
            && self.clock.current_pts_ns() <= self.pts_table[self.pts_table.len() - 1]
        {
            select_frame_for_pts(&self.pts_table, self.clock.current_pts_ns())?
        } else {
            let frame_ns = self.info_fps().frame_duration_ns();
            if frame_ns == 0 || self.total_frames() == 0 {
                return None;
            }
            let frame_index = if let Some(&last_pts) = self.pts_table.last() {
                let base = (self.pts_table.len() as u64).saturating_sub(1);
                let extra =
                    u128::from(self.clock.current_pts_ns().saturating_sub(last_pts)) / frame_ns;
                u128::from(base)
                    .saturating_add(extra)
                    .min(u128::from(self.max_frame_index()))
            } else {
                (u128::from(self.clock.current_pts_ns()) / frame_ns)
                    .min(u128::from(self.max_frame_index()))
            };
            u64::try_from(frame_index).unwrap_or(u64::MAX)
        };
        let last_index = self.max_frame_index();
        if target >= last_index {
            if !self.loop_enabled {
                // End of stream: park on the final frame and stop.
                self.current_frame = target;
                self.clock.pause();
                self.last_tick = None;
                self.intent = TransportIntent::Paused;
                return Some(target);
            }
            let last_pts = self.pts_for_frame(last_index);
            let frame_ns = u64::try_from(self.info_fps().frame_duration_ns()).unwrap_or(u64::MAX);
            if self.clock.current_pts_ns() >= last_pts.saturating_add(frame_ns) {
                // Past the final frame by at least one frame duration: wrap.
                self.current_frame = 0;
                self.mark_explicit_seek(0);
                let first_pts = self.pts_for_frame(0);
                self.clock.seek_to_pts(first_pts);
                return Some(0);
            }
        }
        self.current_frame = target;
        Some(target)
    }

    /// Repaint deadline for the next frame; `None` while paused so the app
    /// never schedules a wakeup at idle (AGENTS.md invariant 1).
    pub fn next_wake_delay(&self) -> Option<Duration> {
        if !self.is_playing()
            || self.scrubber_dragging
            || self.total_frames() == 0
            || (self.pts_table.is_empty() && self.info_fps().frame_duration_ns() == 0)
        {
            return None;
        }
        let last_index = self.max_frame_index();
        let next_pts = if self.current_frame >= last_index && self.loop_enabled {
            let frame_ns = u64::try_from(self.info_fps().frame_duration_ns()).unwrap_or(0);
            self.pts_for_frame(last_index).saturating_add(frame_ns)
        } else {
            self.pts_for_frame(self.current_frame.saturating_add(1))
        };
        let delay_ns = self.clock.next_wake_delay_ns(next_pts)?;
        let delay = Duration::from_nanos(delay_ns);
        Some(delay.clamp(Duration::from_millis(1), Duration::from_millis(50)))
    }

    /// Renders the current frame in the active timecode mode.
    pub fn format_current_timecode(&self) -> String {
        self.format_timecode_at(self.current_frame)
    }

    /// Renders an arbitrary frame (e.g. the scrubber hover position) in
    /// the active timecode mode.
    pub fn format_timecode_at(&self, frame_index: u64) -> String {
        let format = match self.timecode_mode {
            VideoTimecodeMode::Smpte => TimecodeFormat::Smpte,
            VideoTimecodeMode::FrameNumber => TimecodeFormat::FrameNumber {
                total_frames: Some(self.total_frames()),
            },
            VideoTimecodeMode::AnimeSheet24 => TimecodeFormat::AnimeSheet24,
        };
        self.info_fps().format_timecode(frame_index, format)
    }

    /// Stream fps, or the placeholder when no video is loaded.
    fn info_fps(&self) -> RationalFps {
        self.info
            .as_ref()
            .map_or(Self::PLACEHOLDER_FPS, |info| info.fps)
    }
}

impl Default for VideoSessionState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn info(fps: RationalFps, total_frames: Option<u64>) -> VideoStreamInfo {
        VideoStreamInfo {
            width: 16,
            height: 16,
            fps,
            total_frames,
            duration_ns: None,
            pixel_format: "rgba8".into(),
        }
    }

    /// A loaded 24 fps session over `pts`.
    fn state_24fps(pts: Vec<u64>) -> VideoSessionState {
        let mut state = VideoSessionState::new();
        state.begin_video_load();
        state.apply_opened(
            info(RationalFps { num: 24, den: 1 }, Some(pts.len() as u64)),
            pts,
        );
        state
    }

    #[test]
    fn is_video_path_matches_case_insensitively() {
        for extension in media_video::VIDEO_EXTENSIONS {
            assert!(is_video_path(Path::new(&format!("clip.{extension}"))));
            assert!(is_video_path(Path::new(&format!(
                "CLIP.{}",
                extension.to_uppercase()
            ))));
        }
        assert!(is_video_path(Path::new(r"C:\media\holiday.MOV")));
        assert!(!is_video_path(Path::new("photo.png")));
        assert!(!is_video_path(Path::new("photo.psd")));
        assert!(!is_video_path(Path::new("noextension")));
        assert!(!is_video_path(Path::new("")));
        assert!(!is_video_path(Path::new("clip.mp4.txt")));
    }

    #[test]
    fn step_delta_moves_clamps_and_pauses() {
        // Inactive session: nothing to step.
        assert_eq!(VideoSessionState::new().step_delta(1), None);
        let mut state = state_24fps(vec![0, 1, 2, 3, 4]);
        assert_eq!(state.step_delta(2), Some(2));
        assert_eq!(state.current_frame, 2);
        assert_eq!(state.clock.current_pts_ns(), 2);
        assert_eq!(state.step_delta(-1), Some(1));
        assert_eq!(state.step_delta(0), Some(1));
        // Saturating arithmetic clamps at both ends.
        assert_eq!(state.step_delta(i64::MAX), Some(4));
        assert_eq!(state.step_delta(i64::MIN), Some(0));
        // Stepping while playing pauses playback first.
        let t0 = Instant::now();
        state.play(t0);
        assert!(state.is_playing());
        assert_eq!(state.step_delta(1), Some(1));
        assert!(!state.is_playing());
        assert!(state.last_tick.is_none());
    }

    #[test]
    fn seek_delta_preserve_playback_moves_frame_and_keeps_play_state() {
        // Inactive session: nothing to seek.
        assert_eq!(
            VideoSessionState::new().seek_delta_preserve_playback(24, Instant::now()),
            None
        );
        let mut state = state_24fps(vec![0, 1, 2, 3, 4]);
        // Paused session: stays paused with no tick armed.
        let t0 = Instant::now();
        let generation = state.seek_generation;
        assert_eq!(state.seek_delta_preserve_playback(2, t0), Some(2));
        assert_eq!(state.current_frame, 2);
        assert_eq!(state.clock.current_pts_ns(), 2);
        assert!(!state.is_playing());
        assert!(state.last_tick.is_none());
        // The seek started a new explicit generation for the target.
        assert_ne!(state.seek_generation, generation);
        assert_eq!(state.explicit_seek_frame, Some(2));
        // Saturating arithmetic clamps at both ends.
        assert_eq!(state.seek_delta_preserve_playback(i64::MAX, t0), Some(4));
        assert_eq!(state.seek_delta_preserve_playback(i64::MIN, t0), Some(0));
        // Playing session: playback resumes immediately from the new
        // position with a fresh tick.
        let t1 = t0 + Duration::from_millis(500);
        state.play(t1);
        assert!(state.is_playing());
        assert_eq!(state.seek_delta_preserve_playback(-1, t1), Some(0));
        assert!(state.is_playing());
        assert_eq!(state.last_tick, Some(t1));
        assert_eq!(state.clock.current_pts_ns(), 0);
        // Pausing again keeps the paused state paused across a seek.
        state.pause();
        assert_eq!(state.seek_delta_preserve_playback(1, t1), Some(1));
        assert!(!state.is_playing());
        assert!(state.last_tick.is_none());
    }

    #[test]
    fn decoded_frames_arriving_behind_playback_target_are_accepted() {
        let mut state = state_24fps(vec![0, 1, 2, 3, 4, 5]);
        state.displayed_frame = Some(0);
        state.requested_frame = Some(1);
        state.current_frame = 4;

        assert!(state.accept_video_frame(1));
        assert_eq!(state.displayed_frame, Some(1));
        assert_eq!(state.current_frame, 4);
        assert!(!state.accept_video_frame(0));
        assert_eq!(state.displayed_frame, Some(1));
        assert_eq!(state.next_wake_delay(), None);
    }

    #[test]
    fn explicit_seek_rejects_late_playback_frames() {
        let mut state = state_24fps(vec![0, 1, 2, 3, 4, 5]);
        state.displayed_frame = Some(4);
        state.requested_frame = Some(5);
        let previous_generation = state.seek_generation;
        assert_eq!(state.seek_to_frame(1), Some(1));
        assert_ne!(state.seek_generation, previous_generation);
        assert!(!state.accept_video_frame_with_generation(4, previous_generation));
        assert!(!state.accept_video_frame(4));
        let seek_generation = state.seek_generation;
        assert!(state.accept_video_frame_with_generation(1, seek_generation));
        assert_eq!(state.displayed_frame, Some(1));
        assert_eq!(state.explicit_seek_frame, None);
        assert_eq!(state.current_frame, 1);
        assert!(!state.accept_video_frame_with_generation(4, previous_generation));
        assert_eq!(state.displayed_frame, Some(1));
    }
    #[test]
    fn advance_playback_follows_vfr_pts_table() {
        // VFR table with uneven gaps (40 ms, 60 ms, 80 ms).
        let pts = vec![0, 40_000_000, 100_000_000, 180_000_000];
        let mut state = state_24fps(pts);
        let t0 = Instant::now();
        // Paused: no frame advance, no decode request.
        assert_eq!(state.advance_playback(t0), None);
        // A loading session never advances either.
        let mut loading = VideoSessionState::new();
        loading.begin_video_load();
        assert_eq!(loading.advance_playback(t0), None);
        state.play(t0);
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(45)),
            Some(1)
        );
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(95)),
            Some(1)
        );
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(105)),
            Some(2)
        );
    }

    #[test]
    fn advance_playback_clamps_wall_delta_to_100ms() {
        let mut state = state_24fps(vec![0, 41_666_666, 83_333_333]);
        let t0 = Instant::now();
        state.play(t0);
        // A 1-second tick must only advance 100 ms of playback time.
        assert_eq!(state.advance_playback(t0 + Duration::from_secs(1)), Some(2));
        assert_eq!(state.clock.current_pts_ns(), 100_000_000);
    }

    #[test]
    fn advance_playback_suppresses_while_scrubbing() {
        let mut state = state_24fps(vec![0, 41_666_666]);
        let t0 = Instant::now();
        state.play(t0);
        state.scrubber_dragging = true;
        assert_eq!(state.advance_playback(t0 + Duration::from_millis(50)), None);
        state.scrubber_dragging = false;
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(50)),
            Some(1)
        );
    }

    #[test]
    fn advance_playback_loop_wraps_and_no_loop_parks_at_end() {
        let pts = vec![0, 41_666_666, 83_333_333];
        let t0 = Instant::now();

        // Loop enabled: a tick within the tail window stays on the final
        // frame; a tick past last_pts + one frame duration wraps to frame 0.
        let mut state = state_24fps(pts.clone());
        state.play(t0);
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(90)),
            Some(2)
        );
        assert!(state.is_playing());
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(200)),
            Some(0)
        );
        assert_eq!(state.current_frame, 0);
        assert_eq!(state.clock.current_pts_ns(), 0);
        // Playback continues from the start afterwards.
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(245)),
            Some(1)
        );

        // Loop disabled: parking on the final frame pauses playback.
        let mut state = state_24fps(pts);
        state.loop_enabled = false;
        state.play(t0);
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(200)),
            Some(2)
        );
        assert!(!state.is_playing());
        assert_eq!(state.current_frame, 2);
        assert_eq!(state.next_wake_delay(), None);
    }

    #[test]
    fn next_wake_delay_is_none_when_paused_and_bounded_when_playing() {
        let mut state = state_24fps(vec![0, 41_666_666, 83_333_333]);
        // Not playing yet (also: never for an inactive session).
        assert_eq!(state.next_wake_delay(), None);
        assert_eq!(VideoSessionState::new().next_wake_delay(), None);
        let t0 = Instant::now();
        state.play(t0);
        let delay = state.next_wake_delay().expect("playing");
        assert!((Duration::from_millis(1)..=Duration::from_millis(50)).contains(&delay));
        // 0.25x stretches the interval to ~167 ms; the clamp caps it at 50 ms.
        state.set_speed(0.25);
        assert_eq!(state.next_wake_delay(), Some(Duration::from_millis(50)));
        state.pause();
        assert_eq!(state.next_wake_delay(), None);
    }

    #[test]
    fn timecode_modes_cycle_and_format() {
        let mut state = state_24fps(vec![0; 48]);
        state.current_frame = 25;
        assert_eq!(state.timecode_mode, VideoTimecodeMode::Smpte);
        assert_eq!(state.format_current_timecode(), "00:00:01:01");
        assert_eq!(state.cycle_timecode_mode(), VideoTimecodeMode::FrameNumber);
        assert_eq!(state.format_current_timecode(), "Frame #00025 / 00048");
        assert_eq!(state.cycle_timecode_mode(), VideoTimecodeMode::AnimeSheet24);
        assert_eq!(state.format_current_timecode(), "01+01");
        assert_eq!(state.cycle_timecode_mode(), VideoTimecodeMode::Smpte);
        assert_eq!(VideoTimecodeMode::Smpte.label(), "SMPTE");
        assert_eq!(VideoTimecodeMode::FrameNumber.label(), "Frame");
        assert_eq!(VideoTimecodeMode::AnimeSheet24.label(), "24fps Sheet");
    }

    #[test]
    fn speed_volume_and_mute_guards() {
        let mut state = VideoSessionState::new();
        assert_eq!(state.clock.speed(), 1.0);
        assert_eq!(state.step_speed_up(), 1.5);
        assert_eq!(state.step_speed_up(), 2.0);
        assert_eq!(state.step_speed_up(), 4.0);
        assert_eq!(state.step_speed_up(), 4.0); // top preset stays
        assert_eq!(state.step_speed_down(), 2.0);
        assert_eq!(state.reset_speed(), 1.0);
        state.set_speed(0.25);
        assert_eq!(state.step_speed_down(), 0.25); // bottom preset stays
        state.set_speed(f64::NAN);
        assert_eq!(state.clock.speed(), 0.25);
        state.set_speed(f64::INFINITY);
        assert_eq!(state.clock.speed(), 0.25);
        state.set_speed(0.25);
        assert_eq!(state.clock.speed(), 0.25);

        assert_eq!(state.volume, 1.0);
        assert_eq!(state.adjust_volume(-0.25), 0.75);
        assert_eq!(state.adjust_volume(f32::NAN), 0.75); // non-finite ignored
        assert_eq!(state.adjust_volume(10.0), 1.0); // clamped high
        assert_eq!(state.adjust_volume(-10.0), 0.0); // clamped low
        state.set_volume(2.0);
        assert_eq!(state.volume, 1.0);
        state.set_volume(-1.0);
        assert_eq!(state.volume, 0.0);
        state.set_volume(f32::NAN);
        assert_eq!(state.volume, 0.0);
        assert!(state.toggle_mute());
        assert!(!state.toggle_mute());
    }

    #[test]
    fn seek_seconds_frames_uses_integer_rounded_fps() {
        let mut state = VideoSessionState::new();
        state.begin_video_load();
        // 24000/1001 rounds to 24 fps: 5 s → 120 frames.
        state.apply_opened(
            info(
                RationalFps {
                    num: 24000,
                    den: 1001,
                },
                None,
            ),
            vec![0],
        );
        assert_eq!(state.seek_seconds_frames(5), 120);
        assert_eq!(state.seek_seconds_frames(10), 240);
        assert_eq!(state.seek_seconds_frames(-5), -120);
        // 30/1: 5 s → 150 frames.
        state.apply_opened(info(RationalFps { num: 30, den: 1 }, None), vec![0]);
        assert_eq!(state.seek_seconds_frames(5), 150);
    }

    #[test]
    fn lifecycle_begin_apply_clear_with_speed_carryover() {
        let mut state = VideoSessionState::new();
        assert!(!state.active);
        assert!(!state.loading);
        assert!(state.info.is_none());
        assert_eq!(state.timecode_mode, VideoTimecodeMode::Smpte);
        assert!(state.loop_enabled);
        assert!(!state.muted);
        assert_eq!(state.volume, 1.0);
        assert!(!state.scrubber_dragging);
        assert!(state.last_tick.is_none());

        state.set_speed(2.0);
        state.begin_video_load();
        assert!(state.active);
        assert!(state.loading);
        assert!(state.info.is_none());
        assert!(state.pts_table.is_empty());
        assert_eq!(state.current_frame, 0);
        assert_eq!(state.requested_frame, None);
        assert!(!state.clock.is_playing());
        assert!(state.last_tick.is_none());
        assert!(!state.scrubber_dragging);

        state.apply_opened(
            info(RationalFps { num: 24, den: 1 }, Some(2)),
            vec![0, 50_000_000],
        );
        assert!(!state.loading);
        assert_eq!(state.requested_frame, Some(0));
        assert_eq!(state.clock.speed(), 2.0); // carried over
        assert_eq!(state.clock.current_pts_ns(), 0);
        assert_eq!(state.total_frames(), 2);
        assert_eq!(state.max_frame_index(), 1);

        state.clear();
        assert!(!state.active);
        assert!(!state.loading);
        assert!(state.info.is_none());
        assert!(state.pts_table.is_empty());
        assert_eq!(state.current_frame, 0);
        assert_eq!(state.requested_frame, None);
        assert!(!state.clock.is_playing());
    }

    #[test]
    fn pts_for_frame_prefers_table_then_rational_approximation() {
        let mut state = VideoSessionState::new();
        state.begin_video_load();
        state.apply_opened(info(RationalFps { num: 24, den: 1 }, Some(10)), Vec::new());
        // Empty table: 24 fps → 41_666_666 ns per frame (truncated).
        assert_eq!(state.pts_for_frame(0), 0);
        assert_eq!(state.pts_for_frame(1), 41_666_666);
        assert_eq!(state.pts_for_frame(3), 124_999_998);
        let with_table = state_24fps(vec![7, 9]);
        assert_eq!(with_table.pts_for_frame(1), 9);
        // Beyond the table: falls back to the rational approximation.
        assert_eq!(with_table.pts_for_frame(5), 5 * 41_666_666);
    }

    #[test]
    fn advance_playback_empty_pts_table_uses_integer_fps_fallback() {
        let mut state = VideoSessionState::new();
        state.begin_video_load();
        state.apply_opened(info(RationalFps { num: 24, den: 1 }, Some(4)), Vec::new());
        let t0 = Instant::now();
        state.play(t0);
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(45)),
            Some(1)
        );
        assert_eq!(
            state.advance_playback(t0 + Duration::from_millis(90)),
            Some(2)
        );
        assert_eq!(state.current_frame, 2);
    }

    #[test]
    fn next_wake_delay_suppresses_scrubbing_and_empty_streams() {
        let mut state = state_24fps(vec![0, 41_666_666]);
        let t0 = Instant::now();
        state.play(t0);
        state.scrubber_dragging = true;
        assert_eq!(state.next_wake_delay(), None);

        let mut empty = VideoSessionState::new();
        empty.begin_video_load();
        empty.apply_opened(info(RationalFps { num: 24, den: 1 }, Some(0)), Vec::new());
        empty.play(t0);
        assert!(!empty.is_playing());
        assert_eq!(empty.next_wake_delay(), None);
    }

    #[test]
    fn toggle_play_pause_rewinds_from_end_and_pauses() {
        let mut state = state_24fps(vec![0, 41_666_666]);
        let t0 = Instant::now();
        assert_eq!(state.seek_to_frame(1), Some(1));
        assert_eq!(state.clock.current_pts_ns(), 41_666_666);
        assert!(state.toggle_play_pause(t0));
        // Play from the end rewinds to frame 0.
        assert_eq!(state.current_frame, 0);
        assert_eq!(state.clock.current_pts_ns(), 0);
        assert!(state.is_playing());
        assert!(!state.toggle_play_pause(t0));
        assert!(!state.is_playing());
        // Inactive sessions cannot seek.
        assert_eq!(VideoSessionState::new().seek_to_frame(3), None);
    }

    #[test]
    fn holding_then_step_stays_paused_after_old_target_arrives() {
        let mut state = state_24fps(vec![0, 1, 2, 3, 4, 5]);
        let now = Instant::now();
        state.play(now);
        state.begin_hold(4);
        assert_eq!(state.intent, TransportIntent::HoldingForFrame { target: 4 });
        assert_eq!(state.step_delta(1), Some(1));
        assert_eq!(state.intent, TransportIntent::Paused);
        assert!(!state.release_hold_if_reached(4, now));
        assert_eq!(state.intent, TransportIntent::Paused);
        assert!(!state.is_playing());
    }

    #[test]
    fn holding_then_toggle_transitions_to_paused() {
        let mut state = state_24fps(vec![0, 1, 2, 3, 4, 5]);
        let now = Instant::now();
        state.play(now);
        state.begin_hold(2);
        assert!(!state.toggle_play_pause(now));
        assert_eq!(state.intent, TransportIntent::Paused);
        assert!(!state.clock.is_playing());
        assert!(state.last_tick.is_none());
    }

    #[test]
    fn scrub_restores_playing_after_multiple_seeks() {
        let mut state = state_24fps(vec![0, 1, 2, 3, 4, 5]);
        let t0 = Instant::now();
        state.play(t0);
        state.begin_scrub();
        assert_eq!(
            state.intent,
            TransportIntent::Scrubbing { resume_after: true }
        );
        assert!(state.scrubber_dragging);
        assert_eq!(state.seek_to_frame(1), Some(1));
        assert_eq!(state.seek_to_frame(3), Some(3));
        let t1 = t0 + Duration::from_millis(50);
        assert_eq!(state.end_scrub(3, t1), Some(3));
        assert_eq!(state.intent, TransportIntent::Playing);
        assert!(state.clock.is_playing());
        assert_eq!(state.last_tick, Some(t1));
        assert!(!state.scrubber_dragging);
    }

    #[test]
    fn paused_scrub_stays_paused() {
        let mut state = state_24fps(vec![0, 1, 2, 3, 4, 5]);
        state.begin_scrub();
        assert_eq!(
            state.intent,
            TransportIntent::Scrubbing {
                resume_after: false
            }
        );
        assert_eq!(state.seek_to_frame(2), Some(2));
        assert_eq!(state.end_scrub(2, Instant::now()), Some(2));
        assert_eq!(state.intent, TransportIntent::Paused);
        assert!(!state.clock.is_playing());
        assert!(state.last_tick.is_none());
    }

    #[test]
    fn exact_hold_release_resumes_playing() {
        let mut state = state_24fps(vec![0, 1, 2, 3, 4, 5]);
        let t0 = Instant::now();
        state.play(t0);
        state.begin_hold(2);
        assert!(!state.release_hold_if_reached(1, t0));
        assert_eq!(state.intent, TransportIntent::HoldingForFrame { target: 2 });
        assert!(state.release_hold_if_reached(2, t0));
        assert_eq!(state.intent, TransportIntent::Playing);
        assert!(state.clock.is_playing());
    }
}
