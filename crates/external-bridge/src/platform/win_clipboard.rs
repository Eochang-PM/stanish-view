//! Windows clipboard bridge (docs/04) plus platform-independent
//! helpers.
//!
//! Windows implementation: registered `PNG` format (alpha preserved)
//! plus `CF_DIBV5`, `CF_HDROP` with a UTF-16 double-NUL `DROPFILES`
//! payload plus `CF_UNICODETEXT`, and `CF_UNICODETEXT` text copies.
//! All `unsafe` code lives in this file, each block preceded by a
//! `// SAFETY:` comment.
//!
//! [`build_dropfiles_bytes`] and [`encode_rgba8_to_png`] are pure and
//! compile (and are unit tested) on every platform; only the Win32
//! clipboard calls are `cfg(windows)`.

use std::path::{Path, PathBuf};

use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;
use viewer_core::traits::{validate_copy_files, validate_copy_text, ClipboardBridge};

/// Size in bytes of the Win32 `DROPFILES` header:
/// `pFiles` (4) + `POINT` (8) + `fNC` (4) + `fWide` (4).
const DROPFILES_HEADER_LEN: usize = 20;

/// Builds a `CF_HDROP` payload for one path.
///
/// The 20-byte `DROPFILES` header (`pFiles = 20`, `fWide = 1`) is followed
/// by the path encoded as UTF-16LE and a double-NUL terminator.
/// Pure: no OS calls, so it is unit tested on every platform.
pub fn build_dropfiles_bytes(path: impl AsRef<Path>) -> Result<Vec<u8>> {
    build_dropfiles_bytes_for_paths(&[path.as_ref().to_path_buf()])
}

/// Builds a `CF_HDROP` payload for multiple paths.
///
/// Each path is UTF-16LE and single-NUL terminated; one extra NUL makes
/// the complete file list end in a double NUL.
pub fn build_dropfiles_bytes_for_paths(paths: &[PathBuf]) -> Result<Vec<u8>> {
    validate_copy_files(paths)?;
    let mut bytes = Vec::new();
    bytes.extend_from_slice(&(DROPFILES_HEADER_LEN as u32).to_le_bytes()); // pFiles
    bytes.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    bytes.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    bytes.extend_from_slice(&0u32.to_le_bytes()); // fNC
    bytes.extend_from_slice(&1u32.to_le_bytes()); // fWide
    debug_assert_eq!(bytes.len(), DROPFILES_HEADER_LEN);
    for path in paths {
        let rendered = path.to_string_lossy();
        for unit in rendered.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0u16.to_le_bytes()); // per-path NUL
    }
    bytes.extend_from_slice(&0u16.to_le_bytes()); // final extra NUL
    Ok(bytes)
}

/// Encodes an RGBA8 buffer as PNG bytes, preserving alpha.
///
/// Pure: no OS calls, so it is unit tested on every platform.
/// Rejects zero dimensions, overflowing sizes, and payloads whose
/// length is not exactly `width * height * 4`.
pub fn encode_rgba8_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    validate_rgba8(width, height, rgba)?;
    let mut output: Vec<u8> = Vec::new();
    let mut encoder = png::Encoder::new(&mut output, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder
        .write_header()
        .map_err(|error| MediaError::External(format!("failed to start PNG encoding: {error}")))?;
    writer.write_image_data(rgba).map_err(|error| {
        MediaError::External(format!("failed to write PNG image data: {error}"))
    })?;
    writer
        .finish()
        .map_err(|error| MediaError::External(format!("failed to finish PNG encoding: {error}")))?;
    Ok(output)
}

fn validate_rgba8(width: u32, height: u32, rgba: &[u8]) -> Result<()> {
    if width == 0 || height == 0 {
        return Err(MediaError::External(format!(
            "RGBA8 dimensions must be greater than 0 (got {width}x{height})"
        )));
    }
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| {
            MediaError::External(format!(
                "RGBA8 dimensions {width}x{height} overflow the buffer size calculation"
            ))
        })?;
    if rgba.len() != expected {
        return Err(MediaError::External(format!(
            "RGBA8 payload for {width}x{height} must be {expected} bytes, got {}",
            rgba.len()
        )));
    }
    Ok(())
}

#[cfg(windows)]
fn encode_utf16le_with_nul(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len().saturating_mul(2) + 2);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::mem::size_of;

    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HANDLE, HGLOBAL, HWND};
    use windows::Win32::Graphics::Gdi::{BITMAPV5HEADER, BI_BITFIELDS};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
    use windows::Win32::System::Ole::{CF_DIBV5, CF_HDROP, CF_UNICODETEXT};

    /// `LCS_sRGB` (`'sRGB'` as a little-endian u32).
    const LCS_SRGB: u32 = 0x7352_4742;
    /// `LCS_GM_IMAGES` intent.
    const INTENT_IMAGES: u32 = 4;

    /// RAII guard that closes the clipboard on drop, including when a
    /// copy operation fails part-way through.
    struct ClipboardGuard {
        opened: bool,
    }

    impl ClipboardGuard {
        fn open() -> Result<Self> {
            // SAFETY: OpenClipboard takes a null owner window; the
            // guard closes the clipboard exactly once on drop.
            unsafe { OpenClipboard(HWND::default()) }.map_err(|error| {
                MediaError::External(format!("failed to open clipboard: {error}"))
            })?;
            Ok(Self { opened: true })
        }
    }

    impl Drop for ClipboardGuard {
        fn drop(&mut self) {
            if self.opened {
                // SAFETY: paired with the successful OpenClipboard in
                // `ClipboardGuard::open`; called at most once.
                let _ = unsafe { CloseClipboard() };
            }
        }
    }

    fn empty_clipboard() -> Result<()> {
        // SAFETY: called only while the clipboard is open (guard held
        // by the caller for the whole copy operation).
        unsafe { EmptyClipboard() }
            .map_err(|error| MediaError::External(format!("failed to empty clipboard: {error}")))
    }

    /// Allocates moveable global memory and copies `bytes` into it.
    /// On any failure the allocation is freed before returning.
    fn alloc_global(bytes: &[u8]) -> Result<HGLOBAL> {
        if bytes.is_empty() {
            return Err(MediaError::External(
                "clipboard payload must not be empty".into(),
            ));
        }
        // SAFETY: GMEM_MOVEABLE allocation; the returned handle is
        // owned by this function until SetClipboardData succeeds.
        let handle = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len()) }.map_err(|error| {
            MediaError::External(format!("failed to allocate clipboard memory: {error}"))
        })?;
        // SAFETY: `handle` was just allocated and is not yet shared;
        // the lock pointer is valid until GlobalUnlock.
        let locked = unsafe { GlobalLock(handle) };
        if locked.is_null() {
            // SAFETY: freeing the allocation we just made, before any
            // unlock or hand-off, on the lock-failure path.
            let _ = unsafe { windows::Win32::Foundation::GlobalFree(handle) };
            return Err(MediaError::External(
                "failed to lock clipboard memory".into(),
            ));
        }
        // SAFETY: `locked` points to `bytes.len()` bytes of freshly
        // allocated global memory; the source slice is alive for the
        // duration of this call.
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked as *mut u8, bytes.len());
        }
        // SAFETY: paired with the successful GlobalLock above.
        match unsafe { GlobalUnlock(handle) } {
            Ok(()) => {}
            Err(error) if error.code().is_ok() => {
                // GlobalUnlock returns FALSE when the lock count reaches
                // zero; ERROR_SUCCESS makes this a successful unlock.
            }
            Err(error) => {
                // SAFETY: freeing the allocation we own after a failed
                // unlock, before any hand-off to the clipboard.
                let _ = unsafe { windows::Win32::Foundation::GlobalFree(handle) };
                return Err(MediaError::External(format!(
                    "failed to unlock clipboard memory: {error}"
                )));
            }
        }
        Ok(handle)
    }

    /// Sets one clipboard format, transferring ownership of the
    /// global-memory block to the clipboard on success. On failure
    /// the block is freed here, never leaked.
    fn set_clipboard_bytes(format: u32, bytes: &[u8]) -> Result<()> {
        let handle = alloc_global(bytes)?;
        // SAFETY: the clipboard is open (guard held by caller) and
        // `handle` is a valid moveable global-memory block. Ownership
        // transfers to the clipboard only if SetClipboardData
        // succeeds; on failure we free it below.
        let result = unsafe { SetClipboardData(format, HANDLE(handle.0)) };
        if let Err(error) = result {
            // SAFETY: SetClipboardData failed, so ownership did not
            // transfer; freeing the block we allocated is correct.
            let _ = unsafe { windows::Win32::Foundation::GlobalFree(handle) };
            return Err(MediaError::External(format!(
                "failed to set clipboard format {format}: {error}"
            )));
        }
        Ok(())
    }

    fn wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn registered_png_format() -> Result<u32> {
        let wide = wide_null("PNG");
        // SAFETY: `wide` stays alive for the call and is NUL
        // terminated; RegisterClipboardFormatW only reads it.
        let format = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
        if format == 0 {
            return Err(MediaError::External(
                "failed to register PNG clipboard format".into(),
            ));
        }
        Ok(format)
    }

    /// Serializes a `BITMAPV5HEADER` plus bottom-up BGRA pixel rows
    /// (each padded to a 4-byte boundary) for `CF_DIBV5`.
    fn build_dibv5_bytes(buffer: &PixelBuffer) -> Result<Vec<u8>> {
        validate_rgba8(buffer.width, buffer.height, &buffer.rgba8)?;
        let width = i32::try_from(buffer.width).map_err(|_| {
            MediaError::External(format!("image width {} exceeds DIB limits", buffer.width))
        })?;
        let height = i32::try_from(buffer.height).map_err(|_| {
            MediaError::External(format!("image height {} exceeds DIB limits", buffer.height))
        })?;
        let row_stride = ((buffer.width as usize * 4).div_ceil(4)) * 4;
        let pixel_bytes = row_stride * buffer.height as usize;

        let header = BITMAPV5HEADER {
            bV5Size: size_of::<BITMAPV5HEADER>() as u32,
            bV5Width: width,
            bV5Height: height,
            bV5Planes: 1,
            bV5BitCount: 32,
            bV5Compression: BI_BITFIELDS,
            bV5SizeImage: pixel_bytes as u32,
            bV5XPelsPerMeter: 0,
            bV5YPelsPerMeter: 0,
            bV5ClrUsed: 0,
            bV5ClrImportant: 0,
            bV5RedMask: 0x00FF_0000,
            bV5GreenMask: 0x0000_FF00,
            bV5BlueMask: 0x0000_00FF,
            bV5AlphaMask: 0xFF00_0000,
            bV5CSType: LCS_SRGB,
            bV5Intent: INTENT_IMAGES,
            ..Default::default()
        };

        let mut bytes = Vec::with_capacity(size_of::<BITMAPV5HEADER>() + pixel_bytes);
        push_u32(&mut bytes, header.bV5Size);
        push_i32(&mut bytes, header.bV5Width);
        push_i32(&mut bytes, header.bV5Height);
        push_u16(&mut bytes, header.bV5Planes);
        push_u16(&mut bytes, header.bV5BitCount);
        push_u32(&mut bytes, header.bV5Compression.0);
        push_u32(&mut bytes, header.bV5SizeImage);
        push_i32(&mut bytes, header.bV5XPelsPerMeter);
        push_i32(&mut bytes, header.bV5YPelsPerMeter);
        push_u32(&mut bytes, header.bV5ClrUsed);
        push_u32(&mut bytes, header.bV5ClrImportant);
        push_u32(&mut bytes, header.bV5RedMask);
        push_u32(&mut bytes, header.bV5GreenMask);
        push_u32(&mut bytes, header.bV5BlueMask);
        push_u32(&mut bytes, header.bV5AlphaMask);
        push_u32(&mut bytes, header.bV5CSType);
        // bV5Endpoints: CIEXYZTRIPLE (3 x 3 i32) — zeroed, sRGB default.
        bytes.extend_from_slice(&[0u8; 36]);
        push_u32(&mut bytes, header.bV5GammaRed);
        push_u32(&mut bytes, header.bV5GammaGreen);
        push_u32(&mut bytes, header.bV5GammaBlue);
        push_u32(&mut bytes, header.bV5Intent);
        push_u32(&mut bytes, header.bV5ProfileData);
        push_u32(&mut bytes, header.bV5ProfileSize);
        push_u32(&mut bytes, header.bV5Reserved);
        debug_assert_eq!(bytes.len(), size_of::<BITMAPV5HEADER>());

        // Bottom-up: emit the last image row first, converting each
        // RGBA pixel to BGRA.
        for row in (0..buffer.height).rev() {
            let source = &buffer.rgba8[row as usize * buffer.width as usize * 4
                ..row as usize * buffer.width as usize * 4 + buffer.width as usize * 4];
            for pixel in source.as_chunks::<4>().0.iter() {
                bytes.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
            }
            bytes.resize(bytes.len() + (row_stride - buffer.width as usize * 4), 0);
        }
        debug_assert_eq!(bytes.len(), size_of::<BITMAPV5HEADER>() + pixel_bytes);
        Ok(bytes)
    }

    fn push_u32(out: &mut Vec<u8>, value: u32) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn push_i32(out: &mut Vec<u8>, value: i32) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u16(out: &mut Vec<u8>, value: u16) {
        out.extend_from_slice(&value.to_le_bytes());
    }

    /// Windows clipboard bridge.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct WindowsClipboardBridge;

    impl WindowsClipboardBridge {
        pub fn new() -> Self {
            Self
        }
    }

    impl ClipboardBridge for WindowsClipboardBridge {
        fn copy_png(&self, buffer: &PixelBuffer) -> Result<()> {
            validate_rgba8(buffer.width, buffer.height, &buffer.rgba8)?;
            let _guard = ClipboardGuard::open()?;
            empty_clipboard()?;
            let png_bytes = encode_rgba8_to_png(buffer.width, buffer.height, &buffer.rgba8)?;
            set_clipboard_bytes(registered_png_format()?, &png_bytes)?;
            let dib_bytes = build_dibv5_bytes(buffer)?;
            set_clipboard_bytes(CF_DIBV5.0 as u32, &dib_bytes)?;
            Ok(())
        }

        fn copy_files(&self, paths: &[PathBuf]) -> Result<()> {
            validate_copy_files(paths)?;
            let _guard = ClipboardGuard::open()?;
            empty_clipboard()?;
            let dropfiles = build_dropfiles_bytes_for_paths(paths)?;
            set_clipboard_bytes(CF_HDROP.0 as u32, &dropfiles)?;
            let rendered = paths
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join("\n");
            set_clipboard_bytes(CF_UNICODETEXT.0 as u32, &encode_utf16le_with_nul(&rendered))?;
            Ok(())
        }

        fn copy_text(&self, text: &str) -> Result<()> {
            validate_copy_text(text)?;
            let _guard = ClipboardGuard::open()?;
            empty_clipboard()?;
            set_clipboard_bytes(CF_UNICODETEXT.0 as u32, &encode_utf16le_with_nul(text))?;
            Ok(())
        }
    }
}

#[cfg(windows)]
pub use windows_impl::WindowsClipboardBridge;

/// Non-Windows fallback: every operation reports that the clipboard
/// bridge is unsupported on this platform.
#[cfg(not(windows))]
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedClipboardBridge;

#[cfg(not(windows))]
impl UnsupportedClipboardBridge {
    pub fn new() -> Self {
        Self
    }
}

#[cfg(not(windows))]
impl ClipboardBridge for UnsupportedClipboardBridge {
    fn copy_png(&self, buffer: &PixelBuffer) -> Result<()> {
        validate_rgba8(buffer.width, buffer.height, &buffer.rgba8)?;
        Err(MediaError::External(
            "clipboard copy_png is unsupported on non-Windows platforms".into(),
        ))
    }

    fn copy_files(&self, paths: &[PathBuf]) -> Result<()> {
        validate_copy_files(paths)?;
        Err(MediaError::External(
            "clipboard copy_files is unsupported on non-Windows platforms".into(),
        ))
    }

    fn copy_text(&self, text: &str) -> Result<()> {
        validate_copy_text(text)?;
        Err(MediaError::External(
            "clipboard copy_text is unsupported on non-Windows platforms".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropfiles_header_and_double_nul() {
        let paths = vec![
            PathBuf::from(r"C:\画像\a.png"),
            PathBuf::from(r"D:\b c.jpg"),
        ];
        let bytes = build_dropfiles_bytes_for_paths(&paths).expect("dropfiles");
        assert_eq!(&bytes[0..4], &20u32.to_le_bytes()); // pFiles
        assert_eq!(&bytes[4..12], &[0u8; 8]); // POINT
        assert_eq!(&bytes[12..16], &[0u8; 4]); // fNC
        assert_eq!(&bytes[16..20], &1u32.to_le_bytes()); // fWide
                                                         // Decode the UTF-16LE payload after the 20-byte header.
        let units: Vec<u16> = bytes[DROPFILES_HEADER_LEN..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let text: String = units
            .iter()
            .copied()
            .take_while(|unit| *unit != 0)
            .map(|unit| char::from_u32(u32::from(unit)).unwrap_or('?'))
            .collect();
        assert_eq!(text, r"C:\画像\a.png");
        // The payload must end with a double NUL (two zero u16 units).
        assert_eq!(&units[units.len() - 2..], &[0, 0]);
        // Second path follows the first path's single NUL.
        let first_nul = units.iter().position(|unit| *unit == 0).unwrap();
        let second: String = units[first_nul + 1..]
            .iter()
            .copied()
            .take_while(|unit| *unit != 0)
            .map(|unit| char::from_u32(u32::from(unit)).unwrap_or('?'))
            .collect();
        assert_eq!(second, r"D:\b c.jpg");
    }

    #[test]
    fn dropfiles_single_path_has_standard_header_and_double_nul() {
        let bytes = build_dropfiles_bytes(Path::new(r"C:\画像\a.png")).expect("dropfiles");
        assert_eq!(&bytes[0..4], &20u32.to_le_bytes());
        assert_eq!(&bytes[16..20], &1u32.to_le_bytes());
        assert!(bytes.ends_with(&[0, 0, 0, 0]));
        let units: Vec<u16> = bytes[DROPFILES_HEADER_LEN..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        let text = String::from_utf16(&units[..units.len() - 2]).expect("UTF-16 path");
        assert_eq!(text, r"C:\画像\a.png");
        assert_eq!(&units[units.len() - 2..], &[0, 0]);
    }

    #[test]
    fn dropfiles_rejects_empty_input() {
        assert!(build_dropfiles_bytes_for_paths(&[]).is_err());
        assert!(build_dropfiles_bytes_for_paths(&[PathBuf::new()]).is_err());
        assert!(build_dropfiles_bytes(Path::new("")).is_err());
    }

    #[test]
    fn png_encoding_produces_valid_signature_and_ihdr() {
        let rgba = vec![255u8, 0, 0, 128, 0, 255, 0, 255, 0, 0, 255, 64, 1, 2, 3, 4];
        let bytes = encode_rgba8_to_png(2, 2, &rgba).expect("png");
        assert!(bytes.len() > 45);
        assert_eq!(&bytes[0..8], b"\x89PNG\r\n\x1a\n");
        assert_eq!(&bytes[12..16], b"IHDR");
        assert_eq!(&bytes[16..20], &2u32.to_be_bytes()); // width
        assert_eq!(&bytes[20..24], &2u32.to_be_bytes()); // height
        assert_eq!(bytes[24], 8); // bit depth
        assert_eq!(bytes[25], 6); // color type RGBA
    }

    #[test]
    fn png_encoding_rejects_invalid_input() {
        assert!(encode_rgba8_to_png(0, 1, &[]).is_err());
        assert!(encode_rgba8_to_png(1, 0, &[]).is_err());
        assert!(encode_rgba8_to_png(2, 2, &[0u8; 15]).is_err());
        assert!(encode_rgba8_to_png(2, 2, &[0u8; 17]).is_err());
        assert!(encode_rgba8_to_png(1, 1, &[0u8; 4]).is_ok());
    }

    #[cfg(not(windows))]
    #[test]
    fn non_windows_fallback_reports_unsupported() {
        let bridge = UnsupportedClipboardBridge::new();
        let buffer = PixelBuffer::new(1, 1, vec![0, 0, 0, 255]).unwrap();
        assert!(bridge.copy_png(&buffer).is_err());
        assert!(bridge.copy_files(&[PathBuf::from("a.png")]).is_err());
        assert!(bridge.copy_text("hello").is_err());
        assert!(bridge.copy_text("").is_err());
    }
}
