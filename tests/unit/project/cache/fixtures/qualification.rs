//! Shared qualification fixtures for layer-mirror unit tests.

use usd_bevy::live::{BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID};

use super::{
    BINARY_BACKING_POLICY_VERSION, BinaryBackingDisableReason, BinaryBackingProfile,
    BinaryBackingQualification, OPENUSD_QUALIFIED_PIN_REV,
};

pub(crate) fn eligible_profile(min_layer_source_bytes: usize) -> BinaryBackingProfile {
    BinaryBackingProfile {
        policy_version: BINARY_BACKING_POLICY_VERSION,
        recipe_id: BINARY_BACKING_RECIPE_ID,
        context_id: LAYER_MIRROR_CONTEXT_ID,
        openusd_pin_rev: OPENUSD_QUALIFIED_PIN_REV,
        min_layer_source_bytes,
        allow_dirty_worktree_owned: true,
        allow_historical_materialized_owned: true,
    }
}

pub(crate) fn eligible_qualification(min_layer_source_bytes: usize) -> BinaryBackingQualification {
    BinaryBackingQualification::Eligible(eligible_profile(min_layer_source_bytes))
}

/// Canonical all-layers eligible qualification shared across cache unit tests.
pub(crate) fn eligible_all_layers_qualification() -> BinaryBackingQualification {
    eligible_qualification(0)
}

pub(crate) fn disabled_qualification() -> BinaryBackingQualification {
    BinaryBackingQualification::Disabled {
        reason: BinaryBackingDisableReason::Unqualified { detail: "baseline" },
    }
}
