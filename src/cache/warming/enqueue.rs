//! Managed-mutation cache invalidation and advisory warm admission.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::Ordering;

use anyhow::{Result, anyhow};
use usd_model::HashDigest;
use usd_project::SceneId;
use viewport_protocol::RuntimeProfile;

use crate::cache::changes::{PrecomputedAdvanceIdentity, SceneDeltaHint};
use crate::cache::hydration::default_project_cache_config_hash;
use crate::cache::sync::{PendingIntentStore, TombstoneStore};
use crate::cache::{
    ProjectCacheIdentity, ProjectCacheState, ProjectCacheStore, ProjectCacheTarget,
    SceneCacheState, SceneCacheStore,
};

use super::super::WarmTarget;
use super::ProjectCacheWarmQueue;

struct MutationWarmPlan {
    advanced: Vec<(ProjectCacheTarget, u64)>,
    readmit_pending: Vec<(ProjectCacheTarget, u64)>,
}

enum PrecomputedTargetIdentity {
    Scene {
        scene_id: SceneId,
        source_closure_digest: HashDigest,
        revision_digest: HashDigest,
        source_qualified: bool,
    },
    Project {
        identity: ProjectCacheIdentity,
        revision_digest: HashDigest,
    },
}

enum CommitTargetAction {
    Covered,
    ReAdmitPending {
        target: ProjectCacheTarget,
        generation: u64,
    },
    NeedsInvalidation(ProjectCacheTarget),
}

impl ProjectCacheWarmQueue {
    pub fn enqueue(&self, project_root: &Path, target: ProjectCacheTarget) -> bool {
        self.enqueue_targets(project_root, vec![target])
    }

    pub fn enqueue_targets(&self, project_root: &Path, targets: Vec<ProjectCacheTarget>) -> bool {
        match self.enqueue_targets_inner(project_root, targets, false) {
            Ok(accepted) => accepted,
            Err(error) => {
                log::warn!(
                    "Project cache warm admission failed for {}: {error:#}",
                    project_root.display()
                );
                false
            }
        }
    }

    /// Establish managed Scene boundaries before admitting advisory warm work.
    /// A boundary failure is returned only when lifecycle-serialized cleanup
    /// also fails; worker absence and queue backpressure remain advisory.
    pub(crate) fn enqueue_targets_for_mutation(
        &self,
        project_root: &Path,
        targets: Vec<ProjectCacheTarget>,
    ) -> Result<bool> {
        self.enqueue_targets_for_mutation_with_hints(project_root, targets, HashMap::new())
    }

    /// Establish managed Scene boundaries and attach advisory incremental delta
    /// hints keyed by [`ProjectCacheTarget::key`].
    pub(crate) fn enqueue_targets_for_mutation_with_hints(
        &self,
        project_root: &Path,
        targets: Vec<ProjectCacheTarget>,
        delta_hints: HashMap<String, SceneDeltaHint>,
    ) -> Result<bool> {
        self.enqueue_targets_for_mutation_with_hints_and_identities(
            project_root,
            targets,
            delta_hints,
            HashMap::new(),
        )
    }

    /// Establish managed Scene boundaries, reusing caller-verified precomputed
    /// revision identities keyed by [`ProjectCacheTarget::key`] when available,
    /// and attach advisory incremental delta hints.
    pub(crate) fn enqueue_targets_for_mutation_with_hints_and_identities(
        &self,
        project_root: &Path,
        targets: Vec<ProjectCacheTarget>,
        delta_hints: HashMap<String, SceneDeltaHint>,
        precomputed_identities: HashMap<String, PrecomputedAdvanceIdentity>,
    ) -> Result<bool> {
        self.enqueue_targets_with_scope(
            project_root,
            targets,
            true,
            false,
            delta_hints,
            &precomputed_identities,
        )
    }

    /// Admit cache warming only for targets not already covered by an intact
    /// current revision, while preserving active pending generations and
    /// re-admitting orphaned pending work without advancing generation.
    pub(crate) fn enqueue_targets_for_mutation_if_uncovered(
        &self,
        project_root: &Path,
        mut targets: Vec<ProjectCacheTarget>,
    ) -> Result<bool> {
        targets.sort_by_key(ProjectCacheTarget::key);
        targets.dedup_by_key(|target| target.key());
        let config_hash = default_project_cache_config_hash();
        let precomputed = precompute_target_identities(project_root, &targets, config_hash);
        // No queue mutex or Scene lifecycle mutex is taken under this lock.
        // Barrier check, classification, and durable boundary updates are one
        // atomic Project cache transaction.
        let Some(plan) = crate::cache::sync::with_cache_lock(project_root, "invalidate", || {
            Self::prepare_uncovered_targets_locked(project_root, targets, &precomputed, config_hash)
        })?
        else {
            return Ok(false);
        };
        if plan.advanced.is_empty() && plan.readmit_pending.is_empty() {
            return Ok(true);
        }
        self.submit_warm_targets(
            project_root,
            plan.advanced,
            plan.readmit_pending,
            HashMap::new(),
        )
    }

    pub(in crate::cache::warming) fn enqueue_all_targets_for_mutation(
        &self,
        project_root: &Path,
    ) -> Result<bool> {
        self.enqueue_targets_with_scope(
            project_root,
            Vec::new(),
            true,
            true,
            HashMap::new(),
            &HashMap::new(),
        )
    }

    fn enqueue_targets_inner(
        &self,
        project_root: &Path,
        targets: Vec<ProjectCacheTarget>,
        fail_closed: bool,
    ) -> Result<bool> {
        self.enqueue_targets_with_scope(
            project_root,
            targets,
            fail_closed,
            false,
            HashMap::new(),
            &HashMap::new(),
        )
    }

    fn enqueue_targets_with_scope(
        &self,
        project_root: &Path,
        targets: Vec<ProjectCacheTarget>,
        fail_closed: bool,
        all: bool,
        delta_hints: HashMap<String, SceneDeltaHint>,
        precomputed_identities: &HashMap<String, PrecomputedAdvanceIdentity>,
    ) -> Result<bool> {
        // No queue mutex or Scene lifecycle mutex is taken under this lock.
        // All durable boundaries and the barrier clear are one transaction.
        let Some(prepared) =
            crate::cache::sync::with_cache_lock(project_root, "invalidate", || {
                Self::prepare_targets_locked(
                    project_root,
                    targets,
                    fail_closed,
                    all,
                    precomputed_identities,
                )
            })?
        else {
            return Ok(false);
        };
        self.submit_warm_targets(project_root, prepared, Vec::new(), delta_hints)
    }

    fn submit_warm_targets(
        &self,
        project_root: &Path,
        prepared: Vec<(ProjectCacheTarget, u64)>,
        readmit_pending: Vec<(ProjectCacheTarget, u64)>,
        mut delta_hints: HashMap<String, SceneDeltaHint>,
    ) -> Result<bool> {
        let sender = self
            .state
            .sender
            .lock()
            .map_err(|_| anyhow!("Project cache warm sender poisoned"))?
            .clone();
        let Some(sender) = sender.as_ref() else {
            return Ok(false);
        };
        let mut accepted = true;
        for (target, generation) in prepared {
            let target_key = target.key();
            let delta_hint = delta_hints.remove(&target_key);
            let key = (project_root.to_path_buf(), target_key);
            let warm_target = WarmTarget {
                target,
                scene_generation: Some(generation),
                build_generation: self
                    .state
                    .next_build_generation
                    .fetch_add(1, Ordering::Relaxed),
                delta_hint,
            };
            accepted &= self.state.latest.record(key, warm_target, sender);
        }
        for (target, generation) in readmit_pending {
            let target_key = target.key();
            let key = (project_root.to_path_buf(), target_key);
            let warm_target = WarmTarget {
                target,
                scene_generation: Some(generation),
                build_generation: self
                    .state
                    .next_build_generation
                    .fetch_add(1, Ordering::Relaxed),
                delta_hint: None,
            };
            accepted &= self.state.latest.record_if_absent(key, warm_target, sender);
        }
        Ok(accepted)
    }

    fn prepare_uncovered_targets_locked(
        project_root: &Path,
        mut targets: Vec<ProjectCacheTarget>,
        precomputed: &HashMap<String, PrecomputedTargetIdentity>,
        config_hash: HashDigest,
    ) -> Result<Option<MutationWarmPlan>> {
        let manifest = match crate::project::catalog::manifest_store::ManifestStore::read_validated(
            project_root,
        ) {
            Ok(manifest) => manifest,
            Err(_) => {
                return Self::prepare_targets_locked(
                    project_root,
                    targets,
                    true,
                    false,
                    &HashMap::new(),
                )
                .map(|opt| {
                    opt.map(|advanced| MutationWarmPlan {
                        advanced,
                        readmit_pending: Vec::new(),
                    })
                });
            }
        };
        if crate::cache::sync::cache_invalidation_barrier(project_root)? {
            return Self::prepare_targets_locked(
                project_root,
                targets,
                true,
                false,
                &HashMap::new(),
            )
            .map(|opt| {
                opt.map(|advanced| MutationWarmPlan {
                    advanced,
                    readmit_pending: Vec::new(),
                })
            });
        }
        let registered = super::super::project_cache_targets(&manifest);
        retain_eligible_targets(&mut targets, &registered, true);

        let mut to_advance = Vec::new();
        let mut readmit_pending = Vec::new();
        for target in targets {
            match classify_target_locked(
                project_root,
                &target,
                precomputed.get(&target.key()),
                config_hash,
            ) {
                CommitTargetAction::Covered => {}
                CommitTargetAction::ReAdmitPending { target, generation } => {
                    readmit_pending.push((target, generation));
                }
                CommitTargetAction::NeedsInvalidation(target) => {
                    to_advance.push(target);
                }
            }
        }
        if to_advance.is_empty() {
            return Ok(Some(MutationWarmPlan {
                advanced: Vec::new(),
                readmit_pending,
            }));
        }
        let Some(advanced) =
            advance_targets_locked(project_root, to_advance, config_hash, true, &HashMap::new())?
        else {
            return Ok(None);
        };
        Ok(Some(MutationWarmPlan {
            advanced,
            readmit_pending,
        }))
    }

    fn prepare_targets_locked(
        project_root: &Path,
        mut targets: Vec<ProjectCacheTarget>,
        fail_closed: bool,
        all: bool,
        precomputed_identities: &HashMap<String, PrecomputedAdvanceIdentity>,
    ) -> Result<Option<Vec<(ProjectCacheTarget, u64)>>> {
        let layout = crate::project::storage::ProjectStorageLayout::new(project_root);
        let manifest = match crate::project::catalog::manifest_store::ManifestStore::read_validated(
            project_root,
        ) {
            Ok(manifest) => Some(manifest),
            Err(error) => {
                // The low-level Scene-only boundary API also serves unregistered
                // standalone fixtures. Registered/all-target recovery cannot
                // treat an absent or malformed manifest as a complete graph.
                let absent = matches!(
                    std::fs::symlink_metadata(layout.readable_manifest_path()),
                    Err(ref error) if error.kind() == std::io::ErrorKind::NotFound
                );
                if absent
                    && fail_closed
                    && !all
                    && !targets.is_empty()
                    && !crate::cache::sync::cache_invalidation_barrier(project_root)?
                    && targets
                        .iter()
                        .all(|target| matches!(target, ProjectCacheTarget::Scene { .. }))
                {
                    None
                } else {
                    crate::cache::sync::set_cache_invalidation_barrier(project_root)?;
                    log::warn!("cache graph unavailable; Project cache invalidated: {error:#}");
                    return Ok(None);
                }
            }
        };
        let reconcile = crate::cache::sync::cache_invalidation_barrier(project_root)?;
        if let Some(manifest) = manifest.as_ref() {
            let registered = super::super::project_cache_targets(manifest);
            if reconcile || all {
                targets = registered.clone();
            }
            retain_eligible_targets(&mut targets, &registered, fail_closed);
        }
        targets.sort_by_key(ProjectCacheTarget::key);
        targets.dedup_by_key(|target| target.key());
        let config_hash = default_project_cache_config_hash();
        let empty = HashMap::new();
        let identities = if reconcile {
            &empty
        } else {
            precomputed_identities
        };
        let Some(prepared) =
            advance_targets_locked(project_root, targets, config_hash, fail_closed, identities)?
        else {
            return Ok(None);
        };
        if reconcile && manifest.is_some() {
            crate::cache::sync::clear_cache_invalidation_barrier(project_root)?;
        }
        Ok(Some(prepared))
    }
}

fn retain_eligible_targets(
    targets: &mut Vec<ProjectCacheTarget>,
    registered: &[ProjectCacheTarget],
    fail_closed: bool,
) {
    targets.retain(|target| {
        registered.contains(target)
            || matches!(target, ProjectCacheTarget::ProjectRoot)
            || (fail_closed
                && matches!(target, ProjectCacheTarget::Scene { id } if SceneId::parse(id).is_err()))
    });
}

fn advance_targets_locked(
    project_root: &Path,
    targets: Vec<ProjectCacheTarget>,
    config_hash: HashDigest,
    fail_closed: bool,
    precomputed_identities: &HashMap<String, PrecomputedAdvanceIdentity>,
) -> Result<Option<Vec<(ProjectCacheTarget, u64)>>> {
    let scene_store = SceneCacheStore::new(project_root);
    let project_store = ProjectCacheStore::new(project_root);
    let mut prepared = Vec::with_capacity(targets.len());
    let mut boundary_error = None;
    let mut invalid_target = false;
    for target in targets {
        invalid_target |=
            matches!(&target, ProjectCacheTarget::Scene { id } if SceneId::parse(id).is_err());
        let precomputed = precomputed_identities.get(&target.key());
        let result = match &target {
            ProjectCacheTarget::Scene { id } => SceneId::parse(id)
                .map_err(|error| anyhow!("invalid managed Scene cache target {id}: {error}"))
                .and_then(|scene_id| {
                    let precomputed_scene = match precomputed {
                        Some(PrecomputedAdvanceIdentity::Scene(identity)) => Some(identity),
                        _ => None,
                    };
                    scene_store.advance_generation_with_identity(
                        scene_id,
                        config_hash,
                        precomputed_scene,
                    )
                }),
            _ => {
                let precomputed_project = match precomputed {
                    Some(PrecomputedAdvanceIdentity::Project {
                        config_hash: precomputed_config,
                        target_content_hash,
                        revision_digest,
                    }) if *precomputed_config == config_hash => {
                        Some((*target_content_hash, *revision_digest))
                    }
                    _ => None,
                };
                project_store.advance_generation_with_identity(
                    &target,
                    config_hash,
                    precomputed_project,
                )
            }
        };
        match result {
            Ok(generation) => prepared.push((target, generation)),
            Err(error) => {
                log::warn!(
                    "cache generation boundary failed for {}: {error:#}",
                    target.key()
                );
                boundary_error.get_or_insert(error);
            }
        }
    }
    if let Some(error) = boundary_error {
        // Never retire a still-registered target merely because its
        // invalidation failed. Keep the Project ineligible until replay.
        crate::cache::sync::set_cache_invalidation_barrier(project_root)?;
        if fail_closed && invalid_target {
            return Err(error);
        }
        return Ok(None);
    }
    Ok(Some(prepared))
}

fn precompute_target_identities(
    project_root: &Path,
    targets: &[ProjectCacheTarget],
    config_hash: HashDigest,
) -> HashMap<String, PrecomputedTargetIdentity> {
    let mut precomputed = HashMap::with_capacity(targets.len());
    for target in targets {
        match target {
            ProjectCacheTarget::Scene { id } => {
                if let Ok(scene_id) = SceneId::parse(id)
                    && let Ok((identity, source_qualified)) =
                        crate::cache::identity::compute_scene_revision_identity_with_qualification(
                            project_root,
                            scene_id,
                            RuntimeProfile::NativeMedium,
                            config_hash,
                        )
                {
                    precomputed.insert(
                        target.key(),
                        PrecomputedTargetIdentity::Scene {
                            scene_id,
                            source_closure_digest: identity.source_closure_digest,
                            revision_digest: identity.digest(),
                            source_qualified,
                        },
                    );
                }
            }
            ProjectCacheTarget::ProjectRoot | ProjectCacheTarget::Model { .. } => {
                if let Ok(identity) = ProjectCacheIdentity::for_project(
                    project_root,
                    target.clone(),
                    RuntimeProfile::NativeMedium,
                    config_hash,
                ) && let Ok(revision_digest) = identity.revision_digest(project_root)
                {
                    precomputed.insert(
                        target.key(),
                        PrecomputedTargetIdentity::Project {
                            identity,
                            revision_digest,
                        },
                    );
                }
            }
        }
    }
    precomputed
}

fn classify_target_locked(
    project_root: &Path,
    target: &ProjectCacheTarget,
    precomputed: Option<&PrecomputedTargetIdentity>,
    config_hash: HashDigest,
) -> CommitTargetAction {
    let Some(precomputed) = precomputed else {
        return CommitTargetAction::NeedsInvalidation(target.clone());
    };
    let Ok(Some(desired)) = PendingIntentStore::new(project_root).load_record(target) else {
        return CommitTargetAction::NeedsInvalidation(target.clone());
    };
    if desired.config_hash != config_hash {
        return CommitTargetAction::NeedsInvalidation(target.clone());
    }
    if !matches!(
        TombstoneStore::new(project_root).is_retired_at(target, desired.generation),
        Ok(false)
    ) {
        return CommitTargetAction::NeedsInvalidation(target.clone());
    }
    match precomputed {
        PrecomputedTargetIdentity::Scene {
            scene_id,
            source_closure_digest,
            revision_digest,
            source_qualified,
        } => {
            if desired.desired_source_hash != Some(*source_closure_digest)
                || desired.desired_revision_identity != Some(*revision_digest)
            {
                return CommitTargetAction::NeedsInvalidation(target.clone());
            }
            let scene_store = SceneCacheStore::new(project_root);
            let Ok(Some(descriptor)) = scene_store.load_descriptor(*scene_id) else {
                return CommitTargetAction::NeedsInvalidation(target.clone());
            };
            if descriptor.generation != desired.generation || descriptor.config_hash != config_hash
            {
                return CommitTargetAction::NeedsInvalidation(target.clone());
            }
            if !desired.pending
                && *source_qualified
                && matches!(
                    descriptor.state,
                    SceneCacheState::Ready | SceneCacheState::Partial
                )
                && descriptor.source_content_hash == Some(*source_closure_digest)
                && descriptor.revision_identity == Some(*revision_digest)
                && descriptor.spatial_digest.is_some()
                && crate::cache::identity::read_scene_source_qualification_identity(
                    project_root,
                    *scene_id,
                    RuntimeProfile::NativeMedium,
                    config_hash,
                )
                .is_ok_and(|identity| {
                    identity.is_some_and(|identity| identity.digest() == *revision_digest)
                })
                && matches!(
                    scene_store.verify_published_activation_locked(*scene_id, &descriptor),
                    Ok(true)
                )
            {
                return CommitTargetAction::Covered;
            }
            if desired.pending && descriptor.state == SceneCacheState::Building {
                return CommitTargetAction::ReAdmitPending {
                    target: target.clone(),
                    generation: desired.generation,
                };
            }
            CommitTargetAction::NeedsInvalidation(target.clone())
        }
        PrecomputedTargetIdentity::Project {
            identity,
            revision_digest,
        } => {
            if desired.desired_source_hash != Some(identity.target_content_hash)
                || desired.desired_revision_identity != Some(*revision_digest)
            {
                return CommitTargetAction::NeedsInvalidation(target.clone());
            }
            let project_store = ProjectCacheStore::new(project_root);
            match project_store.verify_published_state_locked(
                identity,
                desired.generation,
                *revision_digest,
            ) {
                Ok(Some(ProjectCacheState::Ready | ProjectCacheState::Empty))
                    if !desired.pending =>
                {
                    CommitTargetAction::Covered
                }
                Ok(None | Some(ProjectCacheState::Building)) if desired.pending => {
                    CommitTargetAction::ReAdmitPending {
                        target: target.clone(),
                        generation: desired.generation,
                    }
                }
                _ => CommitTargetAction::NeedsInvalidation(target.clone()),
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/cache/warming/enqueue_tests.rs"]
mod tests;
