use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use openusd::sdf::{FieldKey, Layer, Path as SdfPath};
use openusd::usd::Stage;
use openusd::vt::Value;
use project_protocol::{
    AdoptionPatternSelector, AdoptionPropertySource, AdoptionTargetRole,
    GenericAdoptionApplyOutcome, GenericAdoptionApplyRequest, GenericAdoptionPreviewRequest,
    GenericAdoptionPreviewStatus, PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
    PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION, PlacementSpec, ProfileMigrationApplyOutcome,
    ProfileMigrationApplyRequest, ProfileMigrationPreviewRequest, ProfileMigrationStatus,
    ProjectCommitRequest, ProjectCommitTarget, ProjectWriteErrorCode, ProjectWriteTarget,
};
use tempfile::{TempDir, tempdir};
use usd_diff::TypedDiffConfig;
use usd_git::{GitRepository as _, Repository};
use usd_model::{
    HashDigest, ProfileMigrationMappingStatus, SemanticSnapshot, SnapshotId, SnapshotSource,
    SourceDocumentScope,
};
use usd_project::{ModelId, ProjectId};
use usd_semantic::{
    DerivedExtractionInput, IMPORT_PROFILES_DIR_ENV, ProfileRegistry, SemanticConfig,
    extract_derived_index,
};

use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::models::preparation::ProjectModelPreparationQueue;
use crate::project::models::service::publish_model;
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::service::ProjectApplicationService;
use crate::project::service::test_support::service_with_project;
use crate::project::storage::ProjectStorageLayout;
use crate::semantic::store::{
    SEMANTIC_CACHE_RELATIVE_PATH, SemanticStore, TursoSemanticStore,
    get_or_compute_comparison_result,
};

const BUILTIN_HOOPS_PROFILE_JSON: &str =
    include_str!("../../../../import_profiles/revit_hoops_cad.json");
const BUILTIN_OMNI_PROFILE_JSON: &str =
    include_str!("../../../../import_profiles/revit_omni_plugin_203.json");

static PROFILE_ENV_LOCK: Mutex<()> = Mutex::new(());

struct ScopedProfilesDir {
    _lock: MutexGuard<'static, ()>,
    dir: TempDir,
    previous: Option<std::ffi::OsString>,
}

impl ScopedProfilesDir {
    fn new(custom_profile_filename: &str, custom_profile_json: &str) -> Self {
        let lock = PROFILE_ENV_LOCK
            .lock()
            .expect("profile environment lock must not be poisoned");
        let dir = tempdir().expect("create temporary profiles directory");
        fs::write(
            dir.path().join("revit_hoops_cad.json"),
            BUILTIN_HOOPS_PROFILE_JSON,
        )
        .expect("write builtin hoops profile");
        fs::write(
            dir.path().join("revit_omni_plugin_203.json"),
            BUILTIN_OMNI_PROFILE_JSON,
        )
        .expect("write builtin omni profile");
        fs::write(
            dir.path().join(custom_profile_filename),
            custom_profile_json,
        )
        .expect("write custom test profile");

        let previous = std::env::var_os(IMPORT_PROFILES_DIR_ENV);
        // SAFETY: Serialized across all tests in this module via `PROFILE_ENV_LOCK`;
        // built-in profiles are also copied verbatim so concurrent unrelated unit tests
        // continue observing the exact built-in profile definitions.
        unsafe {
            std::env::set_var(IMPORT_PROFILES_DIR_ENV, dir.path());
        }
        Self {
            _lock: lock,
            dir,
            previous,
        }
    }

    fn update_custom_profile(&self, filename: &str, json: &str) {
        fs::write(self.dir.path().join(filename), json).expect("update custom test profile");
    }
}

impl Drop for ScopedProfilesDir {
    fn drop(&mut self) {
        // SAFETY: Restores prior environment variable while still holding `PROFILE_ENV_LOCK`.
        unsafe {
            match self.previous.as_ref() {
                Some(value) => std::env::set_var(IMPORT_PROFILES_DIR_ENV, value),
                None => std::env::remove_var(IMPORT_PROFILES_DIR_ENV),
            }
        }
    }
}

fn custom_profile_json(
    version: &str,
    id_attr: &str,
    display_attr: Option<&str>,
    allowed_kinds: &[&str],
) -> String {
    let display_json = match display_attr {
        Some(attr) => format!("\"{attr}\""),
        None => "null".to_owned(),
    };
    let kinds_json = allowed_kinds
        .iter()
        .map(|kind| format!("\"{kind}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"{{
  "schema_version": 1,
  "profile_id": "acme_bim_profile",
  "profile_version": "{version}",
  "source_system": "acme_bim",
  "selector": {{
    "layer_creator_prefix": "AcmeBimExporter ",
    "layer_creator_contains": null,
    "required_source_extensions": []
  }},
  "boundary": {{
    "allowed_specifiers": ["def"],
    "allowed_prim_types": ["Xform"],
    "allowed_kinds": [{kinds_json}],
    "allow_nested_identified_prims": true
  }},
  "exclusions": {{
    "excluded_path_segments": ["Prototypes", "Looks", "Cameras"],
    "exclude_prototype_subtrees": true,
    "exclude_non_owned_layers": true
  }},
  "identity": {{
    "instance_id_attribute": "{id_attr}",
    "instance_id_source": "application_guid",
    "allowed_value_types": ["string"],
    "display_name_attribute": {display_json}
  }},
  "type_mapping": {{
    "type_id_attribute": "acme:typeId",
    "type_name_attribute": "acme:typeName",
    "mode": "derived_index_only"
  }},
  "classification": {{
    "category_attribute": "acme:category",
    "family_name_attribute": null,
    "type_name_attribute": "acme:typeName"
  }},
  "normalization": {{
    "permit_safe_sibling_sort": true
  }},
  "capabilities": {{
    "engineering_identity": true,
    "bim_classification": true
  }},
  "conflict_policy": {{
    "duplicate_id": "fail_closed",
    "existing_nemeton_namespace": "idempotent_if_equal_else_fail_closed"
  }}
}}"#
    )
}

fn import_model_from_source(
    service: &mut ProjectApplicationService,
    project_id: ProjectId,
    source: &Path,
) -> ModelId {
    let queue = ProjectModelPreparationQueue::default();
    let prepared = queue.prepare("import-model".to_owned(), 1, source.to_path_buf());
    assert!(
        prepared.inspection.is_ok(),
        "model preparation should succeed: {:?}",
        prepared.inspection
    );
    publish_model(
        service,
        &queue,
        project_id,
        ProjectWriteTarget::Project(project_id),
        source,
        "import-model".to_owned(),
        1,
        PlacementSpec::Default,
    )
    .expect("model publication should succeed")
    .model_id
}

fn commit_all(service: &mut ProjectApplicationService, project_id: ProjectId, message: &str) {
    service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Project,
            message: message.to_owned(),
        })
        .expect("project commit should succeed");
}

fn project_root(dir: &Path) -> PathBuf {
    dir.join("projects/Project")
}

fn read_nemeton_field(layer_path: &Path, prim_path: &str, field: &str) -> Option<String> {
    let layer = Layer::open(layer_path.to_str().expect("utf8 path")).expect("layer opens");
    let value = layer
        .data()
        .try_field(
            &SdfPath::new(prim_path).unwrap(),
            FieldKey::CustomData.as_str(),
        )
        .expect("read customData")?;
    let Value::Dictionary(dict) = value.as_ref() else {
        return None;
    };
    let Some(Value::Dictionary(nemeton)) = dict.get("nemeton") else {
        return None;
    };
    match nemeton.get(field) {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Token(token)) => Some(token.as_str().to_owned()),
        _ => None,
    }
}

#[test]
fn preview_and_confirmed_apply_migrates_canonical_usda_records_history_and_purges_stale_turso_cache()
 {
    let v1_json = custom_profile_json("1.0.0", "acme:v1Id", Some("acme:label"), &["component"]);
    let v2_json = custom_profile_json("2.0.0", "acme:stableId", Some("acme:label"), &["component"]);
    let profiles_env = ScopedProfilesDir::new("acme_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let source = dir.path().join("plant.usda");
    fs::write(
        &source,
        r#"#usda 1.0
(
    defaultPrim = "World"
    customLayerData = {
        string creator = "AcmeBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "PumpA" (
        kind = "component"
    )
    {
        custom string acme:v1Id = "V1-PUMP-01"
        custom string acme:stableId = "STABLE-PUMP-01"
        custom string acme:label = "Feed Pump 01"
        custom string acme:typeId = "TYPE-PUMP-A"
        custom string acme:typeName = "Centrifugal Pump"
        custom double pressure = 6.5
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model_from_source(&mut service, project.id, &source);
    commit_all(&mut service, project.id, "Initial import under v1 profile");

    let root = project_root(dir.path());
    let repo = Repository::open(&root).unwrap();
    let head_before = repo.head().unwrap().map(|rev| rev.id().as_str().to_owned());

    let manifest_before = ManifestStore::read_current_canonical(&root).unwrap();
    let model_before = manifest_before.model(model_id).unwrap().clone();
    let prior_profile = model_before
        .engineering_profile
        .clone()
        .expect("v1 import recorded engineering profile");
    let baseline_before = model_before
        .source_baseline
        .clone()
        .expect("initial import recorded source baseline");
    assert!(prior_profile.previous_profiles.is_empty());

    let canonical_usda = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");
    assert_eq!(
        read_nemeton_field(&canonical_usda, "/World/PumpA", "id").as_deref(),
        Some("V1-PUMP-01")
    );

    // Seed the project's Turso cache with a v1 derived index, a v1 derived comparison,
    // a canonical SemanticSnapshot (must survive purge), and a sentinel geometry cache file.
    let db_path = root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    let geometry_cache_sentinel = root.join(".usdhub/cache/objects/shared/sentinel-mesh.blob");
    fs::create_dir_all(geometry_cache_sentinel.parent().unwrap()).unwrap();
    fs::write(&geometry_cache_sentinel, b"unaffected-geometry-payload").unwrap();

    let v1_registry = ProfileRegistry::load_latest_installed().unwrap();
    let v1_profile = v1_registry
        .match_layer_creator(Some("AcmeBimExporter 1.0"), Some("usda"))
        .unwrap()
        .unwrap()
        .clone();
    let ours_dir = ProjectStorageLayout::new(&root).canonical_model_import_dir(model_id);
    let stage = Stage::open(canonical_usda.to_str().unwrap()).unwrap();
    let fp = closure_directory_fingerprint(&ours_dir).unwrap();
    let v1_derived = extract_derived_index(
        &stage,
        &DerivedExtractionInput {
            source_scope: SourceDocumentScope::try_new(format!("model:{model_id}")).unwrap(),
            source_proof_hash: HashDigest::from_hex(&fp).unwrap(),
            revision_id: "git:initial".to_owned(),
            is_dirty_working: false,
            profile: Some(&v1_profile),
            prior_profile_hash: Some(v1_profile.profile_hash()),
            logical_root_dir: Some(ours_dir),
            layer_source_scopes: BTreeMap::new(),
            placement_prefix: Vec::new(),
            scene_member_paths: Vec::new(),
            runtime_occurrence_bindings: BTreeMap::new(),
        },
        &SemanticConfig::default(),
    )
    .unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut store = TursoSemanticStore::open(&db_path).await.unwrap();
        store
            .put_snapshot(&SemanticSnapshot {
                snapshot_id: SnapshotId("canonical-snap-1".to_owned()),
                source: SnapshotSource::GitCommit {
                    oid: "abc123".to_owned(),
                },
                config_hash: SemanticConfig::default().hash(),
                entities: HashMap::new(),
            })
            .await
            .unwrap();
        store.put_derived_index(&v1_derived, None).await.unwrap();
        drop(store);
        get_or_compute_comparison_result(
            &db_path,
            &v1_derived,
            &v1_derived,
            &TypedDiffConfig::default(),
        )
        .await
        .unwrap();
    });

    // Upgrade installed profile to v2.
    profiles_env.update_custom_profile("acme_bim.json", &v2_json);

    let preview = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
        })
        .expect("preview should succeed");
    assert_eq!(preview.status, ProfileMigrationStatus::MigrationAvailable);
    assert!(preview.requires_canonical_usda_write);
    assert_eq!(preview.summary.reconciled_count, 1);
    assert_eq!(preview.summary.unresolved_count, 0);
    assert!(
        preview
            .affected_paths
            .contains(&format!("imports/models/{model_id}/model.usda"))
    );
    assert!(preview.affected_paths.contains(&"project.json".to_owned()));
    // Preview must be strictly read-only.
    assert_eq!(
        read_nemeton_field(&canonical_usda, "/World/PumpA", "id").as_deref(),
        Some("V1-PUMP-01")
    );

    // Unconfirmed apply must block with zero mutations.
    let unconfirmed = service
        .apply_profile_migration(ProfileMigrationApplyRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
            binding: preview.binding.clone(),
            user_confirmed_canonical_write: false,
        })
        .expect("unconfirmed apply returns typed outcome");
    assert!(matches!(
        unconfirmed,
        ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::InvalidSelection,
            ..
        }
    ));
    assert_eq!(
        read_nemeton_field(&canonical_usda, "/World/PumpA", "id").as_deref(),
        Some("V1-PUMP-01")
    );

    // Explicit user-confirmed apply publishes canonical USDA + manifest provenance.
    let outcome = service
        .apply_profile_migration(ProfileMigrationApplyRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
            binding: preview.binding.clone(),
            user_confirmed_canonical_write: true,
        })
        .expect("confirmed apply should succeed");

    match outcome {
        ProfileMigrationApplyOutcome::Completed {
            summary,
            changed_paths,
            prior_profile_hash,
            applied_profile_hash,
            ..
        } => {
            assert_eq!(summary.reconciled_count, 1);
            assert_eq!(
                prior_profile_hash.as_deref(),
                Some(prior_profile.profile_hash.as_str())
            );
            assert_ne!(applied_profile_hash, prior_profile.profile_hash);
            assert!(changed_paths.contains(&format!("imports/models/{model_id}/model.usda")));
            assert!(changed_paths.contains(&"project.json".to_owned()));
        }
        other => panic!("expected Completed migration outcome, got {other:?}"),
    }

    // Canonical USDA now carries the reconciled v2 identity.
    assert_eq!(
        read_nemeton_field(&canonical_usda, "/World/PumpA", "id").as_deref(),
        Some("STABLE-PUMP-01")
    );

    // Manifest records v1 in previous_profiles and leaves source_baseline untouched.
    let manifest_after = ManifestStore::read_current_canonical(&root).unwrap();
    let model_after = manifest_after.model(model_id).unwrap();
    let updated_profile = model_after
        .engineering_profile
        .as_ref()
        .expect("migrated engineering profile present");
    assert_eq!(updated_profile.profile_version, "2.0.0");
    assert_eq!(updated_profile.previous_profiles.len(), 1);
    assert_eq!(
        updated_profile.previous_profiles[0].profile_hash,
        prior_profile.profile_hash
    );
    assert_eq!(
        model_after.source_baseline.as_ref(),
        Some(&baseline_before),
        "profile migration must leave retained source_baseline untouched"
    );

    // Zero automatic normal Git commits were created.
    let head_after = repo.head().unwrap().map(|rev| rev.id().as_str().to_owned());
    assert_eq!(head_after, head_before);

    // Subsequent preview reports UpToDate.
    let followup = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
        })
        .unwrap();
    assert_eq!(followup.status, ProfileMigrationStatus::UpToDate);
    assert!(!followup.requires_canonical_usda_write);

    // Surgical Turso purge removed stale v1 derived_indices + derived_comparisons
    // while keeping canonical snapshots and unaffected geometry caches completely intact.
    let (derived_count, comparison_count, snapshot_count): (i64, i64, i64) =
        runtime.block_on(async {
            let store = TursoSemanticStore::open(&db_path).await.unwrap();
            let d = store
                .connection()
                .query("SELECT COUNT(*) FROM derived_indices", ())
                .await
                .unwrap()
                .next()
                .await
                .unwrap()
                .unwrap()
                .get::<i64>(0)
                .unwrap();
            let c = store
                .connection()
                .query("SELECT COUNT(*) FROM derived_comparisons", ())
                .await
                .unwrap()
                .next()
                .await
                .unwrap()
                .unwrap()
                .get::<i64>(0)
                .unwrap();
            let s = store
                .connection()
                .query("SELECT COUNT(*) FROM snapshots", ())
                .await
                .unwrap()
                .next()
                .await
                .unwrap()
                .unwrap()
                .get::<i64>(0)
                .unwrap();
            (d, c, s)
        });
    assert_eq!(derived_count, 0, "stale v1 derived_indices must be purged");
    assert_eq!(
        comparison_count, 0,
        "stale v1 derived_comparisons must be purged"
    );
    assert_eq!(
        snapshot_count, 1,
        "canonical snapshots table must remain untouched"
    );
    assert_eq!(
        fs::read(&geometry_cache_sentinel).unwrap(),
        b"unaffected-geometry-payload",
        "unaffected geometry cache must remain intact"
    );
}

#[test]
fn apply_rejects_stale_preview_when_installed_profile_or_working_tree_changes() {
    let v1_json = custom_profile_json("1.0.0", "acme:v1Id", None, &["component"]);
    let v2_json = custom_profile_json("2.0.0", "acme:stableId", None, &["component"]);
    let v3_json = custom_profile_json("3.0.0", "acme:stableId", Some("acme:label"), &["component"]);
    let profiles_env = ScopedProfilesDir::new("acme_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let source = dir.path().join("valve.usda");
    fs::write(
        &source,
        r#"#usda 1.0
(
    defaultPrim = "World"
    customLayerData = {
        string creator = "AcmeBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "Valve" (
        kind = "component"
    )
    {
        custom string acme:v1Id = "V1-VALVE"
        custom string acme:stableId = "STABLE-VALVE"
        custom string acme:label = "Control Valve"
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model_from_source(&mut service, project.id, &source);
    let root = project_root(dir.path());
    let canonical_usda = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Preview against v2.
    profiles_env.update_custom_profile("acme_bim.json", &v2_json);
    let preview_v2 = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
        })
        .unwrap();
    assert_eq!(
        preview_v2.status,
        ProfileMigrationStatus::MigrationAvailable
    );

    // Case 1: Installed profile changes to v3 before apply -> StalePreview, zero writes.
    profiles_env.update_custom_profile("acme_bim.json", &v3_json);
    let stale_profile = service
        .apply_profile_migration(ProfileMigrationApplyRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
            binding: preview_v2.binding.clone(),
            user_confirmed_canonical_write: true,
        })
        .unwrap();
    assert!(matches!(
        stale_profile,
        ProfileMigrationApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));
    assert_eq!(
        read_nemeton_field(&canonical_usda, "/World/Valve", "id").as_deref(),
        Some("V1-VALVE")
    );

    // Case 2: Re-preview against v3, then mutate working-tree USDA -> StalePreview, zero writes.
    let preview_v3 = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
        })
        .unwrap();
    assert_eq!(
        preview_v3.status,
        ProfileMigrationStatus::MigrationAvailable
    );
    let mutated = fs::read_to_string(&canonical_usda).unwrap() + "\n# working-tree edit\n";
    fs::write(&canonical_usda, mutated).unwrap();

    let stale_tree = service
        .apply_profile_migration(ProfileMigrationApplyRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
            binding: preview_v3.binding,
            user_confirmed_canonical_write: true,
        })
        .unwrap();
    assert!(matches!(
        stale_tree,
        ProfileMigrationApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));
    assert_eq!(
        read_nemeton_field(&canonical_usda, "/World/Valve", "id").as_deref(),
        Some("V1-VALVE")
    );
}

#[test]
fn unresolved_missing_or_duplicate_native_ids_block_migration_fail_closed() {
    let v1_json = custom_profile_json("1.0.0", "acme:v1Id", None, &["component"]);
    let v2_missing_json = custom_profile_json("2.0.0", "acme:missingAttr", None, &["component"]);
    let v2_dup_json = custom_profile_json("2.0.0", "acme:dupAttr", None, &["component"]);
    let profiles_env = ScopedProfilesDir::new("acme_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let source = dir.path().join("conflict.usda");
    fs::write(
        &source,
        r#"#usda 1.0
(
    defaultPrim = "World"
    customLayerData = {
        string creator = "AcmeBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "UnitA" (
        kind = "component"
    )
    {
        custom string acme:v1Id = "U-1"
        custom string acme:dupAttr = "COLLIDING-ID"
    }
    def Xform "UnitB" (
        kind = "component"
    )
    {
        custom string acme:v1Id = "U-2"
        custom string acme:dupAttr = "COLLIDING-ID"
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model_from_source(&mut service, project.id, &source);
    let root = project_root(dir.path());
    let canonical_usda = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");
    let before_bytes = fs::read(&canonical_usda).unwrap();

    // Case 1: Missing native ID under upgraded profile -> Blocked fail-closed.
    profiles_env.update_custom_profile("acme_bim.json", &v2_missing_json);
    let preview_missing = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
        })
        .unwrap();
    assert!(matches!(
        preview_missing.status,
        ProfileMigrationStatus::Blocked {
            code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
            ..
        }
    ));
    assert_eq!(preview_missing.summary.unresolved_count, 2);
    assert!(
        preview_missing
            .summary
            .entries
            .iter()
            .all(|e| e.status == ProfileMigrationMappingStatus::Unresolved)
    );

    let apply_missing = service
        .apply_profile_migration(ProfileMigrationApplyRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
            binding: preview_missing.binding,
            user_confirmed_canonical_write: true,
        })
        .unwrap();
    assert!(matches!(
        apply_missing,
        ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
            unresolved_count: 2,
            ..
        }
    ));
    assert_eq!(fs::read(&canonical_usda).unwrap(), before_bytes);

    // Case 2: Duplicate native ID under upgraded profile -> Blocked fail-closed.
    profiles_env.update_custom_profile("acme_bim.json", &v2_dup_json);
    let preview_dup = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
        })
        .unwrap();
    assert!(matches!(
        preview_dup.status,
        ProfileMigrationStatus::Blocked {
            code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
            ..
        }
    ));
    assert!(preview_dup.summary.unresolved_count >= 1);

    let apply_dup = service
        .apply_profile_migration(ProfileMigrationApplyRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
            binding: preview_dup.binding,
            user_confirmed_canonical_write: true,
        })
        .unwrap();
    assert!(matches!(
        apply_dup,
        ProfileMigrationApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::ProfileMigrationUnresolved,
            ..
        }
    ));
    assert_eq!(fs::read(&canonical_usda).unwrap(), before_bytes);
}

#[test]
fn generic_selective_adoption_prims_and_generic_models_remain_untouched_by_profile_migration() {
    let v1_json = custom_profile_json("1.0.0", "acme:v1Id", None, &["component"]);
    let v2_json = custom_profile_json("2.0.0", "acme:stableId", None, &["component"]);
    let profiles_env = ScopedProfilesDir::new("acme_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());

    // 1. Pure generic model with selective adoption -> GenericOrNoMatchingProfile.
    let generic_source = dir.path().join("generic.usda");
    fs::write(
        &generic_source,
        r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Xform "Equipment"
    {
        def Xform "SkidA"
        {
            custom string assetTag = "SKID-100"
        }
    }
}
"#,
    )
    .unwrap();
    let generic_model_id = import_model_from_source(&mut service, project.id, &generic_source);
    let adoption_preview = service
        .preview_generic_adoption(GenericAdoptionPreviewRequest {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id: generic_model_id,
            selectors: vec![AdoptionPatternSelector {
                subtree_root: "/World/Equipment".to_owned(),
                prim_pattern: "/World/Equipment/*".to_owned(),
                prim_type_filter: Some("Xform".to_owned()),
            }],
            identity_property: AdoptionPropertySource::Attribute {
                name: "assetTag".to_owned(),
            },
            display_name_property: None,
            role: AdoptionTargetRole::Instance,
            type_id_property: None,
        })
        .unwrap();
    assert!(matches!(
        adoption_preview.status,
        GenericAdoptionPreviewStatus::Ready { .. }
    ));
    let adoption_apply = service
        .apply_generic_adoption(GenericAdoptionApplyRequest {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id: generic_model_id,
            binding: adoption_preview.binding,
            selectors: adoption_preview.selectors,
            identity_property: adoption_preview.identity_property,
            display_name_property: adoption_preview.display_name_property,
            role: adoption_preview.role,
            type_id_property: adoption_preview.type_id_property,
            user_acknowledged_stability_warning: true,
        })
        .unwrap();
    assert!(matches!(
        adoption_apply,
        GenericAdoptionApplyOutcome::Completed {
            enriched_count: 1,
            ..
        }
    ));

    let generic_preview = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id: generic_model_id,
        })
        .unwrap();
    assert!(matches!(
        generic_preview.status,
        ProfileMigrationStatus::GenericOrNoMatchingProfile { .. }
    ));

    // 2. Profile-matched model that also receives a selectively adopted prim:
    // migration updates the profile-owned prim and preserves the generic_adoption prim untouched.
    let mixed_source = dir.path().join("mixed.usda");
    fs::write(
        &mixed_source,
        r#"#usda 1.0
(
    defaultPrim = "World"
    customLayerData = {
        string creator = "AcmeBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "NativePump" (
        kind = "component"
    )
    {
        custom string acme:v1Id = "V1-NATIVE"
        custom string acme:stableId = "STABLE-NATIVE"
    }
    def Xform "ManualExtras"
    {
        def Xform "AdoptedValve" (
            kind = "component"
        )
        {
            custom string valveTag = "ADOPTED-42"
            custom string acme:stableId = "IGNORED-V2"
        }
    }
}
"#,
    )
    .unwrap();
    let mixed_model_id = import_model_from_source(&mut service, project.id, &mixed_source);
    let valve_adopt_preview = service
        .preview_generic_adoption(GenericAdoptionPreviewRequest {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id: mixed_model_id,
            selectors: vec![AdoptionPatternSelector {
                subtree_root: "/World/ManualExtras".to_owned(),
                prim_pattern: "/World/ManualExtras/*".to_owned(),
                prim_type_filter: Some("Xform".to_owned()),
            }],
            identity_property: AdoptionPropertySource::Attribute {
                name: "valveTag".to_owned(),
            },
            display_name_property: None,
            role: AdoptionTargetRole::Instance,
            type_id_property: None,
        })
        .unwrap();
    assert!(matches!(
        valve_adopt_preview.status,
        GenericAdoptionPreviewStatus::Ready {
            to_enrich_count: 1,
            ..
        }
    ));
    let valve_adopt_apply = service
        .apply_generic_adoption(GenericAdoptionApplyRequest {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id: mixed_model_id,
            binding: valve_adopt_preview.binding,
            selectors: valve_adopt_preview.selectors,
            identity_property: valve_adopt_preview.identity_property,
            display_name_property: valve_adopt_preview.display_name_property,
            role: valve_adopt_preview.role,
            type_id_property: valve_adopt_preview.type_id_property,
            user_acknowledged_stability_warning: true,
        })
        .unwrap();
    assert!(matches!(
        valve_adopt_apply,
        GenericAdoptionApplyOutcome::Completed {
            enriched_count: 1,
            ..
        }
    ));

    profiles_env.update_custom_profile("acme_bim.json", &v2_json);

    let mixed_preview = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id: mixed_model_id,
        })
        .unwrap();
    assert_eq!(
        mixed_preview.status,
        ProfileMigrationStatus::MigrationAvailable
    );
    assert_eq!(mixed_preview.untouched_generic_adoption_count, 1);

    let applied = service
        .apply_profile_migration(ProfileMigrationApplyRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id: mixed_model_id,
            binding: mixed_preview.binding,
            user_confirmed_canonical_write: true,
        })
        .unwrap();
    assert!(matches!(
        applied,
        ProfileMigrationApplyOutcome::Completed { .. }
    ));

    let root = project_root(dir.path());
    let mixed_usda = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(mixed_model_id)
        .join("model.usda");
    assert_eq!(
        read_nemeton_field(&mixed_usda, "/World/NativePump", "id").as_deref(),
        Some("STABLE-NATIVE")
    );
    assert_eq!(
        read_nemeton_field(&mixed_usda, "/World/ManualExtras/AdoptedValve", "source").as_deref(),
        Some("generic_adoption")
    );
    assert_eq!(
        read_nemeton_field(&mixed_usda, "/World/ManualExtras/AdoptedValve", "id").as_deref(),
        Some("ADOPTED-42")
    );
}
