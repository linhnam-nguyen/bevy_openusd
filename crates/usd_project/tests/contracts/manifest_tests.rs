use super::*;
use crate::{ModelId, ProjectId};

fn storage_key(value: &str) -> StorageKey {
    StorageKey::new(value).unwrap()
}

#[test]
fn canonical_json_is_independent_of_insertion_order() {
    let scene_a = SceneManifestEntry {
        id: SceneId::new_v4(),
        storage_key: storage_key("scene-a"),
        display_name: "Scene A".to_owned(),
    };
    let scene_b = SceneManifestEntry {
        id: SceneId::new_v4(),
        storage_key: storage_key("scene-b"),
        display_name: "Scene B".to_owned(),
    };
    let model_a = ModelManifestEntry {
        id: ModelId::new_v4(),
        source_kind: ModelSourceKind::Usd,
        storage_key: storage_key("model-a"),
        display_name: "Model A".to_owned(),
        engineering_profile: None,
        source_baseline: None,
    };
    let left = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Project",
        ProjectRoot::Empty,
        vec![scene_a.clone(), scene_b.clone()],
        vec![model_a.clone()],
    );
    let right = ProjectManifestV1::new(
        left.project_id,
        left.name.clone(),
        ProjectRoot::Empty,
        vec![scene_b, scene_a],
        vec![model_a],
    );

    let left_json = serde_json::to_string_pretty(&left.canonicalized()).unwrap();
    let right_json = serde_json::to_string_pretty(&right.canonicalized()).unwrap();

    assert_eq!(left_json, right_json);
}

#[test]
fn unsafe_storage_keys_are_rejected() {
    for value in [
        "",
        ".",
        "..",
        "/absolute",
        "\\absolute",
        "nested/key",
        "C:drive",
        "nul\0",
    ] {
        assert!(
            StorageKey::new(value).is_err(),
            "accepted unsafe key {value:?}"
        );
    }
}

#[test]
fn schema_version_must_be_exactly_current() {
    let mut manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Project",
        ProjectRoot::Empty,
        Vec::new(),
        Vec::new(),
    );
    let unsupported = PROJECT_MANIFEST_SCHEMA_VERSION + 1;
    manifest.schema_version = unsupported;

    assert!(matches!(
        manifest.validate_schema_version(),
        Err(ProjectManifestError::UnsupportedSchemaVersion { actual, .. }) if actual == unsupported
    ));
}

#[test]
fn legacy_v1_manifest_migration_derives_names_and_upgrades_to_v3() {
    let scene_id = SceneId::new_v4();
    let model_id = ModelId::new_v4();
    let mut legacy = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Project",
        ProjectRoot::Scene(scene_id),
        vec![SceneManifestEntry {
            id: scene_id,
            storage_key: storage_key("legacy-scene"),
            display_name: String::new(),
        }],
        vec![ModelManifestEntry {
            id: model_id,
            source_kind: crate::ModelSourceKind::Usd,
            storage_key: storage_key("legacy-model"),
            display_name: String::new(),
            engineering_profile: None,
            source_baseline: None,
        }],
    );
    legacy.schema_version = 1;

    let migrated = legacy.migrate_legacy().unwrap();

    assert_eq!(migrated.schema_version, PROJECT_MANIFEST_SCHEMA_VERSION);
    assert_eq!(migrated.validate(), Ok(()));
    assert_eq!(migrated.scenes[0].id, scene_id);
    assert_eq!(migrated.scenes[0].display_name, "legacy-scene");
    assert_eq!(migrated.models[0].id, model_id);
    assert_eq!(migrated.models[0].display_name, "legacy-model");
    assert_eq!(migrated.models[0].source_baseline, None);
}

#[test]
fn legacy_v2_manifest_migration_upgrades_to_v3_without_fabricating_baseline() {
    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();
    let legacy_v2_json = serde_json::json!({
        "schema_version": 2,
        "project_id": project_id,
        "name": "Legacy V2 Project",
        "root": { "Model": model_id },
        "scenes": [],
        "models": [{
            "id": model_id,
            "source_kind": "Usd",
            "storage_key": "model-a",
            "display_name": "Model A"
        }]
    });

    let decoded: ProjectManifestV1 = serde_json::from_value(legacy_v2_json).unwrap();
    assert_eq!(decoded.schema_version, 2);
    assert_eq!(decoded.models[0].source_baseline, None);

    let migrated = decoded.migrate_legacy().unwrap();
    assert_eq!(migrated.schema_version, PROJECT_MANIFEST_SCHEMA_VERSION);
    assert_eq!(migrated.validate(), Ok(()));
    assert_eq!(migrated.models[0].id, model_id);
    assert_eq!(migrated.models[0].display_name, "Model A");
    assert_eq!(migrated.models[0].source_baseline, None);

    let reserialized = serde_json::to_value(&migrated).unwrap();
    let model_object = reserialized["models"][0].as_object().unwrap();
    assert!(
        !model_object.contains_key("source_baseline"),
        "None source_baseline must be omitted on serialization"
    );
}

fn valid_provenance() -> EngineeringProfileProvenance {
    EngineeringProfileProvenance {
        profile_id: "revit-default".to_owned(),
        profile_version: "1.0.0".to_owned(),
        profile_hash: "0123456789abcdef".repeat(4),
        source_system: "revit".to_owned(),
        enriched_instance_count: 12,
        derived_type_count: 4,
        normalization_recipe_hash: Some("fedcba9876543210".repeat(4)),
        previous_profiles: Vec::new(),
    }
}

#[test]
fn v2_manifest_without_engineering_profile_remains_backward_compatible() {
    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();
    let legacy_v2_json = serde_json::json!({
        "schema_version": PROJECT_MANIFEST_SCHEMA_VERSION,
        "project_id": project_id,
        "name": "Compat Project",
        "root": { "Model": model_id },
        "scenes": [],
        "models": [{
            "id": model_id,
            "source_kind": "Usd",
            "storage_key": "model-a",
            "display_name": "Model A"
        }]
    });

    let decoded: ProjectManifestV1 = serde_json::from_value(legacy_v2_json).unwrap();
    assert_eq!(decoded.validate(), Ok(()));
    assert_eq!(decoded.models[0].engineering_profile, None);

    let reserialized = serde_json::to_value(&decoded).unwrap();
    let model_object = reserialized["models"][0].as_object().unwrap();
    assert!(
        !model_object.contains_key("engineering_profile"),
        "None engineering_profile must be omitted on serialization"
    );
}

#[test]
fn provenance_without_normalization_recipe_hash_remains_backward_compatible() {
    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();
    let legacy_provenance_json = serde_json::json!({
        "schema_version": PROJECT_MANIFEST_SCHEMA_VERSION,
        "project_id": project_id,
        "name": "Compat Provenance Project",
        "root": { "Model": model_id },
        "scenes": [],
        "models": [{
            "id": model_id,
            "source_kind": "Usd",
            "storage_key": "model-a",
            "display_name": "Model A",
            "engineering_profile": {
                "profile_id": "revit-default",
                "profile_version": "1.0.0",
                "profile_hash": "0123456789abcdef".repeat(4),
                "source_system": "revit",
                "enriched_instance_count": 8,
                "derived_type_count": 3
            }
        }]
    });

    let decoded: ProjectManifestV1 = serde_json::from_value(legacy_provenance_json).unwrap();
    assert_eq!(decoded.validate(), Ok(()));
    let provenance = decoded.models[0]
        .engineering_profile
        .as_ref()
        .expect("engineering_profile must deserialize");
    assert_eq!(provenance.normalization_recipe_hash, None);
    assert!(provenance.previous_profiles.is_empty());

    let reserialized = serde_json::to_value(&decoded).unwrap();
    let provenance_object = reserialized["models"][0]["engineering_profile"]
        .as_object()
        .unwrap();
    assert!(
        !provenance_object.contains_key("normalization_recipe_hash"),
        "None normalization_recipe_hash must be omitted on serialization"
    );
    assert!(
        !provenance_object.contains_key("previous_profiles"),
        "empty previous_profiles must be omitted on serialization"
    );
}

#[test]
fn engineering_profile_migration_history_records_deduplicates_and_validates() {
    let model_id = ModelId::new_v4();
    let v1 = valid_provenance();
    let v2 = EngineeringProfileProvenance {
        profile_id: "revit-default".to_owned(),
        profile_version: "2.0.0".to_owned(),
        profile_hash: "aaaaaaaaaaaaaaaa".repeat(4),
        source_system: "revit".to_owned(),
        enriched_instance_count: 15,
        derived_type_count: 5,
        normalization_recipe_hash: Some("bbbbbbbbbbbbbbbb".repeat(4)),
        previous_profiles: Vec::new(),
    };
    let v3 = EngineeringProfileProvenance {
        profile_id: "revit-default".to_owned(),
        profile_version: "3.0.0".to_owned(),
        profile_hash: "cccccccccccccccc".repeat(4),
        source_system: "revit".to_owned(),
        enriched_instance_count: 16,
        derived_type_count: 6,
        normalization_recipe_hash: None,
        previous_profiles: Vec::new(),
    };

    let migrated_v2 = v1.with_migrated_profile(v2.clone());
    assert_eq!(migrated_v2.previous_profiles.len(), 1);
    assert_eq!(migrated_v2.previous_profiles[0].profile_version, "1.0.0");
    assert_eq!(
        migrated_v2.previous_profiles[0].profile_hash,
        v1.profile_hash
    );

    // Re-applying identical active profile does not append a duplicate entry.
    let idempotent_v2 = migrated_v2.with_migrated_profile(v2);
    assert_eq!(idempotent_v2.previous_profiles.len(), 1);

    let migrated_v3 = idempotent_v2.with_migrated_profile(v3);
    assert_eq!(migrated_v3.previous_profiles.len(), 2);
    assert_eq!(migrated_v3.previous_profiles[0].profile_version, "1.0.0");
    assert_eq!(migrated_v3.previous_profiles[1].profile_version, "2.0.0");

    let manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Migrated Profile Project",
        ProjectRoot::Model(model_id),
        Vec::new(),
        vec![ModelManifestEntry {
            id: model_id,
            source_kind: ModelSourceKind::Usd,
            storage_key: storage_key("model-a"),
            display_name: "Model A".to_owned(),
            engineering_profile: Some(migrated_v3.clone()),
            source_baseline: None,
        }],
    );
    assert_eq!(manifest.validate(), Ok(()));

    let encoded = serde_json::to_string_pretty(&manifest).unwrap();
    let decoded: ProjectManifestV1 = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, manifest);
    assert_eq!(decoded.models[0].engineering_profile, Some(migrated_v3));

    // Reject duplicate consecutive previous_profiles entries.
    let mut dup_consecutive = valid_provenance();
    let prior = PriorEngineeringProfileRecord {
        profile_id: "revit-default".to_owned(),
        profile_version: "0.9.0".to_owned(),
        profile_hash: "1111111111111111".repeat(4),
        source_system: "revit".to_owned(),
        normalization_recipe_hash: None,
    };
    dup_consecutive.previous_profiles = vec![prior.clone(), prior];
    let dup_manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Dup History",
        ProjectRoot::Model(model_id),
        Vec::new(),
        vec![ModelManifestEntry {
            id: model_id,
            source_kind: ModelSourceKind::Usd,
            storage_key: storage_key("model-a"),
            display_name: "Model A".to_owned(),
            engineering_profile: Some(dup_consecutive),
            source_baseline: None,
        }],
    );
    assert_eq!(
        dup_manifest.validate(),
        Err(ProjectManifestError::InvalidEngineeringProfileProvenance { id: model_id })
    );

    // Reject previous_profiles whose final entry duplicates the active profile.
    let mut self_dup = valid_provenance();
    self_dup.previous_profiles = vec![PriorEngineeringProfileRecord {
        profile_id: self_dup.profile_id.clone(),
        profile_version: self_dup.profile_version.clone(),
        profile_hash: self_dup.profile_hash.clone(),
        source_system: self_dup.source_system.clone(),
        normalization_recipe_hash: self_dup.normalization_recipe_hash.clone(),
    }];
    let self_dup_manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Self Dup History",
        ProjectRoot::Model(model_id),
        Vec::new(),
        vec![ModelManifestEntry {
            id: model_id,
            source_kind: ModelSourceKind::Usd,
            storage_key: storage_key("model-a"),
            display_name: "Model A".to_owned(),
            engineering_profile: Some(self_dup),
            source_baseline: None,
        }],
    );
    assert_eq!(
        self_dup_manifest.validate(),
        Err(ProjectManifestError::InvalidEngineeringProfileProvenance { id: model_id })
    );

    // Reject malformed previous_profiles entry hash.
    let mut malformed_prior = valid_provenance();
    malformed_prior.previous_profiles = vec![PriorEngineeringProfileRecord {
        profile_id: "revit-default".to_owned(),
        profile_version: "0.9.0".to_owned(),
        profile_hash: "not-a-sha256".to_owned(),
        source_system: "revit".to_owned(),
        normalization_recipe_hash: None,
    }];
    let malformed_manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Malformed History",
        ProjectRoot::Model(model_id),
        Vec::new(),
        vec![ModelManifestEntry {
            id: model_id,
            source_kind: ModelSourceKind::Usd,
            storage_key: storage_key("model-a"),
            display_name: "Model A".to_owned(),
            engineering_profile: Some(malformed_prior),
            source_baseline: None,
        }],
    );
    assert_eq!(
        malformed_manifest.validate(),
        Err(ProjectManifestError::InvalidEngineeringProfileProvenance { id: model_id })
    );
}

#[test]
fn engineering_profile_rollback_and_reupgrade_cycles_remain_valid() {
    let model_id = ModelId::new_v4();
    let v1 = valid_provenance();
    let v2 = EngineeringProfileProvenance {
        profile_id: "revit-default".to_owned(),
        profile_version: "2.0.0".to_owned(),
        profile_hash: "aaaaaaaaaaaaaaaa".repeat(4),
        source_system: "revit".to_owned(),
        enriched_instance_count: 15,
        derived_type_count: 5,
        normalization_recipe_hash: Some("bbbbbbbbbbbbbbbb".repeat(4)),
        previous_profiles: Vec::new(),
    };
    let v3 = EngineeringProfileProvenance {
        profile_id: "revit-default".to_owned(),
        profile_version: "3.0.0".to_owned(),
        profile_hash: "cccccccccccccccc".repeat(4),
        source_system: "revit".to_owned(),
        enriched_instance_count: 16,
        derived_type_count: 6,
        normalization_recipe_hash: None,
        previous_profiles: Vec::new(),
    };

    // Cycle: v1 -> v2 -> v1 -> v2 must end with previous_profiles == [v1] and validate cleanly.
    let cycle_a = v1
        .with_migrated_profile(v2.clone())
        .with_migrated_profile(v1.clone())
        .with_migrated_profile(v2.clone());
    assert_eq!(cycle_a.profile_version, "2.0.0");
    assert_eq!(
        cycle_a
            .previous_profiles
            .iter()
            .map(|r| r.profile_version.as_str())
            .collect::<Vec<_>>(),
        vec!["1.0.0"]
    );
    let manifest_a = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Rollback History Project One",
        ProjectRoot::Model(model_id),
        Vec::new(),
        vec![ModelManifestEntry {
            id: model_id,
            source_kind: ModelSourceKind::Usd,
            storage_key: storage_key("model-a"),
            display_name: "Model A".to_owned(),
            engineering_profile: Some(cycle_a),
            source_baseline: None,
        }],
    );
    assert_eq!(manifest_a.validate(), Ok(()));

    // Cycle: v1 -> v2 -> v3 -> v1 -> v2 must end with previous_profiles == [v3, v1] and validate cleanly.
    let cycle_b = v1
        .with_migrated_profile(v2.clone())
        .with_migrated_profile(v3)
        .with_migrated_profile(v1)
        .with_migrated_profile(v2);
    assert_eq!(cycle_b.profile_version, "2.0.0");
    assert_eq!(
        cycle_b
            .previous_profiles
            .iter()
            .map(|r| r.profile_version.as_str())
            .collect::<Vec<_>>(),
        vec!["3.0.0", "1.0.0"]
    );
    let manifest_b = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Rollback History Project Two",
        ProjectRoot::Model(model_id),
        Vec::new(),
        vec![ModelManifestEntry {
            id: model_id,
            source_kind: ModelSourceKind::Usd,
            storage_key: storage_key("model-a"),
            display_name: "Model A".to_owned(),
            engineering_profile: Some(cycle_b),
            source_baseline: None,
        }],
    );
    assert_eq!(manifest_b.validate(), Ok(()));
}

#[test]
fn valid_engineering_profile_provenance_validates_and_round_trips() {
    let model_id = ModelId::new_v4();
    let provenance = valid_provenance();
    let manifest = ProjectManifestV1::new(
        ProjectId::new_v4(),
        "Profile Project",
        ProjectRoot::Model(model_id),
        Vec::new(),
        vec![ModelManifestEntry {
            id: model_id,
            source_kind: ModelSourceKind::Usd,
            storage_key: storage_key("model-a"),
            display_name: "Model A".to_owned(),
            engineering_profile: Some(provenance.clone()),
            source_baseline: None,
        }],
    );

    assert_eq!(manifest.validate(), Ok(()));

    let encoded = serde_json::to_string_pretty(&manifest).unwrap();
    let decoded: ProjectManifestV1 = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, manifest);
    assert_eq!(decoded.models[0].engineering_profile, Some(provenance));
}

#[test]
fn invalid_engineering_profile_provenance_is_rejected() {
    let model_id = ModelId::new_v4();
    let mut invalid_cases = Vec::new();

    for bad_token in [
        "",
        "   ",
        " leading",
        "trailing ",
        "with\nnewline",
        "with\0nul",
    ] {
        let mut bad_id = valid_provenance();
        bad_id.profile_id = bad_token.to_owned();
        invalid_cases.push(("profile_id", bad_id));

        let mut bad_version = valid_provenance();
        bad_version.profile_version = bad_token.to_owned();
        invalid_cases.push(("profile_version", bad_version));

        let mut bad_system = valid_provenance();
        bad_system.source_system = bad_token.to_owned();
        invalid_cases.push(("source_system", bad_system));
    }

    for bad_hash in [
        String::new(),
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        format!("{}g", "0".repeat(63)),
        format!("{} ", "0".repeat(63)),
    ] {
        let mut bad_profile_hash = valid_provenance();
        bad_profile_hash.profile_hash = bad_hash.clone();
        invalid_cases.push(("profile_hash", bad_profile_hash));

        let mut bad_recipe_hash = valid_provenance();
        bad_recipe_hash.normalization_recipe_hash = Some(bad_hash);
        invalid_cases.push(("normalization_recipe_hash", bad_recipe_hash));
    }

    for (field, provenance) in invalid_cases {
        let manifest = ProjectManifestV1::new(
            ProjectId::new_v4(),
            "Profile Project",
            ProjectRoot::Model(model_id),
            Vec::new(),
            vec![ModelManifestEntry {
                id: model_id,
                source_kind: ModelSourceKind::Usd,
                storage_key: storage_key("model-a"),
                display_name: "Model A".to_owned(),
                engineering_profile: Some(provenance),
                source_baseline: None,
            }],
        );
        assert_eq!(
            manifest.validate(),
            Err(ProjectManifestError::InvalidEngineeringProfileProvenance { id: model_id }),
            "invalid {field} must fail manifest validation"
        );
    }
}

fn valid_source_baseline(model_id: ModelId, snapshot_id: &str) -> SourceBaselineAssociation {
    SourceBaselineAssociation {
        snapshot_id: snapshot_id.to_owned(),
        ref_name: source_baseline_ref_name(model_id, snapshot_id),
        source_fingerprint: "0123456789abcdef".repeat(4),
        profile_hash: Some("fedcba9876543210".repeat(4)),
        normalization_recipe_hash: Some("abcdef0123456789".repeat(4)),
        source_document_scope: "revit:doc:building-a".to_owned(),
    }
}

#[test]
fn valid_source_baseline_association_validates_and_round_trips() {
    let model_id = ModelId::new_v4();
    let sha1_snapshot_id = "0123456789abcdef0123456789abcdef01234567";
    let sha256_snapshot_id = "0123456789abcdef".repeat(4);

    for snapshot_id in [sha1_snapshot_id, sha256_snapshot_id.as_str()] {
        let baseline = valid_source_baseline(model_id, snapshot_id);
        assert_eq!(
            baseline.ref_name,
            format!("{SOURCE_BASELINE_REF_PREFIX}{model_id}/{snapshot_id}")
        );

        let manifest = ProjectManifestV1::new(
            ProjectId::new_v4(),
            "Baseline Project",
            ProjectRoot::Model(model_id),
            Vec::new(),
            vec![ModelManifestEntry {
                id: model_id,
                source_kind: ModelSourceKind::Usd,
                storage_key: storage_key("model-a"),
                display_name: "Model A".to_owned(),
                engineering_profile: None,
                source_baseline: Some(baseline.clone()),
            }],
        );

        assert_eq!(manifest.validate(), Ok(()));

        let encoded = serde_json::to_string_pretty(&manifest).unwrap();
        let decoded: ProjectManifestV1 = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, manifest);
        assert_eq!(decoded.models[0].source_baseline, Some(baseline));
    }
}

#[test]
fn source_baseline_omits_none_optional_hashes_and_defaults_on_decode() {
    let project_id = ProjectId::new_v4();
    let model_id = ModelId::new_v4();
    let snapshot_id = "abcdef0123456789abcdef0123456789abcdef01";
    let ref_name = source_baseline_ref_name(model_id, snapshot_id);
    let json = serde_json::json!({
        "schema_version": PROJECT_MANIFEST_SCHEMA_VERSION,
        "project_id": project_id,
        "name": "Minimal Baseline Project",
        "root": { "Model": model_id },
        "scenes": [],
        "models": [{
            "id": model_id,
            "source_kind": "Usd",
            "storage_key": "model-a",
            "display_name": "Model A",
            "source_baseline": {
                "snapshot_id": snapshot_id,
                "ref_name": ref_name,
                "source_fingerprint": "0123456789abcdef".repeat(4),
                "source_document_scope": "usd:native"
            }
        }]
    });

    let decoded: ProjectManifestV1 = serde_json::from_value(json).unwrap();
    assert_eq!(decoded.validate(), Ok(()));
    let baseline = decoded.models[0]
        .source_baseline
        .as_ref()
        .expect("source_baseline must deserialize");
    assert_eq!(baseline.profile_hash, None);
    assert_eq!(baseline.normalization_recipe_hash, None);

    let reserialized = serde_json::to_value(&decoded).unwrap();
    let baseline_obj = reserialized["models"][0]["source_baseline"]
        .as_object()
        .unwrap();
    assert!(!baseline_obj.contains_key("profile_hash"));
    assert!(!baseline_obj.contains_key("normalization_recipe_hash"));
}

#[test]
fn invalid_source_baseline_association_is_rejected() {
    let model_id = ModelId::new_v4();
    let other_model_id = ModelId::new_v4();
    let valid_snapshot = "0123456789abcdef0123456789abcdef01234567";
    let mut invalid_cases = Vec::new();

    for bad_ref in [
        String::new(),
        format!("refs/heads/{model_id}/{valid_snapshot}"),
        source_baseline_ref_name(other_model_id, valid_snapshot),
        source_baseline_ref_name(model_id, "ffffffffffffffffffffffffffffffffffffffff"),
    ] {
        let mut baseline = valid_source_baseline(model_id, valid_snapshot);
        baseline.ref_name = bad_ref;
        invalid_cases.push(("ref_name", baseline));
    }

    for bad_snapshot in [
        String::new(),
        "a".repeat(39),
        "a".repeat(41),
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(40),
        "A".repeat(64),
        format!("{}g", "0".repeat(39)),
        format!("{}z", "0".repeat(63)),
    ] {
        let mut baseline = valid_source_baseline(model_id, valid_snapshot);
        baseline.snapshot_id = bad_snapshot.clone();
        baseline.ref_name = source_baseline_ref_name(model_id, &bad_snapshot);
        invalid_cases.push(("snapshot_id", baseline));
    }

    for bad_hash in [
        String::new(),
        "a".repeat(63),
        "a".repeat(65),
        "A".repeat(64),
        format!("{}g", "0".repeat(63)),
        format!("{} ", "0".repeat(63)),
    ] {
        let mut bad_fingerprint = valid_source_baseline(model_id, valid_snapshot);
        bad_fingerprint.source_fingerprint = bad_hash.clone();
        invalid_cases.push(("source_fingerprint", bad_fingerprint));

        let mut bad_profile = valid_source_baseline(model_id, valid_snapshot);
        bad_profile.profile_hash = Some(bad_hash.clone());
        invalid_cases.push(("profile_hash", bad_profile));

        let mut bad_recipe = valid_source_baseline(model_id, valid_snapshot);
        bad_recipe.normalization_recipe_hash = Some(bad_hash);
        invalid_cases.push(("normalization_recipe_hash", bad_recipe));
    }

    for bad_scope in [
        "",
        "   ",
        " leading",
        "trailing ",
        "with\nnewline",
        "with\0nul",
    ] {
        let mut baseline = valid_source_baseline(model_id, valid_snapshot);
        baseline.source_document_scope = bad_scope.to_owned();
        invalid_cases.push(("source_document_scope", baseline));
    }

    for (field, baseline) in invalid_cases {
        let manifest = ProjectManifestV1::new(
            ProjectId::new_v4(),
            "Baseline Project",
            ProjectRoot::Model(model_id),
            Vec::new(),
            vec![ModelManifestEntry {
                id: model_id,
                source_kind: ModelSourceKind::Usd,
                storage_key: storage_key("model-a"),
                display_name: "Model A".to_owned(),
                engineering_profile: None,
                source_baseline: Some(baseline),
            }],
        );
        assert_eq!(
            manifest.validate(),
            Err(ProjectManifestError::InvalidSourceBaseline { id: model_id }),
            "invalid {field} must fail manifest validation"
        );
    }
}
