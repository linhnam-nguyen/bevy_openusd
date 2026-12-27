use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};

use usd_model::{
    Bounds3, CanonicalValue, CompositionArcKind, DERIVED_EXTRACTION_RECIPE_VERSION,
    DERIVED_INDEX_SCHEMA_VERSION, DependencyEdge, DependencyEdgeKind, DependencyNodeRef,
    DerivedSemanticIndex, EdgeProvenance, EngineeringEntityKey, EngineeringIdentityProvenance,
    EngineeringRecord, EngineeringRole, EngineeringTypeRecord, ExtractionDiagnostic,
    GeometrySignature, HashDigest, IdentityScopeError, MeasurementMetadata,
    OccurrenceEngineeringBinding, PhysicalOccurrenceKey, PhysicalOccurrenceRecord, QuantizedPoint3,
    RuntimeOccurrenceRef, SemanticIndexProvenance, SourceDocumentScope, StageUnitContext,
    TechnicalSpecKey, TechnicalSpecKind, TechnicalSpecRecord, TimedValueSample, TransformSignature,
    TypeAttributionStatus, TypedAuthoredField,
};

fn digest(byte: u8) -> HashDigest {
    HashDigest::new([byte; HashDigest::BYTE_LEN])
}

fn eng_key(scope: &str, role: EngineeringRole, native_id: &str) -> EngineeringEntityKey {
    EngineeringEntityKey::try_new(
        SourceDocumentScope::try_new(scope).expect("valid scope"),
        "revit",
        role,
        native_id,
    )
    .expect("valid engineering key")
}

fn identity_transform(seed: u8) -> TransformSignature {
    TransformSignature {
        translation_mm: [i64::from(seed), 0, 0],
        rotation_quantized: [0, 0, 0, 10_000],
        scale_quantized: [10_000, 10_000, 10_000],
        hash: digest(seed),
    }
}

fn shared_geometry(seed: u8) -> GeometrySignature {
    GeometrySignature {
        vertex_count: 24,
        index_count: 36,
        local_bounds: Bounds3 {
            min: [0.0, 0.0, 0.0],
            max: [1.0, 1.0, 1.0],
        },
        local_centroid: QuantizedPoint3([500, 500, 500]),
        topology_hash: digest(seed),
        shape_hash: digest(seed.wrapping_add(1)),
        render_blob: None,
    }
}

fn base_provenance() -> SemanticIndexProvenance {
    SemanticIndexProvenance {
        source_proof_hash: digest(1),
        revision_id: "rev-001".to_owned(),
        is_dirty_working: false,
        profile_id: Some("revit-core".to_owned()),
        profile_version: Some("1.0.0".to_owned()),
        profile_hash: Some(digest(2)),
        config_hash: digest(3),
        extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
        schema_version: DERIVED_INDEX_SCHEMA_VERSION,
    }
}

fn base_units() -> StageUnitContext {
    StageUnitContext {
        meters_per_unit: 0.01,
        up_axis: "Z".to_owned(),
        time_codes_per_second: Some(24.0),
        frames_per_second: Some(24.0),
        start_time_code: Some(0.0),
        end_time_code: Some(120.0),
    }
}

#[test]
fn technical_spec_kind_wire_format_and_display_match() {
    let cases = [
        (TechnicalSpecKind::PseudoRoot, "pseudo_root"),
        (TechnicalSpecKind::Prim, "prim"),
        (TechnicalSpecKind::Attribute, "attribute"),
        (TechnicalSpecKind::Relationship, "relationship"),
        (TechnicalSpecKind::Variant, "variant"),
        (TechnicalSpecKind::VariantSet, "variant_set"),
    ];

    for (kind, expected) in cases {
        assert_eq!(kind.as_str(), expected, "kind {kind:?} string mismatch");
        assert_eq!(kind.to_string(), expected, "kind {kind:?} Display mismatch");
        let json = serde_json::to_string(&kind).expect("serialize TechnicalSpecKind");
        assert_eq!(json, format!("\"{expected}\""));
        let parsed: TechnicalSpecKind =
            serde_json::from_str(&json).expect("deserialize TechnicalSpecKind");
        assert_eq!(parsed, kind);
    }
}

#[test]
fn technical_spec_key_validates_fields_and_deserialization() {
    let root = TechnicalSpecKey::try_new("root.usda", "/", TechnicalSpecKind::PseudoRoot)
        .expect("pseudo-root spec key should be valid");
    assert_eq!(root.logical_layer_id(), "root.usda");
    assert_eq!(root.spec_path(), "/");
    assert_eq!(root.spec_kind(), TechnicalSpecKind::PseudoRoot);

    let utf8 = TechnicalSpecKey::try_new(
        "layers/étage:1.usda",
        "/World/Mur_α.height",
        TechnicalSpecKind::Attribute,
    )
    .expect("UTF-8 layer and attribute path should be valid");
    let encoded = serde_json::to_string(&utf8).expect("serialize TechnicalSpecKey");
    let decoded: TechnicalSpecKey =
        serde_json::from_str(&encoded).expect("deserialize TechnicalSpecKey");
    assert_eq!(decoded, utf8);

    for empty_layer in ["", "   ", "\t\n"] {
        assert_eq!(
            TechnicalSpecKey::try_new(empty_layer, "/World", TechnicalSpecKind::Prim),
            Err(IdentityScopeError::EmptyLogicalLayerId),
            "empty layer {empty_layer:?} must be rejected"
        );
    }

    for bad_layer in ["a\nb", "a\rb", "a\tb", "a\0b", "a\u{007f}b"] {
        assert_eq!(
            TechnicalSpecKey::try_new(bad_layer, "/World", TechnicalSpecKind::Prim),
            Err(IdentityScopeError::InvalidLogicalLayerId),
            "control-char layer {bad_layer:?} must be rejected"
        );
    }

    for empty_path in ["", "   ", "\t\n"] {
        assert_eq!(
            TechnicalSpecKey::try_new("root.usda", empty_path, TechnicalSpecKind::Prim),
            Err(IdentityScopeError::EmptySpecPath),
            "empty spec path {empty_path:?} must be rejected"
        );
    }

    for bad_path in [
        "World/Wall",
        " /World",
        "/World\nWall",
        "/World\tWall",
        "/World\0Wall",
    ] {
        assert_eq!(
            TechnicalSpecKey::try_new("root.usda", bad_path, TechnicalSpecKind::Prim),
            Err(IdentityScopeError::InvalidSpecPath),
            "malformed spec path {bad_path:?} must be rejected"
        );
    }

    let invalid_json_payloads = [
        serde_json::json!({
            "logical_layer_id": "",
            "spec_path": "/World",
            "spec_kind": "prim",
        }),
        serde_json::json!({
            "logical_layer_id": "layer\n1",
            "spec_path": "/World",
            "spec_kind": "prim",
        }),
        serde_json::json!({
            "logical_layer_id": "root.usda",
            "spec_path": "World",
            "spec_kind": "prim",
        }),
        serde_json::json!({
            "logical_layer_id": "root.usda",
            "spec_path": "/World\0Bad",
            "spec_kind": "prim",
        }),
    ];

    for payload in invalid_json_payloads {
        let json = serde_json::to_string(&payload).expect("serialize invalid test payload");
        assert!(
            serde_json::from_str::<TechnicalSpecKey>(&json).is_err(),
            "malformed TechnicalSpecKey JSON {json} must fail validation"
        );
    }
}

#[test]
fn technical_spec_key_canonical_encoding_is_injective() {
    let left = TechnicalSpecKey::try_new("a:4:/b:c", "/d", TechnicalSpecKind::Prim)
        .expect("valid left key");
    let right = TechnicalSpecKey::try_new("a", "/b:c:2:/d", TechnicalSpecKind::Prim)
        .expect("valid right key");
    let different_kind = TechnicalSpecKey::try_new("a:4:/b:c", "/d", TechnicalSpecKind::Attribute)
        .expect("valid kind variant key");

    let canonical_set: HashSet<String> = [
        left.to_canonical_key(),
        right.to_canonical_key(),
        different_kind.to_canonical_key(),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        canonical_set.len(),
        3,
        "length-prefixed encoding must keep delimiter-adjacent keys distinct"
    );
}

#[test]
fn timed_value_sample_ordering_normalizes_negative_zero_and_is_total() {
    let neg_zero = TimedValueSample {
        time_code: -0.0,
        value: CanonicalValue::Real(1.0),
    };
    let pos_zero = TimedValueSample {
        time_code: 0.0,
        value: CanonicalValue::Real(2.0),
    };
    let earlier = TimedValueSample {
        time_code: -12.5,
        value: CanonicalValue::Real(0.0),
    };
    let later = TimedValueSample {
        time_code: 24.0,
        value: CanonicalValue::Real(3.0),
    };
    let nan = TimedValueSample {
        time_code: f64::NAN,
        value: CanonicalValue::Null,
    };

    assert_eq!(neg_zero.cmp_time_code(&pos_zero), Ordering::Equal);
    assert_eq!(pos_zero.cmp_time_code(&neg_zero), Ordering::Equal);
    assert_eq!(earlier.cmp_time_code(&neg_zero), Ordering::Less);
    assert_eq!(later.cmp_time_code(&pos_zero), Ordering::Greater);
    assert_eq!(later.cmp_time_code(&nan), Ordering::Less);
}

#[test]
fn typed_authored_field_preserves_ordered_targets_and_defaults() {
    let field = TypedAuthoredField {
        name: "material:binding".to_owned(),
        usd_type_name: Some("rel".to_owned()),
        default_value: None,
        time_samples: vec![
            TimedValueSample {
                time_code: 0.0,
                value: CanonicalValue::Real(10.0),
            },
            TimedValueSample {
                time_code: 10.0,
                value: CanonicalValue::Real(20.0),
            },
        ],
        ordered_targets: vec![
            "/World/Looks/Steel".to_owned(),
            "/World/Looks/Concrete".to_owned(),
        ],
        measurement: Some(MeasurementMetadata::new(
            "length",
            "m",
            Some("mm".to_owned()),
        )),
        display_name: Some("Material Binding".to_owned()),
        is_custom: true,
    };

    let json = serde_json::to_string(&field).expect("serialize TypedAuthoredField");
    let decoded: TypedAuthoredField =
        serde_json::from_str(&json).expect("deserialize TypedAuthoredField");
    assert_eq!(decoded, field);
    assert_eq!(
        decoded.ordered_targets,
        vec![
            "/World/Looks/Steel".to_owned(),
            "/World/Looks/Concrete".to_owned(),
        ],
        "authored target ordering must be preserved verbatim"
    );
}

#[test]
fn physical_occurrence_key_validates_and_encodes_injectively() {
    let direct = PhysicalOccurrenceKey::try_new(Vec::new(), "/World/Pump_A", None)
        .expect("empty placement chain should be valid");
    assert!(direct.placement_chain().is_empty());
    assert_eq!(direct.anchor_prim_path(), "/World/Pump_A");
    assert_eq!(direct.point_instance_id(), None);

    let placed_a = PhysicalOccurrenceKey::try_new(
        vec!["member:alpha".to_owned(), "ref:1".to_owned()],
        "/World/Pump_A",
        Some(42),
    )
    .expect("valid placed occurrence key");
    let placed_b = PhysicalOccurrenceKey::try_new(
        vec!["member:alpha:5:ref:1".to_owned()],
        "/World/Pump_A",
        Some(42),
    )
    .expect("valid delimiter-trap occurrence key");
    let placed_none = PhysicalOccurrenceKey::try_new(
        vec!["member:alpha".to_owned(), "ref:1".to_owned()],
        "/World/Pump_A",
        None,
    )
    .expect("valid occurrence without point instance id");
    let placed_zero = PhysicalOccurrenceKey::try_new(
        vec!["member:alpha".to_owned(), "ref:1".to_owned()],
        "/World/Pump_A",
        Some(0),
    )
    .expect("valid occurrence with zero point instance id");

    let canonical_set: HashSet<String> = [
        direct.to_canonical_key(),
        placed_a.to_canonical_key(),
        placed_b.to_canonical_key(),
        placed_none.to_canonical_key(),
        placed_zero.to_canonical_key(),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        canonical_set.len(),
        5,
        "all distinct PhysicalOccurrenceKey values must map to distinct canonical keys"
    );

    let json = serde_json::to_string(&placed_a).expect("serialize PhysicalOccurrenceKey");
    let decoded: PhysicalOccurrenceKey =
        serde_json::from_str(&json).expect("deserialize PhysicalOccurrenceKey");
    assert_eq!(decoded, placed_a);

    assert_eq!(
        PhysicalOccurrenceKey::try_new(vec!["   ".to_owned()], "/World/A", None),
        Err(IdentityScopeError::EmptyPlacementSegment)
    );
    assert_eq!(
        PhysicalOccurrenceKey::try_new(vec!["seg\n1".to_owned()], "/World/A", None),
        Err(IdentityScopeError::InvalidPlacementSegment)
    );
    assert_eq!(
        PhysicalOccurrenceKey::try_new(Vec::new(), "   ", None),
        Err(IdentityScopeError::EmptyAnchorPrimPath)
    );
    assert_eq!(
        PhysicalOccurrenceKey::try_new(Vec::new(), "World/A", None),
        Err(IdentityScopeError::InvalidAnchorPrimPath)
    );
    assert_eq!(
        PhysicalOccurrenceKey::try_new(Vec::new(), "/World\0A", None),
        Err(IdentityScopeError::InvalidAnchorPrimPath)
    );

    for invalid in [
        serde_json::json!({
            "placement_chain": [""],
            "anchor_prim_path": "/World/A",
            "point_instance_id": null,
        }),
        serde_json::json!({
            "placement_chain": ["ok"],
            "anchor_prim_path": "World/A",
            "point_instance_id": 1,
        }),
    ] {
        let raw = serde_json::to_string(&invalid).expect("serialize invalid occurrence payload");
        assert!(
            serde_json::from_str::<PhysicalOccurrenceKey>(&raw).is_err(),
            "malformed PhysicalOccurrenceKey JSON {raw} must be rejected"
        );
    }
}

#[test]
fn runtime_occurrence_ref_serializes_and_encodes_injectively() {
    let prim_ref = RuntimeOccurrenceRef::PrimPath {
        prim_path: "/World/Pump_A".to_owned(),
    };
    let member_left = RuntimeOccurrenceRef::SceneMember {
        member_id: "m1:2:a".to_owned(),
        local_prim_path: "/b".to_owned(),
    };
    let member_right = RuntimeOccurrenceRef::SceneMember {
        member_id: "m1".to_owned(),
        local_prim_path: "2:a:/b".to_owned(),
    };
    let point_none = RuntimeOccurrenceRef::PointInstance {
        instancer_path: "/World/Bolts".to_owned(),
        instance_index: 7,
        authored_id: None,
    };
    let point_some = RuntimeOccurrenceRef::PointInstance {
        instancer_path: "/World/Bolts".to_owned(),
        instance_index: 7,
        authored_id: Some(700),
    };

    let refs = [prim_ref, member_left, member_right, point_none, point_some];
    let canonical_keys: HashSet<String> = refs
        .iter()
        .map(RuntimeOccurrenceRef::to_canonical_key)
        .collect();
    assert_eq!(
        canonical_keys.len(),
        refs.len(),
        "distinct runtime occurrence refs must produce distinct canonical keys"
    );

    for runtime_ref in refs {
        let json = serde_json::to_string(&runtime_ref).expect("serialize RuntimeOccurrenceRef");
        let parsed: RuntimeOccurrenceRef =
            serde_json::from_str(&json).expect("deserialize RuntimeOccurrenceRef");
        assert_eq!(parsed, runtime_ref);
    }
}

#[test]
fn tagged_enum_kind_strings_match_serde_tags_and_dependency_node_keys_are_injective() {
    let instance_key = eng_key("model-a", EngineeringRole::Instance, "pump-01");
    let type_key = eng_key("model-a", EngineeringRole::Type, "pump-type-01");
    let spec_key = TechnicalSpecKey::try_new("root.usda", "/World/Pump", TechnicalSpecKind::Prim)
        .expect("valid spec key");
    let occ_key = PhysicalOccurrenceKey::try_new(vec!["place-1".to_owned()], "/World/Pump", None)
        .expect("valid occurrence key");

    let bindings = [
        OccurrenceEngineeringBinding::VerifiedInstance {
            key: instance_key.clone(),
        },
        OccurrenceEngineeringBinding::VerifiedType {
            key: type_key.clone(),
        },
        OccurrenceEngineeringBinding::GenericTechnical,
        OccurrenceEngineeringBinding::UnresolvedCollision {
            conflicting_key: instance_key.clone(),
            reason: "duplicate native id".to_owned(),
        },
    ];
    for binding in bindings {
        let value = serde_json::to_value(&binding).expect("serialize binding");
        assert_eq!(value["kind"], binding.kind_str());
        let round_trip: OccurrenceEngineeringBinding =
            serde_json::from_value(value).expect("deserialize binding");
        assert_eq!(round_trip, binding);
    }

    let edge_kinds = [
        DependencyEdgeKind::EngineeringOwnsSpec,
        DependencyEdgeKind::TypeToInstance,
        DependencyEdgeKind::InstanceToOccurrence,
        DependencyEdgeKind::ParentChild,
        DependencyEdgeKind::MaterialBinding {
            purpose: Some("full".to_owned()),
            strength: Some("strongerThanDescendants".to_owned()),
            order_index: 0,
        },
        DependencyEdgeKind::Relationship {
            name: "nemeton:connectedTo".to_owned(),
            order_index: 1,
        },
        DependencyEdgeKind::Composition {
            arc_kind: CompositionArcKind::VariantSelection {
                set_name: "lod".to_owned(),
                selection: "high".to_owned(),
            },
            order_index: 2,
        },
    ];
    for edge_kind in edge_kinds {
        let value = serde_json::to_value(&edge_kind).expect("serialize edge kind");
        assert_eq!(value["kind"], edge_kind.kind_str());
        let round_trip: DependencyEdgeKind =
            serde_json::from_value(value).expect("deserialize edge kind");
        assert_eq!(round_trip, edge_kind);
    }

    let provenances = [
        EdgeProvenance::Authored {
            layer_id: "root.usda".to_owned(),
            spec_path: "/World/Pump".to_owned(),
        },
        EdgeProvenance::Composed {
            stage_path: "/World/Pump".to_owned(),
        },
        EdgeProvenance::Derived {
            rule: "type_metadata_link".to_owned(),
        },
        EdgeProvenance::Uncertain {
            reason: "external unresolved asset".to_owned(),
        },
    ];
    for provenance in provenances {
        let value = serde_json::to_value(&provenance).expect("serialize edge provenance");
        assert_eq!(value["kind"], provenance.kind_str());
        let round_trip: EdgeProvenance =
            serde_json::from_value(value).expect("deserialize edge provenance");
        assert_eq!(round_trip, provenance);
    }

    let nodes = [
        DependencyNodeRef::Engineering {
            key: instance_key.clone(),
        },
        DependencyNodeRef::TechnicalSpec {
            key: spec_key.clone(),
        },
        DependencyNodeRef::PhysicalOccurrence {
            key: occ_key.clone(),
        },
        DependencyNodeRef::StagePrim {
            prim_path: "/World/Pump".to_owned(),
        },
        DependencyNodeRef::Asset {
            identifier: "./models/pump.usda".to_owned(),
        },
    ];
    let node_keys: HashSet<String> = nodes
        .iter()
        .map(DependencyNodeRef::to_canonical_key)
        .collect();
    assert_eq!(
        node_keys.len(),
        nodes.len(),
        "every DependencyNodeRef variant must produce a distinct canonical key"
    );
    for node in nodes {
        let json = serde_json::to_string(&node).expect("serialize DependencyNodeRef");
        let parsed: DependencyNodeRef =
            serde_json::from_str(&json).expect("deserialize DependencyNodeRef");
        assert_eq!(parsed, node);
    }

    let malformed_node = serde_json::json!({
        "kind": "technical_spec",
        "key": {
            "logical_layer_id": "root.usda",
            "spec_path": "relative/not/allowed",
            "spec_kind": "prim",
        }
    });
    assert!(
        serde_json::from_value::<DependencyNodeRef>(malformed_node).is_err(),
        "DependencyNodeRef must enforce inner key validation during deserialization"
    );
}

#[test]
fn derived_semantic_index_round_trips_and_enforces_lookups_provenance_and_collisions() {
    let pump_a_key = eng_key("model-a", EngineeringRole::Instance, "pump-001");
    let pump_b_key = eng_key("model-a", EngineeringRole::Instance, "pump-002");
    let pump_type_key = eng_key("model-a", EngineeringRole::Type, "pump-type-10");
    let colliding_key = eng_key("model-a", EngineeringRole::Instance, "pump-dup");

    let spec_a = TechnicalSpecKey::try_new("model.usda", "/World/PumpA", TechnicalSpecKind::Prim)
        .expect("valid spec_a");
    let spec_a_mesh =
        TechnicalSpecKey::try_new("model.usda", "/World/PumpA/Body", TechnicalSpecKind::Prim)
            .expect("valid spec_a_mesh");

    let occ_a_place1 =
        PhysicalOccurrenceKey::try_new(vec!["placement-1".to_owned()], "/World/Site1/PumpA", None)
            .expect("valid occ_a_place1");
    let occ_a_place2 =
        PhysicalOccurrenceKey::try_new(vec!["placement-2".to_owned()], "/World/Site2/PumpA", None)
            .expect("valid occ_a_place2");
    let occ_a_child_mesh = PhysicalOccurrenceKey::try_new(
        vec!["placement-1".to_owned()],
        "/World/Site1/PumpA/Body",
        None,
    )
    .expect("valid occ_a_child_mesh");
    let occ_b =
        PhysicalOccurrenceKey::try_new(vec!["placement-1".to_owned()], "/World/Site1/PumpB", None)
            .expect("valid occ_b");
    let occ_type = PhysicalOccurrenceKey::try_new(Vec::new(), "/Types/PumpType10", None)
        .expect("valid occ_type");

    let shared_rt = RuntimeOccurrenceRef::SceneMember {
        member_id: "site-1".to_owned(),
        local_prim_path: "/PumpA".to_owned(),
    };
    let pump_b_rt = RuntimeOccurrenceRef::PrimPath {
        prim_path: "/World/Site1/PumpB".to_owned(),
    };

    let identical_geom = shared_geometry(77);

    let mut technical_specs = BTreeMap::new();
    technical_specs.insert(
        spec_a.clone(),
        TechnicalSpecRecord {
            key: spec_a.clone(),
            prim_path: "/World/PumpA".to_owned(),
            specifier: Some("def".to_owned()),
            type_name: Some("Xform".to_owned()),
            kind: Some("component".to_owned()),
            authored_prim_children: vec!["BodyMesh".to_owned()],
            fields: BTreeMap::new(),
            signature: digest(10),
        },
    );

    let mut engineering_entities = BTreeMap::new();
    engineering_entities.insert(
        pump_a_key.clone(),
        EngineeringRecord {
            key: pump_a_key.clone(),
            display_name: Some("Pump A".to_owned()),
            provenance: EngineeringIdentityProvenance::AuthoredNemetonCustomData {
                layer_id: "model.usda".to_owned(),
                prim_path: "/World/PumpA".to_owned(),
            },
            type_key: Some(pump_type_key.clone()),
            type_attribution: TypeAttributionStatus::VerifiedInstanceMetadata {
                attribute: "revit:typeId".to_owned(),
            },
            owned_technical_specs: vec![spec_a.clone(), spec_a_mesh.clone()],
            signature: digest(20),
        },
    );

    let mut engineering_types = BTreeMap::new();
    engineering_types.insert(
        pump_type_key.clone(),
        EngineeringTypeRecord {
            key: pump_type_key.clone(),
            type_name: Some("Centrifugal Pump 10kW".to_owned()),
            attribution: TypeAttributionStatus::VerifiedInstanceMetadata {
                attribute: "revit:typeId".to_owned(),
            },
            instance_keys: vec![pump_a_key.clone(), pump_b_key.clone()],
            owned_technical_specs: Vec::new(),
            signature: digest(30),
        },
    );

    let mut physical_occurrences = BTreeMap::new();
    physical_occurrences.insert(
        occ_a_place1.clone(),
        PhysicalOccurrenceRecord {
            key: occ_a_place1.clone(),
            prim_path: "/World/Site1/PumpA".to_owned(),
            binding: OccurrenceEngineeringBinding::VerifiedInstance {
                key: pump_a_key.clone(),
            },
            owning_engineering_key: Some(pump_a_key.clone()),
            type_key: Some(pump_type_key.clone()),
            prototype_path: None,
            is_instance: false,
            is_instance_proxy: false,
            local_transform: identity_transform(1),
            world_transform: identity_transform(2),
            geometry: Some(identical_geom.clone()),
            runtime_occurrences: vec![shared_rt.clone()],
            signature: digest(40),
        },
    );
    physical_occurrences.insert(
        occ_a_place2.clone(),
        PhysicalOccurrenceRecord {
            key: occ_a_place2.clone(),
            prim_path: "/World/Site2/PumpA".to_owned(),
            binding: OccurrenceEngineeringBinding::VerifiedInstance {
                key: pump_a_key.clone(),
            },
            owning_engineering_key: None,
            type_key: Some(pump_type_key.clone()),
            prototype_path: None,
            is_instance: false,
            is_instance_proxy: false,
            local_transform: identity_transform(3),
            world_transform: identity_transform(4),
            geometry: Some(identical_geom.clone()),
            runtime_occurrences: Vec::new(),
            signature: digest(41),
        },
    );
    physical_occurrences.insert(
        occ_a_child_mesh.clone(),
        PhysicalOccurrenceRecord {
            key: occ_a_child_mesh.clone(),
            prim_path: "/World/Site1/PumpA/Body".to_owned(),
            binding: OccurrenceEngineeringBinding::GenericTechnical,
            owning_engineering_key: Some(pump_a_key.clone()),
            type_key: None,
            prototype_path: None,
            is_instance: false,
            is_instance_proxy: false,
            local_transform: identity_transform(5),
            world_transform: identity_transform(6),
            geometry: Some(identical_geom.clone()),
            runtime_occurrences: vec![shared_rt.clone()],
            signature: digest(42),
        },
    );
    // Distinct engineering instance sharing the exact same render geometry signature.
    physical_occurrences.insert(
        occ_b.clone(),
        PhysicalOccurrenceRecord {
            key: occ_b.clone(),
            prim_path: "/World/Site1/PumpB".to_owned(),
            binding: OccurrenceEngineeringBinding::VerifiedInstance {
                key: pump_b_key.clone(),
            },
            owning_engineering_key: Some(pump_b_key.clone()),
            type_key: Some(pump_type_key.clone()),
            prototype_path: None,
            is_instance: false,
            is_instance_proxy: false,
            local_transform: identity_transform(7),
            world_transform: identity_transform(8),
            geometry: Some(identical_geom),
            runtime_occurrences: vec![pump_b_rt.clone()],
            signature: digest(43),
        },
    );
    physical_occurrences.insert(
        occ_type.clone(),
        PhysicalOccurrenceRecord {
            key: occ_type.clone(),
            prim_path: "/Types/PumpType10".to_owned(),
            binding: OccurrenceEngineeringBinding::VerifiedType {
                key: pump_type_key.clone(),
            },
            owning_engineering_key: Some(pump_type_key.clone()),
            type_key: Some(pump_type_key.clone()),
            prototype_path: None,
            is_instance: false,
            is_instance_proxy: false,
            local_transform: identity_transform(9),
            world_transform: identity_transform(9),
            geometry: None,
            runtime_occurrences: Vec::new(),
            signature: digest(44),
        },
    );

    let dependencies = vec![
        DependencyEdge {
            source: DependencyNodeRef::Engineering {
                key: pump_a_key.clone(),
            },
            target: DependencyNodeRef::TechnicalSpec {
                key: spec_a.clone(),
            },
            kind: DependencyEdgeKind::EngineeringOwnsSpec,
            provenance: EdgeProvenance::Authored {
                layer_id: "model.usda".to_owned(),
                spec_path: "/World/PumpA".to_owned(),
            },
        },
        DependencyEdge {
            source: DependencyNodeRef::Engineering {
                key: pump_type_key.clone(),
            },
            target: DependencyNodeRef::Engineering {
                key: pump_a_key.clone(),
            },
            kind: DependencyEdgeKind::TypeToInstance,
            provenance: EdgeProvenance::Derived {
                rule: "verified_instance_metadata".to_owned(),
            },
        },
    ];

    let mut index = DerivedSemanticIndex {
        index_id: digest(99),
        provenance: base_provenance(),
        stage_units: base_units(),
        technical_specs,
        engineering_entities,
        engineering_types,
        physical_occurrences,
        dependencies,
        diagnostics: vec![ExtractionDiagnostic::UnknownTypeAttribution {
            instance_key: pump_b_key.clone(),
            prim_path: "/World/Site1/PumpB".to_owned(),
            reason: "type metadata omitted on secondary export".to_owned(),
        }],
        migration_entries: Vec::new(),
        prior_profile_hash: None,
    };

    // JSON round-trip preserves all maps with struct keys deterministically.
    let encoded = serde_json::to_string(&index).expect("serialize DerivedSemanticIndex to JSON");
    let decoded: DerivedSemanticIndex =
        serde_json::from_str(&encoded).expect("deserialize DerivedSemanticIndex from JSON");
    assert_eq!(decoded, index);

    // Physical occurrences preserve verified instance ownership, type isolation,
    // and many-to-many runtime occurrence associations.
    let pump_a_occurrences: Vec<&PhysicalOccurrenceKey> = index
        .physical_occurrences
        .values()
        .filter(|record| match &record.binding {
            OccurrenceEngineeringBinding::VerifiedInstance { key } => {
                key == &pump_a_key || record.owning_engineering_key.as_ref() == Some(&pump_a_key)
            }
            OccurrenceEngineeringBinding::GenericTechnical => {
                record.owning_engineering_key.as_ref() == Some(&pump_a_key)
            }
            OccurrenceEngineeringBinding::VerifiedType { .. }
            | OccurrenceEngineeringBinding::UnresolvedCollision { .. } => false,
        })
        .map(|record| &record.key)
        .collect();
    assert_eq!(
        pump_a_occurrences,
        vec![&occ_a_place1, &occ_a_child_mesh, &occ_a_place2]
    );
    let pump_b_occurrences: Vec<&PhysicalOccurrenceKey> = index
        .physical_occurrences
        .values()
        .filter(|record| {
            matches!(
                &record.binding,
                OccurrenceEngineeringBinding::VerifiedInstance { key } if key == &pump_b_key
            )
        })
        .map(|record| &record.key)
        .collect();
    assert_eq!(pump_b_occurrences, vec![&occ_b]);
    assert!(
        index.physical_occurrences.values().any(|record| matches!(
            &record.binding,
            OccurrenceEngineeringBinding::VerifiedType { key } if key == &pump_type_key
        )),
        "VerifiedType binding must stay distinct from VerifiedInstance bindings"
    );

    // Runtime refs support many-to-many associations across physical occurrences.
    let shared_matches: Vec<&PhysicalOccurrenceKey> = index
        .physical_occurrences
        .values()
        .filter(|record| record.runtime_occurrences.contains(&shared_rt))
        .map(|record| &record.key)
        .collect();
    assert_eq!(shared_matches, vec![&occ_a_place1, &occ_a_child_mesh]);
    let pump_b_rt_count = index
        .physical_occurrences
        .values()
        .filter(|record| record.runtime_occurrences.contains(&pump_b_rt))
        .count();
    assert_eq!(pump_b_rt_count, 1);

    // Provenance matching requires exact match on every field.
    let expected = base_provenance();
    assert!(index.matches_provenance(&expected));
    for mutated in [
        SemanticIndexProvenance {
            source_proof_hash: digest(100),
            ..expected.clone()
        },
        SemanticIndexProvenance {
            revision_id: "rev-002".to_owned(),
            ..expected.clone()
        },
        SemanticIndexProvenance {
            is_dirty_working: true,
            ..expected.clone()
        },
        SemanticIndexProvenance {
            profile_id: Some("other".to_owned()),
            ..expected.clone()
        },
        SemanticIndexProvenance {
            profile_version: Some("2.0.0".to_owned()),
            ..expected.clone()
        },
        SemanticIndexProvenance {
            profile_hash: None,
            ..expected.clone()
        },
        SemanticIndexProvenance {
            config_hash: digest(101),
            ..expected.clone()
        },
        SemanticIndexProvenance {
            extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION + 1,
            ..expected.clone()
        },
        SemanticIndexProvenance {
            schema_version: DERIVED_INDEX_SCHEMA_VERSION + 1,
            ..expected
        },
    ] {
        assert!(
            !index.matches_provenance(&mutated),
            "stale provenance {mutated:?} must not match"
        );
    }

    // Non-collision diagnostics alone do not report an identity collision.
    assert!(!index.has_identity_collisions());

    // An unresolved collision occurrence triggers has_identity_collisions and remains
    // distinct from VerifiedInstance bindings.
    let occ_collision =
        PhysicalOccurrenceKey::try_new(Vec::new(), "/World/Collision", None).expect("valid key");
    index.physical_occurrences.insert(
        occ_collision.clone(),
        PhysicalOccurrenceRecord {
            key: occ_collision.clone(),
            prim_path: "/World/Collision".to_owned(),
            binding: OccurrenceEngineeringBinding::UnresolvedCollision {
                conflicting_key: colliding_key.clone(),
                reason: "duplicate native id".to_owned(),
            },
            owning_engineering_key: Some(colliding_key.clone()),
            type_key: None,
            prototype_path: None,
            is_instance: false,
            is_instance_proxy: false,
            local_transform: identity_transform(11),
            world_transform: identity_transform(11),
            geometry: None,
            runtime_occurrences: Vec::new(),
            signature: digest(50),
        },
    );
    assert!(index.has_identity_collisions());
    assert!(
        !index.physical_occurrences.values().any(|record| matches!(
            &record.binding,
            OccurrenceEngineeringBinding::VerifiedInstance { key } if key == &colliding_key
        )),
        "unresolved collisions must fail closed and never resolve as verified instances"
    );

    // Removing the occurrence but recording DuplicateEngineeringIdentity still reports collision.
    index.physical_occurrences.remove(&occ_collision);
    assert!(!index.has_identity_collisions());
    index
        .diagnostics
        .push(ExtractionDiagnostic::DuplicateEngineeringIdentity {
            key: colliding_key,
            first_layer: "a.usda".to_owned(),
            first_prim_path: "/World/First".to_owned(),
            duplicate_layer: "b.usda".to_owned(),
            duplicate_prim_path: "/World/Second".to_owned(),
        });
    assert!(index.has_identity_collisions());
}

#[test]
fn derived_semantic_index_deserialization_rejects_duplicate_map_keys() {
    let spec_key = TechnicalSpecKey::try_new("root.usda", "/World", TechnicalSpecKind::Prim)
        .expect("valid spec key");
    let record = TechnicalSpecRecord {
        key: spec_key.clone(),
        prim_path: "/World".to_owned(),
        specifier: Some("def".to_owned()),
        type_name: None,
        kind: None,
        authored_prim_children: Vec::new(),
        fields: BTreeMap::new(),
        signature: digest(1),
    };

    let mut technical_specs = BTreeMap::new();
    technical_specs.insert(spec_key, record);

    let index = DerivedSemanticIndex {
        index_id: digest(2),
        provenance: base_provenance(),
        stage_units: base_units(),
        technical_specs,
        engineering_entities: BTreeMap::new(),
        engineering_types: BTreeMap::new(),
        physical_occurrences: BTreeMap::new(),
        dependencies: Vec::new(),
        diagnostics: Vec::new(),
        migration_entries: Vec::new(),
        prior_profile_hash: None,
    };

    let mut value = serde_json::to_value(&index).expect("serialize DerivedSemanticIndex");
    let first_entry = value["technical_specs"][0].clone();
    value["technical_specs"]
        .as_array_mut()
        .expect("technical_specs should serialize as entry array")
        .push(first_entry);

    let err = serde_json::from_value::<DerivedSemanticIndex>(value)
        .expect_err("duplicate map key must be rejected during deserialization");
    assert!(
        err.to_string().contains("duplicate map key"),
        "unexpected error message: {err}"
    );
}

#[test]
fn engineering_identity_provenance_rejects_removed_profile_derived_type_variant() {
    let payload =
        r#"{"kind":"profile_derived_type","profile_id":"revit","attribute":"BIM:Type:Id"}"#;
    assert!(
        serde_json::from_str::<EngineeringIdentityProvenance>(payload).is_err(),
        "unknown provenance kind must be rejected during deserialization"
    );
}
