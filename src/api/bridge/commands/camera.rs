use viewport_protocol::{CameraSource, StandardView, ViewportEvent, ViewportEventEnvelope};

use crate::api::{CommandOrigin, ViewportEventOutbox};
use crate::viewport::navigation::camera::CameraMount;
use crate::viewport::navigation::camera::{ArcballCamera, FlyTo};

use super::super::helpers::reject_for_origin;
use super::state::ApplyViewportCommandState;
use crate::viewport::navigation::camera::{
    CameraScope, projection_mode, publish_free_source, reset_free_view,
};
use viewport_protocol::SessionId;
use viewport_protocol::{CameraOrientationReadModel, CameraProjectionMode};

fn update_view_read_model(
    state: &mut crate::viewport::navigation::camera::CameraOrientationState,
    transform: &bevy::prelude::Transform,
    projection: &bevy::camera::Projection,
    outbox: &mut ViewportEventOutbox,
    request_id: Option<String>,
) {
    if let Some(mut orientation) =
        CameraOrientationReadModel::from_rotation_xyzw(transform.rotation.to_array())
    {
        orientation.projection = projection_mode(projection);
        state.latest = orientation;
        outbox.push(ViewportEventEnvelope::new(
            request_id,
            ViewportEvent::CameraOrientationChanged { orientation },
        ));
    }
}

/// Session ownership is transferred at controller subscription or camera command
/// admission. Retire a mounted view instead of exposing the previous owner's
/// suspended free camera. No authoring operation is involved.
pub(super) fn retire_session_camera(
    session: Option<&SessionId>,
    state: &mut ApplyViewportCommandState<'_, '_>,
    outbox: &mut ViewportEventOutbox,
) {
    let Some(memory) = state.camera_projection.as_deref_mut() else {
        return;
    };
    if !memory.bind_controller(session) {
        return;
    }
    let mut cameras = state.camera_access.p1();
    let current = cameras.single_mut().ok().and_then(
        |(_, _, mut transform, mut rig, mut projection, mut orbit)| {
            reset_free_view(&mut rig, &mut transform, &mut projection, &mut orbit);
            let mut orientation =
                CameraOrientationReadModel::from_rotation_xyzw(transform.rotation.to_array())?;
            orientation.projection = projection_mode(&projection);
            Some(orientation)
        },
    );
    *state.camera_mount = CameraMount::Arcball;
    state.fly_to.cancel();
    publish_free_source(current, Some(&mut state.camera_orientation), Some(outbox));
}

/// Protect the free-camera lens and pose across authored-camera mounting.
pub(super) fn prepare_camera_source_change(
    source: &CameraSource,
    source_session: Option<&SessionId>,
    state: &mut ApplyViewportCommandState<'_, '_>,
    outbox: &mut ViewportEventOutbox,
) -> Result<(), &'static str> {
    retire_session_camera(source_session, state, outbox);
    let generation = state.configuration.p0().activation_generation;
    let free = matches!(*state.camera_mount, CameraMount::Arcball);
    let target_free = matches!(source, CameraSource::Arcball);
    if free == target_free {
        return Ok(());
    }
    let memory = state
        .camera_projection
        .as_deref_mut()
        .ok_or("Camera projection authority unavailable")?;
    let mut cameras = state.camera_access.p1();
    let (entity, camera, mut transform, mut rig, mut projection, mut orbit) = cameras
        .single_mut()
        .map_err(|_| "An active free-camera rig is required")?;
    let scope = CameraScope {
        entity,
        stage_generation: generation,
    };
    if free {
        memory.suspend(scope, &projection, &transform, &rig)?;
    } else {
        if memory.owns(scope) && memory.has_suspended_view() {
            memory.restore(
                scope,
                camera,
                &mut rig,
                &mut transform,
                &mut projection,
                &mut orbit,
            )?;
        } else {
            // Obsolete capture cannot be copied to a new camera or stage.
            reset_free_view(&mut rig, &mut transform, &mut projection, &mut orbit);
            memory.retire();
            memory.bind_scope(scope);
            state.fly_to.cancel();
        }
        update_view_read_model(
            &mut state.camera_orientation,
            &transform,
            &projection,
            outbox,
            None,
        );
    }
    Ok(())
}

pub(super) fn set_camera_projection(
    request_id: String,
    expected: CameraProjectionMode,
    projection: CameraProjectionMode,
    origin: &CommandOrigin,
    outbox: &mut ViewportEventOutbox,
    state: &mut ApplyViewportCommandState<'_, '_>,
) {
    retire_session_camera(origin.session(), state, outbox);
    let generation = state.configuration.p0().activation_generation;
    if !matches!(*state.camera_mount, CameraMount::Arcball) {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Projection switching is disabled for an authored camera".to_owned(),
        );
        return;
    }
    let idle = state
        .camera_access
        .p0()
        .input
        .as_ref()
        .is_some_and(|input| input.idle_for_actions());
    if !idle {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Finish the current viewport gesture before switching projection".to_owned(),
        );
        return;
    }
    let Some(memory) = state.camera_projection.as_deref_mut() else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Camera projection authority unavailable".to_owned(),
        );
        return;
    };
    let mut cameras = state.camera_access.p1();
    let Ok((entity, camera, mut transform, mut rig, mut current, mut orbit)) = cameras.single_mut()
    else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "Projection switch requires one active viewport camera".to_owned(),
        );
        return;
    };
    memory.bind_scope(CameraScope {
        entity,
        stage_generation: generation,
    });
    let config = state
        .camera_navigation
        .as_deref()
        .copied()
        .unwrap_or_default();
    match memory.switch(
        camera,
        &mut rig,
        &mut transform,
        &mut current,
        &mut orbit,
        expected,
        projection,
        &config,
    ) {
        Ok(()) => {
            if expected != projection {
                state.fly_to.cancel();
            }
            update_view_read_model(
                &mut state.camera_orientation,
                &transform,
                &current,
                outbox,
                Some(request_id),
            );
        }
        Err(reason) => reject_for_origin(outbox, origin, request_id, reason.to_owned()),
    }
}

pub(super) fn set_camera_source(
    request_id: String,
    source: CameraSource,
    outbox: &mut ViewportEventOutbox,
    camera_mount: &mut CameraMount,
    fly_to: &mut FlyTo,
) {
    *camera_mount = match &source {
        CameraSource::Arcball => CameraMount::Arcball,
        CameraSource::Authored { prim_path } => {
            fly_to.cancel();
            CameraMount::Mounted {
                prim_path: prim_path.clone(),
            }
        }
    };
    outbox.push(ViewportEventEnvelope::new(
        Some(request_id),
        ViewportEvent::CameraSourceChanged { source },
    ));
}

pub(super) fn set_standard_view(
    request_id: String,
    origin: &CommandOrigin,
    view: StandardView,
    outbox: &mut ViewportEventOutbox,
    camera_mount: &mut CameraMount,
    fly_to: &mut FlyTo,
    cameras: &bevy::prelude::Query<'_, '_, &ArcballCamera>,
) {
    let Ok(camera) = cameras.single() else {
        reject_for_origin(
            outbox,
            origin,
            request_id,
            "standard view requires an active viewport camera".to_owned(),
        );
        return;
    };
    let (target_yaw, target_elevation) = standard_view_angles(view);
    let was_mounted = matches!(camera_mount, CameraMount::Mounted { .. });
    *camera_mount = CameraMount::Arcball;
    *fly_to = FlyTo {
        target_focus: camera.focus,
        target_distance: camera.distance,
        remaining: 0.18,
        duration: 0.18,
        start_focus: camera.focus,
        start_distance: camera.distance,
        start_yaw: Some(camera.yaw),
        target_yaw: Some(target_yaw),
        start_elevation: Some(camera.elevation),
        target_elevation: Some(target_elevation),
        start_ortho_scale: None,
        target_ortho_scale: None,
        framing_intent: None,
    };
    if was_mounted {
        outbox.push(ViewportEventEnvelope::new(
            Some(request_id.clone()),
            ViewportEvent::CameraSourceChanged {
                source: CameraSource::Arcball,
            },
        ));
    }
    outbox.push(ViewportEventEnvelope::new(
        Some(request_id),
        ViewportEvent::CameraStandardViewStarted { view },
    ));
}

fn standard_view_angles(view: StandardView) -> (f32, f32) {
    match view {
        // Camera offset directions: Front -Z, Back +Z, Right -X, Left +X.
        StandardView::Front => (0.0, 0.0),
        StandardView::Back => (core::f32::consts::PI, 0.0),
        StandardView::Right => (core::f32::consts::FRAC_PI_2, 0.0),
        StandardView::Left => (-core::f32::consts::FRAC_PI_2, 0.0),
        // At the poles apply_rig selects the canonical alternate up axis.
        StandardView::Top => (0.0, core::f32::consts::FRAC_PI_2),
        StandardView::Bottom => (0.0, -core::f32::consts::FRAC_PI_2),
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/viewport/api/bridge/commands/camera_tests.rs"]
mod tests;
