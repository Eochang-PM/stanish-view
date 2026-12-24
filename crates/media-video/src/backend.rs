#![forbid(unsafe_code)]
//! Decoder backend contract and a deterministic in-memory test backend.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use viewer_core::error::{MediaError, Result};
use viewer_core::media::{DecodedVideoFrame, RationalFps, SessionId, VideoStreamInfo};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GopRange {
    pub start_frame: u64,
    pub end_frame_exclusive: u64,
}

impl GopRange {
    pub fn len(&self) -> u64 {
        self.end_frame_exclusive.saturating_sub(self.start_frame)
    }

    pub fn is_empty(&self) -> bool {
        self.end_frame_exclusive <= self.start_frame
    }

    pub fn contains(&self, frame_index: u64) -> bool {
        frame_index >= self.start_frame && frame_index < self.end_frame_exclusive
    }
}

pub trait VideoDecodeBackend: Send + Sync {
    fn backend_id(&self) -> &str;
    fn supported_extensions(&self) -> &[String];
    fn can_handle_magic(&self, magic_bytes: &[u8]) -> bool;
    fn probe(&self, path: &Path) -> Result<VideoStreamInfo>;
    fn frame_pts_table(&self, path: &Path) -> Result<Vec<u64>>;
    fn gop_range_for(&self, path: &Path, frame_index: u64) -> Result<GopRange>;
    fn decode_frame_range(
        &self,
        session: SessionId,
        path: &Path,
        range: GopRange,
    ) -> Result<Vec<DecodedVideoFrame>>;
}

/// Recognizes the container signatures supported by Batch 6A.
pub fn is_video_magic(magic_bytes: &[u8]) -> bool {
    let iso_bmff = magic_bytes.len() >= 8 && &magic_bytes[4..8] == b"ftyp";
    let matroska = magic_bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]);
    let avi =
        magic_bytes.len() >= 12 && &magic_bytes[0..4] == b"RIFF" && &magic_bytes[8..12] == b"AVI ";
    iso_bmff || matroska || avi
}

/// A deterministic backend used by unit tests without FFmpeg DLLs.
#[derive(Debug, Clone)]
pub struct SyntheticVideoBackend {
    pub width: u32,
    pub height: u32,
    pub fps: RationalFps,
    pub total_frames: u64,
    pub gop_size: u64,
    pub vfr_pts_ns: Option<Vec<u64>>,
    pub decode_calls: Arc<AtomicUsize>,
    pub artificial_delay: Duration,
    extensions: Vec<String>,
}

impl SyntheticVideoBackend {
    pub fn new(
        width: u32,
        height: u32,
        fps: RationalFps,
        total_frames: u64,
        gop_size: u64,
    ) -> Self {
        Self {
            width,
            height,
            fps,
            total_frames,
            gop_size: gop_size.max(1),
            vfr_pts_ns: None,
            decode_calls: Arc::new(AtomicUsize::new(0)),
            artificial_delay: Duration::ZERO,
            extensions: crate::VIDEO_EXTENSIONS
                .iter()
                .map(|extension| (*extension).to_string())
                .collect(),
        }
    }

    /// Constructor for tests that need VFR timestamps and a delay.
    pub fn new_with_options(
        width: u32,
        height: u32,
        fps: RationalFps,
        total_frames: u64,
        gop_size: u64,
        vfr_pts_ns: Option<Vec<u64>>,
        artificial_delay: Duration,
    ) -> Self {
        Self {
            vfr_pts_ns,
            artificial_delay,
            ..Self::new(width, height, fps, total_frames, gop_size)
        }
    }

    pub fn with_vfr_pts_ns(mut self, pts_ns: Option<Vec<u64>>) -> Self {
        self.vfr_pts_ns = pts_ns;
        self
    }

    pub fn with_vfr_pts(self, pts_ns: Vec<u64>) -> Self {
        self.with_vfr_pts_ns(Some(pts_ns))
    }

    pub fn with_artificial_delay(mut self, delay: Duration) -> Self {
        self.artificial_delay = delay;
        self
    }

    pub fn with_decode_calls(mut self, decode_calls: Arc<AtomicUsize>) -> Self {
        self.decode_calls = decode_calls;
        self
    }

    pub fn decode_calls(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.decode_calls)
    }

    fn validate_dimensions(&self) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            return Err(MediaError::Decoder(
                "synthetic video dimensions must be greater than zero".into(),
            ));
        }
        Ok(())
    }

    fn validate_vfr_len(&self) -> Result<()> {
        if let Some(pts) = &self.vfr_pts_ns {
            if pts.len() as u64 != self.total_frames {
                return Err(MediaError::Decoder(
                    "synthetic VFR PTS table length does not match total_frames".into(),
                ));
            }
        }
        Ok(())
    }

    fn pts_for_frame(&self, frame_index: u64) -> Result<u64> {
        if frame_index >= self.total_frames {
            return Err(MediaError::Decoder(format!(
                "synthetic frame index {frame_index} is outside 0..{} ",
                self.total_frames
            )));
        }
        if let Some(pts) = &self.vfr_pts_ns {
            let index = usize::try_from(frame_index).map_err(|_| {
                MediaError::Decoder("synthetic frame index does not fit usize".into())
            })?;
            return pts
                .get(index)
                .copied()
                .ok_or_else(|| MediaError::Decoder("synthetic VFR PTS table is too short".into()));
        }
        self.pts_for_position(frame_index)
    }

    fn pts_for_position(&self, position: u64) -> Result<u64> {
        if self.fps.num == 0 || self.fps.den == 0 {
            return Err(MediaError::Decoder(
                "synthetic rational fps must have nonzero numerator and denominator".into(),
            ));
        }
        // Compute each timestamp from the exact rational, rather than
        // multiplying a truncated per-frame duration. This preserves
        // timestamps such as 2 / 24 s = 83,333,333 ns.
        let pts = (position as u128)
            .saturating_mul(1_000_000_000)
            .saturating_mul(self.fps.den as u128)
            / self.fps.num as u128;
        Ok(u64::try_from(pts).unwrap_or(u64::MAX))
    }

    fn rgba_len(&self) -> Result<usize> {
        (self.width as usize)
            .checked_mul(self.height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| MediaError::Decoder("synthetic RGBA length overflow".into()))
    }

    fn make_frame(&self, session: SessionId, frame_index: u64) -> Result<DecodedVideoFrame> {
        self.validate_dimensions()?;
        let pts_ns = self.pts_for_frame(frame_index)?;
        let mut rgba8 = vec![0u8; self.rgba_len()?];
        if let Some(pixel) = rgba8.get_mut(..4) {
            pixel[0] = frame_index as u8;
            pixel[1] = (frame_index >> 8) as u8;
            pixel[2] = (frame_index >> 16) as u8;
            pixel[3] = 255;
        }
        DecodedVideoFrame::new(session, frame_index, pts_ns, self.width, self.height, rgba8)
            .map_err(|error| MediaError::Decoder(error.to_string()))
    }
}

impl VideoDecodeBackend for SyntheticVideoBackend {
    fn backend_id(&self) -> &str {
        "synthetic"
    }

    fn supported_extensions(&self) -> &[String] {
        &self.extensions
    }

    fn can_handle_magic(&self, magic_bytes: &[u8]) -> bool {
        is_video_magic(magic_bytes)
    }

    fn probe(&self, _path: &Path) -> Result<VideoStreamInfo> {
        self.validate_dimensions()?;
        self.validate_vfr_len()?;
        let duration_ns = if let Some(pts) = &self.vfr_pts_ns {
            pts.last()
                .copied()
                .unwrap_or(0)
                .saturating_add(u64::try_from(self.fps.frame_duration_ns()).unwrap_or(u64::MAX))
        } else {
            self.pts_for_position(self.total_frames)?
        };
        VideoStreamInfo::new(
            self.width,
            self.height,
            self.fps,
            Some(self.total_frames),
            Some(duration_ns),
            "rgba8",
        )
        .map_err(|error| MediaError::Decoder(error.to_string()))
    }

    fn frame_pts_table(&self, _path: &Path) -> Result<Vec<u64>> {
        self.validate_vfr_len()?;
        if let Some(pts) = &self.vfr_pts_ns {
            return Ok(pts.clone());
        }
        let len = usize::try_from(self.total_frames)
            .map_err(|_| MediaError::Decoder("synthetic frame count does not fit usize".into()))?;
        let mut table = Vec::new();
        table
            .try_reserve_exact(len)
            .map_err(|_| MediaError::Decoder("synthetic PTS table allocation failed".into()))?;
        for frame_index in 0..self.total_frames {
            table.push(self.pts_for_frame(frame_index)?);
        }
        Ok(table)
    }

    fn gop_range_for(&self, _path: &Path, frame_index: u64) -> Result<GopRange> {
        if frame_index >= self.total_frames {
            return Err(MediaError::Decoder(format!(
                "synthetic frame index {frame_index} is outside the stream"
            )));
        }
        let gop_size = self.gop_size.max(1);
        let start_frame = (frame_index / gop_size) * gop_size;
        let end_frame_exclusive = start_frame.saturating_add(gop_size).min(self.total_frames);
        Ok(GopRange {
            start_frame,
            end_frame_exclusive,
        })
    }

    fn decode_frame_range(
        &self,
        session: SessionId,
        _path: &Path,
        range: GopRange,
    ) -> Result<Vec<DecodedVideoFrame>> {
        self.validate_dimensions()?;
        self.validate_vfr_len()?;
        if range.is_empty() || range.end_frame_exclusive > self.total_frames {
            return Err(MediaError::Decoder("invalid synthetic GOP range".into()));
        }
        self.decode_calls.fetch_add(1, Ordering::SeqCst);
        if !self.artificial_delay.is_zero() {
            std::thread::sleep(self.artificial_delay);
        }
        let len = usize::try_from(range.len())
            .map_err(|_| MediaError::Decoder("synthetic GOP length does not fit usize".into()))?;
        let mut frames = Vec::new();
        frames
            .try_reserve_exact(len)
            .map_err(|_| MediaError::Decoder("synthetic frame allocation failed".into()))?;
        for frame_index in range.start_frame..range.end_frame_exclusive {
            frames.push(self.make_frame(session, frame_index)?);
        }
        Ok(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fps() -> RationalFps {
        RationalFps { num: 24, den: 1 }
    }

    fn backend() -> SyntheticVideoBackend {
        SyntheticVideoBackend::new(2, 2, fps(), 10, 4)
    }

    #[test]
    fn magic_detection_covers_supported_containers_and_rejects_short_input() {
        assert!(is_video_magic(b"\x00\x00\x00\x18ftypmp42"));
        assert!(is_video_magic(&[0x1A, 0x45, 0xDF, 0xA3, 0x00]));
        assert!(is_video_magic(b"RIFF\x00\x00\x00\x00AVI "));
        assert!(!is_video_magic(b"not a video"));
        assert!(!is_video_magic(&[0x1A, 0x45]));
    }

    #[test]
    fn gop_range_len_and_contains_use_exclusive_end() {
        let range = GopRange {
            start_frame: 4,
            end_frame_exclusive: 8,
        };
        assert_eq!(range.len(), 4);
        assert!(range.contains(4));
        assert!(range.contains(7));
        assert!(!range.contains(8));
        assert!(!range.contains(3));
    }

    #[test]
    fn synthetic_probe_and_constant_rate_pts_are_deterministic() {
        let backend = backend();
        let info = backend.probe(Path::new("synthetic.mp4")).unwrap();
        assert_eq!((info.width, info.height), (2, 2));
        assert_eq!(info.total_frames, Some(10));
        let pts = backend.frame_pts_table(Path::new("synthetic.mp4")).unwrap();
        assert_eq!(pts.len(), 10);
        assert_eq!(pts[0], 0);
        assert_eq!(pts[1], 41_666_666);
        assert_eq!(pts[2], 83_333_333);
    }

    #[test]
    fn synthetic_vfr_table_is_preserved() {
        let backend = backend().with_vfr_pts(vec![0, 10, 30, 60, 100, 150, 210, 280, 360, 450]);
        assert_eq!(
            backend.frame_pts_table(Path::new("vfr.mkv")).unwrap(),
            vec![0, 10, 30, 60, 100, 150, 210, 280, 360, 450]
        );
        let info = backend.probe(Path::new("vfr.mkv")).unwrap();
        assert_eq!(info.duration_ns, Some(450 + 41_666_666));
    }

    #[test]
    fn synthetic_decode_embeds_integer_frame_index_and_counts_calls() {
        let backend = backend();
        let calls = backend.decode_calls();
        let range = backend
            .gop_range_for(Path::new("synthetic.mp4"), 5)
            .unwrap();
        assert_eq!(
            range,
            GopRange {
                start_frame: 4,
                end_frame_exclusive: 8
            }
        );
        let frames = backend
            .decode_frame_range(SessionId::new(7), Path::new("synthetic.mp4"), range)
            .unwrap();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[0].session_id, SessionId::new(7));
        assert_eq!(frames[0].rgba8[..4], [4, 0, 0, 255]);
        assert_eq!(frames[1].rgba8[..4], [5, 0, 0, 255]);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn synthetic_rejects_invalid_ranges_and_vfr_lengths() {
        let backend = backend();
        assert!(backend
            .decode_frame_range(
                SessionId::new(1),
                Path::new("x"),
                GopRange {
                    start_frame: 2,
                    end_frame_exclusive: 2
                }
            )
            .is_err());
        assert!(backend
            .decode_frame_range(
                SessionId::new(1),
                Path::new("x"),
                GopRange {
                    start_frame: 8,
                    end_frame_exclusive: 11
                }
            )
            .is_err());
        assert!(backend.gop_range_for(Path::new("x"), 10).is_err());
        let invalid = backend.with_vfr_pts(vec![0, 1]);
        assert!(invalid.frame_pts_table(Path::new("x")).is_err());
    }

    #[test]
    fn zero_gop_size_is_clamped_to_one() {
        let backend = SyntheticVideoBackend::new(1, 1, fps(), 3, 0);
        assert_eq!(backend.gop_size, 1);
        assert_eq!(
            backend
                .gop_range_for(Path::new("x"), 2)
                .unwrap()
                .start_frame,
            2
        );
    }
}
