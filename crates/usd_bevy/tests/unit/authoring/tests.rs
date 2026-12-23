use openusd::usd::Stage;
use openusd::vt::Value;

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

#[test]
fn exclusive_sibling_temp_collision_preserves_unowned_file_bytes() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let sentinel = b"unowned-sentinel";
    let colliding_zero = dir.path().join("candidate-0.tmp");
    let colliding_one = dir.path().join("candidate-1.tmp");
    std::fs::write(&colliding_zero, sentinel).unwrap();

    let (file, owned) = ops::create_exclusive_sibling_temp(dir.path(), 4, |attempt| {
        format!("candidate-{attempt}.tmp")
    })
    .expect("attempt 1 should succeed when attempt 0 collides");
    assert_eq!(owned.path(), colliding_one.as_path());
    drop(file);
    assert_eq!(std::fs::read(&colliding_zero).unwrap(), sentinel);
    drop(owned);
    assert!(
        !colliding_one.exists(),
        "dropping guard should remove the owned sibling temp"
    );
    assert_eq!(
        std::fs::read(&colliding_zero).unwrap(),
        sentinel,
        "unowned colliding file must remain intact"
    );

    std::fs::write(&colliding_one, sentinel).unwrap();
    let exhausted = ops::create_exclusive_sibling_temp(dir.path(), 2, |attempt| {
        format!("candidate-{attempt}.tmp")
    });
    let err = exhausted.expect_err("all colliding attempts must fail");
    assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(std::fs::read(&colliding_zero).unwrap(), sentinel);
    assert_eq!(std::fs::read(&colliding_one).unwrap(), sentinel);
}

#[test]
fn owned_sibling_temp_cleans_only_owned_file_on_failure_and_keeps_destination_on_disarm() {
    let dir = tempfile::tempdir().expect("create temp dir");
    let unrelated = dir.path().join("unrelated.usda");
    let unrelated_bytes = b"#usda 1.0\ndef Xform \"Unrelated\" {}\n";
    std::fs::write(&unrelated, unrelated_bytes).unwrap();

    let existing_dir = dir.path().join("blocked.usda");
    std::fs::create_dir(&existing_dir).unwrap();
    assert!(
        ops::replace_with_exclusive_sibling(dir.path(), &existing_dir, b"#usda 1.0\n").is_err(),
        "renaming onto an existing directory must fail"
    );
    assert_eq!(std::fs::read(&unrelated).unwrap(), unrelated_bytes);
    let stray_on_error: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".nemeton-usda-") && name.ends_with(".tmp"))
        .collect();
    assert!(
        stray_on_error.is_empty(),
        "failed replace left stray sibling temp files: {stray_on_error:?}"
    );

    let destination = dir.path().join("fresh.usda");
    let payload = b"#usda 1.0\ndef Xform \"Fresh\" {}\n";
    ops::replace_with_exclusive_sibling(dir.path(), &destination, payload).unwrap();
    assert_eq!(std::fs::read(&destination).unwrap(), payload);
    let stray_on_success: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(".nemeton-usda-") && name.ends_with(".tmp"))
        .collect();
    assert!(
        stray_on_success.is_empty(),
        "successful replace left stray sibling temp files: {stray_on_success:?}"
    );

    let (mut file, mut owned) = ops::create_exclusive_sibling_temp(dir.path(), 4, |attempt| {
        format!("disarm-{attempt}.tmp")
    })
    .unwrap();
    let disarmed_path = owned.path().to_path_buf();
    std::io::Write::write_all(&mut file, b"kept").unwrap();
    drop(file);
    owned.disarm();
    drop(owned);
    assert_eq!(std::fs::read(&disarmed_path).unwrap(), b"kept");
}
