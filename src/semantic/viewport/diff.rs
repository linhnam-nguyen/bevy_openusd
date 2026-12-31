use std::path::PathBuf;
use std::sync::Arc;

use bevy::prelude::Resource;
use usd_diff::{DiffSummary, StageDiff, TypedDiffConfig};
use usd_model::{
    ComparisonSummary, DerivedSemanticIndex, SemanticComparisonResult, SemanticSnapshot,
    SnapshotId, SnapshotSource,
};
use viewport_protocol::{BimPropertyDiffReadModel, SceneAnchor};

use crate::semantic::store::{ComparisonLoadSource, get_or_compute_comparison_result};

/// Working-vs-baseline comparison state for diagnostics and BIM diff reads.
///
/// The BIM property-diff API accepts only a baseline whose source is an
/// explicit Git commit. The manual capture methods remain for the existing
/// diagnostics panel and are intentionally not eligible for BIM diff styling.
#[derive(Resource, Default)]
pub(crate) struct SemanticDiffState {
    baseline: Option<Arc<SemanticSnapshot>>,
    working: Option<Arc<SemanticSnapshot>>,
    session_id: Option<u64>,
    diff: Option<StageDiff>,
    baseline_derived: Option<Arc<DerivedSemanticIndex>>,
    working_derived: Option<Arc<DerivedSemanticIndex>>,
    typed_diff: Option<Arc<SemanticComparisonResult>>,
    typed_diff_error: Option<String>,
    cache_database_path: Option<PathBuf>,
}

impl SemanticDiffState {
    pub(crate) fn reset_for_activation(&mut self) {
        self.baseline = None;
        self.working = None;
        self.session_id = None;
        self.diff = None;
        self.baseline_derived = None;
        self.working_derived = None;
        self.typed_diff = None;
        self.typed_diff_error = None;
        self.cache_database_path = None;
    }

    pub(crate) fn update_working(
        &mut self,
        session_id: u64,
        snapshot: impl Into<Arc<SemanticSnapshot>>,
    ) {
        let snapshot = snapshot.into();
        if self.session_id != Some(session_id) {
            self.baseline = None;
            self.diff = None;
            self.baseline_derived = None;
            self.working_derived = None;
            self.typed_diff = None;
            self.typed_diff_error = None;
            self.cache_database_path = None;
            self.session_id = Some(session_id);
        }
        self.working = Some(snapshot);
        self.recompute();
    }

    pub(crate) fn update_working_derived(
        &mut self,
        session_id: u64,
        derived: Arc<DerivedSemanticIndex>,
        cache_database_path: Option<PathBuf>,
    ) {
        if self.session_id != Some(session_id) {
            self.baseline = None;
            self.working = None;
            self.diff = None;
            self.baseline_derived = None;
            self.typed_diff = None;
            self.typed_diff_error = None;
            self.session_id = Some(session_id);
        }
        self.working_derived = Some(derived);
        self.cache_database_path = cache_database_path;
        self.recompute_typed();
    }

    pub(crate) fn clear_working_derived(&mut self) {
        self.working_derived = None;
        self.typed_diff = None;
        self.typed_diff_error = None;
    }

    /// Temporarily detach the working derived index handle when it matches
    /// `expected` so an incremental in-place updater can avoid cloning when no
    /// comparison baseline retains a reference to the same `Arc`.
    pub(super) fn take_matching_working_derived(
        &mut self,
        expected: &Arc<DerivedSemanticIndex>,
    ) -> Option<Arc<DerivedSemanticIndex>> {
        if self
            .working_derived
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, expected))
        {
            self.working_derived.take()
        } else {
            None
        }
    }

    /// Reinstall a previously detached working derived index without triggering
    /// a comparison recompute (used when an incremental update falls back).
    pub(super) fn restore_working_derived_slot(&mut self, derived: Arc<DerivedSemanticIndex>) {
        self.working_derived = Some(derived);
    }

    /// Flushes any deferred pure-transform derived-index updates on demand and
    /// captures the current working snapshot and derived index as the baseline.
    pub(crate) fn capture_baseline_from_world(world: &mut bevy::prelude::World) -> bool {
        super::sync::try_flush_deferred_derived_transforms(world, true);
        world.resource_mut::<Self>().capture_baseline()
    }

    pub(crate) fn capture_baseline(&mut self) -> bool {
        if self.working.is_none() && self.working_derived.is_none() {
            return false;
        }
        self.baseline = self.working.as_ref().map(Arc::clone);
        self.baseline_derived = self.working_derived.as_ref().map(Arc::clone);
        self.recompute();
        self.recompute_typed();
        true
    }

    /// Installs a materialized Git semantic snapshot as the session baseline.
    /// Working snapshots and arbitrary path-derived snapshots are rejected.
    pub(crate) fn set_git_baseline(&mut self, snapshot: SemanticSnapshot) -> bool {
        if !matches!(snapshot.source, SnapshotSource::GitCommit { .. }) {
            return false;
        }
        self.baseline = Some(Arc::new(snapshot));
        self.baseline_derived = None;
        self.typed_diff = None;
        self.typed_diff_error = None;
        self.recompute();
        true
    }

    pub(crate) fn bim_property_diff(
        &self,
        selection: &[SceneAnchor],
    ) -> Option<BimPropertyDiffReadModel> {
        let baseline = self.baseline.as_ref()?;
        let working = self.working.as_ref()?;
        crate::comparison::property_diff(baseline.as_ref(), working.as_ref(), selection)
    }

    pub(crate) fn clear_baseline(&mut self) {
        self.baseline = None;
        self.diff = None;
        self.baseline_derived = None;
        self.typed_diff = None;
        self.typed_diff_error = None;
    }

    pub(crate) fn has_working_snapshot(&self) -> bool {
        self.working.is_some()
    }

    pub(crate) fn has_baseline(&self) -> bool {
        self.baseline.is_some() || self.baseline_derived.is_some()
    }

    pub(super) fn has_derived_baseline(&self) -> bool {
        self.baseline_derived.is_some()
    }

    pub(crate) fn summary(&self) -> Option<DiffSummary> {
        self.diff.as_ref().map(|diff| diff.summary)
    }

    pub(crate) fn stage_diff(&self) -> Option<&StageDiff> {
        self.diff.as_ref()
    }

    pub(crate) fn baseline_snapshot_id(&self) -> Option<&SnapshotId> {
        self.baseline.as_ref().map(|snapshot| &snapshot.snapshot_id)
    }

    pub(crate) fn typed_summary(&self) -> Option<&ComparisonSummary> {
        self.typed_diff.as_ref().map(|diff| &diff.summary)
    }

    pub(crate) fn typed_diff_error(&self) -> Option<&str> {
        self.typed_diff_error.as_deref()
    }

    fn recompute(&mut self) {
        self.diff = self
            .baseline
            .as_ref()
            .zip(self.working.as_ref())
            .map(|(baseline, working)| usd_diff::compare(baseline, working));
    }

    fn recompute_typed(&mut self) {
        let (Some(baseline), Some(working)) = (
            self.baseline_derived.as_ref(),
            self.working_derived.as_ref(),
        ) else {
            self.typed_diff = None;
            self.typed_diff_error = None;
            return;
        };

        let config = TypedDiffConfig::default();
        let outcome = if !Arc::ptr_eq(baseline, working)
            && baseline.index_id != working.index_id
            && !baseline.provenance.is_dirty_working
            && !working.provenance.is_dirty_working
            && let Some(db_path) = self.cache_database_path.as_deref()
            && tokio::runtime::Handle::try_current().is_err()
        {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => match runtime.block_on(get_or_compute_comparison_result(
                    db_path, baseline, working, &config,
                )) {
                    Ok(load) => {
                        match &load.source {
                            ComparisonLoadSource::CachedTurso => {
                                bevy::log::debug!(
                                    target: "semantic_diff",
                                    "[semantic-diff] reused cached derived comparison baseline={} target={}",
                                    baseline.index_id.to_hex(),
                                    working.index_id.to_hex(),
                                );
                            }
                            ComparisonLoadSource::ComputedIntoTurso => {
                                bevy::log::debug!(
                                    target: "semantic_diff",
                                    "[semantic-diff] computed and cached derived comparison baseline={} target={}",
                                    baseline.index_id.to_hex(),
                                    working.index_id.to_hex(),
                                );
                            }
                            ComparisonLoadSource::CanonicalFallback { reason } => {
                                bevy::log::warn!(
                                    target: "semantic_diff",
                                    "[semantic-diff] derived comparison fell back to canonical compute: {reason}"
                                );
                            }
                        }
                        Ok(load.result)
                    }
                    Err(error) => Err(format!("{error:#}")),
                },
                Err(runtime_error) => {
                    bevy::log::warn!(
                        target: "semantic_diff",
                        "[semantic-diff] failed to build tokio runtime for comparison cache: {runtime_error}; computing in memory"
                    );
                    usd_diff::compare_derived_indices(baseline, working, &config)
                        .map_err(|error| error.to_string())
                }
            }
        } else {
            usd_diff::compare_derived_indices(baseline, working, &config)
                .map_err(|error| error.to_string())
        };

        match outcome {
            Ok(result) => {
                self.typed_diff = Some(Arc::new(result));
                self.typed_diff_error = None;
            }
            Err(error) => {
                bevy::log::warn!(
                    target: "semantic_diff",
                    "[semantic-diff] derived comparison failed: {error}"
                );
                self.typed_diff = None;
                self.typed_diff_error = Some(error);
            }
        }
    }
}
