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
    manifest.schema_version = 3;

    assert!(matches!(
        manifest.validate_schema_version(),
        Err(ProjectManifestError::UnsupportedSchemaVersion { actual: 3, .. })
    ));
}

#[test]
fn legacy_manifest_migration_derives_names_without_changing_identity() {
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
        }],
    );
    legacy.schema_version = 1;

    let migrated = legacy.migrate_legacy().unwrap();

    assert_eq!(migrated.schema_version, PROJECT_MANIFEST_SCHEMA_VERSION);
    assert_eq!(migrated.scenes[0].id, scene_id);
    assert_eq!(migrated.scenes[0].display_name, "legacy-scene");
    assert_eq!(migrated.models[0].id, model_id);
    assert_eq!(migrated.models[0].display_name, "legacy-model");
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

    let reserialized = serde_json::to_value(&decoded).unwrap();
    let provenance_object = reserialized["models"][0]["engineering_profile"]
        .as_object()
        .unwrap();
    assert!(
        !provenance_object.contains_key("normalization_recipe_hash"),
        "None normalization_recipe_hash must be omitted on serialization"
    );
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
            }],
        );
        assert_eq!(
            manifest.validate(),
            Err(ProjectManifestError::InvalidEngineeringProfileProvenance { id: model_id }),
            "invalid {field} must fail manifest validation"
        );
    }
}
