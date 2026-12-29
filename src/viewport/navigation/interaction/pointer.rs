//! Join ordered gesture admission with the existing Section Box gizmo.

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use super::{InteractionState, ToolScope, tool::AdmittedDrag};
use crate::viewport::navigation::input::navigation::{GestureEdge, GesturePhase, PickGestureKind};
use crate::viewport::navigation::input::{
    HostUiInputCapture, ViewerInteractionGate, ViewportNavigationInput,
};
use crate::viewport::navigation::section_box::{
    CropGizmoTarget, SectionBoxGizmoTarget, SectionBoxState, SectionClipProjectionState,
    capture_section_box_gizmo_transform,
};
use crate::viewport::navigation::selection::{
    HoveredTarget, PointClick, SelectedTargets,
    hover::{PickViewStamp, map_pointer_to_camera_viewport, pick_view_stamp},
};
use crate::viewport::rendering::scene::{CurrentHierarchyProjection, SceneAnchorIndex};
use crate::viewport::stage::StageInfo;
use bevy::ecs::system::SystemParam;
use bevy::prelude::*;
use bevy::window::PrimaryWindow;
use bevy_glacial::gizmo::{
    BoundsGizmoTarget, ExternalGizmoDriver, ExternalGizmoPhase, GizmoCamera, GizmoTarget,
};
use usd_bevy::route::gpu_instancing::GpuPointPicker;

#[derive(SystemParam)]
pub(crate) struct GizmoView<'w, 's> {
    cameras: Query<
        'w,
        's,
        (
            Entity,
            &'static Camera,
            &'static GlobalTransform,
            &'static Transform,
            Option<&'static Projection>,
        ),
        (With<GizmoCamera>, Without<SectionBoxGizmoTarget>),
    >,
    windows: Query<'w, 's, &'static Window, With<PrimaryWindow>>,
    all_cameras: Query<'w, 's, &'static Camera, With<Camera3d>>,
    hovered: Res<'w, HoveredTarget>,
    gpu_picker: Option<Res<'w, GpuPointPicker>>,
    section_clip: Option<Res<'w, SectionClipProjectionState>>,
    hierarchy: Option<Res<'w, CurrentHierarchyProjection>>,
}

struct QualifiedView<'a> {
    camera: &'a Camera,
    global: &'a GlobalTransform,
    camera_view: PickViewStamp,
    observed_revision: Option<u64>,
    section_revision: u64,
    scale_factor: f32,
}

impl GizmoView<'_, '_> {
    fn current(
        &self,
        section: &SectionBoxState,
        tool_pose: &SectionBoxState,
    ) -> Option<QualifiedView<'_>> {
        let mut active = self
            .cameras
            .iter()
            .filter(|(_, camera, ..)| camera.is_active);
        let (entity, camera, global, local, projection) = active.next()?;
        if active.next().is_some() {
            return None;
        }
        let scale_factor = self.windows.single().ok()?.scale_factor();
        let camera_view =
            pick_view_stamp(entity, camera, global, local, projection, None, None, None)?;
        let full_view = pick_view_stamp(
            entity,
            camera,
            global,
            local,
            projection,
            self.gpu_picker
                .as_deref()
                .map(GpuPointPicker::view_revision),
            section.enabled.then_some(section.revision),
            self.section_clip
                .as_deref()
                .map(SectionClipProjectionState::pick_revision),
        );
        Some(QualifiedView {
            camera,
            global,
            camera_view,
            observed_revision: self.hovered.current_view_revision(full_view),
            section_revision: tool_pose.revision,
            scale_factor,
        })
    }
}

fn capture_valid_pose(
    authority: &mut InteractionState,
    input: &mut ViewportNavigationInput,
    section: &mut SectionBoxState,
    transform: &mut Transform,
    target: &GizmoTarget,
    crop_active: bool,
) -> bool {
    if !crop_active {
        capture_section_box_gizmo_transform(section, *transform, target);
        return true;
    }
    let mut candidate = section.clone();
    capture_section_box_gizmo_transform(&mut candidate, *transform, target);
    if super::super::section_box::crop::valid_transform(candidate.transform) {
        *section = candidate;
        return true;
    }
    authority.end_tool(true, section, input);
    *transform = section.transform;
    input.set_tool_ownership(authority.owns_pointer());
    false
}

impl QualifiedView<'_> {
    fn map_position(&self, position: Option<Vec2>, extent: Vec2) -> Option<Vec2> {
        let position = position?;
        if !position.is_finite() || !extent.is_finite() || extent.min_element() <= 0.0 {
            return None;
        }
        let rect = self.camera.logical_viewport_rect()?;
        let camera_size = rect.size();
        if !camera_size.is_finite() || camera_size.min_element() <= 0.0 {
            return None;
        }
        Some(rect.min + map_pointer_to_camera_viewport(position, extent, camera_size))
    }

    fn press(
        &self,
        edge: GestureEdge,
        entity: Entity,
        input: &ViewportNavigationInput,
        section: &SectionBoxState,
    ) -> Option<AdmittedDrag> {
        if self.section_revision != section.revision {
            return None;
        }
        let press_view_revision = self.observed_revision?;
        if edge.generation != input.generation || edge.viewport_size != input.viewport_size {
            return None;
        }
        let position = edge.position?;
        if !position.cmpge(Vec2::ZERO).all() || !position.cmple(edge.viewport_size).all() {
            return None;
        }
        let last_position = self.map_position(Some(position), edge.viewport_size)?;
        if !self.camera.logical_viewport_rect()?.contains(last_position) {
            return None;
        }
        Some(AdmittedDrag {
            gesture_revision: edge.gesture_revision,
            press_view_revision,
            camera_view: self.camera_view,
            target: entity,
            viewport_size: edge.viewport_size,
            stream_generation: edge.generation,
            scale_factor: self.scale_factor,
            last_position,
        })
    }

    fn retains(&self, drag: AdmittedDrag, entity: Entity, input: &ViewportNavigationInput) -> bool {
        drag.target == entity
            && drag.camera_view == self.camera_view
            && drag.scale_factor == self.scale_factor
            && drag.stream_generation == input.generation
            && drag.viewport_size == input.viewport_size
    }
}

/// The core sample and capture are one operation. Only the exact qualified
/// press can acquire ownership, and release executes while the lease is live.
#[allow(clippy::too_many_arguments)]
fn sample(
    driver: &mut ExternalGizmoDriver<'_>,
    view: &QualifiedView<'_>,
    phase: ExternalGizmoPhase,
    position: Option<Vec2>,
    extent: Vec2,
    entity: Entity,
    transform: &mut Transform,
    target: &mut GizmoTarget,
    bounds: Option<&BoundsGizmoTarget>,
) -> Option<bool> {
    let position = view.map_position(position, extent)?;
    driver.sample(
        phase,
        position,
        view.camera,
        view.global,
        view.scale_factor,
        entity,
        transform,
        target,
        bounds,
    )
}

/// Capture qualification once, at the renderer's first observation of a
/// queued press. This is a cache of context, not a second gesture queue.
#[derive(Clone, Copy, PartialEq)]
struct AdmissionContext {
    scope: ToolScope,
    hierarchy: u64,
    epoch: u64,
    extent: Vec2,
    camera: Option<PickViewStamp>,
    observed_revision: Option<u64>,
    section_revision: u64,
    bounds_generation: u64,
    section_visible: bool,
}

#[derive(Clone, Copy)]
struct DeferredPress {
    context: AdmissionContext,
    kind: PickGestureKind,
    observed_at: Instant,
    // None: unavailable; Some(false): definite miss; Some(true): candidate.
    gizmo_hit: Option<bool>,
}

const MAX_DEFERRED_AGE: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct DeferredPresses(HashMap<u64, DeferredPress>);

impl DeferredPresses {
    fn observe(
        &mut self,
        input: &ViewportNavigationInput,
        context: AdmissionContext,
        now: Instant,
    ) {
        self.0.retain(|id, _| {
            input
                .queued_presses()
                .any(|edge| edge.gesture_revision == *id)
        });
        for edge in input.queued_presses() {
            self.0
                .entry(edge.gesture_revision)
                .or_insert(DeferredPress {
                    context,
                    kind: edge.kind,
                    observed_at: now,
                    gizmo_hit: (!context.section_visible
                        && edge.kind == PickGestureKind::Selection)
                        .then_some(false),
                });
        }
    }

    fn is_normal(&self, id: u64) -> bool {
        self.0
            .get(&id)
            .is_some_and(|press| press.gizmo_hit == Some(false))
    }

    fn is_gizmo_candidate(&self, id: u64) -> bool {
        self.0
            .get(&id)
            .is_some_and(|press| press.gizmo_hit == Some(true))
    }

    /// Certify only an original-context classification; a later target cannot supply
    /// a new classification for an old press. No lease or core state changes.
    fn certify_presses(
        &mut self,
        input: &ViewportNavigationInput,
        context: AdmissionContext,
        mut probe: impl FnMut(GestureEdge) -> Option<bool>,
    ) {
        for edge in input.queued_presses() {
            if let Some(press) = self.0.get_mut(&edge.gesture_revision)
                && press.gizmo_hit.is_none()
                && press.kind == PickGestureKind::Selection
                && press.context == context
            {
                press.gizmo_hit = probe(edge);
            }
        }
    }

    fn reject_stale(
        &mut self,
        input: &mut ViewportNavigationInput,
        context: AdmissionContext,
        now: Instant,
    ) {
        self.0.retain(|id, press| {
            let mut original = press.context;
            if press.gizmo_hit == Some(false) && press.kind == PickGestureKind::Selection {
                // Proven ordinary picks resolve their operation against the
                // latest FIFO selection. Never waive camera, clip, bounds,
                // hierarchy, scene, stream or input-epoch qualification.
                original.scope.selection = context.scope.selection;
            }
            let valid = original == context
                && now.saturating_duration_since(press.observed_at) <= MAX_DEFERRED_AGE;
            if !valid {
                input.reject_unclassified_gesture(*id);
            }
            valid
        });
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_interaction(
    mut input: ResMut<ViewportNavigationInput>,
    mut authority: ResMut<InteractionState>,
    mut section: ResMut<SectionBoxState>,
    mut crop: Option<ResMut<crate::viewport::navigation::section_box::crop::ViewportCrop>>,
    mut targets: Query<
        (
            Entity,
            &mut Transform,
            &mut GizmoTarget,
            Option<&BoundsGizmoTarget>,
            Option<&CropGizmoTarget>,
        ),
        (With<SectionBoxGizmoTarget>, Without<GizmoCamera>),
    >,
    gate: ViewerInteractionGate,
    capture: Option<Res<HostUiInputCapture>>,
    stage: Option<Res<StageInfo>>,
    scene: Res<SceneAnchorIndex>,
    selection: Res<SelectedTargets>,
    clicks: Res<PointClick>,
    mount: Option<Res<crate::viewport::navigation::camera::CameraMount>>,
    mut deferred: Local<DeferredPresses>,
    controller: super::ControllerAuthority,
    view: GizmoView,
    mut driver: ExternalGizmoDriver,
) {
    if !controller.is_current(authority.subscriber_session()) {
        authority.retire_subscription();
    }
    let origin = input.command_origin().clone();
    // A read-model subscriber and the owner of the queued input may differ.
    // Finish old-owner cleanup before acquiring the incoming effect permit.
    if let Some(previous) = authority
        .tool_origin()
        .filter(|previous| *previous != &origin)
        .cloned()
        && !controller.is_current(previous.session())
    {
        authority.retire_tool_from(&previous, &mut section, &input);
    }
    let Ok(_permit) = controller.acquire(&origin) else {
        authority.retire_tool_from(&origin, &mut section, &input);
        if input.has_pending_ordered_input() || clicks.has_ordered_work(input.primary_epoch()) {
            input.retire_ordered_input();
        }
        input.clear_reliable_pointer();
        input.set_tool_ownership(authority.owns_pointer());
        return;
    };
    // Stale input cannot manipulate or cancel another controller's lease.
    if authority
        .tool_origin()
        .is_some_and(|owner| owner != &origin)
    {
        return;
    }
    let scope = ToolScope {
        stage: stage
            .as_ref()
            .map_or(0, |stage| stage.activation_generation),
        scene: scene.revision(),
        selection: selection.revision(),
        stream: input.generation,
    };
    if authority.alignment_active() {
        authority.reconcile_alignment(
            &input,
            gate.locked()
                || view
                    .all_cameras
                    .iter()
                    .filter(|camera| camera.is_active)
                    .count()
                    != 1,
            scope,
        );
        input.set_surface_ownership(authority.alignment_active());
        input.set_tool_ownership(authority.owns_pointer());
        if authority.alignment_active() {
            if input.ordered_edges_overflowed() {
                authority.end_alignment(&input);
                input.retire_ordered_input();
                input.set_surface_ownership(false);
                input.set_tool_ownership(authority.owns_pointer());
                return;
            }
            if !gate.locked()
                && !authority.blocked()
                && !capture.is_some_and(|capture| capture.wants_pointer)
                && input.can_resolve_pick()
                && !input.has_selection_owner()
                && !clicks.has_ordered_work(input.primary_epoch())
            {
                if input.take_escape_head() {
                    authority.end_alignment(&input);
                    input.set_surface_ownership(false);
                    input.set_tool_ownership(authority.owns_pointer());
                    return;
                }
                input.prune_unowned_prefix();
                input.drop_navigation_head();
                input.classify_normal_head();
            }
        }
        return;
    }
    if input.surface_pick_active() {
        input.set_surface_ownership(false);
        input.set_tool_ownership(authority.owns_pointer());
    }
    let crop_active = authority.crop_tool_active();
    if let Some(crop) = crop.as_deref_mut() {
        let invalid_view = view
            .all_cameras
            .iter()
            .filter(|camera| camera.is_active)
            .count()
            != 1;
        if crop_active && (gate.locked() || invalid_view) {
            authority.end_tool(true, &mut crop.box_pose, &input);
        }
        if invalid_view {
            crop.clear();
        }
        crop.retire_unless(stage.as_ref().map(|stage| stage.activation_generation));
    }
    let qualified = if crop_active {
        crop.as_deref()
            .and_then(|crop| view.current(&section, &crop.box_pose))
    } else {
        view.current(&section, &section)
    };
    let section: &mut SectionBoxState = if crop_active {
        let Some(crop) = crop.as_deref_mut() else {
            return;
        };
        &mut crop.box_pose
    } else {
        &mut section
    };
    if authority.reconcile_tool(&input, section, gate.locked(), scope) {
        input.retire_ordered_input();
    }
    input.set_tool_ownership(authority.owns_pointer());
    if input.ordered_edges_overflowed() {
        authority.end_tool_now(true, section, &input);
        input.retire_ordered_input();
        input.set_tool_ownership(authority.owns_pointer());
        return;
    }
    if gate.locked() || authority.blocked() || (crop_active && !authority.crop_tool_active()) {
        return;
    }
    let ui_captured = capture.is_some_and(|capture| capture.wants_pointer);
    if ui_captured || !input.can_resolve_pick() {
        if input.has_pending_ordered_input() || clicks.has_ordered_work(input.primary_epoch()) {
            input.retire_ordered_input();
        }
        if ui_captured {
            input.clear_reliable_pointer();
        }
        return;
    }
    let camera_free = mount.as_deref().is_none_or(|mount| {
        matches!(
            mount,
            crate::viewport::navigation::camera::CameraMount::Arcball
        )
    });
    let context = AdmissionContext {
        scope,
        hierarchy: view
            .hierarchy
            .as_ref()
            .map_or(0, |projection| projection.revision()),
        epoch: input.primary_epoch(),
        extent: input.viewport_size,
        camera: qualified.as_ref().map(|view| view.camera_view),
        observed_revision: qualified.as_ref().and_then(|view| view.observed_revision),
        section_revision: section.revision,
        bounds_generation: section.bounds_context_generation,
        section_visible: section.enabled && section.visible,
    };
    let now = Instant::now();
    // Earlier transaction completion can change the selection, stage, camera,
    // hierarchy, stream or clip scope. Never re-stamp a deferred press.
    // While an exclusive lease is active its ordered continuation must first
    // reach that lease; later presses are checked after it ends.
    deferred.observe(&input, context, now);
    if !authority.active() {
        // Classify geometrically ordinary presses before an earlier pick can
        // advance selection authority. Probe a clone of the same gizmo core
        // under the original qualified view, never the live drag storage.
        if context.section_visible
            && !authority.gizmo_reset_pending()
            && let (Some(view), Ok((entity, transform, _, bounds, crop_target))) =
                (qualified.as_ref(), targets.single_mut())
            && crop_target.is_some() == crop_active
            && *transform == section.transform
            && bounds.is_some_and(|bounds| {
                bounds.baseline_generation() == section.bounds_context_generation
            })
        {
            deferred.certify_presses(&input, context, |edge| {
                let drag = view.press(edge, entity, &input, section)?;
                driver.probe_press(
                    drag.last_position,
                    view.camera,
                    view.global,
                    view.scale_factor,
                    entity,
                    &transform,
                    bounds,
                )
            });
        }
        deferred.reject_stale(&mut input, context, now);
        if input.has_selection_owner() || clicks.has_ordered_work(input.primary_epoch()) {
            return;
        }
        input.prune_unowned_prefix();
        if input.authorize_navigation_head(camera_free) {
            return;
        }
        // A certified ordinary press never gets re-hit against a new
        // selection. Classification is still FIFO-head-only.
        if input
            .queued_presses()
            .next()
            .is_some_and(|edge| deferred.is_normal(edge.gesture_revision))
        {
            input.classify_normal_head();
            return;
        }
        // A disabled/hidden gizmo is not a potential pointer owner.
        if !context.section_visible {
            input.classify_normal_head();
            return;
        }
        // Do not suppress a prior lease's scheduled cleanup. Once the target
        // is recreated, revalidate the retained press before classifying it.
        if authority.gizmo_reset_pending() {
            return;
        }
        if input
            .queued_presses()
            .next()
            .is_some_and(|edge| edge.kind == PickGestureKind::Context)
        {
            input.classify_normal_head();
            return;
        }
    }
    let (Some(view), Ok((entity, mut transform, mut target, bounds, crop_target))) =
        (qualified, targets.single_mut())
    else {
        if authority.dragging() {
            authority.end_tool_now(true, section, &input);
            input.retire_ordered_input();
        } else if authority.active() {
            // An explicit lease may precede target creation. Escape still
            // belongs to the lease, even without a renderable gizmo.
            while let Some(edge) = input.pop_ordered_edge() {
                if edge.phase == GesturePhase::Escape {
                    authority.end_tool_at(true, section, &input, edge);
                    // A later press keeps its original qualification; only
                    // that press may be rejected after rollback.
                    break;
                }
            }
        }
        // An unavailable target is not a geometric miss: keep the unclassified
        // press bounded by its original context and the deferral deadline.
        input.set_tool_ownership(authority.owns_pointer());
        return;
    };
    if crop_target.is_some() != crop_active {
        if authority.dragging() {
            authority.end_tool_now(true, section, &input);
            input.retire_ordered_input();
        }
        input.set_tool_ownership(authority.owns_pointer());
        return;
    }
    let batch_section_revision = section.revision;
    loop {
        if !authority.active() {
            input.set_tool_ownership(authority.owns_pointer());
            // The cached qualification belongs to the original view. Recheck
            // later picks next frame, without discarding independent camera
            // navigation (which is relative to the free camera, not a pick).
            if section.revision != batch_section_revision {
                break;
            }
            if authority.blocked() || !input.focused || ui_captured {
                break;
            }
            // A lease may have ended in this very loop. Do not bypass the
            // saved qualification of a later press on that transition.
            deferred.reject_stale(&mut input, context, now);
            if input.has_selection_owner() || clicks.has_ordered_work(input.primary_epoch()) {
                break;
            }
            input.prune_unowned_prefix();
            if input.authorize_navigation_head(camera_free) {
                break;
            }
            if authority.gizmo_reset_pending() {
                break;
            }
            if input
                .queued_presses()
                .next()
                .is_some_and(|edge| deferred.is_normal(edge.gesture_revision))
            {
                input.classify_normal_head();
                break;
            }
            let Some(edge) = input.fresh_section_presses().next() else {
                // Context presses have no automatic Section Box meaning.
                input.classify_normal_head();
                break;
            };
            if *transform != section.transform
                || !bounds.is_some_and(|bounds| {
                    bounds.baseline_generation() == section.bounds_context_generation
                })
            {
                break;
            }
            let Some(drag) = view.press(edge, entity, &input, section) else {
                input.reject_unclassified_gesture(edge.gesture_revision);
                continue;
            };
            match sample(
                &mut driver,
                &view,
                ExternalGizmoPhase::Press,
                edge.position,
                edge.viewport_size,
                entity,
                &mut transform,
                &mut target,
                bounds,
            ) {
                Some(true) => {}
                Some(false) => {
                    if deferred.is_gizmo_candidate(edge.gesture_revision) {
                        // A previously qualified potential tool press must
                        // never be reinterpreted as ordinary selection.
                        input.reject_unclassified_gesture(edge.gesture_revision);
                        continue;
                    }
                    input.classify_normal_head();
                    break;
                }
                None => {
                    input.reject_unclassified_gesture(edge.gesture_revision);
                    continue;
                }
            }
            if !authority.begin_automatic_drag(&mut input, scope, section, drag) {
                input.retire_ordered_input();
                break;
            }
            if !capture_valid_pose(
                &mut authority,
                &mut input,
                section,
                &mut transform,
                &target,
                crop_active,
            ) {
                return;
            }
            *transform = section.transform;
        }
        if let Some(tool_context) = input.take_tool_context() {
            if !authority.dragging()
                && !ui_captured
                && input.focused
                && input.idle_for_actions()
                && tool_context.gesture_revision == input.gesture_revision()
                && tool_context.generation == input.generation
                && tool_context.viewport_size == input.viewport_size
            {
                if let (Some(position), Some(camera_revision)) =
                    (tool_context.position, view.observed_revision)
                {
                    let stamp = viewport_protocol::viewport::interaction::InteractionStamp {
                        stage_generation: scope.stage,
                        scene_revision: scope.scene,
                        hierarchy_revision: context.hierarchy,
                        stream_generation: scope.stream,
                        camera_revision,
                        selection_revision: scope.selection,
                        gesture_revision: tool_context.gesture_revision,
                    };
                    if position.cmpge(Vec2::ZERO).all()
                        && position.cmple(tool_context.viewport_size).all()
                    {
                        authority.accept_tool_context(position, tool_context.viewport_size, stamp);
                    }
                }
            }
        }
        // Consume one event at a time under the lease that owns it. When a
        // release or Escape ends the lease, the next iteration re-arbitrates
        // the untouched suffix instead of draining it as tool input.
        let Some(edge) = input.pop_ordered_edge() else {
            break;
        };
        match edge.phase {
            GesturePhase::Escape => {
                authority.end_tool_at(true, section, &input, edge);
                *transform = section.transform;
            }
            GesturePhase::Press
                if edge.kind == PickGestureKind::Selection
                    && !authority.dragging()
                    && !ui_captured
                    && input.focused =>
            {
                if let Some(drag) = view.press(edge, entity, &input, section)
                    && sample(
                        &mut driver,
                        &view,
                        ExternalGizmoPhase::Press,
                        edge.position,
                        edge.viewport_size,
                        entity,
                        &mut transform,
                        &mut target,
                        bounds,
                    ) == Some(true)
                {
                    input.claim_tool_gesture(drag.gesture_revision);
                    authority.start_drag(drag);
                    if !capture_valid_pose(
                        &mut authority,
                        &mut input,
                        section,
                        &mut transform,
                        &target,
                        crop_active,
                    ) {
                        return;
                    }
                    *transform = section.transform;
                }
            }
            GesturePhase::Cancel if authority.drag_for_gesture(edge.gesture_revision).is_some() => {
                authority.end_tool_at(true, section, &input, edge);
                *transform = section.transform;
            }
            GesturePhase::Navigation(_) => {
                bevy::log::debug!(target: "viewport::interaction", gesture = edge.gesture_revision,
                    "rejected navigation inside exclusive tool lease");
            }
            GesturePhase::Release => {
                let Some(drag) = authority.drag_for_gesture(edge.gesture_revision) else {
                    continue;
                };
                let release_position = view.map_position(edge.position, edge.viewport_size);
                if !ui_captured
                    && view.retains(drag, entity, &input)
                    && edge.generation == drag.stream_generation
                    && edge.viewport_size == drag.viewport_size
                    && sample(
                        &mut driver,
                        &view,
                        ExternalGizmoPhase::Release,
                        edge.position,
                        edge.viewport_size,
                        entity,
                        &mut transform,
                        &mut target,
                        bounds,
                    ) == Some(true)
                    && (release_position == Some(drag.last_position)
                        || target.latest_result().is_some())
                {
                    if !capture_valid_pose(
                        &mut authority,
                        &mut input,
                        section,
                        &mut transform,
                        &target,
                        crop_active,
                    ) {
                        return;
                    }
                    *transform = section.transform;
                    authority.capture_release(section);
                } else {
                    authority.end_tool_at(true, section, &input, edge);
                    *transform = section.transform;
                }
            }
            _ => {}
        }
    }
    if let Some(mut drag) = authority.drag() {
        if !ui_captured
            && input.tool_drag_admitted(drag.gesture_revision)
            && view.retains(drag, entity, &input)
            && sample(
                &mut driver,
                &view,
                ExternalGizmoPhase::Drag,
                input.pointer_position,
                drag.viewport_size,
                entity,
                &mut transform,
                &mut target,
                bounds,
            ) == Some(true)
        {
            if !capture_valid_pose(
                &mut authority,
                &mut input,
                section,
                &mut transform,
                &target,
                crop_active,
            ) {
                return;
            }
            *transform = section.transform;
            if target.latest_result().is_some() {
                if let Some(position) =
                    view.map_position(input.pointer_position, drag.viewport_size)
                {
                    drag.last_position = position;
                    authority.start_drag(drag);
                }
            }
        } else {
            bevy::log::debug!(target: "viewport::interaction", press_view = drag.press_view_revision, "retired unqualified gizmo drag");
            authority.end_tool_now(true, section, &input);
            input.retire_ordered_input();
        }
    }
    input.set_tool_ownership(authority.owns_pointer());
}
