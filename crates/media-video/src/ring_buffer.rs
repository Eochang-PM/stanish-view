#![forbid(unsafe_code)]
//! Bounded, ordered GOP frame cache.

use std::collections::VecDeque;
use std::sync::Arc;

use viewer_core::config::HardwareProfilePref;
use viewer_core::media::DecodedVideoFrame;

pub const DEFAULT_PREFETCH_MARGIN_FRAMES: usize = 20;
const MIB: usize = 1024 * 1024;

/// Resolves the configured ring-buffer budget in bytes.
///
/// Tuned for lean studio RAM (~150-250 MB total at 1080p NV12) while keeping
/// enough lookahead and keep-behind frames for smooth playback and instant
/// frame-by-frame stepping.
pub fn resolve_budget_bytes(profile: HardwareProfilePref, override_mb: Option<usize>) -> usize {
    if let Some(megabytes) = override_mb {
        return megabytes.clamp(8, 4096) * MIB;
    }
    profile.tuning().video_ring_budget_mb * MIB
}

/// An ascending frame-index cache with byte-budget eviction.
pub struct GopRingBuffer {
    frames: VecDeque<Arc<DecodedVideoFrame>>,
    bytes_used: usize,
    max_bytes: usize,
}

impl GopRingBuffer {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            bytes_used: 0,
            max_bytes: max_bytes.max(1),
        }
    }

    pub fn from_config(profile: HardwareProfilePref, override_mb: Option<usize>) -> Self {
        Self::new(resolve_budget_bytes(profile, override_mb))
    }

    fn frame_bytes(frame: &DecodedVideoFrame) -> usize {
        frame.byte_len()
    }

    fn continuous_len(&self) -> Option<u64> {
        let first = self.first_frame_index()?;
        let last = self.last_frame_index()?;
        let distance = last.checked_sub(first)?;
        let len = distance.checked_add(1)?;
        (len == self.frames.len() as u64).then_some(len)
    }

    /// Returns the position of an existing frame without a linear scan.
    fn find_index(&self, frame_index: u64) -> Option<usize> {
        let first = self.first_frame_index()?;
        if frame_index < first {
            return None;
        }
        if self.continuous_len().is_some() {
            let offset = frame_index.checked_sub(first)?;
            let index = usize::try_from(offset).ok()?;
            return (index < self.frames.len()).then_some(index);
        }
        let last = self.last_frame_index()?;
        if frame_index > last {
            return None;
        }
        let mut low = 0;
        let mut high = self.frames.len();
        while low < high {
            let middle = low + (high - low) / 2;
            let candidate = self.frames[middle].frame_index;
            if candidate < frame_index {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        (low < self.frames.len() && self.frames[low].frame_index == frame_index).then_some(low)
    }

    fn lower_bound(&self, frame_index: u64) -> usize {
        let mut low = 0;
        let mut high = self.frames.len();
        while low < high {
            let middle = low + (high - low) / 2;
            if self.frames[middle].frame_index < frame_index {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low
    }

    /// Inserts or replaces a frame while preserving strict index order.
    pub fn insert(&mut self, frame: Arc<DecodedVideoFrame>, anchor_frame: Option<u64>) {
        let new_bytes = Self::frame_bytes(&frame);
        if let Some(index) = self.find_index(frame.frame_index) {
            let old_bytes = Self::frame_bytes(&self.frames[index]);
            self.bytes_used = self.bytes_used.saturating_sub(old_bytes);
            self.frames[index] = frame;
            self.bytes_used = self.bytes_used.saturating_add(new_bytes);
        } else if self
            .frames
            .back()
            .is_none_or(|last| last.frame_index < frame.frame_index)
        {
            self.frames.push_back(frame);
            self.bytes_used = self.bytes_used.saturating_add(new_bytes);
        } else if self
            .frames
            .front()
            .is_none_or(|first| first.frame_index > frame.frame_index)
        {
            self.frames.push_front(frame);
            self.bytes_used = self.bytes_used.saturating_add(new_bytes);
        } else {
            let index = self.lower_bound(frame.frame_index);
            self.frames.insert(index, frame);
            self.bytes_used = self.bytes_used.saturating_add(new_bytes);
        }
        self.evict_over_budget(anchor_frame);
    }

    fn evict_over_budget(&mut self, anchor_frame: Option<u64>) {
        while self.bytes_used > self.max_bytes && self.frames.len() > 2 {
            let remove_front = if let (Some(anchor), Some(first), Some(last)) = (
                anchor_frame,
                self.first_frame_index(),
                self.last_frame_index(),
            ) {
                anchor.abs_diff(first) >= anchor.abs_diff(last)
            } else {
                false
            };
            let removed = if remove_front {
                self.frames.pop_front()
            } else {
                self.frames.pop_back()
            };
            if let Some(frame) = removed {
                self.bytes_used = self.bytes_used.saturating_sub(Self::frame_bytes(&frame));
            } else {
                break;
            }
        }
    }

    pub fn get(&self, frame_index: u64) -> Option<Arc<DecodedVideoFrame>> {
        self.find_index(frame_index)
            .map(|index| Arc::clone(&self.frames[index]))
    }

    pub fn contains(&self, frame_index: u64) -> bool {
        self.find_index(frame_index).is_some()
    }

    pub fn first_frame_index(&self) -> Option<u64> {
        self.frames.front().map(|frame| frame.frame_index)
    }

    pub fn last_frame_index(&self) -> Option<u64> {
        self.frames.back().map(|frame| frame.frame_index)
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn bytes_used(&self) -> usize {
        self.bytes_used
    }

    pub fn max_bytes(&self) -> usize {
        self.max_bytes
    }

    pub fn clear(&mut self) {
        self.frames.clear();
        self.frames.shrink_to_fit();
        self.bytes_used = 0;
    }

    /// Updates the byte budget and immediately evicts frames farthest from
    /// `anchor_frame` to honor the new limit (useful when multiple videos
    /// share memory in dual-video AB comparison).
    pub fn set_max_bytes(&mut self, max_bytes: usize, anchor_frame: Option<u64>) {
        self.max_bytes = max_bytes.max(1);
        self.evict_over_budget(anchor_frame);
        self.frames.shrink_to_fit();
    }

    /// Trims cached frames outside `[anchor - keep_behind ..= anchor + keep_ahead]`
    /// to reclaim memory while paused/idle without sacrificing instant +/-1
    /// frame stepping. Returns the number of evicted frames.
    pub fn trim_to_window(&mut self, anchor: u64, keep_behind: u64, keep_ahead: u64) -> usize {
        let min_keep = anchor.saturating_sub(keep_behind);
        let max_keep = anchor.saturating_add(keep_ahead);
        let before = self.frames.len();
        self.frames
            .retain(|frame| frame.frame_index >= min_keep && frame.frame_index <= max_keep);
        let removed = before.saturating_sub(self.frames.len());
        if removed > 0 {
            self.bytes_used = self.frames.iter().map(|f| Self::frame_bytes(f)).sum();
            self.frames.shrink_to_fit();
        }
        removed
    }

    pub fn needs_prev_gop_prefetch(&self, current_frame: u64, margin_frames: usize) -> bool {
        if current_frame == 0 {
            return false;
        }
        let Some(first) = self.first_frame_index() else {
            return true;
        };
        if first == 0 {
            return false;
        }
        current_frame.saturating_sub(first) < margin_frames as u64
    }

    pub fn needs_forward_prefetch(
        &self,
        current_frame: u64,
        margin_frames: usize,
        total_frames: Option<u64>,
    ) -> bool {
        let Some(last) = self.last_frame_index() else {
            return true;
        };
        if total_frames.is_some_and(|total| last.saturating_add(1) >= total) {
            return false;
        }
        last.saturating_sub(current_frame) < margin_frames as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use viewer_core::media::SessionId;

    fn frame(frame_index: u64, value: u8) -> Arc<DecodedVideoFrame> {
        Arc::new(
            DecodedVideoFrame::new(
                SessionId::new(1),
                frame_index,
                frame_index * 1_000_000,
                1,
                1,
                vec![value; 4],
            )
            .unwrap(),
        )
    }

    #[test]
    fn budget_defaults_and_override_clamping() {
        assert_eq!(
            resolve_budget_bytes(HardwareProfilePref::Safe, None),
            24 * MIB
        );
        assert_eq!(
            resolve_budget_bytes(HardwareProfilePref::Eco, None),
            36 * MIB
        );
        assert_eq!(
            resolve_budget_bytes(HardwareProfilePref::Auto, None),
            48 * MIB
        );
        assert_eq!(
            resolve_budget_bytes(HardwareProfilePref::Performance, None),
            96 * MIB
        );
        assert_eq!(
            resolve_budget_bytes(HardwareProfilePref::Auto, Some(0)),
            8 * MIB
        );
        assert_eq!(
            resolve_budget_bytes(HardwareProfilePref::Auto, Some(8192)),
            4096 * MIB
        );
        assert_eq!(GopRingBuffer::new(0).max_bytes(), 1);
    }

    #[test]
    fn insert_keeps_strict_order_and_replaces_duplicates() {
        let mut cache = GopRingBuffer::new(1024);
        cache.insert(frame(2, 2), None);
        cache.insert(frame(0, 0), None);
        cache.insert(frame(1, 1), None);
        assert_eq!(cache.first_frame_index(), Some(0));
        assert_eq!(cache.last_frame_index(), Some(2));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.bytes_used(), 12);
        cache.insert(frame(1, 9), Some(1));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.bytes_used(), 12);
        assert_eq!(cache.get(1).unwrap().rgba8, vec![9; 4]);
    }

    #[test]
    fn sparse_lookup_uses_binary_search_and_missing_indices_are_none() {
        let mut cache = GopRingBuffer::new(1024);
        for index in [10, 20, 30, 40] {
            cache.insert(frame(index, index as u8), None);
        }
        assert!(cache.contains(20));
        assert!(cache.contains(40));
        assert!(!cache.contains(21));
        assert!(!cache.contains(9));
        assert!(!cache.contains(41));
        assert_eq!(cache.get(30).unwrap().frame_index, 30);
    }

    #[test]
    fn eviction_prefers_frame_farther_from_anchor() {
        let mut cache = GopRingBuffer::new(12);
        for index in 0..4 {
            cache.insert(frame(index, index as u8), Some(1));
        }
        assert_eq!(cache.len(), 3);
        assert!(cache.contains(0));
        assert!(cache.contains(1));
        assert!(cache.contains(2));
        assert!(!cache.contains(3));
        assert_eq!(cache.bytes_used(), 12);
    }

    #[test]
    fn equal_anchor_distance_evicts_front() {
        let mut cache = GopRingBuffer::new(8);
        cache.insert(frame(0, 0), Some(1));
        cache.insert(frame(1, 1), Some(1));
        cache.insert(frame(2, 2), Some(1));
        assert!(!cache.contains(0));
        assert!(cache.contains(1));
        assert!(cache.contains(2));
    }

    #[test]
    fn clear_resets_frames_and_accounting() {
        let mut cache = GopRingBuffer::new(1024);
        cache.insert(frame(0, 0), None);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.bytes_used(), 0);
        assert_eq!(cache.first_frame_index(), None);
    }

    #[test]
    fn previous_gop_prefetch_boundaries() {
        let mut cache = GopRingBuffer::new(1024);
        assert!(cache.needs_prev_gop_prefetch(5, 20));
        assert!(!cache.needs_prev_gop_prefetch(0, 20));
        cache.insert(frame(10, 10), None);
        assert!(cache.needs_prev_gop_prefetch(10, 20));
        assert!(!cache.needs_prev_gop_prefetch(30, 20));
        cache.insert(frame(0, 0), None);
        assert!(!cache.needs_prev_gop_prefetch(10, 20));
    }

    #[test]
    fn forward_prefetch_respects_margin_and_end() {
        let mut cache = GopRingBuffer::new(1024);
        assert!(cache.needs_forward_prefetch(0, 20, Some(100)));
        cache.insert(frame(50, 50), None);
        assert!(cache.needs_forward_prefetch(50, 20, Some(100)));
        assert!(!cache.needs_forward_prefetch(50, 20, Some(51)));
        assert!(!cache.needs_forward_prefetch(50, 20, Some(50)));
    }

    #[test]
    fn trim_to_window_and_set_max_bytes_reclaim_distant_frames() {
        let mut cache = GopRingBuffer::new(1024);
        for index in 0..10 {
            cache.insert(frame(index, index as u8), Some(5));
        }
        assert_eq!(cache.len(), 10);
        assert_eq!(cache.bytes_used(), 40);

        let removed = cache.trim_to_window(5, 2, 2);
        assert_eq!(removed, 5);
        assert_eq!(cache.len(), 5);
        assert_eq!(cache.first_frame_index(), Some(3));
        assert_eq!(cache.last_frame_index(), Some(7));
        assert_eq!(cache.bytes_used(), 20);

        cache.set_max_bytes(12, Some(5));
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.bytes_used(), 12);
        assert!(cache.contains(5));
    }
}
