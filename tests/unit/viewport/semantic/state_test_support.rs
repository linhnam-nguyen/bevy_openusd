//! Test-only helpers attached to the owning production module.
use super::*;

impl SemanticSyncState {
    pub(crate) fn from_test_snapshot(snapshot: SemanticSnapshot) -> Self {
        Self {
            config: SemanticConfig::default(),
            bim_index: Some(Arc::new(BimReadIndex::build(&snapshot))),
            snapshot: Some(Arc::new(snapshot)),
            derived_index: None,
            pending_deferred_derived_transforms: None,
            profile_registry: None,
            matched_profile: None,
            session_id: None,
            revision: None,
            activation_generation: 0,
            prepared_initial: None,
            active_initial_job: None,
            failed_background_initial_key: None,
        }
    }

    pub(crate) fn test_derived_index(&self) -> Option<&DerivedSemanticIndex> {
        if self.pending_deferred_derived_transforms.is_some() {
            return None;
        }
        self.derived_index.as_deref()
    }

    pub(crate) fn has_pending_deferred_derived_transforms(&self) -> bool {
        self.pending_deferred_derived_transforms.is_some()
    }

    pub(crate) fn test_derived_arc_strong_count(&self) -> Option<usize> {
        self.derived_index.as_ref().map(Arc::strong_count)
    }

    pub(crate) fn test_matched_profile(&self) -> Option<&ValidatedEngineeringProfile> {
        self.matched_profile.as_ref().and_then(|opt| opt.as_deref())
    }
}
