//! Read-only viewport revision comparison presentation engine.
//!
//! Consumes authoritative [`usd_model::SemanticComparisonResult`] payloads
//! persisted in Turso, builds deterministic overlay plans, acquires read-only
//! baseline geometry in the background, and manages non-destructive live mesh
//! overrides, translucent `Before` ghosts, exact ghost picking, and bounded
//! residency leases.

mod acquisition;
mod filter;
mod overlay;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use bevy::asset::{Assets, Handle};
use bevy::mesh::Mesh;
use bevy::prelude::*;
use usd_model::SemanticComparisonResult;
use viewport_protocol::{
    ComparisonAvailabilitySummary, ComparisonLegendRole, ComparisonPresentationIntent,
    ComparisonPresentationMode, ComparisonPresentationReadModel, ComparisonSide,
    HistoricalBimProperty, HistoricalGeometryAvailabilityStatus, HistoricalSelectionReadModel,
};

use acquisition::ComparisonAcquisitionRequest;
pub(crate) use acquisition::ComparisonAcquisitionRuntime;
use filter::{BeforeGhostRequest, ComparisonOverlayPlan, build_comparison_overlay_plan};
pub(crate) use overlay::{ComparisonGhostSet, ComparisonLiveStyleSet};

use crate::history::graph::TursoCacheExecutor;
use crate::semantic::store::SEMANTIC_CACHE_RELATIVE_PATH;
use crate::viewport::presentation::PresentationOverlaySet;
use crate::viewport::rendering::scene::SceneAnchorIndex;

const MAX_RESIDENT_GHOST_MESHES: usize = 512;
const MAX_RESIDENT_GHOST_BYTES: usize = 128 * 1024 * 1024;
const MAX_AVAILABILITY_REASONS: usize = 64;
const COMPARISON_UNAVAILABLE_REASON: &str =
    "Authoritative comparison snapshot is unavailable; refresh comparison first.";
const LOADING_BASELINE_GEOMETRY_REASON: &str = "Loading baseline historical geometry.";

/// Initializes all resources required by the read-only viewport comparison
/// presentation engine.
pub(crate) fn install_comparison_presentation_resources(app: &mut App) {
    app.init_resource::<ComparisonPresentationState>()
        .init_resource::<ComparisonAcquisitionRuntime>();
    overlay::init_overlay_resources(app);
}

/// Registers the background acquisition drain, live styling, ghost sync,
/// overlay pick consumption, and read-model publication systems.
pub(crate) fn install_comparison_presentation_systems(app: &mut App) {
    app.add_systems(
        Update,
        acquisition::drain_comparison_acquisition_results
            .after(crate::api::ViewportBridgeSet::ApplyCommands)
            .before(PresentationOverlaySet::ProductStyle),
    );
    overlay::install_overlay_systems(app);
}

/// Bounded in-memory residency registry for historical comparison ghost meshes.
///
/// Identical mesh geometry across occurrences (identified by `blake3` vertex
/// and index digest) reuses a single `Handle<Mesh>` in `Assets<Mesh>`. All
/// leases are released immediately on cancel, exit, comparison switch, or
/// stage activation reset.
#[derive(Debug, Default)]
struct ComparisonLeaseRegistry {
    mesh_handles: HashMap<[u8; 32], (Handle<Mesh>, usize)>,
    total_bytes: usize,
}

impl ComparisonLeaseRegistry {
    fn acquire_mesh(
        &mut self,
        digest: [u8; 32],
        estimated_bytes: usize,
        mesh: Mesh,
        meshes: &mut Assets<Mesh>,
    ) -> Option<Handle<Mesh>> {
        if let Some((existing, _)) = self.mesh_handles.get(&digest) {
            return Some(existing.clone());
        }
        if self.mesh_handles.len() >= MAX_RESIDENT_GHOST_MESHES
            || self.total_bytes.saturating_add(estimated_bytes) > MAX_RESIDENT_GHOST_BYTES
        {
            return None;
        }
        let handle = meshes.add(mesh);
        self.total_bytes = self.total_bytes.saturating_add(estimated_bytes);
        self.mesh_handles
            .insert(digest, (handle.clone(), estimated_bytes));
        Some(handle)
    }

    fn release_all(&mut self) {
        self.mesh_handles.clear();
        self.total_bytes = 0;
    }

    fn resident_mesh_count(&self) -> usize {
        self.mesh_handles.len()
    }

    fn resident_bytes(&self) -> usize {
        self.total_bytes
    }
}

struct ResidentGhostMesh {
    prim_path: String,
    mesh_digest: [u8; 32],
    mesh_handle: Handle<Mesh>,
    world_transform: Mat4,
}

struct ResidentGhostOccurrence {
    parts: Vec<ResidentGhostMesh>,
}

/// Authoritative backend state for read-only viewport revision comparison.
#[derive(Resource, Default)]
pub(crate) struct ComparisonPresentationState {
    generation: u64,
    stage_generation: u64,
    active_intent: Option<ComparisonPresentationIntent>,
    active_comparison: Option<Arc<SemanticComparisonResult>>,
    active_plan: Option<ComparisonOverlayPlan>,
    availability: ComparisonAvailabilitySummary,
    historical_selection: Option<HistoricalSelectionReadModel>,
    dirty_read_model: bool,
    live_overrides_dirty: bool,
    ghosts_dirty: bool,
    last_packed_route_active: bool,
    last_solari_supported: bool,
    leases: ComparisonLeaseRegistry,
    acquired_ghosts: BTreeMap<String, ResidentGhostOccurrence>,
    historical_properties: BTreeMap<String, Vec<HistoricalBimProperty>>,
    unavailable_occurrences: BTreeMap<String, String>,
    active_cancel_token: Option<Arc<AtomicBool>>,
}

impl ComparisonPresentationState {
    /// Returns `true` when a comparison presentation intent is currently active.
    pub(crate) fn is_active(&self) -> bool {
        self.active_intent.is_some()
    }

    /// Clears any active read-only historical occurrence selection (for example
    /// when the user transitions to a live scene selection) and returns the
    /// updated read model only when a historical selection was cleared.
    pub(crate) fn clear_historical_selection(&mut self) -> Option<ComparisonPresentationReadModel> {
        self.historical_selection.take()?;
        Some(self.read_model())
    }

    /// Applies or clears a viewport comparison presentation intent.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn accept_intent(
        &mut self,
        intent: Option<ComparisonPresentationIntent>,
        stage_generation: u64,
        project_root: Option<&Path>,
        stage_relative_path: Option<PathBuf>,
        solari_supported: bool,
        packed_route_active: bool,
        acquisition_runtime: Option<&ComparisonAcquisitionRuntime>,
    ) -> ComparisonPresentationReadModel {
        self.cancel_active_acquisition();
        self.generation = self.generation.saturating_add(1);
        self.stage_generation = stage_generation;
        self.dirty_read_model = false;
        self.last_packed_route_active = packed_route_active;
        self.last_solari_supported = solari_supported;

        let Some(intent) = intent else {
            self.clear_runtime_state();
            return ComparisonPresentationReadModel::inactive(self.generation);
        };

        let same_comparison = self.active_comparison.as_ref().is_some_and(|existing| {
            existing.identity.to_canonical_key() == intent.comparison_identity_key
                && existing.identity.baseline_revision_id == intent.baseline_revision_id
                && existing.identity.target_revision_id == intent.target_revision_id
        });

        let comparison = if same_comparison {
            self.active_comparison.clone()
        } else {
            self.clear_runtime_state();
            load_authoritative_comparison(project_root, &intent)
        };

        let Some(comparison) = comparison else {
            self.active_intent = Some(intent);
            self.active_comparison = None;
            self.active_plan = None;
            self.availability = ComparisonAvailabilitySummary {
                status: HistoricalGeometryAvailabilityStatus::Unavailable,
                resolved_before_occurrences: 0,
                missing_before_occurrences: 0,
                missing_reasons: vec![COMPARISON_UNAVAILABLE_REASON.to_owned()],
                packed_route_active,
                solari_supported,
            };
            self.live_overrides_dirty = true;
            self.ghosts_dirty = true;
            return self.read_model();
        };

        let plan = build_comparison_overlay_plan(&comparison, &intent);

        if let Some(selected) = &self.historical_selection
            && (!same_comparison
                || !plan
                    .occurrences_by_key
                    .contains_key(&selected.occurrence_key))
        {
            self.historical_selection = None;
        }

        let uncached_requests: Vec<BeforeGhostRequest> = plan
            .before_ghosts
            .iter()
            .filter(|req| {
                !self.acquired_ghosts.contains_key(&req.occurrence_key)
                    && !self
                        .unavailable_occurrences
                        .contains_key(&req.occurrence_key)
            })
            .cloned()
            .collect();

        self.active_intent = Some(intent.clone());
        self.active_comparison = Some(comparison);
        self.active_plan = Some(plan);
        self.live_overrides_dirty = true;
        self.ghosts_dirty = true;

        if uncached_requests.is_empty() {
            self.recompute_availability(packed_route_active, solari_supported);
        } else if let (Some(root), Some(runtime)) = (project_root, acquisition_runtime) {
            let cancel_token = Arc::new(AtomicBool::new(false));
            let request = ComparisonAcquisitionRequest {
                comparison_generation: self.generation,
                stage_generation,
                project_root: root.to_path_buf(),
                stage_relative_path,
                baseline_revision_id: intent.baseline_revision_id.clone(),
                requests: uncached_requests.clone(),
                cancelled: Arc::clone(&cancel_token),
            };
            if runtime.submit(request) {
                self.active_cancel_token = Some(cancel_token);
                self.recompute_availability(packed_route_active, solari_supported);
            } else {
                for item in &uncached_requests {
                    self.unavailable_occurrences.insert(
                        item.occurrence_key.clone(),
                        "Historical geometry worker is unavailable.".to_owned(),
                    );
                }
                self.recompute_availability(packed_route_active, solari_supported);
            }
        } else {
            for item in &uncached_requests {
                self.unavailable_occurrences.insert(
                    item.occurrence_key.clone(),
                    "Historical baseline repository is unavailable for geometry acquisition."
                        .to_owned(),
                );
            }
            self.recompute_availability(packed_route_active, solari_supported);
        }

        self.read_model()
    }

    /// Selects or clears a read-only historical occurrence for inspection.
    pub(crate) fn select_historical_occurrence(
        &mut self,
        occurrence_key: Option<String>,
        side: Option<ComparisonSide>,
        scene_index: &SceneAnchorIndex,
    ) -> Result<ComparisonPresentationReadModel, String> {
        let Some(key) = occurrence_key else {
            self.historical_selection = None;
            return Ok(self.read_model());
        };
        let Some(plan) = &self.active_plan else {
            return Err("No active comparison presentation.".to_owned());
        };
        let Some(detail) = plan.occurrences_by_key.get(&key) else {
            return Err("Requested comparison occurrence was not found.".to_owned());
        };

        let selected_side = side.unwrap_or(detail.default_side);
        let (source_revision_id, prim_path) = match selected_side {
            ComparisonSide::Before => {
                let Some(baseline_path) = detail.baseline_prim_path.clone() else {
                    return Err(
                        "Requested occurrence does not exist in the baseline revision.".to_owned(),
                    );
                };
                (plan.baseline_revision_id.clone(), baseline_path)
            }
            ComparisonSide::After => {
                let Some(target_path) = detail.target_prim_path.clone() else {
                    return Err(
                        "Requested occurrence does not exist in the target revision.".to_owned(),
                    );
                };
                (plan.target_revision_id.clone(), target_path)
            }
        };
        let linked_current_anchor = filter::resolve_linked_current_anchor(
            detail.legend_role,
            detail.target_prim_path.as_deref(),
            scene_index,
        );

        let properties = self
            .historical_properties
            .get(&key)
            .cloned()
            .filter(|props| !props.is_empty())
            .unwrap_or_else(|| detail.metadata_properties.clone());

        let (geometry_available, geometry_unavailable_reason) = match selected_side {
            ComparisonSide::Before => {
                if self.acquired_ghosts.contains_key(&key) {
                    (true, None)
                } else if let Some(reason) = self.unavailable_occurrences.get(&key) {
                    (false, Some(reason.clone()))
                } else {
                    (
                        false,
                        Some("Historical geometry for this occurrence is unavailable.".to_owned()),
                    )
                }
            }
            ComparisonSide::After => {
                if linked_current_anchor.is_some() {
                    (true, None)
                } else {
                    (
                        false,
                        Some(
                            "Current stage geometry for this occurrence is unavailable.".to_owned(),
                        ),
                    )
                }
            }
        };

        let selection = HistoricalSelectionReadModel {
            comparison_identity_key: plan.comparison_identity_key.clone(),
            side: selected_side,
            source_revision_id,
            occurrence_key: detail.occurrence_key.clone(),
            engineering_key: detail.engineering_key.clone(),
            display_name: detail.display_name.clone(),
            prim_path,
            legend_role: detail.legend_role,
            categories: detail.categories,
            linked_current_anchor,
            geometry_available,
            geometry_unavailable_reason,
            read_only: true,
            properties,
        };
        selection
            .validate()
            .map_err(|error| format!("Invalid historical selection state: {error}"))?;
        self.historical_selection = Some(selection);
        Ok(self.read_model())
    }

    /// Cancels in-flight work, releases all resident ghost leases, and retires
    /// comparison presentation when a stage reloads or switches.
    pub(crate) fn reset_for_activation(&mut self, activation_generation: u64) {
        let was_active = self.is_active();
        self.cancel_active_acquisition();
        self.generation = self.generation.saturating_add(1);
        self.stage_generation = activation_generation;
        self.clear_runtime_state();
        if was_active {
            self.dirty_read_model = true;
        }
    }

    /// Recomputes honest geometry availability strictly over the active plan's
    /// requested `Before` ghosts using the cumulative same-comparison cache.
    fn recompute_availability(&mut self, packed_route_active: bool, solari_supported: bool) {
        let before_ghosts = self
            .active_plan
            .as_ref()
            .map_or(&[][..], |plan| plan.before_ghosts.as_slice());
        if before_ghosts.is_empty() {
            self.availability = ComparisonAvailabilitySummary {
                status: HistoricalGeometryAvailabilityStatus::Complete,
                resolved_before_occurrences: 0,
                missing_before_occurrences: 0,
                missing_reasons: Vec::new(),
                packed_route_active,
                solari_supported,
            };
            return;
        }

        let mut resolved = 0_u32;
        let mut unavailable = 0_u32;
        let mut pending = 0_u32;
        let mut reasons = Vec::new();

        for ghost in before_ghosts {
            if self.acquired_ghosts.contains_key(&ghost.occurrence_key) {
                resolved = resolved.saturating_add(1);
            } else if let Some(reason) = self.unavailable_occurrences.get(&ghost.occurrence_key) {
                unavailable = unavailable.saturating_add(1);
                push_unique_reason(&mut reasons, reason.clone());
            } else {
                pending = pending.saturating_add(1);
            }
        }

        let missing = unavailable.saturating_add(pending);
        if pending > 0 {
            push_unique_reason(&mut reasons, LOADING_BASELINE_GEOMETRY_REASON.to_owned());
        }

        let status = if missing == 0 {
            HistoricalGeometryAvailabilityStatus::Complete
        } else if resolved > 0 {
            HistoricalGeometryAvailabilityStatus::Partial
        } else {
            HistoricalGeometryAvailabilityStatus::Unavailable
        };

        self.availability = ComparisonAvailabilitySummary {
            status,
            resolved_before_occurrences: resolved,
            missing_before_occurrences: missing,
            missing_reasons: reasons,
            packed_route_active,
            solari_supported,
        };
    }

    /// Builds the authoritative read model for the current comparison state.
    pub(crate) fn read_model(&self) -> ComparisonPresentationReadModel {
        ComparisonPresentationReadModel {
            active: self.active_intent.clone(),
            supported_modes: vec![
                ComparisonPresentationMode::Before,
                ComparisonPresentationMode::Overlay,
                ComparisonPresentationMode::After,
            ],
            read_only_guaranteed: true,
            generation: self.generation,
            availability: self.availability.clone(),
            historical_selection: self.historical_selection.clone(),
            legend: ComparisonLegendRole::default_legend(),
        }
    }

    fn refresh_historical_selection_after_acquisition(&mut self) {
        let Some(selection) = self.historical_selection.as_mut() else {
            return;
        };
        if selection.side != ComparisonSide::Before {
            return;
        }
        let key = &selection.occurrence_key;
        if let Some(properties) = self.historical_properties.get(key)
            && !properties.is_empty()
        {
            selection.properties = properties.clone();
        }
        if self.acquired_ghosts.contains_key(key) {
            selection.geometry_available = true;
            selection.geometry_unavailable_reason = None;
        } else if let Some(reason) = self.unavailable_occurrences.get(key) {
            selection.geometry_available = false;
            selection.geometry_unavailable_reason = Some(reason.clone());
        }
    }

    fn cancel_active_acquisition(&mut self) {
        if let Some(token) = self.active_cancel_token.take() {
            token.store(true, Ordering::Release);
        }
    }

    fn clear_runtime_state(&mut self) {
        self.active_intent = None;
        self.active_comparison = None;
        self.active_plan = None;
        self.availability = ComparisonAvailabilitySummary::default();
        self.historical_selection = None;
        self.acquired_ghosts.clear();
        self.historical_properties.clear();
        self.unavailable_occurrences.clear();
        self.leases.release_all();
        self.live_overrides_dirty = true;
        self.ghosts_dirty = true;
    }
}

fn push_unique_reason(reasons: &mut Vec<String>, reason: String) {
    if reasons.len() < MAX_AVAILABILITY_REASONS && !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn load_authoritative_comparison(
    project_root: Option<&Path>,
    intent: &ComparisonPresentationIntent,
) -> Option<Arc<SemanticComparisonResult>> {
    let project_root = project_root?;
    let database_path = project_root.join(SEMANTIC_CACHE_RELATIVE_PATH);
    let mut executor = TursoCacheExecutor::new()?;
    match executor.load_cached_comparison_by_key(&database_path, &intent.comparison_identity_key) {
        Ok(Some(result)) => {
            if result.identity.baseline_revision_id != intent.baseline_revision_id
                || result.identity.target_revision_id != intent.target_revision_id
            {
                bevy::log::warn!(
                    target: "comparison::presentation",
                    "cached comparison revision endpoints do not match requested intent"
                );
                return None;
            }
            Some(Arc::new(result))
        }
        Ok(None) => None,
        Err(error) => {
            bevy::log::warn!(
                target: "comparison::presentation",
                error = %error,
                "failed to load authoritative comparison snapshot from Turso"
            );
            None
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/integration/comparison_presentation.rs"]
mod tests;
