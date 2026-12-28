//! Sparse X-Sheet timeline editing (stamp auto-increment, direct input, auto-hold,
//! blank cel `×`, keyframe jump) and 24fps integer playback clock.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use viewer_core::media::RationalFps;

use crate::model::{CelNumber, TrackId};

/// One explicit mark written on a track at a specific frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellMark {
    /// Displays the specified cel number and holds until the next mark.
    Cel(CelNumber),
    /// Blank cel (`×`) — stops holding the previous cel.
    Blank,
}

/// Sparse timeline marks for one track.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TimelineTrack {
    pub track_id: TrackId,
    pub marks: BTreeMap<u32, CellMark>,
}

impl TimelineTrack {
    pub fn new(track_id: TrackId) -> Self {
        Self {
            track_id,
            marks: BTreeMap::new(),
        }
    }

    pub fn set_mark(&mut self, frame: u32, mark: CellMark) {
        self.marks.insert(frame, mark);
    }

    pub fn clear_mark(&mut self, frame: u32) -> Option<CellMark> {
        self.marks.remove(&frame)
    }

    /// Resolves the effective cel at `frame` with automatic hold until the next mark or `Blank`.
    pub fn effective_at(&self, frame: u32) -> Option<&CelNumber> {
        match self.marks.range(..=frame).next_back() {
            Some((_, CellMark::Cel(num))) => Some(num),
            Some((_, CellMark::Blank)) | None => None,
        }
    }

    /// Finds the most recent non-blank cel strictly before the active mark at `frame`
    /// (used for `MissingBaseFallback::HoldPreviousBase`).
    pub fn previous_cel_before(&self, frame: u32) -> Option<&CelNumber> {
        let active_mark_frame = self.marks.range(..=frame).next_back().map(|(f, _)| *f)?;
        for (_, mark) in self.marks.range(..active_mark_frame).rev() {
            if let CellMark::Cel(num) = mark {
                return Some(num);
            }
        }
        None
    }
}

/// Multi-track X-Sheet timeline state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct XSheetTimeline {
    pub total_frames: u32,
    pub tracks: BTreeMap<TrackId, TimelineTrack>,
    stamp_cursors: BTreeMap<TrackId, usize>,
}

impl XSheetTimeline {
    pub fn new(total_frames: u32) -> Self {
        Self {
            total_frames: total_frames.max(1),
            tracks: BTreeMap::new(),
            stamp_cursors: BTreeMap::new(),
        }
    }

    pub fn ensure_track(&mut self, track_id: TrackId) -> &mut TimelineTrack {
        self.tracks
            .entry(track_id)
            .or_insert_with(|| TimelineTrack::new(track_id))
    }

    /// Directly places a cel number or blank (`×`) at `frame`.
    pub fn set_mark(&mut self, track_id: TrackId, frame: u32, mark: CellMark) {
        if frame >= self.total_frames {
            self.total_frames = frame + 1;
        }
        self.ensure_track(track_id).set_mark(frame, mark);
    }

    /// Removes the explicit mark at `frame`.
    pub fn clear_mark(&mut self, track_id: TrackId, frame: u32) -> Option<CellMark> {
        self.tracks.get_mut(&track_id)?.clear_mark(frame)
    }

    /// Moves an explicit mark on `track_id` from `from_frame` to `to_frame`.
    /// Returns `true` if a mark existed at `from_frame` and was moved.
    pub fn move_mark(&mut self, track_id: TrackId, from_frame: u32, to_frame: u32) -> bool {
        if from_frame == to_frame {
            return false;
        }
        let Some(mark) = self.clear_mark(track_id, from_frame) else {
            return false;
        };
        self.set_mark(track_id, to_frame, mark);
        true
    }

    /// Resolves the effective cel at `frame` for `track_id` (O(log N) hold lookup).
    pub fn effective_cel(&self, track_id: TrackId, frame: u32) -> Option<&CelNumber> {
        self.tracks.get(&track_id)?.effective_at(frame)
    }

    /// Stamp mode: places the next natural-order cel number from `available_numbers`
    /// onto `track_id` at `frame` and advances the track's stamp cursor.
    pub fn stamp_next(
        &mut self,
        track_id: TrackId,
        frame: u32,
        available_numbers: &[CelNumber],
    ) -> Option<CelNumber> {
        let cursor = *self.stamp_cursors.get(&track_id).unwrap_or(&0);
        let next_num = available_numbers.get(cursor)?.clone();
        self.set_mark(track_id, frame, CellMark::Cel(next_num.clone()));
        self.stamp_cursors.insert(track_id, cursor + 1);
        Some(next_num)
    }

    pub fn stamp_cursor(&self, track_id: TrackId) -> usize {
        *self.stamp_cursors.get(&track_id).unwrap_or(&0)
    }

    pub fn set_stamp_cursor(&mut self, track_id: TrackId, index: usize) {
        self.stamp_cursors.insert(track_id, index);
    }

    pub fn reset_stamp_cursor(&mut self, track_id: TrackId) {
        self.stamp_cursors.insert(track_id, 0);
    }

    /// Jumps to the next frame strictly after `current_frame` where any track has a mark.
    pub fn next_keyframe(&self, current_frame: u32) -> Option<u32> {
        let start = current_frame.checked_add(1)?;
        self.tracks
            .values()
            .filter_map(|track| track.marks.range(start..).next().map(|(f, _)| *f))
            .min()
    }

    /// Jumps to the previous frame strictly before `current_frame` where any track has a mark.
    pub fn prev_keyframe(&self, current_frame: u32) -> Option<u32> {
        if current_frame == 0 {
            return None;
        }
        self.tracks
            .values()
            .filter_map(|track| {
                track
                    .marks
                    .range(..current_frame)
                    .next_back()
                    .map(|(f, _)| *f)
            })
            .max()
    }

    /// Jumps to the next mark strictly after `current_frame` within a single track.
    pub fn next_keyframe_in_track(&self, track_id: TrackId, current_frame: u32) -> Option<u32> {
        let start = current_frame.checked_add(1)?;
        self.tracks
            .get(&track_id)?
            .marks
            .range(start..)
            .next()
            .map(|(f, _)| *f)
    }

    /// Jumps to the previous mark strictly before `current_frame` within a single track.
    pub fn prev_keyframe_in_track(&self, track_id: TrackId, current_frame: u32) -> Option<u32> {
        if current_frame == 0 {
            return None;
        }
        self.tracks
            .get(&track_id)?
            .marks
            .range(..current_frame)
            .next_back()
            .map(|(f, _)| *f)
    }
}

/// Frame-accurate integer playback clock backed by [`RationalFps`] (default 24fps).
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackClock {
    pub fps: RationalFps,
    pub speed_multiplier: f64,
    pub total_frames: u32,
    pub current_frame: u32,
    pub playing: bool,
    pub loop_in: Option<u32>,
    pub loop_out: Option<u32>,
    accumulated_ns: u128,
}

impl PlaybackClock {
    /// Creates a new playback clock defaulted to 24fps (`24/1`).
    pub fn new(total_frames: u32) -> Self {
        Self {
            fps: RationalFps { num: 24, den: 1 },
            speed_multiplier: 1.0,
            total_frames: total_frames.max(1),
            current_frame: 0,
            playing: false,
            loop_in: None,
            loop_out: None,
            accumulated_ns: 0,
        }
    }

    pub fn set_fps(&mut self, fps: RationalFps) {
        if fps.num > 0 && fps.den > 0 {
            self.fps = fps;
            self.accumulated_ns = 0;
        }
    }

    pub fn set_speed_multiplier(&mut self, multiplier: f64) {
        if multiplier.is_finite() && multiplier > 0.0 {
            self.speed_multiplier = multiplier.clamp(0.05, 8.0);
            self.accumulated_ns = 0;
        }
    }

    /// Updates the cut's total playback length (end frame + 1), clamping the
    /// playhead and any active loop In/Out bounds to stay within `0..total_frames`.
    pub fn set_total_frames(&mut self, total_frames: u32) {
        self.total_frames = total_frames.max(1);
        let max_frame = self.total_frames.saturating_sub(1);
        self.current_frame = self.current_frame.min(max_frame);
        if self.loop_in.is_some() || self.loop_out.is_some() {
            self.set_loop_range(self.loop_in, self.loop_out);
        }
        self.accumulated_ns = 0;
    }

    pub fn set_loop_range(&mut self, loop_in: Option<u32>, loop_out: Option<u32>) {
        let max_frame = self.total_frames.saturating_sub(1);
        match (loop_in, loop_out) {
            (Some(a), Some(b)) => {
                let lo = a.min(b).min(max_frame);
                let hi = a.max(b).min(max_frame);
                self.loop_in = Some(lo);
                self.loop_out = Some(hi);
                if self.current_frame < lo || self.current_frame > hi {
                    self.current_frame = lo;
                }
            }
            (Some(a), None) => {
                let lo = a.min(max_frame);
                self.loop_in = Some(lo);
                self.loop_out = None;
                if self.current_frame < lo {
                    self.current_frame = lo;
                }
            }
            (None, Some(b)) => {
                let hi = b.min(max_frame);
                self.loop_in = None;
                self.loop_out = Some(hi);
                if self.current_frame > hi {
                    self.current_frame = hi;
                }
            }
            (None, None) => {
                self.loop_in = None;
                self.loop_out = None;
            }
        }
    }

    pub fn active_range(&self) -> (u32, u32) {
        let max_frame = self.total_frames.saturating_sub(1);
        let start = self.loop_in.unwrap_or(0).min(max_frame);
        let end = self.loop_out.unwrap_or(max_frame).min(max_frame).max(start);
        (start, end)
    }

    pub fn play(&mut self) {
        let (start, end) = self.active_range();
        if self.current_frame < start || self.current_frame > end {
            self.current_frame = start;
        }
        self.playing = true;
    }

    pub fn pause(&mut self) {
        self.playing = false;
        self.accumulated_ns = 0;
    }

    pub fn toggle_play(&mut self) {
        if self.playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub fn seek(&mut self, frame: u32) {
        self.current_frame = frame.min(self.total_frames.saturating_sub(1));
        self.accumulated_ns = 0;
    }

    pub fn step_forward(&mut self) -> u32 {
        let (start, end) = self.active_range();
        if self.current_frame < start || self.current_frame >= end {
            self.current_frame = start;
        } else {
            self.current_frame += 1;
        }
        self.accumulated_ns = 0;
        self.current_frame
    }

    pub fn step_backward(&mut self) -> u32 {
        let (start, end) = self.active_range();
        if self.current_frame <= start || self.current_frame > end {
            self.current_frame = end;
        } else {
            self.current_frame -= 1;
        }
        self.accumulated_ns = 0;
        self.current_frame
    }

    /// Advances playback by `delta_ns` nanoseconds using integer frame steps,
    /// wrapping strictly within the active loop range.
    pub fn advance_ns(&mut self, delta_ns: u128) -> u32 {
        if !self.playing || self.total_frames == 0 {
            return self.current_frame;
        }
        let base_dur = self.fps.frame_duration_ns();
        if base_dur == 0 {
            return self.current_frame;
        }
        let effective_dur = if (self.speed_multiplier - 1.0).abs() < f64::EPSILON {
            base_dur
        } else {
            ((base_dur as f64) / self.speed_multiplier).round().max(1.0) as u128
        };

        self.accumulated_ns = self.accumulated_ns.saturating_add(delta_ns);
        let steps = self.accumulated_ns / effective_dur;
        self.accumulated_ns %= effective_dur;

        if steps > 0 {
            let (start, end) = self.active_range();
            let span = u128::from(end - start) + 1;
            let offset = if self.current_frame < start || self.current_frame > end {
                0
            } else {
                u128::from(self.current_frame - start)
            };
            let next_offset = (offset + steps) % span;
            self.current_frame = start + next_offset as u32;
        }

        self.current_frame
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn move_mark_relocates_cel_and_expands_total_frames() {
        let mut tl = XSheetTimeline::new(24);
        let tid = TrackId(1);
        tl.set_mark(tid, 0, CellMark::Cel(CelNumber::plain(1)));
        tl.set_mark(tid, 6, CellMark::Cel(CelNumber::plain(2)));

        assert!(!tl.move_mark(tid, 6, 6));
        assert!(!tl.move_mark(tid, 3, 9));
        assert!(tl.move_mark(tid, 6, 12));

        assert_eq!(tl.tracks[&tid].marks.get(&6), None);
        assert_eq!(
            tl.tracks[&tid].marks.get(&12),
            Some(&CellMark::Cel(CelNumber::plain(2)))
        );
        assert_eq!(tl.effective_cel(tid, 11), Some(&CelNumber::plain(1)));
        assert_eq!(tl.effective_cel(tid, 12), Some(&CelNumber::plain(2)));
    }
}
