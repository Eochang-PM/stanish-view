//! Central error type for the viewer-core contracts.

use thiserror::Error;

/// Convenient alias for results originating in viewer-core.
pub type Result<T> = std::result::Result<T, MediaError>;

/// Errors surfaced by media decoding, configuration, annotation, and
/// external integrations.
#[derive(Debug, Error)]
pub enum MediaError {
    /// Underlying filesystem / OS I/O failure.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Invalid or incomplete configuration value.
    #[error("configuration error: {0}")]
    Config(String),

    /// The requested format cannot be handled by any registered decoder.
    #[error("unsupported format: {0}")]
    UnsupportedFormat(String),

    /// A decoder failed while processing media data.
    #[error("decoder error: {0}")]
    Decoder(String),

    /// Invalid annotation data (coordinates, frame range, payload).
    #[error("annotation error: {0}")]
    Annotation(String),

    /// External application / OS integration operation failed.
    #[error("external operation failed: {0}")]
    External(String),
}
