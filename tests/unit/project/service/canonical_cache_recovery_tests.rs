//! Qualification tests for canonical publication, cache recovery, reopen stability,
//! and default-disabled CAD importer behavior.

use std::env;
use std::fs;
use std::path::Path;

use project_protocol::{
    NATIVE_USD_MODEL_EXTENSIONS, PlacementSpec, ProjectListItem, ProjectReadCommand,
    ProjectReadRequest, ProjectReadResponse, ProjectStageTarget, ProjectWriteTarget,
};
use project_support::configured_initial_branch;
use tempfile::tempdir;
use usd_git::GitRepository;
use usd_project::{
    ModelSourceKind, ModelSourceSummary, ProjectContentCounts, ProjectContentNode, ProjectId,
};

use super::{ProjectApplicationService, ProjectModelPreparationQueue};
use crate::cache::{SceneCacheState, SceneCacheStore};
use crate::project::catalog::manifest_store::ManifestStore;
use crate::project::storage::ProjectStorageLayout;

const MINIMAL_MODEL_USDA: &str = "#usda 1.0\n(\n defaultPrim = \"Assembly\"\n)\ndef Xform \"Assembly\" (kind = \"component\") {}\n";

fn read_canonical_snapshot(
    service: &ProjectApplicationService,
    project_id: ProjectId,
) -> (
    ProjectReadResponse,
    ProjectReadResponse,
    ProjectReadResponse,
) {
    let projects = service
        .execute_canonical_read(ProjectReadCommand::new(ProjectReadRequest::ListProjects))
        .result
        .expect("canonical ListProjects read must succeed");
    let tree = service
        .execute_canonical_read(ProjectReadCommand::new(ProjectReadRequest::GetProjectTree(
            project_id,
        )))
        .result
        .expect("canonical GetProjectTree read must succeed");
    let repository = service
        .execute_canonical_read(ProjectReadCommand::new(
            ProjectReadRequest::GetProjectRepositorySummary(project_id),
        ))
        .result
        .expect("canonical GetProjectRepositorySummary read must succeed");
    (projects, tree, repository)
}

fn assert_canonical_files_match(
    manifest_path: &Path,
    scene_path: &Path,
    wrapper_path: &Path,
    source_path: &Path,
    expected_manifest: &[u8],
    expected_scene: &[u8],
    expected_wrapper: &[u8],
    expected_source: &[u8],
    stage: &str,
) {
    assert_eq!(
        fs::read(manifest_path).expect("read canonical manifest bytes"),
        expected_manifest,
        "{stage} must not mutate project.json",
    );
    assert_eq!(
        fs::read(scene_path).expect("read parent scene layer bytes"),
        expected_scene,
        "{stage} must not mutate parent scene layer",
    );
    assert_eq!(
        fs::read(wrapper_path).expect("read canonical model wrapper bytes"),
        expected_wrapper,
        "{stage} must not mutate model.usda",
    );
    assert_eq!(
        fs::read(source_path).expect("read source USDA bytes"),
        expected_source,
        "{stage} must not mutate source USDA",
    );
}

fn assert_repository_unborn_and_dirty(
    project_root: &Path,
    repository_response: &ProjectReadResponse,
    stage: &str,
) {
    let repository = usd_git::Repository::open(project_root).expect("open Project repository");
    assert_eq!(
        repository
            .current_branch()
            .expect("read current branch")
            .as_deref(),
        Some(configured_initial_branch().as_str()),
        "{stage}: active branch must match configured initial branch",
    );
    assert!(
        repository.head().expect("read repository HEAD").is_none(),
        "{stage}: repository HEAD must remain unborn",
    );
    let ProjectReadResponse::RepositorySummary {
        repository: summary,
        ..
    } = repository_response
    else {
        panic!("{stage}: expected RepositorySummary response");
    };
    assert!(
        summary.dirty,
        "{stage}: unpublished changes must mark repository dirty",
    );
    assert!(
        summary.head.is_none(),
        "{stage}: repository summary HEAD must remain None",
    );
    assert!(
        summary.latest_commit.is_none(),
        "{stage}: repository summary latest_commit must remain None",
    );
}

#[test]
fn canonical_publication_cache_corruption_recovery_and_reopen_preserve_source_and_git_state() {
    let directory = tempdir().expect("create temporary workspace directory");
    let projects_dir = directory.path().join("projects");
    fs::create_dir(&projects_dir).expect("create projects directory");
    let workspace_json = directory.path().join("workspace.json");
    let mut service =
        ProjectApplicationService::open(&workspace_json).expect("open Project service");

    let created = service
        .create_project(&projects_dir, "Recovery Qualification")
        .expect("create Project");
    let project_root = projects_dir.join("Recovery Qualification");
    let scene = service
        .create_scene(
            created.id,
            ProjectWriteTarget::Project(created.id),
            "Main Scene",
        )
        .expect("create Scene");

    let repository = usd_git::Repository::open(&project_root).expect("open Project repository");
    assert_eq!(
        repository
            .current_branch()
            .expect("read current branch")
            .as_deref(),
        Some(configured_initial_branch().as_str()),
        "initial branch must match configured default branch",
    );
    assert!(
        repository.head().expect("read repository HEAD").is_none(),
        "newly created Project repository must remain unborn",
    );

    let model_source = directory.path().join("assembly.usda");
    fs::write(&model_source, MINIMAL_MODEL_USDA).expect("write source model USDA");
    let source_bytes = fs::read(&model_source).expect("snapshot source model bytes");

    let preparation = ProjectModelPreparationQueue::default();
    let prepared = preparation.prepare("recovery-model".to_owned(), 1, model_source.clone());
    assert!(
        prepared.inspection.is_ok(),
        "native USDA model preparation must succeed",
    );
    let model = service
        .publish_model(
            &preparation,
            created.id,
            ProjectWriteTarget::Scene(scene.scene_id),
            &model_source,
            "recovery-model".to_owned(),
            1,
            PlacementSpec::Default,
        )
        .expect("publish Model into Scene");
    let placement_id = model
        .placement_id
        .expect("publishing a Model into a Scene must create a placement");

    assert!(
        service.wait_for_cache_idle(&project_root),
        "cache worker must settle after initial publication",
    );

    let layout = ProjectStorageLayout::new(&project_root);
    let manifest_path = layout.canonical_manifest_path();
    let manifest = ManifestStore::read_current_canonical(&project_root)
        .expect("read canonical manifest after publication");
    let scene_entry = manifest
        .scene(scene.scene_id)
        .expect("created Scene must appear in canonical manifest");
    let scene_path = layout.readable_scene_path(manifest.raw(), scene_entry);
    let model_entry = manifest
        .models()
        .iter()
        .find(|entry| entry.id == model.model_id)
        .expect("published Model must appear in canonical manifest");
    let wrapper_path = layout.canonical_model_wrapper_path(model_entry);

    let manifest_bytes = fs::read(&manifest_path).expect("snapshot canonical manifest bytes");
    let scene_bytes = fs::read(&scene_path).expect("snapshot parent scene layer bytes");
    let wrapper_bytes = fs::read(&wrapper_path).expect("snapshot canonical model wrapper bytes");

    let expected_snapshot = read_canonical_snapshot(&service, created.id);
    let (expected_projects, expected_tree, expected_repository) = &expected_snapshot;
    let ProjectReadResponse::Projects(expected_items) = expected_projects else {
        panic!("expected Projects response");
    };
    assert_eq!(expected_items.len(), 1, "expected exactly one Project");
    assert!(
        expected_items.iter().any(|item| matches!(
            item,
            ProjectListItem::Available(project)
                if project.id == created.id && project.name == "Recovery Qualification"
        )),
        "initial ListProjects must contain the created Project",
    );
    let ProjectReadResponse::ProjectTree {
        project_id,
        nodes,
        counts,
    } = expected_tree
    else {
        panic!("expected ProjectTree response");
    };
    assert_eq!(*project_id, created.id);
    assert_eq!(
        *counts,
        ProjectContentCounts {
            scenes: 2,
            models: 1,
            scene_placements: 1,
            model_placements: 1,
        },
        "initial ProjectTree counts must include root scene, created scene, scene placement, model, and model placement",
    );
    assert_eq!(
        nodes.len(),
        5,
        "expected root Scene, child Scene, ScenePlacement, Model, and ModelPlacement nodes"
    );
    let root_scene_id = match model.project.root {
        usd_project::ProjectRoot::Scene(id) => id,
        other => panic!("expected ProjectRoot::Scene after creating a scene, got {other:?}"),
    };
    assert!(
        nodes.iter().any(|node| matches!(
            node,
            ProjectContentNode::Scene { scene_id, .. } if *scene_id == root_scene_id
        )),
        "initial ProjectTree must contain the root Scene node",
    );
    assert!(
        nodes.iter().any(|node| matches!(
            node,
            ProjectContentNode::ScenePlacement {
                target,
                parent_scene_id,
                ..
            } if *target == scene.scene_id && *parent_scene_id == root_scene_id
        )),
        "initial ProjectTree must place the created Scene under the root Scene",
    );
    assert!(
        nodes.iter().any(|node| matches!(
            node,
            ProjectContentNode::Scene { scene_id, name, link_status: None }
                if *scene_id == scene.scene_id && name == "Main Scene"
        )),
        "initial ProjectTree must contain the Main Scene node",
    );
    assert!(
        nodes.iter().any(|node| matches!(
            node,
            ProjectContentNode::Model {
                model_id,
                name,
                source: ModelSourceSummary {
                    kind: ModelSourceKind::Usd,
                    ..
                },
            } if *model_id == model.model_id && name == &model_entry.display_name
        )),
        "initial ProjectTree must contain the published USD Model node",
    );
    assert!(
        nodes.iter().any(|node| matches!(
            node,
            ProjectContentNode::ModelPlacement {
                member_id,
                target,
                parent_scene_id,
                ..
            } if *member_id == placement_id
                && *target == model.model_id
                && *parent_scene_id == scene.scene_id
        )),
        "initial ProjectTree must contain the published ModelPlacement node",
    );
    assert_repository_unborn_and_dirty(&project_root, expected_repository, "initial publication");

    let cache_store = SceneCacheStore::new(&project_root);
    let descriptor_path = layout.scene_cache_descriptor_path(scene.scene_id);
    assert!(
        descriptor_path.is_file(),
        "initial scene cache descriptor must exist after publish",
    );
    let initial_descriptor = cache_store
        .load_descriptor(scene.scene_id)
        .expect("parse initial scene cache descriptor")
        .expect("initial scene cache descriptor must be readable");
    assert_eq!(initial_descriptor.scene_id, scene.scene_id);
    assert!(initial_descriptor.generation >= 1);
    assert!(
        initial_descriptor.source_content_hash.is_some(),
        "initial scene cache descriptor must bind a source content hash",
    );
    assert_eq!(
        initial_descriptor.state,
        SceneCacheState::Partial,
        "initial scene cache descriptor must settle in Partial state after background warming",
    );

    // Delete derived cache directories and confirm deletion took effect.
    fs::remove_dir_all(project_root.join(".usdhub/cache")).expect("delete .usdhub/cache");
    let recovery_dir = project_root.join(".usdhub/recovery");
    if recovery_dir.exists() {
        fs::remove_dir_all(&recovery_dir).expect("delete .usdhub/recovery");
    }
    assert!(
        cache_store
            .load_descriptor(scene.scene_id)
            .expect("query descriptor after cache deletion")
            .is_none(),
        "scene cache descriptor must be absent immediately after cache deletion",
    );

    service.recover_workspace_caches();
    assert!(
        service.wait_for_cache_idle(&project_root),
        "cache worker must settle after cache deletion recovery",
    );
    assert!(
        cache_store
            .load_descriptor(scene.scene_id)
            .expect("query descriptor after recover_workspace_caches on missing cache root")
            .is_none(),
        "recover_workspace_caches only reconciles existing cache roots and does not fabricate one when .usdhub/cache was deleted",
    );

    // Trigger full target warming to regenerate the deleted derived cache.
    assert!(
        service.cache_warm.enqueue_project_targets(&project_root),
        "enqueue_project_targets must accept regeneration after cache deletion",
    );
    assert!(
        service.wait_for_cache_idle(&project_root),
        "cache worker must settle after cache regeneration",
    );
    let regenerated_descriptor = cache_store
        .load_descriptor(scene.scene_id)
        .expect("parse regenerated scene cache descriptor")
        .expect("scene cache descriptor must be regenerated after deletion");
    assert_eq!(regenerated_descriptor.scene_id, scene.scene_id);
    assert!(regenerated_descriptor.generation >= 1);
    assert_eq!(
        regenerated_descriptor.source_content_hash, initial_descriptor.source_content_hash,
        "regenerated descriptor must remain bound to the same scene source",
    );
    assert_eq!(
        regenerated_descriptor.state,
        SceneCacheState::Partial,
        "regenerated descriptor must return to Partial state after background warming",
    );

    assert_canonical_files_match(
        &manifest_path,
        &scene_path,
        &wrapper_path,
        &model_source,
        &manifest_bytes,
        &scene_bytes,
        &wrapper_bytes,
        &source_bytes,
        "cache deletion recovery",
    );
    let snapshot_after_delete = read_canonical_snapshot(&service, created.id);
    assert_eq!(
        snapshot_after_delete, expected_snapshot,
        "canonical DTOs after cache deletion recovery must match pre-corruption snapshot",
    );
    assert_repository_unborn_and_dirty(
        &project_root,
        &snapshot_after_delete.2,
        "cache deletion recovery",
    );
    let stage_target = service
        .resolve_stage_activation(
            created.id,
            ProjectStageTarget::ProjectRoot(model.project.root),
        )
        .expect("resolve stage activation after cache deletion recovery")
        .expect("non-empty Project must have an activation target");
    assert!(
        stage_target.path.is_file(),
        "resolved stage activation target must exist on disk",
    );

    // Corrupt the live scene cache descriptor with invalid JSON and verify repair.
    let pre_corruption_generation = regenerated_descriptor.generation;
    fs::write(&descriptor_path, b"not-json").expect("corrupt scene cache descriptor");
    assert!(
        cache_store.load_descriptor(scene.scene_id).is_err(),
        "malformed descriptor bytes must fail deserialization before recovery",
    );

    service.recover_workspace_caches();
    assert!(
        service.wait_for_cache_idle(&project_root),
        "cache worker must settle after corrupt descriptor recovery",
    );
    assert_ne!(
        fs::read(&descriptor_path).expect("read repaired descriptor bytes"),
        b"not-json",
        "recovery must replace malformed descriptor bytes",
    );
    let repaired_descriptor = cache_store
        .load_descriptor(scene.scene_id)
        .expect("parse repaired scene cache descriptor")
        .expect("repaired scene cache descriptor must exist after recovery");
    assert_eq!(repaired_descriptor.scene_id, scene.scene_id);
    assert!(
        repaired_descriptor.generation > pre_corruption_generation,
        "recovery must advance descriptor generation past the corrupted entry",
    );
    assert_eq!(
        repaired_descriptor.source_content_hash, initial_descriptor.source_content_hash,
        "repaired descriptor must remain bound to the same scene source",
    );
    assert_eq!(
        repaired_descriptor.state,
        SceneCacheState::Partial,
        "repaired descriptor must return to Partial state after background warming",
    );

    assert_canonical_files_match(
        &manifest_path,
        &scene_path,
        &wrapper_path,
        &model_source,
        &manifest_bytes,
        &scene_bytes,
        &wrapper_bytes,
        &source_bytes,
        "corrupt descriptor recovery",
    );
    let snapshot_after_corruption = read_canonical_snapshot(&service, created.id);
    assert_eq!(
        snapshot_after_corruption, expected_snapshot,
        "canonical DTOs after corrupt descriptor recovery must match pre-corruption snapshot",
    );
    assert_repository_unborn_and_dirty(
        &project_root,
        &snapshot_after_corruption.2,
        "corrupt descriptor recovery",
    );

    // Reopen a fresh service and compare directly against pre-corruption expectations.
    drop(service);
    let reopened =
        ProjectApplicationService::open(&workspace_json).expect("reopen fresh Project service");
    assert!(
        reopened.wait_for_cache_idle(&project_root),
        "cache worker must settle after reopening Project service",
    );
    let reopened_snapshot = read_canonical_snapshot(&reopened, created.id);
    assert_eq!(
        reopened_snapshot, expected_snapshot,
        "canonical DTOs after reopen must match pre-corruption snapshot",
    );
    assert_canonical_files_match(
        &manifest_path,
        &scene_path,
        &wrapper_path,
        &model_source,
        &manifest_bytes,
        &scene_bytes,
        &wrapper_bytes,
        &source_bytes,
        "service reopen",
    );
    assert_eq!(
        cache_store
            .load_descriptor(scene.scene_id)
            .expect("parse scene cache descriptor after reopen")
            .expect("scene cache descriptor must remain present after reopen"),
        repaired_descriptor,
        "repaired cache descriptor must remain valid and stable across reopen",
    );
    assert_repository_unborn_and_dirty(&project_root, &reopened_snapshot.2, "service reopen");
}

#[test]
fn default_disabled_cad_importer_keeps_native_usd_publication_functional() {
    assert!(
        env::var_os("USDHUB_IMPORTERS_CONFIG").is_none(),
        "default CAD importer check requires USDHUB_IMPORTERS_CONFIG to be unset",
    );

    let preparation = ProjectModelPreparationQueue::default();
    let capabilities = preparation.importer_capabilities();
    assert!(
        capabilities.cad_extensions.is_empty(),
        "CAD extensions must be empty when USDHUB_IMPORTERS_CONFIG is unset",
    );
    assert!(
        capabilities.cad_version.is_none(),
        "CAD version must be None when USDHUB_IMPORTERS_CONFIG is unset",
    );
    assert!(
        capabilities.cad_unavailable_reason.is_some(),
        "CAD unavailable reason must be reported when USDHUB_IMPORTERS_CONFIG is unset",
    );
    let usd_extensions: Vec<&str> = capabilities
        .usd_extensions
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(
        usd_extensions,
        NATIVE_USD_MODEL_EXTENSIONS.to_vec(),
        "native USD extensions must match protocol definition",
    );
    assert_eq!(
        usd_extensions,
        vec!["usd", "usda", "usdc", "usdz"],
        "native USD extensions must include usd, usda, usdc, and usdz",
    );

    let directory = tempdir().expect("create temporary workspace for native USD publication");
    let projects_dir = directory.path().join("projects");
    fs::create_dir(&projects_dir).expect("create projects directory");
    let workspace_json = directory.path().join("workspace.json");
    let mut service =
        ProjectApplicationService::open(&workspace_json).expect("open Project service");
    let created = service
        .create_project(&projects_dir, "Native USD Only")
        .expect("create Project");
    let project_root = projects_dir.join("Native USD Only");
    let scene = service
        .create_scene(
            created.id,
            ProjectWriteTarget::Project(created.id),
            "Assembly Scene",
        )
        .expect("create Scene");

    let model_source = directory.path().join("native_component.usda");
    fs::write(&model_source, MINIMAL_MODEL_USDA).expect("write native USDA source");
    let prepared = preparation.prepare("native-usd-check".to_owned(), 1, model_source.clone());
    assert!(
        prepared.inspection.is_ok(),
        "native USDA model preparation must succeed with default CAD configuration",
    );

    let published = service
        .publish_model(
            &preparation,
            created.id,
            ProjectWriteTarget::Scene(scene.scene_id),
            &model_source,
            "native-usd-check".to_owned(),
            1,
            PlacementSpec::Default,
        )
        .expect("native USDA model publication must succeed with default CAD configuration");
    let placement_id = published
        .placement_id
        .expect("publishing native USD model into a Scene must create a placement");
    assert!(
        service.wait_for_cache_idle(&project_root),
        "cache worker must settle after native USD publication",
    );

    let (_, tree, repository_response) = read_canonical_snapshot(&service, created.id);
    let ProjectReadResponse::ProjectTree {
        project_id,
        nodes,
        counts,
    } = tree
    else {
        panic!("expected ProjectTree response");
    };
    assert_eq!(project_id, created.id);
    assert_eq!(
        counts,
        ProjectContentCounts {
            scenes: 2,
            models: 1,
            scene_placements: 1,
            model_placements: 1,
        },
        "ProjectTree must include root scene, created scene, scene placement, published native USD model, and model placement",
    );
    assert_eq!(
        nodes.len(),
        5,
        "expected root Scene, child Scene, ScenePlacement, Model, and ModelPlacement nodes",
    );
    assert!(
        nodes.iter().any(|node| matches!(
            node,
            ProjectContentNode::Model {
                model_id,
                source: ModelSourceSummary {
                    kind: ModelSourceKind::Usd,
                    ..
                },
                ..
            } if *model_id == published.model_id
        )),
        "ProjectTree must retain the published native USD Model identity",
    );
    assert!(
        nodes.iter().any(|node| matches!(
            node,
            ProjectContentNode::ModelPlacement {
                member_id,
                target,
                parent_scene_id,
                ..
            } if *member_id == placement_id
                && *target == published.model_id
                && *parent_scene_id == scene.scene_id
        )),
        "ProjectTree must retain the published ModelPlacement in the target Scene",
    );
    assert_repository_unborn_and_dirty(
        &project_root,
        &repository_response,
        "native USD publication",
    );
}
