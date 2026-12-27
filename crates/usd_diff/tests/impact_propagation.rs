use std::collections::BTreeMap;

use usd_diff::{TypedDiffConfig, compare_derived_indices};
use usd_model::{
    Bounds3, CanonicalValue, ChangeCategory, ChangeCategorySet, ComparisonDiagnostic,
    CompositionArcKind, DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION,
    DependencyEdge, DependencyEdgeKind, DependencyNodeRef, DerivedSemanticIndex, EdgeProvenance,
    EngineeringEntityKey, EngineeringIdentityProvenance, EngineeringRecord, EngineeringRole,
    EngineeringTypeRecord, GeometryComparisonMode, GeometrySignature, HashDigest, ImpactCauseKind,
    ImpactedOccurrence, OccurrenceEngineeringBinding, PhysicalOccurrenceKey,
    PhysicalOccurrenceRecord, QuantizedPoint3, SemanticIndexProvenance, SourceDocumentScope,
    StageUnitContext, TechnicalSpecKey, TechnicalSpecKind, TechnicalSpecRecord, TransformSignature,
    TypeAttributionStatus, TypedAuthoredField, UncertainImpactReason,
};

const ROOT_LAYER: &str = "root.usda";

fn digest(seed: u8) -> HashDigest {
    HashDigest::new([seed; HashDigest::BYTE_LEN])
}

fn eng_key(role: EngineeringRole, id: &str) -> EngineeringEntityKey {
    let scope = SourceDocumentScope::try_new("model:main").expect("valid scope");
    EngineeringEntityKey::try_new(scope, "revit", role, id).expect("valid engineering key")
}

fn spec_key(layer: &str, path: &str, kind: TechnicalSpecKind) -> TechnicalSpecKey {
    TechnicalSpecKey::try_new(layer, path, kind).expect("valid technical spec key")
}

fn occ_key(placement_chain: Vec<&str>, anchor_prim_path: &str) -> PhysicalOccurrenceKey {
    PhysicalOccurrenceKey::try_new(
        placement_chain.into_iter().map(str::to_owned).collect(),
        anchor_prim_path,
        None,
    )
    .expect("valid occurrence key")
}

fn transform_at(tx_mm: i64, ty_mm: i64, tz_mm: i64, hash_seed: u8) -> TransformSignature {
    TransformSignature {
        translation_mm: [tx_mm, ty_mm, tz_mm],
        rotation_quantized: [0, 0, 0, 10_000],
        scale_quantized: [10_000, 10_000, 10_000],
        hash: digest(hash_seed),
    }
}

fn sample_geometry(seed: u8) -> GeometrySignature {
    GeometrySignature {
        vertex_count: 8,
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

fn field(name: &str, value: Option<CanonicalValue>) -> TypedAuthoredField {
    TypedAuthoredField {
        name: name.to_owned(),
        usd_type_name: None,
        default_value: value,
        time_samples: Vec::new(),
        ordered_targets: Vec::new(),
        measurement: None,
        display_name: None,
        is_custom: false,
    }
}

fn typed_field(name: &str, usd_type: &str, value: CanonicalValue) -> TypedAuthoredField {
    let mut authored = field(name, Some(value));
    authored.usd_type_name = Some(usd_type.to_owned());
    authored
}

struct IndexBuilder {
    index: DerivedSemanticIndex,
}

impl IndexBuilder {
    fn new(id_seed: u8, proof_seed: u8, revision: &str) -> Self {
        let mut builder = Self {
            index: DerivedSemanticIndex {
                index_id: digest(id_seed),
                provenance: SemanticIndexProvenance {
                    source_proof_hash: digest(proof_seed),
                    revision_id: revision.to_owned(),
                    is_dirty_working: false,
                    profile_id: Some("revit".to_owned()),
                    profile_version: Some("1.0".to_owned()),
                    profile_hash: Some(digest(10)),
                    config_hash: digest(11),
                    extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
                    schema_version: DERIVED_INDEX_SCHEMA_VERSION,
                },
                stage_units: StageUnitContext {
                    meters_per_unit: 1.0,
                    up_axis: "Z".to_owned(),
                    time_codes_per_second: Some(24.0),
                    frames_per_second: Some(24.0),
                    start_time_code: Some(0.0),
                    end_time_code: Some(100.0),
                },
                technical_specs: BTreeMap::new(),
                engineering_entities: BTreeMap::new(),
                engineering_types: BTreeMap::new(),
                physical_occurrences: BTreeMap::new(),
                dependencies: Vec::new(),
                diagnostics: Vec::new(),
                migration_entries: Vec::new(),
                prior_profile_hash: None,
            },
        };
        builder.add_pseudo_root(ROOT_LAYER, BTreeMap::new());
        builder
    }

    fn add_pseudo_root(&mut self, layer: &str, fields: BTreeMap<String, TypedAuthoredField>) {
        let key = spec_key(layer, "/", TechnicalSpecKind::PseudoRoot);
        self.index.technical_specs.insert(
            key.clone(),
            TechnicalSpecRecord {
                key,
                prim_path: "/".to_owned(),
                specifier: None,
                type_name: None,
                kind: None,
                authored_prim_children: Vec::new(),
                fields,
                signature: digest(1),
            },
        );
    }

    fn add_prim(&mut self, layer: &str, path: &str, type_name: Option<&str>) -> TechnicalSpecKey {
        let key = spec_key(layer, path, TechnicalSpecKind::Prim);
        self.index.technical_specs.insert(
            key.clone(),
            TechnicalSpecRecord {
                key: key.clone(),
                prim_path: path.to_owned(),
                specifier: Some("def".to_owned()),
                type_name: type_name.map(str::to_owned),
                kind: None,
                authored_prim_children: Vec::new(),
                fields: BTreeMap::new(),
                signature: digest(2),
            },
        );
        key
    }

    fn set_prim_children(&mut self, layer: &str, path: &str, children: Vec<&str>) {
        let key = spec_key(layer, path, TechnicalSpecKind::Prim);
        if let Some(spec) = self.index.technical_specs.get_mut(&key) {
            spec.authored_prim_children = children.into_iter().map(str::to_owned).collect();
        }
    }

    fn add_attr(
        &mut self,
        layer: &str,
        prim_path: &str,
        attr_name: &str,
        authored: TypedAuthoredField,
    ) -> TechnicalSpecKey {
        let path = format!("{prim_path}.{attr_name}");
        let key = spec_key(layer, &path, TechnicalSpecKind::Attribute);
        let mut fields = BTreeMap::new();
        fields.insert(attr_name.to_owned(), authored);
        self.index.technical_specs.insert(
            key.clone(),
            TechnicalSpecRecord {
                key: key.clone(),
                prim_path: prim_path.to_owned(),
                specifier: None,
                type_name: None,
                kind: None,
                authored_prim_children: Vec::new(),
                fields,
                signature: digest(3),
            },
        );
        key
    }

    fn add_instance(
        &mut self,
        id: &str,
        layer: &str,
        prim_path: &str,
        display_name: Option<&str>,
        type_key: Option<EngineeringEntityKey>,
        owned_specs: Vec<TechnicalSpecKey>,
    ) -> EngineeringEntityKey {
        let key = eng_key(EngineeringRole::Instance, id);
        let type_attribution = match &type_key {
            Some(_) => TypeAttributionStatus::VerifiedAuthoredTypePrim {
                layer_id: layer.to_owned(),
                prim_path: "/Types/Shared".to_owned(),
            },
            None => TypeAttributionStatus::Unknown {
                reason: "unassigned".to_owned(),
            },
        };
        self.index.engineering_entities.insert(
            key.clone(),
            EngineeringRecord {
                key: key.clone(),
                display_name: display_name.map(str::to_owned),
                provenance: EngineeringIdentityProvenance::AuthoredNemetonCustomData {
                    layer_id: layer.to_owned(),
                    prim_path: prim_path.to_owned(),
                },
                type_key,
                type_attribution,
                owned_technical_specs: owned_specs,
                signature: digest(5),
            },
        );
        key
    }

    fn add_type(
        &mut self,
        id: &str,
        layer: &str,
        prim_path: &str,
        type_name: Option<&str>,
        owned_specs: Vec<TechnicalSpecKey>,
        instance_keys: Vec<EngineeringEntityKey>,
    ) -> EngineeringEntityKey {
        let key = eng_key(EngineeringRole::Type, id);
        self.index.engineering_types.insert(
            key.clone(),
            EngineeringTypeRecord {
                key: key.clone(),
                type_name: type_name.map(str::to_owned),
                attribution: TypeAttributionStatus::VerifiedAuthoredTypePrim {
                    layer_id: layer.to_owned(),
                    prim_path: prim_path.to_owned(),
                },
                instance_keys: instance_keys.clone(),
                owned_technical_specs: owned_specs,
                signature: digest(6),
            },
        );
        for inst_key in instance_keys {
            self.add_edge(
                DependencyNodeRef::Engineering { key: key.clone() },
                DependencyNodeRef::Engineering { key: inst_key },
                DependencyEdgeKind::TypeToInstance,
                EdgeProvenance::Derived {
                    rule: "authored_type_prim".to_owned(),
                },
            );
        }
        key
    }

    fn add_occurrence(
        &mut self,
        key: PhysicalOccurrenceKey,
        prim_path: &str,
        binding: OccurrenceEngineeringBinding,
        owning_engineering_key: Option<EngineeringEntityKey>,
        type_key: Option<EngineeringEntityKey>,
        world_transform: TransformSignature,
        geometry: Option<GeometrySignature>,
    ) -> PhysicalOccurrenceKey {
        if let OccurrenceEngineeringBinding::VerifiedInstance { key: inst_key } = &binding {
            self.add_edge(
                DependencyNodeRef::Engineering {
                    key: inst_key.clone(),
                },
                DependencyNodeRef::PhysicalOccurrence { key: key.clone() },
                DependencyEdgeKind::InstanceToOccurrence,
                EdgeProvenance::Composed {
                    stage_path: prim_path.to_owned(),
                },
            );
        }
        self.index.physical_occurrences.insert(
            key.clone(),
            PhysicalOccurrenceRecord {
                key: key.clone(),
                prim_path: prim_path.to_owned(),
                binding,
                owning_engineering_key,
                type_key,
                prototype_path: None,
                is_instance: false,
                is_instance_proxy: false,
                local_transform: transform_at(0, 0, 0, 20),
                world_transform,
                geometry,
                runtime_occurrences: Vec::new(),
                signature: digest(21),
            },
        );
        key
    }

    fn add_edge(
        &mut self,
        source: DependencyNodeRef,
        target: DependencyNodeRef,
        kind: DependencyEdgeKind,
        provenance: EdgeProvenance,
    ) {
        self.index.dependencies.push(DependencyEdge {
            source,
            target,
            kind,
            provenance,
        });
    }

    fn add_parent_child(&mut self, parent: &PhysicalOccurrenceKey, child: &PhysicalOccurrenceKey) {
        self.add_edge(
            DependencyNodeRef::PhysicalOccurrence {
                key: parent.clone(),
            },
            DependencyNodeRef::PhysicalOccurrence { key: child.clone() },
            DependencyEdgeKind::ParentChild,
            EdgeProvenance::Composed {
                stage_path: child.anchor_prim_path().to_owned(),
            },
        );
    }

    fn add_material_binding(
        &mut self,
        bound_occ: &PhysicalOccurrenceKey,
        material_prim_path: &str,
        strength: Option<&str>,
    ) {
        self.add_edge(
            DependencyNodeRef::PhysicalOccurrence {
                key: bound_occ.clone(),
            },
            DependencyNodeRef::StagePrim {
                prim_path: material_prim_path.to_owned(),
            },
            DependencyEdgeKind::MaterialBinding {
                purpose: None,
                strength: strength.map(str::to_owned),
                order_index: 0,
            },
            EdgeProvenance::Composed {
                stage_path: bound_occ.anchor_prim_path().to_owned(),
            },
        );
    }

    fn build(self) -> DerivedSemanticIndex {
        self.index
    }
}

#[test]
fn shared_type_and_shared_material_impact_one_hundred_deduplicated_occurrences() {
    let type_key = eng_key(EngineeringRole::Type, "PUMP-TYPE-A");

    let build_scene = |seed: u8, type_rating: i64, material_red: f64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");

        // Shared material with nested shader prim.
        b.add_prim(ROOT_LAYER, "/World/Looks/Steel", Some("Material"));
        b.add_prim(ROOT_LAYER, "/World/Looks/Steel/Shader", Some("Shader"));
        b.add_attr(
            ROOT_LAYER,
            "/World/Looks/Steel/Shader",
            "inputs:diffuseColor",
            field(
                "inputs:diffuseColor",
                Some(CanonicalValue::NumberArray(vec![material_red, 0.2, 0.2])),
            ),
        );

        // Shared type prim.
        let type_prim = b.add_prim(ROOT_LAYER, "/Types/PumpTypeA", Some("Xform"));
        let type_attr = b.add_attr(
            ROOT_LAYER,
            "/Types/PumpTypeA",
            "revit:flowRate",
            field("revit:flowRate", Some(CanonicalValue::Integer(type_rating))),
        );

        let mut instance_keys = Vec::with_capacity(100);
        for i in 0..100 {
            let inst_prim = format!("/World/Pump_{i:03}");
            let mesh_prim = format!("{inst_prim}/Body");
            let p_spec = b.add_prim(ROOT_LAYER, &inst_prim, Some("Xform"));
            let m_spec = b.add_prim(ROOT_LAYER, &mesh_prim, Some("Mesh"));
            let inst_key = b.add_instance(
                &format!("PUMP-{i:03}"),
                ROOT_LAYER,
                &inst_prim,
                Some(&format!("Pump {i:03}")),
                Some(type_key.clone()),
                vec![p_spec, m_spec],
            );

            let inst_occ = b.add_occurrence(
                occ_key(vec![], &inst_prim),
                &inst_prim,
                OccurrenceEngineeringBinding::VerifiedInstance {
                    key: inst_key.clone(),
                },
                Some(inst_key.clone()),
                Some(type_key.clone()),
                transform_at(i * 1000, 0, 0, 30),
                None,
            );
            let mesh_occ = b.add_occurrence(
                occ_key(vec![], &mesh_prim),
                &mesh_prim,
                OccurrenceEngineeringBinding::GenericTechnical,
                Some(inst_key.clone()),
                None,
                transform_at(i * 1000, 0, 0, 30),
                Some(sample_geometry(40)),
            );
            b.add_parent_child(&inst_occ, &mesh_occ);
            // Bind shared material on the child mesh to verify canonical rollup + deduplication.
            b.add_material_binding(&mesh_occ, "/World/Looks/Steel", None);
            instance_keys.push(inst_key);
        }

        b.add_type(
            "PUMP-TYPE-A",
            ROOT_LAYER,
            "/Types/PumpTypeA",
            Some("Pump Type A"),
            vec![type_prim, type_attr],
            instance_keys,
        );
        b.build()
    };

    let baseline = build_scene(1, 100, 0.4);
    let target = build_scene(2, 250, 0.9);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.types.modified, 1);
    assert_eq!(result.summary.shared_materials.modified, 1);
    assert_eq!(result.summary.instances.modified, 0);
    assert_eq!(result.impacted_occurrences.len(), 100);
    assert_eq!(result.summary.impacted_occurrence_count, 100);
    assert_eq!(result.summary.direct_impacted_occurrence_count, 0);
    assert_eq!(result.summary.indirect_impacted_occurrence_count, 100);
    assert!(result.uncertain_impacts.is_empty());

    for impacted in &result.impacted_occurrences {
        assert!(!impacted.is_direct);
        assert!(impacted.is_indirect);
        assert!(impacted.effective_material_changed);
        assert!(matches!(
            impacted.binding,
            OccurrenceEngineeringBinding::VerifiedInstance { .. }
        ));
        assert!(impacted.causes.iter().any(|cause| matches!(
            &cause.kind,
            ImpactCauseKind::SharedTypeChange { type_key: tk, .. }
                if tk == &type_key && !cause.is_direct && cause.hop_depth == 1
        )));
        assert!(impacted.causes.iter().any(|cause| matches!(
            &cause.kind,
            ImpactCauseKind::SharedMaterialChange { material_prim_path, .. }
                if material_prim_path == "/World/Looks/Steel"
                    && !cause.is_direct
                    && cause.hop_depth == 1
        )));
    }
}

#[test]
fn sub_mesh_edits_roll_up_to_single_owning_instance_occurrence() {
    let build_pump = |seed: u8, mesh_z: f64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        let root_spec = b.add_prim(ROOT_LAYER, "/World/Pump", Some("Xform"));
        let mut owned = vec![root_spec];
        for m in 0..5 {
            let mesh_prim = format!("/World/Pump/Body_{m}");
            owned.push(b.add_prim(ROOT_LAYER, &mesh_prim, Some("Mesh")));
            owned.push(b.add_attr(
                ROOT_LAYER,
                &mesh_prim,
                "points",
                field(
                    "points",
                    Some(CanonicalValue::NumberArray(vec![
                        0.0, 0.0, mesh_z, 1.0, 0.0, mesh_z, 0.0, 1.0, mesh_z,
                    ])),
                ),
            ));
            owned.push(b.add_attr(
                ROOT_LAYER,
                &mesh_prim,
                "faceVertexCounts",
                field(
                    "faceVertexCounts",
                    Some(CanonicalValue::NumberArray(vec![3.0])),
                ),
            ));
            owned.push(b.add_attr(
                ROOT_LAYER,
                &mesh_prim,
                "faceVertexIndices",
                field(
                    "faceVertexIndices",
                    Some(CanonicalValue::NumberArray(vec![0.0, 1.0, 2.0])),
                ),
            ));
        }
        let inst_key = b.add_instance(
            "PUMP-1",
            ROOT_LAYER,
            "/World/Pump",
            Some("Main Pump"),
            None,
            owned,
        );
        let root_occ = b.add_occurrence(
            occ_key(vec![], "/World/Pump"),
            "/World/Pump",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: inst_key.clone(),
            },
            Some(inst_key.clone()),
            None,
            transform_at(0, 0, 0, 10),
            None,
        );
        for m in 0..5 {
            let mesh_prim = format!("/World/Pump/Body_{m}");
            let mesh_occ = b.add_occurrence(
                occ_key(vec![], &mesh_prim),
                &mesh_prim,
                OccurrenceEngineeringBinding::GenericTechnical,
                Some(inst_key.clone()),
                None,
                transform_at(0, 0, 0, 10),
                Some(sample_geometry(seed.wrapping_add(m))),
            );
            b.add_parent_child(&root_occ, &mesh_occ);
        }
        b.build()
    };

    let baseline = build_pump(1, 0.0);
    let target = build_pump(2, 2.5);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.modified, 1);
    assert_eq!(result.impacted_occurrences.len(), 1);
    assert_eq!(result.summary.impacted_occurrence_count, 1);
    assert_eq!(result.summary.direct_impacted_occurrence_count, 1);
    assert_eq!(result.summary.indirect_impacted_occurrence_count, 0);

    let occ = &result.impacted_occurrences[0];
    assert_eq!(occ.prim_path, "/World/Pump");
    assert!(occ.is_direct);
    assert!(!occ.is_indirect);
    assert_eq!(occ.causes.len(), 1);
    assert!(matches!(
        &occ.causes[0].kind,
        ImpactCauseKind::DirectInstanceChange { categories, .. }
            if categories.contains(ChangeCategory::Geometry)
    ));
    assert_eq!(occ.causes[0].hop_depth, 0);
}

#[test]
fn repeated_placement_of_same_model_produces_distinct_impacted_occurrences() {
    let build_scene = |seed: u8, flow_val: i64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        let root_spec = b.add_prim(ROOT_LAYER, "/Model/Pump", Some("Xform"));
        let attr_spec = b.add_attr(
            ROOT_LAYER,
            "/Model/Pump",
            "revit:flow",
            field("revit:flow", Some(CanonicalValue::Integer(flow_val))),
        );
        let inst_key = b.add_instance(
            "PUMP-REF",
            ROOT_LAYER,
            "/Model/Pump",
            Some("Referenced Pump"),
            None,
            vec![root_spec, attr_spec],
        );

        for (zone, tx) in [("/World/ZoneA", 1000_i64), ("/World/ZoneB", 5000_i64)] {
            let pump_path = format!("{zone}/Pump");
            let mesh_path = format!("{pump_path}/Impeller");
            let pump_occ = b.add_occurrence(
                occ_key(vec![zone], &pump_path),
                &pump_path,
                OccurrenceEngineeringBinding::VerifiedInstance {
                    key: inst_key.clone(),
                },
                Some(inst_key.clone()),
                None,
                transform_at(tx, 0, 0, 31),
                None,
            );
            let mesh_occ = b.add_occurrence(
                occ_key(vec![zone], &mesh_path),
                &mesh_path,
                OccurrenceEngineeringBinding::GenericTechnical,
                Some(inst_key.clone()),
                None,
                transform_at(tx, 0, 0, 31),
                Some(sample_geometry(44)),
            );
            b.add_parent_child(&pump_occ, &mesh_occ);
        }
        b.build()
    };

    let baseline = build_scene(1, 50);
    let target = build_scene(2, 75);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.modified, 1);
    assert_eq!(result.impacted_occurrences.len(), 2);
    assert_eq!(result.summary.impacted_occurrence_count, 2);
    assert_eq!(result.summary.direct_impacted_occurrence_count, 2);
    assert_eq!(result.summary.indirect_impacted_occurrence_count, 0);

    let chains: Vec<&[String]> = result
        .impacted_occurrences
        .iter()
        .map(|occ| occ.key.placement_chain())
        .collect();
    assert_eq!(
        chains,
        vec![
            &["/World/ZoneA".to_owned()][..],
            &["/World/ZoneB".to_owned()][..]
        ]
    );
}

#[test]
fn parent_group_transform_propagates_to_moved_descendants_and_respects_reset_xform_stack() {
    let build_scene = |seed: u8, rack_tx: f64, pump_world_tx_mm: i64, pump_hash: u8| {
        let mut b = IndexBuilder::new(seed, seed, "rev");

        // Unidentified generic parent group /World/Rack.
        b.add_prim(ROOT_LAYER, "/World/Rack", Some("Xform"));
        b.add_attr(
            ROOT_LAYER,
            "/World/Rack",
            "xformOp:translate",
            field(
                "xformOp:translate",
                Some(CanonicalValue::NumberArray(vec![rack_tx, 0.0, 0.0])),
            ),
        );
        let rack_occ = b.add_occurrence(
            occ_key(vec![], "/World/Rack"),
            "/World/Rack",
            OccurrenceEngineeringBinding::GenericTechnical,
            None,
            None,
            transform_at(pump_world_tx_mm, 0, 0, pump_hash),
            None,
        );

        // Descendant 1: inherits rack translation -> world_transform changes.
        let pump_prim = b.add_prim(ROOT_LAYER, "/World/Rack/Pump_01", Some("Xform"));
        let pump_key = b.add_instance(
            "PUMP-01",
            ROOT_LAYER,
            "/World/Rack/Pump_01",
            Some("Rack Pump"),
            None,
            vec![pump_prim],
        );
        let pump_occ = b.add_occurrence(
            occ_key(vec![], "/World/Rack/Pump_01"),
            "/World/Rack/Pump_01",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: pump_key.clone(),
            },
            Some(pump_key),
            None,
            transform_at(pump_world_tx_mm, 0, 0, pump_hash),
            Some(sample_geometry(50)),
        );
        b.add_parent_child(&rack_occ, &pump_occ);

        // Descendant 2: uses !resetXformStack! -> world_transform stays constant.
        let reset_prim = b.add_prim(ROOT_LAYER, "/World/Rack/ResetChild", Some("Xform"));
        let reset_key = b.add_instance(
            "RESET-01",
            ROOT_LAYER,
            "/World/Rack/ResetChild",
            Some("World-Anchored Child"),
            None,
            vec![reset_prim],
        );
        let reset_occ = b.add_occurrence(
            occ_key(vec![], "/World/Rack/ResetChild"),
            "/World/Rack/ResetChild",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: reset_key.clone(),
            },
            Some(reset_key),
            None,
            transform_at(9000, 0, 0, 99),
            Some(sample_geometry(51)),
        );
        b.add_parent_child(&rack_occ, &reset_occ);

        b.build()
    };

    let baseline = build_scene(1, 0.0, 0, 60);
    let target = build_scene(2, 5.0, 5000, 61);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.generic_technical.modified, 1);
    assert_eq!(result.summary.instances.modified, 0);
    assert_eq!(result.impacted_occurrences.len(), 1);
    assert_eq!(result.summary.direct_impacted_occurrence_count, 0);
    assert_eq!(result.summary.indirect_impacted_occurrence_count, 1);

    let impacted = &result.impacted_occurrences[0];
    assert_eq!(impacted.prim_path, "/World/Rack/Pump_01");
    assert!(!impacted.is_direct);
    assert!(impacted.is_indirect);
    assert!(impacted.effective_world_transform_changed);
    assert!(impacted.causes.iter().any(|cause| matches!(
        &cause.kind,
        ImpactCauseKind::ParentGroupChange { prim_path, categories }
            if prim_path == "/World/Rack"
                && *categories == ChangeCategorySet::from_category(ChangeCategory::Transform)
                && !cause.is_direct
                && cause.hop_depth == 1
    )));
}

#[test]
fn cyclic_relationship_and_composition_graphs_terminate_with_shortest_hop_depth() {
    let build_scene = |seed: u8, attr_a: i64, attr_comp: i64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");

        // Cyclic Relationship graph: A <- B <- C <- A, plus shortcut A <- C.
        let p_a = b.add_prim(ROOT_LAYER, "/World/RelA", Some("Xform"));
        let attr_a_spec = b.add_attr(
            ROOT_LAYER,
            "/World/RelA",
            "revit:pressure",
            field("revit:pressure", Some(CanonicalValue::Integer(attr_a))),
        );
        let key_a = b.add_instance(
            "REL-A",
            ROOT_LAYER,
            "/World/RelA",
            None,
            None,
            vec![p_a, attr_a_spec],
        );
        let occ_a = b.add_occurrence(
            occ_key(vec![], "/World/RelA"),
            "/World/RelA",
            OccurrenceEngineeringBinding::VerifiedInstance { key: key_a.clone() },
            Some(key_a),
            None,
            transform_at(0, 0, 0, 70),
            None,
        );

        let p_b = b.add_prim(ROOT_LAYER, "/World/RelB", Some("Xform"));
        let key_b = b.add_instance("REL-B", ROOT_LAYER, "/World/RelB", None, None, vec![p_b]);
        let occ_b = b.add_occurrence(
            occ_key(vec![], "/World/RelB"),
            "/World/RelB",
            OccurrenceEngineeringBinding::VerifiedInstance { key: key_b.clone() },
            Some(key_b),
            None,
            transform_at(1000, 0, 0, 71),
            None,
        );

        let p_c = b.add_prim(ROOT_LAYER, "/World/RelC", Some("Xform"));
        let key_c = b.add_instance("REL-C", ROOT_LAYER, "/World/RelC", None, None, vec![p_c]);
        let occ_c = b.add_occurrence(
            occ_key(vec![], "/World/RelC"),
            "/World/RelC",
            OccurrenceEngineeringBinding::VerifiedInstance { key: key_c.clone() },
            Some(key_c),
            None,
            transform_at(2000, 0, 0, 72),
            None,
        );

        // B depends on A, C depends on B, C also directly depends on A, A depends on C (cycle!).
        for (src, tgt, name) in [
            (&occ_b, &occ_a, "feedsFrom"),
            (&occ_c, &occ_b, "feedsFrom"),
            (&occ_c, &occ_a, "shortcutFeed"),
            (&occ_a, &occ_c, "returnLoop"),
        ] {
            b.add_edge(
                DependencyNodeRef::PhysicalOccurrence { key: src.clone() },
                DependencyNodeRef::PhysicalOccurrence { key: tgt.clone() },
                DependencyEdgeKind::Relationship {
                    name: name.to_owned(),
                    order_index: 0,
                },
                EdgeProvenance::Composed {
                    stage_path: src.anchor_prim_path().to_owned(),
                },
            );
        }

        // Cyclic Composition graph: CompA <-> CompB.
        let p_ca = b.add_prim(ROOT_LAYER, "/World/CompA", Some("Xform"));
        let attr_ca = b.add_attr(
            ROOT_LAYER,
            "/World/CompA",
            "revit:code",
            field("revit:code", Some(CanonicalValue::Integer(attr_comp))),
        );
        let key_ca = b.add_instance(
            "COMP-A",
            ROOT_LAYER,
            "/World/CompA",
            None,
            None,
            vec![p_ca, attr_ca],
        );
        let occ_ca = b.add_occurrence(
            occ_key(vec![], "/World/CompA"),
            "/World/CompA",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: key_ca.clone(),
            },
            Some(key_ca),
            None,
            transform_at(3000, 0, 0, 73),
            None,
        );

        let p_cb = b.add_prim(ROOT_LAYER, "/World/CompB", Some("Xform"));
        let key_cb = b.add_instance("COMP-B", ROOT_LAYER, "/World/CompB", None, None, vec![p_cb]);
        let occ_cb = b.add_occurrence(
            occ_key(vec![], "/World/CompB"),
            "/World/CompB",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: key_cb.clone(),
            },
            Some(key_cb),
            None,
            transform_at(4000, 0, 0, 74),
            None,
        );

        for (src, tgt) in [(&occ_cb, &occ_ca), (&occ_ca, &occ_cb)] {
            b.add_edge(
                DependencyNodeRef::PhysicalOccurrence { key: src.clone() },
                DependencyNodeRef::PhysicalOccurrence { key: tgt.clone() },
                DependencyEdgeKind::Composition {
                    arc_kind: CompositionArcKind::Reference,
                    order_index: 0,
                },
                EdgeProvenance::Authored {
                    layer_id: ROOT_LAYER.to_owned(),
                    spec_path: src.anchor_prim_path().to_owned(),
                },
            );
        }

        b.build()
    };

    let baseline = build_scene(1, 10, 1);
    let target = build_scene(2, 20, 2);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.impacted_occurrences.len(), 5);

    let by_path: BTreeMap<&str, &ImpactedOccurrence> = result
        .impacted_occurrences
        .iter()
        .map(|occ| (occ.prim_path.as_str(), occ))
        .collect();

    let rel_b = by_path["/World/RelB"];
    assert!(!rel_b.is_direct);
    assert!(rel_b.is_indirect);
    assert!(rel_b.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::RelationshipChange { relationship_name, .. }
            if relationship_name == "feedsFrom" && c.hop_depth == 1
    )));

    let rel_c = by_path["/World/RelC"];
    assert!(rel_c.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::RelationshipChange { relationship_name, .. }
            if relationship_name == "shortcutFeed" && c.hop_depth == 1
    )));
    assert!(rel_c.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::RelationshipChange { relationship_name, .. }
            if relationship_name == "feedsFrom" && c.hop_depth == 2
    )));

    let rel_a = by_path["/World/RelA"];
    assert!(rel_a.is_direct);
    assert!(rel_a.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::DirectInstanceChange { .. } if c.hop_depth == 0
    )));
    assert!(rel_a.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::RelationshipChange { relationship_name, .. }
            if relationship_name == "returnLoop" && c.hop_depth == 2
    )));

    let comp_b = by_path["/World/CompB"];
    assert!(!comp_b.is_direct);
    assert!(comp_b.is_indirect);
    assert!(comp_b.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::CompositionChange {
            arc_kind: CompositionArcKind::Reference,
            ..
        } if c.hop_depth == 1
    )));

    let comp_a = by_path["/World/CompA"];
    assert!(comp_a.is_direct);
    assert!(comp_a.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::CompositionChange {
            arc_kind: CompositionArcKind::Reference,
            ..
        } if c.hop_depth == 2
    )));
}

#[test]
fn descendant_material_override_blocks_weaker_parent_binding_but_yields_to_stronger_than_descendants()
 {
    let build_scene = |seed: u8, steel_roughness: f64, parent_strength: Option<&str>| {
        let mut b = IndexBuilder::new(seed, seed, "rev");

        // Changed material: Steel.
        b.add_prim(ROOT_LAYER, "/World/Looks/Steel", Some("Material"));
        b.add_prim(ROOT_LAYER, "/World/Looks/Steel/Shader", Some("Shader"));
        b.add_attr(
            ROOT_LAYER,
            "/World/Looks/Steel/Shader",
            "inputs:roughness",
            field(
                "inputs:roughness",
                Some(CanonicalValue::Real(steel_roughness)),
            ),
        );

        // Unchanged local override material: Copper.
        b.add_prim(ROOT_LAYER, "/World/Looks/Copper", Some("Material"));
        b.add_prim(ROOT_LAYER, "/World/Looks/Copper/Shader", Some("Shader"));
        b.add_attr(
            ROOT_LAYER,
            "/World/Looks/Copper/Shader",
            "inputs:roughness",
            field("inputs:roughness", Some(CanonicalValue::Real(0.25))),
        );

        // Parent group bound to Steel.
        b.add_prim(ROOT_LAYER, "/World/Group", Some("Xform"));
        let group_occ = b.add_occurrence(
            occ_key(vec![], "/World/Group"),
            "/World/Group",
            OccurrenceEngineeringBinding::GenericTechnical,
            None,
            None,
            transform_at(0, 0, 0, 80),
            None,
        );
        b.add_material_binding(&group_occ, "/World/Looks/Steel", parent_strength);

        // Child 1: inherits Steel.
        let inherited_spec = b.add_prim(ROOT_LAYER, "/World/Group/Pump_Inherited", Some("Xform"));
        let inherited_key = b.add_instance(
            "PUMP-INH",
            ROOT_LAYER,
            "/World/Group/Pump_Inherited",
            None,
            None,
            vec![inherited_spec],
        );
        let inherited_occ = b.add_occurrence(
            occ_key(vec![], "/World/Group/Pump_Inherited"),
            "/World/Group/Pump_Inherited",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: inherited_key.clone(),
            },
            Some(inherited_key),
            None,
            transform_at(1000, 0, 0, 81),
            Some(sample_geometry(81)),
        );
        b.add_parent_child(&group_occ, &inherited_occ);

        // Child 2: overrides locally with unchanged Copper.
        let overridden_spec = b.add_prim(ROOT_LAYER, "/World/Group/Pump_Overridden", Some("Xform"));
        let overridden_key = b.add_instance(
            "PUMP-OVR",
            ROOT_LAYER,
            "/World/Group/Pump_Overridden",
            None,
            None,
            vec![overridden_spec],
        );
        let overridden_occ = b.add_occurrence(
            occ_key(vec![], "/World/Group/Pump_Overridden"),
            "/World/Group/Pump_Overridden",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: overridden_key.clone(),
            },
            Some(overridden_key),
            None,
            transform_at(2000, 0, 0, 82),
            Some(sample_geometry(82)),
        );
        b.add_parent_child(&group_occ, &overridden_occ);
        b.add_material_binding(&overridden_occ, "/World/Looks/Copper", None);

        b.build()
    };

    // Default weakerThanDescendants on parent -> Pump_Overridden is shielded by Copper override.
    let weak_base = build_scene(1, 0.3, Some("weakerThanDescendants"));
    let weak_target = build_scene(2, 0.8, Some("weakerThanDescendants"));
    let weak_result =
        compare_derived_indices(&weak_base, &weak_target, &TypedDiffConfig::default())
            .expect("comparison succeeds");

    let weak_paths: Vec<&str> = weak_result
        .impacted_occurrences
        .iter()
        .map(|occ| occ.prim_path.as_str())
        .collect();
    assert!(weak_paths.contains(&"/World/Group/Pump_Inherited"));
    assert!(!weak_paths.contains(&"/World/Group/Pump_Overridden"));

    // strongerThanDescendants on parent -> overrides Copper, so BOTH children are impacted.
    let strong_base = build_scene(3, 0.3, Some("strongerThanDescendants"));
    let strong_target = build_scene(4, 0.8, Some("strongerThanDescendants"));
    let strong_result =
        compare_derived_indices(&strong_base, &strong_target, &TypedDiffConfig::default())
            .expect("comparison succeeds");

    let strong_paths: Vec<&str> = strong_result
        .impacted_occurrences
        .iter()
        .map(|occ| occ.prim_path.as_str())
        .collect();
    assert!(strong_paths.contains(&"/World/Group/Pump_Inherited"));
    assert!(strong_paths.contains(&"/World/Group/Pump_Overridden"));
    for occ in &strong_result.impacted_occurrences {
        assert!(occ.effective_material_changed);
    }
}

#[test]
fn uncertain_dependency_edges_and_unresolved_collisions_stay_out_of_verified_impacts() {
    let colliding_key = eng_key(EngineeringRole::Instance, "COLLIDING-01");

    let build_scene = |seed: u8, mat_val: f64, source_val: i64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");

        // Modified shared material.
        b.add_prim(ROOT_LAYER, "/World/Looks/Steel", Some("Material"));
        b.add_prim(ROOT_LAYER, "/World/Looks/Steel/Shader", Some("Shader"));
        b.add_attr(
            ROOT_LAYER,
            "/World/Looks/Steel/Shader",
            "inputs:metallic",
            field("inputs:metallic", Some(CanonicalValue::Real(mat_val))),
        );

        // Occurrence connected only via an Uncertain MaterialBinding edge.
        let uncertain_spec = b.add_prim(ROOT_LAYER, "/World/UncertainPump", Some("Xform"));
        let uncertain_key = b.add_instance(
            "UNCERTAIN-PUMP",
            ROOT_LAYER,
            "/World/UncertainPump",
            None,
            None,
            vec![uncertain_spec],
        );
        let uncertain_occ = b.add_occurrence(
            occ_key(vec![], "/World/UncertainPump"),
            "/World/UncertainPump",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: uncertain_key.clone(),
            },
            Some(uncertain_key),
            None,
            transform_at(0, 0, 0, 90),
            None,
        );
        b.add_edge(
            DependencyNodeRef::PhysicalOccurrence { key: uncertain_occ },
            DependencyNodeRef::StagePrim {
                prim_path: "/World/Looks/Steel".to_owned(),
            },
            DependencyEdgeKind::MaterialBinding {
                purpose: None,
                strength: None,
                order_index: 0,
            },
            EdgeProvenance::Uncertain {
                reason: "material binding resolved through unverified dynamic collection"
                    .to_owned(),
            },
        );

        // Directly modified instance with an unresolved outgoing relationship edge.
        let src_prim = b.add_prim(ROOT_LAYER, "/World/SourcePump", Some("Xform"));
        let src_attr = b.add_attr(
            ROOT_LAYER,
            "/World/SourcePump",
            "revit:status",
            field("revit:status", Some(CanonicalValue::Integer(source_val))),
        );
        let src_key = b.add_instance(
            "SOURCE-PUMP",
            ROOT_LAYER,
            "/World/SourcePump",
            None,
            None,
            vec![src_prim, src_attr],
        );
        let src_occ = b.add_occurrence(
            occ_key(vec![], "/World/SourcePump"),
            "/World/SourcePump",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: src_key.clone(),
            },
            Some(src_key),
            None,
            transform_at(1000, 0, 0, 91),
            None,
        );
        b.add_edge(
            DependencyNodeRef::PhysicalOccurrence { key: src_occ },
            DependencyNodeRef::StagePrim {
                prim_path: "/World/MissingTarget".to_owned(),
            },
            DependencyEdgeKind::Relationship {
                name: "connectedTo".to_owned(),
                order_index: 0,
            },
            EdgeProvenance::Uncertain {
                reason: "relationship target '/World/MissingTarget' does not resolve".to_owned(),
            },
        );

        // Occurrence with UnresolvedCollision binding.
        b.add_prim(ROOT_LAYER, "/World/CollidingPump", Some("Xform"));
        b.add_occurrence(
            occ_key(vec![], "/World/CollidingPump"),
            "/World/CollidingPump",
            OccurrenceEngineeringBinding::UnresolvedCollision {
                conflicting_key: colliding_key.clone(),
                reason: "duplicate engineering identity across two prims".to_owned(),
            },
            None,
            None,
            transform_at(2000, 0, 0, 92),
            None,
        );

        b.build()
    };

    let baseline = build_scene(1, 0.2, 1);
    let target = build_scene(2, 0.9, 2);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    let verified_paths: Vec<&str> = result
        .impacted_occurrences
        .iter()
        .map(|occ| occ.prim_path.as_str())
        .collect();
    assert!(verified_paths.contains(&"/World/SourcePump"));
    assert!(!verified_paths.contains(&"/World/UncertainPump"));
    assert!(!verified_paths.contains(&"/World/CollidingPump"));

    assert_eq!(
        result.summary.uncertain_impact_count,
        result.uncertain_impacts.len()
    );
    assert!(result.uncertain_impacts.iter().any(|rec| {
        rec.prim_path == "/World/UncertainPump"
            && matches!(
                rec.reason,
                UncertainImpactReason::UncertainDependencyEdge { .. }
            )
    }));
    assert!(result.uncertain_impacts.iter().any(|rec| {
        rec.prim_path == "/World/SourcePump"
            && matches!(
                rec.reason,
                UncertainImpactReason::UncertainDependencyEdge { .. }
            )
    }));
    assert!(result.uncertain_impacts.iter().any(|rec| {
        rec.prim_path == "/World/CollidingPump"
            && matches!(
                &rec.reason,
                UncertainImpactReason::UnresolvedIdentityCollision { conflicting_key: key, .. }
                    if key == &colliding_key
            )
    }));
}

#[test]
fn identical_geometry_edits_without_type_proof_emit_unknown_type_origin_without_guessing_type() {
    let build_scene = |seed: u8, height: f64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        let points = vec![
            0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, height, 0.0, 1.0, height,
        ];

        for (id, root_path, tx) in [
            ("UNIT-A", "/World/Unit_A", 0_i64),
            ("UNIT-B", "/World/Unit_B", 3000_i64),
        ] {
            let mesh_path = format!("{root_path}/Body");
            let root_spec = b.add_prim(ROOT_LAYER, root_path, Some("Xform"));
            let mesh_spec = b.add_prim(ROOT_LAYER, &mesh_path, Some("Mesh"));
            let pts_spec = b.add_attr(
                ROOT_LAYER,
                &mesh_path,
                "points",
                typed_field(
                    "points",
                    "point3f[]",
                    CanonicalValue::NumberArray(points.clone()),
                ),
            );
            let cnt_spec = b.add_attr(
                ROOT_LAYER,
                &mesh_path,
                "faceVertexCounts",
                typed_field(
                    "faceVertexCounts",
                    "int[]",
                    CanonicalValue::NumberArray(vec![4.0]),
                ),
            );
            let idx_spec = b.add_attr(
                ROOT_LAYER,
                &mesh_path,
                "faceVertexIndices",
                typed_field(
                    "faceVertexIndices",
                    "int[]",
                    CanonicalValue::NumberArray(vec![0.0, 1.0, 2.0, 3.0]),
                ),
            );
            let inst_key = b.add_instance(
                id,
                ROOT_LAYER,
                root_path,
                Some(id),
                None,
                vec![root_spec, mesh_spec, pts_spec, cnt_spec, idx_spec],
            );
            let root_occ = b.add_occurrence(
                occ_key(vec![], root_path),
                root_path,
                OccurrenceEngineeringBinding::VerifiedInstance {
                    key: inst_key.clone(),
                },
                Some(inst_key.clone()),
                None,
                transform_at(tx, 0, 0, 95),
                None,
            );
            let mesh_occ = b.add_occurrence(
                occ_key(vec![], &mesh_path),
                &mesh_path,
                OccurrenceEngineeringBinding::GenericTechnical,
                Some(inst_key),
                None,
                transform_at(tx, 0, 0, 95),
                Some(sample_geometry(seed)),
            );
            b.add_parent_child(&root_occ, &mesh_occ);
        }
        b.build()
    };

    let baseline = build_scene(1, 1.0);
    let target = build_scene(2, 2.0);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.modified, 2);
    assert_eq!(result.summary.types.modified, 0);
    assert!(result.engineering_types.is_empty());

    let unit_a_key = eng_key(EngineeringRole::Instance, "UNIT-A");
    let unit_b_key = eng_key(EngineeringRole::Instance, "UNIT-B");
    assert!(result.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::UnattributedSharedGeometryChange { instance_keys, .. }
            if instance_keys == &vec![unit_a_key.clone(), unit_b_key.clone()]
    )));

    let unknown_origin_paths: Vec<&str> = result
        .uncertain_impacts
        .iter()
        .filter(|rec| matches!(rec.reason, UncertainImpactReason::UnknownTypeOrigin { .. }))
        .map(|rec| rec.prim_path.as_str())
        .collect();
    assert_eq!(unknown_origin_paths, vec!["/World/Unit_A", "/World/Unit_B"]);
}

#[test]
fn equivalent_retriangulation_and_sibling_reorder_produce_zero_impacted_occurrences() {
    let build_scene = |seed: u8, indices: Vec<f64>, sibling_order: Vec<&str>| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        b.add_prim(ROOT_LAYER, "/World", Some("Xform"));
        b.set_prim_children(ROOT_LAYER, "/World", sibling_order);

        let panel_spec = b.add_prim(ROOT_LAYER, "/World/Panel", Some("Xform"));
        let face_spec = b.add_prim(ROOT_LAYER, "/World/Panel/Face", Some("Mesh"));
        let pts_spec = b.add_attr(
            ROOT_LAYER,
            "/World/Panel/Face",
            "points",
            typed_field(
                "points",
                "point3f[]",
                CanonicalValue::NumberArray(vec![
                    0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0,
                ]),
            ),
        );
        let counts_spec = b.add_attr(
            ROOT_LAYER,
            "/World/Panel/Face",
            "faceVertexCounts",
            typed_field(
                "faceVertexCounts",
                "int[]",
                CanonicalValue::NumberArray(vec![3.0, 3.0]),
            ),
        );
        let indices_spec = b.add_attr(
            ROOT_LAYER,
            "/World/Panel/Face",
            "faceVertexIndices",
            typed_field(
                "faceVertexIndices",
                "int[]",
                CanonicalValue::NumberArray(indices),
            ),
        );
        let panel_key = b.add_instance(
            "PANEL-01",
            ROOT_LAYER,
            "/World/Panel",
            Some("Flat Panel"),
            None,
            vec![panel_spec, face_spec, pts_spec, counts_spec, indices_spec],
        );

        let aux_spec = b.add_prim(ROOT_LAYER, "/World/Aux", Some("Xform"));
        let aux_key = b.add_instance(
            "AUX-01",
            ROOT_LAYER,
            "/World/Aux",
            None,
            None,
            vec![aux_spec],
        );

        let panel_occ = b.add_occurrence(
            occ_key(vec![], "/World/Panel"),
            "/World/Panel",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: panel_key.clone(),
            },
            Some(panel_key.clone()),
            None,
            transform_at(0, 0, 0, 100),
            None,
        );
        let face_occ = b.add_occurrence(
            occ_key(vec![], "/World/Panel/Face"),
            "/World/Panel/Face",
            OccurrenceEngineeringBinding::GenericTechnical,
            Some(panel_key),
            None,
            transform_at(0, 0, 0, 100),
            Some(sample_geometry(101)),
        );
        b.add_parent_child(&panel_occ, &face_occ);

        b.add_occurrence(
            occ_key(vec![], "/World/Aux"),
            "/World/Aux",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: aux_key.clone(),
            },
            Some(aux_key),
            None,
            transform_at(2000, 0, 0, 102),
            None,
        );
        b.build()
    };

    let baseline = build_scene(1, vec![0.0, 1.0, 2.0, 0.0, 2.0, 3.0], vec!["Panel", "Aux"]);
    let target = build_scene(2, vec![0.0, 1.0, 3.0, 1.0, 2.0, 3.0], vec!["Aux", "Panel"]);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.modified, 0);
    assert!(result.impacted_occurrences.is_empty());
    assert_eq!(result.summary.impacted_occurrence_count, 0);
    assert_eq!(result.summary.direct_impacted_occurrence_count, 0);
    assert_eq!(result.summary.indirect_impacted_occurrence_count, 0);
    assert!(result.uncertain_impacts.is_empty());
}

#[test]
fn stage_unit_context_change_impacts_affected_occurrences() {
    let build_scene =
        |seed: u8, up_axis: &str, meters_per_unit: f64, tx_mm: i64, xform_seed: u8| {
            let mut b = IndexBuilder::new(seed, seed, "rev");
            b.index.stage_units.up_axis = up_axis.to_owned();
            b.index.stage_units.meters_per_unit = meters_per_unit;

            let pump_spec = b.add_prim(ROOT_LAYER, "/World/Pump", Some("Xform"));
            let pump_key = b.add_instance(
                "PUMP-UNIT",
                ROOT_LAYER,
                "/World/Pump",
                None,
                None,
                vec![pump_spec],
            );
            b.add_occurrence(
                occ_key(vec![], "/World/Pump"),
                "/World/Pump",
                OccurrenceEngineeringBinding::VerifiedInstance {
                    key: pump_key.clone(),
                },
                Some(pump_key),
                None,
                transform_at(tx_mm, 0, 0, xform_seed),
                None,
            );
            b.build()
        };

    let baseline = build_scene(1, "Z", 1.0, 1000, 110);
    let target = build_scene(2, "Y", 1.0, 1000, 110);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.stage_and_layers.modified, 1);
    assert_eq!(result.impacted_occurrences.len(), 1);
    assert!(result.impacted_occurrences[0].causes.iter().any(|cause| {
        matches!(
            &cause.kind,
            ImpactCauseKind::StageUnitContextChange { field_name }
                if field_name == "upAxis" && !cause.is_direct && cause.hop_depth == 1
        )
    }));
}

#[test]
fn shared_type_equivalent_geometry_emits_zero_false_impacts_while_mixed_and_uncertain_separate() {
    let type_key = eng_key(EngineeringRole::Type, "PANEL-TYPE-SHARED");

    let build_scene =
        |seed: u8, counts: Vec<f64>, indices: Vec<f64>, fire_rating: &str, subdiv: Option<&str>| {
            let mut b = IndexBuilder::new(seed, seed, "rev");

            let type_root = b.add_prim(ROOT_LAYER, "/Types/PanelType", Some("Xform"));
            let type_prop = b.add_attr(
                ROOT_LAYER,
                "/Types/PanelType",
                "customProperties:fireRating",
                field(
                    "customProperties:fireRating",
                    Some(CanonicalValue::Text(fire_rating.to_owned())),
                ),
            );
            let mesh_prim = b.add_prim(ROOT_LAYER, "/Types/PanelType/Body", Some("Mesh"));
            let pts_attr = b.add_attr(
                ROOT_LAYER,
                "/Types/PanelType/Body",
                "points",
                typed_field(
                    "points",
                    "point3f[]",
                    CanonicalValue::NumberArray(vec![
                        0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 0.0, 0.0, 1.0, 0.0,
                    ]),
                ),
            );
            let cnt_attr = b.add_attr(
                ROOT_LAYER,
                "/Types/PanelType/Body",
                "faceVertexCounts",
                typed_field(
                    "faceVertexCounts",
                    "int[]",
                    CanonicalValue::NumberArray(counts),
                ),
            );
            let idx_attr = b.add_attr(
                ROOT_LAYER,
                "/Types/PanelType/Body",
                "faceVertexIndices",
                typed_field(
                    "faceVertexIndices",
                    "int[]",
                    CanonicalValue::NumberArray(indices),
                ),
            );
            let mut type_specs = vec![
                type_root, type_prop, mesh_prim, pts_attr, cnt_attr, idx_attr,
            ];
            if let Some(scheme) = subdiv {
                type_specs.push(b.add_attr(
                    ROOT_LAYER,
                    "/Types/PanelType/Body",
                    "subdivisionScheme",
                    field(
                        "subdivisionScheme",
                        Some(CanonicalValue::Text(scheme.to_owned())),
                    ),
                ));
            }

            let mut inst_keys = Vec::new();
            for i in 0..3 {
                let prim = format!("/World/Panel_{i}");
                let spec = b.add_prim(ROOT_LAYER, &prim, Some("Xform"));
                let inst_key = b.add_instance(
                    &format!("PANEL-{i}"),
                    ROOT_LAYER,
                    &prim,
                    None,
                    Some(type_key.clone()),
                    vec![spec],
                );
                b.add_occurrence(
                    occ_key(vec![], &prim),
                    &prim,
                    OccurrenceEngineeringBinding::VerifiedInstance {
                        key: inst_key.clone(),
                    },
                    Some(inst_key.clone()),
                    Some(type_key.clone()),
                    transform_at(i * 1000, 0, 0, 120),
                    None,
                );
                inst_keys.push(inst_key);
            }

            b.add_type(
                "PANEL-TYPE-SHARED",
                ROOT_LAYER,
                "/Types/PanelType",
                Some("Panel Type"),
                type_specs,
                inst_keys,
            );
            b.build()
        };

    // 1. Equivalent re-triangulation on shared type -> 0 modified types, 0 impacts.
    let base = build_scene(1, vec![4.0], vec![0.0, 1.0, 2.0, 3.0], "60m", None);
    let retri = build_scene(
        2,
        vec![3.0, 3.0],
        vec![0.0, 1.0, 2.0, 0.0, 2.0, 3.0],
        "60m",
        None,
    );
    let res_equiv = compare_derived_indices(&base, &retri, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(res_equiv.summary.geometry_proven_equivalent_count, 1);
    assert_eq!(res_equiv.summary.types.modified, 0);
    assert!(res_equiv.impacted_occurrences.is_empty());
    assert!(res_equiv.uncertain_impacts.is_empty());

    // 2. Equivalent re-triangulation + changed type property -> 3 SharedTypeChange impacts.
    let mixed = build_scene(
        3,
        vec![3.0, 3.0],
        vec![0.0, 1.0, 2.0, 0.0, 2.0, 3.0],
        "90m",
        None,
    );
    let res_mixed = compare_derived_indices(&base, &mixed, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(res_mixed.summary.types.modified, 1);
    assert_eq!(res_mixed.impacted_occurrences.len(), 3);
    assert!(res_mixed.impacted_occurrences.iter().all(|occ| {
        occ.causes
            .iter()
            .any(|c| matches!(c.kind, ImpactCauseKind::SharedTypeChange { .. }))
    }));

    // 3. Active catmullClark type mesh -> 0 verified impacts, all 3 referencing instances in uncertain_impacts.
    let base_cc = build_scene(
        4,
        vec![4.0],
        vec![0.0, 1.0, 2.0, 3.0],
        "60m",
        Some("catmullClark"),
    );
    let retri_cc = build_scene(
        5,
        vec![3.0, 3.0],
        vec![0.0, 1.0, 2.0, 0.0, 2.0, 3.0],
        "60m",
        Some("catmullClark"),
    );
    let res_cc = compare_derived_indices(&base_cc, &retri_cc, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(res_cc.summary.geometry_uncertain_count, 1);
    assert!(res_cc.impacted_occurrences.is_empty());
    let unc_paths: Vec<&str> = res_cc
        .uncertain_impacts
        .iter()
        .map(|rec| rec.prim_path.as_str())
        .collect();
    assert!(unc_paths.contains(&"/World/Panel_0"));
    assert!(unc_paths.contains(&"/World/Panel_1"));
    assert!(unc_paths.contains(&"/World/Panel_2"));
}

#[test]
fn meters_per_unit_change_normalizes_world_transforms_and_catches_origin_anchored_geometry() {
    let build_scene =
        |seed: u8, mpu: f64, tx_a_mm: i64, tx_b_mm: i64, mesh_b_scale: f64, mesh_c_scale: f64| {
            let mut b = IndexBuilder::new(seed, seed, "rev");
            b.index.stage_units.meters_per_unit = mpu;

            // Instance A: unrescaled translation (100 stage units in both cm and m -> 1 m -> 100 m).
            let spec_a = b.add_prim(ROOT_LAYER, "/World/UnrescaledXform", Some("Xform"));
            let key_a = b.add_instance(
                "INST-A",
                ROOT_LAYER,
                "/World/UnrescaledXform",
                None,
                None,
                vec![spec_a],
            );
            b.add_occurrence(
                occ_key(vec![], "/World/UnrescaledXform"),
                "/World/UnrescaledXform",
                OccurrenceEngineeringBinding::VerifiedInstance { key: key_a.clone() },
                Some(key_a),
                None,
                transform_at(tx_a_mm, 0, 0, 130),
                None,
            );

            // Instance B: properly rescaled translation (100 cm -> 1 m) AND rescaled mesh points.
            let spec_b = b.add_prim(ROOT_LAYER, "/World/RescaledUnit", Some("Mesh"));
            let pts_b = b.add_attr(
                ROOT_LAYER,
                "/World/RescaledUnit",
                "points",
                typed_field(
                    "points",
                    "point3f[]",
                    CanonicalValue::NumberArray(vec![
                        0.0,
                        0.0,
                        0.0,
                        mesh_b_scale,
                        0.0,
                        0.0,
                        0.0,
                        mesh_b_scale,
                        0.0,
                    ]),
                ),
            );
            let cnt_b = b.add_attr(
                ROOT_LAYER,
                "/World/RescaledUnit",
                "faceVertexCounts",
                typed_field(
                    "faceVertexCounts",
                    "int[]",
                    CanonicalValue::NumberArray(vec![3.0]),
                ),
            );
            let idx_b = b.add_attr(
                ROOT_LAYER,
                "/World/RescaledUnit",
                "faceVertexIndices",
                typed_field(
                    "faceVertexIndices",
                    "int[]",
                    CanonicalValue::NumberArray(vec![0.0, 1.0, 2.0]),
                ),
            );
            let key_b = b.add_instance(
                "INST-B",
                ROOT_LAYER,
                "/World/RescaledUnit",
                None,
                None,
                vec![spec_b, pts_b, cnt_b, idx_b],
            );
            b.add_occurrence(
                occ_key(vec![], "/World/RescaledUnit"),
                "/World/RescaledUnit",
                OccurrenceEngineeringBinding::VerifiedInstance { key: key_b.clone() },
                Some(key_b),
                None,
                transform_at(tx_b_mm, 0, 0, seed.wrapping_add(131)),
                None,
            );

            // Instance C: origin-anchored (0, 0, 0) unrescaled mesh (100 in cm -> 100 in m).
            let spec_c = b.add_prim(ROOT_LAYER, "/World/OriginMesh", Some("Mesh"));
            let pts_c = b.add_attr(
                ROOT_LAYER,
                "/World/OriginMesh",
                "points",
                typed_field(
                    "points",
                    "point3f[]",
                    CanonicalValue::NumberArray(vec![
                        0.0,
                        0.0,
                        0.0,
                        mesh_c_scale,
                        0.0,
                        0.0,
                        0.0,
                        mesh_c_scale,
                        0.0,
                    ]),
                ),
            );
            let cnt_c = b.add_attr(
                ROOT_LAYER,
                "/World/OriginMesh",
                "faceVertexCounts",
                typed_field(
                    "faceVertexCounts",
                    "int[]",
                    CanonicalValue::NumberArray(vec![3.0]),
                ),
            );
            let idx_c = b.add_attr(
                ROOT_LAYER,
                "/World/OriginMesh",
                "faceVertexIndices",
                typed_field(
                    "faceVertexIndices",
                    "int[]",
                    CanonicalValue::NumberArray(vec![0.0, 1.0, 2.0]),
                ),
            );
            let key_c = b.add_instance(
                "INST-C",
                ROOT_LAYER,
                "/World/OriginMesh",
                None,
                None,
                vec![spec_c, pts_c, cnt_c, idx_c],
            );
            b.add_occurrence(
                occ_key(vec![], "/World/OriginMesh"),
                "/World/OriginMesh",
                OccurrenceEngineeringBinding::VerifiedInstance { key: key_c.clone() },
                Some(key_c),
                None,
                transform_at(0, 0, 0, 132),
                None,
            );

            b.build()
        };

    let baseline = build_scene(1, 0.01, 100_000, 100_000, 100.0, 100.0);
    let target = build_scene(2, 1.0, 100_000, 1_000, 1.0, 100.0);
    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    let by_path: BTreeMap<&str, &ImpactedOccurrence> = result
        .impacted_occurrences
        .iter()
        .map(|occ| (occ.prim_path.as_str(), occ))
        .collect();

    // A: unrescaled translation -> impacted with StageUnitContextChange + effective_world_transform_changed.
    let occ_a = by_path
        .get("/World/UnrescaledXform")
        .expect("unrescaled occurrence must be impacted");
    assert!(occ_a.effective_world_transform_changed);
    assert!(occ_a.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::StageUnitContextChange { field_name } if field_name == "metersPerUnit"
    )));

    // B: properly rescaled translation and mesh -> zero false impact.
    assert!(
        !by_path.contains_key("/World/RescaledUnit"),
        "properly rescaled occurrence must produce zero false StageUnitContextChange impacts"
    );

    // C: origin-anchored unrescaled mesh -> impacted with StageUnitContextChange + DirectInstanceChange.
    let occ_c = by_path
        .get("/World/OriginMesh")
        .expect("origin-anchored unrescaled geometry must be impacted");
    assert!(!occ_c.effective_world_transform_changed);
    assert!(occ_c.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::StageUnitContextChange { field_name } if field_name == "metersPerUnit"
    )));
    assert!(occ_c.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::DirectInstanceChange { categories, .. }
            if categories.contains(ChangeCategory::Geometry)
    )));
}

#[test]
fn uncertain_geometry_is_separated_from_verified_impacted_occurrences() {
    let build_scene = |seed: u8, counts: Vec<f64>, indices: Vec<f64>, mixed_tx: f64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");

        let add_subdiv_mesh =
            |builder: &mut IndexBuilder, path: &str, x_off: f64, face_indices: Vec<f64>| {
                vec![
                    builder.add_prim(ROOT_LAYER, path, Some("Mesh")),
                    builder.add_attr(
                        ROOT_LAYER,
                        path,
                        "subdivisionScheme",
                        field(
                            "subdivisionScheme",
                            Some(CanonicalValue::Text("catmullClark".to_owned())),
                        ),
                    ),
                    builder.add_attr(
                        ROOT_LAYER,
                        path,
                        "points",
                        typed_field(
                            "points",
                            "point3f[]",
                            CanonicalValue::NumberArray(vec![
                                x_off,
                                0.0,
                                0.0,
                                x_off + 1.0,
                                0.0,
                                0.0,
                                x_off + 1.0,
                                1.0,
                                0.0,
                                x_off,
                                1.0,
                                0.0,
                            ]),
                        ),
                    ),
                    builder.add_attr(
                        ROOT_LAYER,
                        path,
                        "faceVertexCounts",
                        typed_field(
                            "faceVertexCounts",
                            "int[]",
                            CanonicalValue::NumberArray(counts.clone()),
                        ),
                    ),
                    builder.add_attr(
                        ROOT_LAYER,
                        path,
                        "faceVertexIndices",
                        typed_field(
                            "faceVertexIndices",
                            "int[]",
                            CanonicalValue::NumberArray(face_indices),
                        ),
                    ),
                ]
            };

        // 1. Uncertain-only instance + downstream dependent via Relationship.
        let unc_specs = add_subdiv_mesh(&mut b, "/World/UncertainOnly", 0.0, indices.clone());
        let unc_key = b.add_instance(
            "UNC-ONLY",
            ROOT_LAYER,
            "/World/UncertainOnly",
            None,
            None,
            unc_specs,
        );
        let unc_occ = b.add_occurrence(
            occ_key(vec![], "/World/UncertainOnly"),
            "/World/UncertainOnly",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: unc_key.clone(),
            },
            Some(unc_key),
            None,
            transform_at(0, 0, 0, 140),
            None,
        );

        let dep_spec = b.add_prim(ROOT_LAYER, "/World/UncertainDependent", Some("Xform"));
        let dep_key = b.add_instance(
            "UNC-DEP",
            ROOT_LAYER,
            "/World/UncertainDependent",
            None,
            None,
            vec![dep_spec],
        );
        let dep_occ = b.add_occurrence(
            occ_key(vec![], "/World/UncertainDependent"),
            "/World/UncertainDependent",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: dep_key.clone(),
            },
            Some(dep_key),
            None,
            transform_at(1000, 0, 0, 141),
            None,
        );
        b.add_edge(
            DependencyNodeRef::PhysicalOccurrence { key: dep_occ },
            DependencyNodeRef::PhysicalOccurrence { key: unc_occ },
            DependencyEdgeKind::Relationship {
                name: "dependsOn".to_owned(),
                order_index: 0,
            },
            EdgeProvenance::Composed {
                stage_path: "/World/UncertainDependent".to_owned(),
            },
        );

        // 2. Mixed verified Transform + uncertain catmullClark geometry instance (distinct diagonal).
        let mixed_indices = if indices.len() == 6 {
            vec![0.0, 1.0, 3.0, 1.0, 2.0, 3.0]
        } else {
            indices.clone()
        };
        let mut mixed_specs = add_subdiv_mesh(&mut b, "/World/MixedEntity", 10.0, mixed_indices);
        mixed_specs.push(b.add_attr(
            ROOT_LAYER,
            "/World/MixedEntity",
            "xformOp:translate",
            field(
                "xformOp:translate",
                Some(CanonicalValue::NumberArray(vec![mixed_tx, 0.0, 0.0])),
            ),
        ));
        let mixed_key = b.add_instance(
            "MIXED-1",
            ROOT_LAYER,
            "/World/MixedEntity",
            None,
            None,
            mixed_specs,
        );
        b.add_occurrence(
            occ_key(vec![], "/World/MixedEntity"),
            "/World/MixedEntity",
            OccurrenceEngineeringBinding::VerifiedInstance {
                key: mixed_key.clone(),
            },
            Some(mixed_key),
            None,
            transform_at((mixed_tx * 1000.0) as i64, 0, 0, seed.wrapping_add(142)),
            None,
        );

        // 3. Uncertain-only generic Mesh prim.
        let _ = add_subdiv_mesh(&mut b, "/World/GenericUncertain", 20.0, indices.clone());
        b.add_occurrence(
            occ_key(vec![], "/World/GenericUncertain"),
            "/World/GenericUncertain",
            OccurrenceEngineeringBinding::GenericTechnical,
            None,
            None,
            transform_at(5000, 0, 0, 143),
            Some(sample_geometry(143)),
        );

        b.build()
    };

    let baseline = build_scene(1, vec![4.0], vec![0.0, 1.0, 2.0, 3.0], 0.0);
    let target = build_scene(2, vec![3.0, 3.0], vec![0.0, 1.0, 2.0, 0.0, 2.0, 3.0], 3.0);

    // ProgressiveEquivalence: ONLY MixedEntity enters verified impacted_occurrences (Transform only).
    let prog = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("progressive comparison succeeds");
    assert_eq!(prog.impacted_occurrences.len(), 1);
    let mixed = &prog.impacted_occurrences[0];
    assert_eq!(mixed.prim_path, "/World/MixedEntity");
    assert!(mixed.causes.iter().any(|c| matches!(
        &c.kind,
        ImpactCauseKind::DirectInstanceChange { categories, .. }
            if *categories == ChangeCategorySet::from_category(ChangeCategory::Transform)
    )));

    let unc_paths: Vec<&str> = prog
        .uncertain_impacts
        .iter()
        .map(|rec| rec.prim_path.as_str())
        .collect();
    assert!(unc_paths.contains(&"/World/UncertainOnly"));
    assert!(unc_paths.contains(&"/World/UncertainDependent"));
    assert!(unc_paths.contains(&"/World/MixedEntity"));
    assert!(unc_paths.contains(&"/World/GenericUncertain"));

    // ExactSignatureOnly: no uncertain geometry evaluations -> all 4 occurrences verified.
    let mut exact_cfg = TypedDiffConfig::default();
    exact_cfg.geometry.mode = GeometryComparisonMode::ExactSignatureOnly;
    let exact = compare_derived_indices(&baseline, &target, &exact_cfg)
        .expect("exact-only comparison succeeds");
    assert!(exact.uncertain_impacts.is_empty());
    assert_eq!(exact.impacted_occurrences.len(), 4);
}
