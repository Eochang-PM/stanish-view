#![forbid(unsafe_code)]

//! Safe PSD binary I/O primitives for Studio Media Viewer.

pub mod clip;
pub mod codec;
pub mod composite;
pub mod effects;
pub mod reader;
pub mod types;
pub mod writer;

pub use clip::{
    read_clip_document_bytes, read_clip_preview_bytes, read_clip_preview_file,
    read_clip_preview_reader,
};

pub use codec::{
    packbits_decode, packbits_decode_into, packbits_encode, zip_decode, zip_predict_decode,
};
pub use composite::{
    blend_channel, composite_prepared_with_overrides, composite_visible,
    composite_visible_with_overrides, LayerCompositeCache, PreparedPsd,
};
pub use effects::{
    apply_layer_effects, parse_layer_effects, ColorOverlayEffect, DropShadowEffect, LayerEffects,
    OuterGlowEffect, StrokeEffect,
};
pub use reader::{
    read_psd_composite, read_psd_composite_bytes, read_psd_composite_reader,
    read_psd_composite_with_size, read_psd_document, read_psd_document_bytes,
    read_psd_document_layers_only_bytes, read_psd_header,
};
pub use types::{
    PsdBlendMode, PsdDecoder, PsdDocument, PsdHeader, PsdLayer, PsdLayerMask, PsdLayerSection,
};
pub use writer::{
    append_layers_to_psd, append_layers_to_psd_bytes, write_layered_psd, write_layered_psd_bytes,
    write_two_layer_psd, write_two_layer_psd_bytes, LayeredPsdExporter, TwoLayerPsdExporter,
};
