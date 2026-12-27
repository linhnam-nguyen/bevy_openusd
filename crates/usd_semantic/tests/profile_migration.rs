use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use anyhow::Result;
use openusd::ar::DefaultResolver;
use openusd::sdf::{FieldKey, Layer, Path as SdfPath};
use openusd::usd::{InitialLoadSet, Stage};
use openusd::vt::Value;
use tempfile::tempdir;
use usd_model::{
    EngineeringEntityKey, EngineeringRole, HashDigest, ProfileMigrationMappingStatus,
    SourceDocumentScope,
};
use usd_semantic::{
    DerivedExtractionInput, NEMETON_CUSTOM_DATA_KEY, ProfileMigrationApplyError, SemanticConfig,
    ValidatedEngineeringProfile, extract_derived_index, plan_profile_migration,
};

fn scope(name: &str) -> SourceDocumentScope {
    SourceDocumentScope::try_new(name).expect("valid source document scope")
}

fn revit_profile_v1() -> ValidatedEngineeringProfile {
    let raw = r#"{
        "schema_version": 1,
        "profile_id": "revit_upgrade_sample",
        "profile_version": "1.0.0",
        "source_system": "revit",
        "selector": {
            "layer_creator_prefix": "Autodesk Revit",
            "layer_creator_contains": null,
            "required_source_extensions": []
        },
        "boundary": {
            "allowed_specifiers": ["def"],
            "allowed_prim_types": ["Xform"],
            "allowed_kinds": ["component"],
            "allow_nested_identified_prims": false
        },
        "exclusions": {
            "excluded_path_segments": ["Looks", "Materials"],
            "exclude_prototype_subtrees": true,
            "exclude_non_owned_layers": true
        },
        "identity": {
            "instance_id_attribute": "revit:legacyId",
            "instance_id_source": "revit_unique_id",
            "allowed_value_types": ["string"],
            "display_name_attribute": "revit:name"
        },
        "type_mapping": {
            "type_id_attribute": "revit:typeId",
            "type_name_attribute": "revit:typeName",
            "mode": "derived_index_only"
        },
        "classification": {
            "category_attribute": null,
            "family_name_attribute": null,
            "type_name_attribute": null
        },
        "normalization": {
            "permit_safe_sibling_sort": false
        },
        "capabilities": {
            "engineering_identity": true,
            "bim_classification": false
        },
        "conflict_policy": {
            "duplicate_id": "fail_closed",
            "existing_nemeton_namespace": "idempotent_if_equal_else_fail_closed"
        }
    }"#;
    ValidatedEngineeringProfile::from_json_str(raw).expect("valid v1 profile")
}

fn revit_profile_v2() -> ValidatedEngineeringProfile {
    let raw = r#"{
        "schema_version": 1,
        "profile_id": "revit_upgrade_sample",
        "profile_version": "2.0.0",
        "source_system": "revit",
        "selector": {
            "layer_creator_prefix": "Autodesk Revit",
            "layer_creator_contains": null,
            "required_source_extensions": []
        },
        "boundary": {
            "allowed_specifiers": ["def"],
            "allowed_prim_types": ["Xform", "Scope"],
            "allowed_kinds": ["component"],
            "allow_nested_identified_prims": false
        },
        "exclusions": {
            "excluded_path_segments": ["Looks", "Materials", "RetiredGroup"],
            "exclude_prototype_subtrees": true,
            "exclude_non_owned_layers": true
        },
        "identity": {
            "instance_id_attribute": "revit:uniqueId",
            "instance_id_source": "revit_unique_id",
            "allowed_value_types": ["string"],
            "display_name_attribute": "revit:displayName"
        },
        "type_mapping": {
            "type_id_attribute": "revit:typeId",
            "type_name_attribute": "revit:typeName",
            "mode": "derived_index_only"
        },
        "classification": {
            "category_attribute": null,
            "family_name_attribute": null,
            "type_name_attribute": null
        },
        "normalization": {
            "permit_safe_sibling_sort": false
        },
        "capabilities": {
            "engineering_identity": true,
            "bim_classification": false
        },
        "conflict_policy": {
            "duplicate_id": "fail_closed",
            "existing_nemeton_namespace": "idempotent_if_equal_else_fail_closed"
        }
    }"#;
    ValidatedEngineeringProfile::from_json_str(raw).expect("valid v2 profile")
}

fn mixed_migration_usda() -> &'static str {
    r#"#usda 1.0
(
    customLayerData = {
        string creator = "Autodesk Revit 2025"
    }
    defaultPrim = "World"
    metersPerUnit = 1
    upAxis = "Z"
)

def Xform "World" (
    kind = "assembly"
)
{
    def Xform "Pump_Preserved" (
        customData = {
            dictionary nemeton = {
                string id = "GUID-SAME-01"
                string name = "Main Pump"
                string role = "instance"
                string source = "revit"
            }
            string vendorNote = "keep-preserved"
        }
        kind = "component"
    )
    {
        custom string revit:displayName = "Main Pump"
        custom string revit:legacyId = "GUID-SAME-01"
        custom string revit:name = "Main Pump"
        custom string revit:typeId = "TYPE-PUMP"
        custom string revit:typeName = "Pump Type A"
        custom string revit:uniqueId = "GUID-SAME-01"
    }

    def Xform "Valve_Reconciled" (
        customData = {
            dictionary nemeton = {
                string id = "OLD-VALVE-02"
                string name = "Old Valve"
                string role = "instance"
                string source = "revit"
            }
            string vendorTag = "keep-reconciled"
        }
        kind = "component"
    )
    {
        custom string revit:displayName = "Control Valve"
        custom string revit:legacyId = "OLD-VALVE-02"
        custom string revit:name = "Old Valve"
        custom string revit:typeId = "TYPE-VALVE"
        custom string revit:typeName = "Valve Type B"
        custom string revit:uniqueId = "GUID-VALVE-02"
    }

    def Scope "Sensor_BoundaryAdded" (
        kind = "component"
    )
    {
        custom string revit:displayName = "Pressure Sensor"
        custom string revit:typeId = "TYPE-SENSOR"
        custom string revit:typeName = "Sensor Type C"
        custom string revit:uniqueId = "GUID-SENSOR-03"
    }

    def Xform "RetiredGroup"
    {
        def Xform "Obsolete_NoUnrelated" (
            customData = {
                dictionary nemeton = {
                    string id = "OLD-OBS-04"
                    string role = "instance"
                    string source = "revit"
                }
            }
            kind = "component"
        )
        {
            custom string revit:legacyId = "OLD-OBS-04"
            custom string revit:uniqueId = "GUID-OBS-04"
        }

        def Xform "Obsolete_WithUnrelated" (
            customData = {
                dictionary nemeton = {
                    string id = "OLD-OBS-05"
                    string role = "instance"
                    string source = "revit"
                }
                string keepMe = "untouched-custom-data"
            }
            kind = "component"
        )
        {
            custom string revit:legacyId = "OLD-OBS-05"
            custom string revit:uniqueId = "GUID-OBS-05"
        }
    }

    def Xform "GenericAdopted_Untouched" (
        customData = {
            dictionary nemeton = {
                string id = "ADOPT-01"
                string name = "Adopted Skid"
                string role = "instance"
                string source = "generic_adoption"
            }
        }
        kind = "component"
    )
    {
        custom string revit:uniqueId = "WOULD-CLASH-IF-TOUCHED"
    }
}
"#
}

#[test]
fn canonical_profile_migration_reconciles_boundaries_preserves_generic_adoption_and_is_idempotent()
-> Result<()> {
    let temp = tempdir()?;
    let layer_path = temp.path().join("model.usda");
    fs::write(&layer_path, mixed_migration_usda())?;

    let v1 = revit_profile_v1();
    let v2 = revit_profile_v2();
    let doc_scope = scope("model:plant");
    let layers = vec![layer_path.clone()];

    // Read-only derived extraction BEFORE canonical write produces reconciled entities.
    let stage_before = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([temp.path()]))
        .load(InitialLoadSet::LoadAll)
        .open(layer_path.to_str().expect("utf-8 path"))?;
    let input_before = DerivedExtractionInput {
        source_scope: doc_scope.clone(),
        source_proof_hash: HashDigest::new([0x10; HashDigest::BYTE_LEN]),
        revision_id: "rev-before".to_owned(),
        is_dirty_working: false,
        profile: Some(&v2),
        prior_profile_hash: Some(v1.profile_hash()),
        logical_root_dir: Some(temp.path().to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived_before =
        extract_derived_index(&stage_before, &input_before, &SemanticConfig::default())?;
    assert_eq!(derived_before.migration_entries.len(), 5);
    assert!(
        derived_before
            .engineering_entities
            .contains_key(&EngineeringEntityKey::try_new(
                doc_scope.clone(),
                "revit",
                EngineeringRole::Instance,
                "GUID-VALVE-02",
            )?)
    );
    assert!(
        derived_before
            .engineering_entities
            .contains_key(&EngineeringEntityKey::try_new(
                doc_scope.clone(),
                "revit",
                EngineeringRole::Instance,
                "GUID-SENSOR-03",
            )?)
    );
    assert!(
        derived_before
            .engineering_entities
            .contains_key(&EngineeringEntityKey::try_new(
                doc_scope.clone(),
                "generic_adoption",
                EngineeringRole::Instance,
                "ADOPT-01",
            )?)
    );
    assert!(
        !derived_before
            .engineering_entities
            .contains_key(&EngineeringEntityKey::try_new(
                doc_scope.clone(),
                "revit",
                EngineeringRole::Instance,
                "OLD-OBS-04",
            )?)
    );

    // Plan canonical migration in a single pass.
    let prepared = plan_profile_migration(
        temp.path(),
        &layers,
        &doc_scope,
        Some(v1.profile().profile_id.as_str()),
        Some(v1.profile().profile_version.as_str()),
        Some(v1.profile_hash()),
        &v2,
    )?;
    let plan = prepared.plan().clone();
    assert_eq!(plan.summary.preserved_count, 1);
    assert_eq!(plan.summary.reconciled_count, 1);
    assert_eq!(plan.summary.boundary_added_count, 1);
    assert_eq!(plan.summary.boundary_removed_count, 2);
    assert_eq!(plan.summary.unresolved_count, 0);
    assert_eq!(plan.untouched_generic_adoption_count, 1);
    assert_eq!(plan.enriched_instance_count, 3);
    assert_eq!(plan.derived_type_count, 3);
    assert!(plan.requires_canonical_usda_write);
    assert_eq!(plan.affected_layers, vec!["model.usda".to_owned()]);
    assert!(plan.blocking_conflicts.is_empty());

    // Wrong plan hash fails closed with zero disk mutations.
    let original_bytes = fs::read(&layer_path)?;
    let stale_err = prepared
        .apply_to_directory(
            temp.path(),
            &layers,
            &HashDigest::new([0xff; HashDigest::BYTE_LEN]),
        )
        .expect_err("stale plan hash must fail closed");
    assert!(matches!(
        stale_err,
        ProfileMigrationApplyError::StalePlan { .. }
    ));
    assert_eq!(fs::read(&layer_path)?, original_bytes);

    // Apply with the exact plan hash.
    let prepared = plan_profile_migration(
        temp.path(),
        &layers,
        &doc_scope,
        Some(v1.profile().profile_id.as_str()),
        Some(v1.profile().profile_version.as_str()),
        Some(v1.profile_hash()),
        &v2,
    )?;
    assert_eq!(prepared.plan().plan_hash, plan.plan_hash);
    let report = prepared.apply_to_directory(temp.path(), &layers, &plan.plan_hash)?;
    assert_eq!(report.modified_layers, vec!["model.usda".to_owned()]);
    assert_eq!(report.untouched_generic_adoption_count, 1);
    assert_eq!(report.enriched_instance_count, 3);

    // Inspect reopened layer directly to verify exact authored customData semantics.
    let reopened = Layer::open(layer_path.to_str().expect("utf-8 path"))?;
    let data = reopened.data();

    // BoundaryRemoved without unrelated customData has customData cleared completely.
    assert!(
        data.try_field(
            &SdfPath::new("/World/RetiredGroup/Obsolete_NoUnrelated")?,
            FieldKey::CustomData.as_str(),
        )?
        .is_none(),
        "BoundaryRemoved prim with no unrelated customData must have customData field cleared"
    );

    // BoundaryRemoved with unrelated customData retains unrelated keys without nemeton.
    let obs_cd = data
        .try_field(
            &SdfPath::new("/World/RetiredGroup/Obsolete_WithUnrelated")?,
            FieldKey::CustomData.as_str(),
        )?
        .expect("unrelated customData must remain");
    let Value::Dictionary(obs_dict) = obs_cd.as_ref() else {
        panic!("expected customData dictionary");
    };
    assert!(!obs_dict.contains_key(NEMETON_CUSTOM_DATA_KEY));
    assert_eq!(
        obs_dict.get("keepMe"),
        Some(&Value::String("untouched-custom-data".to_owned()))
    );

    // Generic adoption prim remains untouched.
    let adopted_cd = data
        .try_field(
            &SdfPath::new("/World/GenericAdopted_Untouched")?,
            FieldKey::CustomData.as_str(),
        )?
        .expect("generic adoption customData must remain");
    let Value::Dictionary(adopted_dict) = adopted_cd.as_ref() else {
        panic!("expected dictionary");
    };
    let Value::Dictionary(adopted_nemeton) = adopted_dict
        .get(NEMETON_CUSTOM_DATA_KEY)
        .expect("nemeton dict")
    else {
        panic!("expected nemeton dictionary");
    };
    assert_eq!(
        adopted_nemeton.get("source"),
        Some(&Value::String("generic_adoption".to_owned()))
    );
    assert_eq!(
        adopted_nemeton.get("id"),
        Some(&Value::String("ADOPT-01".to_owned()))
    );

    // Derived extraction AFTER canonical migration produces identical engineering entities.
    let stage_after = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([temp.path()]))
        .load(InitialLoadSet::LoadAll)
        .open(layer_path.to_str().expect("utf-8 path"))?;
    let input_after = DerivedExtractionInput {
        prior_profile_hash: None,
        ..input_before
    };
    let derived_after =
        extract_derived_index(&stage_after, &input_after, &SemanticConfig::default())?;
    assert_eq!(
        derived_before
            .engineering_entities
            .keys()
            .collect::<Vec<_>>(),
        derived_after
            .engineering_entities
            .keys()
            .collect::<Vec<_>>(),
        "read-only reconciliation before migration must yield the exact same engineering keys as post-migration extraction"
    );
    assert!(
        derived_after.migration_entries.is_empty(),
        "already-migrated layer without prior_profile_hash should have zero migration entries"
    );

    // Re-planning after apply is a clean idempotent no-op.
    let rerun = plan_profile_migration(
        temp.path(),
        &layers,
        &doc_scope,
        Some(v2.profile().profile_id.as_str()),
        Some(v2.profile().profile_version.as_str()),
        Some(v2.profile_hash()),
        &v2,
    )?;
    assert!(!rerun.plan().requires_canonical_usda_write);
    assert_eq!(rerun.plan().summary.preserved_count, 3);
    assert_eq!(rerun.plan().summary.reconciled_count, 0);
    assert_eq!(rerun.plan().summary.boundary_added_count, 0);
    assert_eq!(rerun.plan().summary.boundary_removed_count, 0);
    assert_eq!(rerun.plan().summary.unresolved_count, 0);
    assert_eq!(rerun.plan().untouched_generic_adoption_count, 1);

    Ok(())
}

#[test]
fn unresolved_missing_native_id_and_duplicate_identity_block_migration_fail_closed() -> Result<()> {
    let temp = tempdir()?;
    let layer_path = temp.path().join("unresolved.usda");
    let usda = r#"#usda 1.0
(
    customLayerData = {
        string creator = "Autodesk Revit 2025"
    }
    defaultPrim = "World"
)

def Xform "World" (
    kind = "assembly"
)
{
    def Xform "MissingNativeId" (
        customData = {
            dictionary nemeton = {
                string id = "OLD-MISSING-01"
                string role = "instance"
                string source = "revit"
            }
        }
        kind = "component"
    )
    {
        custom string revit:legacyId = "OLD-MISSING-01"
    }
}
"#;
    fs::write(&layer_path, usda)?;

    let v1 = revit_profile_v1();
    let v2 = revit_profile_v2();
    let doc_scope = scope("model:unresolved");
    let layers = vec![layer_path.clone()];

    // Read-only extraction emits Unresolved and never synthesizes a fallback match.
    let stage = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([temp.path()]))
        .load(InitialLoadSet::LoadAll)
        .open(layer_path.to_str().expect("utf-8 path"))?;
    let input = DerivedExtractionInput {
        source_scope: doc_scope.clone(),
        source_proof_hash: HashDigest::new([0x20; HashDigest::BYTE_LEN]),
        revision_id: "rev-unresolved".to_owned(),
        is_dirty_working: false,
        profile: Some(&v2),
        prior_profile_hash: Some(v1.profile_hash()),
        logical_root_dir: Some(temp.path().to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived = extract_derived_index(&stage, &input, &SemanticConfig::default())?;
    assert!(
        derived.engineering_entities.is_empty(),
        "unresolved prim must not produce a synthetic engineering identity"
    );
    assert_eq!(derived.migration_entries.len(), 1);
    assert_eq!(
        derived.migration_entries[0].status,
        ProfileMigrationMappingStatus::Unresolved
    );

    // Canonical planner marks Unresolved and blocks apply fail-closed.
    let prepared = plan_profile_migration(
        temp.path(),
        &layers,
        &doc_scope,
        Some(v1.profile().profile_id.as_str()),
        Some(v1.profile().profile_version.as_str()),
        Some(v1.profile_hash()),
        &v2,
    )?;
    assert_eq!(prepared.plan().summary.unresolved_count, 1);
    let plan_hash = prepared.plan().plan_hash;
    let err = prepared
        .apply_to_directory(temp.path(), &layers, &plan_hash)
        .expect_err("unresolved prim must block migration apply");
    assert!(matches!(
        err,
        ProfileMigrationApplyError::UnresolvedMigration { count: 1 }
    ));

    // Duplicate identity under upgraded profile blocks with BlockingConflicts.
    let dup_path: PathBuf = temp.path().join("duplicate.usda");
    let dup_usda = r#"#usda 1.0
(
    customLayerData = {
        string creator = "Autodesk Revit 2025"
    }
    defaultPrim = "World"
)

def Xform "World" (
    kind = "assembly"
)
{
    def Xform "Pump_A" (
        kind = "component"
    )
    {
        custom string revit:uniqueId = "DUP-ID-99"
    }

    def Xform "Pump_B" (
        kind = "component"
    )
    {
        custom string revit:uniqueId = "DUP-ID-99"
    }
}
"#;
    fs::write(&dup_path, dup_usda)?;
    let dup_layers = vec![dup_path];
    let dup_prepared = plan_profile_migration(
        temp.path(),
        &dup_layers,
        &doc_scope,
        Some(v1.profile().profile_id.as_str()),
        Some(v1.profile().profile_version.as_str()),
        Some(v1.profile_hash()),
        &v2,
    )?;
    assert_eq!(dup_prepared.plan().blocking_conflicts.len(), 1);
    assert_eq!(dup_prepared.plan().summary.unresolved_count, 2);
    let dup_hash = dup_prepared.plan().plan_hash;
    let dup_err = dup_prepared
        .apply_to_directory(temp.path(), &dup_layers, &dup_hash)
        .expect_err("duplicate identity collision must block migration apply");
    assert!(matches!(
        dup_err,
        ProfileMigrationApplyError::BlockingConflicts { .. }
    ));

    Ok(())
}

#[test]
fn display_name_only_profile_upgrade_reconciles_both_with_and_without_prior_profile_hash()
-> Result<()> {
    let v2_no_display = ValidatedEngineeringProfile::from_json_str(
        r#"{
            "schema_version": 1,
            "profile_id": "revit_display_upgrade",
            "profile_version": "2.0.0",
            "source_system": "revit",
            "selector": {
                "layer_creator_prefix": "Autodesk Revit",
                "layer_creator_contains": null,
                "required_source_extensions": []
            },
            "boundary": {
                "allowed_specifiers": ["def"],
                "allowed_prim_types": ["Xform"],
                "allowed_kinds": ["component"],
                "allow_nested_identified_prims": false
            },
            "exclusions": {
                "excluded_path_segments": ["Looks", "Materials"],
                "exclude_prototype_subtrees": true,
                "exclude_non_owned_layers": true
            },
            "identity": {
                "instance_id_attribute": "revit:uniqueId",
                "instance_id_source": "revit_unique_id",
                "allowed_value_types": ["string"],
                "display_name_attribute": null
            },
            "type_mapping": null,
            "classification": {
                "category_attribute": null,
                "family_name_attribute": null,
                "type_name_attribute": null
            },
            "normalization": {
                "permit_safe_sibling_sort": false
            },
            "capabilities": {
                "engineering_identity": true,
                "bim_classification": false
            },
            "conflict_policy": {
                "duplicate_id": "fail_closed",
                "existing_nemeton_namespace": "idempotent_if_equal_else_fail_closed"
            }
        }"#,
    )?;

    let v3_with_display = ValidatedEngineeringProfile::from_json_str(
        r#"{
            "schema_version": 1,
            "profile_id": "revit_display_upgrade",
            "profile_version": "3.0.0",
            "source_system": "revit",
            "selector": {
                "layer_creator_prefix": "Autodesk Revit",
                "layer_creator_contains": null,
                "required_source_extensions": []
            },
            "boundary": {
                "allowed_specifiers": ["def"],
                "allowed_prim_types": ["Xform"],
                "allowed_kinds": ["component"],
                "allow_nested_identified_prims": false
            },
            "exclusions": {
                "excluded_path_segments": ["Looks", "Materials"],
                "exclude_prototype_subtrees": true,
                "exclude_non_owned_layers": true
            },
            "identity": {
                "instance_id_attribute": "revit:uniqueId",
                "instance_id_source": "revit_unique_id",
                "allowed_value_types": ["string"],
                "display_name_attribute": "revit:displayName"
            },
            "type_mapping": null,
            "classification": {
                "category_attribute": null,
                "family_name_attribute": null,
                "type_name_attribute": null
            },
            "normalization": {
                "permit_safe_sibling_sort": false
            },
            "capabilities": {
                "engineering_identity": true,
                "bim_classification": false
            },
            "conflict_policy": {
                "duplicate_id": "fail_closed",
                "existing_nemeton_namespace": "idempotent_if_equal_else_fail_closed"
            }
        }"#,
    )?;

    let temp = tempdir()?;
    let layer_path = temp.path().join("display_only.usda");
    let usda = r#"#usda 1.0
(
    customLayerData = {
        string creator = "Autodesk Revit 2025"
    }
    defaultPrim = "World"
)

def Xform "World" (
    kind = "assembly"
)
{
    def Xform "Pump_01" (
        customData = {
            dictionary nemeton = {
                string id = "GUID-PUMP-01"
                string role = "instance"
                string source = "revit"
            }
        }
        kind = "component"
    )
    {
        custom string revit:displayName = "Primary Booster Pump"
        custom string revit:uniqueId = "GUID-PUMP-01"
    }
}
"#;
    fs::write(&layer_path, usda)?;

    let doc_scope = scope("model:display");
    let stage_before = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([temp.path()]))
        .load(InitialLoadSet::LoadAll)
        .open(layer_path.to_str().expect("utf-8 path"))?;

    // Both WITH prior_profile_hash and WITHOUT prior_profile_hash must reconcile display-name-only metadata change.
    for prior_hash in [Some(v2_no_display.profile_hash()), None] {
        let input = DerivedExtractionInput {
            source_scope: doc_scope.clone(),
            source_proof_hash: HashDigest::new([0x31; HashDigest::BYTE_LEN]),
            revision_id: "rev-display-before".to_owned(),
            is_dirty_working: false,
            profile: Some(&v3_with_display),
            prior_profile_hash: prior_hash,
            logical_root_dir: Some(temp.path().to_path_buf()),
            layer_source_scopes: BTreeMap::new(),
            placement_prefix: Vec::new(),
            scene_member_paths: Vec::new(),
            runtime_occurrence_bindings: BTreeMap::new(),
        };
        let derived = extract_derived_index(&stage_before, &input, &SemanticConfig::default())?;
        assert_eq!(derived.migration_entries.len(), 1);
        assert_eq!(
            derived.migration_entries[0].status,
            ProfileMigrationMappingStatus::Reconciled
        );
    }

    // Apply canonical migration, then verify post-migration extraction is cleanly idempotent.
    let layers = vec![layer_path.clone()];
    let prepared = plan_profile_migration(
        temp.path(),
        &layers,
        &doc_scope,
        Some(v2_no_display.profile().profile_id.as_str()),
        Some(v2_no_display.profile().profile_version.as_str()),
        Some(v2_no_display.profile_hash()),
        &v3_with_display,
    )?;
    assert_eq!(prepared.plan().summary.reconciled_count, 1);
    let plan_hash = prepared.plan().plan_hash;
    prepared.apply_to_directory(temp.path(), &layers, &plan_hash)?;

    let stage_after = Stage::builder()
        .resolver(DefaultResolver::with_search_paths([temp.path()]))
        .load(InitialLoadSet::LoadAll)
        .open(layer_path.to_str().expect("utf-8 path"))?;
    let input_after = DerivedExtractionInput {
        source_scope: doc_scope,
        source_proof_hash: HashDigest::new([0x32; HashDigest::BYTE_LEN]),
        revision_id: "rev-display-after".to_owned(),
        is_dirty_working: false,
        profile: Some(&v3_with_display),
        prior_profile_hash: None,
        logical_root_dir: Some(temp.path().to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let derived_after =
        extract_derived_index(&stage_after, &input_after, &SemanticConfig::default())?;
    assert!(
        derived_after.migration_entries.is_empty(),
        "already-migrated display-name metadata must be idempotently preserved with empty migration_entries"
    );

    Ok(())
}
