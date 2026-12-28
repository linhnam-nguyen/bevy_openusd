use std::collections::HashSet;

use bevy::ecs::hierarchy::Children;
use bevy::math::{Affine3A, DMat4, DVec3};
use bevy::prelude::*;
use usd_bevy::UsdPrimRef;
use usd_bevy::route::xform::{UsdFullLocalAffine, UsdResetXformStack, UsdResidualAffine};
use viewport_protocol::{CameraSource, SelectionReadModel, ViewportEvent, ViewportEventEnvelope};

use super::commands::VIEWER_BINDING_PENDING;
use super::focus_bounds::focus_bounds_for_payload;
use super::helpers::{emit_selection_delta, reject_for_origin};
use crate::api::{
    ViewportEventOutbox, ViewportTreeCommand, ViewportTreeCommandInbox, ViewportTreeWork,
};
use crate::viewport::navigation::camera::{
    ArcballCamera, CameraMount, CameraNavigationConfig, FlyTo, FramingIntent, FramingOutcome,
    frame_intent_for_camera,
};
use crate::viewport::navigation::interaction::{ControllerAuthority, InteractionState};
use crate::viewport::rendering::scene::{
    CurrentHierarchyProjection, HierarchyVisibilityTarget, SceneAnchorIndex,
};
use crate::viewport::rendering::scene::{SelectedPrim, SelectedTargets};
use crate::viewport::stage::StageInfo;

type TreeTransformQuery<'w, 's> = Query<
    'w,
    's,
    (
        &'static Transform,
        Option<&'static UsdResidualAffine>,
        Option<&'static UsdFullLocalAffine>,
        Option<&'static UsdResetXformStack>,
        Option<&'static UsdPrimRef>,
    ),
>;

/// Applies focus and visibility actions after scene anchors have been mapped
/// to their private Bevy entities. Focus is latest-value work tagged with the
/// selection and scene revisions captured when it was requested; visibility
/// commands stay ahead of a deferred focus retry.
#[allow(clippy::too_many_arguments)]
pub(super) fn apply_tree_commands(
    mut inbox: ResMut<ViewportTreeCommandInbox>,
    mut outbox: ResMut<ViewportEventOutbox>,
    mut selected: ResMut<SelectedPrim>,
    mut selection: ResMut<SelectedTargets>,
    (mut scene_index, live_stage, nav_config, mut camera_mount): (
        ResMut<SceneAnchorIndex>,
        Option<NonSend<usd_bevy::LiveStage>>,
        Option<Res<CameraNavigationConfig>>,
        Option<ResMut<CameraMount>>,
    ),
    mut current_projection: ResMut<CurrentHierarchyProjection>,
    cameras: Query<
        (&ArcballCamera, Option<&Projection>, Option<&Camera>),
        Without<usd_bevy::UsdCamera>,
    >,
    transforms: TreeTransformQuery,
    child_of: Query<Option<&ChildOf>>,
    extents: Query<&usd_bevy::UsdLocalExtent>,
    aabbs: Query<Option<&bevy::camera::primitives::Aabb>>,
    meshes: Query<Option<&Mesh3d>>,
    children: Query<&Children>,
    mut visibility: Query<(Entity, &mut Visibility)>,
    mut fly_to: ResMut<FlyTo>,
    (gate, authority, stage_info, interaction, input): (
        crate::viewport::navigation::input::ViewerInteractionGate,
        ControllerAuthority,
        Option<Res<StageInfo>>,
        Option<Res<InteractionState>>,
        Option<Res<crate::viewport::navigation::input::ViewportNavigationInput>>,
    ),
) {
    let locked = gate.locked();
    let config = nav_config.as_deref().copied().unwrap_or_default();
    while let Some(ViewportTreeWork {
        command,
        origin,
        stage_generation,
    }) = inbox.pop_qualified()
    {
        let _permit = match authority.acquire(&origin) {
            Ok(permit) => permit,
            Err(reason) => {
                reject_for_origin(
                    &mut outbox,
                    &origin,
                    command.request_id().clone(),
                    reason.to_owned(),
                );
                continue;
            }
        };
        if stage_generation.is_some_and(|generation| {
            stage_info
                .as_ref()
                .is_none_or(|info| info.activation_generation != generation)
        }) {
            reject_for_origin(
                &mut outbox,
                &origin,
                command.request_id().clone(),
                "Viewport action stage was superseded".to_owned(),
            );
            continue;
        }
        if interaction
            .as_ref()
            .is_some_and(|state| state.owns_pointer())
        {
            reject_for_origin(
                &mut outbox,
                &origin,
                command.request_id().clone(),
                "Viewport action conflicts with the active tool".to_owned(),
            );
            continue;
        }
        // Normalise only after the authority/stage/tool checks. The group
        // proof is retained independently from the primary anchor used in
        // the existing camera transition event.
        let (command, group) = match command {
            ViewportTreeCommand::FocusGroup {
                request_id,
                target,
                intent,
                scene_revision,
                generation,
            } => {
                let selection_revision = intent.selection_revision;
                (
                    ViewportTreeCommand::Focus {
                        request_id,
                        target,
                        mode: viewport_protocol::FocusMode::FrameTarget,
                        selection_revision,
                        scene_revision,
                        generation,
                    },
                    Some(intent),
                )
            }
            command => (command, None),
        };
        if locked && matches!(command, ViewportTreeCommand::Focus { .. }) {
            let ViewportTreeCommand::Focus { request_id, .. } = command else {
                unreachable!("focus guard matched non-focus command");
            };
            reject_for_origin(
                &mut outbox,
                &origin,
                request_id,
                VIEWER_BINDING_PENDING.to_owned(),
            );
            continue;
        }
        match command {
            ViewportTreeCommand::Focus {
                request_id,
                target,
                mode,
                selection_revision,
                scene_revision,
                generation,
            } => {
                if selection_revision != selection.revision()
                    || scene_revision != scene_index.revision()
                {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        format!(
                            "focus request generation {generation} was superseded by newer scene state"
                        ),
                    );
                    continue;
                }
                let Some(entity) = scene_index.resolve(&target) else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        format!(
                            "target {} is not present in the active scene",
                            target.prim_path
                        ),
                    );
                    continue;
                };
                let Ok((camera, projection, bevy_camera)) = cameras.single() else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "cannot focus target before the active camera is ready".to_string(),
                    );
                    continue;
                };

                let group_bounds = if let Some(proof) = group.as_ref() {
                    let result = (|| {
                        if current_projection.source() != proof.source
                            || current_projection.revision() != proof.hierarchy_revision
                            || selection.0.primary.as_ref() != Some(&target)
                        {
                            return Err("Hierarchy focus provider or primary changed");
                        }
                        let members = current_projection
                            .aggregate_members(&proof.node_id, &scene_index)
                            .map_err(|_| "Hierarchy focus membership is incomplete")?;
                        if members != selection.0.targets {
                            return Err("Hierarchy focus selection was superseded");
                        }
                        let mut budget = 100_000usize;
                        let mut seen = HashSet::new();
                        let mut min = Vec3::splat(f32::INFINITY);
                        let mut max = Vec3::splat(f32::NEG_INFINITY);
                        for member in &members {
                            let root = scene_index
                                .resolve(member)
                                .ok_or("Hierarchy focus member is not resident")?;
                            let canonical = live_stage.as_deref().map_or(Ok(None), |stage| {
                                let unique = member.instance_context.is_none()
                                    && matches!(scene_index.resolve_all_by_prim_path(&member.prim_path), [only] if *only == root);
                                focus_bounds_for_payload(stage, &member.prim_path, unique)
                            })?;
                            let bounds = if let Some(bounds) = canonical {
                                bounds
                            } else {
                                strict_group_bounds(
                                    root,
                                    &transforms,
                                    &child_of,
                                    &extents,
                                    &aabbs,
                                    &meshes,
                                    &children,
                                    &mut seen,
                                    &mut budget,
                                )?
                            };
                            if !bounds.0.is_finite()
                                || !bounds.1.is_finite()
                                || !bounds.0.cmple(bounds.1).all()
                            {
                                return Err("Hierarchy focus member has invalid bounds");
                            }
                            min = min.min(bounds.0);
                            max = max.max(bounds.1);
                        }
                        if !min.is_finite() || !max.is_finite() || !min.cmple(max).all() {
                            return Err("Hierarchy focus has no complete bounds");
                        }
                        Ok((min, max))
                    })();
                    match result {
                        Ok(bounds) => Some(bounds),
                        Err(reason) => {
                            reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
                            continue;
                        }
                    }
                } else {
                    None
                };
                let preserve_multi_selection = group.is_none()
                    && selection.0.targets.len() > 1
                    && selection.0.primary.as_ref() == Some(&target);

                let focus_bounds = if let Some((min, max)) = group_bounds {
                    EntityFocusBounds::Bounds(min, max)
                } else if preserve_multi_selection {
                    let mut union_min = DVec3::splat(f64::INFINITY);
                    let mut union_max = DVec3::splat(f64::NEG_INFINITY);
                    let mut found_any = false;
                    let mut pending_any = false;
                    let mut canonical_err: Option<&'static str> = None;
                    for member in &selection.0.targets {
                        let Some(member_entity) = scene_index.resolve(member) else {
                            continue;
                        };
                        let canonical = live_stage.as_deref().map_or(Ok(None), |stage| {
                            let unique_prim = member.instance_context.is_none()
                                && matches!(
                                    scene_index.resolve_all_by_prim_path(&member.prim_path),
                                    [only] if *only == member_entity
                                );
                            focus_bounds_for_payload(stage, &member.prim_path, unique_prim)
                        });
                        match canonical {
                            Ok(Some((lo, hi))) => {
                                union_min = union_min.min(lo.as_dvec3());
                                union_max = union_max.max(hi.as_dvec3());
                                found_any = true;
                            }
                            Ok(None) => match entity_bounds_for_focus(
                                member_entity,
                                &transforms,
                                &child_of,
                                &extents,
                                &aabbs,
                                &meshes,
                                &children,
                            ) {
                                EntityFocusBounds::Bounds(lo, hi) => {
                                    union_min = union_min.min(lo.as_dvec3());
                                    union_max = union_max.max(hi.as_dvec3());
                                    found_any = true;
                                }
                                EntityFocusBounds::Point(origin) => {
                                    union_min = union_min.min(origin.as_dvec3());
                                    union_max = union_max.max(origin.as_dvec3());
                                    found_any = true;
                                }
                                EntityFocusBounds::Pending => {
                                    pending_any = true;
                                }
                                EntityFocusBounds::Missing => {}
                            },
                            Err(reason) => {
                                canonical_err = Some(reason);
                                break;
                            }
                        }
                    }
                    if let Some(reason) = canonical_err {
                        reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
                        continue;
                    }
                    if pending_any {
                        EntityFocusBounds::Pending
                    } else if found_any
                        && union_min.is_finite()
                        && union_max.is_finite()
                        && union_min.cmple(union_max).all()
                    {
                        EntityFocusBounds::Bounds(union_min.as_vec3(), union_max.as_vec3())
                    } else {
                        EntityFocusBounds::Missing
                    }
                } else {
                    let canonical = live_stage.as_deref().map_or(Ok(None), |stage| {
                        let unique_prim = target.instance_context.is_none()
                            && matches!(
                                scene_index.resolve_all_by_prim_path(&target.prim_path),
                                [only] if *only == entity
                            );
                        focus_bounds_for_payload(stage, &target.prim_path, unique_prim)
                    });
                    let canonical = match canonical {
                        Ok(bounds) => bounds,
                        Err(reason) => {
                            reject_for_origin(&mut outbox, &origin, request_id, reason.to_owned());
                            continue;
                        }
                    };
                    if let Some((min, max)) = canonical {
                        EntityFocusBounds::Bounds(min, max)
                    } else {
                        entity_bounds_for_focus(
                            entity,
                            &transforms,
                            &child_of,
                            &extents,
                            &aabbs,
                            &meshes,
                            &children,
                        )
                    }
                };
                let Some(active_projection) = projection else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "cannot focus target before the active camera projection is ready"
                            .to_string(),
                    );
                    continue;
                };
                let viewport_size = bevy_camera.and_then(|c| {
                    c.logical_viewport_size()
                        .or_else(|| c.physical_viewport_size().map(|size| size.as_vec2()))
                });
                let intent = match focus_bounds {
                    EntityFocusBounds::Bounds(min, max) => FramingIntent::Bounds { min, max },
                    EntityFocusBounds::Point(origin) => FramingIntent::Point(origin),
                    EntityFocusBounds::Pending => {
                        // A Mesh3d can exist for a frame before Bevy has produced
                        // its Aabb. Preserve the command and retry next frame so
                        // the camera never commits to the prim origin as a fake
                        // fit target.
                        inbox.defer_focus(ViewportTreeWork {
                            command: ViewportTreeCommand::Focus {
                                request_id,
                                target,
                                mode,
                                selection_revision,
                                scene_revision,
                                generation,
                            },
                            origin,
                            stage_generation,
                        });
                        break;
                    }
                    EntityFocusBounds::Missing => {
                        reject_for_origin(
                            &mut outbox,
                            &origin,
                            request_id,
                            format!(
                                "target {} has no frameable geometry or transform",
                                target.prim_path
                            ),
                        );
                        continue;
                    }
                };
                let fit = match frame_intent_for_camera(
                    intent,
                    camera,
                    active_projection,
                    viewport_size,
                    &config,
                ) {
                    FramingOutcome::Fit(fit) => fit,
                    FramingOutcome::Deferred if group.is_some() => {
                        reject_for_origin(
                            &mut outbox,
                            &origin,
                            request_id,
                            "Hierarchy focus camera is not ready; retry framing".to_owned(),
                        );
                        continue;
                    }
                    FramingOutcome::Deferred => {
                        inbox.defer_focus(ViewportTreeWork {
                            command: ViewportTreeCommand::Focus {
                                request_id,
                                target,
                                mode,
                                selection_revision,
                                scene_revision,
                                generation,
                            },
                            origin,
                            stage_generation,
                        });
                        break;
                    }
                    FramingOutcome::Unrepresentable => {
                        reject_for_origin(
                            &mut outbox,
                            &origin,
                            request_id,
                            format!(
                                "target {} bounds cannot be framed within the active view envelope",
                                target.prim_path
                            ),
                        );
                        continue;
                    }
                };

                // Transactional commit: only after framing succeeds do we
                // switch from a mounted authored camera to free mode and
                // install the complete transition state.
                let was_mounted = camera_mount
                    .as_deref()
                    .is_some_and(|mount| matches!(mount, CameraMount::Mounted { .. }));
                if let Some(mount) = camera_mount.as_deref_mut() {
                    *mount = CameraMount::Arcball;
                }
                if group.is_none() && !preserve_multi_selection {
                    selected.0 = Some(entity);
                    selection
                        .replace(SelectionReadModel::from_legacy_target(Some(target.clone())))
                        .expect("focused target must satisfy the protocol invariant");
                }
                *fly_to = FlyTo {
                    start_focus: camera.focus,
                    start_distance: camera.distance,
                    target_focus: fit.focus,
                    target_distance: fit.distance,
                    start_yaw: None,
                    target_yaw: None,
                    start_elevation: None,
                    target_elevation: None,
                    start_ortho_scale: match active_projection {
                        Projection::Orthographic(ortho) => Some(ortho.scale),
                        _ => None,
                    },
                    target_ortho_scale: fit.orthographic.map(|ortho| ortho.scale),
                    framing_intent: Some(intent),
                    duration: 0.4,
                    remaining: 0.4,
                };

                if was_mounted {
                    outbox.push(ViewportEventEnvelope::new(
                        Some(request_id.clone()),
                        ViewportEvent::CameraSourceChanged {
                            source: CameraSource::Arcball,
                        },
                    ));
                }
                if group.is_none() && !preserve_multi_selection {
                    emit_selection_delta(request_id.clone(), &selection, &mut outbox);
                }
                outbox.push(ViewportEventEnvelope::new(
                    Some(request_id),
                    ViewportEvent::CameraTransitionStarted { target, mode },
                ));
            }
            ViewportTreeCommand::FocusGroup { .. } => unreachable!("normalised group focus"),
            ViewportTreeCommand::SetSubtreeVisibility {
                request_id,
                target,
                visible,
            } => {
                if !scene_index.contains_logical_anchor(&target) {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        format!(
                            "target {} is not present in the active scene",
                            target.prim_path
                        ),
                    );
                    continue;
                }

                // Record logical visibility intent regardless of whether the
                // target's ECS entity is currently resident, and apply to
                // resident entities immediately when present.
                let _ = scene_index.set_logical_subtree_visibility(&target, visible);
                if let Some(root) = scene_index.resolve(&target) {
                    set_subtree_visibility(root, &children, &mut visibility, visible);
                }
                for (entity, effective) in scene_index.resident_visibility_intents() {
                    if let Ok((_, mut state)) = visibility.get_mut(entity) {
                        *state = if effective {
                            Visibility::Visible
                        } else {
                            Visibility::Hidden
                        };
                    }
                }
                if current_projection.source() == viewport_protocol::HierarchySource::Prim {
                    let node_id = viewport_protocol::HierarchyNodeId::for_scene_anchor(&target);
                    let _ = current_projection.apply_visibility(&node_id, visible);
                }
                outbox.push(ViewportEventEnvelope::new(
                    Some(request_id),
                    ViewportEvent::PrimVisibilityChanged { target, visible },
                ));
            }
            ViewportTreeCommand::ScopedVisibility {
                request_id,
                mode,
                targets,
                selection_revision,
                scene_revision,
                stage_generation,
                source_session,
                stream_generation,
                gesture_revision,
            } => {
                use crate::viewport::navigation::interaction::VisibilityAction;
                if locked
                    || !interaction.as_ref().is_some_and(|state| {
                        state.has_subscriber()
                            && state.subscriber_session() == source_session.as_ref()
                            && !state.owns_pointer()
                    })
                    || !input.as_ref().is_some_and(|input| {
                        input.generation == stream_generation
                            && input.gesture_revision() == gesture_revision
                    })
                    || selection_revision != selection.revision()
                    || scene_revision != scene_index.revision()
                    || stage_info
                        .as_ref()
                        .map_or(0, |stage| stage.activation_generation)
                        != stage_generation
                {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "Visibility action expired before execution".into(),
                    );
                    continue;
                }
                if mode != VisibilityAction::ShowAll && targets.is_empty() {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "Visibility scope is empty".into(),
                    );
                    continue;
                }
                let mut scopes = Vec::new();
                if mode != VisibilityAction::Hide {
                    let Some(roots) = scene_index.presentation_roots() else {
                        reject_for_origin(
                            &mut outbox,
                            &origin,
                            request_id,
                            "Logical visibility roots unavailable".into(),
                        );
                        continue;
                    };
                    scopes.extend(
                        roots
                            .into_iter()
                            .map(|anchor| (anchor, mode == VisibilityAction::ShowAll)),
                    );
                }
                if mode != VisibilityAction::ShowAll {
                    scopes.extend(
                        targets
                            .into_iter()
                            .map(|anchor| (anchor, mode == VisibilityAction::Isolate)),
                    );
                }
                if !scene_index.apply_presentation_visibility(&scopes) {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "Visibility scope is unavailable or unsupported".into(),
                    );
                    continue;
                }
                for (target, visible) in scopes {
                    if let Some(root) = scene_index.resolve(&target) {
                        set_subtree_visibility(root, &children, &mut visibility, visible);
                    }
                    if current_projection.source() == viewport_protocol::HierarchySource::Prim {
                        let node_id = viewport_protocol::HierarchyNodeId::for_scene_anchor(&target);
                        let _ = current_projection.apply_visibility(&node_id, visible);
                    }
                    outbox.push(ViewportEventEnvelope::new(
                        Some(request_id.clone()),
                        ViewportEvent::PrimVisibilityChanged { target, visible },
                    ));
                }
                for (entity, effective) in scene_index.resident_visibility_intents() {
                    if let Ok((_, mut state)) = visibility.get_mut(entity) {
                        *state = if effective {
                            Visibility::Visible
                        } else {
                            Visibility::Hidden
                        };
                    }
                }
                current_projection.refresh_visibility(|target| match target {
                    HierarchyVisibilityTarget::SceneAnchor(anchor) => {
                        scene_index.visibility_for_anchor(anchor)
                    }
                    HierarchyVisibilityTarget::PrimPath(path) => {
                        scene_index.visibility_for_prim_path(path)
                    }
                });
            }
            ViewportTreeCommand::SetHierarchyNodeVisibility {
                request_id,
                source,
                node_id,
                visible,
            } => {
                if source != current_projection.source() {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        format!("hierarchy provider {source:?} is not active"),
                    );
                    continue;
                }
                let Some(targets) = current_projection.visibility_targets(&node_id) else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        format!("hierarchy node {} is not present", node_id.as_str()),
                    );
                    continue;
                };
                let targets = targets.to_vec();
                if scene_index.has_logical_authority()
                    && (!scene_index.logical_hierarchy_available()
                        || targets.iter().any(|target| match target {
                            HierarchyVisibilityTarget::SceneAnchor(anchor) => {
                                !scene_index.contains_logical_anchor(anchor)
                            }
                            HierarchyVisibilityTarget::PrimPath(path) => {
                                !scene_index.accepts_logical_prim_path(path)
                            }
                        }))
                {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        "Hierarchy target is not qualified in the active occurrence graph."
                            .to_owned(),
                    );
                    continue;
                }
                let mut roots = HashSet::new();
                let mut logical_paths = Vec::new();
                for target in targets {
                    match target {
                        HierarchyVisibilityTarget::SceneAnchor(anchor) => {
                            let _ = scene_index.set_logical_subtree_visibility(&anchor, visible);
                            if let Some(entity) = scene_index.resolve(&anchor) {
                                roots.insert(entity);
                            }
                        }
                        HierarchyVisibilityTarget::PrimPath(path) => {
                            roots.extend(
                                scene_index.resolve_all_by_prim_path(&path).iter().copied(),
                            );
                            logical_paths.push(path);
                        }
                    }
                }
                if !logical_paths.is_empty() {
                    scene_index.set_logical_prim_paths_visibility(&logical_paths, visible);
                }
                set_subtree_visibility_for_roots(roots, &children, &mut visibility, visible);
                for (entity, effective) in scene_index.resident_visibility_intents() {
                    if let Ok((_, mut state)) = visibility.get_mut(entity) {
                        *state = if effective {
                            Visibility::Visible
                        } else {
                            Visibility::Hidden
                        };
                    }
                }
                let Some(event) = current_projection.apply_visibility(&node_id, visible) else {
                    reject_for_origin(
                        &mut outbox,
                        &origin,
                        request_id,
                        format!("hierarchy node {} could not be updated", node_id.as_str()),
                    );
                    continue;
                };
                outbox.push(ViewportEventEnvelope::new(Some(request_id), event));
            }
        }
    }
}

/// Matches the Frost tree's one-way descendant visibility change. Ancestors
/// and siblings remain untouched, and enabled descendants use `Visible`
/// rather than `Inherited` so a prior hidden parent cannot keep them hidden.
fn set_subtree_visibility(
    root: Entity,
    children: &Query<&Children>,
    visibility: &mut Query<(Entity, &mut Visibility)>,
    visible: bool,
) {
    set_subtree_visibility_for_roots([root], children, visibility, visible);
}

fn set_subtree_visibility_for_roots(
    roots: impl IntoIterator<Item = Entity>,
    children: &Query<&Children>,
    visibility: &mut Query<(Entity, &mut Visibility)>,
    visible: bool,
) {
    let mut stack: Vec<Entity> = roots.into_iter().collect();
    let mut visited = HashSet::new();
    while let Some(entity) = stack.pop() {
        if !visited.insert(entity) {
            continue;
        }
        if let Ok((_, mut current)) = visibility.get_mut(entity) {
            *current = if visible {
                Visibility::Visible
            } else {
                Visibility::Hidden
            };
        }
        if let Ok(entity_children) = children.get(entity) {
            stack.extend(entity_children.iter());
        }
    }
}

/// Strict group framing never accepts a partial subtree or a guessed origin.
/// A shared budget caps all traversal and transform-chain work in a request.
#[allow(clippy::too_many_arguments)]
fn strict_group_bounds(
    root: Entity,
    transforms: &TreeTransformQuery,
    child_of: &Query<Option<&ChildOf>>,
    extents: &Query<&usd_bevy::UsdLocalExtent>,
    aabbs: &Query<Option<&bevy::camera::primitives::Aabb>>,
    meshes: &Query<Option<&Mesh3d>>,
    children: &Query<&Children>,
    seen: &mut HashSet<Entity>,
    budget: &mut usize,
) -> Result<(Vec3, Vec3), &'static str> {
    let mut min = DVec3::splat(f64::INFINITY);
    let mut max = DVec3::splat(f64::NEG_INFINITY);
    let mut stack = vec![root];
    seen.clear();
    while let Some(entity) = stack.pop() {
        *budget = budget
            .checked_sub(1)
            .ok_or("Hierarchy focus traversal exceeds budget")?;
        if !seen.insert(entity) {
            return Err("Hierarchy focus subtree contains a cycle");
        }
        let bounds = if let Ok(extent) = extents.get(entity) {
            Some((Vec3::from_array(extent.min), Vec3::from_array(extent.max)))
        } else if let Ok(Some(aabb)) = aabbs.get(entity) {
            Some((
                Vec3::from(aabb.center - aabb.half_extents),
                Vec3::from(aabb.center + aabb.half_extents),
            ))
        } else if meshes.get(entity).ok().flatten().is_some() {
            return Err("Hierarchy focus mesh bounds are pending");
        } else {
            None
        };
        if let Some((lo, hi)) = bounds {
            if !lo.is_finite() || !hi.is_finite() || !lo.cmple(hi).all() {
                return Err("Hierarchy focus local bounds are invalid");
            }
            let mut depth = 0usize;
            let mut current = Some(entity);
            while let Some(node) = current {
                *budget = budget
                    .checked_sub(1)
                    .ok_or("Hierarchy focus transform exceeds budget")?;
                depth += 1;
                if depth > 1024 {
                    return Err("Hierarchy focus transform chain exceeds depth");
                }
                current = child_of.get(node).ok().flatten().map(ChildOf::parent);
            }
            let matrix = world_matrix(entity, transforms, child_of)
                .ok_or("Hierarchy focus transform unavailable")?;
            if !matrix.is_finite() {
                return Err("Hierarchy focus transform invalid");
            }
            let mut local_min = DVec3::splat(f64::INFINITY);
            let mut local_max = DVec3::splat(f64::NEG_INFINITY);
            for i in 0..8 {
                let p = matrix.transform_point3(DVec3::new(
                    f64::from(if i & 1 == 0 { lo.x } else { hi.x }),
                    f64::from(if i & 2 == 0 { lo.y } else { hi.y }),
                    f64::from(if i & 4 == 0 { lo.z } else { hi.z }),
                ));
                if !p.is_finite() {
                    return Err("Hierarchy focus transformed bounds invalid");
                }
                local_min = local_min.min(p);
                local_max = local_max.max(p);
            }
            min = min.min(local_min);
            max = max.max(local_max);
        }
        if let Ok(descendants) = children.get(entity) {
            if descendants.len() > *budget
                || stack.len().saturating_add(descendants.len()) > *budget
            {
                return Err("Hierarchy focus traversal exceeds budget");
            }
            stack.extend(descendants.iter());
        }
    }
    let min_f32 = min.as_vec3();
    let max_f32 = max.as_vec3();
    if !min_f32.is_finite() || !max_f32.is_finite() || !min_f32.cmple(max_f32).all() {
        return Err("Hierarchy focus member has no qualified bounds");
    }
    Ok((min_f32, max_f32))
}

enum EntityFocusBounds {
    Bounds(Vec3, Vec3),
    Point(Vec3),
    Pending,
    Missing,
}

/// Collects the world-space subtree bounds used by focus commands before
/// delegating framing to the shared viewport camera policy.
fn entity_bounds_for_focus(
    root: Entity,
    transforms: &TreeTransformQuery,
    child_of: &Query<Option<&ChildOf>>,
    extents: &Query<&usd_bevy::UsdLocalExtent>,
    aabbs: &Query<Option<&bevy::camera::primitives::Aabb>>,
    meshes: &Query<Option<&Mesh3d>>,
    children: &Query<&Children>,
) -> EntityFocusBounds {
    let mut min = DVec3::splat(f64::INFINITY);
    let mut max = DVec3::splat(f64::NEG_INFINITY);
    let mut found = false;
    let mut mesh_bounds_pending = false;
    let mut stack = vec![root];

    while let Some(entity) = stack.pop() {
        if transforms.get(entity).is_ok() {
            let Some(matrix) = world_matrix(entity, transforms, child_of) else {
                return EntityFocusBounds::Missing;
            };
            if let Ok(extent) = extents.get(entity) {
                include_bounds(
                    &mut min,
                    &mut max,
                    matrix,
                    Vec3::from_array(extent.min),
                    Vec3::from_array(extent.max),
                );
                found = true;
            } else if let Ok(Some(aabb)) = aabbs.get(entity) {
                include_bounds(
                    &mut min,
                    &mut max,
                    matrix,
                    Vec3::from(aabb.center - aabb.half_extents),
                    Vec3::from(aabb.center + aabb.half_extents),
                );
                found = true;
            } else if meshes.get(entity).ok().flatten().is_some() {
                mesh_bounds_pending = true;
            }
        }
        if let Ok(entity_children) = children.get(entity) {
            stack.extend(entity_children.iter());
        }
    }

    if found && min.is_finite() && max.is_finite() && min.cmple(max).all() {
        let min_f32 = min.as_vec3();
        let max_f32 = max.as_vec3();
        if min_f32.is_finite() && max_f32.is_finite() && min_f32.cmple(max_f32).all() {
            return EntityFocusBounds::Bounds(min_f32, max_f32);
        }
        return EntityFocusBounds::Missing;
    }
    if mesh_bounds_pending {
        return EntityFocusBounds::Pending;
    }
    if let Ok((root_tr, residual, full_local, _, _)) = transforms.get(root) {
        let Some(matrix) = world_matrix(root, transforms, child_of) else {
            return EntityFocusBounds::Missing;
        };
        let origin = matrix.transform_point3(DVec3::ZERO).as_vec3();
        let is_empty_origin_container = origin == Vec3::ZERO
            && *root_tr == Transform::IDENTITY
            && residual.is_none()
            && full_local.is_none();
        if origin.is_finite() && !is_empty_origin_container {
            EntityFocusBounds::Point(origin)
        } else {
            EntityFocusBounds::Missing
        }
    } else {
        EntityFocusBounds::Missing
    }
}

fn dmat4_from_affine3a(affine: Affine3A) -> DMat4 {
    DMat4::from_cols(
        affine.matrix3.x_axis.as_dvec3().extend(0.0),
        affine.matrix3.y_axis.as_dvec3().extend(0.0),
        affine.matrix3.z_axis.as_dvec3().extend(0.0),
        affine.translation.as_dvec3().extend(1.0),
    )
}

fn dmat4_from_transform(transform: &Transform) -> DMat4 {
    DMat4::from_scale_rotation_translation(
        transform.scale.as_dvec3(),
        transform.rotation.as_dquat(),
        transform.translation.as_dvec3(),
    )
}

/// Computes the current world matrix in `f64` from local transforms, honoring
/// `UsdFullLocalAffine`, `UsdResidualAffine`, and `UsdResetXformStack` to match
/// `propagate_usd_affine_transforms_system` even when a focus arrives before
/// `GlobalTransform` propagation completes.
fn world_matrix(
    entity: Entity,
    transforms: &TreeTransformQuery,
    child_of: &Query<Option<&ChildOf>>,
) -> Option<DMat4> {
    let mut chain = Vec::new();
    let mut current = Some(entity);
    let mut guard = 0usize;
    while let Some(node) = current {
        let (transform, residual, full_local, reset_stack, prim_ref) = transforms.get(node).ok()?;
        let local = if let Some(full) = full_local {
            dmat4_from_affine3a(full.0)
        } else {
            let mut trs = dmat4_from_transform(transform);
            if let Some(residual) = residual {
                trs *= dmat4_from_affine3a(residual.0);
            }
            trs
        };
        let is_stage_root = prim_ref.is_some_and(|prim| prim.path == "/");
        chain.push((local, reset_stack.is_some(), is_stage_root));
        current = child_of.get(node).ok().flatten().map(ChildOf::parent);
        guard += 1;
        if guard > 10_000 {
            return None;
        }
    }

    let stage_root_mat = chain
        .last()
        .filter(|(_, _, is_stage_root)| *is_stage_root)
        .map_or(DMat4::IDENTITY, |(local, _, _)| *local);

    let world = chain
        .into_iter()
        .rev()
        .fold(DMat4::IDENTITY, |parent, (local, reset_stack, _)| {
            if reset_stack {
                stage_root_mat * local
            } else {
                parent * local
            }
        });
    world.is_finite().then_some(world)
}

fn include_bounds(
    min: &mut DVec3,
    max: &mut DVec3,
    matrix: DMat4,
    local_min: Vec3,
    local_max: Vec3,
) {
    for index in 0..8 {
        let corner = DVec3::new(
            f64::from(if index & 1 == 0 {
                local_min.x
            } else {
                local_max.x
            }),
            f64::from(if index & 2 == 0 {
                local_min.y
            } else {
                local_max.y
            }),
            f64::from(if index & 4 == 0 {
                local_min.z
            } else {
                local_max.z
            }),
        );
        let world_corner = matrix.transform_point3(corner);
        if world_corner.is_finite() {
            *min = min.min(world_corner);
            *max = max.max(world_corner);
        }
    }
}
