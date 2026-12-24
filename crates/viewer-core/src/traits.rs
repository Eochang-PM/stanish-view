//! Object-safe engine/tool/bridge contracts plus the concrete
//! [`FormatRegistry`] (docs/08 extensibility points 1, 3, 4).
//!
//! Implementations live in upper layers (`external-bridge`, `media-*`);
//! this crate only defines the contracts and validation helpers.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::annotation::{AnnotationDoc, AnnotationItem, AnnotationKind};
use crate::error::{MediaError, Result};
use crate::media::{DecodedVideoFrame, PixelBuffer, SessionId, VideoStreamInfo};

/// Decoder contract for one media format family.
pub trait MediaDecoder: Send + Sync {
    /// Extensions this decoder claims (normalized case-insensitively,
    /// with or without a leading dot).
    fn supported_extensions(&self) -> &[String];

    /// True when the leading bytes match a stream this decoder accepts.
    fn can_handle(&self, magic_bytes: &[u8]) -> bool;
}

fn normalize_extension(extension: &str) -> String {
    extension.trim().trim_start_matches('.').to_lowercase()
}

/// Concrete registry of decoders, keyed by normalized extension and
/// magic bytes. New formats plug in with one registration call.
#[derive(Default)]
pub struct FormatRegistry {
    decoders: Vec<Box<dyn MediaDecoder>>,
}

impl fmt::Debug for FormatRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FormatRegistry")
            .field("decoder_count", &self.decoders.len())
            .finish()
    }
}

impl FormatRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a decoder. Rejects decoders that declare an empty
    /// extension string; a magic-only decoder (empty extension list) is
    /// allowed.
    pub fn register(&mut self, decoder: Box<dyn MediaDecoder>) -> Result<()> {
        for extension in decoder.supported_extensions() {
            if normalize_extension(extension).is_empty() {
                return Err(MediaError::Config(format!(
                    "FormatRegistry: decoder declares empty extension '{extension}'"
                )));
            }
        }
        self.decoders.push(decoder);
        Ok(())
    }

    pub fn find_by_extension(&self, extension: &str) -> Option<&dyn MediaDecoder> {
        let needle = normalize_extension(extension);
        if needle.is_empty() {
            return None;
        }
        self.decoders
            .iter()
            .find(|decoder| {
                decoder
                    .supported_extensions()
                    .iter()
                    .any(|candidate| normalize_extension(candidate) == needle)
            })
            .map(|decoder| &**decoder)
    }

    pub fn find_by_magic(&self, magic_bytes: &[u8]) -> Option<&dyn MediaDecoder> {
        self.decoders
            .iter()
            .find(|decoder| decoder.can_handle(magic_bytes))
            .map(|decoder| &**decoder)
    }

    pub fn decoders(&self) -> &[Box<dyn MediaDecoder>] {
        &self.decoders
    }

    pub fn len(&self) -> usize {
        self.decoders.len()
    }

    pub fn is_empty(&self) -> bool {
        self.decoders.is_empty()
    }
}

/// Playback engine contract (implemented by `media-video`, Layer 2).
pub trait VideoEngine: Send + Sync {
    fn engine_id(&self) -> &str;

    fn supported_extensions(&self) -> &[String];

    fn stream_info(&self, path: &Path) -> Result<VideoStreamInfo>;

    /// Decodes one frame by integer index (no floating-point seek,
    /// AGENTS.md invariant 3) and tags it with the session generation.
    fn decode_frame(
        &self,
        session: SessionId,
        path: &Path,
        frame_index: u64,
    ) -> Result<DecodedVideoFrame>;
}

/// Annotation tool contract (implemented by `media-annotate`, Layer 1).
pub trait AnnotationTool: Send + Sync {
    fn tool_id(&self) -> &str;

    fn display_name(&self) -> &str;

    /// Builds a validated item for the inclusive frame range.
    fn build_item(
        &self,
        kind: AnnotationKind,
        start_frame: u64,
        end_frame: u64,
    ) -> Result<AnnotationItem> {
        AnnotationItem::new(kind, start_frame, end_frame)
    }
}

/// Exporter contract (flat image / PSD / PDF / MP4 writers, Layer 2).
pub trait MediaExporter: Send + Sync {
    fn exporter_id(&self) -> &str;

    fn display_name(&self) -> &str;

    fn supported_extensions(&self) -> &[String];

    /// Writes the annotation overlay for `frame` on top of `base` to
    /// `out_path`.
    fn export(
        &self,
        doc: &AnnotationDoc,
        frame: u64,
        base: &PixelBuffer,
        out_path: &Path,
    ) -> Result<()>;
}

/// Final-stage canvas overlay hook (safe frames, grids, A/B compare).
pub trait OverlayPass: Send + Sync {
    fn pass_id(&self) -> &str;

    /// Lower values draw earlier; the canvas runs four ordered stages.
    fn draw_order(&self) -> i32;

    fn enabled_by_default(&self) -> bool;

    /// Draws this pass onto `buffer` for the given frame.
    fn render(&self, buffer: &mut PixelBuffer, frame: u64) -> Result<()>;
}

/// Clipboard integration contract (implemented by `external-bridge`;
/// docs/04: PNG + CF_DIBV5, CF_HDROP, CF_UNICODETEXT).
///
/// Implementations must call [`validate_copy_files`] /
/// [`validate_copy_text`] (or equivalent checks) at entry and surface
/// failures as `MediaError::External`.
pub trait ClipboardBridge: Send + Sync {
    fn copy_png(&self, buffer: &PixelBuffer) -> Result<()>;

    fn copy_files(&self, paths: &[PathBuf]) -> Result<()>;

    fn copy_text(&self, text: &str) -> Result<()>;
}

/// Validates a file-copy request: non-empty list, no empty paths.
pub fn validate_copy_files(paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() {
        return Err(MediaError::External(
            "clipboard copy_files: no files to copy".into(),
        ));
    }
    for path in paths {
        if path.as_os_str().is_empty() {
            return Err(MediaError::External(
                "clipboard copy_files: empty file path".into(),
            ));
        }
    }
    Ok(())
}

/// Validates a text-copy request: non-empty payload.
pub fn validate_copy_text(text: &str) -> Result<()> {
    if text.is_empty() {
        return Err(MediaError::External(
            "clipboard copy_text: text is empty".into(),
        ));
    }
    Ok(())
}

/// OS file-association integration contract (HKCU registration,
/// settings launch, and removal on `external-bridge`).
pub trait OsAssociationBridge: Send + Sync {
    fn register(&self) -> Result<()>;

    /// Registers only the specified subset of supported extensions (e.g.,
    /// `[".png", ".psd", ".mp4"]`). Defaults to registering all supported
    /// extensions when a platform implementation does not override it.
    fn register_extensions(&self, _extensions: &[&str]) -> Result<()> {
        self.register()
    }

    fn unregister(&self) -> Result<()>;

    fn open_settings(&self) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockDecoder {
        extensions: Vec<String>,
        magic: Vec<u8>,
    }

    impl MediaDecoder for MockDecoder {
        fn supported_extensions(&self) -> &[String] {
            &self.extensions
        }

        fn can_handle(&self, magic_bytes: &[u8]) -> bool {
            !self.magic.is_empty() && magic_bytes.starts_with(&self.magic)
        }
    }

    fn mock_registry() -> FormatRegistry {
        let mut registry = FormatRegistry::new();
        registry
            .register(Box::new(MockDecoder {
                extensions: vec!["mkv".into(), ".MP4".into()],
                magic: vec![0x1A, 0x45, 0xDF, 0xA3],
            }))
            .unwrap();
        registry
            .register(Box::new(MockDecoder {
                extensions: vec!["png".into()],
                magic: vec![0x89, b'P', b'N', b'G'],
            }))
            .unwrap();
        registry
    }

    #[test]
    fn format_registry_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FormatRegistry>();
    }

    #[test]
    fn registry_lookup_by_normalized_extension() {
        let registry = mock_registry();
        assert_eq!(registry.len(), 2);
        assert!(registry.find_by_extension("mkv").is_some());
        assert!(registry.find_by_extension(".MP4").is_some());
        assert!(registry.find_by_extension(" mp4 ").is_some());
        assert!(registry.find_by_extension("avi").is_none());
        assert!(registry.find_by_extension("").is_none());
        assert!(registry.find_by_extension(".").is_none());
    }

    #[test]
    fn registry_lookup_by_magic_bytes() {
        let registry = mock_registry();
        let matroska = registry
            .find_by_magic(&[0x1A, 0x45, 0xDF, 0xA3, 0x00])
            .unwrap();
        assert!(matroska.supported_extensions().contains(&"mkv".to_string()));

        let png = registry.find_by_magic(b"\x89PNG\r\n\x1a\n").unwrap();
        assert!(png.supported_extensions().contains(&"png".to_string()));

        assert!(registry.find_by_magic(b"").is_none());
        assert!(registry.find_by_magic(b"nope").is_none());
    }

    #[test]
    fn registry_rejects_empty_extension_declaration() {
        let mut registry = FormatRegistry::new();
        assert!(registry.is_empty());
        assert!(registry
            .register(Box::new(MockDecoder {
                extensions: vec!["  ".into()],
                magic: vec![],
            }))
            .is_err());
        // Magic-only decoder is allowed.
        assert!(registry
            .register(Box::new(MockDecoder {
                extensions: vec![],
                magic: vec![0x00],
            }))
            .is_ok());
        assert_eq!(registry.len(), 1);
    }
}
