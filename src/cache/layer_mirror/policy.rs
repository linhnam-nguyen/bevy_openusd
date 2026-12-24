//! Deterministic binary-backing qualification policy and guarded runtime
//! capability owner.
//!
//! Evaluates recorded qualification evidence against owner-approved benefit
//! and cost thresholds using a strict fail-closed decision order. Until
//! complete end-to-end qualification evidence is recorded and approved for the
//! active OpenUSD pin, recipe, and context, the runtime capability remains
//! disabled and all production read/warm paths stay on canonical `.usda`.

use serde::Serialize;
use usd_bevy::live::{BINARY_BACKING_RECIPE_ID, LAYER_MIRROR_CONTEXT_ID};

const BINARY_BACKING_POLICY_VERSION: u16 = 1;
const OPENUSD_QUALIFIED_PIN_REV: &str = "29e87dd149aba54dd9f2bd400bf86e9504d46dfc";
const DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES: usize = 32 * 1024;

/// Working-tree cleanliness state used to gate derived binary-mirror lookup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WorktreeState {
    Clean,
    Dirty,
}

/// Structured explanation for why persistent binary-mirror backing is disabled.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub(crate) enum BinaryBackingDisableReason {
    Unqualified {
        detail: String,
    },
    MissingFunctionalProofs {
        detail: String,
    },
    UnsupportedEnvironment {
        detail: String,
    },
    RegressionDetected {
        detail: String,
    },
    MissingApprovedThresholds,
    InsufficientSamples {
        observed: usize,
        required: usize,
    },
    CostPolicyExceeded {
        detail: String,
    },
    NoMaterialBenefit {
        readiness_reduction_pct: f64,
        peak_heap_reduction_pct: f64,
    },
}

/// Qualified runtime scope for persistent binary-mirror warming and lookup.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(crate) struct BinaryBackingProfile {
    policy_version: u16,
    recipe_id: String,
    context_id: String,
    openusd_pin_rev: String,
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
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum BinaryBackingQualification {
    Eligible(BinaryBackingProfile),
    Disabled {
        policy_version: u16,
        recipe_id: String,
        context_id: String,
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
            Self::Disabled { reason, .. } => Some(reason),
            Self::Eligible(_) => None,
        }
    }
}

/// Owner-approved statistical benefit and cost thresholds required to enable
/// persistent binary-mirror backing.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
struct QualificationThresholds {
    min_samples: usize,
    min_readiness_wall_reduction_pct: f64,
    min_peak_heap_reduction_pct: f64,
    max_save_regen_ratio: f64,
    max_disk_footprint_ratio: f64,
}

impl QualificationThresholds {
    /// Returns the owner-approved qualification thresholds.
    fn owner_approved_defaults() -> Self {
        Self {
            min_samples: 7,
            min_readiness_wall_reduction_pct: 25.0,
            min_peak_heap_reduction_pct: 20.0,
            max_save_regen_ratio: 2.0,
            max_disk_footprint_ratio: 1.5,
        }
    }

    /// Validates that sample counts and floating-point limits are finite and
    /// well-formed.
    fn is_valid(&self) -> bool {
        self.min_samples > 0
            && self.min_readiness_wall_reduction_pct.is_finite()
            && self.min_readiness_wall_reduction_pct >= 0.0
            && self.min_peak_heap_reduction_pct.is_finite()
            && self.min_peak_heap_reduction_pct >= 0.0
            && self.max_save_regen_ratio.is_finite()
            && self.max_save_regen_ratio > 0.0
            && self.max_disk_footprint_ratio.is_finite()
            && self.max_disk_footprint_ratio > 0.0
    }
}

/// Comparable measurement and correctness evidence evaluated to decide whether
/// persistent binary-mirror backing qualifies for runtime activation.
#[derive(Clone, Debug, PartialEq, Serialize)]
struct QualificationEvidence {
    openusd_pin_rev: String,
    recipe_id: String,
    context_id: String,
    platform_supported: bool,
    functional_proofs_complete: bool,
    missing_proof_detail: Option<String>,
    regression_detail: Option<String>,
    comparable_samples: usize,
    baseline_readiness_median_ms: f64,
    candidate_readiness_median_ms: f64,
    baseline_peak_heap_median_bytes: f64,
    candidate_peak_heap_median_bytes: f64,
    save_usda_median_ms: f64,
    regen_usdc_median_ms: f64,
    canonical_usda_total_bytes: u64,
    mirror_disk_total_bytes: u64,
    candidate_profile: BinaryBackingProfile,
}

/// Evaluates qualification evidence against approved thresholds using a strict
/// fail-closed decision order.
fn qualify_binary_backing(
    evidence: &QualificationEvidence,
    thresholds: Option<&QualificationThresholds>,
) -> BinaryBackingQualification {
    if !evidence.functional_proofs_complete {
        if evidence.comparable_samples == 0 && evidence.missing_proof_detail.is_none() {
            return disabled(BinaryBackingDisableReason::Unqualified {
                detail: "no_end_to_end_qualification_evidence_recorded".to_owned(),
            });
        }
        return disabled(BinaryBackingDisableReason::MissingFunctionalProofs {
            detail: evidence
                .missing_proof_detail
                .clone()
                .unwrap_or_else(|| "incomplete_functional_proofs".to_owned()),
        });
    }

    if let Some(detail) = unsupported_environment_detail(evidence) {
        return disabled(BinaryBackingDisableReason::UnsupportedEnvironment { detail });
    }

    if let Some(detail) = &evidence.regression_detail {
        return disabled(BinaryBackingDisableReason::RegressionDetected {
            detail: detail.clone(),
        });
    }

    let Some(thresholds) = thresholds.filter(|t| t.is_valid()) else {
        return disabled(BinaryBackingDisableReason::MissingApprovedThresholds);
    };

    if evidence.comparable_samples < thresholds.min_samples {
        return disabled(BinaryBackingDisableReason::InsufficientSamples {
            observed: evidence.comparable_samples,
            required: thresholds.min_samples,
        });
    }

    if !has_valid_measurement_baselines(evidence) {
        return disabled(BinaryBackingDisableReason::MissingFunctionalProofs {
            detail: "non_finite_or_non_positive_measurement_baseline".to_owned(),
        });
    }

    let save_regen_ratio = evidence.regen_usdc_median_ms / evidence.save_usda_median_ms;
    let disk_ratio =
        evidence.mirror_disk_total_bytes as f64 / evidence.canonical_usda_total_bytes as f64;
    if !save_regen_ratio.is_finite() || save_regen_ratio > thresholds.max_save_regen_ratio {
        return disabled(BinaryBackingDisableReason::CostPolicyExceeded {
            detail: format!(
                "save_regen_ratio={save_regen_ratio:.3} exceeds max={:.3}",
                thresholds.max_save_regen_ratio
            ),
        });
    }
    if !disk_ratio.is_finite() || disk_ratio > thresholds.max_disk_footprint_ratio {
        return disabled(BinaryBackingDisableReason::CostPolicyExceeded {
            detail: format!(
                "disk_footprint_ratio={disk_ratio:.3} exceeds max={:.3}",
                thresholds.max_disk_footprint_ratio
            ),
        });
    }

    let readiness_reduction_pct = ((evidence.baseline_readiness_median_ms
        - evidence.candidate_readiness_median_ms)
        / evidence.baseline_readiness_median_ms)
        * 100.0;
    let peak_heap_reduction_pct = ((evidence.baseline_peak_heap_median_bytes
        - evidence.candidate_peak_heap_median_bytes)
        / evidence.baseline_peak_heap_median_bytes)
        * 100.0;

    if readiness_reduction_pct >= thresholds.min_readiness_wall_reduction_pct
        || peak_heap_reduction_pct >= thresholds.min_peak_heap_reduction_pct
    {
        BinaryBackingQualification::Eligible(evidence.candidate_profile.clone())
    } else {
        disabled(BinaryBackingDisableReason::NoMaterialBenefit {
            readiness_reduction_pct,
            peak_heap_reduction_pct,
        })
    }
}

/// Evaluates the recorded qualification evidence for the compiled runtime
/// environment.
pub(crate) fn active_binary_backing_qualification() -> BinaryBackingQualification {
    qualify_binary_backing(
        &recorded_qualification_evidence(),
        Some(&QualificationThresholds::owner_approved_defaults()),
    )
}

fn disabled(reason: BinaryBackingDisableReason) -> BinaryBackingQualification {
    BinaryBackingQualification::Disabled {
        policy_version: BINARY_BACKING_POLICY_VERSION,
        recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
        context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
        reason,
    }
}

fn unsupported_environment_detail(evidence: &QualificationEvidence) -> Option<String> {
    if !evidence.platform_supported {
        return Some("platform_not_supported".to_owned());
    }
    if evidence.openusd_pin_rev != OPENUSD_QUALIFIED_PIN_REV {
        return Some(format!(
            "openusd_pin_mismatch: observed={} expected={OPENUSD_QUALIFIED_PIN_REV}",
            evidence.openusd_pin_rev
        ));
    }
    if evidence.recipe_id != BINARY_BACKING_RECIPE_ID {
        return Some(format!(
            "recipe_id_mismatch: observed={} expected={BINARY_BACKING_RECIPE_ID}",
            evidence.recipe_id
        ));
    }
    if evidence.context_id != LAYER_MIRROR_CONTEXT_ID {
        return Some(format!(
            "context_id_mismatch: observed={} expected={LAYER_MIRROR_CONTEXT_ID}",
            evidence.context_id
        ));
    }
    if !evidence.candidate_profile.matches_runtime_environment() {
        return Some("candidate_profile_environment_mismatch".to_owned());
    }
    None
}

fn has_valid_measurement_baselines(evidence: &QualificationEvidence) -> bool {
    evidence.baseline_readiness_median_ms.is_finite()
        && evidence.baseline_readiness_median_ms > 0.0
        && evidence.candidate_readiness_median_ms.is_finite()
        && evidence.candidate_readiness_median_ms >= 0.0
        && evidence.baseline_peak_heap_median_bytes.is_finite()
        && evidence.baseline_peak_heap_median_bytes > 0.0
        && evidence.candidate_peak_heap_median_bytes.is_finite()
        && evidence.candidate_peak_heap_median_bytes >= 0.0
        && evidence.save_usda_median_ms.is_finite()
        && evidence.save_usda_median_ms > 0.0
        && evidence.regen_usdc_median_ms.is_finite()
        && evidence.regen_usdc_median_ms >= 0.0
        && evidence.canonical_usda_total_bytes > 0
}

fn recorded_qualification_evidence() -> QualificationEvidence {
    QualificationEvidence {
        openusd_pin_rev: OPENUSD_QUALIFIED_PIN_REV.to_owned(),
        recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
        context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
        platform_supported: true,
        functional_proofs_complete: false,
        missing_proof_detail: None,
        regression_detail: None,
        comparable_samples: 0,
        baseline_readiness_median_ms: 0.0,
        candidate_readiness_median_ms: 0.0,
        baseline_peak_heap_median_bytes: 0.0,
        candidate_peak_heap_median_bytes: 0.0,
        save_usda_median_ms: 0.0,
        regen_usdc_median_ms: 0.0,
        canonical_usda_total_bytes: 0,
        mirror_disk_total_bytes: 0,
        candidate_profile: BinaryBackingProfile {
            policy_version: BINARY_BACKING_POLICY_VERSION,
            recipe_id: BINARY_BACKING_RECIPE_ID.to_owned(),
            context_id: LAYER_MIRROR_CONTEXT_ID.to_owned(),
            openusd_pin_rev: OPENUSD_QUALIFIED_PIN_REV.to_owned(),
            min_layer_source_bytes: DEFAULT_MIN_QUALIFIED_LAYER_SOURCE_BYTES,
            allow_dirty_worktree_owned: true,
            allow_historical_materialized_owned: true,
        },
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/project/cache/binary_backing_qualification_tests.rs"]
pub(super) mod tests;
