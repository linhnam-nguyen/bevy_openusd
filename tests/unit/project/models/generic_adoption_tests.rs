use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use openusd::sdf::{ChildrenKey, FieldKey, Layer, Path as SdfPath};
use openusd::usd::Stage;
use openusd::vt::Value;
use project_protocol::{
    AdoptionConflictKind, AdoptionDiagnosticSeverity, AdoptionPatternSelector,
    AdoptionPrimWriteStatus, AdoptionPropertySource, AdoptionTargetRole,
    GenericAdoptionApplyOutcome, GenericAdoptionApplyRequest, GenericAdoptionInspectRequest,
    GenericAdoptionPreviewBinding, GenericAdoptionPreviewRequest, GenericAdoptionPreviewStatus,
    PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION, PlacementSpec, ProjectCommitRequest,
    ProjectCommitTarget, ProjectWriteError, ProjectWriteErrorCode, ProjectWriteTarget,
};
use tempfile::tempdir;
use usd_bevy::LiveRevision;
use usd_git::{GitRepository as _, Repository};
use usd_model::{
    EngineeringEntityKey, EngineeringRole, HashDigest, SourceDocumentScope, TypeAttributionStatus,
};
use usd_project::{ModelId, ProjectId, ProjectRoot, SceneId};
use usd_semantic::{
    DerivedExtractionInput, NEMETON_CUSTOM_DATA_KEY, SemanticConfig, extract_derived_index,
};

use crate::cache::ProjectCacheTarget;
use crate::cache::sync::PendingIntentStore;
use crate::document::runtime::authority::{
    ProjectRuntimeAuthority, ProjectRuntimeLiveSummary, ProjectRuntimeSnapshot,
};
use crate::project::catalog::manifest_store::manifest_path;
use crate::project::models::preparation::ProjectModelPreparationQueue;
use crate::project::models::service::publish_model;
use crate::project::models::wrapper::closure_directory_fingerprint;
use crate::project::scene::inspection::inspect_composition;
use crate::project::service::test_support::service_with_project;
use crate::project::service::{ProjectApplicationService, ProjectPublicationCoordinator};
use crate::project::storage::ProjectStorageLayout;

const EXPECTED_CAPABILITY_NOTE: &str = "Generic selective adoption enables Nemeton semantic identity and comparison for approved prims while keeping specialized connector synchronization unavailable and preserving untouched prims as generic.";

fn write_file(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn project_root(dir: &Path) -> PathBuf {
    dir.join("projects/Project")
}

fn import_model(
    service: &mut ProjectApplicationService,
    project_id: ProjectId,
    source: &Path,
) -> ModelId {
    let queue = ProjectModelPreparationQueue::default();
    let prepared = queue.prepare("initial-model".to_owned(), 1, source.to_path_buf());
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
        "initial-model".to_owned(),
        1,
        PlacementSpec::Default,
    )
    .expect("initial model publish should succeed");
    response.model_id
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

fn canonical_usda_path(root: &Path, model_id: ModelId) -> PathBuf {
    let dir = ProjectStorageLayout::new(root).canonical_model_import_dir(model_id);
    if dir.join("model.usda").is_file() {
        return dir.join("model.usda");
    }
    let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("usda"))
        })
        .collect();
    entries.sort();
    entries
        .into_iter()
        .next()
        .expect("expected canonical .usda file in model import dir")
}

fn inspect_req(project_id: ProjectId, model_id: ModelId) -> GenericAdoptionInspectRequest {
    GenericAdoptionInspectRequest {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id,
        model_id,
    }
}

fn preview_req(
    project_id: ProjectId,
    model_id: ModelId,
    selectors: Vec<AdoptionPatternSelector>,
    identity_property: AdoptionPropertySource,
    display_name_property: Option<AdoptionPropertySource>,
    role: AdoptionTargetRole,
) -> GenericAdoptionPreviewRequest {
    GenericAdoptionPreviewRequest {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id,
        model_id,
        selectors,
        identity_property,
        display_name_property,
        role,
        type_id_property: None,
    }
}

fn apply_req(
    project_id: ProjectId,
    model_id: ModelId,
    binding: GenericAdoptionPreviewBinding,
    selectors: Vec<AdoptionPatternSelector>,
    identity_property: AdoptionPropertySource,
    display_name_property: Option<AdoptionPropertySource>,
    role: AdoptionTargetRole,
    acknowledged: bool,
) -> GenericAdoptionApplyRequest {
    GenericAdoptionApplyRequest {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
        project_id,
        model_id,
        binding,
        selectors,
        identity_property,
        display_name_property,
        role,
        type_id_property: None,
        user_acknowledged_stability_warning: acknowledged,
    }
}

fn plant_two_subtrees_usda() -> &'static str {
    r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1
    upAxis = "Z"
)

def Xform "World"
{
    def Xform "Pumps"
    {
        reorder nameChildren = ["Pump_02", "Pump_01"]

        def Xform "Pump_02" (
            customData = {
                string vendorNote = "keep-me-p2"
            }
        )
        {
            custom string equipmentTag = "P-102"
            custom string displayName = "Discharge Pump B"
            custom float flowRate = 12.5

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }

            def Mesh "Impeller"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 1), (1, 0, 1), (0, 1, 1)]
            }
        }

        def Xform "Pump_01" (
            customData = {
                string vendorNote = "keep-me-p1"
            }
        )
        {
            custom string equipmentTag = "P-101"
            custom string displayName = "Feed Pump A"
            custom float flowRate = 9.25

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }

            def Mesh "Impeller"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 1), (1, 0, 1), (0, 1, 1)]
            }
        }
    }

    def Xform "Valves"
    {
        def Xform "Valve_01"
        {
            custom string equipmentTag = "V-201"
            custom string displayName = "Isolation Valve 1"

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(2, 0, 0), (3, 0, 0), (2, 1, 0)]
            }
        }

        def Xform "Valve_02"
        {
            custom string equipmentTag = "V-202"
            custom string displayName = "Isolation Valve 2"

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(4, 0, 0), (5, 0, 0), (4, 1, 0)]
            }
        }
    }

    def Scope "Metadata"
    {
        def Scope "SiteInfo"
        {
            custom string siteCode = "SITE-ALPHA"
        }
    }
}
"#
}

fn read_nemeton_custom_data(layer_path: &Path, prim_path: &str) -> Option<openusd::vt::Dictionary> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let path = SdfPath::new(prim_path).unwrap();
    match layer
        .data()
        .try_field(&path, FieldKey::CustomData.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::Dictionary(dict)) => match dict.get(NEMETON_CUSTOM_DATA_KEY) {
            Some(Value::Dictionary(nemeton)) => Some(nemeton.clone()),
            _ => None,
        },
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

fn read_prim_children_order(layer_path: &Path, prim_path: &str) -> Vec<String> {
    let layer = Layer::open(layer_path.to_str().unwrap()).unwrap();
    let path = SdfPath::new(prim_path).unwrap();
    match layer
        .data()
        .try_field(&path, ChildrenKey::PrimChildren.as_str())
        .unwrap()
        .as_deref()
    {
        Some(Value::TokenVec(tokens)) => tokens.iter().map(|t| t.as_str().to_owned()).collect(),
        _ => Vec::new(),
    }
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
            root_layer_digest: [7; 32],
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

struct RestoreWritableGuard {
    paths: Vec<PathBuf>,
}

impl Drop for RestoreWritableGuard {
    fn drop(&mut self) {
        for path in self.paths.iter().rev() {
            if let Ok(meta) = fs::metadata(path) {
                let mut perms = meta.permissions();
                perms.set_readonly(false);
                let _ = fs::set_permissions(path, perms);
            }
        }
    }
}

#[test]
fn end_to_end_inspect_preview_apply_enriches_selected_subtree_only_and_preserves_order_and_history()
{
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source = dir.path().join("plant.usda");
    write_file(&source, plant_two_subtrees_usda());
    let model_id = import_model(&mut service, project.id, &source);
    commit_project(&mut service, project.id, "Initial generic plant model");

    let repo = Repository::open(&root).unwrap();
    let head_before = repo.head().unwrap().expect("initial commit exists");
    let canonical_file = canonical_usda_path(&root, model_id);
    let bytes_before = fs::read(&canonical_file).unwrap();
    let manifest_bytes_before = fs::read(manifest_path(&root)).unwrap();

    let model_cache_target = ProjectCacheTarget::Model {
        id: model_id.to_string(),
    };
    let pending_store = PendingIntentStore::new(&root);
    let model_gen_before = pending_store.generation_floor(&model_cache_target).unwrap();
    let root_gen_before = pending_store
        .generation_floor(&ProjectCacheTarget::ProjectRoot)
        .unwrap();

    // 1. Read-only inspection
    let inspection = service
        .inspect_generic_adoption(inspect_req(project.id, model_id))
        .expect("inspection should succeed");
    assert_eq!(
        inspection.protocol_version,
        PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION
    );
    assert!(inspection.writable_permission);
    assert!(inspection.read_only_reason.is_none());
    assert!(inspection.writable_prim_count >= 10);
    assert_eq!(inspection.already_adopted_prim_count, 0);
    assert!(
        !inspection.proposals.is_empty(),
        "bottom-up inspection should surface recurring subtree proposals"
    );
    assert!(
        inspection
            .proposals
            .iter()
            .any(|p| p.suggested_selector.subtree_root == "/World/Pumps")
    );
    assert!(inspection.available_properties.iter().any(|p| {
        p.source
            == AdoptionPropertySource::Attribute {
                name: "equipmentTag".to_owned(),
            }
            && p.eligible_for_identity
            && p.unique_in_current_file
    }));
    assert!(inspection.available_properties.iter().any(|p| {
        p.source == AdoptionPropertySource::PrimName && p.stability_caution.is_some()
    }));
    // Zero writes during inspection
    assert_eq!(fs::read(&canonical_file).unwrap(), bytes_before);
    assert_eq!(
        fs::read(manifest_path(&root)).unwrap(),
        manifest_bytes_before
    );

    // 2. Read-only generation-bound preview selecting only /World/Pumps/*
    let selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/Pumps".to_owned(),
        prim_pattern: "/World/Pumps/*".to_owned(),
        prim_type_filter: Some("Xform".to_owned()),
    }];
    let id_prop = AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    };
    let name_prop = Some(AdoptionPropertySource::Attribute {
        name: "displayName".to_owned(),
    });
    let preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            name_prop.clone(),
            AdoptionTargetRole::Instance,
        ))
        .expect("preview should succeed");

    assert_eq!(preview.capability_note, EXPECTED_CAPABILITY_NOTE);
    assert!(!preview.stability_warnings.is_empty());
    assert!(preview.conflicts.is_empty());
    assert_eq!(preview.matched_prims.len(), 2);
    assert!(
        preview
            .matched_prims
            .iter()
            .all(|prim| prim.status == AdoptionPrimWriteStatus::WillEnrich)
    );
    let expected_untouched = match preview.status {
        GenericAdoptionPreviewStatus::Ready {
            to_enrich_count,
            already_adopted_count,
            untouched_generic_count,
        } => {
            assert_eq!(to_enrich_count, 2);
            assert_eq!(already_adopted_count, 0);
            assert!(untouched_generic_count > 0);
            untouched_generic_count
        }
        other => panic!("expected Ready preview status, got {other:?}"),
    };
    // Zero writes during preview
    assert_eq!(fs::read(&canonical_file).unwrap(), bytes_before);
    assert_eq!(
        fs::read(manifest_path(&root)).unwrap(),
        manifest_bytes_before
    );
    assert_eq!(
        pending_store.generation_floor(&model_cache_target).unwrap(),
        model_gen_before
    );

    // 3. Explicit user-authorized apply
    let outcome = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            preview.binding,
            selectors,
            id_prop,
            name_prop,
            AdoptionTargetRole::Instance,
            true,
        ))
        .expect("apply should succeed");

    match outcome {
        GenericAdoptionApplyOutcome::Completed {
            model_id: completed_model_id,
            enriched_count,
            already_adopted_count,
            untouched_generic_count,
            changed_paths,
            ..
        } => {
            assert_eq!(completed_model_id, model_id);
            assert_eq!(enriched_count, 2);
            assert_eq!(already_adopted_count, 0);
            assert_eq!(untouched_generic_count, expected_untouched);
            assert_eq!(changed_paths.len(), 1);
            assert!(
                changed_paths[0].starts_with(&format!("imports/models/{model_id}/")),
                "changed_paths should point to canonical model import layer: {changed_paths:?}"
            );
            assert!(!changed_paths.iter().any(|path| path == "project.json"));
        }
        other => panic!("expected Completed outcome, got {other:?}"),
    }

    // Verify Pumps enriched with customData.nemeton while unrelated customData & order preserved
    let pump_02_nemeton =
        read_nemeton_custom_data(&canonical_file, "/World/Pumps/Pump_02").unwrap();
    assert_eq!(
        pump_02_nemeton.get("id"),
        Some(&Value::String("P-102".to_owned()))
    );
    assert_eq!(
        pump_02_nemeton.get("source"),
        Some(&Value::String("generic_adoption".to_owned()))
    );
    assert_eq!(
        pump_02_nemeton.get("role"),
        Some(&Value::String("instance".to_owned()))
    );
    assert_eq!(
        pump_02_nemeton.get("name"),
        Some(&Value::String("Discharge Pump B".to_owned()))
    );
    assert_eq!(
        read_custom_data_string(&canonical_file, "/World/Pumps/Pump_02", "vendorNote").as_deref(),
        Some("keep-me-p2")
    );
    assert_eq!(
        read_custom_data_string(&canonical_file, "/World/Pumps/Pump_01", "vendorNote").as_deref(),
        Some("keep-me-p1")
    );
    assert_eq!(
        read_prim_children_order(&canonical_file, "/World/Pumps"),
        vec!["Pump_02".to_owned(), "Pump_01".to_owned()]
    );

    // Verify Valves and non-geometric Metadata remained untouched generic prims
    assert!(read_nemeton_custom_data(&canonical_file, "/World/Valves/Valve_01").is_none());
    assert!(read_nemeton_custom_data(&canonical_file, "/World/Valves/Valve_02").is_none());
    assert!(read_nemeton_custom_data(&canonical_file, "/World/Metadata/SiteInfo").is_none());

    // Verify derived semantic extraction indexes both adopted entities and generic prims
    let ours_dir = ProjectStorageLayout::new(&root).canonical_model_import_dir(model_id);
    let closure_fp = closure_directory_fingerprint(&ours_dir).unwrap();
    let stage = Stage::open(canonical_file.to_str().unwrap()).unwrap();
    let scope = SourceDocumentScope::try_new(format!("model:{model_id}")).unwrap();
    let derived = extract_derived_index(
        &stage,
        &DerivedExtractionInput {
            source_scope: scope.clone(),
            source_proof_hash: HashDigest::from_hex(&closure_fp).unwrap(),
            revision_id: "after-adoption".to_owned(),
            is_dirty_working: true,
            profile: None,
            prior_profile_hash: None,
            logical_root_dir: Some(ours_dir),
            layer_source_scopes: BTreeMap::new(),
            placement_prefix: Vec::new(),
            scene_member_paths: Vec::new(),
            runtime_occurrence_bindings: BTreeMap::new(),
        },
        &SemanticConfig::default(),
    )
    .expect("derived extraction should succeed");
    assert!(!derived.has_identity_collisions());
    assert_eq!(derived.engineering_entities.len(), 2);
    let key_p101 = EngineeringEntityKey::try_new(
        scope.clone(),
        "generic_adoption",
        EngineeringRole::Instance,
        "P-101",
    )
    .unwrap();
    let key_p102 = EngineeringEntityKey::try_new(
        scope,
        "generic_adoption",
        EngineeringRole::Instance,
        "P-102",
    )
    .unwrap();
    assert!(derived.engineering_entities.contains_key(&key_p101));
    assert!(derived.engineering_entities.contains_key(&key_p102));
    assert!(
        derived
            .physical_occurrences
            .keys()
            .any(|occ| occ.anchor_prim_path().contains("Valve_01")),
        "untouched generic valves must remain indexed as generic occurrences"
    );

    // Verify cache invalidation enqueued for Model and ProjectRoot
    let model_gen_after = pending_store.generation_floor(&model_cache_target).unwrap();
    let root_gen_after = pending_store
        .generation_floor(&ProjectCacheTarget::ProjectRoot)
        .unwrap();
    assert!(model_gen_after > model_gen_before);
    assert!(root_gen_after > root_gen_before);

    // Verify project.json untouched and HEAD commit SHA unchanged (zero automatic Git commits)
    assert_eq!(
        fs::read(manifest_path(&root)).unwrap(),
        manifest_bytes_before
    );
    let head_after = repo.head().unwrap().expect("commit should still exist");
    assert_eq!(head_after.id(), head_before.id());
}

#[test]
fn conflict_validation_and_stability_warning_acknowledgment_fail_closed_with_zero_writes() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source = dir.path().join("conflicts.usda");
    write_file(
        &source,
        r#"#usda 1.0
(
    defaultPrim = "World"
)

def Xform "World"
{
    def Xform "Group"
    {
        def Xform "Item_A" (
            customData = {
                dictionary nemeton = {
                    string id = "PREEXISTING-1"
                    string source = "revit"
                    string role = "instance"
                }
            }
        )
        {
            custom string validTag = "TAG-A"
            custom string dupTag = "SAME"
            custom string emptyTag = "   "
            custom float floatTag = 1.5
        }

        def Xform "Item_B"
        {
            custom string validTag = "TAG-B"
            custom string dupTag = "SAME"
            custom string emptyTag = "NONEMPTY"
            custom float floatTag = 2.5
        }
    }
}
"#,
    );
    let model_id = import_model(&mut service, project.id, &source);
    let canonical_file = canonical_usda_path(&root, model_id);
    let bytes_before = fs::read(&canonical_file).unwrap();

    let group_selector = vec![AdoptionPatternSelector {
        subtree_root: "/World/Group".to_owned(),
        prim_pattern: "/World/Group/*".to_owned(),
        prim_type_filter: None,
    }];

    // Missing attribute
    let missing = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            group_selector.clone(),
            AdoptionPropertySource::Attribute {
                name: "nonExistentAttr".to_owned(),
            },
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        missing.status,
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::AdoptionConflict,
            ..
        }
    ));
    assert!(
        missing
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::MissingIdentityProperty)
    );
    let missing_apply = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            missing.binding,
            group_selector.clone(),
            AdoptionPropertySource::Attribute {
                name: "nonExistentAttr".to_owned(),
            },
            None,
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    assert!(matches!(
        missing_apply,
        GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::AdoptionConflict,
            ..
        }
    ));

    // Duplicate identity value
    let duplicate = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            group_selector.clone(),
            AdoptionPropertySource::Attribute {
                name: "dupTag".to_owned(),
            },
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(
        duplicate
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::DuplicateIdentity)
    );

    // Empty/whitespace identity value
    let empty = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            group_selector.clone(),
            AdoptionPropertySource::Attribute {
                name: "emptyTag".to_owned(),
            },
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(
        empty
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::EmptyOrInvalidIdentityValue)
    );

    // Unsupported scalar type (float)
    let bad_type = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            group_selector.clone(),
            AdoptionPropertySource::Attribute {
                name: "floatTag".to_owned(),
            },
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(
        bad_type
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::InvalidIdentityValueType)
    );

    // Namespace collision on Item_A
    let collision = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            group_selector,
            AdoptionPropertySource::Attribute {
                name: "validTag".to_owned(),
            },
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(
        collision
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::NamespaceConflict)
    );

    // Invalid selector fails with AdoptionSelectorInvalid
    let invalid_sel = vec![AdoptionPatternSelector {
        subtree_root: "World/Group".to_owned(),
        prim_pattern: "World/Group/*".to_owned(),
        prim_type_filter: None,
    }];
    let bad_selector = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            invalid_sel.clone(),
            AdoptionPropertySource::Attribute {
                name: "validTag".to_owned(),
            },
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        bad_selector.status,
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::AdoptionSelectorInvalid,
            ..
        }
    ));
    assert!(
        bad_selector
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::InvalidSelector)
    );

    // PrimName surfaces elevated stability warning, and unacknowledged apply fails closed
    let item_b_selector = vec![AdoptionPatternSelector {
        subtree_root: "/World/Group".to_owned(),
        prim_pattern: "/World/Group/Item_B".to_owned(),
        prim_type_filter: None,
    }];
    let prim_name_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            item_b_selector.clone(),
            AdoptionPropertySource::PrimName,
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        prim_name_preview.status,
        GenericAdoptionPreviewStatus::Ready {
            to_enrich_count: 1,
            ..
        }
    ));
    assert!(
        prim_name_preview.stability_warnings.len() >= 2,
        "PrimName must include elevated stability warning: {:?}",
        prim_name_preview.stability_warnings
    );
    assert!(
        prim_name_preview
            .stability_warnings
            .iter()
            .any(|warning| warning.to_ascii_lowercase().contains("prim name"))
    );

    let unacknowledged = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            prim_name_preview.binding,
            item_b_selector,
            AdoptionPropertySource::PrimName,
            None,
            AdoptionTargetRole::Instance,
            false,
        ))
        .unwrap();
    assert!(matches!(
        unacknowledged,
        GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::InvalidSelection,
            ..
        }
    ));

    // Zero writes throughout all failed/blocked attempts
    assert_eq!(fs::read(&canonical_file).unwrap(), bytes_before);
}

#[test]
fn stale_preview_and_live_edits_block_apply_with_zero_writes() {
    let dir = tempdir().unwrap();
    let parent = dir.path().join("projects");
    fs::create_dir(&parent).unwrap();

    let live_state = Arc::new(Mutex::new((false, 5_u64)));
    let mut bootstrap = ProjectApplicationService::open(dir.path().join("workspace.json")).unwrap();
    let project = bootstrap.create_project(&parent, "Project").unwrap();
    let root = project_root(dir.path());
    let scene_id = match project.root {
        ProjectRoot::Scene(id) => id,
        _ => SceneId::new_v4(),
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

    let source = dir.path().join("plant_live.usda");
    write_file(&source, plant_two_subtrees_usda());
    let model_id = import_model(&mut service, project.id, &source);
    let canonical_file = canonical_usda_path(&root, model_id);

    let selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/Pumps".to_owned(),
        prim_pattern: "/World/Pumps/*".to_owned(),
        prim_type_filter: None,
    }];
    let id_prop = AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    };

    // Case 1: working-tree .usda drift invalidates binding
    let preview_1 = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        preview_1.status,
        GenericAdoptionPreviewStatus::Ready { .. }
    ));

    let mut mutated_text = fs::read_to_string(&canonical_file).unwrap();
    mutated_text.push_str("\n# trailing user edit\n");
    fs::write(&canonical_file, &mutated_text).unwrap();

    let stale_closure = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            preview_1.binding,
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    assert!(matches!(
        stale_closure,
        GenericAdoptionApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(&canonical_file).unwrap(), mutated_text);

    // Case 2: manifest drift invalidates binding
    let preview_2 = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        preview_2.status,
        GenericAdoptionPreviewStatus::Ready { .. }
    ));
    service
        .create_scene(project.id, ProjectWriteTarget::Project(project.id), "Extra")
        .unwrap();

    let stale_manifest = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            preview_2.binding,
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    assert!(matches!(
        stale_manifest,
        GenericAdoptionApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(&canonical_file).unwrap(), mutated_text);

    // Case 3: unsaved live edits block preview & apply with DirtyWorkingTree
    let preview_3 = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    *live_state.lock().unwrap() = (true, 6);

    let dirty_inspection = service
        .inspect_generic_adoption(inspect_req(project.id, model_id))
        .unwrap();
    assert!(dirty_inspection.diagnostics.iter().any(|d| {
        d.code == "unsaved_live_edits" && d.severity == AdoptionDiagnosticSeverity::Warning
    }));

    let dirty_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        dirty_preview.status,
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            ..
        }
    ));
    assert!(
        dirty_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::UnsavedLiveEdits)
    );

    let dirty_apply = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            preview_3.binding.clone(),
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    assert!(matches!(
        dirty_apply,
        GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::DirtyWorkingTree,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(&canonical_file).unwrap(), mutated_text);

    // Case 4: clean live revision bump still invalidates old preview binding
    *live_state.lock().unwrap() = (false, 7);
    let stale_live_rev = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            preview_3.binding,
            selectors,
            id_prop,
            None,
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    assert!(matches!(
        stale_live_rev,
        GenericAdoptionApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));
    assert_eq!(fs::read_to_string(&canonical_file).unwrap(), mutated_text);
}

#[test]
fn idempotent_repeat_apply_performs_zero_disk_writes() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source = dir.path().join("plant_idem.usda");
    write_file(&source, plant_two_subtrees_usda());
    let model_id = import_model(&mut service, project.id, &source);
    let canonical_file = canonical_usda_path(&root, model_id);

    let selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/Pumps".to_owned(),
        prim_pattern: "/World/Pumps/*".to_owned(),
        prim_type_filter: None,
    }];
    let id_prop = AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    };
    let name_prop = Some(AdoptionPropertySource::Attribute {
        name: "displayName".to_owned(),
    });

    // First apply enriches 2 prims
    let preview_1 = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            name_prop.clone(),
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    let apply_1 = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            preview_1.binding,
            selectors.clone(),
            id_prop.clone(),
            name_prop.clone(),
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    assert!(matches!(
        apply_1,
        GenericAdoptionApplyOutcome::Completed {
            enriched_count: 2,
            already_adopted_count: 0,
            ..
        }
    ));

    let bytes_after_first = fs::read(&canonical_file).unwrap();
    let modified_after_first = fs::metadata(&canonical_file).unwrap().modified().unwrap();
    let model_cache_target = ProjectCacheTarget::Model {
        id: model_id.to_string(),
    };
    let cache_gen_after_first = PendingIntentStore::new(&root)
        .generation_floor(&model_cache_target)
        .unwrap();

    // Repeat preview sees all 2 prims as AlreadyAdopted
    let preview_2 = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            name_prop.clone(),
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        preview_2.status,
        GenericAdoptionPreviewStatus::Ready {
            to_enrich_count: 0,
            already_adopted_count: 2,
            ..
        }
    ));
    assert!(
        preview_2
            .matched_prims
            .iter()
            .all(|prim| prim.status == AdoptionPrimWriteStatus::AlreadyAdopted)
    );

    // Repeat apply performs zero writes and leaves bytes, mtime, and cache generation untouched
    let apply_2 = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            preview_2.binding,
            selectors,
            id_prop,
            name_prop,
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    match apply_2 {
        GenericAdoptionApplyOutcome::Completed {
            enriched_count,
            already_adopted_count,
            changed_paths,
            ..
        } => {
            assert_eq!(enriched_count, 0);
            assert_eq!(already_adopted_count, 2);
            assert!(changed_paths.is_empty());
        }
        other => panic!("expected idempotent Completed outcome, got {other:?}"),
    }

    assert_eq!(fs::read(&canonical_file).unwrap(), bytes_after_first);
    assert_eq!(
        fs::metadata(&canonical_file).unwrap().modified().unwrap(),
        modified_after_first
    );
    assert_eq!(
        PendingIntentStore::new(&root)
            .generation_floor(&model_cache_target)
            .unwrap(),
        cache_gen_after_first
    );
}

#[test]
fn read_only_permission_denial_blocks_preview_and_apply_with_zero_writes() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source = dir.path().join("plant_ro.usda");
    write_file(&source, plant_two_subtrees_usda());
    let model_id = import_model(&mut service, project.id, &source);
    let canonical_file = canonical_usda_path(&root, model_id);
    let bytes_before = fs::read(&canonical_file).unwrap();

    let selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/Pumps".to_owned(),
        prim_pattern: "/World/Pumps/*".to_owned(),
        prim_type_filter: None,
    }];
    let id_prop = AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    };

    // Capture a binding while writable so we also verify apply rejects it after chmod read-only
    let writable_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        writable_preview.status,
        GenericAdoptionPreviewStatus::Ready { .. }
    ));

    // Mark canonical .usda read-only with RAII restoration for deterministic Windows cleanup
    let _guard = RestoreWritableGuard {
        paths: vec![canonical_file.clone()],
    };
    let mut perms = fs::metadata(&canonical_file).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&canonical_file, perms).unwrap();

    let inspection = service
        .inspect_generic_adoption(inspect_req(project.id, model_id))
        .expect("read-only inspection should succeed");
    assert!(!inspection.writable_permission);
    assert!(inspection.read_only_reason.is_some());
    assert!(
        inspection
            .diagnostics
            .iter()
            .any(|d| d.code == "read_only_permission")
    );

    let ro_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .expect("read-only preview should succeed with Blocked status");
    assert!(matches!(
        ro_preview.status,
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::ReadOnlyPermissionDenied,
            ..
        }
    ));
    assert!(
        ro_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::PermissionDenied)
    );
    // Matched prims are still shown so the user sees what would be affected
    assert_eq!(ro_preview.matched_prims.len(), 2);

    // Apply fails closed both with the read-only preview binding and the earlier writable binding
    for binding in [ro_preview.binding, writable_preview.binding] {
        let outcome = service
            .apply_generic_adoption(apply_req(
                project.id,
                model_id,
                binding,
                selectors.clone(),
                id_prop.clone(),
                None,
                AdoptionTargetRole::Instance,
                true,
            ))
            .unwrap();
        assert!(matches!(
            outcome,
            GenericAdoptionApplyOutcome::Blocked {
                code: ProjectWriteErrorCode::ReadOnlyPermissionDenied,
                ..
            }
        ));
    }
    assert_eq!(fs::read(&canonical_file).unwrap(), bytes_before);
}

#[test]
fn referenced_external_layer_prototype_and_proxy_fail_closed_and_scene_adoption_unaffected() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    // Create an external .usda file strictly outside the Model's canonical import directory
    let external_dir = dir.path().join("external_library");
    let external_file = external_dir.join("shared_equip.usda");
    write_file(
        &external_file,
        r#"#usda 1.0
(
    defaultPrim = "ExternalEquip"
)

def Xform "ExternalEquip"
{
    def Xform "ExtPump"
    {
        custom string equipmentTag = "EXT-01"
    }
}
"#,
    );
    let external_bytes_before = fs::read(&external_file).unwrap();

    // Import an initial valid .usda model, then author an external reference, prototype, proxy, and over spec
    let source = dir.path().join("base_model.usda");
    write_file(
        &source,
        r#"#usda 1.0
(
    defaultPrim = "World"
)
def Xform "World" {}
"#,
    );
    let model_id = import_model(&mut service, project.id, &source);
    let canonical_file = canonical_usda_path(&root, model_id);
    let external_posix = external_file.to_string_lossy().replace('\\', "/");
    let authored = format!(
        r#"#usda 1.0
(
    defaultPrim = "World"
)

class Xform "PumpPrototype"
{{
    custom string equipmentTag = "PROTO-01"

    def Xform "InnerPart"
    {{
        custom string equipmentTag = "INNER-01"
    }}
}}

def Xform "World"
{{
    def Xform "ReferencedHost" (
        prepend references = @{external_posix}@</ExternalEquip>
    )
    {{
    }}

    def Xform "InstancedPump" (
        instanceable = true
        prepend inherits = </PumpPrototype>
    )
    {{
        custom string equipmentTag = "INST-01"
    }}

    over "GhostSpec"
    {{
        custom string equipmentTag = "GHOST-01"
    }}
}}
"#
    );
    fs::write(&canonical_file, &authored).unwrap();
    let canonical_bytes_before = fs::read(&canonical_file).unwrap();

    let id_prop = AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    };

    // 1. Externally referenced prim fails closed with ReadOnlyOrNonOwnedLayer
    let ext_selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/ReferencedHost".to_owned(),
        prim_pattern: "/World/ReferencedHost/*".to_owned(),
        prim_type_filter: None,
    }];
    let ext_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            ext_selectors.clone(),
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(matches!(
        ext_preview.status,
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::AdoptionConflict,
            ..
        }
    ));
    assert!(
        ext_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::ReadOnlyOrNonOwnedLayer),
        "expected ReadOnlyOrNonOwnedLayer conflict, got: {:?}",
        ext_preview.conflicts
    );
    let ext_apply = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            ext_preview.binding,
            ext_selectors,
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    assert!(matches!(
        ext_apply,
        GenericAdoptionApplyOutcome::Blocked {
            code: ProjectWriteErrorCode::AdoptionConflict,
            ..
        }
    ));

    // 2. Class prototype & instance proxy prims fail closed with PrototypeOrProxyPrim
    let proto_selectors = vec![AdoptionPatternSelector {
        subtree_root: "/".to_owned(),
        prim_pattern: "/PumpPrototype".to_owned(),
        prim_type_filter: None,
    }];
    let proto_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            proto_selectors,
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(
        proto_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::PrototypeOrProxyPrim),
        "expected PrototypeOrProxyPrim conflict for class, got: {:?}",
        proto_preview.conflicts
    );

    let proxy_selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/InstancedPump".to_owned(),
        prim_pattern: "/World/InstancedPump/*".to_owned(),
        prim_type_filter: None,
    }];
    let proxy_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            proxy_selectors,
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(
        proxy_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::PrototypeOrProxyPrim),
        "expected PrototypeOrProxyPrim conflict for instance proxy, got: {:?}",
        proxy_preview.conflicts
    );

    // 3. Non-def `over` prim fails closed with NonDefPrimSpec
    let over_selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World".to_owned(),
        prim_pattern: "/World/GhostSpec".to_owned(),
        prim_type_filter: None,
    }];
    let over_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            over_selectors,
            id_prop,
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    assert!(
        over_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::NonDefPrimSpec),
        "expected NonDefPrimSpec conflict for over prim, got: {:?}",
        over_preview.conflicts
    );

    // Neither canonical model nor external referenced file was modified
    assert_eq!(fs::read(&canonical_file).unwrap(), canonical_bytes_before);
    assert_eq!(fs::read(&external_file).unwrap(), external_bytes_before);

    // 4. Existing Project Scene adoption remains completely unaffected
    let scene_source = dir.path().join("scene_assembly.usda");
    write_file(
        &scene_source,
        r#"#usda 1.0
(
    defaultPrim = "Assembly"
)
def Xform "Assembly" (kind = "assembly") {}
"#,
    );
    let scene_inspection = inspect_composition(&scene_source).unwrap();
    let adopted_scene = service
        .adopt_scene(
            project.id,
            ProjectWriteTarget::Project(project.id),
            &scene_source,
            &scene_inspection,
            "Assembly".to_owned(),
            "adopt-scene-op".to_owned(),
            1,
            PlacementSpec::Default,
        )
        .expect("existing Project Scene adoption must remain unaffected");
    assert!(adopted_scene.placement_id.is_some());
    assert!(
        root.join("imports/scenes")
            .join(adopted_scene.scene_id.to_string())
            .is_dir()
    );
}

#[test]
fn non_usda_closure_protocol_mismatch_and_tampered_request_fail_closed() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source = dir.path().join("plant_guard.usda");
    write_file(&source, plant_two_subtrees_usda());
    let model_id = import_model(&mut service, project.id, &source);
    let canonical_file = canonical_usda_path(&root, model_id);
    let bytes_before = fs::read(&canonical_file).unwrap();

    // 1. Unsupported protocol version fails closed across inspect, preview, and apply
    let bad_inspect = service.inspect_generic_adoption(GenericAdoptionInspectRequest {
        protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION + 1,
        project_id: project.id,
        model_id,
    });
    assert!(matches!(
        bad_inspect,
        Err(ProjectWriteError::UnsupportedProtocolVersion { .. })
    ));

    // 2. Tampered selector between preview and apply fails closed with StalePreview (zero writes)
    let pump_selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/Pumps".to_owned(),
        prim_pattern: "/World/Pumps/*".to_owned(),
        prim_type_filter: None,
    }];
    let valve_selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/Valves".to_owned(),
        prim_pattern: "/World/Valves/*".to_owned(),
        prim_type_filter: None,
    }];
    let id_prop = AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    };
    let preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            pump_selectors,
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
        ))
        .unwrap();
    let tampered = service
        .apply_generic_adoption(apply_req(
            project.id,
            model_id,
            preview.binding,
            valve_selectors,
            id_prop.clone(),
            None,
            AdoptionTargetRole::Instance,
            true,
        ))
        .unwrap();
    assert!(matches!(
        tampered,
        GenericAdoptionApplyOutcome::StalePreview {
            code: ProjectWriteErrorCode::StaleApproval,
            ..
        }
    ));
    assert_eq!(fs::read(&canonical_file).unwrap(), bytes_before);

    // 3. Packaged .usdz / non-USDA closure reports read-only cleanly without crashing
    let ours_dir = ProjectStorageLayout::new(&root).canonical_model_import_dir(model_id);
    fs::remove_file(&canonical_file).unwrap();
    fs::write(ours_dir.join("package.usdz"), b"PK\x03\x04placeholder").unwrap();

    let non_usda_inspection = service
        .inspect_generic_adoption(inspect_req(project.id, model_id))
        .expect("non-USDA inspection should return structured read-only inspection");
    assert!(!non_usda_inspection.writable_permission);
    assert!(non_usda_inspection.read_only_reason.is_some());
    assert!(non_usda_inspection.proposals.is_empty());
    assert!(
        non_usda_inspection
            .diagnostics
            .iter()
            .any(|d| d.code == "read_only_non_usda_closure")
    );

    let non_usda_preview = service
        .preview_generic_adoption(preview_req(
            project.id,
            model_id,
            vec![AdoptionPatternSelector {
                subtree_root: "/World".to_owned(),
                prim_pattern: "/World/*".to_owned(),
                prim_type_filter: None,
            }],
            id_prop,
            None,
            AdoptionTargetRole::Instance,
        ))
        .expect("non-USDA preview should return Blocked(ReadOnlyPermissionDenied)");
    assert!(matches!(
        non_usda_preview.status,
        GenericAdoptionPreviewStatus::Blocked {
            code: ProjectWriteErrorCode::ReadOnlyPermissionDenied,
            ..
        }
    ));
    assert!(
        non_usda_preview
            .conflicts
            .iter()
            .any(|c| c.kind == AdoptionConflictKind::PermissionDenied)
    );
}

#[test]
fn type_id_property_persists_verified_metadata_and_fails_closed_on_namespace_drift() {
    let dir = tempdir().unwrap();
    let (mut service, project) = service_with_project(dir.path());
    let root = project_root(dir.path());

    let source = dir.path().join("plant_typed.usda");
    write_file(
        &source,
        r#"#usda 1.0
(
    defaultPrim = "World"
    metersPerUnit = 1
    upAxis = "Z"
)

def Xform "World"
{
    def Xform "Pumps"
    {
        def Xform "Pump_01"
        {
            custom string equipmentTag = "P-101"
            custom string displayName = "Feed Pump A"
            custom string pumpFamily = "CENTRIFUGAL-A"
            custom string altFamily = "OTHER-A"

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]
            }
        }

        def Xform "Pump_02"
        {
            custom string equipmentTag = "P-102"
            custom string displayName = "Discharge Pump B"
            custom string pumpFamily = "CENTRIFUGAL-B"
            custom string altFamily = "OTHER-B"

            def Mesh "Body"
            {
                int[] faceVertexCounts = [3]
                int[] faceVertexIndices = [0, 1, 2]
                point3f[] points = [(2, 0, 0), (3, 0, 0), (2, 1, 0)]
            }
        }
    }
}
"#,
    );
    let model_id = import_model(&mut service, project.id, &source);
    let canonical_file = canonical_usda_path(&root, model_id);
    let spec_count_before = Layer::open(canonical_file.to_str().unwrap())
        .unwrap()
        .data()
        .spec_paths()
        .len();

    let selectors = vec![AdoptionPatternSelector {
        subtree_root: "/World/Pumps".to_owned(),
        prim_pattern: "/World/Pumps/*".to_owned(),
        prim_type_filter: Some("Xform".to_owned()),
    }];
    let id_prop = AdoptionPropertySource::Attribute {
        name: "equipmentTag".to_owned(),
    };
    let name_prop = Some(AdoptionPropertySource::Attribute {
        name: "displayName".to_owned(),
    });
    let type_prop = Some(AdoptionPropertySource::Attribute {
        name: "pumpFamily".to_owned(),
    });

    let preview = service
        .preview_generic_adoption(GenericAdoptionPreviewRequest {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
            selectors: selectors.clone(),
            identity_property: id_prop.clone(),
            display_name_property: name_prop.clone(),
            role: AdoptionTargetRole::Instance,
            type_id_property: type_prop.clone(),
        })
        .expect("preview with type_id_property should succeed");

    assert!(matches!(
        preview.status,
        GenericAdoptionPreviewStatus::Ready {
            to_enrich_count: 2,
            already_adopted_count: 0,
            ..
        }
    ));
    assert!(
        preview
            .matched_prims
            .iter()
            .all(|prim| prim.type_id.is_some())
    );

    let outcome = service
        .apply_generic_adoption(GenericAdoptionApplyRequest {
            protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
            project_id: project.id,
            model_id,
            binding: preview.binding,
            selectors: selectors.clone(),
            identity_property: id_prop.clone(),
            display_name_property: name_prop.clone(),
            role: AdoptionTargetRole::Instance,
            type_id_property: type_prop,
            user_acknowledged_stability_warning: true,
        })
        .expect("apply with type_id_property should succeed");
    assert!(matches!(
        outcome,
        GenericAdoptionApplyOutcome::Completed {
            enriched_count: 2,
            already_adopted_count: 0,
            ..
        }
    ));

    // Verify customData.nemeton.type_id persisted on disk and zero synthetic prims authored
    let pump_01_nemeton =
        read_nemeton_custom_data(&canonical_file, "/World/Pumps/Pump_01").unwrap();
    let pump_02_nemeton =
        read_nemeton_custom_data(&canonical_file, "/World/Pumps/Pump_02").unwrap();
    assert_eq!(
        pump_01_nemeton.get("type_id"),
        Some(&Value::String("CENTRIFUGAL-A".to_owned()))
    );
    assert_eq!(
        pump_02_nemeton.get("type_id"),
        Some(&Value::String("CENTRIFUGAL-B".to_owned()))
    );
    let spec_count_after = Layer::open(canonical_file.to_str().unwrap())
        .unwrap()
        .data()
        .spec_paths()
        .len();
    assert_eq!(
        spec_count_after, spec_count_before,
        "type_id metadata attribution must not synthesize any USD type prims"
    );

    // Verify derived semantic extraction populates engineering_types via VerifiedInstanceMetadata
    let ours_dir = ProjectStorageLayout::new(&root).canonical_model_import_dir(model_id);
    let closure_fp = closure_directory_fingerprint(&ours_dir).unwrap();
    let stage = Stage::open(canonical_file.to_str().unwrap()).unwrap();
    let scope = SourceDocumentScope::try_new(format!("model:{model_id}")).unwrap();
    let derived = extract_derived_index(
        &stage,
        &DerivedExtractionInput {
            source_scope: scope.clone(),
            source_proof_hash: HashDigest::from_hex(&closure_fp).unwrap(),
            revision_id: "after-typed-adoption".to_owned(),
            is_dirty_working: true,
            profile: None,
            prior_profile_hash: None,
            logical_root_dir: Some(ours_dir),
            layer_source_scopes: BTreeMap::new(),
            placement_prefix: Vec::new(),
            scene_member_paths: Vec::new(),
            runtime_occurrence_bindings: BTreeMap::new(),
        },
        &SemanticConfig::default(),
    )
    .expect("derived extraction should succeed");
    assert!(!derived.has_identity_collisions());
    assert_eq!(derived.engineering_types.len(), 2);

    let type_a = EngineeringEntityKey::try_new(
        scope.clone(),
        "generic_adoption",
        EngineeringRole::Type,
        "CENTRIFUGAL-A",
    )
    .unwrap();
    let type_b = EngineeringEntityKey::try_new(
        scope.clone(),
        "generic_adoption",
        EngineeringRole::Type,
        "CENTRIFUGAL-B",
    )
    .unwrap();
    let expected_attr = TypeAttributionStatus::VerifiedInstanceMetadata {
        attribute: "customData.nemeton.type_id".to_owned(),
    };
    assert_eq!(
        derived.engineering_types.get(&type_a).unwrap().attribution,
        expected_attr
    );
    assert_eq!(
        derived.engineering_types.get(&type_b).unwrap().attribution,
        expected_attr
    );

    let pump_a = EngineeringEntityKey::try_new(
        scope,
        "generic_adoption",
        EngineeringRole::Instance,
        "P-101",
    )
    .unwrap();
    let pump_a_record = derived.engineering_entities.get(&pump_a).unwrap();
    assert_eq!(pump_a_record.type_key.as_ref(), Some(&type_a));
    assert_eq!(pump_a_record.type_attribution, expected_attr);

    // Re-previewing with a different or omitted type_id_property must fail closed with NamespaceConflict
    let bytes_after_apply = fs::read(&canonical_file).unwrap();
    for changed_type_prop in [
        Some(AdoptionPropertySource::Attribute {
            name: "altFamily".to_owned(),
        }),
        None,
    ] {
        let drift_preview = service
            .preview_generic_adoption(GenericAdoptionPreviewRequest {
                protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
                project_id: project.id,
                model_id,
                selectors: selectors.clone(),
                identity_property: id_prop.clone(),
                display_name_property: name_prop.clone(),
                role: AdoptionTargetRole::Instance,
                type_id_property: changed_type_prop.clone(),
            })
            .expect("drift preview should return Blocked");
        assert!(matches!(
            drift_preview.status,
            GenericAdoptionPreviewStatus::Blocked {
                code: ProjectWriteErrorCode::AdoptionConflict,
                ..
            }
        ));
        assert!(
            drift_preview
                .conflicts
                .iter()
                .any(|c| c.kind == AdoptionConflictKind::NamespaceConflict),
            "expected NamespaceConflict when type_id_property changes on already-adopted prims, got {:?}",
            drift_preview.conflicts
        );
        let drift_apply = service
            .apply_generic_adoption(GenericAdoptionApplyRequest {
                protocol_version: PROJECT_GENERIC_ADOPTION_PROTOCOL_VERSION,
                project_id: project.id,
                model_id,
                binding: drift_preview.binding,
                selectors: selectors.clone(),
                identity_property: id_prop.clone(),
                display_name_property: name_prop.clone(),
                role: AdoptionTargetRole::Instance,
                type_id_property: changed_type_prop,
                user_acknowledged_stability_warning: true,
            })
            .unwrap();
        assert!(matches!(
            drift_apply,
            GenericAdoptionApplyOutcome::Blocked {
                code: ProjectWriteErrorCode::AdoptionConflict,
                ..
            }
        ));
    }
    assert_eq!(fs::read(&canonical_file).unwrap(), bytes_after_apply);
}
