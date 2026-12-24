#![forbid(unsafe_code)]
//! Deterministic playback clock with integer VFR timestamps.

use std::sync::Arc;

use crate::audio::AudioClockTracker;
use viewer_core::media::RationalFps;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ClockSource {
    Monotonic,
    AudioMaster,
}

/// Playback position and pacing state.
#[derive(Debug, Clone)]
pub struct PlaybackClock {
    fps: RationalFps,
    playing: bool,
    speed: f64,
    pts_ns: u64,
    base_pts_ns: u64,
    audio_pts_ns: u64,
    source: ClockSource,
    audio_tracker: Option<Arc<AudioClockTracker>>,
}

impl PlaybackClock {
    pub fn new(fps: RationalFps) -> Self {
        Self {
            fps,
            playing: false,
            speed: 1.0,
            pts_ns: 0,
            base_pts_ns: 0,
            audio_pts_ns: 0,
            source: ClockSource::Monotonic,
            audio_tracker: None,
        }
    }

    pub fn play(&mut self) {
        self.playing = true;
        if let Some(tracker) = &self.audio_tracker {
            tracker.set_playing(true);
        }
        self.update_audio_source();
    }

    pub fn pause(&mut self) {
        self.playing = false;
        if let Some(tracker) = &self.audio_tracker {
            tracker.set_playing(false);
        }
        self.update_audio_source();
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    pub fn set_speed(&mut self, speed: f64) {
        if speed.is_finite() {
            self.speed = speed.clamp(0.1, 8.0);
        }
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    pub fn fps(&self) -> RationalFps {
        self.fps
    }

    pub fn source(&self) -> ClockSource {
        self.source
    }

    pub fn current_pts_ns(&self) -> u64 {
        self.pts_ns
    }

    pub fn seek_to_pts(&mut self, pts_ns: u64) {
        self.pts_ns = pts_ns;
        self.base_pts_ns = pts_ns;
        self.audio_pts_ns = pts_ns;
        if let Some(tracker) = &self.audio_tracker {
            tracker.seek_to_pts(pts_ns);
        }
        self.update_audio_source();
    }

    /// Attaches an audio tracker and automatically selects audio-master or
    /// monotonic pacing on each advance. A missing, paused, muted, or
    /// under-running audio stream therefore cannot stall playback.
    pub fn attach_audio_tracker(&mut self, tracker: Arc<AudioClockTracker>) {
        tracker.set_playing(self.playing);
        self.audio_tracker = Some(tracker);
        self.update_audio_source();
    }

    pub fn sync_audio_clock(&mut self, audio_pts_ns: u64) {
        self.source = ClockSource::AudioMaster;
        self.pts_ns = audio_pts_ns;
        self.base_pts_ns = audio_pts_ns;
        self.audio_pts_ns = audio_pts_ns;
    }

    pub fn clear_audio_clock(&mut self) {
        self.audio_tracker = None;
        self.source = ClockSource::Monotonic;
    }

    fn select_monotonic_fallback(&mut self) {
        // Keep the attachment so a later non-silent callback can restore the
        // audio master automatically. Explicit clear_audio_clock detaches it.
        self.source = ClockSource::Monotonic;
    }

    fn update_audio_source(&mut self) {
        let Some(tracker) = self.audio_tracker.clone() else {
            return;
        };
        if tracker.is_playing() && !tracker.is_muted() && !tracker.is_silent() {
            self.sync_audio_clock(tracker.current_pts_ns());
        } else {
            self.select_monotonic_fallback();
        }
    }

    /// Advances a monotonic clock by a wall-clock delta. Audio-master
    /// position is advanced only by subsequent audio clock updates.
    pub fn advance(&mut self, wall_delta_ns: u64) -> u64 {
        self.update_audio_source();
        if !self.playing || self.source == ClockSource::AudioMaster {
            return self.pts_ns;
        }
        let delta = (wall_delta_ns as f64 * self.speed).round() as u64;
        self.pts_ns = self.pts_ns.saturating_add(delta);
        self.base_pts_ns = self.pts_ns;
        self.pts_ns
    }

    pub fn next_wake_delay_ns(&self, next_frame_pts_ns: u64) -> Option<u64> {
        if !self.playing {
            return None;
        }
        let remaining = next_frame_pts_ns.saturating_sub(self.pts_ns);
        Some((remaining as f64 / self.speed).round() as u64)
    }
}

/// Selects the last frame whose PTS is not after the target.
pub fn select_frame_for_pts(frame_pts_table: &[u64], target_pts_ns: u64) -> Option<u64> {
    if frame_pts_table.is_empty() {
        return None;
    }
    let index = frame_pts_table.partition_point(|&pts| pts <= target_pts_ns);
    if index == 0 {
        Some(0)
    } else {
        Some((index - 1) as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fps() -> RationalFps {
        RationalFps { num: 24, den: 1 }
    }

    #[test]
    fn paused_clock_does_not_advance_or_request_wakeup() {
        let mut clock = PlaybackClock::new(fps());
        assert!(!clock.is_playing());
        assert_eq!(clock.advance(1_000_000_000), 0);
        assert_eq!(clock.next_wake_delay_ns(100), None);
    }

    #[test]
    fn monotonic_advance_uses_integer_nanoseconds_and_speed() {
        let mut clock = PlaybackClock::new(fps());
        clock.play();
        assert_eq!(clock.advance(1_000_000_000), 1_000_000_000);
        clock.set_speed(0.5);
        assert_eq!(clock.advance(1_000_000_000), 1_500_000_000);
        clock.set_speed(2.0);
        assert_eq!(clock.advance(1_000_000_000), 3_500_000_000);
        assert_eq!(clock.next_wake_delay_ns(4_500_000_000), Some(500_000_000));
    }

    #[test]
    fn invalid_speed_is_ignored_and_finite_speed_is_clamped() {
        let mut clock = PlaybackClock::new(fps());
        clock.set_speed(f64::NAN);
        assert_eq!(clock.speed(), 1.0);
        clock.set_speed(f64::INFINITY);
        assert_eq!(clock.speed(), 1.0);
        clock.set_speed(-2.0);
        assert_eq!(clock.speed(), 0.1);
        clock.set_speed(100.0);
        assert_eq!(clock.speed(), 8.0);
    }

    #[test]
    fn audio_master_sync_and_monotonic_fallback() {
        let mut clock = PlaybackClock::new(fps());
        clock.play();
        clock.sync_audio_clock(5_000_000);
        assert_eq!(clock.source(), ClockSource::AudioMaster);
        assert_eq!(clock.current_pts_ns(), 5_000_000);
        assert_eq!(clock.advance(1_000_000), 5_000_000);
        clock.clear_audio_clock();
        assert_eq!(clock.source(), ClockSource::Monotonic);
        assert_eq!(clock.advance(1_000_000), 6_000_000);
    }

    #[test]
    fn attached_audio_clock_falls_back_when_silent_and_recovers() {
        let tracker = Arc::new(AudioClockTracker::new(48_000).unwrap());
        let mut clock = PlaybackClock::new(fps());
        clock.attach_audio_tracker(Arc::clone(&tracker));
        clock.play();
        assert_eq!(clock.source(), ClockSource::Monotonic);
        assert_eq!(clock.advance(1_000_000), 1_000_000);

        tracker.on_samples_rendered(48_000);
        assert_eq!(clock.advance(1_000_000), 1_000_000_000);
        assert_eq!(clock.source(), ClockSource::AudioMaster);

        tracker.on_samples_rendered(0);
        assert!(tracker.is_silent());
        assert_eq!(clock.advance(1_000_000), 1_001_000_000);
        assert_eq!(clock.source(), ClockSource::Monotonic);

        tracker.on_samples_rendered(48_000);
        assert_eq!(clock.advance(1_000_000), 2_000_000_000);
        assert_eq!(clock.source(), ClockSource::AudioMaster);
    }

    #[test]
    fn seek_resets_position_and_audio_reference() {
        let mut clock = PlaybackClock::new(fps());
        clock.play();
        clock.advance(100);
        clock.seek_to_pts(500);
        assert_eq!(clock.current_pts_ns(), 500);
        assert_eq!(clock.advance(100), 600);
        clock.sync_audio_clock(900);
        clock.seek_to_pts(1_000);
        assert_eq!(clock.current_pts_ns(), 1_000);
        assert_eq!(clock.source(), ClockSource::AudioMaster);
    }

    #[test]
    fn vfr_selection_uses_last_pts_not_after_target() {
        let table = [0, 40_000_000, 100_000_000, 180_000_000];
        assert_eq!(select_frame_for_pts(&table, 0), Some(0));
        assert_eq!(select_frame_for_pts(&table, 39_999_999), Some(0));
        assert_eq!(select_frame_for_pts(&table, 40_000_000), Some(1));
        assert_eq!(select_frame_for_pts(&table, 179_999_999), Some(2));
        assert_eq!(select_frame_for_pts(&table, 999_999_999), Some(3));
        assert_eq!(select_frame_for_pts(&[], 10), None);
    }

    #[test]
    fn wake_delay_is_none_after_pause_and_saturates_at_past_pts() {
        let mut clock = PlaybackClock::new(fps());
        clock.play();
        clock.seek_to_pts(100);
        assert_eq!(clock.next_wake_delay_ns(50), Some(0));
        clock.pause();
        assert_eq!(clock.next_wake_delay_ns(1_000), None);
    }
}
