//! Color reproduction metadata: matrix, range, transfer function, alpha
//! mode, and the schema-versioned [`ColorMetadata`] container.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Luminance/chroma matrix used for YUV → RGB conversion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ColorMatrix {
    #[default]
    Bt709,
    Bt601,
    Bt2020,
}

/// Luminance range: broadcast (TV, 16–235) or full (PC, 0–255).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ColorRange {
    #[default]
    Tv,
    Pc,
}

/// Electro-optical transfer function of the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TransferFunc {
    #[default]
    Srgb,
    Linear,
    Pq,
    Hlg,
}

/// Alpha compositing convention of the source pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum AlphaMode {
    #[default]
    Straight,
    Premultiplied,
}

impl ColorMatrix {
    /// Resolution heuristic (AGENTS.md invariant 4): HD and above use
    /// BT.709, anything smaller falls back to BT.601.
    pub fn resolve_default(width: u32, height: u32) -> Self {
        if width >= 1280 || height >= 720 {
            ColorMatrix::Bt709
        } else {
            ColorMatrix::Bt601
        }
    }
}

/// Schema-versioned color metadata block. Missing fields fall back to
/// [`Default`], and `schema_version` defaults to 1 so older sidecars
/// keep loading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ColorMetadata {
    pub schema_version: u32,
    pub matrix: ColorMatrix,
    pub range: ColorRange,
    pub transfer: TransferFunc,
    pub alpha: AlphaMode,
    pub extensions: BTreeMap<String, serde_json::Value>,
}

impl Default for ColorMetadata {
    fn default() -> Self {
        Self {
            schema_version: 1,
            matrix: ColorMatrix::default(),
            range: ColorRange::default(),
            transfer: TransferFunc::default(),
            alpha: AlphaMode::default(),
            extensions: BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_default_matrix_thresholds() {
        assert_eq!(ColorMatrix::resolve_default(1920, 1080), ColorMatrix::Bt709);
        assert_eq!(ColorMatrix::resolve_default(1280, 719), ColorMatrix::Bt709);
        assert_eq!(ColorMatrix::resolve_default(640, 720), ColorMatrix::Bt709);
        assert_eq!(ColorMatrix::resolve_default(1279, 719), ColorMatrix::Bt601);
        assert_eq!(ColorMatrix::resolve_default(640, 480), ColorMatrix::Bt601);
    }

    #[test]
    fn metadata_defaults() {
        let meta = ColorMetadata::default();
        assert_eq!(meta.schema_version, 1);
        assert_eq!(meta.matrix, ColorMatrix::Bt709);
        assert_eq!(meta.range, ColorRange::Tv);
        assert_eq!(meta.transfer, TransferFunc::Srgb);
        assert_eq!(meta.alpha, AlphaMode::Straight);
        assert!(meta.extensions.is_empty());
    }

    #[test]
    fn metadata_json_round_trip_and_partial_defaults() {
        let mut extensions = BTreeMap::new();
        extensions.insert("icc_profile".into(), serde_json::json!("base64..."));
        let meta = ColorMetadata {
            matrix: ColorMatrix::Bt2020,
            range: ColorRange::Pc,
            transfer: TransferFunc::Pq,
            alpha: AlphaMode::Premultiplied,
            extensions,
            ..Default::default()
        };
        let json = serde_json::to_string(&meta).unwrap();
        let back: ColorMetadata = serde_json::from_str(&json).unwrap();
        assert_eq!(back, meta);

        let partial: ColorMetadata = serde_json::from_str("{}").unwrap();
        assert_eq!(partial.schema_version, 1);
        assert_eq!(partial.matrix, ColorMatrix::Bt709);
        assert!(partial.extensions.is_empty());
    }
}
