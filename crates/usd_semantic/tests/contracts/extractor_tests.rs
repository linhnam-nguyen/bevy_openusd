use super::*;
use crate::{NvidiaRevitConfig, NvidiaRevitIdentityConfig, NvidiaRevitMeasurementMapping};
use openusd::gf::{Vec3d, Vec3f};
use openusd::vt::Value;
use openusd_schemas::ui::SceneGraphPrimAPI;

fn fixture() -> Result<Stage> {
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .in_memory("semantic-fixture.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;

    let mesh = stage
        .define_prim("/World/Triangle")?
        .set_type_name("Mesh")?;
    mesh.create_attribute("points", "point3f[]")?
        .set_custom(false)?
        .set(Value::Vec3fVec(vec![
            Vec3f::from([0.0, 0.0, 0.0]),
            Vec3f::from([1.0, 0.0, 0.0]),
            Vec3f::from([0.0, 1.0, 0.0]),
        ]))?;
    mesh.create_attribute("faceVertexCounts", "int[]")?
        .set_custom(false)?
        .set(Value::IntVec(vec![3]))?;
    mesh.create_attribute("faceVertexIndices", "int[]")?
        .set_custom(false)?
        .set(Value::IntVec(vec![0, 1, 2]))?;
    mesh.create_attribute("xformOp:translate", "double3")?
        .set_custom(false)?
        .set(Value::Vec3d(Vec3d::from([1.25, 2.0, 0.0])))?;
    mesh.create_attribute("xformOpOrder", "token[]")?
        .set_custom(false)?
        .set(Value::TokenVec(vec!["xformOp:translate".into()]))?;
    mesh.create_attribute("family", "string")?
        .set(Value::String("Furniture".to_owned()))?;
    mesh.create_attribute("height", "double")?
        .set(Value::Double(10.0))?;
    mesh.create_attribute("height_unit", "string")?
        .set(Value::String("[ft_i]".to_owned()))?;
    let ui = SceneGraphPrimAPI::apply(&mesh)?;
    ui.create_display_name_attr()?
        .set(Value::token("Triangle"))?;

    Ok(stage)
}

fn source() -> SnapshotSource {
    SnapshotSource::Working {
        session: "test".to_owned(),
        live_revision: 0,
    }
}

#[test]
fn extraction_is_deterministic_and_contains_mesh_signatures() -> Result<()> {
    let stage = fixture()?;
    let config = SemanticConfig {
        family_property: Some("family".to_owned()),
        ..Default::default()
    };
    let extractor = SemanticExtractor::new(config);

    let first = extractor.extract(&stage, source())?;
    let second = extractor.extract(&stage, source())?;

    assert_eq!(first, second);
    let entity = first.entities.get(&EntityKey::from("/World/Triangle"));
    let entity = entity.expect("triangle semantic entity");
    assert_eq!(entity.identity_source, usd_model::IdentitySource::PrimPath);
    assert_eq!(entity.semantic.type_name.as_deref(), Some("Mesh"));
    assert_eq!(entity.semantic.family.as_deref(), Some("Furniture"));
    assert_eq!(entity.semantic.display_name.as_deref(), Some("Triangle"));
    assert_eq!(entity.transform.translation_mm, [1250, 2000, 0]);

    let geometry = entity.geometry.as_ref().expect("mesh geometry");
    assert_eq!(geometry.vertex_count, 3);
    assert_eq!(geometry.index_count, 3);
    assert_eq!(geometry.local_centroid.0, [333333, 333333, 0]);
    assert_ne!(geometry.topology_hash, geometry.shape_hash);
    Ok(())
}

#[test]
fn absent_display_name_does_not_fall_back_to_prim_basename() -> Result<()> {
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .in_memory("display-name-authority.usda")?;
    stage.define_prim("/Architecture")?.set_type_name("Xform")?;
    stage
        .define_prim("/Architecture/Level01")?
        .set_type_name("Xform")?;
    stage
        .define_prim("/Architecture/Level01/Wall_0042")?
        .set_type_name("Xform")?;

    let snapshot = SemanticExtractor::default().extract(&stage, source())?;
    let wall = snapshot
        .entities
        .get(&EntityKey::from("/Architecture/Level01/Wall_0042"))
        .expect("wall entity");
    assert_eq!(wall.semantic.display_name, None);
    Ok(())
}

#[test]
fn configured_revit_measurement_is_normalized_during_snapshot_extraction() -> Result<()> {
    let stage = fixture()?;
    let config = SemanticConfig {
        nvidia_revit: NvidiaRevitConfig {
            measurement_mappings: vec![NvidiaRevitMeasurementMapping::new(
                "height",
                "length",
                "height_unit",
            )],
            ..Default::default()
        },
        ..Default::default()
    };

    let snapshot = SemanticExtractor::new(config).extract(&stage, source())?;
    let entity = snapshot
        .entities
        .get(&EntityKey::from("/World/Triangle"))
        .expect("triangle semantic entity");
    let height = entity
        .properties
        .iter()
        .find(|property| property.name == "height")
        .expect("height property");

    assert_eq!(height.value, CanonicalValue::Real(3.048));
    let measurement = height.measurement.as_ref().expect("height measurement");
    assert_eq!(measurement.quantity.as_str(), "length");
    assert_eq!(measurement.canonical_unit.as_str(), "m");
    assert_eq!(measurement.source_unit.as_ref().unwrap().as_str(), "[ft_i]");
    Ok(())
}

#[test]
fn changing_a_custom_property_changes_entity_and_metadata_hashes() -> Result<()> {
    let stage = fixture()?;
    let config = SemanticConfig {
        family_property: Some("family".to_owned()),
        ..Default::default()
    };
    let extractor = SemanticExtractor::new(config);

    let before = extractor.extract(&stage, source())?;
    let prim = stage.prim(openusd::sdf::path("/World/Triangle")?)?;
    prim.attribute("family")
        .set(Value::String("Lighting".to_owned()))?;
    let after = extractor.extract(&stage, source())?;

    let before_entity = before
        .entities
        .get(&EntityKey::from("/World/Triangle"))
        .expect("before entity");
    let after_entity = after
        .entities
        .get(&EntityKey::from("/World/Triangle"))
        .expect("after entity");
    assert_ne!(before_entity.metadata_hash, after_entity.metadata_hash);
    assert_ne!(before_entity.full_hash, after_entity.full_hash);
    assert_ne!(before.snapshot_id, after.snapshot_id);
    Ok(())
}

#[test]
fn measurement_metadata_changes_hashes_even_when_canonical_value_is_unchanged() -> Result<()> {
    let stage = fixture()?;
    let baseline = SemanticExtractor::default().extract(&stage, source())?;

    stage
        .prim(openusd::sdf::path("/World/Triangle")?)?
        .attribute("height_unit")
        .set(Value::String("m".to_owned()))?;
    let configured = SemanticConfig {
        nvidia_revit: NvidiaRevitConfig {
            measurement_mappings: vec![NvidiaRevitMeasurementMapping::new(
                "height",
                "length",
                "height_unit",
            )],
            ..Default::default()
        },
        ..Default::default()
    };
    let measured = SemanticExtractor::new(configured).extract(&stage, source())?;

    let baseline_entity = baseline
        .entities
        .get(&EntityKey::from("/World/Triangle"))
        .expect("baseline entity");
    let measured_entity = measured
        .entities
        .get(&EntityKey::from("/World/Triangle"))
        .expect("measured entity");
    let baseline_height = baseline_entity
        .properties
        .iter()
        .find(|property| property.name == "height")
        .expect("baseline height");
    let measured_height = measured_entity
        .properties
        .iter()
        .find(|property| property.name == "height")
        .expect("measured height");

    assert_eq!(baseline_height.value, measured_height.value);
    assert_ne!(baseline_height.measurement, measured_height.measurement);
    assert_ne!(baseline_entity.metadata_hash, measured_entity.metadata_hash);
    assert_ne!(baseline_entity.full_hash, measured_entity.full_hash);
    Ok(())
}

#[test]
#[ignore = "requires the supplied external NVIDIA/Revit Connector export"]
fn real_nvidia_revit_export_properties_reach_semantic_snapshot() -> Result<()> {
    let fixture = usd_support::resolve_external_asset_path("Omniverse/V2/Projet1.usdc");
    let fixture = fixture
        .to_str()
        .expect("real Revit fixture path should be valid UTF-8");
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(fixture)?;

    let config = SemanticConfig {
        nvidia_revit: NvidiaRevitConfig {
            identity: NvidiaRevitIdentityConfig {
                element_id_property: Some("BIM:Instance:ElementId".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        },
        identity: crate::IdentityConfig {
            ifc_guid_candidates: vec!["BIM:Instance:IfcGUID".to_owned()],
            allow_prim_path_fallback: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let snapshot = SemanticExtractor::new(config).extract(&stage, source())?;

    let wall = snapshot
        .entities
        .values()
        .find(|entity| {
            entity.properties.iter().any(|property| {
                property.name == "BIM:Instance:ElementId"
                    && property.value == CanonicalValue::Text("150663".to_owned())
            })
        })
        .expect("real Revit wall entity should be present");

    assert_eq!(wall.identity_source, usd_model::IdentitySource::IfcGuid);
    assert_eq!(wall.semantic.family, None);
    assert_eq!(wall.semantic.type_id, None);
    assert_eq!(wall.semantic.bim.element_id.as_deref(), Some("150663"));
    assert_eq!(wall.semantic.bim.family_name, None);
    assert!(wall.properties.iter().any(|property| {
        property.name == "BIM:Instance:Surface"
            && property.value == CanonicalValue::Text("22 m²".to_owned())
            && property.measurement.is_none()
    }));
    assert!(wall.properties.iter().any(|property| {
        property.name == "BIM:Type:Largeur"
            && property.value == CanonicalValue::Text("200".to_owned())
            && property.measurement.is_none()
    }));

    Ok(())
}

#[test]
fn authored_attribute_display_name_is_extracted_and_changes_hashes() -> Result<()> {
    let stage = fixture()?;
    let baseline = SemanticExtractor::default().extract(&stage, source())?;

    let triangle_key = EntityKey::from("/World/Triangle");
    let baseline_entity = baseline
        .entities
        .get(&triangle_key)
        .expect("baseline triangle entity");
    let baseline_height = baseline_entity
        .properties
        .iter()
        .find(|p| p.name == "height")
        .expect("height property");
    assert_eq!(baseline_height.display_name, None);

    // Set authored displayName metadata on the attribute
    let prim = stage.prim(openusd::sdf::path("/World/Triangle")?)?;
    let height_attr = prim.attribute("height");
    height_attr.set_metadata("displayName", Value::String("Height (Authored)".to_owned()))?;

    let updated = SemanticExtractor::default().extract(&stage, source())?;
    let updated_entity = updated
        .entities
        .get(&triangle_key)
        .expect("updated triangle entity");
    let updated_height = updated_entity
        .properties
        .iter()
        .find(|p| p.name == "height")
        .expect("height property");

    assert_eq!(
        updated_height.display_name.as_deref(),
        Some("Height (Authored)")
    );
    assert_ne!(baseline_entity.metadata_hash, updated_entity.metadata_hash);
    assert_ne!(baseline_entity.full_hash, updated_entity.full_hash);
    assert_ne!(baseline.snapshot_id, updated.snapshot_id);

    Ok(())
}

#[test]
fn extract_stage_fails_closed_on_duplicate_entity_key() -> Result<()> {
    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .in_memory("duplicate-key-collision.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;

    let first = stage.define_prim("/World/WallA")?.set_type_name("Xform")?;
    first
        .create_attribute("omni:hoops:metadata:UNIQUE_ID", "string")?
        .set(Value::String(
            "11111111-1111-4111-8111-111111111111-00000001".to_owned(),
        ))?;

    let second = stage.define_prim("/World/WallB")?.set_type_name("Xform")?;
    second
        .create_attribute("omni:hoops:metadata:UNIQUE_ID", "string")?
        .set(Value::String(
            "11111111-1111-4111-8111-111111111111-00000001".to_owned(),
        ))?;

    let config = SemanticConfig {
        identity: crate::IdentityConfig {
            revit_unique_id_candidates: vec!["omni:hoops:metadata:UNIQUE_ID".to_owned()],
            allow_prim_path_fallback: true,
            ..Default::default()
        },
        ..Default::default()
    };

    let err = SemanticExtractor::new(config)
        .extract(&stage, source())
        .expect_err("duplicate resolved EntityKey must fail closed");
    let message = err.to_string();
    assert!(
        message.contains("duplicate semantic entity key"),
        "unexpected error message: {message}"
    );
    assert!(
        message.contains("/World/WallA") && message.contains("/World/WallB"),
        "error should name both colliding prim paths: {message}"
    );
    Ok(())
}
