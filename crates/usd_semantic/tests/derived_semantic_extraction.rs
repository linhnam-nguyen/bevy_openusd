use std::collections::BTreeMap;
use std::fs;

use anyhow::Result;
use openusd::gf::{Vec3d, Vec3f};
use openusd::sdf::{FieldKey, Path as SdfPath};
use openusd::usd::Stage;
use openusd::vt::{Dictionary, Value};
use tempfile::TempDir;
use usd_model::{
    CompositionArcKind, DependencyEdgeKind, DependencyNodeRef, DerivedSemanticIndex,
    EdgeProvenance, EngineeringEntityKey, EngineeringRole, ExtractionDiagnostic, HashDigest,
    OccurrenceEngineeringBinding, RuntimeOccurrenceRef, SourceDocumentScope, TechnicalSpecKind,
    TypeAttributionStatus,
};
use usd_semantic::{
    DerivedExtractionInput, IncrementalDerivedOutcome, NvidiaRevitConfig,
    NvidiaRevitMeasurementMapping, SemanticConfig, SemanticExtractor, ValidatedEngineeringProfile,
    build_empty_derived_index, compute_derived_provenance, extract_derived_index,
    normalize_layer_logical_id, normalize_portable_relative_path,
    try_update_derived_index_for_transforms,
};

const REVIT_PROFILE_JSON: &str = r#"{
  "schema_version": 1,
  "profile_id": "revit_pump_test",
  "profile_version": "1.0.0",
  "source_system": "revit",
  "selector": {
    "layer_creator_prefix": "Autodesk Revit",
    "layer_creator_contains": null,
    "required_source_extensions": ["usda"]
  },
  "boundary": {
    "allowed_specifiers": ["def"],
    "allowed_prim_types": ["Xform", "Mesh"],
    "allowed_kinds": [],
    "allow_nested_identified_prims": false
  },
  "exclusions": {
    "excluded_path_segments": [],
    "exclude_prototype_subtrees": true,
    "exclude_non_owned_layers": true
  },
  "identity": {
    "instance_id_attribute": "BIM:Instance:ElementId",
    "instance_id_source": "revit_unique_id",
    "allowed_value_types": ["string", "token"],
    "display_name_attribute": "BIM:Instance:Name"
  },
  "type_mapping": {
    "type_id_attribute": "BIM:Type:Id",
    "type_name_attribute": "BIM:Type:Name",
    "mode": "derived_index_only"
  },
  "classification": {
    "category_attribute": "BIM:Instance:Category",
    "family_name_attribute": null,
    "type_name_attribute": "BIM:Type:Name"
  },
  "normalization": {
    "permit_safe_sibling_sort": true
  },
  "capabilities": {
    "engineering_identity": true,
    "bim_classification": true
  },
  "conflict_policy": {
    "duplicate_id": "fail_closed",
    "existing_nemeton_namespace": "idempotent_if_equal_else_fail_closed"
  }
}"#;

fn validated_profile() -> ValidatedEngineeringProfile {
    ValidatedEngineeringProfile::from_json_str(REVIT_PROFILE_JSON)
        .expect("valid engineering profile JSON")
}

fn scope(name: &str) -> SourceDocumentScope {
    SourceDocumentScope::try_new(name).expect("valid source document scope")
}

fn proof_hash(seed: &[u8]) -> HashDigest {
    HashDigest::new(*blake3::hash(seed).as_bytes())
}

fn base_input<'a>(
    source_scope: SourceDocumentScope,
    profile: Option<&'a ValidatedEngineeringProfile>,
) -> DerivedExtractionInput<'a> {
    DerivedExtractionInput {
        source_scope,
        source_proof_hash: proof_hash(b"source-proof-v1"),
        revision_id: "rev-0001".to_owned(),
        is_dirty_working: false,
        profile,
        prior_profile_hash: None,
        logical_root_dir: None,
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    }
}

fn nemeton_custom_data(id: &str, source: &str, role: &str, name: Option<&str>) -> Value {
    let mut nemeton = Dictionary::new();
    nemeton.insert("id".to_owned(), Value::String(id.to_owned()));
    nemeton.insert("source".to_owned(), Value::String(source.to_owned()));
    nemeton.insert("role".to_owned(), Value::String(role.to_owned()));
    if let Some(display_name) = name {
        nemeton.insert("name".to_owned(), Value::String(display_name.to_owned()));
    }
    let mut custom = Dictionary::new();
    custom.insert("nemeton".to_owned(), Value::Dictionary(nemeton));
    Value::Dictionary(custom)
}

fn define_triangle_mesh(stage: &Stage, path: &str, offset_x: f32) -> Result<()> {
    let mesh = stage.define_prim(path)?.set_type_name("Mesh")?;
    mesh.create_attribute("points", "point3f[]")?
        .set_custom(false)?
        .set(Value::Vec3fVec(vec![
            Vec3f::from([offset_x, 0.0, 0.0]),
            Vec3f::from([offset_x + 1.0, 0.0, 0.0]),
            Vec3f::from([offset_x, 1.0, 0.0]),
        ]))?;
    mesh.create_attribute("faceVertexCounts", "int[]")?
        .set_custom(false)?
        .set(Value::IntVec(vec![3]))?;
    mesh.create_attribute("faceVertexIndices", "int[]")?
        .set_custom(false)?
        .set(Value::IntVec(vec![0, 1, 2]))?;
    Ok(())
}

fn new_stage(name: &str) -> Result<Stage> {
    Ok(Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .in_memory(name)?)
}

#[test]
fn two_pump_meshes_belong_to_one_identified_instance() -> Result<()> {
    let stage = new_stage("pump-multi-mesh.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;

    let pump = stage
        .define_prim("/World/Pump_001")?
        .set_type_name("Xform")?
        .set_metadata(
            "customData",
            nemeton_custom_data("PUMP-001", "revit", "instance", Some("Main Pump")),
        )?;
    pump.create_attribute("BIM:Type:Id", "string")?
        .set(Value::String("TYPE-PUMP-A".to_owned()))?;
    pump.create_attribute("BIM:Type:Name", "string")?
        .set(Value::String("Centrifugal Pump A".to_owned()))?;

    define_triangle_mesh(&stage, "/World/Pump_001/BodyMesh", 0.0)?;
    define_triangle_mesh(&stage, "/World/Pump_001/ImpellerMesh", 2.0)?;
    stage
        .prim("/World/Pump_001/BodyMesh")?
        .create_attribute("wallThickness", "double")?
        .set(Value::Double(12.5))?;

    let profile = validated_profile();
    let input = base_input(scope("model:pump"), Some(&profile));
    let extractor = SemanticExtractor::new(SemanticConfig::default());
    let index = extractor.extract_derived_index(&stage, &input)?;

    let pump_key = EngineeringEntityKey::try_new(
        scope("model:pump"),
        "revit",
        EngineeringRole::Instance,
        "PUMP-001",
    )?;
    assert_eq!(index.engineering_entities.len(), 1);
    let record = index
        .engineering_entities
        .get(&pump_key)
        .expect("verified pump engineering record");
    assert_eq!(record.display_name.as_deref(), Some("Main Pump"));

    let owned_paths: Vec<&str> = record
        .owned_technical_specs
        .iter()
        .map(|key| key.spec_path())
        .collect();
    assert!(owned_paths.contains(&"/World/Pump_001"));
    assert!(owned_paths.contains(&"/World/Pump_001/BodyMesh"));
    assert!(owned_paths.contains(&"/World/Pump_001/BodyMesh.points"));
    assert!(owned_paths.contains(&"/World/Pump_001/BodyMesh.wallThickness"));
    assert!(owned_paths.contains(&"/World/Pump_001/ImpellerMesh"));
    assert!(owned_paths.contains(&"/World/Pump_001/ImpellerMesh.points"));

    let owns_edge_count = index
        .dependencies
        .iter()
        .filter(|edge| {
            edge.kind == DependencyEdgeKind::EngineeringOwnsSpec
                && edge.source
                    == DependencyNodeRef::Engineering {
                        key: pump_key.clone(),
                    }
        })
        .count();
    assert_eq!(owns_edge_count, record.owned_technical_specs.len());

    let occurrences: Vec<_> = index
        .physical_occurrences
        .values()
        .filter(|occ| {
            matches!(
                &occ.binding,
                OccurrenceEngineeringBinding::VerifiedInstance { key } if key == &pump_key
            ) || (occ.binding == OccurrenceEngineeringBinding::GenericTechnical
                && occ.owning_engineering_key.as_ref() == Some(&pump_key))
        })
        .collect();
    let occ_paths: Vec<&str> = occurrences
        .iter()
        .map(|occ| occ.prim_path.as_str())
        .collect();
    assert_eq!(
        occ_paths,
        vec![
            "/World/Pump_001",
            "/World/Pump_001/BodyMesh",
            "/World/Pump_001/ImpellerMesh",
        ]
    );
    for occ in occurrences {
        if occ.prim_path == "/World/Pump_001" {
            assert_eq!(
                occ.binding,
                OccurrenceEngineeringBinding::VerifiedInstance {
                    key: pump_key.clone()
                }
            );
        } else {
            assert_eq!(occ.binding, OccurrenceEngineeringBinding::GenericTechnical);
            assert_eq!(occ.owning_engineering_key.as_ref(), Some(&pump_key));
        }
    }

    Ok(())
}

#[test]
fn shared_type_with_hundred_instances_has_no_synthetic_prims_or_double_counting() -> Result<()> {
    let stage = new_stage("hundred-instances.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;

    for idx in 0..100u32 {
        let path = format!("/World/Pump_{idx:03}");
        let prim = stage
            .define_prim(&path)?
            .set_type_name("Xform")?
            .set_metadata(
                "customData",
                nemeton_custom_data(
                    &format!("INST-{idx:03}"),
                    "revit",
                    "instance",
                    Some(&format!("Pump {idx:03}")),
                ),
            )?;
        prim.create_attribute("BIM:Type:Id", "string")?
            .set(Value::String("SHARED-TYPE-01".to_owned()))?;
        prim.create_attribute("BIM:Type:Name", "string")?
            .set(Value::String("Standard Circulation Pump".to_owned()))?;
    }

    let profile = validated_profile();
    let input = base_input(scope("model:fleet"), Some(&profile));
    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    assert_eq!(index.engineering_entities.len(), 100);
    assert_eq!(index.engineering_types.len(), 1);
    assert!(index.diagnostics.is_empty());

    let type_key = EngineeringEntityKey::try_new(
        scope("model:fleet"),
        "revit",
        EngineeringRole::Type,
        "SHARED-TYPE-01",
    )?;
    let type_record = index
        .engineering_types
        .get(&type_key)
        .expect("single shared engineering type record");
    assert_eq!(
        type_record.type_name.as_deref(),
        Some("Standard Circulation Pump")
    );
    assert_eq!(
        type_record.attribution,
        TypeAttributionStatus::VerifiedInstanceMetadata {
            attribute: "BIM:Type:Id".to_owned()
        }
    );
    assert_eq!(type_record.instance_keys.len(), 100);

    let type_edges = index
        .dependencies
        .iter()
        .filter(|edge| {
            edge.kind == DependencyEdgeKind::TypeToInstance
                && edge.source
                    == DependencyNodeRef::Engineering {
                        key: type_key.clone(),
                    }
        })
        .count();
    assert_eq!(type_edges, 100);

    // No synthetic type prims are authored or materialized as occurrences.
    assert!(!index.physical_occurrences.values().any(|occ| matches!(
        occ.binding,
        OccurrenceEngineeringBinding::VerifiedType { .. }
    )));
    assert_eq!(index.physical_occurrences.len(), 101); // /World + 100 pumps

    Ok(())
}

#[test]
fn two_placements_of_referenced_enriched_model_yield_two_occurrences_and_zero_collisions()
-> Result<()> {
    let dir = TempDir::new()?;
    let pump_path = dir.path().join("pump.usda");
    let scene_path = dir.path().join("scene.usda");

    fs::write(
        &pump_path,
        r#"#usda 1.0
(
    defaultPrim = "PumpAsset"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "PumpAsset" {
    def Xform "Pump_001" (
        customData = {
            dictionary nemeton = {
                string id = "PUMP-REF-01"
                string name = "Referenced Pump"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string BIM:Type:Id = "TYPE-REF-01"
        custom string BIM:Type:Name = "Inline Pump"

        def Mesh "BodyMesh" {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        }
    }
}
"#,
    )?;

    fs::write(
        &scene_path,
        r#"#usda 1.0
(
    defaultPrim = "Scene"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "Scene" {
    def Xform "PlaceA" (
        prepend references = @./pump.usda@
    ) {
        double3 xformOp:translate = (1, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "PlaceB" (
        prepend references = @./pump.usda@
    ) {
        double3 xformOp:translate = (10, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#,
    )?;

    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(scene_path.to_str().expect("utf8 scene path"))?;

    let profile = validated_profile();
    let input = base_input(scope("scene:two-placements"), Some(&profile));
    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    assert!(!index.has_identity_collisions());
    assert_eq!(index.engineering_entities.len(), 1);

    let pump_key = EngineeringEntityKey::try_new(
        scope("scene:two-placements"),
        "revit",
        EngineeringRole::Instance,
        "PUMP-REF-01",
    )?;

    let pump_occurrences: Vec<_> = index
        .physical_occurrences
        .values()
        .filter(|occ| {
            occ.binding
                == OccurrenceEngineeringBinding::VerifiedInstance {
                    key: pump_key.clone(),
                }
        })
        .collect();
    assert_eq!(pump_occurrences.len(), 2);

    let place_a = pump_occurrences
        .iter()
        .find(|occ| occ.prim_path == "/Scene/PlaceA/Pump_001")
        .expect("PlaceA pump occurrence");
    let place_b = pump_occurrences
        .iter()
        .find(|occ| occ.prim_path == "/Scene/PlaceB/Pump_001")
        .expect("PlaceB pump occurrence");

    assert_ne!(place_a.key, place_b.key);
    assert_eq!(place_a.key.placement_chain(), &["/Scene/PlaceA"]);
    assert_eq!(place_b.key.placement_chain(), &["/Scene/PlaceB"]);
    assert_eq!(place_a.world_transform.translation_mm, [1000, 0, 0]);
    assert_eq!(place_b.world_transform.translation_mm, [10000, 0, 0]);

    let body_a = index
        .physical_occurrences
        .values()
        .find(|occ| occ.prim_path == "/Scene/PlaceA/Pump_001/BodyMesh")
        .expect("PlaceA body mesh occurrence");
    let body_b = index
        .physical_occurrences
        .values()
        .find(|occ| occ.prim_path == "/Scene/PlaceB/Pump_001/BodyMesh")
        .expect("PlaceB body mesh occurrence");
    assert_eq!(body_a.owning_engineering_key.as_ref(), Some(&pump_key));
    assert_eq!(body_b.owning_engineering_key.as_ref(), Some(&pump_key));
    assert_eq!(body_a.world_transform.translation_mm, [1000, 0, 0]);
    assert_eq!(body_b.world_transform.translation_mm, [10000, 0, 0]);

    let has_ref_edges = index.dependencies.iter().any(|edge| {
        matches!(
            edge.kind,
            DependencyEdgeKind::Composition {
                arc_kind: CompositionArcKind::Reference,
                ..
            }
        )
    });
    assert!(has_ref_edges);

    let layer_ids: Vec<&str> = index
        .technical_specs
        .keys()
        .map(|key| key.logical_layer_id())
        .collect();
    assert!(layer_ids.contains(&"scene.usda"));
    assert!(layer_ids.contains(&"pump.usda"));

    Ok(())
}

#[test]
fn identical_meshes_with_distinct_ids_and_many_to_many_runtime_bindings() -> Result<()> {
    let stage = new_stage("identical-meshes.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;

    define_triangle_mesh(&stage, "/World/ValveA", 0.0)?;
    stage.prim("/World/ValveA")?.set_metadata(
        "customData",
        nemeton_custom_data("VALVE-A", "revit", "instance", Some("Valve A")),
    )?;
    stage
        .prim("/World/ValveA")?
        .create_attribute("BIM:Type:Id", "string")?
        .set(Value::String("VALVE-TYPE".to_owned()))?;

    define_triangle_mesh(&stage, "/World/ValveB", 0.0)?;
    stage.prim("/World/ValveB")?.set_metadata(
        "customData",
        nemeton_custom_data("VALVE-B", "revit", "instance", Some("Valve B")),
    )?;
    stage
        .prim("/World/ValveB")?
        .create_attribute("BIM:Type:Id", "string")?
        .set(Value::String("VALVE-TYPE".to_owned()))?;

    let shared_runtime = RuntimeOccurrenceRef::SceneMember {
        member_id: "member-shared".to_owned(),
        local_prim_path: "/SharedGroup".to_owned(),
    };
    let member_a = RuntimeOccurrenceRef::SceneMember {
        member_id: "member-a".to_owned(),
        local_prim_path: "/World/ValveA".to_owned(),
    };
    let member_b = RuntimeOccurrenceRef::SceneMember {
        member_id: "member-b".to_owned(),
        local_prim_path: "/World/ValveB".to_owned(),
    };

    let profile = validated_profile();
    let mut input = base_input(scope("model:valves"), Some(&profile));
    input.runtime_occurrence_bindings.insert(
        "/World/ValveA".to_owned(),
        vec![member_a.clone(), shared_runtime.clone()],
    );
    input.runtime_occurrence_bindings.insert(
        "/World/ValveB".to_owned(),
        vec![member_b.clone(), shared_runtime.clone()],
    );

    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    let key_a = EngineeringEntityKey::try_new(
        scope("model:valves"),
        "revit",
        EngineeringRole::Instance,
        "VALVE-A",
    )?;
    let key_b = EngineeringEntityKey::try_new(
        scope("model:valves"),
        "revit",
        EngineeringRole::Instance,
        "VALVE-B",
    )?;
    assert_ne!(key_a, key_b);
    assert!(index.engineering_entities.contains_key(&key_a));
    assert!(index.engineering_entities.contains_key(&key_b));

    let occ_a = index
        .physical_occurrences
        .values()
        .find(|occ| occ.runtime_occurrences.contains(&member_a))
        .expect("ValveA occurrence");
    let occ_b = index
        .physical_occurrences
        .values()
        .find(|occ| occ.runtime_occurrences.contains(&member_b))
        .expect("ValveB occurrence");

    assert_ne!(occ_a.key, occ_b.key);
    assert!(occ_a.geometry.is_some());
    assert_eq!(occ_a.geometry, occ_b.geometry);

    let shared_hits: Vec<_> = index
        .physical_occurrences
        .values()
        .filter(|occ| occ.runtime_occurrences.contains(&shared_runtime))
        .collect();
    assert_eq!(shared_hits.len(), 2);

    Ok(())
}

#[test]
fn generic_prim_collisions_malformed_data_missing_type_and_usd_prototype_safety() -> Result<()> {
    let dir = TempDir::new()?;
    let proto_path = dir.path().join("proto.usda");
    let scene_path = dir.path().join("scene.usda");

    fs::write(
        &proto_path,
        r#"#usda 1.0
(
    defaultPrim = "ProtoRoot"
)

def Xform "ProtoRoot" {
    def Mesh "Shape" {
        int[] faceVertexCounts = [3]
        int[] faceVertexIndices = [0, 1, 2]
        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
    }
}
"#,
    )?;

    fs::write(
        &scene_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World" {
    def Xform "GenericBox" {
    }

    def Xform "DupA" (
        customData = {
            dictionary nemeton = {
                string id = "DUP-01"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
    }

    def Xform "DupB" (
        customData = {
            dictionary nemeton = {
                string id = "DUP-01"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
    }

    def Xform "Malformed" (
        customData = {
            dictionary nemeton = {
                string id = "BAD-01"
                string role = "not_a_role"
                string source = "revit"
            }
        }
    ) {
    }

    def Xform "InstancedNoType" (
        instanceable = true
        prepend references = @./proto.usda@
        customData = {
            dictionary nemeton = {
                string id = "INST-PROTO-01"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
    }

    class "AuthoredTypePrim" (
        customData = {
            dictionary nemeton = {
                string id = "AUTHORED-TYPE-01"
                string name = "Authored Valve Type"
                string role = "type"
                string source = "revit"
            }
        }
    ) {
    }

    def Xform "TypedViaAuthoredPrim" (
        prepend inherits = </World/AuthoredTypePrim>
        customData = {
            dictionary nemeton = {
                string id = "INST-TYPED-01"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
    }
}
"#,
    )?;

    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(scene_path.to_str().expect("utf8 scene path"))?;

    let input = base_input(scope("scene:diagnostics"), None);
    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    // Generic prim is preserved as technical spec + GenericTechnical occurrence.
    let generic_occ = index
        .physical_occurrences
        .values()
        .find(|occ| occ.prim_path == "/World/GenericBox")
        .expect("GenericBox occurrence");
    assert_eq!(
        generic_occ.binding,
        OccurrenceEngineeringBinding::GenericTechnical
    );
    assert_eq!(generic_occ.owning_engineering_key, None);

    // Duplicate ID collision is surfaced and never silently overwritten.
    assert!(index.has_identity_collisions());
    let dup_key = EngineeringEntityKey::try_new(
        scope("scene:diagnostics"),
        "revit",
        EngineeringRole::Instance,
        "DUP-01",
    )?;
    assert!(!index.engineering_entities.contains_key(&dup_key));
    assert!(index.diagnostics.iter().any(|diag| matches!(
        diag,
        ExtractionDiagnostic::DuplicateEngineeringIdentity { key, .. } if key == &dup_key
    )));
    for path in ["/World/DupA", "/World/DupB"] {
        let occ = index
            .physical_occurrences
            .values()
            .find(|occ| occ.prim_path == path)
            .expect("colliding occurrence");
        assert!(matches!(
            &occ.binding,
            OccurrenceEngineeringBinding::UnresolvedCollision { conflicting_key, .. }
                if conflicting_key == &dup_key
        ));
    }

    // Malformed customData.nemeton records diagnostic and fabricates nothing.
    assert!(index.diagnostics.iter().any(|diag| matches!(
        diag,
        ExtractionDiagnostic::InvalidNemetonCustomData { prim_path, .. }
            if prim_path == "/World/Malformed"
    )));
    let malformed_occ = index
        .physical_occurrences
        .values()
        .find(|occ| occ.prim_path == "/World/Malformed")
        .expect("Malformed occurrence");
    assert_eq!(
        malformed_occ.binding,
        OccurrenceEngineeringBinding::GenericTechnical
    );

    // USD instance prototype is preserved on the occurrence, yet NEVER inferred as an engineering type.
    let proto_inst_key = EngineeringEntityKey::try_new(
        scope("scene:diagnostics"),
        "revit",
        EngineeringRole::Instance,
        "INST-PROTO-01",
    )?;
    let proto_inst_record = index
        .engineering_entities
        .get(&proto_inst_key)
        .expect("InstancedNoType record");
    assert_eq!(proto_inst_record.type_key, None);
    assert!(matches!(
        proto_inst_record.type_attribution,
        TypeAttributionStatus::Unknown { .. }
    ));
    assert!(index.diagnostics.iter().any(|diag| matches!(
        diag,
        ExtractionDiagnostic::UnknownTypeAttribution { instance_key, .. }
            if instance_key == &proto_inst_key
    )));
    let proto_inst_occ = index
        .physical_occurrences
        .values()
        .find(|occ| occ.prim_path == "/World/InstancedNoType")
        .expect("InstancedNoType occurrence");
    assert!(proto_inst_occ.is_instance);
    assert!(proto_inst_occ.prototype_path.is_some());

    // Authored EngineeringRole::Type prim is verified via VerifiedAuthoredTypePrim.
    let authored_type_key = EngineeringEntityKey::try_new(
        scope("scene:diagnostics"),
        "revit",
        EngineeringRole::Type,
        "AUTHORED-TYPE-01",
    )?;
    assert_eq!(index.engineering_types.len(), 1);
    let typed_inst_key = EngineeringEntityKey::try_new(
        scope("scene:diagnostics"),
        "revit",
        EngineeringRole::Instance,
        "INST-TYPED-01",
    )?;
    let typed_inst_record = index
        .engineering_entities
        .get(&typed_inst_key)
        .expect("TypedViaAuthoredPrim record");
    assert_eq!(
        typed_inst_record.type_key.as_ref(),
        Some(&authored_type_key)
    );
    assert!(matches!(
        typed_inst_record.type_attribution,
        TypeAttributionStatus::VerifiedAuthoredTypePrim { ref prim_path, .. }
            if prim_path == "/World/AuthoredTypePrim"
    ));

    Ok(())
}

#[test]
fn units_type_name_time_samples_ordered_targets_and_uncertain_dependency_affect_signatures()
-> Result<()> {
    fn build_stage_from_usda(
        dir: &TempDir,
        name: &str,
        meters_per_unit: &str,
        up_axis: &str,
        pressure_type: &str,
        sample_10: &str,
        mat_targets: &str,
    ) -> Result<Stage> {
        let path = dir.path().join(name);
        let content = format!(
            r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = {meters_per_unit}
    upAxis = "{up_axis}"
    timeCodesPerSecond = 24
    startTimeCode = 0
    endTimeCode = 10
)

def Xform "World" {{
    def Xform "MatA" {{
    }}
    def Xform "MatB" {{
    }}
    def Xform "Pump" (
        customData = {{
            dictionary nemeton = {{
                string id = "P-SIG-1"
                string role = "instance"
                string source = "revit"
            }}
        }}
    ) {{
        custom double height = 10.0
        custom string height_unit = "[ft_i]"
        custom {pressure_type} pressure.timeSamples = {{
            0: 1.0,
            5: 2.5,
            10: {sample_10},
        }}
        rel material:binding:preview = [{mat_targets}] (
            bindMaterialAs = "strongerThanDescendants"
        )
        rel feeds = [</World/MatA>, </World/DoesNotExist>]
    }}
}}
"#
        );
        fs::write(&path, content)?;
        Ok(Stage::builder()
            .schema_registry(openusd_schemas::schema_registry())
            .open(path.to_str().expect("utf8 path"))?)
    }

    let dir = TempDir::new()?;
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
    let input = base_input(scope("model:sigs"), None);

    let stage_base = build_stage_from_usda(
        &dir,
        "base.usda",
        "1",
        "Z",
        "double",
        "4.0",
        "</World/MatA>, </World/MatB>",
    )?;
    let idx_base = extract_derived_index(&stage_base, &input, &config)?;

    assert!((idx_base.stage_units.meters_per_unit - 1.0).abs() < f64::EPSILON);
    assert_eq!(idx_base.stage_units.up_axis, "Z");
    assert_eq!(idx_base.stage_units.time_codes_per_second, Some(24.0));
    assert_eq!(idx_base.stage_units.start_time_code, Some(0.0));
    assert_eq!(idx_base.stage_units.end_time_code, Some(10.0));

    // Verify MeasurementMetadata attached via crate::nvidia.
    let height_spec = idx_base
        .technical_specs
        .values()
        .find(|spec| {
            spec.key.spec_path() == "/World/Pump.height"
                && spec.key.spec_kind() == TechnicalSpecKind::Attribute
        })
        .expect("height attribute spec");
    let height_field = height_spec.fields.get("height").expect("height field");
    let measurement = height_field
        .measurement
        .as_ref()
        .expect("attached MeasurementMetadata");
    assert_eq!(measurement.quantity.as_str(), "length");
    assert_eq!(measurement.canonical_unit.as_str(), "m");
    assert_eq!(
        measurement.source_unit.as_ref().map(|u| u.as_str()),
        Some("[ft_i]")
    );

    // Verify timeSamples sorted and preserved.
    let pressure_spec = idx_base
        .technical_specs
        .values()
        .find(|spec| spec.key.spec_path() == "/World/Pump.pressure")
        .expect("pressure attribute spec");
    let pressure_field = pressure_spec
        .fields
        .get("pressure")
        .expect("pressure field");
    assert_eq!(pressure_field.usd_type_name.as_deref(), Some("double"));
    assert_eq!(pressure_field.time_samples.len(), 3);
    assert_eq!(pressure_field.time_samples[0].time_code, 0.0);
    assert_eq!(pressure_field.time_samples[1].time_code, 5.0);
    assert_eq!(pressure_field.time_samples[2].time_code, 10.0);

    // Verify ordered material binding edges with purpose & strength.
    let mat_edges: Vec<_> = idx_base
        .dependencies
        .iter()
        .filter(|edge| {
            matches!(edge.provenance, EdgeProvenance::Composed { ref stage_path } if stage_path == "/World/Pump")
                && matches!(
                    edge.kind,
                    DependencyEdgeKind::MaterialBinding {
                        purpose: Some(ref purpose),
                        strength: Some(ref strength),
                        ..
                    } if purpose == "preview" && strength == "strongerThanDescendants"
                )
        })
        .collect();
    assert_eq!(mat_edges.len(), 2);

    // Verify unresolved target produces UncertainDependency + EdgeProvenance::Uncertain.
    assert!(idx_base.diagnostics.iter().any(|diag| matches!(
        diag,
        ExtractionDiagnostic::UncertainDependency { prim_path, detail }
            if prim_path == "/World/Pump" && detail.contains("/World/DoesNotExist")
    )));
    assert!(idx_base.dependencies.iter().any(|edge| {
        matches!(edge.provenance, EdgeProvenance::Uncertain { .. })
            && edge.target
                == DependencyNodeRef::StagePrim {
                    prim_path: "/World/DoesNotExist".to_owned(),
                }
    }));

    // Mutating a single timeSample changes spec signature and index_id.
    let stage_time_mut = build_stage_from_usda(
        &dir,
        "time_mut.usda",
        "1",
        "Z",
        "double",
        "4.5",
        "</World/MatA>, </World/MatB>",
    )?;
    let idx_time_mut = extract_derived_index(&stage_time_mut, &input, &config)?;
    assert_ne!(idx_base.index_id, idx_time_mut.index_id);

    // Changing USD typeName changes spec signature and index_id.
    let stage_type_mut = build_stage_from_usda(
        &dir,
        "type_mut.usda",
        "1",
        "Z",
        "float",
        "4.0",
        "</World/MatA>, </World/MatB>",
    )?;
    let idx_type_mut = extract_derived_index(&stage_type_mut, &input, &config)?;
    assert_ne!(idx_base.index_id, idx_type_mut.index_id);

    // Reordering relationship/material targets changes spec signature, order_index, and index_id.
    let stage_reordered = build_stage_from_usda(
        &dir,
        "reordered.usda",
        "1",
        "Z",
        "double",
        "4.0",
        "</World/MatB>, </World/MatA>",
    )?;
    let idx_reordered = extract_derived_index(&stage_reordered, &input, &config)?;
    assert_ne!(idx_base.index_id, idx_reordered.index_id);
    let reordered_rel = idx_reordered
        .technical_specs
        .values()
        .find(|spec| spec.key.spec_path() == "/World/Pump.material:binding:preview")
        .expect("reordered material binding spec");
    assert_eq!(
        reordered_rel
            .fields
            .get("material:binding:preview")
            .expect("rel field")
            .ordered_targets,
        vec!["/World/MatB".to_owned(), "/World/MatA".to_owned()]
    );

    // Changing stage units changes technical spec signatures and index_id.
    let stage_units_mut = build_stage_from_usda(
        &dir,
        "units_mut.usda",
        "0.01",
        "Y",
        "double",
        "4.0",
        "</World/MatA>, </World/MatB>",
    )?;
    let idx_units_mut = extract_derived_index(&stage_units_mut, &input, &config)?;
    assert_ne!(idx_base.index_id, idx_units_mut.index_id);

    Ok(())
}

#[test]
fn provenance_sensitivity_and_deterministic_serialization() -> Result<()> {
    let stage = new_stage("determinism.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;
    let pump = stage
        .define_prim("/World/Pump")?
        .set_type_name("Xform")?
        .set_metadata(
            "customData",
            nemeton_custom_data("DET-01", "revit", "instance", Some("Det Pump")),
        )?;
    pump.create_attribute("BIM:Type:Id", "string")?
        .set(Value::String("DET-TYPE".to_owned()))?;
    pump.create_attribute("xformOp:translate", "double3")?
        .set(Value::Vec3d(Vec3d::from([1.5, 2.0, -3.0])))?;
    pump.create_attribute("xformOpOrder", "token[]")?
        .set(Value::TokenVec(vec!["xformOp:translate".into()]))?;

    let profile = validated_profile();
    let config = SemanticConfig::default();
    let input = base_input(scope("model:det"), Some(&profile));

    let expected_prov = compute_derived_provenance(&input, &config);
    let first = SemanticExtractor::new(config.clone()).extract_derived_index(&stage, &input)?;
    let second = extract_derived_index(&stage, &input, &config)?;

    assert!(first.matches_provenance(&expected_prov));
    assert_eq!(first.index_id, second.index_id);
    assert_eq!(first, second);
    assert_eq!(
        serde_json::to_vec(&first)?,
        serde_json::to_vec(&second)?,
        "repeated derived extraction must produce byte-identical JSON"
    );

    // Round-trip JSON deserialization matches identically.
    let round_tripped: DerivedSemanticIndex = serde_json::from_slice(&serde_json::to_vec(&first)?)?;
    assert_eq!(first, round_tripped);

    // Mutate profile -> None.
    let input_no_profile = DerivedExtractionInput {
        profile: None,
        ..input.clone()
    };
    let prov_no_profile = compute_derived_provenance(&input_no_profile, &config);
    assert!(!first.matches_provenance(&prov_no_profile));
    let idx_no_profile = extract_derived_index(&stage, &input_no_profile, &config)?;
    assert_ne!(first.index_id, idx_no_profile.index_id);

    // Mutate config.
    let config_alt = SemanticConfig {
        translation_mm_per_unit: 100.0,
        ..Default::default()
    };
    let prov_alt_cfg = compute_derived_provenance(&input, &config_alt);
    assert!(!first.matches_provenance(&prov_alt_cfg));
    let idx_alt_cfg = extract_derived_index(&stage, &input, &config_alt)?;
    assert_ne!(first.index_id, idx_alt_cfg.index_id);

    // Mutate source_proof_hash.
    let input_proof = DerivedExtractionInput {
        source_proof_hash: proof_hash(b"source-proof-v2"),
        ..input.clone()
    };
    assert!(!first.matches_provenance(&compute_derived_provenance(&input_proof, &config)));
    assert_ne!(
        first.index_id,
        extract_derived_index(&stage, &input_proof, &config)?.index_id
    );

    // Mutate revision_id.
    let input_rev = DerivedExtractionInput {
        revision_id: "rev-0002".to_owned(),
        ..input.clone()
    };
    assert!(!first.matches_provenance(&compute_derived_provenance(&input_rev, &config)));
    assert_ne!(
        first.index_id,
        extract_derived_index(&stage, &input_rev, &config)?.index_id
    );

    // Mutate is_dirty_working.
    let input_dirty = DerivedExtractionInput {
        is_dirty_working: true,
        ..input.clone()
    };
    assert!(!first.matches_provenance(&compute_derived_provenance(&input_dirty, &config)));
    assert_ne!(
        first.index_id,
        extract_derived_index(&stage, &input_dirty, &config)?.index_id
    );

    Ok(())
}

#[test]
fn unsupported_opaque_field_value_emits_diagnostic_without_dropping_field() -> Result<()> {
    let stage = new_stage("opaque-field.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;
    let root_id = stage.root_layer().identifier().to_owned();
    stage.edit_layer(&root_id, |edit| {
        let attr_path = SdfPath::new("/World.opaqueProp").expect("valid attr path");
        edit.data_mut()
            .create_spec(attr_path.clone(), openusd::sdf::SpecType::Attribute);
        edit.data_mut().set_field(
            &attr_path,
            FieldKey::TypeName.as_str(),
            Value::token("opaque"),
        );
        edit.data_mut()
            .set_field(&attr_path, FieldKey::Default.as_str(), Value::Opaque);
        Ok(())
    })?;

    let input = base_input(scope("model:opaque"), None);
    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    assert!(index.diagnostics.iter().any(|diag| matches!(
        diag,
        ExtractionDiagnostic::UnsupportedFieldValue { spec_path, field, .. }
            if spec_path == "/World.opaqueProp" && field == "default"
    )));
    let spec = index
        .technical_specs
        .values()
        .find(|spec| spec.key.spec_path() == "/World.opaqueProp")
        .expect("opaque attribute spec must not be dropped");
    assert!(spec.fields.contains_key("opaqueProp"));

    Ok(())
}

#[test]
fn standalone_sibling_directory_reference_uses_relative_posix_layer_id() -> Result<()> {
    let dir = TempDir::new()?;
    let scenes_dir = dir.path().join("scenes");
    let models_dir = dir.path().join("models");
    fs::create_dir_all(&scenes_dir)?;
    fs::create_dir_all(&models_dir)?;

    fs::write(
        models_dir.join("pump.usda"),
        r#"#usda 1.0
(
    defaultPrim = "Pump"
)
def Xform "Pump" {}
"#,
    )?;
    let site_path = scenes_dir.join("site.usda");
    fs::write(
        &site_path,
        r#"#usda 1.0
(
    defaultPrim = "Site"
)
def Xform "Site" {
    def Xform "UnitA" (
        prepend references = @../models/pump.usda@
    ) {}
}
"#,
    )?;

    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(site_path.to_str().expect("utf8 site path"))?;
    let input = base_input(scope("scene:standalone-sibling"), None);
    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    let layer_ids: Vec<&str> = index
        .technical_specs
        .keys()
        .map(|key| key.logical_layer_id())
        .collect();
    assert!(layer_ids.contains(&"site.usda"), "got {layer_ids:?}");
    assert!(
        layer_ids.contains(&"../models/pump.usda"),
        "expected portable relative logical layer ID '../models/pump.usda', got {layer_ids:?}"
    );
    for layer_id in &layer_ids {
        assert!(
            !layer_id.contains(":/") && !layer_id.starts_with('/'),
            "absolute path leaked into logical_layer_id: {layer_id}"
        );
    }

    Ok(())
}

#[test]
fn list_op_operations_and_nested_value_vec_dictionaries_are_distinct_and_deterministic()
-> Result<()> {
    fn stage_with_api_schema_line(dir: &TempDir, name: &str, api_line: &str) -> Result<Stage> {
        let path = dir.path().join(name);
        fs::write(
            &path,
            format!(
                r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" (
    {api_line}
) {{}}
"#
            ),
        )?;
        Ok(Stage::builder()
            .schema_registry(openusd_schemas::schema_registry())
            .open(path.to_str().expect("utf8 path"))?)
    }

    let dir = TempDir::new()?;
    let input = base_input(scope("model:listops"), None);
    let config = SemanticConfig::default();

    let s_prepend =
        stage_with_api_schema_line(&dir, "prepend.usda", r#"prepend apiSchemas = ["FooAPI"]"#)?;
    let s_append =
        stage_with_api_schema_line(&dir, "append.usda", r#"append apiSchemas = ["FooAPI"]"#)?;
    let s_explicit =
        stage_with_api_schema_line(&dir, "explicit.usda", r#"apiSchemas = ["FooAPI"]"#)?;
    let s_delete =
        stage_with_api_schema_line(&dir, "delete.usda", r#"delete apiSchemas = ["FooAPI"]"#)?;
    let s_reorder =
        stage_with_api_schema_line(&dir, "reorder.usda", r#"reorder apiSchemas = ["FooAPI"]"#)?;

    let idx_prepend = extract_derived_index(&s_prepend, &input, &config)?;
    let idx_append = extract_derived_index(&s_append, &input, &config)?;
    let idx_explicit = extract_derived_index(&s_explicit, &input, &config)?;
    let idx_delete = extract_derived_index(&s_delete, &input, &config)?;
    let idx_reorder = extract_derived_index(&s_reorder, &input, &config)?;

    let world_api_field = |idx: &DerivedSemanticIndex| {
        idx.technical_specs
            .values()
            .find(|spec| {
                spec.key.spec_path() == "/World" && spec.key.spec_kind() == TechnicalSpecKind::Prim
            })
            .expect("World prim spec")
            .fields
            .get("apiSchemas")
            .expect("apiSchemas field")
            .default_value
            .clone()
    };

    let variants = [
        (
            "prepend",
            world_api_field(&idx_prepend),
            idx_prepend.index_id,
        ),
        ("append", world_api_field(&idx_append), idx_append.index_id),
        (
            "explicit",
            world_api_field(&idx_explicit),
            idx_explicit.index_id,
        ),
        ("delete", world_api_field(&idx_delete), idx_delete.index_id),
        (
            "reorder",
            world_api_field(&idx_reorder),
            idx_reorder.index_id,
        ),
    ];
    for i in 0..variants.len() {
        for j in (i + 1)..variants.len() {
            assert_ne!(
                variants[i].1, variants[j].1,
                "list-op field values must differ between {} and {}",
                variants[i].0, variants[j].0
            );
            assert_ne!(
                variants[i].2, variants[j].2,
                "index_id must differ between {} and {}",
                variants[i].0, variants[j].0
            );
        }
    }

    // Nested Dictionary containing a ValueVec of a 16-key Dictionary must serialize as valid
    // deterministic JSON without HashMap RandomState nondeterminism.
    let build_nested_stage = || -> Result<Stage> {
        let stage = new_stage("nested-dict.usda")?;
        stage.define_prim("/World")?.set_type_name("Xform")?;
        let root_id = stage.root_layer().identifier().to_owned();
        stage.edit_layer(&root_id, |edit| {
            let mut inner = Dictionary::new();
            for k in 0..16u32 {
                inner.insert(format!("key_{k:02}"), Value::Int(k as i32));
            }
            let mut outer = Dictionary::new();
            outer.insert(
                "nested_vec".to_owned(),
                Value::ValueVec(vec![Value::Dictionary(inner)]),
            );
            let world_path = SdfPath::new("/World").expect("world path");
            edit.data_mut().set_field(
                &world_path,
                FieldKey::CustomData.as_str(),
                Value::Dictionary(outer),
            );
            Ok(())
        })?;
        Ok(stage)
    };

    let stage_a = build_nested_stage()?;
    let stage_b = build_nested_stage()?;
    let idx_a = extract_derived_index(&stage_a, &input, &config)?;
    let idx_b = extract_derived_index(&stage_b, &input, &config)?;
    assert_eq!(idx_a.index_id, idx_b.index_id);
    assert_eq!(serde_json::to_vec(&idx_a)?, serde_json::to_vec(&idx_b)?);

    let custom_field = idx_a
        .technical_specs
        .values()
        .find(|spec| {
            spec.key.spec_path() == "/World" && spec.key.spec_kind() == TechnicalSpecKind::Prim
        })
        .expect("World spec")
        .fields
        .get("customData")
        .expect("customData field");
    let Some(usd_model::CanonicalValue::Json(raw_json)) = &custom_field.default_value else {
        panic!("expected CanonicalValue::Json for customData");
    };
    let parsed: serde_json::Value =
        serde_json::from_str(raw_json).expect("customData CanonicalValue::Json must be valid JSON");
    assert_eq!(parsed["nested_vec"][0]["key_00"], serde_json::json!(0));
    assert_eq!(parsed["nested_vec"][0]["key_15"], serde_json::json!(15));

    Ok(())
}

#[test]
fn profile_with_disabled_engineering_identity_skips_display_name_and_type_mapping() -> Result<()> {
    let disabled_profile_json = REVIT_PROFILE_JSON.replace(
        "\"engineering_identity\": true",
        "\"engineering_identity\": false",
    );
    let disabled_profile = ValidatedEngineeringProfile::from_json_str(&disabled_profile_json)?;
    assert!(!disabled_profile.supports_engineering_identity());

    let stage = new_stage("disabled-profile.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;
    let pump = stage
        .define_prim("/World/Pump")?
        .set_type_name("Xform")?
        .set_metadata(
            "customData",
            nemeton_custom_data("PUMP-DISABLED-01", "revit", "instance", None),
        )?;
    pump.create_attribute("BIM:Instance:Name", "string")?
        .set(Value::String("Should Not Apply".to_owned()))?;
    pump.create_attribute("BIM:Type:Id", "string")?
        .set(Value::String("SHOULD-NOT-APPLY-TYPE".to_owned()))?;

    let input = base_input(scope("model:disabled"), Some(&disabled_profile));
    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    let pump_key = EngineeringEntityKey::try_new(
        scope("model:disabled"),
        "revit",
        EngineeringRole::Instance,
        "PUMP-DISABLED-01",
    )?;
    let record = index
        .engineering_entities
        .get(&pump_key)
        .expect("pump entity record");
    assert_eq!(record.display_name, None);
    assert_eq!(record.type_key, None);
    assert!(matches!(
        record.type_attribution,
        TypeAttributionStatus::Unknown { .. }
    ));
    assert!(index.engineering_types.is_empty());

    Ok(())
}

#[test]
fn point_instancer_with_and_without_ids_emits_occurrences_and_parent_child_edges() -> Result<()> {
    let stage = new_stage("point-instancer.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;

    let with_ids = stage
        .define_prim("/World/InstancerWithIds")?
        .set_type_name("PointInstancer")?;
    with_ids
        .create_attribute("protoIndices", "int[]")?
        .set(Value::IntVec(vec![0, 0]))?;
    with_ids
        .create_attribute("ids", "int64[]")?
        .set(Value::Int64Vec(vec![101, 202]))?;

    let without_ids = stage
        .define_prim("/World/InstancerWithoutIds")?
        .set_type_name("PointInstancer")?;
    without_ids
        .create_attribute("protoIndices", "int[]")?
        .set(Value::IntVec(vec![0, 1, 0]))?;

    let input = base_input(scope("model:instancer"), None);
    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    let explicit_points: Vec<_> = index
        .physical_occurrences
        .values()
        .filter(|occ| {
            occ.prim_path == "/World/InstancerWithIds" && occ.key.point_instance_id().is_some()
        })
        .collect();
    assert_eq!(explicit_points.len(), 2);
    assert_eq!(explicit_points[0].key.point_instance_id(), Some(101));
    assert_eq!(explicit_points[1].key.point_instance_id(), Some(202));

    let implicit_points: Vec<_> = index
        .physical_occurrences
        .values()
        .filter(|occ| {
            occ.prim_path == "/World/InstancerWithoutIds" && occ.key.point_instance_id().is_some()
        })
        .collect();
    assert_eq!(implicit_points.len(), 3);
    assert_eq!(
        implicit_points[0].runtime_occurrences,
        vec![RuntimeOccurrenceRef::PointInstance {
            instancer_path: "/World/InstancerWithoutIds".to_owned(),
            instance_index: 0,
            authored_id: None,
        }]
    );

    let instancer_occ = index
        .physical_occurrences
        .values()
        .find(|occ| {
            occ.prim_path == "/World/InstancerWithoutIds" && occ.key.point_instance_id().is_none()
        })
        .expect("instancer occurrence");
    let parent_edges = index
        .dependencies
        .iter()
        .filter(|edge| {
            edge.kind == DependencyEdgeKind::ParentChild
                && edge.source
                    == DependencyNodeRef::PhysicalOccurrence {
                        key: instancer_occ.key.clone(),
                    }
        })
        .count();
    assert_eq!(parent_edges, 3);

    Ok(())
}

#[test]
fn variant_hosted_nemeton_identity_owns_subtree_specs_and_composes_cleanly() -> Result<()> {
    let dir = TempDir::new()?;
    let path = dir.path().join("variant_pump.usda");
    fs::write(
        &path,
        r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World" (
    variants = {
        string lod = "high"
    }
    prepend variantSets = "lod"
) {
    variantSet "lod" = {
        "high" {
            def Xform "Pump" (
                customData = {
                    dictionary nemeton = {
                        string id = "VAR-PUMP-01"
                        string name = "Variant Pump"
                        string role = "instance"
                        string source = "revit"
                    }
                }
            ) {
                custom string BIM:Type:Id = "VAR-TYPE-01"
                def Mesh "Housing" {
                    int[] faceVertexCounts = [3]
                    int[] faceVertexIndices = [0, 1, 2]
                    point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
                }
            }
        }
    }
}
"#,
    )?;

    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(path.to_str().expect("utf8 path"))?;
    let profile = validated_profile();
    let input = base_input(scope("model:variant"), Some(&profile));
    let index = extract_derived_index(&stage, &input, &SemanticConfig::default())?;

    let pump_key = EngineeringEntityKey::try_new(
        scope("model:variant"),
        "revit",
        EngineeringRole::Instance,
        "VAR-PUMP-01",
    )?;
    let record = index
        .engineering_entities
        .get(&pump_key)
        .expect("variant-hosted pump record");
    let owned_paths: Vec<&str> = record
        .owned_technical_specs
        .iter()
        .map(|key| key.spec_path())
        .collect();
    assert!(
        owned_paths.iter().any(|spec| spec.ends_with("Pump")),
        "expected variant pump spec in owned_technical_specs, got {owned_paths:?}"
    );
    assert!(
        owned_paths.iter().any(|spec| spec.ends_with("Housing")),
        "expected variant child Housing spec in owned_technical_specs, got {owned_paths:?}"
    );
    assert_eq!(
        record.type_attribution,
        TypeAttributionStatus::VerifiedInstanceMetadata {
            attribute: "BIM:Type:Id".to_owned()
        }
    );

    Ok(())
}

#[test]
fn project_rooted_multi_directory_tree_is_byte_identical_across_distinct_tempdirs() -> Result<()> {
    fn write_project_tree(root: &std::path::Path) -> Result<std::path::PathBuf> {
        let scenes_dir = root.join("scenes");
        let model_dir = root.join("models").join("pump");
        let import_dir = root.join("imports").join("models").join("m1");
        fs::create_dir_all(&scenes_dir)?;
        fs::create_dir_all(&model_dir)?;
        fs::create_dir_all(&import_dir)?;

        fs::write(
            import_dir.join("pump.usda"),
            r#"#usda 1.0
(
    defaultPrim = "PumpSource"
    metersPerUnit = 1
    upAxis = "Y"
)

def Xform "PumpSource" {
    def Xform "Pump_001" (
        customData = {
            dictionary nemeton = {
                string id = "PUMP-PORTABLE-01"
                string name = "Portable Pump"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string BIM:Type:Id = "TYPE-PORTABLE-01"
        custom string BIM:Type:Name = "Portable Pump Type"
    }
}
"#,
        )?;

        fs::write(
            model_dir.join("model.usda"),
            r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
)

def Xform "ModelRoot" (
    prepend references = @../../imports/models/m1/pump.usda@
) {}
"#,
        )?;

        let site_path = scenes_dir.join("site.usda");
        fs::write(
            &site_path,
            r#"#usda 1.0
(
    defaultPrim = "Site"
)

def Xform "Site" {
    def Xform "PlacementA" (
        prepend references = @../models/pump/model.usda@
    ) {}
}
"#,
        )?;
        Ok(site_path)
    }

    let dir_a = TempDir::new()?;
    let dir_b = TempDir::new()?;
    let site_a = write_project_tree(dir_a.path())?;
    let site_b = write_project_tree(dir_b.path())?;

    let stage_a = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(site_a.to_str().expect("utf8 site A"))?;
    let stage_b = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(site_b.to_str().expect("utf8 site B"))?;

    assert_eq!(
        normalize_layer_logical_id(&stage_a.root_layer(), true, Some(dir_a.path()), None),
        "scenes/site.usda"
    );

    let profile = validated_profile();
    let mut input_a = base_input(scope("scene:site"), Some(&profile));
    input_a.logical_root_dir = Some(dir_a.path().to_path_buf());
    let mut input_b = base_input(scope("scene:site"), Some(&profile));
    input_b.logical_root_dir = Some(dir_b.path().to_path_buf());

    let idx_a = extract_derived_index(&stage_a, &input_a, &SemanticConfig::default())?;
    let idx_b = extract_derived_index(&stage_b, &input_b, &SemanticConfig::default())?;

    assert_eq!(idx_a.index_id, idx_b.index_id);
    assert_eq!(idx_a, idx_b);
    assert_eq!(serde_json::to_vec(&idx_a)?, serde_json::to_vec(&idx_b)?);

    let layer_ids: Vec<&str> = idx_a
        .technical_specs
        .keys()
        .map(|key| key.logical_layer_id())
        .collect();
    assert!(layer_ids.contains(&"scenes/site.usda"), "got {layer_ids:?}");
    assert!(
        layer_ids.contains(&"models/pump/model.usda"),
        "got {layer_ids:?}"
    );
    assert!(
        layer_ids.contains(&"imports/models/m1/pump.usda"),
        "got {layer_ids:?}"
    );
    for layer_id in &layer_ids {
        assert!(
            !layer_id.contains(":/") && !layer_id.starts_with('/'),
            "absolute OS/tempdir path leaked into logical_layer_id: {layer_id}"
        );
    }

    Ok(())
}

#[test]
fn federated_scene_isolates_per_model_scopes_without_false_collisions_or_key_drift() -> Result<()> {
    let dir = TempDir::new()?;
    let scenes_dir = dir.path().join("scenes");
    let model_a_dir = dir.path().join("models").join("a");
    let model_b_dir = dir.path().join("models").join("b");
    fs::create_dir_all(&scenes_dir)?;
    fs::create_dir_all(&model_a_dir)?;
    fs::create_dir_all(&model_b_dir)?;

    let model_usda = r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
)

def Xform "ModelRoot" {
    def Xform "Level" (
        customData = {
            dictionary nemeton = {
                string id = "LEVEL-01"
                string name = "Ground Level"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string BIM:Type:Id = "TYPE-01"
        custom string BIM:Type:Name = "Standard Level"
    }
}
"#;
    let model_a_path = model_a_dir.join("model.usda");
    let model_b_path = model_b_dir.join("model.usda");
    fs::write(&model_a_path, model_usda)?;
    fs::write(&model_b_path, model_usda)?;

    let scene_path = scenes_dir.join("federated.usda");
    fs::write(
        &scene_path,
        r#"#usda 1.0
(
    defaultPrim = "Scene"
)

def Xform "Scene" {
    def Xform "PlaceA1" (
        prepend references = @../models/a/model.usda@
    ) {
        double3 xformOp:translate = (1, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "PlaceA2" (
        prepend references = @../models/a/model.usda@
    ) {
        double3 xformOp:translate = (5, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }

    def Xform "PlaceB1" (
        prepend references = @../models/b/model.usda@
    ) {
        double3 xformOp:translate = (20, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
    }
}
"#,
    )?;

    let profile = validated_profile();
    let config = SemanticConfig::default();

    let scene_stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(scene_path.to_str().expect("utf8 scene path"))?;
    let mut scene_input = base_input(scope("scene:federated"), Some(&profile));
    scene_input.logical_root_dir = Some(dir.path().to_path_buf());
    scene_input
        .layer_source_scopes
        .insert("models/a/model.usda".to_owned(), scope("model:a"));
    scene_input
        .layer_source_scopes
        .insert("models/b/model.usda".to_owned(), scope("model:b"));
    scene_input.scene_member_paths = vec![
        ("member-a1".to_owned(), "/Scene/PlaceA1".to_owned()),
        ("member-a2".to_owned(), "/Scene/PlaceA2".to_owned()),
        ("member-b1".to_owned(), "/Scene/PlaceB1".to_owned()),
    ];

    let scene_idx = extract_derived_index(&scene_stage, &scene_input, &config)?;

    assert!(!scene_idx.has_identity_collisions());
    assert_eq!(scene_idx.engineering_entities.len(), 2);
    assert_eq!(scene_idx.engineering_types.len(), 2);

    let key_a = EngineeringEntityKey::try_new(
        scope("model:a"),
        "revit",
        EngineeringRole::Instance,
        "LEVEL-01",
    )?;
    let key_b = EngineeringEntityKey::try_new(
        scope("model:b"),
        "revit",
        EngineeringRole::Instance,
        "LEVEL-01",
    )?;
    let type_a =
        EngineeringEntityKey::try_new(scope("model:a"), "revit", EngineeringRole::Type, "TYPE-01")?;
    let type_b =
        EngineeringEntityKey::try_new(scope("model:b"), "revit", EngineeringRole::Type, "TYPE-01")?;

    assert_eq!(
        scene_idx.engineering_entities[&key_a].type_key.as_ref(),
        Some(&type_a)
    );
    assert_eq!(
        scene_idx.engineering_entities[&key_b].type_key.as_ref(),
        Some(&type_b)
    );
    assert_eq!(
        scene_idx.engineering_types[&type_a].instance_keys,
        vec![key_a.clone()]
    );
    assert_eq!(
        scene_idx.engineering_types[&type_b].instance_keys,
        vec![key_b.clone()]
    );

    // Placing Model A twice yields 1 EngineeringEntityKey and 2 PhysicalOccurrenceKeys.
    let model_a_occs: Vec<_> = scene_idx
        .physical_occurrences
        .values()
        .filter(|occ| {
            occ.binding == OccurrenceEngineeringBinding::VerifiedInstance { key: key_a.clone() }
        })
        .collect();
    assert_eq!(model_a_occs.len(), 2);

    // Single-pass scene_member_paths produces both PrimPath and SceneMember runtime refs.
    let place_a1_level = scene_idx
        .physical_occurrences
        .values()
        .find(|occ| occ.prim_path == "/Scene/PlaceA1/Level")
        .expect("PlaceA1/Level occurrence");
    assert!(
        place_a1_level
            .runtime_occurrences
            .contains(&RuntimeOccurrenceRef::PrimPath {
                prim_path: "/Scene/PlaceA1/Level".to_owned(),
            })
    );
    assert!(
        place_a1_level
            .runtime_occurrences
            .contains(&RuntimeOccurrenceRef::SceneMember {
                member_id: "member-a1".to_owned(),
                local_prim_path: "/Level".to_owned(),
            })
    );
    let place_a1_root = scene_idx
        .physical_occurrences
        .values()
        .find(|occ| occ.prim_path == "/Scene/PlaceA1")
        .expect("PlaceA1 root occurrence");
    assert!(
        place_a1_root
            .runtime_occurrences
            .contains(&RuntimeOccurrenceRef::SceneMember {
                member_id: "member-a1".to_owned(),
                local_prim_path: "/".to_owned(),
            })
    );

    // Standalone Model A extraction yields the exact same EngineeringEntityKey and type key.
    let standalone_stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(model_a_path.to_str().expect("utf8 model A path"))?;
    let mut standalone_input = base_input(scope("model:a"), Some(&profile));
    standalone_input.logical_root_dir = Some(dir.path().to_path_buf());
    let standalone_idx = extract_derived_index(&standalone_stage, &standalone_input, &config)?;
    assert!(standalone_idx.engineering_entities.contains_key(&key_a));
    assert!(standalone_idx.engineering_types.contains_key(&type_a));

    Ok(())
}

#[test]
fn normalize_portable_relative_path_handles_unc_and_unix_roots() {
    let unc_extended_target = std::path::Path::new(r"\\?\UNC\FileSrv\BIM\Project\scenes\site.usda");
    let unc_plain_root = std::path::Path::new(r"\\filesrv\bim\project");
    assert_eq!(
        normalize_portable_relative_path(unc_extended_target, Some(unc_plain_root), None),
        "scenes/site.usda"
    );

    let unc_sibling_target =
        std::path::Path::new(r"\\?\UNC\FileSrv\BIM\Project\models\pump\model.usda");
    let unc_scenes_anchor = std::path::Path::new(r"\\filesrv\bim\project\scenes");
    assert_eq!(
        normalize_portable_relative_path(unc_sibling_target, None, Some(unc_scenes_anchor)),
        "../models/pump/model.usda"
    );

    let unix_target = std::path::Path::new("/mnt/projects/a/scenes/site.usda");
    let unix_root = std::path::Path::new("/mnt/projects/a");
    assert_eq!(
        normalize_portable_relative_path(unix_target, Some(unix_root), None),
        "scenes/site.usda"
    );
}

#[test]
fn authored_prim_children_captures_declaration_order_and_affects_signatures() -> Result<()> {
    let dir = TempDir::new()?;
    let usda_order_ab = r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1
    upAxis = "Z"
)

def Xform "World" (
    variants = {
        string layout = "default"
    }
    prepend variantSets = "layout"
)
{
    def Xform "Alpha"
    {
        double custom:height = 2.0
    }
    def Xform "Beta"
    {
        double custom:height = 3.0
    }

    variantSet "layout" = {
        "default" {
            def Xform "FirstInVariant" {}
            def Xform "SecondInVariant" {}
        }
    }
}

def Xform "SecondRoot"
{
}
"#;
    let usda_order_ba = r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1
    upAxis = "Z"
)

def Xform "World" (
    variants = {
        string layout = "default"
    }
    prepend variantSets = "layout"
)
{
    def Xform "Beta"
    {
        double custom:height = 3.0
    }
    def Xform "Alpha"
    {
        double custom:height = 2.0
    }

    variantSet "layout" = {
        "default" {
            def Xform "FirstInVariant" {}
            def Xform "SecondInVariant" {}
        }
    }
}

def Xform "SecondRoot"
{
}
"#;

    let path_ab = dir.path().join("model.usda");
    fs::write(&path_ab, usda_order_ab)?;
    let stage_ab = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(path_ab.to_str().expect("utf8 path"))?;

    let config = SemanticConfig::default();
    let mut input = base_input(scope("model:order-test"), None);
    input.logical_root_dir = Some(dir.path().to_path_buf());
    let index_ab = extract_derived_index(&stage_ab, &input, &config)?;

    let root_spec_ab = index_ab
        .technical_specs
        .values()
        .find(|spec| spec.key.spec_kind() == TechnicalSpecKind::PseudoRoot)
        .expect("pseudo-root technical spec");
    assert_eq!(
        root_spec_ab.authored_prim_children,
        vec!["World".to_owned(), "SecondRoot".to_owned()]
    );

    let world_spec_ab = index_ab
        .technical_specs
        .values()
        .find(|spec| {
            spec.key.spec_kind() == TechnicalSpecKind::Prim && spec.key.spec_path() == "/World"
        })
        .expect("/World prim technical spec");
    assert_eq!(
        world_spec_ab.authored_prim_children,
        vec!["Alpha".to_owned(), "Beta".to_owned()]
    );

    let variant_spec_ab = index_ab
        .technical_specs
        .values()
        .find(|spec| spec.key.spec_kind() == TechnicalSpecKind::Variant)
        .expect("variant technical spec");
    assert_eq!(
        variant_spec_ab.authored_prim_children,
        vec!["FirstInVariant".to_owned(), "SecondInVariant".to_owned()]
    );

    let attr_spec_ab = index_ab
        .technical_specs
        .values()
        .find(|spec| spec.key.spec_kind() == TechnicalSpecKind::Attribute)
        .expect("attribute technical spec");
    assert!(attr_spec_ab.authored_prim_children.is_empty());

    // Overwrite the exact same logical file path with swapped sibling declaration order.
    fs::write(&path_ab, usda_order_ba)?;
    let stage_ba = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(path_ab.to_str().expect("utf8 path"))?;
    let index_ba = extract_derived_index(&stage_ba, &input, &config)?;

    let world_spec_ba = index_ba
        .technical_specs
        .values()
        .find(|spec| {
            spec.key.spec_kind() == TechnicalSpecKind::Prim && spec.key.spec_path() == "/World"
        })
        .expect("/World prim technical spec after reorder");
    assert_eq!(
        world_spec_ba.authored_prim_children,
        vec!["Beta".to_owned(), "Alpha".to_owned()]
    );
    assert_ne!(
        world_spec_ab.signature, world_spec_ba.signature,
        "swapping sibling declaration order must change parent technical spec signature"
    );
    assert_ne!(
        index_ab.index_id, index_ba.index_id,
        "swapping sibling declaration order must change derived index_id"
    );

    Ok(())
}

#[test]
fn build_empty_derived_index_is_deterministic_and_honors_unit_override() {
    let config = SemanticConfig::default();
    let default_a = build_empty_derived_index("empty".to_owned(), false, None, &config, None);
    let default_b = build_empty_derived_index("empty".to_owned(), false, None, &config, None);

    assert_eq!(default_a, default_b);
    assert_eq!(default_a.stage_units.meters_per_unit, 0.01);
    assert_eq!(default_a.stage_units.up_axis, "Y");
    assert!(default_a.technical_specs.is_empty());
    assert!(default_a.engineering_entities.is_empty());
    assert!(default_a.engineering_types.is_empty());
    assert!(default_a.physical_occurrences.is_empty());
    assert!(default_a.dependencies.is_empty());
    assert!(default_a.diagnostics.is_empty());

    let custom_units = usd_model::StageUnitContext {
        meters_per_unit: 1.0,
        up_axis: "Z".to_owned(),
        time_codes_per_second: Some(24.0),
        frames_per_second: None,
        start_time_code: None,
        end_time_code: None,
    };
    let with_units = build_empty_derived_index(
        "empty".to_owned(),
        false,
        None,
        &config,
        Some(&custom_units),
    );
    assert_eq!(with_units.stage_units, custom_units);
    assert_ne!(with_units.index_id, default_a.index_id);

    let different_rev =
        build_empty_derived_index("git:abc123".to_owned(), false, None, &config, None);
    assert_ne!(different_rev.index_id, default_a.index_id);
}

#[test]
fn incremental_transform_update_matches_full_extraction_across_apply_undo_redo_and_fallback()
-> Result<()> {
    let dir = TempDir::new()?;
    let model_path = dir.path().join("model.usda");
    fs::write(
        &model_path,
        r#"#usda 1.0
(
    defaultPrim = "ModelRoot"
    metersPerUnit = 1.0
    upAxis = "Z"
)
def Xform "ModelRoot"
{
    def Xform "Pump" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "PUMP-INC-01"
                string name = "Booster Pump"
            }
        }
    )
    {
        string BIM:Type:Id = "TYPE-PUMP-INC"
        string BIM:Type:Name = "Booster Type"
        string BIM:Instance:Comment = "initial-comment"
        def Mesh "Body"
        {
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
        def PointInstancer "Bolts"
        {
            int[] protoIndices = [0, 0]
            int64[] ids = [101, 102]
            point3f[] positions = [(0, 0, 0), (0.5, 0, 0)]
        }
    }
}
"#,
    )?;

    let root_path = dir.path().join("scene.usda");
    fs::write(
        &root_path,
        r#"#usda 1.0
(
    defaultPrim = "SceneRoot"
    metersPerUnit = 1.0
    upAxis = "Z"
)
def Xform "SceneRoot"
{
    def Xform "Member_Authored" (
        references = @./model.usda@
    )
    {
        matrix4d xformOp:transform = ( (1, 0, 0, 0), (0, 1, 0, 0), (0, 0, 1, 0), (10, 2, 0, 1) )
        uniform token[] xformOpOrder = ["xformOp:transform"]
    }

    def Xform "Member_Unauthored" (
        references = @./model.usda@
    )
    {
    }

    def Xform "RootOwnedEquip" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "ROOT-EQUIP-01"
                string name = "Root Equipment"
            }
        }
    )
    {
        string BIM:Type:Id = "TYPE-ROOT-01"
        def Mesh "Plate"
        {
            point3f[] points = [(0, 0, 0), (2, 0, 0), (0, 2, 0)]
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
        }
    }
}
"#,
    )?;

    let stage = Stage::builder()
        .schema_registry(openusd_schemas::schema_registry())
        .open(root_path.to_str().expect("utf8 root path"))?;
    let profile = validated_profile();
    let config = SemanticConfig::default();

    let make_input = |rev: &str, dirty: bool, seed: &[u8]| DerivedExtractionInput {
        source_scope: scope("scene:inc-test"),
        source_proof_hash: proof_hash(seed),
        revision_id: rev.to_owned(),
        is_dirty_working: dirty,
        profile: Some(&profile),
        prior_profile_hash: None,
        logical_root_dir: Some(dir.path().to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: vec![
            (
                "m-authored".to_owned(),
                "/SceneRoot/Member_Authored".to_owned(),
            ),
            (
                "m-unauthored".to_owned(),
                "/SceneRoot/Member_Unauthored".to_owned(),
            ),
        ],
        runtime_occurrence_bindings: BTreeMap::new(),
    };

    let set_mat = |prim_path: &str, tx: f64, ty: f64, tz: f64| -> Result<()> {
        let p = SdfPath::new(prim_path)?;
        let mat = openusd::gf::Mat4d([
            1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, tx, ty, tz, 1.0,
        ]);
        stage.edit(|edit| {
            edit.attribute_builder(p.append_property("xformOp:transform")?, "matrix4d")
                .set(Value::Matrix4d(mat))
                .build()?;
            edit.attribute_builder(p.append_property("xformOpOrder")?, "token[]")
                .set(Value::TokenVec(vec!["xformOp:transform".into()]))
                .build()?;
            Ok::<_, openusd::usd::StageAuthoringError>(())
        })?;
        Ok(())
    };

    let clear_mat = |prim_path: &str| -> Result<()> {
        let p = SdfPath::new(prim_path)?;
        let _ = stage.remove_property(p.append_property("xformOp:transform")?);
        let _ = stage.remove_property(p.append_property("xformOpOrder")?);
        Ok(())
    };

    let input_0 = make_input("clean:0", false, b"seed-0");
    let mut current = extract_derived_index(&stage, &input_0, &config)?;

    // 1. Apply on Member_Authored (modifies existing xformOp:transform).
    set_mat("/SceneRoot/Member_Authored", 24.5, -3.25, 1.5)?;
    let input_1 = make_input("working:1", true, b"seed-1");
    let props_a = vec![
        "/SceneRoot/Member_Authored.xformOp:transform".to_owned(),
        "/SceneRoot/Member_Authored.xformOpOrder".to_owned(),
    ];
    let IncrementalDerivedOutcome::Updated(inc_1) =
        try_update_derived_index_for_transforms(&stage, current, &props_a, &input_1, &config)?
    else {
        panic!("expected incremental update on Member_Authored Apply");
    };
    let full_1 = extract_derived_index(&stage, &input_1, &config)?;
    assert_eq!(
        inc_1, full_1,
        "Apply on Member_Authored must match full extraction bit-for-bit"
    );
    current = inc_1;

    // 2. Undo on Member_Authored (restores original authored matrix).
    set_mat("/SceneRoot/Member_Authored", 10.0, 2.0, 0.0)?;
    let input_2 = make_input("working:2", true, b"seed-2");
    let IncrementalDerivedOutcome::Updated(inc_2) =
        try_update_derived_index_for_transforms(&stage, current, &props_a, &input_2, &config)?
    else {
        panic!("expected incremental update on Member_Authored Undo");
    };
    let full_2 = extract_derived_index(&stage, &input_2, &config)?;
    assert_eq!(
        inc_2, full_2,
        "Undo on Member_Authored must match full extraction bit-for-bit"
    );
    current = inc_2;

    // 3. Apply on Member_Unauthored (authors brand-new xformOp:transform + xformOpOrder).
    set_mat("/SceneRoot/Member_Unauthored", -5.0, 8.0, 2.0)?;
    let input_3 = make_input("working:3", true, b"seed-3");
    let props_b = vec![
        "/SceneRoot/Member_Unauthored.xformOp:transform".to_owned(),
        "/SceneRoot/Member_Unauthored.xformOpOrder".to_owned(),
    ];
    let IncrementalDerivedOutcome::Updated(inc_3) =
        try_update_derived_index_for_transforms(&stage, current, &props_b, &input_3, &config)?
    else {
        panic!("expected incremental update on Member_Unauthored Apply");
    };
    let full_3 = extract_derived_index(&stage, &input_3, &config)?;
    assert_eq!(
        inc_3, full_3,
        "Apply on Member_Unauthored must match full extraction bit-for-bit"
    );
    current = inc_3;

    // 4. Undo on Member_Unauthored (removes xformOp:transform + xformOpOrder via remove_property).
    clear_mat("/SceneRoot/Member_Unauthored")?;
    let input_4 = make_input("working:4", true, b"seed-4");
    let IncrementalDerivedOutcome::Updated(inc_4) =
        try_update_derived_index_for_transforms(&stage, current, &props_b, &input_4, &config)?
    else {
        panic!("expected incremental update on Member_Unauthored Undo clear");
    };
    let full_4 = extract_derived_index(&stage, &input_4, &config)?;
    assert_eq!(
        inc_4, full_4,
        "Undo clear on Member_Unauthored must match full extraction bit-for-bit"
    );
    current = inc_4;

    // 5. Redo on Member_Unauthored.
    set_mat("/SceneRoot/Member_Unauthored", -5.0, 8.0, 2.0)?;
    let input_5 = make_input("working:5", true, b"seed-5");
    let IncrementalDerivedOutcome::Updated(inc_5) =
        try_update_derived_index_for_transforms(&stage, current, &props_b, &input_5, &config)?
    else {
        panic!("expected incremental update on Member_Unauthored Redo");
    };
    let full_5 = extract_derived_index(&stage, &input_5, &config)?;
    assert_eq!(
        inc_5, full_5,
        "Redo on Member_Unauthored must match full extraction bit-for-bit"
    );
    current = inc_5;

    // 6. Add and then remove xformOp:transform on an engineering-owned root-layer prim.
    let props_root = vec![
        "/SceneRoot/RootOwnedEquip.xformOp:transform".to_owned(),
        "/SceneRoot/RootOwnedEquip.xformOpOrder".to_owned(),
    ];
    set_mat("/SceneRoot/RootOwnedEquip", 3.0, 4.0, 5.0)?;
    let input_6 = make_input("working:6", true, b"seed-6");
    let IncrementalDerivedOutcome::Updated(inc_6) =
        try_update_derived_index_for_transforms(&stage, current, &props_root, &input_6, &config)?
    else {
        panic!("expected incremental update on engineering-owned root prim Apply");
    };
    let full_6 = extract_derived_index(&stage, &input_6, &config)?;
    assert_eq!(
        inc_6, full_6,
        "engineering-owned root prim transform add must match full extraction bit-for-bit"
    );
    clear_mat("/SceneRoot/RootOwnedEquip")?;
    let input_7 = make_input("working:7", true, b"seed-7");
    let IncrementalDerivedOutcome::Updated(inc_7) =
        try_update_derived_index_for_transforms(&stage, inc_6, &props_root, &input_7, &config)?
    else {
        panic!("expected incremental update on engineering-owned root prim Undo clear");
    };
    let full_7 = extract_derived_index(&stage, &input_7, &config)?;
    assert_eq!(
        inc_7, full_7,
        "engineering-owned root prim transform clear must match full extraction bit-for-bit"
    );
    current = inc_7;

    // 7a. Explicit fallback proof: non-transform BIM property edit leaves existing index unmodified.
    let snapshot_before_fallback = current.clone();
    let input_fb1 = make_input("working:fb1", true, b"seed-fb1");
    let IncrementalDerivedOutcome::Fallback(returned_fb1) =
        try_update_derived_index_for_transforms(
            &stage,
            current,
            &["/SceneRoot/Member_Authored/Pump.BIM:Instance:Comment".to_owned()],
            &input_fb1,
            &config,
        )?
    else {
        panic!("non-transform BIM property must fall back to full extraction");
    };
    assert_eq!(returned_fb1, snapshot_before_fallback);
    current = returned_fb1;

    // 7b. Explicit fallback proof: structural prim addition must fall back cleanly.
    stage
        .define_prim("/SceneRoot/ExtraPrim")?
        .set_type_name("Xform")?;
    set_mat("/SceneRoot/ExtraPrim", 1.0, 2.0, 3.0)?;
    let input_fb2 = make_input("working:fb2", true, b"seed-fb2");
    let IncrementalDerivedOutcome::Fallback(returned_fb2) =
        try_update_derived_index_for_transforms(
            &stage,
            current,
            &[
                "/SceneRoot/ExtraPrim.xformOp:transform".to_owned(),
                "/SceneRoot/ExtraPrim.xformOpOrder".to_owned(),
            ],
            &input_fb2,
            &config,
        )?
    else {
        panic!("structural prim addition must fall back to full extraction");
    };
    assert_eq!(returned_fb2, snapshot_before_fallback);
    stage.remove_prim("/SceneRoot/ExtraPrim")?;
    current = returned_fb2;

    // 7c. Explicit fallback proof: dirty sublayer/referenced layer edit MUST bypass fast path.
    let model_layer_id = stage
        .layer_identifiers()
        .into_iter()
        .find(|id| id.ends_with("model.usda"))
        .expect("referenced model.usda layer loaded");
    let prev_target = stage.edit_target();
    stage.set_edit_target(openusd::usd::EditTarget::for_layer(model_layer_id))?;
    stage
        .prim("/SceneRoot/Member_Authored/Pump")?
        .attribute("BIM:Instance:Comment")
        .set(Value::String("sublayer-dirty".to_owned()))?;
    stage.set_edit_target(prev_target)?;
    let input_fb3 = make_input("working:fb3", true, b"seed-fb3");
    let IncrementalDerivedOutcome::Fallback(returned_fb3) =
        try_update_derived_index_for_transforms(&stage, current, &props_a, &input_fb3, &config)?
    else {
        panic!("dirty non-root layer must force full extraction fallback");
    };
    assert_eq!(returned_fb3, snapshot_before_fallback);
    Ok(())
}

#[test]
fn buffered_derived_signatures_match_unbuffered_blake3_across_multi_chunk_payloads() -> Result<()> {
    // Construct a stage whose framed signature input spans multiple 16 KiB
    // buffer flushes, including a single > 20 KiB string field and hundreds
    // of specs/occurrences/dependencies.
    let stage = new_stage("buffered-signature-parity.usda")?;
    stage.define_prim("/World")?.set_type_name("Xform")?;
    let huge_comment = "A_B_C_0123456789_".repeat(1_500);
    assert!(huge_comment.len() > 20_000);

    for idx in 0..48 {
        let prim_path = format!("/World/Unit_{idx:03}");
        let prim = stage
            .define_prim(&prim_path)?
            .set_type_name("Xform")?
            .set_metadata(
                "customData",
                nemeton_custom_data(
                    &format!("UNIT-{idx:03}"),
                    "revit",
                    "instance",
                    Some(&format!("Unit {idx:03}")),
                ),
            )?;
        if idx == 0 {
            prim.create_attribute("BIM:Instance:LargeNotes", "string")?
                .set(Value::String(huge_comment.clone()))?;
        }
        prim.create_attribute("BIM:Instance:Category", "string")?
            .set(Value::String("Mechanical Equipment".to_owned()))?;
        prim.create_attribute("xformOp:translate", "double3")?
            .set(Value::Vec3d(Vec3d::from([idx as f64, 1.5, -2.25])))?;
        prim.create_attribute("xformOpOrder", "token[]")?
            .set(Value::TokenVec(vec!["xformOp:translate".into()]))?;
    }

    let config = SemanticConfig::default();
    let input = base_input(scope("model:buffered-parity"), None);
    let extractor = SemanticExtractor::new(config.clone());
    let extracted = extractor.extract_derived_index(&stage, &input)?;

    // Independent unbuffered reference calculation of the root derived index
    // signature (and one technical spec with > 16 KiB string payload).
    fn ref_u64(h: &mut blake3::Hasher, v: u64) {
        h.update(&v.to_le_bytes());
    }
    fn ref_u32(h: &mut blake3::Hasher, v: u32) {
        h.update(&v.to_le_bytes());
    }
    fn ref_i64(h: &mut blake3::Hasher, v: i64) {
        h.update(&v.to_le_bytes());
    }
    fn ref_f64(h: &mut blake3::Hasher, v: f64) {
        let bits = if v.is_nan() {
            0x7ff8_0000_0000_0000_u64
        } else if v == 0.0 {
            0.0_f64.to_bits()
        } else {
            v.to_bits()
        };
        h.update(&bits.to_le_bytes());
    }
    fn ref_str(h: &mut blake3::Hasher, s: &str) {
        ref_u64(h, s.len() as u64);
        h.update(s.as_bytes());
    }
    fn ref_opt_str(h: &mut blake3::Hasher, s: Option<&str>) {
        match s {
            Some(v) => {
                h.update(&[1]);
                ref_str(h, v);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    fn ref_opt_f64(h: &mut blake3::Hasher, v: Option<f64>) {
        match v {
            Some(n) => {
                h.update(&[1]);
                ref_f64(h, n);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    fn ref_opt_i64(h: &mut blake3::Hasher, v: Option<i64>) {
        match v {
            Some(n) => {
                h.update(&[1]);
                ref_i64(h, n);
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    fn ref_opt_digest(h: &mut blake3::Hasher, d: Option<HashDigest>) {
        match d {
            Some(v) => {
                h.update(&[1]);
                h.update(v.as_bytes());
            }
            None => {
                h.update(&[0]);
            }
        }
    }
    fn ref_spec_key(h: &mut blake3::Hasher, key: &usd_model::TechnicalSpecKey) {
        ref_str(h, key.logical_layer_id());
        ref_str(h, key.spec_path());
        h.update(&[match key.spec_kind() {
            TechnicalSpecKind::PseudoRoot => 0,
            TechnicalSpecKind::Prim => 1,
            TechnicalSpecKind::Attribute => 2,
            TechnicalSpecKind::Relationship => 3,
            TechnicalSpecKind::Variant => 4,
            TechnicalSpecKind::VariantSet => 5,
        }]);
    }
    fn ref_eng_key(h: &mut blake3::Hasher, key: &EngineeringEntityKey) {
        ref_str(h, key.source_scope().as_str());
        ref_str(h, key.source_system());
        h.update(&[match key.role() {
            EngineeringRole::Instance => 0,
            EngineeringRole::Type => 1,
        }]);
        ref_str(h, key.native_id());
    }
    fn ref_occ_key(h: &mut blake3::Hasher, key: &usd_model::PhysicalOccurrenceKey) {
        ref_u64(h, key.placement_chain().len() as u64);
        for seg in key.placement_chain() {
            ref_str(h, seg);
        }
        ref_str(h, key.anchor_prim_path());
        ref_opt_i64(h, key.point_instance_id());
    }
    fn ref_dep_node(h: &mut blake3::Hasher, node: &DependencyNodeRef) {
        match node {
            DependencyNodeRef::Engineering { key } => {
                h.update(&[0]);
                ref_eng_key(h, key);
            }
            DependencyNodeRef::TechnicalSpec { key } => {
                h.update(&[1]);
                ref_spec_key(h, key);
            }
            DependencyNodeRef::PhysicalOccurrence { key } => {
                h.update(&[2]);
                ref_occ_key(h, key);
            }
            DependencyNodeRef::StagePrim { prim_path } => {
                h.update(&[3]);
                ref_str(h, prim_path);
            }
            DependencyNodeRef::Asset { identifier } => {
                h.update(&[4]);
                ref_str(h, identifier);
            }
        }
    }

    let mut unbuffered = blake3::Hasher::new();
    unbuffered.update(b"nemeton.derived-semantic-index.v1\0");
    unbuffered.update(extracted.provenance.source_proof_hash.as_bytes());
    ref_str(&mut unbuffered, &extracted.provenance.revision_id);
    unbuffered.update(&[u8::from(extracted.provenance.is_dirty_working)]);
    ref_opt_str(&mut unbuffered, extracted.provenance.profile_id.as_deref());
    ref_opt_str(
        &mut unbuffered,
        extracted.provenance.profile_version.as_deref(),
    );
    ref_opt_digest(&mut unbuffered, extracted.provenance.profile_hash);
    unbuffered.update(extracted.provenance.config_hash.as_bytes());
    ref_u32(
        &mut unbuffered,
        extracted.provenance.extraction_recipe_version,
    );
    ref_u32(&mut unbuffered, extracted.provenance.schema_version);
    ref_f64(&mut unbuffered, extracted.stage_units.meters_per_unit);
    ref_str(&mut unbuffered, &extracted.stage_units.up_axis);
    ref_opt_f64(&mut unbuffered, extracted.stage_units.time_codes_per_second);
    ref_opt_f64(&mut unbuffered, extracted.stage_units.frames_per_second);
    ref_opt_f64(&mut unbuffered, extracted.stage_units.start_time_code);
    ref_opt_f64(&mut unbuffered, extracted.stage_units.end_time_code);

    ref_u64(&mut unbuffered, extracted.technical_specs.len() as u64);
    for (key, rec) in &extracted.technical_specs {
        ref_spec_key(&mut unbuffered, key);
        unbuffered.update(rec.signature.as_bytes());
    }
    ref_u64(&mut unbuffered, extracted.engineering_entities.len() as u64);
    for (key, rec) in &extracted.engineering_entities {
        ref_eng_key(&mut unbuffered, key);
        unbuffered.update(rec.signature.as_bytes());
    }
    ref_u64(&mut unbuffered, extracted.engineering_types.len() as u64);
    for (key, rec) in &extracted.engineering_types {
        ref_eng_key(&mut unbuffered, key);
        unbuffered.update(rec.signature.as_bytes());
    }
    ref_u64(&mut unbuffered, extracted.physical_occurrences.len() as u64);
    for (key, rec) in &extracted.physical_occurrences {
        ref_occ_key(&mut unbuffered, key);
        unbuffered.update(rec.signature.as_bytes());
    }
    ref_u64(&mut unbuffered, extracted.dependencies.len() as u64);
    for edge in &extracted.dependencies {
        ref_dep_node(&mut unbuffered, &edge.source);
        ref_dep_node(&mut unbuffered, &edge.target);
        match &edge.kind {
            DependencyEdgeKind::EngineeringOwnsSpec => unbuffered.update(&[0]),
            DependencyEdgeKind::TypeToInstance => unbuffered.update(&[1]),
            DependencyEdgeKind::InstanceToOccurrence => unbuffered.update(&[2]),
            DependencyEdgeKind::ParentChild => unbuffered.update(&[3]),
            other => panic!("unexpected dependency edge kind in fixture: {other:?}"),
        };
        match &edge.provenance {
            EdgeProvenance::Authored {
                layer_id,
                spec_path,
            } => {
                unbuffered.update(&[0]);
                ref_str(&mut unbuffered, layer_id);
                ref_str(&mut unbuffered, spec_path);
            }
            EdgeProvenance::Composed { stage_path } => {
                unbuffered.update(&[1]);
                ref_str(&mut unbuffered, stage_path);
            }
            EdgeProvenance::Derived { rule } => {
                unbuffered.update(&[2]);
                ref_str(&mut unbuffered, rule);
            }
            EdgeProvenance::Uncertain { reason } => {
                unbuffered.update(&[3]);
                ref_str(&mut unbuffered, reason);
            }
        }
    }
    ref_u64(&mut unbuffered, extracted.diagnostics.len() as u64);
    for diagnostic in &extracted.diagnostics {
        match diagnostic {
            ExtractionDiagnostic::UnknownTypeAttribution {
                instance_key,
                prim_path,
                reason,
            } => {
                unbuffered.update(&[2]);
                ref_eng_key(&mut unbuffered, instance_key);
                ref_str(&mut unbuffered, prim_path);
                ref_str(&mut unbuffered, reason);
            }
            other => panic!("unexpected diagnostic variant in fixture: {other:?}"),
        }
    }
    ref_u64(&mut unbuffered, extracted.migration_entries.len() as u64);
    assert!(extracted.migration_entries.is_empty());
    ref_opt_digest(&mut unbuffered, extracted.prior_profile_hash);

    let expected_root = HashDigest::new(*unbuffered.finalize().as_bytes());
    assert_eq!(
        extracted.index_id, expected_root,
        "buffered FrameHasher root index_id must match unbuffered BLAKE3 bit-for-bit"
    );

    // Also verify incremental transform update matches full extraction bit-for-bit.
    stage
        .prim("/World/Unit_000")?
        .attribute("xformOp:translate")
        .set(Value::Vec3d(Vec3d::from([99.0, -12.5, 4.75])))?;
    let mut dirty_input = base_input(scope("model:buffered-parity"), None);
    dirty_input.revision_id = "rev-0002".to_owned();
    dirty_input.is_dirty_working = true;
    dirty_input.source_proof_hash = proof_hash(b"source-proof-v2");
    let full_after = extractor.extract_derived_index(&stage, &dirty_input)?;
    let IncrementalDerivedOutcome::Updated(inc_after) = try_update_derived_index_for_transforms(
        &stage,
        extracted,
        &["/World/Unit_000.xformOp:translate".to_owned()],
        &dirty_input,
        &config,
    )?
    else {
        panic!("expected incremental transform update to hit");
    };
    assert_eq!(inc_after, full_after);
    Ok(())
}
