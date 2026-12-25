//! Sidecar persistence: `<media file>.ann.json` paths plus validated
//! save/load of [`AnnotationDoc`].

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use viewer_core::annotation::AnnotationDoc;
use viewer_core::error::{MediaError, Result};

const SIDECAR_SUFFIX: &str = ".ann.json";

/// Returns the sidecar path for `media_path`: the same directory with
/// `SIDECAR_SUFFIX` appended to the complete OS file name, preserving
/// every existing extension dot and non-UTF8 path data.
///
/// Examples: `cut01.png` → `cut01.png.ann.json`, `shot.001.png` →
/// `shot.001.png.ann.json`, `frame001` → `frame001.ann.json`.
pub fn sidecar_path_for(media_path: &Path) -> PathBuf {
    let suffix = OsString::from(SIDECAR_SUFFIX);
    match media_path.file_name() {
        Some(file_name) => {
            let mut name = OsString::from(file_name);
            name.push(&suffix);
            let parent = media_path.parent().unwrap_or_else(|| Path::new(""));
            let mut sidecar = parent.to_path_buf();
            sidecar.push(name);
            sidecar
        }
        // No file-name component (e.g. ".."): append to the whole path.
        None => {
            let mut name = media_path.as_os_str().to_os_string();
            name.push(&suffix);
            name.into()
        }
    }
}

fn doc_from_json(bytes: &[u8]) -> Result<AnnotationDoc> {
    let doc: AnnotationDoc = serde_json::from_slice(bytes)
        .map_err(|error| MediaError::Annotation(format!("sidecar JSON is invalid: {error}")))?;
    doc.validate()?;
    Ok(doc)
}

/// Validates `doc`, creates the parent directory when needed, and
/// writes pretty JSON, releasing the file handle immediately.
pub fn save_sidecar(path: &Path, doc: &AnnotationDoc) -> Result<()> {
    doc.validate()?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let json = serde_json::to_string_pretty(doc).map_err(|error| {
        MediaError::Annotation(format!("sidecar serialization failed: {error}"))
    })?;
    fs::write(path, json)?;
    Ok(())
}

/// Reads and validates a sidecar file. I/O failures stay
/// [`MediaError::Io`]; JSON and validation failures become
/// [`MediaError::Annotation`].
pub fn load_sidecar(path: &Path) -> Result<AnnotationDoc> {
    let bytes = fs::read(path)?;
    doc_from_json(&bytes)
}

/// Like [`load_sidecar`], but a missing file yields an empty document;
/// all other failures propagate unchanged.
pub fn load_sidecar_if_exists(path: &Path) -> Result<AnnotationDoc> {
    match fs::read(path) {
        Ok(bytes) => doc_from_json(&bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(AnnotationDoc::new()),
        Err(error) => Err(MediaError::Io(error)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    use viewer_core::annotation::{AnnotationItem, AnnotationKind};

    use crate::tools::{single_frame_item, AnnotationStyle, PenTool};

    #[test]
    fn sidecar_path_preserves_full_file_name() {
        let dir = Path::new("media");
        // Extension is preserved; the suffix appends after it.
        assert_eq!(
            sidecar_path_for(&dir.join("shot.png")),
            PathBuf::from("media/shot.png.ann.json")
        );
        // Same base name, different extension: no truncation at the dot.
        assert_eq!(
            sidecar_path_for(&dir.join("shot.psd")),
            PathBuf::from("media/shot.psd.ann.json")
        );
        // Multiple dots keep every component.
        assert_eq!(
            sidecar_path_for(&dir.join("shot.001.png")),
            PathBuf::from("media/shot.001.png.ann.json")
        );
        // No extension at all.
        assert_eq!(
            sidecar_path_for(&dir.join("frame001")),
            PathBuf::from("media/frame001.ann.json")
        );
        // Bare relative name stays relative.
        assert_eq!(
            sidecar_path_for(Path::new("cut01.png")),
            PathBuf::from("cut01.png.ann.json")
        );
    }

    #[cfg(unix)]
    fn non_utf8_file_name() -> OsString {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(vec![b'c', b'u', b't', 0xFF, b't', b'.', b'p', b'n', b'g'])
    }

    #[cfg(windows)]
    fn non_utf8_file_name() -> OsString {
        use std::os::windows::ffi::OsStringExt;
        // UTF-16 with a lone surrogate: valid on Windows, invalid UTF-8.
        OsString::from_wide(&[0x63, 0x75, 0x74, 0xD800, 0x74, 0x2E, 0x70, 0x6E, 0x67])
    }

    #[test]
    fn sidecar_path_preserves_non_utf8_file_name() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join(non_utf8_file_name());
        let sidecar = sidecar_path_for(&media);
        let file_name = sidecar.file_name().expect("sidecar has a file name");
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert_eq!(
                file_name.as_bytes(),
                &[
                    b'c', b'u', b't', 0xFF, b't', b'.', b'p', b'n', b'g', b'.', b'a', b'n', b'n',
                    b'.', b'j', b's', b'o', b'n'
                ]
            );
        }
        #[cfg(windows)]
        {
            // The expected name itself carries the lone surrogate; any
            // lossy UTF-8 round trip inside sidecar_path_for would break
            // this equality.
            let mut expected = non_utf8_file_name();
            expected.push(".ann.json");
            assert_eq!(file_name, expected.as_os_str());
        }
        // The sidecar stays inside the same directory as the media file.
        assert_eq!(sidecar.parent(), Some(dir.path()));
    }

    fn sample_doc() -> AnnotationDoc {
        let mut doc = AnnotationDoc::new();
        doc.add_item(
            PenTool
                .build_stroke(
                    vec![[0.0, 0.0], [0.25, 0.5], [1.0, 1.0]],
                    0,
                    100,
                    &AnnotationStyle::default(),
                )
                .unwrap(),
        )
        .unwrap();
        doc.add_item(
            single_frame_item(
                AnnotationKind::Text {
                    position: [0.5, 0.5],
                    text: "memo".into(),
                    font_size: Some(24.0),
                },
                10,
                Some(&AnnotationStyle {
                    color: [0, 0, 0, 255],
                    stroke_width: 1.5,
                    ..AnnotationStyle::default()
                }),
            )
            .unwrap(),
        )
        .unwrap();
        doc
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("clip.png");
        let sidecar = sidecar_path_for(&media);
        let doc = sample_doc();

        save_sidecar(&sidecar, &doc).unwrap();
        assert!(sidecar.is_file());
        let loaded = load_sidecar(&sidecar).unwrap();
        assert_eq!(loaded, doc);
        loaded.validate().unwrap();
        // Pretty-printed JSON: the file contains real newlines.
        let raw = fs::read_to_string(&sidecar).unwrap();
        assert!(raw.contains('\n'), "sidecar should be pretty-printed");
    }

    #[test]
    fn save_creates_missing_parent_directories() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir
            .path()
            .join("nested")
            .join("deeper")
            .join("shot.psd.ann.json");
        assert!(!sidecar.parent().unwrap().exists());
        save_sidecar(&sidecar, &AnnotationDoc::new()).unwrap();
        assert!(sidecar.is_file());
        assert!(load_sidecar(&sidecar).unwrap().items.is_empty());
    }

    #[test]
    fn save_rejects_invalid_doc_before_touching_disk() {
        let dir = tempfile::tempdir().unwrap();
        let sidecar = dir.path().join("bad.png.ann.json");
        let mut doc = AnnotationDoc::new();
        doc.items.push(AnnotationItem {
            kind: AnnotationKind::Stroke {
                points: vec![[0.0, 0.0]],
            },
            start: 10,
            end: 9, // inverted range fails doc.validate()
            schema_version: 1,
            extensions: BTreeMap::new(),
        });
        let error = save_sidecar(&sidecar, &doc).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
        assert!(!sidecar.exists(), "no file should be written");
    }

    #[test]
    fn load_missing_file_is_io_error_but_optional_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("absent.png.ann.json");

        let error = load_sidecar(&missing).unwrap_err();
        assert!(matches!(error, MediaError::Io(_)), "got {error:?}");

        let empty = load_sidecar_if_exists(&missing).unwrap();
        assert_eq!(empty, AnnotationDoc::new());
        assert!(empty.items.is_empty());
    }

    #[test]
    fn load_rejects_malformed_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("broken.png.ann.json");
        fs::write(&path, "{ not json at all").unwrap();

        let error = load_sidecar(&path).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
        // load_sidecar_if_exists must not hide non-NotFound errors.
        let hidden = load_sidecar_if_exists(&path).unwrap_err();
        assert!(
            matches!(hidden, MediaError::Annotation(_)),
            "got {hidden:?}"
        );
    }

    #[test]
    fn load_rejects_out_of_range_coordinates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oob.png.ann.json");
        fs::write(
            &path,
            r#"{"items":[{"kind":{"Stroke":{"points":[[1.5,0.0]]}},"start":0,"end":0}]}"#,
        )
        .unwrap();

        let error = load_sidecar(&path).unwrap_err();
        assert!(matches!(error, MediaError::Annotation(_)), "got {error:?}");
    }

    #[test]
    fn load_accepts_minimal_json_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("minimal.png.ann.json");
        fs::write(&path, r#"{"items": []}"#).unwrap();
        let doc = load_sidecar(&path).unwrap();
        assert_eq!(doc.schema_version, 1);
        assert!(doc.items.is_empty());
    }
}
