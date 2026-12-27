use std::collections::{BTreeSet, HashSet};

use usd_model::{
    COMPARISON_ENGINE_RECIPE_VERSION, COMPARISON_RESULT_SCHEMA_VERSION, CanonicalValue,
    CategoryCounts, ChangeCategory, ChangeCategorySet, ChangePresence, ComparisonDiagnostic,
    ComparisonIdentity, ComparisonRecipe, ComparisonSide, ComparisonSummary, CompositionArcKind,
    DEFAULT_GEOMETRY_TOLERANCE_NANOMETERS, DERIVED_EXTRACTION_RECIPE_VERSION,
    DERIVED_INDEX_SCHEMA_VERSION, DependencyNodeRef, EngineeringEntityChange, EngineeringEntityKey,
    EngineeringRole, FieldMetadataDelta, GenericTechnicalChange, GeometryComparisonMode,
    GeometryEquivalenceConfig, GeometryEquivalenceMethod, GeometryEquivalenceOutcome,
    GeometryEquivalenceRecord, HashDigest, ImpactCause, ImpactCauseKind, ImpactedOccurrence,
    MeasurementMetadata, OccurrenceEngineeringBinding, PhysicalOccurrenceKey, PresenceCounts,
    ProfileMigrationEntry, ProfileMigrationMappingStatus, ProfileMigrationSummary,
    SemanticComparisonResult, SharedMaterialChange, SourceDocumentScope, StageLayerChange,
    TechnicalChangeKind, TechnicalChangeRecord, TechnicalScopeKind, TechnicalSpecKey,
    TechnicalSpecKind, TechnicalSpecRecord, TemporalChangeDetail, TemporalQualifier,
    UncertainImpactReason, UncertainImpactRecord,
};

fn digest(seed: u8) -> HashDigest {
    HashDigest::new([seed; 32])
}

fn scope(name: &str) -> SourceDocumentScope {
    SourceDocumentScope::try_new(name).expect("valid source document scope")
}

fn eng_key(role: EngineeringRole, id: &str) -> EngineeringEntityKey {
    EngineeringEntityKey::try_new(scope("model:main"), "revit", role, id)
        .expect("valid engineering key")
}

fn spec_key(layer_id: &str, path: &str, kind: TechnicalSpecKind) -> TechnicalSpecKey {
    TechnicalSpecKey::try_new(layer_id, path, kind).expect("valid technical spec key")
}

fn base_recipe() -> ComparisonRecipe {
    ComparisonRecipe {
        engine_recipe_version: COMPARISON_ENGINE_RECIPE_VERSION,
        schema_version: COMPARISON_RESULT_SCHEMA_VERSION,
        profile_id: Some("revit_profile".to_owned()),
        profile_version: Some("1.0.0".to_owned()),
        profile_hash: Some(digest(11)),
        semantic_config_hash: digest(12),
        extraction_recipe_version: DERIVED_EXTRACTION_RECIPE_VERSION,
        derived_index_schema_version: DERIVED_INDEX_SCHEMA_VERSION,
        geometry: GeometryEquivalenceConfig::default(),
        collect_field_details: true,
        include_representation_order_changes: false,
    }
}

fn base_identity() -> ComparisonIdentity {
    ComparisonIdentity {
        baseline_index_id: digest(1),
        target_index_id: digest(2),
        baseline_source_proof_hash: digest(3),
        target_source_proof_hash: digest(4),
        baseline_revision_id: "rev-0001".to_owned(),
        target_revision_id: "rev-0002".to_owned(),
        baseline_is_dirty_working: false,
        target_is_dirty_working: true,
        recipe: base_recipe(),
    }
}

#[test]
fn change_presence_helpers_and_serde_round_trip() {
    let cases = [
        (ChangePresence::Created, "created"),
        (ChangePresence::Deleted, "deleted"),
        (ChangePresence::Modified, "modified"),
        (ChangePresence::Unchanged, "unchanged"),
    ];
    for (presence, expected_str) in cases {
        assert_eq!(presence.as_str(), expected_str);
        assert_eq!(presence.to_string(), expected_str);

        let json = serde_json::to_string(&presence).expect("serialize ChangePresence");
        assert_eq!(json, format!("\"{expected_str}\""));
        let decoded: ChangePresence =
            serde_json::from_str(&json).expect("deserialize ChangePresence");
        assert_eq!(decoded, presence);
    }
}

#[test]
fn change_category_bits_names_and_serde_are_complete_and_unique() {
    assert_eq!(ChangeCategory::ALL.len(), 13);

    let mut seen_bits = BTreeSet::new();
    let mut seen_names = BTreeSet::new();
    for category in ChangeCategory::ALL {
        let bit = category.bit();
        assert_eq!(
            bit.count_ones(),
            1,
            "category {} must have a single bit",
            category.as_str()
        );
        assert!(seen_bits.insert(bit), "duplicate bit for {category}");

        let name = category.as_str();
        assert!(seen_names.insert(name), "duplicate name {name}");
        assert_eq!(category.to_string(), name);

        let json = serde_json::to_string(&category).expect("serialize ChangeCategory");
        assert_eq!(json, format!("\"{name}\""));
        let decoded: ChangeCategory =
            serde_json::from_str(&json).expect("deserialize ChangeCategory");
        assert_eq!(decoded, category);
    }
}

#[test]
fn change_category_set_supports_non_additive_ops_and_strict_serde() {
    let empty = ChangeCategorySet::empty();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.iter().collect::<Vec<_>>(), Vec::new());

    let mut set = ChangeCategorySet::from_category(ChangeCategory::Other);
    set.insert(ChangeCategory::Transform);
    set.insert(ChangeCategory::Properties);
    // Inserting an already-present category is idempotent.
    set.insert(ChangeCategory::Transform);
    set.insert(ChangeCategory::Geometry);

    assert_eq!(set.len(), 4);
    assert!(!set.is_empty());
    assert!(set.contains(ChangeCategory::Transform));
    assert!(set.contains(ChangeCategory::Geometry));
    assert!(set.contains(ChangeCategory::Properties));
    assert!(set.contains(ChangeCategory::Other));
    assert!(!set.contains(ChangeCategory::Appearance));
    assert_eq!(
        ChangeCategorySet::from(ChangeCategory::Geometry),
        ChangeCategorySet::from_category(ChangeCategory::Geometry)
    );

    // Iteration and serialization follow deterministic canonical order regardless of insertion order.
    let ordered: Vec<ChangeCategory> = set.iter().collect();
    assert_eq!(
        ordered,
        vec![
            ChangeCategory::Transform,
            ChangeCategory::Geometry,
            ChangeCategory::Properties,
            ChangeCategory::Other,
        ]
    );

    let json = serde_json::to_string(&set).expect("serialize ChangeCategorySet");
    assert_eq!(json, r#"["transform","geometry","properties","other"]"#);

    let round_tripped: ChangeCategorySet =
        serde_json::from_str(&json).expect("deserialize ChangeCategorySet");
    assert_eq!(round_tripped, set);

    // Unsorted unique input normalizes into the same set and re-serializes sorted.
    let unsorted_decoded: ChangeCategorySet =
        serde_json::from_str(r#"["other","transform"]"#).expect("deserialize unsorted unique set");
    assert_eq!(
        serde_json::to_string(&unsorted_decoded).expect("re-serialize normalized set"),
        r#"["transform","other"]"#
    );

    // Empty JSON array deserializes to empty set.
    let empty_decoded: ChangeCategorySet =
        serde_json::from_str("[]").expect("deserialize empty ChangeCategorySet");
    assert_eq!(empty_decoded, ChangeCategorySet::empty());

    // Set containing all 13 categories preserves canonical order.
    let mut full = ChangeCategorySet::empty();
    for &category in ChangeCategory::ALL.iter().rev() {
        full.insert(category);
    }
    assert_eq!(full.len(), ChangeCategory::ALL.len());
    assert_eq!(
        full.iter().collect::<Vec<_>>(),
        ChangeCategory::ALL.to_vec()
    );

    // Duplicate entries are rejected.
    let dup_err = serde_json::from_str::<ChangeCategorySet>(r#"["transform","transform"]"#)
        .expect_err("duplicate change category must be rejected");
    assert!(
        dup_err.to_string().contains("duplicate change category"),
        "unexpected duplicate error: {dup_err}"
    );

    // Unknown entries are rejected.
    serde_json::from_str::<ChangeCategorySet>(r#"["not_a_category"]"#)
        .expect_err("unknown change category must be rejected");
}

#[test]
fn comparison_enums_match_as_str_display_and_snake_case_serde() {
    let temporal = [
        (TemporalQualifier::TimeSamplesAdded, "time_samples_added"),
        (
            TemporalQualifier::TimeSamplesRemoved,
            "time_samples_removed",
        ),
        (
            TemporalQualifier::TimeSamplesModified,
            "time_samples_modified",
        ),
        (TemporalQualifier::SplineModified, "spline_modified"),
        (
            TemporalQualifier::InterpolationModified,
            "interpolation_modified",
        ),
        (
            TemporalQualifier::VariabilityModified,
            "variability_modified",
        ),
        (
            TemporalQualifier::StageTimingModified,
            "stage_timing_modified",
        ),
    ];
    for (variant, expected) in temporal {
        assert_eq!(variant.as_str(), expected);
        assert_eq!(variant.to_string(), expected);
        let json = serde_json::to_string(&variant).expect("serialize TemporalQualifier");
        assert_eq!(json, format!("\"{expected}\""));
        assert_eq!(
            serde_json::from_str::<TemporalQualifier>(&json)
                .expect("deserialize TemporalQualifier"),
            variant
        );
    }

    let scopes = [
        (
            TechnicalScopeKind::EngineeringInstance,
            "engineering_instance",
        ),
        (TechnicalScopeKind::EngineeringType, "engineering_type"),
        (TechnicalScopeKind::SharedMaterial, "shared_material"),
        (
            TechnicalScopeKind::StageOrLayerMetadata,
            "stage_or_layer_metadata",
        ),
        (TechnicalScopeKind::GenericTechnical, "generic_technical"),
        (
            TechnicalScopeKind::UnresolvedIdentity,
            "unresolved_identity",
        ),
    ];
    for (variant, expected) in scopes {
        assert_eq!(variant.as_str(), expected);
        assert_eq!(variant.to_string(), expected);
        let json = serde_json::to_string(&variant).expect("serialize TechnicalScopeKind");
        assert_eq!(json, format!("\"{expected}\""));
        assert_eq!(
            serde_json::from_str::<TechnicalScopeKind>(&json)
                .expect("deserialize TechnicalScopeKind"),
            variant
        );
    }

    let kinds = [
        (TechnicalChangeKind::SpecAdded, "spec_added"),
        (TechnicalChangeKind::SpecRemoved, "spec_removed"),
        (
            TechnicalChangeKind::SpecMetadataChanged,
            "spec_metadata_changed",
        ),
        (TechnicalChangeKind::FieldAdded, "field_added"),
        (TechnicalChangeKind::FieldRemoved, "field_removed"),
        (
            TechnicalChangeKind::FieldValueChanged,
            "field_value_changed",
        ),
        (
            TechnicalChangeKind::OrderedListChanged,
            "ordered_list_changed",
        ),
        (
            TechnicalChangeKind::TimeSamplesChanged,
            "time_samples_changed",
        ),
        (
            TechnicalChangeKind::RepresentationOrderOnly,
            "representation_order_only",
        ),
        (
            TechnicalChangeKind::StageUnitContextChanged,
            "stage_unit_context_changed",
        ),
    ];
    for (variant, expected) in kinds {
        assert_eq!(variant.as_str(), expected);
        assert_eq!(variant.to_string(), expected);
        let json = serde_json::to_string(&variant).expect("serialize TechnicalChangeKind");
        assert_eq!(json, format!("\"{expected}\""));
        assert_eq!(
            serde_json::from_str::<TechnicalChangeKind>(&json)
                .expect("deserialize TechnicalChangeKind"),
            variant
        );
    }

    let sides = [
        (ComparisonSide::Baseline, "baseline"),
        (ComparisonSide::Target, "target"),
        (ComparisonSide::Both, "both"),
    ];
    for (variant, expected) in sides {
        assert_eq!(variant.as_str(), expected);
        assert_eq!(variant.to_string(), expected);
        let json = serde_json::to_string(&variant).expect("serialize ComparisonSide");
        assert_eq!(json, format!("\"{expected}\""));
        assert_eq!(
            serde_json::from_str::<ComparisonSide>(&json).expect("deserialize ComparisonSide"),
            variant
        );
    }
}

#[test]
fn comparison_recipe_canonical_key_is_injective() {
    let base = base_recipe();
    let base_key = base.to_canonical_key();

    // Distinguishes None vs Some("") across optional string fields.
    let mut none_profile_id = base.clone();
    none_profile_id.profile_id = None;
    let mut empty_profile_id = base.clone();
    empty_profile_id.profile_id = Some(String::new());
    assert_ne!(
        none_profile_id.to_canonical_key(),
        empty_profile_id.to_canonical_key()
    );

    let mut none_profile_version = base.clone();
    none_profile_version.profile_version = None;
    let mut empty_profile_version = base.clone();
    empty_profile_version.profile_version = Some(String::new());
    assert_ne!(
        none_profile_version.to_canonical_key(),
        empty_profile_version.to_canonical_key()
    );

    // Distinguishes None vs Some(digest) on profile_hash.
    let mut none_profile_hash = base.clone();
    none_profile_hash.profile_hash = None;
    assert_ne!(base_key, none_profile_hash.to_canonical_key());

    // Resists delimiter-injection collisions across adjacent string fields.
    let mut trap_a = base.clone();
    trap_a.profile_id = Some("a:1:b".to_owned());
    trap_a.profile_version = Some("c".to_owned());

    let mut trap_b = base.clone();
    trap_b.profile_id = Some("a".to_owned());
    trap_b.profile_version = Some("1:b:c".to_owned());

    assert_ne!(trap_a.to_canonical_key(), trap_b.to_canonical_key());

    // Sensitivity to numeric, tolerance, and boolean fields.
    let mut diff_engine = base.clone();
    diff_engine.engine_recipe_version += 1;
    assert_ne!(base_key, diff_engine.to_canonical_key());

    let mut diff_tolerance = base.clone();
    diff_tolerance.geometry.tolerance_nanometers += 1;
    assert_ne!(base_key, diff_tolerance.to_canonical_key());

    let mut diff_mode = base.clone();
    diff_mode.geometry.mode = GeometryComparisonMode::ExactSignatureOnly;
    assert_ne!(base_key, diff_mode.to_canonical_key());

    let mut diff_details = base.clone();
    diff_details.collect_field_details = !base.collect_field_details;
    assert_ne!(base_key, diff_details.to_canonical_key());

    let mut diff_order = base;
    diff_order.include_representation_order_changes =
        !diff_order.include_representation_order_changes;
    assert_ne!(base_key, diff_order.to_canonical_key());
}

#[test]
fn comparison_identity_canonical_key_is_injective() {
    let base = base_identity();
    let base_key = base.to_canonical_key();

    // Delimiter-injection trap between baseline_revision_id and target_revision_id.
    let mut trap_a = base.clone();
    trap_a.baseline_revision_id = "rev:2:x".to_owned();
    trap_a.target_revision_id = "y".to_owned();

    let mut trap_b = base.clone();
    trap_b.baseline_revision_id = "rev".to_owned();
    trap_b.target_revision_id = "2:x:y".to_owned();

    assert_ne!(trap_a.to_canonical_key(), trap_b.to_canonical_key());

    // Dirty flag sensitivity.
    let mut flipped_dirty = base.clone();
    flipped_dirty.baseline_is_dirty_working = true;
    assert_ne!(base_key, flipped_dirty.to_canonical_key());

    // Index ID sensitivity.
    let mut diff_target_index = base.clone();
    diff_target_index.target_index_id = digest(99);
    assert_ne!(base_key, diff_target_index.to_canonical_key());

    // Recipe sensitivity propagates through ComparisonIdentity.
    let mut diff_recipe = base.clone();
    diff_recipe.recipe.collect_field_details = false;
    assert_ne!(base_key, diff_recipe.to_canonical_key());

    let mut diff_geometry_mode = base.clone();
    diff_geometry_mode.recipe.geometry.mode = GeometryComparisonMode::ExactSignatureOnly;
    assert_ne!(base_key, diff_geometry_mode.to_canonical_key());

    let mut diff_geometry_tolerance = base;
    diff_geometry_tolerance.recipe.geometry.tolerance_nanometers += 1;
    assert_ne!(base_key, diff_geometry_tolerance.to_canonical_key());
}

#[test]
fn geometry_config_defaults_and_summary_counts_behave_accurately() {
    assert_eq!(COMPARISON_RESULT_SCHEMA_VERSION, 2);
    assert_eq!(COMPARISON_ENGINE_RECIPE_VERSION, 2);

    assert_eq!(
        GeometryComparisonMode::default(),
        GeometryComparisonMode::ProgressiveEquivalence
    );

    let cfg = GeometryEquivalenceConfig::default();
    assert_eq!(
        cfg.tolerance_nanometers,
        DEFAULT_GEOMETRY_TOLERANCE_NANOMETERS
    );
    assert_eq!(cfg.mode, GeometryComparisonMode::ProgressiveEquivalence);
    assert_eq!(cfg.mode.as_str(), "progressive_equivalence");
    assert_eq!(cfg.mode.to_string(), "progressive_equivalence");

    for (mode, expected) in [
        (
            GeometryComparisonMode::ExactSignatureOnly,
            "exact_signature_only",
        ),
        (
            GeometryComparisonMode::ProgressiveEquivalence,
            "progressive_equivalence",
        ),
    ] {
        assert_eq!(mode.as_str(), expected);
        assert_eq!(mode.to_string(), expected);
        let json = serde_json::to_string(&mode).expect("serialize GeometryComparisonMode");
        assert_eq!(json, format!("\"{expected}\""));
        let decoded: GeometryComparisonMode =
            serde_json::from_str(&json).expect("deserialize GeometryComparisonMode");
        assert_eq!(decoded, mode);
    }

    let empty_summary = ComparisonSummary::default();
    assert_eq!(empty_summary.geometry_proven_equivalent_count, 0);
    assert_eq!(empty_summary.geometry_uncertain_count, 0);
    assert_eq!(empty_summary.impacted_occurrence_count, 0);
    assert_eq!(empty_summary.direct_impacted_occurrence_count, 0);
    assert_eq!(empty_summary.indirect_impacted_occurrence_count, 0);
    assert_eq!(empty_summary.uncertain_impact_count, 0);

    let mut presence = PresenceCounts::default();
    presence.record(ChangePresence::Created);
    presence.record(ChangePresence::Deleted);
    presence.record(ChangePresence::Modified);
    presence.record(ChangePresence::Modified);
    presence.record(ChangePresence::Unchanged);
    assert_eq!(presence.created, 1);
    assert_eq!(presence.deleted, 1);
    assert_eq!(presence.modified, 2);
    assert_eq!(presence.unchanged, 1);

    let mut categories = CategoryCounts::default();
    let mut multi = ChangeCategorySet::from_category(ChangeCategory::Transform);
    multi.insert(ChangeCategory::Geometry);
    multi.insert(ChangeCategory::Type);
    // One entity with 3 categories increments each category independently (non-additive).
    categories.record_categories(multi, true);
    categories.increment(ChangeCategory::Transform);
    assert_eq!(categories.transform, 2);
    assert_eq!(categories.geometry, 1);
    assert_eq!(categories.type_change, 1);
    assert_eq!(categories.properties, 0);
    assert_eq!(categories.temporal_modified, 1);

    let json = serde_json::to_value(&categories).expect("serialize CategoryCounts");
    assert_eq!(json["type"], 1);
    assert_eq!(json["transform"], 2);
    assert_eq!(json["temporal_modified"], 1);
    let decoded: CategoryCounts = serde_json::from_value(json).expect("deserialize CategoryCounts");
    assert_eq!(decoded, categories);

    // Every ChangeCategory maps to its own counter and matching snake_case JSON key.
    let mut all_counts = CategoryCounts::default();
    let mut all_set = ChangeCategorySet::empty();
    for category in ChangeCategory::ALL {
        all_set.insert(category);
    }
    all_counts.record_categories(all_set, false);
    assert_eq!(all_counts.temporal_modified, 0);
    let all_json = serde_json::to_value(&all_counts).expect("serialize full CategoryCounts");
    for category in ChangeCategory::ALL {
        assert_eq!(all_json[category.as_str()], 1);
    }
}

#[test]
fn semantic_comparison_result_round_trips_and_checks_identity() {
    let identity = base_identity();
    let instance_key = eng_key(EngineeringRole::Instance, "PUMP-001");
    let type_key = eng_key(EngineeringRole::Type, "TYPE-PUMP-A");
    let attr_spec = spec_key(
        "model.usda",
        "/World/Pump_001.xformOp:translate",
        TechnicalSpecKind::Attribute,
    );

    let mut instance_categories = ChangeCategorySet::from_category(ChangeCategory::Transform);
    instance_categories.insert(ChangeCategory::Properties);

    let instance_change = EngineeringEntityChange {
        key: instance_key.clone(),
        role: EngineeringRole::Instance,
        presence: ChangePresence::Modified,
        categories: instance_categories,
        temporal_qualifiers: vec![TemporalQualifier::TimeSamplesModified],
        old_display_name: Some("Pump 1".to_owned()),
        new_display_name: Some("Main Pump 1".to_owned()),
        old_prim_path: Some("/World/Pump_001".to_owned()),
        new_prim_path: Some("/World/Pump_001".to_owned()),
        old_type_key: Some(type_key.clone()),
        new_type_key: Some(type_key.clone()),
        technical_change_ids: vec![1],
        metadata_changes: vec![FieldMetadataDelta {
            field_name: "flowRate".to_owned(),
            old_value: Some(CanonicalValue::Real(10.0)),
            new_value: Some(CanonicalValue::Real(12.5)),
            old_measurement: Some(MeasurementMetadata::new(
                "volumetric_flow_rate",
                "m3/s",
                Some("L/s".to_owned()),
            )),
            new_measurement: Some(MeasurementMetadata::new(
                "volumetric_flow_rate",
                "m3/s",
                Some("L/s".to_owned()),
            )),
        }],
    };
    assert_eq!(instance_change.presence, ChangePresence::Modified);

    let unchanged_type = EngineeringEntityChange {
        key: type_key.clone(),
        role: EngineeringRole::Type,
        presence: ChangePresence::Unchanged,
        categories: ChangeCategorySet::empty(),
        temporal_qualifiers: Vec::new(),
        old_display_name: Some("Pump Type A".to_owned()),
        new_display_name: Some("Pump Type A".to_owned()),
        old_prim_path: None,
        new_prim_path: None,
        old_type_key: None,
        new_type_key: None,
        technical_change_ids: Vec::new(),
        metadata_changes: Vec::new(),
    };
    assert_eq!(unchanged_type.presence, ChangePresence::Unchanged);

    let technical_record = TechnicalChangeRecord {
        id: 1,
        scope: TechnicalScopeKind::EngineeringInstance,
        spec_key: attr_spec.clone(),
        prim_path: "/World/Pump_001".to_owned(),
        field_name: Some("xformOp:translate".to_owned()),
        change_kind: TechnicalChangeKind::TimeSamplesChanged,
        category: ChangeCategory::Transform,
        temporal: Some(TemporalChangeDetail {
            qualifiers: vec![
                TemporalQualifier::TimeSamplesAdded,
                TemporalQualifier::TimeSamplesModified,
            ],
            added_time_codes: vec![24.0],
            removed_time_codes: Vec::new(),
            modified_time_codes: vec![0.0],
            old_interpolation: Some("linear".to_owned()),
            new_interpolation: Some("held".to_owned()),
        }),
        usd_type_name_before: Some("double3".to_owned()),
        usd_type_name_after: Some("double3".to_owned()),
        old_value: Some(CanonicalValue::NumberArray(vec![0.0, 0.0, 0.0])),
        new_value: Some(CanonicalValue::NumberArray(vec![1.0, 2.0, 3.0])),
        old_ordered_targets: Vec::new(),
        new_ordered_targets: Vec::new(),
        old_measurement: None,
        new_measurement: None,
        attributed_engineering_key: Some(instance_key.clone()),
        engineering_suppressed: false,
        classification_reason: "xformOp attribute maps to transform category".to_owned(),
    };

    let mut summary = ComparisonSummary::default();
    summary.instances.record(ChangePresence::Modified);
    summary
        .instance_categories
        .record_categories(instance_categories, true);
    summary.types.record(ChangePresence::Unchanged);
    summary.shared_materials.record(ChangePresence::Modified);
    summary.stage_and_layers.record(ChangePresence::Modified);
    summary.generic_technical.record(ChangePresence::Created);
    summary.technical_change_count = 1;
    summary.diagnostic_count = 10;
    summary.geometry_proven_equivalent_count = 1;
    summary.geometry_uncertain_count = 1;
    summary.impacted_occurrence_count = 1;
    summary.direct_impacted_occurrence_count = 1;
    summary.indirect_impacted_occurrence_count = 1;
    summary.uncertain_impact_count = 1;
    summary.migration_reconciled_count = 1;
    summary.migration_unresolved_count = 1;
    summary.migration_only_change_count = 1;

    let diagnostics = vec![
        ComparisonDiagnostic::AmbiguousEngineeringIdentity {
            key: instance_key.clone(),
            side: ComparisonSide::Target,
            reason: "duplicate identity claim".to_owned(),
        },
        ComparisonDiagnostic::UnclassifiedField {
            spec_key: attr_spec.clone(),
            field_name: "custom:unknown".to_owned(),
            reason: "no category rule matched".to_owned(),
        },
        ComparisonDiagnostic::UnsupportedValuePreserved {
            spec_key: attr_spec,
            field_name: "custom:blob".to_owned(),
            side: ComparisonSide::Both,
            detail: "preserved as raw string".to_owned(),
        },
        ComparisonDiagnostic::GenericPathRenameNotAutoMatched {
            removed_prim_path: "/World/OldHelper".to_owned(),
            added_prim_path: "/World/NewHelper".to_owned(),
            detail: "generic prims are matched strictly by path".to_owned(),
        },
        ComparisonDiagnostic::UnknownTypeAttribution {
            instance_key: instance_key.clone(),
            side: ComparisonSide::Baseline,
            reason: "missing type attribute".to_owned(),
        },
        ComparisonDiagnostic::InvalidEngineeringMetadata {
            layer_id: "model.usda".to_owned(),
            prim_path: "/World/Malformed".to_owned(),
            side: ComparisonSide::Target,
            reason: "customData.nemeton.role is missing".to_owned(),
        },
        ComparisonDiagnostic::UncertainDependency {
            prim_path: "/World/Pump_001".to_owned(),
            side: ComparisonSide::Baseline,
            detail: "external reference could not be resolved".to_owned(),
        },
        ComparisonDiagnostic::GeometryEquivalenceUncertain {
            layer_id: "model.usda".to_owned(),
            baseline_prim_path: "/World/Pump_001/Body".to_owned(),
            target_prim_path: "/World/Pump_001/Body".to_owned(),
            reason: "non-manifold mesh prevented bidirectional surface proof".to_owned(),
        },
        ComparisonDiagnostic::UnattributedSharedGeometryChange {
            instance_keys: vec![instance_key.clone()],
            detail: "shared geometry prim changed without a verified type owner".to_owned(),
        },
        ComparisonDiagnostic::ProfileMigrationUnresolved {
            layer_id: "model.usda".to_owned(),
            prim_path: "/World/Pump_002".to_owned(),
            side: ComparisonSide::Baseline,
            reason: "native identity attribute missing under active profile".to_owned(),
        },
    ];

    let mut sorted_diagnostics = diagnostics.clone();
    sorted_diagnostics.reverse();
    sorted_diagnostics.sort();
    assert_eq!(sorted_diagnostics, diagnostics);

    let expected_kinds = [
        "ambiguous_engineering_identity",
        "unclassified_field",
        "unsupported_value_preserved",
        "generic_path_rename_not_auto_matched",
        "unknown_type_attribution",
        "invalid_engineering_metadata",
        "uncertain_dependency",
        "geometry_equivalence_uncertain",
        "unattributed_shared_geometry_change",
        "profile_migration_unresolved",
    ];
    for (diagnostic, expected_kind) in diagnostics.iter().zip(expected_kinds) {
        let value = serde_json::to_value(diagnostic).expect("serialize ComparisonDiagnostic");
        assert_eq!(value["kind"], expected_kind);
        let decoded: ComparisonDiagnostic =
            serde_json::from_value(value).expect("deserialize ComparisonDiagnostic");
        assert_eq!(&decoded, diagnostic);
    }

    let occurrence_key = PhysicalOccurrenceKey::try_new(
        vec!["/World/Mechanical".to_owned()],
        "/World/Pump_001",
        None,
    )
    .expect("valid physical occurrence key");

    let geometry_evaluations = vec![GeometryEquivalenceRecord {
        layer_id: "model.usda".to_owned(),
        baseline_prim_path: "/World/Pump_001/Body".to_owned(),
        target_prim_path: "/World/Pump_001/Body".to_owned(),
        schema_type: Some("Mesh".to_owned()),
        attributed_engineering_key: Some(instance_key.clone()),
        tolerance_nanometers: DEFAULT_GEOMETRY_TOLERANCE_NANOMETERS,
        outcome: GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::CanonicalMeshFaceSignature,
            max_observed_deviation_nanometers: 1_500,
        },
        technical_change_ids: vec![1],
    }];

    let impacted_occurrences = vec![ImpactedOccurrence {
        key: occurrence_key.clone(),
        prim_path: "/World/Pump_001".to_owned(),
        binding: OccurrenceEngineeringBinding::VerifiedInstance {
            key: instance_key.clone(),
        },
        owning_engineering_key: Some(instance_key.clone()),
        type_key: Some(type_key.clone()),
        is_direct: true,
        is_indirect: true,
        effective_world_transform_changed: true,
        effective_material_changed: true,
        causes: vec![
            ImpactCause {
                kind: ImpactCauseKind::DirectInstanceChange {
                    instance_key: instance_key.clone(),
                    categories: instance_categories,
                },
                is_direct: true,
                hop_depth: 0,
            },
            ImpactCause {
                kind: ImpactCauseKind::SharedMaterialChange {
                    layer_id: "materials.usda".to_owned(),
                    material_prim_path: "/World/Looks/Steel".to_owned(),
                    categories: ChangeCategorySet::from_category(ChangeCategory::Appearance),
                },
                is_direct: false,
                hop_depth: 1,
            },
        ],
    }];

    let uncertain_impacts = vec![UncertainImpactRecord {
        occurrence_key: Some(occurrence_key),
        prim_path: "/World/Pump_001".to_owned(),
        owning_engineering_key: Some(instance_key),
        reason: UncertainImpactReason::UncertainGeometryEquivalence {
            layer_id: "model.usda".to_owned(),
            prim_path: "/World/Pump_001/Body".to_owned(),
            reason: "non-manifold mesh prevented bidirectional surface proof".to_owned(),
        },
    }];

    let result = SemanticComparisonResult {
        identity: identity.clone(),
        summary,
        engineering_instances: vec![instance_change],
        engineering_types: vec![unchanged_type],
        shared_materials: vec![SharedMaterialChange {
            layer_id: "materials.usda".to_owned(),
            material_prim_path: "/World/Looks/Steel".to_owned(),
            presence: ChangePresence::Modified,
            categories: ChangeCategorySet::from_category(ChangeCategory::Appearance),
            temporal_qualifiers: Vec::new(),
            technical_change_ids: vec![2],
        }],
        stage_and_layer_changes: vec![StageLayerChange {
            layer_id: "root.usda".to_owned(),
            presence: ChangePresence::Modified,
            categories: ChangeCategorySet::from_category(ChangeCategory::Other),
            temporal_qualifiers: vec![TemporalQualifier::StageTimingModified],
            technical_change_ids: vec![3],
        }],
        generic_technical_changes: vec![GenericTechnicalChange {
            layer_id: "model.usda".to_owned(),
            prim_path: "/World/HelperXform".to_owned(),
            presence: ChangePresence::Created,
            categories: ChangeCategorySet::from_category(ChangeCategory::Hierarchy),
            temporal_qualifiers: Vec::new(),
            technical_change_ids: vec![4],
        }],
        technical_changes: vec![technical_record],
        geometry_evaluations,
        impacted_occurrences,
        uncertain_impacts,
        diagnostics,
        fast_path_unchanged: false,
        profile_migration: Some(ProfileMigrationSummary {
            prior_profile_id: Some("revit_profile".to_owned()),
            prior_profile_version: Some("1.0.0".to_owned()),
            prior_profile_hash: Some(digest(10)),
            active_profile_id: Some("revit_profile".to_owned()),
            active_profile_version: Some("2.0.0".to_owned()),
            active_profile_hash: Some(digest(11)),
            preserved_count: 1,
            reconciled_count: 1,
            boundary_added_count: 0,
            boundary_removed_count: 0,
            unresolved_count: 1,
            entries: vec![ProfileMigrationEntry {
                layer_id: "model.usda".to_owned(),
                prim_path: "/World/Pump_001".to_owned(),
                status: ProfileMigrationMappingStatus::Reconciled,
                prior_key: Some(eng_key(EngineeringRole::Instance, "OLD-001")),
                current_key: Some(eng_key(EngineeringRole::Instance, "PUMP-001")),
                prior_type_key: None,
                current_type_key: Some(eng_key(EngineeringRole::Type, "TYPE-PUMP-A")),
                reason: "reconciled to upgraded profile selector".to_owned(),
            }],
            diagnostics: vec!["one unresolved prim".to_owned()],
        }),
    };

    assert!(
        result
            .profile_migration
            .as_ref()
            .expect("profile migration summary present")
            .has_migration_effects()
    );

    assert!(result.matches_identity(&identity));
    let mut different_identity = identity;
    different_identity.target_is_dirty_working = false;
    assert!(!result.matches_identity(&different_identity));

    let json = serde_json::to_string(&result).expect("serialize SemanticComparisonResult");
    let decoded: SemanticComparisonResult =
        serde_json::from_str(&json).expect("deserialize SemanticComparisonResult");
    assert_eq!(decoded, result);
}

#[test]
fn technical_spec_record_deserializes_with_missing_authored_prim_children() {
    let key = spec_key("legacy.usda", "/World", TechnicalSpecKind::Prim);
    let legacy_json = serde_json::json!({
        "key": key,
        "prim_path": "/World",
        "specifier": "def",
        "type_name": "Xform",
        "kind": "group",
        "fields": {},
        "signature": digest(5),
    });
    let decoded: TechnicalSpecRecord =
        serde_json::from_value(legacy_json).expect("backward-compatible TechnicalSpecRecord");
    assert!(decoded.authored_prim_children.is_empty());
}

#[test]
fn change_category_set_supports_total_ordering_and_hashing() {
    let empty = ChangeCategorySet::empty();
    let transform_only = ChangeCategorySet::from_category(ChangeCategory::Transform);
    let geometry_only = ChangeCategorySet::from_category(ChangeCategory::Geometry);
    let mut both = transform_only;
    both.insert(ChangeCategory::Geometry);

    let ordered = vec![empty, transform_only, geometry_only, both];
    let mut sorted = vec![both, geometry_only, empty, transform_only];
    sorted.sort();
    assert_eq!(sorted, ordered);

    let btree: BTreeSet<ChangeCategorySet> = sorted.iter().copied().collect();
    assert_eq!(btree.into_iter().collect::<Vec<_>>(), ordered);

    let mut hashed = HashSet::new();
    for set in &ordered {
        assert!(
            hashed.insert(*set),
            "each distinct category set must hash uniquely"
        );
    }
    assert_eq!(hashed.len(), ordered.len());
}

#[test]
fn geometry_equivalence_contracts_round_trip_and_order_deterministically() {
    let methods = [
        (
            GeometryEquivalenceMethod::CanonicalPrimitiveParameters,
            "canonical_primitive_parameters",
        ),
        (
            GeometryEquivalenceMethod::CanonicalMeshFaceSignature,
            "canonical_mesh_face_signature",
        ),
        (
            GeometryEquivalenceMethod::CanonicalPolylineSignature,
            "canonical_polyline_signature",
        ),
        (
            GeometryEquivalenceMethod::BidirectionalSurfaceEquivalence,
            "bidirectional_surface_equivalence",
        ),
        (
            GeometryEquivalenceMethod::BidirectionalCurveEquivalence,
            "bidirectional_curve_equivalence",
        ),
    ];

    let mut method_values = Vec::new();
    for (method, expected) in methods {
        assert_eq!(method.as_str(), expected);
        assert_eq!(method.to_string(), expected);
        let json = serde_json::to_string(&method).expect("serialize GeometryEquivalenceMethod");
        assert_eq!(json, format!("\"{expected}\""));
        let decoded: GeometryEquivalenceMethod =
            serde_json::from_str(&json).expect("deserialize GeometryEquivalenceMethod");
        assert_eq!(decoded, method);
        method_values.push(method);
    }

    let mut sorted_methods = method_values.clone();
    sorted_methods.reverse();
    sorted_methods.sort();
    assert_eq!(sorted_methods, method_values);

    let outcomes = vec![
        GeometryEquivalenceOutcome::ExactEqual,
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::CanonicalPrimitiveParameters,
            max_observed_deviation_nanometers: 0,
        },
        GeometryEquivalenceOutcome::ProvenEquivalent {
            method: GeometryEquivalenceMethod::BidirectionalSurfaceEquivalence,
            max_observed_deviation_nanometers: 42_000,
        },
        GeometryEquivalenceOutcome::Changed {
            reason: "surface deviation exceeded tolerance".to_owned(),
            observed_deviation_nanometers: Some(250_000),
        },
        GeometryEquivalenceOutcome::Uncertain {
            reason: "unsupported curve basis".to_owned(),
        },
    ];
    let expected_outcome_kinds = [
        "exact_equal",
        "proven_equivalent",
        "proven_equivalent",
        "changed",
        "uncertain",
    ];
    for (outcome, expected_kind) in outcomes.iter().zip(expected_outcome_kinds) {
        let value = serde_json::to_value(outcome).expect("serialize GeometryEquivalenceOutcome");
        assert_eq!(value["kind"], expected_kind);
        let decoded: GeometryEquivalenceOutcome =
            serde_json::from_value(value).expect("deserialize GeometryEquivalenceOutcome");
        assert_eq!(&decoded, outcome);
    }

    let mut sorted_outcomes = outcomes.clone();
    sorted_outcomes.reverse();
    sorted_outcomes.sort();
    assert_eq!(sorted_outcomes, outcomes);

    let record = GeometryEquivalenceRecord {
        layer_id: "geom.usda".to_owned(),
        baseline_prim_path: "/World/Wall_01/Mesh".to_owned(),
        target_prim_path: "/World/Wall_01/Mesh".to_owned(),
        schema_type: Some("Mesh".to_owned()),
        attributed_engineering_key: Some(eng_key(EngineeringRole::Instance, "WALL-01")),
        tolerance_nanometers: DEFAULT_GEOMETRY_TOLERANCE_NANOMETERS,
        outcome: GeometryEquivalenceOutcome::Changed {
            reason: "vertex displaced".to_owned(),
            observed_deviation_nanometers: Some(500_000),
        },
        technical_change_ids: vec![7, 8],
    };
    let record_json = serde_json::to_string(&record).expect("serialize GeometryEquivalenceRecord");
    let decoded_record: GeometryEquivalenceRecord =
        serde_json::from_str(&record_json).expect("deserialize GeometryEquivalenceRecord");
    assert_eq!(decoded_record, record);
}

#[test]
fn dependency_impact_contracts_round_trip_and_order_deterministically() {
    let instance_key = eng_key(EngineeringRole::Instance, "BEAM-001");
    let type_key = eng_key(EngineeringRole::Type, "TYPE-BEAM-IPE200");
    let occurrence_key = PhysicalOccurrenceKey::try_new(
        vec!["/World/Structure".to_owned()],
        "/World/Beam_001",
        Some(3),
    )
    .expect("valid physical occurrence key");

    let cause_kinds = vec![
        ImpactCauseKind::DirectInstanceChange {
            instance_key: instance_key.clone(),
            categories: ChangeCategorySet::from_category(ChangeCategory::Transform),
        },
        ImpactCauseKind::SharedTypeChange {
            type_key: type_key.clone(),
            categories: ChangeCategorySet::from_category(ChangeCategory::Geometry),
        },
        ImpactCauseKind::SharedMaterialChange {
            layer_id: "materials.usda".to_owned(),
            material_prim_path: "/World/Looks/Steel".to_owned(),
            categories: ChangeCategorySet::from_category(ChangeCategory::Appearance),
        },
        ImpactCauseKind::ParentGroupChange {
            prim_path: "/World/Structure".to_owned(),
            categories: ChangeCategorySet::from_category(ChangeCategory::Transform),
        },
        ImpactCauseKind::CompositionChange {
            source_node: DependencyNodeRef::StagePrim {
                prim_path: "/World/Structure".to_owned(),
            },
            arc_kind: CompositionArcKind::Reference,
        },
        ImpactCauseKind::RelationshipChange {
            source_node: DependencyNodeRef::StagePrim {
                prim_path: "/World/Beam_001".to_owned(),
            },
            relationship_name: "material:binding".to_owned(),
        },
        ImpactCauseKind::StageUnitContextChange {
            field_name: "metersPerUnit".to_owned(),
        },
        ImpactCauseKind::DirectGenericChange {
            layer_id: "model.usda".to_owned(),
            prim_path: "/World/Helper".to_owned(),
            categories: ChangeCategorySet::from_category(ChangeCategory::Hierarchy),
        },
    ];
    let expected_cause_tags = [
        "direct_instance_change",
        "shared_type_change",
        "shared_material_change",
        "parent_group_change",
        "composition_change",
        "relationship_change",
        "stage_unit_context_change",
        "direct_generic_change",
    ];
    for (kind, expected_tag) in cause_kinds.iter().zip(expected_cause_tags) {
        let value = serde_json::to_value(kind).expect("serialize ImpactCauseKind");
        assert_eq!(value["kind"], expected_tag);
        let decoded: ImpactCauseKind =
            serde_json::from_value(value).expect("deserialize ImpactCauseKind");
        assert_eq!(&decoded, kind);
    }

    let mut sorted_kinds = cause_kinds.clone();
    sorted_kinds.reverse();
    sorted_kinds.sort();
    assert_eq!(sorted_kinds, cause_kinds);

    let causes: Vec<ImpactCause> = cause_kinds
        .into_iter()
        .enumerate()
        .map(|(index, kind)| ImpactCause {
            kind,
            is_direct: index == 0,
            hop_depth: u32::try_from(index).expect("small test index"),
        })
        .collect();
    let mut sorted_causes = causes.clone();
    sorted_causes.reverse();
    sorted_causes.sort();
    assert_eq!(sorted_causes, causes);

    let impacted = ImpactedOccurrence {
        key: occurrence_key.clone(),
        prim_path: "/World/Beam_001".to_owned(),
        binding: OccurrenceEngineeringBinding::VerifiedInstance {
            key: instance_key.clone(),
        },
        owning_engineering_key: Some(instance_key.clone()),
        type_key: Some(type_key),
        is_direct: true,
        is_indirect: true,
        effective_world_transform_changed: true,
        effective_material_changed: false,
        causes,
    };
    let impacted_json = serde_json::to_string(&impacted).expect("serialize ImpactedOccurrence");
    let decoded_impacted: ImpactedOccurrence =
        serde_json::from_str(&impacted_json).expect("deserialize ImpactedOccurrence");
    assert_eq!(decoded_impacted, impacted);

    let reasons = vec![
        UncertainImpactReason::UncertainDependencyEdge {
            source_prim_path: "/World/Structure".to_owned(),
            detail: "unresolved external reference".to_owned(),
        },
        UncertainImpactReason::UnresolvedIdentityCollision {
            conflicting_key: instance_key.clone(),
            reason: "multiple prims claimed same instance key".to_owned(),
        },
        UncertainImpactReason::UncertainGeometryEquivalence {
            layer_id: "model.usda".to_owned(),
            prim_path: "/World/Beam_001/Mesh".to_owned(),
            reason: "degenerate triangles".to_owned(),
        },
        UncertainImpactReason::UnknownTypeOrigin {
            detail: "type prim missing in target revision".to_owned(),
        },
    ];
    let expected_reason_tags = [
        "uncertain_dependency_edge",
        "unresolved_identity_collision",
        "uncertain_geometry_equivalence",
        "unknown_type_origin",
    ];
    for (reason, expected_tag) in reasons.iter().zip(expected_reason_tags) {
        let value = serde_json::to_value(reason).expect("serialize UncertainImpactReason");
        assert_eq!(value["kind"], expected_tag);
        let decoded: UncertainImpactReason =
            serde_json::from_value(value).expect("deserialize UncertainImpactReason");
        assert_eq!(&decoded, reason);
    }

    let records: Vec<UncertainImpactRecord> = reasons
        .into_iter()
        .map(|reason| UncertainImpactRecord {
            occurrence_key: Some(occurrence_key.clone()),
            prim_path: "/World/Beam_001".to_owned(),
            owning_engineering_key: Some(instance_key.clone()),
            reason,
        })
        .collect();
    let mut sorted_records = records.clone();
    sorted_records.reverse();
    sorted_records.sort();
    assert_eq!(sorted_records, records);

    let records_json =
        serde_json::to_string(&records).expect("serialize Vec<UncertainImpactRecord>");
    let decoded_records: Vec<UncertainImpactRecord> =
        serde_json::from_str(&records_json).expect("deserialize Vec<UncertainImpactRecord>");
    assert_eq!(decoded_records, records);
}

#[test]
fn profile_migration_mapping_status_and_summary_effects_round_trip() {
    let statuses = [
        (ProfileMigrationMappingStatus::Preserved, "preserved"),
        (ProfileMigrationMappingStatus::Reconciled, "reconciled"),
        (
            ProfileMigrationMappingStatus::BoundaryAdded,
            "boundary_added",
        ),
        (
            ProfileMigrationMappingStatus::BoundaryRemoved,
            "boundary_removed",
        ),
        (ProfileMigrationMappingStatus::Unresolved, "unresolved"),
    ];
    for (status, expected) in statuses {
        assert_eq!(status.as_str(), expected);
        assert_eq!(status.to_string(), expected);
        let json = serde_json::to_string(&status).expect("serialize status");
        assert_eq!(json, format!("\"{expected}\""));
        let decoded: ProfileMigrationMappingStatus =
            serde_json::from_str(&json).expect("deserialize status");
        assert_eq!(decoded, status);
    }

    let empty = ProfileMigrationSummary::default();
    assert!(!empty.has_migration_effects());

    let same_hash = ProfileMigrationSummary {
        prior_profile_hash: Some(digest(7)),
        active_profile_hash: Some(digest(7)),
        preserved_count: 3,
        ..ProfileMigrationSummary::default()
    };
    assert!(!same_hash.has_migration_effects());

    let changed_hash = ProfileMigrationSummary {
        prior_profile_hash: Some(digest(7)),
        active_profile_hash: Some(digest(8)),
        preserved_count: 3,
        ..ProfileMigrationSummary::default()
    };
    assert!(changed_hash.has_migration_effects());
}
