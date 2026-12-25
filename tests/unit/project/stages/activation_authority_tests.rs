use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result};
use bevy::app::App;
use openusd::ar::SharedBuffer;
use openusd::usd::Stage;
use project_protocol::{
    ProjectActivationCommand, ProjectCommitRequest, ProjectCommitTarget, ProjectStageTarget,
    ProjectWriteTarget,
};
use tempfile::TempDir;
use usd_bevy::LiveStage;
use usd_bevy::live::{BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID, PreparedDocumentSource};
use usd_git::{GitRepository, Repository, RevisionId};
use usd_model::{EntityKey, EntitySnapshot, HashDigest, SnapshotSource};
use usd_project::{ProjectId, SceneId};
use usd_semantic::{SemanticConfig, SemanticExtractor};
use viewport_protocol::{EditorOperation, ViewportCommand, ViewportEvent};

use super::*;
use crate::api::{ViewportCommandInbox, ViewportEventOutbox};
use crate::cache::SceneCacheStore;
use crate::cache::contract::{SceneCacheDescriptorV3, SceneCacheState};
use crate::cache::layer_mirror::LayerMirrorStore;
use crate::cache::layer_mirror::policy::fixtures::eligible_all_layers_qualification;
use crate::cache::warming::ProjectCacheWarmQueue;
use crate::project::storage::ProjectStorageLayout;
use crate::viewport::stage::{SceneCacheOwnershipContext, StageHandle};

fn command(generation: u64) -> ProjectActivationCommand {
    ProjectActivationCommand::new(
        format!("authority-{generation}"),
        generation,
        ProjectId::new_v4(),
        ProjectStageTarget::Scene(SceneId::new_v4()),
    )
}

#[test]
fn stale_completion_cannot_replace_latest_active_identity() {
    let mut authority = ProjectActivationAuthority::default();
    let first = command(1);
    let second = command(2);

    assert!(authority.observe_request("session", &first));
    assert!(authority.commit("session", &first));
    assert!(authority.observe_request("session", &second));
    assert!(!authority.commit("session", &first));
    assert!(authority.commit("session", &second));
    assert_eq!(
        authority.active(),
        Some(&ActiveProjectStage {
            project_id: second.project_id,
            target: second.target,
            generation: 2,
        })
    );
}

#[test]
fn stage_send_probe_keeps_activation_on_safe_two_phase_boundary() {
    assert_eq!(
        OPENUSD_STAGE_SEND_PROBE,
        StageSendProbeOutcome::NotSend,
        "OpenUSD Stage must not cross the worker-thread boundary"
    );
}

struct ManagedSceneFixture {
    _tempdir: TempDir,
    service: ProjectApplicationService,
    project_id: ProjectId,
    project_root: PathBuf,
    scene_id: SceneId,
    scene_path: PathBuf,
}

impl ManagedSceneFixture {
    fn create(name: &str, initial_mesh: &str) -> Result<Self> {
        let directory = tempfile::tempdir().context("create temporary workspace")?;
        let parent = directory.path().join("projects");
        fs::create_dir(&parent).context("create projects directory")?;
        let mut service = ProjectApplicationService::open_with_cache_warm(
            directory.path().join("workspace.json"),
            ProjectCacheWarmQueue::new(eligible_all_layers_qualification()),
        )
        .map_err(|error| anyhow::anyhow!("open project service: {error:?}"))?;
        let project = service
            .create_project(&parent, name)
            .map_err(|error| anyhow::anyhow!("create project: {error:?}"))?;
        let scene = service
            .create_scene(
                project.id,
                ProjectWriteTarget::Project(project.id),
                "PrimaryScene",
            )
            .map_err(|error| anyhow::anyhow!("create scene: {error:?}"))?;
        let project_root = parent.join(name);
        let scene_path = scene_path(&project_root, scene.scene_id);
        let mut fixture = Self {
            _tempdir: directory,
            service,
            project_id: project.id,
            project_root,
            scene_id: scene.scene_id,
            scene_path,
        };
        assert!(fixture.service.wait_for_cache_idle(&fixture.project_root));
        fixture.write_scene_mesh(initial_mesh)?;
        fixture.commit_project("Initial scene baseline")?;
        fixture.warm_scene_cache_sync()?;
        Ok(fixture)
    }

    fn write_scene_mesh(&self, mesh_name: &str) -> Result<()> {
        let content = format!(
            "#usda 1.0\n(\n    defaultPrim = \"SceneRoot\"\n    metersPerUnit = 1\n    upAxis = \"Y\"\n)\n\ndef Xform \"SceneRoot\" (\n    customData = {{\n        int \"usdhub:schemaVersion\" = 2\n        string \"usdhub:sceneId\" = \"{scene_id}\"\n    }}\n)\n{{\n    def Mesh \"{mesh_name}\"\n    {{\n        int[] faceVertexCounts = [3]\n        int[] faceVertexIndices = [0, 1, 2]\n        point3f[] points = [(0, 0, 0), (1, 0, 0), (0, 1, 0)]\n        normal3f[] normals = [(0, 0, 1), (0, 0, 1), (0, 0, 1)]\n        uniform token subdivisionScheme = \"none\"\n    }}\n}}\n",
            scene_id = self.scene_id,
        );
        fs::write(&self.scene_path, content.as_bytes()).context("write canonical scene layer")
    }

    fn commit_project(&mut self, message: &str) -> Result<RevisionId> {
        let response = self
            .service
            .commit(ProjectCommitRequest {
                project_id: self.project_id,
                target: ProjectCommitTarget::Project,
                message: message.to_owned(),
            })
            .map_err(|error| anyhow::anyhow!("commit project: {error:?}"))?;
        assert!(self.service.wait_for_cache_idle(&self.project_root));
        Ok(RevisionId::new(response.revision.id))
    }

    fn switch_branch_and_settle(&mut self, branch: &str) -> Result<()> {
        self.service
            .switch_branch(self.project_id, branch)
            .map_err(|error| anyhow::anyhow!("switch to {branch}: {error:?}"))?;
        assert!(self.service.wait_for_cache_idle(&self.project_root));
        Ok(())
    }

    fn cache_store(&self) -> SceneCacheStore {
        SceneCacheStore::new(&self.project_root)
    }

    fn load_descriptor(&self) -> Result<SceneCacheDescriptorV3> {
        self.cache_store()
            .load_descriptor(self.scene_id)?
            .context("scene cache descriptor missing")
    }

    fn load_ready_descriptor(&self) -> Result<SceneCacheDescriptorV3> {
        let mut descriptor = self.load_descriptor()?;
        descriptor.state = SceneCacheState::Ready;
        Ok(descriptor)
    }

    fn warm_scene_cache_sync(&self) -> Result<()> {
        assert!(self.service.wait_for_cache_idle(&self.project_root));
        let config_hash = crate::cache::hydration::default_project_cache_config_hash();
        let _generation = self
            .cache_store()
            .advance_generation(self.scene_id, config_hash)?;
        let descriptor = self.load_ready_descriptor()?;
        self.publish_scene_cache(&descriptor)?
            .context("managed scene cache warm returned None")?;
        Ok(())
    }

    fn publish_scene_cache(&self, descriptor: &SceneCacheDescriptorV3) -> Result<Option<()>> {
        let published =
            crate::cache::warming::runtime::build_and_publish_managed_scene_cache_generation_with_delta(
                &self.project_root,
                descriptor,
                None,
                &eligible_all_layers_qualification(),
            )?;
        Ok(published.map(|_| ()))
    }

    fn open_scene(
        &self,
        generation: u64,
        source: Option<PreparedDocumentSource>,
    ) -> Result<LiveStage> {
        let command = ProjectActivationCommand::new(
            format!("activation-{generation}"),
            generation,
            self.project_id,
            ProjectStageTarget::Scene(self.scene_id),
        );
        let target = self
            .service
            .resolve_stage_activation(self.project_id, ProjectStageTarget::Scene(self.scene_id))
            .map_err(|error| anyhow::anyhow!("resolve stage activation: {error:?}"))?
            .context("scene activation target was unexpectedly empty")?;
        let activation = ProjectStageActivation::open_with_prepared_source(
            &command,
            target,
            source,
            &eligible_all_layers_qualification(),
        )
        .map_err(|error| anyhow::anyhow!("ProjectStageActivation open failed: {error}"))?;
        Ok(activation.into_live_stage())
    }

    fn layout(&self) -> ProjectStorageLayout {
        ProjectStorageLayout::new(&self.project_root)
    }

    fn scene_relative_path(&self) -> Result<PathBuf> {
        self.scene_path
            .strip_prefix(&self.project_root)
            .map(Path::to_path_buf)
            .context("scene path must reside inside project root")
    }

    fn head_id(&self) -> Result<RevisionId> {
        Ok(Repository::open(&self.project_root)?
            .head()?
            .context("repository HEAD missing")?
            .id()
            .clone())
    }

    fn snapshot_worktree(&self) -> Result<(Vec<u8>, Vec<u8>, RevisionId)> {
        Ok((
            fs::read(self.layout().readable_manifest_path())?,
            fs::read(&self.scene_path)?,
            self.head_id()?,
        ))
    }
}

impl Drop for ManagedSceneFixture {
    fn drop(&mut self) {
        let _ = self.service.wait_for_cache_idle(&self.project_root);
        self.service.cache_warm.shutdown_without_waiting();
    }
}

struct EditorSession {
    app: App,
    schedule: bevy::ecs::schedule::Schedule,
}

impl EditorSession {
    fn new(fixture: &ManagedSceneFixture, live: LiveStage) -> Self {
        let mut app = App::new();
        let schedule = crate::api::test_harness::cached_playback_command_schedule(&mut app);
        app.world_mut().insert_non_send(live);
        app.world_mut().insert_resource(StageHandle {
            path: fixture.scene_path.clone(),
            error: None,
        });
        app.world_mut().insert_resource(SceneCacheOwnershipContext {
            project_root: fixture.project_root.clone(),
            scene_id: fixture.scene_id,
            config_hash: crate::cache::hydration::default_project_cache_config_hash(),
        });
        Self { app, schedule }
    }

    fn is_dirty(&self) -> bool {
        crate::api::owner_document_is_dirty(self.app.world())
    }

    fn live(&self) -> &LiveStage {
        self.app
            .world()
            .get_non_send::<LiveStage>()
            .expect("live stage installed")
    }

    fn persisted_changes_empty(&self) -> bool {
        self.live().snapshot_persisted_changes().is_empty()
    }

    fn set_stage_handle_path(&mut self, path: PathBuf) {
        self.app.world_mut().resource_mut::<StageHandle>().path = path;
    }

    fn save(&mut self, cache_warm: &ProjectCacheWarmQueue) -> Result<()> {
        crate::api::save_owner_document(self.app.world_mut(), cache_warm)
    }

    fn send_and_pop(&mut self, command: ViewportCommand) -> ViewportEvent {
        let request_id = self
            .app
            .world_mut()
            .resource_mut::<ViewportCommandInbox>()
            .send(command);
        self.schedule.run(self.app.world_mut());
        let event = self
            .app
            .world_mut()
            .resource_mut::<ViewportEventOutbox>()
            .pop()
            .expect("command should publish one event");
        assert_eq!(event.request_id.as_deref(), Some(request_id.as_str()));
        event.event
    }

    fn define_prim(&mut self, prim_path: &str, type_name: &str) {
        let event = self.send_and_pop(ViewportCommand::DefinePrim {
            path: prim_path.to_owned(),
            type_name: type_name.to_owned(),
        });
        assert!(
            matches!(
                event,
                ViewportEvent::EditorCommandCompleted {
                    operation: EditorOperation::DefinePrim,
                    ..
                }
            ),
            "expected DefinePrim completion event, got {event:?}"
        );
    }

    fn assert_rejected_save(
        &mut self,
        fixture: &ManagedSceneFixture,
        command: ViewportCommand,
        generation_before: u64,
        mirrors_before: &BTreeMap<PathBuf, Vec<u8>>,
        label: &str,
    ) -> Result<()> {
        let event = self.send_and_pop(command);
        assert!(
            matches!(event, ViewportEvent::CommandRejected { .. }),
            "expected CommandRejected for {label}, got {event:?}"
        );
        assert!(self.is_dirty(), "failed {label} must retain dirty state");
        assert!(
            !self.persisted_changes_empty(),
            "failed {label} must retain pending persisted changes"
        );
        assert_eq!(
            fixture.load_descriptor()?.generation,
            generation_before,
            "failed {label} must not advance Scene cache generation"
        );
        assert_eq!(
            &snapshot_directory_tree(&fixture.layout().cache_layer_mirrors_dir())?,
            mirrors_before,
            "failed {label} must not modify mirror files"
        );
        Ok(())
    }
}

struct HistoricalFallbackCheck<'a> {
    fixture: &'a ManagedSceneFixture,
    mirror_store: &'a LayerMirrorStore,
    materialized_root: &'a Path,
    materialized_scene_path: &'a Path,
    scene_relative: &'a Path,
    v1_rev: &'a RevisionId,
    expected_entities: &'a HashMap<EntityKey, EntitySnapshot>,
    active_v2_snapshot: &'a (Vec<u8>, Vec<u8>, RevisionId),
}

impl HistoricalFallbackCheck<'_> {
    fn verify(&self, label: &str) -> Result<()> {
        let (stage, report) = self
            .mirror_store
            .open_materialized_stage(self.materialized_root, self.materialized_scene_path)?;
        assert!(
            report.matched_layers.is_empty(),
            "{label}: fallback open must admit zero binary mirrors, got {:?}",
            report.matched_layers
        );
        assert_prim_presence(
            &stage,
            &["/SceneRoot/HistoricalV1Mesh"],
            &["/SceneRoot/HistoricalV2Mesh"],
        );
        let regen_dir = tempfile::tempdir()?;
        let snapshot = crate::semantic::store::regenerate_git_snapshot(
            &self.fixture.project_root,
            self.v1_rev,
            regen_dir.path(),
            self.scene_relative,
            SemanticConfig::default(),
        )?;
        assert_eq!(
            &snapshot.entities, self.expected_entities,
            "{label}: fallback semantic snapshot must match baseline v1 canonical snapshot"
        );
        assert_eq!(
            &self.fixture.snapshot_worktree()?,
            self.active_v2_snapshot,
            "{label}: historical fallback must leave active worktree at v2 byte-identical"
        );
        Ok(())
    }
}

fn assert_prim_presence(stage: &Stage, present: &[&str], absent: &[&str]) {
    for path in present {
        assert!(
            usd_bevy::authoring::prim_exists(stage, path),
            "expected prim {path} to exist"
        );
    }
    for path in absent {
        assert!(
            !usd_bevy::authoring::prim_exists(stage, path),
            "expected prim {path} to be absent"
        );
    }
}

fn registry_contains_layer(admitted: &BTreeSet<PathBuf>, canonical_layer: &Path) -> bool {
    admitted.iter().any(|path| {
        fs::canonicalize(path)
            .ok()
            .as_deref()
            .is_some_and(|resolved| resolved == canonical_layer)
            || path.as_path() == canonical_layer
    })
}

fn assert_scene_mirror_admitted(
    live: &LiveStage,
    canonical_scene: &Path,
    label: &str,
) -> Result<()> {
    let admission = live
        .binary_backing_admission()
        .with_context(|| format!("{label} should report binary backing admission"))?;
    assert!(
        registry_contains_layer(&admission.canonical.admitted, canonical_scene),
        "{label} should admit canonical .usda mirror in canonical registry"
    );
    assert!(
        registry_contains_layer(&admission.visual.admitted, canonical_scene),
        "{label} should admit canonical .usda mirror in visual registry"
    );
    Ok(())
}

fn assert_scene_mirror_not_admitted(live: &LiveStage, canonical_scene: &Path, label: &str) {
    assert!(
        !live.binary_backing_admission().is_some_and(|admission| {
            registry_contains_layer(&admission.canonical.admitted, canonical_scene)
        }),
        "{label}"
    );
}

fn paused_warm_queue() -> ProjectCacheWarmQueue {
    let queue = ProjectCacheWarmQueue::default();
    queue.shutdown_without_waiting();
    queue
}

fn snapshot_directory_tree(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut snapshot = BTreeMap::new();
    if !root.exists() {
        return Ok(snapshot);
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if entry.file_type()?.is_dir() {
                pending.push(path);
            } else if entry.file_type()?.is_file() {
                let relative = path.strip_prefix(root)?.to_path_buf();
                snapshot.insert(relative, fs::read(&path)?);
            }
        }
    }
    Ok(snapshot)
}

fn run_git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .current_dir(repo)
        .args(args)
        .output()
        .expect("git command should execute");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("git output should be valid UTF-8")
}

fn assert_git_status_excludes_cache(project_root: &Path, scene_rel: &str) {
    let porcelain = run_git(project_root, &["status", "--porcelain"]);
    let lines: Vec<&str> = porcelain
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert!(
        lines
            .iter()
            .any(|line| line.replace('\\', "/").contains(scene_rel)),
        "git status should report canonical scene {scene_rel} modified; got: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .all(|line| !line.replace('\\', "/").contains(".usdhub/cache")),
        "git status must report zero .usdhub/cache entries; got: {lines:?}"
    );
}

fn mirror_key_for_bytes(canonical_usda_bytes: &[u8]) -> HashDigest {
    let canonical_blake3 = *blake3::hash(canonical_usda_bytes).as_bytes();
    HashDigest::new(usd_bevy::live::layer_mirror_key(
        canonical_blake3,
        BINARY_BACKING_RECIPE_ID,
        LAYER_MIRROR_CONTEXT_ID,
    ))
}

fn mirror_blob_path_for_scene_bytes(
    layout: &ProjectStorageLayout,
    canonical_usda_bytes: &[u8],
) -> Result<PathBuf> {
    let mirror_key = mirror_key_for_bytes(canonical_usda_bytes);
    let record_path = layout
        .cache_layer_mirrors_dir()
        .join(format!("{}.json", mirror_key.to_hex()));
    let record: serde_json::Value = serde_json::from_slice(
        &fs::read(&record_path)
            .with_context(|| format!("read mirror record {}", record_path.display()))?,
    )
    .context("parse layer mirror record JSON")?;
    let blob_id = record
        .get("blob_id")
        .and_then(serde_json::Value::as_str)
        .context("layer mirror record missing blob_id")?;
    anyhow::ensure!(blob_id.len() == 64, "unexpected mirror blob_id length");
    Ok(layout
        .shared_cache_objects_dir()
        .join(&blob_id[..2])
        .join(format!("{blob_id}.blob")))
}

#[test]
fn unsaved_edit_on_binary_backed_scene_leaves_gix_and_mirror_disk_unchanged() -> Result<()> {
    let fixture = ManagedSceneFixture::create("UnsavedMirrorProject", "BaselineMesh")?;
    let canonical_scene = fs::canonicalize(&fixture.scene_path)?;

    let live = fixture.open_scene(1, None)?;
    assert_scene_mirror_admitted(&live, &canonical_scene, "clean binary-backed scene open")?;

    let layout = fixture.layout();
    let mirrors_before = snapshot_directory_tree(&layout.cache_layer_mirrors_dir())?;
    let shared_before = snapshot_directory_tree(&layout.shared_cache_objects_dir())?;
    let canonical_bytes_before = fs::read(&fixture.scene_path)?;
    assert!(!mirrors_before.is_empty() && !shared_before.is_empty());

    usd_bevy::authoring::define_prim(&live.stage, "/SceneRoot/UnsavedPrim", "Xform")?;
    assert_prim_presence(&live.stage, &["/SceneRoot/UnsavedPrim"], &[]);
    assert!(!live.snapshot_persisted_changes().is_empty());
    assert!(
        !Repository::open(&fixture.project_root)?
            .working_tree_status()?
            .dirty,
        "unsaved in-memory edit must leave gix working tree clean until save"
    );
    assert_eq!(fs::read(&fixture.scene_path)?, canonical_bytes_before);
    assert_eq!(
        snapshot_directory_tree(&layout.cache_layer_mirrors_dir())?,
        mirrors_before,
        "unsaved edit must leave .usdhub/cache/layer-mirrors/ byte-identical"
    );
    assert_eq!(
        snapshot_directory_tree(&layout.shared_cache_objects_dir())?,
        shared_before,
        "unsaved edit must leave .usdhub/cache/objects/shared/ byte-identical"
    );
    Ok(())
}

#[test]
fn save_uncommitted_scene_reopens_with_owned_binary_mirror_and_clean_gix_cache_exclusion()
-> Result<()> {
    let fixture = ManagedSceneFixture::create("SaveUncommittedMirrorProject", "BaselineMesh")?;
    let canonical_scene = fs::canonicalize(&fixture.scene_path)?;
    let scene_rel = fixture
        .scene_relative_path()?
        .to_string_lossy()
        .replace('\\', "/");
    let head_before = fixture.head_id()?;

    let mut session = EditorSession::new(&fixture, fixture.open_scene(1, None)?);
    session.define_prim("/SceneRoot/SavedUncommittedPrim", "Xform");
    assert!(session.is_dirty());
    assert!(!session.persisted_changes_empty());

    let cache_warm = ProjectCacheWarmQueue::new(eligible_all_layers_qualification());
    session.save(&cache_warm)?;

    let saved_text = fs::read_to_string(&fixture.scene_path)?;
    assert!(
        saved_text.starts_with("#usda 1.0") && saved_text.contains("SavedUncommittedPrim"),
        "saved canonical scene must remain #usda 1.0 text containing the authored edit"
    );
    assert!(!session.is_dirty());
    assert!(session.persisted_changes_empty());

    let repo = Repository::open(&fixture.project_root)?;
    assert!(repo.working_tree_status()?.dirty);
    assert_eq!(fixture.head_id()?, head_before);
    assert!(!repo.has_tracked_path_prefix(".usdhub/cache")?);
    assert_git_status_excludes_cache(&fixture.project_root, &scene_rel);

    assert!(
        cache_warm.wait_for_project_idle(&fixture.project_root, Duration::from_secs(30)),
        "cache warm queue should warm saved uncommitted scene"
    );
    cache_warm.shutdown_without_waiting();

    let store = fixture.cache_store();
    let descriptor = store
        .load_descriptor(fixture.scene_id)?
        .context("warmed descriptor missing")?;
    assert!(
        matches!(
            descriptor.state,
            SceneCacheState::Partial | SceneCacheState::Ready
        ),
        "saved uncommitted scene cache should publish Partial or Ready, got {:?}",
        descriptor.state
    );
    assert!(descriptor.spatial_digest.is_some());
    assert!(descriptor.revision_identity.is_some());
    assert!(store.load_activation(fixture.scene_id)?.is_some());
    assert_git_status_excludes_cache(&fixture.project_root, &scene_rel);
    drop(session);

    let reopened = fixture.open_scene(2, None)?;
    assert_scene_mirror_admitted(
        &reopened,
        &canonical_scene,
        "dirty worktree reopen after canonical save",
    )?;
    assert_prim_presence(&reopened.stage, &["/SceneRoot/SavedUncommittedPrim"], &[]);

    let source_files: HashMap<PathBuf, SharedBuffer> = reopened
        .opened_source_files()
        .context("reopened stage missing opened source files")?
        .into_iter()
        .collect();
    assert!(
        source_files.values().all(|buffer| !buffer.is_mapping()),
        "dirty worktree open must never memory-map original project files"
    );
    let proof = reopened.opened_source_proof()?.fingerprint();
    let lookup = LayerMirrorStore::with_qualification(
        &fixture.project_root,
        eligible_all_layers_qualification(),
    )
    .lookup_binary_backing_for_source(&source_files, &proof)?;
    let layer = lookup
        .backing
        .layer(&canonical_scene)
        .context("dirty worktree mirror lookup should return admitted scene layer")?;
    assert!(
        !layer.is_mapped(),
        "dirty worktree mirror backing must use safe owned buffers"
    );
    Ok(())
}

#[test]
fn save_failure_retains_dirty_state_and_cache_unavailability_preserves_canonical_save() -> Result<()>
{
    let fixture = ManagedSceneFixture::create("SaveFailureAndFallbackProject", "BaselineMesh")?;
    let canonical_scene = fs::canonicalize(&fixture.scene_path)?;
    let generation_before = fixture.load_descriptor()?.generation;
    let mirrors_before = snapshot_directory_tree(&fixture.layout().cache_layer_mirrors_dir())?;

    let mut session = EditorSession::new(&fixture, fixture.open_scene(1, None)?);
    session.define_prim("/SceneRoot/PendingDirtyPrim", "Xform");

    // Part A: Failed SaveStageAs (unregistered managed path) and SaveStage (outside Project root)
    // emit CommandRejected while retaining dirty state, persisted changes, and cache generations.
    let invalid_inside = fixture.project_root.join("unverified-destination.usda");
    session.assert_rejected_save(
        &fixture,
        ViewportCommand::SaveStageAs {
            filename: invalid_inside.to_string_lossy().into_owned(),
        },
        generation_before,
        &mirrors_before,
        "invalid SaveStageAs destination",
    )?;

    let outside_dir = tempfile::tempdir()?;
    let escaped_target = outside_dir.path().join("escaped-scene.usda");
    fs::write(&escaped_target, b"#usda 1.0\n")?;
    session.set_stage_handle_path(escaped_target);
    session.assert_rejected_save(
        &fixture,
        ViewportCommand::SaveStage,
        generation_before,
        &mirrors_before,
        "path-escape SaveStage",
    )?;

    // Part B: Shut down the warm queue before canonical save; canonical save must still succeed
    // and reopening must fall back cleanly to canonical .usda with the saved edit intact.
    session.set_stage_handle_path(fixture.scene_path.clone());
    let stopped_queue = paused_warm_queue();
    session.save(&stopped_queue)?;

    let saved_text = fs::read_to_string(&fixture.scene_path)?;
    assert!(saved_text.starts_with("#usda 1.0") && saved_text.contains("PendingDirtyPrim"));
    assert!(!session.is_dirty());
    assert!(session.persisted_changes_empty());
    drop(session);

    let reopened = fixture.open_scene(2, None)?;
    assert_prim_presence(&reopened.stage, &["/SceneRoot/PendingDirtyPrim"], &[]);
    assert_scene_mirror_not_admitted(
        &reopened,
        &canonical_scene,
        "unwarmed saved revision should fall back to canonical .usda without stale mirror",
    );
    Ok(())
}

#[test]
fn newer_live_edit_during_cache_warm_is_not_overwritten_and_stale_worker_cannot_clobber_newer_save()
-> Result<()> {
    let fixture = ManagedSceneFixture::create("ConcurrentWarmFencingProject", "BaselineMesh")?;
    let mut session = EditorSession::new(&fixture, fixture.open_scene(1, None)?);
    let paused_queue = paused_warm_queue();

    // Save rev1 while controlling exact warm build execution.
    session.define_prim("/SceneRoot/Rev1SavedPrim", "Xform");
    session.save(&paused_queue)?;
    let rev1_descriptor = fixture.load_ready_descriptor()?;

    // Immediately make a newer unsaved edit (rev2) in LiveStage before rev1 warm finishes.
    session.define_prim("/SceneRoot/Rev2UnsavedPrim", "Xform");
    assert!(session.is_dirty());
    assert!(fixture.publish_scene_cache(&rev1_descriptor)?.is_some());

    assert_prim_presence(
        &session.live().stage,
        &["/SceneRoot/Rev1SavedPrim", "/SceneRoot/Rev2UnsavedPrim"],
        &[],
    );
    assert!(!session.persisted_changes_empty());
    assert!(session.is_dirty());
    let disk_after_rev1_warm = fs::read_to_string(&fixture.scene_path)?;
    assert!(disk_after_rev1_warm.contains("Rev1SavedPrim"));
    assert!(!disk_after_rev1_warm.contains("Rev2UnsavedPrim"));

    // Rapid save rev2 -> rev3 generation fencing: a stale rev2 worker must return Ok(None)
    // and never overwrite rev3's desired generation pointer.
    session.save(&paused_queue)?;
    let stale_rev2_descriptor = fixture.load_ready_descriptor()?;

    session.define_prim("/SceneRoot/Rev3SavedPrim", "Xform");
    session.save(&paused_queue)?;
    let desired_rev3 = fixture.load_descriptor()?;
    assert!(desired_rev3.generation > stale_rev2_descriptor.generation);

    assert!(
        fixture
            .publish_scene_cache(&stale_rev2_descriptor)?
            .is_none(),
        "stale rev2 worker must be fenced and return Ok(None)"
    );
    assert_eq!(
        fixture.cache_store().load_descriptor(fixture.scene_id)?,
        Some(desired_rev3),
        "stale rev2 worker must not overwrite rev3's desired descriptor pointer"
    );
    assert!(
        fixture
            .publish_scene_cache(&fixture.load_ready_descriptor()?)?
            .is_some()
    );
    Ok(())
}

#[test]
fn external_modification_and_branch_switch_reject_stale_mirrors_and_reuse_exact_key_only()
-> Result<()> {
    // Part A: External on-disk modification after PreparedDocumentSource capture rejects stale
    // rev1 prepared source and mirrors, opening the live external rev2 edit instead.
    {
        let fixture = ManagedSceneFixture::create("ExternalEditRejectProject", "Rev1Marker")?;
        let canonical_scene = fs::canonicalize(&fixture.scene_path)?;
        let stale_prepared = PreparedDocumentSource::capture(&fixture.scene_path)?;
        fixture.write_scene_mesh("ExternalRev2Prim")?;

        let reopened = fixture.open_scene(1, Some(stale_prepared))?;
        assert_prim_presence(
            &reopened.stage,
            &["/SceneRoot/ExternalRev2Prim"],
            &["/SceneRoot/Rev1Marker"],
        );
        assert_scene_mirror_not_admitted(
            &reopened,
            &canonical_scene,
            "stale rev1 mirror must be rejected after external disk modification",
        );
    }

    // Part B: Switching branches invalidates the previous branch's descriptor and opens the
    // target branch's exact content; switching back reuses the retained exact content-key mirror.
    {
        let mut fixture = ManagedSceneFixture::create("BranchMirrorProject", "BranchAMarker")?;
        let canonical_scene = fs::canonicalize(&fixture.scene_path)?;
        let branch_a = Repository::open(&fixture.project_root)?
            .current_branch()?
            .context("repository should have an active branch")?;
        let branch_a_bytes = fs::read(&fixture.scene_path)?;
        let branch_a_mirror_record = fixture.layout().cache_layer_mirrors_dir().join(format!(
            "{}.json",
            mirror_key_for_bytes(&branch_a_bytes).to_hex()
        ));
        let branch_a_mirror_record_bytes = fs::read(&branch_a_mirror_record)?;

        run_git(&fixture.project_root, &["branch", "branch_b"]);
        fixture.switch_branch_and_settle("branch_b")?;
        fixture.write_scene_mesh("BranchBMarker")?;
        fixture.commit_project("Author branch_b scene")?;

        fixture.switch_branch_and_settle(&branch_a)?;
        fixture.warm_scene_cache_sync()?;
        let desc_a = fixture.load_descriptor()?;

        fixture
            .service
            .switch_branch(fixture.project_id, "branch_b")
            .map_err(|error| anyhow::anyhow!("switch to branch_b: {error:?}"))?;
        let desc_after_switch_to_b = fixture.load_descriptor()?;
        assert!(desc_after_switch_to_b.generation > desc_a.generation);
        assert_ne!(
            desc_after_switch_to_b.revision_identity,
            desc_a.revision_identity
        );
        assert!(fixture.service.wait_for_cache_idle(&fixture.project_root));

        let stage_b = fixture.open_scene(2, None)?;
        assert_prim_presence(
            &stage_b.stage,
            &["/SceneRoot/BranchBMarker"],
            &["/SceneRoot/BranchAMarker"],
        );
        drop(stage_b);
        assert_eq!(
            fs::read(&branch_a_mirror_record)?,
            branch_a_mirror_record_bytes,
            "branch A's per-layer mirror record should remain retained after branch_b warm"
        );

        fixture.switch_branch_and_settle(&branch_a)?;
        assert_eq!(
            fs::read(&branch_a_mirror_record)?,
            branch_a_mirror_record_bytes,
            "returning to branch A should reuse its retained mirror record verbatim"
        );

        let prepared_a = PreparedDocumentSource::capture(&fixture.scene_path)?;
        let proof_a = prepared_a.source_fingerprint()?;
        let lookup_a = LayerMirrorStore::with_qualification(
            &fixture.project_root,
            eligible_all_layers_qualification(),
        )
        .lookup_binary_backing_for_source(prepared_a.source_files(), &proof_a)?;
        assert!(
            registry_contains_layer(&lookup_a.report.matched_layers, &canonical_scene),
            "returning to branch A should reuse its retained per-layer mirror by exact content key"
        );

        let stage_a = fixture.open_scene(3, None)?;
        assert_scene_mirror_admitted(&stage_a, &canonical_scene, "branch A reopen")?;
        assert_prim_presence(
            &stage_a.stage,
            &["/SceneRoot/BranchAMarker"],
            &["/SceneRoot/BranchBMarker"],
        );
    }
    Ok(())
}

#[test]
fn historical_materialization_uses_read_only_mirror_and_falls_back_on_deleted_or_corrupt_cache()
-> Result<()> {
    let mut fixture = ManagedSceneFixture::create("HistoricalMirrorProject", "HistoricalV1Mesh")?;
    let v1_rev = fixture.head_id()?;
    let v1_scene_bytes = fs::read(&fixture.scene_path)?;
    let v1_blob_path = mirror_blob_path_for_scene_bytes(&fixture.layout(), &v1_scene_bytes)?;
    assert!(v1_blob_path.is_file());

    // Advance active worktree to commit v2 while keeping v1's mirror retained in .usdhub/cache.
    fixture.write_scene_mesh("HistoricalV2Mesh")?;
    let _v2_rev = fixture.commit_project("Update scene to v2")?;
    fixture.warm_scene_cache_sync()?;
    assert!(
        v1_blob_path.is_file(),
        "v1 mirror shared CAS blob should remain retained while active worktree is at v2"
    );

    let active_v2_snapshot = fixture.snapshot_worktree()?;
    let scene_relative = fixture.scene_relative_path()?;
    let materialized_dir = tempfile::tempdir()?;
    let materialized = Repository::open(&fixture.project_root)?
        .materialize_revision(&v1_rev, materialized_dir.path())?;
    let materialized_scene_path = materialized.root.join(&scene_relative);
    let mirror_store = LayerMirrorStore::with_qualification(
        &fixture.project_root,
        eligible_all_layers_qualification(),
    );

    let (materialized_stage, mirrored_report) =
        mirror_store.open_materialized_stage(&materialized.root, &materialized_scene_path)?;
    assert_eq!(
        mirrored_report.matched_layers.len(),
        1,
        "historical open_materialized_stage must actually admit the retained v1 mirror"
    );
    assert_prim_presence(
        &materialized_stage,
        &["/SceneRoot/HistoricalV1Mesh"],
        &["/SceneRoot/HistoricalV2Mesh"],
    );
    let mirrored_stage_snapshot = SemanticExtractor::new(SemanticConfig::default()).extract(
        &materialized_stage,
        SnapshotSource::GitCommit {
            oid: v1_rev.to_string(),
        },
    )?;

    let regen_baseline_dir = tempfile::tempdir()?;
    let canonical_v1_snapshot = crate::semantic::store::regenerate_git_snapshot(
        &fixture.project_root,
        &v1_rev,
        regen_baseline_dir.path(),
        &scene_relative,
        SemanticConfig::default(),
    )?;
    assert_eq!(
        canonical_v1_snapshot.source,
        SnapshotSource::GitCommit {
            oid: v1_rev.to_string(),
        }
    );
    assert_eq!(
        mirrored_stage_snapshot.entities, canonical_v1_snapshot.entities,
        "mirror-backed historical stage must match canonical regenerate_git_snapshot semantics"
    );
    let snapshot_prim_paths: BTreeSet<String> = canonical_v1_snapshot
        .entities
        .values()
        .map(|entity| entity.prim_path.clone())
        .collect();
    assert!(snapshot_prim_paths.contains("/SceneRoot/HistoricalV1Mesh"));
    assert!(!snapshot_prim_paths.contains("/SceneRoot/HistoricalV2Mesh"));
    assert_eq!(
        fixture.snapshot_worktree()?,
        active_v2_snapshot,
        "historical mirror read must leave active worktree at v2 byte-identical"
    );

    let fallback_check = HistoricalFallbackCheck {
        fixture: &fixture,
        mirror_store: &mirror_store,
        materialized_root: &materialized.root,
        materialized_scene_path: &materialized_scene_path,
        scene_relative: &scene_relative,
        v1_rev: &v1_rev,
        expected_entities: &canonical_v1_snapshot.entities,
        active_v2_snapshot: &active_v2_snapshot,
    };

    // Corrupt v1's retained mirror CAS blob: both open_materialized_stage and
    // regenerate_git_snapshot must fall back cleanly to canonical .usda.
    fs::write(&v1_blob_path, b"corrupted-historical-mirror-blob")?;
    fallback_check.verify("corrupt-cache fallback")?;

    // Delete .usdhub/cache completely: both open_materialized_stage and regenerate_git_snapshot
    // must still succeed via canonical .usda fallback without mutating the active worktree.
    fs::remove_dir_all(fixture.layout().cache_dir())?;
    assert!(!fixture.layout().cache_dir().exists());
    fallback_check.verify("deleted-cache fallback")?;
    Ok(())
}
