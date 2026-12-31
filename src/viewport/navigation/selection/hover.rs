//! Renderer-local hover target tracking.
//!
//! Pointer motion remains an input detail. This module resolves only the
//! nearest changed target into a stable [`SceneAnchor`] for presentation.

use std::collections::VecDeque;

use super::hierarchy_focus::{FocusDirection, FocusScope, HierarchyHoverFocus};
use super::rectangle_frame::{FrameRevision, FrameRoute, FrameSources};
use super::rectangle_selection::RectangleSources;
use super::rectangle_transaction::{Execution, RectangleWork, publish_rectangle};
use bevy::camera::primitives::MeshAabb;
use bevy::ecs::hierarchy::ChildOf;
use bevy::mesh::{Indices, PrimitiveTopology, VertexAttributeValues};
use bevy::pbr::MeshMaterial3d;
use bevy::picking::mesh_picking::ray_cast::{
    MeshRayCast, MeshRayCastSettings, RayCastBackfaces, RayMeshHit,
};
use bevy::prelude::*;
use bevy::render::render_resource::Face;
use usd_bevy::route::gpu_instancing::GpuPointPicker;
use viewport_protocol::SceneAnchor;
use viewport_protocol::viewport::interaction::SelectionOperation;

use crate::cache::render_derivative::RenderDerivativeIndex;

use crate::viewport::navigation::input::navigation::{GestureEdge, GesturePhase, PickGestureKind};
use crate::viewport::navigation::input::{
    HostUiInputCapture, ViewerInteractionGate, ViewportNavigationInput,
};
use crate::viewport::navigation::section_box::{
    SectionBoxState, SectionClipMaterial, SectionClipProjectionState,
};
use crate::viewport::presentation::ViewportCommandInbox;
use crate::viewport::presentation::queues::CommandOrigin;
use crate::viewport::rendering::scene::SceneAnchorIndex;
use viewport_protocol::viewport::interaction::{InteractionStamp, RectangleSelectionIntent};

/// Neutral marker allowing presentation overlays (such as historical comparison
/// ghosts) to participate in exact ray picking without importing product
/// modules into generic viewport selection.
#[derive(Component, Clone, Copy, Debug, Default)]
pub(crate) struct OverlayPickTarget;

/// Nearest hovered presentation overlay resolved during exact ray picking.
#[derive(Resource, Default, Debug, Clone)]
pub(crate) struct HoveredOverlayPick {
    entity: Option<Entity>,
    world_point: Option<[f32; 3]>,
}

/// One completed click targeting a presentation overlay rather than a live
/// editable scene anchor.
#[derive(Debug, Clone)]
pub(crate) struct OverlayPickEvent {
    pub(crate) entity: Entity,
    pub(crate) world_point: [f32; 3],
    pub(crate) origin: CommandOrigin,
}

/// Single-slot handoff from generic click resolution to the active overlay owner.
#[derive(Resource, Default, Debug, Clone)]
pub(crate) struct ClickedOverlayPick {
    pending: Option<OverlayPickEvent>,
}

impl ClickedOverlayPick {
    pub(crate) fn take(&mut self) -> Option<OverlayPickEvent> {
        self.pending.take()
    }
}

fn clear_hovered_overlay(hovered: Option<&mut HoveredOverlayPick>) {
    if let Some(hovered) = hovered {
        hovered.entity = None;
        hovered.world_point = None;
    }
}

fn set_hovered_overlay(
    hovered: Option<&mut HoveredOverlayPick>,
    entity: Entity,
    world_point: [f32; 3],
) {
    if let Some(hovered) = hovered {
        hovered.entity = Some(entity);
        hovered.world_point = Some(world_point);
    }
}

fn pick_nearest_overlay(
    targets: &Query<
        (Entity, &Mesh3d, &GlobalTransform, &InheritedVisibility),
        With<OverlayPickTarget>,
    >,
    ray: Ray3d,
    meshes: &Assets<Mesh>,
    section_clip: Option<&SectionClipProjectionState>,
    clipped: &Query<&MeshMaterial3d<SectionClipMaterial>>,
    clip_materials: Option<&Assets<SectionClipMaterial>>,
) -> Option<(Entity, f32)> {
    let mut nearest: Option<(Entity, f32)> = None;
    for (entity, mesh3d, transform, visibility) in targets {
        if !visibility.get() || section_clip.is_some_and(|clip| clip.is_excluded(entity)) {
            continue;
        }
        let Some(mesh) = meshes.get(&mesh3d.0) else {
            continue;
        };
        let clipped_mat = clipped
            .get(entity)
            .ok()
            .and_then(|handle| clip_materials.and_then(|assets| assets.get(&handle.0)));
        let hit = nearest_section_clip_triangle(ray, mesh, transform, None, |point| {
            section_clip.is_none_or(|clip| clip.keeps_occurrence_point(entity, point))
                && clipped_mat.is_none_or(|mat| mat.extension.keeps_world_point(point))
        });
        if let Ok(Some(distance)) = hit
            && nearest.is_none_or(|(_, best)| distance < best)
        {
            nearest = Some((entity, distance));
        }
    }
    nearest
}

/// Current renderer-local hover target and the inputs used for its last pick.
///
/// The cache fields are deliberately renderer-local. Only `anchor` is read by
/// the presentation system, and raw pointer coordinates never cross the
/// viewport protocol a second time.
#[derive(Resource, Debug, Default, Clone)]
pub(crate) struct HoveredTarget {
    pub(crate) anchor: Option<SceneAnchor>,
    hierarchy_focus: HierarchyHoverFocus,
    pub(crate) raw_hit: Option<viewport_protocol::viewport::interaction::GeometricHit>,
    surface_normal: Option<Vec3>,
    surface_entity: Option<Entity>,
    surface_triangle: Option<u32>,
    pick_valid: bool,
    pick_ray: Option<Ray3d>,
    last_pointer_position: Option<Vec2>,
    last_viewport_size: Option<Vec2>,
    last_camera_local: Option<Transform>,
    last_camera_global: Option<Transform>,
    last_clip_from_view: Option<Mat4>,
    last_camera_viewport_size: Option<Vec2>,
    last_focused: Option<bool>,
    last_scene_revision: Option<u64>,
    last_visual_context: Option<usd_bevy::VisualContextId>,
    last_gpu_representation: Option<u64>,
    last_section_clip_revision: Option<u64>,
    last_caps_revision: Option<u64>,
    last_click_sequence: Option<u64>,
    pending_gpu_point_pick: Option<(u64, f32)>,
    /// Every observed render-view change increments this epoch. A V0→V1→V0
    /// round trip is still stale, even when the final matrices compare equal.
    last_pick_view: Option<PickViewStamp>,
    pick_view_epoch: u64,
    pick_view_changed: bool,
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/selection/pick_outcome_tests.rs"]
mod pick_outcome_tests;

enum PickOutcome<'a> {
    Hit(&'a viewport_protocol::viewport::interaction::GeometricHit),
    Miss,
    Pending,
    Unavailable,
}

impl HoveredTarget {
    fn pick_outcome(&self) -> PickOutcome<'_> {
        if self.pending_gpu_point_pick.is_some() {
            return PickOutcome::Pending;
        }
        if !self.pick_valid {
            return PickOutcome::Unavailable;
        }
        match self.raw_hit.as_ref() {
            Some(hit) => PickOutcome::Hit(hit),
            None => PickOutcome::Miss,
        }
    }

    pub(crate) fn logical_hover_group(
        &self,
        scene_revision: u64,
        provider: &crate::viewport::rendering::scene::CurrentHierarchyProjection,
    ) -> Option<viewport_protocol::HierarchyGroupHover> {
        let PickOutcome::Hit(hit) = self.pick_outcome() else {
            return None;
        };
        let members = self
            .hierarchy_focus
            .group_members(scene_revision, &hit.anchor, provider)?;
        let node_id = self.hierarchy_focus.group_id()?.clone();
        let availability = if members.is_ok() {
            viewport_protocol::HierarchyGroupHoverAvailability::Available
        } else {
            viewport_protocol::HierarchyGroupHoverAvailability::Unavailable
        };
        Some(viewport_protocol::HierarchyGroupHover {
            source: provider.source(),
            node_id,
            availability,
        })
    }

    pub(crate) fn group_hover_members(
        &self,
        scene_revision: u64,
        provider: &crate::viewport::rendering::scene::CurrentHierarchyProjection,
    ) -> Option<&[SceneAnchor]> {
        // Pending or unavailable picks never authorize aggregate highlights.
        let PickOutcome::Hit(hit) = self.pick_outcome() else {
            return None;
        };
        self.hierarchy_focus
            .group_members(scene_revision, &hit.anchor, provider)?
            .ok()
    }

    pub(crate) fn current_view_revision(&self, stamp: Option<PickViewStamp>) -> Option<u64> {
        (stamp.is_some() && self.last_pick_view == stamp).then_some(self.pick_view_epoch)
    }

    pub(crate) fn completed_hit(
        &self,
    ) -> Option<&viewport_protocol::viewport::interaction::GeometricHit> {
        if self.last_focused == Some(true) && self.last_click_sequence.is_none() {
            if let PickOutcome::Hit(hit) = self.pick_outcome() {
                return Some(hit);
            }
        }
        None
    }
}

/// The entire ray-defining context, not only the stream/scene generation.
/// A click is never reinterpreted under a later camera or presentation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PickViewStamp {
    camera: Entity,
    world_from_view: Mat4,
    camera_local: Transform,
    clip_from_view: Mat4,
    pending_clip_from_view: Option<Mat4>,
    logical_viewport: Vec2,
    physical_viewport: Option<(UVec2, UVec2)>,
    gpu_representation: Option<u64>,
    section_box_revision: Option<u64>,
    section_clip_revision: Option<u64>,
}

pub(crate) fn pick_view_stamp(
    entity: Entity,
    camera: &Camera,
    camera_global: &GlobalTransform,
    camera_local: &Transform,
    projection: Option<&Projection>,
    gpu_representation: Option<u64>,
    section_box_revision: Option<u64>,
    section_clip_revision: Option<u64>,
) -> Option<PickViewStamp> {
    let viewport = camera.logical_viewport_size()?;
    Some(PickViewStamp {
        camera: entity,
        world_from_view: camera_global.to_matrix(),
        camera_local: *camera_local,
        clip_from_view: camera.clip_from_view(),
        pending_clip_from_view: projection.map(|projection| projection.get_clip_from_view()),
        logical_viewport: viewport,
        physical_viewport: camera
            .viewport
            .as_ref()
            .map(|viewport| (viewport.physical_position, viewport.physical_size)),
        gpu_representation,
        section_box_revision,
        section_clip_revision,
    })
}

/// Pure acceptance guard used by both the front-pointer hover query and the
/// final command boundary. Fail closed if a view cannot be resolved.
fn current_click_view(
    click: &QueuedPickIntent,
    current: Option<PickViewStamp>,
    epoch: u64,
    generation: u64,
    scene_revision: u64,
) -> bool {
    current == Some(click.view_stamp)
        && click.view_epoch == epoch
        && click.generation == generation
        && click.scene_revision == scene_revision
}

#[derive(Clone)]
struct QueuedPickIntent {
    sequence: u64,
    pointer: Vec2,
    viewport_size: Vec2,
    generation: u64,
    scene_revision: u64,
    /// Captured when the renderer first observes this release intent.
    view_stamp: PickViewStamp,
    view_epoch: u64,
    operation: SelectionOperation,
    rectangle: Option<RectangleSelectionIntent>,
    kind: PickGestureKind,
    stamp: InteractionStamp,
    source_revision: Option<FrameRevision>,
    origin: CommandOrigin,
}

/// A press is a gesture started in one observed view. A later release cannot
/// reinterpret its starting pointer in a different view, even for box picks.
#[derive(Clone)]
struct StampedPress {
    edge: GestureEdge,
    view_stamp: PickViewStamp,
    view_epoch: u64,
    scene_revision: u64,
    stamp: InteractionStamp,
    source_revision: Option<FrameRevision>,
    origin: CommandOrigin,
}

impl StampedPress {
    fn is_current(
        &self,
        view: PickViewStamp,
        view_epoch: u64,
        generation: u64,
        scene_revision: u64,
        input_viewport: Vec2,
    ) -> bool {
        self.view_stamp == view
            && self.view_epoch == view_epoch
            && self.edge.generation == generation
            && self.scene_revision == scene_revision
            && self.edge.viewport_size == input_viewport
    }
}

#[derive(Resource, Default)]
pub(crate) struct PointClick {
    press: Option<StampedPress>,
    pending: VecDeque<QueuedPickIntent>,
    pub(super) rectangle_work: RectangleWork,
    next_sequence: u64,
    input_epoch: u64,
}

impl PointClick {
    pub(crate) fn has_ordered_work(&self, input_epoch: u64) -> bool {
        self.input_epoch == input_epoch && (self.press.is_some() || !self.pending.is_empty())
    }

    fn take_front_rectangle(&mut self) -> Option<QueuedPickIntent> {
        if self
            .pending
            .front()
            .is_some_and(|intent| intent.rectangle.is_some())
        {
            self.pending.pop_front()
        } else {
            None
        }
    }

    /// This must run on *every* Update, not only when the input queue has
    /// edges. Otherwise V0 press -> silent V1 camera change -> V1 release
    /// can issue a point or Ctrl/Command box selection in the wrong view.
    fn discard_stale_press(
        &mut self,
        view: PickViewStamp,
        epoch: u64,
        generation: u64,
        scene_revision: u64,
        input_viewport: Vec2,
    ) {
        if self.press.as_ref().is_some_and(|press| {
            !press.is_current(view, epoch, generation, scene_revision, input_viewport)
        }) {
            self.press = None;
            bevy::log::debug!(
                target: "viewport::selection",
                "discarded held primary press after camera/view, scene, or viewport change"
            );
        }
    }
}

/// Preserve each release intent independently from the current (possibly
/// already released) button level, then wait for its own hover/pick query.
/// At most one queued tap drives hover at a time, so packed GPU readbacks
/// cannot silently turn a previous tap into a later cursor's selection.
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_point_click(
    mut input: ResMut<ViewportNavigationInput>,
    mut hovered: ResMut<HoveredTarget>,
    index: Res<SceneAnchorIndex>,
    capture: Option<Res<HostUiInputCapture>>,
    inbox: Option<ResMut<ViewportCommandInbox>>,
    gate: ViewerInteractionGate,
    mut click: ResMut<PointClick>,
    cameras: Query<
        (
            Entity,
            &Camera,
            &GlobalTransform,
            &Transform,
            Option<&Projection>,
        ),
        With<Camera3d>,
    >,
    gpu_picker: Option<Res<GpuPointPicker>>,
    section_box: Option<Res<SectionBoxState>>,
    section_clip: Option<Res<SectionClipProjectionState>>,
    rectangle: (
        RectangleSources,
        super::rectangle_visibility::VisibilitySources,
        FrameSources,
        bevy::ecs::system::SystemChangeTick,
        Option<ResMut<crate::viewport::presentation::ViewportEventOutbox>>,
    ),
    selection: Res<super::SelectedTargets>,
    (mut interaction, controller): (
        Option<ResMut<crate::viewport::navigation::interaction::InteractionState>>,
        crate::viewport::navigation::interaction::ControllerAuthority,
    ),
    stage_info: Option<Res<crate::viewport::stage::StageInfo>>,
    hierarchy_and_overlays: (
        Option<Res<crate::viewport::rendering::scene::CurrentHierarchyProjection>>,
        Option<Res<HoveredOverlayPick>>,
        Option<ResMut<ClickedOverlayPick>>,
    ),
) {
    let (hierarchy, hovered_overlay, mut clicked_overlay) = hierarchy_and_overlays;
    let (rectangle_sources, visibility, frame_sources, frame_tick, mut outbox) = rectangle;
    let head = click
        .pending
        .front()
        .filter(|next| next.rectangle.is_some())
        .map(|next| next.sequence);
    click.rectangle_work.retain(head);
    let steps = input.take_hierarchy_steps();
    if let Some(trial) = visibility.trial.as_ref() {
        trial.retain(
            click
                .pending
                .front()
                .filter(|next| next.rectangle.is_some_and(|intent| intent.visible_only))
                .map(|next| next.sequence),
        );
    }
    if click.input_epoch != input.primary_epoch() {
        hovered.hierarchy_focus.clear();
        click.rectangle_work.retire();
        if let Some(trial) = visibility.trial.as_ref() {
            trial.retain(None);
        }
        click.input_epoch = input.primary_epoch();
        click.press = None;
        click.pending.clear();
    }
    let (edges, overflowed) = input.take_selection_edges();
    if overflowed
        || gate.locked()
        || !input.pick_admitted()
        || !input.can_resolve_pick()
        || capture
            .as_ref()
            .is_some_and(|capture| capture.wants_pointer)
    {
        hovered.hierarchy_focus.clear();
        click.rectangle_work.retire();
        hovered.anchor = None;
        if let Some(trial) = visibility.trial.as_ref() {
            trial.retain(None);
        }
        click.press = None;
        click.pending.clear();
        return;
    }
    let Some(mut inbox) = inbox else { return };
    // The chained hover system observes each camera/view change before this
    // consumer. Its monotonic epoch prevents V0→V1→V0 stale acceptance.
    let view = cameras
        .single()
        .ok()
        .and_then(|(entity, camera, transform, local, projection)| {
            pick_view_stamp(
                entity,
                camera,
                transform,
                local,
                projection,
                gpu_picker.as_deref().map(GpuPointPicker::view_revision),
                section_box
                    .as_ref()
                    .filter(|state| state.enabled)
                    .map(|state| state.revision),
                section_clip
                    .as_deref()
                    .map(SectionClipProjectionState::pick_revision),
            )
        });
    let Some(view) = view.filter(|view| hovered.last_pick_view == Some(*view)) else {
        click.press = None;
        click.pending.clear();
        return;
    };
    // A held press must be invalidated even if this Update contained zero
    // button edges. The queued-release guard alone does not cover box drags.
    click.discard_stale_press(
        view,
        hovered.pick_view_epoch,
        input.generation,
        index.revision(),
        input.viewport_size,
    );
    // A view transition and a release can arrive between two observations.
    // Neither host has an event-time camera token. Drop ambiguous edges
    // rather than assigning the current frame's camera to those releases.
    if hovered.pick_view_changed && !edges.is_empty() {
        click.press = None;
        bevy::log::debug!(target: "viewport::selection", "discarded input edges on a changing pick view");
    }
    let edges = if hovered.pick_view_changed {
        Vec::new()
    } else {
        edges
    };
    let scope = FocusScope {
        session: interaction
            .as_ref()
            .and_then(|state| state.subscriber_session().cloned()),
        stage_generation: stage_info
            .as_ref()
            .map_or(0, |stage| stage.activation_generation),
        scene_revision: index.revision(),
        stream_generation: input.generation,
    };
    let pending = matches!(hovered.pick_outcome(), PickOutcome::Pending);
    let raw = match hovered.pick_outcome() {
        PickOutcome::Hit(hit) => Some(hit.anchor.clone()),
        _ => None,
    };
    let can_step = edges.is_empty()
        && click.pending.is_empty()
        && click.press.is_none()
        && input.idle_for_actions()
        && !capture
            .as_ref()
            .is_some_and(|capture| capture.wants_keyboard);
    if let Some(provider) = hierarchy.as_deref() {
        if !pending {
            let point = raw
                .as_ref()
                .is_some_and(|anchor| index.is_point_target(anchor));
            // Step only an already observed chain; a stale Tab cannot promote a new hit.
            if can_step
                && !steps.is_empty()
                && raw
                    .as_ref()
                    .is_some_and(|anchor| hovered.hierarchy_focus.matches(&scope, anchor, provider))
            {
                for reverse in steps {
                    if let Err(error) = hovered.hierarchy_focus.step_qualified_point(
                        &scope,
                        raw.as_ref(),
                        provider,
                        if reverse {
                            FocusDirection::Child
                        } else {
                            FocusDirection::Parent
                        },
                        point,
                        Some(&index),
                    ) {
                        bevy::log::warn!(
                            target: "viewport::selection",
                            ?error,
                            "Hierarchy focus step unavailable"
                        );
                    }
                }
            }
            let focus = hovered
                .hierarchy_focus
                .synchronize_qualified_point(&scope, raw.as_ref(), provider, point, Some(&index))
                .ok()
                .flatten()
                .cloned();
            hovered.hierarchy_focus.resolve_group(provider, &index);
            hovered.anchor = focus.filter(|anchor| {
                index.contains_logical_anchor(anchor) || index.is_point_target(anchor)
            });
        } else {
            hovered.anchor = None;
        }
    } else {
        hovered.hierarchy_focus.clear();
        hovered.anchor = raw.clone().filter(|anchor| {
            index.contains_logical_anchor(anchor) || index.is_point_target(anchor)
        });
    }
    // No geometry metadata traversal while idle. Keep a monotonic proof for
    // all in-flight presses and rectangle FIFO intents, not ordinary hover.
    let active_revisions = click
        .press
        .iter()
        .filter_map(|press| press.source_revision)
        .chain(
            click
                .pending
                .iter()
                .filter(|next| {
                    next.rectangle.is_some()
                        || next.kind == PickGestureKind::Context
                        || input.surface_pick_active()
                })
                .filter_map(|next| next.source_revision),
        );
    let canonical_active = active_revisions
        .clone()
        .any(|proof| proof.route == FrameRoute::Canonical);
    let resident_active = active_revisions
        .clone()
        .any(|proof| proof.route == FrameRoute::Resident);
    // Only new presses request a new proof; an old press keeps its route even
    // if modifiers change before release. Multiple FIFO gestures can coexist.
    let new_through = edges.iter().any(|edge| {
        edge.phase == GesturePhase::Press
            && !edge.modifiers.alt
            && edge.kind != PickGestureKind::Context
            && !input.surface_pick_active()
    });
    let new_visible = edges.iter().any(|edge| {
        edge.phase == GesturePhase::Press
            && (edge.modifiers.alt
                || edge.kind == PickGestureKind::Context
                || input.surface_pick_active())
    });
    click.rectangle_work.observe(
        &frame_sources,
        canonical_active,
        resident_active,
        new_through,
        new_visible,
    );
    let stamp_for = |gesture_revision| InteractionStamp {
        stage_generation: stage_info
            .as_ref()
            .map_or(0, |stage| stage.activation_generation),
        hierarchy_revision: hierarchy
            .as_ref()
            .map_or(0, |projection| projection.revision()),
        scene_revision: index.revision(),
        stream_generation: input.generation,
        camera_revision: hovered.pick_view_epoch,
        selection_revision: selection.revision(),
        gesture_revision,
    };
    for edge in edges {
        if matches!(edge.phase, GesturePhase::Cancel | GesturePhase::Escape) {
            if click
                .press
                .as_ref()
                .is_some_and(|press| press.edge.gesture_revision == edge.gesture_revision)
            {
                click.press = None;
            }
            continue;
        }
        if edge.phase == GesturePhase::Press {
            let require_resident = edge.modifiers.alt
                || edge.kind == PickGestureKind::Context
                || input.surface_pick_active();
            click.press = edge.position.map(|_| StampedPress {
                edge,
                view_stamp: view,
                view_epoch: hovered.pick_view_epoch,
                scene_revision: index.revision(),
                stamp: stamp_for(edge.gesture_revision),
                source_revision: click
                    .rectangle_work
                    .press_revision(frame_tick.this_run(), require_resident),
                origin: input.command_origin().clone(),
            });
            continue;
        }
        let Some(press) = click.press.take() else {
            continue;
        };
        // Release, including synchronous Ctrl/Command box selection, must
        // remain in the press's view and stream. Fail closed on a mismatch.
        if !press.is_current(
            view,
            hovered.pick_view_epoch,
            input.generation,
            index.revision(),
            input.viewport_size,
        ) || edge.generation != press.edge.generation
            || edge.viewport_size != press.edge.viewport_size
            || edge.gesture_revision != press.edge.gesture_revision
            || edge.kind != press.edge.kind
            || press.stamp.stage_generation != stamp_for(edge.gesture_revision).stage_generation
            || press.stamp.hierarchy_revision != stamp_for(edge.gesture_revision).hierarchy_revision
            || (edge.kind == PickGestureKind::Context
                && press.stamp != stamp_for(edge.gesture_revision))
        {
            bevy::log::debug!(
                target: "viewport::selection",
                "discarded primary release without matching press view"
            );
            continue;
        }
        let (Some(start), Some(end)) = (press.edge.position, edge.position) else {
            continue;
        };
        let operation = SelectionOperation::from_modifiers(press.edge.modifiers);
        let moved = input.moved_beyond_threshold(start, end);
        let dragged = edge.dragged;
        if (edge.kind == PickGestureKind::Context || input.surface_pick_active())
            && (moved || dragged)
        {
            continue;
        }
        if dragged && !moved {
            continue;
        }
        let rectangle = if moved {
            Some(RectangleSelectionIntent {
                start: start.to_array(),
                end: end.to_array(),
                viewport_size: edge.viewport_size.to_array(),
                operation,
                visible_only: press.edge.modifiers.alt,
            })
        } else {
            None
        };
        if click.pending.len() >= 64 {
            // No invented selection from truncated input. This is not a
            // geometric no-hit; the entire gesture queue is invalidated.
            click.press = None;
            click.pending.clear();
            bevy::log::warn!(target: "viewport::selection", "queued click capacity exceeded; cancelling clicks");
            return;
        }
        click.next_sequence = click.next_sequence.wrapping_add(1);
        let sequence = click.next_sequence;
        click.pending.push_back(QueuedPickIntent {
            sequence,
            pointer: end,
            viewport_size: edge.viewport_size,
            generation: edge.generation,
            scene_revision: index.revision(),
            view_stamp: view,
            view_epoch: hovered.pick_view_epoch,
            operation,
            rectangle,
            kind: edge.kind,
            stamp: press.stamp,
            source_revision: press.source_revision,
            origin: press.origin,
        });
    }
    let Some(next) = click.pending.front().cloned() else {
        return;
    };
    if next.viewport_size != input.viewport_size
        || !current_click_view(
            &next,
            Some(view),
            hovered.pick_view_epoch,
            input.generation,
            index.revision(),
        )
    {
        // Discard this obsolete V0 intent, never repick it in V1. Keep newer
        // intents queued so they can be validated independently next update.
        click.pending.pop_front();
        bevy::log::debug!(target: "viewport::selection", sequence = next.sequence,
            "discarded click after camera/view or presentation revision changed");
        return;
    }
    if let Some(intent) = next.rectangle {
        let current_stamp = stamp_for(next.stamp.gesture_revision);
        let execution = if next.stamp != current_stamp {
            Execution::Complete(Err(
                "Selection or view changed during rectangle gesture".to_owned()
            ))
        } else if let Ok((entity, camera, transform, _, _)) = cameras.single() {
            click.rectangle_work.execute(
                next.sequence,
                next.source_revision,
                intent,
                (entity, camera, transform),
                &rectangle_sources,
                &visibility,
                &index,
                &selection,
                section_clip.as_deref(),
                section_box.as_deref(),
            )
        } else {
            Execution::Complete(Err("Rectangle view unavailable".to_owned()))
        };
        let Execution::Complete(result) = execution else {
            return;
        };
        let _ = click.take_front_rectangle();
        click.rectangle_work.retain(None);
        if let Some(trial) = visibility.trial.as_ref() {
            trial.retain(None);
        }
        publish_rectangle(
            next.sequence,
            intent,
            next.stamp,
            input.primary_epoch(),
            next.origin,
            result,
            &mut inbox,
            outbox.as_deref_mut(),
        );
        return;
    }
    // Hover updates before click in the Overlays Update chain. When a new tap
    // becomes front, its sequence forces a fresh ray/GPU request next frame.
    if hovered.last_click_sequence != Some(next.sequence)
        || hovered.last_pointer_position != Some(next.pointer)
        || hovered.last_viewport_size != Some(next.viewport_size)
        || hovered.pending_gpu_point_pick.is_some()
    {
        return;
    }
    click.pending.pop_front();
    if !input.pick_admitted() {
        return;
    }
    let raw_hit = match hovered.pick_outcome() {
        PickOutcome::Hit(hit) => Some(hit),
        PickOutcome::Miss => None,
        PickOutcome::Pending | PickOutcome::Unavailable => {
            if input.surface_pick_active() && next.kind == PickGestureKind::Selection {
                if let Some(state) = interaction.as_deref_mut() {
                    state.report_alignment_failure(
                        next.sequence,
                        "Surface pick is unavailable",
                        outbox.as_deref_mut(),
                    );
                }
            }
            return;
        }
    };
    let current_stamp = stamp_for(next.stamp.gesture_revision);
    if next.stamp.stage_generation != current_stamp.stage_generation
        || next.stamp.hierarchy_revision != current_stamp.hierarchy_revision
    {
        return;
    }
    if next.kind == PickGestureKind::Context || input.surface_pick_active() {
        if next.stamp.gesture_revision == input.gesture_revision() && next.stamp == current_stamp {
            if let Ok(_permit) = controller.acquire(&next.origin)
                && let Some(state) = interaction.as_deref_mut()
                && next
                    .origin
                    .session()
                    .is_none_or(|session| state.subscriber_session() == Some(session))
            {
                let automatic =
                    input.surface_pick_active() && next.kind == PickGestureKind::Selection;
                let frame = click.rectangle_work.qualified_frame(next.source_revision);
                if let Some(canonical_triangle) = hovered.surface_triangle {
                    bevy::log::trace!(
                        target: "viewport::selection",
                        entity = ?hovered.surface_entity,
                        canonical_triangle,
                        "resolved canonical source triangle for surface pick"
                    );
                }
                let surface = raw_hit
                    .zip(hovered.surface_normal)
                    .zip(hovered.surface_entity)
                    .and_then(|((hit, normal), entity)| {
                        Some(crate::viewport::navigation::interaction::QualifiedSurface {
                            frame: frame
                                .clone()
                                .filter(|frame| frame.static_surface_alignment_ready_for(entity))?,
                            point: Vec3::from_array(hit.world_point),
                            normal,
                        })
                    });
                if automatic && surface.is_none() {
                    let reason = if raw_hit.is_none() {
                        "No surface at the selected point"
                    } else if hovered.surface_normal.is_none() || hovered.surface_entity.is_none() {
                        "This surface has no qualified geometric face normal"
                    } else {
                        "Surface geometry is incomplete or changed during the pick"
                    };
                    state.report_alignment_failure(next.sequence, reason, outbox.as_deref_mut());
                } else if input.surface_pick_active() {
                    if state.accept_alignment_context(
                        next.pointer,
                        next.viewport_size,
                        raw_hit.cloned(),
                        hovered.anchor.clone(),
                        next.stamp,
                    ) {
                        state.attach_surface(next.stamp, frame, surface, automatic);
                    } else if automatic {
                        state.report_alignment_failure(
                            next.sequence,
                            "Surface alignment lease expired",
                            outbox.as_deref_mut(),
                        );
                    }
                } else {
                    state.accept_context(
                        next.pointer,
                        next.viewport_size,
                        raw_hit.cloned(),
                        hovered.anchor.clone(),
                        next.stamp,
                    );
                    state.attach_surface(next.stamp, frame, surface, false);
                }
            }
        }
        return;
    }
    if raw_hit.is_none()
        && let Some(overlay) = hovered_overlay.as_deref()
        && let (Some(entity), Some(world_point)) = (overlay.entity, overlay.world_point)
    {
        if let Some(clicked_overlay) = clicked_overlay.as_deref_mut() {
            clicked_overlay.pending = Some(OverlayPickEvent {
                entity,
                world_point,
                origin: next.origin,
            });
        }
        return;
    }
    if let Some(hit) = raw_hit
        && let Some(provider) = hierarchy.as_deref()
        && let Some(group) = hovered.hierarchy_focus.group_id()
    {
        let result = hovered
            .hierarchy_focus
            .group_members(index.revision(), &hit.anchor, provider)
            .ok_or("Hierarchy group membership is no longer current".to_owned())
            .and_then(|members| {
                members.map_err(|error| format!("Hierarchy group unavailable: {error:?}"))
            })
            .and_then(|members| {
                super::rectangle_selection::checked_targets(
                    members.to_vec(),
                    next.operation,
                    &selection.0.targets,
                )
                .map(|targets| (targets, members.to_vec()))
                .map_err(|error| error.to_string())
            });
        match result {
            Ok((targets, members)) => {
                let primary = targets.first().cloned();
                if let Some(mut command) = next.operation.rectangle(targets) {
                    if let viewport_protocol::ViewportCommand::ReplaceSelection {
                        primary: selected_primary,
                        ..
                    }
                    | viewport_protocol::ViewportCommand::AddSelectionTargets {
                        primary: selected_primary,
                        ..
                    } = &mut command
                    {
                        *selected_primary = primary;
                    }
                    inbox.send_group(
                        next.origin,
                        command,
                        super::rectangle_transaction::GroupCommandProof {
                            source: provider.source(),
                            group: group.clone(),
                            members,
                            stamp: current_stamp,
                            input_epoch: input.primary_epoch(),
                            viewport_size: next.viewport_size,
                        },
                    );
                }
            }
            Err(reason) => {
                if let Some(outbox) = outbox.as_deref_mut() {
                    outbox.push(
                        viewport_protocol::ViewportEventEnvelope::new(
                            None,
                            viewport_protocol::ViewportEvent::CommandRejected {
                                request_id: format!("group-{}", next.sequence),
                                reason,
                            },
                        )
                        .for_session_only(next.origin.session()),
                    );
                }
            }
        }
        return;
    }
    let Some(anchor) = raw_hit
        .and(hovered.anchor.as_ref())
        .filter(|anchor| index.contains_logical_anchor(anchor) || index.is_point_target(anchor))
    else {
        return;
    };
    inbox.send_for_origin(next.origin, next.operation.point(anchor.clone()));
}

/// Renderer diagnostics used by the B5 performance evidence packet.
#[derive(Resource, Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HoverPickStats {
    pub(crate) raycasts: u64,
    pub(crate) skipped_idle_frames: u64,
}

/// Resolves the current cursor to the nearest projected mesh triangle.
///
/// Bevy's mesh ray caster uses entity AABBs only to cull candidates and then
/// intersects the actual mesh triangles. The filter excludes non-projected
/// meshes, while `anchor_for_hit` maps projected mesh children back to the
/// owning stable scene anchor.
#[allow(clippy::type_complexity)]
pub(crate) fn update_hover_target(
    input: Res<ViewportNavigationInput>,
    scene_index: Res<SceneAnchorIndex>,
    live: Option<NonSend<usd_bevy::LiveStage>>,
    (
        mut hovered,
        (mut hovered_overlay, overlay_targets, overlay_changed_query, mut overlay_removed),
    ): (
        ResMut<HoveredTarget>,
        (
            Option<ResMut<HoveredOverlayPick>>,
            Query<
                (Entity, &Mesh3d, &GlobalTransform, &InheritedVisibility),
                With<OverlayPickTarget>,
            >,
            Query<
                Entity,
                (
                    With<OverlayPickTarget>,
                    Or<(
                        Added<OverlayPickTarget>,
                        Changed<Mesh3d>,
                        Changed<GlobalTransform>,
                        Changed<InheritedVisibility>,
                    )>,
                ),
            >,
            RemovedComponents<OverlayPickTarget>,
        ),
    ),
    mut stats: ResMut<HoverPickStats>,
    cameras: Query<
        (
            Entity,
            &Camera,
            &GlobalTransform,
            &Transform,
            Option<&Projection>,
        ),
        With<Camera3d>,
    >,
    child_of: Query<&ChildOf>,
    mut mesh_ray_cast: MeshRayCast,
    section_view: (
        Option<Res<SectionBoxState>>,
        Option<Res<SectionClipProjectionState>>,
        Option<Res<crate::viewport::navigation::section_box::clipping::caps::CapCandidates>>,
    ),
    clip_materials: Option<Res<Assets<SectionClipMaterial>>>,
    clipped: Query<&MeshMaterial3d<SectionClipMaterial>>,
    clipped_meshes: Query<(
        Entity,
        &Mesh3d,
        &GlobalTransform,
        &MeshMaterial3d<SectionClipMaterial>,
        &InheritedVisibility,
    )>,
    generated_source: (
        Query<(
            Entity,
            &crate::viewport::rendering::residency::GeneratedLodSource,
            &GlobalTransform,
            &InheritedVisibility,
        )>,
        Res<Assets<Mesh>>,
        Option<Res<RenderDerivativeIndex>>,
        Query<(&Mesh3d, &GlobalTransform, Has<RayCastBackfaces>)>,
    ),
    gpu_picker: Option<Res<GpuPointPicker>>,
    clicks: Res<PointClick>,
    gate: ViewerInteractionGate,
) {
    let overlay_changed =
        overlay_removed.read().next().is_some() || !overlay_changed_query.is_empty();
    if gate.locked() {
        clear_hovered_overlay(hovered_overlay.as_deref_mut());
        hovered.pick_valid = false;
        hovered.raw_hit = None;
        hovered.surface_normal = None;
        hovered.surface_entity = None;
        hovered.surface_triangle = None;
        hovered.pick_ray = None;
        hovered.last_pick_view = None;
        hovered.pending_gpu_point_pick = None;
        if hovered.last_focused != Some(false) || hovered.anchor.is_some() {
            hovered.last_focused = Some(false);
            hovered.anchor = None;
        }
        return;
    }
    let (section_box, section_clip, cap_candidates) = section_view;
    let (generated_meshes, meshes, derivatives, ordinary_meshes) = generated_source;
    let Ok((camera_entity, camera, camera_global, camera_local, projection)) = cameras.single()
    else {
        clear_hovered_overlay(hovered_overlay.as_deref_mut());
        hovered.pick_valid = false;
        hovered.raw_hit = None;
        hovered.surface_normal = None;
        hovered.surface_entity = None;
        hovered.surface_triangle = None;
        hovered.last_pick_view = None;
        hovered.anchor = None;
        hovered.pending_gpu_point_pick = None;
        hovered.pick_view_epoch = hovered.pick_view_epoch.wrapping_add(1);
        return;
    };

    let camera_local = *camera_local;
    let camera_global_transform = camera_global.compute_transform();
    let clip_from_view = camera.clip_from_view();
    let Some(camera_viewport_size) = camera.logical_viewport_size() else {
        clear_hovered_overlay(hovered_overlay.as_deref_mut());
        hovered.pick_valid = false;
        hovered.raw_hit = None;
        hovered.surface_normal = None;
        hovered.surface_entity = None;
        hovered.surface_triangle = None;
        hovered.anchor = None;
        hovered.pending_gpu_point_pick = None;
        hovered.last_pick_view = None;
        return;
    };
    // Observe every view change *before* choosing a click's ray. Projection,
    // camera transform, viewport mapping, packed representation and Section Box
    // changes all invalidate an earlier click, including V0→V1→V0 sequences.
    let pick_view = pick_view_stamp(
        camera_entity,
        camera,
        camera_global,
        &camera_local,
        projection,
        gpu_picker.as_deref().map(GpuPointPicker::view_revision),
        section_box
            .as_ref()
            .filter(|state| state.enabled)
            .map(|state| state.revision),
        section_clip
            .as_deref()
            .map(SectionClipProjectionState::pick_revision),
    );
    hovered.pick_view_changed = hovered.last_pick_view != pick_view;
    if hovered.pick_view_changed {
        hovered.pick_view_epoch = hovered.pick_view_epoch.wrapping_add(1);
        hovered.last_pick_view = pick_view;
    }
    // Only a click created in this exact view may own the hover ray and GPU
    // request. Otherwise the cursor can hover normally while click is discarded.
    let front = (clicks.input_epoch == input.primary_epoch())
        .then(|| clicks.pending.front())
        .flatten()
        .filter(|click| {
            click.rectangle.is_none()
                && click.viewport_size == input.viewport_size
                && current_click_view(
                    click,
                    pick_view,
                    hovered.pick_view_epoch,
                    input.generation,
                    scene_index.revision(),
                )
        });
    let pick_pointer = front.map(|click| click.pointer).or(input.pointer_position);
    let pick_viewport = front.map_or(input.viewport_size, |click| click.viewport_size);
    let pick_focused = input.focused || (front.is_some() && input.can_resolve_pick());
    let click_sequence = front.map(|click| click.sequence);
    let click_changed = hovered.last_click_sequence != click_sequence;
    let pointer_changed = hovered.last_pointer_position != pick_pointer;
    let viewport_changed = hovered.last_viewport_size != Some(pick_viewport);
    let camera_changed = hovered.last_camera_local != Some(camera_local)
        || hovered.last_camera_global != Some(camera_global_transform)
        || hovered.last_clip_from_view != Some(clip_from_view)
        || hovered.last_camera_viewport_size != Some(camera_viewport_size);
    let focus_changed = hovered.last_focused != Some(pick_focused);
    let scene_changed = hovered.last_scene_revision != Some(scene_index.revision());
    let visual_context = live.as_deref().map(usd_bevy::LiveStage::visual_context_id);
    let context_changed = hovered.last_visual_context != visual_context;
    let gpu_representation = gpu_picker
        .as_deref()
        .map(GpuPointPicker::representation_revision);
    let gpu_changed = hovered.last_gpu_representation != gpu_representation;
    let section_clip_revision = section_clip
        .as_deref()
        .map(SectionClipProjectionState::pick_revision);
    let section_clip_changed = hovered.last_section_clip_revision != section_clip_revision;
    let caps_revision = cap_candidates.as_deref().map(|caps| caps.revision);
    let caps_changed = hovered.last_caps_revision != caps_revision;

    if !pointer_changed
        && !viewport_changed
        && !camera_changed
        && !focus_changed
        && !scene_changed
        && !context_changed
        && !gpu_changed
        && !section_clip_changed
        && !caps_changed
        && !click_changed
        && !overlay_changed
    {
        if let Some((sequence, entity_depth)) = hovered.pending_gpu_point_pick
            && let Some(result) = gpu_picker
                .as_deref()
                .and_then(|picker| picker.take_result(sequence))
        {
            hovered.pending_gpu_point_pick = None;
            match result {
                Ok(result) => {
                    if hovered.pick_valid {
                        hovered.anchor = hovered.raw_hit.as_ref().map(|hit| hit.anchor.clone());
                    }
                    if hovered.pick_valid
                        && let Some(hit) = result.hit
                        && hit.distance < entity_depth
                    {
                        if let Some(anchor) =
                            scene_index.point_anchor(&hit.instancer, hit.logical_id)
                        {
                            clear_hovered_overlay(hovered_overlay.as_deref_mut());
                            hovered.raw_hit = hovered.pick_ray.map(|ray| {
                                viewport_protocol::viewport::interaction::GeometricHit {
                                    anchor: anchor.clone(),
                                    world_point: ray.get_point(hit.distance).to_array(),
                                }
                            });
                            hovered.surface_normal = None;
                            hovered.surface_entity = None;
                            hovered.surface_triangle = None;
                            hovered.anchor = Some(anchor);
                        } else {
                            hovered.pick_valid = false;
                            hovered.anchor = None;
                            hovered.raw_hit = None;
                        }
                    }
                }
                Err(error) => {
                    hovered.pick_valid = false;
                    hovered.anchor = None;
                    hovered.raw_hit = None;
                    bevy::log::warn!(target: "viewport::selection", error = ?error,
                        "packed point-pick unavailable; not treating it as a geometric miss");
                }
            }
        }
        stats.skipped_idle_frames = stats.skipped_idle_frames.saturating_add(1);
        return;
    }

    hovered.last_pointer_position = pick_pointer;
    hovered.last_viewport_size = Some(pick_viewport);
    hovered.last_click_sequence = click_sequence;
    hovered.last_camera_local = Some(camera_local);
    hovered.last_camera_global = Some(camera_global_transform);
    hovered.last_clip_from_view = Some(clip_from_view);
    hovered.last_camera_viewport_size = Some(camera_viewport_size);
    hovered.last_focused = Some(pick_focused);
    hovered.last_scene_revision = Some(scene_index.revision());
    hovered.last_visual_context = visual_context;
    hovered.last_gpu_representation = gpu_representation;
    hovered.last_section_clip_revision = section_clip_revision;
    hovered.last_caps_revision = caps_revision;
    hovered.pending_gpu_point_pick = None;
    stats.raycasts = stats.raycasts.saturating_add(1);
    hovered.raw_hit = None;
    hovered.surface_normal = None;
    hovered.surface_entity = None;
    hovered.surface_triangle = None;
    hovered.pick_ray = None;
    hovered.pick_valid = false;
    clear_hovered_overlay(hovered_overlay.as_deref_mut());

    let next = if !pick_focused {
        None
    } else if let Some(pointer) = pick_pointer {
        let pointer = map_pointer_to_camera_viewport(pointer, pick_viewport, camera_viewport_size);
        (pointer.cmpge(Vec2::ZERO).all() && pointer.cmple(camera_viewport_size).all())
            .then(|| camera.viewport_to_world(camera_global, pointer).ok())
            .flatten()
            .and_then(|ray| {
                hovered.pick_ray = Some(ray);
                hovered.pick_valid = true;
                // Bevy MeshRayCast reports only the first intersection for
                // each entity. Exclude section-clipped entities from that
                // query, then traverse *all* their triangles below; filtering
                // the first reported hit would hide a visible rear surface.
                let filter = |entity| {
                    clipped.get(entity).is_err()
                        && generated_meshes.get(entity).is_err()
                        && section_clip.as_ref().is_none_or(|clip| !clip.is_excluded(entity) && !clip.requires_geometry(entity))
                        && anchor_for_hit(entity, &scene_index, &child_of).is_some()
                };
                let settings = MeshRayCastSettings::default().with_filter(&filter);
                let ordinary =
                    mesh_ray_cast
                        .cast_ray(ray, &settings)
                        .iter()
                        .find_map(|(entity, hit)| {
                            anchor_for_hit(*entity, &scene_index, &child_of).map(|anchor| {
                                let (distance, normal, canonical_triangle) =
                                    resolve_ordinary_ray_hit(
                                        *entity,
                                        hit,
                                        ray,
                                        &ordinary_meshes,
                                        &meshes,
                                        derivatives.as_deref(),
                                    );
                                ResolvedHoverHit {
                                    anchor,
                                    distance,
                                    world_point: None,
                                    normal,
                                    entity: Some(*entity),
                                    canonical_triangle,
                                }
                            })
                        });
                let mut hit = ordinary;
                for (entity, full, transform, visibility) in &generated_meshes {
                    if !visibility.get() || section_clip.as_ref().is_some_and(|clip| clip.is_excluded(entity)) {
                        continue;
                    }
                    let Some(anchor) = anchor_for_hit(entity, &scene_index, &child_of) else {
                        continue;
                    };
                    let Some(mesh) = meshes.get(&full.0) else {
                        continue;
                    };
                    if let Ok(Some(clip_hit)) = nearest_section_clip_triangle_with_derivatives(
                        ray,
                        mesh,
                        derivatives.as_deref().map(|index| (index, full.0.id())),
                        transform,
                        Some(bevy::render::render_resource::Face::Back),
                        |point| section_clip.as_ref().is_none_or(|clip| clip.keeps_occurrence_point(entity, point)),
                    ) && hit.as_ref().is_none_or(|best| clip_hit.distance < best.distance)
                    {
                        hit = Some(ResolvedHoverHit {
                            anchor,
                            distance: clip_hit.distance,
                            world_point: None,
                            normal: None,
                            entity: None,
                            canonical_triangle: Some(clip_hit.canonical_triangle),
                        });
                    }
                }
                for (entity, mesh3d, transform, material_handle, visibility) in &clipped_meshes {
                    if !visibility.get() || section_clip.as_ref().is_some_and(|clip| clip.is_excluded(entity)) || generated_meshes.get(entity).is_ok() {
                        continue;
                    }
                    let Some(anchor) = anchor_for_hit(entity, &scene_index, &child_of) else {
                        continue;
                    };
                    let (Some(material), Some(mesh)) = (
                        clip_materials
                            .as_ref()
                            .and_then(|assets| assets.get(&material_handle.0)),
                        meshes.get(&mesh3d.0),
                    ) else {
                        hovered.pick_valid = false;
                        bevy::log::warn!(target: "viewport::selection", entity = ?entity,
                            "section-clipped mesh or material unavailable for exact picking");
                        continue;
                    };
                    match nearest_section_clip_triangle_with_derivatives(
                        ray,
                        mesh,
                        derivatives.as_deref().map(|index| (index, mesh3d.0.id())),
                        transform,
                        material.base.cull_mode,
                        |point| material.extension.keeps_world_point(point),
                    ) {
                        Ok(Some(clip_hit))
                            if hit.as_ref().is_none_or(|best| clip_hit.distance < best.distance) =>
                        {
                            hit = Some(ResolvedHoverHit {
                                anchor,
                                distance: clip_hit.distance,
                                world_point: None,
                                normal: None,
                                entity: None,
                                canonical_triangle: Some(clip_hit.canonical_triangle),
                            });
                        }
                        Ok(_) => {}
                        Err(error) => {
                            hovered.pick_valid = false;
                            bevy::log::warn!(target: "viewport::selection", entity = ?entity, error = ?error,
                                "section-clipped mesh cannot be picked exactly");
                        }
                    }
                }
                if let Some(caps) = cap_candidates.as_deref()
                    && let Some(cap_hit) =
                        crate::viewport::navigation::section_box::clipping::caps::pick_section_caps_matching(
                            caps,
                            ray,
                            |entity| anchor_for_hit(entity, &scene_index, &child_of).is_some(),
                        )
                    && hit
                        .as_ref()
                        .is_none_or(|best| cap_hit.distance < best.distance)
                    && let Some(anchor) =
                        anchor_for_hit(cap_hit.pick_entity, &scene_index, &child_of)
                {
                    hit = Some(ResolvedHoverHit {
                        anchor,
                        distance: cap_hit.distance,
                        world_point: Some(cap_hit.world_point),
                        normal: Some(cap_hit.normal),
                        entity: Some(cap_hit.pick_entity),
                        canonical_triangle: None,
                    });
                }
                let overlay_hit = pick_nearest_overlay(
                    &overlay_targets,
                    ray,
                    &meshes,
                    section_clip.as_deref(),
                    &clipped,
                    clip_materials.as_deref(),
                );
                let live_depth = hit.as_ref().map_or(f32::INFINITY, |resolved| resolved.distance);
                if let Some((ghost_entity, overlay_depth)) = overlay_hit
                    && overlay_depth < live_depth
                {
                    set_hovered_overlay(
                        hovered_overlay.as_deref_mut(),
                        ghost_entity,
                        ray.get_point(overlay_depth).to_array(),
                    );
                    if let Some(picker) = gpu_picker
                        .as_deref()
                        .filter(|_| section_clip.as_ref().is_none_or(|clip| !clip.active_volumes()))
                    {
                        hovered.pending_gpu_point_pick = Some((picker.request(ray), overlay_depth));
                    }
                    None
                } else {
                    if let Some(picker) = gpu_picker
                        .as_deref()
                        .filter(|_| section_clip.as_ref().is_none_or(|clip| !clip.active_volumes()))
                    {
                        hovered.pending_gpu_point_pick = Some((picker.request(ray), live_depth));
                    }
                    hit.map(|resolved| {
                        hovered.surface_normal = resolved.normal;
                        hovered.surface_entity = resolved.normal.and(resolved.entity);
                        hovered.surface_triangle = resolved.canonical_triangle;
                        let world_point = resolved
                            .world_point
                            .unwrap_or_else(|| ray.get_point(resolved.distance));
                        hovered.raw_hit =
                            Some(viewport_protocol::viewport::interaction::GeometricHit {
                                anchor: resolved.anchor.clone(),
                                world_point: world_point.to_array(),
                            });
                        resolved.anchor
                    })
                }
            })
    } else {
        None
    };

    let next = if hovered.pick_valid && hovered.pending_gpu_point_pick.is_none() {
        next
    } else {
        None
    };
    if hovered.anchor != next {
        hovered.anchor = next;
    }
}

struct ResolvedHoverHit {
    anchor: SceneAnchor,
    distance: f32,
    world_point: Option<Vec3>,
    normal: Option<Vec3>,
    entity: Option<Entity>,
    canonical_triangle: Option<u32>,
}

fn resolve_ordinary_ray_hit(
    entity: Entity,
    hit: &RayMeshHit,
    ray: Ray3d,
    ordinary_meshes: &Query<(&Mesh3d, &GlobalTransform, Has<RayCastBackfaces>)>,
    meshes: &Assets<Mesh>,
    derivatives: Option<&RenderDerivativeIndex>,
) -> (f32, Option<Vec3>, Option<u32>) {
    let default_normal = hit
        .triangle
        .and_then(crate::viewport::navigation::interaction::face_normal);
    let default_triangle = hit
        .triangle_index
        .and_then(|triangle| u32::try_from(triangle).ok());
    let Some(derivatives) = derivatives else {
        return (hit.distance, default_normal, default_triangle);
    };
    let Ok((mesh3d, transform, include_backfaces)) = ordinary_meshes.get(entity) else {
        return (hit.distance, default_normal, default_triangle);
    };
    let mesh_id = mesh3d.0.id();
    let mapped_triangle = hit.triangle_index.and_then(|derived_triangle| {
        derivatives
            .canonical_triangle_index(mesh_id, derived_triangle)
            .or_else(|| u32::try_from(derived_triangle).ok())
    });
    if !derivatives.has_reordered_triangles(mesh_id) {
        return (hit.distance, default_normal, mapped_triangle);
    }
    let cull_mode = (!include_backfaces).then_some(Face::Back);
    if let Some(mesh) = meshes.get(&mesh3d.0)
        && let Ok(Some(resolved)) = nearest_section_clip_triangle_with_derivatives(
            ray,
            mesh,
            Some((derivatives, mesh_id)),
            transform,
            cull_mode,
            |_| true,
        )
    {
        return (
            hit.distance,
            resolved.face_normal.or(default_normal),
            Some(resolved.canonical_triangle),
        );
    }
    (hit.distance, default_normal, mapped_triangle)
}

/// Clip-aware ray intersection for one projected mesh. Unlike MeshRayCast,
/// this traverses later triangles of the *same* mesh after a clipped hit.
/// Return world-space ray distance so ordinary, clipped and GPU hits share
/// the same nearest-depth contract. Never modify the authored USD mesh.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipPickError {
    UnsupportedTopology,
    MissingPositions,
    InvalidTransform,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ClipTriangleHit {
    distance: f32,
    canonical_triangle: u32,
    face_normal: Option<Vec3>,
}

/// Returns `(distance, triangle_index, hit_world_point)` for the nearest mesh
/// triangle whose ray hit satisfies `keeps_world_point`.
pub(crate) fn nearest_unclipped_mesh_triangle(
    ray: Ray3d,
    mesh: &Mesh,
    transform: &GlobalTransform,
    cull_mode: Option<Face>,
    keeps_world_point: impl Fn(Vec3) -> bool,
) -> Option<(f32, usize, Vec3)> {
    let hit = nearest_section_clip_triangle_with_derivatives(
        ray,
        mesh,
        None,
        transform,
        cull_mode,
        keeps_world_point,
    )
    .ok()??;
    let world_point = ray.origin + ray.direction.as_vec3() * hit.distance;
    Some((hit.distance, hit.canonical_triangle as usize, world_point))
}

fn nearest_section_clip_triangle(
    ray: Ray3d,
    mesh: &Mesh,
    transform: &GlobalTransform,
    cull_mode: Option<Face>,
    keeps_world_point: impl Fn(Vec3) -> bool,
) -> Result<Option<f32>, ClipPickError> {
    nearest_section_clip_triangle_with_derivatives(
        ray,
        mesh,
        None,
        transform,
        cull_mode,
        keeps_world_point,
    )
    .map(|hit| hit.map(|resolved| resolved.distance))
}

fn nearest_section_clip_triangle_with_derivatives(
    ray: Ray3d,
    mesh: &Mesh,
    derivative: Option<(&RenderDerivativeIndex, AssetId<Mesh>)>,
    transform: &GlobalTransform,
    cull_mode: Option<Face>,
    keeps_world_point: impl Fn(Vec3) -> bool,
) -> Result<Option<ClipTriangleHit>, ClipPickError> {
    if mesh.primitive_topology() != PrimitiveTopology::TriangleList {
        return Err(ClipPickError::UnsupportedTopology);
    }
    let Some(VertexAttributeValues::Float32x3(positions)) =
        mesh.attribute(Mesh::ATTRIBUTE_POSITION)
    else {
        return Err(ClipPickError::MissingPositions);
    };
    let world_from_mesh = transform.to_matrix();
    if !world_from_mesh.is_finite() || world_from_mesh.determinant().abs() < 1e-12 {
        return Err(ClipPickError::InvalidTransform);
    }
    let mesh_from_world = world_from_mesh.inverse();
    let local_origin = mesh_from_world.transform_point3(ray.origin);
    let local_direction = mesh_from_world.transform_vector3(ray.direction.as_vec3());
    if !local_origin.is_finite() || !local_direction.is_finite() {
        return Err(ClipPickError::InvalidTransform);
    }
    if let Some(bounds) = mesh.get_aabb() {
        let min: Vec3 = bounds.min().into();
        let max: Vec3 = bounds.max().into();
        if !ray_overlaps_aabb(local_origin, local_direction, min, max) {
            return Ok(None);
        }
    }
    let indices = mesh.indices();
    let vertex_count = indices.map_or(positions.len(), Indices::len);
    let mut nearest: Option<ClipTriangleHit> = None;
    let winding = world_from_mesh.determinant().signum();
    for start in (0..vertex_count.saturating_sub(2)).step_by(3) {
        let vertex = |offset: usize| -> Option<Vec3> {
            let index = match indices {
                Some(Indices::U16(values)) => usize::from(*values.get(start + offset)?),
                Some(Indices::U32(values)) => *values.get(start + offset)? as usize,
                None => start + offset,
            };
            positions.get(index).map(|v| Vec3::from_array(*v))
        };
        let (Some(a), Some(b), Some(c)) = (vertex(0), vertex(1), vertex(2)) else {
            // An invalid indexed triangle cannot produce a visible raster
            // hit, so continue to the next independent triangle.
            continue;
        };
        let Some(local_t) =
            ray_triangle_parameter(local_origin, local_direction, a, b, c, cull_mode, winding)
        else {
            continue;
        };
        let hit_world = world_from_mesh.transform_point3(local_origin + local_direction * local_t);
        if !keeps_world_point(hit_world) {
            continue;
        }
        let distance = (hit_world - ray.origin).dot(ray.direction.as_vec3());
        if !distance.is_finite() || distance <= 0.0 {
            continue;
        }
        let derived_triangle = start / 3;
        let canonical_triangle = derivative
            .and_then(|(index, mesh_id)| index.canonical_triangle_index(mesh_id, derived_triangle))
            .unwrap_or_else(|| u32::try_from(derived_triangle).unwrap_or(u32::MAX));
        let is_better = nearest.is_none_or(|best| {
            distance < best.distance
                || (distance == best.distance && canonical_triangle < best.canonical_triangle)
        });
        if is_better {
            let world_triangle = [
                world_from_mesh.transform_point3(a),
                world_from_mesh.transform_point3(b),
                world_from_mesh.transform_point3(c),
            ];
            nearest = Some(ClipTriangleHit {
                distance,
                canonical_triangle,
                face_normal: crate::viewport::navigation::interaction::face_normal(world_triangle),
            });
        }
    }
    Ok(nearest)
}

/// Möller–Trumbore, with winding corrected for reflected mesh transforms.
fn ray_triangle_parameter(
    origin: Vec3,
    direction: Vec3,
    a: Vec3,
    b: Vec3,
    c: Vec3,
    cull: Option<Face>,
    winding: f32,
) -> Option<f32> {
    let ab = b - a;
    let ac = c - a;
    let p = direction.cross(ac);
    let det = ab.dot(p);
    let visible_face = match cull {
        Some(Face::Back) => det * winding > 1e-8,
        Some(Face::Front) => det * winding < -1e-8,
        None => det.abs() > 1e-8,
    };
    if !visible_face {
        return None;
    }
    let inv_det = 1.0 / det;
    let delta = origin - a;
    let u = delta.dot(p) * inv_det;
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = delta.cross(ab);
    let v = direction.dot(q) * inv_det;
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    let t = ac.dot(q) * inv_det;
    (t.is_finite() && t > 0.0).then_some(t)
}

fn ray_overlaps_aabb(origin: Vec3, direction: Vec3, min: Vec3, max: Vec3) -> bool {
    let (mut enter, mut leave) = (0.0_f32, f32::INFINITY);
    for axis in 0..3 {
        let o = origin[axis];
        let d = direction[axis];
        if d.abs() < 1e-20 {
            if o < min[axis] || o > max[axis] {
                return false;
            }
        } else {
            let a = (min[axis] - o) / d;
            let b = (max[axis] - o) / d;
            enter = enter.max(a.min(b));
            leave = leave.min(a.max(b));
            if leave < enter {
                return false;
            }
        }
    }
    true
}

/// Maps CSS or native cursor coordinates to the displayed camera rectangle,
/// leaving letterbox/pillarbox coordinates outside the render target.
pub(in crate::viewport::navigation) fn map_pointer_to_camera_viewport(
    pointer: Vec2,
    input_viewport_size: Vec2,
    camera_viewport_size: Vec2,
) -> Vec2 {
    let input_viewport_size = input_viewport_size.max(Vec2::splat(f32::EPSILON));
    let scale = (input_viewport_size / camera_viewport_size).min_element();
    let origin = (input_viewport_size - camera_viewport_size * scale) * 0.5;
    (pointer - origin) / scale
}

/// Resolves a mesh hit on a projected child entity to its owning prim.
pub(super) fn anchor_for_hit(
    mut entity: Entity,
    scene_index: &SceneAnchorIndex,
    child_of: &Query<&ChildOf>,
) -> Option<SceneAnchor> {
    // The hierarchy is authored by scene projection and cannot contain a
    // cycle. The bound keeps malformed external ECS state from spinning the
    // hover system forever.
    for _ in 0..256 {
        if let Some(anchor) = scene_index.anchor_for(entity) {
            return Some(anchor);
        }
        entity = child_of.get(entity).ok()?.parent();
    }
    None
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/selection/hover_tests.rs"]
mod tests;
