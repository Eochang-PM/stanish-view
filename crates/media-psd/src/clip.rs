//! Read-only CLIP STUDIO PAINT (`.clip`) decoder mapped into [`PsdDocument`].
//!
//! Stage 1 extracts the embedded `CanvasPreview` PNG saved by CLIP STUDIO PAINT
//! itself so untouched `.clip` files render with 100% visual fidelity.
//! Stage 2 reads the layer tree and decodes raster layers so the layer panel can
//! toggle visibility, adjust opacity, and re-composite just like PSD.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, Read, Seek};
use std::path::Path;

use clipfile::{BlendMode, ClipFile, Layer, LayerTree, Limits};
use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;

use crate::types::{PsdBlendMode, PsdDocument, PsdHeader, PsdLayer, PsdLayerSection};

/// Generous safety limits suitable for high-resolution studio illustrations
/// (up to 64 MiB preview PNG).
fn studio_clip_limits() -> Limits {
    Limits::default().with_max_preview_bytes(64 * 1024 * 1024)
}

fn map_clip_error(context: &str, err: clipfile::Error) -> MediaError {
    MediaError::Decoder(format!("CLIP {context}: {err}"))
}

fn extract_clip_preview_png<R: Read + Seek>(reader: R) -> Result<Box<[u8]>> {
    let mut clip = ClipFile::open(reader).map_err(|e| map_clip_error("open", e))?;
    let database = clip
        .open_database()
        .map_err(|e| map_clip_error("database", e))?;
    let document = clip
        .read_document()
        .map_err(|e| map_clip_error("document", e))?;
    let canvas = document
        .canvases()
        .first()
        .ok_or_else(|| MediaError::Decoder("CLIP file contains no canvas".into()))?;
    let preview = database
        .canvas_preview(canvas.id(), studio_clip_limits())
        .map_err(|e| map_clip_error("canvas_preview", e))?
        .ok_or_else(|| MediaError::Decoder("CLIP file has no CanvasPreview image".into()))?;
    Ok(preview.into_data())
}

fn decode_preview_png(png_bytes: &[u8]) -> Result<PixelBuffer> {
    let decoded = image::load_from_memory(png_bytes)
        .map_err(|e| MediaError::Decoder(format!("CLIP CanvasPreview PNG decode: {e}")))?
        .into_rgba8();
    let (width, height) = decoded.dimensions();
    PixelBuffer::new(width, height, decoded.into_raw())
}

/// Decodes the embedded `CanvasPreview` PNG from any seekable `.clip` reader (Stage 1).
pub fn read_clip_preview_reader<R: Read + Seek>(reader: R) -> Result<PixelBuffer> {
    let png_bytes = extract_clip_preview_png(reader)?;
    decode_preview_png(&png_bytes)
}

/// Decodes the embedded `CanvasPreview` PNG from raw `.clip` bytes (Stage 1).
pub fn read_clip_preview_bytes(bytes: &[u8]) -> Result<PixelBuffer> {
    read_clip_preview_reader(Cursor::new(bytes))
}

/// Stage 1 streaming `.clip` preview reader: opens `path` with a buffered
/// seekable reader so `clipfile` jumps directly to `CHNKSQLi` without reading
/// large `CHNKExta` raster layer chunks (critical on SMB/NAS and large files).
/// Closes the OS file handle before PNG decoding (AGENTS.md invariant 5).
pub fn read_clip_preview_file(path: &Path) -> Result<(PixelBuffer, u64)> {
    let (png_bytes, file_size) = {
        let file = File::open(path)?;
        let file_size = file.metadata()?.len();
        let reader = BufReader::with_capacity(128 * 1024, file);
        let png_bytes = extract_clip_preview_png(reader)?;
        (png_bytes, file_size)
    };
    let buffer = decode_preview_png(&png_bytes)?;
    Ok((buffer, file_size))
}

fn map_blend_mode(mode: BlendMode) -> PsdBlendMode {
    if mode == BlendMode::NORMAL {
        PsdBlendMode::Normal
    } else if mode == BlendMode::MULTIPLY {
        PsdBlendMode::Multiply
    } else if mode == BlendMode::SCREEN {
        PsdBlendMode::Screen
    } else if mode == BlendMode::OVERLAY {
        PsdBlendMode::Overlay
    } else if mode == BlendMode::DARKEN {
        PsdBlendMode::Darken
    } else if mode == BlendMode::LIGHTEN {
        PsdBlendMode::Lighten
    } else if mode == BlendMode::COLOR_DODGE {
        PsdBlendMode::ColorDodge
    } else if mode == BlendMode::COLOR_BURN {
        PsdBlendMode::ColorBurn
    } else if mode == BlendMode::ADD || mode == BlendMode::ADD_GLOW {
        PsdBlendMode::LinearDodge
    } else if mode == BlendMode::PASS_THROUGH {
        PsdBlendMode::PassThrough
    } else {
        PsdBlendMode::Normal
    }
}

fn opacity_to_u8(raw_opacity: i64) -> u8 {
    // CLIP STUDIO PAINT stores LayerOpacity in 0..=256 (256 == 100%).
    let clamped = raw_opacity.clamp(0, 256);
    if clamped >= 256 {
        255
    } else {
        ((clamped * 255 + 128) / 256).clamp(0, 255) as u8
    }
}

/// Decodes a `.clip` file's layer hierarchy and raster layers into a
/// [`PsdDocument`] (Stage 2) so the existing layer panel and compositor work
/// identically to PSD.
pub fn read_clip_document_bytes(bytes: &[u8]) -> Result<PsdDocument> {
    let limits = studio_clip_limits();
    let mut clip = ClipFile::open(Cursor::new(bytes)).map_err(|e| map_clip_error("open", e))?;
    let database = clip
        .open_database()
        .map_err(|e| map_clip_error("database", e))?;
    let document = clip
        .read_document()
        .map_err(|e| map_clip_error("document", e))?;
    let canvas = document
        .canvases()
        .first()
        .ok_or_else(|| MediaError::Decoder("CLIP file contains no canvas".into()))?;

    let mut width = u32::try_from(canvas.width().round().max(0.0) as i64).unwrap_or(0);
    let mut height = u32::try_from(canvas.height().round().max(0.0) as i64).unwrap_or(0);
    if width == 0 || height == 0 {
        if let Ok(Some(preview)) = database.canvas_preview(canvas.id(), limits) {
            if let Ok(decoded) = image::load_from_memory(&preview.into_data()) {
                width = decoded.width();
                height = decoded.height();
            }
        }
    }
    if width == 0 || height == 0 {
        return Err(MediaError::Decoder(
            "CLIP canvas dimensions are zero".into(),
        ));
    }

    let layer_map: HashMap<i64, &Layer> = document
        .layers()
        .iter()
        .map(|layer| (layer.id(), layer))
        .collect();

    // `clipfile::LayerTree` yields `root_children()` and `children_of()` in
    // bottom-to-top stacking order, matching Photoshop's storage order
    // `[FolderDivider, children..., OpenFolder]` directly.
    let mut layers: Vec<PsdLayer> = Vec::new();
    let tree = document.layer_tree(canvas.id());

    #[allow(clippy::too_many_arguments)]
    fn visit_node(
        clip: &mut ClipFile<Cursor<&[u8]>>,
        database: &clipfile::Database,
        layer_map: &HashMap<i64, &Layer>,
        tree: &LayerTree,
        node_id: i64,
        canvas_w: u32,
        canvas_h: u32,
        out: &mut Vec<PsdLayer>,
    ) {
        let Some(&layer) = layer_map.get(&node_id) else {
            return;
        };
        let children = tree.children_of(node_id).unwrap_or(&[]);
        let is_folder = !children.is_empty() || layer.is_folder();
        let name = layer.name().unwrap_or("Layer").to_owned();
        let opacity = opacity_to_u8(layer.opacity());
        let visible = layer.is_visible();
        let clipping = layer.is_clipped();
        let blend_mode = map_blend_mode(layer.blend_mode());

        if is_folder {
            out.push(PsdLayer {
                name: format!("</{name}>"),
                top: 0,
                left: 0,
                bottom: 0,
                right: 0,
                opacity: 255,
                clipping: false,
                blend_mode: PsdBlendMode::Normal,
                visible: true,
                section: PsdLayerSection::FolderDivider,
                pixels: None,
                mask: None,
                raw_effects: None,
            });
            for &child_id in children {
                visit_node(
                    clip, database, layer_map, tree, child_id, canvas_w, canvas_h, out,
                );
            }
            out.push(PsdLayer {
                name,
                top: 0,
                left: 0,
                bottom: 0,
                right: 0,
                opacity,
                clipping,
                blend_mode,
                visible,
                section: PsdLayerSection::OpenFolder,
                pixels: None,
                mask: None,
                raw_effects: None,
            });
            return;
        }

        // Content layer: decode raster bitmap if available.
        let mut pixels: Option<PixelBuffer> = None;
        let mut top = 0i32;
        let mut left = 0i32;
        let mut bottom = 0i32;
        let mut right = 0i32;
        let mut unsupported_marker: Option<Vec<u8>> = None;

        if let Ok(Some(source)) = database.layer_raster_source(layer.id()) {
            match clip.decode_raster(database, &source) {
                Ok(raster) => {
                    let dynamic = raster.into_dynamic_image();
                    let rgba = dynamic.into_rgba8();
                    let (rw, rh) = rgba.dimensions();
                    if rw > 0 && rh > 0 {
                        if let Ok(buf) = PixelBuffer::new(rw, rh, rgba.into_raw()) {
                            pixels = Some(buf);
                            top = 0;
                            left = 0;
                            right = i32::try_from(rw).unwrap_or(canvas_w as i32);
                            bottom = i32::try_from(rh).unwrap_or(canvas_h as i32);
                        }
                    }
                }
                Err(_) => {
                    unsupported_marker = Some(vec![1]);
                }
            }
        } else {
            // Non-raster layer (vector without raster cache, 3D, correction, paper, etc.).
            unsupported_marker = Some(vec![1]);
        }

        out.push(PsdLayer {
            name,
            top,
            left,
            bottom,
            right,
            opacity,
            clipping,
            blend_mode,
            visible,
            section: PsdLayerSection::Content,
            pixels,
            mask: None,
            raw_effects: unsupported_marker,
        });
    }

    if let Some(tree) = tree {
        for &root_id in tree.root_children() {
            visit_node(
                &mut clip,
                &database,
                &layer_map,
                tree,
                root_id,
                width,
                height,
                &mut layers,
            );
        }
    }

    Ok(PsdDocument {
        header: PsdHeader {
            width,
            height,
            channels: 4,
            depth: 8,
            color_mode: 3,
        },
        layers,
        composite_preview: None,
        icc_profile: None,
    })
}
