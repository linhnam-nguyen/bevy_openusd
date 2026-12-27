//! Runtime-owned Project commit staging and derived semantic persistence.

#[cfg(test)]
#[path = "../../../tests/unit/project/versioning/commit/runtime_lease_tests.rs"]
mod lease_tests;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use openusd::usd::{PrimPredicate, Stage};
use project_protocol::{ProjectCommitTarget, ProjectWriteError, ProjectWriteErrorCode};
use usd_model::{HashDigest, SnapshotSource, SourceDocumentScope};
use usd_project::{ProjectId, ProjectRoot, SceneId};
use usd_semantic::{
    DerivedExtractionInput, ProfileRegistry, SemanticConfig, SemanticExtractor,
    compute_derived_provenance,
};

use crate::document::runtime::authority::{ProjectRuntimeAuthority, ProjectRuntimeSnapshot};
use crate::semantic::store::{
    DerivedIndexLoadSource, DerivedStoreOpenStatus, SEMANTIC_CACHE_RELATIVE_PATH, SemanticStore,
    TursoSemanticStore, compute_portable_stage_source_proof_hash, get_or_rebuild_derived_index,
    match_stage_engineering_profile, resolve_project_layer_source_scopes,
};

const RUNTIME_LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

struct LeaseHeartbeat {
    stop: Arc<AtomicBool>,
    wake: thread::Thread,
    handle: Option<JoinHandle<()>>,
}

impl LeaseHeartbeat {
    fn start(
        authority: Arc<dyn ProjectRuntimeAuthority>,
        project_root: PathBuf,
        project_id: ProjectId,
        lease_id: String,
        live_revision: usd_bevy::LiveRevision,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = thread::Builder::new()
            .name("project-runtime-lease-heartbeat".to_owned())
            .spawn(move || {
                while !thread_stop.load(Ordering::Acquire) {
                    thread::park_timeout(RUNTIME_LEASE_HEARTBEAT_INTERVAL);
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(error) = authority.renew_commit_lease(
                        &project_root,
                        project_id,
                        &lease_id,
                        live_revision,
                    ) {
                        log::warn!("Project runtime lease heartbeat deferred: {error:?}");
                    }
                }
            })
            .expect("Project runtime lease heartbeat must start");
        let wake = handle.thread().clone();
        Self {
            stop,
            wake,
            handle: Some(handle),
        }
    }

    fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.wake.unpark();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Keep a runtime lease alive until the Project commit either succeeds or
/// unwinds. The render owner can therefore release its lease on failure.
pub(crate) struct RuntimeLeaseGuard {
    authority: Arc<dyn ProjectRuntimeAuthority>,
    project_root: PathBuf,
    project_id: ProjectId,
    lease_id: Option<String>,
    heartbeat: Option<LeaseHeartbeat>,
}

impl RuntimeLeaseGuard {
    pub(crate) fn new(
        authority: Arc<dyn ProjectRuntimeAuthority>,
        project_root: PathBuf,
        project_id: ProjectId,
        snapshot: Option<&ProjectRuntimeSnapshot>,
    ) -> Self {
        let lease_id = snapshot.map(|snapshot| snapshot.lease_id.clone());
        let heartbeat = snapshot.map(|snapshot| {
            LeaseHeartbeat::start(
                authority.clone(),
                project_root.clone(),
                project_id,
                snapshot.lease_id.clone(),
                snapshot.live_revision,
            )
        });
        Self {
            authority,
            project_root,
            project_id,
            lease_id,
            heartbeat,
        }
    }

    pub(super) fn clear(&mut self) {
        if let Some(mut heartbeat) = self.heartbeat.take() {
            heartbeat.stop();
        }
        self.lease_id = None;
    }
}

impl Drop for RuntimeLeaseGuard {
    fn drop(&mut self) {
        if let Some(mut heartbeat) = self.heartbeat.take() {
            heartbeat.stop();
        }
        if let Some(lease_id) = self.lease_id.take() {
            self.authority
                .abort_commit(&self.project_root, self.project_id, &lease_id);
        }
    }
}

pub(super) fn overlay_runtime_snapshot(
    project_root: &Path,
    staging: &Path,
    manifest: &usd_project::ValidatedProjectManifest,
    target: &ProjectCommitTarget,
    snapshot: &ProjectRuntimeSnapshot,
) -> Result<(), ProjectWriteError> {
    let allowed = match target {
        ProjectCommitTarget::Project => manifest.scenes().iter().map(|scene| scene.id).collect(),
        ProjectCommitTarget::Scene(scene_id) => {
            crate::project::assets::closure::scene_service::scene_commit_closure(
                project_root,
                manifest.raw(),
                *scene_id,
            )
            .map_err(|_| ProjectWriteError::Failed {
                code: ProjectWriteErrorCode::ConcurrentChange,
            })?
            .0
        }
    };
    if !allowed.contains(&snapshot.scene_id) {
        return Err(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::SceneNotFound,
        });
    }
    let scene = manifest
        .scene(snapshot.scene_id)
        .ok_or(ProjectWriteError::Invalid {
            code: ProjectWriteErrorCode::SceneNotFound,
        })?;
    let path = crate::project::scene::authoring::scene_path_for_entry(
        staging,
        scene,
        manifest.raw().root == ProjectRoot::Scene(snapshot.scene_id),
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| commit_error())?;
    }
    fs::write(&path, &snapshot.root_layer).map_err(|_| commit_error())?;
    let path_string = path.to_string_lossy().into_owned();
    let stage = Stage::open(&path_string).map_err(|_| commit_error())?;
    stage
        .traverse(PrimPredicate::DEFAULT, |_| {})
        .map_err(|_| commit_error())?;
    Ok(())
}

/// Persist the exact staged runtime revision as a rebuildable semantic cache.
/// Git remains authoritative: callers log this failure after Git succeeds.
pub(super) fn persist_semantic_snapshot(
    project_root: &Path,
    staging: &Path,
    scene_id: SceneId,
    revision: &str,
) -> Result<()> {
    let staged_manifest =
        crate::project::catalog::manifest_store::ManifestStore::read_validated(staging)
            .context("read staged Project manifest for semantic persistence")?;
    let scene = staged_manifest
        .scene(scene_id)
        .context("staged semantic Scene is not registered")?;
    let stage_path = crate::project::scene::authoring::scene_path_for_entry(
        staging,
        scene,
        staged_manifest.raw().root == ProjectRoot::Scene(scene_id),
    );
    let stage_path_string = stage_path.to_string_lossy().into_owned();
    let stage = Stage::open(&stage_path_string)
        .with_context(|| format!("open committed runtime Scene {}", stage_path.display()))?;
    stage
        .traverse(PrimPredicate::DEFAULT, |_| {})
        .context("validate committed runtime Scene before semantic extraction")?;
    let config = SemanticConfig::default();
    let extractor = SemanticExtractor::new(config.clone());
    let snapshot = extractor.extract(
        &stage,
        SnapshotSource::GitCommit {
            oid: revision.to_owned(),
        },
    )?;
    let database_path = project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create semantic persistence runtime")?;
    let (mut store, open_status) =
        runtime.block_on(TursoSemanticStore::open_or_rebuild(&database_path))?;
    if open_status == DerivedStoreOpenStatus::RebuiltAfterCorruption {
        log::warn!(
            "[semantic-commit] rebuilt corrupt Turso semantic store at {}",
            database_path.display()
        );
    }
    runtime.block_on(store.put_snapshot(&snapshot))?;
    drop(store);

    persist_committed_derived_index(
        &runtime,
        &database_path,
        staging,
        &stage_path,
        &stage,
        scene_id,
        revision,
        &config,
        &extractor,
    )?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn persist_committed_derived_index(
    runtime: &tokio::runtime::Runtime,
    database_path: &Path,
    staging: &Path,
    stage_path: &Path,
    stage: &Stage,
    scene_id: SceneId,
    revision: &str,
    config: &SemanticConfig,
    extractor: &SemanticExtractor,
) -> Result<()> {
    let source_proof_hash = compute_staged_source_proof_hash(stage_path, staging)?;
    let source_scope = SourceDocumentScope::try_new(format!("scene:{scene_id}"))
        .context("building source document scope for committed Scene derived index")?;
    let profile_registry = match ProfileRegistry::load_latest_installed() {
        Ok(registry) => Some(registry),
        Err(error) => {
            log::warn!(
                "[semantic-commit] failed to load engineering profile registry; continuing with generic derived extraction: {error}"
            );
            None
        }
    };
    let profile = profile_registry
        .as_ref()
        .and_then(|registry| match_stage_engineering_profile(stage, registry));

    let prior_profile_hash =
        crate::semantic::store::resolve_project_prior_profile_hash(staging, profile);

    let mut input = DerivedExtractionInput {
        source_scope,
        source_proof_hash,
        revision_id: format!("git:{revision}"),
        is_dirty_working: false,
        profile,
        prior_profile_hash,
        logical_root_dir: Some(staging.to_path_buf()),
        layer_source_scopes: BTreeMap::new(),
        placement_prefix: Vec::new(),
        scene_member_paths: Vec::new(),
        runtime_occurrence_bindings: BTreeMap::new(),
    };
    let expected_provenance = compute_derived_provenance(&input, config);
    let outcome = runtime.block_on(get_or_rebuild_derived_index(
        database_path,
        &expected_provenance,
        || async {
            input.layer_source_scopes = resolve_project_layer_source_scopes(stage, Some(staging));
            input.scene_member_paths = collect_scene_member_paths(stage, scene_id);
            extractor.extract_derived_index(stage, &input)
        },
    ))?;

    match &outcome.source {
        DerivedIndexLoadSource::CachedTurso => {
            log::debug!(
                "[semantic-commit] reused cached derived semantic index {} for scene {scene_id} revision {revision}",
                outcome.index.index_id.to_hex()
            );
        }
        DerivedIndexLoadSource::RebuiltIntoTurso => {
            log::debug!(
                "[semantic-commit] persisted derived semantic index {} for scene {scene_id} revision {revision}",
                outcome.index.index_id.to_hex()
            );
        }
        DerivedIndexLoadSource::CanonicalFallback { reason } => {
            log::warn!(
                "[semantic-commit] derived semantic index for scene {scene_id} revision {revision} fell back to canonical extraction: {reason}"
            );
        }
    }

    if outcome.index.has_identity_collisions() {
        log::warn!(
            "[semantic-commit] derived semantic index {} for scene {scene_id} revision {revision} contains identity collisions (diagnostics={})",
            outcome.index.index_id.to_hex(),
            outcome.index.diagnostics.len()
        );
    }

    Ok(())
}

fn compute_staged_source_proof_hash(stage_path: &Path, staging: &Path) -> Result<HashDigest> {
    if let Ok(digest) = compute_portable_stage_source_proof_hash(stage_path, Some(staging)) {
        return Ok(digest);
    }
    let bytes = fs::read(stage_path).with_context(|| {
        format!(
            "reading staged Scene bytes for derived source proof {}",
            stage_path.display()
        )
    })?;
    Ok(HashDigest::new(*blake3::hash(&bytes).as_bytes()))
}

fn collect_scene_member_paths(stage: &Stage, scene_id: SceneId) -> Vec<(String, String)> {
    let Ok(members) =
        crate::project::scene::authoring::read_scene_members_from_stage(stage, scene_id)
    else {
        return Vec::new();
    };
    members
        .into_iter()
        .filter_map(|member| {
            crate::project::scene::authoring::scene_member_path_for_stage(stage, member.id)
                .ok()
                .map(|path| (member.id.to_string(), path))
        })
        .collect()
}

fn commit_error() -> ProjectWriteError {
    ProjectWriteError::Failed {
        code: ProjectWriteErrorCode::CommitFailed,
    }
}
