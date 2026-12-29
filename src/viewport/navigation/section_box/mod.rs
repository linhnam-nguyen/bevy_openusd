//! One renderer-owned Section Box state for the authoritative selection set.
//!
//! I1.6 owns the selection correlation, aggregate bounds, and renderer-only
//! clipping representation. Visualization, gizmo interaction, and material
//! clipping consume this state without authoring scene data.

use std::collections::HashSet;

use bevy::camera::primitives::Aabb;
use bevy::ecs::hierarchy::Children;
use bevy::ecs::system::SystemParam;
use bevy::mesh::{morph::MeshMorphWeights, skinning::SkinnedMesh};
use bevy::prelude::*;
use usd_bevy::route::{gpu_instancing::UsdInstancedDraw, instancer::UsdPrototypePart};
use usd_bevy::{UsdLocalExtent, UsdMeshSubsetPart, UsdPointOccurrence};
use viewport_protocol::SceneAnchor;

use crate::viewport::navigation::selection::{
    ProjectedWorldBounds, SelectedRenderableProjection, SelectedTargets,
};
use crate::viewport::presentation::ViewerSettingsState;
use crate::viewport::rendering::residency::GeneratedLodSource;
use crate::viewport::rendering::scene::SceneAnchorIndex;

mod bounds;
pub(crate) mod clipping;
pub(crate) mod crop;
mod face;
mod gizmo;
mod pose;
mod tracking;
mod visualization;

pub(crate) use bounds::aggregate_selection_bounds;
pub(crate) use clipping::{
    OverlayClipCandidate, SectionClipDiagnostics, SectionClipMaterial, SectionClipProjectionState,
    SectionClipUnderlyingMaterial, register_embedded_shaders, sync_section_box_clipping,
};
pub(crate) use face::{SectionBoxFace, SectionBoxFaceDrag, resize_section_box_face};
pub(crate) use gizmo::{
    CropGizmoTarget, SectionBoxGizmoTarget, capture_section_box_gizmo_transform,
    sync_section_box_gizmo_target,
};
pub(crate) use pose::SectionBoxPoseAuthority;
use pose::{fit_transform, next_bounds_context_generation, next_section_box_pose};
pub(crate) use tracking::selected_renderable_entities;
use tracking::{reconcile_tracked_renderables, should_reconcile_section_box};
pub(crate) use visualization::draw_section_box;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SectionBoxBounds {
    pub(crate) min: Vec3,
    pub(crate) max: Vec3,
}

impl SectionBoxBounds {
    fn include(&mut self, other: Self) {
        self.min = self.min.min(other.min);
        self.max = self.max.max(other.max);
    }

    fn contains(&self, other: Self) -> bool {
        self.min.cmple(other.min).all() && self.max.cmpge(other.max).all()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SectionBoxClipPlanes {
    /// Planes use `dot(normal, world_position) + offset >= 0` as the kept side.
    /// I1.6 derives the six planes from the aggregate box transform, including
    /// the user-adjusted rotation captured from the renderer gizmo.
    pub(crate) planes: [Vec4; 6],
}

/// Marks only the currently selected renderable descendants whose bound
/// changes can invalidate the aggregate Section Box.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SectionBoxTrackedRenderable;

impl Default for SectionBoxClipPlanes {
    fn default() -> Self {
        Self {
            planes: [Vec4::ZERO; 6],
        }
    }
}

#[derive(Resource, Debug, Clone, PartialEq)]
pub(crate) struct SectionBoxState {
    /// The authoritative user setting, retained even when no target is visible.
    pub(crate) enabled: bool,
    /// Effective visibility is false when the setting is enabled but the
    /// authoritative selection has no resolved renderable bounds.
    pub(crate) visible: bool,
    pub(crate) targets: Vec<SceneAnchor>,
    context_targets: Option<(u64, Vec<SceneAnchor>)>,
    pub(crate) transform: Transform,
    pub(crate) bounds: Option<SectionBoxBounds>,
    pub(crate) clip_planes: SectionBoxClipPlanes,
    pub(crate) pose_authority: SectionBoxPoseAuthority,
    pub(crate) revision: u64,
    /// Generation of the authoritative fitted-bounds context represented by
    /// the current aggregate box. User manipulation does not change it.
    pub(crate) bounds_context_generation: u64,
    pub(crate) face_drag: Option<SectionBoxFaceDrag>,
    tracked_renderables: HashSet<Entity>,
    resolved_targets: Vec<Option<Entity>>,
    selection_revision: Option<u64>,
    scene_revision: u64,
    resident_binding_revision: u64,
    projection_bounds_generation: u64,
    pub(crate) idle_fast_path_count: u64,
    pub(crate) selection_resolution_count: u64,
}

impl Default for SectionBoxState {
    fn default() -> Self {
        Self {
            enabled: false,
            visible: false,
            targets: Vec::new(),
            context_targets: None,
            transform: Transform::IDENTITY,
            bounds: None,
            clip_planes: SectionBoxClipPlanes::default(),
            pose_authority: SectionBoxPoseAuthority::AutoFit,
            revision: 0,
            bounds_context_generation: 0,
            face_drag: None,
            tracked_renderables: HashSet::new(),
            resolved_targets: Vec::new(),
            selection_revision: None,
            scene_revision: 0,
            resident_binding_revision: 0,
            projection_bounds_generation: 0,
            idle_fast_path_count: 0,
            selection_resolution_count: 0,
        }
    }
}

impl SectionBoxState {
    pub(crate) fn set_context_targets(&mut self, targets: Vec<SceneAnchor>, stage: u64) {
        self.context_targets = Some((stage, targets));
    }

    pub(crate) fn has_context_targets(&self) -> bool {
        self.context_targets.is_some()
    }

    /// Clears the derived box while preserving the authoritative enabled flag.
    /// The next selection or scene update will refit it from current bounds.
    pub(crate) fn reset_geometry(&mut self) {
        self.visible = false;
        self.transform = Transform::IDENTITY;
        self.bounds = None;
        self.clip_planes = SectionBoxClipPlanes::default();
        self.pose_authority = SectionBoxPoseAuthority::AutoFit;
        self.face_drag = None;
    }
}

/// Representation-change signals used to invalidate or recover an active
/// contextual section even when resident binding revisions do not advance.
#[derive(SystemParam)]
pub(crate) struct ContextualRepresentationChanges<'w, 's> {
    removed_meshes: RemovedComponents<'w, 's, Mesh3d>,
    added_meshes: Query<'w, 's, Entity, Added<Mesh3d>>,
    added_unsupported: Query<
        'w,
        's,
        Entity,
        Or<(
            Added<GeneratedLodSource>,
            Added<SkinnedMesh>,
            Added<MeshMorphWeights>,
            Added<UsdPointOccurrence>,
            Added<UsdInstancedDraw>,
            Added<UsdPrototypePart>,
            Added<UsdMeshSubsetPart>,
        )>,
    >,
    removed_lod: RemovedComponents<'w, 's, GeneratedLodSource>,
    removed_skinned: RemovedComponents<'w, 's, SkinnedMesh>,
    removed_morphed: RemovedComponents<'w, 's, MeshMorphWeights>,
    removed_point_occurrence: RemovedComponents<'w, 's, UsdPointOccurrence>,
    removed_instanced_draw: RemovedComponents<'w, 's, UsdInstancedDraw>,
    removed_prototype_part: RemovedComponents<'w, 's, UsdPrototypePart>,
    removed_subset_part: RemovedComponents<'w, 's, UsdMeshSubsetPart>,
}

impl ContextualRepresentationChanges<'_, '_> {
    fn drain_any_changed(&mut self) -> bool {
        let removed_mesh = self.removed_meshes.read().count() > 0;
        let removed_lod = self.removed_lod.read().count() > 0;
        let removed_skinned = self.removed_skinned.read().count() > 0;
        let removed_morphed = self.removed_morphed.read().count() > 0;
        let removed_point = self.removed_point_occurrence.read().count() > 0;
        let removed_instanced = self.removed_instanced_draw.read().count() > 0;
        let removed_prototype = self.removed_prototype_part.read().count() > 0;
        let removed_subset = self.removed_subset_part.read().count() > 0;
        removed_mesh
            || !self.added_meshes.is_empty()
            || !self.added_unsupported.is_empty()
            || removed_lod
            || removed_skinned
            || removed_morphed
            || removed_point
            || removed_instanced
            || removed_prototype
            || removed_subset
    }
}

/// Reconciles one aggregate box after authoritative selection, scene-index, or
/// renderable-bound changes. No entity is spawned and no USD data is authored.
#[allow(clippy::type_complexity)]
pub(crate) fn sync_section_box_state(
    settings: Res<ViewerSettingsState>,
    selection: Res<SelectedTargets>,
    scene_index: Res<SceneAnchorIndex>,
    projection: Option<Res<SelectedRenderableProjection>>,
    stage_info: Option<Res<crate::viewport::stage::StageInfo>>,
    mut state: ResMut<SectionBoxState>,
    changed_tracked_renderables: Query<
        Entity,
        (
            With<SectionBoxTrackedRenderable>,
            Or<(
                Added<Mesh3d>,
                Changed<Mesh3d>,
                Added<GlobalTransform>,
                Changed<GlobalTransform>,
                Added<Aabb>,
                Changed<Aabb>,
                Added<UsdLocalExtent>,
                Changed<UsdLocalExtent>,
            )>,
        ),
    >,
    mut removed_tracked_renderables: RemovedComponents<SectionBoxTrackedRenderable>,
    mut contextual_changes: ContextualRepresentationChanges,
    tracked_entities: Query<Entity, With<SectionBoxTrackedRenderable>>,
    mut commands: Commands,
    renderables: Query<(
        Option<&GlobalTransform>,
        Option<&Children>,
        Option<&Mesh3d>,
        Option<&Aabb>,
        Option<&UsdLocalExtent>,
    )>,
    contextual_renderables: Query<bounds::ContextualRenderableItem<'_>>,
) {
    let stage = stage_info
        .as_ref()
        .map_or(0, |stage| stage.activation_generation);
    let enabled = settings.section_box_enabled();
    if !enabled
        || state
            .context_targets
            .as_ref()
            .is_some_and(|(generation, _)| *generation != stage)
    {
        state.context_targets = None;
    }
    let contextual = state
        .context_targets
        .as_ref()
        .map(|(_, targets)| targets.clone());
    let requested = contextual.as_ref().unwrap_or(&selection.0.targets);
    // The existing selected projection is valid only for the confirmed selection.
    let projection = if contextual.is_some() {
        None
    } else {
        projection
    };
    let scene_revision = scene_index.revision();
    let resident_binding_revision = scene_index.resident_binding_revision();
    let selection_revision = selection.revision();
    let projection_bounds_generation = projection
        .as_ref()
        .map_or(state.projection_bounds_generation, |projection| {
            projection.bounds_generation()
        });
    let selection_changed = state.targets != *requested
        || (contextual.is_none()
            && state
                .selection_revision
                .map_or(!requested.is_empty(), |revision| {
                    revision != selection_revision
                }));
    let scene_revision_changed = state.scene_revision != scene_revision
        || state.resident_binding_revision != resident_binding_revision;
    let enabled_changed = state.enabled != enabled;
    let contextual_representation_changed = contextual_changes.drain_any_changed();
    let relevant_bounds_changed = if projection.is_some() {
        state.projection_bounds_generation != projection_bounds_generation
    } else {
        !changed_tracked_renderables.is_empty()
            || removed_tracked_renderables.read().next().is_some()
            || (contextual.is_some() && contextual_representation_changed)
    };
    let (targets, resolved_targets, actual_tracked_renderables, tracking_changed) =
        if selection_changed || scene_revision_changed || relevant_bounds_changed || enabled_changed
        {
            let targets = requested.clone();
            if projection.is_some() {
                (targets, Vec::new(), HashSet::new(), false)
            } else {
                state.selection_resolution_count =
                    state.selection_resolution_count.saturating_add(1);
                let resolved_targets = targets
                    .iter()
                    .map(|target| scene_index.resolve(target))
                    .collect::<Vec<_>>();
                let actual_tracked_renderables = tracked_entities.iter().collect::<HashSet<_>>();
                let tracking_changed = actual_tracked_renderables != state.tracked_renderables;
                (
                    targets,
                    resolved_targets,
                    actual_tracked_renderables,
                    tracking_changed,
                )
            }
        } else if projection.is_some() {
            state.idle_fast_path_count = state.idle_fast_path_count.saturating_add(1);
            return;
        } else {
            let targets = requested.clone();
            state.selection_resolution_count = state.selection_resolution_count.saturating_add(1);
            let resolved_targets = targets
                .iter()
                .map(|target| scene_index.resolve(target))
                .collect::<Vec<_>>();
            let actual_tracked_renderables = tracked_entities.iter().collect::<HashSet<_>>();
            let tracking_changed = actual_tracked_renderables != state.tracked_renderables;
            (
                targets,
                resolved_targets,
                actual_tracked_renderables,
                tracking_changed,
            )
        };
    let resolution_changed = state.resolved_targets != resolved_targets;
    if !should_reconcile_section_box(
        selection_changed,
        resolution_changed,
        scene_revision_changed,
        relevant_bounds_changed,
        tracking_changed,
        enabled_changed,
    ) {
        return;
    }

    let next_tracked_renderables = if enabled && projection.is_none() {
        selected_renderable_entities(&targets, &scene_index, &renderables)
    } else {
        HashSet::new()
    };
    let tracked_set_changed = state.tracked_renderables != next_tracked_renderables;
    if !selection_changed
        && !resolution_changed
        && !relevant_bounds_changed
        && !tracked_set_changed
        && !enabled_changed
        && !(contextual.is_some() && scene_revision_changed)
    {
        state.resolved_targets = resolved_targets;
        state.selection_revision = Some(selection_revision);
        state.scene_revision = scene_revision;
        state.resident_binding_revision = resident_binding_revision;
        state.projection_bounds_generation = projection_bounds_generation;
        reconcile_tracked_renderables(
            &mut commands,
            &actual_tracked_renderables,
            &next_tracked_renderables,
        );
        return;
    }

    let next_bounds = enabled
        .then(|| {
            projection.as_ref().map_or_else(
                || {
                    if contextual.is_some() {
                        bounds::contextual_bounds(&targets, &scene_index, &contextual_renderables)
                    } else {
                        aggregate_selection_bounds(&targets, &scene_index, &renderables)
                    }
                },
                |projection| projection.aggregate_bounds().map(projected_bounds),
            )
        })
        .flatten();
    let next_visible = enabled && !targets.is_empty() && next_bounds.is_some();
    let force_auto_fit =
        selection_changed || resolution_changed || scene_revision_changed || enabled_changed;
    let next_pose = next_section_box_pose(
        state.transform,
        state.clip_planes,
        state.pose_authority,
        next_visible,
        next_bounds,
        force_auto_fit,
    );
    state.bounds_context_generation = next_bounds_context_generation(
        state.bounds_context_generation,
        state.pose_authority,
        state.bounds,
        next_visible,
        force_auto_fit,
        next_bounds,
    );

    let clipping_changed = state.enabled != enabled
        || state.visible != next_visible
        || state.targets != targets
        || state.transform != next_pose.transform
        || state.clip_planes != next_pose.clip_planes
        || state.pose_authority != next_pose.authority
        || tracked_set_changed
        || state.resolved_targets != resolved_targets;
    if clipping_changed {
        state.revision = state.revision.saturating_add(1);
    }
    state.enabled = enabled;
    state.visible = next_visible;
    state.targets = targets;
    state.transform = next_pose.transform;
    state.bounds = next_bounds;
    state.clip_planes = next_pose.clip_planes;
    state.pose_authority = next_pose.authority;
    state.tracked_renderables = next_tracked_renderables.clone();
    state.resolved_targets = resolved_targets;
    state.selection_revision = Some(selection_revision);
    state.scene_revision = scene_revision;
    state.resident_binding_revision = resident_binding_revision;
    state.projection_bounds_generation = projection_bounds_generation;
    reconcile_tracked_renderables(
        &mut commands,
        &actual_tracked_renderables,
        &next_tracked_renderables,
    );
}

fn projected_bounds(bounds: ProjectedWorldBounds) -> SectionBoxBounds {
    SectionBoxBounds {
        min: bounds.min,
        max: bounds.max,
    }
}

impl SectionBoxClipPlanes {
    pub(super) fn from_bounds(bounds: SectionBoxBounds) -> Self {
        Self::from_transform(fit_transform(bounds))
    }

    pub(crate) fn from_transform(transform: Transform) -> Self {
        let half_extents = transform.scale.abs() * 0.5;
        let axes = [
            transform.rotation * Vec3::X,
            transform.rotation * Vec3::Y,
            transform.rotation * Vec3::Z,
        ];
        let center = transform.translation;

        let plane =
            |normal: Vec3, point: Vec3| Vec4::new(normal.x, normal.y, normal.z, -normal.dot(point));

        Self {
            planes: [
                plane(axes[0], center - axes[0] * half_extents.x),
                plane(-axes[0], center + axes[0] * half_extents.x),
                plane(axes[1], center - axes[1] * half_extents.y),
                plane(-axes[1], center + axes[1] * half_extents.y),
                plane(axes[2], center - axes[2] * half_extents.z),
                plane(-axes[2], center + axes[2] * half_extents.z),
            ],
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/section_box/tests.rs"]
mod tests;
