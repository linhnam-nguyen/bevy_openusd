use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use openusd::sdf::{FieldKey, Layer, Path as SdfPath, Specifier};
use openusd::vt::Value;
use project_protocol::{
    LocalSelectionToken, PROJECT_REIMPORT_PROTOCOL_VERSION, PlacementSpec, ProjectCommitRequest,
    ProjectCommitTarget, ProjectWriteError, ProjectWriteErrorCode, ProjectWriteTarget,
    ReimportConfirmOutcome, ReimportConfirmRequest, ReimportConflictChoice, ReimportConflictKind,
    ReimportConflictResolution, ReimportPlanRequest, ReimportPlanStatus,
};
use tempfile::tempdir;
use usd_bevy::LiveRevision;
use usd_git::{GitRepository as _, Repository, RevisionId};
use usd_project::{ModelId, ProjectId, ProjectRoot, SceneId, source_baseline_ref_name};

use crate::document::runtime::authority::{
    ProjectRuntimeAuthority, ProjectRuntimeLiveSummary, ProjectRuntimeSnapshot,
};
use crate::project::catalog::manifest_store::{ManifestStore, manifest_path};
use crate::project::models::preparation::ProjectModelPreparationQueue;
use crate::project::models::service::publish_model;
use crate::project::service::test_support::service_with_project;
use crate::project::service::{ProjectApplicationService, ProjectPublicationCoordinator};
use crate::project::storage::ProjectStorageLayout;

fn write_usda(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn import_initial_model(
    service: &mut ProjectApplicationService,
    project_id: ProjectId,
    source: &Path,
) -> ModelId {
    let queue = ProjectModelPreparationQueue::default();
    let prepared = queue.prepare("initial-import".to_owned(), 1, source.to_path_buf());
    assert!(
        prepared.inspection.is_ok(),
        "initial model preparation should succeed: {:?}",
        prepared.inspection
    );
    let response = publish_model(
        service,
        &queue,
        project_id,
        ProjectWriteTarget::Project(project_id),
        source,
        "initial-import".to_owned(),
        1,
        PlacementSpec::Default,
    )
    .expect("initial model import should succeed");
    response.model_id
}

fn plan_request(project_id: ProjectId, model_id: ModelId, source: &Path) -> ReimportPlanRequest {
    ReimportPlanRequest {
        protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
        project_id,
        model_id,
        source: LocalSelectionToken::new(source.to_string_lossy().into_owned()),
        operation_id: "reimport-op".to_owned(),
        generation: 1,
    }
}

fn confirm_request(
    project_id: ProjectId,
    model_id: ModelId,
    source: &Path,
    binding: project_protocol::ReimportApprovalBinding,
    resolutions: Vec<ReimportConflictResolution>,
    allow_initial_rebaseline: bool,
) -> ReimportConfirmRequest {
    ReimportConfirmRequest {
        protocol_version: PROJECT_REIMPORT_PROTOCOL_VERSION,
        project_id,
        model_id,
        source: LocalSelectionToken::new(source.to_string_lossy().into_owned()),
        binding,
        resolutions,
        allow_initial_rebaseline,
    }
}

fn project_root(dir: &Path) -> PathBuf {
    dir.join("projects/Project")
}

fn read_string_attr(layer_path: &Path, prim_path: &str, attr_name: &str) -> Option<String> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let prop_path = SdfPath::new(prim_path)
        .unwrap()
        .append_property(attr_name)
        .unwrap();
    match layer
        .data()
        .try_field(&prop_path, FieldKey::Default.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::String(text)) => Some(text.clone()),
        _ => None,
    }
}

fn read_custom_data_string(layer_path: &Path, prim_path: &str, key: &str) -> Option<String> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let path = SdfPath::new(prim_path).unwrap();
    match layer
        .data()
        .try_field(&path, FieldKey::CustomData.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::Dictionary(dict)) => match dict.get(key) {
            Some(Value::String(text)) => Some(text.clone()),
            _ => None,
        },
        _ => None,
    }
}

fn commit_project(service: &mut ProjectApplicationService, project_id: ProjectId, message: &str) {
    service
        .commit(ProjectCommitRequest {
            project_id,
            target: ProjectCommitTarget::Project,
            message: message.to_owned(),
        })
        .expect("project commit should succeed");
}

#[test]
fn initial_model_import_retains_immutable_source_snapshot_without_committing() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let repo_before = Repository::open(&root).unwrap();
    let head_before = repo_before.head().unwrap().map(|r| r.id().clone());
    let index_before = repo_before.index_snapshot().unwrap().fingerprint;

    let source = dir.path().join("building.usda");
    write_usda(
        &source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" (kind = "component") {
    def Xform "Wall" {
        custom string status = "v1"
    }
}
"#,
    );

    let model_id = import_initial_model(&mut service, project.id, &source);

    let repo_after = Repository::open(&root).unwrap();
    let head_after = repo_after.head().unwrap().map(|r| r.id().clone());
    let index_after = repo_after.index_snapshot().unwrap().fingerprint;
    assert_eq!(
        head_before, head_after,
        "initial import must not mutate HEAD"
    );
    assert_eq!(
        index_before, index_after,
        "initial import must not mutate .git/index"
    );

    let manifest = ManifestStore::read_current_canonical(&root).unwrap();
    let model = manifest.model(model_id).expect("model registered");
    let baseline = model
        .source_baseline
        .as_ref()
        .expect("Git-backed initial import must record source_baseline");
    assert_eq!(
        baseline.ref_name,
        source_baseline_ref_name(model_id, &baseline.snapshot_id)
    );
    assert_eq!(baseline.source_document_scope, format!("model:{model_id}"));
    assert_eq!(baseline.source_fingerprint.len(), 64);

    let verification = repo_after
        .verify_source_snapshot(
            &baseline.ref_name,
            &RevisionId::new(baseline.snapshot_id.clone()),
        )
        .expect("source baseline snapshot ref must verify in Git storage");
    assert!(verification.file_count >= 1);
}

#[test]
fn branch_aware_source_baseline_association_follows_checked_out_branch() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source_a = dir.path().join("source_a.usda");
    write_usda(
        &source_a,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string rev = "A"
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &source_a);
    commit_project(&mut service, project.id, "Commit baseline A on main");

    let main_branch = Repository::open(&root)
        .unwrap()
        .current_branch()
        .unwrap()
        .expect("default branch exists");
    let baseline_a = ManifestStore::read_current_canonical(&root)
        .unwrap()
        .model(model_id)
        .unwrap()
        .source_baseline
        .clone()
        .expect("baseline A recorded");

    service.create_branch(project.id, "alt").unwrap();
    service.switch_branch(project.id, "alt").unwrap();

    let source_b = dir.path().join("source_b.usda");
    write_usda(
        &source_b,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string rev = "B"
}
"#,
    );
    let plan = service
        .plan_model_reimport(plan_request(project.id, model_id, &source_b), &source_b)
        .unwrap();
    assert!(matches!(plan.status, ReimportPlanStatus::Ready { .. }));
    let outcome = service
        .confirm_model_reimport(
            confirm_request(project.id, model_id, &source_b, plan.binding, vec![], false),
            &source_b,
        )
        .unwrap();
    let baseline_b_id = match outcome {
        ReimportConfirmOutcome::Completed {
            new_baseline_snapshot_id,
            ..
        } => new_baseline_snapshot_id,
        other => panic!("expected Completed, got {other:?}"),
    };
    assert_ne!(baseline_a.snapshot_id, baseline_b_id);
    commit_project(&mut service, project.id, "Commit baseline B on alt");

    // Switch back to main: manifest must restore baseline A while both snapshots remain intact.
    service.switch_branch(project.id, &main_branch).unwrap();
    let main_baseline = ManifestStore::read_current_canonical(&root)
        .unwrap()
        .model(model_id)
        .unwrap()
        .source_baseline
        .clone()
        .expect("baseline A restored on main");
    assert_eq!(main_baseline.snapshot_id, baseline_a.snapshot_id);

    // Switch back to alt: manifest must retain baseline B.
    service.switch_branch(project.id, "alt").unwrap();
    let alt_baseline = ManifestStore::read_current_canonical(&root)
        .unwrap()
        .model(model_id)
        .unwrap()
        .source_baseline
        .clone()
        .expect("baseline B retained on alt");
    assert_eq!(alt_baseline.snapshot_id, baseline_b_id);

    let repo = Repository::open(&root).unwrap();
    repo.verify_source_snapshot(
        &baseline_a.ref_name,
        &RevisionId::new(baseline_a.snapshot_id),
    )
    .expect("baseline A snapshot remains intact");
    repo.verify_source_snapshot(
        &alt_baseline.ref_name,
        &RevisionId::new(alt_baseline.snapshot_id),
    )
    .expect("baseline B snapshot remains intact");
}

#[test]
fn three_way_auto_merge_rules_preserve_local_edits_and_custom_data() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" (
    customData = {
        string baseTag = "keep"
    }
) {
    custom string fromTheirs = "A"
    custom string fromOurs = "A"
    custom string converged = "A"
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Local edits in Ours: update `fromOurs` -> "B", `converged` -> "B", add unrelated customData.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" (
    customData = {
        string baseTag = "keep"
        string localNote = "preserve-me"
    }
) {
    custom string fromTheirs = "A"
    custom string fromOurs = "B"
    custom string converged = "B"
}
"#,
    );

    // Incoming source Theirs: update `fromTheirs` -> "B", `converged` -> "B", add source customData.
    let theirs_source = dir.path().join("theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" (
    customData = {
        string baseTag = "keep"
        string sourceNote = "incoming"
    }
) {
    custom string fromTheirs = "B"
    custom string fromOurs = "A"
    custom string converged = "B"
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    match &plan.status {
        ReimportPlanStatus::Ready {
            auto_accepted_theirs_count,
            preserved_ours_count,
            already_consistent_count,
            ..
        } => {
            assert!(*auto_accepted_theirs_count >= 1);
            assert!(*preserved_ours_count >= 1);
            assert!(*already_consistent_count >= 1);
        }
        other => panic!("expected clean Ready plan, got {other:?}"),
    }

    let outcome = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset", "fromTheirs").as_deref(),
        Some("B")
    );
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset", "fromOurs").as_deref(),
        Some("B")
    );
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset", "converged").as_deref(),
        Some("B")
    );
    assert_eq!(
        read_custom_data_string(&canonical_layer, "/Asset", "localNote").as_deref(),
        Some("preserve-me")
    );
    assert_eq!(
        read_custom_data_string(&canonical_layer, "/Asset", "sourceNote").as_deref(),
        Some("incoming")
    );
    assert_eq!(
        read_custom_data_string(&canonical_layer, "/Asset", "baseTag").as_deref(),
        Some("keep")
    );
}

#[test]
fn equivalent_retessellation_accepts_new_geometry_and_preserves_local_metadata() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let quad_cube = r#"#usda 1.0
(
    defaultPrim = "Asset"
    metersPerUnit = 1
    upAxis = "Y"
)
def Xform "Asset" {
    def Mesh "Cube" (
        customData = {
            dictionary nemeton = {
                string id = "cube-001"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        int[] faceVertexCounts = [4, 4, 4, 4, 4, 4]
        int[] faceVertexIndices = [
            0, 3, 2, 1,
            4, 5, 6, 7,
            0, 1, 5, 4,
            3, 7, 6, 2,
            0, 4, 7, 3,
            1, 2, 6, 5
        ]
        point3f[] points = [
            (0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0),
            (0, 0, 1), (1, 0, 1), (1, 1, 1), (0, 1, 1)
        ]
    }
}
"#;
    let base_source = dir.path().join("cube_quad.usda");
    write_usda(&base_source, quad_cube);
    let model_id = import_initial_model(&mut service, project.id, &base_source);

    // Local metadata edit in Ours (without modifying mesh geometry).
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
    metersPerUnit = 1
    upAxis = "Y"
)
def Xform "Asset" {
    def Mesh "Cube" (
        customData = {
            dictionary nemeton = {
                string id = "cube-001"
                string role = "instance"
                string source = "revit"
            }
            string reviewStatus = "approved"
        }
    ) {
        int[] faceVertexCounts = [4, 4, 4, 4, 4, 4]
        int[] faceVertexIndices = [
            0, 3, 2, 1,
            4, 5, 6, 7,
            0, 1, 5, 4,
            3, 7, 6, 2,
            0, 4, 7, 3,
            1, 2, 6, 5
        ]
        point3f[] points = [
            (0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0),
            (0, 0, 1), (1, 0, 1), (1, 1, 1), (0, 1, 1)
        ]
    }
}
"#,
    );

    // Re-tessellated triangulated cube in Theirs (geometrically identical surface).
    let tri_source = dir.path().join("cube_tri.usda");
    write_usda(
        &tri_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
    metersPerUnit = 1
    upAxis = "Y"
)
def Xform "Asset" {
    def Mesh "Cube" (
        customData = {
            dictionary nemeton = {
                string id = "cube-001"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        int[] faceVertexCounts = [3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3]
        int[] faceVertexIndices = [
            0, 3, 2, 0, 2, 1,
            4, 5, 6, 4, 6, 7,
            0, 1, 5, 0, 5, 4,
            3, 7, 6, 3, 6, 2,
            0, 4, 7, 0, 7, 3,
            1, 2, 6, 1, 6, 5
        ]
        point3f[] points = [
            (0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0),
            (0, 0, 1), (1, 0, 1), (1, 1, 1), (0, 1, 1)
        ]
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(plan_request(project.id, model_id, &tri_source), &tri_source)
        .unwrap();
    match &plan.status {
        ReimportPlanStatus::Ready {
            accepted_retessellation_count,
            preserved_ours_count,
            ..
        } => {
            assert!(
                *accepted_retessellation_count >= 1,
                "expected proven equivalent re-tessellation acceptance"
            );
            assert!(
                *preserved_ours_count >= 1,
                "expected local metadata edit to be preserved"
            );
        }
        other => panic!("expected Ready plan with accepted re-tessellation, got {other:?}"),
    }

    let outcome = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &tri_source,
                plan.binding,
                vec![],
                false,
            ),
            &tri_source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

    // Verify new triangulated geometry AND preserved local metadata.
    let layer = Layer::open(canonical_layer.to_str().unwrap()).unwrap();
    let fvc_path = SdfPath::new("/Asset/Cube.faceVertexCounts").unwrap();
    match layer
        .data()
        .try_field(&fvc_path, FieldKey::Default.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::IntVec(counts)) => assert_eq!(counts.len(), 12),
        other => panic!("expected 12 triangulated faces, got {other:?}"),
    }
    assert_eq!(
        read_custom_data_string(&canonical_layer, "/Asset/Cube", "reviewStatus").as_deref(),
        Some("approved")
    );
}

#[test]
fn explicit_conflicts_block_until_resolved_and_retain_unmerged_theirs_without_commit() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("base_conflicts.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Shared" {
        custom string material = "concrete"
    }
    def Xform "LocalDelTarget" {
        custom string tag = "base"
    }
    def Xform "SourceDelTarget" {
        custom string tag = "base"
    }
    def Xform "MovedBase" (
        customData = {
            dictionary nemeton = {
                string id = "elem-move"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string note = "base"
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours: modifies Shared.material, deletes LocalDelTarget, modifies SourceDelTarget, renames MovedBase -> MovedOurs.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Shared" {
        custom string material = "steel-ours"
    }
    def Xform "SourceDelTarget" {
        custom string tag = "ours-edited"
    }
    def Xform "MovedOurs" (
        customData = {
            dictionary nemeton = {
                string id = "elem-move"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string note = "base"
    }
}
"#,
    );

    // Theirs: modifies Shared.material differently, modifies LocalDelTarget, deletes SourceDelTarget, renames MovedBase -> MovedTheirs.
    let theirs_source = dir.path().join("theirs_conflicts.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Shared" {
        custom string material = "timber-theirs"
    }
    def Xform "LocalDelTarget" {
        custom string tag = "theirs-edited"
    }
    def Xform "MovedTheirs" (
        customData = {
            dictionary nemeton = {
                string id = "elem-move"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string note = "base"
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    let conflicts = match &plan.status {
        ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts.clone(),
        other => panic!("expected Conflicts plan, got {other:?}"),
    };
    assert!(
        conflicts
            .iter()
            .any(|c| c.kind == ReimportConflictKind::FieldBothModified),
        "expected FieldBothModified conflict: {conflicts:?}"
    );
    assert!(
        conflicts
            .iter()
            .any(|c| c.kind == ReimportConflictKind::DeleteModifyLocalDeleted),
        "expected DeleteModifyLocalDeleted conflict: {conflicts:?}"
    );
    assert!(
        conflicts
            .iter()
            .any(|c| c.kind == ReimportConflictKind::DeleteModifySourceDeleted),
        "expected DeleteModifySourceDeleted conflict: {conflicts:?}"
    );
    assert!(
        conflicts
            .iter()
            .any(|c| c.kind == ReimportConflictKind::PathRenameOrReparent),
        "expected PathRenameOrReparent conflict: {conflicts:?}"
    );

    // Without resolutions -> Blocked(ReimportConflict).
    let blocked = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding.clone(),
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        blocked,
        ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::ReimportConflict,
            ..
        }
    ));

    let repo_before = Repository::open(&root).unwrap();
    let head_before = repo_before.head().unwrap().map(|r| r.id().clone());
    let index_before = repo_before.index_snapshot().unwrap().fingerprint;

    // Resolve explicitly using all three choices (KeepOurs, AcceptTheirs, KeepBase).
    let resolutions: Vec<ReimportConflictResolution> = conflicts
        .iter()
        .map(|conflict| {
            let choice = match conflict.kind {
                ReimportConflictKind::FieldBothModified => ReimportConflictChoice::KeepOurs,
                ReimportConflictKind::DeleteModifyLocalDeleted => {
                    ReimportConflictChoice::AcceptTheirs
                }
                ReimportConflictKind::DeleteModifySourceDeleted => ReimportConflictChoice::KeepBase,
                ReimportConflictKind::PathRenameOrReparent => ReimportConflictChoice::KeepOurs,
                _ => ReimportConflictChoice::AcceptTheirs,
            };
            ReimportConflictResolution {
                conflict_id: conflict.conflict_id.clone(),
                choice,
            }
        })
        .collect();

    let completed = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                resolutions,
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    let (new_snapshot_id, new_ref, applied) = match completed {
        ReimportConfirmOutcome::Completed {
            new_baseline_snapshot_id,
            new_baseline_ref,
            applied_resolutions,
            ..
        } => (
            new_baseline_snapshot_id,
            new_baseline_ref,
            applied_resolutions,
        ),
        other => panic!("expected Completed after resolutions, got {other:?}"),
    };
    assert_eq!(applied, conflicts.len() as u64);

    // Verify merged canonical working tree reflects the chosen resolutions.
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset/Shared", "material").as_deref(),
        Some("steel-ours")
    );
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset/LocalDelTarget", "tag").as_deref(),
        Some("theirs-edited")
    );
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset/SourceDelTarget", "tag").as_deref(),
        Some("base")
    );
    let merged_layer = Layer::open(canonical_layer.to_str().unwrap()).unwrap();
    assert!(
        merged_layer
            .data()
            .has_spec(&SdfPath::new("/Asset/MovedOurs").unwrap())
    );
    assert!(
        !merged_layer
            .data()
            .has_spec(&SdfPath::new("/Asset/MovedTheirs").unwrap())
    );

    // Verify newly retained source snapshot contains UNMERGED Theirs (not merged Ours!).
    let repo_after = Repository::open(&root).unwrap();
    assert_eq!(
        head_before,
        repo_after.head().unwrap().map(|r| r.id().clone()),
        "confirm must not create a normal Git commit"
    );
    assert_eq!(
        index_before,
        repo_after.index_snapshot().unwrap().fingerprint,
        "confirm must not mutate .git/index"
    );

    let materialized_dir = tempdir().unwrap();
    repo_after
        .materialize_source_snapshot(
            &new_ref,
            &RevisionId::new(new_snapshot_id),
            materialized_dir.path(),
        )
        .unwrap();
    let snapshot_layer = materialized_dir.path().join("model.usda");
    assert_eq!(
        read_string_attr(&snapshot_layer, "/Asset/Shared", "material").as_deref(),
        Some("timber-theirs"),
        "retained snapshot must store unmerged Theirs, not merged Ours"
    );
    let snap = Layer::open(snapshot_layer.to_str().unwrap()).unwrap();
    assert!(
        snap.data()
            .has_spec(&SdfPath::new("/Asset/MovedTheirs").unwrap())
    );
    assert!(
        !snap
            .data()
            .has_spec(&SdfPath::new("/Asset/MovedOurs").unwrap())
    );
}

#[test]
fn stale_plan_returns_needs_replan_and_preserves_local_edits() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("stale_base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string note = "v1"
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    let theirs_source = dir.path().join("stale_theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string note = "v2"
}
"#,
    );

    // Plan, then mutate Ours concurrently before confirm.
    let plan_1 = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string note = "local-concurrent-edit"
}
"#,
    );
    let outcome_1 = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan_1.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        outcome_1,
        ReimportConfirmOutcome::NeedsReplan {
            code: ProjectWriteErrorCode::ReimportStalePlan,
            ..
        }
    ));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset", "note").as_deref(),
        Some("local-concurrent-edit")
    );

    // Plan again, then mutate the external source file before confirm.
    let plan_2 = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string note = "v3-mutated"
}
"#,
    );
    let outcome_2 = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan_2.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        outcome_2,
        ReimportConfirmOutcome::NeedsReplan {
            code: ProjectWriteErrorCode::ReimportStalePlan,
            ..
        }
    ));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset", "note").as_deref(),
        Some("local-concurrent-edit")
    );
}

#[test]
fn missing_baseline_requires_explicit_initial_rebaseline_confirmation() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source_v1 = dir.path().join("legacy_v1.usda");
    write_usda(
        &source_v1,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string version = "v1"
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &source_v1);

    // Simulate a migrated v2 manifest whose model entry has no source_baseline.
    let mut manifest = ManifestStore::read_current_canonical(&root)
        .unwrap()
        .raw()
        .clone();
    manifest
        .models
        .iter_mut()
        .find(|entry| entry.id == model_id)
        .unwrap()
        .source_baseline = None;
    ManifestStore::write_manifest_atomic(&root, &manifest).unwrap();
    assert!(manifest_path(&root).is_file());

    let source_v2 = dir.path().join("legacy_v2.usda");
    write_usda(
        &source_v2,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string version = "v2"
}
"#,
    );

    let plan = service
        .plan_model_reimport(plan_request(project.id, model_id, &source_v2), &source_v2)
        .unwrap();
    assert!(matches!(
        plan.status,
        ReimportPlanStatus::MissingBase {
            rebaseline_supported: true,
            ..
        }
    ));
    assert!(plan.binding.base_snapshot_id.is_none());

    // Confirm without explicit allow_initial_rebaseline -> Blocked(MissingSourceBaseline).
    let blocked = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &source_v2,
                plan.binding.clone(),
                vec![],
                false,
            ),
            &source_v2,
        )
        .unwrap();
    assert!(matches!(
        blocked,
        ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::MissingSourceBaseline,
            ..
        }
    ));

    // Confirm with explicit allow_initial_rebaseline: true -> establishes new snapshot & association.
    let completed = service
        .confirm_model_reimport(
            confirm_request(project.id, model_id, &source_v2, plan.binding, vec![], true),
            &source_v2,
        )
        .unwrap();
    let (snapshot_id, ref_name) = match completed {
        ReimportConfirmOutcome::Completed {
            new_baseline_snapshot_id,
            new_baseline_ref,
            ..
        } => (new_baseline_snapshot_id, new_baseline_ref),
        other => panic!("expected Completed on initial re-baseline, got {other:?}"),
    };

    let updated_manifest = ManifestStore::read_current_canonical(&root).unwrap();
    let assoc = updated_manifest
        .model(model_id)
        .unwrap()
        .source_baseline
        .as_ref()
        .expect("re-baseline must store source_baseline");
    assert_eq!(assoc.snapshot_id, snapshot_id);
    assert_eq!(assoc.ref_name, ref_name);
    Repository::open(&root)
        .unwrap()
        .verify_source_snapshot(&ref_name, &RevisionId::new(snapshot_id))
        .expect("re-baseline snapshot must verify in Git storage");
}

#[test]
fn repeated_reimport_of_identical_accepted_source_is_noop_and_preserves_ours() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source = dir.path().join("stable.usda");
    write_usda(
        &source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string title = "original"
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Make a local edit in Ours after initial import.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string title = "local-override"
}
"#,
    );

    let plan = service
        .plan_model_reimport(plan_request(project.id, model_id, &source), &source)
        .unwrap();
    match &plan.status {
        ReimportPlanStatus::Ready {
            auto_accepted_theirs_count,
            preserved_ours_count,
            accepted_retessellation_count,
            ..
        } => {
            assert_eq!(*auto_accepted_theirs_count, 0);
            assert_eq!(*accepted_retessellation_count, 0);
            assert!(*preserved_ours_count >= 1);
        }
        other => panic!("expected Ready with zero source changes, got {other:?}"),
    }

    let outcome = service
        .confirm_model_reimport(
            confirm_request(project.id, model_id, &source, plan.binding, vec![], false),
            &source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset", "title").as_deref(),
        Some("local-override"),
        "repeated reimport of unchanged source must preserve Ours"
    );
}

#[test]
fn duplicate_engineering_id_in_ours_blocks_plan_and_confirm_without_dropping_prims() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("dup_ours_base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "dup-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "base"
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "dup-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "ours-a"
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "dup-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "ours-b"
    }
}
"#,
    );

    let theirs_source = dir.path().join("dup_ours_theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "dup-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "theirs"
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        plan.status,
        ReimportPlanStatus::Blocked {
            code: ProjectWriteErrorCode::ReimportConflict,
            ..
        }
    ));

    let confirm = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        confirm,
        ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::ReimportConflict,
            ..
        }
    ));

    let layer = Layer::open(canonical_layer.to_str().unwrap()).unwrap();
    assert!(
        layer
            .data()
            .has_spec(&SdfPath::new("/Asset/WallA").unwrap())
    );
    assert!(
        layer
            .data()
            .has_spec(&SdfPath::new("/Asset/WallB").unwrap())
    );
}

#[test]
fn duplicate_engineering_id_in_theirs_blocks_direct_confirm() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());

    let base_source = dir.path().join("dup_theirs_base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "dup-2"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "base"
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);

    let theirs_source = dir.path().join("dup_theirs_bad.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "dup-2"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "theirs-a"
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "dup-2"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "theirs-b"
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        plan.status,
        ReimportPlanStatus::Blocked {
            code: ProjectWriteErrorCode::ReimportConflict,
            ..
        }
    ));

    let confirm = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        confirm,
        ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::ReimportConflict,
            ..
        }
    ));
}

fn run_colliding_moved_prims_case(choice: ReimportConflictChoice, expected_owner: &str) {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("move_collide_base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "PrimA" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs-sorts-first"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "from-theirs"
    }
    def Xform "PrimB" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours-sorts-second"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "from-ours"
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours moves 02-ours-sorts-second to /Asset/SharedTarget.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "PrimA" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs-sorts-first"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "from-theirs"
    }
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours-sorts-second"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "from-ours"
    }
}
"#,
    );

    // Theirs moves 01-theirs-sorts-first (which sorts before Ours's ID) to /Asset/SharedTarget.
    let theirs_source = dir.path().join("move_collide_theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs-sorts-first"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "from-theirs"
    }
    def Xform "PrimB" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours-sorts-second"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "from-ours"
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    let conflicts = match &plan.status {
        ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts.clone(),
        other => panic!("expected Conflicts plan, got {other:?}"),
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].kind, ReimportConflictKind::CreateCollision);
    assert_eq!(conflicts[0].prim_path, "/Asset/SharedTarget");

    let outcome = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![ReimportConflictResolution {
                    conflict_id: conflicts[0].conflict_id.clone(),
                    choice,
                }],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset/SharedTarget", "owner").as_deref(),
        Some(expected_owner)
    );
}

#[test]
fn colliding_moved_prims_preserve_exact_ours_and_theirs_direction() {
    run_colliding_moved_prims_case(ReimportConflictChoice::KeepOurs, "from-ours");
    run_colliding_moved_prims_case(ReimportConflictChoice::AcceptTheirs, "from-theirs");
}

#[test]
fn three_way_target_path_collision_blocks_fail_closed() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("three_way_base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Target" (
        customData = {
            dictionary nemeton = {
                string id = "01-base"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "base"
    }
    def Xform "FromOurs" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "ours"
    }
    def Xform "FromTheirs" (
        customData = {
            dictionary nemeton = {
                string id = "03-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "theirs"
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours deletes 01-base and moves 02-ours to /Asset/Target.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Target" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "ours"
    }
    def Xform "FromTheirs" (
        customData = {
            dictionary nemeton = {
                string id = "03-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "theirs"
    }
}
"#,
    );

    // Theirs modifies 01-base at /Asset/Other (retaining Base=/Asset/Target conflict candidate)
    // and moves 03-theirs to /Asset/Target -> 3 distinct prims claim /Asset/Target.
    let theirs_source = dir.path().join("three_way_theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Other" (
        customData = {
            dictionary nemeton = {
                string id = "01-base"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "base-modified"
    }
    def Xform "FromOurs" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "ours"
    }
    def Xform "Target" (
        customData = {
            dictionary nemeton = {
                string id = "03-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string tag = "theirs"
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        plan.status,
        ReimportPlanStatus::Blocked {
            code: ProjectWriteErrorCode::ReimportConflict,
            ..
        }
    ));

    let confirm = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        confirm,
        ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::ReimportConflict,
            ..
        }
    ));
}

struct LiveStateControl {
    scene_id: SceneId,
    state: Arc<Mutex<(bool, u64)>>,
}

impl ProjectRuntimeAuthority for LiveStateControl {
    fn inspect_live_state(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
    ) -> Result<Option<ProjectRuntimeLiveSummary>, ProjectWriteError> {
        let (has_unsaved_edits, revision) = *self.state.lock().unwrap();
        Ok(Some(ProjectRuntimeLiveSummary {
            scene_id: self.scene_id,
            live_revision: LiveRevision(revision),
            has_unsaved_edits,
            root_layer_digest: [5; 32],
            root_layer: None,
        }))
    }

    fn begin_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _target: &ProjectCommitTarget,
    ) -> Result<Option<ProjectRuntimeSnapshot>, ProjectWriteError> {
        Ok(None)
    }

    fn finish_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _lease_id: &str,
        _revision: &str,
        _live_revision: LiveRevision,
    ) -> Result<(), ProjectWriteError> {
        Ok(())
    }

    fn validate_commit(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _lease_id: &str,
        _live_revision: LiveRevision,
    ) -> Result<(), ProjectWriteError> {
        Ok(())
    }

    fn abort_commit(&self, _project_root: &Path, _project_id: ProjectId, _lease_id: &str) {}

    fn snapshot_for_export(
        &self,
        _project_root: &Path,
        _project_id: ProjectId,
        _scene_id: SceneId,
    ) -> Result<Option<ProjectRuntimeSnapshot>, ProjectWriteError> {
        Ok(None)
    }
}

#[test]
fn unsaved_live_edits_block_plan_and_confirm_and_clean_live_revision_drift_requires_replan() {
    let dir = tempdir().unwrap();
    let parent = dir.path().join("projects");
    fs::create_dir(&parent).unwrap();

    let live_state = Arc::new(Mutex::new((false, 3_u64)));
    let placeholder_scene = SceneId::new_v4();
    let mut bootstrap = ProjectApplicationService::open(dir.path().join("workspace.json")).unwrap();
    let project = bootstrap.create_project(&parent, "Project").unwrap();
    let root = project_root(dir.path());
    let scene_id = match project.root {
        ProjectRoot::Scene(id) => id,
        _ => placeholder_scene,
    };

    let authority = Arc::new(LiveStateControl {
        scene_id,
        state: live_state.clone(),
    });
    let coordinator = ProjectPublicationCoordinator::with_runtime_authority(authority);
    let mut service = ProjectApplicationService::open_with_publication_coordinator(
        dir.path().join("workspace.json"),
        coordinator,
    )
    .unwrap();

    let base_source = dir.path().join("live_base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string rev = "v1"
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    let theirs_source = dir.path().join("live_theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string rev = "v2"
}
"#,
    );

    // 1. Unsaved live edits at plan time -> Blocked(DirtyWorkingTree).
    *live_state.lock().unwrap() = (true, 3);
    let blocked_plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        blocked_plan.status,
        ReimportPlanStatus::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            ..
        }
    ));

    // 2. Plan while clean, then unsaved edits appear before confirm -> Blocked(DirtyWorkingTree) with zero disk mutation.
    *live_state.lock().unwrap() = (false, 3);
    let clean_plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        clean_plan.status,
        ReimportPlanStatus::Ready { .. }
    ));

    *live_state.lock().unwrap() = (true, 3);
    let blocked_confirm = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                clean_plan.binding.clone(),
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        blocked_confirm,
        ReimportConfirmOutcome::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            ..
        }
    ));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset", "rev").as_deref(),
        Some("v1"),
        "blocked confirm must not mutate canonical disk files"
    );

    // 3. Clean live_revision drift (has_unsaved_edits == false, revision incremented) -> NeedsReplan.
    *live_state.lock().unwrap() = (false, 4);
    let stale_confirm = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                clean_plan.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(
        stale_confirm,
        ReimportConfirmOutcome::NeedsReplan {
            code: ProjectWriteErrorCode::ReimportStalePlan,
            ..
        }
    ));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset", "rev").as_deref(),
        Some("v1")
    );
}

#[test]
fn multibyte_utf8_conflict_summary_truncates_on_char_boundary_without_panic() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("utf8_base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    custom string note = "base"
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // 84 ASCII bytes + 12 two-byte 'é' chars places a multi-byte char across byte offset 93
    // inside `format!("{value:?}")` (`String("...")`).
    let ours_note = format!("{}éééééééééééé", "a".repeat(84));
    let theirs_note = format!("{}éééééééééééé", "b".repeat(84));

    write_usda(
        &canonical_layer,
        &format!(
            "#usda 1.0\n(\n    defaultPrim = \"Asset\"\n)\ndef Xform \"Asset\" {{\n    custom string note = \"{ours_note}\"\n}}\n"
        ),
    );
    let theirs_source = dir.path().join("utf8_theirs.usda");
    write_usda(
        &theirs_source,
        &format!(
            "#usda 1.0\n(\n    defaultPrim = \"Asset\"\n)\ndef Xform \"Asset\" {{\n    custom string note = \"{theirs_note}\"\n}}\n"
        ),
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    let conflicts = match &plan.status {
        ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
        other => panic!("expected Conflicts plan, got {other:?}"),
    };
    assert_eq!(conflicts.len(), 1);
    let ours_summary = conflicts[0]
        .ours_summary
        .as_deref()
        .expect("ours summary present");
    let theirs_summary = conflicts[0]
        .theirs_summary
        .as_deref()
        .expect("theirs summary present");
    assert!(ours_summary.ends_with("..."));
    assert!(theirs_summary.ends_with("..."));
    assert_eq!(ours_summary.chars().count(), 96);
    assert_eq!(theirs_summary.chars().count(), 96);
}

fn prim_exists(layer_path: &Path, prim_path: &str) -> bool {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let path = SdfPath::new(prim_path).unwrap();
    layer.data().has_spec(&path)
}

fn read_int_vec_attr(layer_path: &Path, prim_path: &str, attr_name: &str) -> Vec<i32> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let prop_path = SdfPath::new(prim_path)
        .unwrap()
        .append_property(attr_name)
        .unwrap();
    match layer
        .data()
        .try_field(&prop_path, FieldKey::Default.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::IntVec(items)) => items.clone(),
        other => panic!("expected IntVec at {prim_path}.{attr_name}, got {other:?}"),
    }
}

fn read_point3f_vec_attr(layer_path: &Path, prim_path: &str, attr_name: &str) -> Vec<[f32; 3]> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let prop_path = SdfPath::new(prim_path)
        .unwrap()
        .append_property(attr_name)
        .unwrap();
    match layer
        .data()
        .try_field(&prop_path, FieldKey::Default.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::Vec3fVec(items)) => items.iter().map(|v| [v.x, v.y, v.z]).collect(),
        other => panic!("expected Vec3fVec at {prim_path}.{attr_name}, got {other:?}"),
    }
}

fn quad_cube_usda(first_vertex: &str, extra_custom_data: &str) -> String {
    format!(
        r#"#usda 1.0
(
    defaultPrim = "Asset"
    metersPerUnit = 1
    upAxis = "Y"
)
def Xform "Asset" {{
    def Mesh "Cube" (
        customData = {{
            dictionary nemeton = {{
                string id = "cube-geom-1"
                string role = "instance"
                string source = "revit"
            }}{extra_custom_data}
        }}
    ) {{
        int[] faceVertexCounts = [4, 4, 4, 4, 4, 4]
        int[] faceVertexIndices = [
            0, 3, 2, 1,
            4, 5, 6, 7,
            0, 1, 5, 4,
            3, 7, 6, 2,
            0, 4, 7, 3,
            1, 2, 6, 5
        ]
        point3f[] points = [
            {first_vertex}, (1, 0, 0), (1, 1, 0), (0, 1, 0),
            (0, 0, 1), (1, 0, 1), (1, 1, 1), (0, 1, 1)
        ]
    }}
}}
"#
    )
}

fn tri_cube_usda() -> &'static str {
    r#"#usda 1.0
(
    defaultPrim = "Asset"
    metersPerUnit = 1
    upAxis = "Y"
)
def Xform "Asset" {
    def Mesh "Cube" (
        customData = {
            dictionary nemeton = {
                string id = "cube-geom-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        int[] faceVertexCounts = [3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3, 3]
        int[] faceVertexIndices = [
            0, 3, 2, 0, 2, 1,
            4, 5, 6, 4, 6, 7,
            0, 1, 5, 0, 5, 4,
            3, 7, 6, 3, 6, 2,
            0, 4, 7, 0, 7, 3,
            1, 2, 6, 1, 6, 5
        ]
        point3f[] points = [
            (0, 0, 0), (1, 0, 0), (1, 1, 0), (0, 1, 0),
            (0, 0, 1), (1, 0, 1), (1, 1, 1), (0, 1, 1)
        ]
    }
}
"#
}

#[test]
fn concurrent_vertex_count_edit_and_retessellation_resolves_atomically_on_accept_theirs() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("cube_base.usda");
    write_usda(&base_source, &quad_cube_usda("(0, 0, 0)", ""));
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours edits geometry to a 4-vertex tetrahedron AND adds local customData metadata.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
    metersPerUnit = 1
    upAxis = "Y"
)
def Xform "Asset" {
    def Mesh "Cube" (
        customData = {
            dictionary nemeton = {
                string id = "cube-geom-1"
                string role = "instance"
                string source = "revit"
            }
            string reviewStatus = "approved"
        }
    ) {
        int[] faceVertexCounts = [3, 3, 3, 3]
        int[] faceVertexIndices = [
            0, 1, 2,
            0, 1, 3,
            1, 2, 3,
            2, 0, 3
        ]
        point3f[] points = [
            (0, 0, 0), (1, 0, 0), (0, 1, 0), (0, 0, 1)
        ]
    }
}
"#,
    );

    // Theirs re-tessellates the original 8-vertex cube into 12 triangles (points == Base).
    let theirs_source = dir.path().join("cube_theirs_tri.usda");
    write_usda(&theirs_source, tri_cube_usda());

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    let conflicts = match &plan.status {
        ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
        other => panic!("expected Conflicts plan for coupled geometry divergence, got {other:?}"),
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].kind, ReimportConflictKind::UncertainGeometry);
    assert_eq!(conflicts[0].field_name.as_deref(), Some("@geometry"));

    let outcome = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![ReimportConflictResolution {
                    conflict_id: conflicts[0].conflict_id.clone(),
                    choice: ReimportConflictChoice::AcceptTheirs,
                }],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

    let points = read_point3f_vec_attr(&canonical_layer, "/Asset/Cube", "points");
    let counts = read_int_vec_attr(&canonical_layer, "/Asset/Cube", "faceVertexCounts");
    let indices = read_int_vec_attr(&canonical_layer, "/Asset/Cube", "faceVertexIndices");
    assert_eq!(points.len(), 8);
    assert_eq!(counts.len(), 12);
    assert!(
        indices
            .iter()
            .all(|&idx| idx >= 0 && (idx as usize) < points.len()),
        "all faceVertexIndices must remain in bounds of points"
    );
    assert_eq!(
        read_custom_data_string(&canonical_layer, "/Asset/Cube", "reviewStatus").as_deref(),
        Some("approved")
    );
}

#[test]
fn concurrent_vertex_move_and_retessellation_honors_keep_ours_and_keep_base() {
    for (choice, expected_x) in [
        (ReimportConflictChoice::KeepOurs, 0.25_f32),
        (ReimportConflictChoice::KeepBase, 0.0_f32),
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("cube_base.usda");
        write_usda(&base_source, &quad_cube_usda("(0, 0, 0)", ""));
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");

        // Ours moves vertex 0 while keeping quad topology identical to Base.
        write_usda(&canonical_layer, &quad_cube_usda("(0.25, 0, 0)", ""));

        // Theirs triangulates the cube while keeping points identical to Base.
        let theirs_source = dir.path().join("cube_theirs.usda");
        write_usda(&theirs_source, tri_cube_usda());

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, ReimportConflictKind::UncertainGeometry);
        assert_eq!(conflicts[0].field_name.as_deref(), Some("@geometry"));
        assert!(
            conflicts[0]
                .allowed_choices
                .contains(&ReimportConflictChoice::KeepBase)
        );

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        let points = read_point3f_vec_attr(&canonical_layer, "/Asset/Cube", "points");
        let counts = read_int_vec_attr(&canonical_layer, "/Asset/Cube", "faceVertexCounts");
        assert_eq!(points.len(), 8);
        assert!(
            (points[0][0] - expected_x).abs() < 1e-6,
            "unexpected vertex 0 x for {choice:?}: got {}, expected {expected_x}",
            points[0][0]
        );
        assert_eq!(counts, vec![4, 4, 4, 4, 4, 4]);
    }
}

#[test]
fn identical_geometry_edit_in_ours_and_theirs_is_already_consistent() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("cube_base.usda");
    write_usda(&base_source, &quad_cube_usda("(0, 0, 0)", ""));
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    write_usda(&canonical_layer, tri_cube_usda());
    let theirs_source = dir.path().join("cube_theirs.usda");
    write_usda(&theirs_source, tri_cube_usda());

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    match &plan.status {
        ReimportPlanStatus::Ready {
            already_consistent_count,
            ..
        } => {
            assert!(
                *already_consistent_count >= 1,
                "expected already_consistent_count >= 1 for identical geometry edit"
            );
        }
        other => panic!("expected Ready plan, got {other:?}"),
    }
}

#[test]
fn colliding_moved_parents_with_distinct_children_exclude_losing_subtree_and_preserve_sibling_prefix()
 {
    let base_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "ours-parent"
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "theirs-parent"
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
    def Xform "SharedTarget_Extra" {
        custom string keep = "sibling"
    }
}
"#;
    let ours_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "ours-parent"
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "theirs-parent"
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
    def Xform "SharedTarget_Extra" {
        custom string keep = "sibling"
    }
}
"#;
    let theirs_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "ours-parent"
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
    }
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "theirs-parent"
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
    def Xform "SharedTarget_Extra" {
        custom string keep = "sibling"
    }
}
"#;

    for choice in [
        ReimportConflictChoice::AcceptTheirs,
        ReimportConflictChoice::KeepOurs,
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, ours_usda);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, ReimportConflictKind::CreateCollision);
        assert_eq!(conflicts[0].prim_path, "/Asset/SharedTarget");

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        assert_eq!(
            read_string_attr(&canonical_layer, "/Asset/SharedTarget_Extra", "keep").as_deref(),
            Some("sibling"),
            "sibling prefix prim must never be excluded"
        );
        match choice {
            ReimportConflictChoice::AcceptTheirs => {
                assert!(prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/FrameMesh"
                ));
                assert!(!prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/BodyMesh"
                ));
            }
            ReimportConflictChoice::KeepOurs => {
                assert!(prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/BodyMesh"
                ));
                assert!(!prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/FrameMesh"
                ));
            }
            ReimportConflictChoice::KeepBase => unreachable!(),
        }
    }
}

#[test]
fn colliding_moved_parents_with_identical_child_names_emit_single_collision() {
    let base_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Mesh" {
            custom string owner = "ours-mesh"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Mesh" {
            custom string owner = "theirs-mesh"
        }
    }
}
"#;
    let ours_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Mesh" {
            custom string owner = "ours-mesh"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Mesh" {
            custom string owner = "theirs-mesh"
        }
    }
}
"#;
    let theirs_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Mesh" {
            custom string owner = "ours-mesh"
        }
    }
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Mesh" {
            custom string owner = "theirs-mesh"
        }
    }
}
"#;

    for (choice, expected_owner) in [
        (ReimportConflictChoice::AcceptTheirs, "theirs-mesh"),
        (ReimportConflictChoice::KeepOurs, "ours-mesh"),
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, ours_usda);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(
            conflicts.len(),
            1,
            "child path collision under colliding parents must fold into parent collision"
        );
        assert_eq!(conflicts[0].kind, ReimportConflictKind::CreateCollision);
        assert_eq!(conflicts[0].prim_path, "/Asset/SharedTarget");

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));
        assert_eq!(
            read_string_attr(&canonical_layer, "/Asset/SharedTarget/Mesh", "owner").as_deref(),
            Some(expected_owner)
        );
    }
}

#[test]
fn conditional_child_conflict_under_colliding_moved_parents_fails_closed() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "BodyMesh" {
            custom string note = "base"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours moves WallA to SharedTarget and edits BodyMesh.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "BodyMesh" {
            custom string note = "ours-edit"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
}
"#,
    );

    // Theirs moves WallB to SharedTarget and deletes WallA/BodyMesh, creating a
    // conditional DeleteModifySourceDeleted WholePrimConflict under SharedTarget.
    let theirs_source = dir.path().join("theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
    }
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    match &plan.status {
        ReimportPlanStatus::Blocked { code, .. } => {
            assert_eq!(*code, ProjectWriteErrorCode::ReimportConflict);
        }
        other => panic!("expected Blocked(ReimportConflict), got {other:?}"),
    }
}

#[test]
fn colliding_moved_parents_preserve_both_consistent_and_both_created_descendants() {
    let base_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
    def Xform "SharedDoor" (
        customData = {
            dictionary nemeton = {
                string id = "03-door"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string hinge = "left"
    }
}
"#;
    let ours_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
        def Xform "SharedDoor" (
            customData = {
                dictionary nemeton = {
                    string id = "03-door"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string hinge = "left"
        }
        def Xform "NewSharedTag" (
            customData = {
                dictionary nemeton = {
                    string id = "04-tag"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string code = "T1"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
}
"#;
    let theirs_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
    }
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
        def Xform "SharedDoor" (
            customData = {
                dictionary nemeton = {
                    string id = "03-door"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string hinge = "left"
        }
        def Xform "NewSharedTag" (
            customData = {
                dictionary nemeton = {
                    string id = "04-tag"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string code = "T1"
        }
    }
}
"#;

    for choice in [
        ReimportConflictChoice::AcceptTheirs,
        ReimportConflictChoice::KeepOurs,
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, ours_usda);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, ReimportConflictKind::CreateCollision);
        assert_eq!(conflicts[0].prim_path, "/Asset/SharedTarget");

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        assert_eq!(
            read_string_attr(&canonical_layer, "/Asset/SharedTarget/SharedDoor", "hinge")
                .as_deref(),
            Some("left"),
            "consistent moved descendant must survive under {choice:?}"
        );
        assert_eq!(
            read_string_attr(&canonical_layer, "/Asset/SharedTarget/NewSharedTag", "code")
                .as_deref(),
            Some("T1"),
            "identically both-created descendant must survive under {choice:?}"
        );
        match choice {
            ReimportConflictChoice::AcceptTheirs => {
                assert!(prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/FrameMesh"
                ));
                assert!(!prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/BodyMesh"
                ));
            }
            ReimportConflictChoice::KeepOurs => {
                assert!(prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/BodyMesh"
                ));
                assert!(!prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/FrameMesh"
                ));
            }
            ReimportConflictChoice::KeepBase => unreachable!(),
        }
    }
}

#[test]
fn colliding_moved_parents_preserve_unchanged_descendant_under_replaced_plain_parent() {
    let base_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "SharedTarget" {
        def Xform "Door" (
            customData = {
                dictionary nemeton = {
                    string id = "door-1"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string swing = "inward"
        }
    }
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
}
"#;
    let ours_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
        def Xform "Door" (
            customData = {
                dictionary nemeton = {
                    string id = "door-1"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string swing = "inward"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
    }
}
"#;
    let theirs_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "BodyMesh" {
            custom string part = "body"
        }
    }
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "FrameMesh" {
            custom string part = "frame"
        }
        def Xform "Door" (
            customData = {
                dictionary nemeton = {
                    string id = "door-1"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string swing = "inward"
        }
    }
}
"#;

    for choice in [
        ReimportConflictChoice::AcceptTheirs,
        ReimportConflictChoice::KeepOurs,
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, ours_usda);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, ReimportConflictKind::CreateCollision);
        assert_eq!(conflicts[0].prim_path, "/Asset/SharedTarget");

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        assert_eq!(
            read_string_attr(&canonical_layer, "/Asset/SharedTarget/Door", "swing").as_deref(),
            Some("inward"),
            "unchanged descendant must survive under {choice:?}"
        );
        match choice {
            ReimportConflictChoice::AcceptTheirs => {
                assert!(prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/FrameMesh"
                ));
                assert!(!prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/BodyMesh"
                ));
            }
            ReimportConflictChoice::KeepOurs => {
                assert!(prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/BodyMesh"
                ));
                assert!(!prim_exists(
                    &canonical_layer,
                    "/Asset/SharedTarget/FrameMesh"
                ));
            }
            ReimportConflictChoice::KeepBase => unreachable!(),
        }
    }
}

fn read_prim_specifier(layer_path: &Path, prim_path: &str) -> Option<Specifier> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let path = SdfPath::new(prim_path).unwrap();
    match layer
        .data()
        .try_field(&path, FieldKey::Specifier.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::Specifier(specifier)) => Some(*specifier),
        _ => None,
    }
}

fn read_nemeton_id(layer_path: &Path, prim_path: &str) -> Option<String> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let path = SdfPath::new(prim_path).unwrap();
    match layer
        .data()
        .try_field(&path, FieldKey::CustomData.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::Dictionary(dict)) => match dict.get("nemeton") {
            Some(Value::Dictionary(nemeton)) => match nemeton.get("id") {
                Some(Value::String(id)) => Some(id.clone()),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn read_vec3d_attr(layer_path: &Path, prim_path: &str, attr_name: &str) -> Option<[f64; 3]> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let prop_path = SdfPath::new(prim_path)
        .unwrap()
        .append_property(attr_name)
        .unwrap();
    match layer
        .data()
        .try_field(&prop_path, FieldKey::Default.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::Vec3d(v)) => Some([v.x, v.y, v.z]),
        _ => None,
    }
}

fn pump_hierarchy_usda(housing_material: &str, extra_child: &str) -> String {
    format!(
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {{
    def Xform "Pump1" (
        customData = {{
            dictionary nemeton = {{
                string id = "pump-1"
                string role = "instance"
                string source = "revit"
            }}
        }}
    ) {{
        double3 xformOp:translate = (10, 0, 0)
        uniform token[] xformOpOrder = ["xformOp:translate"]
        def Mesh "Housing" {{
            custom string material = "{housing_material}"
        }}{extra_child}
    }}
}}
"#
    )
}

const EMPTY_ASSET_USDA: &str = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
}
"#;

#[test]
fn delete_local_with_child_edit_preserves_parent_specifier_transform_and_identity() {
    let base_usda = pump_hierarchy_usda("steel", "");
    let theirs_usda = pump_hierarchy_usda("titanium", "");

    for choice in [
        ReimportConflictChoice::AcceptTheirs,
        ReimportConflictChoice::KeepOurs,
        ReimportConflictChoice::KeepBase,
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, &base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, EMPTY_ASSET_USDA);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, &theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].kind,
            ReimportConflictKind::DeleteModifyLocalDeleted
        );
        assert_eq!(conflicts[0].prim_path, "/Asset/Pump1");

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        match choice {
            ReimportConflictChoice::AcceptTheirs => {
                assert_eq!(
                    read_prim_specifier(&canonical_layer, "/Asset/Pump1"),
                    Some(Specifier::Def)
                );
                assert_eq!(
                    read_vec3d_attr(&canonical_layer, "/Asset/Pump1", "xformOp:translate"),
                    Some([10.0, 0.0, 0.0])
                );
                assert_eq!(
                    read_nemeton_id(&canonical_layer, "/Asset/Pump1").as_deref(),
                    Some("pump-1")
                );
                assert_eq!(
                    read_string_attr(&canonical_layer, "/Asset/Pump1/Housing", "material")
                        .as_deref(),
                    Some("titanium")
                );
            }
            ReimportConflictChoice::KeepOurs => {
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1"));
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1/Housing"));
            }
            ReimportConflictChoice::KeepBase => {
                assert_eq!(
                    read_prim_specifier(&canonical_layer, "/Asset/Pump1"),
                    Some(Specifier::Def)
                );
                assert_eq!(
                    read_nemeton_id(&canonical_layer, "/Asset/Pump1").as_deref(),
                    Some("pump-1")
                );
                assert_eq!(
                    read_string_attr(&canonical_layer, "/Asset/Pump1/Housing", "material")
                        .as_deref(),
                    Some("steel")
                );
            }
        }
    }
}

#[test]
fn delete_source_with_local_child_add_surfaces_conflict_and_prevents_orphan_over() {
    let base_usda = pump_hierarchy_usda("steel", "");
    let ours_usda = pump_hierarchy_usda(
        "steel",
        r#"
        def Mesh "Sensor" {
            custom string kind = "pressure"
        }"#,
    );

    for choice in [
        ReimportConflictChoice::AcceptTheirs,
        ReimportConflictChoice::KeepOurs,
        ReimportConflictChoice::KeepBase,
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, &base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, &ours_usda);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, EMPTY_ASSET_USDA);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].kind,
            ReimportConflictKind::DeleteModifySourceDeleted
        );
        assert_eq!(conflicts[0].prim_path, "/Asset/Pump1");

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        match choice {
            ReimportConflictChoice::AcceptTheirs => {
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1"));
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1/Housing"));
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1/Sensor"));
            }
            ReimportConflictChoice::KeepOurs => {
                assert_eq!(
                    read_prim_specifier(&canonical_layer, "/Asset/Pump1"),
                    Some(Specifier::Def)
                );
                assert!(prim_exists(&canonical_layer, "/Asset/Pump1/Housing"));
                assert_eq!(
                    read_string_attr(&canonical_layer, "/Asset/Pump1/Sensor", "kind").as_deref(),
                    Some("pressure")
                );
            }
            ReimportConflictChoice::KeepBase => {
                assert_eq!(
                    read_prim_specifier(&canonical_layer, "/Asset/Pump1"),
                    Some(Specifier::Def)
                );
                assert!(prim_exists(&canonical_layer, "/Asset/Pump1/Housing"));
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1/Sensor"));
            }
        }
    }
}

#[test]
fn delete_local_with_source_child_add_surfaces_conflict_across_all_choices() {
    let base_usda = pump_hierarchy_usda("steel", "");
    let theirs_usda = pump_hierarchy_usda(
        "steel",
        r#"
        def Mesh "Impeller" {
            custom string blades = "six"
        }"#,
    );

    for choice in [
        ReimportConflictChoice::KeepOurs,
        ReimportConflictChoice::AcceptTheirs,
        ReimportConflictChoice::KeepBase,
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, &base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, EMPTY_ASSET_USDA);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, &theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].kind,
            ReimportConflictKind::DeleteModifyLocalDeleted
        );

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        match choice {
            ReimportConflictChoice::KeepOurs => {
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1"));
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1/Impeller"));
            }
            ReimportConflictChoice::AcceptTheirs => {
                assert_eq!(
                    read_prim_specifier(&canonical_layer, "/Asset/Pump1"),
                    Some(Specifier::Def)
                );
                assert!(prim_exists(&canonical_layer, "/Asset/Pump1/Housing"));
                assert_eq!(
                    read_string_attr(&canonical_layer, "/Asset/Pump1/Impeller", "blades")
                        .as_deref(),
                    Some("six")
                );
            }
            ReimportConflictChoice::KeepBase => {
                assert_eq!(
                    read_prim_specifier(&canonical_layer, "/Asset/Pump1"),
                    Some(Specifier::Def)
                );
                assert!(prim_exists(&canonical_layer, "/Asset/Pump1/Housing"));
                assert!(!prim_exists(&canonical_layer, "/Asset/Pump1/Impeller"));
            }
        }
    }
}

#[test]
fn reparented_nested_nemeton_child_survives_parent_delete_modify_without_duplication() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Pump1" (
        customData = {
            dictionary nemeton = {
                string id = "pump-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Xform "Door" (
            customData = {
                dictionary nemeton = {
                    string id = "door-1"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string swing = "left"
        }
        def Mesh "Housing" {
            custom string material = "steel"
        }
    }
    def Xform "Other" {
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours reparents Door out to /Asset/Other/Door and deletes Pump1 + Housing.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Other" {
        def Xform "Door" (
            customData = {
                dictionary nemeton = {
                    string id = "door-1"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string swing = "left"
        }
    }
}
"#,
    );

    // Theirs edits Pump1/Housing while leaving Door under Pump1.
    let theirs_source = dir.path().join("theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "Pump1" (
        customData = {
            dictionary nemeton = {
                string id = "pump-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Xform "Door" (
            customData = {
                dictionary nemeton = {
                    string id = "door-1"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string swing = "left"
        }
        def Mesh "Housing" {
            custom string material = "titanium"
        }
    }
    def Xform "Other" {
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    let conflicts = match &plan.status {
        ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
        other => panic!("expected Conflicts plan, got {other:?}"),
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(
        conflicts[0].kind,
        ReimportConflictKind::DeleteModifyLocalDeleted
    );

    let outcome = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![ReimportConflictResolution {
                    conflict_id: conflicts[0].conflict_id.clone(),
                    choice: ReimportConflictChoice::AcceptTheirs,
                }],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

    assert_eq!(
        read_prim_specifier(&canonical_layer, "/Asset/Pump1"),
        Some(Specifier::Def)
    );
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset/Pump1/Housing", "material").as_deref(),
        Some("titanium")
    );
    assert!(prim_exists(&canonical_layer, "/Asset/Other/Door"));
    assert!(!prim_exists(&canonical_layer, "/Asset/Pump1/Door"));
}

#[test]
fn create_collision_with_side_specific_children_keeps_only_chosen_side_children() {
    let ours_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "NewPump" (
        customData = {
            dictionary nemeton = {
                string id = "new-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "ours"
        def Mesh "MeshOurs" {
            custom string tag = "ours-child"
        }
    }
}
"#;
    let theirs_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "NewPump" (
        customData = {
            dictionary nemeton = {
                string id = "new-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string owner = "theirs"
        def Mesh "MeshTheirs" {
            custom string tag = "theirs-child"
        }
    }
}
"#;

    for choice in [
        ReimportConflictChoice::KeepOurs,
        ReimportConflictChoice::AcceptTheirs,
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, EMPTY_ASSET_USDA);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, ours_usda);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, ReimportConflictKind::CreateCollision);

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        match choice {
            ReimportConflictChoice::KeepOurs => {
                assert_eq!(
                    read_string_attr(&canonical_layer, "/Asset/NewPump", "owner").as_deref(),
                    Some("ours")
                );
                assert!(prim_exists(&canonical_layer, "/Asset/NewPump/MeshOurs"));
                assert!(!prim_exists(&canonical_layer, "/Asset/NewPump/MeshTheirs"));
            }
            ReimportConflictChoice::AcceptTheirs => {
                assert_eq!(
                    read_string_attr(&canonical_layer, "/Asset/NewPump", "owner").as_deref(),
                    Some("theirs")
                );
                assert!(prim_exists(&canonical_layer, "/Asset/NewPump/MeshTheirs"));
                assert!(!prim_exists(&canonical_layer, "/Asset/NewPump/MeshOurs"));
            }
            ReimportConflictChoice::KeepBase => unreachable!(),
        }
    }
}

#[test]
fn ours_renames_nemeton_parent_and_theirs_adds_child_rebases_cleanly_and_repeats_idempotently() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours renames WallA -> WallA_Local.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA_Local" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
    }
}
"#,
    );

    // Theirs keeps WallA and adds a new child mesh Trim.
    let theirs_source = dir.path().join("theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
        def Mesh "Trim" {
            custom string finish = "oak"
        }
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    assert!(
        matches!(plan.status, ReimportPlanStatus::Ready { .. }),
        "expected Ready plan, got {:?}",
        plan.status
    );

    let outcome = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

    assert!(!prim_exists(&canonical_layer, "/Asset/WallA"));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset/WallA_Local/Trim", "finish").as_deref(),
        Some("oak")
    );

    // Repeating reimport of the exact same source must remain Ready with zero source changes.
    let repeat_plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    match &repeat_plan.status {
        ReimportPlanStatus::Ready {
            auto_accepted_theirs_count,
            ..
        } => {
            assert_eq!(*auto_accepted_theirs_count, 0);
        }
        other => panic!("expected idempotent Ready repeat plan, got {other:?}"),
    }
}

#[test]
fn theirs_renames_nemeton_parent_and_ours_adds_child_rebases_cleanly() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours adds a local child under WallA.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
        def Xform "LocalTag" {
            custom string note = "inspect"
        }
    }
}
"#,
    );

    // Theirs renames WallA -> WallA_V2.
    let theirs_source = dir.path().join("theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA_V2" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(plan.status, ReimportPlanStatus::Ready { .. }));

    let outcome = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

    assert!(!prim_exists(&canonical_layer, "/Asset/WallA"));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset/WallA_V2/LocalTag", "note").as_deref(),
        Some("inspect")
    );
}

#[test]
fn parent_path_conflict_with_created_child_follows_all_three_resolutions() {
    let base_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
    }
}
"#;
    let ours_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA_Ours" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
    }
}
"#;
    let theirs_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA_Theirs" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string mat = "concrete"
        }
        def Mesh "Trim" {
            custom string finish = "birch"
        }
    }
}
"#;

    for (choice, expected_parent, absent_a, absent_b) in [
        (
            ReimportConflictChoice::KeepOurs,
            "/Asset/WallA_Ours",
            "/Asset/WallA_Theirs",
            "/Asset/WallA",
        ),
        (
            ReimportConflictChoice::AcceptTheirs,
            "/Asset/WallA_Theirs",
            "/Asset/WallA_Ours",
            "/Asset/WallA",
        ),
        (
            ReimportConflictChoice::KeepBase,
            "/Asset/WallA",
            "/Asset/WallA_Ours",
            "/Asset/WallA_Theirs",
        ),
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, ours_usda);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(
            conflicts[0].kind,
            ReimportConflictKind::PathRenameOrReparent
        );

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        let trim_path = format!("{expected_parent}/Trim");
        assert_eq!(
            read_string_attr(&canonical_layer, &trim_path, "finish").as_deref(),
            Some("birch")
        );
        assert!(!prim_exists(&canonical_layer, absent_a));
        assert!(!prim_exists(&canonical_layer, absent_b));
    }
}

#[test]
fn colliding_moved_parents_rebase_opposite_side_created_child_and_exclude_on_loss() {
    let base_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string part = "body"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Frame" {
            custom string part = "frame"
        }
    }
}
"#;
    let ours_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string part = "body"
        }
    }
    def Xform "WallB" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Frame" {
            custom string part = "frame"
        }
    }
}
"#;
    let theirs_usda = r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "02-ours"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string part = "body"
        }
        def Mesh "Trim" {
            custom string finish = "ash"
        }
    }
    def Xform "SharedTarget" (
        customData = {
            dictionary nemeton = {
                string id = "01-theirs"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Frame" {
            custom string part = "frame"
        }
    }
}
"#;

    for choice in [
        ReimportConflictChoice::KeepOurs,
        ReimportConflictChoice::AcceptTheirs,
    ] {
        let dir = tempdir().unwrap();
        let (mut service, project) = service_with_project(dir.path());
        let root = project_root(dir.path());

        let base_source = dir.path().join("base.usda");
        write_usda(&base_source, base_usda);
        let model_id = import_initial_model(&mut service, project.id, &base_source);
        let canonical_layer = ProjectStorageLayout::new(&root)
            .canonical_model_import_dir(model_id)
            .join("model.usda");
        write_usda(&canonical_layer, ours_usda);

        let theirs_source = dir.path().join("theirs.usda");
        write_usda(&theirs_source, theirs_usda);

        let plan = service
            .plan_model_reimport(
                plan_request(project.id, model_id, &theirs_source),
                &theirs_source,
            )
            .unwrap();
        let conflicts = match &plan.status {
            ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
            other => panic!("expected Conflicts plan, got {other:?}"),
        };
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].kind, ReimportConflictKind::CreateCollision);
        assert_eq!(conflicts[0].prim_path, "/Asset/SharedTarget");

        let outcome = service
            .confirm_model_reimport(
                confirm_request(
                    project.id,
                    model_id,
                    &theirs_source,
                    plan.binding,
                    vec![ReimportConflictResolution {
                        conflict_id: conflicts[0].conflict_id.clone(),
                        choice,
                    }],
                    false,
                ),
                &theirs_source,
            )
            .unwrap();
        assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

        assert!(!prim_exists(&canonical_layer, "/Asset/WallA"));
        match choice {
            ReimportConflictChoice::KeepOurs => {
                assert_eq!(
                    read_string_attr(&canonical_layer, "/Asset/SharedTarget/Trim", "finish")
                        .as_deref(),
                    Some("ash")
                );
                assert!(!prim_exists(&canonical_layer, "/Asset/SharedTarget/Frame"));
            }
            ReimportConflictChoice::AcceptTheirs => {
                assert!(prim_exists(&canonical_layer, "/Asset/SharedTarget/Frame"));
                assert!(!prim_exists(&canonical_layer, "/Asset/SharedTarget/Trim"));
                assert!(!prim_exists(&canonical_layer, "/Asset/SharedTarget/Body"));
            }
            ReimportConflictChoice::KeepBase => unreachable!(),
        }
    }
}

#[test]
fn delete_modify_child_under_moved_nemeton_parent_rebases_to_moved_parent() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string material = "base"
        }
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours moves WallA -> WallA_Local and deletes Body.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA_Local" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
    }
}
"#,
    );

    // Theirs keeps WallA and edits Body.
    let theirs_source = dir.path().join("theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string material = "theirs"
        }
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    let conflicts = match &plan.status {
        ReimportPlanStatus::Conflicts { conflicts, .. } => conflicts,
        other => panic!("expected Conflicts plan, got {other:?}"),
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(
        conflicts[0].kind,
        ReimportConflictKind::DeleteModifyLocalDeleted
    );

    let outcome = service
        .confirm_model_reimport(
            confirm_request(
                project.id,
                model_id,
                &theirs_source,
                plan.binding,
                vec![ReimportConflictResolution {
                    conflict_id: conflicts[0].conflict_id.clone(),
                    choice: ReimportConflictChoice::AcceptTheirs,
                }],
                false,
            ),
            &theirs_source,
        )
        .unwrap();
    assert!(matches!(outcome, ReimportConfirmOutcome::Completed { .. }));

    assert!(!prim_exists(&canonical_layer, "/Asset/WallA"));
    assert_eq!(
        read_string_attr(&canonical_layer, "/Asset/WallA_Local/Body", "material").as_deref(),
        Some("theirs")
    );
}

#[test]
fn under_ancestor_collision_with_unrelated_prim_at_candidate_path_fails_closed() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let base_source = dir.path().join("base.usda");
    write_usda(
        &base_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string part = "wall-body"
        }
    }
    def Xform "Other" (
        customData = {
            dictionary nemeton = {
                string id = "other-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string part = "other"
    }
}
"#,
    );
    let model_id = import_initial_model(&mut service, project.id, &base_source);
    let canonical_layer = ProjectStorageLayout::new(&root)
        .canonical_model_import_dir(model_id)
        .join("model.usda");

    // Ours moves WallA -> WallA_Ours and moves Other onto /Asset/WallA_Theirs/Body,
    // colliding with WallA/Body's UnderAncestor candidate path in Theirs.
    write_usda(
        &canonical_layer,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA_Ours" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string part = "wall-body"
        }
    }
    def Xform "WallA_Theirs" {
        def Xform "Body" (
            customData = {
                dictionary nemeton = {
                    string id = "other-1"
                    string role = "instance"
                    string source = "revit"
                }
            }
        ) {
            custom string part = "other"
        }
    }
}
"#,
    );

    // Theirs moves WallA -> WallA_Theirs (creating a PathDecision::Conflict on WallA).
    let theirs_source = dir.path().join("theirs.usda");
    write_usda(
        &theirs_source,
        r#"#usda 1.0
(
    defaultPrim = "Asset"
)
def Xform "Asset" {
    def Xform "WallA_Theirs" (
        customData = {
            dictionary nemeton = {
                string id = "w1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        def Mesh "Body" {
            custom string part = "wall-body"
        }
    }
    def Xform "Other" (
        customData = {
            dictionary nemeton = {
                string id = "other-1"
                string role = "instance"
                string source = "revit"
            }
        }
    ) {
        custom string part = "other"
    }
}
"#,
    );

    let plan = service
        .plan_model_reimport(
            plan_request(project.id, model_id, &theirs_source),
            &theirs_source,
        )
        .unwrap();
    match &plan.status {
        ReimportPlanStatus::Blocked { code, .. } => {
            assert_eq!(*code, ProjectWriteErrorCode::ReimportConflict);
        }
        other => panic!("expected Blocked(ReimportConflict), got {other:?}"),
    }
}
