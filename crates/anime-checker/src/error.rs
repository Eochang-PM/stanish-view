//! Error types for the `anime-checker` crate.

use thiserror::Error;

/// Unified error type returned by `anime-checker` operations.
#[derive(Debug, Error)]
pub enum CheckerError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("media error: {0}")]
    Media(#[from] viewer_core::error::MediaError),

    #[error("preset TOML deserialize error: {0}")]
    TomlDeserialize(#[from] toml::de::Error),

    #[error("preset TOML serialize error: {0}")]
    TomlSerialize(#[from] toml::ser::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("unsupported preset schema_version {found} (max supported: {max_supported})")]
    UnsupportedSchemaVersion { found: u32, max_supported: u32 },

    #[error("invalid preset: {0}")]
    InvalidPreset(String),

    #[error("invalid cel number: {0}")]
    InvalidCelNumber(String),

    #[error("invalid cut folder: {0}")]
    InvalidFolder(String),

    #[error("preset name conflict: {0}")]
    PresetConflict(String),

    #[error("not found: {0}")]
    NotFound(String),

    #[error("invalid XDTS file: {0}")]
    InvalidXdts(String),
}

/// Convenience result alias for `anime-checker`.
pub type Result<T> = std::result::Result<T, CheckerError>;
