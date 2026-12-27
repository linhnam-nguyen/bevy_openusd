//! End-to-end engineering lifecycle, profile migration, scoped commit,
//! three-way reimport, selective generic adoption, historical comparison, and
//! cache corruption recovery qualification tests.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, MutexGuard};

use openusd::sdf::{FieldKey, Layer, Path as SdfPath};
use openusd::usd::Stage;
use openusd::vt::Value;
use project_protocol::{
    AdoptionPatternSelector, AdoptionPropertySource, AdoptionTargetRole, ChangeCategory,
    ChangePresence, CommitScopeNodeSelection, GenericAdoptionApplyOutcome,
    GenericAdoptionApplyRequest, GenericAdoptionPreviewRequest, GenericAdoptionPreviewStatus,
    LocalSelectionToken, PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
    PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION, PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
    PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION, PROJECT_REIMPORT_PROTOCOL_VERSION, PlacementSpec,
    ProfileMigrationApplyOutcome, ProfileMigrationApplyRequest, ProfileMigrationPreviewRequest,
    ProfileMigrationStatus, ProjectCommitRequest, ProjectCommitTarget, ProjectWriteErrorCode,
    ProjectWriteTarget, ReimportConfirmOutcome, ReimportConfirmRequest, ReimportPlanRequest,
    ReimportPlanStatus, RevisionComparisonRequest, RevisionComparisonTarget, ScopedCommitOutcome,
    ScopedCommitRequest,
};
use tempfile::{TempDir, tempdir};
use usd_diff::{TypedDiffConfig, compare_derived_indices};
use usd_git::{GitRepository as _, Repository};
use usd_model::{
    EngineeringEntityKey, EngineeringRole, HashDigest, OccurrenceEngineeringBinding,
    ProfileMigrationMappingStatus, SourceDocumentScope,
};
use usd_project::{ModelId, ProjectId, ProjectManifestV1, SceneId};
use usd_semantic::{
    DerivedExtractionInput, IMPORT_PROFILES_DIR_ENV, ProfileRegistry, SemanticConfig,
    extract_derived_index,
};
use usdview::project::service::{ProjectApplicationService, ProjectModelPreparationQueue};

const BUILTIN_HOOPS_PROFILE_JSON: &str = include_str!("../../import_profiles/revit_hoops_cad.json");
const BUILTIN_OMNI_PROFILE_JSON: &str =
    include_str!("../../import_profiles/revit_omni_plugin_203.json");

static PROFILE_ENV_LOCK: Mutex<()> = Mutex::new(());

struct ScopedProfilesDir {
    _lock: MutexGuard<'static, ()>,
    dir: TempDir,
    previous: Option<std::ffi::OsString>,
}

impl ScopedProfilesDir {
    fn new(custom_filename: &str, custom_json: &str) -> Self {
        let lock = PROFILE_ENV_LOCK
            .lock()
            .expect("profile env mutex must not be poisoned");
        let dir = tempdir().expect("create temp profile dir");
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
        fs::write(dir.path().join(custom_filename), custom_json).expect("write custom profile");

        let previous = std::env::var_os(IMPORT_PROFILES_DIR_ENV);
        // SAFETY: Serialized across all tests in this binary by `PROFILE_ENV_LOCK`.
        unsafe {
            std::env::set_var(IMPORT_PROFILES_DIR_ENV, dir.path());
        }
        Self {
            _lock: lock,
            dir,
            previous,
        }
    }

    fn update(&self, filename: &str, json: &str) {
        fs::write(self.dir.path().join(filename), json).expect("update custom profile");
    }
}

impl Drop for ScopedProfilesDir {
    fn drop(&mut self) {
        // SAFETY: Restores previous env var while holding `PROFILE_ENV_LOCK`.
        unsafe {
            match self.previous.as_ref() {
                Some(val) => std::env::set_var(IMPORT_PROFILES_DIR_ENV, val),
                None => std::env::remove_var(IMPORT_PROFILES_DIR_ENV),
            }
        }
    }
}

fn qualification_profile_json(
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
        .map(|k| format!("\"{k}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"{{
  "schema_version": 1,
  "profile_id": "qualification_bim",
  "profile_version": "{version}",
  "source_system": "qual_bim",
  "selector": {{
    "layer_creator_prefix": "QualBimExporter ",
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
    "type_id_attribute": "qual:typeId",
    "type_name_attribute": "qual:typeName",
    "mode": "derived_index_only"
  }},
  "classification": {{
    "category_attribute": "qual:category",
    "family_name_attribute": null,
    "type_name_attribute": "qual:typeName"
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

fn create_test_project(workspace: &Path) -> (ProjectApplicationService, ProjectId, PathBuf) {
    let registry_path = workspace.join("registry/projects.json");
    let projects_parent = workspace.join("projects");
    fs::create_dir_all(&projects_parent).expect("create projects parent dir");
    let mut service = ProjectApplicationService::open(&registry_path).expect("open service");
    let created = service
        .create_project(&projects_parent, "QualificationProject")
        .expect("create project");
    let root = projects_parent.join("QualificationProject");
    (service, created.id, root)
}

fn import_model(
    service: &mut ProjectApplicationService,
    project_id: ProjectId,
    target: ProjectWriteTarget,
    source: &Path,
    op_id: &str,
) -> ModelId {
    let queue = ProjectModelPreparationQueue::default();
    let prep = queue.prepare(op_id.to_owned(), 1, source.to_path_buf());
    assert!(
        prep.inspection.is_ok(),
        "model preparation failed: {:?}",
        prep.inspection
    );
    service
        .publish_model(
            &queue,
            project_id,
            target,
            source,
            op_id.to_owned(),
            1,
            PlacementSpec::Default,
        )
        .expect("publish model")
        .model_id
}

fn commit_project(
    service: &mut ProjectApplicationService,
    project_id: ProjectId,
    message: &str,
) -> String {
    let response = service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Project,
            message: message.to_owned(),
        })
        .expect("commit project");
    response.revision.id
}

fn read_manifest(project_root: &Path) -> ProjectManifestV1 {
    let raw = fs::read_to_string(project_root.join("project.json")).expect("read project.json");
    serde_json::from_str(&raw).expect("parse project.json")
}

fn read_nemeton_id(layer_path: &Path, prim_path: &str) -> Option<String> {
    let layer = Layer::open(layer_path.to_str().expect("utf8 path")).expect("open layer");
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
    match nemeton.get("id") {
        Some(Value::String(id)) => Some(id.clone()),
        Some(Value::Token(token)) => Some(token.as_str().to_owned()),
        _ => None,
    }
}

fn compare_commits(
    service: &ProjectApplicationService,
    project_id: ProjectId,
    baseline_commit: &str,
    target_commit: &str,
) -> project_protocol::RevisionComparisonResponse {
    let cancelled = AtomicBool::new(false);
    service
        .compare_revisions(
            RevisionComparisonRequest {
                protocol_version: PROJECT_COMMIT_GRAPH_PROTOCOL_VERSION,
                project_id,
                query_generation: 1,
                baseline: RevisionComparisonTarget::Commit {
                    commit_id: baseline_commit.to_owned(),
                },
                target: RevisionComparisonTarget::Commit {
                    commit_id: target_commit.to_owned(),
                },
            },
            &cancelled,
        )
        .expect("compare revisions succeeds")
}

/// Scenario 1: Same USD evaluated under an upgraded profile (selector/boundary change,
/// stable native IDs) reconciles mapping cleanly with migration tracked separately and
/// zero false engineering creates/deletes; missing/ambiguous native ID surfaces explicit
/// `Unresolved` with zero synthetic IDs.
#[test]
fn same_usd_upgraded_profile_reconciles_without_false_engineering_creates_or_deletes_and_flags_unresolved()
 {
    let v1_json = qualification_profile_json("1.0.0", "qual:v1Id", None, &["component"]);
    let v2_json =
        qualification_profile_json("2.0.0", "qual:v2Id", Some("qual:name"), &["component"]);
    let v2_missing_json =
        qualification_profile_json("2.0.0", "qual:missingId", None, &["component"]);
    let profiles_env = ScopedProfilesDir::new("qual_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let usda_path = dir.path().join("same_model.usda");
    fs::write(
        &usda_path,
        r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1.0
    upAxis = "Z"
    customLayerData = {
        string creator = "QualBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "BeamA" (
        kind = "component"
        customData = {
            dictionary nemeton = {
                string source = "qual_bim"
                string role = "instance"
                string id = "V1-BEAM-A"
            }
        }
    )
    {
        custom string qual:v1Id = "V1-BEAM-A"
        custom string qual:v2Id = "V2-BEAM-A"
        custom string qual:name = "Main Beam A"
        custom double loadKn = 120.0
    }
}
"#,
    )
    .unwrap();

    let v1_reg = ProfileRegistry::load_latest_installed().unwrap();
    let v1_prof = v1_reg
        .match_layer_creator(Some("QualBimExporter 1.0"), Some("usda"))
        .unwrap()
        .unwrap()
        .clone();

    profiles_env.update("qual_bim.json", &v2_json);
    let v2_reg = ProfileRegistry::load_latest_installed().unwrap();
    let v2_prof = v2_reg
        .match_layer_creator(Some("QualBimExporter 1.0"), Some("usda"))
        .unwrap()
        .unwrap()
        .clone();

    let stage = Stage::open(usda_path.to_str().unwrap()).unwrap();
    let scope = SourceDocumentScope::try_new("model:beam-test").unwrap();
    let proof = HashDigest::new(*blake3::hash(fs::read(&usda_path).unwrap().as_slice()).as_bytes());
    let config = SemanticConfig::default();

    let left = extract_derived_index(
        &stage,
        &DerivedExtractionInput {
            source_scope: scope.clone(),
            source_proof_hash: proof,
            revision_id: "rev:before".to_owned(),
            is_dirty_working: false,
            profile: Some(&v2_prof),
            prior_profile_hash: Some(v1_prof.profile_hash()),
            logical_root_dir: Some(dir.path().to_path_buf()),
            layer_source_scopes: BTreeMap::new(),
            placement_prefix: Vec::new(),
            scene_member_paths: Vec::new(),
            runtime_occurrence_bindings: BTreeMap::new(),
        },
        &config,
    )
    .unwrap();

    let right = extract_derived_index(
        &stage,
        &DerivedExtractionInput {
            source_scope: scope.clone(),
            source_proof_hash: proof,
            revision_id: "rev:after".to_owned(),
            is_dirty_working: false,
            profile: Some(&v2_prof),
            prior_profile_hash: Some(v2_prof.profile_hash()),
            logical_root_dir: Some(dir.path().to_path_buf()),
            layer_source_scopes: BTreeMap::new(),
            placement_prefix: Vec::new(),
            scene_member_paths: Vec::new(),
            runtime_occurrence_bindings: BTreeMap::new(),
        },
        &config,
    )
    .unwrap();

    let comparison = compare_derived_indices(&left, &right, &TypedDiffConfig::default()).unwrap();
    assert_eq!(comparison.summary.instances.created, 0);
    assert_eq!(comparison.summary.instances.deleted, 0);
    assert_eq!(comparison.summary.instances.modified, 0);
    assert_eq!(comparison.summary.instances.unchanged, 1);
    assert!(comparison.summary.migration_reconciled_count >= 1);
    assert_eq!(comparison.summary.migration_unresolved_count, 0);
    assert!(
        comparison
            .profile_migration
            .as_ref()
            .is_some_and(|summary| summary.reconciled_count >= 1),
        "migration effects must be surfaced separately in profile_migration"
    );

    // Missing native ID under upgraded profile -> explicit Unresolved, zero synthetic IDs.
    profiles_env.update("qual_bim.json", &v2_missing_json);
    let v2_missing_reg = ProfileRegistry::load_latest_installed().unwrap();
    let v2_missing_prof = v2_missing_reg
        .match_layer_creator(Some("QualBimExporter 1.0"), Some("usda"))
        .unwrap()
        .unwrap()
        .clone();
    let unresolved_index = extract_derived_index(
        &stage,
        &DerivedExtractionInput {
            source_scope: scope,
            source_proof_hash: proof,
            revision_id: "rev:unresolved".to_owned(),
            is_dirty_working: false,
            profile: Some(&v2_missing_prof),
            prior_profile_hash: Some(v1_prof.profile_hash()),
            logical_root_dir: Some(dir.path().to_path_buf()),
            layer_source_scopes: BTreeMap::new(),
            placement_prefix: Vec::new(),
            scene_member_paths: Vec::new(),
            runtime_occurrence_bindings: BTreeMap::new(),
        },
        &config,
    )
    .unwrap();
    assert!(
        unresolved_index.engineering_entities.is_empty(),
        "unresolved prim must not receive a synthetic engineering identity"
    );
    assert_eq!(unresolved_index.migration_entries.len(), 1);
    assert_eq!(
        unresolved_index.migration_entries[0].status,
        ProfileMigrationMappingStatus::Unresolved
    );
}

/// Scenario 2: Upgraded profile + real parameter & geometry change retains actual
/// engineering change AND surfaces profile migration separately without suppression.
#[test]
fn upgraded_profile_with_real_parameter_and_geometry_change_retains_engineering_delta_separately() {
    let v1_json = qualification_profile_json("1.0.0", "qual:v1Id", None, &["component"]);
    let v2_json =
        qualification_profile_json("2.0.0", "qual:v2Id", Some("qual:name"), &["component"]);
    let profiles_env = ScopedProfilesDir::new("qual_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let (mut service, project_id, root) = create_test_project(dir.path());
    let src = dir.path().join("column.usda");
    fs::write(
        &src,
        r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1.0
    upAxis = "Z"
    customLayerData = {
        string creator = "QualBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "ColumnA" (
        kind = "component"
    )
    {
        custom string qual:v1Id = "COL-V1-01"
        custom string qual:v2Id = "COL-V2-01"
        custom string qual:name = "Structural Column 01"
        custom double loadRating = 250.0
        def Mesh "Body"
        {
            int[] faceVertexCounts = [3]
            int[] faceVertexIndices = [0, 1, 2]
            point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
        }
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model(
        &mut service,
        project_id,
        ProjectWriteTarget::Project(project_id),
        &src,
        "import-col",
    );
    let commit_1 = commit_project(&mut service, project_id, "Commit 1 under v1");

    // Mutate BOTH a real engineering parameter (loadRating) and real geometry (points).
    let canonical_usda = root
        .join("imports/models")
        .join(model_id.to_string())
        .join("model.usda");
    let edited = fs::read_to_string(&canonical_usda)
        .unwrap()
        .replace("250", "400")
        .replace("(0, 1, 0)", "(0, 2.5, 0)");
    fs::write(&canonical_usda, edited).unwrap();
    let commit_2 = commit_project(
        &mut service,
        project_id,
        "Commit 2 parameter and geometry edit",
    );

    // Upgrade profile to v2 and compare commit_1 -> commit_2.
    profiles_env.update("qual_bim.json", &v2_json);
    let response = compare_commits(&service, project_id, &commit_1, &commit_2);
    let result = &response.result;

    assert_eq!(result.summary.instances.created, 0);
    assert_eq!(result.summary.instances.deleted, 0);
    assert_eq!(result.summary.instances.modified, 1);
    let change = &result.engineering_instances[0];
    assert_eq!(change.presence, ChangePresence::Modified);
    assert!(
        change.categories.contains(ChangeCategory::Properties),
        "real parameter change must be retained"
    );
    assert!(
        change.categories.contains(ChangeCategory::Geometry),
        "real geometry change must be retained"
    );
    assert!(
        result
            .profile_migration
            .as_ref()
            .is_some_and(|summary| summary.reconciled_count >= 1),
        "profile migration must remain separately visible alongside real engineering deltas"
    );
}

/// Scenario 3: Historical read-only comparison across immutable Git commits after
/// profile upgrade recomputes under the common latest profile, updates Turso cache
/// keyed by the new profile hash, leaves immutable Git commits and
/// `refs/nemeton/sources/*` bit-for-bit untouched, and preserves unaffected geometry cache.
#[test]
fn historical_readonly_comparison_after_profile_upgrade_recomputes_under_latest_without_mutating_git_or_geometry_cache()
 {
    let v1_json = qualification_profile_json("1.0.0", "qual:v1Id", None, &["component"]);
    let v2_json =
        qualification_profile_json("2.0.0", "qual:v2Id", Some("qual:name"), &["component"]);
    let profiles_env = ScopedProfilesDir::new("qual_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let (mut service, project_id, root) = create_test_project(dir.path());
    let src = dir.path().join("duct.usda");
    fs::write(
        &src,
        r#"#usda 1.0
(
    defaultPrim = "World"
    customLayerData = {
        string creator = "QualBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "DuctA" (
        kind = "component"
    )
    {
        custom string qual:v1Id = "DUCT-V1"
        custom string qual:v2Id = "DUCT-V2"
        custom string qual:name = "Supply Duct"
        custom double airflow = 10.0
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model(
        &mut service,
        project_id,
        ProjectWriteTarget::Project(project_id),
        &src,
        "import-duct",
    );
    let commit_1 = commit_project(&mut service, project_id, "Commit 1");

    let canonical_usda = root
        .join("imports/models")
        .join(model_id.to_string())
        .join("model.usda");
    let edited = fs::read_to_string(&canonical_usda)
        .unwrap()
        .replace("10", "18");
    fs::write(&canonical_usda, edited).unwrap();
    let commit_2 = commit_project(&mut service, project_id, "Commit 2");

    let repo = Repository::open(&root).unwrap();
    let baseline_ref = read_manifest(&root)
        .models
        .into_iter()
        .find(|m| m.id == model_id)
        .unwrap()
        .source_baseline
        .unwrap();
    let mat_before_dir = tempdir().unwrap();
    repo.materialize_revision(
        &usd_git::RevisionId::new(commit_1.clone()),
        mat_before_dir.path(),
    )
    .unwrap();
    let commit_1_usda_before = fs::read(
        mat_before_dir
            .path()
            .join("imports/models")
            .join(model_id.to_string())
            .join("model.usda"),
    )
    .unwrap();
    let source_snap_before_dir = tempdir().unwrap();
    repo.materialize_source_snapshot(
        &baseline_ref.ref_name,
        &usd_git::RevisionId::new(baseline_ref.snapshot_id.clone()),
        source_snap_before_dir.path(),
    )
    .unwrap();
    let source_snap_before = fs::read(source_snap_before_dir.path().join("model.usda")).unwrap();

    // Plant an unaffected geometry cache sentinel.
    let geom_sentinel = root.join(".usdhub/cache/objects/shared/geometry-preserve.blob");
    fs::create_dir_all(geom_sentinel.parent().unwrap()).unwrap();
    fs::write(&geom_sentinel, b"geometry-cache-intact").unwrap();

    // Run comparison under v1 first to populate v1 cache entries.
    let resp_v1 = compare_commits(&service, project_id, &commit_1, &commit_2);
    let hash_v1 = resp_v1
        .result
        .identity
        .recipe
        .profile_hash
        .expect("v1 recipe profile hash");

    // Upgrade profile to v2 and run read-only historical comparison again.
    profiles_env.update("qual_bim.json", &v2_json);
    let resp_v2 = compare_commits(&service, project_id, &commit_1, &commit_2);
    let hash_v2 = resp_v2
        .result
        .identity
        .recipe
        .profile_hash
        .expect("v2 recipe profile hash");

    assert_ne!(
        hash_v1, hash_v2,
        "cache recipe must key by upgraded profile hash"
    );
    assert_eq!(resp_v2.result.summary.instances.modified, 1);
    assert!(
        resp_v2
            .result
            .profile_migration
            .as_ref()
            .is_some_and(|summary| summary.reconciled_count >= 1)
    );

    // Immutable Git commit bytes & source snapshot ref are bit-for-bit untouched.
    let mat_after_dir = tempdir().unwrap();
    repo.materialize_revision(&usd_git::RevisionId::new(commit_1), mat_after_dir.path())
        .unwrap();
    let commit_1_usda_after = fs::read(
        mat_after_dir
            .path()
            .join("imports/models")
            .join(model_id.to_string())
            .join("model.usda"),
    )
    .unwrap();
    assert_eq!(commit_1_usda_before, commit_1_usda_after);

    let source_snap_after_dir = tempdir().unwrap();
    repo.materialize_source_snapshot(
        &baseline_ref.ref_name,
        &usd_git::RevisionId::new(baseline_ref.snapshot_id),
        source_snap_after_dir.path(),
    )
    .unwrap();
    assert_eq!(
        source_snap_before,
        fs::read(source_snap_after_dir.path().join("model.usda")).unwrap()
    );
    assert_eq!(fs::read(&geom_sentinel).unwrap(), b"geometry-cache-intact");
}

/// Scenario 4: Changing installed profile while a reimport plan is pending causes
/// `confirm_model_reimport` to reject with `NeedsReplan { ReimportStalePlan }`;
/// replanning and confirming under the upgraded profile reconciles cleanly and
/// records `previous_profiles` while keeping branch-specific `source_baseline`.
#[test]
fn reimport_rejects_midflight_profile_change_and_reconciles_upgraded_profile_with_branch_baseline()
{
    let v1_json = qualification_profile_json("1.0.0", "qual:v1Id", None, &["component"]);
    let v2_json =
        qualification_profile_json("2.0.0", "qual:v2Id", Some("qual:name"), &["component"]);
    let profiles_env = ScopedProfilesDir::new("qual_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let (mut service, project_id, root) = create_test_project(dir.path());
    let src_v1 = dir.path().join("equip_v1.usda");
    fs::write(
        &src_v1,
        r#"#usda 1.0
(
    defaultPrim = "World"
    customLayerData = {
        string creator = "QualBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "Chiller" (
        kind = "component"
    )
    {
        custom string qual:v1Id = "CH-V1"
        custom string qual:v2Id = "CH-V2"
        custom string qual:name = "Chiller 01"
        custom double capacityKw = 500.0
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model(
        &mut service,
        project_id,
        ProjectWriteTarget::Project(project_id),
        &src_v1,
        "import-chiller",
    );
    commit_project(&mut service, project_id, "Baseline commit");

    let prior_hash = read_manifest(&root)
        .models
        .into_iter()
        .find(|m| m.id == model_id)
        .unwrap()
        .engineering_profile
        .unwrap()
        .profile_hash;

    // Incoming source revision updates capacityKw.
    let src_v2 = dir.path().join("equip_v2.usda");
    fs::write(
        &src_v2,
        fs::read_to_string(&src_v1).unwrap().replace("500", "650"),
    )
    .unwrap();

    let plan_v1 = service
        .plan_model_reimport(
            ReimportPlanRequest {
                protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
                project_id,
                model_id,
                source: LocalSelectionToken::new(src_v2.to_string_lossy().into_owned()),
                operation_id: "reimport-plan-1".to_owned(),
                generation: 1,
            },
            &src_v2,
        )
        .expect("reimport plan v1 succeeds");
    assert!(matches!(plan_v1.status, ReimportPlanStatus::Ready { .. }));

    // Upgrade profile mid-flight while plan_v1 is pending!
    profiles_env.update("qual_bim.json", &v2_json);

    let stale_confirm = service
        .confirm_model_reimport(
            ReimportConfirmRequest {
                protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
                project_id,
                model_id,
                source: LocalSelectionToken::new(src_v2.to_string_lossy().into_owned()),
                binding: plan_v1.binding,
                resolutions: Vec::new(),
                allow_initial_rebaseline: false,
            },
            &src_v2,
        )
        .expect("confirm returns typed NeedsReplan");
    assert!(matches!(
        stale_confirm,
        ReimportConfirmOutcome::NeedsReplan {
            code: ProjectWriteErrorCode::ReimportStalePlan,
            ..
        }
    ));

    // Replan and confirm under v2 -> reconciles cleanly, records previous_profiles, updates baseline.
    let plan_v2 = service
        .plan_model_reimport(
            ReimportPlanRequest {
                protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
                project_id,
                model_id,
                source: LocalSelectionToken::new(src_v2.to_string_lossy().into_owned()),
                operation_id: "reimport-plan-2".to_owned(),
                generation: 2,
            },
            &src_v2,
        )
        .expect("reimport plan v2 succeeds");
    assert!(matches!(plan_v2.status, ReimportPlanStatus::Ready { .. }));
    assert!(
        plan_v2
            .diagnostics
            .iter()
            .any(|line| line.contains("profile migration")),
        "reimport plan must track profile migration diagnostics separately"
    );

    let confirmed = service
        .confirm_model_reimport(
            ReimportConfirmRequest {
                protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
                project_id,
                model_id,
                source: LocalSelectionToken::new(src_v2.to_string_lossy().into_owned()),
                binding: plan_v2.binding,
                resolutions: Vec::new(),
                allow_initial_rebaseline: false,
            },
            &src_v2,
        )
        .expect("reimport confirm v2 succeeds");
    assert!(matches!(
        confirmed,
        ReimportConfirmOutcome::Completed { .. }
    ));

    let manifest_after = read_manifest(&root);
    let model_after = manifest_after
        .models
        .iter()
        .find(|m| m.id == model_id)
        .unwrap();
    let prof_after = model_after.engineering_profile.as_ref().unwrap();
    assert_eq!(prof_after.profile_version, "2.0.0");
    assert!(
        prof_after
            .previous_profiles
            .iter()
            .any(|prior| prior.profile_hash == prior_hash),
        "reimport under upgraded profile must retain prior profile provenance"
    );
    assert!(model_after.source_baseline.is_some());
}

/// Scenario 5: Partial generic selective adoption + repeated placements preserves
/// scoped engineering identity (1 entity, 2 physical occurrences) and generic technical
/// traceability without synthesizing UUIDs or types.
#[test]
fn partial_generic_adoption_with_linked_placements_and_type_ambiguity_preserves_scoped_identity() {
    let dir = tempdir().unwrap();
    let (mut service, project_id, root) = create_test_project(dir.path());
    let src = dir.path().join("generic_assembly.usda");
    fs::write(
        &src,
        r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Xform "AdoptedGroup"
    {
        def Xform "MotorA"
        {
            custom string tag = "MTR-01"
        }
    }
    def Xform "UnadoptedBracket"
    {
        custom double thickness = 12.0
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model(
        &mut service,
        project_id,
        ProjectWriteTarget::Project(project_id),
        &src,
        "import-generic",
    );

    let preview = service
        .preview_generic_adoption(GenericAdoptionPreviewRequest {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id,
            model_id,
            selectors: vec![AdoptionPatternSelector {
                subtree_root: "/World/AdoptedGroup".to_owned(),
                prim_pattern: "/World/AdoptedGroup/*".to_owned(),
                prim_type_filter: Some("Xform".to_owned()),
            }],
            identity_property: AdoptionPropertySource::Attribute {
                name: "tag".to_owned(),
            },
            display_name_property: None,
            role: AdoptionTargetRole::Instance,
            type_id_property: None,
        })
        .unwrap();
    assert!(matches!(
        preview.status,
        GenericAdoptionPreviewStatus::Ready {
            to_enrich_count: 1,
            ..
        }
    ));
    let applied = service
        .apply_generic_adoption(GenericAdoptionApplyRequest {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id,
            model_id,
            binding: preview.binding,
            selectors: preview.selectors,
            identity_property: preview.identity_property,
            display_name_property: preview.display_name_property,
            role: preview.role,
            type_id_property: preview.type_id_property,
            user_acknowledged_stability_warning: true,
        })
        .unwrap();
    assert!(matches!(
        applied,
        GenericAdoptionApplyOutcome::Completed {
            enriched_count: 1,
            ..
        }
    ));

    // Compose two repeated placements referencing the same canonical adopted model.
    let canonical_usda = root
        .join("imports/models")
        .join(model_id.to_string())
        .join("model.usda");
    let composed_scene = dir.path().join("two_placements.usda");
    fs::write(
        &composed_scene,
        format!(
            r#"#usda 1.0
(
    defaultPrim = "Scene"
)

def Xform "Scene"
{{
    def Xform "PlacementA" (
        prepend references = @{}@</World>
    ) {{}}
    def Xform "PlacementB" (
        prepend references = @{}@</World>
    ) {{}}
}}
"#,
            canonical_usda.to_string_lossy().replace('\\', "/"),
            canonical_usda.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();

    let stage = Stage::open(composed_scene.to_str().unwrap()).unwrap();
    let scope = SourceDocumentScope::try_new(format!("model:{model_id}")).unwrap();
    let mut layer_scopes = BTreeMap::new();
    let model_layer_rel = format!("imports/models/{model_id}/model.usda");
    layer_scopes.insert(model_layer_rel, scope.clone());

    let derived = extract_derived_index(
        &stage,
        &DerivedExtractionInput {
            source_scope: SourceDocumentScope::try_new("scene:linked").unwrap(),
            source_proof_hash: HashDigest::new([0x55; 32]),
            revision_id: "linked-placements".to_owned(),
            is_dirty_working: false,
            profile: None,
            prior_profile_hash: None,
            logical_root_dir: Some(root),
            layer_source_scopes: layer_scopes,
            placement_prefix: Vec::new(),
            scene_member_paths: vec![
                ("member-a".to_owned(), "/Scene/PlacementA".to_owned()),
                ("member-b".to_owned(), "/Scene/PlacementB".to_owned()),
            ],
            runtime_occurrence_bindings: BTreeMap::new(),
        },
        &SemanticConfig::default(),
    )
    .unwrap();

    assert!(!derived.has_identity_collisions());
    let expected_key = EngineeringEntityKey::try_new(
        scope,
        "generic_adoption",
        EngineeringRole::Instance,
        "MTR-01",
    )
    .unwrap();
    assert_eq!(derived.engineering_entities.len(), 1);
    assert!(derived.engineering_entities.contains_key(&expected_key));
    assert!(
        derived.engineering_types.is_empty(),
        "no synthetic type may be fabricated when type_id_property is absent"
    );

    let adopted_occurrences: Vec<_> = derived
        .physical_occurrences
        .values()
        .filter(|occ| {
            matches!(
                &occ.binding,
                OccurrenceEngineeringBinding::VerifiedInstance { key } if key == &expected_key
            )
        })
        .collect();
    assert_eq!(
        adopted_occurrences.len(),
        2,
        "repeated placements of one adopted model must yield 2 occurrences bound to 1 entity"
    );

    let generic_occurrences: Vec<_> = derived
        .physical_occurrences
        .values()
        .filter(|occ| {
            occ.prim_path.ends_with("/UnadoptedBracket")
                && occ.binding == OccurrenceEngineeringBinding::GenericTechnical
        })
        .collect();
    assert_eq!(
        generic_occurrences.len(),
        2,
        "unadopted prims must retain generic technical traceability"
    );

    // Profile migration reports GenericOrNoMatchingProfile and leaves generic adoption untouched.
    let migration_preview = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id,
            model_id,
        })
        .unwrap();
    assert!(matches!(
        migration_preview.status,
        ProfileMigrationStatus::GenericOrNoMatchingProfile { .. }
    ));
}

/// Scenario 6: Full end-to-end engineering lifecycle:
/// import -> enrich -> edit -> scoped commit (preserving unselected changes) ->
/// branch create & switch -> 3-way reimport -> profile upgrade & confirmed canonical
/// migration -> historical comparison across commits.
#[test]
fn full_engineering_lifecycle_import_edit_save_diff_scoped_commit_branch_reimport_migrate_compare()
{
    let v1_json = qualification_profile_json("1.0.0", "qual:v1Id", None, &["component"]);
    let v2_json =
        qualification_profile_json("2.0.0", "qual:v2Id", Some("qual:name"), &["component"]);
    let profiles_env = ScopedProfilesDir::new("qual_bim.json", &v1_json);

    let dir = tempdir().unwrap();
    let (mut service, project_id, root) = create_test_project(dir.path());
    let extra_scene = service
        .create_scene(
            project_id,
            ProjectWriteTarget::Project(project_id),
            "ExtraScene",
        )
        .expect("create secondary scene");
    let extra_scene_id: SceneId = extra_scene.scene_id;

    let src_v1 = dir.path().join("ahu_v1.usda");
    fs::write(
        &src_v1,
        r#"#usda 1.0
(
    defaultPrim = "World"
    customLayerData = {
        string creator = "QualBimExporter 1.0"
    }
)

def Xform "World"
{
    def Xform "AHU" (
        kind = "component"
    )
    {
        custom string qual:v1Id = "AHU-V1"
        custom string qual:v2Id = "AHU-V2"
        custom string qual:name = "Air Handler 01"
        custom double flowRate = 100.0
        custom string localNote = "initial"
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model(
        &mut service,
        project_id,
        ProjectWriteTarget::Project(project_id),
        &src_v1,
        "import-ahu",
    );
    let base_commit = commit_project(&mut service, project_id, "Initial baseline");

    // Edit BOTH the Model and the unrelated ExtraScene; run scoped commit ONLY for the Model.
    let canonical_usda = root
        .join("imports/models")
        .join(model_id.to_string())
        .join("model.usda");
    let edited_model = fs::read_to_string(&canonical_usda)
        .unwrap()
        .replace("\"initial\"", "\"edited-locally\"");
    fs::write(&canonical_usda, edited_model).unwrap();

    let extra_scene_path = root.join("scenes/ExtraScene.usda");
    let unselected_scene_marker = "\n# unselected scene edit preserved\n";
    fs::write(
        &extra_scene_path,
        fs::read_to_string(&extra_scene_path).unwrap() + unselected_scene_marker,
    )
    .unwrap();

    let scope_preview = service
        .preview_commit_scope(project_protocol::CommitScopePreviewRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: vec![CommitScopeNodeSelection::Model { model_id }],
            query_generation: 1,
        })
        .expect("preview commit scope");
    assert!(scope_preview.can_publish);
    let approved_paths: Vec<String> = scope_preview
        .files
        .iter()
        .map(|entry| entry.relative_path.clone())
        .collect();
    let scoped_outcome = service
        .commit_scoped(ScopedCommitRequest {
            protocol_version: PROJECT_COMMIT_SCOPE_PROTOCOL_VERSION,
            project_id,
            selected_nodes: vec![CommitScopeNodeSelection::Model { model_id }],
            approved_paths,
            accepted_expansion_reasons: scope_preview.expansion_reasons,
            approval_binding: scope_preview.approval_binding,
            message: "Scoped model edit".to_owned(),
        })
        .expect("scoped commit succeeds");
    assert!(matches!(
        scoped_outcome,
        ScopedCommitOutcome::Completed {
            remaining_dirty: true,
            ..
        }
    ));
    assert!(
        fs::read_to_string(&extra_scene_path)
            .unwrap()
            .contains(unselected_scene_marker),
        "scoped commit must preserve unselected scene edits in working tree"
    );

    // Commit the extra scene edit too so the working tree is clean for branch switching.
    let _scene_commit = service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Scene(extra_scene_id),
            message: "Commit extra scene edit".to_owned(),
        })
        .expect("commit extra scene");

    // Create and switch to a feature branch.
    service
        .create_branch(project_id, "feature/reimport")
        .expect("create feature branch");
    service
        .switch_branch(project_id, "feature/reimport")
        .expect("switch to feature branch");

    // Three-way reimport an incoming source revision that updates flowRate (non-conflicting with localNote).
    let src_v2 = dir.path().join("ahu_v2.usda");
    fs::write(
        &src_v2,
        fs::read_to_string(&src_v1).unwrap().replace("100", "175"),
    )
    .unwrap();
    let reimport_plan = service
        .plan_model_reimport(
            ReimportPlanRequest {
                protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
                project_id,
                model_id,
                source: LocalSelectionToken::new(src_v2.to_string_lossy().into_owned()),
                operation_id: "reimport-ahu".to_owned(),
                generation: 1,
            },
            &src_v2,
        )
        .expect("reimport plan succeeds");
    assert!(matches!(
        reimport_plan.status,
        ReimportPlanStatus::Ready { .. }
    ));
    let reimport_confirm = service
        .confirm_model_reimport(
            ReimportConfirmRequest {
                protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
                project_id,
                model_id,
                source: LocalSelectionToken::new(src_v2.to_string_lossy().into_owned()),
                binding: reimport_plan.binding,
                resolutions: Vec::new(),
                allow_initial_rebaseline: false,
            },
            &src_v2,
        )
        .expect("reimport confirm succeeds");
    assert!(matches!(
        reimport_confirm,
        ReimportConfirmOutcome::Completed { .. }
    ));

    // Upgrade profile to v2 and run explicit user-confirmed canonical migration.
    profiles_env.update("qual_bim.json", &v2_json);
    let mig_preview = service
        .preview_profile_migration(ProfileMigrationPreviewRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id,
            model_id,
        })
        .expect("migration preview succeeds");
    assert_eq!(
        mig_preview.status,
        ProfileMigrationStatus::MigrationAvailable
    );
    let mig_apply = service
        .apply_profile_migration(ProfileMigrationApplyRequest {
            protocol_version: PROJECT_PROFILE_MIGRATION_PROTOCOL_VERSION,
            project_id,
            model_id,
            binding: mig_preview.binding,
            user_confirmed_canonical_write: true,
        })
        .expect("migration apply succeeds");
    assert!(matches!(
        mig_apply,
        ProfileMigrationApplyOutcome::Completed { .. }
    ));
    assert_eq!(
        read_nemeton_id(&canonical_usda, "/World/AHU").as_deref(),
        Some("AHU-V2")
    );

    let migrated_commit = commit_project(
        &mut service,
        project_id,
        "Commit reimported and migrated model",
    );

    // Historical comparison from initial v1 base_commit to migrated_commit reconciles cleanly
    // and surfaces the real flowRate + localNote edits alongside separate migration summary.
    let comparison = compare_commits(&service, project_id, &base_commit, &migrated_commit);
    assert_eq!(comparison.result.summary.instances.created, 0);
    assert_eq!(comparison.result.summary.instances.deleted, 0);
    assert_eq!(comparison.result.summary.instances.modified, 1);
    assert!(
        comparison
            .result
            .profile_migration
            .as_ref()
            .is_some_and(|summary| summary.reconciled_count >= 1)
    );
}

/// Scenario 7: Turso derived cache deletion and corruption recover cleanly from
/// canonical USDA with reproducible derived comparison results and zero canonical loss.
#[test]
fn turso_cache_deletion_and_corruption_recovers_cleanly_from_canonical_usda() {
    let dir = tempdir().unwrap();
    let (mut service, project_id, root) = create_test_project(dir.path());
    let src = dir.path().join("recovery.usda");
    fs::write(
        &src,
        r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Xform "Valve" (
        customData = {
            dictionary nemeton = {
                string source = "revit"
                string role = "instance"
                string id = "VALVE-RECOVER-1"
            }
        }
    )
    {
        custom double pressure = 3.0
    }
}
"#,
    )
    .unwrap();

    let model_id = import_model(
        &mut service,
        project_id,
        ProjectWriteTarget::Project(project_id),
        &src,
        "import-recover",
    );
    let commit_1 = commit_project(&mut service, project_id, "Commit 1");

    let canonical_usda = root
        .join("imports/models")
        .join(model_id.to_string())
        .join("model.usda");
    let edited = fs::read_to_string(&canonical_usda)
        .unwrap()
        .replace("3", "9");
    fs::write(&canonical_usda, edited).unwrap();
    let commit_2 = commit_project(&mut service, project_id, "Commit 2");
    let canonical_bytes_before = fs::read(&canonical_usda).unwrap();

    // 1. Initial comparison populates Turso derived cache.
    let baseline_resp = compare_commits(&service, project_id, &commit_1, &commit_2);
    let db_path = root.join(".usdhub/cache/semantic-snapshots.db");
    assert!(
        db_path.is_file(),
        "comparison should populate derived Turso cache"
    );

    // 2. Delete the entire Turso cache file -> canonical rebuild yields identical result.
    fs::remove_file(&db_path).unwrap();
    let after_delete = compare_commits(&service, project_id, &commit_1, &commit_2);
    assert_eq!(after_delete.result, baseline_resp.result);
    assert!(
        db_path.is_file(),
        "deleted derived Turso cache should rebuild cleanly"
    );

    // 3. Corrupt the Turso cache file with invalid bytes -> clean canonical recovery.
    fs::write(&db_path, b"CORRUPT-NOT-A-SQLITE-DATABASE-HEADER-0000").unwrap();
    let after_corrupt = compare_commits(&service, project_id, &commit_1, &commit_2);
    assert_eq!(after_corrupt.result, baseline_resp.result);
    assert_eq!(
        fs::read(&canonical_usda).unwrap(),
        canonical_bytes_before,
        "cache corruption recovery must never mutate canonical USDA"
    );
}
