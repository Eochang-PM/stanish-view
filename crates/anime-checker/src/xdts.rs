#![forbid(unsafe_code)]

//! Exchange Digital Time Sheet (`.xdts`, version 5) exporter.
//!
//! Conforms to the official CELSYS / Toei Animation XDTS specification:
//! - Line 1: `exchangeDigitalTimeSheet Save Data`
//! - Line 2+: Pretty-printed JSON (`version: 5`, `fieldId: 0` for Cell tracks,
//!   `trackNo: 0` = bottommost layer in Z-order, 0-based `frame` indices,
//!   `SYMBOL_NULL_CELL` for blank/empty cell marks).

use std::collections::BTreeMap;
use std::path::Path;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::error::{CheckerError, Result};
use crate::model::{CelNumber, TrackId};
use crate::timeline::{CellMark, TimelineTrack};

/// Mandatory first line of every `.xdts` file.
pub const XDTS_HEADER_LINE: &str = "exchangeDigitalTimeSheet Save Data";

/// Official XDTS format version (`5`).
pub const XDTS_VERSION: u32 = 5;

/// Standard file extension for XDTS exports.
pub const XDTS_FILE_EXTENSION: &str = ".xdts";

/// Official XDTS Cell field ID (`0` = Cell).
pub const XDTS_FIELD_CELL: u32 = 0;

/// Official XDTS blank/empty cell instruction symbol (`×`).
pub const XDTS_SYMBOL_NULL_CELL: &str = "SYMBOL_NULL_CELL";

/// Official XDTS hold/inbetween continuation symbols (skipped on sparse timeline import).
pub const XDTS_SYMBOL_HYPHEN: &str = "SYMBOL_HYPHEN";
pub const XDTS_SYMBOL_TICK_1: &str = "SYMBOL_TICK_1";
pub const XDTS_SYMBOL_TICK_2: &str = "SYMBOL_TICK_2";

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct XdtsHeader {
    #[serde(default)]
    pub cut: String,
    #[serde(default)]
    pub scene: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct XdtsFrameData {
    #[serde(default)]
    pub id: u32,
    #[serde(default)]
    pub values: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct XdtsFrame {
    #[serde(default)]
    pub data: Vec<XdtsFrameData>,
    #[serde(default)]
    pub frame: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XdtsTrack {
    #[serde(default)]
    pub frames: Vec<XdtsFrame>,
    #[serde(default)]
    pub track_no: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XdtsField {
    #[serde(default)]
    pub field_id: u32,
    #[serde(default)]
    pub tracks: Vec<XdtsTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XdtsTimeTableHeader {
    #[serde(default)]
    pub field_id: u32,
    #[serde(default)]
    pub names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XdtsTimeTable {
    #[serde(default)]
    pub duration: u32,
    #[serde(default)]
    pub fields: Vec<XdtsField>,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub time_table_headers: Vec<XdtsTimeTableHeader>,
}

/// Top-level XDTS v5 JSON document (written starting on line 2 after [`XDTS_HEADER_LINE`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct XdtsDocument {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<XdtsHeader>,
    #[serde(default)]
    pub time_tables: Vec<XdtsTimeTable>,
    #[serde(default)]
    pub version: u32,
}

/// One parsed cell track from an `.xdts` time table, ready for user-confirmed mapping
/// onto the loaded cut's tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedXdtsTrack {
    pub track_no: u32,
    pub name: String,
    pub marks: BTreeMap<u32, CellMark>,
    pub skipped_entries: usize,
}

/// One parsed time table inside an `.xdts` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedXdtsTable {
    pub name: String,
    pub duration: u32,
    pub tracks: Vec<ParsedXdtsTrack>,
}

/// Parsed representation of an imported `.xdts` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedXdts {
    pub cut: Option<String>,
    pub scene: Option<String>,
    pub tables: Vec<ParsedXdtsTable>,
}

/// Extracts up to 4 consecutive ASCII digits from a cut name for the optional
/// `header.cut` field (matching schema pattern `\d{1,4}`).
fn extract_cut_digits(cut_name: &str) -> Option<String> {
    let mut digits = String::new();
    for ch in cut_name.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            if digits.len() == 4 {
                break;
            }
        } else if !digits.is_empty() {
            break;
        }
    }
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

/// Builds a spec-compliant [`XdtsDocument`] from bottom-to-top Z-ordered cel tracks.
///
/// Each element in `ordered_tracks` is `(track_name, Option<&TimelineTrack>)`, where
/// index `0` is the bottommost layer (`trackNo: 0` per XDTS spec note ※6).
pub fn build_xdts_document(
    cut_name: &str,
    duration: u32,
    ordered_tracks: &[(&str, Option<&TimelineTrack>)],
) -> XdtsDocument {
    let duration = duration.max(1);
    let mut names = Vec::with_capacity(ordered_tracks.len());
    let mut tracks = Vec::with_capacity(ordered_tracks.len());

    for (idx, (track_name, track_timeline)) in ordered_tracks.iter().enumerate() {
        names.push((*track_name).to_owned());
        let mut frames = Vec::new();
        if let Some(tl) = track_timeline {
            for (&frame, mark) in &tl.marks {
                if frame >= duration {
                    continue;
                }
                let value = match mark {
                    CellMark::Cel(num) => num.to_string(),
                    CellMark::Blank => XDTS_SYMBOL_NULL_CELL.to_owned(),
                };
                frames.push(XdtsFrame {
                    data: vec![XdtsFrameData {
                        id: 0,
                        values: vec![value],
                    }],
                    frame,
                });
            }
        }
        tracks.push(XdtsTrack {
            frames,
            track_no: idx as u32,
        });
    }

    let header = extract_cut_digits(cut_name).map(|cut| XdtsHeader {
        cut,
        scene: "1".to_owned(),
    });

    XdtsDocument {
        header,
        time_tables: vec![XdtsTimeTable {
            duration,
            fields: vec![XdtsField {
                field_id: XDTS_FIELD_CELL,
                tracks,
            }],
            name: cut_name.to_owned(),
            time_table_headers: vec![XdtsTimeTableHeader {
                field_id: XDTS_FIELD_CELL,
                names,
            }],
        }],
        version: XDTS_VERSION,
    }
}

/// Parses one XDTS cell instruction value string into an optional [`CellMark`].
///
/// - `SYMBOL_NULL_CELL` or empty string -> `Ok(Some(CellMark::Blank))`
/// - `SYMBOL_HYPHEN` / `SYMBOL_TICK_1` / `SYMBOL_TICK_2` -> `Ok(None)` (hold/inbetween; skipped)
/// - `"1"`, `"001"`, `"2a"`, `"A001"`, `"AL_2b"` -> `Ok(Some(CellMark::Cel(...)))`
/// - Unrecognized text -> `Err(CheckerError::InvalidXdts(...))` so the caller can skip and count it cleanly.
pub fn parse_xdts_cell_value(raw: &str) -> Result<Option<CellMark>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(XDTS_SYMBOL_NULL_CELL) {
        return Ok(Some(CellMark::Blank));
    }
    if trimmed.eq_ignore_ascii_case(XDTS_SYMBOL_HYPHEN)
        || trimmed.eq_ignore_ascii_case(XDTS_SYMBOL_TICK_1)
        || trimmed.eq_ignore_ascii_case(XDTS_SYMBOL_TICK_2)
    {
        return Ok(None);
    }
    if let Ok(cel) = CelNumber::from_str(trimmed) {
        return Ok(Some(CellMark::Cel(cel)));
    }
    // Some tools prefix the cel number with the layer name (e.g. "A001", "AL_2a").
    if let Some(digit_pos) = trimmed.find(|c: char| c.is_ascii_digit()) {
        let prefix = &trimmed[..digit_pos];
        if prefix
            .chars()
            .all(|c| c.is_ascii_alphabetic() || c == '_' || c == '-')
        {
            if let Ok(cel) = CelNumber::from_str(&trimmed[digit_pos..]) {
                return Ok(Some(CellMark::Cel(cel)));
            }
        }
    }
    Err(CheckerError::InvalidXdts(format!(
        "unrecognized XDTS cell value: '{trimmed}'"
    )))
}

/// Parses raw `.xdts` text (stripping optional UTF-8 BOM and mandatory header line)
/// into a [`ParsedXdts`] structure.
pub fn parse_xdts_str(raw: &str) -> Result<ParsedXdts> {
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let json_body = if let Some((first_line, rest)) = stripped.split_once('\n') {
        let first = first_line.trim_end_matches('\r').trim();
        if first == XDTS_HEADER_LINE {
            rest
        } else if first.starts_with('{') {
            stripped
        } else {
            return Err(CheckerError::InvalidXdts(format!(
                "Invalid XDTS header line: expected '{XDTS_HEADER_LINE}'"
            )));
        }
    } else {
        return Err(CheckerError::InvalidXdts(
            "XDTS file is empty or missing JSON body".into(),
        ));
    };

    let doc: XdtsDocument = serde_json::from_str(json_body)?;
    if doc.time_tables.is_empty() {
        return Err(CheckerError::InvalidXdts(
            "XDTS file contains no timeTables".into(),
        ));
    }

    let mut tables = Vec::with_capacity(doc.time_tables.len());
    for (tt_idx, tt) in doc.time_tables.into_iter().enumerate() {
        let header_names: Vec<String> = tt
            .time_table_headers
            .iter()
            .find(|h| h.field_id == XDTS_FIELD_CELL)
            .map(|h| h.names.clone())
            .unwrap_or_default();

        let cell_tracks: Vec<XdtsTrack> = tt
            .fields
            .into_iter()
            .find(|f| f.field_id == XDTS_FIELD_CELL)
            .map(|f| f.tracks)
            .unwrap_or_default();

        let mut parsed_tracks = Vec::new();
        let mut by_track_no: BTreeMap<u32, XdtsTrack> = BTreeMap::new();
        for tr in cell_tracks {
            by_track_no.insert(tr.track_no, tr);
        }

        let total_slots = header_names.len().max(
            by_track_no
                .keys()
                .next_back()
                .map_or(0, |&k| k as usize + 1),
        );

        for idx in 0..total_slots {
            let track_no = idx as u32;
            let name = header_names
                .get(idx)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("Track {}", track_no + 1));

            let mut marks = BTreeMap::new();
            let mut skipped_entries = 0usize;
            if let Some(xdts_track) = by_track_no.remove(&track_no) {
                for frame_entry in xdts_track.frames {
                    let value_opt = frame_entry
                        .data
                        .iter()
                        .find(|d| d.id == 0)
                        .or_else(|| frame_entry.data.first())
                        .and_then(|d| d.values.first())
                        .map(String::as_str);
                    let Some(val) = value_opt else {
                        continue;
                    };
                    match parse_xdts_cell_value(val) {
                        Ok(Some(mark)) => {
                            marks.insert(frame_entry.frame, mark);
                        }
                        Ok(None) => {}
                        Err(_) => {
                            skipped_entries += 1;
                        }
                    }
                }
            }

            parsed_tracks.push(ParsedXdtsTrack {
                track_no,
                name,
                marks,
                skipped_entries,
            });
        }

        let max_mark_frame = parsed_tracks
            .iter()
            .filter_map(|t| t.marks.keys().next_back().copied())
            .max()
            .map_or(0, |f| f + 1);
        let duration = tt.duration.max(max_mark_frame).max(1);
        let table_name = if tt.name.trim().is_empty() {
            format!("Sheet {}", tt_idx + 1)
        } else {
            tt.name
        };

        tables.push(ParsedXdtsTable {
            name: table_name,
            duration,
            tracks: parsed_tracks,
        });
    }

    let (cut, scene) = match doc.header {
        Some(h) => (
            (!h.cut.trim().is_empty()).then_some(h.cut),
            (!h.scene.trim().is_empty()).then_some(h.scene),
        ),
        None => (None, None),
    };

    Ok(ParsedXdts { cut, scene, tables })
}

/// Reads and parses an `.xdts` file from disk.
pub fn parse_xdts_file(path: &Path) -> Result<ParsedXdts> {
    let raw = std::fs::read_to_string(path)?;
    parse_xdts_str(&raw)
}

/// Suggests an automatic mapping from each XDTS track name to a target `(TrackId, cel_name)`
/// in the currently loaded cut.
///
/// Pass 1 matches exact case-insensitive names (`A` -> `A`).
/// Pass 2 matches common LO/Genga naming differences such as `A` <-> `AL`, `A` <-> `A_LO`,
/// or `B` <-> `BL` when the target track is not already claimed.
pub fn suggest_xdts_track_mapping(
    xdts_tracks: &[ParsedXdtsTrack],
    cut_tracks: &[(TrackId, String)],
) -> Vec<Option<TrackId>> {
    let mut assignments: Vec<Option<TrackId>> = vec![None; xdts_tracks.len()];
    let mut claimed: Vec<TrackId> = Vec::new();

    // Pass 1: exact case-insensitive match
    for (idx, xtr) in xdts_tracks.iter().enumerate() {
        let xname = xtr.name.trim();
        if let Some((tid, _)) = cut_tracks
            .iter()
            .find(|(tid, cname)| !claimed.contains(tid) && cname.trim().eq_ignore_ascii_case(xname))
        {
            assignments[idx] = Some(*tid);
            claimed.push(*tid);
        }
    }

    // Pass 2: fuzzy cel-stem match (e.g. XDTS "A" <-> Cut "AL", "A_LO", "A_genga")
    for (idx, xtr) in xdts_tracks.iter().enumerate() {
        if assignments[idx].is_some() {
            continue;
        }
        let x_norm = normalize_cel_stem(&xtr.name);
        if x_norm.is_empty() {
            continue;
        }
        if let Some((tid, _)) = cut_tracks.iter().find(|(tid, cname)| {
            !claimed.contains(tid) && normalize_cel_stem(cname).eq_ignore_ascii_case(&x_norm)
        }) {
            assignments[idx] = Some(*tid);
            claimed.push(*tid);
        }
    }

    assignments
}

/// Extracts the base cel letter/stem by stripping common studio suffixes like
/// `L` / `LO` (when preceded by a single letter like `AL` -> `A`), or `_LO` / `_genga`.
fn normalize_cel_stem(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let head = trimmed
        .split(['_', '-', ' '])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_uppercase();
    if head.len() == 2 && head.ends_with('L') && head.chars().all(|c| c.is_ascii_alphabetic()) {
        return head[..1].to_owned();
    }
    if head.len() == 3 && head.ends_with("LO") && head.chars().all(|c| c.is_ascii_alphabetic()) {
        return head[..1].to_owned();
    }
    head
}

impl XdtsDocument {
    /// Serializes this document to the official `.xdts` text format
    /// (`exchangeDigitalTimeSheet Save Data\n{...}\n`).
    pub fn to_xdts_string(&self) -> Result<String> {
        let json = serde_json::to_string_pretty(self)?;
        Ok(format!("{XDTS_HEADER_LINE}\n{json}\n"))
    }

    /// Writes this document as UTF-8 `.xdts` text to `path`.
    pub fn save_to_file(&self, path: &Path) -> Result<()> {
        let text = self.to_xdts_string()?;
        std::fs::write(path, text)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crate::model::{CelNumber, TrackId};

    use super::*;

    #[test]
    fn xdts_serialization_has_official_header_line_and_valid_v5_json() {
        let mut marks_a = BTreeMap::new();
        marks_a.insert(0, CellMark::Cel(CelNumber::new(1, None::<&str>)));
        marks_a.insert(6, CellMark::Cel(CelNumber::new(2, Some("a"))));
        marks_a.insert(12, CellMark::Blank);
        marks_a.insert(72, CellMark::Cel(CelNumber::new(9, None::<&str>))); // outside duration=48

        let tl_a = TimelineTrack {
            track_id: TrackId(0),
            marks: marks_a,
        };
        let mut marks_b = BTreeMap::new();
        marks_b.insert(0, CellMark::Cel(CelNumber::new(1, None::<&str>)));
        let tl_b = TimelineTrack {
            track_id: TrackId(1),
            marks: marks_b,
        };

        let doc = build_xdts_document("C012_LO", 48, &[("A", Some(&tl_a)), ("B", Some(&tl_b))]);
        let raw = doc.to_xdts_string().expect("serialize xdts");

        let (first_line, body) = raw.split_once('\n').expect("header newline");
        assert_eq!(first_line, XDTS_HEADER_LINE);

        let parsed: XdtsDocument = serde_json::from_str(body).expect("parse xdts json");
        assert_eq!(parsed.version, 5);
        assert_eq!(
            parsed.header,
            Some(XdtsHeader {
                cut: "012".into(),
                scene: "1".into(),
            })
        );
        let tt = &parsed.time_tables[0];
        assert_eq!(tt.duration, 48);
        assert_eq!(tt.name, "C012_LO");
        assert_eq!(tt.time_table_headers[0].field_id, 0);
        assert_eq!(tt.time_table_headers[0].names, vec!["A", "B"]);
        assert_eq!(tt.fields[0].field_id, 0);
        assert_eq!(tt.fields[0].tracks[0].track_no, 0);
        assert_eq!(tt.fields[0].tracks[1].track_no, 1);

        let frames_a = &tt.fields[0].tracks[0].frames;
        assert_eq!(frames_a.len(), 3);
        assert_eq!(frames_a[0].frame, 0);
        assert_eq!(frames_a[0].data[0].values, vec!["1"]);
        assert_eq!(frames_a[1].frame, 6);
        assert_eq!(frames_a[1].data[0].values, vec!["2a"]);
        assert_eq!(frames_a[2].frame, 12);
        assert_eq!(frames_a[2].data[0].values, vec![XDTS_SYMBOL_NULL_CELL]);
    }

    #[test]
    fn xdts_extracts_cut_digits_within_schema_pattern() {
        assert_eq!(extract_cut_digits("C0042_genga"), Some("0042".into()));
        assert_eq!(extract_cut_digits("123456"), Some("1234".into()));
        assert_eq!(extract_cut_digits("NoDigitsHere"), None);
    }

    #[test]
    fn xdts_save_to_file_roundtrip() {
        let dir = std::env::temp_dir().join("stanish_xdts_test");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("c001.xdts");

        let doc = build_xdts_document("c001", 24, &[("A", None)]);
        doc.save_to_file(&file).expect("save xdts");

        let content = std::fs::read_to_string(&file).expect("read xdts");
        assert!(content.starts_with(XDTS_HEADER_LINE));
        let _ = std::fs::remove_file(&file);
    }

    #[test]
    fn xdts_parse_roundtrip_handles_symbols_prefixes_and_bom() {
        let raw = "\u{feff}exchangeDigitalTimeSheet Save Data\r\n{\
            \"version\": 5,\
            \"header\": { \"cut\": \"042\", \"scene\": \"3\" },\
            \"timeTables\": [{\
                \"duration\": 72,\
                \"name\": \"C042\",\
                \"timeTableHeaders\": [{ \"fieldId\": 0, \"names\": [\"A\", \"B\"] }],\
                \"fields\": [{\
                    \"fieldId\": 0,\
                    \"tracks\": [\
                        { \"trackNo\": 0, \"frames\": [\
                            { \"frame\": 0, \"data\": [{ \"id\": 0, \"values\": [\"A001\"] }] },\
                            { \"frame\": 3, \"data\": [{ \"id\": 0, \"values\": [\"SYMBOL_HYPHEN\"] }] },\
                            { \"frame\": 6, \"data\": [{ \"id\": 0, \"values\": [\"2a\"] }] },\
                            { \"frame\": 12, \"data\": [{ \"id\": 0, \"values\": [\"SYMBOL_NULL_CELL\"] }] }\
                        ]},\
                        { \"trackNo\": 1, \"frames\": [\
                            { \"frame\": 0, \"data\": [{ \"id\": 0, \"values\": [\"001\"] }] }\
                        ]}\
                    ]\
                }]\
            }]\
        }";

        let parsed = parse_xdts_str(raw).expect("parse xdts");
        assert_eq!(parsed.cut.as_deref(), Some("042"));
        assert_eq!(parsed.scene.as_deref(), Some("3"));
        assert_eq!(parsed.tables.len(), 1);
        let tt = &parsed.tables[0];
        assert_eq!(tt.duration, 72);
        assert_eq!(tt.tracks.len(), 2);
        assert_eq!(tt.tracks[0].name, "A");
        assert_eq!(tt.tracks[0].marks.len(), 3);
        assert_eq!(
            tt.tracks[0].marks.get(&0),
            Some(&CellMark::Cel(CelNumber::plain(1)))
        );
        assert_eq!(tt.tracks[0].marks.get(&3), None); // SYMBOL_HYPHEN skipped
        assert_eq!(
            tt.tracks[0].marks.get(&6),
            Some(&CellMark::Cel(CelNumber::new(2, Some("a"))))
        );
        assert_eq!(tt.tracks[0].marks.get(&12), Some(&CellMark::Blank));
        assert_eq!(tt.tracks[1].name, "B");
        assert_eq!(
            tt.tracks[1].marks.get(&0),
            Some(&CellMark::Cel(CelNumber::plain(1)))
        );
    }

    #[test]
    fn xdts_suggest_mapping_matches_exact_and_lo_suffixes() {
        let xdts_tracks = vec![
            ParsedXdtsTrack {
                track_no: 0,
                name: "A".into(),
                marks: BTreeMap::new(),
                skipped_entries: 0,
            },
            ParsedXdtsTrack {
                track_no: 1,
                name: "B".into(),
                marks: BTreeMap::new(),
                skipped_entries: 0,
            },
            ParsedXdtsTrack {
                track_no: 2,
                name: "C".into(),
                marks: BTreeMap::new(),
                skipped_entries: 0,
            },
            ParsedXdtsTrack {
                track_no: 3,
                name: "D".into(),
                marks: BTreeMap::new(),
                skipped_entries: 0,
            },
        ];
        let cut_tracks = vec![
            (TrackId(10), "AL".to_owned()),
            (TrackId(11), "B_LO".to_owned()),
            (TrackId(12), "C".to_owned()),
        ];

        let mapped = suggest_xdts_track_mapping(&xdts_tracks, &cut_tracks);
        assert_eq!(
            mapped,
            vec![
                Some(TrackId(10)),
                Some(TrackId(11)),
                Some(TrackId(12)),
                None
            ]
        );
    }
}
