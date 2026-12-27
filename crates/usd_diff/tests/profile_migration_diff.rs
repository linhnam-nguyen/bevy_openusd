use std::collections::BTreeMap;

use usd_diff::{TypedDiffConfig, compare_derived_indices, comparison_identity};
use usd_model::{
    Bounds3, CanonicalValue, ChangeCategory, ChangePresence, ComparisonDiagnostic, ComparisonSide,
    DERIVED_EXTRACTION_RECIPE_VERSION, DERIVED_INDEX_SCHEMA_VERSION, DerivedSemanticIndex,
    EngineeringEntityKey, EngineeringIdentityProvenance, EngineeringRecord, EngineeringRole,
    GeometryComparisonMode, GeometrySignature, HashDigest, OccurrenceEngineeringBinding,
    PhysicalOccurrenceKey, PhysicalOccurrenceRecord, ProfileMigrationEntry,
    ProfileMigrationMappingStatus, QuantizedPoint3, SemanticIndexProvenance, SourceDocumentScope,
    StageUnitContext, TechnicalSpecKey, TechnicalSpecKind, TechnicalSpecRecord, TransformSignature,
    TypeAttributionStatus, TypedAuthoredField,
};

const ROOT_LAYER: &str = "model.usda";

fn digest(seed: u8) -> HashDigest {
    HashDigest::new([seed; HashDigest::BYTE_LEN])
}

fn scope(name: &str) -> SourceDocumentScope {
    SourceDocumentScope::try_new(name).expect("valid scope")
}

fn eng_key(system: &str, role: EngineeringRole, id: &str) -> EngineeringEntityKey {
    EngineeringEntityKey::try_new(scope("model:plant"), system, role, id)
        .expect("valid engineering key")
}

fn spec_key(path: &str, kind: TechnicalSpecKind) -> TechnicalSpecKey {
    TechnicalSpecKey::try_new(ROOT_LAYER, path, kind).expect("valid technical spec key")
}

fn authored_field(name: &str, value: CanonicalValue) -> TypedAuthoredField {
    TypedAuthoredField {
        name: name.to_owned(),
        usd_type_name: None,
        default_value: Some(value),
        time_samples: Vec::new(),
        ordered_targets: Vec::new(),
        measurement: None,
        display_name: None,
        is_custom: false,
    }
}

fn identity_transform() -> TransformSignature {
    TransformSignature {
        translation_mm: [0, 0, 0],
        rotation_quantized: [0, 0, 0, 10_000],
        scale_quantized: [10_000, 10_000, 10_000],
        hash: digest(1),
    }
}

fn box_geometry(seed: u8, extent: f64) -> GeometrySignature {
    GeometrySignature {
        vertex_count: 8,
        index_count: 36,
        local_bounds: Bounds3 {
            min: [0.0, 0.0, 0.0],
            max: [extent, extent, extent],
        },
        local_centroid: QuantizedPoint3([500, 500, 500]),
        topology_hash: digest(seed),
        shape_hash: digest(seed.wrapping_add(1)),
        render_blob: None,
    }
}

fn base_index(id_seed: u8, proof_seed: u8, rev: &str, profile_seed: u8) -> DerivedSemanticIndex {
    let mut technical_specs = BTreeMap::new();
    let root_key = spec_key("/", TechnicalSpecKind::PseudoRoot);
    technical_specs.insert(
        root_key.clone(),
        TechnicalSpecRecord {
            key: root_key,
            prim_path: "/".to_owned(),
            specifier: None,
            type_name: None,
            kind: None,
            authored_prim_children: vec!["World".to_owned()],
            fields: BTreeMap::new(),
            signature: digest(100),
        },
    );

    DerivedSemanticIndex {
        index_id: digest(id_seed),
        provenance: SemanticIndexProvenance {
            source_proof_hash: digest(proof_seed),
            revision_id: rev.to_owned(),
            is_dirty_working: false,
            profile_id: Some("revit_upgrade_sample".to_owned()),
            profile_version: Some("2.0.0".to_owned()),
            profile_hash: Some(digest(profile_seed)),
            config_hash: digest(11),
            extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
            schema_version: DERIVED_INDEX_SCHEMA_VERSION,
        },
        stage_units: StageUnitContext {
            meters_per_unit: 1.0,
            up_axis: "Z".to_owned(),
            time_codes_per_second: None,
            frames_per_second: None,
            start_time_code: None,
            end_time_code: None,
        },
        technical_specs,
        engineering_entities: BTreeMap::new(),
        engineering_types: BTreeMap::new(),
        physical_occurrences: BTreeMap::new(),
        dependencies: Vec::new(),
        diagnostics: Vec::new(),
        migration_entries: Vec::new(),
        prior_profile_hash: None,
    }
}

fn add_instance_prim(
    index: &mut DerivedSemanticIndex,
    prim_path: &str,
    key: &EngineeringEntityKey,
    custom_data_json: Option<&str>,
    height: f64,
    geom: Option<GeometrySignature>,
) {
    let prim_sk = spec_key(prim_path, TechnicalSpecKind::Prim);
    let mut fields = BTreeMap::new();
    if let Some(cd) = custom_data_json {
        fields.insert(
            "customData".to_owned(),
            authored_field("customData", CanonicalValue::Json(cd.to_owned())),
        );
    }
    index.technical_specs.insert(
        prim_sk.clone(),
        TechnicalSpecRecord {
            key: prim_sk.clone(),
            prim_path: prim_path.to_owned(),
            specifier: Some("def".to_owned()),
            type_name: Some("Xform".to_owned()),
            kind: Some("component".to_owned()),
            authored_prim_children: Vec::new(),
            fields,
            signature: digest(200),
        },
    );

    let attr_path = format!("{prim_path}.revit:flowRate");
    let attr_sk = spec_key(&attr_path, TechnicalSpecKind::Attribute);
    let mut attr_fields = BTreeMap::new();
    let mut flow_field = authored_field("revit:flowRate", CanonicalValue::Real(height));
    flow_field.is_custom = true;
    attr_fields.insert("revit:flowRate".to_owned(), flow_field);
    index.technical_specs.insert(
        attr_sk.clone(),
        TechnicalSpecRecord {
            key: attr_sk.clone(),
            prim_path: prim_path.to_owned(),
            specifier: None,
            type_name: Some("double".to_owned()),
            kind: None,
            authored_prim_children: Vec::new(),
            fields: attr_fields,
            signature: digest(201),
        },
    );

    index.engineering_entities.insert(
        key.clone(),
        EngineeringRecord {
            key: key.clone(),
            display_name: Some("Valve".to_owned()),
            provenance: EngineeringIdentityProvenance::AuthoredNemetonCustomData {
                layer_id: ROOT_LAYER.to_owned(),
                prim_path: prim_path.to_owned(),
            },
            type_key: None,
            type_attribution: TypeAttributionStatus::Unknown {
                reason: "none".to_owned(),
            },
            owned_technical_specs: vec![prim_sk, attr_sk],
            signature: digest(202),
        },
    );

    if let Some(geometry) = geom {
        let occ_key =
            PhysicalOccurrenceKey::try_new(Vec::new(), prim_path, None).expect("valid occ key");
        index.physical_occurrences.insert(
            occ_key.clone(),
            PhysicalOccurrenceRecord {
                key: occ_key,
                prim_path: prim_path.to_owned(),
                binding: OccurrenceEngineeringBinding::VerifiedInstance { key: key.clone() },
                owning_engineering_key: Some(key.clone()),
                type_key: None,
                prototype_path: None,
                is_instance: false,
                is_instance_proxy: false,
                local_transform: identity_transform(),
                world_transform: identity_transform(),
                geometry: Some(geometry),
                runtime_occurrences: Vec::new(),
                signature: digest(203),
            },
        );
    }
}

fn add_generic_prim(
    index: &mut DerivedSemanticIndex,
    prim_path: &str,
    custom_data_json: Option<&str>,
) {
    let prim_sk = spec_key(prim_path, TechnicalSpecKind::Prim);
    let mut fields = BTreeMap::new();
    if let Some(cd) = custom_data_json {
        fields.insert(
            "customData".to_owned(),
            authored_field("customData", CanonicalValue::Json(cd.to_owned())),
        );
    }
    index.technical_specs.insert(
        prim_sk.clone(),
        TechnicalSpecRecord {
            key: prim_sk,
            prim_path: prim_path.to_owned(),
            specifier: Some("def".to_owned()),
            type_name: Some("Xform".to_owned()),
            kind: Some("component".to_owned()),
            authored_prim_children: Vec::new(),
            fields,
            signature: digest(210),
        },
    );
}

#[test]
fn upgraded_profile_migration_only_changes_emit_zero_engineering_deltas() {
    let valve_new = eng_key("revit", EngineeringRole::Instance, "GUID-VALVE-02");
    let valve_old = eng_key("revit", EngineeringRole::Instance, "OLD-VALVE-02");
    let sensor_new = eng_key("revit", EngineeringRole::Instance, "GUID-SENSOR-03");
    let retired_old = eng_key("revit", EngineeringRole::Instance, "OLD-OBS-04");
    let adopted = eng_key("generic_adoption", EngineeringRole::Instance, "ADOPT-01");

    let mut baseline = base_index(1, 10, "rev-v1", 50);
    let mut target = base_index(2, 20, "rev-v2", 50);

    // Reconciled instance: customData.nemeton changed, unrelated customData & height identical.
    add_instance_prim(
        &mut baseline,
        "/World/Valve",
        &valve_new,
        Some(
            r#"{"nemeton":{"id":"OLD-VALVE-02","role":"instance","source":"revit"},"vendorTag":"keep"}"#,
        ),
        2.5,
        Some(box_geometry(1, 1.0)),
    );
    add_instance_prim(
        &mut target,
        "/World/Valve",
        &valve_new,
        Some(
            r#"{"nemeton":{"id":"GUID-VALVE-02","role":"instance","source":"revit"},"vendorTag":"keep"}"#,
        ),
        2.5,
        Some(box_geometry(1, 1.0)),
    );

    // BoundaryAdded instance: baseline had no customData, target wrote customData.nemeton.
    add_instance_prim(&mut baseline, "/World/Sensor", &sensor_new, None, 1.0, None);
    add_instance_prim(
        &mut target,
        "/World/Sensor",
        &sensor_new,
        Some(r#"{"nemeton":{"id":"GUID-SENSOR-03","role":"instance","source":"revit"}}"#),
        1.0,
        None,
    );

    // BoundaryRemoved generic prim: baseline had customData.nemeton, target cleared customData.
    add_generic_prim(
        &mut baseline,
        "/World/Retired",
        Some(r#"{"nemeton":{"id":"OLD-OBS-04","role":"instance","source":"revit"}}"#),
    );
    add_generic_prim(&mut target, "/World/Retired", None);

    // Generic selective adoption prim coexisting untouched on both sides.
    add_instance_prim(
        &mut baseline,
        "/World/Adopted",
        &adopted,
        Some(r#"{"nemeton":{"id":"ADOPT-01","role":"instance","source":"generic_adoption"}}"#),
        4.0,
        None,
    );
    add_instance_prim(
        &mut target,
        "/World/Adopted",
        &adopted,
        Some(r#"{"nemeton":{"id":"ADOPT-01","role":"instance","source":"generic_adoption"}}"#),
        4.0,
        None,
    );

    baseline.migration_entries = vec![
        ProfileMigrationEntry {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/Valve".to_owned(),
            status: ProfileMigrationMappingStatus::Reconciled,
            prior_key: Some(valve_old),
            current_key: Some(valve_new),
            prior_type_key: None,
            current_type_key: None,
            reason: "reconciled authored identity to active profile selector".to_owned(),
        },
        ProfileMigrationEntry {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/Sensor".to_owned(),
            status: ProfileMigrationMappingStatus::BoundaryAdded,
            prior_key: None,
            current_key: Some(sensor_new),
            prior_type_key: None,
            current_type_key: None,
            reason: "prim newly qualified under active profile boundary".to_owned(),
        },
        ProfileMigrationEntry {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/Retired".to_owned(),
            status: ProfileMigrationMappingStatus::BoundaryRemoved,
            prior_key: Some(retired_old),
            current_key: None,
            prior_type_key: None,
            current_type_key: None,
            reason: "prim is outside or excluded by active profile boundary".to_owned(),
        },
    ];

    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.created, 0);
    assert_eq!(result.summary.instances.deleted, 0);
    assert_eq!(result.summary.instances.modified, 0);
    assert_eq!(result.summary.instances.unchanged, 3);
    assert_eq!(result.summary.generic_technical.created, 0);
    assert_eq!(result.summary.generic_technical.deleted, 0);
    assert_eq!(result.summary.generic_technical.modified, 0);
    assert_eq!(result.summary.impacted_occurrence_count, 0);
    assert_eq!(result.summary.migration_reconciled_count, 1);
    assert_eq!(result.summary.migration_unresolved_count, 0);
    assert_eq!(result.summary.migration_only_change_count, 3);

    let migration = result
        .profile_migration
        .as_ref()
        .expect("profile_migration summary must be populated");
    assert_eq!(migration.reconciled_count, 1);
    assert_eq!(migration.boundary_added_count, 1);
    assert_eq!(migration.boundary_removed_count, 1);
    assert_eq!(migration.unresolved_count, 0);
    assert!(migration.has_migration_effects());
}

#[test]
fn upgraded_profile_with_real_parameter_geometry_and_unrelated_custom_data_retains_real_changes() {
    let valve_new = eng_key("revit", EngineeringRole::Instance, "GUID-VALVE-02");
    let valve_old = eng_key("revit", EngineeringRole::Instance, "OLD-VALVE-02");
    let pump_new = eng_key("revit", EngineeringRole::Instance, "GUID-PUMP-01");
    let pump_old = eng_key("revit", EngineeringRole::Instance, "OLD-PUMP-01");

    let mut baseline = base_index(3, 30, "rev-v1", 50);
    let mut target = base_index(4, 40, "rev-v2", 50);

    // Valve: profile migrated AND real height + mesh geometry changed.
    add_instance_prim(
        &mut baseline,
        "/World/Valve",
        &valve_new,
        Some(
            r#"{"nemeton":{"id":"OLD-VALVE-02","role":"instance","source":"revit"},"tag":"same"}"#,
        ),
        2.5,
        Some(box_geometry(1, 1.0)),
    );
    add_instance_prim(
        &mut target,
        "/World/Valve",
        &valve_new,
        Some(
            r#"{"nemeton":{"id":"GUID-VALVE-02","role":"instance","source":"revit"},"tag":"same"}"#,
        ),
        3.25,
        Some(box_geometry(9, 2.0)),
    );
    let mesh_attr_base = spec_key("/World/Valve.points", TechnicalSpecKind::Attribute);
    let mut base_pts = BTreeMap::new();
    base_pts.insert(
        "points".to_owned(),
        authored_field(
            "points",
            CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0, 1.0, 0.0, 0.0]),
        ),
    );
    baseline.technical_specs.insert(
        mesh_attr_base.clone(),
        TechnicalSpecRecord {
            key: mesh_attr_base.clone(),
            prim_path: "/World/Valve".to_owned(),
            specifier: None,
            type_name: Some("point3f[]".to_owned()),
            kind: None,
            authored_prim_children: Vec::new(),
            fields: base_pts,
            signature: digest(220),
        },
    );
    let mut target_pts = BTreeMap::new();
    target_pts.insert(
        "points".to_owned(),
        authored_field(
            "points",
            CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0, 2.0, 0.0, 0.0]),
        ),
    );
    target.technical_specs.insert(
        mesh_attr_base.clone(),
        TechnicalSpecRecord {
            key: mesh_attr_base.clone(),
            prim_path: "/World/Valve".to_owned(),
            specifier: None,
            type_name: Some("point3f[]".to_owned()),
            kind: None,
            authored_prim_children: Vec::new(),
            fields: target_pts,
            signature: digest(221),
        },
    );
    baseline
        .engineering_entities
        .get_mut(&valve_new)
        .expect("valve in baseline")
        .owned_technical_specs
        .push(mesh_attr_base.clone());
    target
        .engineering_entities
        .get_mut(&valve_new)
        .expect("valve in target")
        .owned_technical_specs
        .push(mesh_attr_base);

    // Pump: profile migrated AND unrelated customData key mutated -> must NOT be suppressed.
    add_instance_prim(
        &mut baseline,
        "/World/Pump",
        &pump_new,
        Some(
            r#"{"nemeton":{"id":"OLD-PUMP-01","role":"instance","source":"revit"},"vendorTag":"v1"}"#,
        ),
        1.0,
        None,
    );
    add_instance_prim(
        &mut target,
        "/World/Pump",
        &pump_new,
        Some(
            r#"{"nemeton":{"id":"GUID-PUMP-01","role":"instance","source":"revit"},"vendorTag":"v2"}"#,
        ),
        1.0,
        None,
    );

    baseline.migration_entries = vec![
        ProfileMigrationEntry {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/Valve".to_owned(),
            status: ProfileMigrationMappingStatus::Reconciled,
            prior_key: Some(valve_old),
            current_key: Some(valve_new.clone()),
            prior_type_key: None,
            current_type_key: None,
            reason: "reconciled".to_owned(),
        },
        ProfileMigrationEntry {
            layer_id: ROOT_LAYER.to_owned(),
            prim_path: "/World/Pump".to_owned(),
            status: ProfileMigrationMappingStatus::Reconciled,
            prior_key: Some(pump_old),
            current_key: Some(pump_new.clone()),
            prior_type_key: None,
            current_type_key: None,
            reason: "reconciled".to_owned(),
        },
    ];

    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.modified, 2);
    assert_eq!(result.summary.migration_reconciled_count, 2);
    // Only Valve's customData was nemeton-only; Pump's unrelated vendorTag changed too.
    assert_eq!(result.summary.migration_only_change_count, 1);

    let valve_change = result
        .engineering_instances
        .iter()
        .find(|entry| entry.key == valve_new)
        .expect("valve change present");
    assert_eq!(valve_change.presence, ChangePresence::Modified);
    assert!(valve_change.categories.contains(ChangeCategory::Properties));
    assert!(valve_change.categories.contains(ChangeCategory::Geometry));

    let pump_change = result
        .engineering_instances
        .iter()
        .find(|entry| entry.key == pump_new)
        .expect("pump change present");
    assert_eq!(pump_change.presence, ChangePresence::Modified);
    assert!(result.profile_migration.is_some());
}

#[test]
fn unresolved_profile_migration_emits_explicit_diagnostics_without_synthetic_matches() {
    let prior_key = eng_key("revit", EngineeringRole::Instance, "OLD-MISSING-01");
    let mut baseline = base_index(5, 50, "rev-a", 50);
    let mut target = base_index(6, 60, "rev-b", 50);

    add_generic_prim(
        &mut baseline,
        "/World/Broken",
        Some(r#"{"nemeton":{"id":"OLD-MISSING-01","role":"instance","source":"revit"}}"#),
    );
    add_generic_prim(
        &mut target,
        "/World/Broken",
        Some(r#"{"nemeton":{"id":"OLD-MISSING-01","role":"instance","source":"revit"}}"#),
    );

    let unresolved_entry = ProfileMigrationEntry {
        layer_id: ROOT_LAYER.to_owned(),
        prim_path: "/World/Broken".to_owned(),
        status: ProfileMigrationMappingStatus::Unresolved,
        prior_key: Some(prior_key),
        current_key: None,
        prior_type_key: None,
        current_type_key: None,
        reason: "missing native identity attribute 'revit:uniqueId'".to_owned(),
    };
    baseline.migration_entries.push(unresolved_entry.clone());
    target.migration_entries.push(unresolved_entry);

    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");

    assert_eq!(result.summary.instances.created, 0);
    assert_eq!(result.summary.instances.deleted, 0);
    assert_eq!(result.summary.migration_unresolved_count, 1);
    assert!(result.diagnostics.iter().any(|diag| matches!(
        diag,
        ComparisonDiagnostic::ProfileMigrationUnresolved {
            layer_id,
            prim_path,
            side: ComparisonSide::Both,
            ..
        } if layer_id == ROOT_LAYER && prim_path == "/World/Broken"
    )));
    let migration = result
        .profile_migration
        .as_ref()
        .expect("profile_migration summary present for unresolved");
    assert_eq!(migration.unresolved_count, 1);
}

#[test]
fn comparison_identity_canonical_key_invalidates_on_profile_geometry_config_and_revision_changes() {
    let base = base_index(7, 70, "rev-1", 50);
    let target = base_index(8, 80, "rev-2", 50);
    let cfg = TypedDiffConfig::default();

    let id_default = comparison_identity(&base, &target, &cfg)
        .expect("valid identity")
        .to_canonical_key();

    // Changing profile_hash invalidates cache key.
    let base_v2 = base_index(7, 70, "rev-1", 51);
    let target_v2 = base_index(8, 80, "rev-2", 51);
    let id_profile = comparison_identity(&base_v2, &target_v2, &cfg)
        .expect("valid identity with upgraded profile")
        .to_canonical_key();
    assert_ne!(id_default, id_profile);

    // Changing geometry tolerance invalidates cache key.
    let mut cfg_tol = cfg.clone();
    cfg_tol.geometry.tolerance_nanometers += 500;
    let id_tol = comparison_identity(&base, &target, &cfg_tol)
        .expect("valid identity with tolerance")
        .to_canonical_key();
    assert_ne!(id_default, id_tol);

    // Changing geometry comparison mode invalidates cache key.
    let mut cfg_mode = cfg.clone();
    cfg_mode.geometry.mode = GeometryComparisonMode::ExactSignatureOnly;
    let id_mode = comparison_identity(&base, &target, &cfg_mode)
        .expect("valid identity with mode")
        .to_canonical_key();
    assert_ne!(id_default, id_mode);

    // Changing semantic_config_hash invalidates cache key.
    let mut base_cfg = base.clone();
    let mut target_cfg = target.clone();
    base_cfg.provenance.config_hash = digest(99);
    target_cfg.provenance.config_hash = digest(99);
    let id_cfg = comparison_identity(&base_cfg, &target_cfg, &cfg)
        .expect("valid identity with config hash")
        .to_canonical_key();
    assert_ne!(id_default, id_cfg);

    // Changing revision_id invalidates cache key.
    let mut target_rev = target;
    target_rev.provenance.revision_id = "rev-3".to_owned();
    let id_rev = comparison_identity(&base, &target_rev, &cfg)
        .expect("valid identity with revision")
        .to_canonical_key();
    assert_ne!(id_default, id_rev);
}

#[test]
fn display_name_only_profile_upgrade_suppresses_nemeton_metadata_churn_and_populates_prior_provenance()
 {
    let pump_key = eng_key("revit", EngineeringRole::Instance, "GUID-PUMP-01");
    let mut baseline = base_index(9, 90, "rev-v2", 60);
    let mut target = base_index(10, 91, "rev-v3", 60);

    add_instance_prim(
        &mut baseline,
        "/World/Pump_01",
        &pump_key,
        Some(r#"{"nemeton":{"id":"GUID-PUMP-01","role":"instance","source":"revit"}}"#),
        2.0,
        None,
    );
    add_instance_prim(
        &mut target,
        "/World/Pump_01",
        &pump_key,
        Some(
            r#"{"nemeton":{"id":"GUID-PUMP-01","name":"Primary Booster Pump","role":"instance","source":"revit"}}"#,
        ),
        2.0,
        None,
    );

    baseline.prior_profile_hash = Some(digest(59));
    baseline.migration_entries = vec![ProfileMigrationEntry {
        layer_id: ROOT_LAYER.to_owned(),
        prim_path: "/World/Pump_01".to_owned(),
        status: ProfileMigrationMappingStatus::Reconciled,
        prior_key: Some(pump_key.clone()),
        current_key: Some(pump_key),
        prior_type_key: None,
        current_type_key: None,
        reason: "reconciled authored identity metadata to active profile".to_owned(),
    }];

    let result = compare_derived_indices(&baseline, &target, &TypedDiffConfig::default())
        .expect("comparison succeeds");
    assert_eq!(result.summary.instances.modified, 0);
    assert_eq!(result.summary.instances.unchanged, 1);
    assert_eq!(result.summary.migration_reconciled_count, 1);
    assert_eq!(result.summary.migration_only_change_count, 1);
    let migration = result
        .profile_migration
        .as_ref()
        .expect("profile_migration must be present");
    assert_eq!(migration.reconciled_count, 1);
    assert_eq!(
        migration.prior_profile_id.as_deref(),
        Some("revit_upgrade_sample")
    );
    assert_eq!(migration.prior_profile_hash, Some(digest(59)));
}
