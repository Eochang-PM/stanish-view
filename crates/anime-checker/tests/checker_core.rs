use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anime_checker::{
    decode_checker_image, parse_cut_folder, AnchorMode, AsyncCheckerLoader, BlendMode, CelNumber,
    CellMark, CheckerError, CheckerImageCache, CheckerPreset, LayerTransform, LayerZOrder,
    MissingBaseFallback, PlaybackClock, PresetExportKind, PresetImportConflict, PresetMode,
    PresetStore, SheetBlockRect, SheetLayoutPreset, TimesheetLayout, TrackId, WorkStage,
    XSheetTimeline, ZLayerId, ZQuickPlacement, ZloId, PRESET_FILE_EXTENSION, PRESET_SCHEMA_VERSION,
};
use tempfile::TempDir;
use viewer_core::config::HardwareProfilePref;
use viewer_core::media::{PixelBuffer, RationalFps, SessionId};

fn touch(path: &Path) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, b"").unwrap();
}

/// Helper preset exercising custom roles, BG prefixes, TP timesheet dir, and ignore dirs
/// without relying on neutral public `NamingRules::default()`.
fn test_custom_studio_preset() -> CheckerPreset {
    let mut preset = CheckerPreset::default_lo_genga_6sec();
    preset.naming.roles = vec!["e".into(), "s".into(), "k".into()];
    preset.naming.bg_prefixes = vec!["BG".into(), "BOOK".into(), "LO".into(), "zLO".into()];
    preset.naming.tp_timesheet_dir = "_sheet".into();
    preset.naming.ignore_dirs.push("zold".into());
    preset
}

// ---------------------------------------------------------------------------
// 1. LO / Genga Parser edge cases
// ---------------------------------------------------------------------------

#[test]
fn lo_genga_parser_handles_all_required_filename_patterns() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    for name in [
        "LL_1.png",
        "CshitaL_1a.png",
        "CshitaL_1bS.png",
        "DEL_1k.png",
        "AL_1es.png",
        "zLO_1.png",
        "zLO_2e.png",
        "zzXX_QQ_000_ts1.psd",
        "zzXX_QQ_000_ts2.psd",
    ] {
        touch(&root.join(name));
    }

    let preset = test_custom_studio_preset();
    let cut = parse_cut_folder(root, &preset).unwrap();

    assert_eq!(cut.stage, WorkStage::Layout);
    assert_eq!(cut.timesheets.len(), 2);
    assert_eq!(cut.timesheets[0].page_number, 1);
    assert_eq!(cut.timesheets[1].page_number, 2);

    // LL_1 -> cel "L", number "1", base
    let track_l = cut.track_by_name("L").expect("track L");
    assert_eq!(track_l.default_blend, BlendMode::Multiply);
    let l1 = track_l.cel_sets.get(&CelNumber::plain(1)).expect("L 1");
    assert!(l1.has_base());
    assert!(!l1.has_corrections());

    // CshitaL_1a -> cel "Cshita", number "1a", base
    // CshitaL_1bS -> cel "Cshita", number "1b", role ["s"]
    let track_cshita = cut.track_by_name("Cshita").expect("track Cshita");
    let c1a = track_cshita
        .cel_sets
        .get(&CelNumber::new(1, Some("a")))
        .expect("Cshita 1a");
    assert!(c1a.has_base());
    let c1b = track_cshita
        .cel_sets
        .get(&CelNumber::new(1, Some("b")))
        .expect("Cshita 1b");
    assert!(c1b.is_correction_only());
    assert_eq!(c1b.layers[0].roles, vec!["s"]);

    // DEL_1k -> split into cel "D" and cel "E", number "1", role ["k"] (no isolated "DE" track)
    assert!(cut.track_by_name("DE").is_none());
    for cel_name in ["D", "E"] {
        let track = cut.track_by_name(cel_name).expect("split cel track");
        let cel1 = track.cel_sets.get(&CelNumber::plain(1)).expect("cel 1");
        assert_eq!(cel1.layers[0].roles, vec!["k"]);
        assert!(cel1.layers[0].path.ends_with("DEL_1k.png"));
    }

    // AL_1es -> cel "A", number "1", compound roles ["e", "s"]
    let track_a = cut.track_by_name("A").expect("track A");
    let a1 = track_a.cel_sets.get(&CelNumber::plain(1)).expect("A 1");
    assert_eq!(a1.layers[0].roles, vec!["e", "s"]);

    // zLO_1 & zLO_2e -> zLO items
    let zlo1 = cut.zlo_by_name("zLO_1").expect("zLO_1");
    assert!(zlo1.cel_set.has_base());
    let zlo2 = cut.zlo_by_name("zLO_2").expect("zLO_2");
    assert!(zlo2.cel_set.is_correction_only());
    assert_eq!(zlo2.cel_set.layers[0].roles, vec!["e"]);
}

#[test]
fn combined_cel_names_split_and_merge_with_existing_tracks_in_natural_order() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    for name in [
        "ABCL_1e.png",
        "AL_1.png",
        "AL_2a.png",
        "BL_1.png",
        "CL_2.png",
        "DEL_1k.png",
        "CshitaL_1.png",
        "BG_1.png",
    ] {
        touch(&root.join(name));
    }

    let preset = test_custom_studio_preset();
    let cut = parse_cut_folder(root, &preset).unwrap();

    // Isolated combined tracks must not be created.
    assert!(cut.track_by_name("ABC").is_none());
    assert!(cut.track_by_name("DE").is_none());

    // Track A integrates AL_1 + ABCL_1e into cel 1, and AL_2a as cel 2a.
    let track_a = cut.track_by_name("A").expect("track A");
    let a_nums: Vec<String> = track_a
        .sorted_numbers()
        .into_iter()
        .map(|n| n.to_string())
        .collect();
    assert_eq!(a_nums, vec!["1", "2a"]);
    let a1 = track_a.cel_sets.get(&CelNumber::plain(1)).unwrap();
    assert_eq!(a1.layers.len(), 2);
    assert!(a1.has_base());
    assert!(a1
        .layers
        .iter()
        .any(|l| l.path.ends_with("ABCL_1e.png") && l.roles == vec!["e"]));

    // Track B integrates BL_1 + ABCL_1e into cel 1.
    let track_b = cut.track_by_name("B").expect("track B");
    let b1 = track_b.cel_sets.get(&CelNumber::plain(1)).unwrap();
    assert_eq!(b1.layers.len(), 2);
    assert!(b1.layers.iter().any(|l| l.path.ends_with("ABCL_1e.png")));

    // Track C integrates ABCL_1e (cel 1) and CL_2 (cel 2) in natural order.
    let track_c = cut.track_by_name("C").expect("track C");
    let c_nums: Vec<String> = track_c
        .sorted_numbers()
        .into_iter()
        .map(|n| n.to_string())
        .collect();
    assert_eq!(c_nums, vec!["1", "2"]);

    // Tracks D and E both share DEL_1k.png.
    for cel_name in ["D", "E"] {
        let tr = cut.track_by_name(cel_name).expect("split track D/E");
        let c1 = tr.cel_sets.get(&CelNumber::plain(1)).unwrap();
        assert!(c1.layers[0].path.ends_with("DEL_1k.png"));
    }

    // Lowercase/mixed cel name `Cshita` is NOT split; `BG_1` stays a zLO item.
    assert!(cut.track_by_name("Cshita").is_some());
    assert!(cut.zlo_by_name("BG_1").is_some());
}

#[test]
fn lo_genga_parser_detects_genga_stage_for_gg_1() {
    let tmp = TempDir::new().unwrap();
    touch(&tmp.path().join("GG_1.png"));
    touch(&tmp.path().join("AG_2.png"));

    let preset = CheckerPreset::default_lo_genga_6sec();
    let cut = parse_cut_folder(tmp.path(), &preset).unwrap();

    assert_eq!(cut.stage, WorkStage::Genga);
    let track_g = cut.track_by_name("G").expect("track G");
    assert!(track_g.cel_sets.contains_key(&CelNumber::plain(1)));
    let track_a = cut.track_by_name("A").expect("track A");
    assert!(track_a.cel_sets.contains_key(&CelNumber::plain(2)));
}

// ---------------------------------------------------------------------------
// 2. Branch-vs-role conflict heuristic & manual override
// ---------------------------------------------------------------------------

#[test]
fn conflict_heuristic_distinguishes_sequential_branch_1e_from_uppercase_role_1e_and_supports_override(
) {
    let preset = test_custom_studio_preset();

    // Case A: `AL_1a..AL_1d` + lowercase `AL_1e.png` -> inferred as branch `1e` with `ambiguous = true`,
    // then manually overridden to role `["e"]` on cel `1`.
    let tmp_lower = TempDir::new().unwrap();
    let root_lower = tmp_lower.path();
    for name in [
        "AL_1a.png",
        "AL_1b.png",
        "AL_1c.png",
        "AL_1d.png",
        "AL_1e.png",
    ] {
        touch(&root_lower.join(name));
    }

    let mut cut_lower = parse_cut_folder(root_lower, &preset).unwrap();
    let track_a = cut_lower.track_by_name("A").expect("track A");

    let cel_1e = track_a
        .cel_sets
        .get(&CelNumber::new(1, Some("e")))
        .expect("1e inferred as branch");
    assert_eq!(cel_1e.layers.len(), 1);
    assert!(cel_1e.layers[0].is_base);
    assert!(cel_1e.layers[0].ambiguous);

    // Override `AL_1e.png` to be role `["e"]` on cel `1` (1-click UI fix).
    let path_1e = root_lower.join("AL_1e.png");
    cut_lower
        .override_entry_interpretation(&path_1e, CelNumber::plain(1), vec!["e".into()])
        .unwrap();

    let track_a_after = cut_lower
        .track_by_name("A")
        .expect("track A after override");
    assert!(
        !track_a_after
            .cel_sets
            .contains_key(&CelNumber::new(1, Some("e"))),
        "old 1e cel set should be pruned when empty"
    );
    let cel_1_after = track_a_after.cel_sets.get(&CelNumber::plain(1)).unwrap();
    assert_eq!(cel_1_after.layers.len(), 1);
    assert_eq!(cel_1_after.layers[0].roles, vec!["e"]);
    assert!(!cel_1_after.layers[0].ambiguous);

    // Case B: `AL_1a..AL_1d` + uppercase `AL_1E.png` -> role `e` takes priority on main cel `1`.
    // (Tested in a separate directory because Windows NTFS is case-insensitive.)
    let tmp_upper = TempDir::new().unwrap();
    let root_upper = tmp_upper.path();
    for name in [
        "AL_1a.png",
        "AL_1b.png",
        "AL_1c.png",
        "AL_1d.png",
        "AL_1E.png",
    ] {
        touch(&root_upper.join(name));
    }

    let cut_upper = parse_cut_folder(root_upper, &preset).unwrap();
    let track_a_upper = cut_upper.track_by_name("A").expect("track A upper");
    assert!(!track_a_upper
        .cel_sets
        .contains_key(&CelNumber::new(1, Some("e"))));
    let cel_1 = track_a_upper
        .cel_sets
        .get(&CelNumber::plain(1))
        .expect("1E parsed as role e on cel 1");
    assert_eq!(cel_1.layers.len(), 1);
    assert_eq!(cel_1.layers[0].roles, vec!["e"]);
    assert!(!cel_1.layers[0].ambiguous);
}

// ---------------------------------------------------------------------------
// 3. Union CelSet & natural ordering & MissingBaseFallback
// ---------------------------------------------------------------------------

#[test]
fn union_cel_set_integrates_correction_only_cel_in_natural_order_and_fallback() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    for name in [
        "AL_1.png",
        "AL_1a.png",
        "AL_1be.png", // No base AL_1b.png!
        "AL_2.png",
        "AL_10.png",
    ] {
        touch(&root.join(name));
    }

    let preset = test_custom_studio_preset();
    let cut = parse_cut_folder(root, &preset).unwrap();
    let track_a = cut.track_by_name("A").expect("track A");

    let labels: Vec<String> = track_a
        .sorted_numbers()
        .into_iter()
        .map(|n| n.to_string())
        .collect();
    assert_eq!(labels, vec!["1", "1a", "1b", "2", "10"]);

    let cel_1b = track_a
        .cel_sets
        .get(&CelNumber::new(1, Some("b")))
        .expect("1b union cel set");
    assert!(cel_1b.is_correction_only());

    // When role `e` is OFF:
    // - MissingBaseFallback::Empty -> empty
    // - MissingBaseFallback::HoldPreviousBase -> holds base of `1a`
    let empty_layers = track_a.resolve_frame_layers(
        &CelNumber::new(1, Some("b")),
        &[],
        true,
        &preset.naming.roles,
        MissingBaseFallback::Empty,
        Some(&CelNumber::new(1, Some("a"))),
    );
    assert!(empty_layers.is_empty());

    let held_layers = track_a.resolve_frame_layers(
        &CelNumber::new(1, Some("b")),
        &[],
        true,
        &preset.naming.roles,
        MissingBaseFallback::HoldPreviousBase,
        Some(&CelNumber::new(1, Some("a"))),
    );
    assert_eq!(held_layers.len(), 1);
    assert!(held_layers[0].path.ends_with("AL_1a.png"));
}

// ---------------------------------------------------------------------------
// 4. TP mode parser
// ---------------------------------------------------------------------------

#[test]
fn tp_parser_handles_retakes_timesheets_ignored_and_empty_dirs() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    touch(&root.join("A/A0001.tga"));
    touch(&root.join("A/A0002.tga"));
    touch(&root.join("B/0001.tga"));
    touch(&root.join("C_R1/C0001.tga"));
    touch(&root.join("D_R2/D0001.tga"));
    touch(&root.join("_sheet/ts0001.tga"));
    touch(&root.join("_sheet/ts0002.tga"));
    touch(&root.join("pool/unused0001.tga"));
    touch(&root.join("zOLD/old0001.tga"));
    touch(&root.join("old/old0002.tga"));
    fs::create_dir_all(root.join("empty_folder")).unwrap();
    touch(&root.join("notes_only/readme.txt"));

    let preset = test_custom_studio_preset(); // mode = Auto -> detects TP!
    let cut = parse_cut_folder(root, &preset).unwrap();

    assert_eq!(cut.stage, WorkStage::Tp);
    assert_eq!(cut.timesheets.len(), 2);
    assert_eq!(cut.timesheets[0].page_number, 1);
    assert_eq!(cut.timesheets[1].page_number, 2);

    let labels: Vec<String> = cut.tracks.iter().map(|t| t.display_label()).collect();
    assert_eq!(labels, vec!["A", "B", "C (R1)", "D (R2)"]);

    assert!(cut.track_by_name("pool").is_none());
    assert!(cut.track_by_name("zOLD").is_none());
    assert!(cut.track_by_name("old").is_none());
    assert!(cut.track_by_name("empty_folder").is_none());
    assert!(cut.track_by_name("notes_only").is_none());

    let track_c = cut.track_by_name("C").unwrap();
    assert_eq!(track_c.retake, Some(1));
    assert_eq!(track_c.default_blend, BlendMode::Alpha);
    assert!(track_c.cel_sets.contains_key(&CelNumber::plain(1)));
}

#[test]
fn lo_genga_folder_with_zold_archive_subfolder_is_not_misclassified_as_tp() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    // Archive subfolder containing old PNGs + an arbitrary non-ignored subfolder with images.
    touch(&root.join("zOLD/AL_1.png"));
    touch(&root.join("misc_ref/ref_01.png"));

    // Actual flat LO/Genga files mirroring a real production cut folder.
    for name in [
        "ABCL_1e.png",
        "AL_1.png",
        "AL_1e.png",
        "AL_1eS.png",
        "AL_2a.png",
        "AL_2ae.png",
        "AL_2aeS.png",
        "AL_2b.png",
        "BL_1.png",
        "CL_1e.png",
        "zLO_1.png",
        "zLO_1eje.png",
        "zLO_2.png",
        "cut01_022_ts1e.psd",
    ] {
        touch(&root.join(name));
    }

    let preset = test_custom_studio_preset();
    let cut = parse_cut_folder(root, &preset).unwrap();

    assert_eq!(cut.stage, WorkStage::Layout);
    assert_eq!(cut.timesheets.len(), 1);
    assert_eq!(cut.timesheets[0].page_number, 1);
    assert!(cut.track_by_name("A").is_some());
    assert!(cut.track_by_name("ABC").is_none());
    assert!(cut.track_by_name("B").is_some());
    assert!(cut.track_by_name("C").is_some());
    for cel_name in ["A", "B", "C"] {
        let cel1 = cut
            .track_by_name(cel_name)
            .unwrap()
            .cel_sets
            .get(&CelNumber::plain(1))
            .unwrap();
        assert!(cel1.layers.iter().any(|l| l.path.ends_with("ABCL_1e.png")));
    }
    assert!(cut.track_by_name("zOLD").is_none());
    assert!(cut.track_by_name("misc_ref").is_none());
    assert!(cut.zlo_by_name("zLO_1").is_some());
    assert!(cut.zlo_by_name("zLO_2").is_some());
}

// ---------------------------------------------------------------------------
// 5. Preset TOML round-trip, partial exports, conflict resolution, discovery
// ---------------------------------------------------------------------------

#[test]
fn preset_toml_roundtrip_partial_exports_no_abs_paths_conflicts_and_discovery() {
    let mut studio = CheckerPreset::default_lo_genga_6sec();
    studio.preset.name = "StudioA_6sec".into();
    studio.preset.author = "StudioA".into();
    studio.naming.roles = vec!["e".into(), "s".into(), "k".into()];
    studio.sheet_layout.blocks = vec![
        SheetBlockRect::new(0.05, 0.10, 0.47, 0.95),
        SheetBlockRect::new(0.53, 0.10, 0.95, 0.95),
    ];

    // StudioPack round-trip
    let pack_toml = studio.export_toml(PresetExportKind::StudioPack).unwrap();
    assert!(!pack_toml.contains("C:\\") && !pack_toml.contains("D:\\"));
    let (imported_pack, kind) = CheckerPreset::import_toml(&pack_toml, None).unwrap();
    assert_eq!(kind, PresetExportKind::StudioPack);
    assert_eq!(imported_pack, studio);

    // LayoutOnly merges naming from base
    let layout_toml = studio.export_toml(PresetExportKind::LayoutOnly).unwrap();
    assert!(!layout_toml.contains("[naming]"));
    let base = CheckerPreset::default_lo_genga_3sec();
    let (imported_layout, kind) = CheckerPreset::import_toml(&layout_toml, Some(&base)).unwrap();
    assert_eq!(kind, PresetExportKind::LayoutOnly);
    assert_eq!(imported_layout.sheet_layout, studio.sheet_layout);
    assert_eq!(imported_layout.naming, base.naming);

    // NamingOnly merges sheet_layout from base
    let naming_toml = studio.export_toml(PresetExportKind::NamingOnly).unwrap();
    assert!(!naming_toml.contains("[sheet_layout]"));
    let (imported_naming, kind) = CheckerPreset::import_toml(&naming_toml, Some(&base)).unwrap();
    assert_eq!(kind, PresetExportKind::NamingOnly);
    assert_eq!(imported_naming.naming, studio.naming);
    assert_eq!(imported_naming.sheet_layout, base.sheet_layout);

    // Future schema_version is explicitly rejected
    let future_toml = pack_toml.replace(
        &format!("schema_version = {PRESET_SCHEMA_VERSION}"),
        &format!("schema_version = {}", PRESET_SCHEMA_VERSION + 1),
    );
    let err = CheckerPreset::import_toml(&future_toml, None).unwrap_err();
    assert!(matches!(err, CheckerError::UnsupportedSchemaVersion { .. }));

    // Absolute path in preset is rejected
    let mut bad_preset = studio.clone();
    bad_preset.naming.tp_timesheet_dir = r"C:\absolute\ts".into();
    assert!(matches!(
        bad_preset.validate(),
        Err(CheckerError::InvalidPreset(_))
    ));

    // PresetStore conflict handling (Overwrite vs SaveAs) & Last-Used
    let store_dir = TempDir::new().unwrap();
    let store = PresetStore::new(store_dir.path());
    store
        .save_preset(&studio, PresetExportKind::StudioPack)
        .unwrap();

    // Importing same name without conflict policy errors
    let conflict_err = store.import_preset(&pack_toml, None, None).unwrap_err();
    assert!(matches!(conflict_err, CheckerError::PresetConflict(_)));

    // Overwrite succeeds
    let overwritten = store
        .import_preset(&pack_toml, None, Some(PresetImportConflict::Overwrite))
        .unwrap();
    assert_eq!(overwritten.preset.name, "StudioA_6sec");

    // SaveAs saves under new name
    let renamed = store
        .import_preset(
            &pack_toml,
            None,
            Some(PresetImportConflict::SaveAs("StudioA_Copy".into())),
        )
        .unwrap();
    assert_eq!(renamed.preset.name, "StudioA_Copy");

    store.set_last_used("StudioA_Copy").unwrap();
    assert_eq!(store.resolve_last_used().preset.name, "StudioA_Copy");
    assert!(store.list_saved_preset_names().contains("StudioA_Copy"));

    // Deleting a saved custom preset removes it from disk and resets last-used fallback.
    assert!(store.delete_preset("StudioA_Copy").unwrap());
    assert!(!store.list_saved_preset_names().contains("StudioA_Copy"));
    assert!(store.load_preset("StudioA_Copy").is_err());
    assert_eq!(
        store.resolve_last_used().preset.name,
        "Default_LO_Genga_6sec"
    );
    // Deleting a non-existent preset is a clean no-op.
    assert!(!store.delete_preset("StudioA_Copy").unwrap());

    // Project root auto-discovery
    let cut_dir = TempDir::new().unwrap();
    let project_preset_path = cut_dir
        .path()
        .join(format!("project{PRESET_FILE_EXTENSION}"));
    studio
        .export_to_file(&project_preset_path, PresetExportKind::StudioPack)
        .unwrap();
    let discovered = PresetStore::discover_project_preset(cut_dir.path()).unwrap();
    assert_eq!(discovered.as_deref(), Some(project_preset_path.as_path()));
}

#[test]
fn tp_bare_r_retake_folders_bind_as_parent_cel_names() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    touch(&root.join("A_R/a0001.tga"));
    touch(&root.join("A_R/a0002.tga"));
    touch(&root.join("B_R/b0001.tga"));
    touch(&root.join("C_R2/c0001.tga"));

    let preset = CheckerPreset::default_lo_genga_6sec();
    let cut = parse_cut_folder(root, &preset).unwrap();

    assert_eq!(cut.stage, WorkStage::Tp);
    let track_a = cut.track_by_name("A").expect("A_R should parse as cel A");
    assert_eq!(track_a.retake, Some(1));
    assert_eq!(track_a.cel_sets.len(), 2);

    let track_b = cut.track_by_name("B").expect("B_R should parse as cel B");
    assert_eq!(track_b.retake, Some(1));

    let track_c = cut.track_by_name("C").expect("C_R2 should parse as cel C");
    assert_eq!(track_c.retake, Some(2));
}

#[test]
fn custom_wildcard_and_token_naming_rules_support_external_studio_formats() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path();

    touch(&root.join("ep01_c012_A_0001.png"));
    touch(&root.join("ep01_c012_A_0002e.png"));
    touch(&root.join("c012_B003a.png"));
    touch(&root.join("c012_BG_sky.png"));
    touch(&root.join("c012_sheet_02.jpg"));
    touch(&root.join("ep01_c012_A_0001_bak.png"));

    let mut preset = CheckerPreset::default_lo_genga_6sec();
    preset.naming.roles = vec!["e".into()];
    preset.naming.cel_patterns = vec![
        "{*}_{cel}_{num}{role}".into(),
        "{*}_{cel}{num}{branch}".into(),
    ];
    preset.naming.bg_patterns = vec!["*BG*".into()];
    preset.naming.timesheet_patterns = vec!["*sheet*{page}*".into()];
    preset.naming.ignore_patterns = vec!["*_bak*".into()];

    let cut = parse_cut_folder(root, &preset).unwrap();
    assert_eq!(cut.stage, WorkStage::Layout);
    assert_eq!(cut.timesheets.len(), 1);
    assert_eq!(cut.timesheets[0].page_number, 2);
    assert_eq!(cut.zlo_items.len(), 1);

    let track_a = cut.track_by_name("A").expect("track A matched");
    assert!(track_a.cel_sets.contains_key(&CelNumber::plain(1)));
    assert!(track_a.cel_sets.contains_key(&CelNumber::plain(2)));
    assert_eq!(track_a.cel_sets[&CelNumber::plain(1)].layers.len(), 1);

    let track_b = cut.track_by_name("B").expect("track B matched");
    assert!(track_b.cel_sets.contains_key(&CelNumber::new(3, Some("a"))));

    // Verify PureWhiteKey serde round-trip
    let json = serde_json::to_string(&BlendMode::PureWhiteKey).unwrap();
    assert_eq!(json, "\"pure_white_key\"");
    let decoded: BlendMode = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, BlendMode::PureWhiteKey);
}

// ---------------------------------------------------------------------------
// 6. Timesheet layout hit-testing (3s / 6s / multi-page) & margin columns
// ---------------------------------------------------------------------------

#[test]
fn timesheet_layout_3s_6s_multipage_and_margin_columns() {
    // 3-second (1 block, 72 frames)
    let layout_3s = TimesheetLayout::from_preset(&SheetLayoutPreset::three_sec(), 1);
    assert_eq!(layout_3s.total_frames(), 72);
    let hit = layout_3s.hit_test(0, 0.12, 0.13).expect("hit 3s col A");
    assert_eq!(hit.page_idx, 0);
    assert_eq!(hit.block_idx, 0);
    assert_eq!(hit.column_id.0, 0);
    assert_eq!(
        layout_3s.from_global_frame(hit.global_frame),
        Some((0, 0, hit.frame_in_block))
    );

    // 6-second (2 blocks, 144 frames/page) × 2 pages = 288 frames
    let mut layout_6s = TimesheetLayout::from_preset(&SheetLayoutPreset::six_sec(), 2);
    assert_eq!(layout_6s.frames_per_page(), 144);
    assert_eq!(layout_6s.total_frames(), 288);

    // Block 1 on page 0 -> global_frame in 72..144
    let hit_b1 = layout_6s.hit_test(0, 0.54, 0.13).expect("hit block 1");
    assert_eq!(hit_b1.block_idx, 1);
    assert!((72..144).contains(&hit_b1.global_frame));

    // Page 1, Block 0 -> global_frame in 144..216
    let hit_p1 = layout_6s.hit_test(1, 0.08, 0.13).expect("hit page 1");
    assert_eq!(hit_p1.page_idx, 1);
    assert_eq!(hit_p1.block_idx, 0);
    assert!((144..216).contains(&hit_p1.global_frame));

    // Add margin column `A下` to the left of column A (negative block-local X)
    let margin_id = layout_6s.add_margin_column("A下", Some(TrackId(9)), -0.14, -0.02);
    let block0 = layout_6s.blocks[0];
    let bw = block0.x1 - block0.x0;
    let margin_u = block0.x0 + (-0.08) * bw;
    let hit_margin = layout_6s.hit_test(0, margin_u, 0.20).expect("hit margin");
    assert_eq!(hit_margin.column_id, margin_id);

    // Move & resize margin column
    assert!(layout_6s.move_column(margin_id, 0.02));
    assert!(layout_6s.resize_column(margin_id, -0.10, -0.01));
}

// ---------------------------------------------------------------------------
// 7. Timeline stamp, auto-hold, blank cel, keyframe jump, 24fps loop clock
// ---------------------------------------------------------------------------

#[test]
fn timeline_stamp_hold_blank_keyframe_jump_and_24fps_loop_clock() {
    let mut tl = XSheetTimeline::new(72);
    let track_a = TrackId(0);
    let available = vec![
        CelNumber::plain(1),
        CelNumber::new(1, Some("a")),
        CelNumber::new(1, Some("b")),
        CelNumber::plain(2),
    ];

    // Stamp auto-increment on 3-frame steps
    assert_eq!(
        tl.stamp_next(track_a, 0, &available),
        Some(CelNumber::plain(1))
    );
    assert_eq!(
        tl.stamp_next(track_a, 3, &available),
        Some(CelNumber::new(1, Some("a")))
    );
    assert_eq!(
        tl.stamp_next(track_a, 6, &available),
        Some(CelNumber::new(1, Some("b")))
    );
    assert_eq!(
        tl.stamp_next(track_a, 9, &available),
        Some(CelNumber::plain(2))
    );
    assert_eq!(tl.stamp_next(track_a, 12, &available), None); // exhausted

    // Auto-hold verification
    assert_eq!(tl.effective_cel(track_a, 0), Some(&CelNumber::plain(1)));
    assert_eq!(tl.effective_cel(track_a, 2), Some(&CelNumber::plain(1)));
    assert_eq!(
        tl.effective_cel(track_a, 5),
        Some(&CelNumber::new(1, Some("a")))
    );
    assert_eq!(tl.effective_cel(track_a, 11), Some(&CelNumber::plain(2)));

    // Blank cel (`×`) at frame 12 clears hold from frame 12 onward
    tl.set_mark(track_a, 12, CellMark::Blank);
    assert_eq!(tl.effective_cel(track_a, 12), None);
    assert_eq!(tl.effective_cel(track_a, 20), None);

    // Keyframe jump
    assert_eq!(tl.next_keyframe(0), Some(3));
    assert_eq!(tl.next_keyframe(3), Some(6));
    assert_eq!(tl.next_keyframe(12), None);
    assert_eq!(tl.prev_keyframe(12), Some(9));
    assert_eq!(tl.prev_keyframe(0), None);

    // 24fps integer playback clock with loop range [6..=9]
    let mut clock = PlaybackClock::new(72);
    assert_eq!(clock.fps, RationalFps { num: 24, den: 1 });
    clock.set_loop_range(Some(6), Some(9));
    assert_eq!(clock.current_frame, 6);
    clock.play();

    let one_frame_ns = clock.fps.frame_duration_ns();
    assert_eq!(clock.advance_ns(one_frame_ns), 7);
    assert_eq!(clock.advance_ns(one_frame_ns * 2), 9);
    assert_eq!(clock.advance_ns(one_frame_ns), 6); // wrapped cleanly to loop_in
    assert_eq!(clock.step_backward(), 9);
    assert_eq!(clock.step_forward(), 6);
}

// ---------------------------------------------------------------------------
// 8. Z-Order quick placement, LayerTransform affine, LRU cache & Async loader
// ---------------------------------------------------------------------------

#[test]
fn z_order_quick_placement_and_affine_transform() {
    let mut z = LayerZOrder::new(vec![
        ZLayerId::CelTrack(TrackId(0)),
        ZLayerId::CelTrack(TrackId(1)),
    ]);
    let zlo_bg = ZLayerId::ZloPinned(ZloId(0));
    let zlo_guide = ZLayerId::ZloPinned(ZloId(1));
    let zlo_book = ZLayerId::ZloPinned(ZloId(2));

    z.place_zlo_quick(zlo_bg, ZQuickPlacement::BottomBg);
    z.place_zlo_quick(zlo_guide, ZQuickPlacement::TopGuide);
    z.place_zlo_quick(zlo_book, ZQuickPlacement::BetweenCels);

    assert_eq!(z.layers().first(), Some(&zlo_bg));
    assert_eq!(z.layers().last(), Some(&zlo_guide));
    assert!(z.layers().contains(&zlo_book));
    assert!(z.move_layer(0, 1));

    let transform = LayerTransform {
        offset_px: [10.0, 20.0],
        scale: [1.0, 1.0],
        rotation_rad: 0.0,
    };
    let m_center = transform.affine_2d([1920.0, 1080.0], [1000.0, 500.0], AnchorMode::Center);
    assert_eq!(m_center, [1.0, 0.0, 470.0, 0.0, 1.0, 310.0]);
    let m_top = transform.affine_2d([1920.0, 1080.0], [1000.0, 500.0], AnchorMode::TopCenter);
    assert_eq!(m_top, [1.0, 0.0, 470.0, 0.0, 1.0, 20.0]);
}

#[test]
fn lru_cache_eviction_and_async_loader_session_guard_with_psd_and_tga() {
    // 1. LRU eviction budget test
    let mut cache = CheckerImageCache::new(32); // fits two 2x2 RGBA8 images (16 bytes each)
    let buf = Arc::new(PixelBuffer::new(2, 2, vec![255u8; 16]).unwrap());
    let p1 = Path::new("f1.png").to_path_buf();
    let p2 = Path::new("f2.png").to_path_buf();
    let p3 = Path::new("f3.png").to_path_buf();

    cache.insert(p1.clone(), Arc::clone(&buf));
    cache.insert(p2.clone(), Arc::clone(&buf));
    let _ = cache.get(&p1); // touch p1 so p2 becomes LRU victim
    cache.insert(p3.clone(), Arc::clone(&buf));

    assert!(cache.contains(&p1));
    assert!(!cache.contains(&p2));
    assert!(cache.contains(&p3));
    assert_eq!(cache.total_bytes(), 32);

    // 2. AsyncCheckerLoader + PSD composite decoding + SessionId guard
    let tmp = TempDir::new().unwrap();
    let psd_path = tmp.path().join("sheet_ts1.psd");
    let psd_buf = PixelBuffer::new(4, 4, vec![200u8; 4 * 4 * 4]).unwrap();
    let psd_bytes =
        media_psd::write_two_layer_psd_bytes(&psd_buf, &psd_buf, "Base", "Overlay").unwrap();
    fs::write(&psd_path, psd_bytes).unwrap();

    // Sync decode works directly on PSD composite
    let decoded_sync = decode_checker_image(&psd_path).unwrap();
    assert_eq!((decoded_sync.width, decoded_sync.height), (4, 4));

    let loader =
        AsyncCheckerLoader::from_hardware_tuning(HardwareProfilePref::Eco.tuning()).unwrap();
    let session = SessionId::new(42);
    loader.request_frame_and_prefetch(session, std::slice::from_ref(&psd_path), &[]);

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut events = Vec::new();
    while Instant::now() < deadline {
        events.extend(loader.poll_ready(session));
        if !events.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].session_id, session);
    let decoded_async = events[0].result.as_ref().unwrap();
    assert_eq!((decoded_async.width, decoded_async.height), (4, 4));

    // Stale session events are discarded by poll_ready
    loader.request_frame_and_prefetch(SessionId::new(100), std::slice::from_ref(&psd_path), &[]);
    let stale_poll = loader.poll_ready(SessionId::new(999));
    assert!(stale_poll.is_empty());
}

#[test]
fn cel_number_from_str_and_preset_mode_default() {
    assert_eq!("1".parse::<CelNumber>().unwrap(), CelNumber::plain(1));
    assert_eq!(
        "12A".parse::<CelNumber>().unwrap(),
        CelNumber::new(12, Some("a"))
    );
    assert!("abc".parse::<CelNumber>().is_err());
    assert_eq!(PresetMode::default(), PresetMode::Auto);
}
