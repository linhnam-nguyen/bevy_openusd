use std::sync::Arc;

use bevy::prelude::Resource;
use usd_bevy::LiveRevision;
use usd_model::{DerivedSemanticIndex, SemanticSnapshot};
use usd_semantic::{ProfileRegistry, SemanticConfig, ValidatedEngineeringProfile};

use crate::bim::BimReadIndex;

/// Local authoritative semantic state used to derive the next incremental
/// update from the same live-stage revision consumed by Bevy projection.
#[derive(Default, Resource)]
pub(crate) struct SemanticSyncState {
    config: SemanticConfig,
    pub(super) snapshot: Option<Arc<SemanticSnapshot>>,
    pub(super) bim_index: Option<Arc<BimReadIndex>>,
    pub(super) derived_index: Option<Arc<DerivedSemanticIndex>>,
    pub(super) profile_registry: Option<Arc<ProfileRegistry>>,
    pub(super) matched_profile: Option<Option<Arc<ValidatedEngineeringProfile>>>,
    pub(super) session_id: Option<u64>,
    pub(super) revision: Option<LiveRevision>,
    pub(super) activation_generation: u64,
    pub(super) prepared_initial: Option<(Arc<SemanticSnapshot>, Arc<BimReadIndex>)>,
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
        self.derived_index = Some(derived_index);
        true
    }

    pub(super) fn clear_derived_index(&mut self) {
        self.derived_index = None;
    }

    /// Refreshes the cached profile registry after an installed profile upgrade,
    /// invalidating only derived semantic index state while leaving viewport
    /// geometry and mesh caches untouched.
    pub(super) fn invalidate_for_profile_upgrade(&mut self, registry: Arc<ProfileRegistry>) {
        self.profile_registry = Some(registry);
        self.derived_index = None;
        self.matched_profile = None;
    }

    /// Invalidates all derived semantic state at a successful stage boundary.
    /// The generation is retained even while the next immutable snapshot is
    /// being extracted, so consumers can reject work from the previous stage.
    pub(crate) fn reset_for_activation(&mut self, activation_generation: u64) {
        self.snapshot = None;
        self.bim_index = None;
        self.derived_index = None;
        self.profile_registry = None;
        self.matched_profile = None;
        self.session_id = None;
        self.revision = None;
        self.activation_generation = activation_generation;
        self.prepared_initial = None;
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/viewport/semantic/state_inline_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/viewport/semantic/state_test_support.rs"]
mod test_support;
