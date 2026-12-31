use std::path::PathBuf;
use std::sync::Arc;

use bevy::prelude::Resource;
use usd_bevy::{LiveRevision, LiveStage};
use usd_model::{DerivedSemanticIndex, SemanticSnapshot};
use usd_semantic::{ProfileRegistry, SemanticConfig, ValidatedEngineeringProfile};

use super::sync::ActiveInitialSemanticJob;
use crate::bim::BimReadIndex;

/// Pure-transform derived-index property paths deferred while a background
/// owner (such as Turso persistence) holds a shared `Arc<DerivedSemanticIndex>`.
pub(super) struct PendingDeferredDerivedTransform {
    pub(super) session_id: u64,
    pub(super) activation_generation: u64,
    pub(super) live_revision: LiveRevision,
    pub(super) changed_props: Vec<String>,
    pub(super) cache_database_path: Option<PathBuf>,
}

/// Local authoritative semantic state used to derive the next incremental
/// update from the same live-stage revision consumed by Bevy projection.
#[derive(Default, Resource)]
pub(crate) struct SemanticSyncState {
    config: SemanticConfig,
    pub(super) snapshot: Option<Arc<SemanticSnapshot>>,
    pub(super) bim_index: Option<Arc<BimReadIndex>>,
    pub(super) derived_index: Option<Arc<DerivedSemanticIndex>>,
    pub(super) pending_deferred_derived_transforms: Option<PendingDeferredDerivedTransform>,
    pub(super) profile_registry: Option<Arc<ProfileRegistry>>,
    pub(super) matched_profile: Option<Option<Arc<ValidatedEngineeringProfile>>>,
    pub(super) session_id: Option<u64>,
    pub(super) revision: Option<LiveRevision>,
    pub(super) activation_generation: u64,
    pub(super) prepared_initial: Option<(Arc<SemanticSnapshot>, Arc<BimReadIndex>)>,
    pub(super) active_initial_job: Option<ActiveInitialSemanticJob>,
    pub(super) failed_background_initial_key: Option<(u64, u64, usd_model::HashDigest)>,
}

impl SemanticSyncState {
    pub(crate) fn with_config(config: SemanticConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    pub(crate) fn config(&self) -> SemanticConfig {
        self.config.clone()
    }

    /// Detached, read-only snapshot for an activation candidate. This state
    /// must never replace the resource owned by canonical semantic sync.
    pub(crate) fn from_cached_read_model(
        config: SemanticConfig,
        snapshot: Option<SemanticSnapshot>,
        activation_generation: u64,
    ) -> Self {
        let mut state = Self::with_config(config);
        state.activation_generation = activation_generation;
        if let Some(snapshot) =
            snapshot.filter(|snapshot| snapshot.config_hash == state.config.hash())
        {
            state.bim_index = Some(Arc::new(BimReadIndex::build(&snapshot)));
            state.snapshot = Some(Arc::new(snapshot));
        }
        state
    }

    pub(crate) fn snapshot(&self) -> Option<&SemanticSnapshot> {
        self.snapshot.as_deref()
    }

    pub(crate) fn contains_occurrence(&self, prim_path: &str) -> bool {
        self.bim_index
            .as_deref()
            .is_some_and(|index| index.entity_key_for_path(prim_path).is_some())
    }

    pub(crate) fn prepare_canonical_initial(&mut self, candidate: Self, generation: u64) {
        if self.activation_generation != generation
            || candidate.activation_generation != generation
            || self.config.hash() != candidate.config.hash()
        {
            return;
        }
        self.prepared_initial = candidate.snapshot.zip(candidate.bim_index);
    }

    pub(crate) fn shared_snapshot(&self) -> Option<Arc<SemanticSnapshot>> {
        self.snapshot.as_ref().map(Arc::clone)
    }

    pub(crate) fn shared_bim_index(&self) -> Option<Arc<BimReadIndex>> {
        self.bim_index.as_ref().map(Arc::clone)
    }

    pub(crate) fn activation_generation(&self) -> u64 {
        self.activation_generation
    }

    pub(crate) fn revision(&self) -> Option<LiveRevision> {
        self.revision
    }

    /// Returns `true` while Phase 1 initial semantic extraction is running on
    /// the background worker and no snapshot/BIM index has been installed yet.
    pub(crate) fn is_initial_sync_pending(&self) -> bool {
        self.snapshot.is_none()
            && self
                .active_initial_job
                .as_ref()
                .is_some_and(|job| !job.snapshot_installed && !job.is_cancelled())
    }

    /// Returns `true` while background initial semantic extraction or Turso
    /// persistence is active (or about to start on the current clean stage) so
    /// secondary scene-cache warm recovery can defer until Phase 2 settles.
    pub(crate) fn is_background_initial_semantic_busy(
        &self,
        activation_generation: u64,
        session_id: u64,
        stage: &LiveStage,
        has_initial_worker: bool,
    ) -> bool {
        if self.active_initial_job.as_ref().is_some_and(|job| {
            !job.is_cancelled() && job.matches_stage(activation_generation, session_id)
        }) {
            return true;
        }
        has_initial_worker
            && self.snapshot.is_none()
            && self.prepared_initial.is_none()
            && self.activation_generation == activation_generation
            && self.failed_background_initial_key
                != Some((activation_generation, session_id, self.config.hash()))
            && stage.current_revision() == LiveRevision::default()
            && !stage.has_changes()
            && stage.snapshot_persisted_changes().is_empty()
            && stage.opened_source_path().is_some()
    }

    pub(super) fn cancel_initial_semantic_job(&mut self) {
        if let Some(job) = self.active_initial_job.take() {
            job.cancel();
        }
    }

    /// Publishes a generation-, configuration-, and active-profile-fenced derived
    /// semantic index for the active canonical stage. Returns `false` and rejects
    /// stale work when `activation_generation`, `config_hash`, or the resolved
    /// engineering profile hash does not match.
    pub(super) fn set_derived_index(
        &mut self,
        derived_index: Arc<DerivedSemanticIndex>,
        activation_generation: u64,
    ) -> bool {
        if self.activation_generation != activation_generation
            || derived_index.provenance.config_hash != self.config.hash()
        {
            return false;
        }
        if let Some(expected_profile) = self.matched_profile.as_ref() {
            let expected_hash = expected_profile
                .as_deref()
                .map(ValidatedEngineeringProfile::profile_hash);
            if derived_index.provenance.profile_hash != expected_hash {
                return false;
            }
        }
        self.pending_deferred_derived_transforms = None;
        self.derived_index = Some(derived_index);
        true
    }

    pub(super) fn clear_derived_index(&mut self) {
        self.pending_deferred_derived_transforms = None;
        self.derived_index = None;
    }

    /// Refreshes the cached profile registry after an installed profile upgrade,
    /// invalidating only derived semantic index state while leaving viewport
    /// geometry and mesh caches untouched.
    pub(super) fn invalidate_for_profile_upgrade(&mut self, registry: Arc<ProfileRegistry>) {
        self.cancel_initial_semantic_job();
        self.profile_registry = Some(registry);
        self.pending_deferred_derived_transforms = None;
        self.derived_index = None;
        self.matched_profile = None;
    }

    /// Invalidates all derived semantic state at a successful stage boundary.
    /// The generation is retained even while the next immutable snapshot is
    /// being extracted, so consumers can reject work from the previous stage.
    pub(crate) fn reset_for_activation(&mut self, activation_generation: u64) {
        self.cancel_initial_semantic_job();
        self.snapshot = None;
        self.bim_index = None;
        self.pending_deferred_derived_transforms = None;
        self.derived_index = None;
        self.profile_registry = None;
        self.matched_profile = None;
        self.session_id = None;
        self.revision = None;
        self.activation_generation = activation_generation;
        self.prepared_initial = None;
        self.failed_background_initial_key = None;
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/semantic/state_inline_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/viewport/semantic/state_test_support.rs"]
mod test_support;
