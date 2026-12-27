use std::collections::BTreeMap;

use usd_diff::{ComparisonError, TypedDiffConfig, compare_derived_indices};
use usd_model::{
    Bounds3, CanonicalValue, ChangeCategory, ChangePresence, ComparisonDiagnostic, ComparisonSide,
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, DerivedSemanticIndex,
    EngineeringEntityKey, EngineeringIdentityProvenance, EngineeringRecord, EngineeringRole,
    EngineeringTypeRecord, ExtractionDiagnostic, GeometrySignature, HashDigest,
    MeasurementMetadata, OccurrenceEngineeringBinding, PhysicalOccurrenceKey,
    PhysicalOccurrenceRecord, QuantizedPoint3, SemanticIndexProvenance, SourceDocumentScope,
    StageUnitContext, TechnicalChangeKind, TechnicalScopeKind, TechnicalSpecKey, TechnicalSpecKind,
    TechnicalSpecRecord, TemporalQualifier, TimedValueSample, TransformSignature,
    TypeAttributionStatus, TypedAuthoredField,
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

fn custom_field(name: &str, value: CanonicalValue) -> TypedAuthoredField {
    let mut f = field(name, Some(value));
    f.is_custom = true;
    f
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

    fn add_rel(
        &mut self,
        layer: &str,
        prim_path: &str,
        rel_name: &str,
        targets: Vec<&str>,
    ) -> TechnicalSpecKey {
        let path = format!("{prim_path}.{rel_name}");
        let key = spec_key(layer, &path, TechnicalSpecKind::Relationship);
        let mut authored = field(rel_name, None);
        authored.ordered_targets = targets.into_iter().map(str::to_owned).collect();
        let mut fields = BTreeMap::new();
        fields.insert(rel_name.to_owned(), authored);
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
                signature: digest(4),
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
        owned_specs: Vec<TechnicalSpecKey>,
    ) -> EngineeringEntityKey {
        let key = eng_key(EngineeringRole::Instance, id);
        self.index.engineering_entities.insert(
            key.clone(),
            EngineeringRecord {
                key: key.clone(),
                display_name: display_name.map(str::to_owned),
                provenance: EngineeringIdentityProvenance::AuthoredNemetonCustomData {
                    layer_id: layer.to_owned(),
                    prim_path: prim_path.to_owned(),
                },
                type_key: None,
                type_attribution: TypeAttributionStatus::Unknown {
                    reason: "unassigned".to_owned(),
                },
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
                instance_keys,
                owned_technical_specs: owned_specs,
                signature: digest(6),
            },
        );
        key
    }

    fn build(self) -> DerivedSemanticIndex {
        self.index
    }
}

#[test]
fn assembly_creation_and_deletion_preserve_all_technical_changes_and_unit_counts() {
    let base = IndexBuilder::new(1, 1, "rev-1").build();
    let mut created_builder = IndexBuilder::new(2, 2, "rev-2");
    for idx in 0..10 {
        let prim_path = format!("/World/Asm/Part_{idx:02}");
        let prim = created_builder.add_prim(ROOT_LAYER, &prim_path, Some("Xform"));
        let xform = created_builder.add_attr(
            ROOT_LAYER,
            &prim_path,
            "xformOp:translate",
            field(
                "xformOp:translate",
                Some(CanonicalValue::NumberArray(vec![idx as f64, 0.0, 0.0])),
            ),
        );
        created_builder.add_instance(
            &format!("PART-{idx:02}"),
            ROOT_LAYER,
            &prim_path,
            Some(&format!("Part {idx}")),
            vec![prim, xform],
        );
    }
    let created_target = created_builder.build();

    let created_result =
        compare_derived_indices(&base, &created_target, &TypedDiffConfig::default())
            .expect("comparison succeeds");

    assert!(!created_result.fast_path_unchanged);
    assert_eq!(created_result.summary.instances.created, 10);
    assert_eq!(created_result.summary.instances.deleted, 0);
    assert_eq!(created_result.summary.instances.modified, 0);
    assert_eq!(created_result.summary.technical_change_count, 20);
    assert_eq!(created_result.engineering_instances.len(), 10);
    for inst in &created_result.engineering_instances {
        assert_eq!(inst.presence, ChangePresence::Created);
        assert!(inst.categories.is_empty());
        assert_eq!(inst.technical_change_ids.len(), 2);
    }

    // Delete 1 instance owning 5 child meshes -> 1 deleted instance, all technical specs retained.
    let mut del_base = IndexBuilder::new(3, 3, "rev-3");
    let root = del_base.add_prim(ROOT_LAYER, "/World/Unit", Some("Xform"));
    let mut owned = vec![root];
    for m in 0..5 {
        let mesh_path = format!("/World/Unit/Mesh_{m}");
        owned.push(del_base.add_prim(ROOT_LAYER, &mesh_path, Some("Mesh")));
        owned.push(del_base.add_attr(
            ROOT_LAYER,
            &mesh_path,
            "points",
            field("points", Some(CanonicalValue::NumberArray(vec![0.0; 9]))),
        ));
    }
    del_base.add_instance("UNIT-1", ROOT_LAYER, "/World/Unit", Some("Unit 1"), owned);
    let del_target = IndexBuilder::new(4, 4, "rev-4").build();

    let del_result =
        compare_derived_indices(&del_base.build(), &del_target, &TypedDiffConfig::default())
            .expect("comparison succeeds");

    assert_eq!(del_result.summary.instances.deleted, 1);
    assert_eq!(del_result.summary.technical_change_count, 11);
    let unit = &del_result.engineering_instances[0];
    assert_eq!(unit.presence, ChangePresence::Deleted);
    assert!(unit.categories.is_empty());
    assert_eq!(unit.technical_change_ids.len(), 11);
}

#[test]
fn multi_category_instance_edit_counts_once_and_non_additively_per_category() {
    let build_pump = |seed: u8, tx: f64, prop_val: i64, mesh_z: f64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        let root = b.add_prim(ROOT_LAYER, "/World/Pump", Some("Xform"));
        let mut owned = vec![root];
        owned.push(b.add_attr(
            ROOT_LAYER,
            "/World/Pump",
            "xformOp:translate",
            field(
                "xformOp:translate",
                Some(CanonicalValue::NumberArray(vec![tx, 0.0, 0.0])),
            ),
        ));
        for p in 0..10 {
            let name = format!("revit:param_{p}");
            owned.push(b.add_attr(
                ROOT_LAYER,
                "/World/Pump",
                &name,
                custom_field(&name, CanonicalValue::Integer(prop_val + p)),
            ));
        }
        for m in 0..5 {
            let mesh_path = format!("/World/Pump/Body_{m}");
            owned.push(b.add_prim(ROOT_LAYER, &mesh_path, Some("Mesh")));
            owned.push(b.add_attr(
                ROOT_LAYER,
                &mesh_path,
                "points",
                field(
                    "points",
                    Some(CanonicalValue::NumberArray(vec![0.0, 0.0, mesh_z])),
                ),
            ));
        }
        b.add_instance("PUMP-1", ROOT_LAYER, "/World/Pump", Some("Pump"), owned);
        b.build()
    };

    let base = build_pump(1, 0.0, 100, 1.0);
    let target = build_pump(2, 5.0, 200, 2.5);
    let result = compare_derived_indices(&base, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.modified, 1);
    assert_eq!(result.summary.instances.created, 0);
    assert_eq!(result.summary.instances.deleted, 0);
    assert_eq!(result.summary.instance_categories.transform, 1);
    assert_eq!(result.summary.instance_categories.properties, 1);
    assert_eq!(result.summary.instance_categories.geometry, 1);
    assert_eq!(result.summary.technical_change_count, 16);

    let pump = &result.engineering_instances[0];
    assert_eq!(pump.presence, ChangePresence::Modified);
    assert_eq!(pump.categories.len(), 3);
    assert!(pump.categories.contains(ChangeCategory::Transform));
    assert!(pump.categories.contains(ChangeCategory::Properties));
    assert!(pump.categories.contains(ChangeCategory::Geometry));
    assert_eq!(pump.technical_change_ids.len(), 16);
    assert_eq!(pump.metadata_changes.len(), 10);
}

#[test]
fn verified_id_rename_pairs_subtrees_and_generic_rename_never_auto_matches() {
    let build_moved = |seed: u8, path: &str, tx: f64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        let root = b.add_prim(ROOT_LAYER, path, Some("Xform"));
        let xform = b.add_attr(
            ROOT_LAYER,
            path,
            "xformOp:translate",
            field(
                "xformOp:translate",
                Some(CanonicalValue::NumberArray(vec![tx, 0.0, 0.0])),
            ),
        );
        let mesh_path = format!("{path}/Body");
        let mesh = b.add_prim(ROOT_LAYER, &mesh_path, Some("Mesh"));
        let pts = b.add_attr(
            ROOT_LAYER,
            &mesh_path,
            "points",
            field("points", Some(CanonicalValue::NumberArray(vec![0.0; 9]))),
        );
        b.add_instance(
            "PUMP-42",
            ROOT_LAYER,
            path,
            Some("Pump 42"),
            vec![root, xform, mesh, pts],
        );
        b.build()
    };

    // Pure rename/reparent -> ONLY Hierarchy (no spurious Geometry/Transform).
    let pure_res = compare_derived_indices(
        &build_moved(1, "/World/ZoneA/Pump", 1.0),
        &build_moved(2, "/World/ZoneB/PumpRenamed", 1.0),
        &TypedDiffConfig::default(),
    )
    .expect("pure rename comparison succeeds");

    assert_eq!(pure_res.summary.instances.modified, 1);
    assert_eq!(pure_res.summary.instances.created, 0);
    assert_eq!(pure_res.summary.instances.deleted, 0);
    assert_eq!(pure_res.summary.instance_categories.hierarchy, 1);
    assert_eq!(pure_res.summary.instance_categories.transform, 0);
    assert_eq!(pure_res.summary.instance_categories.geometry, 0);
    let pump = &pure_res.engineering_instances[0];
    assert_eq!(pump.old_prim_path.as_deref(), Some("/World/ZoneA/Pump"));
    assert_eq!(
        pump.new_prim_path.as_deref(),
        Some("/World/ZoneB/PumpRenamed")
    );
    assert_eq!(pump.categories.len(), 1);
    assert!(pump.categories.contains(ChangeCategory::Hierarchy));

    // Rename + simultaneous transform edit -> Hierarchy | Transform, NOT create/delete.
    let move_and_edit = compare_derived_indices(
        &build_moved(1, "/World/ZoneA/Pump", 1.0),
        &build_moved(3, "/World/ZoneB/PumpRenamed", 9.0),
        &TypedDiffConfig::default(),
    )
    .expect("rename + transform comparison succeeds");

    let edited_pump = &move_and_edit.engineering_instances[0];
    assert_eq!(edited_pump.presence, ChangePresence::Modified);
    assert_eq!(edited_pump.categories.len(), 2);
    assert!(edited_pump.categories.contains(ChangeCategory::Hierarchy));
    assert!(edited_pump.categories.contains(ChangeCategory::Transform));
    assert!(!edited_pump.categories.contains(ChangeCategory::Geometry));

    // Generic prim without stable ID renamed -> Deleted + Created + diagnostic, NEVER Modified.
    let mut gen_base = IndexBuilder::new(4, 4, "rev-1");
    gen_base.add_prim(ROOT_LAYER, "/World/OldHelper", Some("Mesh"));
    gen_base.add_attr(
        ROOT_LAYER,
        "/World/OldHelper",
        "points",
        field(
            "points",
            Some(CanonicalValue::NumberArray(vec![1.0, 2.0, 3.0])),
        ),
    );
    let geom_sig = GeometrySignature {
        vertex_count: 3,
        index_count: 3,
        local_bounds: Bounds3 {
            min: [0.0; 3],
            max: [1.0; 3],
        },
        local_centroid: QuantizedPoint3([0, 0, 0]),
        topology_hash: digest(50),
        shape_hash: digest(51),
        render_blob: None,
    };
    let occ_key_old =
        PhysicalOccurrenceKey::try_new(Vec::new(), "/World/OldHelper", None).expect("occ key");
    gen_base.index.physical_occurrences.insert(
        occ_key_old.clone(),
        PhysicalOccurrenceRecord {
            key: occ_key_old,
            prim_path: "/World/OldHelper".to_owned(),
            binding: OccurrenceEngineeringBinding::GenericTechnical,
            owning_engineering_key: None,
            type_key: None,
            prototype_path: None,
            is_instance: false,
            is_instance_proxy: false,
            local_transform: TransformSignature {
                translation_mm: [0; 3],
                rotation_quantized: [0, 0, 0, 1_000_000],
                scale_quantized: [1_000_000; 3],
                hash: digest(52),
            },
            world_transform: TransformSignature {
                translation_mm: [0; 3],
                rotation_quantized: [0, 0, 0, 1_000_000],
                scale_quantized: [1_000_000; 3],
                hash: digest(52),
            },
            geometry: Some(geom_sig.clone()),
            runtime_occurrences: Vec::new(),
            signature: digest(53),
        },
    );

    let mut gen_target = IndexBuilder::new(5, 5, "rev-2");
    gen_target.add_prim(ROOT_LAYER, "/World/NewHelper", Some("Mesh"));
    gen_target.add_attr(
        ROOT_LAYER,
        "/World/NewHelper",
        "points",
        field(
            "points",
            Some(CanonicalValue::NumberArray(vec![1.0, 2.0, 3.0])),
        ),
    );
    let occ_key_new =
        PhysicalOccurrenceKey::try_new(Vec::new(), "/World/NewHelper", None).expect("occ key");
    gen_target.index.physical_occurrences.insert(
        occ_key_new.clone(),
        PhysicalOccurrenceRecord {
            key: occ_key_new,
            prim_path: "/World/NewHelper".to_owned(),
            binding: OccurrenceEngineeringBinding::GenericTechnical,
            owning_engineering_key: None,
            type_key: None,
            prototype_path: None,
            is_instance: false,
            is_instance_proxy: false,
            local_transform: TransformSignature {
                translation_mm: [0; 3],
                rotation_quantized: [0, 0, 0, 1_000_000],
                scale_quantized: [1_000_000; 3],
                hash: digest(52),
            },
            world_transform: TransformSignature {
                translation_mm: [0; 3],
                rotation_quantized: [0, 0, 0, 1_000_000],
                scale_quantized: [1_000_000; 3],
                hash: digest(52),
            },
            geometry: Some(geom_sig),
            runtime_occurrences: Vec::new(),
            signature: digest(54),
        },
    );

    let gen_res = compare_derived_indices(
        &gen_base.build(),
        &gen_target.build(),
        &TypedDiffConfig::default(),
    )
    .expect("generic rename comparison succeeds");

    assert_eq!(gen_res.summary.generic_technical.deleted, 1);
    assert_eq!(gen_res.summary.generic_technical.created, 1);
    assert_eq!(gen_res.summary.generic_technical.modified, 0);
    assert!(gen_res.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::GenericPathRenameNotAutoMatched {
            removed_prim_path,
            added_prim_path,
            ..
        } if removed_prim_path == "/World/OldHelper" && added_prim_path == "/World/NewHelper"
    )));
}

#[test]
fn all_thirteen_categories_and_non_multiplying_buckets_classify_accurately() {
    let build_scene = |modified: bool| {
        let mut b = IndexBuilder::new(
            if modified { 2 } else { 1 },
            if modified { 2 } else { 1 },
            "rev",
        );

        // Stage & layer metadata change (metersPerUnit + timing).
        if modified {
            b.index.stage_units.meters_per_unit = 0.01;
            b.index.stage_units.time_codes_per_second = Some(30.0);
        }

        // Shared material outside engineering ownership.
        b.add_prim(ROOT_LAYER, "/World/Looks/Steel", Some("Material"));
        b.add_prim(ROOT_LAYER, "/World/Looks/Steel/Preview", Some("Shader"));
        b.add_attr(
            ROOT_LAYER,
            "/World/Looks/Steel/Preview",
            "inputs:roughness",
            field(
                "inputs:roughness",
                Some(CanonicalValue::Real(if modified { 0.8 } else { 0.2 })),
            ),
        );

        // Unidentified parent group (moves independently without multiplying child instances).
        b.add_prim(ROOT_LAYER, "/World/Group", Some("Xform"));
        b.add_attr(
            ROOT_LAYER,
            "/World/Group",
            "xformOp:translate",
            field(
                "xformOp:translate",
                Some(CanonicalValue::NumberArray(if modified {
                    vec![10.0, 0.0, 0.0]
                } else {
                    vec![0.0, 0.0, 0.0]
                })),
            ),
        );

        // Shared engineering type edited once -> counts once in types, never multiplies instances.
        let type_prim = b.add_prim(ROOT_LAYER, "/Types/PumpType", Some("Xform"));
        let type_attr = b.add_attr(
            ROOT_LAYER,
            "/Types/PumpType",
            "custom:rating",
            custom_field(
                "custom:rating",
                CanonicalValue::Text(if modified { "B" } else { "A" }.to_owned()),
            ),
        );

        // Unchanged instance referencing shared type & material inside moved parent group.
        let inst_idle_prim = b.add_prim(ROOT_LAYER, "/World/Group/IdlePump", Some("Xform"));
        let inst_idle_key = b.add_instance(
            "IDLE-1",
            ROOT_LAYER,
            "/World/Group/IdlePump",
            Some("Idle Pump"),
            vec![inst_idle_prim],
        );

        let type_key = b.add_type(
            "TYPE-PUMP",
            ROOT_LAYER,
            "/Types/PumpType",
            Some("Pump Type"),
            vec![type_prim, type_attr],
            vec![inst_idle_key.clone()],
        );
        b.index
            .engineering_entities
            .get_mut(&inst_idle_key)
            .expect("idle instance")
            .type_key = Some(type_key);

        // Showcase instance exercising every remaining ChangeCategory.
        let p = "/World/Showcase";
        let showcase_prim = b.add_prim(ROOT_LAYER, p, Some("Mesh"));
        {
            let prim_rec = b
                .index
                .technical_specs
                .get_mut(&showcase_prim)
                .expect("prim spec");
            prim_rec.kind = Some(if modified { "assembly" } else { "component" }.to_owned());
            prim_rec.fields.insert(
                "references".to_owned(),
                field(
                    "references",
                    Some(CanonicalValue::Text(
                        if modified { "b.usd" } else { "a.usd" }.to_owned(),
                    )),
                ),
            );
            prim_rec.fields.insert(
                "primOrder".to_owned(),
                field(
                    "primOrder",
                    Some(CanonicalValue::TextArray(if modified {
                        vec!["B".to_owned(), "A".to_owned()]
                    } else {
                        vec!["A".to_owned(), "B".to_owned()]
                    })),
                ),
            );
            prim_rec.fields.insert(
                "instanceable".to_owned(),
                field("instanceable", Some(CanonicalValue::Bool(modified))),
            );
        }

        let mut owned = vec![showcase_prim];
        // Transform
        owned.push(b.add_attr(
            ROOT_LAYER,
            p,
            "xformOp:translate:offset",
            field(
                "xformOp:translate:offset",
                Some(CanonicalValue::NumberArray(vec![
                    if modified { 2.0 } else { 0.0 },
                    0.0,
                    0.0,
                ])),
            ),
        ));
        // Geometry
        owned.push(b.add_attr(
            ROOT_LAYER,
            p,
            "points",
            field(
                "points",
                Some(CanonicalValue::NumberArray(vec![
                    if modified {
                        1.0
                    } else {
                        0.0
                    };
                    3
                ])),
            ),
        ));
        // Type (verified metadata attribute)
        owned.push(b.add_attr(
            ROOT_LAYER,
            p,
            "revit:typeId",
            custom_field(
                "revit:typeId",
                CanonicalValue::Text(if modified { "T2" } else { "T1" }.to_owned()),
            ),
        ));
        // Properties
        owned.push(b.add_attr(
            ROOT_LAYER,
            p,
            "BIM:Mark",
            field(
                "BIM:Mark",
                Some(CanonicalValue::Text(
                    if modified { "M2" } else { "M1" }.to_owned(),
                )),
            ),
        ));
        // Appearance (normals & material:binding)
        owned.push(b.add_attr(
            ROOT_LAYER,
            p,
            "normals",
            field(
                "normals",
                Some(CanonicalValue::NumberArray(if modified {
                    vec![0.0, 1.0, 0.0]
                } else {
                    vec![0.0, 0.0, 1.0]
                })),
            ),
        ));
        owned.push(b.add_rel(
            ROOT_LAYER,
            p,
            "material:binding",
            vec![if modified {
                "/World/Looks/Brass"
            } else {
                "/World/Looks/Steel"
            }],
        ));
        // VisibilityAndState
        owned.push(b.add_attr(
            ROOT_LAYER,
            p,
            "visibility",
            field(
                "visibility",
                Some(CanonicalValue::Text(
                    if modified { "invisible" } else { "inherited" }.to_owned(),
                )),
            ),
        ));
        // Relationships
        owned.push(b.add_rel(
            ROOT_LAYER,
            p,
            "proxyPrim",
            vec![if modified {
                "/World/ProxyB"
            } else {
                "/World/ProxyA"
            }],
        ));
        // Behavior: Camera + Light + Physics + Skel
        let cam_path = "/World/Showcase/Cam";
        owned.push(b.add_prim(ROOT_LAYER, cam_path, Some("Camera")));
        owned.push(b.add_attr(
            ROOT_LAYER,
            cam_path,
            "focalLength",
            field(
                "focalLength",
                Some(CanonicalValue::Real(if modified { 50.0 } else { 35.0 })),
            ),
        ));
        let light_path = "/World/Showcase/Lamp";
        owned.push(b.add_prim(ROOT_LAYER, light_path, Some("SphereLight")));
        owned.push(b.add_attr(
            ROOT_LAYER,
            light_path,
            "radius",
            field(
                "radius",
                Some(CanonicalValue::Real(if modified { 0.5 } else { 0.2 })),
            ),
        ));
        let phys_path = "/World/Showcase/Body";
        let phys_prim = b.add_prim(ROOT_LAYER, phys_path, Some("Cube"));
        b.index
            .technical_specs
            .get_mut(&phys_prim)
            .expect("phys prim")
            .fields
            .insert(
                "apiSchemas".to_owned(),
                field(
                    "apiSchemas",
                    Some(CanonicalValue::TextArray(vec![
                        "PhysicsRigidBodyAPI".to_owned(),
                    ])),
                ),
            );
        owned.push(phys_prim);
        owned.push(b.add_attr(
            ROOT_LAYER,
            phys_path,
            "physics:mass",
            field(
                "physics:mass",
                Some(CanonicalValue::Real(if modified { 25.0 } else { 10.0 })),
            ),
        ));
        let skel_path = "/World/Showcase/Rig";
        owned.push(b.add_prim(ROOT_LAYER, skel_path, Some("Skeleton")));
        owned.push(b.add_attr(
            ROOT_LAYER,
            skel_path,
            "joints",
            field(
                "joints",
                Some(CanonicalValue::TextArray(vec![
                    if modified { "Root/Arm" } else { "Root" }.to_owned(),
                ])),
            ),
        ));
        // Other: unrecognized non-custom attribute + invalid xformOp suffix + unsupported field value
        let unknown_path = "/World/Showcase/UnknownSchema";
        owned.push(b.add_prim(ROOT_LAYER, unknown_path, Some("VendorOpaqueNode")));
        owned.push(b.add_attr(
            ROOT_LAYER,
            unknown_path,
            "mysteryField",
            field(
                "mysteryField",
                Some(CanonicalValue::Integer(if modified { 2 } else { 1 })),
            ),
        ));
        owned.push(b.add_attr(
            ROOT_LAYER,
            unknown_path,
            "xformOp:bogus",
            field(
                "xformOp:bogus",
                Some(CanonicalValue::Real(if modified { 2.0 } else { 1.0 })),
            ),
        ));
        let unsupported_attr = b.add_attr(
            ROOT_LAYER,
            p,
            "opaqueBlob",
            field(
                "opaqueBlob",
                Some(CanonicalValue::Json(
                    if modified { "\"b\"" } else { "\"a\"" }.to_owned(),
                )),
            ),
        );
        owned.push(unsupported_attr);
        b.index
            .diagnostics
            .push(ExtractionDiagnostic::UnsupportedFieldValue {
                layer_id: ROOT_LAYER.to_owned(),
                spec_path: format!("{p}.opaqueBlob"),
                field: "default".to_owned(),
                detail: "opaque USD value preserved".to_owned(),
            });

        let showcase_key = b.add_instance("SHOWCASE-1", ROOT_LAYER, p, Some("Showcase"), owned);
        b.index
            .engineering_entities
            .get_mut(&showcase_key)
            .expect("showcase instance")
            .type_attribution = TypeAttributionStatus::VerifiedInstanceMetadata {
            attribute: "revit:typeId".to_owned(),
        };

        b.build()
    };

    let result = compare_derived_indices(
        &build_scene(false),
        &build_scene(true),
        &TypedDiffConfig::default(),
    )
    .expect("comparison succeeds");

    // Idle instance is untouched despite shared type, shared material, and parent group edits!
    assert_eq!(result.summary.instances.modified, 1);
    assert_eq!(result.summary.instances.unchanged, 1);
    assert_eq!(result.summary.types.modified, 1);
    assert_eq!(result.summary.shared_materials.modified, 1);
    assert_eq!(result.summary.stage_and_layers.modified, 1);
    assert_eq!(result.summary.generic_technical.modified, 1);

    // Every single one of the 13 categories is present on the Showcase instance.
    let showcase = result
        .engineering_instances
        .iter()
        .find(|inst| inst.key.native_id() == "SHOWCASE-1")
        .expect("showcase instance");
    for category in ChangeCategory::ALL {
        assert!(
            showcase.categories.contains(category),
            "expected category {category} on showcase instance"
        );
    }
    let counts = &result.summary.instance_categories;
    assert_eq!(counts.transform, 1);
    assert_eq!(counts.geometry, 1);
    assert_eq!(counts.type_change, 1);
    assert_eq!(counts.schema_and_kind, 1);
    assert_eq!(counts.properties, 1);
    assert_eq!(counts.hierarchy, 1);
    assert_eq!(counts.appearance, 1);
    assert_eq!(counts.visibility_and_state, 1);
    assert_eq!(counts.relationships, 1);
    assert_eq!(counts.composition, 1);
    assert_eq!(counts.instancing, 1);
    assert_eq!(counts.behavior, 1);
    assert_eq!(counts.other, 1);

    // Verify SphereLight.radius classified as Behavior, not Geometry.
    let light_radius = result
        .technical_changes
        .iter()
        .find(|rec| {
            rec.prim_path == "/World/Showcase/Lamp" && rec.field_name.as_deref() == Some("radius")
        })
        .expect("SphereLight.radius record");
    assert_eq!(light_radius.category, ChangeCategory::Behavior);

    // Verify invalid xformOp:bogus is NOT naively classified as Transform.
    let bogus_xform = result
        .technical_changes
        .iter()
        .find(|rec| rec.field_name.as_deref() == Some("xformOp:bogus"))
        .expect("bogus xform record");
    assert_eq!(bogus_xform.category, ChangeCategory::Other);

    // Verify diagnostics for both UnclassifiedField and UnsupportedValuePreserved.
    assert!(result.diagnostics.iter().any(|d| matches!(
        d,
        ComparisonDiagnostic::UnclassifiedField { field_name, .. } if field_name == "mysteryField"
    )));
    assert!(result.diagnostics.iter().any(|d| matches!(
        d,
        ComparisonDiagnostic::UnclassifiedField { field_name, .. } if field_name == "xformOp:bogus"
    )));
    assert!(result.diagnostics.iter().any(|d| matches!(
        d,
        ComparisonDiagnostic::UnsupportedValuePreserved {
            side: ComparisonSide::Both,
            ..
        }
    )));

    // Verify stage_and_layer_changes carries StageTimingModified.
    assert!(
        result.stage_and_layer_changes[0]
            .temporal_qualifiers
            .contains(&TemporalQualifier::StageTimingModified)
    );
}

#[test]
fn temporal_samples_and_interpolation_classify_under_originating_attribute_category() {
    let mut base = IndexBuilder::new(1, 1, "rev-1");
    let prim = base.add_prim(ROOT_LAYER, "/World/Arm", Some("Xform"));
    let mut anim_base = field("xformOp:translate", None);
    anim_base.time_samples = vec![
        TimedValueSample {
            time_code: 0.0,
            value: CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0]),
        },
        TimedValueSample {
            time_code: 10.0,
            value: CanonicalValue::NumberArray(vec![1.0, 0.0, 0.0]),
        },
        TimedValueSample {
            time_code: 20.0,
            value: CanonicalValue::NumberArray(vec![2.0, 0.0, 0.0]),
        },
    ];
    let attr_base = base.add_attr(ROOT_LAYER, "/World/Arm", "xformOp:translate", anim_base);
    {
        let rec = base
            .index
            .technical_specs
            .get_mut(&attr_base)
            .expect("attr");
        rec.fields.insert(
            "interpolation".to_owned(),
            field(
                "interpolation",
                Some(CanonicalValue::Text("linear".to_owned())),
            ),
        );
        rec.fields.insert(
            "spline".to_owned(),
            field("spline", Some(CanonicalValue::Text("bezier_v1".to_owned()))),
        );
    }
    base.add_instance(
        "ARM-1",
        ROOT_LAYER,
        "/World/Arm",
        Some("Arm"),
        vec![prim, attr_base],
    );

    let mut target = IndexBuilder::new(2, 2, "rev-2");
    let prim_t = target.add_prim(ROOT_LAYER, "/World/Arm", Some("Xform"));
    let mut anim_target = field("xformOp:translate", None);
    anim_target.time_samples = vec![
        TimedValueSample {
            time_code: -0.0, // Equal to +0.0 after canonical normalization!
            value: CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0]),
        },
        TimedValueSample {
            time_code: 10.0,
            value: CanonicalValue::NumberArray(vec![5.0, 0.0, 0.0]), // Modified
        },
        // 20.0 removed, 30.0 added
        TimedValueSample {
            time_code: 30.0,
            value: CanonicalValue::NumberArray(vec![9.0, 0.0, 0.0]),
        },
    ];
    let attr_target = target.add_attr(ROOT_LAYER, "/World/Arm", "xformOp:translate", anim_target);
    {
        let rec = target
            .index
            .technical_specs
            .get_mut(&attr_target)
            .expect("attr");
        rec.fields.insert(
            "interpolation".to_owned(),
            field(
                "interpolation",
                Some(CanonicalValue::Text("held".to_owned())),
            ),
        );
        rec.fields.insert(
            "spline".to_owned(),
            field("spline", Some(CanonicalValue::Text("bezier_v2".to_owned()))),
        );
    }
    target.add_instance(
        "ARM-1",
        ROOT_LAYER,
        "/World/Arm",
        Some("Arm"),
        vec![prim_t, attr_target],
    );

    let result =
        compare_derived_indices(&base.build(), &target.build(), &TypedDiffConfig::default())
            .expect("comparison succeeds");

    // Single modified instance under Transform ONLY (never Properties/Other), with temporal qualifiers.
    assert_eq!(result.summary.instances.modified, 1);
    assert_eq!(result.summary.instance_categories.transform, 1);
    assert_eq!(result.summary.instance_categories.properties, 0);
    assert_eq!(result.summary.instance_categories.other, 0);
    assert_eq!(result.summary.instance_categories.temporal_modified, 1);

    let arm = &result.engineering_instances[0];
    assert_eq!(arm.categories.len(), 1);
    assert!(arm.categories.contains(ChangeCategory::Transform));
    assert!(
        arm.temporal_qualifiers
            .contains(&TemporalQualifier::TimeSamplesAdded)
    );
    assert!(
        arm.temporal_qualifiers
            .contains(&TemporalQualifier::TimeSamplesRemoved)
    );
    assert!(
        arm.temporal_qualifiers
            .contains(&TemporalQualifier::TimeSamplesModified)
    );
    assert!(
        arm.temporal_qualifiers
            .contains(&TemporalQualifier::InterpolationModified)
    );
    assert!(
        arm.temporal_qualifiers
            .contains(&TemporalQualifier::SplineModified)
    );

    let sample_rec = result
        .technical_changes
        .iter()
        .find(|rec| rec.change_kind == TechnicalChangeKind::TimeSamplesChanged)
        .expect("time samples record");
    assert_eq!(sample_rec.category, ChangeCategory::Transform);
    let detail = sample_rec.temporal.as_ref().expect("temporal detail");
    assert_eq!(detail.added_time_codes, vec![30.0]);
    assert_eq!(detail.removed_time_codes, vec![20.0]);
    assert_eq!(detail.modified_time_codes, vec![10.0]);

    let interp_rec = result
        .technical_changes
        .iter()
        .find(|rec| rec.field_name.as_deref() == Some("interpolation"))
        .expect("interpolation record");
    assert_eq!(interp_rec.category, ChangeCategory::Transform);
    let interp_detail = interp_rec.temporal.as_ref().expect("interp detail");
    assert_eq!(interp_detail.old_interpolation.as_deref(), Some("linear"));
    assert_eq!(interp_detail.new_interpolation.as_deref(), Some("held"));
}

#[test]
fn sibling_reorder_is_suppressed_while_prim_order_and_relationship_targets_are_meaningful() {
    let build = |seed: u8, children: Vec<&str>, prim_order: Vec<&str>, rel_targets: Vec<&str>| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        let p1 = b.add_prim(ROOT_LAYER, "/World/SiblingOnly", Some("Xform"));
        b.index
            .technical_specs
            .get_mut(&p1)
            .expect("p1")
            .authored_prim_children = children.into_iter().map(str::to_owned).collect();
        b.add_instance("SIB-1", ROOT_LAYER, "/World/SiblingOnly", None, vec![p1]);

        let p2 = b.add_prim(ROOT_LAYER, "/World/Ordered", Some("Xform"));
        b.index
            .technical_specs
            .get_mut(&p2)
            .expect("p2")
            .fields
            .insert(
                "primOrder".to_owned(),
                field(
                    "primOrder",
                    Some(CanonicalValue::TextArray(
                        prim_order.into_iter().map(str::to_owned).collect(),
                    )),
                ),
            );
        let rel = b.add_rel(ROOT_LAYER, "/World/Ordered", "linkedItems", rel_targets);
        b.add_instance("ORD-1", ROOT_LAYER, "/World/Ordered", None, vec![p2, rel]);
        b.build()
    };

    let base = build(
        1,
        vec!["A", "B"],
        vec!["X", "Y"],
        vec!["/World/One", "/World/Two"],
    );
    let target = build(
        2,
        vec!["B", "A"],
        vec!["Y", "X"],
        vec!["/World/Two", "/World/One"],
    );

    let result = compare_derived_indices(&base, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    // SiblingOnly -> RepresentationOrderOnly, engineering_suppressed == true, Unchanged instance!
    let rep_rec = result
        .technical_changes
        .iter()
        .find(|rec| rec.change_kind == TechnicalChangeKind::RepresentationOrderOnly)
        .expect("representation order record");
    assert!(rep_rec.engineering_suppressed);
    assert_eq!(result.summary.representation_only_change_count, 1);

    let sib = result
        .engineering_instances
        .iter()
        .find(|e| e.key.native_id() == "SIB-1")
        .expect("sib instance");
    assert_eq!(sib.presence, ChangePresence::Unchanged);
    assert!(sib.categories.is_empty());

    // Ordered -> primOrder (Hierarchy) + linkedItems (Relationships), both OrderedListChanged!
    let ord = result
        .engineering_instances
        .iter()
        .find(|e| e.key.native_id() == "ORD-1")
        .expect("ord instance");
    assert_eq!(ord.presence, ChangePresence::Modified);
    assert!(ord.categories.contains(ChangeCategory::Hierarchy));
    assert!(ord.categories.contains(ChangeCategory::Relationships));
    assert_eq!(result.summary.instances.modified, 1);
    assert_eq!(result.summary.instances.unchanged, 1);

    let ordered_records: Vec<_> = result
        .technical_changes
        .iter()
        .filter(|rec| rec.change_kind == TechnicalChangeKind::OrderedListChanged)
        .collect();
    assert_eq!(ordered_records.len(), 2);

    // Disabling include_representation_order_changes omits RepresentationOrderOnly entirely.
    let no_rep = compare_derived_indices(
        &base,
        &target,
        &TypedDiffConfig {
            include_representation_order_changes: false,
            ..TypedDiffConfig::default()
        },
    )
    .expect("comparison succeeds");
    assert_eq!(no_rep.summary.representation_only_change_count, 0);
    assert!(
        !no_rep
            .technical_changes
            .iter()
            .any(|rec| rec.change_kind == TechnicalChangeKind::RepresentationOrderOnly)
    );
}

#[test]
fn typed_values_distinguish_absence_null_empty_and_track_type_and_measurement_deltas() {
    let mut base = IndexBuilder::new(1, 1, "rev-1");
    let prim = base.add_prim(ROOT_LAYER, "/World/Valve", Some("Xform"));
    let mut a_null = field("BIM:NullVsAbsent", None);
    a_null.usd_type_name = Some("string".to_owned());
    let mut a_empty_str = field("BIM:NullVsEmptyStr", Some(CanonicalValue::Null));
    a_empty_str.usd_type_name = Some("string".to_owned());
    let mut a_empty_arr = field(
        "BIM:EmptyStrVsEmptyArr",
        Some(CanonicalValue::Text(String::new())),
    );
    a_empty_arr.usd_type_name = Some("string".to_owned());
    let mut a_type = field("BIM:Typed", Some(CanonicalValue::Real(1.0)));
    a_type.usd_type_name = Some("float".to_owned());
    let mut a_meas = field("BIM:Length", Some(CanonicalValue::Real(2.0)));
    a_meas.measurement = Some(MeasurementMetadata::new(
        "length",
        "m",
        Some("mm".to_owned()),
    ));
    let a_canon = field(
        "BIM:CanonicalFloat",
        Some(CanonicalValue::NumberArray(vec![-0.0, f64::NAN])),
    );

    let owned_base = vec![
        prim,
        base.add_attr(ROOT_LAYER, "/World/Valve", "BIM:NullVsAbsent", a_null),
        base.add_attr(
            ROOT_LAYER,
            "/World/Valve",
            "BIM:NullVsEmptyStr",
            a_empty_str,
        ),
        base.add_attr(
            ROOT_LAYER,
            "/World/Valve",
            "BIM:EmptyStrVsEmptyArr",
            a_empty_arr,
        ),
        base.add_attr(ROOT_LAYER, "/World/Valve", "BIM:Typed", a_type),
        base.add_attr(ROOT_LAYER, "/World/Valve", "BIM:Length", a_meas),
        base.add_attr(ROOT_LAYER, "/World/Valve", "BIM:CanonicalFloat", a_canon),
    ];
    base.add_instance("VALVE-1", ROOT_LAYER, "/World/Valve", None, owned_base);

    let mut target = IndexBuilder::new(2, 2, "rev-2");
    let prim_t = target.add_prim(ROOT_LAYER, "/World/Valve", Some("Xform"));
    let mut b_null = field("BIM:NullVsAbsent", Some(CanonicalValue::Null));
    b_null.usd_type_name = Some("string".to_owned());
    let mut b_empty_str = field(
        "BIM:NullVsEmptyStr",
        Some(CanonicalValue::Text(String::new())),
    );
    b_empty_str.usd_type_name = Some("string".to_owned());
    let mut b_empty_arr = field(
        "BIM:EmptyStrVsEmptyArr",
        Some(CanonicalValue::NumberArray(Vec::new())),
    );
    b_empty_arr.usd_type_name = Some("string".to_owned());
    let mut b_type = field("BIM:Typed", Some(CanonicalValue::Real(1.0)));
    b_type.usd_type_name = Some("double".to_owned());
    let mut b_meas = field("BIM:Length", Some(CanonicalValue::Real(2.0)));
    b_meas.measurement = Some(MeasurementMetadata::new(
        "length",
        "m",
        Some("ft".to_owned()),
    ));
    let b_canon = field(
        "BIM:CanonicalFloat",
        Some(CanonicalValue::NumberArray(vec![0.0, f64::NAN])),
    );

    let owned_target = vec![
        prim_t,
        target.add_attr(ROOT_LAYER, "/World/Valve", "BIM:NullVsAbsent", b_null),
        target.add_attr(
            ROOT_LAYER,
            "/World/Valve",
            "BIM:NullVsEmptyStr",
            b_empty_str,
        ),
        target.add_attr(
            ROOT_LAYER,
            "/World/Valve",
            "BIM:EmptyStrVsEmptyArr",
            b_empty_arr,
        ),
        target.add_attr(ROOT_LAYER, "/World/Valve", "BIM:Typed", b_type),
        target.add_attr(ROOT_LAYER, "/World/Valve", "BIM:Length", b_meas),
        target.add_attr(ROOT_LAYER, "/World/Valve", "BIM:CanonicalFloat", b_canon),
    ];
    target.add_instance("VALVE-1", ROOT_LAYER, "/World/Valve", None, owned_target);

    let result =
        compare_derived_indices(&base.build(), &target.build(), &TypedDiffConfig::default())
            .expect("comparison succeeds");

    // 5 real diffs, CanonicalFloat (-0.0 vs +0.0, NaN vs NaN) produces ZERO diffs.
    assert_eq!(result.technical_changes.len(), 5);
    assert!(
        !result
            .technical_changes
            .iter()
            .any(|rec| rec.field_name.as_deref() == Some("BIM:CanonicalFloat"))
    );

    let typed_rec = result
        .technical_changes
        .iter()
        .find(|rec| rec.field_name.as_deref() == Some("BIM:Typed"))
        .expect("type delta");
    assert_eq!(typed_rec.usd_type_name_before.as_deref(), Some("float"));
    assert_eq!(typed_rec.usd_type_name_after.as_deref(), Some("double"));

    let meas_rec = result
        .technical_changes
        .iter()
        .find(|rec| rec.field_name.as_deref() == Some("BIM:Length"))
        .expect("measurement delta");
    assert_ne!(meas_rec.old_measurement, meas_rec.new_measurement);
}

#[test]
fn compatibility_guards_fast_path_and_identity_collisions_fail_safely() {
    let mut base_builder = IndexBuilder::new(7, 7, "rev-1");
    let p = base_builder.add_prim(ROOT_LAYER, "/World/Pump", Some("Xform"));
    base_builder.add_instance("PUMP-1", ROOT_LAYER, "/World/Pump", Some("Pump"), vec![p]);
    let base = base_builder.build();
    let cfg = TypedDiffConfig::default();

    // 1. Valid unchanged fast path.
    let fast = compare_derived_indices(&base, &base, &cfg).expect("fast path succeeds");
    assert!(fast.fast_path_unchanged);
    assert_eq!(fast.summary.instances.unchanged, 1);
    assert_eq!(fast.summary.instances.created, 0);
    assert_eq!(fast.summary.instances.deleted, 0);
    assert_eq!(fast.summary.instances.modified, 0);
    assert!(fast.technical_changes.is_empty());

    // 2. Incompatible schema version.
    let mut bad_schema = base.clone();
    bad_schema.provenance.schema_version = DERIVED_INDEX_SCHEMA_VERSION + 1;
    assert_eq!(
        compare_derived_indices(&base, &bad_schema, &cfg),
        Err(ComparisonError::IncompatibleSchemaVersion {
            baseline: DERIVED_INDEX_SCHEMA_VERSION,
            target: DERIVED_INDEX_SCHEMA_VERSION + 1,
            expected: DERIVED_INDEX_SCHEMA_VERSION,
        })
    );

    // 3. Incompatible extraction recipe version.
    let mut bad_recipe = base.clone();
    bad_recipe.provenance.extraction_recipe_version = DERIVED_EXTRACTION_RECIPE_VERSION + 1;
    assert_eq!(
        compare_derived_indices(&base, &bad_recipe, &cfg),
        Err(ComparisonError::IncompatibleExtractionRecipe {
            baseline: DERIVED_EXTRACTION_RECIPE_VERSION,
            target: DERIVED_EXTRACTION_RECIPE_VERSION + 1,
            expected: DERIVED_EXTRACTION_RECIPE_VERSION,
        })
    );

    // 4. Incompatible semantic config hash.
    let mut bad_config = base.clone();
    bad_config.provenance.config_hash = digest(99);
    assert_eq!(
        compare_derived_indices(&base, &bad_config, &cfg),
        Err(ComparisonError::IncompatibleSemanticConfig {
            baseline: base.provenance.config_hash,
            target: digest(99),
        })
    );

    // 5. Incompatible profile hash.
    let mut bad_profile = base.clone();
    bad_profile.provenance.profile_hash = Some(digest(88));
    assert_eq!(
        compare_derived_indices(&base, &bad_profile, &cfg),
        Err(ComparisonError::IncompatibleProfile {
            baseline_profile_id: Some("revit".to_owned()),
            baseline_profile_hash: Some(digest(10)),
            target_profile_id: Some("revit".to_owned()),
            target_profile_hash: Some(digest(88)),
        })
    );

    // 6. Duplicate native ID collision -> never fast-path unchanged, emits AmbiguousEngineeringIdentity,
    //    and marks specs under colliding prims as UnresolvedIdentity + engineering_suppressed.
    let dup_key = eng_key(EngineeringRole::Instance, "DUP-1");
    let mut col_base = IndexBuilder::new(20, 20, "rev-1");
    col_base.add_prim(ROOT_LAYER, "/World/DupA", Some("Xform"));
    col_base.add_prim(ROOT_LAYER, "/World/DupB", Some("Xform"));
    col_base.add_attr(
        ROOT_LAYER,
        "/World/DupA",
        "xformOp:translate",
        field(
            "xformOp:translate",
            Some(CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0])),
        ),
    );
    col_base
        .index
        .diagnostics
        .push(ExtractionDiagnostic::DuplicateEngineeringIdentity {
            key: dup_key.clone(),
            first_layer: ROOT_LAYER.to_owned(),
            first_prim_path: "/World/DupA".to_owned(),
            duplicate_layer: ROOT_LAYER.to_owned(),
            duplicate_prim_path: "/World/DupB".to_owned(),
        });
    let col_base_idx = col_base.build();

    let mut col_target = col_base_idx.clone();
    col_target.index_id = digest(21);
    col_target
        .technical_specs
        .get_mut(&spec_key(
            ROOT_LAYER,
            "/World/DupA.xformOp:translate",
            TechnicalSpecKind::Attribute,
        ))
        .expect("dup attr")
        .fields
        .get_mut("xformOp:translate")
        .expect("field")
        .default_value = Some(CanonicalValue::NumberArray(vec![3.0, 0.0, 0.0]));

    // Identical colliding index MUST NOT take fast path.
    let same_col = compare_derived_indices(&col_base_idx, &col_base_idx, &cfg)
        .expect("colliding comparison succeeds");
    assert!(!same_col.fast_path_unchanged);
    assert_eq!(same_col.summary.unresolved_identity_count, 1);

    // Modified spec under colliding prim is preserved technically as UnresolvedIdentity + suppressed.
    let diff_col =
        compare_derived_indices(&col_base_idx, &col_target, &cfg).expect("colliding diff succeeds");
    assert!(!diff_col.fast_path_unchanged);
    assert_eq!(diff_col.summary.unresolved_identity_count, 1);
    assert_eq!(diff_col.summary.instances.created, 0);
    assert_eq!(diff_col.summary.instances.deleted, 0);
    assert_eq!(diff_col.summary.instances.modified, 0);
    assert_eq!(diff_col.summary.instances.unchanged, 0);
    assert_eq!(diff_col.technical_changes.len(), 1);
    assert_eq!(
        diff_col.technical_changes[0].scope,
        TechnicalScopeKind::UnresolvedIdentity
    );
    assert!(diff_col.technical_changes[0].engineering_suppressed);
    assert!(diff_col.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::AmbiguousEngineeringIdentity {
            key,
            side: ComparisonSide::Both,
            ..
        } if key == &dup_key
    )));
}

#[test]
fn disabling_collect_field_details_strips_payloads_while_preserving_counts_and_categories() {
    let mut base = IndexBuilder::new(1, 1, "rev-1");
    let p = base.add_prim(ROOT_LAYER, "/World/Pump", Some("Xform"));
    let mut anim = field(
        "xformOp:translate",
        Some(CanonicalValue::NumberArray(vec![0.0; 3])),
    );
    anim.time_samples = vec![TimedValueSample {
        time_code: 0.0,
        value: CanonicalValue::NumberArray(vec![0.0; 3]),
    }];
    let a_xform = base.add_attr(ROOT_LAYER, "/World/Pump", "xformOp:translate", anim);
    let a_prop = base.add_attr(
        ROOT_LAYER,
        "/World/Pump",
        "BIM:Tag",
        field("BIM:Tag", Some(CanonicalValue::Text("OLD".to_owned()))),
    );
    let rel = base.add_rel(ROOT_LAYER, "/World/Pump", "links", vec!["/World/A"]);
    base.add_instance(
        "PUMP-1",
        ROOT_LAYER,
        "/World/Pump",
        Some("Pump"),
        vec![p, a_xform, a_prop, rel],
    );

    let mut target = IndexBuilder::new(2, 2, "rev-2");
    let pt = target.add_prim(ROOT_LAYER, "/World/Pump", Some("Xform"));
    let mut anim_t = field(
        "xformOp:translate",
        Some(CanonicalValue::NumberArray(vec![5.0; 3])),
    );
    anim_t.time_samples = vec![TimedValueSample {
        time_code: 0.0,
        value: CanonicalValue::NumberArray(vec![5.0; 3]),
    }];
    let a_xform_t = target.add_attr(ROOT_LAYER, "/World/Pump", "xformOp:translate", anim_t);
    let a_prop_t = target.add_attr(
        ROOT_LAYER,
        "/World/Pump",
        "BIM:Tag",
        field("BIM:Tag", Some(CanonicalValue::Text("NEW".to_owned()))),
    );
    let rel_t = target.add_rel(ROOT_LAYER, "/World/Pump", "links", vec!["/World/B"]);
    target.add_instance(
        "PUMP-1",
        ROOT_LAYER,
        "/World/Pump",
        Some("Pump"),
        vec![pt, a_xform_t, a_prop_t, rel_t],
    );

    let base_idx = base.build();
    let target_idx = target.build();

    let full = compare_derived_indices(&base_idx, &target_idx, &TypedDiffConfig::default())
        .expect("full comparison");
    let compact = compare_derived_indices(
        &base_idx,
        &target_idx,
        &TypedDiffConfig {
            collect_field_details: false,
            ..TypedDiffConfig::default()
        },
    )
    .expect("compact comparison");

    assert_eq!(compact.summary, full.summary);
    assert_eq!(
        compact.engineering_instances[0].categories,
        full.engineering_instances[0].categories
    );
    assert_eq!(
        compact.engineering_instances[0].temporal_qualifiers,
        full.engineering_instances[0].temporal_qualifiers
    );
    assert!(!full.engineering_instances[0].metadata_changes.is_empty());
    assert!(compact.engineering_instances[0].metadata_changes.is_empty());

    for rec in &compact.technical_changes {
        assert!(rec.old_value.is_none());
        assert!(rec.new_value.is_none());
        assert!(rec.old_ordered_targets.is_empty());
        assert!(rec.new_ordered_targets.is_empty());
        assert!(rec.old_measurement.is_none());
        assert!(rec.new_measurement.is_none());
    }
}

#[test]
fn invalid_metadata_and_uncertain_dependency_diagnostics_propagate_across_sides() {
    let mut base = IndexBuilder::new(30, 30, "rev-1");
    base.add_prim(ROOT_LAYER, "/World/Item", Some("Xform"));
    base.index.diagnostics.extend([
        ExtractionDiagnostic::InvalidNemetonCustomData {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/BaseOnly".to_owned(),
            reason: "missing role".to_owned(),
        },
        ExtractionDiagnostic::InvalidNemetonCustomData {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/BothSides".to_owned(),
            reason: "invalid source".to_owned(),
        },
        ExtractionDiagnostic::UncertainDependency {
            prim_path: "/World/SharedPrim".to_owned(),
            detail: "unresolved asset arc A".to_owned(),
        },
        ExtractionDiagnostic::UncertainDependency {
            prim_path: "/World/SharedPrim".to_owned(),
            detail: "unresolved asset arc B".to_owned(),
        },
    ]);

    let mut target = IndexBuilder::new(30, 30, "rev-1");
    target.add_prim(ROOT_LAYER, "/World/Item", Some("Xform"));
    target.index.diagnostics.extend([
        ExtractionDiagnostic::InvalidNemetonCustomData {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/TargetOnly".to_owned(),
            reason: "empty id".to_owned(),
        },
        ExtractionDiagnostic::InvalidNemetonCustomData {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/BothSides".to_owned(),
            reason: "invalid source".to_owned(),
        },
        ExtractionDiagnostic::UncertainDependency {
            prim_path: "/World/SharedPrim".to_owned(),
            detail: "unresolved asset arc B".to_owned(),
        },
        ExtractionDiagnostic::UncertainDependency {
            prim_path: "/World/SharedPrim".to_owned(),
            detail: "unresolved asset arc C".to_owned(),
        },
    ]);

    let result =
        compare_derived_indices(&base.build(), &target.build(), &TypedDiffConfig::default())
            .expect("comparison succeeds");

    assert!(!result.fast_path_unchanged);
    assert_eq!(result.summary.diagnostic_count, result.diagnostics.len());
    assert_eq!(result.diagnostics.len(), 6);

    assert!(
        result
            .diagnostics
            .contains(&ComparisonDiagnostic::InvalidEngineeringMetadata {
                layer_id: ROOT_LAYER.to_owned(),
                prim_path: "/World/BaseOnly".to_owned(),
                side: ComparisonSide::Baseline,
                reason: "missing role".to_owned(),
            })
    );
    assert!(
        result
            .diagnostics
            .contains(&ComparisonDiagnostic::InvalidEngineeringMetadata {
                layer_id: ROOT_LAYER.to_owned(),
                prim_path: "/World/TargetOnly".to_owned(),
                side: ComparisonSide::Target,
                reason: "empty id".to_owned(),
            })
    );
    assert!(
        result
            .diagnostics
            .contains(&ComparisonDiagnostic::InvalidEngineeringMetadata {
                layer_id: ROOT_LAYER.to_owned(),
                prim_path: "/World/BothSides".to_owned(),
                side: ComparisonSide::Both,
                reason: "invalid source".to_owned(),
            })
    );
    assert!(
        result
            .diagnostics
            .contains(&ComparisonDiagnostic::UncertainDependency {
                prim_path: "/World/SharedPrim".to_owned(),
                side: ComparisonSide::Baseline,
                detail: "unresolved asset arc A".to_owned(),
            })
    );
    assert!(
        result
            .diagnostics
            .contains(&ComparisonDiagnostic::UncertainDependency {
                prim_path: "/World/SharedPrim".to_owned(),
                side: ComparisonSide::Both,
                detail: "unresolved asset arc B".to_owned(),
            })
    );
    assert!(
        result
            .diagnostics
            .contains(&ComparisonDiagnostic::UncertainDependency {
                prim_path: "/World/SharedPrim".to_owned(),
                side: ComparisonSide::Target,
                detail: "unresolved asset arc C".to_owned(),
            })
    );
}

#[test]
fn same_path_cross_identity_replacements_and_entity_path_swaps() {
    let build_pump_at = |seed: u8, entity_id: Option<&str>, path: &str, pts_z: f64| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        let root = b.add_prim(ROOT_LAYER, path, Some("Xform"));
        let mesh_path = format!("{path}/Body");
        let mesh = b.add_prim(ROOT_LAYER, &mesh_path, Some("Mesh"));
        let pts = b.add_attr(
            ROOT_LAYER,
            &mesh_path,
            "points",
            field(
                "points",
                Some(CanonicalValue::NumberArray(vec![0.0, 0.0, pts_z])),
            ),
        );
        if let Some(id) = entity_id {
            b.add_instance(id, ROOT_LAYER, path, Some(id), vec![root, mesh, pts]);
        }
        b.build()
    };

    // 1. Distinct-ID same-path replacement: PUMP-1 deleted, PUMP-2 created at /World/Pump.
    let base_p1 = build_pump_at(1, Some("PUMP-1"), "/World/Pump", 1.0);
    let target_p2 = build_pump_at(2, Some("PUMP-2"), "/World/Pump", 1.0);
    let rep_res = compare_derived_indices(&base_p1, &target_p2, &TypedDiffConfig::default())
        .expect("distinct ID replacement succeeds");

    assert_eq!(rep_res.summary.instances.deleted, 1);
    assert_eq!(rep_res.summary.instances.created, 1);
    assert_eq!(rep_res.summary.instances.modified, 0);
    assert_eq!(rep_res.summary.generic_technical.created, 0);
    assert_eq!(rep_res.summary.generic_technical.deleted, 0);
    assert_eq!(rep_res.summary.generic_technical.modified, 0);
    assert!(
        !rep_res
            .technical_changes
            .iter()
            .any(|rec| rec.change_kind == TechnicalChangeKind::FieldValueChanged)
    );

    let p1 = rep_res
        .engineering_instances
        .iter()
        .find(|e| e.key.native_id() == "PUMP-1")
        .expect("PUMP-1");
    assert_eq!(p1.presence, ChangePresence::Deleted);
    assert_eq!(p1.technical_change_ids.len(), 3);
    for id in &p1.technical_change_ids {
        let rec = rep_res
            .technical_changes
            .iter()
            .find(|r| r.id == *id)
            .expect("removed record");
        assert_eq!(rec.change_kind, TechnicalChangeKind::SpecRemoved);
    }

    let p2 = rep_res
        .engineering_instances
        .iter()
        .find(|e| e.key.native_id() == "PUMP-2")
        .expect("PUMP-2");
    assert_eq!(p2.presence, ChangePresence::Created);
    assert_eq!(p2.technical_change_ids.len(), 3);
    for id in &p2.technical_change_ids {
        let rec = rep_res
            .technical_changes
            .iter()
            .find(|r| r.id == *id)
            .expect("added record");
        assert_eq!(rec.change_kind, TechnicalChangeKind::SpecAdded);
    }

    // 2. Entity replaced by generic prim at /World/Pump.
    let target_generic = build_pump_at(3, None, "/World/Pump", 1.0);
    let to_gen_res =
        compare_derived_indices(&base_p1, &target_generic, &TypedDiffConfig::default())
            .expect("entity-to-generic replacement succeeds");

    assert_eq!(to_gen_res.summary.instances.deleted, 1);
    assert_eq!(to_gen_res.summary.instances.created, 0);
    assert_eq!(to_gen_res.summary.instances.modified, 0);
    assert_eq!(to_gen_res.summary.generic_technical.created, 2);
    assert_eq!(to_gen_res.summary.generic_technical.modified, 0);
    assert_eq!(to_gen_res.summary.generic_technical.deleted, 0);
    let del_p1 = &to_gen_res.engineering_instances[0];
    assert_eq!(del_p1.presence, ChangePresence::Deleted);
    assert_eq!(del_p1.technical_change_ids.len(), 3);
    for entry in &to_gen_res.generic_technical_changes {
        assert_eq!(entry.presence, ChangePresence::Created);
    }

    // 3. Generic prim enriched into new entity PUMP-1 at /World/Pump.
    let base_generic = build_pump_at(4, None, "/World/Pump", 1.0);
    let target_p1 = build_pump_at(5, Some("PUMP-1"), "/World/Pump", 1.0);
    let to_ent_res =
        compare_derived_indices(&base_generic, &target_p1, &TypedDiffConfig::default())
            .expect("generic-to-entity enrichment succeeds");

    assert_eq!(to_ent_res.summary.generic_technical.deleted, 2);
    assert_eq!(to_ent_res.summary.generic_technical.modified, 0);
    assert_eq!(to_ent_res.summary.generic_technical.created, 0);
    assert_eq!(to_ent_res.summary.instances.created, 1);
    assert_eq!(to_ent_res.summary.instances.deleted, 0);
    assert_eq!(to_ent_res.summary.instances.modified, 0);
    let created_p1 = &to_ent_res.engineering_instances[0];
    assert_eq!(created_p1.presence, ChangePresence::Created);
    assert_eq!(created_p1.technical_change_ids.len(), 3);
    for entry in &to_ent_res.generic_technical_changes {
        assert_eq!(entry.presence, ChangePresence::Deleted);
    }

    // 4. Two verified entities swapping paths /World/A <-> /World/B remain Modified with Hierarchy.
    let build_swapped = |seed: u8, path_a: &str, path_b: &str| {
        let mut b = IndexBuilder::new(seed, seed, "rev");
        let pa = b.add_prim(ROOT_LAYER, path_a, Some("Xform"));
        let xa = b.add_attr(
            ROOT_LAYER,
            path_a,
            "xformOp:translate",
            field(
                "xformOp:translate",
                Some(CanonicalValue::NumberArray(vec![1.0, 0.0, 0.0])),
            ),
        );
        b.add_instance("ENT-A", ROOT_LAYER, path_a, Some("A"), vec![pa, xa]);

        let pb = b.add_prim(ROOT_LAYER, path_b, Some("Xform"));
        let xb = b.add_attr(
            ROOT_LAYER,
            path_b,
            "xformOp:translate",
            field(
                "xformOp:translate",
                Some(CanonicalValue::NumberArray(vec![2.0, 0.0, 0.0])),
            ),
        );
        b.add_instance("ENT-B", ROOT_LAYER, path_b, Some("B"), vec![pb, xb]);
        b.build()
    };

    let swap_res = compare_derived_indices(
        &build_swapped(6, "/World/A", "/World/B"),
        &build_swapped(7, "/World/B", "/World/A"),
        &TypedDiffConfig::default(),
    )
    .expect("entity path swap succeeds");

    assert_eq!(swap_res.summary.instances.modified, 2);
    assert_eq!(swap_res.summary.instances.created, 0);
    assert_eq!(swap_res.summary.instances.deleted, 0);
    assert_eq!(swap_res.summary.instance_categories.hierarchy, 2);
    assert_eq!(swap_res.summary.instance_categories.transform, 0);
    for inst in &swap_res.engineering_instances {
        assert_eq!(inst.presence, ChangePresence::Modified);
        assert_eq!(inst.categories.len(), 1);
        assert!(inst.categories.contains(ChangeCategory::Hierarchy));
    }
}
