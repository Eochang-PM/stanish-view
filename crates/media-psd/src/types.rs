use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;
use viewer_core::traits::MediaDecoder;

fn rect_dimensions(top: i32, left: i32, bottom: i32, right: i32) -> (u32, u32) {
    let width = right
        .checked_sub(left)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0);
    let height = bottom
        .checked_sub(top)
        .and_then(|value| u32::try_from(value).ok())
        .unwrap_or(0);
    (width, height)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PsdBlendMode {
    #[default]
    Normal,
    PassThrough,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    LinearDodge,
}

impl PsdBlendMode {
    pub fn from_key(key: [u8; 4]) -> Self {
        match key {
            [0x6e, 0x6f, 0x72, 0x6d] => Self::Normal,
            [0x70, 0x61, 0x73, 0x73] => Self::PassThrough,
            [0x6d, 0x75, 0x6c, 0x20] => Self::Multiply,
            [0x73, 0x63, 0x72, 0x6e] => Self::Screen,
            [0x6f, 0x76, 0x65, 0x72] => Self::Overlay,
            [0x64, 0x61, 0x72, 0x6b] => Self::Darken,
            [0x6c, 0x69, 0x74, 0x65] => Self::Lighten,
            [0x64, 0x69, 0x76, 0x20] => Self::ColorDodge,
            [0x69, 0x64, 0x69, 0x76] => Self::ColorBurn,
            [0x6c, 0x64, 0x64, 0x67] => Self::LinearDodge,
            _ => Self::Normal,
        }
    }

    pub fn to_key(self) -> [u8; 4] {
        match self {
            Self::Normal => *b"norm",
            Self::PassThrough => *b"pass",
            Self::Multiply => *b"mul ",
            Self::Screen => *b"scrn",
            Self::Overlay => *b"over",
            Self::Darken => *b"dark",
            Self::Lighten => *b"lite",
            Self::ColorDodge => *b"div ",
            Self::ColorBurn => *b"idiv",
            Self::LinearDodge => *b"lddg",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum PsdLayerSection {
    #[default]
    Content = 0,
    OpenFolder = 1,
    ClosedFolder = 2,
    FolderDivider = 3,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PsdLayerMask {
    pub top: i32,
    pub left: i32,
    pub bottom: i32,
    pub right: i32,
    pub default_color: u8,
    pub flags: u8,
    pub data: Vec<u8>,
}

impl PsdLayerMask {
    pub fn is_disabled(&self) -> bool {
        (self.flags & 0x02) != 0
    }

    pub fn is_inverted(&self) -> bool {
        (self.flags & 0x04) != 0
    }

    pub fn rect_size(&self) -> (u32, u32) {
        rect_dimensions(self.top, self.left, self.bottom, self.right)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PsdHeader {
    pub width: u32,
    pub height: u32,
    pub channels: u16,
    pub depth: u16,
    pub color_mode: u16,
}

impl PsdHeader {
    pub fn validate(&self) -> Result<()> {
        if self.width == 0 || self.height == 0 {
            return Err(MediaError::Decoder(format!(
                "PSD dimensions must be greater than zero (got {}x{})",
                self.width, self.height
            )));
        }
        if self.depth != 8 {
            return Err(MediaError::UnsupportedFormat(format!(
                "unsupported PSD depth {} (only 8 is supported)",
                self.depth
            )));
        }
        if self.color_mode != 1 && self.color_mode != 3 {
            return Err(MediaError::UnsupportedFormat(format!(
                "unsupported PSD color mode {} (only Grayscale 1 and RGB 3 are supported)",
                self.color_mode
            )));
        }
        if (self.color_mode == 1 && self.channels == 0)
            || (self.color_mode == 3 && self.channels < 3)
        {
            return Err(MediaError::Decoder(format!(
                "invalid PSD channel count {} for color mode {}",
                self.channels, self.color_mode
            )));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct PsdLayer {
    pub name: String,
    pub top: i32,
    pub left: i32,
    pub bottom: i32,
    pub right: i32,
    pub opacity: u8,
    pub clipping: bool,
    pub blend_mode: PsdBlendMode,
    pub visible: bool,
    pub section: PsdLayerSection,
    pub pixels: Option<PixelBuffer>,
    pub mask: Option<PsdLayerMask>,
    pub raw_effects: Option<Vec<u8>>,
}

impl PsdLayer {
    pub fn rect_size(&self) -> (u32, u32) {
        rect_dimensions(self.top, self.left, self.bottom, self.right)
    }
}

#[derive(Debug, Clone)]
pub struct PsdDocument {
    pub header: PsdHeader,
    pub layers: Vec<PsdLayer>,
    pub composite_preview: Option<PixelBuffer>,
    pub icc_profile: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct PsdDecoder {
    supported: Vec<String>,
}

impl Default for PsdDecoder {
    fn default() -> Self {
        Self {
            supported: vec!["psd".to_string()],
        }
    }
}

impl PsdDecoder {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MediaDecoder for PsdDecoder {
    fn supported_extensions(&self) -> &[String] {
        &self.supported
    }

    fn can_handle(&self, magic_bytes: &[u8]) -> bool {
        magic_bytes.len() >= 6 && &magic_bytes[0..4] == b"8BPS" && magic_bytes[4..6] == [0, 1]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_mode_keys_round_trip() {
        let cases = [
            (PsdBlendMode::Normal, *b"norm"),
            (PsdBlendMode::PassThrough, *b"pass"),
            (PsdBlendMode::Multiply, *b"mul "),
            (PsdBlendMode::Screen, *b"scrn"),
            (PsdBlendMode::Overlay, *b"over"),
            (PsdBlendMode::Darken, *b"dark"),
            (PsdBlendMode::Lighten, *b"lite"),
            (PsdBlendMode::ColorDodge, *b"div "),
            (PsdBlendMode::ColorBurn, *b"idiv"),
            (PsdBlendMode::LinearDodge, *b"lddg"),
        ];
        for (mode, key) in cases {
            assert_eq!(mode.to_key(), key);
            assert_eq!(PsdBlendMode::from_key(key), mode);
        }
        assert_eq!(PsdBlendMode::from_key(*b"zzzz"), PsdBlendMode::Normal);
    }

    fn header(width: u32, height: u32, channels: u16, depth: u16, color_mode: u16) -> PsdHeader {
        PsdHeader {
            width,
            height,
            channels,
            depth,
            color_mode,
        }
    }

    #[test]
    fn header_validation_uses_required_error_variants() {
        assert!(header(2, 3, 4, 8, 3).validate().is_ok());
        assert!(matches!(
            header(0, 3, 4, 8, 3).validate(),
            Err(MediaError::Decoder(_))
        ));
        assert!(matches!(
            header(2, 3, 4, 16, 3).validate(),
            Err(MediaError::UnsupportedFormat(_))
        ));
        assert!(matches!(
            header(2, 3, 4, 8, 4).validate(),
            Err(MediaError::UnsupportedFormat(_))
        ));
        assert!(matches!(
            header(2, 3, 0, 8, 1).validate(),
            Err(MediaError::Decoder(_))
        ));
        assert!(matches!(
            header(2, 3, 2, 8, 3).validate(),
            Err(MediaError::Decoder(_))
        ));
    }

    #[test]
    fn decoder_contract_and_magic_detection() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PsdDecoder>();
        let decoder = PsdDecoder::new();
        assert_eq!(decoder.supported_extensions(), &["psd".to_string()]);
        assert!(decoder.can_handle(b"8BPS\0\x01"));
        assert!(!decoder.can_handle(b"8BPS\0\x02"));
        assert!(!decoder.can_handle(b"8BP"));
    }
}
