use openusd::usd::Stage;
use openusd::vt::Value;

use super::ops::{
    UsdWriteFormat, classify_usd_write_destination, save_stage_as_usda, write_layer_as_usda_atomic,
};
use super::*;

fn stage_with(root: &str) -> Stage {
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .in_memory("authoring_test.usda")
        .unwrap();
    stage
        .define_prim(root)
        .unwrap()
        .set_type_name("Xform")
        .unwrap();
    stage
}

#[test]
fn define_and_remove() {
    let stage = stage_with("/World");
    define_prim(&stage, "/World/Box", "Cube").unwrap();
    assert_eq!(
        stage
            .prim(openusd::sdf::path("/World/Box").unwrap())
            .unwrap()
            .type_name()
            .unwrap()
            .as_deref(),
        Some("Cube")
    );
    assert!(remove_prim(&stage, "/World/Box").unwrap());
    assert!(
        stage
            .prim(openusd::sdf::path("/World/Box").unwrap())
            .unwrap()
            .type_name()
            .unwrap()
            .is_none(),
        "removed prim is gone"
    );
}

#[test]
fn rename_and_reparent() {
    let stage = stage_with("/World");
    define_prim(&stage, "/World/A", "Xform").unwrap();
    define_prim(&stage, "/World/B", "Xform").unwrap();
    define_prim(&stage, "/World/A/Child", "Cube").unwrap();

    rename_prim(&stage, "/World/A", "Renamed").unwrap();
    assert!(
        stage
            .prim(openusd::sdf::path("/World/Renamed").unwrap())
            .unwrap()
            .type_name()
            .unwrap()
            .is_some(),
        "rename created /World/Renamed"
    );
    assert!(
        stage
            .prim(openusd::sdf::path("/World/A").unwrap())
            .unwrap()
            .type_name()
            .unwrap()
            .is_none(),
        "old /World/A is gone"
    );

    reparent_prim(&stage, "/World/Renamed/Child", "/World/B").unwrap();
    assert!(
        stage
            .prim(openusd::sdf::path("/World/B/Child").unwrap())
            .unwrap()
            .type_name()
            .unwrap()
            .is_some(),
        "child reparented under /World/B"
    );
}

#[test]
fn set_attribute_roundtrips() {
    let stage = stage_with("/World");
    set_attribute(&stage, "/World", "radius", "double", Value::Double(2.5)).unwrap();
    let got = stage
        .prim(openusd::sdf::path("/World").unwrap())
        .unwrap()
        .attribute("radius")
        .get::<Value>()
        .unwrap();
    assert!(matches!(got, Some(Value::Double(d)) if (d - 2.5).abs() < 1e-9));
}

#[test]
fn edit_history_undo_redo() {
    let stage = stage_with("/World");
    let mut hist = EditHistory::default();

    // Define → undo removes → redo re-creates.
    hist.define(&stage, "/World/Box", "Cube").unwrap();
    assert!(prim_exists(&stage, "/World/Box"));
    assert!(hist.undo(&stage).unwrap());
    assert!(!prim_exists(&stage, "/World/Box"), "undo removed the prim");
    assert!(hist.redo(&stage).unwrap());
    assert!(prim_exists(&stage, "/World/Box"), "redo re-created it");

    // SetAttr captures the prior value for undo.
    hist.set_attr(&stage, "/World/Box", "size", "double", Value::Double(1.0))
        .unwrap();
    hist.set_attr(&stage, "/World/Box", "size", "double", Value::Double(9.0))
        .unwrap();
    let read = |s: &Stage| {
        s.prim(openusd::sdf::path("/World/Box").unwrap())
            .unwrap()
            .attribute("size")
            .get::<Value>()
            .unwrap()
    };
    assert!(matches!(read(&stage), Some(Value::Double(d)) if (d - 9.0).abs() < 1e-9));
    hist.undo(&stage).unwrap();
    assert!(
        matches!(read(&stage), Some(Value::Double(d)) if (d - 1.0).abs() < 1e-9),
        "undo → prior value"
    );

    // Rename → undo restores the original name.
    hist.rename(&stage, "/World/Box", "Crate").unwrap();
    assert!(prim_exists(&stage, "/World/Crate"));
    hist.undo(&stage).unwrap();
    assert!(prim_exists(&stage, "/World/Box"), "undo restored the name");
    assert!(!prim_exists(&stage, "/World/Crate"));
}

#[test]
fn atomic_attribute_edit_undoes_and_redoes_as_one_group() {
    let stage = stage_with("/World");
    define_prim(&stage, "/World/A", "Xform").unwrap();
    define_prim(&stage, "/World/B", "Xform").unwrap();
    let mut hist = EditHistory::default();

    hist.set_attrs_atomic(
        &stage,
        &[
            AttributeEdit {
                prim: "/World/A".into(),
                name: "Width".into(),
                type_name: "double".into(),
                value: Value::Double(2.0),
            },
            AttributeEdit {
                prim: "/World/B".into(),
                name: "Width".into(),
                type_name: "double".into(),
                value: Value::Double(3.0),
            },
        ],
    )
    .unwrap();
    assert!(hist.can_undo());

    let read = |path: &str| {
        stage
            .prim(openusd::sdf::path(path).unwrap())
            .unwrap()
            .attribute("Width")
            .get::<Value>()
            .unwrap()
    };
    assert!(matches!(read("/World/A"), Some(Value::Double(value)) if value == 2.0));
    assert!(matches!(read("/World/B"), Some(Value::Double(value)) if value == 3.0));

    assert!(hist.undo(&stage).unwrap());
    assert!(read("/World/A").is_none());
    assert!(read("/World/B").is_none());
    assert!(hist.redo(&stage).unwrap());
    assert!(matches!(read("/World/A"), Some(Value::Double(value)) if value == 2.0));
    assert!(matches!(read("/World/B"), Some(Value::Double(value)) if value == 3.0));
}

#[test]
fn persistence_export_and_reopen() {
    let stage = stage_with("/World");
    define_prim(&stage, "/World/Saved", "Sphere").unwrap();
    set_attribute(
        &stage,
        "/World/Saved",
        "radius",
        "double",
        Value::Double(3.0),
    )
    .unwrap();

    // String export mentions the authored prim.
    let usda = export_stage_string(&stage).unwrap();
    assert!(
        usda.contains("Saved"),
        "export should contain the prim, got:\n{usda}"
    );

    // File export round-trips through a fresh open.
    let path = std::env::temp_dir().join("usd_bevy_persist_test.usda");
    let path_str = path.to_str().unwrap();
    save_stage_as(&stage, path_str).unwrap();
    let reopened = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(path_str)
        .unwrap();
    assert!(
        reopened
            .prim(openusd::sdf::path("/World/Saved").unwrap())
            .unwrap()
            .type_name()
            .unwrap()
            .is_some(),
        "reopened stage has the saved prim"
    );
    let _ = std::fs::remove_file(&path);
}

fn variant_box_color(app: &mut bevy::prelude::App) -> [f32; 3] {
    let world = app.world_mut();
    let mat_handle = world
        .query::<(
            &crate::UsdPrimRef,
            &bevy::pbr::MeshMaterial3d<bevy::pbr::StandardMaterial>,
        )>()
        .iter(world)
        .find(|(prim, _)| prim.path == "/Root/Box")
        .map(|(_, mat)| mat.0.clone())
        .expect("/Root/Box carries a material");
    let materials = app
        .world()
        .resource::<bevy::asset::Assets<bevy::pbr::StandardMaterial>>();
    let mat = materials.get(&mat_handle).expect("material exists");
    let bevy::color::Srgba {
        red, green, blue, ..
    } = mat.base_color.to_srgba();
    [red, green, blue]
}

#[test]
fn variant_default_selection_binds_red() {
    let stage = usd_support::open_fixture_stage("variants.usda");
    let root = openusd::sdf::path("/Root").unwrap();
    let selections = crate::read::variants::variant_selections(&stage, &root).unwrap();
    assert_eq!(selections, vec![("look".to_string(), "red".to_string())]);
    assert_eq!(
        crate::read::variants::variant_selection(&stage, &root, "look").as_deref(),
        Some("red")
    );

    let mut app = bevy::prelude::App::new();
    app.add_plugins(crate::UsdPlugin)
        .add_plugins(crate::LiveStagePlugin)
        .init_resource::<bevy::asset::Assets<bevy::mesh::Mesh>>()
        .init_resource::<bevy::asset::Assets<bevy::image::Image>>()
        .init_resource::<bevy::asset::Assets<bevy::pbr::StandardMaterial>>();
    app.world_mut()
        .insert_non_send(crate::LiveStage::new(stage));
    app.update();

    let [r, g, b] = variant_box_color(&mut app);
    assert!((r - 0.9).abs() < 1e-4 && (g - 0.1).abs() < 1e-4 && (b - 0.1).abs() < 1e-4);
}

#[test]
fn variant_override_selection_binds_blue() {
    let stage = usd_support::open_fixture_stage("variants.usda");
    let mut app = bevy::prelude::App::new();
    app.add_plugins(crate::UsdPlugin)
        .add_plugins(crate::LiveStagePlugin)
        .init_resource::<bevy::asset::Assets<bevy::mesh::Mesh>>()
        .init_resource::<bevy::asset::Assets<bevy::image::Image>>()
        .init_resource::<bevy::asset::Assets<bevy::pbr::StandardMaterial>>();
    app.world_mut()
        .insert_non_send(crate::LiveStage::new(stage));
    app.update();

    {
        let live = app.world().get_non_send::<crate::LiveStage>().unwrap();
        set_variant(&live.stage, "/Root", "look", "blue").unwrap();
    }
    app.update();

    let [r, g, b] = variant_box_color(&mut app);
    assert!((r - 0.1).abs() < 1e-4 && (g - 0.2).abs() < 1e-4 && (b - 0.9).abs() < 1e-4);
}

#[test]
fn classify_usd_write_destination_handles_supported_and_unsupported_extensions() {
    for path in ["scene.usda", "scene.USDA", "scene.usd", "scene.USD"] {
        assert_eq!(
            classify_usd_write_destination(std::path::Path::new(path)).unwrap(),
            UsdWriteFormat::CanonicalUsda,
            "expected canonical USDA format for {path}"
        );
    }
    for path in ["scene.usdc", "scene.USDC", "scene.usdz", "scene.USDZ"] {
        assert_eq!(
            classify_usd_write_destination(std::path::Path::new(path)).unwrap(),
            UsdWriteFormat::ExplicitBinary,
            "expected explicit binary format for {path}"
        );
    }
    for path in ["scene.txt", "scene.foo", "scene", "dir/no_extension"] {
        assert!(
            classify_usd_write_destination(std::path::Path::new(path)).is_err(),
            "expected error for unsupported or extensionless path {path}"
        );
    }
}

#[cfg(unix)]
#[test]
fn save_stage_as_preserves_symlink_target_and_unix_mode_for_usda_and_usd() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().expect("create temp dir");
    let stage = stage_with("/World");
    define_prim(&stage, "/World/SymlinkTargetSaved", "Cube").unwrap();

    for (target_name, link_name) in [("scene.usda", "link.usda"), ("scene.usd", "link.usd")] {
        let target = dir.path().join(target_name);
        let link = dir.path().join(link_name);
        std::fs::write(&target, b"#usda 1.0\ndef Xform \"Old\" {}\n").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
        symlink(&target, &link).unwrap();

        save_stage_as(&stage, link.to_str().unwrap()).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "{link_name} must remain a symlink after save_stage_as"
        );
        let text = std::fs::read_to_string(&target).unwrap();
        assert!(
            text.starts_with("#usda 1.0"),
            "{target_name} must hold canonical UTF-8 USDA text"
        );
        assert!(
            text.contains("SymlinkTargetSaved"),
            "{target_name} must receive the newly saved stage content"
        );
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o640,
            "{target_name} must preserve its existing Unix mode 0o640"
        );
    }
}

#[test]
fn canonical_usda_writer_writes_utf8_text_atomically_and_rejects_invalid_destinations() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let stage = stage_with("/World");
    define_prim(&stage, "/World/UpdatedPrim", "Sphere").unwrap();

    let unrelated = dir.path().join("unrelated.usda");
    let unrelated_bytes = b"#usda 1.0\ndef Xform \"Unrelated\" {}\n";
    std::fs::write(&unrelated, unrelated_bytes).unwrap();

    // Both `.usda` and `.usd` write canonical UTF-8 USDA text (never binary
    // USDC), overwrite existing files cleanly, and leave no stray temp files.
    for file_name in ["scene.usda", "scene.usd"] {
        let dest = dir.path().join(file_name);
        std::fs::write(&dest, b"#usda 1.0\ndef Xform \"Before\" {}\n").unwrap();
        save_stage_as(&stage, dest.to_str().unwrap()).unwrap();

        let bytes = std::fs::read(&dest).unwrap();
        assert!(
            bytes.starts_with(b"#usda 1.0"),
            "{file_name} must start with USDA header"
        );
        assert!(
            !bytes.starts_with(b"PXR-USDC"),
            "{file_name} must not contain binary USDC magic"
        );
        let text = String::from_utf8(bytes).expect("canonical output must be valid UTF-8");
        assert!(text.contains("UpdatedPrim"));

        let reopened = Stage::builder()
            .schema_registry(openusd_schemas::schema_registry())
            .open(dest.to_str().unwrap())
            .unwrap();
        assert!(prim_exists(&reopened, "/World/UpdatedPrim"));
    }

    let direct_usda = dir.path().join("direct_copy.usda");
    save_stage_as_usda(&stage, direct_usda.to_str().unwrap()).unwrap();
    assert!(
        std::fs::read(&direct_usda)
            .unwrap()
            .starts_with(b"#usda 1.0")
    );

    let layer_copy = dir.path().join("layer_copy.usd");
    write_layer_as_usda_atomic(&stage.root_layer(), &layer_copy).unwrap();
    assert!(
        std::fs::read(&layer_copy)
            .unwrap()
            .starts_with(b"#usda 1.0")
    );

    // Binary targets, unsupported extensions, missing parents, and directory
    // targets are refused without touching existing bytes.
    let sentinel = b"existing-sentinel-bytes";
    for forbidden_name in ["reject.usdc", "reject.usdz", "reject.txt", "reject_no_ext"] {
        let target = dir.path().join(forbidden_name);
        std::fs::write(&target, sentinel).unwrap();
        assert!(
            save_stage_as_usda(&stage, target.to_str().unwrap()).is_err(),
            "save_stage_as_usda must refuse {forbidden_name}"
        );
        assert!(
            write_layer_as_usda_atomic(&stage.root_layer(), &target).is_err(),
            "write_layer_as_usda_atomic must refuse {forbidden_name}"
        );
        assert_eq!(std::fs::read(&target).unwrap(), sentinel);
    }

    let missing_parent = dir.path().join("missing_dir").join("out.usda");
    assert!(save_stage_as_usda(&stage, missing_parent.to_str().unwrap()).is_err());
    assert!(write_layer_as_usda_atomic(&stage.root_layer(), &missing_parent).is_err());

    let dir_target = dir.path().join("blocked.usda");
    std::fs::create_dir(&dir_target).unwrap();
    assert!(save_stage_as_usda(&stage, dir_target.to_str().unwrap()).is_err());
    assert!(write_layer_as_usda_atomic(&stage.root_layer(), &dir_target).is_err());

    assert_eq!(std::fs::read(&unrelated).unwrap(), unrelated_bytes);
    let stray_temps: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(
        stray_temps.is_empty(),
        "safe output writes must not leave stray temp files: {stray_temps:?}"
    );
}
