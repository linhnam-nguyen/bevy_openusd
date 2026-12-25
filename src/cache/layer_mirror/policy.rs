//! Runtime binary-backing qualification state and capability guard.
//!
//! Records the active runtime disposition for persistent per-layer binary
//! mirrors directly. Until an explicit qualification decision enables a
//! profile for the compiled OpenUSD pin, recipe, and context, the runtime
//! capability remains disabled and all production read/warm paths stay on
//! canonical `.usda`.

use usd_bevy::live::{BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID};

const BINARY_BACKING_POLICY_VERSION: u16 = 1;
const OPENUSD_QUALIFIED_PIN_REV: &str = "29e87dd149aba54dd9f2bd400bf86e9504d46dfc";

/// Working-tree cleanliness state used to gate derived binary-mirror lookup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorktreeState {
    Clean,
    Dirty,
}

/// Structured explanation for why persistent binary-mirror backing is disabled.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BinaryBackingDisableReason {
    Unqualified { detail: &'static str },
}

impl BinaryBackingDisableReason {
    /// Returns the static machine-readable detail explaining why binary
    /// backing is disabled.
    pub(crate) fn detail(&self) -> &'static str {
        match self {
            Self::Unqualified { detail } => detail,
        }
    }
}

/// Qualified runtime scope for persistent binary-mirror warming and lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct BinaryBackingProfile {
    policy_version: u16,
    recipe_id: &'static str,
    context_id: &'static str,
    openusd_pin_rev: &'static str,
    min_layer_source_bytes: usize,
    allow_dirty_worktree_owned: bool,
    allow_historical_materialized_owned: bool,
}

impl BinaryBackingProfile {
    /// Returns whether this profile matches the compiled runtime policy,
    /// recipe, context, and pinned OpenUSD revision.
    fn matches_runtime_environment(&self) -> bool {
        self.policy_version == BINARY_BACKING_POLICY_VERSION
            && self.recipe_id == BINARY_BACKING_RECIPE_ID
            && self.context_id == LAYER_MIRROR_CONTEXT_ID
            && self.openusd_pin_rev == OPENUSD_QUALIFIED_PIN_REV
    }

    /// Returns whether a canonical `.usda` layer of `source_bytes` meets the
    /// minimum size threshold for binary-mirror admission.
    pub(super) fn admits_layer_size(&self, source_bytes: usize) -> bool {
        source_bytes >= self.min_layer_source_bytes
    }

    /// Returns whether owned binary-mirror lookup is permitted for the given
    /// working-tree cleanliness state.
    pub(crate) fn allows_worktree_state(&self, state: WorktreeState) -> bool {
        match state {
            WorktreeState::Clean => true,
            WorktreeState::Dirty => self.allow_dirty_worktree_owned,
        }
    }

    /// Returns whether owned binary-mirror lookup is permitted for isolated
    /// materialized historical revisions.
    pub(super) fn allows_historical_materialized(&self) -> bool {
        self.allow_historical_materialized_owned
    }
}

/// Runtime qualification outcome governing persistent binary-mirror activation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BinaryBackingQualification {
    #[allow(
        dead_code,
        reason = "Retained per Owner disposition until future qualification evidence enables a runtime BinaryBackingProfile"
    )]
    Eligible(BinaryBackingProfile),
    Disabled {
        reason: BinaryBackingDisableReason,
    },
}

impl BinaryBackingQualification {
    /// Returns the active runtime profile only when qualified and matching the
    /// compiled runtime environment.
    pub(crate) fn active_profile(&self) -> Option<&BinaryBackingProfile> {
        match self {
            Self::Eligible(profile) if profile.matches_runtime_environment() => Some(profile),
            Self::Eligible(_) | Self::Disabled { .. } => None,
        }
    }

    /// Returns the recorded disable reason when binary backing is disabled.
    pub(crate) fn disable_reason(&self) -> Option<&BinaryBackingDisableReason> {
        match self {
            Self::Disabled { reason } => Some(reason),
            Self::Eligible(_) => None,
        }
    }
}

/// Returns the recorded runtime qualification decision for persistent
/// binary-mirror backing.
pub(crate) fn active_binary_backing_qualification() -> BinaryBackingQualification {
    BinaryBackingQualification::Disabled {
        reason: BinaryBackingDisableReason::Unqualified {
            detail: "owner_disposition_2026-12-24",
        },
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/cache/fixtures/qualification.rs"]
pub(crate) mod fixtures;

#[cfg(test)]
#[path = "../../../tests/unit/project/cache/binary_backing_qualification_tests.rs"]
mod tests;
