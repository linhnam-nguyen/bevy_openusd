//! Free-camera scope retirement at existing camera/stage/session boundaries.

use bevy::camera::{PerspectiveProjection, Projection};
use bevy::camera_controller::pan_orbit_camera::controller::component::PanOrbitCamera;
use bevy::prelude::*;
use usd_bevy::UsdCamera;
use viewport_protocol::{
    CameraOrientationReadModel, CameraSource, ViewportEvent, ViewportEventEnvelope,
};

use super::projection::{CameraProjectionMemory, CameraScope, CameraViewQuery, projection_mode};
use super::{
    ArcballCamera, CameraMount, CameraOrientationState, FlyTo, apply_rig,
    sync_pan_orbit_from_arcball,
};
use crate::api::ViewportEventOutbox;
use crate::viewport::stage::StageInfo;

/// The retired authored view is never retained as a new free-camera pose.
/// Initialize one coherent rig; ordinary stage framing may refine it later.
pub(crate) fn reset_free_view(
    rig: &mut ArcballCamera,
    transform: &mut Transform,
    projection: &mut Projection,
    orbit: &mut PanOrbitCamera,
) {
    *rig = ArcballCamera::default();
    apply_rig(rig, transform);
    *projection = Projection::Perspective(PerspectiveProjection::default());
    sync_pan_orbit_from_arcball(rig, orbit);
}

fn orientation(
    transform: &Transform,
    projection: &Projection,
) -> Option<CameraOrientationReadModel> {
    let mut view = CameraOrientationReadModel::from_rotation_xyzw(transform.rotation.to_array())?;
    view.projection = projection_mode(projection);
    Some(view)
}

pub(crate) fn publish_free_source(
    current: Option<CameraOrientationReadModel>,
    orientation_state: Option<&mut CameraOrientationState>,
    outbox: Option<&mut ViewportEventOutbox>,
) {
    if let Some(state) = orientation_state {
        // Missing camera: do not advertise the retired authored projection.
        state.latest = current.unwrap_or_default();
    }
    if let Some(outbox) = outbox {
        outbox.push(ViewportEventEnvelope::new(
            None,
            ViewportEvent::CameraSourceChanged {
                source: CameraSource::Arcball,
            },
        ));
        if let Some(view) = current {
            outbox.push(ViewportEventEnvelope::new(
                None,
                ViewportEvent::CameraOrientationChanged { orientation: view },
            ));
        }
    }
}

/// Existing source/stage installation owns this boundary, including a reload
/// that reuses the same activation generation. Leave a free camera alone;
/// only a mounted/suspended view must be retired on replacement.
pub(crate) fn retire_stage_camera(world: &mut World) {
    let mounted = world
        .get_resource::<CameraMount>()
        .is_some_and(|mount| !matches!(*mount, CameraMount::Arcball));
    let suspended = world
        .get_resource::<CameraProjectionMemory>()
        .is_some_and(CameraProjectionMemory::has_suspended_view);
    if !mounted && !suspended {
        if let Some(mut memory) = world.get_resource_mut::<CameraProjectionMemory>() {
            memory.retire_suspended_view();
        }
        return;
    }
    // The fallback below installs a default perspective rig, so retaining a
    // lens from the retired authored-camera transition would be incoherent.
    if let Some(mut memory) = world.get_resource_mut::<CameraProjectionMemory>() {
        memory.retire();
    }
    let mut cameras = world.query_filtered::<(
        &mut ArcballCamera,
        &mut Transform,
        &mut Projection,
        &mut PanOrbitCamera,
    ), (With<Camera3d>, Without<UsdCamera>)>();
    let current = cameras.single_mut(world).ok().and_then(
        |(mut rig, mut transform, mut projection, mut orbit)| {
            reset_free_view(&mut rig, &mut transform, &mut projection, &mut orbit);
            orientation(&transform, &projection)
        },
    );
    if let Some(mut mount) = world.get_resource_mut::<CameraMount>() {
        *mount = CameraMount::Arcball;
    }
    if let Some(mut fly) = world.get_resource_mut::<FlyTo>() {
        fly.cancel();
    }
    if let Some(mut state) = world.get_resource_mut::<CameraOrientationState>() {
        state.latest = current.unwrap_or_default();
    }
    publish_free_source(
        current,
        None,
        world
            .get_resource_mut::<ViewportEventOutbox>()
            .map(Mut::into_inner),
    );
}

/// Run before pan-orbit or authored-camera following. A recreated camera must
/// not be overwritten by a mount that belonged to a vanished entity.
pub(super) fn reconcile_camera_scope(
    stage: Option<Res<StageInfo>>,
    mut mount: ResMut<CameraMount>,
    mut memory: ResMut<CameraProjectionMemory>,
    mut cameras: CameraViewQuery,
    mut fly: Option<ResMut<FlyTo>>,
    mut state: Option<ResMut<CameraOrientationState>>,
    mut outbox: Option<ResMut<ViewportEventOutbox>>,
) {
    let generation = stage
        .as_ref()
        .map_or(0, |stage| stage.activation_generation);
    let mounted = !matches!(*mount, CameraMount::Arcball);
    let mut current = None;
    if let Ok((entity, camera, mut transform, mut rig, mut projection, mut orbit)) =
        cameras.single_mut()
    {
        let scope = CameraScope {
            entity,
            stage_generation: generation,
        };
        if mounted && memory.owns(scope) && memory.has_suspended_view() {
            return;
        }
        if !mounted && !memory.has_suspended_view() {
            memory.bind_scope(scope);
            return;
        }
        // A direct unmount (outside the protocol) is only recoverable if its
        // captured rig still belongs to this exact camera and stage.
        let restored = !mounted
            && memory
                .restore(
                    scope,
                    camera,
                    &mut rig,
                    &mut transform,
                    &mut projection,
                    &mut orbit,
                )
                .is_ok();
        if !restored {
            reset_free_view(&mut rig, &mut transform, &mut projection, &mut orbit);
            memory.retire();
        }
        memory.bind_scope(scope);
        current = orientation(&transform, &projection);
    } else {
        memory.retire();
        if !mounted {
            return;
        }
    }
    *mount = CameraMount::Arcball;
    if let Some(fly) = fly.as_deref_mut() {
        fly.cancel();
    }
    publish_free_source(current, state.as_deref_mut(), outbox.as_deref_mut());
}
