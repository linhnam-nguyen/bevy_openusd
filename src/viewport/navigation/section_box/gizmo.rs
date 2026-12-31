//! Glacial interaction for the single aggregate Section Box transform.

use bevy::prelude::*;
use bevy_glacial::{
    gizmo::GizmoResult,
    prelude::{BoundsGizmoTarget, GizmoTarget},
};

use super::{
    SectionBoxClipPlanes, SectionBoxFace, SectionBoxFaceDrag, SectionBoxPoseAuthority,
    SectionBoxState, resize_section_box_face,
};

#[derive(Component, Debug, Copy, Clone)]
pub(crate) struct SectionBoxGizmoTarget;

#[derive(Component)]
pub(crate) struct CropGizmoTarget;

/// Capture a result immediately after the admitted Glacial sample. The
/// aggregate Section Box remains renderer-local and never authors USD.
pub(crate) fn capture_section_box_gizmo_transform(
    state: &mut SectionBoxState,
    transform: Transform,
    target: &GizmoTarget,
) {
    match target.latest_result() {
        Some(GizmoResult::ResizeFace { face, delta }) => {
            apply_section_box_face_drag(
                state,
                SectionBoxFace::from_bounds_face(face),
                delta as f32,
            );
        }
        Some(_) => {
            state.face_drag = None;
            apply_section_box_gizmo_transform(state, transform);
        }
        None => {}
    }
}

fn apply_section_box_gizmo_transform(state: &mut SectionBoxState, transform: Transform) {
    if state.transform == transform {
        return;
    }

    state.transform = transform;
    state.clip_planes = SectionBoxClipPlanes::from_transform(transform);
    state.pose_authority = SectionBoxPoseAuthority::UserAdjusted;
    state.revision = state.revision.saturating_add(1);
}

fn apply_section_box_face_drag(state: &mut SectionBoxState, face: SectionBoxFace, delta: f32) {
    let start_transform = state
        .face_drag
        .filter(|drag| drag.face == face)
        .map_or(state.transform, |drag| drag.start_transform);
    let next_transform = resize_section_box_face(start_transform, face, delta);
    state.face_drag = Some(SectionBoxFaceDrag {
        face,
        start_transform,
    });
    if state.transform != next_transform {
        state.transform = next_transform;
        state.clip_planes = SectionBoxClipPlanes::from_transform(next_transform);
        state.pose_authority = SectionBoxPoseAuthority::UserAdjusted;
        state.revision = state.revision.saturating_add(1);
    }
}
/// Ensures that the effective Section Box has exactly one transient Glacial
/// target while visible and none while disabled or unresolved.
pub(crate) fn sync_section_box_gizmo_target(
    mut commands: Commands,
    state: Res<SectionBoxState>,
    crop: Option<Res<super::crop::ViewportCrop>>,
    mut targets: Query<
        (
            Entity,
            &mut Transform,
            Option<&BoundsGizmoTarget>,
            Option<&CropGizmoTarget>,
        ),
        With<SectionBoxGizmoTarget>,
    >,
    gate: crate::viewport::navigation::input::ViewerInteractionGate,
    mut interaction: Option<ResMut<crate::viewport::navigation::interaction::InteractionState>>,
) {
    if interaction
        .as_deref()
        .is_some_and(|interaction| interaction.import_reposition_active())
    {
        for (entity, ..) in &mut targets {
            commands.entity(entity).despawn();
        }
        return;
    }
    let crop_active = interaction
        .as_deref()
        .is_some_and(|interaction| interaction.crop_tool_active());
    let state = if crop_active {
        crop.as_deref().map_or(&*state, |crop| &crop.box_pose)
    } else {
        &*state
    };
    let reset = interaction.as_deref_mut().is_some_and(|interaction| {
        let reset = interaction.take_gizmo_reset();
        reset || interaction.blocked()
    });
    if reset || gate.locked() || !state.enabled || !state.visible {
        for (entity, ..) in &mut targets {
            commands.entity(entity).despawn();
        }
        return;
    }

    let mut retained = false;
    for (entity, mut transform, bounds_target, crop_target) in &mut targets {
        if crop_target.is_some() != crop_active {
            commands.entity(entity).despawn();
            continue;
        }
        if !retained {
            retained = true;
            if *transform != state.transform {
                *transform = state.transform;
            }
            let generation_matches = bounds_target.is_some_and(|target| {
                target.baseline_generation() == state.bounds_context_generation
            });
            if !generation_matches {
                commands
                    .entity(entity)
                    .insert(BoundsGizmoTarget::new(state.bounds_context_generation));
            }
        } else {
            commands.entity(entity).despawn();
        }
    }

    if !retained {
        let mut target = commands.spawn((
            Name::new(if crop_active {
                "ViewportCropGizmo"
            } else {
                "AggregateSectionBoxGizmo"
            }),
            state.transform,
            GizmoTarget::default(),
            BoundsGizmoTarget::new(state.bounds_context_generation),
            SectionBoxGizmoTarget,
        ));
        if crop_active {
            target.insert(CropGizmoTarget);
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/section_box/gizmo_tests.rs"]
mod tests;
