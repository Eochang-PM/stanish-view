//! Media primitives: rational frame rates, timecodes, sessions, pixel
//! buffers, decoded frames, and stream metadata.

use std::fmt;

use crate::error::{MediaError, Result};

/// Base frame rate used by the free timecode formatter and by
/// [`TimecodeFormat::AnimeSheet24`] when rendering timecode strings.
pub const TIMECODE_BASE_FPS: u64 = 24;

/// Frame rate as an exact rational number (`num / den`).
///
/// Fields are intentionally public so decoded streams can be described
/// literally; [`RationalFps::new`] validates the pair, while
/// [`RationalFps::frame_duration_ns`] stays zero-safe even for manually
/// constructed invalid values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RationalFps {
    pub num: u32,
    pub den: u32,
}

impl RationalFps {
    /// Creates a validated frame rate; both components must be > 0.
    pub fn new(num: u32, den: u32) -> Result<Self> {
        if num == 0 {
            return Err(MediaError::Config(
                "RationalFps: numerator must be greater than 0".into(),
            ));
        }
        if den == 0 {
            return Err(MediaError::Config(
                "RationalFps: denominator must be greater than 0".into(),
            ));
        }
        Ok(Self { num, den })
    }

    /// Frame rate as `f64`. A zero denominator yields `+inf` / `NaN`
    /// per IEEE-754 rules instead of panicking.
    pub fn as_f64(&self) -> f64 {
        self.num as f64 / self.den as f64
    }

    /// Exact per-frame duration in nanoseconds, computed with `u128`
    /// intermediate arithmetic so `24000/1001` truncates correctly.
    /// Zero-safe: returns `0` when either component is zero instead of
    /// dividing by zero.
    pub fn frame_duration_ns(&self) -> u128 {
        if self.num == 0 || self.den == 0 {
            return 0;
        }
        (1_000_000_000u128 * u128::from(self.den)) / u128::from(self.num)
    }

    /// Renders a frame index using this rational frame-rate context.
    /// SMPTE uses the rounded nominal integer FPS; invalid or zero-rounded
    /// rates fall back to 24 FPS. [`TimecodeFormat::AnimeSheet24`] remains
    /// fixed at 24 FPS.
    pub fn format_timecode(&self, frame_index: u64, mode: TimecodeFormat) -> String {
        match mode {
            TimecodeFormat::Smpte => {
                let fps = if self.num == 0 || self.den == 0 {
                    TIMECODE_BASE_FPS
                } else {
                    let rounded = (u128::from(self.num) * 2 + u128::from(self.den))
                        / (2 * u128::from(self.den));
                    if rounded == 0 {
                        TIMECODE_BASE_FPS
                    } else {
                        rounded as u64
                    }
                };
                format_smpte_timecode(frame_index, fps)
            }
            _ => format_timecode(frame_index, mode),
        }
    }
}

impl fmt::Display for RationalFps {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.num, self.den)
    }
}

/// Timecode rendering modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TimecodeFormat {
    /// `HH:MM:SS:FF`; [`RationalFps::format_timecode`] uses the nominal
    /// integer FPS, while the free formatter uses [`TIMECODE_BASE_FPS`].
    Smpte,
    /// `Frame #00048`, optionally with a total: `Frame #00048 / 00144`.
    /// Both numbers are zero-padded to five digits.
    FrameNumber { total_frames: Option<u64> },
    /// Independent 24 fps sheet counter `SS+FF` (e.g. frame 62 → `02+14`).
    AnimeSheet24,
}

fn format_smpte_timecode(frame_index: u64, fps: u64) -> String {
    let total_seconds = frame_index / fps;
    let ff = frame_index % fps;
    let hh = total_seconds / 3600;
    let mm = (total_seconds / 60) % 60;
    let ss = total_seconds % 60;
    format!("{hh:02}:{mm:02}:{ss:02}:{ff:02}")
}

/// Renders `frame_index` under `mode` using the free-form 24 FPS default.
pub fn format_timecode(frame_index: u64, mode: TimecodeFormat) -> String {
    match mode {
        TimecodeFormat::Smpte => format_smpte_timecode(frame_index, TIMECODE_BASE_FPS),
        TimecodeFormat::FrameNumber { total_frames } => match total_frames {
            Some(total) => format!("Frame #{frame_index:05} / {total:05}"),
            None => format!("Frame #{frame_index:05}"),
        },
        TimecodeFormat::AnimeSheet24 => {
            let ss = frame_index / TIMECODE_BASE_FPS;
            let ff = frame_index % TIMECODE_BASE_FPS;
            format!("{ss:02}+{ff:02}")
        }
    }
}

/// Generation guard for async load/decode results (AGENTS.md invariant 7).
/// Stale generations are discarded by the UI layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct SessionId(pub u64);

impl SessionId {
    pub fn new(value: u64) -> Self {
        Self(value)
    }

    pub fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "session-{}", self.0)
    }
}

/// Raw RGBA8 pixel buffer with validated dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PixelBuffer {
    pub width: u32,
    pub height: u32,
    pub rgba8: Vec<u8>,
}

impl PixelBuffer {
    /// Creates a buffer, rejecting zero dimensions and any payload whose
    /// length does not match `width * height * 4`.
    pub fn new(width: u32, height: u32, rgba8: Vec<u8>) -> Result<Self> {
        validate_dimensions(width, height)?;
        let expected = pixel_byte_len(width, height)?;
        if rgba8.len() != expected {
            return Err(MediaError::Config(format!(
                "PixelBuffer: expected {expected} bytes for {width}x{height} RGBA8, got {}",
                rgba8.len()
            )));
        }
        Ok(Self {
            width,
            height,
            rgba8,
        })
    }

    pub fn byte_len(&self) -> usize {
        self.rgba8.len()
    }
}

/// Pixel payload encoding carried by a [`DecodedVideoFrame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VideoFrameFormat {
    /// Interleaved 8-bit RGBA (4 bytes/pixel).
    #[default]
    Rgba8,
    /// Semi-planar 4:2:0 YUV (`Y` plane `W*H` bytes followed immediately by
    /// interleaved `UV` plane `W*(H/2)` bytes; 1.5 bytes/pixel for even
    /// dimensions).
    Nv12,
    /// Semi-planar 10-bit 4:2:0 YUV (`P010LE`: upper 10 bits in little-endian
    /// `u16`; `Y` plane `W*H*2` bytes followed immediately by interleaved `UV`
    /// plane `W*(H/2)*2` bytes; 3 bytes/pixel for even dimensions).
    P010,
}

/// One decoded video frame tagged with its session generation and
/// presentation timestamp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedVideoFrame {
    pub session_id: SessionId,
    pub frame_index: u64,
    pub pts_ns: u64,
    pub width: u32,
    pub height: u32,
    pub format: VideoFrameFormat,
    /// Raw pixel payload (`RGBA8` when `format == VideoFrameFormat::Rgba8`,
    /// packed 8-bit `Y` + `UV` planes when `format == VideoFrameFormat::Nv12`,
    /// or packed 16-bit `P010LE` `Y` + `UV` planes when
    /// `format == VideoFrameFormat::P010`).
    pub rgba8: Vec<u8>,
    /// Optional per-frame HDR10+ (SMPTE ST 2094-40) dynamic scene peak luminance
    /// stored in tenths of a nit (`10_000` = `1000.0 cd/m²`) so `DecodedVideoFrame`
    /// retains `Eq`. `None` for non-HDR10+ streams.
    pub hdr10_plus_peak_nits_tenths: Option<u32>,
}

impl DecodedVideoFrame {
    /// Creates an RGBA8 frame, validating dimensions and payload length
    /// exactly like [`PixelBuffer::new`].
    pub fn new(
        session_id: SessionId,
        frame_index: u64,
        pts_ns: u64,
        width: u32,
        height: u32,
        rgba8: Vec<u8>,
    ) -> Result<Self> {
        validate_dimensions(width, height)?;
        let expected = pixel_byte_len(width, height)?;
        if rgba8.len() != expected {
            return Err(MediaError::Decoder(format!(
                "DecodedVideoFrame: expected {expected} bytes for {width}x{height} RGBA8, got {}",
                rgba8.len()
            )));
        }
        Ok(Self {
            session_id,
            frame_index,
            pts_ns,
            width,
            height,
            format: VideoFrameFormat::Rgba8,
            rgba8,
            hdr10_plus_peak_nits_tenths: None,
        })
    }

    /// Creates a semi-planar NV12 frame (`1.5 bytes/pixel`), requiring even
    /// non-zero dimensions and a payload of `width * height * 3 / 2` bytes.
    pub fn new_nv12(
        session_id: SessionId,
        frame_index: u64,
        pts_ns: u64,
        width: u32,
        height: u32,
        nv12: Vec<u8>,
    ) -> Result<Self> {
        validate_dimensions(width, height)?;
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(MediaError::Decoder(format!(
                "DecodedVideoFrame: NV12 requires even dimensions (got {width}x{height})"
            )));
        }
        let expected = nv12_byte_len(width, height)?;
        if nv12.len() != expected {
            return Err(MediaError::Decoder(format!(
                "DecodedVideoFrame: expected {expected} bytes for {width}x{height} NV12, got {}",
                nv12.len()
            )));
        }
        Ok(Self {
            session_id,
            frame_index,
            pts_ns,
            width,
            height,
            format: VideoFrameFormat::Nv12,
            rgba8: nv12,
            hdr10_plus_peak_nits_tenths: None,
        })
    }

    /// Creates a semi-planar 10-bit P010LE frame (`3 bytes/pixel`), requiring
    /// even non-zero dimensions and a payload of `width * height * 3` bytes.
    pub fn new_p010(
        session_id: SessionId,
        frame_index: u64,
        pts_ns: u64,
        width: u32,
        height: u32,
        p010: Vec<u8>,
    ) -> Result<Self> {
        validate_dimensions(width, height)?;
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(MediaError::Decoder(format!(
                "DecodedVideoFrame: P010 requires even dimensions (got {width}x{height})"
            )));
        }
        let expected = p010_byte_len(width, height)?;
        if p010.len() != expected {
            return Err(MediaError::Decoder(format!(
                "DecodedVideoFrame: expected {expected} bytes for {width}x{height} P010, got {}",
                p010.len()
            )));
        }
        Ok(Self {
            session_id,
            frame_index,
            pts_ns,
            width,
            height,
            format: VideoFrameFormat::P010,
            rgba8: p010,
            hdr10_plus_peak_nits_tenths: None,
        })
    }

    /// Attaches an optional HDR10+ per-frame dynamic scene peak luminance in nits.
    pub fn with_hdr10_plus_peak_nits(mut self, peak_nits: Option<f32>) -> Self {
        self.hdr10_plus_peak_nits_tenths = peak_nits
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| (v.clamp(1.0, 10_000.0) * 10.0).round() as u32);
        self
    }

    /// Returns the per-frame HDR10+ dynamic scene peak luminance in nits, if present.
    pub fn hdr10_plus_peak_nits(&self) -> Option<f32> {
        self.hdr10_plus_peak_nits_tenths
            .filter(|&v| v > 0)
            .map(|v| v as f32 / 10.0)
    }

    /// Exact byte length of the frame payload regardless of pixel format.
    pub fn byte_len(&self) -> usize {
        self.rgba8.len()
    }

    /// Returns `true` when this frame carries semi-planar YUV (`Nv12` or `P010`)
    /// suitable for direct GPU shader rendering.
    pub fn is_yuv_planar(&self) -> bool {
        matches!(self.format, VideoFrameFormat::Nv12 | VideoFrameFormat::P010)
    }

    /// Returns the `(y_plane, uv_plane)` slices when this frame is NV12.
    pub fn nv12_planes(&self) -> Option<(&[u8], &[u8])> {
        if self.format != VideoFrameFormat::Nv12 {
            return None;
        }
        let y_len = (self.width as usize).checked_mul(self.height as usize)?;
        if y_len > self.rgba8.len() {
            return None;
        }
        Some(self.rgba8.split_at(y_len))
    }

    /// Returns the `(y_plane, uv_plane)` byte slices when this frame is P010LE.
    pub fn p010_planes(&self) -> Option<(&[u8], &[u8])> {
        if self.format != VideoFrameFormat::P010 {
            return None;
        }
        let y_len = (self.width as usize)
            .checked_mul(self.height as usize)?
            .checked_mul(2)?;
        if y_len > self.rgba8.len() {
            return None;
        }
        Some(self.rgba8.split_at(y_len))
    }
}

/// Computes the exact byte length of a packed NV12 frame for even dimensions.
pub fn nv12_byte_len(width: u32, height: u32) -> Result<usize> {
    validate_dimensions(width, height)?;
    if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(MediaError::Config(format!(
            "NV12 requires even dimensions (got {width}x{height})"
        )));
    }
    let y_bytes = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| {
            MediaError::Config(format!(
                "pixel dimensions {width}x{height} overflow the NV12 Y-plane size"
            ))
        })?;
    let uv_bytes = (width as usize)
        .checked_mul((height as usize) / 2)
        .ok_or_else(|| {
            MediaError::Config(format!(
                "pixel dimensions {width}x{height} overflow the NV12 UV-plane size"
            ))
        })?;
    y_bytes.checked_add(uv_bytes).ok_or_else(|| {
        MediaError::Config(format!(
            "pixel dimensions {width}x{height} overflow the NV12 buffer size calculation"
        ))
    })
}

/// Computes the exact byte length of a packed 10-bit P010LE frame for even
/// dimensions (`3 bytes/pixel`: `2 * W * H` Y bytes + `W * H` UV bytes).
pub fn p010_byte_len(width: u32, height: u32) -> Result<usize> {
    nv12_byte_len(width, height)?.checked_mul(2).ok_or_else(|| {
        MediaError::Config(format!(
            "pixel dimensions {width}x{height} overflow the P010 buffer size calculation"
        ))
    })
}

/// Stream-level metadata for a video source.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoStreamInfo {
    pub width: u32,
    pub height: u32,
    pub fps: RationalFps,
    pub total_frames: Option<u64>,
    pub duration_ns: Option<u64>,
    pub pixel_format: String,
}

impl VideoStreamInfo {
    /// Creates stream metadata, rejecting zero dimensions, a zero fps
    /// component, and an empty pixel format name.
    pub fn new(
        width: u32,
        height: u32,
        fps: RationalFps,
        total_frames: Option<u64>,
        duration_ns: Option<u64>,
        pixel_format: impl Into<String>,
    ) -> Result<Self> {
        validate_dimensions(width, height)?;
        if fps.num == 0 || fps.den == 0 {
            return Err(MediaError::Config(
                "VideoStreamInfo: fps components must be greater than 0".into(),
            ));
        }
        let pixel_format = pixel_format.into();
        if pixel_format.trim().is_empty() {
            return Err(MediaError::Config(
                "VideoStreamInfo: pixel_format must not be empty".into(),
            ));
        }
        Ok(Self {
            width,
            height,
            fps,
            total_frames,
            duration_ns,
            pixel_format,
        })
    }
}

fn validate_dimensions(width: u32, height: u32) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(MediaError::Config(format!(
            "pixel dimensions must be greater than 0 (got {width}x{height})"
        )));
    }
    Ok(())
}

fn pixel_byte_len(width: u32, height: u32) -> Result<usize> {
    (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| {
            MediaError::Config(format!(
                "pixel dimensions {width}x{height} overflow the RGBA8 buffer size calculation"
            ))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rational_fps_23976_duration_is_exact() {
        let fps = RationalFps {
            num: 24000,
            den: 1001,
        };
        assert_eq!(fps.frame_duration_ns(), 41_708_333);
        assert!((fps.as_f64() - 23.976_023_976).abs() < 1e-6);
        assert_eq!(fps.to_string(), "24000/1001");
    }

    #[test]
    fn rational_fps_integer_rates() {
        let fps = RationalFps::new(24, 1).unwrap();
        assert_eq!(fps.frame_duration_ns(), 41_666_666);
        let fps60 = RationalFps::new(60, 1).unwrap();
        assert_eq!(fps60.frame_duration_ns(), 16_666_666);
    }

    #[test]
    fn rational_fps_is_zero_safe() {
        assert_eq!(RationalFps { num: 0, den: 24 }.frame_duration_ns(), 0);
        assert_eq!(RationalFps { num: 24, den: 0 }.frame_duration_ns(), 0);
        assert!(RationalFps::new(0, 24).is_err());
        assert!(RationalFps::new(24, 0).is_err());
    }

    #[test]
    fn timecode_smpte_layout() {
        assert_eq!(format_timecode(0, TimecodeFormat::Smpte), "00:00:00:00");
        assert_eq!(format_timecode(62, TimecodeFormat::Smpte), "00:00:02:14");
        // 3659 seconds * 24 fps + 23 frames = 87839 → 01:00:59:23
        assert_eq!(
            format_timecode(3659 * 24 + 23, TimecodeFormat::Smpte),
            "01:00:59:23"
        );
    }

    #[test]
    fn rational_fps_smpte_uses_nominal_fps() {
        let fps30 = RationalFps { num: 30, den: 1 };
        assert_eq!(
            fps30.format_timecode(30, TimecodeFormat::Smpte),
            "00:00:01:00"
        );

        let fps30000 = RationalFps {
            num: 30000,
            den: 1001,
        };
        assert_eq!(
            fps30000.format_timecode(30, TimecodeFormat::Smpte),
            "00:00:01:00"
        );

        let fps60 = RationalFps { num: 60, den: 1 };
        assert_eq!(
            fps60.format_timecode(60, TimecodeFormat::Smpte),
            "00:00:01:00"
        );
        assert_eq!(
            fps60.format_timecode(62, TimecodeFormat::AnimeSheet24),
            "02+14"
        );

        let fps24000 = RationalFps {
            num: 24000,
            den: 1001,
        };
        assert_eq!(
            fps24000.format_timecode(62, TimecodeFormat::Smpte),
            "00:00:02:14"
        );
    }

    #[test]
    fn rational_fps_smpte_falls_back_to_24_fps() {
        assert_eq!(
            RationalFps { num: 0, den: 24 }.format_timecode(24, TimecodeFormat::Smpte),
            "00:00:01:00"
        );
        assert_eq!(
            RationalFps { num: 24, den: 0 }.format_timecode(24, TimecodeFormat::Smpte),
            "00:00:01:00"
        );
        assert_eq!(
            RationalFps {
                num: 1,
                den: u32::MAX
            }
            .format_timecode(24, TimecodeFormat::Smpte),
            "00:00:01:00"
        );
    }

    #[test]
    fn timecode_frame_number_layout() {
        assert_eq!(
            format_timecode(48, TimecodeFormat::FrameNumber { total_frames: None }),
            "Frame #00048"
        );
        assert_eq!(
            format_timecode(
                48,
                TimecodeFormat::FrameNumber {
                    total_frames: Some(144)
                }
            ),
            "Frame #00048 / 00144"
        );
    }

    #[test]
    fn timecode_anime_sheet_24_layout() {
        assert_eq!(format_timecode(48, TimecodeFormat::AnimeSheet24), "02+00");
        assert_eq!(format_timecode(62, TimecodeFormat::AnimeSheet24), "02+14");
    }

    #[test]
    fn pixel_buffer_validation() {
        assert!(PixelBuffer::new(2, 2, vec![0u8; 16]).is_ok());
        assert!(PixelBuffer::new(0, 2, vec![0u8; 16]).is_err());
        assert!(PixelBuffer::new(2, 0, vec![0u8; 16]).is_err());
        assert!(PixelBuffer::new(2, 2, vec![0u8; 15]).is_err());
        assert!(PixelBuffer::new(2, 2, vec![0u8; 17]).is_err());
    }

    #[test]
    fn decoded_frame_validation() {
        let frame = DecodedVideoFrame::new(SessionId::new(7), 42, 1_750_000_000, 1, 1, vec![9; 4]);
        assert!(frame.is_ok());
        let ok = frame.unwrap();
        assert_eq!(ok.session_id.get(), 7);
        assert_eq!(ok.format, VideoFrameFormat::Rgba8);
        assert!(ok.nv12_planes().is_none());
        assert!(DecodedVideoFrame::new(SessionId::new(1), 0, 0, 1, 1, vec![0; 3]).is_err());

        let nv12 =
            DecodedVideoFrame::new_nv12(SessionId::new(8), 3, 125_000_000, 4, 2, vec![128; 12])
                .unwrap();
        assert_eq!(nv12.format, VideoFrameFormat::Nv12);
        assert_eq!(nv12.byte_len(), 12);
        let (y, uv) = nv12.nv12_planes().unwrap();
        assert_eq!(y.len(), 8);
        assert_eq!(uv.len(), 4);
        assert!(DecodedVideoFrame::new_nv12(SessionId::new(1), 0, 0, 3, 2, vec![0; 9]).is_err());
        assert!(DecodedVideoFrame::new_nv12(SessionId::new(1), 0, 0, 4, 2, vec![0; 11]).is_err());
    }

    #[test]
    fn video_stream_info_validation() {
        let fps = RationalFps {
            num: 24000,
            den: 1001,
        };
        assert!(VideoStreamInfo::new(1920, 1080, fps, None, None, "nv12").is_ok());
        assert!(VideoStreamInfo::new(0, 1080, fps, None, None, "nv12").is_err());
        assert!(VideoStreamInfo::new(
            1920,
            1080,
            RationalFps { num: 0, den: 1 },
            None,
            None,
            "nv12"
        )
        .is_err());
        assert!(VideoStreamInfo::new(1920, 1080, fps, None, None, "  ").is_err());
    }
}
