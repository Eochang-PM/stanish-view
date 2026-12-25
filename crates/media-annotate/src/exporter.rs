//! Flat PNG export and the annotation overlay pass.
//!
//! [`FlatPngExporter`] renders an annotation layer over a base RGBA8
//! buffer and writes it as an RGBA8 PNG. [`AnnotationOverlayPass`] is
//! the canvas [`OverlayPass`] that composites the same layer in place.

use std::fs::{self, File};
use std::path::Path;

use viewer_core::annotation::AnnotationDoc;
use viewer_core::error::{MediaError, Result};
use viewer_core::media::PixelBuffer;
use viewer_core::traits::{MediaExporter, OverlayPass};

use crate::raster::{composite_over, render_annotation_layer};

/// Flat PNG exporter: renders the annotation layer for one frame over
/// a base image and writes a single RGBA8 PNG file.
#[derive(Debug, Clone)]
pub struct FlatPngExporter {
    supported: Vec<String>,
}

impl Default for FlatPngExporter {
    fn default() -> Self {
        Self {
            supported: vec!["png".to_string()],
        }
    }
}

impl FlatPngExporter {
    pub fn new() -> Self {
        Self::default()
    }
}

impl MediaExporter for FlatPngExporter {
    fn exporter_id(&self) -> &str {
        "flat-png"
    }

    fn display_name(&self) -> &str {
        "Flat PNG"
    }

    fn supported_extensions(&self) -> &[String] {
        &self.supported
    }

    fn export(
        &self,
        doc: &AnnotationDoc,
        frame: u64,
        base: &PixelBuffer,
        out_path: &Path,
    ) -> Result<()> {
        let layer = render_annotation_layer(doc, frame, base.width, base.height)?;
        let composited = composite_over(base, &layer)?;
        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        // The file handle is owned by the writer and dropped (closing
        // the file) before this function returns, on every path.
        let file = File::create(out_path)?;
        let mut encoder = png::Encoder::new(file, composited.width, composited.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|error| {
            MediaError::Annotation(format!(
                "FlatPngExporter: failed to start PNG encoding: {error}"
            ))
        })?;
        writer
            .write_image_data(&composited.rgba8)
            .map_err(|error| {
                MediaError::Annotation(format!(
                    "FlatPngExporter: failed to write PNG image data: {error}"
                ))
            })?;
        writer.finish().map_err(|error| {
            MediaError::Annotation(format!(
                "FlatPngExporter: failed to finish PNG encoding: {error}"
            ))
        })?;
        Ok(())
    }
}

/// Canvas overlay pass that draws the annotation layer for the
/// current frame onto a buffer in place.
#[derive(Debug, Clone)]
pub struct AnnotationOverlayPass {
    doc: AnnotationDoc,
}

impl AnnotationOverlayPass {
    pub fn new(doc: AnnotationDoc) -> Self {
        Self { doc }
    }

    pub fn set_doc(&mut self, doc: AnnotationDoc) {
        self.doc = doc;
    }
}

impl OverlayPass for AnnotationOverlayPass {
    fn pass_id(&self) -> &str {
        "annotation-overlay"
    }

    fn draw_order(&self) -> i32 {
        100
    }

    fn enabled_by_default(&self) -> bool {
        true
    }

    fn render(&self, buffer: &mut PixelBuffer, frame: u64) -> Result<()> {
        let layer = render_annotation_layer(&self.doc, frame, buffer.width, buffer.height)?;
        let composited = composite_over(buffer, &layer)?;
        buffer.rgba8 = composited.rgba8;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{AnnotationStyle, PenTool};

    fn red_style() -> AnnotationStyle {
        AnnotationStyle {
            color: [255, 0, 0, 255],
            stroke_width: 3.0,
            ..AnnotationStyle::default()
        }
    }

    fn doc_with_center_dot() -> AnnotationDoc {
        let mut doc = AnnotationDoc::new();
        doc.add_item(
            PenTool
                .build_stroke(vec![[0.5, 0.5]], 0, 0, &red_style())
                .unwrap(),
        )
        .unwrap();
        doc
    }

    fn white_buffer(width: u32, height: u32) -> PixelBuffer {
        PixelBuffer::new(
            width,
            height,
            vec![255u8; width as usize * height as usize * 4],
        )
        .unwrap()
    }

    fn pixel(buffer: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let index = (y as usize * width as usize + x as usize) * 4;
        [
            buffer[index],
            buffer[index + 1],
            buffer[index + 2],
            buffer[index + 3],
        ]
    }

    #[test]
    fn exporter_default_id_and_extensions() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<FlatPngExporter>();
        let exporter = FlatPngExporter::default();
        assert_eq!(exporter.exporter_id(), "flat-png");
        assert_eq!(exporter.display_name(), "Flat PNG");
        assert_eq!(exporter.supported_extensions(), &["png".to_string()]);
        assert_eq!(
            FlatPngExporter::new().supported_extensions(),
            &["png".to_string()]
        );
        // Debug / Clone are part of the contract.
        let _ = format!("{exporter:?}");
        let _cloned = exporter.clone();
    }

    #[test]
    fn export_writes_rereadable_png_with_annotation() {
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("nested").join("deeper").join("out.png");
        let exporter = FlatPngExporter::default();
        exporter
            .export(&doc_with_center_dot(), 0, &white_buffer(21, 21), &out_path)
            .unwrap();
        assert!(out_path.is_file());

        let file = File::open(&out_path).unwrap();
        let decoder = png::Decoder::new(file);
        let mut reader = decoder.read_info().unwrap();
        assert_eq!(reader.info().width, 21);
        assert_eq!(reader.info().height, 21);
        assert_eq!(reader.info().color_type, png::ColorType::Rgba);
        assert_eq!(reader.info().bit_depth, png::BitDepth::Eight);
        let mut decoded = vec![0u8; reader.output_buffer_size()];
        let output_info = reader.next_frame(&mut decoded).unwrap();
        assert_eq!(output_info.width, 21);
        assert_eq!(output_info.height, 21);
        assert_eq!(
            pixel(&decoded, 21, 10, 10),
            [255, 0, 0, 255],
            "annotation centre"
        );
        assert_eq!(
            pixel(&decoded, 21, 0, 0),
            [255, 255, 255, 255],
            "base stays white"
        );
    }

    #[test]
    fn export_omits_other_frames() {
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("frame1.png");
        FlatPngExporter::default()
            .export(&doc_with_center_dot(), 1, &white_buffer(21, 21), &out_path)
            .unwrap();
        let file = File::open(&out_path).unwrap();
        let mut reader = png::Decoder::new(file).read_info().unwrap();
        let mut decoded = vec![0u8; reader.output_buffer_size()];
        reader.next_frame(&mut decoded).unwrap();
        assert_eq!(pixel(&decoded, 21, 10, 10), [255, 255, 255, 255]);
    }

    #[test]
    fn export_rejects_malformed_base_and_propagates_io() {
        let exporter = FlatPngExporter::default();
        let malformed = PixelBuffer {
            width: 2,
            height: 2,
            rgba8: vec![0; 3],
        };
        let error = exporter
            .export(
                &AnnotationDoc::new(),
                0,
                &malformed,
                Path::new("unused.png"),
            )
            .unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");

        let dir = tempfile::tempdir().unwrap();
        // Writing onto an existing directory is an I/O failure.
        let error = exporter
            .export(&AnnotationDoc::new(), 0, &white_buffer(2, 2), dir.path())
            .unwrap_err();
        assert!(matches!(error, MediaError::Io(_)), "got {error:?}");
    }

    #[test]
    fn overlay_pass_metadata_and_composition() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<AnnotationOverlayPass>();
        let pass = AnnotationOverlayPass::new(doc_with_center_dot());
        assert_eq!(pass.pass_id(), "annotation-overlay");
        assert_eq!(pass.draw_order(), 100);
        assert!(pass.enabled_by_default());

        let mut buffer = white_buffer(21, 21);
        pass.render(&mut buffer, 0).unwrap();
        assert_eq!(pixel(&buffer.rgba8, 21, 10, 10), [255, 0, 0, 255]);
        assert_eq!(pixel(&buffer.rgba8, 21, 0, 0), [255, 255, 255, 255]);

        // Frame 1 has no items: the buffer must stay unchanged.
        let mut buffer = white_buffer(21, 21);
        pass.render(&mut buffer, 1).unwrap();
        assert!(buffer
            .rgba8
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [255, 255, 255, 255]));

        // set_doc swaps the document used by later renders.
        let mut pass = AnnotationOverlayPass::new(AnnotationDoc::new());
        let mut buffer = white_buffer(21, 21);
        pass.render(&mut buffer, 0).unwrap();
        assert_eq!(pixel(&buffer.rgba8, 21, 10, 10), [255, 255, 255, 255]);
        pass.set_doc(doc_with_center_dot());
        pass.render(&mut buffer, 0).unwrap();
        assert_eq!(pixel(&buffer.rgba8, 21, 10, 10), [255, 0, 0, 255]);
    }

    #[test]
    fn overlay_pass_rejects_malformed_buffer_without_panic() {
        let pass = AnnotationOverlayPass::new(doc_with_center_dot());
        let mut malformed = PixelBuffer {
            width: 2,
            height: 2,
            rgba8: vec![0; 3],
        };
        let error = pass.render(&mut malformed, 0).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
        assert_eq!(malformed.rgba8.len(), 3, "buffer must be left untouched");

        let mut zero = PixelBuffer {
            width: 0,
            height: 2,
            rgba8: Vec::new(),
        };
        let error = pass.render(&mut zero, 0).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
    }
}
